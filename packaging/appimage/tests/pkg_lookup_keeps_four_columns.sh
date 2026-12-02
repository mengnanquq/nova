#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 回归测试：`pkg_ver_of`（build.sh 里生成 bundled-libraries.txt 的查包函数）必须——
#
# 1. **恒输出两列** `包<TAB>版本`：查不到时也要写 `未知<TAB>未知`。曾经只输出一列，
#    `${ver:-未知}` 变成 3 列（文件名/sha256/未知），后续列整体错位，release.yml 的
#    列校验当时又只查“列含空格”，抓不到 NF != 4；
# 2. **兼容 merged-usr**（`/lib -> /usr/lib`）：传 `/lib/...` 与 `/usr/lib/...` 必须
#    得到同一个包版本。dpkg 数据库记的是 `/usr/lib/...`，直接查 `/lib/...` 会
#    `no path found matching pattern`（debian:13 实测），所以函数内先 `readlink -f`；
# 3. 有包管理器时查得到的路径必须给出非空两列（不是 未知/未知）。
#
# 修复前：本测试第 1、2 项失败（未知只写一列；/lib 路径查成 未知）。
#
# 只读函数，不跑打包、不碰 target/ 与 dist/、不涉及任何 key。
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd -- "$SCRIPT_DIR/../../.." && pwd)
BUILD_SH="$ROOT/packaging/appimage/build.sh"

FAILURES=0
fail() { printf 'FAIL: %s\n' "$*" >&2; FAILURES=$((FAILURES + 1)); }
ok() { printf 'ok   %s\n' "$*"; }

if [[ ! -x "$BUILD_SH" ]]; then
  printf 'FAIL: %s 不存在或不可执行\n' "$BUILD_SH" >&2
  exit 1
fi

# 把定义抽出来（PKG_UNKNOWN 常量 + 函数体，到第一个顶格的 `}` 为止）。
FUNC_DEF=$(sed -n '/^PKG_UNKNOWN=/,/^}/p' "$BUILD_SH")
if [[ -z "$FUNC_DEF" ]]; then
  printf 'FAIL: 从 build.sh 里抽不出 pkg_ver_of（找 /^PKG_UNKNOWN=/ 到 /^}/）\n' >&2
  exit 1
fi
eval "$FUNC_DEF"
if ! declare -F pkg_ver_of >/dev/null; then
  printf 'FAIL: 抽出来的定义里没有 pkg_ver_of 函数\n' >&2
  exit 1
fi

# 断言：输出正好两列（一个 TAB），两列都非空。
assert_two_cols() {
  local label="$1" out="$2"
  local n
  n=$(printf '%s' "$out" | awk -F '\t' '{print NF}')
  if [[ "$n" != 2 ]]; then
    fail "${label}：应当是 2 列，实际 $n 列（$(printf '%q' "$out")）"
    return 1
  fi
  if [[ -z "${out%%$'\t'*}" || -z "${out#*$'\t'}" ]]; then
    fail "${label}：两列里有空列（$(printf '%q' "$out")）"
    return 1
  fi
  return 0
}

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

# --- 1) 查不到的路径：必须是 `未知\t未知` 两列 --------------------------------
unknown_path="$TMP/not-owned-by-any-package.so"
: >"$unknown_path"
out=$(pkg_ver_of "$unknown_path")
if assert_two_cols "查不到的路径" "$out"; then
  if [[ "$out" == $'未知\t未知' ]]; then
    ok "查不到时输出 未知<TAB>未知（两列）"
  else
    fail "查不到时应当输出 未知/未知，实际 $(printf '%q' "$out")"
  fi
fi

# --- 2) 真实存在的系统库：两列且查得到 ----------------------------------------
lib=$(ldconfig -p 2>/dev/null | awk '/libc\.so\.6/ {print $NF; exit}' || true)
if [[ -z "$lib" || ! -e "$lib" ]]; then
  lib=$(ldd /bin/true 2>/dev/null | awk '/libc\.so\.6/ {print $3; exit}' || true)
fi
if [[ -n "$lib" && -e "$lib" ]]; then
  if command -v pacman >/dev/null 2>&1 || command -v dpkg >/dev/null 2>&1; then
    out=$(pkg_ver_of "$lib")
    if assert_two_cols "系统库 $lib" "$out"; then
      if [[ "$out" == $'未知\t未知' ]]; then
        fail "系统库 $lib 没查到所属包（应当查得到）"
      else
        ok "系统库查到 包+版本：$out"
      fi
    fi
    # --- 3) merged-usr：/lib/... 与 /usr/lib/... 必须同结果 -------------------
    if [[ -L /lib ]]; then
      case "$lib" in
        /usr/lib/*) alt="/lib/${lib#/usr/lib/}" ;;
        /lib/*) alt="/usr/lib/${lib#/lib/}" ;;
        *) alt="" ;;
      esac
      if [[ -n "$alt" && -e "$lib" && -e "$alt" ]]; then
        if [[ "$(pkg_ver_of "$alt")" == "$out" ]]; then
          ok "merged-usr：$alt 与 $lib 查到同一个包版本"
        else
          fail "merged-usr：$(printf '%q' "$alt") 查到 $(printf '%q' "$(pkg_ver_of "$alt")")，与 $out 不一致"
        fi
      else
        printf 'skip merged-usr 对照（/lib 不是符号链接，或对照路径 $alt 不存在）\n'
      fi
    else
      printf 'skip merged-usr 对照（/lib 不是符号链接）\n'
    fi
  else
    printf 'skip 包查询（本机既没有 pacman 也没有 dpkg）\n'
  fi
else
  printf 'skip 系统库用例（找不到 libc 路径）\n'
fi

if [[ $FAILURES -ne 0 ]]; then
  printf '%d 项失败\n' "$FAILURES" >&2
  exit 1
fi
printf '全部通过\n'
