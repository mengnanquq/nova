#!/usr/bin/env bash
# Windows 源码不完整：必须照实写进 PROVENANCE 并标 release_blocking；
# --require-proven 必须拒绝产出（不能把「mpv+FFmpeg 两个 tarball」当成完整对应源码）。
source "$(dirname "$0")/common.sh"

d="$TMP/win"
python3 "$FIXTURE" --dir "$d" --platform windows
out="$d/out"
collect --lock "$d/sources.lock" --platform windows --out "$out" --version 0.1.0 \
  --volume-size 32K >"$TMP/last.out" 2>&1 || { sed 's/^/      /' "$TMP/last.out" >&2; fail "无 --require-proven 时应产出归档"; }

prov=$(archive_cat "$out" PROVENANCE.json)
grep -q '"release_blocking": true' <<<"$prov" || fail "PROVENANCE 没有 release_blocking=true"
grep -q 'fixture-unarchived-static-deps' <<<"$prov" || fail "PROVENANCE 没有列出缺口"
grep -q 'what_missing' <<<"$prov" || fail "缺口没有 what_missing"
grep -q 'alternatives' <<<"$prov" || fail "缺口没有可行替代"
ok "不完整时归档 + 缺口报告"

expect_fail "--require-proven 拒绝不完整源码" \
  --lock "$d/sources.lock" --platform windows --out "$d/out2" --version 0.1.0 --require-proven
grep_last 'require-proven|不完整|缺口'

printf '\n全部通过\n'
