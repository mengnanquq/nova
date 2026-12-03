#!/usr/bin/env bash
# 二进制 / 上游 checksums / 源码 tarball 任一 hash 不符都必须失败且不产出 --out。
source "$(dirname "$0")/common.sh"

for mode in bad-binary bad-published bad-source; do
  d="$TMP/mac-$mode"
  python3 "$FIXTURE" --dir "$d" --platform macos --"$mode"
  expect_fail "$mode 必须 fail closed" \
    --lock "$d/sources.lock" --platform macos --out "$d/out" --version 0.1.0
  grep_last 'sha256|checksums|大小|不.*一致'
done

# Windows 现在是供应商模式：包 hash 不符 / source 未归档也必须在同一 run 里失败。
d="$TMP/win-bad-package"
python3 "$FIXTURE" --dir "$d" --platform windows --bad-binary
expect_fail "windows provider 包 sha256 不符必须 fail closed" \
  --lock "$d/sources.lock" --platform windows --out "$d/out" --version 0.1.0
grep_last 'sha256|不符|provider 取源失败'

d="$TMP/win-bad-source"
python3 "$FIXTURE" --dir "$d" --platform windows --bad-source
expect_fail "windows provider source 未归档必须 fail closed" \
  --lock "$d/sources.lock" --platform windows --out "$d/out" --version 0.1.0
grep_last '未归档|provider 取源失败'

# 对照：同一 fixture 不改坏时必须成功（证明上面的失败不是脚本本身坏了）。
d="$TMP/good"
python3 "$FIXTURE" --dir "$d" --platform macos
collect --lock "$d/sources.lock" --platform macos --out "$d/out" --version 0.1.0 \
  --volume-size 32K >"$TMP/last.out" 2>&1 || { sed 's/^/      /' "$TMP/last.out" >&2; fail "正常 fixture 应成功"; }
[[ -f "$d/out/verify.sh" ]] || fail "成功时缺 verify.sh"
ok "正常 fixture 成功（对照组）"

printf '\n全部通过\n'
