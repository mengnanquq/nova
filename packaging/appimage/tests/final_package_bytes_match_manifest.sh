#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 回归测试：`build.sh` 的 verify_final_package 必须在**最终 AppImage** 上核对
# usr/lib 字节与第三方许可文本，不能把“装 AppDir 时”的 hash 当成随包字节。
#
# 做法：从 build.sh 抽出 verify_final_package（`verify_final_package() {` 到
# `# END verify_final_package` 之间的行）单独 source，再用合成的“AppImage”
# （一个只会 `--appimage-extract` 解出 squashfs-root 的脚本）做红/绿对照。
# 不编译、不下载、不执行真实 appimagetool，也不碰仓库的 .dev/ 与 dist/。
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd -- "$SCRIPT_DIR/../../.." && pwd)
BUILD_SH="$ROOT/packaging/appimage/build.sh"

FAILURES=0
fail() { printf 'FAIL: %s\n' "$*" >&2; FAILURES=$((FAILURES + 1)); }
ok() { printf 'ok   %s\n' "$*"; }

[[ -f "$BUILD_SH" ]] || { printf 'FAIL: 缺 %s\n' "$BUILD_SH" >&2; exit 1; }
command -v python3 >/dev/null 2>&1 || { printf 'FAIL: 缺 python3\n' >&2; exit 1; }

TMP=$(mktemp -d "${TMPDIR:-/tmp}/nova-final-package.XXXXXX")
cleanup() { rm -rf "$TMP"; }
trap cleanup EXIT

# ---- 抽出函数 -------------------------------------------------------------
FUNC="$TMP/verify_final_package.sh"
awk '/^verify_final_package\(\) \{/{f=1} f{print} f && /^# END verify_final_package$/{exit}' \
  "$BUILD_SH" >"$FUNC"
if [[ ! -s "$FUNC" ]] || ! grep -q '^verify_final_package() {' "$FUNC"; then
  fail "build.sh 里没有 verify_final_package（最终包字节核对）"
  printf '1 项失败\n' >&2
  exit 1
fi
ok "build.sh 里有 verify_final_package"
# shellcheck source=/dev/null
. "$FUNC"

# ---- 合成一份“最终 AppImage”：解包后得到 $PAYLOAD ------------------------
make_appimage() { # $1=输出脚本 $2=解包内容目录
  local out="$1" payload="$2"
  {
    printf '#!/bin/sh\n'
    printf 'set -e\n'
    printf '[ "$1" = "--appimage-extract" ] || { echo "unsupported: $*" >&2; exit 2; }\n'
    printf 'cp -a -- %q squashfs-root\n' "$payload"
  } >"$out"
  chmod 0755 "$out"
}

# 造一个与 build.sh 产物布局一致的树。
make_tree() { # $1=目录；$2=lib 内容；$3=许可状态 ok|missing
  local dir="$1" libtext="$2" status="$3" lic="$1/usr/share/licenses/nova"
  mkdir -p "$dir/usr/lib" "$dir/usr/share/licenses/nova/third-party/fakepkg"
  printf '%s\n' "$libtext" >"$dir/usr/lib/libfake.so.1"
  printf 'fakepkg copyright text\n' >"$lic/third-party/fakepkg/copyright"
  printf 'FAKE COMMON GPL-3\n' >"$lic/third-party/common-GPL-3.txt"
  local lib_sha lic_sha common_sha
  lib_sha=$(sha256sum "$dir/usr/lib/libfake.so.1" | awk '{print $1}')
  lic_sha=$(sha256sum "$lic/third-party/fakepkg/copyright" | awk '{print $1}')
  common_sha=$(sha256sum "$lic/third-party/common-GPL-3.txt" | awk '{print $1}')
  mkdir -p "$lic/third-party/common"
  mv "$lic/third-party/common-GPL-3.txt" "$lic/third-party/common/GPL-3.txt"
  if [[ "$status" == "missing" ]]; then
    printf 'libfake.so.1\t%s\tfakepkg\t1.0-1\n' "$lib_sha" >"$lic/bundled-libraries.txt"
    printf '# 索引\n' >"$lic/third-party-licenses.tsv"
    printf 'fakepkg\t1.0-1\t-\t-\tmissing\n' >>"$lic/third-party-licenses.tsv"
    return 0
  fi
  printf 'libfake.so.1\t%s\tfakepkg\t1.0-1\n' "$lib_sha" >"$lic/bundled-libraries.txt"
  printf '# 索引\n' >"$lic/third-party-licenses.tsv"
  printf 'fakepkg\t1.0-1\tfakepkg/copyright,common/GPL-3.txt\t%s,%s\tok\n' \
    "$lic_sha" "$common_sha" >>"$lic/third-party-licenses.tsv"
}

