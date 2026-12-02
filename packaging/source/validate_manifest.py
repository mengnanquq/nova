#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""严格校验 AppImage 的 bundled-libraries.txt。

清单是逐库许可证/源码归档的唯一索引，所以这里不做“尽力而为”：
任何未知占位、空列、坏 sha256、列内空白、同名不同 hash 都直接失败。
输出是规范化后的 4 列 TSV（注释保留一行说明），供后续步骤使用。
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

HEX64 = re.compile(r"^[0-9a-fA-F]{64}$")
UNKNOWN = {"未知", "unknown", "?", "n/a", "none", "-", "todo", "tbd"}
SAFE_NAME = re.compile(r"^[^\s/\\\t]+$")
SAFE_FIELD = re.compile(r"^[^\s\t]+$")


def die(msg: str, lineno: int | None = None) -> None:
    where = f"第 {lineno} 行：" if lineno else ""
    print(f"xx  manifest：{where}{msg}", file=sys.stderr)
    raise SystemExit(1)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--input", required=True, help="bundled-libraries.txt（- 表示 stdin）")
    ap.add_argument("--output", required=True, help="规范化后的 TSV；失败时不写")
    args = ap.parse_args()

    if args.input == "-":
        text = sys.stdin.read()
    else:
        p = Path(args.input)
        if not p.is_file():
            die(f"输入文件不存在：{p}")
        text = p.read_text(encoding="utf-8", errors="strict")

    rows: dict[str, tuple[str, str, str, str]] = {}
    order: list[str] = []
    for lineno, raw in enumerate(text.splitlines(), 1):
        line = raw.rstrip("\r")
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        cols = line.split("\t")
        if len(cols) != 4:
            die(f"必须是 4 列（文件名<TAB>sha256<TAB>包<TAB>版本），实际 {len(cols)} 列：{line!r}", lineno)
        name, digest, pkg, ver = (c.strip() for c in cols)
        if not SAFE_NAME.match(name):
            die(f"文件名含空白或路径分隔符：{name!r}", lineno)
        if not SAFE_FIELD.match(pkg) or pkg.lower() in UNKNOWN:
            die(f"包名未知/为空/含空白：{pkg!r}", lineno)
        if not SAFE_FIELD.match(ver) or ver.lower() in UNKNOWN:
            die(f"版本未知/为空/含空白：{ver!r}", lineno)
        if not HEX64.match(digest):
            die(f"sha256 不是 64 位十六进制：{digest!r}", lineno)
        digest = digest.lower()
        entry = (name, digest, pkg, ver)
        if name in rows and rows[name] != entry:
            old = rows[name]
            die(
                "重复的文件名给出了不同来源："
                f"{name!r} 已有 {old[1]} / {old[2]} {old[3]}，"
                f"本行是 {digest} / {pkg} {ver}",
                lineno,
            )
        if name not in rows:
            order.append(name)
        rows[name] = entry

    if not rows:
        die("清单里没有条目（只有注释/空行）")

    out = Path(args.output)
    out.parent.mkdir(parents=True, exist_ok=True)
    tmp = out.with_name(out.name + f".tmp.{__import__('os').getpid()}")
    with tmp.open("w", encoding="utf-8", newline="\n") as fh:
        fh.write("# 规范化清单：文件名<TAB>sha256<TAB>包<TAB>版本\n")
        for name in sorted(order):
            fh.write("\t".join(rows[name]) + "\n")
    tmp.replace(out)
    print(f"==> manifest：{len(rows)} 个库通过严格校验", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
