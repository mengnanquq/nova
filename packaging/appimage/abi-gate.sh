#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# AppImage 的 ABI 门禁：对**包内每一个 ELF** 逐文件解析“必需符号版本”与 NEEDED，
# 任何一项读不出来、或超过目标基线（默认 Ubuntu 24.04 noble / glibc 2.39）都失败。
#
# 用法：
#   packaging/appimage/abi-gate.sh --root squashfs-root
#   packaging/appimage/abi-gate.sh --root .dev/appimage/AppDir --report /tmp/abi.tsv
#   packaging/appimage/abi-gate.sh --root squashfs-root --check-runtime
#
# 参数：
#   --root DIR            要检查的根：AppDir（含 usr/bin、usr/lib）或解包后的
#                         squashfs-root。必填。
#   --manifest FILE       第三方库清单；默认 <root>/usr/share/licenses/nova/bundled-libraries.txt
#   --max-glibc VER       允许的最高 GLIBC_* 符号版本（默认 2.39）
#   --max-glibcxx VER     允许的最高 GLIBCXX_*（默认 3.4.33，noble 的 libstdc++）
#   --max-cxxabi VER      允许的最高 CXXABI_*（默认 1.3.15，noble 的 libstdc++）
#   --min-mpv VER         libmpv 发行版号下限（默认 0.37，与 docs/packaging-distro.md 一致）
#   --expect-soname NAME  包内 libmpv 的 SONAME（默认 libmpv.so.2）
#   --no-libmpv           跳过 libmpv 检查（只给回归测试用）
#   --check-runtime       额外用 ldd 在**当前环境**里逐个解析 NEEDED；干净容器里跑
#                         这一步才能证明宿主库齐全（构建机装了开发包，会假绿）。
#   --report FILE         写出每个 ELF 的读数（TSV，不包含任何密钥）
#   -h, --help
#
# 设计约束（为什么不用一行 objdump | sort | tail）：
#   - **逐 ELF**：单个文件读失败不能因为 `sort | tail` 只取最大值而被吞掉；
#   - 读不出来（readelf 非 0、输出没有可识别的版本段、没有 ELF、没有 GLIBC 读数）
#     一律失败，不把“没读到”当成“没有需求”；
#   - 上限按目标基线写死（2.39），而不是“构建机是多少就写多少”；
#   - libmpv 核对清单里的发行版版本（库内有 `mpv x.y.z` 串时一并交叉核对）与
#     SONAME，并确认二进制引用的每个 mpv_* 符号都在包内 libmpv 里有定义。
#
# 只读被检查目录，不编译、不联网、不涉及 TMDB key。

set -euo pipefail

# binutils 的提示会随 locale 变（实测中文环境 readelf 输出“本檔案中沒有區段資訊”），
# 下面的标记/错误检测必须固定 C locale，否则会漏判成“读数缺失”或漏掉 Error。
export LC_ALL=C

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
HOST_LIBS_FILE="$SCRIPT_DIR/host-libs.txt"

ROOT=""
MANIFEST=""
MAX_GLIBC="${NOVA_MAX_GLIBC:-2.39}"
MAX_GLIBCXX="${NOVA_MAX_GLIBCXX:-3.4.33}"
MAX_CXXABI="${NOVA_MAX_CXXABI:-1.3.15}"
MIN_MPV="${NOVA_MIN_MPV:-0.37}"
EXPECT_SONAME="${NOVA_EXPECT_MPV_SONAME:-libmpv.so.2}"
CHECK_RUNTIME=0
REQUIRE_LIBMPV=1
REPORT=""

FAILURES=0
fail() { printf 'FAIL: %s\n' "$*" >&2; FAILURES=$((FAILURES + 1)); }
info() { printf '==> %s\n' "$*" >&2; }
die() { printf 'xx  %s\n' "$*" >&2; exit 2; }

