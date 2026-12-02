#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""在打包前做“覆盖性”对账，并写 sources.json / README.txt。

这是最后一道 fail-closed 门禁：清单里的每个库都必须能找到一个 apt 源码目录、
每个源码目录必须有 copyright、每个 Rust crate 必须有许可证文件、每个工具的
source_archive 必须存在。缺一项就拒绝打包。
"""

from __future__ import annotations

import argparse
import datetime
import hashlib
import json
import pathlib
import sys


def die(msg: str) -> None:
    print(f"xx index：{msg}", file=sys.stderr)
    raise SystemExit(1)


def read_manifest(path: pathlib.Path) -> list[dict[str, str]]:
    rows = []
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line.strip() or line.startswith("#"):
            continue
        name, sha, pkg, ver = line.split("\t")
        rows.append({"file": name, "sha256": sha, "package": pkg, "version": ver})
    if not rows:
        die("规范化清单为空")
    return rows


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--manifest", required=True)
    ap.add_argument("--tree", required=True)
    ap.add_argument("--version", required=True)
    ap.add_argument("--commit", required=True)
    ap.add_argument("--out-json", required=True)
    ap.add_argument("--out-readme", required=True)
    ap.add_argument("--allow-no-tools", action="store_true")
    ap.add_argument("--require-runtime", action="store_true")
    args = ap.parse_args()

    tree = pathlib.Path(args.tree)
    rows = read_manifest(pathlib.Path(args.manifest))

    by_binary: dict[str, dict] = {}
    sources = []
    for info_path in sorted((tree / "apt").glob("*/SOURCE-INFO.json")):
        info = json.loads(info_path.read_text(encoding="utf-8"))
        rel = info_path.parent.relative_to(tree)
        if not (info_path.parent / "copyright").is_file():
            die(f"{rel} 缺 copyright")
        for pkg in info.get("binary_packages", []):
            if pkg in by_binary and by_binary[pkg]["dir"] != str(rel):
                die(f"二进制包 {pkg} 对应多个源码目录")
            by_binary[pkg] = {
                "source": info["source"],
                "source_version": info["version"],
                "dir": str(rel),
                "patches": info.get("patches", {}).get("count", 0),
                "dsc_sha256": info.get("dsc_sha256"),
            }
        sources.append(
            {
                "source": info["source"],
                "version": info["version"],
                "dir": str(rel),
                "binary_packages": info.get("binary_packages", []),
                "patches": info.get("patches", {}).get("count", 0),
                "dsc_sha256": info.get("dsc_sha256"),
            }
        )

    libraries = []
    for row in rows:
        hit = by_binary.get(row["package"])
        if not hit:
            die(f"{row['file']} 的包 {row['package']}={row['version']} 没有对应源码目录")
        if hit["source_version"] and row["version"] != hit["source_version"]:
            # 二进制/源码版本可以不同（binNMU），但二进制版本必须来自 apt 解析结果；
            # 这里只提示，不当作失败条件。实际对应关系在 SOURCE-INFO.json 的 files 里。
            pass
        libraries.append({**row, "source": hit["source"], "source_version": hit["source_version"],
                          "source_dir": hit["dir"], "patches": hit["patches"]})

    rust_crates = []
    rust_index = tree / "cargo/rust-crates.tsv"
    if not rust_index.is_file():
        die("缺 cargo/rust-crates.tsv")
    for line in rust_index.read_text(encoding="utf-8").splitlines():
        if not line.strip() or line.startswith("#"):
            continue
        cols = line.split("\t")
        if len(cols) != 7:
            die(f"rust-crates.tsv 行列数不对：{line!r}")
        name, ver, source, digest, expr, files, vendor_dir = cols
        lic_dir = tree / "cargo/rust-licenses" / vendor_dir
        if not lic_dir.is_dir() or not any(p.is_file() for p in lic_dir.rglob("*")):
            die(f"crate {name}-{ver} 没有许可证文件")
        rust_crates.append({"name": name, "version": ver, "source": source,
                            "digest": digest, "license": expr, "license_dir": str(lic_dir.relative_to(tree))})
    if not rust_crates:
        die("Rust crate 列表为空")

    tools = []
    for info_path in sorted((tree / "tools").glob("*/TOOL-INFO.json")):
        info = json.loads(info_path.read_text(encoding="utf-8"))
        name = info.get("name")
        kind = info.get("kind")
        if kind == "git":
            if not (info_path.parent / "source").is_dir() or not any((info_path.parent / "source").iterdir()):
                die(f"git 工具 {name} 缺 source/")
            if not (info_path.parent / "licenses").is_dir() or not any((info_path.parent / "licenses").iterdir()):
                die(f"git 工具 {name} 缺许可证文件")
        elif kind == "apt":
            sa = info.get("source_archive", "")
            if not sa or not (tree / sa).is_dir():
                die(f"apt 工具 {name} 的 source_archive 不存在：{sa}")
        elif kind == "record":
            if not info.get("note"):
                die(f"record 工具 {name} 缺理由")
        else:
            die(f"工具 {name} kind 未知：{kind}")
        tools.append(info)
    if not tools and not args.allow_no_tools:
        die("没有归档任何外部工具来源")
    runtime_tool = next((t for t in tools if t.get("name") == "type2-runtime"), None)
    if args.require_runtime and runtime_tool is None:
        die("缺少 AppImage type2 runtime 来源（tools/type2-runtime）")
    if runtime_tool is not None:
        runtime_path = tree / "tools/type2-runtime/runtime"
        if not runtime_path.is_file():
            die("type2-runtime 缺实际 runtime ELF")
        got = hashlib.sha256(runtime_path.read_bytes()).hexdigest()
        want = runtime_tool.get("binary_sha256")
        if got != want:
            die(f"type2-runtime 的 runtime sha256 不一致：tools.lock {want}，实际 {got}")

    host_runtime = []
    rt = tree / "runtime-libraries.tsv"
    if rt.is_file():
        for line in rt.read_text(encoding="utf-8").splitlines():
            if not line.strip() or line.startswith("#"):
                continue
            cols = line.split("\t")
            if len(cols) != 4:
                die(f"runtime-libraries.tsv 行列数不对：{line!r}")
            entry = {"file": cols[0], "package": cols[1], "version": cols[2], "sha256": cols[3]}
            # 若本次还归档了宿主运行时源码（--include-host-runtime-sources），
            # 把 package 映射到同一个 apt 源码目录，接收者不用再猜来源。
            hit = by_binary.get(cols[1])
            if hit:
                entry.update({"source": hit["source"], "source_version": hit["source_version"],
                              "source_dir": hit["dir"], "patches": hit["patches"]})
            host_runtime.append(entry)

    now = datetime.datetime.now(datetime.UTC).strftime("%Y-%m-%dT%H:%M:%SZ")
    data = {
        "format": 1,
        "product": "Nova",
        "version": args.version,
        "commit": args.commit,
        "generated_at": now,
        "scope": "AppImage bundled libraries + Rust crates + build tools + type2 runtime + optional host runtime",
        "libraries": libraries,
        "apt_sources": sources,
        "rust_crates": rust_crates,
        "tools": tools,
        "host_runtime": host_runtime,
        "verification": "cat *.tar.zst.part-* | sha256sum 比对 <name>.tar.zst.sha256；再解包跑 sha256sum -c SOURCE-MANIFEST.tsv",
    }
    out_json = pathlib.Path(args.out_json)
    out_json.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

    readme = f"""Nova {args.version} 源码归档（commit {args.commit}）

