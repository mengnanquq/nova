#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""生成离线测试用的极小「二进制 + 构建记录 + 源码」fixture 与锁文件。

这些文件是假的（版本号故意不是真实的），只用来验证 collect.py 的 fail-closed
逻辑；真实的 sources.lock 不会引用它们。
"""

from __future__ import annotations

import argparse
import base64
import gzip
import hashlib
import io
import json
import os
import subprocess
import sys
import tarfile
import zipfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import collect  # noqa: E402

WIN_COMMIT = "a" * 40
WIN_FFMPEG = "f45a79f62997ee2ee23611a121ec67325e8a7395"
MAC_COMMIT = "3fd303172fd55a874232dd9bf4ff992f21afad51"
MPV_COMMIT = "6a981983120a7008d206bfd754837749ab8ea128"


def sha(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def write_tar_gz(path: Path, files: dict[str, bytes], gz_mtime: int = 0) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w") as t:
        for name, data in sorted(files.items()):
            info = tarfile.TarInfo(name)
            info.size = len(data)
            info.mtime = 0
            info.mode = 0o644
            t.addfile(info, io.BytesIO(data))
    path.write_bytes(gzip.compress(buf.getvalue(), compresslevel=9, mtime=gz_mtime))


def write_zip(path: Path, files: dict[str, bytes]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as z:
        for name, data in sorted(files.items()):
            info = zipfile.ZipInfo(name, date_time=(2026, 1, 1, 0, 0, 0))
            info.external_attr = 0o644 << 16
            z.writestr(info, data)


def make_7z(path: Path, files: dict[str, bytes], cwd: Path) -> None:
    raw = cwd / "sevenz-in"
    raw.mkdir(parents=True, exist_ok=True)
    for name, data in files.items():
        (raw / name).write_bytes(data)
    path.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run(
        ["7z", "a", "-bd", "-y", str(path), *sorted(files)],
        cwd=raw,
        check=True,
        stdout=subprocess.DEVNULL,
    )


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--dir", type=Path, required=True)
    ap.add_argument("--platform", choices=["windows", "macos"], required=True)
    ap.add_argument("--bad-binary", action="store_true")
    ap.add_argument("--bad-published", action="store_true")
    ap.add_argument("--bad-source", action="store_true")
    ap.add_argument("--no-license", action="store_true")
    ap.add_argument("--short-commit", action="store_true")
    ap.add_argument("--record-mismatch", action="store_true")
    ap.add_argument("--marker-mismatch", action="store_true")
    ap.add_argument("--missing-patch", action="store_true")
    ap.add_argument("--repack-source", action="store_true")
    ap.add_argument("--content-mismatch", action="store_true")
    args = ap.parse_args()
    d = args.dir.resolve()
    d.mkdir(parents=True, exist_ok=True)

    if args.platform == "windows":
        write_windows(d, args)
    else:
        write_macos(d, args)
    return 0


def write_windows(d: Path, a) -> None:
    src = d / "src"
    src.mkdir(parents=True, exist_ok=True)

    mpv_files = {
        "mpv-x/MPV_VERSION": b"0.42.0\n",
        "mpv-x/LICENSE.GPL": b"GNU GENERAL PUBLIC LICENSE Version 2\n",
    }
    if a.no_license:
        mpv_files = {"mpv-x/MPV_VERSION": b"0.42.0\n"}
    mpv_tar = d / "mpv.tar.gz"
    write_tar_gz(mpv_tar, mpv_files)

    ff_files = {
        "FFmpeg-x/libavformat/version_major.h": b"#define LIBAVFORMAT_VERSION_MAJOR 63\n",
        "FFmpeg-x/libavformat/version.h": (
            b"#define LIBAVFORMAT_VERSION_MINOR 21\n"
            b"#define LIBAVFORMAT_VERSION_MICRO 100\n"
        ),
        "FFmpeg-x/COPYING.GPLv3": b"GNU GENERAL PUBLIC LICENSE Version 3\n",
    }
    ff_tar = d / "ffmpeg.tar.gz"
    write_tar_gz(ff_tar, ff_files)

    dll = b"fake-pe libavformat 63.21.100 -Duchardet=enabled"
    if a.marker_mismatch:
        dll = b"fake-pe libavformat 0.0.0"
    bin_7z = d / "mpv-dev.7z"
    make_7z(bin_7z, {"libmpv-2.dll": dll, "libmpv.dll.a": b"fake-import-lib"}, src)

    wf = (
        "jobs:\n"
        "  build:\n"
        "    steps:\n"
        "      - uses: actions/checkout@v7\n"
        "      - uses: actions/checkout@v7\n"
        "        with:\n"
        "          repository: shinchiro/mpv-winbuild-cmake\n"
        "          path: mpv-winbuild-cmake\n"
        "          fetch-depth: 0\n"
    )
    record_tar = d / "record.tar.gz"
    write_tar_gz(
        record_tar,
        {
            ".github/workflows/mpv.yml": wf.encode(),
            "build.sh": b"#!/bin/bash\necho fake build script\n",
            "LICENSE": b"MIT License\n",
            "patch/0001-fake.patch": b"--- a\n+++ b\n",
        },
    )

    published = d / "sha256.txt"
    published.write_text(
        f"{'0' * 64 if a.bad_published else sha(bin_7z)}  {bin_7z.name}\n", encoding="utf-8"
    )

    binary_sha = ("0" * 64) if a.bad_binary else sha(bin_7z)
    component_sha = ("0" * 64) if a.bad_source else sha(ff_tar)
    mv_commit = "6a98198312" if a.short_commit else MPV_COMMIT
    release = {
        "tag_name": "fixture",
        "body": f"**MPV Git commit**: https://github.com/mpv-player/mpv/commit/{MPV_COMMIT}\nCompiler: clang\n",
        "assets": [
            {"name": bin_7z.name, "digest": f"sha256:{sha(bin_7z)}"},
            {"name": "ffmpeg-x86_64-git-f45a79f62.7z", "digest": "sha256:" + "1" * 64},
        ],
    }
    (d / "release.json").write_text(json.dumps(release), encoding="utf-8")

    statement = {
        "_type": "https://in-toto.io/Statement/v1",
        "subject": [{"name": bin_7z.name, "digest": {"sha256": sha(bin_7z)}}],
        "predicateType": "https://slsa.dev/provenance/v1",
        "predicate": {
            "buildDefinition": {
                "buildType": "https://actions.github.io/buildtypes/workflow/v1",
                "externalParameters": {
                    "workflow": {
                        "ref": "refs/heads/main",
                        "repository": "https://github.com/zhongfly/mpv-winbuild",
                        "path": ".github/workflows/mpv.yml",
                    }
                },
                "resolvedDependencies": [
                    {
                        "uri": "git+https://github.com/zhongfly/mpv-winbuild@refs/heads/main",
                        "digest": {"gitCommit": WIN_COMMIT},
                    }
                ],
            }
        },
    }
    att = {
        "attestations": [
            {
                "bundle": {
                    "dsseEnvelope": {
                        "payload": base64.b64encode(json.dumps(statement).encode()).decode()
                    }
                }
            }
        ]
    }
    (d / "attestation.json").write_text(json.dumps(att), encoding="utf-8")
    (d / "ffmpeg-commit.json").write_text(json.dumps({"sha": WIN_FFMPEG}), encoding="utf-8")

    lock = f"""
