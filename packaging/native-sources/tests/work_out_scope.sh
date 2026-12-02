#!/usr/bin/env bash
# --work 是父目录、--out 不许覆盖已有内容；工具只清理自己的 mktemp 子目录。
source "$(dirname "$0")/common.sh"

d="$TMP/scope"
python3 "$FIXTURE" --dir "$d/fx" --platform macos
work="$d/work-parent"
mkdir -p "$work"
printf 'keep-me\n' >"$work/sentinel"
printf 'keep-me-too\n' >"$d/out-parent-sentinel"

collect --lock "$d/fx/sources.lock" --platform macos --out "$d/out" --version 0.1.0 \
  --work "$work" --volume-size 24K >"$TMP/last.out" 2>&1 || { sed 's/^/      /' "$TMP/last.out" >&2; fail "正常 collect 失败"; }
[[ "$(cat "$work/sentinel")" = keep-me ]] || fail "父目录 sentinel 被改"
[[ "$(cat "$d/out-parent-sentinel")" = keep-me-too ]] || fail "out 的父目录 sentinel 被改"
shopt -s nullglob
leftovers=("$work"/native-sources-work.*)
shopt -u nullglob
(( ${#leftovers[@]} == 0 )) || fail "工作目录没有清理：${leftovers[*]}"
ok "父目录 sentinel 保留、私有 work 已清理"

# 失败时也不能留 --out 或 work 残留
d2="$TMP/scope-fail"
python3 "$FIXTURE" --dir "$d2/fx" --platform macos --bad-binary
expect_fail "失败时不产出 --out" \
  --lock "$d2/fx/sources.lock" --platform macos --out "$d2/out" --version 0.1.0 --work "$d2/work"
[[ ! -d "$d2/work" ]] || { shopt -s nullglob; l=("$d2/work"/native-sources-work.*); shopt -u nullglob; (( ${#l[@]} == 0 )) || fail "失败后留下 work 目录"; }
[[ ! -e "$d2/out" ]] || fail "失败后留下 out"

mkdir -p "$TMP/nonempty"
printf x >"$TMP/nonempty/existing"
if collect --lock "$d/fx/sources.lock" --platform macos --out "$TMP/nonempty" --version 0.1.0 \
  >"$TMP/last.out" 2>&1; then
  fail "--out 非空时命令意外成功"
fi
[[ "$(cat "$TMP/nonempty/existing")" = x ]] || fail "已有 out 内容被改"
[[ $(find "$TMP/nonempty" -mindepth 1 | wc -l) -eq 1 ]] || fail "失败时往已有 out 里写了东西"
grep_last 'out.*存在|非空'
ok "--out 非空 → 红且不写入"

printf '\n全部通过\n'
