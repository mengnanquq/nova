#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 从 noble 构建出的二进制反推 AppImage 的捆绑/宿主库清单（bundle 规则与
# packaging/appimage/build.sh 同口径：host-libs.txt 白名单 + 系统库目录）。
#
# 与 build.sh 的 bundled-libraries.txt 的差别：这里**不允许未知项**。查不到
# 发行版包、库在非系统路径、或版本查不到，都直接失败——发布归档不能带“未知”。
#
#   manifest-from-binary.sh --binary <nova-desktop> --host-libs <host-libs.txt> \
#                           --manifest <输出清单> [--runtime <输出 runtime.tsv>]

set -euo pipefail

BIN=""
HOST_LIBS=""
MANIFEST=""
RUNTIME=""
REQUIRE_INSTALLED=1

die() { printf 'xx manifest：%s\n' "$*" >&2; exit 1; }

while [[ $# -gt 0 ]]; do
  case "$1" in
    --binary) BIN="$2"; shift 2 ;;
    --host-libs) HOST_LIBS="$2"; shift 2 ;;
    --manifest) MANIFEST="$2"; shift 2 ;;
    --runtime) RUNTIME="$2"; shift 2 ;;
    --allow-uninstalled) REQUIRE_INSTALLED=0; shift ;;
    -h|--help) sed -n '2,18p' "$0"; exit 0 ;;
    *) die "未知参数 $1" ;;
  esac
done

[[ -f "$BIN" && -f "$HOST_LIBS" && -n "$MANIFEST" ]] ||
  die "需要 --binary/--host-libs/--manifest"
command -v dpkg >/dev/null 2>&1 || die "需要 dpkg（在 noble 容器里运行）"
mapfile -t patterns < <(grep -vE '^\s*(#|$)' "$HOST_LIBS")
[[ ${#patterns[@]} -gt 0 ]] || die "host-libs 白名单为空"

manifest_tmp="$MANIFEST.tmp.$$"
runtime_tmp="$MANIFEST.runtime.tmp.$$"
{
  printf '# 由 manifest-from-binary.sh 生成（严格模式：不允许未知项）\n'
  printf '# <文件名>\t<sha256>\t<发行版包>\t<版本>\n'
} >"$manifest_tmp"

declare -A seen=()
bundled=0
runtime=0

while IFS= read -r line; do
  path=""
  if [[ "$line" =~ [[:space:]]([^[:space:]]+)[[:space:]]+\(0x ]]; then
    path="${BASH_REMATCH[1]}"
  elif [[ "$line" =~ ^[[:space:]]*(/[^[:space:]]+) ]]; then
    path="${BASH_REMATCH[1]}"
  fi
  [[ -n "$path" && -e "$path" ]] || continue
  base=$(basename -- "$path")
  [[ -n "${seen[$base]:-}" ]] && continue
  seen[$base]=1

  is_host=0
  for pat in "${patterns[@]}"; do
    if [[ "$base" =~ $pat ]]; then is_host=1; break; fi
  done

  real=$(readlink -f -- "$path")
  pkg=$(dpkg -S -- "$real" 2>/dev/null | head -n1 | cut -d: -f1) || pkg=""
  [[ -n "$pkg" ]] || die "${base}（${real}）查不到发行版包"
  ver=$(dpkg-query -W -f='${Version}' "$pkg" 2>/dev/null) || ver=""
  [[ -n "$ver" ]] || die "$pkg 查不到版本"
  if [[ "$REQUIRE_INSTALLED" == "1" ]]; then
    status=$(dpkg-query -W -f='${db:Status-Abbrev}' "$pkg" 2>/dev/null || true)
    [[ "$status" == "ii " || "$status" == "ii" ]] || die "$pkg 未安装（状态 ${status}）"
  fi
  sha=$(sha256sum -- "$real" | awk '{print $1}')

  if [[ "$is_host" == "1" ]]; then
    runtime=$((runtime + 1))
    if [[ -n "$RUNTIME" ]]; then
      printf '%s\t%s\t%s\t%s\n' "$base" "$pkg" "$ver" "$sha" >>"$runtime_tmp"
    fi
  else
    case "$real" in
      /usr/lib/*|/usr/lib64/*|/lib/*|/lib64/*) ;;
      *) die "$base 来自非系统路径 ${real}；build.sh 也不会捆它，清单无法严格归档" ;;
    esac
    bundled=$((bundled + 1))
    printf '%s\t%s\t%s\t%s\n' "$base" "$sha" "$pkg" "$ver" >>"$manifest_tmp"
  fi
done < <(ldd "$BIN" 2>/dev/null)

[[ "$bundled" -gt 0 ]] || die "没有解析出任何捆绑库"
mv "$manifest_tmp" "$MANIFEST"
if [[ -n "$RUNTIME" ]]; then
  {
    printf '# 宿主运行时库（白名单，不随 AppImage 分发）：文件名<TAB>包<TAB>版本<TAB>sha256\n'
    sort -u "$runtime_tmp" || true
  } >"$RUNTIME"
  rm -f "$runtime_tmp"
fi
printf '==> manifest：%s 个捆绑库，%s 个宿主库\n' "$bundled" "$runtime" >&2
