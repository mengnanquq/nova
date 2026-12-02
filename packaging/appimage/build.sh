#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 打一个自包含的 AppImage：dist/Nova-x86_64.AppImage
#
# 用法：
#   packaging/appimage/build.sh              # 编译 + 打包
#   NOVA_SKIP_BUILD=1 packaging/appimage/build.sh   # 复用已有 target/release/nova-desktop
#   NOVA_OUT_NAME=Foo-x86_64.AppImage ...           # 覆盖产物名（默认 Nova-x86_64.AppImage）
#   NOVA_BIN=/path/to/nova-desktop ...              # 只给 tests/ 用：覆盖复用的二进制路径
#   NOVA_APPDIR_ONLY=1 ...                          # 只组装 AppDir 就退出（只给 tests/ 用：
#                                                   # 不跑 appimagetool、不下载、不碰 dist/）
#
# 环境变量 NOVA_TMDB_KEY 是**必需的**：发布包内置 TMDB key，未设置（或只有空白）
# 时脚本在任何文件操作 / 编译之前就报错退出。开发构建不需要它。
#
# 中间产物落在 .dev/appimage/（AppDir）与 .dev/cache/（appimagetool），都不进版本库。

set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd -- "$SCRIPT_DIR/../.." && pwd)

APP_NAME="Nova"
BIN_NAME="nova-desktop"
ARCH="${ARCH:-x86_64}"
OUT_NAME="${NOVA_OUT_NAME:-${APP_NAME}-${ARCH}.AppImage}"

