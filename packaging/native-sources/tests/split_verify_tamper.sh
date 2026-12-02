#!/usr/bin/env bash
# 分卷/整包/逐文件 hash：正常绿；缺卷、截断、篡改都红。
source "$(dirname "$0")/common.sh"

d="$TMP/mac"
python3 "$FIXTURE" --dir "$d" --platform macos
out="$d/out"
collect --lock "$d/sources.lock" --platform macos --out "$out" --version 0.1.0 \
  --volume-size 4K >"$TMP/last.out" 2>&1 || { sed 's/^/      /' "$TMP/last.out" >&2; fail "collect 失败"; }

shopt -s nullglob
parts=("$out"/*.tar.zst.part-*)
shopt -u nullglob
(( ${#parts[@]} >= 2 )) || fail "24K 分卷应产生至少 2 卷（实际 ${#parts[@]}）"
(cd "$out" && bash verify.sh) >/dev/null 2>&1 || fail "完整分卷 verify.sh 应通过"
ok "完整分卷校验通过（${#parts[@]} 卷）"

# 截断一卷
cp -a "$out" "$TMP/trunc"
first=$(ls "$TMP/trunc"/*.tar.zst.part-* | head -1)
truncate -s 1 "$first"
if (cd "$TMP/trunc" && bash verify.sh) >"$TMP/last.out" 2>&1; then
  fail "截断分卷后 verify.sh 仍成功"
fi
grep -q 'FAILED\|不符\|错误' "$TMP/last.out" || { sed 's/^/      /' "$TMP/last.out" >&2; fail "截断时没有明确报错"; }
ok "截断分卷 → 红"

# 缺一卷
mv "$(ls "$TMP/trunc"/*.tar.zst.part-* | tail -1)" "$TMP/removed.part"
if (cd "$TMP/trunc" && bash verify.sh) >"$TMP/last.out" 2>&1; then
  fail "缺卷后 verify.sh 仍成功"
fi
ok "缺卷 → 红"

# 直接篡改一个分卷字节（保持大小）
cp -a "$out" "$TMP/tamper"
target=$(ls "$TMP/tamper"/*.tar.zst.part-* | head -1)
printf '\xff' | dd of="$target" bs=1 seek=10 conv=notrunc status=none
if (cd "$TMP/tamper" && bash verify.sh) >"$TMP/last.out" 2>&1; then
  fail "篡改分卷后 verify.sh 仍成功"
fi
ok "篡改分卷 → 红"

printf '\n全部通过\n'
