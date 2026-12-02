#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 回归测试：packaging/appimage/abi-gate.sh 的「红/绿」对照。
#
# 绿：
#   1. 普通动态 ELF（/bin/true）+ 宿主白名单依赖 → 通过；
#   2. 真链 libmpv 的假二进制 + 真实 libmpv.so.2 + 正确清单 → 通过。
# 红（必须非 0，且报出根因）：
#   3. 上限调低（2.0）→ 报“超过 glibc 上限”；
#   4. 截断的 ELF（只有魔数）→ 报“读数缺失”（不能当成没有需求）；
#   5. 包里一个 ELF 都没有 → 失败（不能当成通过）；
#   6. 包内没有 libmpv → 失败；
#   7. 清单里的 mpv 版本 0.32.0 → 报“低于下限”（libmpv >= 0.37）；
#   8. 同名的 libmpv.so.2 实际是别的库（SONAME 不符）→ 报 SONAME。
#      冒充用的 libc.so.6 按 ldconfig 找，再退回常见多架构路径（Arch /usr/lib，
#      Ubuntu noble /lib/x86_64-linux-gnu）；夹具造不出来直接 FAIL，不算跳过。
#
# 修复前（门禁还不存在 / 还是一行 objdump | sort | tail）：
#   - 截断 ELF 的读失败会被 sort | tail 吞掉，仍报一个“最高版本”并通过；
#   - 上限只在文档里写，构建机是多少就报多少，没有失败路径；
#   - 没有 libmpv 版本/SONAME/符号核对。
#
# 只读临时目录，不编译 Nova、不联网、不碰 target/ 与 dist/、不涉及 TMDB key。
# 需要 readelf/nm（binutils）；libmpv 用例需要 cc + libmpv-dev，缺了跳过。
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd -- "$SCRIPT_DIR/../../.." && pwd)
GATE="$ROOT/packaging/appimage/abi-gate.sh"

FAILURES=0
fail() { printf 'FAIL: %s\n' "$*" >&2; FAILURES=$((FAILURES + 1)); }
ok() { printf 'ok   %s\n' "$*"; }
skip() { printf 'skip %s\n' "$*"; }
# 夹具造不出来不是“用例通过”：直接失败退出，别让 set -e 把 cp 的错误吞成无提示退出。
fixture_fail() { printf 'FAIL: 夹具：%s\n' "$*" >&2; exit 1; }

if [[ ! -x "$GATE" ]]; then
  printf 'FAIL: %s 不存在或不可执行\n' "$GATE" >&2
  exit 1
fi
for tool in readelf nm sha256sum; do
  command -v "$tool" >/dev/null 2>&1 || {
    printf 'FAIL: 缺 %s（binutils/coreutils），无法测门禁\n' "$tool" >&2
    exit 1
  }
done

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

# run_gate <case-dir> [额外参数…]；把 stdout/stderr 放进 $OUT，退出码放进 $STATUS。
run_gate() {
  local root="$1"
  shift
  STATUS=0
  OUT=$("$GATE" --root "$root" "$@" 2>&1) || STATUS=$?
}

expect_ok() {
  local label="$1"
  if [[ $STATUS -eq 0 ]]; then
    ok "${label}：通过"
  else
    fail "${label}：应当通过，实际 rc=${STATUS}：$OUT"
  fi
}

expect_fail() {
  local label="$1" needle="$2"
  if [[ $STATUS -eq 0 ]]; then
    fail "${label}：应当失败，实际通过"
    return
  fi
  if [[ "$OUT" == *"$needle"* ]]; then
    ok "${label}：失败并报出「${needle}」"
  else
    fail "${label}：失败了但提示里没有「${needle}」：$OUT"
  fi
}

# 基础根：普通动态 ELF，依赖全在宿主白名单（libc / ld-linux）。
BASE="$TMP/base"
mkdir -p "$BASE/usr/bin" "$BASE/usr/lib"
if [[ ! -x /bin/true ]]; then
  printf 'FAIL: 没有 /bin/true 可当动态 ELF 夹具\n' >&2
  exit 1
fi
cp /bin/true "$BASE/usr/bin/nova-desktop"

