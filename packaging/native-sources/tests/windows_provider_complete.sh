#!/usr/bin/env bash
# Windows = MSYS2 provider（2026-12-03 已接受）：
#  - 证据齐全时 --require-proven 必须真的通过（不再靠开关跳过）；
#  - 归档里要有 sources/licenses/packages/PROVENANCE/制品表/provider 自己的 verify.sh；
#  - 已知偏差（构建时依赖 vs 随包）写在 accepted_deviations，不进 gaps。
source "$(dirname "$0")/common.sh"

d="$TMP/win-ok"
python3 "$FIXTURE" --dir "$d" --platform windows
out="$d/out"
collect --lock "$d/sources.lock" --platform windows --out "$out" --version 0.1.0 \
  --volume-size 64K --require-proven >"$TMP/last.out" 2>&1 \
  || { sed 's/^/      /' "$TMP/last.out" >&2; fail "证据齐全时 --require-proven 应通过"; }
ok "--require-proven 在已接受的 provider 上通过"

prov=$(archive_root_cat "$out" PROVENANCE.json)
python3 - "$prov" <<'PY' || fail "PROVENANCE 内容不符合新语义"
import json, sys
d = json.loads(sys.argv[1])
w = d["platforms"]["windows"]
assert d["overall"]["release_blocking"] is False, d["overall"]
assert w["release_blocking"] is False and w["source_complete"] is True
assert w["gaps"] == [], w["gaps"]
assert w["provider"]["status"] == "ACCEPTED"
assert all(w["provider"]["facts"].values()), w["provider"]["facts"]
assert w["source_refs"]["total"] == w["source_refs"]["expected"]
assert w["accepted_deviations"], "已知偏差必须写进 accepted_deviations"
PY
ok "PROVENANCE：release_blocking=false、无 gaps、事实全 true、偏差单列"

for rel in \
  windows/provider/PROVENANCE.json \
  windows/provider/SOURCES.tsv \
  windows/provider/LICENSES.tsv \
  windows/provider/PACKAGES.tsv \
  windows/provider/verify.sh \
  windows/provider/provider.lock.json \
  windows/SOURCES.tsv \
  windows/LICENSES.tsv \
  windows/PACKAGES.tsv; do
  archive_cat "$out" "$rel" >/dev/null 2>&1 || fail "归档里缺 $rel"
done
ok "归档含 sources/licenses/packages 与逐项表 + provider verify.sh"

pkg=$(archive_cat "$out" windows/PACKAGES.tsv | tail -n +2 | head -1 | cut -f2)
archive_cat "$out" "windows/provider/packages/${pkg}-any.pkg.tar.zst" >/dev/null 2>&1 \
  || fail "归档里缺实际分发的二进制包（${pkg}）"
ok "实际分发的 .pkg.tar.zst 也进了归档（可对账）"

printf '\n全部通过\n'
