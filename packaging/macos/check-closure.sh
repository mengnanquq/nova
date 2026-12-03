#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# macOS 动态库闭包检查：给定一批 Mach-O（可执行文件或随包框架），逐个 `otool -L`，
# 要求每一条依赖要么是**系统路径**（`/usr/lib`、`/System`，在 dyld 共享缓存里，不看文件），
# 要么能在**随包目录**里按路径后缀找到。找不到就退出 2，拒绝出包。
#
# 另外检查随包 dylib 的 install id：必须是 `@rpath/…`。绝对路径的 id 是构建机上的
# 路径，用户机器上一定找不到，这种包发出去就是坏的。
#
# 只用 bash 3.2 就能跑的写法（macOS 自带 /bin/bash 是 3.2）。
# 退出码：0 通过；1 用法/工具错误；2 有未解析项或 id 不合规。

set -euo pipefail

usage() {
    cat <<'USAGE'
usage: check-closure.sh [--bundle <dir>] [<macho> ...]

  --bundle <dir>   随包目录（.app 的 Contents 或 Frameworks），在里面按路径后缀找依赖
USAGE
}

BUNDLES=()
FILES=()
while [ $# -gt 0 ]; do
    case "$1" in
    --bundle)
        BUNDLES+=("${2:?--bundle 需要一个路径}")
        shift 2
        ;;
    -h | --help)
        usage
        exit 0
        ;;
    *)
        FILES+=("$1")
        shift
        ;;
    esac
done

if [ "${#FILES[@]}" -eq 0 ]; then
    usage >&2
    exit 1
fi
if [ "${#BUNDLES[@]}" -eq 0 ]; then
    echo "错误：至少要给一个 --bundle 目录" >&2
    exit 1
fi
if ! command -v otool >/dev/null 2>&1; then
    echo "错误：缺 otool（只能在 macOS 上跑）" >&2
    exit 1
fi

FAIL=0

# 在随包目录里找路径以 $suffix 结尾的文件（framework 里多是符号链接，所以 -type f/-type l 都找）。
find_in_bundle() {
    local suffix="$1" dir found=""
    for dir in "${BUNDLES[@]}"; do
        found="$(find "$dir" \( -type f -o -type l \) -path "*${suffix}" -print -quit 2>/dev/null || true)"
        if [ -n "$found" ]; then
            printf '%s' "$found"
            return 0
        fi
    done
    return 1
}

# `otool -D` 的输出：每个架构先一行「<path>:」或「<path> (architecture xxx):」标题，
# 后面若有 install id 就跟一行 id（可执行文件没有）。只取非标题行。
# run 47003508394：fat 可执行文件的第二行是另一个架构的标题，旧实现 sed -n 2p 把它当 id。
macho_ids() {
    otool -D "$1" | awk -v f="$1" '
        index($0, f) == 1 && /:$/ { next }
        { sub(/^[[:space:]]+/, ""); if ($0 != "") print }'
}

check_id() {
    local file="$1" id base
    base="$(basename "$file")"
    local rc=0
    # fat 文件每个架构都有一行 id；逐条检查，任何一条不合规都红。
    while IFS= read -r id; do
        [ -n "$id" ] || continue
        case "$id" in
        @rpath/* | /usr/* | /System/*) ;;
        *)
            echo "未合规	id	${base}	${id}（随包 dylib 的 id 必须是 @rpath/…）" >&2
            rc=1
            ;;
        esac
    done < <(macho_ids "$file")
    return "$rc"
}

for file in "${FILES[@]}"; do
    if [ ! -f "$file" ]; then
        echo "xx  ${file}：不存在" >&2
        FAIL=1
        continue
    fi
    if ! check_id "$file"; then
        FAIL=1
    fi
    ID_LINE="$(macho_ids "$file" | head -n 1)"
    while IFS= read -r dep; do
        dep="$(printf '%s' "$dep" | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*(compatibility version .*$//')"
        [ -n "$dep" ] || continue
        base="$(basename "$file")"
        # dylib 的 otool -L 第一条是它自己的 id，已经单独检查过，这里跳过。
        if [ -n "$ID_LINE" ] && [ "$dep" = "$ID_LINE" ]; then
            continue
        fi
        case "$dep" in
        /usr/lib/* | /System/*)
            continue
            ;;
        @rpath/*)
            suffix="${dep#@rpath/}"
            if find_in_bundle "$suffix" >/dev/null; then
                printf '%s\t%s\t%s\n' "$base" "$dep" "bundle"
            else
                printf '%s\t%s\t%s\n' "$base" "$dep" "未解析" >&2
                FAIL=1
            fi
            ;;
        @loader_path/* | @executable_path/*)
            rel="${dep#@loader_path/}"
            rel="${rel#@executable_path/}"
            if find_in_bundle "$rel" >/dev/null; then
                printf '%s\t%s\t%s\n' "$base" "$dep" "bundle"
            else
                printf '%s\t%s\t%s\n' "$base" "$dep" "未解析" >&2
                FAIL=1
            fi
            ;;
        /*)
            # 绝对路径但不在系统目录：只有在随包目录里按后缀找得到才算数。
            if find_in_bundle "$dep" >/dev/null; then
                printf '%s\t%s\t%s\n' "$base" "$dep" "bundle(绝对路径)"
            else
                printf '%s\t%s\t%s\n' "$base" "$dep" "未解析" >&2
                FAIL=1
            fi
            ;;
        *)
            printf '%s\t%s\t%s\n' "$base" "$dep" "未解析(相对路径)" >&2
            FAIL=1
            ;;
        esac
    # 只取缩进行：通用（fat）二进制每个架构各有一行不缩进的
    # 「<path> (architecture xxx):」标题，单架构也有一行「<path>:」，都不是依赖。
    # （run 47001095052：tail -n +2 只跳第一行，第二个架构的标题被当成未解析依赖。）
    done < <(otool -L "$file" | grep -E '^[[:space:]]' || true)
done

if [ "$FAIL" -ne 0 ]; then
    echo "闭包不完整——包里缺框架，或某个 dylib 的 id 还是构建机路径" >&2
    exit 2
fi
echo "闭包完整：${#FILES[@]} 个 Mach-O 的依赖全部解析" >&2
exit 0
