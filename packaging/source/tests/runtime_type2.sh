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
raw_runtime=${NOVA_RAW_RUNTIME:-$ROOT/.dev/cache/type2-runtime-x86_64}
if [[ ! -f "$APPIMAGE" || ! -f "$raw_runtime" ]]; then
  if [[ -n "${NOVA_APPIMAGE:-}${NOVA_RAW_RUNTIME:-}" ]]; then
    fail '显式核查需要同时提供 AppImage 和原始 runtime 文件'; finish
  fi
  printf 'SKIP：缺本地 AppImage 或原始 runtime（未执行）\n'; exit 0
fi
command -v readelf >/dev/null || { fail '缺 readelf'; finish; }
want=$(awk -F '\t' '$1=="type2-runtime" {print $5}' "$LOCK")
ref=$(awk -F '\t' '$1=="type2-runtime" {print $4}' "$LOCK")
[[ -n "$want" && -n "$ref" ]] && ok "tools.lock 有 type2-runtime 条目" ||
  fail "tools.lock 缺 type2-runtime"

# 由已核验的上游文件给出边界。AppImage 是待验数据，不能执行它来询问 offset。
raw=$(sha256sum -- "$raw_runtime" | awk '{print $1}')
[[ "$raw" == "$want" ]] || { fail "raw runtime sha256 与 pin 不一致"; finish; }
head -c "$(stat -c %s -- "$raw_runtime")" -- "$APPIMAGE" >"$TMP/runtime"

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
  fail "shipped 归零 .digest_md5 后与 raw pin 不一致：pin ${want}，实际 $normalized"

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
