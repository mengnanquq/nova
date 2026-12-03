#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""MSYS2 UCRT64 供应商闭包的**二进制侧**门禁（Windows 包用）。

供应商的取证与锁定归 `packaging/native-sources/windows-provider/`（另一位同事负责）：
本文件**只读**那个目录里的 `provider.lock.json`、只**调用**它的 `fetch.py`，不改它一行。

三个子命令，对应 build.sh 里的三道门：

  lock-gate   pins.lock 记录的 `mpv_provider_lock_sha256` 必须等于 lock 文件字节的
              sha256（防悄悄替换）；同时核对 pins 的 provider / mpv_package / 版本 /
              keyring 指纹与 lock 自述一致。纯本地、零网络，放在平台门之前跑。

  verify      核对 `fetch.py` 的产物。二进制侧只认三件事：
                **包 sha256 + OpenPGP 分离签名 + 每个 DLL 的 sha256** 全部与 lock 一致。
              这三项任一不符就是硬错误。`release_blocking` 里的「候选未接受 / 未请求
              源码归档」属**源码线**，不在这里判；但也只允许那两个（允许清单在
              SOURCE_SIDE_BLOCKING 里逐条写死），任何别的阻塞原因（例如「包签名验证
              失败」「内容 sha256 与 lock 不符」）照样硬失败——绝不把硬错误混进
              「源码侧的 1」里吞掉。

  licenses    从**已验过的** `.pkg.tar.zst` 里抽每个包的许可正文
              （`ucrt64/share/licenses/<pkg>/*`，没有就从 `.PKGINFO` 的 license 字段
              生成说明），并写一份第三方清单（包名 / 版本 / license / 签名指纹 /
              许可正文位置 / 源码获取方式）。

  summary     打印几行 key=value（包数、DLL 数、mpv 包、lock sha256），供 build.sh
              写非敏感报告用。

退出码与 fetch.py 同一个口径：0 通过；2 硬错误（哈希 / 签名 / 闭包 / 缺文件）。

