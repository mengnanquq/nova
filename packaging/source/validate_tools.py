#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""校验外部工具/运行时来源锁（tools.lock）。

列：name<TAB>kind<TAB>source<TAB>ref<TAB>binary_sha256<TAB>note
kind：
  apt     source 是 Debian/Ubuntu 二进制包名，ref 是 candidate 或精确版本；
  git     source 是白名单里的 https git URL，ref 是 40 位 commit，必须是
          构建实际使用的那个 commit；binary_sha256 是下载到的工具文件 hash；
  record  仅用于不随产物分发的工具链（rustc 等），source/ref 记录版本，
          note 必须写清“不随产物分发”的理由。
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path
from urllib.parse import urlsplit

HEX40 = re.compile(r"^[0-9a-f]{40}$")
HEX64 = re.compile(r"^[0-9a-f]{64}$")
PKG = re.compile(r"^[a-z0-9][a-z0-9+.-]*$")
VERSION = re.compile(r"^[0-9A-Za-z.+:~-]+$")
KINDS = {"apt", "git", "record"}


def fail(msg: str) -> None:
    print(f"xx tools：{msg}", file=sys.stderr)
    raise SystemExit(1)


def norm_url(url: str) -> str:
    u = urlsplit(url)
    path = u.path.rstrip("/")
    if path.endswith(".git"):
        path = path[:-4]
    return f"https://{u.netloc.lower()}{path}"


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--file", required=True)
    ap.add_argument("--allowlist", required=True)
    ap.add_argument("--require", action="append", default=[])
    args = ap.parse_args()

    allow = Path(args.allowlist)
    if not allow.is_file():
        fail(f"allowlist 不存在：{allow}")
    git_allowed: set[str] = set()
    apt_mode = False
    for lineno, line in enumerate(allow.read_text(encoding="utf-8").splitlines(), 1):
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split()
        if len(parts) != 2:
            fail(f"allowlist 第 {lineno} 行不是两列：{line!r}")
        kind, value = parts
        if kind == "git":
            if not value.startswith("https://"):
                fail(f"allowlist 第 {lineno} 行的 git 源不是 https：{value}")
            git_allowed.add(norm_url(value))
        elif kind == "apt":
            apt_mode = True
        else:
            fail(f"allowlist 第 {lineno} 行有未知类型 {kind!r}")
    if not git_allowed and not apt_mode:
        fail("allowlist 为空")

    tools = Path(args.file)
    if not tools.is_file():
        fail(f"tools.lock 不存在：{tools}")

    seen: set[str] = set()
    rows = 0
    for lineno, raw in enumerate(tools.read_text(encoding="utf-8").splitlines(), 1):
        line = raw.rstrip("\r")
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        cols = line.split("\t")
        if len(cols) != 6:
            fail(f"第 {lineno} 行必须是 6 列，实际 {len(cols)} 列")
        name, kind, source, ref, digest, note = (c.strip() for c in cols)
        if not name or name in seen:
            fail(f"第 {lineno} 行工具名为空或重复：{name!r}")
        seen.add(name)
        rows += 1
        if kind not in KINDS:
            fail(f"第 {lineno} 行 kind 未知：{kind!r}（只允许 {sorted(KINDS)}）")
        if kind == "git":
            if not source.startswith("https://"):
                fail(f"{name}: git source 必须是 https URL")
            if urlsplit(source).username or urlsplit(source).password:
                fail(f"{name}: git URL 不能带用户名/密码")
            if norm_url(source) not in git_allowed:
                fail(f"{name}: git host/repo 不在白名单：{source}")
            if not HEX40.match(ref):
                fail(f"{name}: git ref 必须是 40 位 commit（当前 {ref!r}），不能写 main/tag/continuous")
            if not HEX64.match(digest):
                fail(f"{name}: git 工具必须给出构建实际使用文件的 sha256（当前 {digest!r}）")
        elif kind == "apt":
            if not PKG.match(source):
                fail(f"{name}: apt source 必须是二进制包名（当前 {source!r}）")
            if ref != "candidate" and not VERSION.match(ref):
                fail(f"{name}: apt ref 必须是 candidate 或精确版本（当前 {ref!r}）")
            if not apt_mode:
                fail(f"{name}: 使用了 apt，但 allowlist 没有 apt 条目")
        else:  # record
            if not source or not ref:
                fail(f"{name}: record 必须有 source 与 ref")
            if source.startswith(("http://", "https://")):
                fail(f"{name}: record 的 source 不能是 URL（它不是可归档来源）")
            if not note:
                fail(f"{name}: record 必须写理由（note 列为空）")
            if digest != "-":
                fail(f"{name}: record 的 binary_sha256 列必须是 -")
        if kind in {"apt", "git"} and not note:
            fail(f"{name}: 必须写 note，说明它在构建/运行中的角色")

    if rows == 0:
        fail("tools.lock 没有条目")
    for req in args.require:
        if req not in seen:
            fail(f"必需工具 {req!r} 不在 tools.lock 里")
    print(f"==> tools：{rows} 个来源通过校验（git {len(git_allowed)} 个白名单仓库）", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
