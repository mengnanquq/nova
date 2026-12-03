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
#   NOVA_TOOLS_LOCK=/path   NOVA_APPIMAGETOOL_APPIMAGE=/path   NOVA_RUNTIME_FILE=/path
#   NOVA_WORK_DIR=/path  NOVA_CACHE_DIR=/path  NOVA_DIST_DIR=/path
#       # 只给 tests/ 用：把工具锁/工具文件/中间目录/产物目录指到隔离位置；
#       # 正常打包不要设。无论是否覆盖，工具仍要按 tools.lock 核对 sha256。
#   NOVA_REQUIRE_LICENSE_FILES=1  # 发布构建：第三方库缺版权/许可文本时直接失败。
#   NOVA_PKG_TOOL=dpkg|pacman|none  # 只给 tests/ 用：覆盖包管理器探测。
#   NOVA_COMMON_LICENSES_DIR=/path # 只给 tests/ 用：覆盖 /usr/share/common-licenses。
#   NOVA_SKIP_FINAL_PACKAGE_VERIFY=1 # 只给 tests/ 的假 appimagetool 用：跳过最终包
#                                    # 的字节核对；真实构建不要设。
#
# 环境变量 NOVA_TMDB_KEY 是**必需的**：发布包内置 TMDB key，未设置（或只有空白）
# 时脚本在任何文件操作 / 编译之前就报错退出。开发构建不需要它。
#
# 中间产物落在 .dev/appimage/（AppDir）与 .dev/cache/（appimagetool / type2-runtime），
# 都不进版本库。真正打包前先按 packaging/source/tools.lock 核对 appimagetool 与
# type2-runtime 的 sha256，并且每次都重新解包 appimagetool（不信任旧解包缓存）。

set -euo pipefail

# 把 key 从**导出环境**里摘出来，必须发生在第一个外部子进程（下面的 dirname）
# 之前：curl/git/cargo fetch 等都可能继承环境。之后只保留非导出的 shell 变量；
# `set +a` 抵消调用方可能开的 allexport，避免后续赋值又把 key 标成 exported。
TMDB_KEY_RAW="${NOVA_TMDB_KEY-}"
unset NOVA_TMDB_KEY
set +a
TMDB_KEY_TRIMMED="$TMDB_KEY_RAW"
unset TMDB_KEY_RAW
export -n TMDB_KEY_TRIMMED 2>/dev/null || true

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

WORK_DIR="${NOVA_WORK_DIR:-$ROOT/.dev/appimage}"
APPDIR="$WORK_DIR/AppDir"
CACHE_DIR="${NOVA_CACHE_DIR:-$ROOT/.dev/cache}"
DIST_DIR="${NOVA_DIST_DIR:-$ROOT/dist}"
# `NOVA_BIN` 只给 `packaging/appimage/tests/` 里的回归测试用（指向一个假二进制，
# 验证「复用的二进制不含 key」会 die）；正常打包不要设它。
BIN="${NOVA_BIN:-$TARGET_DIR/release/$BIN_NAME}"
# 工具来源锁与下载/缓存位置。真正打包前由下面的 tool_pin/ensure_* 强制核对 sha256；
# NOVA_* 覆盖只给测试隔离用，不能绕过核对。
TOOLS_LOCK="${NOVA_TOOLS_LOCK:-$ROOT/packaging/source/tools.lock}"
APPIMAGETOOL_APPIMAGE="${NOVA_APPIMAGETOOL_APPIMAGE:-$CACHE_DIR/appimagetool-$ARCH.AppImage}"
APPIMAGETOOL_DIR="$CACHE_DIR/appimagetool-$ARCH"
APPIMAGETOOL="$APPIMAGETOOL_DIR/squashfs-root/AppRun"
RUNTIME_FILE="${NOVA_RUNTIME_FILE:-$CACHE_DIR/type2-runtime-$ARCH}"
APPIMAGETOOL_URL="https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-$ARCH.AppImage"
RUNTIME_URL="https://github.com/AppImage/type2-runtime/releases/download/continuous/runtime-$ARCH"

