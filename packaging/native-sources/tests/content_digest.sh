#!/usr/bin/env bash
# GitHub/GitLab 的 archive/<rev>.tar.gz 是按需生成的：字节 sha256 可能变化，
# 但源码内容不变。锁文件同时记录 content_sha256 时，应接受字节变化并记录
# 实际字节 hash；内容摘要不符则必须失败。
source "$(dirname "$0")/common.sh"

d="$TMP/digest"
python3 "$FIXTURE" --dir "$d" --platform macos --repack-source
out="$d/out"
collect --lock "$d/sources.lock" --platform macos --out "$out" --version 0.1.0 \
  --volume-size 4K >"$TMP/last.out" 2>&1 || {
  sed 's/^/      /' "$TMP/last.out" >&2
  fail "字节变化但内容一致时不应失败"
}
grep -q '内容摘要一致' "$TMP/last.out" || fail "没有提示字节变化"
prov=$(archive_cat "$out" PROVENANCE.json)
grep -q 'VERIFIED_CONTENT_HASH' <<<"$prov" || fail "PROVENANCE 没有 VERIFIED_CONTENT_HASH"

src=$(archive_cat "$out" SOURCES.tsv)
read -r lock_sha content_sha bytes_sha <<<"$(
  awk -F'\t' '$2 == "mpv" { print $5, $6, $7 }' <<<"$src"
)"
[[ -n "$lock_sha" && -n "$content_sha" && -n "$bytes_sha" ]] || fail "SOURCES.tsv 缺 hash 列"
[[ "$lock_sha" != "$bytes_sha" ]] || fail "字节 hash 应已变化"
[[ "$content_sha" == "0"*64 ]] && fail "content_sha256 不应是空值"
ok "字节变化：归档仍按内容摘要通过"

# digest 子命令应稳定、可复现
a=$(python3 "$COLLECT" digest "$d/mpv.tar.gz")
b=$(python3 "$COLLECT" digest "$d/mpv.tar.gz")
[[ "$a" == "$b" ]] || fail "digest 输出不稳定"
ok "digest 子命令"

d2="$TMP/digest-bad"
python3 "$FIXTURE" --dir "$d2" --platform macos --content-mismatch
expect_fail "内容摘要不符必须失败" \
  --lock "$d2/sources.lock" --platform macos --out "$d2/out" --version 0.1.0
grep_last '内容摘要不符'

printf '\n全部通过\n'
