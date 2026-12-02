#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 回归测试：packaging/appimage/build.sh 必须跟随 CARGO_TARGET_DIR 找 release 二进制。
#
# 背景：分支约束要求构建使用 `CARGO_TARGET_DIR=/home/<user>/nova/target/w-<任务>`，
# packaging/common.sh（deb/rpm/arch）一直按这个变量取 `$CARGO_TARGET_DIR/release/nova-desktop`，
# 但 AppImage 的 build.sh 写死 `$ROOT/target/release/nova-desktop`。设了 CARGO_TARGET_DIR
# 时 cargo 把产物写去别处，脚本却在仓库 target/ 下找，编译成功后仍 die「找不到可执行文件」。
#
# 修复前：本测试失败（提示找不到 $ROOT/target/release/nova-desktop）。
#
# 只走 NOVA_SKIP_BUILD=1 的复用路径：不编译、不下载、不跑 appimagetool、不碰 dist/，
# 用 /bin/true 追加假 key 当二进制（真 ELF，ldd 能解依赖），全程只用假 key。
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd -- "$SCRIPT_DIR/../../.." && pwd)
BUILD_SH="$ROOT/packaging/appimage/build.sh"
APPDIR="$ROOT/.dev/appimage/AppDir"

FAKE_KEY=0123456789abcdef0123456789abcdef

FAILURES=0
fail() { printf 'FAIL: %s\n' "$*" >&2; FAILURES=$((FAILURES + 1)); }
ok() { printf 'ok   %s\n' "$*"; }

if [[ ! -x "$BUILD_SH" ]]; then
  printf 'FAIL: %s 不存在或不可执行\n' "$BUILD_SH" >&2
  exit 1
fi
if [[ ! -x /bin/true ]]; then
  printf 'FAIL: 没有 /bin/true 可当假二进制\n' >&2
  exit 1
fi

TMP=$(mktemp -d)
cleanup() { rm -rf "$TMP" "$ROOT/.dev/appimage"; }
trap cleanup EXIT

BIN="$TMP/cargo-target/release/nova-desktop"
mkdir -p "$(dirname -- "$BIN")"
cp /bin/true "$BIN"
printf '%s' "$FAKE_KEY" >>"$BIN" # 让 build.sh 的“复用二进制含当前 key”检查通过

rm -rf "$APPDIR"
status=0
out=$(cd "$ROOT" && CARGO_TARGET_DIR="$TMP/cargo-target" NOVA_SKIP_BUILD=1 \
  NOVA_APPDIR_ONLY=1 NOVA_TMDB_KEY="$FAKE_KEY" "$BUILD_SH" 2>&1) || status=$?

if [[ $status -ne 0 ]]; then
  fail "build.sh 应当按 CARGO_TARGET_DIR 找到二进制并以 0 退出（实际 ${status}）：$out"
else
  ok "build.sh 按 CARGO_TARGET_DIR 找到二进制"
fi

if [[ "$out" == *"$FAKE_KEY"* ]]; then
  fail "输出里回显了 key"
else
  ok "输出没有回显 key"
fi

if [[ -x "$APPDIR/usr/bin/nova-desktop" ]] && cmp -s "$APPDIR/usr/bin/nova-desktop" "$BIN"; then
  ok "AppDir 里装的是 CARGO_TARGET_DIR 下的二进制"
else
  fail "AppDir 里的 nova-desktop 不是 CARGO_TARGET_DIR 下的那份"
fi

# NOVA_APPDIR_ONLY=1：不下载 appimagetool、不碰 dist/。
if [[ -d "$ROOT/dist" ]] && find "$ROOT/dist" -newer "$TMP" -print -quit 2>/dev/null | grep -q .; then
  fail "dist/ 出现了新文件"
else
  ok "dist/ 没有新文件"
fi

if [[ $FAILURES -ne 0 ]]; then
  printf '%d 项失败\n' "$FAILURES" >&2
  exit 1
fi
printf '全部通过\n'
