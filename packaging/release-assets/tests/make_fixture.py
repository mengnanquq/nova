#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""生成 release-assets 红/绿测试用的**假**产物树（全部在临时目录，不碰 dist/）。

刻意复刻真实产物格式：
  - 源码归档用真实的 tar/zstd/split 打包，SHA256SUMS、整包 sha256、verify.sh、
    PACK-INFO.json 都是真的，verify.sh 能真跑通（分卷/整包/逐文件 hash）；
  - 最终包是几 KB 的假二进制 + 真 .sha256；
  - native PROVENANCE.json 默认 release_blocking=false（Windows 缺口清零才允许），
    另可显式造一个 blocking 版本验证门禁会拒绝。

用法（测试脚本里）：
  python3 make_fixture.py --root /tmp/x --commit <40hex> --version 0.1.0
"""

from __future__ import annotations

import argparse
import hashlib
import io
import json
import os
import shutil
import subprocess
import tarfile
import tempfile
import zipfile
from pathlib import Path

VERIFY_SH = """#!/bin/sh
# 生成物，请勿修改。只带本目录这些文件即可校验并解包。
set -eu
cd "$(dirname "$0")"
sha256sum -c SHA256SUMS
hash=$(cat ./*.tar.zst.part-* | sha256sum | cut -d' ' -f1)
expected=$(cut -d' ' -f1 WHOLE.sha256)
[ "$hash" = "$expected" ] || { echo "整包 sha256 不符：$hash != $expected" >&2; exit 1; }
tmp=$(mktemp -d "${TMPDIR:-/tmp}/nova-native-sources.XXXXXX")
trap 'rm -rf "$tmp"' EXIT HUP INT TERM
cat ./*.tar.zst.part-* | zstd -dc | tar -xf - -C "$tmp"
root=$(find "$tmp" -mindepth 1 -maxdepth 1 -type d | head -n 1)
[ -n "$root" ] || { echo "解包后没有顶层目录" >&2; exit 1; }
(cd "$root" && sha256sum -c SOURCE-MANIFEST.tsv >/dev/null)
echo "OK: 分卷、整包与逐文件 sha256 全部匹配"
"""


def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def sha256_cat(paths: list[Path]) -> str:
    h = hashlib.sha256()
    for p in paths:
        with p.open("rb") as f:
            for chunk in iter(lambda: f.read(1 << 20), b""):
                h.update(chunk)
    return h.hexdigest()


def write_sidecar(path: Path, target: Path) -> None:
    path.write_text(f"{sha256(target)}  {target.name}\n", encoding="utf-8")


def make_stage(base: str, files: dict[str, bytes]) -> Path:
    stage = Path(tempfile.mkdtemp(prefix="stage-"))
    root = stage / base
    for rel, data in files.items():
        p = root / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(data)
    lines = []
    for p in sorted(root.rglob("*")):
        if p.is_file():
            lines.append(f"{sha256(p)}  {p.relative_to(root).as_posix()}")
    (root / "SOURCE-MANIFEST.tsv").write_text("\n".join(lines) + "\n", encoding="utf-8")
    return stage


def pack(stage: Path, out: Path, volume: int, *, native: bool, commit: str, version: str,
         whole_name_override: str | None = None) -> dict:
    base = (stage / next(iter(os.listdir(stage)))).name
    tmp = Path(tempfile.mkdtemp(prefix="pack-"))
    tar_path = tmp / f"{base}.tar.zst"
    tar_root = stage if native else (stage / base)
    tar_name = base if native else "."
    subprocess.run(
        ["tar", "--sort=name", "--mtime=@0", "--owner=0", "--group=0", "--numeric-owner",
         "-C", str(tar_root), "-cf", "-", tar_name],
        check=True, stdout=tar_path.open("wb"),
    )
    subprocess.run(["zstd", "-q", "--no-progress", "-T3", "-10", "-f", str(tar_path)], check=True)
    zst = tar_path.with_name(tar_path.name + ".zst")
    tar_path.unlink()
    out.mkdir(parents=True, exist_ok=True)
    subprocess.run(["split", "-b", str(volume), "-d", "-a", "3", str(zst), str(out / f"{base}.tar.zst.part-")], check=True)
    zst.unlink()
    parts = sorted(out.glob("*.tar.zst.part-*"))
    part_lines = [f"{sha256(p)}  {p.name}" for p in parts]
    whole = sha256_cat(parts)
    (out / "SHA256SUMS").write_text("\n".join(part_lines) + "\n", encoding="utf-8")
    if native:
        (out / "WHOLE.sha256").write_text(f"{whole}  {base}.tar.zst\n", encoding="utf-8")
        (out / "verify.sh").write_text(VERIFY_SH, encoding="utf-8")
        os.chmod(out / "verify.sh", 0o755)
        info = {
            "tool": "nova-native-sources/1",
            "archive": f"{base}.tar.zst",
            "whole_sha256": whole,
            "whole_size": sum(p.stat().st_size for p in parts),
            "parts": [
                {"name": p.name, "size": p.stat().st_size, "sha256": sha256(p)} for p in parts
            ],
            "created_at": "2026-01-01T00:00:00Z",
        }
        (out / "PACK-INFO.json").write_text(json.dumps(info, indent=2) + "\n", encoding="utf-8")
    else:
        name = whole_name_override or base
        (out / f"{name}.tar.zst.sha256").write_text(f"{whole}  {name}.tar.zst\n", encoding="utf-8")
        # pack-archive.sh 形态的 verify.sh（引用 SHA256SUMS 与 <name>.tar.zst.sha256）
        parts_bash = "".join(f"  '{p.name}'\n" for p in parts)
        (out / "verify.sh").write_text(
            "#!/usr/bin/env bash\n"
            "set -euo pipefail\n"
            f"NAME='{name}'\n"
            "PARTS=(\n" + parts_bash + ")\n"
            'DEST="${1:-./verify-out}"\n'
            'cd "$(dirname "$0")"\n'
            'sha256sum -c SHA256SUMS\n'
            'actual=$(cat "${PARTS[@]}" | sha256sum | awk \'{print $1}\')\n'
            'expected=$(awk \'{print $1}\' "$NAME.tar.zst.sha256")\n'
            '[ "$actual" = "$expected" ] || { echo "整包 sha256 不符" >&2; exit 1; }\n'
            'mkdir -p "$DEST/$NAME"\n'
            'cat "${PARTS[@]}" | tar --zstd -x -C "$DEST/$NAME"\n'
            '( cd "$DEST/$NAME" && sha256sum -c SOURCE-MANIFEST.tsv )\n',
            encoding="utf-8",
        )
        os.chmod(out / "verify.sh", 0o755)
        info = {
            "format": 1,
            "name": name,
            "version": version,
            "commit": commit,
            "volume_size_bytes": volume,
            "whole_sha256": whole,
            "whole_size_bytes": sum(p.stat().st_size for p in parts),
            "parts": [p.name for p in parts],
            "generated_at": "2026-01-01T00:00:00Z",
        }
        (out / "PACK-INFO.json").write_text(json.dumps(info, indent=2) + "\n", encoding="utf-8")
    shutil.rmtree(tmp, ignore_errors=True)
    shutil.rmtree(stage, ignore_errors=True)
    return {"parts": [p.name for p in parts], "whole": whole}


def build(root: Path, commit: str, version: str, *, native_blocking: bool = False,
          volume: int = 4096) -> dict:
    if root.exists():
        shutil.rmtree(root)
    root.mkdir(parents=True)
    commit_file = commit + "\n"

    # ---- Linux 最终包：AppImage + 3 deb + 4 rpm + 1 arch -----------------
    linux = root / "linux"
    linux.mkdir()
    names = [
        "Nova-x86_64.AppImage",
        f"nova_{version}_amd64-debian-13.deb",
        f"nova_{version}_amd64-ubuntu-24.04.deb",
        f"nova_{version}_amd64-ubuntu-26.04.deb",
        f"nova-{version}-1.fedora43.x86_64.rpm",
        f"nova-{version}-1.fedora44.x86_64.rpm",
        f"nova-{version}-1.tumbleweed.x86_64.rpm",
        f"nova-{version}-1.leap.x86_64.rpm",
        f"nova-{version}-1-x86_64.pkg.tar.zst",
    ]
    for n in names:
        p = linux / n
        p.write_bytes(f"fake package {n}\n".encode() * 64)
        write_sidecar(linux / f"{n}.sha256", p)
    (linux / "commit.txt").write_text(commit_file, encoding="utf-8")
    (linux / "key-marker.txt").write_text('{"tmdb_key_mode":"builtin","tmdb_key_set":true}\n',
                                          encoding="utf-8")

    # ---- Linux 源码归档 ---------------------------------------------------
    linux_src = root / "linux-source"
    base = f"Nova-{version}-source"
    stage = make_stage(base, {
        "PACKAGE-SOURCES.tsv": b"pkg\tversion\tsha256\nlibmpv\t0.37.0\tabc\n",
        "cargo/vendor/README": b"vendored crates\n",
        "licenses/LICENSE": b"GPL-3.0-or-later\n",
    })
    pack(stage, linux_src, volume, native=False, commit=commit, version=version)
    app_sha = sha256(linux / "Nova-x86_64.AppImage")
    (linux_src / "Nova-x86_64.AppImage.runtime.json").write_text(json.dumps({
        "schema": "nova-appimage-runtime-prefix/1",
        "appimage_sha256": app_sha,
        "runtime_sha256": "0" * 64,
        "shipped_prefix_sha256": "1" * 64,
        "digest_md5": {"shipped_hex": "2" * 32, "algorithm_hex": "2" * 32},
    }, indent=2) + "\n", encoding="utf-8")
    (linux_src / "commit.txt").write_text(commit_file, encoding="utf-8")

    # ---- 原生源码归档（Windows + macOS） ---------------------------------
    native_src = root / "native-source"
    nbase = f"native-sources-{version}"
    stage = make_stage(nbase, {
        "windows/sources/mpv.tar.gz": b"windows source\n",
        "windows/licenses/LICENSE": b"LGPL\n",
        "macos/sources/mpv.tar.gz": b"macos source\n",
        "macos/licenses/LICENSE": b"LGPL\n",
    })
    pack(stage, native_src, volume, native=True, commit=commit, version=version)
    prov = {
        "schema": 1,
        "tool": "nova-native-sources/1",
        "generated_at": "2026-01-01T00:00:00Z",
        "nova_version": version,
        "nova_commit": commit,
        "lock_file": "sources.lock",
        "lock_sha256": "3" * 64,
        "overall": {
            "release_blocking": bool(native_blocking),
            "blocking_platforms": ["windows"] if native_blocking else [],
            "legal_review_required": True,
        },
        "platforms": {
            "windows": {
                "platform": "windows",
                "status": "gap" if native_blocking else "proven",
                "release_blocking": bool(native_blocking),
                "gaps": ([{"id": "winbuild-script", "what_missing": "驱动阶段未提供"}]
                         if native_blocking else []),
                # MSYS2 供应商事实（2026-12-03 接受）：facts 全 true 才允许进草稿。
                "provider": {
                    "lock": "packaging/native-sources/windows-provider/provider.lock.json",
                    "lock_sha256": "4" * 64,
                    "status": "ACCEPTED",
                    "facts": {
                        "candidate_accepted": not native_blocking,
                        "packages_signed": not native_blocking,
                        "closure_hashes": not native_blocking,
                        "sources_archived": not native_blocking,
                    },
                },
                "accepted_deviations": ([{
                    "id": "build-time-deps-not-shipped",
                    "blocking": False,
                    "accepted_by": "项目所有者",
                    "accepted_on": "2026-12-03",
                    "deviation": "源码对应实际分发的二进制（构建时 ffmpeg 9.0.2 / 随包 9.1）",
                }] if not native_blocking else []),
            },
            "macos": {"platform": "macos", "status": "proven", "release_blocking": False, "gaps": []},
        },
    }
    (native_src / "PROVENANCE.json").write_text(json.dumps(prov, indent=2) + "\n", encoding="utf-8")
    (native_src / "commit.txt").write_text(commit_file, encoding="utf-8")

    # ---- Windows ---------------------------------------------------------
    windows = root / "windows"
    windows.mkdir()
    win_name = f"nova-{version}-windows-x64.zip"
    win_exe = b"fake nova-desktop.exe for windows release\n" * 64
    with zipfile.ZipFile(windows / win_name, "w", zipfile.ZIP_DEFLATED) as zf:
        zf.writestr("nova-desktop.exe", win_exe)
        zf.writestr("libmpv-2.dll", b"fake libmpv\n" * 32)
        zf.writestr("LICENSE", b"GPL-3.0-or-later\n")
        zf.writestr("SHA256SUMS", b"fake inner sums\n")
    write_sidecar(windows / f"{win_name}.sha256", windows / win_name)
    (windows / "build-report.txt").write_text(
        "nova-windows-x64 构建报告\n"
        'key_marker={"tmdb_key_mode":"builtin","tmdb_key_set":true}\n'
        "signature=none（无 Authenticode、无公证）\n",
        encoding="utf-8",
    )
    (windows / "commit.txt").write_text(commit_file, encoding="utf-8")
    (windows / "key-marker.txt").write_text('{"tmdb_key_mode":"builtin","tmdb_key_set":true}\n',
                                            encoding="utf-8")

    # ---- macOS -----------------------------------------------------------
    macos = root / "macos"
    macos.mkdir()
    mac_name = f"nova-{version}-macos-arm64.tar.gz"
    mac_bin = b"fake nova-desktop for macos release\n" * 64
    with tarfile.open(macos / mac_name, "w:gz") as tf:
        def add_bytes(name: str, data: bytes, mode: int = 0o644) -> None:
            info = tarfile.TarInfo(name)
            info.size = len(data)
            info.mode = mode
            tf.addfile(info, io.BytesIO(data))
        add_bytes("Nova.app/Contents/MacOS/nova-desktop", mac_bin, 0o755)
        add_bytes("Nova.app/Contents/Resources/LICENSE", b"GPL-3.0-or-later\n")
        add_bytes("SHA256SUMS", b"fake inner sums\n")
    write_sidecar(macos / f"{mac_name}.sha256", macos / mac_name)
    (macos / "build-report.txt").write_text(
        "nova-macos-arm64 构建报告\n"
        'key_marker={"tmdb_key_mode":"builtin","tmdb_key_set":true}\n'
        "signature=ad-hoc\n",
        encoding="utf-8",
    )
    (macos / "commit.txt").write_text(commit_file, encoding="utf-8")
    (macos / "key-marker.txt").write_text('{"tmdb_key_mode":"builtin","tmdb_key_set":true}\n',
                                          encoding="utf-8")

    return {"linux": linux, "linux_source": linux_src, "native_source": native_src,
            "windows": windows, "macos": macos, "win_name": win_name, "mac_name": mac_name,
            "appimage": linux / "Nova-x86_64.AppImage"}


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--root", type=Path, required=True)
    ap.add_argument("--commit", required=True)
    ap.add_argument("--version", default="0.1.0")
    ap.add_argument("--native-blocking", action="store_true")
    ap.add_argument("--volume", type=int, default=4096)
    args = ap.parse_args()
    paths = build(args.root, args.commit, args.version,
                  native_blocking=args.native_blocking, volume=args.volume)
    print(json.dumps({k: str(v) for k, v in paths.items()}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