usage() {
  sed -n '2,30p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
  exit "${1:-0}"
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --root) ROOT="${2:-}"; shift 2 ;;
    --manifest) MANIFEST="${2:-}"; shift 2 ;;
    --max-glibc) MAX_GLIBC="${2:-}"; shift 2 ;;
    --max-glibcxx) MAX_GLIBCXX="${2:-}"; shift 2 ;;
    --max-cxxabi) MAX_CXXABI="${2:-}"; shift 2 ;;
    --min-mpv) MIN_MPV="${2:-}"; shift 2 ;;
    --expect-soname) EXPECT_SONAME="${2:-}"; shift 2 ;;
    --no-libmpv) REQUIRE_LIBMPV=0; shift ;;
    --check-runtime) CHECK_RUNTIME=1; shift ;;
    --report) REPORT="${2:-}"; shift 2 ;;
    -h|--help) usage 0 ;;
    *) die "未知参数：${1}（--help 看用法）" ;;
  esac
done

[[ -n "$ROOT" ]] || die "必须给 --root DIR（AppDir 或解包后的 squashfs-root）"
[[ -d "$ROOT" ]] || die "--root 不是目录：$ROOT"
[[ -r "$HOST_LIBS_FILE" ]] || die "缺 $HOST_LIBS_FILE"
command -v readelf >/dev/null 2>&1 || die "需要 readelf（binutils）：本门禁逐 ELF 解析符号版本"
command -v nm >/dev/null 2>&1 || die "需要 nm（binutils）：本门禁核对 libmpv 符号"

# 版本比较：version_ge A B ⇔ A >= B（sort -V，能正确处理 2.2.5 / 3.4.33 / 1:0.37.0-1）。
version_ge() {
  local a="$1" b="$2"
  [[ "$a" == "$b" ]] && return 0
  [[ "$(printf '%s\n%s\n' "$a" "$b" | LC_ALL=C sort -V | tail -n 1)" == "$a" ]]
}
version_gt() {
  local a="$1" b="$2"
  [[ "$a" == "$b" ]] && return 1
  version_ge "$a" "$b"
}

