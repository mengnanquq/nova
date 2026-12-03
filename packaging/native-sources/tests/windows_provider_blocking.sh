#!/usr/bin/env bash
# Windows provider 的 blocking 只由事实决定：source 未归档 / 候选未接受 → --require-proven 拒绝。
source "$(dirname "$0")/common.sh"

d="$TMP/win-gap"
python3 "$FIXTURE" --dir "$d" --platform windows --bad-source
expect_fail "source 未归档时 --require-proven 拒绝产出" \
  --lock "$d/sources.lock" --platform windows --out "$d/out" --version 0.1.0 --require-proven
grep_last '未归档|provider 取源失败|require-sources'

d2="$TMP/win-cand"
python3 "$FIXTURE" --dir "$d2" --platform windows --status CANDIDATE_NOT_ACCEPTED
expect_fail "候选不是 ACCEPTED 时 --require-proven 拒绝产出" \
  --lock "$d2/sources.lock" --platform windows --out "$d2/out" --version 0.1.0 --require-proven
grep_last '不是 ACCEPTED|require-proven'

printf '\n全部通过\n'
