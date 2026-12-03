#!/usr/bin/env bash
# 用 12 位短 SHA 当源码定位符必须被拒绝（短 SHA 不是源码对应关系）。
# provider（Windows）侧的 40 位 commit 校验见 windows-provider/tests/vcs_commit_mismatch.sh。
source "$(dirname "$0")/common.sh"

d="$TMP/short"
python3 "$FIXTURE" --dir "$d" --platform macos --short-commit
expect_fail "短提交必须被拒绝" \
  --lock "$d/sources.lock" --platform macos --out "$d/out" --version 0.1.0
grep_last '40 位|短 SHA'

printf '\n全部通过\n'