# 包管理器探测（deb 系用 dpkg，Arch 用 pacman）。NOVA_PKG_TOOL 只给测试模拟包数据库。
PKG_TOOL="${NOVA_PKG_TOOL:-}"
if [[ -z "$PKG_TOOL" ]]; then
  if command -v pacman >/dev/null 2>&1; then
    PKG_TOOL=pacman
  elif command -v dpkg >/dev/null 2>&1; then
    PKG_TOOL=dpkg
  fi
fi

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
# `TMDB_KEY_TRIMMED` 已在脚本最开头从导出环境摘出（只保留非导出变量），
# 后面还要用（第 1 步之后核对复用的二进制里有没有它）。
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
[[ -r "$HOST_LIBS_FILE" ]] || die "缺 ${HOST_LIBS_FILE}（必须由宿主提供的库清单）"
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
  # 先在没有 key 的环境里 fetch：cargo 的 git/curl 子进程不会继承 key。
  log "拉取依赖：cargo fetch --locked（不注入 key）"
  (cd "$ROOT" && cargo fetch --locked) ||
    die "cargo fetch --locked 失败；请检查网络（key 从未传给这一步）"
  log "编译 release 二进制：cargo build --release --offline --locked -p nova-app"
  # 只给这次离线编译显式注入（已去首尾空白的）key：`build.rs` 校验形状、
  # `option_env!` 读取。不留痕到文件；传给 cargo 的值与下面核对二进制用的值
  # 必须一模一样。--offline 保证编译阶段不再有网络子进程。
  (cd "$ROOT" && NOVA_TMDB_KEY="$TMDB_KEY_TRIMMED" \
    cargo build --release --offline --locked -p nova-app)
fi
[[ -x "$BIN" ]] || die "找不到可执行文件 ${BIN}（先跑 cargo build --release -p nova-app）"

