#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 回归测试：AppDir 必须逐库带上第三方版权/许可文本，并且发布模式
# （NOVA_REQUIRE_LICENSE_FILES=1）在缺任何一个时 fail closed。
#
# 全部用假数据：假 ldd（指向一个真实的非白名单系统库）、假 dpkg/dpkg-query
# （把该库归到 fakepkg 1.0-1）、假 key、假二进制、假 /usr/share/common-licenses
# （NOVA_COMMON_LICENSES_DIR）。只走 NOVA_APPDIR_ONLY=1，不编译、不下载
# appimagetool、不碰 target/release 与仓库的 .dev/、dist/。
#
# 修复前应红：AppDir 里只有 Nova LICENSE / TMDB NOTICE / bundled-libraries.txt，
# 没有逐库版权文本，也没有 third-party-licenses.tsv。
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd -- "$SCRIPT_DIR/../../.." && pwd)
BUILD_SH="$ROOT/packaging/appimage/build.sh"

FAKE_KEY=0123456789abcdef0123456789abcdef

FAILURES=0
fail() { printf 'FAIL: %s\n' "$*" >&2; FAILURES=$((FAILURES + 1)); }
ok() { printf 'ok   %s\n' "$*"; }
skip() { printf 'skip %s\n' "$*"; }
skip_all() { printf 'skip %s\n' "$*"; exit 0; }

if [[ ! -x "$BUILD_SH" ]]; then
  printf 'FAIL: %s 不存在或不可执行\n' "$BUILD_SH" >&2
  exit 1
fi
if [[ ! -x /bin/true ]]; then
  printf 'FAIL: 没有 /bin/true 可当假二进制\n' >&2
  exit 1
fi
command -v ldconfig >/dev/null 2>&1 || skip_all "没有 ldconfig，找不到可用于假 ldd 的真实系统库"

TMP=$(mktemp -d "${TMPDIR:-/tmp}/nova-appimage-licenses.XXXXXX")
cleanup() { rm -rf "$TMP"; }
trap cleanup EXIT

# 仓库 .dev/ 与 dist/ 快照：全程用 NOVA_* 覆盖到 $TMP，不能碰仓库目录。
repo_snapshot() {
  local dir
  for dir in "$ROOT/.dev" "$ROOT/dist"; do
    if [[ -d "$dir" ]]; then
      find "$dir" -mindepth 1 -printf '%p %s\n' | LC_ALL=C sort
    else
      printf '<absent> %s\n' "$dir"
    fi
  done
}
BEFORE=$(repo_snapshot)

# 找一个真实的、不在 host-libs 白名单里的系统库当“捆绑库”。
mapfile -t HOST_PATTERNS < <(grep -vE '^\s*(#|$)' "$ROOT/packaging/appimage/host-libs.txt")
is_host_lib() {
  local base="$1" pat
  for pat in "${HOST_PATTERNS[@]}"; do
    [[ "$base" =~ $pat ]] && return 0
  done
  return 1
}
DEP=""
while IFS= read -r cand; do
  base=$(basename -- "$cand")
  [[ -f "$cand" ]] || continue
  is_host_lib "$base" && continue
  DEP="$cand"
  break
done < <(ldconfig -p 2>/dev/null | awk '{print $NF}' |
  grep -E '^/(usr/lib|usr/lib64|lib|lib64)/' | sort -u)
[[ -n "$DEP" ]] || skip_all "找不到可当捆绑库的真实系统库"
printf '用 %s 当假捆绑库\n' "$DEP" >&2
DEP_BASE=$(basename -- "$DEP")

# ---- 假二进制（真 ELF + 假 key） ------------------------------------------
BIN="$TMP/bin/nova-desktop"
mkdir -p "$(dirname -- "$BIN")"
cp /bin/true "$BIN"
printf '%s' "$FAKE_KEY" >>"$BIN"

# ---- 假 ldd：只报一个非白名单系统库 ---------------------------------------
mkdir -p "$TMP/fakebin"
cat >"$TMP/fakebin/ldd" <<'FAKE_LDD'
#!/bin/sh
if [ "$1" = "--version" ]; then
  echo "ldd (GNU libc) 2.39"
  exit 0
fi
printf '\t%s => %s (0x00007f0000000000)\n' "$FAKE_DEP_BASE" "$FAKE_DEP_PATH"
exit 0
FAKE_LDD
chmod 0755 "$TMP/fakebin/ldd"

