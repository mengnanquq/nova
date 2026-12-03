#!/usr/bin/env bash
# 上游 url 取不到（run 47146263813：freedesktop.org 持续 503）时，从 MSYS2 自己发布的
# 源码包（.src.tar.zst）取同名文件——字节必须等于 PKGBUILD 声明的 sha256，否则仍是缺口。
source "$(dirname "$0")/common.sh"

# 绿：上游缺、源码包里的字节与声明一致 → 归档完整，rc=0，并记下实际取用的来源。
d="$TMP/good"
fixture "$d" --missing-source --source-package good || exit $?
fetch "$d/provider.lock.json" "$d/out" --sources --require-proven
expect_rc 0 "上游缺 + 源码包字节一致 → 归档完整（rc=0）" "$FETCH_RC"
grep_last '改从 MSYS2 源码包取'
[[ "$(prov_json "$d/out" 'd["release_blocking"]')" == "False" ]] || fail "release_blocking 应为 false"
grep -q 'src.tar.zst#missing-1.0.tar.gz' "$d/out/PROVENANCE.json" "$d/out/SOURCES.tsv" \
  || fail "没有记录实际取用的源码包 URL（fetched_from）"
ok "回退来源写进 PROVENANCE/SOURCES"

# 红：源码包里同名文件字节不对 → 不得放行。
d="$TMP/bad"
fixture "$d" --missing-source --source-package bad || exit $?
fetch "$d/provider.lock.json" "$d/out" --sources --require-proven
expect_rc 2 "源码包字节与声明不符 → 拒绝（rc=2）" "$FETCH_RC"
[[ ! -e "$d/out" ]] || fail "拒绝后仍留下 --out"
ok "源码包字节不符不放行"

# 红：上游缺、也没有源码包 → 仍是缺口。
d="$TMP/none"
fixture "$d" --missing-source || exit $?
fetch "$d/provider.lock.json" "$d/out" --sources --require-proven
expect_rc 2 "上游与源码包都取不到 → 拒绝（rc=2）" "$FETCH_RC"
ok "两处都没有仍是缺口"

printf '\n全部通过\n'