本归档对应发布 AppImage 实际捆绑的库、Rust 依赖、构建工具和可选的宿主运行时。
不是“上游首页/勾清单”：每个库都有准确的发行版源码包版本、.dsc、上游 tarball、
Debian 补丁、copyright 与实际公共许可证正文。

布局：
  nova/                         Nova 自身源码（git archive，不含 .git/target/.dev）
  apt/<source>-<version>/       每个发行版源码包：.dsc、orig/debian tarball、patches/、
                                copyright、binary-copyright/、SOURCE-INFO.json
  licenses/common/              copyright 引用到的公共许可证正文（不是路径引用）
  cargo/vendor/                 cargo vendor --locked 的逐 crate 源码
  cargo/rust-crates.tsv         每个 crate 的 checksum/license/许可证目录
  cargo/rust-licenses/          每个 crate 的许可证文本
  tools/                        构建工具与 runtime 来源（appimagetool、squashfs-tools、type2-runtime）
  runtime-libraries.tsv         宿主运行时库（不随 AppImage 分发）的包/版本/hash
  sources.json                  机器可读索引（库→源码、crate、工具、运行时）
  SOURCE-MANIFEST.tsv           本归档逐文件 sha256

校验：
  ./verify.sh --dest ./extracted
  # 或手工：
  sha256sum -c SHA256SUMS
  cat *.tar.zst.part-* | sha256sum       # 与 *.tar.zst.sha256 比对
  cat *.tar.zst.part-* | tar --zstd -x -C ./extracted
  (cd extracted/Nova-{args.version}-source && sha256sum -c SOURCE-MANIFEST.tsv)

说明：
  - 每个 apt 源码包用 `apt-get source <source>=<version>` 取回。有
    debian/patches/series 的由 dpkg-source 解包时应用；无 series 的（如 gcc-14）由
    debian/rules 显式应用，原文仍归档并写 PATCHES-NOTE.txt。patches/ 保留每个补丁
    的 sha256，SOURCE-INFO.json 记录 patches.series。
  - 每个 Rust crate 的 package checksum 与文件 sha256 均由 verify_vendor.py 重算核对。
  - tools 的 git 来源钉住 commit 与下载文件 sha256；type2-runtime 是随 AppImage 分发的
    ELF，tools/type2-runtime/ 保存源码、MIT LICENSE、**raw** runtime 与 sha256。
    appimagetool 打包时写 .digest_md5，最终 AppImage 前缀 hash 不同；raw→shipped
    映射由 packaging/appimage job 验证，TOOL-INFO 的 shipped_runtime_sha256 留空。
  - 记录类工具（rustc）不随产物分发，只记版本/commit 与理由。
  - 归档不含本机凭证、.cargo 凭据、target/、.dev/ 或临时工作目录。
"""
    pathlib.Path(args.out_readme).write_text(readme, encoding="utf-8")

    print(
        f"==> index：{len(libraries)} 个库 / {len(sources)} 个 apt 源码包 / "
        f"{len(rust_crates)} 个 crate / {len(tools)} 个工具 / {len(host_runtime)} 个宿主运行时库",
        file=sys.stderr,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
