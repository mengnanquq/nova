#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 回归：源码快照必须只含 git 跟踪的文件，且扫描器能抓住泄漏的 canary/凭证 URL。
#
# 发布阻塞背景：本地重建常常把未跟踪的 .dev/、target/、~/.cargo/credentials* 或
# 临时工作目录一起打进去；这些不属于对应源码，还可能带 token。快照只用
# `git archive HEAD`，扫描器再对生成树做二次门禁。
set -euo pipefail
# shellcheck source=common.sh
. "$(dirname -- "${BASH_SOURCE[0]}")/common.sh"

SNAPSHOT="$SRC_DIR/snapshot-source.sh"
SCAN="$SRC_DIR/scan_tree.py"
for f in "$SNAPSHOT" "$SCAN"; do
  [[ -f "$f" ]] || { printf 'FAIL: 缺 %s\n' "$f" >&2; exit 1; }
done

# --- 1) 只有跟踪文件进快照 -----------------------------------------------------
repo="$TMP/repo"
mkdir -p "$repo/src"
git -C "$repo" init -q
git -C "$repo" config user.name test
git -C "$repo" config user.email test@example.invalid
printf 'tracked\n' >"$repo/src/main.rs"
printf 'GPL text\n' >"$repo/LICENSE"
git -C "$repo" add src/main.rs LICENSE
git -C "$repo" commit -qm "fixture"
commit=$(git -C "$repo" rev-parse HEAD)

# 这些都不能进快照：未跟踪的 canary、.dev、target、以及 .git 自身。
printf 'CANARY-UNTRACKED-123\n' >"$repo/canary.txt"
mkdir -p "$repo/.dev" "$repo/target"
printf 'CANARY-DEV-123\n' >"$repo/.dev/canary"
printf 'CANARY-TARGET-123\n' >"$repo/target/canary"
printf 'CANARY-IGNORED-123\n' >"$repo/ignored.txt"
printf '/ignored.txt\n' >"$repo/.gitignore"
git -C "$repo" add .gitignore
git -C "$repo" commit -qm "ignore"

if expect_success "git 快照" "$SNAPSHOT" --repo "$repo" --commit HEAD --out "$TMP/snap"; then
  [[ -f "$TMP/snap/src/main.rs" && -f "$TMP/snap/LICENSE" ]] \
    && ok "跟踪文件在快照里" || fail "快照缺跟踪文件"
  [[ ! -e "$TMP/snap/.git" ]] && ok "没有 .git" || fail "快照里混进了 .git"
  [[ ! -e "$TMP/snap/canary.txt" && ! -e "$TMP/snap/.dev" && ! -e "$TMP/snap/target" ]] \
    && ok "未跟踪的 canary/.dev/target 未进快照" || fail "快照里混进了未跟踪文件"
  if grep -R 'CANARY-' "$TMP/snap" >/dev/null 2>&1; then
    fail "快照内容里出现 CANARY"
  else
    ok "快照内容里没有 CANARY"
  fi
fi

# --- 2) 扫描器：干净树通过；canary 与凭证 URL 必须失败 -------------------------
if expect_success "干净树扫描" python3 "$SCAN" --tree "$TMP/snap"; then
  ok "干净树通过扫描"
fi

cp -a "$TMP/snap" "$TMP/dirty"
printf 'CANARY-SECRET-456\n' >"$TMP/dirty/leak.txt"
if expect_fail "canary 扫描" python3 "$SCAN" --tree "$TMP/dirty" --canary 'CANARY-SECRET-456'; then
  grep -q 'canary' "$TMP/last.out" && ok "canary 被扫描器发现" || fail "canary 失败信息不明显"
fi

cp -a "$TMP/snap" "$TMP/creds"
printf 'url = "https://user:pass@example.invalid/x"\n' >"$TMP/creds/sources.json"
if expect_fail "凭证 URL 扫描" python3 "$SCAN" --tree "$TMP/creds"; then
  grep -qi 'credential\|凭证\|URL' "$TMP/last.out" && ok "凭证 URL 被拒绝" || fail "凭证 URL 失败信息不明显"
fi

# --- 3) 扫描器：绝对符号链接/逃逸路径必须失败 ---------------------------------
cp -a "$TMP/snap" "$TMP/link"
ln -s /etc/passwd "$TMP/link/escape"
if expect_fail "绝对符号链接" python3 "$SCAN" --tree "$TMP/link"; then
  grep -qi 'symlink\|符号链接' "$TMP/last.out" && ok "绝对符号链接被拒绝" || fail "符号链接失败信息不明显"
fi

finish
