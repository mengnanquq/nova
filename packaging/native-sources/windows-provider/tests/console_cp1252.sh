#!/usr/bin/env bash
# 红：Windows runner 控制台是 cp1252。fetch.py 一打印中文就 UnicodeEncodeError
# （run 47119003353）。用 PYTHONIOENCODING=cp1252 模拟：必须照常完成、rc 与 UTF-8 下一致。
source "$(dirname "$0")/common.sh"

d="$TMP/cp1252"
fixture "$d" || exit $?

PYTHONIOENCODING=cp1252 fetch "$d/provider.lock.json" "$d/out" --sources --require-proven
expect_rc 0 "cp1252 控制台下完整跑通（rc=0）" "$FETCH_RC"
if grep -q 'UnicodeEncodeError' "$TMP/last.out"; then
  fail "cp1252 下仍有 UnicodeEncodeError"
fi
ok "中文输出被转义而不是崩溃"

printf '\n全部通过\n'