schema = 1
tool_version = "1"
archive_name = "fixture-native-sources"

[platforms.windows]
label = "fixture windows"
release_tag = "fixture"
release_json_url = "file://{d}/release.json"
allow_incomplete_source = true

[platforms.windows.binary]
name = "{bin_7z.name}"
url = "file://{bin_7z}"
size = {bin_7z.stat().st_size}
sha256 = "{binary_sha}"

[platforms.windows.published_checksums]
name = "{published.name}"
url = "file://{published}"
sha256 = "{sha(published)}"

[platforms.windows.attestation]
url = "file://{d}/attestation.json"
subject_name = "{bin_7z.name}"
subject_sha256 = "{sha(bin_7z)}"
workflow_path = ".github/workflows/mpv.yml"
workflow_ref = "refs/heads/main"
builder_commit = "{WIN_COMMIT}"

[platforms.windows.build_record]
repo = "zhongfly/mpv-winbuild"
commit = "{WIN_COMMIT}"
url = "file://{record_tar}"
sha256 = "{sha(record_tar)}"
required_files = [".github/workflows/mpv.yml", "build.sh", "LICENSE"]

[[platforms.windows.components]]
name = "mpv"
version = "0.42.0"
commit = "{mv_commit}"
url = "file://{mpv_tar}"
sha256 = "{sha(mpv_tar)}"
role = "distributed"
license_required = true
provenance = "ATTESTED_RELEASE_METADATA"

