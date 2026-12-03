#!/usr/bin/env bash
# 红：包签名验证失败 → packages_signed=false → release_blocking（不补假数据、不跳过）。
source "$(dirname "$0")/common.sh"

d="$TMP/badsig"
fixture "$d" --bad-signature || exit $?

fetch "$d/provider.lock.json" "$d/out" --sources
expect_rc 1 "签名失败时 rc=1" "$FETCH_RC"
[[ "$(prov_json "$d/out" 'd["facts"]["packages_signed"]')" == "False" ]] \
  || fail "facts.packages_signed 应为 false"
[[ "$(prov_json "$d/out" 'd["signature_ok"]')" == "False" ]] || fail "signature_ok 应为 false"
grep -q '包签名验证失败' "$d/out/PROVENANCE.json" || fail "PROVENANCE 没写签名失败"
ok "签名失败 → blocking"

rm -rf "$d/out2"
fetch "$d/provider.lock.json" "$d/out2" --sources --require-proven
expect_rc 2 "--require-proven 拒绝签名失败的产物" "$FETCH_RC"
ok "签名失败不产出归档"

printf '\n全部通过\n'
