#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# 静态 lint：`$VAR` 后面**紧跟非 ASCII 字节**的写法必须改成 `${VAR}`。
#
# 为什么要拦：macOS /bin/bash 3.2 在非 UTF-8 locale（`LC_ALL=C`）下，会把
# `$BEFORE（` 里多字节字符的首字节当成变量名的一部分，于是去查一个根本不存在的
# `BEFORE…`；配上 `set -u` 就是
#     native_smoke_gate.sh: line 162: BEFORE…: unbound variable
# （真实 CI：run 46933681168，macos-lint 直接红）。`${VAR}` 有右花括号收口，
# 任何 locale、任何 bash 版本都安全。
#
# 扫描范围：packaging/ 下所有 .sh + .github/ 下所有 .yml/.yaml（run: 块也是 shell）。
# 规则：
#   - 只看**会展开**的位置（双引号内、无引号处）；单引号里的字面量不动；
#   - 跳过注释与 `<<'X'` 这类**带引号**的 heredoc（它们不展开，改了会改显示文本）；
#     无引号 heredoc（`<<X`）会展开，照扫；
#   - `${VAR}` 形式天然安全，不报。
#
# 放在 packaging/macos/tests/ 是因为这个坑只在 macOS 的 bash 3.2 上炸；但它扫的是
# 整棵树，所以两个 lint job（ubuntu / macOS）都会跑它。
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
cd "$ROOT"
exec python3 - <<'PY'
import pathlib
import sys


def is_name_byte(b: int) -> bool:
    """变量名字符只认 ASCII——高字节一律不进名字，这样名字后面紧跟的高字节会被看见。"""
    return b == 0x5F or 0x30 <= b <= 0x39 or 0x41 <= b <= 0x5A or 0x61 <= b <= 0x7A


def scan_line(line: bytes, lineno: int, path, hits, specs):
    """扫一行；命中写进 hits，发现的 heredoc 规格（分隔符, 是否字面量）写进 specs。"""
    i, n, state = 0, len(line), "N"
    while i < n:
        c = line[i]
        if state == "S":  # 单引号：不展开
            if c == 0x27:
                state = "N"
            i += 1
            continue
        if state == "D":  # 双引号：会展开
            if c == 0x5C:
                i += 2
                continue
            if c == 0x22:
                state = "N"
                i += 1
                continue
            if c == 0x24:
                i = scan_expand(line, i, lineno, path, hits)
                continue
            i += 1
            continue
        # 无引号
        if c == 0x23:  # 注释到行尾
            break
        if c == 0x27:
            state = "S"
            i += 1
            continue
        if c == 0x22:
            state = "D"
            i += 1
            continue
        if c == 0x5C:
            i += 2
            continue
        if c == 0x3C and line[i : i + 2] == b"<<":
            if line[i : i + 3] == b"<<<":  # here-string，不是 heredoc
                i += 3
                continue
            j = i + 2
            if j < n and line[j] == 0x2D:  # <<-
                j += 1
            if j < n and line[j] == 0x27:  # <<'WORD'：字面量，分隔符不含引号
                k = line.find(b"'", j + 1)
                if k != -1:
                    specs.append((line[j + 1 : k], True))
                    i = k + 1
                    continue
            elif j < n and line[j] == 0x22:  # <<"WORD"：字面量
                k = line.find(b'"', j + 1)
                if k != -1:
                    specs.append((line[j + 1 : k], True))
                    i = k + 1
                    continue
            elif j < n and line[j] == 0x5C:  # <<\WORD：字面量
                k = j + 1
                while k < n and line[k] not in (0x20, 0x09, 0x3B, 0x26, 0x7C, 0x3E, 0x29):
                    k += 1
                if k > j + 1:
                    specs.append((line[j + 1 : k], True))
                i = k
                continue
            k = j
            while k < n and line[k] not in (0x20, 0x09, 0x3B, 0x26, 0x7C, 0x3E, 0x29):
                k += 1
            if k > j:
                specs.append((line[j:k], False))
            i = k
            continue
        if c == 0x24:
            i = scan_expand(line, i, lineno, path, hits)
            continue
        i += 1


def scan_expand(line, i, lineno, path, hits):
    """从 `$` 处开始，返回这个名字（含 `$`）扫完后的下标。"""
    n = len(line)
    j = i + 1
    if j < n and line[j] == 0x7B:  # ${VAR}：有右花括号收口，安全
        k = line.find(b"}", j)
        return (k + 1) if k != -1 else n
    if j < n and is_name_byte(line[j]):
        k = j
        while k < n and is_name_byte(line[k]):
            k += 1
        if k < n and line[k] >= 0x80:
            hits.append((path, lineno, line[j:k]))
        return k
    return j + 1


def main():
    root = pathlib.Path(".")
    files = sorted(
        set(root.glob("packaging/**/*.sh"))
        | set(root.glob(".github/**/*.sh"))
        | set(root.glob(".github/**/*.yml"))
        | set(root.glob(".github/**/*.yaml"))
    )
    if len(files) < 5:
        print(f"红：只扫到 {len(files)} 个文件——扫描本身失效了，别当通过")
        return 1

    hits = []
    for path in files:
        lines = path.read_bytes().split(b"\n")
        i = 0
        while i < len(lines):
            specs = []
            scan_line(lines[i], i + 1, path, hits, specs)
            i += 1
            while specs:
                delim, literal = specs.pop(0)
                while i < len(lines) and lines[i].strip() != delim:
                    if not literal:  # 无引号 heredoc 会展开，照扫
                        scan_line(lines[i], i + 1, path, hits, [])
                    i += 1
                i += 1  # 跳过分隔行

    if hits:
        for path, lineno, name in hits:
            var = name.decode("ascii", "replace")
            print(
                f"红：{path}:{lineno}：${var} 后面紧跟非 ASCII 字节——"
                f"bash 3.2 会把它当变量名的一部分，改成 ${{{var}}}"
            )
        print(f"共 {len(hits)} 处，扫了 {len(files)} 个文件")
        return 1
    print(f"OK：{len(files)} 个 shell 文件里没有「$VAR 后紧跟非 ASCII 字节」的写法")
    return 0


sys.exit(main())
PY
