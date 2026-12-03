#!/usr/bin/env bash
# 红：gpg 导入 keyring 失败（run 47115243656 的 MSYS gpg 路径问题就是这样炸的）→ 必须退出 2，
# 不得以 Python 默认的 1 冒充「仅源码侧阻塞」，也不得留下 --out。
source "$(dirname "$0")/common.sh"

d="$TMP/gpgfail"
fixture "$d" || exit $?

real_gpg=$(command -v gpg)
mkdir -p "$TMP/bin"
cat >"$TMP/bin/gpg" <<STUB
#!/usr/bin/env bash
for a in "\$@"; do [ "\$a" = "--import" ] && { echo "gpg: import failed (stub)" >&2; exit 2; }; done
exec "$real_gpg" "\$@"
STUB
chmod +x "$TMP/bin/gpg"

PATH="$TMP/bin:$PATH" fetch "$d/provider.lock.json" "$d/out" --sources
expect_rc 2 "keyring 导入失败 → 硬错误 rc=2（不是 1）" "$FETCH_RC"
grep_last 'msys2-keyring'
[[ ! -e "$d/out" ]] || fail "导入失败仍留下 --out"
ok "导入失败不产出"

printf '\n全部通过\n'
