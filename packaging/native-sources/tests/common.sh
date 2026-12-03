#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# tests/ 共用：只建自己的临时目录；不碰 target/、dist/、.dev/ 或真实发布产物。

set -euo pipefail

TEST_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
PKG_DIR=$(cd -- "$TEST_DIR/.." && pwd)
COLLECT="$PKG_DIR/collect.py"
FIXTURE="$TEST_DIR/make_fixture.py"

TMP=$(mktemp -d "${TMPDIR:-/tmp}/nova-native-sources-test.XXXXXX")
cleanup() { chmod -R u+rwX "$TMP" 2>/dev/null || true; rm -rf "$TMP"; }
trap cleanup EXIT

fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
ok() { printf 'ok   %s\n' "$*"; }

collect() { python3 "$COLLECT" --allow-dirty "$@"; }

# 断言失败且 --out 不存在；stderr+stdout 存到 $TMP/last.out
expect_fail() {
  local label=$1
  shift
  local -a args=("$@")
  local out=""
  local i
  for ((i = 0; i < ${#args[@]}; i++)); do
    if [[ "${args[i]}" == "--out" ]]; then out="${args[i + 1]}"; fi
  done
  if collect "${args[@]}" >"$TMP/last.out" 2>&1; then
    fail "${label}：命令意外成功"
  fi
  if [[ -n "$out" && -e "$out" ]]; then
    fail "${label}：失败后仍留下 --out"
  fi
  ok "$label"
}

grep_last() {
  local pat=$1
  grep -qE "$pat" "$TMP/last.out" || {
    sed 's/^/      /' "$TMP/last.out" >&2
    fail "输出里没有匹配 /$pat/"
  }
}

# 从分卷归档里读一个文件（不需要解包整包到磁盘）。`*` 可以跨 `/`，
# 所以 `SOURCES.tsv` 会命中 `<base>/<platform>/SOURCES.tsv`。
archive_cat() {
  local out=$1 rel=$2
  cat "$out"/*.tar.zst.part-* | zstd -dc | tar -xO --wildcards "*/$rel"
}

# 精确读归档根目录下的文件（用顶层目录名做前缀）。
# 避免 `*/PROVENANCE.json` 把 `<platform>/provider/PROVENANCE.json` 也匹上。
archive_root_cat() {
  local out=$1 rel=$2 root
  root=$(cat "$out"/*.tar.zst.part-* | zstd -dc | tar -tf - | awk -F/ 'NR == 1 { r = $1 } END { print r }')
  cat "$out"/*.tar.zst.part-* | zstd -dc | tar -xO "${root}/${rel}"
}
