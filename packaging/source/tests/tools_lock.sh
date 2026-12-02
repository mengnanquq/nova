#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 回归：外部工具/运行时来源锁必须 fail closed。
#
# 规则：
#   - 只允许 apt / git / record 三种来源；kind 未知直接失败；
#   - git 必须是白名单 host + 40 位 commit + 对应二进制的 sha256；
#   - apt 必须写包名，版本可写 candidate/精确版本；
#   - record 仅用于“不随产物分发”的工具链，必须写明理由，且不能是 git/apt。
#   - 缺少 appimagetool 的 pin（commit 或 sha256）时 release 不能继续。
set -euo pipefail
# shellcheck source=common.sh
. "$(dirname -- "${BASH_SOURCE[0]}")/common.sh"

VALIDATE="$SRC_DIR/validate_tools.py"
[[ -f "$VALIDATE" ]] || { printf 'FAIL: 缺 %s\n' "$VALIDATE" >&2; exit 1; }

cat >"$TMP/allowlist.txt" <<'EOF'
# git host 白名单
git https://github.com/AppImage/appimagetool.git
git https://github.com/mpv-player/mpv.git
apt archive.ubuntu.com
apt security.ubuntu.com
EOF

COMMIT=11d54c9acc7f246df1398050a4b880314ac76862
SHA=e8c1169c4af66c3184d7ee110713d4be04befe671fa358e2c1591ee840553b03
cat >"$TMP/tools.tsv" <<EOF
# name	kind	source	ref	binary-sha256	note
appimagetool	git	https://github.com/AppImage/appimagetool.git	$COMMIT	$SHA	构建 AppImage 的工具；不随最终产物分发
squashfs-tools	apt	squashfs-tools	candidate	-	mksquashfs 由 appimagetool 内置，发行版源码用于核对
rust	record	rustc	1.85.0	-	构建工具链；不随产物分发，记录 rustc -vV commit
EOF

if expect_success "合法 tools.tsv" python3 "$VALIDATE" --file "$TMP/tools.tsv" --allowlist "$TMP/allowlist.txt"; then
  ok "合法 tools.tsv 通过"
fi

# 未知 kind。
sed 's/^appimagetool\tgit/appimagetool\tcurl/' "$TMP/tools.tsv" >"$TMP/badkind.tsv"
if expect_fail "未知 kind" python3 "$VALIDATE" --file "$TMP/badkind.tsv" --allowlist "$TMP/allowlist.txt"; then
  grep -q 'kind' "$TMP/last.out" && ok "未知 kind 被拒绝" || fail "未知 kind 失败信息不明显"
fi

# git ref 不是 commit。
sed "s/$COMMIT/main/" "$TMP/tools.tsv" >"$TMP/badref.tsv"
if expect_fail "git ref 未 pin" python3 "$VALIDATE" --file "$TMP/badref.tsv" --allowlist "$TMP/allowlist.txt"; then
  grep -qi 'commit\|pin' "$TMP/last.out" && ok "未 pin 的 git ref 被拒绝" || fail "未 pin 失败信息不明显"
fi

# 非白名单 host。
sed "s#https://github.com/AppImage/appimagetool.git#https://evil.example/appimagetool.git#" \
  "$TMP/tools.tsv" >"$TMP/badhost.tsv"
if expect_fail "非白名单 host" python3 "$VALIDATE" --file "$TMP/badhost.tsv" --allowlist "$TMP/allowlist.txt"; then
  grep -qi '白名单\|allowlist' "$TMP/last.out" && ok "非白名单 host 被拒绝" || fail "白名单失败信息不明显"
fi

# git 缺 binary sha256。
awk -F '\t' 'BEGIN{OFS="\t"} /^#/ {print; next} $2=="git" {$5="-"} {print}' \
  "$TMP/tools.tsv" >"$TMP/nosha.tsv"
if expect_fail "git 缺 binary sha256" python3 "$VALIDATE" --file "$TMP/nosha.tsv" --allowlist "$TMP/allowlist.txt"; then
  grep -qi 'sha256' "$TMP/last.out" && ok "缺 binary sha256 被拒绝" || fail "sha256 失败信息不明显"
fi

# record 缺理由。
awk -F '\t' 'BEGIN{OFS="\t"} /^#/ {print; next} $1=="rust" {$6=""} {print}' \
  "$TMP/tools.tsv" >"$TMP/nonote.tsv"
if expect_fail "record 缺理由" python3 "$VALIDATE" --file "$TMP/nonote.tsv" --allowlist "$TMP/allowlist.txt"; then
  grep -qi '理由\|note' "$TMP/last.out" && ok "record 缺理由被拒绝" || fail "record 理由失败信息不明显"
fi

# 必需工具缺失：appimagetool 被删掉，但 release 要求它存在。
grep -v '^appimagetool' "$TMP/tools.tsv" >"$TMP/missing.tsv"
if expect_fail "缺 appimagetool" python3 "$VALIDATE" --file "$TMP/missing.tsv" \
  --allowlist "$TMP/allowlist.txt" --require appimagetool; then
  grep -q 'appimagetool' "$TMP/last.out" && ok "必需工具缺失被拒绝" || fail "必需工具失败信息不明显"
fi

finish
