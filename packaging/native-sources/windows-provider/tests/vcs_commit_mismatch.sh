#!/usr/bin/env bash
# 红：lock 里写的 VCS commit 与上游 ref 实际解析出的 commit 不一致 → 失败。
# （tag 必须解析到 40 位 commit；对不上就没有源码对应关系。）
source "$(dirname "$0")/common.sh"

d="$TMP/mismatch"
fixture "$d" --vcs-commit-mismatch || exit $?

fetch "$d/provider.lock.json" "$d/out" --sources
expect_rc 1 "commit 不符时 rc=1（有 PROVENANCE 但阻塞）" "$FETCH_RC"
[[ "$(prov_json "$d/out" 'd["release_blocking"]')" == "True" ]] || fail "release_blocking 应为 true"
grep -q 'tag v1 解析到' "$d/out/PROVENANCE.json" || {
  grep -q 'source_gaps' "$d/out/PROVENANCE.json" || fail "PROVENANCE 没写 source_gaps"
  fail "source_gaps 没有说明 tag 解析结果"
}
ok "tag → commit 不一致被拒并写入 source_gaps"

rm -rf "$d/out2"
fetch "$d/provider.lock.json" "$d/out2" --sources --require-sources
expect_rc 2 "--require-sources 让 commit 不符变成硬失败" "$FETCH_RC"
[[ -e "$d/out2" ]] && fail "硬失败后仍留下 --out"
ok "commit 不符不产出归档"

printf '\n全部通过\n'
