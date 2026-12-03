#!/usr/bin/env bash
# 红：lock 的 candidate.status 不是 ACCEPTED → candidate_accepted=false → release_blocking。
# 接受决定是事实，不是措辞：只改文档不改 lock 不算数。
source "$(dirname "$0")/common.sh"

d="$TMP/candidate"
fixture "$d" --status CANDIDATE_NOT_ACCEPTED || exit $?

fetch "$d/provider.lock.json" "$d/out" --sources
expect_rc 1 "候选未接受时 rc=1" "$FETCH_RC"
[[ "$(prov_json "$d/out" 'd["facts"]["candidate_accepted"]')" == "False" ]] \
  || fail "facts.candidate_accepted 应为 false"
[[ "$(prov_json "$d/out" 'd["release_blocking"]')" == "True" ]] || fail "release_blocking 应为 true"
grep -q 'CANDIDATE_NOT_ACCEPTED' "$d/out/PROVENANCE.json" || fail "PROVENANCE 没写实际状态"
grep_last '不是 ACCEPTED'
ok "status 不是 ACCEPTED → blocking"

rm -rf "$d/out2"
fetch "$d/provider.lock.json" "$d/out2" --sources --require-proven
expect_rc 2 "--require-proven 拒绝未接受的候选" "$FETCH_RC"
[[ -e "$d/out2" ]] && fail "--require-proven 失败后仍留下 --out"
ok "未接受候选不产出归档"

printf '\n全部通过\n'
