#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 打一个 Debian/Ubuntu 原生 .deb：dist/nova_<版本>_<deb架构>.deb
#
# 选型（理由见 docs/packaging-distro.md）：**dpkg-deb + 手写 control + dpkg-shlibdeps**，
# 不用 cargo-deb —— 后者要先 `cargo install` 编译一个 cargo 子命令（release 流程不缓存
# target，每次都得现编），而 dpkg-dev 是发行版自带的原生工具，`dpkg-shlibdeps` 能直接
# 按构建机上装好的 shlibs 生成准确的 libc / libmpv 版本约束。
#
# 用法：
#   packaging/deb/build.sh                       # 编译 + 打包（需要 NOVA_TMDB_KEY）
#   NOVA_SKIP_BUILD=1 packaging/deb/build.sh      # 复用 target/release/nova-desktop
#
# 系统依赖（apt）需要事先装好，缺了脚本会在编译/打包前报错并打印安装行：
#   apt-get install -y --no-install-recommends git curl ca-certificates \
#     build-essential pkg-config dpkg-dev libmpv-dev libclang-dev \
#     libdbus-1-dev libfontconfig1-dev libxkbcommon-dev libwayland-dev

set -euo pipefail

# ── 0) key 隔离：先于一切外部命令（含下方路径解析里的 dirname）─────────────
# 调用方（release workflow、本地 shell）通常以 `export NOVA_TMDB_KEY=…` 提供
# key；不收掉的话，这个 export 会继承给随后**每一条**外部命令：curl（下
# rustup）、sh（rustup 安装脚本）、cargo fetch、dpkg-shlibdeps、sed/awk……。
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
command -v dpkg-shlibdeps >/dev/null 2>&1 ||
  nova_die "缺 dpkg-shlibdeps：apt-get install -y dpkg-dev"
pkg-config --exists mpv ||
  nova_die "pkg-config 找不到 mpv：apt-get install -y libmpv-dev"

# 2) Rust + 编译 + key 核对
nova_ensure_rust
nova_build_binary
BIN="$NOVA_BIN"

VERSION=$(nova_version)
TARGET=$(nova_target_id)
DEB_ARCH=$(dpkg --print-architecture)
WORK="$NOVA_PKG_ROOT/.dev/deb/$TARGET"   # 按目标分开：多目标并行构建互不踩踏
STAGE="$WORK/rootfs"
DIST="$NOVA_PKG_ROOT/dist"
PKG_NAME=nova
MPV_MIN=0.37

rm -rf "$WORK"
mkdir -p "$STAGE/DEBIAN" "$DIST"

# 3) 装文件（安装路径见 docs/packaging-distro.md）
nova_stage_base "$STAGE" "$BIN"

# Debian 惯例：许可与说明放 /usr/share/doc/<pkg>/。
#  - copyright 用 Debian 机器可读格式；GPL-3 正文引 /usr/share/common-licenses/GPL-3；
#  - TMDB logo 相关文件不在 GPL 覆盖范围内，NOTICE 必须随包。
DOC="$STAGE/usr/share/doc/$PKG_NAME"
install -d -m 0755 "$DOC"
cat >"$DOC/copyright" <<EOF
Format: https://www.debian.org/doc/policy-manual/appendix-c.html
Upstream-Name: Nova
Source: https://github.com/mengnanquq/nova

Files: *
Copyright: 2026 Nova contributors
License: GPL-3.0-or-later
 On Debian systems, the full text of the GNU General Public License
 version 3 can be found in /usr/share/common-licenses/GPL-3.
 .
 Files under crates/nova-ui/ui/assets/tmdb-logo.* are (c) TMDB and are
 not covered by the license above; see tmdb-logo.NOTICE in this
 directory for the terms of use.