# ---- 假 dpkg / dpkg-query：把任何路径归到 fakepkg 1.0-1 --------------------
cat >"$TMP/fakebin/dpkg" <<'FAKE_DPKG'
#!/bin/sh
case "$1" in
  -S|--search)
    printf 'fakepkg: %s\n' "${3:-}"
    exit 0
    ;;
  -L|--listfiles)
    if [ -n "${FAKE_LICENSE_FILE:-}" ] && [ -f "$FAKE_LICENSE_FILE" ]; then
      printf '%s\n' "$FAKE_LICENSE_FILE"
    fi
    exit 0
    ;;
esac
exit 1
FAKE_DPKG
cat >"$TMP/fakebin/dpkg-query" <<'FAKE_DPKG_QUERY'
#!/bin/sh
printf '1.0-1'
FAKE_DPKG_QUERY
chmod 0755 "$TMP/fakebin/dpkg" "$TMP/fakebin/dpkg-query"

LICENSE_FILE="$TMP/fakedoc/copyright"
mkdir -p "$(dirname -- "$LICENSE_FILE")"
printf 'fakepkg 1.0-1 copyright\n\nFake package license text.\n' >"$LICENSE_FILE"

# ---- 假公共许可证目录：只有 Debian 的短名（Noble 实测就这些） --------------
COMMON_DIR="$TMP/common-licenses"
mkdir -p "$COMMON_DIR"
for name in GPL-1 GPL-2 GPL-3 LGPL-2 LGPL-2.1 LGPL-3 AGPL-3 GFDL-1.2 GFDL-1.3 Apache-2.0; do
  printf 'FAKE %s TEXT (nova test)\n' "$name" >"$COMMON_DIR/$name"
done

run_build() { # $1=日志标签；其余是额外的环境变量赋值
  local tag="$1"; shift
  ( cd "$ROOT" && env \
      PATH="$TMP/fakebin:$PATH" \
      NOVA_SKIP_BUILD=1 NOVA_BIN="$BIN" NOVA_TMDB_KEY="$FAKE_KEY" \
      NOVA_APPDIR_ONLY=1 NOVA_PKG_TOOL=dpkg \
      NOVA_WORK_DIR="$TMP/work" NOVA_CACHE_DIR="$TMP/cache" NOVA_DIST_DIR="$TMP/dist" \
      NOVA_COMMON_LICENSES_DIR="$COMMON_DIR" \
      FAKE_DEP_BASE="$DEP_BASE" FAKE_DEP_PATH="$DEP" FAKE_LICENSE_FILE="$LICENSE_FILE" \
      "$@" "$BUILD_SH" ) >"$TMP/out-$tag" 2>&1
}

TSV="$TMP/work/AppDir/usr/share/licenses/nova/third-party-licenses.tsv"
LIC_DIR="$TMP/work/AppDir/usr/share/licenses/nova/third-party"

# ---- 1) 有版权文件：发布模式成功，文本落盘且索引可核对 -------------------
status=0
run_build good NOVA_REQUIRE_LICENSE_FILES=1 || status=$?
if [[ $status -ne 0 ]]; then
  fail "有版权文件时发布模式应当成功（实际 ${status}）：$(cat "$TMP/out-good" 2>/dev/null)"
else
  ok "有版权文件时发布模式成功"
fi
copied="$LIC_DIR/fakepkg/$(basename -- "$LICENSE_FILE")"
if [[ -f "$copied" ]] && cmp -s "$copied" "$LICENSE_FILE"; then
  ok "第三方版权文本随 AppDir 落盘：${copied#"$TMP/work/AppDir/"}"
else
  fail "AppDir 里没有逐字节一致的第三方版权文本：$copied"
fi
if [[ -f "$TSV" ]]; then
  row=$(grep -v '^#' "$TSV" | grep -v '^$' | head -n 1 || true)
  cols=$(awk -F '\t' 'NR==1 {print NF}' <<<"$row")
  if [[ "$cols" == "5" ]]; then
    ok "third-party-licenses.tsv 数据行是 5 列"
  else
    fail "third-party-licenses.tsv 数据行不是 5 列：$row"
  fi
  want_sha=$(sha256sum -- "$LICENSE_FILE" | awk '{print $1}')
  case "$row" in
    fakepkg$'\t'1.0-1$'\t'*"$(basename -- "$LICENSE_FILE")"*"$want_sha"$'\t'ok)
      ok "索引把 fakepkg 1.0-1 映射到随包文本，sha256 一致"
      ;;
    *)
      fail "索引内容不对：$row"
      ;;
  esac
