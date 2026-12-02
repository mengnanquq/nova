#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 回归：type2 runtime 的 **raw** 来源与最终 AppImage 前缀要分开。
#
# - tools.lock pin 的是上游 raw runtime（asset 657374641，sha256 617aa...）；
# - appimagetool 打包时会写 ELF 的 .digest_md5（16 字节），所以最终 AppImage
#   前缀 hash 通常不等于 raw pin（历史包为 9ef6...）；
# - 本测试从实际 AppImage 提取 shipped runtime，把 .digest_md5 归零后必须等于
#   raw pin；不要求 shipped 前缀 hash 等于 pin，也不读取 /tmp/type2-runtime 缓存。
#
# 依赖本机已有的 AppImage（不重新构建、不读 target/release）；没有时跳过。
set -euo pipefail
# shellcheck source=common.sh
. "$(dirname -- "${BASH_SOURCE[0]}")/common.sh"

APPIMAGE="${NOVA_APPIMAGE:-$ROOT/dist/Nova-x86_64.AppImage}"
LOCK="$SRC_DIR/tools.lock"
if [[ ! -f "$APPIMAGE" ]]; then
  ok "跳过：没有 $APPIMAGE（设置 NOVA_APPIMAGE 可指定）"
  finish
fi
command -v readelf >/dev/null || { ok "跳过：缺 readelf"; finish; }

"$APPIMAGE" --appimage-offset >"$TMP/offset"
offset=$(cat "$TMP/offset")
[[ "$offset" =~ ^[0-9]+$ ]] || { fail "AppImage --appimage-offset 输出非法"; finish; }

head -c "$offset" "$APPIMAGE" >"$TMP/runtime"
want=$(awk -F '\t' '$1=="type2-runtime" {print $5}' "$LOCK")
ref=$(awk -F '\t' '$1=="type2-runtime" {print $4}' "$LOCK")
[[ -n "$want" && -n "$ref" ]] && ok "tools.lock 有 type2-runtime 条目" ||
  fail "tools.lock 缺 type2-runtime"

# raw pin 自身（若调用方显式提供 raw 文件则顺便核对；不依赖任何缓存目录）。
if [[ -n "${NOVA_RAW_RUNTIME:-}" ]]; then
  [[ -f "$NOVA_RAW_RUNTIME" ]] || fail "NOVA_RAW_RUNTIME 不存在"
  raw=$(sha256sum -- "$NOVA_RAW_RUNTIME" | awk '{print $1}')
  [[ "$raw" == "$want" ]] && ok "raw runtime sha256 与 pin 一致" ||
    fail "raw runtime sha256 不一致：pin $want，实际 $raw"
fi

readelf -SW "$TMP/runtime" >"$TMP/sections"
line=$(awk '$2 == ".digest_md5" {print; exit}' "$TMP/sections")
[[ -n "$line" ]] && ok "shipped runtime 有 .digest_md5 段" || fail "shipped runtime 缺 .digest_md5"
offset_hex=$(awk '$2 == ".digest_md5" {print $5; exit}' "$TMP/sections")
size_hex=$(awk '$2 == ".digest_md5" {print $6; exit}' "$TMP/sections")
if [[ "$size_hex" == "000010" || "$size_hex" == "0x10" ]]; then
  ok ".digest_md5 为 16 字节"
else
  fail ".digest_md5 大小异常：$size_hex"
fi

# 把 shipped runtime 的 .digest_md5 清零，得到上游 raw runtime 的等价字节。
python3 - "$TMP/runtime" "$TMP/runtime.normalized" "$offset_hex" "$size_hex" <<'PY'
import pathlib, sys
src, dst, off, size = sys.argv[1:]
data = bytearray(pathlib.Path(src).read_bytes())
o, n = int(off, 16), int(size, 16)
if o + n > len(data):
    raise SystemExit("section outside file")
data[o:o+n] = b"\0" * n
pathlib.Path(dst).write_bytes(data)
PY
normalized=$(sha256sum -- "$TMP/runtime.normalized" | awk '{print $1}')
[[ "$normalized" == "$want" ]] && ok "shipped 去掉 .digest_md5 后等于 raw pin" ||
  fail "shipped 归零 .digest_md5 后与 raw pin 不一致：pin $want，实际 $normalized"

shipped=$(sha256sum -- "$TMP/runtime" | awk '{print $1}')
if [[ "$shipped" == "$want" ]]; then
  ok "shipped 前缀未写 digest，hash 恰等于 raw pin（允许）"
else
  ok "shipped 前缀 hash 与 raw pin 不同（appimagetool 已写 .digest_md5，符合预期）"
fi

# runtime 内嵌的是短 commit（例如 fedfad5）；完整 pin 必须以它开头。
strings "$TMP/runtime" >"$TMP/runtime.strings"
if grep -q "type2-runtime/commit/${ref:0:7}" "$TMP/runtime.strings"; then
  ok "runtime 内嵌 commit 与 pin 前缀一致（${ref:0:7}）"
else
  fail "runtime 内嵌 commit 与 pin 不一致"
fi

finish