EOF
install -m 0644 "$NOVA_PKG_ROOT/LICENSE" "$DOC/LICENSE"
install -m 0644 "$NOVA_PKG_ROOT/crates/nova-ui/ui/assets/tmdb-logo.NOTICE" "$DOC/tmdb-logo.NOTICE"
install -m 0644 "$NOVA_PKG_ROOT/crates/nova-ui/ui/assets/tmdb-logo.svg" "$DOC/tmdb-logo.svg"

# 4) 依赖：dpkg-shlibdeps 按本机（=目标发行版）装好的 shlibs 生成
#    它要求 cwd 下有 debian/control（用一份最小 control 即可），输出 `shlibs:Depends=…`。
#    之后再把 libmpv 的约束改写成项目真正支持的下限 0.37：dpkg-shlibdeps 给的是
#    shlibs 文件里写的版本（实测 `libmpv2 (>= 0.4.0)`），不表达 mpv 选项的最低要求。
mkdir -p "$WORK/debian"
cat >"$WORK/debian/control" <<'EOF'
Source: nova
Section: misc
Priority: optional
Maintainer: Nova contributors <nova@example.invalid>

Package: nova
Architecture: amd64
Description: Nova desktop media center
 Open-source cross-platform desktop media center (mpv-based).
EOF
SHLIBS_DEPS=$(
  cd "$WORK" &&
    dpkg-shlibdeps -O -e "$STAGE/usr/bin/$NOVA_BIN_NAME" |
    sed -n 's/^shlibs:Depends=//p'
)
[[ -n "$SHLIBS_DEPS" ]] || nova_die "dpkg-shlibdeps 没有产出 shlibs:Depends"

# 逗号分隔重拼；libmpv 那一项钉到最低支持版本。
DEPENDS=""
IFS=',' read -ra _deps <<<"$SHLIBS_DEPS"
for _d in "${_deps[@]}"; do
  _d="${_d#"${_d%%[![:space:]]*}"}"
  case "$_d" in
    libmpv2*) _d="libmpv2 (>= $MPV_MIN)" ;;
  esac
  [[ -z "$DEPENDS" ]] || DEPENDS+=", "
  DEPENDS+="$_d"
done
case "$DEPENDS" in
  *"libmpv2 (>= $MPV_MIN)"*) ;;
  *) nova_die "依赖里没有 libmpv2 (>= $MPV_MIN)：二进制没有链接 libmpv？（得到：${DEPENDS}）" ;;
esac

INSTALLED_SIZE=$(du -ks "$STAGE/usr" | awk '{print $1}')
cat >"$STAGE/DEBIAN/control" <<EOF
Package: $PKG_NAME
Version: $VERSION
Architecture: $DEB_ARCH
Maintainer: Nova contributors <nova@example.invalid>
Section: misc
Priority: optional
Installed-Size: $INSTALLED_SIZE
Depends: $DEPENDS
Homepage: https://github.com/mengnanquq/nova
Description: Nova desktop media center
 Open-source cross-platform desktop media center with SQLite cache,
 scrapers and an mpv-based playback engine.
EOF

# 5) 打包 + sha256（文件名带目标标识，避免不同发行版的同名包互相覆盖）
OUT="$DIST/${PKG_NAME}_${VERSION}_${DEB_ARCH}-${TARGET}.deb"
rm -f "$OUT" "$OUT.sha256"
nova_log "打包：$OUT"
dpkg-deb --build --root-owner-group "$STAGE" "$OUT" >/dev/null
nova_sha256 "$OUT"

# 依赖与包内容自检（先取完整列表再 grep：`| grep -q` 会让 dpkg-deb 吃 SIGPIPE）
nova_log "Depends: $(dpkg-deb -f "$OUT" Depends)"
LISTING=$(dpkg-deb -c "$OUT")
case "$LISTING" in
  *"usr/bin/$NOVA_BIN_NAME"*) ;;
  *) nova_die "包里没有 usr/bin/$NOVA_BIN_NAME" ;;
esac