else
  fail "AppDir 里没有 third-party-licenses.tsv"
fi

# ---- 2) 缺版权文件：发布模式必须 fail closed -----------------------------
rm -rf "$TMP/work" "$TMP/dist"
status=0
run_build missing-strict NOVA_REQUIRE_LICENSE_FILES=1 FAKE_LICENSE_FILE="" || status=$?
if [[ $status -ne 0 ]]; then
  ok "发布模式下缺版权文本时退出非 0"
else
  fail "发布模式下缺版权文本仍然成功"
fi
if grep -q '版权/许可' "$TMP/out-missing-strict"; then
  ok "缺版权文本的错误信息点明“版权/许可”"
else
  fail "缺版权文本的错误信息不明显：$(cat "$TMP/out-missing-strict" 2>/dev/null)"
fi
[[ ! -e "$TMP/dist" ]] && ok "失败路径没有产物" || fail "失败路径留下了 dist/"

# ---- 3) 缺版权文件：非发布模式只告警、索引标 missing --------------------
rm -rf "$TMP/work" "$TMP/dist"
status=0
run_build missing-lax FAKE_LICENSE_FILE="" || status=$?
if [[ $status -eq 0 ]]; then
  ok "本地模式缺版权文本不阻断"
else
  fail "本地模式缺版权文本却失败（${status}）：$(cat "$TMP/out-missing-lax" 2>/dev/null)"
fi
if grep -q $'^fakepkg\t1.0-1\t-\t-\tmissing$' "$TSV" 2>/dev/null; then
  ok "缺版权文本时索引写 missing（不伪装成 ok）"
else
  fail "索引没有 missing 行：$(grep -v '^#' "$TSV" 2>/dev/null)"
fi

# ---- 4) SPDX 风格名字只按精确等价名单映射（GPL-3.0 → GPL-3） -------------
printf 'fakepkg copyright\nLicense: GPL-3.0-or-later\n/usr/share/common-licenses/GPL-3.0\n' >"$LICENSE_FILE"
rm -rf "$TMP/work" "$TMP/dist"
status=0
run_build spdx-mapped NOVA_REQUIRE_LICENSE_FILES=1 || status=$?
if [[ $status -eq 0 && -f "$LIC_DIR/common/GPL-3.txt" ]] &&
   cmp -s "$LIC_DIR/common/GPL-3.txt" "$COMMON_DIR/GPL-3"; then
  ok "GPL-3.0 映射到 Debian 的 GPL-3 正文并随包"
else
  fail "GPL-3.0 没有映射成 GPL-3 正文（status=${status}）：$(cat "$TMP/out-spdx-mapped" 2>/dev/null)"
fi
if grep -q $'common/GPL-3.txt' "$TSV" 2>/dev/null; then
  ok "索引里记的是映射后的 common/GPL-3.txt"
else
  fail "索引没有记映射后的 common/GPL-3.txt：$(grep -v '^#' "$TSV" 2>/dev/null)"
fi

# 未知 SPDX 名字不能被宽匹配成 GPL-3：发布模式必须失败。
printf 'fakepkg copyright\nLicense: GPL-3.0-with-nova-fake-exception\n/usr/share/common-licenses/GPL-3.0-with-nova-fake-exception\n' >"$LICENSE_FILE"
rm -rf "$TMP/work" "$TMP/dist"
status=0
run_build spdx-unknown NOVA_REQUIRE_LICENSE_FILES=1 || status=$?
if [[ $status -ne 0 ]]; then
  ok "未知 SPDX 名字（GPL-3.0-with-…）没有被当成 GPL-3，发布模式失败"
else
  fail "未知 SPDX 名字被宽匹配成了 GPL-3"
fi
if [[ -f "$TMP/work/AppDir/usr/share/licenses/nova/third-party/missing-common-licenses.txt" ]]; then
  ok "缺正文的公共许可证名字记进了 missing-common-licenses.txt"
else
  fail "没有记录缺失的公共许可证名字"
