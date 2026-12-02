#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 回归测试：`NOVA_SKIP_BUILD=1` 复用了一个**不含当前 key**的二进制时，
# `packaging/appimage/build.sh` 必须在任何文件操作 / 打包之前 die：
#
# 1. 退出码非 0，提示里说「先重新编译」；
# 2. 输出里**没有** key 本身；
# 3. `.dev/` 与 `dist/` 一个文件都没多（没有半成品 AppDir，也没触发 ldd / appimagetool）；
# 4. 别的 key 编出来的二进制同样被拒（不是"只要含 32 位十六进制就行"）。
#
# 修复前：`[[ -x "$BIN" ]]` 之后就一路往下走，假二进制会一路打进 AppDir，
# 直到 `ldd` 解不出依赖才失败——那时 `.dev/appimage/AppDir` 已经建出来了。
#
# 只走失败路径：**不**触发 cargo build、不碰 target/release、不碰 dist 产物。
# 用 `NOVA_BIN` 把 `$BIN` 指到临时目录里的假二进制（该变量只用于测试）。
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd -- "$SCRIPT_DIR/../../.." && pwd)
BUILD_SH="$ROOT/packaging/appimage/build.sh"

FAKE_KEY=0123456789abcdef0123456789abcdef
OTHER_KEY=fedcba9876543210fedcba9876543210

FAILURES=0
fail() {
  printf 'FAIL: %s\n' "$*" >&2
  FAILURES=$((FAILURES + 1))
}
ok() { printf 'ok   %s\n' "$*"; }

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

# `.dev/` 与 `dist/` 的现状快照（不存在时也记下来，避免把"新建"当成"没变"）。
snapshot() {
  local dir
  for dir in "$ROOT/.dev" "$ROOT/dist"; do
    if [[ -d "$dir" ]]; then
      find "$dir" -mindepth 1 -printf '%p %s\n' | LC_ALL=C sort
    else
      printf '<absent> %s\n' "$dir"
    fi
  done
}

# 假二进制：可执行、能过 `[[ -x ]]`，内容里没有 key。
fake_bin() {
  local path="$1" content="$2"
  mkdir -p "$(dirname -- "$path")"
  printf '%s\n' "$content" >"$path"
  chmod +x "$path"
}
fake_bin "$TMP/no-key/nova-desktop" '#!/bin/sh
# 一个没有内置 TMDB key 的旧二进制
exit 0'
# 含"别的" key：用来证明检查比的是**当前这个** key，不是"像 key 就行"。
fake_bin "$TMP/other-key/nova-desktop" "#!/bin/sh
# NOVA_TMDB_KEY=$OTHER_KEY
exit 0"

run_case() {
  local label="$1" bin="$2" expect_hint="$3"
  local out status before after
  before=$(snapshot)
  status=0
  out=$(cd "$ROOT" && NOVA_SKIP_BUILD=1 NOVA_BIN="$bin" NOVA_TMDB_KEY="$FAKE_KEY" \
    "$BUILD_SH" 2>&1) || status=$?
  after=$(snapshot)

  [[ $status -ne 0 ]] || fail "${label}：应当以非 0 退出（实际 0）"
  [[ "$out" != *"$FAKE_KEY"* ]] || fail "${label}：输出里回显了 key"
  [[ "$out" == *"$expect_hint"* ]] || fail "${label}：提示里没有「${expect_hint}」：$out"
  [[ "$before" == "$after" ]] || fail "${label}：.dev/ 或 dist/ 出现了新文件"
  [[ ! -e "$ROOT/.dev/appimage/AppDir" ]] || fail "${label}：留下了半成品 AppDir"
  if [[ $status -ne 0 && "$out" != *"$FAKE_KEY"* && "$out" == *"$expect_hint"* && "$before" == "$after" ]]; then
    ok "${label}：打包前退出、不回显 key、没动 .dev/ 与 dist/"
  fi
}

if [[ ! -x "$BUILD_SH" ]]; then
  printf 'FAIL: %s 不存在或不可执行\n' "$BUILD_SH" >&2
  exit 1
fi

run_case "不含 key 的复用二进制" "$TMP/no-key/nova-desktop" "先重新编译"
run_case "只含别的 key 的复用二进制" "$TMP/other-key/nova-desktop" "先重新编译"

if [[ $FAILURES -ne 0 ]]; then
  printf '%d 项失败\n' "$FAILURES" >&2
  exit 1
fi
printf '全部通过\n'