# 复用的二进制里必须真的含**当前这个** key。`NOVA_SKIP_BUILD=1` 最容易踩到：target/release
# 里躺着的还是上一次（或没设 key 时）编出来的产物，包打出来看着成功、装到用户机器上却没 key。
# key 只经进程替换交给 `grep -f`（文件描述符），**不进 argv**，也不回显。
# 用 FD 3 把 key 交给 grep，而不是用 argv/临时文件；grep 子进程的导出环境里没有 key。
if ! grep -qF -f /dev/fd/3 "$BIN" 3< <(printf '%s' "$TMDB_KEY_TRIMMED"); then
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
# 对应源码的钥匙（见 docs/packaging.md「第三方库与源码获取」）。库自身的版权/许可
# 文本另存于 third-party/，索引是 third-party-licenses.tsv（见 3c）。
# 查包只做尽力而为（pacman / dpkg 两套），查不到就写 `未知`，不让打包失败；
# 但**必须是两列**（`未知<TAB>未知`），否则后面所有列会错位（release.yml 与回归测试
# 按固定 4 列断言）。
PKG_UNKNOWN=$'未知\t未知'
pkg_ver_of() { # $1=源路径；stdout 恒为 `包<TAB>版本` 两列，查不到就是 未知/未知
  local p="$1" real out pkg ver cols tool
  # 单独 eval 本函数（tests/pkg_lookup_keeps_four_columns.sh）时没有顶层探测，
  # 这里再探测一次；NOVA_PKG_TOOL 仍可覆盖。
  tool="${PKG_TOOL:-}"
  if [[ -z "$tool" ]]; then
    if command -v pacman >/dev/null 2>&1; then
      tool=pacman
    elif command -v dpkg >/dev/null 2>&1; then
      tool=dpkg
    fi
  fi
  # merged-usr（/lib -> /usr/lib）：ldd 给的是 /lib/...，dpkg 数据库里是 /usr/lib/...，
  # 直接查会 `no path found matching pattern`（debian:13 实测）；先取真实路径。
  real=$(readlink -f -- "$p" 2>/dev/null) || real=""
  if [[ -n "$real" ]]; then p="$real"; fi
  if [[ "$tool" == "pacman" ]]; then
    # LC_ALL=C：`pacman -Qo` 的文案随语言变（实测中文环境是“… 被 mpv 1:0.42.0-3 所拥有”），
    # 固定 C locale 才有 "is owned by"；再用 awk 取末两列兜底。
    out=$(LC_ALL=C pacman -Qo -- "$p" 2>/dev/null) || out=""
    cols=$(printf '%s\n' "$out" | awk '/ is owned by /{print $(NF-1) "\t" $NF; exit}') || cols=""
  elif [[ "$tool" == "dpkg" ]]; then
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
  printf '# 第三方库的版权/许可文本见 third-party/，索引为 third-party-licenses.tsv。\n'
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
log "第三方库清单：${MANIFEST}（${#BUNDLED_SRCS[@]} 条）"

# ---------------------------------------------------------------------------
# 3c) 逐库版权/许可文本随包
# ---------------------------------------------------------------------------
# AppImage 是“一个文件发出去”的形态：除 Nova 自己的 LICENSE 与 TMDB NOTICE 外，
# 捆绑的每个第三方库也要带上构建机发行版提供的 copyright/license 文本
# （Debian/Ubuntu：/usr/share/doc/<pkg>/copyright；Arch：/usr/share/licenses/<pkg>/*）。
# Debian copyright 里用 /usr/share/common-licenses/<name> 引用的公共许可证，把
# **正文**一并放进 third-party/common/——只留路径等于没给正文。
# 查不到时在索引里写 missing（本地开发构建不阻断）；发布构建设
# NOVA_REQUIRE_LICENSE_FILES=1，缺任何一个都直接失败。
THIRD_PARTY_DIR="$LIC_DIR/third-party"
COMMON_LIC_DIR="$THIRD_PARTY_DIR/common"
COMMON_LICENSES_DIR="${NOVA_COMMON_LICENSES_DIR:-/usr/share/common-licenses}"
LICENSE_TABLE="$LIC_DIR/third-party-licenses.tsv"
mkdir -p "$THIRD_PARTY_DIR" "$COMMON_LIC_DIR"
{
  printf '本目录是从构建机发行版包里取出的第三方库版权/许可证文本，按包名分目录。\n'
  printf 'common/ 是 Debian copyright 引用的公共许可证正文；索引见 ../third-party-licenses.tsv。\n'
  printf '这不是一份新的授权声明：授权仍是各包自己的版权文件。\n'
} >"$THIRD_PARTY_DIR/README.txt"

# NOBLE-LICENSE-FUNCS-BEGIN
license_files_of() { # $1=包名；stdout 一行一个实际存在的版权/许可文件
  local pkg="$1"
  if [[ "$PKG_TOOL" == "dpkg" ]]; then
    # 只取一个：有些包同时有 copyright 与 copyright.gz，两个都拷会落到同一个目标名。
    if [[ -f "/usr/share/doc/$pkg/copyright" ]]; then
      printf '%s\n' "/usr/share/doc/$pkg/copyright"
    elif [[ -f "/usr/share/doc/$pkg/copyright.gz" ]]; then
      printf '%s\n' "/usr/share/doc/$pkg/copyright.gz"
    else
      dpkg -L "$pkg" 2>/dev/null | grep -E '/copyright(\.gz)?$' | head -n 1 || true
    fi
  elif [[ "$PKG_TOOL" == "pacman" ]]; then
    LC_ALL=C pacman -Ql "$pkg" 2>/dev/null |
      awk -v p="$pkg" '$1 == p && $2 ~ /^\/usr\/share\/licenses\// {print $2}' || true
  fi
}

# Debian/Ubuntu 的公共许可证正文用短名（GPL-3、LGPL-2.1），而一些 upstream
# copyright 引用 SPDX 风格名（GPL-3.0、GPL-3.0-or-later）。这里只接受一份**精确
# 等价名单**（与 packaging/source/apt-source.sh 的 Noble 实测名单同口径，
# packaging/source/verify_vendor.py 的 COMMON_MAP 也使用同一组 SPDX 名称），
# 不用 `GPL-3.0*` 这类宽通配：否则 GPL-3.0-with-foo 会被错当成 GPL-3。
common_license_name() {
  case "$1" in
    GPL-1.0|GPL-1.0-only|GPL-1.0-or-later) printf 'GPL-1' ;;
    GPL-2.0|GPL-2.0-only|GPL-2.0-or-later) printf 'GPL-2' ;;
    GPL-3.0|GPL-3.0-only|GPL-3.0-or-later) printf 'GPL-3' ;;
    LGPL-2.0|LGPL-2.0-only|LGPL-2.0-or-later) printf 'LGPL-2' ;;
    LGPL-2.1|LGPL-2.1-only|LGPL-2.1-or-later) printf 'LGPL-2.1' ;;
    LGPL-3.0|LGPL-3.0-only|LGPL-3.0-or-later) printf 'LGPL-3' ;;
    AGPL-3.0|AGPL-3.0-only|AGPL-3.0-or-later) printf 'AGPL-3' ;;
    GFDL-1.2|GFDL-1.2-only|GFDL-1.2-or-later) printf 'GFDL-1.2' ;;
    GFDL-1.3|GFDL-1.3-only|GFDL-1.3-or-later) printf 'GFDL-1.3' ;;
    *) printf '%s' "$1" ;;
  esac
}

