#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""生成离线用的 MSYS2 供应商 fixture（假包 + 假签名 + 本地 git 源）。

这些文件都是假的（版本号、包名故意不真实），只用来验证
`windows-provider/fetch.py` 与 `collect.py` 的 fail-closed 逻辑：

- 一个 `.pkg.tar.zst`（内含一个结构合法但没有任何导入的 PE32+ DLL，供 objdump 检查）；
- 用临时 GNUPGHOME 生成的 OpenPGP 签名 + 只含该公钥的 msys2-keyring 包；
- 一条 url source、一条 recipe_file、一条 git source（tag → 40 位 commit）；
- `provider.lock.json` 与引用它的 `sources.lock`。

不联网、不执行上游脚本。需要 `gpg`、`git`、`zstd`、`objdump`、`tar`。
"""

from __future__ import annotations

import gzip
import hashlib
import io
import json
import os
import shutil
import struct
import subprocess
import sys
import tarfile
from pathlib import Path

COMMIT_A = "1" * 40
COMMIT_B = "2" * 40
RECIPE_COMMIT = "3" * 40
PACKAGE = "mingw-w64-ucrt-x86_64-fixture-1.0.0-1"
VERSION = "1.0.0-1"


class Skip(Exception):
    pass


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def write_tar_gz(path: Path, files: dict[str, bytes]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w") as t:
        for name, data in sorted(files.items()):
            info = tarfile.TarInfo(name)
            info.size = len(data)
            info.mtime = 0
            info.mode = 0o644
            t.addfile(info, io.BytesIO(data))
    path.write_bytes(gzip.compress(buf.getvalue(), compresslevel=9, mtime=0))


def write_tar_zst(path: Path, files: dict[str, bytes]) -> None:
    """写一个最小 .pkg.tar.zst（tar → zstd CLI）。"""
    path.parent.mkdir(parents=True, exist_ok=True)
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w") as t:
        for name, data in sorted(files.items()):
            info = tarfile.TarInfo(name)
            info.size = len(data)
            info.mtime = 0
            info.mode = 0o644
            t.addfile(info, io.BytesIO(data))
    r = subprocess.run(["zstd", "-q", "-3", "-o", str(path)], input=buf.getvalue())
    if r.returncode != 0:
        raise Skip("zstd 不可用")


def pe_dll() -> bytes:
    """结构合法的 PE32+ DLL（无导入表），只给 objdump -p 看 machine 与导入闭包。"""
    dos = bytearray(0x80)
    dos[0:2] = b"MZ"
    struct.pack_into("<I", dos, 0x3C, 0x80)
    coff = struct.pack("<HHIIIHH", 0x8664, 1, 0, 0, 0, 0xF0, 0x2022)
    opt = struct.pack("<H", 0x20B) + b"\x02\x00"
    opt += struct.pack("<III", 0x200, 0x200, 0)
    opt += struct.pack("<II", 0x1000, 0x1000)
    opt += struct.pack("<Q", 0x180000000)
    opt += struct.pack("<II", 0x1000, 0x200)
    opt += struct.pack("<HHHHHH", 6, 0, 0, 0, 6, 0)
    opt += struct.pack("<I", 0)
    opt += struct.pack("<II", 0x2000, 0x200)
    opt += struct.pack("<I", 0)
    opt += struct.pack("<HH", 2, 0)
    opt += struct.pack("<QQQQ", 0x100000, 0x1000, 0x100000, 0x1000)
    opt += struct.pack("<I", 0)
    opt += struct.pack("<I", 16)
    opt += b"\0" * (16 * 8)
    assert len(opt) == 0xF0
    sec = struct.pack(
        "<8sIIIIIIHHI", b".text\0\0\0", 0x100, 0x1000, 0x200, 0x200, 0, 0, 0, 0, 0x60000020
    )
    head = bytes(dos) + b"PE\0\0" + coff + opt + sec
    head += b"\0" * (0x200 - len(head))
    return head + b"\xc3" + b"\0" * 0x1FF


def require_tools() -> None:
    for tool in ("gpg", "git", "zstd", "objdump"):
        if not shutil.which(tool):
            raise Skip(f"缺 {tool}")


def gpg_new_home(root: Path, name: str) -> tuple[Path, str]:
    home = root / name
    home.mkdir(mode=0o700, parents=True, exist_ok=True)
    uid = f"Fixture Signer {name} <{name}@fixture.invalid>"
    subprocess.run(
        [
            "gpg", "--homedir", str(home), "--batch", "--quiet",
            "--passphrase", "", "--quick-generate-key", uid, "ed25519", "sign", "0",
        ],
        check=True,
    )
    out = subprocess.run(
        ["gpg", "--homedir", str(home), "--batch", "--with-colons", "--list-keys"],
        capture_output=True, text=True, check=True,
    ).stdout
    fp = next(line.split(":")[9] for line in out.splitlines() if line.startswith("fpr:"))
    return home, fp


def gpg_export(home: Path) -> bytes:
    return subprocess.run(
        ["gpg", "--homedir", str(home), "--batch", "--export"], capture_output=True, check=True
    ).stdout


def gpg_sign(home: Path, path: Path) -> Path:
    sig = path.with_name(path.name + ".sig")
    subprocess.run(
        ["gpg", "--homedir", str(home), "--batch", "--yes", "--detach-sign", "--output", str(sig), str(path)],
        check=True,
    )
    return sig


def git(repo: Path, *args: str) -> str:
    r = subprocess.run(["git", "-C", str(repo), *args], capture_output=True, text=True)
    if r.returncode != 0:
        raise Skip(f"git {args}: {r.stderr}")
    return r.stdout.strip()


def build(
    root: Path,
    *,
    status: str = "ACCEPTED",
    missing_source: bool = False,
    source_package: str = "none",
    vcs_commit_mismatch: bool = False,
    bad_signature: bool = False,
    bad_package_sha: bool = False,
    bad_source_hash: bool = False,
) -> dict:
    """建一套 fixture；返回引用它与真值的信息。"""
    require_tools()
    root = root.resolve()
    root.mkdir(parents=True, exist_ok=True)

    # ---- 签名者与 keyring ------------------------------------------------
    signer, signer_fp = gpg_new_home(root, "gnupg")
    signer_sig_home = signer
    if bad_signature:
        signer_sig_home, _ = gpg_new_home(root, "gnupg-bad")
    pubkey = gpg_export(signer)
    keyring_pkg = root / "msys2-keyring-1~fixture-1-any.pkg.tar.zst"
    write_tar_zst(
        keyring_pkg,
        {"usr/share/pacman/keyrings/msys2.gpg": pubkey, ".PKGINFO": b"pkgname = msys2-keyring\n"},
    )

    # ---- 分发包（含一个 PE DLL） ----------------------------------------
    dll = pe_dll()
    pkg_path = root / f"{PACKAGE}-any.pkg.tar.zst"
    write_tar_zst(
        pkg_path,
        {
            ".PKGINFO": f"pkgname = {PACKAGE}\npkgver = {VERSION}\nlicense = LGPL-2.1-or-later\n".encode(),
            "ucrt64/bin/libmpv-2.dll": dll,
            "ucrt64/lib/libmpv.dll.a": b"fake import library",
            "ucrt64/include/mpv/client.h": b"/* mpv fixture */\n",
        },
    )
    pkg_sha = sha256_file(pkg_path)
    sig_path = gpg_sign(signer_sig_home, pkg_path)

    # ---- 源码 refs -------------------------------------------------------
    src_tar = root / "url-src" / "fixture-1.0.tar.gz"
    write_tar_gz(
        src_tar,
        {
            "fixture-1.0/VERSION": b"1.0.0\n",
            "fixture-1.0/LICENSE": b"GNU LESSER GENERAL PUBLIC LICENSE Version 2.1\n",
        },
    )
    src_sha = sha256_file(src_tar)
    src_url = f"file://{root / 'url-src' / ('missing-1.0.tar.gz' if missing_source else 'fixture-1.0.tar.gz')}"

    # MSYS2 自己发布的源码包（.src.tar.zst）：上游 url 取不到时的回退来源。
    # none = 不存在；good = 含与声明一致的 tarball；bad = 同名但字节不同。
    srcpkg_dir = root / "srcpkg"
    srcpkg_dir.mkdir(parents=True, exist_ok=True)
    if source_package != "none":
        upstream_name = "missing-1.0.tar.gz" if missing_source else "fixture-1.0.tar.gz"
        body = src_tar.read_bytes() if source_package == "good" else b"tampered upstream tarball"
        write_tar_zst(
            srcpkg_dir / f"mingw-w64-fixture-{VERSION}.src.tar.zst",
            {f"mingw-w64-fixture/{upstream_name}": body, "mingw-w64-fixture/PKGBUILD": b"# fixture\n"},
        )

    patch = b"--- a\n+++ b\n"
    raw = root / "raw" / "msys2" / "MINGW-packages" / RECIPE_COMMIT / "mingw-w64-fixture"
    raw.mkdir(parents=True, exist_ok=True)
    (raw / "fixture.patch").write_bytes(patch)

    # ---- 本地 git 源：两个提交，tag v1 指第二个 -------------------------
    repo = root / "git-src"
    (repo / "src").mkdir(parents=True, exist_ok=True)
    (repo / "src" / "LICENSE").write_bytes(b"GNU GENERAL PUBLIC LICENSE Version 2\n")
    (repo / "src" / "README").write_bytes(b"fixture git source\n")
    git(repo, "init", "--quiet")
    git(repo, "config", "user.email", "fixture@fixture.invalid")
    git(repo, "config", "user.name", "Fixture")
    git(repo, "add", "-A")
    git(repo, "commit", "--quiet", "-m", "first")
    first = git(repo, "rev-parse", "HEAD")
    (repo / "src" / "README").write_bytes(b"fixture git source, second commit\n")
    git(repo, "add", "-A")
    git(repo, "commit", "--quiet", "-m", "second")
    second = git(repo, "rev-parse", "HEAD")
    git(repo, "tag", "-a", "v1", "-m", "fixture tag", second)
    assert first != second

    locked_commit = first if vcs_commit_mismatch else second
    tree = git(repo, "rev-parse", f"{locked_commit}^{{tree}}")
    archive = subprocess.run(
        ["git", "-C", str(repo), "-c", "core.abbrev=no", "archive", "--format", "tar", locked_commit],
        capture_output=True, check=True,
    ).stdout
    archive_sha = sha256_bytes(archive)
    declared_vcs = archive_sha if not bad_source_hash else "0" * 64

    provider = {
        "schema": 3,
        "tool": "windows-provider/2",
        "generated_at": "2026-01-01T00:00:00Z",
        "recipe_raw_base": f"file://{root / 'raw'}",
        "source_package_base": f"file://{srcpkg_dir}",
        "candidate": {
            "provider": "msys2-ucrt64-fixture",
            "status": status,
            "decision": {
                "decided_by": "项目所有者",
                "decided_on": "2026-12-03",
                "statement": "fixture：接受 MSYS2 方案（假数据，只用于测试）",
            },
            "known_deviations": [
                {
                    "id": "fixture-build-time-deps",
                    "blocking": False,
                    "accepted_by": "项目所有者",
                    "accepted_on": "2026-12-03",
                    "summary": "fixture：构建时依赖版本与随包不同",
                    "deviation": "fixture：源码对应实际分发的二进制",
                }
            ],
            "mpv_package": PACKAGE,
            "mpv_version": VERSION,
            "mpv_url": f"file://{pkg_path}",
            "mpv_sha256": pkg_sha,
            "runtime_dll_count": 1,
            "runtime_bytes": len(dll),
            "keyring": {
                "package": keyring_pkg.name,
                "url": f"file://{keyring_pkg}",
                "sha256": sha256_file(keyring_pkg),
                "signer_fingerprint": signer_fp,
            },
        },
        "closure": {
            "packages": [
                {
                    "package": PACKAGE,
                    "version": VERSION,
                    "filename": pkg_path.name,
                    "url": f"file://{pkg_path}",
                    "sha256": "0" * 64 if bad_package_sha else pkg_sha,
                    "signature": {"url": f"file://{sig_path}", "sha256": sha256_file(sig_path)},
                    "recipe": {
                        "repo": "msys2/MINGW-packages",
                        "commit": RECIPE_COMMIT,
                        "path": "mingw-w64-fixture/PKGBUILD",
                    },
                    "sources": [
                        {
                            "ref": src_url,
                            "kind": "url",
                            "index": 0,
                            "declared_sha256": src_sha,
                        },
                        {
                            "ref": "fixture.patch",
                            "kind": "recipe_file",
                            "path": "fixture.patch",
                            "index": 1,
                            "declared_sha256": sha256_bytes(patch),
                        },
                        {
                            "ref": "git+file://" + str(repo) + "#tag=v1",
                            "filename": "fixture-git",
                            "kind": "vcs",
                            "vcs": "git",
                            "url": f"file://{repo}",
                            "host": "fixture.invalid",
                            "repo": "fixture/git",
                            "refkind": "tag",
                            "refname": "v1",
                            "commit": locked_commit,
                            "tree": tree,
                            "tag_object": git(repo, "rev-parse", "refs/tags/v1"),
                            "index": 2,
                            "declared_sha256": declared_vcs,
                            "archive": {
                                "name": f"fixture-git-{locked_commit[:12]}.tar",
                                "sha256": archive_sha,
                                "size": len(archive),
                            },
                            "verification": "VERIFIED_HASH",
                        },
                    ],
                }
            ],
            "dlls": [
                {
                    "name": "libmpv-2.dll",
                    "package": PACKAGE,
                    "sha256": sha256_bytes(dll),
                }
            ],
        },
        "consumer_artifacts": {
            "libmpv.dll.a": {"sha256": sha256_bytes(b"fake import library"), "size": 19}
        },
    }
    lock_path = root / "provider.lock.json"
    lock_path.write_text(json.dumps(provider, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
    lock_sha = sha256_file(lock_path)

    sources_lock = f'''schema = 1
tool_version = "1"
archive_name = "fixture-native-sources"

[platforms.windows]
label = "fixture windows provider"
release_tag = "fixture"
provider = "{lock_path}"
provider_sha256 = "{lock_sha}"
allow_incomplete_source = false
provenance = "VERIFIED_PROVIDER_FACTS"
'''
    sources_lock_path = root / "sources.lock"
    sources_lock_path.write_text(sources_lock, encoding="utf-8")

    return {
        "root": str(root),
        "provider_lock": str(lock_path),
        "provider_sha256": lock_sha,
        "sources_lock": str(sources_lock_path),
        "package_sha256": pkg_sha,
        "signature_sha256": sha256_file(sig_path),
        "vcs_first_commit": first,
        "vcs_second_commit": second,
        "vcs_archive_sha256": archive_sha,
        "source_sha256": src_sha,
        "signer_fingerprint": signer_fp,
    }


def main() -> int:
    import argparse

    ap = argparse.ArgumentParser()
    ap.add_argument("--dir", type=Path, required=True)
    ap.add_argument("--status", default="ACCEPTED")
    ap.add_argument("--missing-source", action="store_true")
    ap.add_argument("--source-package", choices=("none", "good", "bad"), default="none")
    ap.add_argument("--vcs-commit-mismatch", action="store_true")
    ap.add_argument("--bad-signature", action="store_true")
    ap.add_argument("--bad-package-sha", action="store_true")
    ap.add_argument("--bad-source-hash", action="store_true")
    a = ap.parse_args()
    try:
        info = build(
            a.dir,
            status=a.status,
            missing_source=a.missing_source,
            source_package=a.source_package,
            vcs_commit_mismatch=a.vcs_commit_mismatch,
            bad_signature=a.bad_signature,
            bad_package_sha=a.bad_package_sha,
            bad_source_hash=a.bad_source_hash,
        )
    except Skip as exc:
        print(f"skip: {exc}", file=sys.stderr)
        return 77
    (a.dir / "meta.json").write_text(json.dumps(info, indent=1) + "\n", encoding="utf-8")
    print(info["provider_lock"])
    return 0


if __name__ == "__main__":
    sys.exit(main())
