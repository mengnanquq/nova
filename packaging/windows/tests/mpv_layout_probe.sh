#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# 红/绿：build.sh 里「解压后找 libmpv.dll.a 根目录」这段**真实代码**。
#
# 为什么单独测它：2026-12-02 的真实 CI（run 46883676376）就红在这里——压缩包是
# 扁平布局、`libmpv.dll.a` 明明就在解压根目录，脚本却报“没有”，原因是探测循环里
# 第一项少了尾部斜杠，拼成了 `<dir>libmpv.dll.a`。当时的红绿测试只到 pin 核哈希就
# 停在平台门，根本没走到这段，所以本地全绿、上机才红。
#
# 用 `--probe-extract`（只跑这一段，不联网、不编译、不碰 dist/）覆盖三种布局：
#   1. 扁平布局（本次 CI 的真实布局）→ 必须找到，且结果带尾部斜杠
#   2. 多一层顶层目录的布局        → 必须找到那一层
#   3. 没有 libmpv.dll.a           → 必须红（不能“找不到也当成功”）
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
    OUT="$(bash "$BUILD" --probe-extract "$1" 2>&1)"
    RC=$?
}

echo "== 1) 扁平布局（CI 的真实布局）→ 找到，且带尾部斜杠 =="
FLAT="$TMP/flat"
mkdir -p "$FLAT/include/mpv"
: >"$FLAT/libmpv.dll.a"
: >"$FLAT/libmpv-2.dll"
: >"$FLAT/include/mpv/client.h"
probe "$FLAT"
if [ "$RC" -ne 0 ]; then
    note_xx "扁平布局探测失败（退出 ${RC}）：${OUT}"
elif [ "$OUT" != "MPV_ROOT=${FLAT}/" ]; then
    note_xx "扁平布局结果不对：${OUT}（期望 MPV_ROOT=${FLAT}/）"
elif [ ! -f "${OUT#MPV_ROOT=}/libmpv.dll.a" ]; then
    note_xx "结果目录里没有 libmpv.dll.a：${OUT}"
else
    note_ok "扁平布局 → MPV_ROOT=${OUT#MPV_ROOT=}"
fi

echo "== 2) 多一层顶层目录 → 找到那一层 =="
SUB="$TMP/sub"
mkdir -p "$SUB/mpv-dev/include"
: >"$SUB/mpv-dev/libmpv.dll.a"
: >"$SUB/mpv-dev/libmpv-2.dll"
probe "$SUB"
if [ "$RC" -ne 0 ]; then
    note_xx "顶层目录布局探测失败（退出 ${RC}）：${OUT}"
elif [ "$OUT" != "MPV_ROOT=${SUB}/mpv-dev/" ]; then
    note_xx "顶层目录布局结果不对：${OUT}（期望 MPV_ROOT=${SUB}/mpv-dev/）"
elif [ ! -f "${OUT#MPV_ROOT=}/libmpv.dll.a" ]; then
    note_xx "结果目录里没有 libmpv.dll.a：${OUT}"
else
    note_ok "顶层目录布局 → MPV_ROOT=${OUT#MPV_ROOT=}"
fi

echo "== 3) 没有 libmpv.dll.a → 必须红 =="
EMPTY="$TMP/empty"
mkdir -p "$EMPTY/include"
: >"$EMPTY/README.txt"
probe "$EMPTY"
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
