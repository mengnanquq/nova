#!/usr/bin/env bash
# macOS：源码/补丁必须与构建记录里的 packages.lock.nix、build 脚本逐项一致；
# 不可达的 lock 条目不应被要求归档。
source "$(dirname "$0")/common.sh"

d="$TMP/mac"
python3 "$FIXTURE" --dir "$d" --platform macos
out="$d/out"
collect --lock "$d/sources.lock" --platform macos --out "$out" --version 0.1.0 \
  --volume-size 32K >"$TMP/last.out" 2>&1 || { sed 's/^/      /' "$TMP/last.out" >&2; fail "正常 mac fixture 应成功"; }
grep -q '"source_complete": true' <<<"$(archive_cat "$out" PROVENANCE.json)" || fail "完整源码应标 source_complete=true"
# 不可达的 unused 条目不应出现在 SOURCES.tsv
if archive_cat "$out" macos/SOURCES.tsv | grep -q 'unused'; then fail "归档了构建未引用的 unused 源"; fi
ok "mac 完整归档 + 可达性对账"

collect --lock "$d/sources.lock" --platform macos --out "$d/out-proven" --version 0.1.0 \
  --volume-size 32K --require-proven >/dev/null 2>&1 || fail "--require-proven 在完整源码上应通过"
ok "--require-proven 在完整源码上通过"

d2="$TMP/macbad"
python3 "$FIXTURE" --dir "$d2" --platform macos --record-mismatch
expect_fail "构建记录版本不一致必须失败" \
  --lock "$d2/sources.lock" --platform macos --out "$d2/out" --version 0.1.0
grep_last '构建记录|不一致'

d3="$TMP/macpatch"
python3 "$FIXTURE" --dir "$d3" --platform macos --missing-patch
expect_fail "构建记录引用的补丁未归档必须失败" \
  --lock "$d3/sources.lock" --platform macos --out "$d3/out" --version 0.1.0
grep_last '补丁|patch'

printf '\n全部通过\n'