# 与 packaging/common.sh 同口径：二进制位置跟随 CARGO_TARGET_DIR（相对路径按 cargo
# 的口径相对仓库根）。不认这个变量的话，设了 CARGO_TARGET_DIR 的构建会在编译成功之后
# 仍去 $ROOT/target/release 找二进制，然后 die「找不到可执行文件」。
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
case "$TARGET_DIR" in
  /*) ;;
  *) TARGET_DIR="$ROOT/$TARGET_DIR" ;;
esac

WORK_DIR="$ROOT/.dev/appimage"
APPDIR="$WORK_DIR/AppDir"
CACHE_DIR="$ROOT/.dev/cache"
DIST_DIR="$ROOT/dist"
# `NOVA_BIN` 只给 `packaging/appimage/tests/` 里的回归测试用（指向一个假二进制，
# 验证「复用的二进制不含 key」会 die）；正常打包不要设它。
BIN="${NOVA_BIN:-$TARGET_DIR/release/$BIN_NAME}"
APPIMAGETOOL_APPIMAGE="$CACHE_DIR/appimagetool-$ARCH.AppImage"
APPIMAGETOOL_DIR="$CACHE_DIR/appimagetool-$ARCH"
APPIMAGETOOL="$APPIMAGETOOL_DIR/squashfs-root/AppRun"

log() { printf '==> %s\n' "$*" >&2; }
warn() { printf '!!  %s\n' "$*" >&2; }
die() { printf 'xx  %s\n' "$*" >&2; exit 1; }

# ---------------------------------------------------------------------------
# 0) 发布包必须内置 TMDB key：**在任何文件操作 / 编译之前**检查
# ---------------------------------------------------------------------------
# 检查放在这里（变量与函数定义之后、第一次 rm/mkdir/cargo 之前）：缺 key 时脚本
# 立即退出，不会留下半成品 AppDir，也不会触发一次注定要被重来的 release 编译。
# key 只经环境变量交给 `cargo build` 与 `src/tmdb_key.rs` 的 `option_env!`；
# 这条提示（以及整个脚本）绝不回显 key 本身、长度或前缀。
# 只去**首尾**空白，和 Rust 的 `str::trim()` 同口径（`build.rs` 的 `is_valid`、
# `tmdb_key::builtin_tmdb_key` 都会 trim）。中间的空格必须留着：带内部空白的值会被
# `build.rs` 判成形状不合法而编译失败，不能在这里被擦干净骗过「非空」检查。
# `TMDB_KEY_TRIMMED` 后面还要用（第 1 步之后核对复用的二进制里有没有它）。
TMDB_KEY_TRIMMED="${NOVA_TMDB_KEY:-}"
TMDB_KEY_TRIMMED="${TMDB_KEY_TRIMMED#"${TMDB_KEY_TRIMMED%%[![:space:]]*}"}"
TMDB_KEY_TRIMMED="${TMDB_KEY_TRIMMED%"${TMDB_KEY_TRIMMED##*[![:space:]]}"}"
if [[ -z "$TMDB_KEY_TRIMMED" ]]; then
  die "NOVA_TMDB_KEY 未设置：发布包要内置 TMDB key。先导出环境变量再运行，例如：
  export NOVA_TMDB_KEY='<32 位十六进制的 v3 api_key，或 eyJ 开头的 v4 读取令牌>'
  packaging/appimage/build.sh
没有 key 就留在开发构建里（设置页会显示 key 输入框）；发布包不接受空值。"
fi

# ---------------------------------------------------------------------------
# “必须由宿主提供”的库：显卡驱动 / 显示服务器 / 字体栈 / 音频服务 / libc ABI。
# 捆绑它们会在别的发行版上撞上驱动与 ABI 不匹配，症状从“黑屏”到“段错误”都有。
# 清单在 host-libs.txt（ERE，匹配 basename）；abi-gate.sh 读同一份，避免两边漂移。
# ---------------------------------------------------------------------------
HOST_LIBS_FILE="$SCRIPT_DIR/host-libs.txt"
[[ -r "$HOST_LIBS_FILE" ]] || die "缺 $HOST_LIBS_FILE（必须由宿主提供的库清单）"
HOST_LIBS_RE=()
while IFS= read -r _pat; do
  _pat="${_pat%$'\r'}"
  [[ -z "$_pat" || "$_pat" == \#* ]] && continue
  HOST_LIBS_RE+=("$_pat")
done <"$HOST_LIBS_FILE"
unset _pat
[[ ${#HOST_LIBS_RE[@]} -gt 0 ]] || die "$HOST_LIBS_FILE 里没有任何模式"

is_host_lib() {
  local base="$1" pat
  for pat in "${HOST_LIBS_RE[@]}"; do
    [[ "$base" =~ $pat ]] && return 0
  done
  return 1
}

# ---------------------------------------------------------------------------
# 1) 编译
# ---------------------------------------------------------------------------
if [[ "${NOVA_SKIP_BUILD:-0}" == "1" ]]; then
  log "跳过编译（NOVA_SKIP_BUILD=1）"
else
  log "编译 release 二进制：cargo build --release --locked -p nova-app"
  # 显式把（已去首尾空白的）key 交给这次编译：`build.rs` 校验形状、`option_env!` 读取。
  # 不留痕到文件；传给 cargo 的值与下面核对二进制用的值必须一模一样。
  (cd "$ROOT" && NOVA_TMDB_KEY="$TMDB_KEY_TRIMMED" cargo build --release --locked -p nova-app)
fi
[[ -x "$BIN" ]] || die "找不到可执行文件 $BIN（先跑 cargo build --release -p nova-app）"

# 复用的二进制里必须真的含**当前这个** key。`NOVA_SKIP_BUILD=1` 最容易踩到：target/release
# 里躺着的还是上一次（或没设 key 时）编出来的产物，包打出来看着成功、装到用户机器上却没 key。
# key 只经进程替换交给 `grep -f`（文件描述符），**不进 argv**，也不回显。
if ! grep -qF -f <(printf '%s' "$TMDB_KEY_TRIMMED") "$BIN"; then
  die "复用的二进制里没有当前的 NOVA_TMDB_KEY：先重新编译（unset NOVA_SKIP_BUILD 再跑一次，或带同样的环境变量自己跑 cargo build --release -p nova-app）。这里不会显示 key。"
fi
unset TMDB_KEY_TRIMMED

# ---------------------------------------------------------------------------
# 2) 清空并组装 AppDir（幂等：每次都从零开始）
# ---------------------------------------------------------------------------
log "重建 AppDir：$APPDIR"
rm -rf "$APPDIR"
mkdir -p \
  "$APPDIR/usr/bin" \
  "$APPDIR/usr/lib" \
  "$APPDIR/usr/share/applications" \
  "$APPDIR/usr/share/icons/hicolor/scalable/apps" \
  "$APPDIR/usr/share/icons/hicolor/256x256/apps"

install -m 0755 "$BIN" "$APPDIR/usr/bin/$BIN_NAME"
install -m 0644 "$SCRIPT_DIR/nova.desktop" "$APPDIR/usr/share/applications/nova.desktop"
install -m 0644 "$SCRIPT_DIR/nova.desktop" "$APPDIR/nova.desktop"
install -m 0644 "$SCRIPT_DIR/nova.svg" "$APPDIR/usr/share/icons/hicolor/scalable/apps/nova.svg"
install -m 0644 "$SCRIPT_DIR/nova.png" "$APPDIR/usr/share/icons/hicolor/256x256/apps/nova.png"
# AppImage 规范：根目录的图标（进程/桌面集成用）+ .DirIcon
install -m 0644 "$SCRIPT_DIR/nova.svg" "$APPDIR/nova.svg"
install -m 0644 "$SCRIPT_DIR/nova.png" "$APPDIR/nova.png"
install -m 0644 "$SCRIPT_DIR/nova.png" "$APPDIR/.DirIcon"

# 许可文件随包（与 deb/rpm/arch 同口径）：AppImage 是"一个文件发出去"的形态，
# 包里没有许可证正文就等于发出去的副本缺 GPL 正文（GPL 第 4 节），TMDB logo 的
# 归属条款原文也不能只留在应用界面里。tmdb-logo.* 不在 GPL 授权范围内，必须带 NOTICE。
LIC_DIR="$APPDIR/usr/share/licenses/nova"
install -d -m 0755 "$LIC_DIR"
install -m 0644 "$ROOT/LICENSE" "$LIC_DIR/LICENSE"
install -m 0644 "$ROOT/crates/nova-ui/ui/assets/tmdb-logo.NOTICE" "$LIC_DIR/tmdb-logo.NOTICE"
install -m 0644 "$ROOT/crates/nova-ui/ui/assets/tmdb-logo.svg" "$LIC_DIR/tmdb-logo.svg"

# ---------------------------------------------------------------------------
# 3) 收集并捆绑依赖库（白名单之外的全部捆绑）
# ---------------------------------------------------------------------------
log "收集二进制依赖（ldd）"
mapfile -t LDD_LINES < <(ldd "$BIN" 2>/dev/null)

declare -a CANDIDATES=()
for line in "${LDD_LINES[@]}"; do
  # 形如：libmpv.so.2 => /usr/lib/libmpv.so.2 (0x00007f...)
  # 或：/lib64/ld-linux-x86-64.so.2 (0x00007f...)
  if [[ "$line" =~ ^[[:space:]]*([^[:space:]]+)[[:space:]]+=\>[[:space:]]+(/[^[:space:]]+) ]]; then
    CANDIDATES+=("${BASH_REMATCH[2]}")
  elif [[ "$line" =~ ^[[:space:]]*(/[^[:space:]]+) ]]; then
    CANDIDATES+=("${BASH_REMATCH[1]}")
  fi
done
[[ ${#CANDIDATES[@]} -gt 0 ]] || die "ldd 没有解析出任何依赖；二进制是否动态链接？"

BUNDLED=()
SKIPPED=()
# 每项 `文件名<TAB>源路径`：源路径用于查发行版包（生成 bundled-libraries.txt）。
BUNDLED_SRCS=()
declare -A SEEN=()
for path in "${CANDIDATES[@]}"; do
  base=$(basename "$path")
  # 有些条目不是真实文件（"not found"），直接跳过
  [[ -e "$path" ]] || continue
  [[ -n "${SEEN[$base]:-}" ]] && continue
  SEEN[$base]=1
  if is_host_lib "$base"; then
    SKIPPED+=("$base")
    continue
  fi
  # 只认系统库目录：/opt（Intel oneAPI OpenCL/SVML）、$HOME 等 LD_LIBRARY_PATH 泄漏进来的
  # 私有运行时一律不捆，否则会把某台机器的编译器运行时塞进包里。
  case "$path" in
    /usr/lib/*|/usr/lib64/*|/lib/*|/lib64/*) ;;
    *)
      warn "跳过非系统路径依赖：$path"
      SKIPPED+=("$base(非系统路径)")
      continue
      ;;
  esac
  # 解引用符号链接：AppDir 里落地成实体文件，文件名保留 soname
  cp -L --preserve=mode,timestamps "$path" "$APPDIR/usr/lib/$base"
  BUNDLED+=("$base")
  BUNDLED_SRCS+=("$base"$'\t'"$path")
done

log "捆绑 ${#BUNDLED[@]} 个库；按白名单跳过 ${#SKIPPED[@]} 个宿主库"
if [[ ${#BUNDLED[@]} -gt 0 ]]; then
  printf '    捆绑：%s\n' "$(printf '%s\n' "${BUNDLED[@]}" | sort | tr '\n' ' ')" >&2
fi

# 自查：AppDir 里不能出现白名单库（防止 ldd 之外的拷贝走漏）
LEAKED=()
for f in "$APPDIR/usr/lib"/*; do
  [[ -e "$f" ]] || continue
  base=$(basename "$f")
  is_host_lib "$base" && LEAKED+=("$base")
done
if [[ ${#LEAKED[@]} -gt 0 ]]; then
  die "AppDir 里混入了必须由宿主提供的库：${LEAKED[*]}"
fi

# ---------------------------------------------------------------------------
# 3b) 第三方库清单：本次捆绑了哪些库、来自构建机的哪个包
# ---------------------------------------------------------------------------
# 每个捆绑库对应"发行版包 + 版本"（查得到的话），外加 sha256——它是找回这份二进制
# 对应源码的钥匙（见 docs/packaging.md「第三方库与源码获取」）。**这不是完整的许可
# 清单**：库自身的许可证文本没有逐个随包，合规状态也在文档里写成"未完成"。
# 查包只做尽力而为（pacman / dpkg 两套），查不到就写 `未知`，不让打包失败；
# 但**必须是两列**（`未知<TAB>未知`），否则后面所有列会错位（release.yml 与回归测试
# 按固定 4 列断言）。
PKG_UNKNOWN=$'未知\t未知'
pkg_ver_of() { # $1=源路径；stdout 恒为 `包<TAB>版本` 两列，查不到就是 未知/未知
  local p="$1" real out pkg ver cols
  # merged-usr（/lib -> /usr/lib）：ldd 给的是 /lib/...，dpkg 数据库里是 /usr/lib/...，
  # 直接查会 `no path found matching pattern`（debian:13 实测）；先取真实路径。
  real=$(readlink -f -- "$p" 2>/dev/null) || real=""
  if [[ -n "$real" ]]; then p="$real"; fi
  if command -v pacman >/dev/null 2>&1; then
    # LC_ALL=C：`pacman -Qo` 的文案随语言变（实测中文环境是“… 被 mpv 1:0.42.0-3 所拥有”），
    # 固定 C locale 才有 "is owned by"；再用 awk 取末两列兜底。
    out=$(LC_ALL=C pacman -Qo -- "$p" 2>/dev/null) || out=""
    cols=$(printf '%s\n' "$out" | awk '/ is owned by /{print $(NF-1) "\t" $NF; exit}') || cols=""
  elif command -v dpkg >/dev/null 2>&1; then
    out=$(dpkg -S -- "$p" 2>/dev/null) || out=""
    pkg=$(printf '%s\n' "$out" | head -n 1) || pkg=""
    pkg=${pkg%%:*}
    if [[ -n "$pkg" ]]; then
      ver=$(dpkg-query -W -f='${Version}' "$pkg" 2>/dev/null) || ver=""
      if [[ -n "$ver" ]]; then cols="$pkg"$'\t'"$ver"; fi
    fi
  fi
  printf '%s' "${cols:-$PKG_UNKNOWN}"
  return 0
}

MANIFEST="$LIC_DIR/bundled-libraries.txt"
{
  printf '# Nova AppImage 捆绑的第三方库（本次打包的记录）\n'
  printf '# 构建时间：%s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  if [[ -r /etc/os-release ]]; then
    printf '# 构建环境：%s\n' "$(. /etc/os-release && printf '%s' "${PRETTY_NAME:-unknown}")"
  fi
  printf '# 构建机 glibc：%s\n' "$(ldd --version 2>/dev/null | head -n 1)"
  printf '# 源码获取方式见 docs/packaging.md「第三方库与源码获取」。\n'
  printf '# 注意：这不是完整的许可清单，第三方库自身的许可证文本未逐个随包。\n'
  printf '#\n'
  printf '# <文件名>\t<sha256>\t<发行版包>\t<版本>（查不到则包与版本都为 未知）\n'
  if [[ ${#BUNDLED_SRCS[@]} -eq 0 ]]; then
    printf '# 本次打包没有捆绑任何库（依赖全部来自白名单/宿主）。\n'
  fi
  for entry in "${BUNDLED_SRCS[@]}"; do
    base=${entry%%$'\t'*}
    src=${entry#*$'\t'}
    IFS=$'\t' read -r pkg_col ver_col <<<"$(pkg_ver_of "$src")"
    printf '%s\t%s\t%s\t%s\n' "$base" "$(sha256sum "$APPDIR/usr/lib/$base" | cut -d' ' -f1)" \
      "$pkg_col" "$ver_col"
  done
} >"$MANIFEST"
log "第三方库清单：$MANIFEST（${#BUNDLED_SRCS[@]} 条）"

# ---------------------------------------------------------------------------
# 4) AppRun
# ---------------------------------------------------------------------------
cat >"$APPDIR/AppRun" <<'APPRUN'
#!/bin/sh
# AppImage 入口：优先用打包内的库，其余回落到宿主。
set -e
HERE=$(dirname "$(readlink -f "$0")")
APPDIR=${APPDIR:-$HERE}
export LD_LIBRARY_PATH="$APPDIR/usr/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export APPDIR
exec "$APPDIR/usr/bin/nova-desktop" "$@"
APPRUN
chmod 0755 "$APPDIR/AppRun"

# 只给 tests/ 用：AppDir 组装完就收工，不跑 appimagetool（不下载、不碰 dist/）。
if [[ "${NOVA_APPDIR_ONLY:-0}" == "1" ]]; then
  log "NOVA_APPDIR_ONLY=1：AppDir 已就绪，跳过 appimagetool（$APPDIR）"
  exit 0
fi

# ---------------------------------------------------------------------------
# 5) appimagetool（下载 + 解包，避免运行期依赖 FUSE）
# ---------------------------------------------------------------------------
if [[ ! -x "$APPIMAGETOOL" ]]; then
  mkdir -p "$CACHE_DIR"
  if [[ ! -f "$APPIMAGETOOL_APPIMAGE" ]]; then
    log "下载 appimagetool（GitHub releases/continuous）"
    curl -fL --retry 3 --connect-timeout 20 \
      -o "$APPIMAGETOOL_APPIMAGE.part" \
      "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-$ARCH.AppImage"
    mv "$APPIMAGETOOL_APPIMAGE.part" "$APPIMAGETOOL_APPIMAGE"
    chmod 0755 "$APPIMAGETOOL_APPIMAGE"
  fi
  log "解包 appimagetool 到 $APPIMAGETOOL_DIR"
  rm -rf "$APPIMAGETOOL_DIR"
  mkdir -p "$APPIMAGETOOL_DIR"
  ( cd "$APPIMAGETOOL_DIR" && "$APPIMAGETOOL_APPIMAGE" --appimage-extract >/dev/null )
  [[ -x "$APPIMAGETOOL" ]] || die "appimagetool 解包失败：$APPIMAGETOOL 不存在"
fi

# ---------------------------------------------------------------------------
# 6) 产出 AppImage
# ---------------------------------------------------------------------------
mkdir -p "$DIST_DIR"
rm -f "$DIST_DIR/$OUT_NAME"
log "打包：$DIST_DIR/$OUT_NAME"

# appimagetool 在 AppDir 里跑 strip；--no-appstream 跳过需要 appstreamcli 的元数据校验。
# APPIMAGE_EXTRACT_AND_RUN=1 让它内部调用的工具也不需要 FUSE。
(
  cd "$WORK_DIR"
  ARCH="$ARCH" APPIMAGE_EXTRACT_AND_RUN=1 \
    "$APPIMAGETOOL" --no-appstream --comp zstd "$APPDIR" "$DIST_DIR/$OUT_NAME"
)

chmod 0755 "$DIST_DIR/$OUT_NAME"
log "完成：$DIST_DIR/$OUT_NAME ($(du -h "$DIST_DIR/$OUT_NAME" | cut -f1))"
