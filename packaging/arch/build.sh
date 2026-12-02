#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 打一个 Arch 原生包：dist/nova-<版本>-1-x86_64.pkg.tar.zst
#
# 选型（理由见 docs/packaging-distro.md）：**PKGBUILD + makepkg（预编译二进制）**，
# 依赖手写在 PKGBUILD 里，再用 namcap（有就装）核对。
#
# 用法：
#   packaging/arch/build.sh                      # 编译 + 打包（需要 NOVA_TMDB_KEY）
#   NOVA_SKIP_BUILD=1 packaging/arch/build.sh     # 复用 target/release/nova-desktop
#
# 系统依赖（pacman）：
#   pacman -S --needed git curl ca-certificates base-devel pkgconf mpv namcap
#   # mpv 在 Arch 上不拆 -devel：libmpv 头文件（mpv.pc）就在 mpv 包里
#   # base-devel 之外还要：pkgconf（pkg-config）、namcap（核对用，可选）
#
# 注意：makepkg 拒绝以 root 运行，脚本在 root 下会建一个 builder 用户代跑 makepkg。

set -euo pipefail

# ── 0) key 隔离：先于一切外部命令（含下方路径解析里的 dirname）─────────────
# 调用方（release workflow、本地 shell）通常以 `export NOVA_TMDB_KEY=…` 提供
# key；不收掉的话，这个 export 会继承给随后**每一条**外部命令：curl（下
# rustup）、sh（rustup 安装脚本）、cargo fetch、makepkg / pacman、sed/awk……。
# 这里只用 shell 内建把它收掉：
#   1. set +x：xtrace 会把赋值按**展开后的值**回显，收 key 期间必须关掉
#      （收完恢复调用方原本的 xtrace 状态）；
#   2. set +a：allexport 下普通赋值也会被 export；本脚本其余部分不依赖
#      allexport（key 只逐条命令显式传递），所以不再恢复；
#   3. 若 NOVA_KEY_SAVE / NOVA_KEY 已被调用方 export（撞名），先 unset 摘掉
#      导出属性再赋值，保证收进来的 key 永远躺在**不可导出**的普通变量里；
#   4. 收进 NOVA_KEY_SAVE 后立刻 unset 环境里的 NOVA_TMDB_KEY——从这一刻起
#      任何子进程都继承不到 key；它只在 common.sh 的 nova_build_binary 里
#      显式交给那一条 cargo build 命令，核对完即销毁。
case $- in *x*) _nova_xtrace=1 ;; *) _nova_xtrace=0 ;; esac
set +x
set +a
unset -v NOVA_KEY_SAVE NOVA_KEY
NOVA_KEY_SAVE="${NOVA_TMDB_KEY:-}"
unset -v NOVA_TMDB_KEY
if (( _nova_xtrace )); then set -x; fi
unset -v _nova_xtrace

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=../common.sh
. "$SCRIPT_DIR/../common.sh"

# 0) key 必须最先检查（任何文件操作 / 编译之前）
nova_require_key

# 1) 打包工具 + 编译期 pkg-config 依赖
command -v makepkg >/dev/null 2>&1 ||
  nova_die "缺 makepkg：pacman -S --needed base-devel"
command -v pacman >/dev/null 2>&1 || nova_die "这不是 Arch 系环境（没有 pacman）"
pkg-config --exists mpv ||
  nova_die "pkg-config 找不到 mpv：pacman -S mpv（或 extra/mpv）"

# 2) Rust + 编译 + key 核对
nova_ensure_rust
nova_build_binary
BIN="$NOVA_BIN"

VERSION=$(nova_version)
TARGET=$(nova_target_id)
RELEASE=$(nova_pkg_release)
WORK="$NOVA_PKG_ROOT/.dev/arch/$TARGET"  # 按目标分开：多目标并行构建互不踩踏
STAGE="$WORK/rootfs"
DIST="$NOVA_PKG_ROOT/dist"
PKG_NAME=nova