# 夹具 ELF 由宿主编译，符号版本随宿主编译器/glibc 变（Arch 2.34、未来 CI 上可能更高），
# 这里只验证“能逐 ELF 读到版本并全部通过”，上限放到 99；默认 2.39 的失败路径由下一条覆盖。
run_gate "$BASE" --no-libmpv --max-glibc 99 --max-glibcxx 99 --max-cxxabi 99
expect_ok "普通动态 ELF（逐 ELF 读数可解析）"

run_gate "$BASE" --no-libmpv --max-glibc 2.0
expect_fail "glibc 上限 2.0" "超过 glibc 上限"

# --- 读数缺失：只有 4 字节魔数的假 ELF --------------------------------------
BROKEN="$TMP/broken"
mkdir -p "$BROKEN/usr/bin" "$BROKEN/usr/lib"
printf '\177ELF\002\001\001' >"$BROKEN/usr/bin/nova-desktop"
run_gate "$BROKEN" --no-libmpv
expect_fail "截断 ELF" "读数缺失"

# --- 一个 ELF 都没有 ------------------------------------------------------
EMPTY="$TMP/empty"
mkdir -p "$EMPTY/usr/bin" "$EMPTY/usr/lib"
run_gate "$EMPTY" --no-libmpv
expect_fail "没有任何 ELF" "没有任何 ELF"

# --- libmpv 用例（需要真 libmpv）-----------------------------------------
LIBMPV_SRC=$(ldconfig -p 2>/dev/null | awk '/libmpv\.so\.2 /{print $NF; exit}' || true)
if [[ -z "$LIBMPV_SRC" || ! -f "$LIBMPV_SRC" ]]; then
  LIBMPV_SRC=$(find /usr/lib /lib -maxdepth 3 -name 'libmpv.so.2' 2>/dev/null | head -n 1 || true)
fi
if [[ -z "$LIBMPV_SRC" || ! -f "$LIBMPV_SRC" ]]; then
  skip "libmpv 用例：本机没有 libmpv.so.2"
  LIBMPV_SRC=""
fi

# SONAME 负例的夹具：拿真的 libc.so.6 冒充 libmpv.so.2。路径随发行版/架构变
# （Arch 是 /usr/lib/libc.so.6，Ubuntu noble 是 /lib/x86_64-linux-gnu/libc.so.6），
# 写死会在 Ubuntu 的多架构目录布局上 cp 失败。按 ldconfig 查，再退回常见路径。
LIBC_SRC=$(ldconfig -p 2>/dev/null | awk '/libc\.so\.6 /{print $NF; exit}' || true)
if [[ -z "$LIBC_SRC" || ! -f "$LIBC_SRC" ]]; then
  for cand in /lib/x86_64-linux-gnu/libc.so.6 /usr/lib/x86_64-linux-gnu/libc.so.6 \
    /usr/lib/libc.so.6 /lib64/libc.so.6 /usr/lib64/libc.so.6; do
    [[ -f "$cand" ]] && { LIBC_SRC="$cand"; break; }
  done
fi
[[ -n "$LIBC_SRC" && -f "$LIBC_SRC" ]] || fixture_fail "找不到 libc.so.6，无法造 SONAME 负例"

