#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""把清单里的二进制包/版本解析成 Debian 源码包/源码版本。

只读 `apt-cache show` / `apt-cache showsrc`，不下载、不执行维护者脚本。
失败条件：二进制版本不在缓存、找不到源码版本、Source/Binary 对不上。
输出（stdout）：源码包<TAB>源码版本<TAB>二进制包
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys


def apt_cache(*args: str) -> str:
    try:
        return subprocess.run(
            ["apt-cache", *args], check=True, capture_output=True, text=True
        ).stdout
    except FileNotFoundError:
        print("xx apt：找不到 apt-cache", file=sys.stderr)
        raise SystemExit(1)
    except subprocess.CalledProcessError:
        return ""


def paragraphs(text: str) -> list[dict[str, str]]:
    out: list[dict[str, str]] = []
    for block in re.split(r"\n\s*\n", text.strip()):
        if not block.strip():
            continue
        fields: dict[str, str] = {}
        last = None
        for line in block.splitlines():
            if line.startswith((" ", "\t")) and last:
                fields[last] += "\n" + line.strip()
            elif ":" in line:
                key, val = line.split(":", 1)
                last = key.strip()
                fields[last] = val.strip()
        out.append(fields)
    return out


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--pkg", required=True)
    ap.add_argument("--ver", required=True)
    args = ap.parse_args()

    shows = paragraphs(apt_cache("show", args.pkg))
    match = next((p for p in shows if p.get("Version") == args.ver), None)
    if match is None:
        print(f"xx apt：{args.pkg}={args.ver} 不在 apt 缓存里（二进制版本不匹配）", file=sys.stderr)
        return 1

    source_field = match.get("Source", "")
    m = re.match(r"^([^ ]+)(?: \(([^)]+)\))?$", source_field)
    if m:
        src, srcver = m.group(1), m.group(2)
    else:
        src, srcver = args.pkg, None
    if not src:
        src = args.pkg

    candidates: list[str] = []
    if srcver:
        candidates.append(srcver)
    else:
        candidates.append(args.ver)
        # binNMU：二进制版本多 +bN，源码版本没有。
        stripped = re.sub(r"\+b\d+$", "", args.ver)
        if stripped != args.ver:
            candidates.append(stripped)

    src_info = paragraphs(apt_cache("showsrc", src))
    for cand in candidates:
        for p in src_info:
            if p.get("Version") != cand:
                continue
            binaries = {b.strip() for b in p.get("Binary", "").split(",") if b.strip()}
            if binaries and args.pkg not in binaries:
                continue
            print(f"{src}\t{cand}\t{args.pkg}")
            return 0

    print(
        f"xx apt：{args.pkg}={args.ver} 找不到对应源码包 {src}（候选版本 {candidates}；"
        f"showsrc 返回 {[p.get('Version') for p in src_info]}）",
        file=sys.stderr,
    )
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
