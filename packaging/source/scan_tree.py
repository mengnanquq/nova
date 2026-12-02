#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""对准备进源码归档的目录做安全/范围扫描。

- 拒绝绝对符号链接和逃逸到树外的链接；
- 拒绝任何 `.git` 目录、根级 `target/`、`.dev/`；
- 可选 `--canary`：在任意文件内容里搜索测试用 canary，命中即失败；
- 对我们自己生成的小型元数据文件检查是否含带用户名的 URL 凭证。
  上游源码里的测试夹具不在这个检查范围内（它们不是本地凭证），由 canary 负责抓
  真正从本机泄漏的值。
"""

from __future__ import annotations

import argparse
import os
import re
import sys
from pathlib import Path

CRED_URL = re.compile(rb"https?://[^/\s:@]+:[^/\s@]+@", re.IGNORECASE)
META_NAMES = {
    "sources.json",
    "SOURCE-MANIFEST.tsv",
    "README.txt",
    "SOURCE-INFO.json",
    "TOOL-INFO.json",
    "rust-crates.tsv",
    "runtime-libraries.tsv",
    "GIT-COMMIT.txt",
    "verify.sh",
    "SHA256SUMS",
    "PACK-INFO.json",
}


def die(msg: str) -> None:
    print(f"xx scan：{msg}", file=sys.stderr)
    raise SystemExit(1)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--tree", required=True)
    ap.add_argument("--canary", action="append", default=[])
    args = ap.parse_args()

    root = Path(args.tree).resolve()
    if not root.is_dir():
        die(f"目录不存在：{root}")

    canaries = [c.encode() for c in args.canary if c]
    problems = 0

    for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
        d = Path(dirpath)
        for name in list(dirnames):
            p = d / name
            if p.is_symlink():
                target = os.readlink(p)
                resolved = (p.parent / target).resolve()
                if os.path.isabs(target) or not str(resolved).startswith(str(root) + os.sep):
                    print(f"xx scan：符号链接逃逸：{p.relative_to(root)} -> {target}", file=sys.stderr)
                    problems += 1
                dirnames.remove(name)
                continue
            if name == ".git":
                print(f"xx scan：出现 .git 目录：{p.relative_to(root)}", file=sys.stderr)
                problems += 1
            if d == root and name in {"target", ".dev"}:
                print(f"xx scan：根目录出现构建目录 {name}/", file=sys.stderr)
                problems += 1

        for name in filenames:
            p = d / name
            rel = p.relative_to(root)
            if p.is_symlink():
                target = os.readlink(p)
                resolved = (p.parent / target).resolve()
                if os.path.isabs(target) or not str(resolved).startswith(str(root) + os.sep):
                    print(f"xx scan：符号链接逃逸：{rel} -> {target}", file=sys.stderr)
                    problems += 1
                continue
            try:
                data = p.read_bytes()
            except OSError as e:
                print(f"xx scan：读不了 {rel}：{e}", file=sys.stderr)
                problems += 1
                continue
            for c in canaries:
                if c in data:
                    print(f"xx scan：canary 命中 {rel}", file=sys.stderr)
                    problems += 1
                    break
            if p.name in META_NAMES:
                if CRED_URL.search(data):
                    print(f"xx scan：元数据里有带用户名的 URL：{rel}", file=sys.stderr)
                    problems += 1

    if problems:
        die(f"{problems} 项问题，拒绝打包")
    print(f"==> scan：{root} 通过（{len(canaries)} 个 canary）", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