# 宿主白名单（与 build.sh 共用 host-libs.txt）。
HOST_PATS=()
while IFS= read -r pat; do
  pat="${pat%$'\r'}"
  [[ -z "$pat" || "$pat" == \#* ]] && continue
  HOST_PATS+=("$pat")
done <"$HOST_LIBS_FILE"
is_host_lib() {
  local base="$1" pat
  for pat in "${HOST_PATS[@]}"; do
    [[ "$base" =~ $pat ]] && return 0
  done
  return 1
}

# ---------------------------------------------------------------------------
# 1) 枚举包内 ELF（用魔数判断，不依赖 file；find 无结果不算“干净”）
# ---------------------------------------------------------------------------
ELFS=()
while IFS= read -r -d '' f; do
  if [[ "$(head -c 4 -- "$f" 2>/dev/null)" == $'\x7fELF' ]]; then
    ELFS+=("$f")
  fi
done < <(find "$ROOT" -type f -print0)

if [[ ${#ELFS[@]} -eq 0 ]]; then
  fail "$ROOT 下没有任何 ELF 文件（读数缺失，不能当成通过）"
fi

BIN="$ROOT/usr/bin/nova-desktop"
if [[ ! -f "$BIN" ]]; then
  fail "缺 usr/bin/nova-desktop（找不到被检查的主二进制）"
fi

# 包内提供的库（按 basename）。NEEDED 先查这里，再查宿主白名单。
declare -A PROVIDED=()
for f in "${ELFS[@]}"; do
  PROVIDED["$(basename "$f")"]=1
done

ERRFILE=$(mktemp)

REPORT_TMP=""
if [[ -n "$REPORT" ]]; then
  REPORT_TMP=$(mktemp)
fi
cleanup() {
  rm -f "$ERRFILE"
  if [[ -n "$REPORT_TMP" ]]; then rm -f "$REPORT_TMP"; fi
  return 0
}
trap cleanup EXIT

SCANNED=0
GLOBAL_GLIBC=""
GLOBAL_GLIBC_FILE=""
GLOBAL_GLIBCXX=""
GLOBAL_GLIBCXX_FILE=""
GLOBAL_CXXABI=""
GLOBAL_CXXABI_FILE=""
ANY_GLIBC=0

# NEEDED 解析：readelf -d 的输出里 `(NEEDED) ... [libfoo.so.1]`，每行一个。
parse_needed() {
  sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p' <<<"$1"
}

for f in "${ELFS[@]}"; do
  rel="${f#"$ROOT"/}"
  SCANNED=$((SCANNED + 1))

  # (a) 动态段：读不出来就失败（不做静态/动态猜测）。
  if ! dyn=$(readelf --dynamic --wide -- "$f" 2>"$ERRFILE"); then
    why=$(head -n 1 "$ERRFILE" 2>/dev/null || true)
    fail "$rel: readelf --dynamic 失败（读数缺失）${why:+：$why}"
    printf '%s\t\t\t\t读取失败\n' "$rel" >>"${REPORT_TMP:-/dev/null}"
    continue
  fi
  if grep -q 'Error:' <<<"$dyn"; then
    why=$(grep -m1 'Error:' <<<"$dyn" || true)
    fail "$rel: readelf --dynamic 报错（读数缺失）：$why"
    continue
  fi
  STATIC=0
  grep -q 'There is no dynamic section' <<<"$dyn" && STATIC=1

  # (b) 符号版本：必须能明确读出“有哪些 version needs”。
  if ! vout=$(readelf --version-info --wide -- "$f" 2>"$ERRFILE"); then
    why=$(head -n 1 "$ERRFILE" 2>/dev/null || true)
    fail "$rel: readelf --version-info 失败（读数缺失）${why:+：$why}"
    continue
  fi
  if grep -q 'Error:' <<<"$vout"; then
    why=$(grep -m1 'Error:' <<<"$vout" || true)
    fail "$rel: readelf --version-info 报错（读数缺失）：$why"
    continue
  fi

  # 版本段解析：只看 version needs 区，避免把库自己“定义”的符号版本算成需求。
  # 格式：`000000: Version: 1  File: libc.so.6  Cnt: 6` /
  #       `0x0010:   Name: GLIBC_2.3  Flags: none  Version: 7`
  vnames=$(awk '
    /Version needs section/ { needs = 1; next }
    /Version definition section/ { needs = 0; next }
    /No version information found/ { needs = 0; next }
    needs {
      for (i = 1; i <= NF; i++) {
        if ($i == "Name:" && i < NF) print $(i + 1)
      }
    }
  ' <<<"$vout")

  if [[ $STATIC -eq 1 ]]; then
    # 静态 ELF：没有动态依赖，合法地没有版本需求。
    :
  elif [[ -z "$vout" && -z "$vnames" ]]; then
    fail "$rel: readelf --version-info 没有输出，也没有“无动态段”标记（读数缺失）"
    continue
  elif ! grep -qE 'Version needs section|Version definition section|No version information found' <<<"$vout"; then
    fail "$rel: readelf 输出里找不到可识别的版本段（读数缺失）"
    continue
  fi

  file_glibc=""
  file_glibcxx=""
  file_cxxabi=""
  while IFS= read -r name; do
    [[ -n "$name" ]] || continue
    # GLIBC_ABI_DT_RELR / GLIBC_PRIVATE 这类不是版本号，跳过；只比 GLIBC_<数字>。
    [[ "$name" =~ ^(GLIBC|GLIBCXX|CXXABI)_[0-9] ]] || continue
    fam="${name%%_*}"
    ver="${name#*_}"
    case "$fam" in
      GLIBC)
        ANY_GLIBC=1
        if [[ -z "$file_glibc" ]] || version_gt "$ver" "$file_glibc"; then file_glibc="$ver"; fi
        if version_gt "$ver" "$MAX_GLIBC"; then
          fail "$rel: 必需符号 $name 超过 glibc 上限 $MAX_GLIBC"
        fi
        ;;
      GLIBCXX)
        if [[ -z "$file_glibcxx" ]] || version_gt "$ver" "$file_glibcxx"; then file_glibcxx="$ver"; fi
        if version_gt "$ver" "$MAX_GLIBCXX"; then
          fail "$rel: 必需符号 $name 超过 GLIBCXX 上限 $MAX_GLIBCXX"
        fi
        ;;
      CXXABI)
        if [[ -z "$file_cxxabi" ]] || version_gt "$ver" "$file_cxxabi"; then file_cxxabi="$ver"; fi
        if version_gt "$ver" "$MAX_CXXABI"; then
          fail "$rel: 必需符号 $name 超过 CXXABI 上限 $MAX_CXXABI"
        fi
        ;;
    esac
  done <<<"$vnames"

  if [[ -n "$file_glibc" ]] && { [[ -z "$GLOBAL_GLIBC" ]] || version_gt "$file_glibc" "$GLOBAL_GLIBC"; }; then
    GLOBAL_GLIBC="$file_glibc"
    GLOBAL_GLIBC_FILE="$rel"
  fi
  if [[ -n "$file_glibcxx" ]] && { [[ -z "$GLOBAL_GLIBCXX" ]] || version_gt "$file_glibcxx" "$GLOBAL_GLIBCXX"; }; then
    GLOBAL_GLIBCXX="$file_glibcxx"
    GLOBAL_GLIBCXX_FILE="$rel"
  fi
  if [[ -n "$file_cxxabi" ]] && { [[ -z "$GLOBAL_CXXABI" ]] || version_gt "$file_cxxabi" "$GLOBAL_CXXABI"; }; then
    GLOBAL_CXXABI="$file_cxxabi"
    GLOBAL_CXXABI_FILE="$rel"
  fi

  # (c) NEEDED：每个依赖要么在包里，要么命中宿主白名单；否则就是发出去起不来。
  while IFS= read -r need; do
    [[ -n "$need" ]] || continue
    # NEEDED 可能写成绝对路径（Arch 的 libmujs 就是 `/usr/lib/libmujs.so`），
    # 包内/白名单都按 basename 判断。
    need_base="${need##*/}"
    if [[ -n "${PROVIDED[$need_base]:-}" ]]; then
      continue
    fi
    if is_host_lib "$need_base"; then
      continue
    fi
    fail "$rel: NEEDED $need 既不在包内，也不在宿主白名单（host-libs.txt）"
  done < <(parse_needed "$dyn")

  # (d) 可选：在当前环境实际解析一遍（干净容器里跑才有意义）。
  if [[ $CHECK_RUNTIME -eq 1 ]]; then
    if ! lout=$(LD_LIBRARY_PATH="$ROOT/usr/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" \
      ldd -- "$f" 2>&1); then
      fail "$rel: ldd 解析失败：$(head -n 1 <<<"$lout")"
    else
      missing=$(grep 'not found' <<<"$lout" || true)
      if [[ -n "$missing" ]]; then
        fail "$rel: 当前环境缺库：$(tr '\n' ';' <<<"$missing")"
      fi
    fi
  fi

  if [[ -n "$REPORT_TMP" ]]; then
    note=""
    [[ $STATIC -eq 1 ]] && note="static"
    printf '%s\t%s\t%s\t%s\t%s\n' "$rel" "${file_glibc:-}" "${file_glibcxx:-}" \
      "${file_cxxabi:-}" "$note" >>"$REPORT_TMP"
  fi
done

if [[ $ANY_GLIBC -eq 0 ]]; then
  fail "所有 ELF 都没有读到任何 GLIBC_* 需求（读数缺失，不能当成“没有 glibc 依赖”）"
fi

# ---------------------------------------------------------------------------
# 2) libmpv：来源版本、SONAME、二进制引用的符号必须都能在包内库解析
# ---------------------------------------------------------------------------
if [[ $REQUIRE_LIBMPV -eq 1 ]]; then
  shopt -s nullglob
  MPV_LIBS=("$ROOT"/usr/lib/libmpv.so*)
  shopt -u nullglob
  if [[ ${#MPV_LIBS[@]} -eq 0 ]]; then
    fail "包里没有 libmpv.so*（usr/lib 下找不到），无法确认播放 ABI"
  fi

  if [[ -z "$MANIFEST" ]]; then
    MANIFEST="$ROOT/usr/share/licenses/nova/bundled-libraries.txt"
  fi
  if [[ ${#MPV_LIBS[@]} -gt 0 ]]; then
    [[ -r "$MANIFEST" ]] || fail "缺第三方库清单 ${MANIFEST}（无法确认 libmpv 来源版本）"
  fi

  BIN_UNDEF=""
  if [[ -f "$BIN" ]]; then
    if ! undef_out=$(nm -D --undefined-only --format=posix -- "$BIN" 2>"$ERRFILE"); then
      fail "nova-desktop: nm 读不出未定义符号（读数缺失）"
    else
      BIN_UNDEF=$(awk '{print $1}' <<<"$undef_out" | sed 's/@.*//' | LC_ALL=C sort -u || true)
    fi
  fi

  for lib in "${MPV_LIBS[@]}"; do
    librel="${lib#"$ROOT"/}"
    if ! ldyn=$(readelf --dynamic --wide -- "$lib" 2>"$ERRFILE"); then
      fail "$librel: readelf --dynamic 失败（读数缺失）"
      continue
    fi
    soname=$(sed -n 's/.*(SONAME).*\[\(.*\)\]/\1/p' <<<"$ldyn" | head -n 1)
    if [[ "$soname" != "$EXPECT_SONAME" ]]; then
      fail "$librel: SONAME 是 '${soname:-<无>}'，要求 ${EXPECT_SONAME}（mpv >= 0.37 的 ABI）"
    fi

    # 库内嵌的版本串（Ubuntu noble 的 libmpv.so.2 里是 "mpv 0.37.0"）。
    embed=$(grep -a -m1 -oE 'mpv [0-9]+\.[0-9]+([.][0-9]+)?' -- "$lib" 2>/dev/null || true)
    embed="${embed#mpv }"
    if [[ -z "$embed" ]]; then
      # 不是所有发行版的 libmpv 都带版本串（Arch 0.42.0 实测没有）；
      # 来源版本以下面的清单为准，读不到只提示，不把“以清单为准”判成缺失。
      info "$librel: 库里没有内嵌的 'mpv x.y.z'，版本以清单为准"
    elif ! version_ge "$embed" "$MIN_MPV"; then
      fail "$librel: 内嵌 mpv 版本 $embed 低于下限 $MIN_MPV"
    fi

    # 清单里的发行版版本（dpkg 版本可能带 epoch / 修订号，剥掉再比）。
    if [[ -r "$MANIFEST" ]]; then
      row=$(awk -F '\t' -v want="$(basename "$lib")" '!/^#/ && $1 == want {print; exit}' "$MANIFEST")
      if [[ -z "$row" ]]; then
        fail "$MANIFEST 里没有 $(basename "$lib") 的条目（无法确认来源版本）"
      else
        IFS=$'\t' read -r mfile msha mpkg mver <<<"$row"
        if [[ -z "$msha" || -z "$mver" || "$mver" == "未知" ]]; then
          fail "$librel: 清单条目缺 sha256 或版本（$mpkg/${mver:-<空>}）"
        else
          actual=$(sha256sum -- "$lib" | awk '{print $1}')
          [[ "$actual" == "$msha" ]] || fail "$librel: 清单 sha256 与包内文件不一致"
          upstream="${mver#*:}"
          upstream="${upstream%%-*}"
          if ! version_ge "$upstream" "$MIN_MPV"; then
            fail "$librel: 清单里的 mpv 版本 '$mver' 低于下限 $MIN_MPV"
          fi
          if [[ -n "$embed" ]]; then
            # 只要求主版本号一致；发行版修订号可能带 +git / 补丁后缀。
            [[ "${embed%%.*}" == "${upstream%%.*}" ]] ||
              info "$librel: 内嵌版本 $embed 与清单版本 $mver 主版本不同（仅提示，以两者各自的下限检查为准）"
          fi
        fi
      fi
    fi

    # 二进制引用的每个 mpv_* 符号都必须在包内这个 libmpv 里有定义。
    if [[ -n "$BIN_UNDEF" ]]; then
      if ! def_out=$(nm -D --defined-only --format=posix -- "$lib" 2>"$ERRFILE"); then
        fail "$librel: nm 读不出已定义符号（读数缺失）"
      else
        DEFS=$(awk '{print $1}' <<<"$def_out" | sed 's/@.*//' | LC_ALL=C sort -u)
        missing_mpv=$(comm -23 <(awk '/^mpv_/' <<<"$BIN_UNDEF") <(printf '%s\n' "$DEFS") || true)
        if [[ -n "$missing_mpv" ]]; then
          fail "$librel: nova-desktop 引用但包内 libmpv 未定义的符号：$(tr '\n' ' ' <<<"$missing_mpv")"
        fi
      fi
    fi
  done

  if [[ -f "$BIN" ]]; then
    bdyn=$(readelf --dynamic --wide -- "$BIN" 2>/dev/null || true)
    if ! grep -q "\[$EXPECT_SONAME\]" <<<"$bdyn"; then
      fail "nova-desktop 的 NEEDED 里没有 ${EXPECT_SONAME}（没有链到预期 ABI 的 libmpv）"
    fi
  fi
fi

# ---------------------------------------------------------------------------
# 3) 汇总 / 报告
# ---------------------------------------------------------------------------
info "扫描 ELF：$SCANNED 个；上限 GLIBC<=$MAX_GLIBC GLIBCXX<=$MAX_GLIBCXX CXXABI<=$MAX_CXXABI"
if [[ -n "$GLOBAL_GLIBC" ]]; then
  info "包内最高 GLIBC 需求：${GLOBAL_GLIBC}（${GLOBAL_GLIBC_FILE}）"
else
  info "包内最高 GLIBC 需求：<未读到>"
fi
[[ -n "$GLOBAL_GLIBCXX" ]] && info "包内最高 GLIBCXX 需求：${GLOBAL_GLIBCXX}（${GLOBAL_GLIBCXX_FILE}）"
[[ -n "$GLOBAL_CXXABI" ]] && info "包内最高 CXXABI 需求：${GLOBAL_CXXABI}（${GLOBAL_CXXABI_FILE}）"

if [[ -n "$REPORT_TMP" ]]; then
  {
    printf '# Nova AppImage ABI 门禁报告（%s）\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    printf '# 上限：GLIBC<=%s GLIBCXX<=%s CXXABI<=%s；libmpv>=%s（SONAME %s）\n' \
      "$MAX_GLIBC" "$MAX_GLIBCXX" "$MAX_CXXABI" "$MIN_MPV" "$EXPECT_SONAME"
    printf '# <ELF>\t<最高GLIBC>\t<最高GLIBCXX>\t<最高CXXABI>\t<备注>\n'
    cat "$REPORT_TMP"
  } >"$REPORT"
  info "报告：$REPORT"
fi

if [[ $FAILURES -ne 0 ]]; then
  printf '%d 项失败\n' "$FAILURES" >&2
  exit 1
fi
info "ABI 门禁通过"
