#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# packaging/source/tests/ 共用的小工具：每个测试自己 source 本文件。
# 只创建临时目录，不碰 target/、dist/ 或任何真实发布产物。

set -euo pipefail

TEST_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
SRC_DIR=$(cd -- "$TEST_DIR/.." && pwd)
ROOT=$(cd -- "$SRC_DIR/../.." && pwd)

FAILURES=0
fail() { printf 'FAIL: %s\n' "$*" >&2; FAILURES=$((FAILURES + 1)); }
ok() { printf 'ok   %s\n' "$*"; }

TMP=$(mktemp -d "${TMPDIR:-/tmp}/nova-source-test.XXXXXX")
cleanup() {
  chmod -R u+rwX "$TMP" 2>/dev/null || true
  rm -rf "$TMP"
}
trap cleanup EXIT

# 断言命令失败；输出存到 $TMP/last.out，供调用者 grep。
expect_fail() {
  local label="$1"
  shift
  if "$@" >"$TMP/last.out" 2>&1; then
    fail "${label}：命令意外成功（$*）"
    sed 's/^/      /' "$TMP/last.out" >&2 || true
    return 1
  fi
  return 0
}

expect_success() {
  local label="$1"
  shift
  if ! "$@" >"$TMP/last.out" 2>&1; then
    fail "${label}：命令失败（$*）"
    sed 's/^/      /' "$TMP/last.out" >&2 || true
    return 1
  fi
  return 0
}

finish() {
  if [[ "$FAILURES" -ne 0 ]]; then
    printf '\n%d 项失败\n' "$FAILURES" >&2
    exit 1
  fi
  printf '\n全部通过\n'
}