[[platforms.windows.components]]
name = "ffmpeg"
version = "git-f45a79f62"
commit = "{WIN_FFMPEG}"
short_commit = "f45a79f62"
commit_api_url = "file://{d}/ffmpeg-commit.json"
url = "file://{ff_tar}"
sha256 = "{component_sha}"
role = "distributed-static"
license_required = true
provenance = "ATTESTED_RELEASE_METADATA"

[[platforms.windows.derived]]
id = "ffmpeg-libavformat-version"
component = "ffmpeg"
files = ["libavformat/version_major.h", "libavformat/version.h"]
defines = ["LIBAVFORMAT_VERSION_MAJOR", "LIBAVFORMAT_VERSION_MINOR", "LIBAVFORMAT_VERSION_MICRO"]
join = "."
scan_asset = "{bin_7z.name}"
scan_member_suffix = "/libmpv-2.dll"
regex = "libavformat (\\\\d+)\\\\.(\\\\d+)\\\\.(\\\\d+)"
join_regex = "."

[[platforms.windows.gaps]]
id = "fixture-unarchived-static-deps"
components = ["dav1d"]
what_missing = "fixture: 其余静态依赖没有源码"
why_blocking = "fixture: GPL 需要全部成分"
alternatives = ["fixture: 自建并固定全部依赖"]
"""
    (d / "sources.lock").write_text(lock, encoding="utf-8")
    # 让测试拿到真值，便于断言
    (d / "meta.json").write_text(
        json.dumps(
            {
                "binary_sha": sha(bin_7z),
                "published_sha": sha(published),
                "mpv_sha": sha(mpv_tar),
                "ffmpeg_sha": sha(ff_tar),
                "record_sha": sha(record_tar),
            }
        ),
        encoding="utf-8",
    )


def write_macos(d: Path, a) -> None:
    src = d / "src"
    src.mkdir(parents=True, exist_ok=True)

    mpv_tar = d / "mpv.tar.gz"
    mpv_license = b"GNU GENERAL PUBLIC LICENSE Version 2\n"
    mpv_files = {"mpv-0.42.0/MPV_VERSION": b"1.0.0\n", "mpv-0.42.0/LICENSE.GPL": mpv_license}
    if a.no_license:
        mpv_files = {"mpv-0.42.0/MPV_VERSION": b"1.0.0\n"}
    write_tar_gz(mpv_tar, mpv_files)
    mpv_bytes_sha = sha(mpv_tar)
    mpv_content_sha = collect.content_sha256(mpv_tar)
    if a.content_mismatch:
        mpv_content_sha = "0" * 64

    ff_tar = d / "ffmpeg.tar.xz"
    # 用 tar.gz 内容但文件名 .tar.xz 会让 tarfile 按内容自动识别；为清晰用 gz 后缀
    ff_tar = d / "ffmpeg.tar.gz"
    write_tar_gz(
        ff_tar,
        {
            "ffmpeg-9.9/RELEASE": b"9.9\n",
            "ffmpeg-9.9/COPYING.LGPLv3": b"GNU LESSER GENERAL PUBLIC LICENSE Version 3\n",
        },
    )

    patch = d / "used.patch"
    patch.write_text("--- a\n+++ b\n", encoding="utf-8")

    mpv_member = b"Mach-O fake 1.0.0 -Dgpl=false libplacebo 9.9"
    av_member = b"Mach-O fake video-default-9.9 --disable-gpl --disable-nonfree --enable-version3"
    if a.marker_mismatch:
        av_member = b"Mach-O fake video-default-1.2.3 --disable-gpl"
    mpv_zip = d / "Mpv.zip"
    write_zip(mpv_zip, {"Mpv.xcframework/macos/Mpv.framework/Versions/A/Mpv": mpv_member})
    av_zip = d / "Avcodec.zip"
    write_zip(av_zip, {"Avcodec.xcframework/macos/Avcodec.framework/Versions/A/Avcodec": av_member})

    record_sha_url = f"file://{mpv_tar}"
    record_ver = "9.9.9" if a.record_mismatch else "1.0.0"
    record_lock = f"""{{
  mpv = {{
    version = "{record_ver}";
    url = "{record_sha_url}";
    sha256 = "{sha(mpv_tar)}";
  }};
  ffmpeg = {{
    version = "9.9";
    url = "file://{ff_tar}";
    sha256 = "{sha(ff_tar)}";
  }};
  unused = {{
    version = "1";
    url = "file:///nonexistent";
    sha256 = "{'0' * 64}";
  }};
}}
"""
    record_tar = d / "record.tar.gz"
    write_tar_gz(
        record_tar,
        {
            "darwin/README.md": b"fixture\n",
            "darwin/packages.lock.nix": record_lock.encode(),
            "darwin/scripts/licence_gate.sh": b"#!/bin/sh\nexit 0\n",
            "darwin/patches/used.patch": patch.read_bytes(),
            "darwin/nix/packages/mk-out-archive/default.nix": (
                b'callPackage ../mk-out-xcframeworks/default.nix { }\n'
            ),
            "darwin/nix/packages/mk-out-xcframeworks/default.nix": (
                b'callPackage ../mk-out-frameworks/default.nix { }\n'
            ),
            "darwin/nix/packages/mk-out-frameworks/default.nix": (
                b'callPackage ../mk-pkg-mpv/default.nix { }\n'
            ),
            "darwin/nix/packages/mk-pkg-mpv/default.nix": (
                b'name = "mpv";\npackageLock = (import ../../../packages.lock.nix).${name};\n'
                b'patch -p1 <${../../../patches/used.patch}\n'
                b'callPackage ../mk-pkg-ffmpeg/default.nix { }\n'
            ),
            "darwin/nix/packages/mk-pkg-ffmpeg/default.nix": (
                b'name = "ffmpeg";\npackageLock = (import ../../../packages.lock.nix).${name};\n'
            ),
            # 存在但不可达：collect 不应要求归档它
            "darwin/nix/packages/mk-pkg-unused/default.nix": (
                b'name = "unused";\npackageLock = (import ../../../packages.lock.nix).${name};\n'
            ),
        },
    )

    published = d / "checksums.txt"
    published.write_text(
        f"{'0' * 64 if a.bad_published else sha(mpv_zip)}  {mpv_zip.name}\n"
        f"{sha(av_zip)}  {av_zip.name}\n",
        encoding="utf-8",
    )

    binary_sha = ("0" * 64) if a.bad_binary else sha(mpv_zip)
    if a.bad_source:
        mpv_bytes_sha = "0" * 64
        mpv_content_sha = "0" * 64
    release = {
        "tag_name": "fixture",
        "body": f"mpv v1.0.0, FFmpeg 9.9, sources at {MAC_COMMIT}\n",
        "assets": [
            {"name": mpv_zip.name, "digest": f"sha256:{sha(mpv_zip)}"},
            {"name": av_zip.name, "digest": f"sha256:{sha(av_zip)}"},
        ],
    }
    (d / "release.json").write_text(json.dumps(release), encoding="utf-8")
    (d / "tagref.json").write_text(
        json.dumps({"object": {"type": "commit", "sha": MAC_COMMIT}}), encoding="utf-8"
    )

    patches = "" if a.missing_patch else f"""