只用标准库；`tarfile` 读 `.pkg.tar.zst` 需要 Python 3.14（3.14 起 tarfile 支持 zstd）。
"""

from __future__ import annotations

import argparse
import hashlib
import json
import sys
import tarfile
from pathlib import Path

# release_blocking 里**允许**出现的（源码线负责去掉的）原因。按前缀匹配：
# 源码线改措辞不会把二进制侧搞红，但「签名失败 / 哈希不符 / 闭包不完整」这类
# 硬错误永远不会落进这几个前缀里，所以不会被误吞。
# 2026-12-03 所有者已接受 MSYS2 方案（lock status=ACCEPTED，schema 3）：build 不带
# --sources 调 fetch.py，唯一合法的源码侧原因就是「未请求源码归档」——对应源码由
# release.yml 的 native-source job 用 --require-proven 单独产出并核验。
# 「候选未接受」不再放行：lock 不是 ACCEPTED 就是硬错误。
SOURCE_SIDE_BLOCKING = ("未请求源码归档",)
LOCK_SCHEMA = 3
ACCEPTED = "ACCEPTED"

LICENSE_PREFIX = "ucrt64/share/licenses/"
NOTICE_NAME = "NO-LICENSE-FILES.txt"


class GateError(Exception):
    """硬错误：调用方必须失败退出（退出码 2）。"""


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def load_json(path: Path, what: str) -> dict:
    if not path.is_file():
        raise GateError(f"缺{what}：{path}")
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (ValueError, UnicodeDecodeError) as error:
        raise GateError(f"{what}读不出来（{path}）：{error}") from error


def read_pins(path: Path) -> dict[str, str]:
    if not path.is_file():
        raise GateError(f"缺 pins 文件：{path}")
    pins: dict[str, str] = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split(None, 1)
        if len(parts) == 2:
            pins[parts[0]] = parts[1].strip()
    return pins


def pin(pins: dict[str, str], key: str) -> str:
    value = pins.get(key, "")
    if not value:
        raise GateError(f"pins 里没有 {key}")
    return value


def case_insensitive_files(directory: Path) -> dict[str, Path]:
    found: dict[str, Path] = {}
    if not directory.is_dir():
        return found
    for entry in directory.iterdir():
        if entry.is_file():
            found.setdefault(entry.name.lower(), entry)
    return found


# --------------------------------------------------------------------- lock-gate


def cmd_lock_gate(args: argparse.Namespace) -> int:
    pins = read_pins(args.pins)
    if not args.lock.is_file():
        raise GateError(
            f"缺供应商 lock：{args.lock}（pins 的 mpv_provider_lock={pin(pins, 'mpv_provider_lock')}）"
        )
    actual = sha256_file(args.lock)
    want = pin(pins, "mpv_provider_lock_sha256")
    if actual != want:
        raise GateError(
            f"{args.lock.name} 的 sha256={actual}，pins 要求 {want}——"
            "不是 pin 里那份 lock，拒绝继续（lock 被改过，或 pin 过期）"
        )
    lock = load_json(args.lock, "供应商 lock")
    if lock.get("schema") != LOCK_SCHEMA:
        raise GateError(f"lock schema 应为 {LOCK_SCHEMA}，实际 {lock.get('schema')!r}")
    candidate = lock.get("candidate") or {}
    if candidate.get("status") != ACCEPTED:
        raise GateError(
            f"lock 的 candidate.status={candidate.get('status')!r}，不是 {ACCEPTED}——"
            "未被接受的供应商不得进发布包"
        )
    provider = pin(pins, "mpv_provider")
    if candidate.get("provider") != provider:
        raise GateError(f"lock 的 provider={candidate.get('provider')!r}，pins 要求 {provider}")
    mpv_package = pin(pins, "mpv_package")
    if candidate.get("mpv_package") != mpv_package:
        raise GateError(
            f"lock 的 mpv_package={candidate.get('mpv_package')!r}，pins 要求 {mpv_package}"
        )
    mpv_version = pin(pins, "mpv_version")
    candidate_version = str(candidate.get("mpv_version") or "")
    if not candidate_version.startswith(mpv_version):
        raise GateError(
            f"lock 的 mpv_version={candidate_version!r} 不以 pins 的 mpv_version={mpv_version} 开头"
        )
    keyring_fp = pin(pins, "mpv_provider_keyring_fingerprint")
    lock_fp = str((candidate.get("keyring") or {}).get("signer_fingerprint") or "")
    if lock_fp and lock_fp != keyring_fp:
        raise GateError(
            f"lock 的 keyring 指纹={lock_fp}，pins 要求 {keyring_fp}——验签信任根被换过，拒绝继续"
        )
    packages = (lock.get("closure") or {}).get("packages") or []
    dlls = (lock.get("closure") or {}).get("dlls") or []
    if not packages or not dlls:
        raise GateError("lock 的 closure.packages / closure.dlls 为空")
    print(
        f"OK lock-gate：{mpv_package}（{candidate_version}），"
        f"{len(packages)} 个包 / {len(dlls)} 个 DLL；lock sha256={actual}"
    )
    return 0


# ------------------------------------------------------------------------- verify


def cmd_verify(args: argparse.Namespace) -> int:
    lock = load_json(args.lock, "供应商 lock")
    lock_sha = sha256_file(args.lock)
    out = args.out
    if not out.is_dir():
        raise GateError(f"--out 目录不存在：{out}")
    provenance = load_json(out / "PROVENANCE.json", "fetch.py 的 PROVENANCE.json")
    errors: list[str] = []
    notes: list[str] = []

    recorded = str(provenance.get("lock_sha256") or "")
    if recorded != lock_sha:
        errors.append(
            f"PROVENANCE.json 记录的 lock_sha256={recorded or '（缺）'}，"
            f"与 {args.lock.name} 实际的 {lock_sha} 不符——产物不是这把 lock 下的"
        )

    packages = {p["package"]: p for p in (lock.get("closure") or {}).get("packages") or []}
    dlls = list((lock.get("closure") or {}).get("dlls") or [])
    if not packages or not dlls:
        raise GateError("lock 的 closure 为空，无法核对")

    # --- 包 sha256 + 分离签名（fetch.py 已经验过一遍，这里只认它的结论；结论不对就红）
    if provenance.get("signature_ok") is not True:
        errors.append("PROVENANCE.json 的 signature_ok 不是 true——有包签名没过")
    seen: dict[str, dict] = {}
    for entry in provenance.get("packages") or []:
        name = str(entry.get("package") or "")
        if name not in packages:
            errors.append(f"PROVENANCE 里出现了 lock 之外的包：{name}")
            continue
        seen[name] = entry
        want = packages[name]
        if entry.get("sha256") != want.get("sha256"):
            errors.append(f"{name}：PROVENANCE 记录的包 sha256 与 lock 不符")
        if entry.get("signature_ok") is not True:
            errors.append(f"{name}：包 OpenPGP 分离签名未通过")
        if entry.get("version") != want.get("version"):
            errors.append(
                f"{name}：PROVENANCE 的版本 {entry.get('version')!r} 与 lock 的 {want.get('version')!r} 不符"
            )
    missing = sorted(set(packages) - set(seen))
    if missing:
        errors.append(f"PROVENANCE 里没有这些包的签名证据：{', '.join(missing)}")

    # --- fetch.py 自己的闭包摘要（缺 objdump 的提示不算失败：build.sh 会用 pe.py closure
    #     对包里全部 DLL 复核一遍，那段才是导入表的权威门）
    closure = provenance.get("closure") or {}
    for key in ("missing", "bad_hash", "pe_machine_not_x86_64"):
        if closure.get(key):
            errors.append(f"fetch.py 闭包摘要 {key} 非空：{closure.get(key)}")
    unresolved = closure.get("unresolved_imports") or []
    hard_unresolved = [
        item
        for item in unresolved
        if not (str(item.get("dll") or "") == "*" and "objdump" in str(item.get("imports") or ""))
    ]
    if hard_unresolved:
        errors.append(f"fetch.py 闭包摘要 unresolved_imports 非空：{hard_unresolved[:3]}")
    elif unresolved:
        notes.append("fetch.py 没跑导入表复核（缺 objdump）；导入表由 build.sh 的 pe.py closure 负责")

    # --- 每个 DLL 的 sha256 必须与 lock 的 closure.dlls 逐一一致（本脚本自己再算一遍）
    runtime = out / "runtime"
    if not runtime.is_dir():
        errors.append(f"缺 {runtime}（fetch.py 的扁平运行时）")
        runtime = None
    if runtime is not None:
        have = case_insensitive_files(runtime)
        wanted_names = {d["name"].lower() for d in dlls}
        for entry in dlls:
            name = entry["name"]
            path = have.get(name.lower())
            if path is None:
                errors.append(f"缺 {name}（lock 的 closure.dlls 里有）")
                continue
            actual = sha256_file(path)
            if actual != entry.get("sha256"):
                errors.append(f"{name}：sha256={actual}，lock 要求 {entry.get('sha256')}")
        extras = sorted(
            path.name
            for key, path in have.items()
            if key.endswith(".dll") and key not in wanted_names
        )
        if extras:
            errors.append(f"runtime/ 里有 lock 之外的 DLL：{', '.join(extras)}")
        # libmpv-2.dll 在 lock 的 candidate.mpv_binary_sha256 里另有一份记录，两个来源都要对。
        mpv_binary = ((lock.get("candidate") or {}).get("mpv_binary_sha256") or {}).get("libmpv-2.dll")
        if mpv_binary:
            path = have.get("libmpv-2.dll")
            if path is not None and sha256_file(path) != mpv_binary:
                errors.append("libmpv-2.dll 与 lock 的 candidate.mpv_binary_sha256 不符")

    # --- SDK：import library + 头文件
    sdk = out / "sdk"
    implib = sdk / "libmpv.dll.a"
    if not implib.is_file():
        errors.append(f"缺 {implib}")
    else:
        want = ((lock.get("consumer_artifacts") or {}).get("libmpv.dll.a") or {}).get("sha256")
        if want and sha256_file(implib) != want:
            errors.append(f"libmpv.dll.a：sha256={sha256_file(implib)}，lock 要求 {want}")
    headers = sorted((sdk / "include" / "mpv").glob("*.h")) if sdk.is_dir() else []
    if not any(h.name == "client.h" for h in headers):
        errors.append("缺 sdk/include/mpv/client.h（真实头文件是 ABI 冒烟的前提）")
    if len(headers) < 5:
        errors.append(f"sdk/include/mpv 下只有 {len(headers)} 个头文件，lock 的 mpv 包里有 5 个")

    # --- release_blocking：只允许源码线负责的那几条
    # fetch.py 在 `overall.blocking_reasons` 和顶层 `blocking_reasons` 各写一份；
    # 两处都看（并起来去重），少看一处就等于给硬错误留了后门。
    reasons: list[str] = []
    for source in (
        (provenance.get("overall") or {}).get("blocking_reasons") or [],
        provenance.get("blocking_reasons") or [],
    ):
        for reason in source:
            if reason not in reasons:
                reasons.append(reason)
    hard_reasons = [
        reason
        for reason in reasons
        if not reason.startswith(SOURCE_SIDE_BLOCKING)
    ]
    if hard_reasons:
        errors.append(
            "release_blocking 里有非源码侧的原因（二进制侧不能当成「源码线的 1」吞掉）："
            + "；".join(hard_reasons[:5])
        )
    if reasons and not hard_reasons:
        notes.append(f"release_blocking 只剩源码侧原因 {len(reasons)} 条（归源码线，二进制侧不判）")

    for note in notes:
        print(f"注意：{note}")
    if errors:
        for error in errors:
            print(f"xx  {error}", file=sys.stderr)
        raise GateError(f"供应商产物核对失败：{len(errors)} 项")

    print(
        f"OK verify：{len(packages)} 个包的 sha256 + 分离签名、{len(dlls)} 个 DLL 的 sha256 "
        f"全部一致；import library 与头文件齐全（lock sha256={lock_sha}）"
    )
    return 0


# ----------------------------------------------------------------------- licenses


def pkg_info_fields(path: Path) -> dict[str, str]:
    """从包里的 .PKGINFO 读几个字段（没有就返回空 dict）。"""
    fields: dict[str, str] = {}
    try:
        with tarfile.open(path, "r:*") as tar:
            for member in tar.getmembers():
                if member.name != ".PKGINFO" or not member.isfile():
                    continue
                handle = tar.extractfile(member)
                text = handle.read().decode("utf-8", "replace") if handle else ""
                for line in text.splitlines():
                    if line.startswith("#") or "=" not in line:
                        continue
                    key, value = line.split("=", 1)
                    key = key.strip()
                    value = value.strip()
                    if key and key not in fields:
                        fields[key] = value
                break
    except (tarfile.TarError, OSError) as error:
        raise GateError(f"读不出 {path} 的 .PKGINFO：{error}") from error
    return fields


def extract_licenses(package: Path, dest: Path) -> list[str]:
    """把包里的 `ucrt64/share/licenses/**` 原样落到 dest（保留包内的短名子目录）。"""
    written: list[str] = []
    try:
        with tarfile.open(package, "r:*") as tar:
            for member in tar.getmembers():
                if not member.isfile() or not member.name.startswith(LICENSE_PREFIX):
                    continue
                rel = member.name[len(LICENSE_PREFIX):]
                parts = [part for part in rel.split("/") if part not in ("", ".", "..")]
                if not parts:
                    continue
                handle = tar.extractfile(member)
                if handle is None:
                    continue
                target = dest.joinpath(*parts)
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(handle.read())
                written.append("/".join(parts))
    except (tarfile.TarError, OSError) as error:
        raise GateError(
            f"抽 {package.name} 的许可文件失败：{error}"
            "（读 .pkg.tar.zst 需要 Python 3.14 的 tarfile zstd 支持）"
        ) from error
    return written


def write_fallback_notice(
    dest: Path, package: dict, info: dict[str, str], lock_sha: str
) -> str:
    name = package["package"]
    license_field = info.get("license") or package.get("license") or "（.PKGINFO 和 lock 都没有）"
    recipe = package.get("recipe") or {}
    body = [
        f"{name} {package.get('version', '')}",
        "",
        f".pkg.tar.zst 里没有 {LICENSE_PREFIX} 下的许可正文，因此这里只有事实说明，不是正文。",
        "",
        f"license 字段（.PKGINFO）：{license_field}",
        f"pkgdesc（.PKGINFO）：{info.get('pkgdesc') or package.get('pkgdesc', '')}",
        f"包 sha256：{package.get('sha256', '')}",
        f"包 URL：{package.get('url', '')}",
        f"recipe：{recipe.get('repo', '')}@{recipe.get('commit', '')} {recipe.get('path', '')}",
        f"provider lock sha256：{lock_sha}",
        "",
        "源码与许可正文的获取方式见同目录上一级的 THIRD-PARTY.md（「源码获取」一节）：",
        "按 recipe 提交取 PKGBUILD 的 source 数组，或从发布附件 nova-native-sources 的",
        f"sources/{name}/ 取本包归档的源码 tarball 与补丁。",
        "",
        "本文件由 packaging/windows/provider.py 生成，不替代上游许可正文。",
    ]
    target = dest / NOTICE_NAME
    target.write_text("\n".join(body) + "\n", encoding="utf-8")
    return NOTICE_NAME


def md_escape(text: str) -> str:
    return (text or "").replace("|", "\\|").replace("\n", " ")


def cmd_licenses(args: argparse.Namespace) -> int:
    lock = load_json(args.lock, "供应商 lock")
    lock_sha = sha256_file(args.lock)
    packages = sorted((lock.get("closure") or {}).get("packages") or [], key=lambda p: p["package"])
    if not packages:
        raise GateError("lock 的 closure.packages 为空")
    pkgdir = args.out / "packages"
    candidate = lock.get("candidate") or {}
    dest_root = args.dest
    dest_root.mkdir(parents=True, exist_ok=True)

    rows: list[dict[str, object]] = []
    for package in packages:
        name = package["package"]
        path = pkgdir / str(package.get("filename") or "")
        if not package.get("filename") or not path.is_file():
            raise GateError(f"缺包文件：{path}（先跑 fetch.py）")
        actual = sha256_file(path)
        if actual != package.get("sha256"):
            raise GateError(f"{path.name}：sha256={actual}，lock 要求 {package.get('sha256')}")
        dest = dest_root / name
        dest.mkdir(parents=True, exist_ok=True)
        files = extract_licenses(path, dest)
        if not files:
            files = [write_fallback_notice(dest, package, pkg_info_fields(path), lock_sha)]
        signature = package.get("signature") or {}
        rows.append(
            {
                "package": name,
                "version": str(package.get("version") or ""),
                "license": str(package.get("license") or ""),
                "fingerprint": str(signature.get("fingerprint") or ""),
                "files": files,
                "recipe": (package.get("recipe") or {}),
            }
        )

    index_lines = ["package\tversion\tlicense\tsigner_fingerprint\tlicense_files"]
    for row in rows:
        index_lines.append(
            "\t".join(
                [
                    str(row["package"]),
                    str(row["version"]),
                    str(row["license"]),
                    str(row["fingerprint"]),
                    ",".join(str(f) for f in row["files"]),  # type: ignore[union-attr]
                ]
            )
        )
    (dest_root / "INDEX.tsv").write_text("\n".join(index_lines) + "\n", encoding="utf-8")

    total_files = sum(len(row["files"]) for row in rows)  # type: ignore[arg-type]
    fallback = sum(1 for row in rows if list(row["files"]) == [NOTICE_NAME])  # type: ignore[arg-type]
    lines = [
        "# Windows 包第三方组件清单（MSYS2 UCRT64 闭包）",
        "",
        "本文件由 `packaging/windows/provider.py` 依据供应商 lock 生成，"
        "列的是**随包分发的**运行时 DLL 的来源包。",
        "它不是法律意见：分发义务要按实际闭包逐包判定。",
        "",
        f"- provider：`{candidate.get('provider', '')}`",
        f"- libmpv 包：`{candidate.get('mpv_package', '')}`（{candidate.get('mpv_version', '')}）",
        f"- 闭包规模：{len(rows)} 个 MSYS2 包；DLL 见包内 `SHA256SUMS`",
        f"- provider lock：`{args.lock_rel or args.lock}`",
        f"- provider lock sha256：`{lock_sha}`",
        "",
        "## 源码获取",
        "",
        "每个 DLL 都来自 MSYS2 UCRT64 仓库里的一个包，包与 DLL 的对应关系锁在 "
        f"`{args.lock_rel or args.lock}` 的 `closure.dlls` 里。",
        "源码与许可正文的取法（两条等价，任选其一，都可与 lock 对账）：",
        "",
        "1. 按下表「recipe」列的提交取 `msys2/MINGW-packages` 里的 PKGBUILD，"
        "按它的 `source` 数组逐条下载（lock 里记了每条 URL 的声明 sha256）；",
        "2. 直接用发布附件里的 **nova-native-sources** 归档"
        "（`packaging/native-sources/collect.sh --platform windows` 产出，"
        "`sources/<包名>/` 下是源码 tarball 与补丁），逐条核对 `SOURCES.tsv` 的 sha256。",
        "",
        "包的 `.pkg.tar.zst` 本身也随源码归档保留：它是随包 DLL 的字节来源，"
        "可用附录里的分离签名 + `msys2-keyring` 复核。",
        "",
        "## 包清单",
        "",
        "| 包 | 版本 | license | 分离签名 | 许可正文 | recipe |",
        "| --- | --- | --- | --- | --- | --- |",
    ]
    license_rel = dest_root.name
    for row in rows:
        recipe = row["recipe"] or {}
        signature = f"good（`{row['fingerprint']}`）" if row["fingerprint"] else "（未记录）"
        files = row["files"]  # type: ignore[assignment]
        first = str(files[0]) if files else ""
        cell = f"`{license_rel}/{row['package']}/{first}`" if first else "（无）"
        lines.append(
            "| "
            + " | ".join(
                [
                    f"`{row['package']}`",
                    str(row["version"]),
                    md_escape(str(row["license"])),
                    signature,
                    cell,
                    f"`{md_escape(str(recipe.get('repo', '')))}@{md_escape(str(recipe.get('commit', '')))[:12]}`",
                ]
            )
            + " |"
        )
    lines.extend(
        [
            "",
            "## 备注",
            "",
            f"- 其中 {fallback} 个包的归档里没有许可正文文件，清单里给的是按 `.PKGINFO` 的 "
            f"`license` 字段生成的 `{NOTICE_NAME}`（事实说明，不是正文）；正文见上面第 1/2 条。",
            "- 装机器上的 `licenses/msys2/INDEX.tsv` 是机器可读版本（包名 / 版本 / license / "
            "签名指纹 / 正文相对路径）。",
            "",
        ]
    )
    third = args.third_party
    third.parent.mkdir(parents=True, exist_ok=True)
    third.write_text("\n".join(lines), encoding="utf-8")
    print(
        f"OK licenses：{len(rows)} 个包 / {total_files} 个许可文件（{fallback} 个包用 .PKGINFO 说明）"
        f"→ {dest_root}"
    )
    print(f"OK 第三方清单：{third}（含 provider lock sha256 {lock_sha}）")
    return 0


# ------------------------------------------------------------------------ summary


def cmd_summary(args: argparse.Namespace) -> int:
    lock = load_json(args.lock, "供应商 lock")
    candidate = lock.get("candidate") or {}
    packages = (lock.get("closure") or {}).get("packages") or []
    dlls = (lock.get("closure") or {}).get("dlls") or []
    print(f"msys2_packages={len(packages)}")
    print(f"msys2_dlls={len(dlls)}")
    print(f"msys2_mpv_package={candidate.get('mpv_package', '')}")
    print(f"msys2_mpv_version={candidate.get('mpv_version', '')}")
    print(f"msys2_provider_lock_sha256={sha256_file(args.lock)}")
    return 0


def main(argv: list[str]) -> int:
    for stream in (sys.stdout, sys.stderr):
        # Windows runner 的 stdout 是 cp1252：包名/路径里的非 ASCII 一旦 print 就崩
        # （与 pe.py 同一个坑）。转义输出，不丢信息也不崩。
        reconfigure = getattr(stream, "reconfigure", None)
        if reconfigure is not None:
            reconfigure(errors="backslashreplace")
    parser = argparse.ArgumentParser(description="MSYS2 UCRT64 供应商闭包门禁（二进制侧）")
    sub = parser.add_subparsers(dest="command", required=True)

    p = sub.add_parser("lock-gate", help="pins 记录的 lock sha256 必须与 lock 字节一致")
    p.add_argument("--lock", type=Path, required=True)
    p.add_argument("--pins", type=Path, required=True)
    p.set_defaults(func=cmd_lock_gate)

    p = sub.add_parser("verify", help="核对 fetch.py 产物：包 sha256 + 签名 + DLL sha256")
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--lock", type=Path, required=True)
    p.set_defaults(func=cmd_verify)

    p = sub.add_parser("licenses", help="收每个包的许可正文并生成第三方清单")
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--lock", type=Path, required=True)
    p.add_argument("--dest", type=Path, required=True, help="licenses/msys2 目录")
    p.add_argument("--third-party", type=Path, required=True, help="第三方清单（Markdown）")
    p.add_argument("--lock-rel", default="", help="报告里写的 lock 相对路径（默认用 --lock）")
    p.set_defaults(func=cmd_licenses)

    p = sub.add_parser("summary", help="打印 lock 的规模（key=value）")
    p.add_argument("--lock", type=Path, required=True)
    p.set_defaults(func=cmd_summary)

    args = parser.parse_args(argv)
    try:
        return args.func(args)
    except GateError as error:
        print(f"xx  {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
