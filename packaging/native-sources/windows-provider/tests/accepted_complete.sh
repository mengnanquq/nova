#!/usr/bin/env bash
# 绿：候选已接受 + 全部包签名 + 闭包 sha 一致 + 全部 source ref 已归档
# → facts 全 true、release_blocking=false、rc=0，且产物自带 verify.sh。
source "$(dirname "$0")/common.sh"

d="$TMP/ok"
fixture "$d" || exit $?
out="$d/out"
fetch "$d/provider.lock.json" "$out" --sources --require-sources --require-proven
expect_rc 0 "已接受 + 证据齐全时 rc=0" "$FETCH_RC"

[[ "$(prov_json "$out" 'json.dumps(d["facts"], sort_keys=True)')" \
   == '{"candidate_accepted": true, "closure_hashes": true, "packages_signed": true, "sources_archived": true}' ]] \
  || fail "facts 不是全 true"
[[ "$(prov_json "$out" 'd["release_blocking"]')" == "False" ]] || fail "release_blocking 应为 false"
[[ "$(prov_json "$out" 'd["candidate"]["status"]')" == "ACCEPTED" ]] || fail "status 应来自 lock（ACCEPTED）"
[[ "$(prov_json "$out" 'len(d["known_deviations"])')" == "1" ]] || fail "known_deviations 没有原样写进 PROVENANCE"
[[ "$(prov_json "$out" 'd["source_verifications"]["total"]')" \
   == "$(prov_json "$out" 'd["source_verifications"]["expected"]')" ]] || fail "source 条数与应归档数不一致"
grep -q 'VERIFIED_HASH' "$out/SOURCES.tsv" || fail "SOURCES.tsv 没有逐条 verification"
python3 - "$out/SOURCES.tsv" <<'PY' || fail "VCS 行缺 commit/tree/verification"
import sys
rows = open(sys.argv[1], encoding="utf-8").read().splitlines()
head = rows[0].split("\t")
vcs = [dict(zip(head, r.split("\t"))) for r in rows[1:] if r.split("\t")[1] == "vcs"]
assert vcs, "没有 vcs 行"
row = vcs[0]
assert len(row["commit"]) == 40, row["commit"]
assert len(row["tree"]) == 40, row["tree"]
assert row["verification"] in ("VERIFIED_HASH", "VERIFIED_COMMIT"), row["verification"]
assert row["verification_note"], "verification_note 为空"
PY
ok "VCS 源记录 40 位 commit/tree 与 verification"

bash "$out/verify.sh" >/dev/null || fail "产物 verify.sh 失败"
ok "产物 verify.sh 通过"

printf '\n全部通过\n'