fi

# ---- 5) 引用的公共许可证正文不存在：发布模式也必须失败 ------------------
printf 'fakepkg copyright\n/usr/share/common-licenses/NoSuchLicenseNovaTest\n' >"$LICENSE_FILE"
rm -rf "$TMP/work" "$TMP/dist"
status=0
run_build common-missing NOVA_REQUIRE_LICENSE_FILES=1 || status=$?
[[ $status -ne 0 ]] && ok "引用的公共许可证正文缺失时发布模式失败" ||
  fail "引用的公共许可证正文缺失时发布模式仍然成功"

# ---- 5b) 映射必须与 source/apt-source.sh 的 Noble 口径一致（已知别名） ----
# 不是拿 source 的通配规则来放宽 build：只比较 build 的**精确别名**在两边是否
# 落到同一个 Debian short name；未知名字仍由上面的负例证明不会被宽匹配。
APTSRC="$ROOT/packaging/source/apt-source.sh"
if [[ -f "$APTSRC" ]]; then
  build_map=$(awk '/^common_license_name\(\) \{/{f=1} f{print} f && /^\}/{exit}' "$BUILD_SH")
  source_map=$(awk '/^common_license_name\(\) \{/{f=1} f{print} f && /^\}/{exit}' "$APTSRC" |
    sed 's/^common_license_name()/source_common_license_name()/')
  if [[ -n "$build_map" && -n "$source_map" ]]; then
    eval "$build_map"
    eval "$source_map"
    mapfile -t BUILD_ALIASES < <(printf '%s\n' "$build_map" |
      sed -n 's/^    \([^)]*\)) printf .*/\1/p' | tr '|' '\n')
    map_ok=1
    for alias in "${BUILD_ALIASES[@]}"; do
      [[ -n "$alias" && "$alias" != '*' ]] || continue
      got=$(common_license_name "$alias")
      want=$(source_common_license_name "$alias")
      if [[ "$got" != "$want" ]]; then
        map_ok=0
        fail "映射与 source/apt-source.sh 不一致：$alias -> ${got}（source ${want}）"
      fi
    done
    [[ "$map_ok" == "1" ]] && ok "已知 SPDX 别名与 source/apt-source.sh 的 Noble 口径一致"
  else
    fail "抽不出 build.sh 或 apt-source.sh 的 common_license_name"
  fi
else
  skip "没有 ${APTSRC}，跳过映射一致性检查"
fi

# ---- 6) 真实 Noble（只读、不联网、不编译）：真实 copyright 解析 -------------
# 在已装好的 ubuntu:24.04 容器里，用**镜像自带**的真实 dpkg 包（本轮取 libc6，
# 它的 /usr/share/doc/libc6/copyright 引用 GFDL-1.3/GPL-2/LGPL-2.1 三个公共许可证）
# 直接测 build.sh 里的 license_files_of / copy_common_license_refs。不 apt 安装、
# 不联网、不取源码、不跑 appimagetool、不写容器（只读挂载）；镜像不可用时跳过。
if command -v docker >/dev/null 2>&1 &&
   docker image inspect ubuntu:24.04 >/dev/null 2>&1; then
  # 抽函数：build.sh 的 NOBLE-LICENSE-FUNCS 标记之间（license_files_of …
  # copy_common_license_refs），在 Noble 容器里用真实 dpkg 数据直测。
  FUNCS="$TMP/noble-funcs.sh"
  awk '/^# NOBLE-LICENSE-FUNCS-BEGIN$/{f=1;next} /^# NOBLE-LICENSE-FUNCS-END$/{f=0} f' \
    "$BUILD_SH" >"$FUNCS"
  if [[ ! -s "$FUNCS" ]]; then
    fail "build.sh 里没有 NOBLE-LICENSE-FUNCS 标记（测试需要抽 license 函数）"
  else
    mkdir -p "$TMP/noble-out"
    chmod -R a+rX "$TMP/noble-funcs.sh"
    noble_out="$TMP/out-noble-real"
    noble_script='
set -euo pipefail
PKG_TOOL=dpkg
THIRD_PARTY_DIR="$1"
COMMON_LIC_DIR="$THIRD_PARTY_DIR/common"
COMMON_LICENSES_DIR=/usr/share/common-licenses
mkdir -p "$THIRD_PARTY_DIR" "$COMMON_LIC_DIR"
. /t/noble-funcs.sh
pkg=""
for cand in libc6 libgcc-s1 libstdc++6 bash; do
  if dpkg-query -W -f="\${Status}" "$cand" 2>/dev/null | grep -q "install ok installed"; then
    pkg="$cand"
    break
  fi
