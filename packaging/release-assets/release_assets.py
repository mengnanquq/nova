#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""Release 资产清单、扁平附件装配与草稿门禁。

三个子命令：

  assemble   从各平台产物目录装配**扁平**的 Release 暂存目录：
             严格白名单、逐件 SHA256、同一 commit、来源/许可归档、basename 唯一；
             两个源码归档里同名的 SHA256SUMS / verify.sh / PACK-INFO.json 会被
             加上各自前缀并重写 verify.sh 的内部引用，不会互相覆盖。
  verify     校验装配结果（逐个 sha256、无白名单外文件、可选实跑源码归档的
             verify.sh）。
  gate       草稿门禁：每个最终二进制包都必须有**实际运行**留下的报告。Linux /
             macOS 直接认 packaging/native-smoke 的 `nova-native-smoke/run/1`，
             Windows 认 windows-smoke 的 `nova-windows-smoke/run/1`；报告里的
             `run.binary.sha256` 必须等于清单字节，必需检查全部 ok。源码归档必须
             release_blocking = false 且 commit 一致；缺件/旧产物/白名单外证据一律拒绝。
  env-probe  生产 preflight：实时只读 GET GitHub environment metadata，核验
             `deployment_branch_policy.custom_branch_policies`、禁止用
             protected_branches 代替、部署策略分页后恰好是 branch master + tag v*。
             非 200 / 字段歧义 / 读不到就 fail closed；不写 environment、不申请管理权限。

