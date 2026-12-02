#!/usr/bin/env bash
# 从锁定源码推导的版本串必须真的出现在二进制里；不一致必须失败。
source "$(dirname "$0")/common.sh"

d="$TMP/mac"
python3 "$FIXTURE" --dir "$d" --platform macos --marker-mismatch
expect_fail "mac 二进制版本对不上源码必须失败" \
  --lock "$d/sources.lock" --platform macos --out "$d/out" --version 0.1.0
grep_last '二进制|≠|找不到'

d2="$TMP/win"
python3 "$FIXTURE" --dir "$d2" --platform windows --marker-mismatch
expect_fail "windows 二进制 libavformat 版本对不上 FFmpeg 源必须失败" \
  --lock "$d2/sources.lock" --platform windows --out "$d2/out" --version 0.1.0
grep_last '二进制|≠|找不到'

printf '\n全部通过\n'
