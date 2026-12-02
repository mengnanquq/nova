#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""校验 Debian .dsc 里列出的每个文件（大小 + sha256），输出 JSON。

`apt-get source` 会验证 Sources 索引，但之后文件在磁盘上可能被换掉；这里在
归档前对 .dsc 的 Checksums-Sha256 重新逐文件核对，任何缺失/大小/hash 不符都失败。
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
from pathlib import Path

HEX64 = re.compile(r"^[0-9a-f]{64}$")


def die(msg: str) -> None:
    print(f"xx dsc：{msg}", file=sys.stderr)
    raise SystemExit(1)


def strip_clearsign(text: str) -> str:
    lines = text.splitlines()
    if lines and lines[0].startswith("-----BEGIN PGP SIGNED MESSAGE-----"):
        # 去掉 armor 头（直到第一个空行）与签名块。
        i = 1
        while i < len(lines) and lines[i].strip():
            i += 1
        lines = lines[i + 1:]
        cut = next((n for n, line in enumerate(lines)
                    if line.startswith("-----BEGIN PGP SIGNATURE-----")), len(lines))
        lines = lines[:cut]
    return "\n".join(lines)


def paragraphs(text: str) -> list[dict[str, str]]:
    out: list[dict[str, str]] = []
    for block in re.split(r"\n\s*\n", text.strip()):
        fields: dict[str, str] = {}
        last = None
        for line in block.splitlines():
            if line.startswith((" ", "\t")) and last:
                fields[last] += "\n" + line.strip()
            elif ":" in line:
                k, v = line.split(":", 1)
                last = k.strip()
                fields[last] = v.strip()
        if fields:
            out.append(fields)
    return out


def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--dir", required=True)
    ap.add_argument("--dsc", required=True)
    args = ap.parse_args()

    base = Path(args.dir)
    dsc = base / args.dsc
    if not dsc.is_file():
        die(f".dsc 不存在：{dsc}")
    fields = paragraphs(strip_clearsign(dsc.read_text(encoding="utf-8", errors="strict")))[0]
    for key in ("Source", "Version", "Format"):
        if not fields.get(key):
            die(f".dsc 缺 {key}")
    checks = fields.get("Checksums-Sha256")
    if not checks:
        die(".dsc 缺 Checksums-Sha256")

    listed: dict[str, tuple[str, int]] = {}
    for line in checks.splitlines():
        if not line.strip():
            continue
        parts = line.split()
        if len(parts) != 3:
            die(f"Checksums-Sha256 行不是 3 列：{line!r}")
        digest, size, name = parts
        if not HEX64.match(digest):
            die(f"sha256 不合法：{digest!r}")
        if not size.isdigit():
            die(f"大小不合法：{size!r}")
        if name.startswith("/") or ".." in Path(name).parts:
            die(f"文件名逃逸：{name!r}")
        listed[name] = (digest, int(size))

    files_field = fields.get("Files", "")
    files_lines = {line.split()[-1] for line in files_field.splitlines() if line.split()}
    missing_refs = files_lines - set(listed)
    if missing_refs:
        die(f"Files 里有文件没有 sha256：{sorted(missing_refs)}")

    out_files = []
    for name, (digest, size) in sorted(listed.items()):
        p = base / name
        if not p.is_file():
            die(f"缺文件：{name}")
        actual_size = p.stat().st_size
        if actual_size != size:
            die(f"{name} 大小不符：.dsc {size}，实际 {actual_size}")
        actual = sha256(p)
        if actual != digest:
            die(f"{name} sha256 不符：.dsc {digest}，实际 {actual}")
        out_files.append({"name": name, "size": size, "sha256": digest})

    info = {
        "source": fields.get("Source"),
        "version": fields.get("Version"),
        "format": fields.get("Format"),
        "dsc": args.dsc,
        "dsc_sha256": sha256(dsc),
        "files": out_files,
    }
    print(json.dumps(info, ensure_ascii=False, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