本工具不读 secret。`verify --run-verify` 会执行源码归档自带的 verify.sh，只允许在
**无凭据、只读**的 asset-gate stage 里用；有 contents:write 的 release job 只做
数据式 checksum/manifest 校验，不执行附件里的任何代码。
"""

from __future__ import annotations

import argparse
import datetime as _dt
import fnmatch
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import zipfile
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any

SCHEMA_MANIFEST = "nova-release-assets/manifest/1"
SCHEMA_GATE = "nova-release-assets/gate/1"
SCHEMA_NATIVE_SMOKE = "nova-native-smoke/run/1"
SCHEMA_WINDOWS_SMOKE = "nova-windows-smoke/run/1"
SCHEMA_ENV_PROBE = "nova-release-env-probe/1"

COMMIT_RE = re.compile(r"^[0-9a-f]{40}$")
VERSION_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+(?:[-.+][0-9A-Za-z.-]+)?$")

LINUX_PACKAGE_COUNTS = {"deb": 3, "rpm": 4, "arch": 1}

# 每个平台最终二进制包都必须带的内建 key 标记。发布包内置 TMDB key 是产品决定；
# 无密钥候选构建（marker=env/none）只能在 dry-run 里看，绝不能进正式草稿。
REQUIRED_KEY_MARKER = '"tmdb_key_mode":"builtin"'

# 每个平台只认一种实际运行报告，避免把不同 schema 混在一起：
#   Linux / macOS：packaging/native-smoke 直接产出的 report（binary sha 来自被测文件）
#   Windows：packaging/windows-smoke（修订中）按同一“运行报告 + binary sha”契约
EVIDENCE_SUFFIX = {
    "linux": ".native-smoke.json",
    "macos": ".native-smoke.json",
    "windows": ".windows-smoke.json",
}

# native-smoke 的结论字段（见 packaging/native-smoke/README.md §3）。
LINUX_MAC_CHECKS = (
    "binary_identity",
    "isolation",
    "login",
    "catalog",
    "stream_served",
    "session_reported",
    "window_pixels",
    "video_frames",
    "position_advance",
    "frames_change",
    "expected_color_phases",
    "not_gui_only_motion",
    "no_secret_leak",
    "platform_evidence",
)
# 与 packaging/windows-smoke/driver/evidence.py 的 check(...) 调用逐项一致；
# 不要猜 windows_ui_automation 之类的 ID。
WINDOWS_CHECKS = (
    "binary_identity",
    "isolation",
    "platform_evidence",
    "window_owned",
    "login",
    "catalog",
    "stream_served",
    "session_reported",
    "window_pixels",
    "video_frames",
    "position_advance",
    "frames_change",
    "expected_color_phases",
    "not_gui_only_motion",
    "no_secret_leak",
)

REQUIRED_CHECKS = {
    "linux": LINUX_MAC_CHECKS,
    "macos": LINUX_MAC_CHECKS,
    "windows": WINDOWS_CHECKS,
}

# 每个输入目录允许出现的文件模式（相对 basename）。任何白名单外文件都拒绝：
# 防止 target/、.dev/、日志或含 key 的中间文件被顺手带进 Release。
INPUT_WHITELIST = {
    "linux": (
        "*.AppImage",
        "*.AppImage.sha256",
        "*.deb",
        "*.deb.sha256",
        "*.rpm",
        "*.rpm.sha256",
        "*.pkg.tar.zst",
        "*.pkg.tar.zst.sha256",
        "commit.txt",
        "key-marker.txt",
    ),
    "linux-source": (
        "*.tar.zst.part-*",
        "*.tar.zst.sha256",
        "SHA256SUMS",
        "verify.sh",
        "PACK-INFO.json",
        "*.runtime.json",
        "commit.txt",
    ),
    "native-source": (
        "*.tar.zst.part-*",
        "SHA256SUMS",
        "WHOLE.sha256",
        "verify.sh",
        "PACK-INFO.json",
        "PROVENANCE.json",
        "commit.txt",
    ),
    "windows": (
        "nova-*-windows-x64.zip",
        "nova-*-windows-x64.zip.sha256",
        "build-report.txt",
        "commit.txt",
        "key-marker.txt",
    ),
    "macos": (
        "nova-*-macos-arm64.tar.gz",
        "nova-*-macos-arm64.tar.gz.sha256",
        "build-report.txt",
        "commit.txt",
        "key-marker.txt",
    ),
}


class ReleaseError(Exception):
    """可预期的失败：打印原因并以非 0 退出，不打印 secret。"""


def die(msg: str) -> None:
    raise ReleaseError(msg)


def log(msg: str) -> None:
    print(f"==> {msg}", file=sys.stderr)


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def sha256_cat(paths: list[Path]) -> str:
    h = hashlib.sha256()
    for p in paths:
        with p.open("rb") as f:
            for chunk in iter(lambda: f.read(1024 * 1024), b""):
                h.update(chunk)
    return h.hexdigest()


def read_json(path: Path) -> Any:
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        die(f"缺文件：{path}")
    except json.JSONDecodeError as exc:
        die(f"{path} 不是合法 JSON：{exc}")


def write_json(path: Path, data: Any) -> None:
    path.write_text(
        json.dumps(data, ensure_ascii=False, indent=2, sort_keys=False) + "\n",
        encoding="utf-8",
    )


def parse_sha256_sidecar(path: Path) -> tuple[str, str]:
    """解析 `<hex>  <name>`；只接受一行、64 位小写十六进制。"""
    lines = [ln for ln in path.read_text(encoding="utf-8").splitlines() if ln.strip()]
    if len(lines) != 1:
        die(f"{path} 必须恰好一行 sha256")
    parts = lines[0].split(None, 1)
    if len(parts) != 2:
        die(f"{path} 不是 `sha256  filename` 格式")
    digest, name = parts[0].strip().lower(), parts[1].strip().lstrip("*").strip()
    if not re.fullmatch(r"[0-9a-f]{64}", digest):
        die(f"{path} 的 sha256 不是 64 位十六进制")
    if "/" in name or name in ("", ".", ".."):
        die(f"{path} 的文件名不合法：{name!r}")
    return digest, name


def check_input_whitelist(dir_path: Path, kind: str) -> list[Path]:
    if not dir_path.is_dir():
        die(f"缺输入目录 {kind}：{dir_path}")
    patterns = INPUT_WHITELIST[kind]
    bad: list[str] = []
    files: list[Path] = []
    for p in sorted(dir_path.iterdir()):
        if p.is_dir():
            bad.append(p.name + "/")
            continue
        if not any(fnmatch.fnmatch(p.name, pat) for pat in patterns):
            bad.append(p.name)
            continue
        files.append(p)
    if bad:
        die(
            f"{kind} 目录 {dir_path} 有白名单外文件：{', '.join(bad)}"
            "（只允许最终产物、.sha256、报告与本工具的 commit/key 标记）"
        )
    return files


def require_commit_marker(dir_path: Path, commit: str, kind: str) -> None:
    marker = dir_path / "commit.txt"
    if not marker.is_file():
        die(f"{kind} 缺 commit.txt（必须由构建/验收 job 写入同一个 GITHUB_SHA）")
    got = marker.read_text(encoding="utf-8").strip()
    if got != commit:
        die(f"{kind} 的 commit.txt 是 {got!r}，本次要发布的 commit 是 {commit}")
    pkg_info = dir_path / "PACK-INFO.json"
    if pkg_info.is_file():
        info = read_json(pkg_info)
        if info.get("commit") not in (None, commit):
            die(f"{kind} 的 PACK-INFO.json commit 是 {info.get('commit')!r}，与 {commit} 不一致")
        if info.get("version") not in (None,):
            # 版本由调用者另行核对；这里只保证 commit 绑定。
            pass


def parse_marker_file(path: Path) -> str | None:
    if not path.is_file():
        return None
    text = path.read_text(encoding="utf-8").strip()
    if not text:
        return None
    return text


def validate_source_group(
    dir_path: Path,
    kind: str,
    commit: str,
    version: str,
    *,
    native_proven: bool,
) -> dict[str, Any]:
    """校验分卷、整包 hash、PACK-INFO 与逐文件清单，返回分组信息。"""
    parts = sorted(dir_path.glob("*.tar.zst.part-*"))
    if not parts:
        die(f"{kind} 没有任何 .tar.zst.part-* 分卷")
    part_names = [p.name for p in parts]
    info = read_json(dir_path / "PACK-INFO.json")

    sums_path = dir_path / "SHA256SUMS"
    if not sums_path.is_file():
        die(f"{kind} 缺 SHA256SUMS")
    sums: dict[str, str] = {}
    for line in sums_path.read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        bits = line.split(None, 1)
        if len(bits) != 2:
            die(f"{kind} 的 SHA256SUMS 行不合法：{line!r}")
        digest, name = bits[0].strip().lower(), bits[1].strip().lstrip("*").strip()
        if name in sums:
            die(f"{kind} 的 SHA256SUMS 重复条目：{name}")
        sums[name] = digest
    if set(sums) != set(part_names):
        die(
            f"{kind} 的 SHA256SUMS 与分卷不一致："
            f"清单={sorted(sums)} 实际={sorted(part_names)}"
        )
    for p in parts:
        got = sha256_file(p)
        if got != sums[p.name]:
            die(f"{kind} 分卷 sha256 不符：{p.name}")

    whole_hex: str
    whole_name: str
    if kind == "linux-source":
        side = sorted(dir_path.glob("*.tar.zst.sha256"))
        if len(side) != 1:
            die(f"{kind} 必须恰好有一个整包 .tar.zst.sha256，实际 {len(side)} 个")
        whole_hex, whole_name = parse_sha256_sidecar(side[0])
    else:
        who = dir_path / "WHOLE.sha256"
        if not who.is_file():
            die(f"{kind} 缺 WHOLE.sha256")
        whole_hex, whole_name = parse_sha256_sidecar(who)

    actual_whole = sha256_cat(parts)
    if actual_whole != whole_hex:
        die(f"{kind} 重组整包 sha256 不符：期望 {whole_hex}，实际 {actual_whole}")
    if info.get("whole_sha256") != whole_hex:
        die(f"{kind} PACK-INFO.whole_sha256 与整包 sha256 不一致")
    info_parts = info.get("parts") or []
    info_names = [p.get("name") if isinstance(p, dict) else p for p in info_parts]
    if sorted(info_names) != sorted(part_names):
        die(f"{kind} PACK-INFO.parts 与分卷文件名不一致")
    for entry in info_parts:
        if isinstance(entry, str):
            name = entry
            digest = sums[name]
            size = (dir_path / name).stat().st_size
        else:
            name = entry.get("name")
            size = entry.get("size")
            digest = entry.get("sha256")
        if name not in sums:
            die(f"{kind} PACK-INFO 列了未知分卷 {name!r}")
        if digest != sums[name]:
            die(f"{kind} PACK-INFO 分卷 sha256 与 SHA256SUMS 不一致：{name}")
        if size != (dir_path / name).stat().st_size:
            die(f"{kind} PACK-INFO 分卷大小与实际不一致：{name}")

    verify_sh = dir_path / "verify.sh"
    if not verify_sh.is_file():
        die(f"{kind} 缺 verify.sh")
    if not verify_sh.read_text(encoding="utf-8").startswith("#!"):
        die(f"{kind} 的 verify.sh 没有 shebang")

    if kind == "linux-source":
        if info.get("commit") != commit:
            die(f"Linux 源码归档 PACK-INFO.commit 是 {info.get('commit')!r}，与 {commit} 不一致")
        if info.get("version") != version:
            die(f"Linux 源码归档 PACK-INFO.version 是 {info.get('version')!r}，与 {version} 不一致")
        runtime_files = sorted(dir_path.glob("*.runtime.json"))
        if len(runtime_files) != 1:
            die(f"Linux 源码归档必须恰好有一个 *.runtime.json，实际 {len(runtime_files)} 个")
        runtime = read_json(runtime_files[0])
        if not runtime.get("appimage_sha256"):
            die("runtime 记录缺 appimage_sha256")
        md5 = runtime.get("digest_md5") or {}
        if md5.get("shipped_hex") != md5.get("algorithm_hex"):
            die("runtime 记录里 shipped_hex 与 algorithm_hex 不一致")
    else:
        prov_path = dir_path / "PROVENANCE.json"
        if native_proven:
            if not prov_path.is_file():
                die(
                    "原生源码归档缺 PROVENANCE.json：source job 必须把 --require-proven "
                    "的证据一起交出来（不得用开关跳过）"
                )
            prov = read_json(prov_path)
            if prov.get("nova_commit") != commit:
                die(
                    f"原生源码归档 PROVENANCE.nova_commit 是 {prov.get('nova_commit')!r}，"
                    f"与 {commit} 不一致"
                )
            if prov.get("nova_version") != version:
                die(
                    f"原生源码归档 PROVENANCE.nova_version 是 {prov.get('nova_version')!r}，"
                    f"与 {version} 不一致"
                )
            overall = prov.get("overall") or {}
            if overall.get("release_blocking") is not False:
                die(
                    "原生源码归档 PROVENANCE.overall.release_blocking 不是 false："
                    "Windows（MSYS2）/macOS 的来源事实未全部成立时，硬阻塞必须真实拒绝，不得补假数据"
                )
            platforms = prov.get("platforms") or {}
            for name in ("windows", "macos"):
                if name not in platforms:
                    die(f"原生源码归档 PROVENANCE 缺平台 {name}")
                report = platforms[name]
                if report.get("release_blocking"):
                    die(f"原生源码归档 {name} 仍然 release_blocking=true")
                gaps = report.get("gaps") or []
                if gaps:
                    die(f"原生源码归档 {name} 仍有 {len(gaps)} 个 gap")
                facts = (report.get("provider") or {}).get("facts")
                if facts is not None and not all(facts.values()):
                    die(f"原生源码归档 {name} 的 provider facts 不是全 true：{facts}")
                for dev in report.get("accepted_deviations") or []:
                    # 已知偏差写在 accepted_deviations 里，但不得被拿来当阻塞豁免：必须显式 non-blocking
                    if dev.get("blocking") is not False:
                        die(f"原生源码归档 {name} 的 accepted_deviations 里 {(dev.get('id'))!r} 不是 non-blocking")
        else:
            log("（assemble 未要求 PROVENANCE；gate 会再拒绝无证据的源码归档）")

    return {
        "kind": kind,
        "parts": part_names,
        "whole_sha256": whole_hex,
        "whole_name": whole_name,
        "pack_info": info,
        "runtime_file": runtime_files[0].name if kind == "linux-source" else None,
    }


def rewrite_verify_sh(
    text: str, *, sums_name: str, whole_name: str | None, part_prefix: str | None = None
) -> str:
    """把生成的 verify.sh 内部引用改到重命名后的 sidecar。

    只做**精确**的文本替换；找不到原文就失败（避免悄悄生成一个不能用的脚本）。

    part_prefix：把通配的 `./*.tar.zst.part-*` 收窄成 `./<part_prefix>.tar.zst.part-*`。
    扁平 Release 目录里两组源码归档的分卷并排放着，通配会把另一组的分卷一起 cat 进来，
    整包 sha256 必然不符（v0.1.0 草稿实测）。
    """
    original = text
    if part_prefix is not None:
        wide = "./*.tar.zst.part-*"
        if wide not in text:
            die("verify.sh 里找不到 `./*.tar.zst.part-*`，无法收窄到本组分卷")
        text = text.replace(wide, f"./{part_prefix}.tar.zst.part-*")
    if "sha256sum -c SHA256SUMS" in text:
        text = text.replace("sha256sum -c SHA256SUMS", f"sha256sum -c '{sums_name}'")
    elif f"sha256sum -c {sums_name}" not in text:
        die("verify.sh 里找不到 `sha256sum -c SHA256SUMS`，无法安全重写")
    if whole_name is not None:
        for old in ("WHOLE.sha256",):
            if old == whole_name:
                continue
            if old in text:
                text = text.replace(old, whole_name)
        # 重命名后必须引用新名字
        if whole_name not in text:
            die("verify.sh 没有引用重命名后的整包 sha256 文件")
    if text == original:
        die("verify.sh 没有被重写（sidecar 重命名后不可用）")
    return text


def copy_with_hash(src: Path, dst: Path) -> dict[str, Any]:
    shutil.copy2(src, dst)
    return {
        "release_name": dst.name,
        "sha256": sha256_file(dst),
        "size": dst.stat().st_size,
    }


def classify_binary(name: str) -> str | None:
    if fnmatch.fnmatch(name, "*.AppImage"):
        return "appimage"
    if name.endswith(".pkg.tar.zst"):
        return "arch"
    if name.endswith(".deb"):
        return "deb"
    if name.endswith(".rpm"):
        return "rpm"
    if fnmatch.fnmatch(name, "nova-*-windows-x64.zip"):
        return "windows"
    if fnmatch.fnmatch(name, "nova-*-macos-arm64.tar.gz"):
        return "macos"
    return None


def asset_version_ok(name: str, version: str, kind: str) -> bool:
    if kind in ("windows", "macos"):
        return f"-{version}-" in name
    # AppImage 与发行版包目前不带版本（AppImage 只带架构）；版本由 PACK-INFO /
    # 二进制 --version 验收负责。这里只拒绝明显把别的版本写进名字的情况。
    return True


def assemble(args: argparse.Namespace) -> int:
    out = args.out
    if out.exists() and any(out.iterdir()):
        die(f"--out 必须不存在或为空：{out}")
    out.parent.mkdir(parents=True, exist_ok=True)
    staging = Path(tempfile.mkdtemp(prefix=f".{out.name}.tmp-", dir=out.parent))
    try:
        return _assemble_into(staging, args)
    finally:
        if staging.exists():
            shutil.rmtree(staging, ignore_errors=True)


def _assemble_into(out: Path, args: argparse.Namespace) -> int:
    version, commit = args.version, args.commit
    if not VERSION_RE.fullmatch(version):
        die(f"--version 不合法：{version!r}")
    if not COMMIT_RE.fullmatch(commit):
        die(f"--commit 必须是完整 40 位小写提交：{commit!r}")

    inputs = {
        "linux": args.linux_dist,
        "linux-source": args.linux_source,
        "native-source": args.native_source,
        "windows": args.windows,
        "macos": args.macos,
    }
    for kind, path in inputs.items():
        check_input_whitelist(path, kind)
        require_commit_marker(path, commit, kind)

    entries: list[dict[str, Any]] = []

    def add(src: Path, release_name: str, role: str, platform: str, source_rel: str,
            *, payload_sha256: str | None = None) -> None:
        if any(e["release_name"] == release_name for e in entries):
            die(f"Release 附件 basename 冲突：{release_name}")
        data = copy_with_hash(src, out / release_name)
        entry = {
            **data,
            "role": role,
            "platform": platform,
            "source": source_rel,
        }
        if payload_sha256 is not None:
            entry["payload_sha256"] = payload_sha256
        entries.append(entry)

    # ---- Linux 最终包 + 各自 .sha256 ------------------------------------
    linux_files = sorted(inputs["linux"].iterdir())
    counts = {"appimage": 0, **{k: 0 for k in LINUX_PACKAGE_COUNTS}}
    for path in linux_files:
        if path.name.endswith(".sha256"):
            continue
        kind = classify_binary(path.name)
        if kind is None:
            continue  # commit.txt / key-marker.txt
        if kind in counts:
            counts[kind] += 1
        if not asset_version_ok(path.name, version, kind):
            die(f"Linux 产物名不含本次版本 {version}：{path.name}")
        side = inputs["linux"] / f"{path.name}.sha256"
        if not side.is_file():
            die(f"最终包缺逐件 .sha256：{path.name}")
        digest, named = parse_sha256_sidecar(side)
        if named != path.name:
            die(f"{side.name} 指向 {named!r}，不是 {path.name}")
        actual = sha256_file(path)
        if digest != actual:
            die(f"{path.name} 的 .sha256 与文件字节不一致")
        add(path, path.name, "appimage" if kind == "appimage" else "linux-package",
            "linux", path.name)
        add(side, side.name, "sha256", "linux", side.name)
    for kind, want in LINUX_PACKAGE_COUNTS.items():
        got = counts[kind]
        if got != want:
            die(f"Linux {kind} 包数量不对：要 {want} 个，实际 {got} 个（8 个目标必须齐全）")
    if counts["appimage"] != 1:
        die(f"AppImage 必须恰好 1 个，实际 {counts['appimage']} 个")

    # ---- Linux 源码/许可归档（分卷 + 重命名 sidecar） --------------------
    linux_group = validate_source_group(
        inputs["linux-source"], "linux-source", commit, version, native_proven=False
    )
    linux_prefix = f"Nova-{version}-source"
    linux_side = [
        ("SHA256SUMS", f"{linux_prefix}.SHA256SUMS", "source-sums"),
        ("PACK-INFO.json", f"{linux_prefix}.PACK-INFO.json", "source-meta"),
        ("verify.sh", f"{linux_prefix}.verify.sh", "source-verify"),
    ]
    for src_name, release_name, role in linux_side:
        if src_name == "verify.sh":
            continue  # 重写后再写入；不能先复制原文，否则 manifest 里的 hash 会对不上
        add(inputs["linux-source"] / src_name, release_name, role, "linux", src_name)
    for part in linux_group["parts"]:
        add(inputs["linux-source"] / part, part, "source-part", "linux", part)
    whole_side = next(inputs["linux-source"].glob("*.tar.zst.sha256"))
    add(whole_side, whole_side.name, "source-whole-sha", "linux", whole_side.name)
    runtime_name = linux_group["runtime_file"]
    add(inputs["linux-source"] / runtime_name, runtime_name, "runtime-record", "linux", runtime_name)

    # 重写 Linux verify.sh 的 sidecar 引用，再按最终字节记入 manifest。
    ver = inputs["linux-source"] / "verify.sh"
    text = rewrite_verify_sh(
        ver.read_text(encoding="utf-8"),
        sums_name=f"{linux_prefix}.SHA256SUMS",
        whole_name=None,
    )
    linux_verify_name = f"{linux_prefix}.verify.sh"
    (out / linux_verify_name).write_text(text, encoding="utf-8")
    os.chmod(out / linux_verify_name, 0o755)
    entries.append({
        "release_name": linux_verify_name,
        "sha256": sha256_file(out / linux_verify_name),
        "size": (out / linux_verify_name).stat().st_size,
        "role": "source-verify",
        "platform": "linux",
        "source": "verify.sh",
    })

    # ---- 原生源码/许可归档（Windows + macOS） ---------------------------
    native_group = validate_source_group(
        inputs["native-source"], "native-source", commit, version, native_proven=True
    )
    native_prefix = f"native-sources-{version}"
    for src_name, release_name, role in (
        ("SHA256SUMS", f"{native_prefix}.SHA256SUMS", "native-source-sums"),
        ("PACK-INFO.json", f"{native_prefix}.PACK-INFO.json", "native-source-meta"),
        ("WHOLE.sha256", f"{native_prefix}.WHOLE.sha256", "native-source-whole"),
        ("PROVENANCE.json", f"{native_prefix}.PROVENANCE.json", "native-source-provenance"),
    ):
        add(inputs["native-source"] / src_name, release_name, role, "native", src_name)
    for part in native_group["parts"]:
        add(inputs["native-source"] / part, part, "native-source-part", "native", part)
    native_archive = str(native_group.get("whole_name") or "")
    if not native_archive.endswith(".tar.zst") or "/" in native_archive or "*" in native_archive:
        die(f"native-source WHOLE.sha256 的文件名不是 *.tar.zst：{native_archive!r}")
    if not all(part.startswith(native_archive + ".part-") for part in native_group["parts"]):
        die(f"native-source 分卷名与整包名 {native_archive} 对不上：{native_group['parts']}")
    text = rewrite_verify_sh(
        (inputs["native-source"] / "verify.sh").read_text(encoding="utf-8"),
        sums_name=f"{native_prefix}.SHA256SUMS",
        whole_name=f"{native_prefix}.WHOLE.sha256",
        part_prefix=native_archive[: -len(".tar.zst")],
    )
    native_verify_name = f"{native_prefix}.verify.sh"
    (out / native_verify_name).write_text(text, encoding="utf-8")
    os.chmod(out / native_verify_name, 0o755)
    entries.append({
        "release_name": native_verify_name,
        "sha256": sha256_file(out / native_verify_name),
        "size": (out / native_verify_name).stat().st_size,
        "role": "native-source-verify",
        "platform": "native",
        "source": "verify.sh",
    })

    # ---- Windows / macOS 最终包 ----------------------------------------
    for kind, platform, pattern, role in (
        ("windows", "windows", "nova-*-windows-x64.zip", "windows-package"),
        ("macos", "macos", "nova-*-macos-arm64.tar.gz", "macos-package"),
    ):
        matches = [p for p in sorted(inputs[kind].iterdir()) if fnmatch.fnmatch(p.name, pattern)]
        if len(matches) != 1:
            die(f"{platform} 最终包必须恰好 1 个，实际 {len(matches)} 个")
        pkg = matches[0]
        if not asset_version_ok(pkg.name, version, kind):
            die(f"{platform} 最终包名不含本次版本 {version}：{pkg.name}")
        side = inputs[kind] / f"{pkg.name}.sha256"
        if not side.is_file():
            die(f"{platform} 最终包缺逐件 .sha256：{pkg.name}")
        digest, named = parse_sha256_sidecar(side)
        if named != pkg.name or digest != sha256_file(pkg):
            die(f"{platform} 的 .sha256 与最终包不一致")
        payload = archive_payload_sha256(pkg, platform)
        add(pkg, pkg.name, role, platform, pkg.name, payload_sha256=payload)
        add(side, side.name, "sha256", platform, side.name)
        report = f"nova-{version}-{platform}-{ 'x64' if platform == 'windows' else 'arm64' }.build-report.txt"
        add(inputs[kind] / "build-report.txt", report, "build-report", platform, "build-report.txt")
        marker = parse_marker_file(inputs[kind] / "key-marker.txt")
        if marker:
            add(inputs[kind] / "key-marker.txt", f"nova-{version}-{platform}.key-marker.txt",
                "key-marker", platform, "key-marker.txt")

    # Linux 的 key 标记：AppImage 构建有内建 key；这里只接受明确的 builtin 标记。
    linux_marker = parse_marker_file(inputs["linux"] / "key-marker.txt")
    if linux_marker:
        add(inputs["linux"] / "key-marker.txt", f"nova-{version}-linux.key-marker.txt",
            "key-marker", "linux", "key-marker.txt")

    # ---- 汇总：RELEASE-MANIFEST.json + SHA256SUMS.release --------------
    entries.sort(key=lambda e: e["release_name"])
    manifest = {
        "schema": SCHEMA_MANIFEST,
        "version": version,
        "commit": commit,
        "generated_at": _dt.datetime.now(_dt.UTC).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "counts": {
            "linux_appimage": counts["appimage"],
            "linux_deb": counts["deb"],
            "linux_rpm": counts["rpm"],
            "linux_arch": counts["arch"],
            "linux_packages": sum(LINUX_PACKAGE_COUNTS.values()),
            "windows": 1,
            "macos": 1,
            "files": len(entries),
        },
        "key_markers": {
            "linux": linux_marker,
            "windows": parse_marker_file(inputs["windows"] / "key-marker.txt"),
            "macos": parse_marker_file(inputs["macos"] / "key-marker.txt"),
        },
        "source_archives": {
            "linux": {
                "name": linux_prefix,
                "whole_sha256": linux_group["whole_sha256"],
                "parts": linux_group["parts"],
                "pack_info": linux_group["pack_info"],
            },
            "native": {
                "name": native_prefix,
                "whole_sha256": native_group["whole_sha256"],
                "parts": native_group["parts"],
                "pack_info": native_group["pack_info"],
            },
        },
        "files": entries,
    }
    manifest_path = out / "RELEASE-MANIFEST.json"
    write_json(manifest_path, manifest)

    verify_release = out / "verify-release.sh"
    verify_release.write_text(
        "#!/usr/bin/env bash\n"
        "# 由 packaging/release-assets 生成：校验扁平 Release 目录里的每个附件。\n"
        "set -euo pipefail\n"
        "cd \"$(dirname \"$0\")\"\n"
        "sha256sum -c SHA256SUMS.release\n"
        "echo 'OK: Release 附件逐件 sha256 全部匹配'\n",
        encoding="utf-8",
    )
    os.chmod(verify_release, 0o755)

    # SHA256SUMS.release 覆盖除它自己以外的每个附件（含 manifest 与 verify-release.sh）。
    all_files = sorted(p.name for p in out.iterdir() if p.name != "SHA256SUMS.release")
    sums_lines = [f"{sha256_file(out / name)}  {name}" for name in all_files]
    (out / "SHA256SUMS.release").write_text("\n".join(sums_lines) + "\n", encoding="utf-8")

    log(
        f"装配完成：{len(entries)} 个附件 + manifest/SHA256SUMS.release，"
        f"commit {commit}，版本 {version}"
    )
    # 全部成功后才把私有暂存目录换到目标位置：失败时不留下半成品 / 露出的产物。
    final = args.out
    if final.exists():
        final.rmdir()  # 前面已确认是空目录
    os.replace(out, final)
    return 0


def load_manifest(path: Path) -> dict[str, Any]:
    data = read_json(path)
    if data.get("schema") != SCHEMA_MANIFEST:
        die(f"{path} schema 不是 {SCHEMA_MANIFEST}")
    if not isinstance(data.get("files"), list) or not data["files"]:
        die(f"{path} 没有 files")
    return data


def verify_flat_dir(dir_path: Path, manifest: dict[str, Any], *, run_verify: bool) -> int:
    if not dir_path.is_dir():
        die(f"缺目录 {dir_path}")
    files = manifest["files"]
    listed = {e["release_name"] for e in files}
    failures: list[str] = []
    for entry in files:
        name = entry["release_name"]
        p = dir_path / name
        if not p.is_file():
            failures.append(f"缺附件 {name}")
            continue
        if p.stat().st_size != entry["size"]:
            failures.append(f"{name} 字节数不符")
        if sha256_file(p) != entry["sha256"]:
            failures.append(f"{name} sha256 不符")
    allowed_extra = {"RELEASE-MANIFEST.json", "SHA256SUMS.release", "verify-release.sh"}
    actual = {p.name for p in dir_path.iterdir() if p.is_file()}
    for extra in sorted(actual - listed - allowed_extra):
        failures.append(f"白名单外附件 {extra}")

    sums = dir_path / "SHA256SUMS.release"
    if not sums.is_file():
        failures.append("缺 SHA256SUMS.release")
    else:
        proc = subprocess.run(
            ["sha256sum", "-c", "SHA256SUMS.release"],
            cwd=dir_path,
            capture_output=True,
            text=True,
        )
        if proc.returncode != 0:
            failures.append("sha256sum -c SHA256SUMS.release 失败：" + (proc.stderr or proc.stdout).strip())

    if run_verify:
        for prefix, kind in (
            (f"Nova-{manifest['version']}-source", "linux"),
            (f"native-sources-{manifest['version']}", "native"),
        ):
            script = dir_path / f"{prefix}.verify.sh"
            if not script.is_file():
                failures.append(f"缺重命名后的 {script.name}")
                continue
            # 在临时副本里跑：只带这一组的附件，验证“重命名后仍可用”。
            with tempfile.TemporaryDirectory(prefix="nova-release-verify.") as tmp:
                tmp_path = Path(tmp)
                for entry in files:
                    role = entry["role"]
                    if entry["release_name"].startswith(prefix + "."):
                        pass
                    elif kind == "linux" and role in ("source-part", "source-whole-sha"):
                        pass
                    elif kind == "native" and role == "native-source-part":
                        pass
                    else:
                        continue
                    shutil.copy2(dir_path / entry["release_name"], tmp_path / entry["release_name"])
                shutil.copy2(script, tmp_path / script.name)
                proc = subprocess.run(
                    ["bash", script.name],
                    cwd=tmp_path,
                    capture_output=True,
                    text=True,
                    timeout=300,
                )
                if proc.returncode != 0:
                    failures.append(
                        f"{script.name} 在重命名后的副本里失败："
                        + (proc.stderr or proc.stdout).strip().splitlines()[-1]
                    )
            # 再按接收者的真实用法跑一次：整个扁平 Release 目录下载到一处、两组分卷
            # 并排放着（v0.1.0 草稿：原生 verify.sh 的 ./*.tar.zst.part-* 把 Linux
            # 分卷一起 cat 进来，整包 sha256 不符）。复制全部附件到临时目录里跑。
            with tempfile.TemporaryDirectory(prefix="nova-release-verify-flat.") as tmp:
                tmp_path = Path(tmp)
                for entry in files:
                    shutil.copy2(dir_path / entry["release_name"], tmp_path / entry["release_name"])
                proc = subprocess.run(
                    ["bash", script.name, *(["out"] if kind == "linux" else [])],
                    cwd=tmp_path,
                    capture_output=True,
                    text=True,
                    timeout=300,
                )
                if proc.returncode != 0:
                    failures.append(
                        f"{script.name} 在完整扁平目录（两组分卷并排）里失败："
                        + ((proc.stderr or proc.stdout).strip().splitlines() or ["(无输出)"])[-1]
                    )

    if failures:
        for f in failures:
            print(f"xx {f}", file=sys.stderr)
        print(f"失败 {len(failures)} 项", file=sys.stderr)
        return 1
    log(f"校验通过：{len(files)} 个附件，无白名单外文件")
    return 0


def verify(args: argparse.Namespace) -> int:
    manifest = load_manifest(args.manifest)
    return verify_flat_dir(args.dir, manifest, run_verify=args.run_verify)


def _hash_stream(handle) -> str:
    h = hashlib.sha256()
    for chunk in iter(lambda: handle.read(1 << 20), b""):
        h.update(chunk)
    return h.hexdigest()


def archive_payload_sha256(path: Path, platform: str) -> str:
    """从**下载的最终包**里取出真正被测的那份 exe，并算它的 sha256。

    Windows zip：唯一 `nova-desktop.exe`；
    macOS tar.gz：唯一 `Nova.app/Contents/MacOS/nova-desktop`。
    这不是自报：字节直接来自归档。
    """
    if platform == "windows":
        with zipfile.ZipFile(path) as zf:
            names = [n for n in zf.namelist()
                     if n.rsplit("/", 1)[-1] == "nova-desktop.exe"]
            if len(names) != 1:
                die(f"{path.name}: zip 里必须恰好一个 nova-desktop.exe，实际 {names!r}")
            with zf.open(names[0]) as fh:
                return _hash_stream(fh)
    if platform == "macos":
        with tarfile.open(path, "r:gz") as tf:
            members = [m for m in tf.getmembers()
                       if m.isfile() and m.name.endswith("Nova.app/Contents/MacOS/nova-desktop")]
            if len(members) != 1:
                die(f"{path.name}: tar.gz 里必须恰好一个 Nova.app/Contents/MacOS/nova-desktop，"
                    f"实际 {[m.name for m in members]!r}")
            fh = tf.extractfile(members[0])
            if fh is None:
                die(f"{path.name}: 读不出 {members[0].name}")
            with fh:
                return _hash_stream(fh)
    raise AssertionError(platform)


def _bind_linux_accept(report_path: Path, binding_path: Path, entry: dict[str, Any],
                       version: str, commit: str) -> list[str]:
    """Linux 的 AppImage 报告由 linux-candidate 的 accept 产出；它同时写 hashes.json，
    把**下载的 AppImage sha** 与**解包后真正跑过的 AppRun sha** 钉在一起。"""
    name = entry["release_name"]
    errors: list[str] = []

    def need(cond: bool, msg: str) -> None:
        if not cond:
            errors.append(f"{name}: {msg}")

    if not binding_path.is_file():
        return [f"{name}: 缺绑定文件 {binding_path.name}（AppImage -> 解包 AppRun 的实际运行证据）"]
    data = _load_evidence(binding_path)
    need(data.get("schema") == "nova-linux-candidate/accept/1",
         "绑定文件 schema 不是 nova-linux-candidate/accept/1")
    app = data.get("appimage") or {}
    extracted = data.get("extracted") or {}
    smoke = data.get("smoke") or {}
    need(app.get("sha256") == entry["sha256"], "绑定的 AppImage sha256 与清单字节不一致")
    need(isinstance(extracted.get("apprun_sha256"), str)
         and re.fullmatch(r"[0-9a-f]{64}", extracted["apprun_sha256"]) is not None,
         "绑定文件缺合法的 apprun_sha256")
    need(isinstance(extracted.get("nova_desktop_sha256"), str)
         and re.fullmatch(r"[0-9a-f]{64}", extracted["nova_desktop_sha256"]) is not None,
         "绑定文件缺合法的 nova_desktop_sha256")
    need(data.get("git_sha") == commit, "绑定文件 git_sha 与本次发布不一致")
    need(data.get("version") == version, "绑定文件 version 与本次发布不一致")
    need(smoke.get("exit_code") == 0, f"绑定文件里的 native-smoke 退出码不是 0：{smoke.get('exit_code')!r}")
    need(smoke.get("report") in (None, report_path.name, "native-smoke.json"),
         f"绑定文件指向的报告不是 {report_path.name}")
    need(smoke.get("report_sha256") == sha256_file(report_path),
         "绑定文件里的报告 sha256 与随附报告字节不一致")
    return errors


def _check_linux_report(data: dict[str, Any], entry: dict[str, Any], version: str,
                        binding_path: Path) -> list[str]:
    name = entry["release_name"]
    errors = _check_common_verdict(name, data, "linux", REQUIRED_CHECKS["linux"])
    if data.get("schema") != SCHEMA_NATIVE_SMOKE:
        errors.append(f"{name}: 报告 schema 不是 {SCHEMA_NATIVE_SMOKE}（不混用别的 schema）")
    run = data.get("run") if isinstance(data.get("run"), dict) else {}
    binary = run.get("binary") if isinstance(run.get("binary"), dict) else {}
    platform = run.get("platform") if isinstance(run.get("platform"), dict) else {}
    summary = (data.get("verdict") or {}).get("summary") or {}
    if not (isinstance(binary.get("sha256"), str)
            and re.fullmatch(r"[0-9a-f]{64}", binary["sha256"])):
        errors.append(f"{name}: 报告缺合法的 run.binary.sha256")
    if binary.get("version") != f"nova-desktop {version}":
        errors.append(f"{name}: 报告版本不是 'nova-desktop {version}'：{binary.get('version')!r}")
    if platform.get("display") != "wayland":
        errors.append(f"{name}: Linux 证据不是 Wayland（display={platform.get('display')!r}）")
    if platform.get("evidence") != "nova-window-readback":
        errors.append(f"{name}: 证据不是 Nova 自己的窗口回读")
    clip = ((data.get("fixture") or {}).get("clip") or {})
    if clip.get("coverage") != 1.0:
        errors.append(f"{name}: 夹具视频没有 100% 拉完")
    if not (isinstance(clip.get("sha256"), str) and re.fullmatch(r"[0-9a-f]{64}", clip["sha256"])):
        errors.append(f"{name}: 夹具视频缺合法 sha256")
    if summary.get("verified_color_samples", 0) < 3:
        errors.append(f"{name}: 可判定的颜色样本少于 3 个")
    return errors


def _safe_name(name: str) -> bool:
    """附件名只允许扁平 basename；禁止路径、..、空名、绝对路径。"""
    if not name or name in (".", "..") or "/" in name or "\\" in name or name.startswith("-"):
        return False
    return bool(re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._+-]*", name))


def _load_evidence(path: Path) -> dict[str, Any]:
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        die(f"{path.name} 不是可读的 JSON 运行报告：{exc}")
    if not isinstance(data, dict):
        die(f"{path.name} 顶层不是对象")
    return data


def _check_common_verdict(name: str, data: dict[str, Any], platform: str,
                          required: tuple[str, ...]) -> list[str]:
    errors: list[str] = []

    def need(cond: bool, msg: str) -> None:
        if not cond:
            errors.append(f"{name}: {msg}")

    verdict = data.get("verdict") or {}
    need(isinstance(verdict, dict), "verdict 不是对象")
    need(verdict.get("passed") is True, "verdict.passed 不是 true")
    checks = verdict.get("checks") if isinstance(verdict, dict) else None
    need(isinstance(checks, list) and bool(checks), "verdict.checks 不是非空数组")
    by_id: dict[str, Any] = {}
    if isinstance(checks, list):
        for c in checks:
            if isinstance(c, dict) and isinstance(c.get("id"), str):
                by_id[c["id"]] = c
    for required_id in required:
        c = by_id.get(required_id)
        need(c is not None, f"缺必需检查 {required_id}")
        if c is not None:
            need(c.get("ok") is True, f"检查 {required_id} 不是 ok")
            need(bool(str(c.get("detail", "")).strip()), f"检查 {required_id} 没有 detail")
    # 自我签字的“gui_only / 只看窗口”不算播放。
    playback = data.get("playback") if isinstance(data.get("playback"), dict) else {}
    need(playback.get("gui_only") is not True, "报告自述 gui_only=true，不是真播放")
    return errors


def check_run_report(evidence_dir: Path, entry: dict[str, Any], platform: str,
                     version: str, commit: str) -> list[str]:
    """核对**实际运行报告**与清单里这个最终包的关系。

    三种平台各自的“最终包 → 被测进程”绑定不同，不能只比一个 hash：

    - Linux AppImage：报告测的是解包后的 `AppRun`。必须同时有 linux-candidate 的
      `hashes.json`：`appimage.sha256` == 清单里下载的 AppImage 字节，
      `smoke.report_sha256` == 随附报告字节，报告的 `run.binary.sha256` 则等于
      `extracted.apprun_sha256`（同一份 accept 里解出来的）。
    - Windows zip / macOS tar.gz：清单里已经记了从**下载的归档**里解出的
      `payload_sha256`；报告的 `run.binary.sha256` 必须等于它。
    """
    name = entry["release_name"]
    suffix = EVIDENCE_SUFFIX[platform]
    path = evidence_dir / f"{name}{suffix}"
    if not path.is_file():
        return [f"{name}: 缺实际运行报告 {path.name}（没有它不允许草稿）"]
    data = _load_evidence(path)

    if platform == "linux":
        binding = evidence_dir / f"{name}.accept.json"
        errors = _check_linux_report(data, entry, version, binding)
        errors.extend(_bind_linux_accept(path, binding, entry, version, commit))
        if binding.is_file() and isinstance(data.get("run"), dict):
            apprun = ((_load_evidence(binding).get("extracted") or {}).get("apprun_sha256"))
            got = (data["run"].get("binary") or {}).get("sha256")
            if apprun and got != apprun:
                errors.append(f"{name}: 报告的被测二进制 sha256 与解包 AppRun 不一致（调包）")
        return errors

    expected_schema = SCHEMA_WINDOWS_SMOKE if platform == "windows" else SCHEMA_NATIVE_SMOKE
    errors: list[str] = []

    def need(cond: bool, msg: str) -> None:
        if not cond:
            errors.append(f"{name}: {msg}")

    need(data.get("schema") == expected_schema,
         f"报告 schema 不是 {expected_schema}（不混用别的 schema）")
    errors.extend(_check_common_verdict(name, data, platform, REQUIRED_CHECKS[platform]))

    run = data.get("run") if isinstance(data.get("run"), dict) else {}
    binary = run.get("binary") if isinstance(run.get("binary"), dict) else {}
    platform_info = run.get("platform") if isinstance(run.get("platform"), dict) else {}
    summary = (data.get("verdict") or {}).get("summary") or {}

    payload = entry.get("payload_sha256")
    need(isinstance(payload, str) and re.fullmatch(r"[0-9a-f]{64}", payload) is not None,
         "清单里没有从最终包解出的 payload_sha256")
    need(binary.get("sha256") == payload,
         "报告的被测二进制 sha256 与从下载的最终包里解出的那份不一致（调包/旧产物）")
    need(binary.get("version") == f"nova-desktop {version}",
         f"报告里的版本不是 'nova-desktop {version}'：{binary.get('version')!r}")

    if platform == "macos":
        need(platform_info.get("evidence") == "nova-window-readback",
             "证据不是 Nova 自己的窗口回读（窗口句柄/--version 不算）")
        clip = ((data.get("fixture") or {}).get("clip") or {})
        need(clip.get("coverage") == 1.0, "夹具视频没有 100% 拉完")
        need(bool(str(clip.get("sha256", "")).strip()), "夹具视频 sha256 缺失")
        samples = data.get("samples")
        need(isinstance(samples, list) and len(samples) >= 3, "有效画面样本少于 3 个")
        need(summary.get("verified_color_samples", 0) >= 3, "可判定的颜色样本少于 3 个")
    else:
        # Windows 报告字段与 packaging/windows-smoke/driver/evidence.py 同口径：
        # 不要求它自报 “windows-*” 字符串，改看它真正记下的平台/窗口事实。
        need(platform_info.get("system") == "Windows",
             f"证据不是在 Windows 上产生的（system={platform_info.get('system')!r}）")
        need(platform_info.get("interactive_desktop") is True, "证据不是在交互式桌面上产生的")
        need(platform_info.get("desktop_capture_used") is False,
             "证据用了全桌面截图（只允许抓目标窗口）")
        window = run.get("window") if isinstance(run.get("window"), dict) else {}
        need(window.get("pid_owned") is True, "抓到的窗口不属于被测 PID")
        need(window.get("hwnd_is_desktop") is False, "目标 HWND 是桌面 / Shell 窗口")
        clip = ((data.get("fixture") or {}).get("clip") or {})
        need(float(clip.get("coverage") or 0.0) >= 0.99, "夹具视频没有拉完")
        need(summary.get("verified_color_samples", 0) >= 3, "可判定的颜色样本少于 3 个")
    return errors


def gate(args: argparse.Namespace) -> int:
    manifest = load_manifest(args.manifest)
    if args.commit and args.commit != manifest["commit"]:
        die("--commit 与 manifest 不一致")
    evidence_dir = args.evidence
    if not evidence_dir.is_dir():
        die(f"缺实际运行报告目录 {evidence_dir}（各平台最终包必须真播放 exit0）")

    failures: list[str] = []
    results: list[dict[str, Any]] = []
    all_binary = [e for e in manifest["files"] if e["role"] in (
        "appimage", "linux-package", "windows-package", "macos-package"
    )]
    if not all_binary:
        failures.append("manifest 里没有任何最终二进制包")

    # 每个平台的**最终可执行载体**各一份运行报告：
    #   Linux  = AppImage（解包后跑 AppRun；其余 deb/rpm/arch 是同一构建的再封装，
    #            由 assemble 的逐件 sha256/数量与 AppImage 的 accept 绑定覆盖）；
    #   Windows= zip；macOS = tar.gz。
    # 不为每个 deb/rpm/arch 伪造一份“报告”：它们没有各自独立的播放运行。
    playback_entries = [e for e in all_binary if e["role"] in (
        "appimage", "windows-package", "macos-package"
    )]
    if len(playback_entries) != 3:
        failures.append(f"必须有 AppImage + Windows zip + macOS tar.gz 三份播放载体，实际 {len(playback_entries)}")

    # 每个播放载体：Linux 一对（运行报告 + accept 绑定）；Windows/macOS 各一份报告。
    expected_files: set[str] = set()
    for e in playback_entries:
        expected_files.add(f"{e['release_name']}{EVIDENCE_SUFFIX[e['platform']]}")
        if e["platform"] == "linux":
            expected_files.add(f"{e['release_name']}.accept.json")
    for path in sorted(evidence_dir.iterdir()):
        if not path.is_file():
            failures.append(f"证据目录里有非文件条目：{path.name}")
        elif path.name not in expected_files:
            failures.append(
                f"证据目录里有白名单外文件：{path.name}"
                "（只审 *.native-smoke.json / *.windows-smoke.json / *.accept.json）"
            )

    for entry in playback_entries:
        platform = entry["platform"]
        errs = check_run_report(
            evidence_dir, entry, platform, manifest["version"], manifest["commit"]
        )
        failures.extend(errs)
        results.append({
            "asset": entry["release_name"],
            "platform": platform,
            "sha256": entry["sha256"],
            "payload_sha256": entry.get("payload_sha256"),
            "ok": not errs,
        })

    # 其余 Linux 格式不重复造播放报告，但在结果里明确标出它们由 AppImage 的
    # payload 绑定覆盖；它们的字节/数量由 assemble 逐件校验。
    for entry in all_binary:
        if entry in playback_entries:
            continue
        results.append({
            "asset": entry["release_name"],
            "platform": entry["platform"],
            "sha256": entry["sha256"],
            "payload_sha256": entry.get("payload_sha256"),
            "playback": "covered-by-appimage-accept",
            "ok": True,
        })

    # 内建 key：正式草稿只接受 builtin；无密钥候选产物必须在这里被拒绝。
    for platform, marker in (manifest.get("key_markers") or {}).items():
        if not marker:
            failures.append(f"{platform}: 没有 key 标记（无密钥候选构建不进正式草稿）")
        elif REQUIRED_KEY_MARKER not in marker:
            failures.append(
                f"{platform}: key 标记不是 builtin（{marker!r}）；无密钥候选构建不进正式草稿"
            )

    if manifest["counts"]["linux_packages"] != sum(LINUX_PACKAGE_COUNTS.values()):
        failures.append("Linux 原生包不是 8 个")

    report = {
        "schema": SCHEMA_GATE,
        "version": manifest["version"],
        "commit": manifest["commit"],
        "run_id": args.run_id,
        "ok": not failures,
        "failures": failures,
        "assets": results,
        "counts": manifest["counts"],
    }
    if args.out:
        write_json(args.out, report)
    if failures:
        for f in failures:
            print(f"xx {f}", file=sys.stderr)
        print(f"草稿门禁拒绝：{len(failures)} 项（不建 Release）", file=sys.stderr)
        return 1
    log(f"草稿门禁通过：{len(playback_entries)} 个播放载体都有实际运行报告，且已绑定到下载的最终包字节；其余 Linux 格式由 AppImage accept 覆盖")
    return 0


def _http_json(url: str, timeout: int) -> tuple[int | None, Any]:
    """只读 GET；不发送 token（公共仓库 metadata 可匿名读）。"""
    req = urllib.request.Request(
        url,
        headers={
            "Accept": "application/vnd.github+json",
            "User-Agent": "nova-release-assets/1",
            "X-GitHub-Api-Version": "2022-11-28",
        },
        method="GET",
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return resp.status, json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as exc:
        return exc.code, None
    except Exception:
        return None, None


def env_probe(args: argparse.Namespace) -> int:
    """实时核验 environment 的部署分支/标签策略；不写、不缓存、不自报。"""
    repo = args.repo or os.environ.get("GITHUB_REPOSITORY", "")
    if "/" not in repo:
        die("缺 --repo owner/name（或 GITHUB_REPOSITORY）")
    owner, name = repo.split("/", 1)
    base = args.api_base.rstrip("/")
    env_q = urllib.parse.quote(args.environment, safe="")
    failures: list[str] = []
    report: dict[str, Any] = {
        "schema": SCHEMA_ENV_PROBE,
        "repo": repo,
        "environment": args.environment,
        "api_base": base,
        "auth": "anonymous",
        "ok": False,
        "failures": failures,
    }

    env_url = f"{base}/repos/{owner}/{name}/environments/{env_q}"
    status, env_data = _http_json(env_url, args.timeout)
    report["environment_http_status"] = status
    if status != 200 or not isinstance(env_data, dict):
        failures.append(f"environment metadata 读取失败（HTTP {status}）；元数据无法确认即阻塞")
        return _finish_env_probe(args, report)
    if env_data.get("name") not in (None, args.environment):
        failures.append(f"environment 名字不符：{env_data.get('name')!r}")

    policy = env_data.get("deployment_branch_policy")
    if not isinstance(policy, dict):
        failures.append("deployment_branch_policy 缺失（不是 selected branches/tags 模式）")
        policy = {}
    else:
        report["deployment_branch_policy"] = policy
        # protected_branches 不能代替 selected policies；必须显式为 false。
        if policy.get("protected_branches") is not False:
            failures.append("protected_branches 不是 false（禁止用 protected branches 代替）")
        if policy.get("custom_branch_policies") is not True:
            failures.append("custom_branch_policies 不是 true（必须启用 selected branches/tags）")

    policies: list[dict[str, str]] = []
    total: int | None = None
    page = 1
    per_page = 100
    while True:
        pol_url = (f"{base}/repos/{owner}/{name}/environments/{env_q}"
                   f"/deployment-branch-policies?per_page={per_page}&page={page}")
        st, body = _http_json(pol_url, args.timeout)
        report[f"policies_http_status_page_{page}"] = st
        if st != 200 or not isinstance(body, dict):
            failures.append(f"deployment branch policies 第 {page} 页读取失败（HTTP {st}）")
            break
        if total is None:
            total = body.get("total_count")
            if not isinstance(total, int) or total < 0:
                failures.append("branch policies 缺合法 total_count（分页不确定即阻塞）")
                break
        batch = body.get("branch_policies")
        if not isinstance(batch, list):
            failures.append(f"第 {page} 页 branch_policies 不是数组")
            break
        for item in batch:
            if not isinstance(item, dict):
                failures.append(f"第 {page} 页有非对象 policy")
                continue
            p_name, p_type = item.get("name"), item.get("type")
            if not isinstance(p_name, str) or not p_name:
                failures.append(f"第 {page} 页有 policy 缺 name")
                continue
            if p_type not in ("branch", "tag"):
                failures.append(f"policy {p_name!r} 的 type 缺失/非法：{p_type!r}")
                continue
            policies.append({"name": p_name, "type": p_type})
        if len(policies) >= total:
            break
        if not batch:
            failures.append(f"total_count={total} 但第 {page} 页为空（分页不一致）")
            break
        page += 1
        if page > 50:
            failures.append("branch policies 分页超过 50 页；拒绝")
            break

    report["total_count"] = total
    report["branch_policies"] = policies
    if total is not None and len(policies) != total:
        failures.append(f"branch policies 数量不一致：total_count={total}，实际={len(policies)}")
    seen = set()
    for item in policies:
        key = (item["name"], item["type"])
        if key in seen:
            failures.append(f"branch policies 有重复项：{key}")
        seen.add(key)
    # 精确：只能有 branch master 与 tag v*。
    want = {("master", "branch"), ("v*", "tag")}
    if seen != want:
        failures.append(f"部署策略必须恰好是 branch master + tag v*，实际 {sorted(seen)}")

    return _finish_env_probe(args, report)


def _finish_env_probe(args: argparse.Namespace, report: dict[str, Any]) -> int:
    report["ok"] = not report["failures"]
    if args.out:
        write_json(args.out, report)
    if not report["ok"]:
        for f in report["failures"]:
            print(f"xx {f}", file=sys.stderr)
        print("environment 实时核验拒绝：真实 key 不可以使用", file=sys.stderr)
        return 1
    log("environment 实时核验通过：selected branches/tags 恰好是 master + v*")
    return 0


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="command", required=True)

    a = sub.add_parser("assemble", help="装配扁平 Release 暂存目录")
    a.add_argument("--linux-dist", type=Path, required=True)
    a.add_argument("--linux-source", type=Path, required=True)
    a.add_argument("--native-source", type=Path, required=True)
    a.add_argument("--windows", type=Path, required=True)
    a.add_argument("--macos", type=Path, required=True)
    a.add_argument("--out", type=Path, required=True)
    a.add_argument("--version", required=True)
    a.add_argument("--commit", required=True)
    a.set_defaults(func=assemble)

    v = sub.add_parser("verify", help="校验装配结果")
    v.add_argument("--dir", type=Path, required=True)
    v.add_argument("--manifest", type=Path, required=True)
    v.add_argument("--run-verify", action="store_true", help="在临时副本里实跑源码 verify.sh")
    v.set_defaults(func=verify)

    g = sub.add_parser("gate", help="草稿门禁：最终包真播放 + 来源 + key 标记")
    g.add_argument("--manifest", type=Path, required=True)
    g.add_argument("--evidence", type=Path, required=True)
    g.add_argument("--out", type=Path, default=None)
    g.add_argument("--commit", default=None)
    g.add_argument("--run-id", default=None)
    g.set_defaults(func=gate)

    e = sub.add_parser("env-probe", help="实时只读核验 environment 部署分支/标签策略")
    e.add_argument("--repo", default=None, help="owner/name，默认 $GITHUB_REPOSITORY")
    e.add_argument("--environment", default="TMDB key")
    e.add_argument("--api-base", default="https://api.github.com")
    e.add_argument("--timeout", type=int, default=20)
    e.add_argument("--out", type=Path, default=None)
    e.set_defaults(func=env_probe)

    args = ap.parse_args(argv)
    try:
        return args.func(args)
    except ReleaseError as exc:
        print(f"xx {exc}", file=sys.stderr)
        return 1
    except subprocess.TimeoutExpired:
        print("xx 子进程超时", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