run_verify() { # $1=AppImage $2=manifest $3=work
  verify_final_package "$1" "$2" "$3" >"$TMP/last.out" 2>&1
}

# ---- 1) 绿：最终包与清单完全一致 ------------------------------------------
make_tree "$TMP/payload-ok" "same bytes" ok
make_appimage "$TMP/ok.AppImage" "$TMP/payload-ok"
if run_verify "$TMP/ok.AppImage" "$TMP/payload-ok/usr/share/licenses/nova/bundled-libraries.txt" "$TMP/work-ok"; then
  ok "最终包与清单一致时通过"
else
  fail "最终包与清单一致却失败：$(cat "$TMP/last.out")"
fi

# ---- 2) 红：最终包里的库字节被改写（模拟 appimagetool strip） -------------
make_tree "$TMP/payload-stripped" "same bytes" ok
printf 'stripped bytes\n' >"$TMP/payload-stripped/usr/lib/libfake.so.1"
make_appimage "$TMP/stripped.AppImage" "$TMP/payload-stripped"
if run_verify "$TMP/stripped.AppImage" \
    "$TMP/payload-ok/usr/share/licenses/nova/bundled-libraries.txt" "$TMP/work-stripped"; then
  fail "最终包的库字节被改写仍然通过（会把打包前 hash 冒充成随包字节）"
elif grep -q 'usr/lib/libfake.so.1 sha256 不一致' "$TMP/last.out"; then
  ok "最终包的库字节被改写时拒绝，并点名 usr/lib 文件"
else
  fail "库字节被改写后的报错不明显：$(cat "$TMP/last.out")"
fi

# ---- 3) 红：最终包里的第三方许可文本被改写 -------------------------------
make_tree "$TMP/payload-lic" "same bytes" ok
printf 'tampered\n' >"$TMP/payload-lic/usr/share/licenses/nova/third-party/common/GPL-3.txt"
make_appimage "$TMP/lic.AppImage" "$TMP/payload-lic"
if run_verify "$TMP/lic.AppImage" \
    "$TMP/payload-ok/usr/share/licenses/nova/bundled-libraries.txt" "$TMP/work-lic"; then
  fail "最终包的第三方许可文本被改写仍然通过"
elif grep -q 'third-party/common/GPL-3.txt sha256 不一致' "$TMP/last.out"; then
  ok "最终包的第三方许可文本被改写时拒绝"
else
  fail "许可文本被改写后的报错不明显：$(cat "$TMP/last.out")"
fi

# ---- 4) 红：最终包里的清单本身与打包前不同（两边都被改过也不行） --------
make_tree "$TMP/payload-manifest" "same bytes" ok
printf 'libfake.so.1\t%s\tfakepkg\t1.0-1\n' "$(printf '0%.0s' {1..64})" \
  >"$TMP/payload-manifest/usr/share/licenses/nova/bundled-libraries.txt"
make_appimage "$TMP/manifest.AppImage" "$TMP/payload-manifest"
if run_verify "$TMP/manifest.AppImage" \
    "$TMP/payload-ok/usr/share/licenses/nova/bundled-libraries.txt" "$TMP/work-manifest"; then
  fail "最终包里的清单与打包前不一致仍然通过"
else
  ok "最终包里的清单与打包前不一致时拒绝"
fi

# ---- 5) 红：最终包缺 usr/lib 文件 ----------------------------------------
make_tree "$TMP/payload-missing" "same bytes" ok
rm -f "$TMP/payload-missing/usr/lib/libfake.so.1"
make_appimage "$TMP/missing.AppImage" "$TMP/payload-missing"
if run_verify "$TMP/missing.AppImage" \
    "$TMP/payload-ok/usr/share/licenses/nova/bundled-libraries.txt" "$TMP/work-missing"; then
  fail "最终包缺 usr/lib 文件仍然通过"
elif grep -q '缺 usr/lib/libfake.so.1' "$TMP/last.out"; then
  ok "最终包缺库文件时拒绝"
else
  fail "缺库文件的报错不明显：$(cat "$TMP/last.out")"
fi

# ---- 6) 绿：索引里标 missing 的行不要求许可正文 --------------------------
make_tree "$TMP/payload-lax" "same bytes" missing
make_appimage "$TMP/lax.AppImage" "$TMP/payload-lax"
if run_verify "$TMP/lax.AppImage" \
    "$TMP/payload-lax/usr/share/licenses/nova/bundled-libraries.txt" "$TMP/work-lax"; then
  ok "索引标 missing 的行不阻断最终包核对（发布模式的 fail closed 在 3c 已做）"
else
  fail "索引标 missing 的行让最终包核对失败：$(cat "$TMP/last.out")"
fi

if [[ $FAILURES -ne 0 ]]; then
  printf '%d 项失败\n' "$FAILURES" >&2
  exit 1
fi
printf '全部通过\n'
