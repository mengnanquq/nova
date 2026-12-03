#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# windows-provider/tests 共用：离线 provider fixture（假包 + 真 gpg 签名 + 本地 git 源）。
# 只建自己的临时目录；不联网、不碰 dist/、不读真实凭据。

set -euo pipefail

TEST_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
PROVIDER_DIR=$(cd -- "$TEST_DIR/.." && pwd)
FIXTURE="$PROVIDER_DIR/../tests/provider_fixture.py"
FETCH="$PROVIDER_DIR/fetch.py"

TMP=$(mktemp -d "${TMPDIR:-/tmp}/nova-windows-provider-test.XXXXXX")
cleanup() { chmod -R u+rwX "$TMP" 2>/dev/null || true; rm -rf "$TMP"; }
trap cleanup EXIT

fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
ok() { printf 'ok   %s\n' "$*"; }

# fixture <dir> [选项...]：缺工具时返回 77，由调用方跳过整个用例。
fixture() {
  local dir=$1
  shift
  PYTHONDONTWRITEBYTECODE=1 python3 "$FIXTURE" --dir "$dir" "$@" >/dev/null
}

# fetch <lock> <out> [选项...]：stdout+stderr 存到 $TMP/last.out，真实 rc 放 $FETCH_RC。
# 不从函数返回非 0，避免调用方 set -e 直接退出。
FETCH_RC=0
fetch() {
  local lock=$1 out=$2
  shift 2
  set +e
  PYTHONDONTWRITEBYTECODE=1 python3 "$FETCH" --lock "$lock" --out "$out" "$@" \
    >"$TMP/last.out" 2>&1
  FETCH_RC=$?
  set -e
}

expect_rc() { # <期望 rc> <描述> <实际 rc>
  local want=$1 label=$2 got=$3
  if [[ "$got" != "$want" ]]; then
    sed 's/^/      /' "$TMP/last.out" >&2
    fail "${label}（期望 rc=${want}，实际 rc=${got}）"
  fi
  ok "$label"
}

grep_last() {
  grep -qE "$1" "$TMP/last.out" || {
    sed 's/^/      /' "$TMP/last.out" >&2
    fail "输出里没有匹配 /$1/"
  }
}

prov_json() { # <out 目录> <python 表达式，d 是 PROVENANCE>
  python3 - "$1/PROVENANCE.json" "$2" <<'PY'
import json, sys
d = json.load(open(sys.argv[1], encoding="utf-8"))
print(eval(sys.argv[2], {"d": d, "json": json}))
PY
}
