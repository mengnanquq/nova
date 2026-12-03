#!/usr/bin/env bash
# 红：任意一个 source ref 没归档 → facts.sources_archived=false、release_blocking=true，
# 且 --require-proven / --require-sources 都不产出 --out（不能跳过）。
source "$(dirname "$0")/common.sh"

d="$TMP/gap"
fixture "$d" --missing-source || exit $?

fetch "$d/provider.lock.json" "$d/out" --sources
expect_rc 1 "有未归档 source 时仍产出 PROVENANCE，但 rc=1" "$FETCH_RC"
[[ "$(prov_json "$d/out" 'd["facts"]["sources_archived"]')" == "False" ]] \
  || fail "facts.sources_archived 应为 false"
[[ "$(prov_json "$d/out" 'd["release_blocking"]')" == "True" ]] || fail "release_blocking 应为 true"
[[ "$(prov_json "$d/out" 'len(d["source_gaps"])')" != "0" ]] || fail "source_gaps 为空"
grep -q 'release_blocking=True' "$TMP/last.out" || fail "日志没有写 release_blocking"
ok "未归档 source → release_blocking=true"

rm -rf "$d/out2"
fetch "$d/provider.lock.json" "$d/out2" --sources --require-proven
expect_rc 2 "--require-proven 拒绝产出（rc=2）" "$FETCH_RC"
[[ -e "$d/out2" ]] && fail "--require-proven 失败后仍留下 --out"
grep_last 'require-proven'
ok "--require-proven 失败且不留产物"

fetch "$d/provider.lock.json" "$d/out3" --sources --require-sources
expect_rc 2 "--require-sources 硬失败（rc=2）" "$FETCH_RC"
grep_last '未归档/未验证'
ok "--require-sources 指名未归档的 ref"

printf '\n全部通过\n'
