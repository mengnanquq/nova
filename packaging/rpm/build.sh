#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 打一个 Fedora / openSUSE 原生 .rpm：dist/<包名>-<版本>-1.x86_64.rpm
#
# 选型（理由见 docs/packaging-distro.md）：**rpmbuild + 手写 .spec（预编译二进制）**，
# 不用 cargo-generate-rpm —— 后者要 `cargo install` 现编一个子命令（release 流程不缓存
# target），而 rpm-build 是发行版自带的原生工具，AutoReq 直接按本机 ELF 生成依赖。
#
# 用法：
#   packaging/rpm/build.sh                      # 编译 + 打包（需要 NOVA_TMDB_KEY）
#   NOVA_SKIP_BUILD=1 packaging/rpm/build.sh     # 复用 target/release/nova-desktop
#
# 系统依赖：
#   Fedora:       dnf install -y git curl ca-certificates gcc make pkgconf-pkg-config \
#                       rpm-build mpv-devel dbus-devel fontconfig-devel \
#                       libxkbcommon-devel wayland-devel
#   openSUSE:     zypper -n in git curl ca-certificates gcc make pkg-config rpm-build \
#                       'pkgconfig(mpv)' 'pkgconfig(dbus-1)' 'pkgconfig(fontconfig)' \
#                       'pkgconfig(xkbcommon)' 'pkgconfig(wayland-client)'
#
# 包名：Fedora 用 `nova`（dnf 仓库里没有同名包）；openSUSE 的 oss 仓库里已经有
# `nova`（Helm chart 检查工具），改用 `nova-desktop`，两个 openSUSE 目标统一。

set -euo pipefail

# ── 0) key 隔离：先于一切外部命令（含下方路径解析里的 dirname）─────────────
# 调用方（release workflow、本地 shell）通常以 `export NOVA_TMDB_KEY=…` 提供
# key；不收掉的话，这个 export 会继承给随后**每一条**外部命令：curl（下
# rustup）、sh（rustup 安装脚本）、cargo fetch、rpmbuild、sed/awk……。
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
command -v rpmbuild >/dev/null 2>&1 ||
  nova_die "缺 rpmbuild：Fedora 用 dnf install rpm-build / openSUSE 用 zypper in rpmbuild"
pkg-config --exists mpv ||
  nova_die "pkg-config 找不到 mpv：Fedora 用 dnf install mpv-devel / openSUSE 用 zypper in pkgconfig(mpv)"

# 2) Rust + 编译 + key 核对
nova_ensure_rust
nova_build_binary
BIN="$NOVA_BIN"

VERSION=$(nova_version)
TARGET=$(nova_target_id)
RELEASE=$(nova_pkg_release)
RPM_ARCH=$(uname -m)
WORK="$NOVA_PKG_ROOT/.dev/rpm/$TARGET"   # 按目标分开：多目标并行构建互不踩踏
STAGE="$WORK/rootfs"
TOPDIR="$WORK/topdir"
DIST="$NOVA_PKG_ROOT/dist"
MPV_MIN=0.37

# 包名与 libmpv 提供方按发行版分
if [[ -r /etc/os-release ]] && grep -qiE 'suse' /etc/os-release; then
  PKG_NAME=nova-desktop
  MPVDEP="libmpv2 >= $MPV_MIN"          # TW 与 Leap 16 都有独立的 libmpv2 包
else
  PKG_NAME=nova
  MPVDEP="mpv-libs >= $MPV_MIN"         # Fedora 的库子包
fi

rm -rf "$WORK"
mkdir -p "$STAGE" "$DIST" \
  "$TOPDIR/BUILD" "$TOPDIR/BUILDROOT" "$TOPDIR/RPMS" "$TOPDIR/SPECS" \
  "$TOPDIR/SRPMS" "$TOPDIR/SOURCES"

# 3) 装文件（rpm 惯例：许可进 /usr/share/licenses/<包名>/）
nova_stage_base "$STAGE" "$BIN"
LIC="$STAGE/usr/share/licenses/$PKG_NAME"
install -d -m 0755 "$LIC"
install -m 0644 "$NOVA_PKG_ROOT/LICENSE" "$LIC/LICENSE"
install -m 0644 "$NOVA_PKG_ROOT/crates/nova-ui/ui/assets/tmdb-logo.NOTICE" "$LIC/tmdb-logo.NOTICE"
install -m 0644 "$NOVA_PKG_ROOT/crates/nova-ui/ui/assets/tmdb-logo.svg" "$LIC/tmdb-logo.svg"

# 4) 生成 spec 并 rpmbuild
SPEC="$TOPDIR/SPECS/$PKG_NAME.spec"
sed -e "s|@PKGNAME@|$PKG_NAME|g" \
  -e "s|@VERSION@|$VERSION|g" \
  -e "s|@RELEASE@|$RELEASE|g" \
  -e "s|@MPVDEP@|$MPVDEP|g" \
  -e "s|@STAGE@|$STAGE|g" \
  "$SCRIPT_DIR/nova.spec.in" >"$SPEC"

nova_log "rpmbuild -bb（${SPEC}）"
rpmbuild -bb --define "_topdir $TOPDIR" "$SPEC" >/dev/null

RPM=$(find "$TOPDIR/RPMS" -name '*.rpm' -type f | head -n 1)
[[ -n "$RPM" ]] || nova_die "rpmbuild 没有产出 rpm"
OUT="$DIST/$(basename "$RPM")"
rm -f "$OUT" "$OUT.sha256"
mv "$RPM" "$OUT"
nova_sha256 "$OUT"

# 5) 自检：依赖里要有 libmpv 的下限，包内容要含二进制
# （先取完整列表再判断：`| grep -q` 会让 rpm 吃 SIGPIPE）
REQ=$(rpm -qp --requires "$OUT" | tr '\n' ' ')
nova_log "Requires: $REQ"
case "$REQ" in
  *"$MPVDEP"*) ;;
  *) nova_die "依赖里没有 '$MPVDEP'（实际：${REQ}）" ;;
esac
LISTING=$(rpm -ql "$OUT")
case "$LISTING" in
  *"usr/bin/$NOVA_BIN_NAME"*) ;;
  *) nova_die "包里没有 usr/bin/$NOVA_BIN_NAME" ;;
esac
