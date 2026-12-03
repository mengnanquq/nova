#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# 红/绿：build.sh 里「SDK 布局是否齐全」这段**真实代码**。
#
# 为什么单独测它：2026-12-02 的真实 CI（run 46883676376）红过一次同类问题——压缩包
# 明明是扁平布局、`libmpv.dll.a` 明明就在解压根目录，脚本却报“没有”（检测循环里第一
# 项少了尾部斜杠）。供应商换成 MSYS2 UCRT64 之后，“解压后找根目录”这段不再存在：
# fetch.py 把 SDK 固定抽成 `sdk/libmpv.dll.a` + `sdk/include/mpv/*.h`。但这一段同样是
# **整条构建的必经关口**（配 MSVC 之前、编译之前），所以照旧要有红/绿：
#
#   1. 齐全（libmpv.dll.a + include/mpv/client.h）→ 放行，打印 MPV_SDK=<dir>
#   2. 缺 include/mpv/client.h                → 必须红（ABI 冒烟没法编译真实头文件）
#   3. 缺 libmpv.dll.a                        → 必须红
#
# 用 `--probe-sdk`（只跑这一段，不联网、不编译、不碰 dist/）。
#
# 运行：bash packaging/windows/tests/mpv_layout_probe.sh

set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../../.."

BUILD="packaging/windows/build.sh"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
FAILED=0

note_ok() { printf '绿   %s\n' "$*"; }
note_xx() {
    printf '红   %s\n' "$*" >&2
    FAILED=1
}

# 跑一次探测，回传退出码与输出。
probe() {
    OUT="$(bash "$BUILD" --probe-sdk "$1" 2>&1)"
    RC=$?
}

echo "== 1) 齐全的 SDK → 放行，并打印 MPV_SDK =="
FULL="$TMP/full"
mkdir -p "$FULL/include/mpv"
: >"$FULL/libmpv.dll.a"
: >"$FULL/include/mpv/client.h"
probe "$FULL"
if [ "$RC" -ne 0 ]; then
    note_xx "齐全的 SDK 被判红（退出 ${RC}）：${OUT}"
elif [ "$OUT" != "MPV_SDK=${FULL}" ]; then
    note_xx "放行但结果不对：${OUT}（期望 MPV_SDK=${FULL}）"
elif [ ! -f "${OUT#MPV_SDK=}/libmpv.dll.a" ]; then
    note_xx "结果目录里没有 libmpv.dll.a：${OUT}"
else
    note_ok "齐全 → ${OUT}"
fi

echo "== 2) 缺 include/mpv/client.h → 必须红 =="
NOHEAD="$TMP/nohead"
mkdir -p "$NOHEAD/include/mpv"
: >"$NOHEAD/libmpv.dll.a"
: >"$NOHEAD/include/mpv/render.h"
probe "$NOHEAD"
if [ "$RC" -eq 0 ]; then
    note_xx "缺 client.h 却退出 0：${OUT}"
elif ! printf '%s' "$OUT" | grep -qF "include/mpv/client.h"; then
    note_xx "缺 client.h 时的报错没说清原因：${OUT}"
else
    note_ok "缺 client.h → 红，且报错点出缺哪个文件"
fi

echo "== 3) 缺 libmpv.dll.a → 必须红 =="
NOIMPLIB="$TMP/noimplib"
mkdir -p "$NOIMPLIB/include/mpv"
: >"$NOIMPLIB/include/mpv/client.h"
: >"$NOIMPLIB/README.txt"
probe "$NOIMPLIB"
if [ "$RC" -eq 0 ]; then
    note_xx "缺 libmpv.dll.a 却退出 0：${OUT}"
elif ! printf '%s' "$OUT" | grep -qF "没有 libmpv.dll.a"; then
    note_xx "缺 libmpv.dll.a 时的报错不对：${OUT}"
else
    note_ok "缺 libmpv.dll.a → 红，且报错说清了原因"
fi

echo "== 结果 =="
if [ "$FAILED" -ne 0 ]; then
    echo "有红灯" >&2
    exit 1
fi
echo "全部绿灯"