copy_common_license_refs() { # $1=已落地的版权文本；stdout=相对 third-party/ 的新文件
  local text="$1" ref orig name target rc=0
  while IFS= read -r ref; do
    [[ -n "$ref" ]] || continue
    orig=${ref##*/}
    while [[ "$orig" == *[.,\;\:\)] ]]; do orig=${orig%?}; done
    name=$(common_license_name "$orig")
    if [[ ! -f "$COMMON_LICENSES_DIR/$name" ]]; then
      printf '%s\n' "$name" >>"$THIRD_PARTY_DIR/missing-common-licenses.txt"
      rc=1
      continue
    fi
    target="$COMMON_LIC_DIR/$name.txt"
    install -m 0644 "$COMMON_LICENSES_DIR/$name" "$target"
    printf 'common/%s.txt\n' "$name"
  done < <(grep -oE '/usr/share/common-licenses/[A-Za-z0-9._+-]+' "$text" 2>/dev/null | sort -u || true)
  return $rc
}
# NOBLE-LICENSE-FUNCS-END

{
  printf '# 第三方库版权/许可文本索引（数据行恒为 5 列）\n'
  printf '# <包>\t<版本>\t<文件（相对 third-party/，逗号分隔）>\t<每个文件的 sha256（同序）>\t<状态 ok|missing>\n'
} >"$LICENSE_TABLE"
declare -A LICENSE_SEEN=()
LICENSE_MISSING=0
for entry in "${BUNDLED_SRCS[@]}"; do
  src=${entry#*$'\t'}
  IFS=$'\t' read -r pkg ver <<<"$(pkg_ver_of "$src")"
  key="$pkg"$'\t'"$ver"
  [[ -n "${LICENSE_SEEN[$key]:-}" ]] && continue
  LICENSE_SEEN[$key]=1
  lic_files=()
  lic_sums=()
  lic_status=ok
  if [[ "$pkg" != "未知" ]]; then
    while IFS= read -r lic_src; do
      [[ -n "$lic_src" && -f "$lic_src" ]] || continue
      mkdir -p "$THIRD_PARTY_DIR/$pkg"
      case "$(basename -- "$lic_src")" in
        *.gz)
          lic_dest="$THIRD_PARTY_DIR/$pkg/$(basename -- "${lic_src%.gz}")"
          zcat -- "$lic_src" >"$lic_dest"
          ;;
        *)
          lic_dest="$THIRD_PARTY_DIR/$pkg/$(basename -- "$lic_src")"
          cp -p -- "$lic_src" "$lic_dest"
          ;;
      esac
      lic_files+=("${lic_dest#"$THIRD_PARTY_DIR/"}")
      lic_sums+=("$(sha256sum -- "$lic_dest" | awk '{print $1}')")
      if ! common_out=$(copy_common_license_refs "$lic_dest"); then
        lic_status=missing
      fi
      while IFS= read -r cref; do
        [[ -n "$cref" ]] || continue
        lic_files+=("$cref")
        lic_sums+=("$(sha256sum -- "$THIRD_PARTY_DIR/$cref" | awk '{print $1}')")
      done <<<"$common_out"
    done < <(license_files_of "$pkg" | sort -u)
  fi
  if [[ ${#lic_files[@]} -eq 0 ]]; then
    lic_status=missing
    lic_files=(-)
    lic_sums=(-)
  fi
  [[ "$lic_status" == "missing" ]] && LICENSE_MISSING=$((LICENSE_MISSING + 1))
  (IFS=,; printf '%s\t%s\t%s\t%s\t%s\n' "$pkg" "$ver" "${lic_files[*]}" "${lic_sums[*]}" "$lic_status") >>"$LICENSE_TABLE"
done
if [[ ${#BUNDLED_SRCS[@]} -eq 0 ]]; then
  printf '# 本次打包没有捆绑任何第三方库。\n' >>"$LICENSE_TABLE"
fi
if [[ "$LICENSE_MISSING" -gt 0 ]]; then
  if [[ "${NOVA_REQUIRE_LICENSE_FILES:-0}" == "1" ]]; then
    die "有 $LICENSE_MISSING 个第三方库没有可随包的版权/许可文本（见 ${LICENSE_TABLE}）；发布构建要求逐库许可随包"
  fi
  warn "有 $LICENSE_MISSING 个第三方库没有可随包的版权/许可文本（见 ${LICENSE_TABLE}；本地构建不阻断）"
fi
log "第三方库版权/许可文本：${LICENSE_TABLE}（missing ${LICENSE_MISSING}）"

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
  log "NOVA_APPDIR_ONLY=1：AppDir 已就绪，跳过 appimagetool（${APPDIR}）"
  exit 0
fi

# ---------------------------------------------------------------------------
# 5) 工具 pin 核对：appimagetool / type2-runtime
# ---------------------------------------------------------------------------
# packaging/source/tools.lock 是仓库唯一的工具/运行时来源锁。真正打包前必须先核：
#   - appimagetool：下载文件（或本地缓存）的 sha256 必须等于 pin；每次都从已核对
#     的文件重新解包，不信任 .dev/cache/ 里的旧解包目录；
#   - type2-runtime：raw ELF，整文件 sha256 必须等于 pin，并用固定的
#     --runtime-file 显式交给 appimagetool，不让它自行去 continuous 下载。
# pin 不匹配时 fail closed：上游 continuous 会移动，必须复核后更新 tools.lock。
file_sha256() { sha256sum -- "$1" | awk '{print $1}'; }

tool_pin() { # $1=名字；设置 TOOL_REF / TOOL_SHA
  local name="$1" line kind src_url note
  [[ -r "$TOOLS_LOCK" ]] ||
    die "缺工具来源锁 ${TOOLS_LOCK}（打包前必须核对 appimagetool/type2-runtime 的 sha256）"
  line=$(awk -F '\t' -v n="$name" '$1 == n {print; c++} END {if (c > 1) exit 2}' "$TOOLS_LOCK") ||
    die "tools.lock 里 $name 的条目重复"
  [[ -n "$line" ]] || die "tools.lock 缺 $name 条目"
  IFS=$'\t' read -r _ kind src_url TOOL_REF TOOL_SHA note <<<"$line"
  [[ "$kind" == "git" ]] || die "tools.lock 里 $name 的 kind 必须是 git（实际 ${kind}）"
  [[ "$TOOL_REF" =~ ^[0-9a-f]{40}$ ]] || die "tools.lock 里 $name 的 ref 不是 40 位 commit"
  [[ "$TOOL_SHA" =~ ^[0-9a-f]{64}$ ]] || die "tools.lock 里 $name 的 binary_sha256 不是 64 位 sha256"
}

verify_pin() { # $1=文件 $2=pin $3=标签
  local file="$1" want="$2" label="$3" got
  [[ -f "$file" ]] || die "找不到 ${label}：$file"
  got=$(file_sha256 "$file")
  if [[ "$got" != "$want" ]]; then
    die "$label 的 sha256 与 tools.lock 不一致（pin ${want}，实际 ${got}）。上游 continuous 可能已移动：复核来源后更新 tools.lock，不能跳过。"
  fi
}

download_pinned() { # $1=标签 $2=URL $3=目标 $4=pin
  local label="$1" url="$2" dest="$3" want="$4" got
  mkdir -p "$(dirname -- "$dest")"
  log "下载 ${label}（按 tools.lock 核对 sha256）"
  curl -fL --retry 3 --connect-timeout 20 -o "$dest.part" "$url" ||
    die "$label 下载失败：$url"
  got=$(file_sha256 "$dest.part")
  if [[ "$got" != "$want" ]]; then
    rm -f -- "$dest.part"
    die "$label 下载文件的 sha256 与 tools.lock 不一致（pin ${want}，实际 ${got}）：复核后更新 tools.lock，不能跳过。"
  fi
  mv -- "$dest.part" "$dest"
  chmod 0755 "$dest"
}

ensure_appimagetool() {
  tool_pin appimagetool
  local want="$TOOL_SHA" got
  if [[ -f "$APPIMAGETOOL_APPIMAGE" ]]; then
    got=$(file_sha256 "$APPIMAGETOOL_APPIMAGE")
    if [[ "$got" != "$want" ]]; then
      if [[ -n "${NOVA_APPIMAGETOOL_APPIMAGE:-}" ]]; then
        die "NOVA_APPIMAGETOOL_APPIMAGE 指向的文件 sha256 与 tools.lock 不一致（pin ${want}，实际 ${got}）"
      fi
      warn "本地 appimagetool 缓存与 tools.lock 不符，删除后按 pin 重新下载"
      rm -f -- "$APPIMAGETOOL_APPIMAGE"
    fi
  fi
  if [[ ! -f "$APPIMAGETOOL_APPIMAGE" ]]; then
    download_pinned appimagetool "$APPIMAGETOOL_URL" "$APPIMAGETOOL_APPIMAGE" "$want"
  fi
  verify_pin "$APPIMAGETOOL_APPIMAGE" "$want" "appimagetool"
  # 不信任旧解包缓存：每次都从刚核对过的文件重新解包。
  log "解包 appimagetool 到 $APPIMAGETOOL_DIR"
  rm -rf -- "$APPIMAGETOOL_DIR"
  mkdir -p "$APPIMAGETOOL_DIR"
  ( cd "$APPIMAGETOOL_DIR" && "$APPIMAGETOOL_APPIMAGE" --appimage-extract >/dev/null )
  [[ -x "$APPIMAGETOOL" ]] || die "appimagetool 解包失败：$APPIMAGETOOL 不存在"
}

ensure_runtime() {
  tool_pin type2-runtime
  local want="$TOOL_SHA" got
  if [[ -n "${NOVA_RUNTIME_FILE:-}" ]]; then
    verify_pin "$RUNTIME_FILE" "$want" "NOVA_RUNTIME_FILE 指向的 type2-runtime"
  else
    if [[ -f "$RUNTIME_FILE" ]]; then
      got=$(file_sha256 "$RUNTIME_FILE")
      if [[ "$got" != "$want" ]]; then
        warn "本地 type2-runtime 缓存与 tools.lock 不符，删除后按 pin 重新下载"
        rm -f -- "$RUNTIME_FILE"
      fi
    fi
    if [[ ! -f "$RUNTIME_FILE" ]]; then
      download_pinned type2-runtime "$RUNTIME_URL" "$RUNTIME_FILE" "$want"
    fi
    verify_pin "$RUNTIME_FILE" "$want" "type2-runtime"
  fi
  RUNTIME_ELF="$RUNTIME_FILE"
}

ensure_appimagetool
ensure_runtime
log "本次 type2-runtime：${RUNTIME_ELF}（tools.lock commit ${TOOL_REF}，sha256 $(file_sha256 "$RUNTIME_ELF")）"

# ---------------------------------------------------------------------------
# 6) 产出 AppImage
# ---------------------------------------------------------------------------
# manifest 的 sha256 是在 AppDir 里算的；这里在**最终 AppImage**上重新解包并核对
# 每个 usr/lib 文件与 third-party-licenses.tsv 的逐库文本。这样即使上游 appimagetool
# 以后开始 strip/改写 AppDir，也不会把“打包前的 hash”冒充成“随包字节”。
# 只在 runtime_prefix.py 已核验 runtime 前缀之后调用。
verify_final_package() { # $1=AppImage $2=打包前 manifest $3=解包工作目录
  local appimage="$1" manifest="$2" work="$3" root="$3/squashfs-root"
  rm -rf -- "$work"
  mkdir -p -- "$work"
  if ! ( cd -- "$work" && "$appimage" --appimage-extract >/dev/null ); then
    printf 'xx 最终 AppImage 解包失败：%s\n' "$appimage" >&2
    return 1
  fi
  if [[ ! -f "$root/usr/share/licenses/nova/bundled-libraries.txt" ]]; then
    printf 'xx 最终 AppImage 缺少 bundled-libraries.txt\n' >&2
    return 1
  fi
  if ! cmp -s -- "$manifest" "$root/usr/share/licenses/nova/bundled-libraries.txt"; then
    printf 'xx 最终 AppImage 里的 bundled-libraries.txt 与打包前清单不一致\n' >&2
    return 1
  fi
  if ! python3 - "$manifest" "$root" <<'PY'
import hashlib
import pathlib
import sys

manifest = pathlib.Path(sys.argv[1])
root = pathlib.Path(sys.argv[2])
errors = []

for line in manifest.read_text(encoding="utf-8").splitlines():
    if not line or line.startswith("#"):
        continue
    cols = line.split("\t")
    if len(cols) != 4:
        errors.append(f"清单不是 4 列：{line!r}")
        continue
    name, want, _pkg, _ver = cols
    path = root / "usr/lib" / name
    if not path.is_file():
        errors.append(f"最终 AppImage 缺 usr/lib/{name}")
        continue
    got = hashlib.sha256(path.read_bytes()).hexdigest()
    if got != want:
        errors.append(
            f"最终 AppImage 的 usr/lib/{name} sha256 不一致："
            f"清单 {want}，随包 {got}")

table = root / "usr/share/licenses/nova/third-party-licenses.tsv"
if not table.is_file():
    errors.append("最终 AppImage 缺 third-party-licenses.tsv")
else:
    for line in table.read_text(encoding="utf-8").splitlines():
        if not line or line.startswith("#"):
            continue
        cols = line.split("\t")
        if len(cols) != 5:
            errors.append(f"third-party-licenses.tsv 不是 5 列：{line!r}")
            continue
        pkg, ver, files, sums, status = cols
        if status == "missing":
            continue
        if status != "ok":
            errors.append(f"第三方许可状态未知：{pkg}={ver} {status!r}")
            continue
        wanted_files = files.split(",")
        wanted_sums = sums.split(",")
        if len(wanted_files) != len(wanted_sums):
            errors.append(f"第三方许可文件/hash 数量不一致：{pkg}={ver}")
            continue
        for rel, want in zip(wanted_files, wanted_sums):
            path = root / "usr/share/licenses/nova/third-party" / rel
            if not path.is_file():
                errors.append(f"最终 AppImage 缺 third-party/{rel}")
                continue
            got = hashlib.sha256(path.read_bytes()).hexdigest()
            if got != want:
                errors.append(
                    f"最终 AppImage 的 third-party/{rel} sha256 不一致："
                    f"清单 {want}，随包 {got}")

if errors:
    for msg in errors:
        print(f"xx {msg}", file=sys.stderr)
    raise SystemExit(1)
PY
  then
    return 1
  fi
}
# END verify_final_package

mkdir -p "$DIST_DIR"
rm -f "$DIST_DIR/$OUT_NAME"
log "打包：$DIST_DIR/$OUT_NAME"

# pinned appimagetool 不会在 AppDir 里跑 strip：它只把 source 交给 mksquashfs
# （src/appimagetool.c:502-622，参数只有 -offset/-comp/-root-owned/-noappend 等）。
# --no-appstream 跳过需要 appstreamcli 的元数据校验。
# --runtime-file 固定传本次按 tools.lock 核对过的 runtime；APPIMAGE_EXTRACT_AND_RUN=1
# 让它内部调用的工具也不需要 FUSE。
(
  cd "$WORK_DIR"
  ARCH="$ARCH" APPIMAGE_EXTRACT_AND_RUN=1 \
    "$APPIMAGETOOL" --no-appstream --comp zstd \
    --runtime-file "$RUNTIME_ELF" \
    "$APPDIR" "$DIST_DIR/$OUT_NAME"
)

chmod 0755 "$DIST_DIR/$OUT_NAME"

# 产物头部是 appimagetool 拼接的 runtime 前缀：除 ELF 的 .digest_md5（16 字节）
# 被填上“按最终 AppImage 计算的 MD5”外，其余字节必须与刚核对的 raw runtime
# 逐字相同。helper 独立解析 ELF、独立复算该 MD5，**不执行**产物去取 offset。
RUNTIME_RECORD="$DIST_DIR/$OUT_NAME.runtime.json"
python3 "$SCRIPT_DIR/runtime_prefix.py" verify \
  --runtime "$RUNTIME_ELF" \
  --runtime-sha256 "$TOOL_SHA" \
  --appimage "$DIST_DIR/$OUT_NAME" \
  --record "$RUNTIME_RECORD" ||
  die "type2 runtime 前缀核验失败（见上面的 runtime-prefix 错误）"

if [[ "${NOVA_SKIP_FINAL_PACKAGE_VERIFY:-0}" == "1" ]]; then
  warn "NOVA_SKIP_FINAL_PACKAGE_VERIFY=1：跳过最终 AppImage 的字节核对（只给 tests/ 用）"
else
  FINAL_CHECK_DIR="$WORK_DIR/final-package-check"
  verify_final_package "$DIST_DIR/$OUT_NAME" "$MANIFEST" "$FINAL_CHECK_DIR" ||
    die "最终 AppImage 的 usr/lib 字节或第三方许可文本与打包前清单不一致；拒绝产出"
  rm -rf -- "$FINAL_CHECK_DIR"
fi
log "完成：$DIST_DIR/$OUT_NAME ($(du -h "$DIST_DIR/$OUT_NAME" | cut -f1))；runtime 记录 $RUNTIME_RECORD"
