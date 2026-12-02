#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 回归测试：AppImage 的 AppDir 必须带上与原生包一致的许可文件——
#
#   usr/share/licenses/nova/LICENSE              （GPL-3.0-or-later 正文）
#   usr/share/licenses/nova/tmdb-logo.NOTICE     （TMDB logo 不在 GPL 授权范围内）
#   usr/share/licenses/nova/tmdb-logo.svg        （原样 logo，随 NOTICE 一起）
#   usr/share/licenses/nova/bundled-libraries.txt（本次打包捆绑的第三方库清单）
#
# 背景：deb/rpm/arch 的 build.sh 都装了 LICENSE 与 tmdb-logo.*，AppImage 之前没有
# 装——AppImage 是"一个文件发出去"的形态，缺了 LICENSE 等于发出去的副本没有许可证
# 正文（GPL 第 4 节要求随副本一起给），TMDB 的归属条款原文也只在应用界面里可见。
#
# 修复前：AppDir 里只有 nova.desktop / 图标 / 二进制，上面四个文件一个都不存在，
# 本测试因此失败。
#
# 走法：`NOVA_SKIP_BUILD=1` 复用一个**含假 key 的假二进制**，`NOVA_APPDIR_ONLY=1`
# 让 build.sh 组装完 AppDir 就退出（不跑 appimagetool、不下载、不碰 dist/、
# 不碰 target/、不需要 cargo）。假二进制是拷贝的系统 /bin/true 再追加假 key：
# 它是真正的 ELF，`ldd` 能解出依赖，打包的收集/白名单路径可以正常走完。
# 全程只用假 key，不读、不生成任何真实 key。
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd -- "$SCRIPT_DIR/../../.." && pwd)
BUILD_SH="$ROOT/packaging/appimage/build.sh"
APPDIR="$ROOT/.dev/appimage/AppDir"
LIC_DIR="$APPDIR/usr/share/licenses/nova"

FAKE_KEY=0123456789abcdef0123456789abcdef

FAILURES=0
fail() { printf 'FAIL: %s\n' "$*" >&2; FAILURES=$((FAILURES + 1)); }
ok() { printf 'ok   %s\n' "$*"; }

# 文件必须与仓库里的原件逐字节一致（避免"装了个空壳/旧副本"）。
same_file() {
  local label="$1" produced="$2" source="$3"
  if [[ ! -f "$produced" ]]; then
    fail "${label}：AppDir 里没有 $produced"
    return
  fi
  if ! cmp -s "$produced" "$source"; then
    fail "${label}：$produced 与仓库里的 $source 内容不一致"
    return
  fi
  ok "$label"
}

if [[ ! -x "$BUILD_SH" ]]; then
  printf 'FAIL: %s 不存在或不可执行\n' "$BUILD_SH" >&2
  exit 1
fi
for src in LICENSE crates/nova-ui/ui/assets/tmdb-logo.NOTICE crates/nova-ui/ui/assets/tmdb-logo.svg; do
  if [[ ! -f "$ROOT/$src" ]]; then
    printf 'FAIL: 仓库里没有 %s\n' "$ROOT/$src" >&2
    exit 1
  fi
done

TMP=$(mktemp -d)
# 退出时把自己造的 AppDir 一并清掉：另一个回归测试（skip_build_rejects…）
# 断言 `.dev/appimage/AppDir` 不存在，测试之间不能互相留垃圾。
# （AppDir 本来每次跑 build.sh 都会被 rm -rf 重建，这里只是不替下一次留状态。）
cleanup() {
  rm -rf "$TMP" "$ROOT/.dev/appimage"
}
trap cleanup EXIT

# 假二进制，优先做成**真的 ELF 且链上 libmpv**：这样至少有一个库会被捆绑，
# bundled-libraries.txt 才有真实数据行（查包/解析的回归就靠它）；
# 链不上（没 cc / 没装 libmpv-dev）就退回“/bin/true + 追加假 key”，
# 那种情况下清单只有表头，行格式断言跳过。
BIN="$TMP/nova-desktop"
ROWS_EXPECTED=0
if command -v cc >/dev/null 2>&1 && pkg-config --exists mpv 2>/dev/null; then
  cat >"$TMP/fake.c" <<CEOF
/* 假 key 只在本测试里用，不碰任何真实 key */
const char fake_key[] = "$FAKE_KEY";
void *mpv_create(void);
int main(void) { return fake_key[0] == 0 && mpv_create() != 0; }
CEOF
  if cc -O0 -o "$BIN" "$TMP/fake.c" -lmpv >/dev/null 2>&1 && ldd "$BIN" >/dev/null 2>&1; then
    ROWS_EXPECTED=1
  fi
fi
if [[ $ROWS_EXPECTED -eq 0 ]]; then
  if [[ ! -x /bin/true ]]; then
    printf 'FAIL: 既编不出链 mpv 的假二进制，本机也没有可执行的 /bin/true\n' >&2
    exit 1
  fi
  cp /bin/true "$BIN"
  printf '%s' "$FAKE_KEY" >>"$BIN"
