#!/usr/bin/env bash
# 二进制 / 上游 checksums / 源码 tarball 任一 hash 不符都必须失败且不产出 --out。
source "$(dirname "$0")/common.sh"

for mode in bad-binary bad-published bad-source; do
  d="$TMP/$mode"
  python3 "$FIXTURE" --dir "$d" --platform windows --"$mode"
  expect_fail "$mode 必须 fail closed" \
    --lock "$d/sources.lock" --platform windows --out "$d/out" --version 0.1.0
  grep_last 'sha256|checksums|大小|不.*一致'
done

# 对照：同一 fixture 不改坏时必须成功（证明上面的失败不是脚本本身坏了）。
d="$TMP/good"
python3 "$FIXTURE" --dir "$d" --platform macos
collect --lock "$d/sources.lock" --platform macos --out "$d/out" --version 0.1.0 \
  --volume-size 32K >"$TMP/last.out" 2>&1 || { sed 's/^/      /' "$TMP/last.out" >&2; fail "正常 fixture 应成功"; }
[[ -f "$d/out/verify.sh" ]] || fail "成功时缺 verify.sh"
ok "正常 fixture 成功（对照组）"

printf '\n全部通过\n'
