#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 回归：collect.sh 的 --work 是父目录，不是可删除的工作目录；--out 也不能被
# rm -rf。必须只在调用方父目录下 mktemp 私有子目录，失败只删自己创建的那个。
#
# 红：旧实现把 --work 当工作目录本身并在任何退出路径 rm -rf，父目录里的哨兵
# 会被删；OUT.tmp.$$ 也可预测。绿：哨兵和父目录保留，私有 work.* 清理干净。
set -euo pipefail
# shellcheck source=common.sh
. "$(dirname -- "${BASH_SOURCE[0]}")/common.sh"

COLLECT="$SRC_DIR/collect.sh"
[[ -f "$COLLECT" ]] || { printf 'FAIL: 缺 %s\n' "$COLLECT" >&2; exit 1; }

repo="$TMP/repo"
mkdir -p "$repo/src"
cat >"$repo/Cargo.toml" <<'EOF2'
[package]
name = "scope-fixture"
version = "0.0.1"
edition = "2021"
EOF2
: >"$repo/src/lib.rs"
git -C "$repo" init -q
git -C "$repo" config user.name test
git -C "$repo" config user.email test@example.invalid
git -C "$repo" add -A
git -C "$repo" commit -qm fixture

zeros=$(printf '0%.0s' {1..64})
manifest="$TMP/manifest.tsv"
printf 'libfoo.so.1\t%s\tfoo\t1.0\n' "$zeros" >"$manifest"

work_parent="$TMP/work-parent"
out_parent="$TMP/out-parent"
mkdir -p "$work_parent" "$out_parent"
printf 'keep-work-parent\n' >"$work_parent/SENTINEL"
printf 'keep-out-parent\n' >"$out_parent/SENTINEL"
out="$out_parent/archive"

# 失败路径：--apt-mode 非法在 snapshot 之后触发，此时私有 work/out stage 已创建。
if expect_fail "非法 apt-mode 失败" env NOVA_SOURCE_CANARY=CANARY-SCOPE \
  "$COLLECT" --repo "$repo" --manifest "$manifest" --version 0.0.1 --out "$out" \
  --work "$work_parent" --apt-mode bogus --allow-missing-runtime --no-tools; then
  [[ -f "$work_parent/SENTINEL" ]] && ok "失败后 work 父目录哨兵保留" || fail "work 父目录被删"
  [[ -f "$out_parent/SENTINEL" ]] && ok "失败后 out 父目录哨兵保留" || fail "out 父目录被删"
  [[ ! -e "$out" ]] && ok "失败没有留下 --out" || fail "失败留下了 --out"
  if find "$work_parent" -mindepth 1 -maxdepth 1 -name 'work.*' -print -quit | grep -q .; then
    fail "失败后私有 work.* 未清理"
  else
    ok "失败后只清理自己的 work.*"
  fi
  if find "$out_parent" -mindepth 1 -maxdepth 1 -name '.archive.tmp.*' -print -quit | grep -q .; then
    fail "失败后私有 out stage 未清理"
  else
    ok "失败后只清理自己的 out stage"
  fi
fi

# 非空 --out：必须在创建 work 前失败，且不能删除哨兵。
nonempty="$out_parent/nonempty"
mkdir -p "$nonempty"
printf 'keep-out\n' >"$nonempty/SENTINEL"
if expect_fail "非空 --out" env NOVA_SOURCE_CANARY=CANARY-SCOPE \
  "$COLLECT" --repo "$repo" --manifest "$manifest" --version 0.0.1 --out "$nonempty" \
  --work "$work_parent" --apt-mode bogus --allow-missing-runtime --no-tools; then
  grep -q '非空' "$TMP/last.out" && ok "非空 --out 被拒绝" || fail "非空 --out 失败信息不明显"
  [[ -f "$nonempty/SENTINEL" ]] && ok "非空 --out 哨兵保留" || fail "非空 --out 被递归删除"
fi

# 发布路径缺 --runtime-file：必须硬失败，而不是静默生成不完整归档。
if expect_fail "缺 runtime-file" env NOVA_SOURCE_CANARY=CANARY-SCOPE \
  "$COLLECT" --repo "$repo" --manifest "$manifest" --version 0.0.1 --out "$out" \
  --work "$work_parent" --apt-mode bogus --no-tools; then
  grep -q 'runtime-file' "$TMP/last.out" && ok "缺 runtime-file 被拒绝" || fail "缺 runtime 失败信息不明显"
fi

finish