[[platforms.macos.patches]]
name = "used.patch"
url = "file://{patch}"
sha256 = "{sha(patch)}"
"""
    lock = f"""
schema = 1
tool_version = "1"
archive_name = "fixture-native-sources"

[platforms.macos]
label = "fixture macos"
release_tag = "fixture"
release_json_url = "file://{d}/release.json"
tag_ref_url = "file://{d}/tagref.json"
allow_incomplete_source = false

[[platforms.macos.assets]]
name = "{mpv_zip.name}"
url = "file://{mpv_zip}"
sha256 = "{binary_sha}"
size = {mpv_zip.stat().st_size}

[[platforms.macos.assets]]
name = "{av_zip.name}"
url = "file://{av_zip}"
sha256 = "{sha(av_zip)}"

[platforms.macos.published_checksums]
name = "{published.name}"
url = "file://{published}"
sha256 = "{sha(published)}"

[platforms.macos.build_record]
repo = "labyrinth-apps/libmpv-builds"
commit = "{MAC_COMMIT}"
url = "file://{record_tar}"
sha256 = "{sha(record_tar)}"
required_files = ["darwin/README.md", "darwin/packages.lock.nix", "darwin/scripts/licence_gate.sh"]
record_lock_path = "darwin/packages.lock.nix"
record_package_glob = "darwin/nix/packages/mk-pkg-*/default.nix"