rm -rf "$WORK"
mkdir -p "$STAGE" "$DIST"

# 3) 装文件（Arch 惯例：许可进 /usr/share/licenses/<包名>/）
nova_stage_base "$STAGE" "$BIN"
LIC="$STAGE/usr/share/licenses/$PKG_NAME"
install -d -m 0755 "$LIC"
install -m 0644 "$NOVA_PKG_ROOT/LICENSE" "$LIC/LICENSE"
install -m 0644 "$NOVA_PKG_ROOT/crates/nova-ui/ui/assets/tmdb-logo.NOTICE" "$LIC/tmdb-logo.NOTICE"
install -m 0644 "$NOVA_PKG_ROOT/crates/nova-ui/ui/assets/tmdb-logo.svg" "$LIC/tmdb-logo.svg"

# 4) 生成 PKGBUILD，跑 makepkg（root 下换 builder 用户）
BUILDDIR="$WORK/pkgbuild"
mkdir -p "$BUILDDIR"
sed -e "s|@PKGNAME@|$PKG_NAME|g" \
  -e "s|@VERSION@|$VERSION|g" \
  -e "s|@RELEASE@|$RELEASE|g" \
  -e "s|@STAGE@|$STAGE|g" \
  "$SCRIPT_DIR/PKGBUILD.in" >"$BUILDDIR/PKGBUILD"

run_makepkg() {
  if [[ "$(id -u)" == 0 ]]; then
    id builder >/dev/null 2>&1 || useradd -m builder
    chown -R builder:builder "$WORK"
    # makepkg 要求工作目录归当前用户所有（防 root 构建），只能让 builder 跑。
    su builder -s /bin/bash -c \
      "export HOME=/home/builder; cd '$BUILDDIR' && makepkg -f --noconfirm"
  else
    (cd "$BUILDDIR" && makepkg -f --noconfirm)
  fi
}
nova_log "makepkg -f"
run_makepkg >/dev/null

PKGFILE=$(find "$BUILDDIR" -maxdepth 1 -name "$PKG_NAME-[0-9]*.pkg.tar.*" ! -name "$PKG_NAME-debug-*" -type f | head -n 1)
[[ -n "$PKGFILE" ]] || nova_die "makepkg 没有产出 $PKG_NAME-*.pkg.tar.*"
OUT="$DIST/$(basename "$PKGFILE")"
rm -f "$OUT" "$OUT.sha256"
cp -f "$PKGFILE" "$OUT"
nova_sha256 "$OUT"

# 5) 自检：依赖里要有 mpv 的下限，包内容要含二进制；有 namcap 就跑一遍
# 用 pacman 查询包文件（不依赖 tar 是否支持 zstd，也不需要解包）。
PKGINFO=$(pacman -Qpi "$OUT" 2>&1 || true)
nova_log "pacman -Qpi: $(printf '%s\n' "$PKGINFO" | grep -E '^(Name|Version|Depends On)' | tr '\n' ' ')"
printf '%s\n' "$PKGINFO" | grep -q 'mpv>=' ||
  nova_die "包信息里没有 mpv>= 的版本依赖（见上面输出）"
LISTING=$(pacman -Qpl "$OUT")
case "$LISTING" in
  *"usr/bin/$NOVA_BIN_NAME"*) ;;
  *) nova_die "包里没有 usr/bin/$NOVA_BIN_NAME" ;;
esac
if command -v namcap >/dev/null 2>&1; then
  nova_log "namcap $(basename "$OUT")"
  namcap_out=$(namcap "$OUT" 2>&1 || true)
  printf '%s\n' "$namcap_out" >&2
  if printf '%s\n' "$namcap_out" | grep -qE '^.*E:'; then
    nova_die "namcap 报错（见上）"
  fi
else
  nova_warn "没有 namcap，跳过核对（pacman -S namcap）"
fi