done
[ -n "$pkg" ] || { echo "NO-INSTALLED-PKG" >&2; exit 4; }
pver=$(dpkg-query -W -f="\${Version}" "$pkg")
echo "PKG=$pkg $pver"
files=$(license_files_of "$pkg" | sort -u)
[ -n "$files" ] || { echo "NO-COPYRIGHT:$pkg" >&2; exit 5; }
lic_files=()
lic_status=ok
for src in $files; do
  dest="$THIRD_PARTY_DIR/$pkg/$(basename -- "$src")"
  mkdir -p "$THIRD_PARTY_DIR/$pkg"
  case "$src" in
    *.gz) zcat -- "$src" >"$dest" ;;
    *) cp -p -- "$src" "$dest" ;;
  esac
  lic_files+=("$pkg/$(basename -- "$dest")")
  if ! out=$(copy_common_license_refs "$dest"); then
    lic_status=missing
  fi
  while IFS= read -r cref; do
    [ -n "$cref" ] || continue
    lic_files+=("$cref")
  done <<<"$out"
done
echo "STATUS=$lic_status"
printf "FILES=%s\n" "$(IFS=,; echo "${lic_files[*]}")"
for f in "${lic_files[@]}"; do
  [ -s "$THIRD_PARTY_DIR/$f" ] || { echo "EMPTY:$f" >&2; exit 6; }
done
'
    printf '%s\n' "$noble_script" >"$TMP/noble-run.sh"
    chmod 0755 "$TMP/noble-run.sh"
    if timeout 300 docker run --rm --network none --cpus 2 --memory 4g \
        --user "$(id -u):$(id -g)" \
        -v "$TMP:/t:ro" -v "$TMP/noble-out:/out" \
        ubuntu:24.04 /bin/bash /t/noble-run.sh /out >"$noble_out" 2>&1; then
      noble_pkg=$(sed -n 's/^PKG=//p' "$noble_out" | head -n 1)
      noble_status=$(sed -n 's/^STATUS=//p' "$noble_out" | head -n 1)
      noble_files=$(sed -n 's/^FILES=//p' "$noble_out" | head -n 1)
      if [[ "$noble_status" == "ok" ]]; then
        ok "Noble 真实 copyright（${noble_pkg}）解析出许可正文，状态 ok"
      else
        fail "Noble 真实 copyright（${noble_pkg}）被标成 ${noble_status}：$(cat "$noble_out")"
      fi
      case ",$noble_files," in
        *,common/GPL-2.txt,*) ok "Noble 真实数据：GPL-2 正文随包（映射到 short name）" ;;
        *) fail "Noble 真实数据：没有 GPL-2 正文：$noble_files" ;;
      esac
      case ",$noble_files," in
        *,common/LGPL-2.1.txt,*) ok "Noble 真实数据：LGPL-2.1 正文随包" ;;
        *) fail "Noble 真实数据：没有 LGPL-2.1 正文：$noble_files" ;;
      esac
      case ",$noble_files," in
        *,common/GFDL-1.3.txt,*) ok "Noble 真实数据：GFDL-1.3 正文随包" ;;
        *) fail "Noble 真实数据：没有 GFDL-1.3 正文：$noble_files" ;;
      esac
    else
      skip "Noble 真实数据：docker run ubuntu:24.04 不可用（见 ${noble_out}）"
      tail -20 "$noble_out" >&2 || true
    fi
  fi
else
  skip "Noble 真实数据：没有 docker 或 ubuntu:24.04 镜像"
fi

# ---- 全程不碰仓库的 .dev/ 与 dist/ ----------------------------------------
AFTER=$(repo_snapshot)
if [[ "$BEFORE" == "$AFTER" ]]; then
  ok "仓库 .dev/ 与 dist/ 没有变化"
else
  fail "测试改动了仓库 .dev/ 或 dist/"
fi

if [[ $FAILURES -ne 0 ]]; then
  printf '%d 项失败\n' "$FAILURES" >&2
  exit 1
fi
printf '全部通过\n'