[[platforms.macos.components]]
name = "mpv"
version = "1.0.0"
nix_attr = "mpv"
url = "file://{mpv_tar}"
sha256 = "{mpv_bytes_sha}"
content_sha256 = "{mpv_content_sha}"
role = "distributed"
license_required = true
provenance = "VERIFIED_BUILD_RECORD"

[[platforms.macos.components]]
name = "ffmpeg"
version = "9.9"
nix_attr = "ffmpeg"
url = "file://{ff_tar}"
sha256 = "{sha(ff_tar)}"
role = "distributed-static"
license_required = true
provenance = "VERIFIED_BUILD_RECORD"
{patches}
[[platforms.macos.derived]]
id = "mpv-version"
component = "mpv"
files = ["MPV_VERSION"]
scan_asset = "{mpv_zip.name}"
scan_member_suffix = "/Mpv.framework/Versions/A/Mpv"
regex = "(1\\\\.0\\\\.0)"

[[platforms.macos.derived]]
id = "ffmpeg-release"
component = "ffmpeg"
files = ["RELEASE"]
scan_asset = "{av_zip.name}"
scan_member_suffix = "/Avcodec.framework/Versions/A/Avcodec"
regex = "video-default-(9\\\\.9)"

[[platforms.macos.binary_checks]]
asset = "{mpv_zip.name}"
member_suffix = "/Mpv.framework/Versions/A/Mpv"
needles = ["-Dgpl=false"]
note = "fixture mpv gpl off"

[[platforms.macos.binary_checks]]
asset = "{av_zip.name}"
member_suffix = "/Avcodec.framework/Versions/A/Avcodec"
needles = ["--disable-gpl", "--disable-nonfree", "--enable-version3"]
note = "fixture ffmpeg lgpl"
"""
    (d / "sources.lock").write_text(lock, encoding="utf-8")
    if a.repack_source:
        write_tar_gz(mpv_tar, mpv_files, gz_mtime=123456789)
        assert sha(mpv_tar) != mpv_bytes_sha, "repack 没有改变字节"
        assert collect.content_sha256(mpv_tar) == mpv_content_sha, "repack 改变了内容"
    (d / "meta.json").write_text(
        json.dumps(
            {
                "binary_sha": sha(mpv_zip),
                "published_sha": sha(published),
                "mpv_sha": mpv_bytes_sha,
                "ffmpeg_sha": sha(ff_tar),
                "record_sha": sha(record_tar),
                "patch_sha": sha(patch),
            }
        ),
        encoding="utf-8",
    )


if __name__ == "__main__":
    sys.exit(main())