fi
if ! ldd "$BIN" >/dev/null 2>&1; then
  printf 'FAIL: 假二进制 ldd 解不出依赖，测试无法走完收集路径\n' >&2
  exit 1
fi

# 从零开始：不给上一次的 AppDir 冒充"装好了"。
rm -rf "$APPDIR"

status=0
out=$(cd "$ROOT" && NOVA_SKIP_BUILD=1 NOVA_BIN="$BIN" NOVA_APPDIR_ONLY=1 \
  NOVA_TMDB_KEY="$FAKE_KEY" "$BUILD_SH" 2>&1) || status=$?
if [[ $status -ne 0 ]]; then
  fail "build.sh 应当以 0 退出（实际 ${status}）：$out"
else
  ok "build.sh 走完 AppDir 组装后退出"
fi

# key 不回显（沿用既有约定：输出里不出现 key 本身）。
if [[ "$out" == *"$FAKE_KEY"* ]]; then
  fail "输出里回显了 key"
else
  ok "输出没有回显 key"
fi

if [[ -d "$APPDIR" ]]; then
  same_file "LICENSE 随包" "$LIC_DIR/LICENSE" "$ROOT/LICENSE"
  same_file "tmdb-logo.NOTICE 随包" "$LIC_DIR/tmdb-logo.NOTICE" \
    "$ROOT/crates/nova-ui/ui/assets/tmdb-logo.NOTICE"
  same_file "tmdb-logo.svg 随包" "$LIC_DIR/tmdb-logo.svg" \
    "$ROOT/crates/nova-ui/ui/assets/tmdb-logo.svg"

  if grep -q 'GNU GENERAL PUBLIC LICENSE' "$LIC_DIR/LICENSE" 2>/dev/null; then
    ok "LICENSE 是 GPL 正文"
  else
    fail "LICENSE 里找不到 GPL 正文"
  fi
  if grep -q 'TMDB' "$LIC_DIR/tmdb-logo.NOTICE" 2>/dev/null; then
    ok "NOTICE 里有 TMDB 条款"
  else
    fail "NOTICE 里找不到 TMDB 字样"
  fi

  # 第三方库清单：本次打包的捆绑结果必须留档（版本/来源线索，见 docs/packaging.md）。
  MANIFEST="$LIC_DIR/bundled-libraries.txt"
  if [[ ! -f "$MANIFEST" ]]; then
    fail "AppDir 里没有 bundled-libraries.txt"
  else
    if grep -q '^# Nova AppImage 捆绑的第三方库' "$MANIFEST"; then
      ok "bundled-libraries.txt 已生成（带构建环境与源码获取指引）"
    else
      fail "bundled-libraries.txt 缺表头说明"
    fi
    # 数据行 = 非注释非空行（文件名 + sha256 + 包 + 版本），或明确写“没捆绑任何库”。
    if grep -v '^#' "$MANIFEST" | grep -q . || grep -q '没有捆绑任何库' "$MANIFEST"; then
      ok "bundled-libraries.txt 有条目或明确记了“零捆绑”"
    else
      fail "bundled-libraries.txt 既无条目也无“零捆绑”说明"
    fi
    if [[ $ROWS_EXPECTED -eq 1 ]]; then
      # 每行必须是 4 个制表符分隔的列，且“包”“版本”列不含空格：
      # 曾因 `pacman -Qo` 输出本地化（“… 被 mpv 1:0.42.0-3 所拥有”）整串挤进版本列。
      bad_rows=$(awk -F '\t' '!/^#/ && (NF != 4 || $3 ~ / / || $4 ~ / /) {n++} END {print n+0}' "$MANIFEST")
      if [[ "$bad_rows" -eq 0 ]]; then
        ok "清单数据行都是 4 列且包/版本列无空格"
      else
        fail "清单有 $bad_rows 行不是 4 列，或包/版本列含空格"
      fi
      if grep -q $'^libmpv[^[:space:]]*\t' "$MANIFEST"; then
        ok "清单里记到了 libmpv（真实捆绑库）"
      else
        fail "清单里没有 libmpv 条目"
      fi
    else
      printf 'skip 清单行格式断言（本机编不出链 mpv 的假二进制，清单只有表头）\n'
    fi
  fi

  # 二进制与 AppRun 仍在原位（确认 NOVA_APPDIR_ONLY 不是把打包砍坏了）。
  if [[ -x "$APPDIR/usr/bin/nova-desktop" && -x "$APPDIR/AppRun" ]]; then
    ok "usr/bin/nova-desktop 与 AppRun 就位"
  else
    fail "AppDir 缺二进制或 AppRun"
  fi
else
  fail "AppDir 没有被创建"
fi

# 不该动的产物：dist/ 与 target/ 一律没碰（appimagetool 一步被跳过了）。
if [[ -d "$ROOT/dist" ]] && find "$ROOT/dist" -newer "$TMP" -print -quit 2>/dev/null | grep -q .; then
  fail "dist/ 出现了新文件"
else
  ok "dist/ 没有新文件"
fi

if [[ $FAILURES -ne 0 ]]; then
  printf '%d 项失败\n' "$FAILURES" >&2
  exit 1
fi
printf '全部通过\n'