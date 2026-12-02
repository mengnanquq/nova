#!/usr/bin/env bash
# 源码 tarball 里没有许可证正文时必须失败，不能只写 SPDX/URL。
source "$(dirname "$0")/common.sh"

d="$TMP/nolic"
python3 "$FIXTURE" --dir "$d" --platform windows --no-license
expect_fail "缺许可证正文必须失败" \
  --lock "$d/sources.lock" --platform windows --out "$d/out" --version 0.1.0
grep_last '许可证|license|LICENSE'

printf '\n全部通过\n'