if [[ -n "$LIBMPV_SRC" ]]; then
  NOMPV="$TMP/nompv"
  mkdir -p "$NOMPV/usr/bin" "$NOMPV/usr/lib"
  cp /bin/true "$NOMPV/usr/bin/nova-desktop"
  run_gate "$NOMPV"
  expect_fail "包里没有 libmpv" "没有 libmpv"

  # 宿主白名单（与 build.sh / abi-gate.sh 同一份）。
  HOST_PATS=()
  while IFS= read -r pat; do
    pat="${pat%$'\r'}"
    [[ -z "$pat" || "$pat" == \#* ]] && continue
    HOST_PATS+=("$pat")
  done <"$ROOT/packaging/appimage/host-libs.txt"
  is_host_lib() {
    local base="$1" pat
    for pat in "${HOST_PATS[@]}"; do
      [[ "$base" =~ $pat ]] && return 0
    done
    return 1
  }

  # 造根：真 libmpv + 它不在白名单里的整条 ldd 闭包（与 build.sh 的捆绑口径一致）。
  mvroot() {
    local root="$1" ver="$2" libsrc="$3"
    mkdir -p "$root/usr/bin" "$root/usr/lib" "$root/usr/share/licenses/nova"
    cp -L "$libsrc" "$root/usr/lib/libmpv.so.2" || fixture_fail "拷不出 $libsrc"
    local line path base
    while IFS= read -r line; do
      line="${line#"${line%%[![:space:]]*}"}"
      case "$line" in
        *"=>"*"/"*) path="${line#*=> }"; path="${path%% (*}" ;;
        /*) path="${line%% (*}" ;;
        *) continue ;;
      esac
      [[ -f "$path" ]] || continue
      # 与 build.sh 同口径：只认系统库目录（/opt 里的 Intel oneAPI 私有运行时
      # 不打包；测试根里也不放，否则会多出 build.sh 永远不会捆的 ELF）。
      case "$path" in
        /usr/lib/*|/usr/lib64/*|/lib/*|/lib64/*) ;;
        *) continue ;;
      esac
      base=$(basename "$path")
      is_host_lib "$base" && continue
      [[ "$base" == libmpv.so.2 ]] && continue
      cp -L "$path" "$root/usr/lib/$base"
    done < <(ldd "$libsrc" 2>/dev/null || true)
    local sha
    sha=$(sha256sum "$root/usr/lib/libmpv.so.2" | awk '{print $1}')
    {
      printf '# 测试用清单\n'
      printf 'libmpv.so.2\t%s\tmpv\t%s\n' "$sha" "$ver"
    } >"$root/usr/share/licenses/nova/bundled-libraries.txt"
  }

  EMBED=$(grep -a -m1 -oE 'mpv [0-9]+\.[0-9]+([.][0-9]+)?' "$LIBMPV_SRC" 2>/dev/null | sed 's/^mpv //' || true)
  [[ -n "$EMBED" ]] || EMBED=0.42.0

  # 能编出「链 libmpv 且引用 mpv_* 符号」的假二进制才做符号/绿用例。
  CAN_LINK=0
  if command -v cc >/dev/null 2>&1 && pkg-config --exists mpv 2>/dev/null; then
    cat >"$TMP/fake.c" <<'CEOF'
void *mpv_create(void);
int main(void) { return mpv_create() != (void *)0; }
CEOF
    if cc -O0 -o "$TMP/fake-bin" "$TMP/fake.c" -lmpv >/dev/null 2>&1; then
      CAN_LINK=1
    fi
  fi

  if [[ $CAN_LINK -eq 1 ]]; then
    GOOD="$TMP/good"
    mvroot "$GOOD" "$EMBED" "$LIBMPV_SRC"
    cp "$TMP/fake-bin" "$GOOD/usr/bin/nova-desktop"
    # 夹具按宿主编译，符号版本可能高于 2.39；这个用例只测 libmpv 逻辑，上限放开。
    run_gate "$GOOD" --max-glibc 99 --max-glibcxx 99 --max-cxxabi 99
    expect_ok "libmpv 版本/SONAME/符号一致"

    LOW="$TMP/low"
    mvroot "$LOW" "0.32.0" "$LIBMPV_SRC"
    cp "$TMP/fake-bin" "$LOW/usr/bin/nova-desktop"
    run_gate "$LOW" --max-glibc 99 --max-glibcxx 99 --max-cxxabi 99
    expect_fail "清单 mpv 0.32.0" "低于下限"
  else
    skip "libmpv 符号/版本用例：缺 cc 或 libmpv-dev"
    # 没有可链接的二进制时，用 /bin/true 测 SONAME（它不引用 mpv_*）。
    SONOMA="$TMP/sonoma"
    mvroot "$SONOMA" "0.37.0" "$LIBC_SRC"
    cp /bin/true "$SONOMA/usr/bin/nova-desktop"
    run_gate "$SONOMA" --max-glibc 99 --max-glibcxx 99 --max-cxxabi 99
    expect_fail "libmpv.so.2 实为 libc" "SONAME"
  fi

  # 无论能否编译，都覆盖一次 SONAME 红：用 libc 冒充 libmpv.so.2。
  SONOMA2="$TMP/sonoma2"
  mvroot "$SONOMA2" "0.37.0" "$LIBC_SRC"
  cp /bin/true "$SONOMA2/usr/bin/nova-desktop"
  run_gate "$SONOMA2" --max-glibc 99 --max-glibcxx 99 --max-cxxabi 99
  expect_fail "冒充的 libmpv（SONAME）" "SONAME"
fi

if [[ $FAILURES -ne 0 ]]; then
  printf '%d 项失败\n' "$FAILURES" >&2
  exit 1
fi
printf '全部通过\n'
