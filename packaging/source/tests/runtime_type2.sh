#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 回归：实际 AppImage 的 type2 runtime 必须与 tools.lock 钉住的一致。
# 这不是 appimagetool 构建工具；runtime 是随包分发的 ELF，源码/许可证另行归档。
#
# 依赖本机已有的 AppImage（不重新构建、不读 target/release）；没有时跳过。
set -euo pipefail
# shellcheck source=common.sh
. "$(dirname -- "${BASH_SOURCE[0]}")/common.sh"

APPIMAGE="${NOVA_APPIMAGE:-/home/qqmr/nova/dist/Nova-x86_64.AppImage}"
LOCK="$SRC_DIR/tools.lock"
if [[ ! -f "$APPIMAGE" ]]; then
  ok "跳过：没有 $APPIMAGE（设置 NOVA_APPIMAGE 可指定）"
  finish
fi

command -v git >/dev/null || fail "缺 git"
"$APPIMAGE" --appimage-offset >"$TMP/offset"
offset=$(cat "$TMP/offset")
[[ "$offset" =~ ^[0-9]+$ ]] || { fail "AppImage --appimage-offset 输出非法"; finish; }

head -c "$offset" "$APPIMAGE" >"$TMP/runtime"
got=$(sha256sum -- "$TMP/runtime" | awk '{print $1}')
want=$(awk -F '\t' '$1=="type2-runtime" {print $5}' "$LOCK")
[[ -n "$want" ]] && ok "tools.lock 有 type2-runtime 条目" || fail "tools.lock 缺 type2-runtime"
[[ "$got" == "$want" ]] && ok "实际 runtime sha256 与 pin 一致" ||
  fail "runtime sha256 不一致：pin $want，实际 $got"

ref=$(awk -F '\t' '$1=="type2-runtime" {print $4}' "$LOCK")
# runtime 内嵌的是短 commit（例如 fedfad5）；完整 pin 必须以它开头。
# 先落文件再 grep，避免 pipefail 下 strings 被 grep -q 提前关闭而返回 141。
strings "$TMP/runtime" >"$TMP/runtime.strings"
if grep -q "type2-runtime/commit/${ref:0:7}" "$TMP/runtime.strings"; then
  ok "runtime 内嵌 commit 与 pin 前缀一致（${ref:0:7}）"
else
  fail "runtime 内嵌 commit 与 pin 不一致"
fi

# 源码树的 LICENSE 必须是 MIT（若本地有 /tmp/type2-runtime 缓存则顺便核对；
# 正式归档由 collect.sh 从 pin 住的 commit 重新取源，不依赖这个缓存）。
if [[ -d /tmp/type2-runtime/.git ]] &&
   [[ "$(git -C /tmp/type2-runtime rev-parse HEAD 2>/dev/null || true)" == "$ref" ]]; then
  grep -q 'MIT License' /tmp/type2-runtime/LICENSE &&
    ok "type2-runtime 源码 LICENSE 为 MIT" || fail "type2-runtime LICENSE 不是 MIT"
fi

finish
