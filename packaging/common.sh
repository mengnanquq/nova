#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 发行版原生包（.deb / .rpm / .pkg.tar.zst）共用的步骤，由
# packaging/{deb,rpm,arch}/build.sh source，不单独执行。
#
# 与 packaging/appimage/build.sh 同口径：
#   - key 由各 build.sh 顶部的隔离块在**任何外部命令之前**收进未导出的
#     NOVA_KEY_SAVE（环境里的 NOVA_TMDB_KEY 当场 unset：curl / rustup 安装脚本 /
#     cargo fetch / dpkg / rpmbuild / makepkg 等子进程一个都继承不到）；
#   - key 不回显、不打印长度或前缀、不进 argv，只经环境变量交给编译那一条
#     cargo 命令、经文件描述符交给 grep；
#   - 先无 key `cargo fetch --locked` 拉依赖（联网阶段 key 不在场），随后 key 只
#     交给 `cargo build --release --offline --locked -p nova-app`；
#   - 编译（或复用）后核对二进制里确实含当前 key，核对完立刻销毁 key 变量。

set -euo pipefail

# 本文件在 packaging/ 下 → 仓库根。
NOVA_PKG_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
NOVA_BIN_NAME="nova-desktop"
NOVA_APPIMAGE_DIR="$NOVA_PKG_ROOT/packaging/appimage"

nova_log() { printf '==> %s\n' "$*" >&2; }
nova_warn() { printf '!!  %s\n' "$*" >&2; }
nova_die() { printf 'xx  %s\n' "$*" >&2; exit 1; }

# ---------------------------------------------------------------------------
# 0) TMDB key：必须在所有文件操作 / 编译之前调用
# ---------------------------------------------------------------------------
# key 已经由 build.sh 顶部的隔离块收进**未导出**的 NOVA_KEY_SAVE（环境里的
# NOVA_TMDB_KEY 在任何外部命令之前就被 unset 了），这里只做校验 + 去首尾空白，
# 与 Rust 的 `str::trim()` 同口径（`build.rs` 的 `is_valid`、
# `tmdb_key::builtin_tmdb_key` 都会 trim）。中间的空白必须留着：带内部空白的值会被
# build.rs 判成形状不合法而编译失败。结果仍留在未导出的 NOVA_KEY_SAVE 里，
# 后面显式逐条命令传出去，不落进子进程环境。
nova_require_key() {
  # 先关 xtrace：xtrace 打开时，bash 会把赋值按**展开后的值**回显，碰到 key 的
  # 赋值一律如此；收尾恢复调用方原本的 xtrace 状态。
  local _xtrace=0
  case $- in *x*) _xtrace=1 ;; esac
  set +x
  local key="${NOVA_KEY_SAVE:-}"
  key="${key#"${key%%[![:space:]]*}"}"
  key="${key%"${key##*[![:space:]]}"}"
  [[ -n "$key" ]] || nova_die "NOVA_TMDB_KEY 未设置：发布包要内置 TMDB key。先导出环境变量再运行，例如：
  export NOVA_TMDB_KEY='<32 位十六进制的 v3 api_key，或 eyJ 开头的 v4 读取令牌>'
  packaging/<deb|rpm|arch>/build.sh
没有 key 就留在开发构建里（设置页会显示 key 输入框）；发布包不接受空值。"
  NOVA_KEY_SAVE="$key"
  # 防御：万一上游在哪打开了 allexport，这里把导出属性摘掉（build.sh 顶部已
  # set +a 并保持到脚本结束，这行只是兜底，正常情况下是无操作）。
  export -n NOVA_KEY_SAVE
  if (( _xtrace )); then set -x; fi
}

# ---------------------------------------------------------------------------
# 目标标识：deb 用它拼产物文件名（`…-<目标>.deb`），rpm 用它拼 Release 段
# （见 nova_pkg_release）。同一个 workspace 打出来的 deb 在不同发行版里文件名相同
# （`nova_0.1.0_amd64.deb`），不带目标后缀会互相覆盖，Release 附件只能挂上最后一个
# ——所以必须区分。默认从 /etc/os-release 推，NOVA_PKG_TARGET 可覆盖。
# ---------------------------------------------------------------------------
nova_target_id() {
  if [[ -n "${NOVA_PKG_TARGET:-}" ]]; then
    printf '%s' "$NOVA_PKG_TARGET"
    return 0
  fi
  local ID="" VERSION_ID=""
  if [[ -r /etc/os-release ]]; then
    # shellcheck disable=SC1091
    . /etc/os-release
  fi
  case "${ID:-}" in
    opensuse-tumbleweed) printf 'tumbleweed' ;;
    arch) printf 'arch' ;;
    *) printf '%s%s' "${ID:-unknown}" "${VERSION_ID:+-$VERSION_ID}" ;;
  esac
}

# 包的 release 段：默认 `1`；openSUSE（Tumbleweed / Leap）与 Fedora（43 与
# fedora:latest 两个目标）自动带目标后缀，保证 8 个产物文件名两两不同；
# NOVA_PKG_RELEASE 可覆盖。deb 直接在文件名里带目标，见 nova_target_id。
nova_pkg_release() {
  if [[ -n "${NOVA_PKG_RELEASE:-}" ]]; then
    printf '%s' "$NOVA_PKG_RELEASE"
    return 0
  fi
  local target=""
  if [[ -r /etc/os-release ]]; then
    # shellcheck disable=SC1091
    . /etc/os-release
    case "${ID:-}" in
      opensuse-tumbleweed) target='tumbleweed' ;;
      opensuse-leap) target='leap' ;;
      # Fedora 43 与 fedora:latest 都打 nova-<版本>-1.x86_64.rpm，不加后缀会在
      # release job 的 merge 里互相覆盖，所以带上发行版版本（rawhide 时为空也无妨）。
      fedora*) target="fedora${VERSION_ID:-}" ;;
      *) target='' ;;
    esac
  fi
  # 注意：rpm 的 Release 字段**不允许** '-'（rpmbuild 会报 Illegal char），
  # 目标后缀用 '.'；deb 的目标在文件名里、Arch 不需要后缀。
  if [[ -n "$target" ]]; then
    printf '1.%s' "$target"
  else
    printf '1'
  fi
}

# ---------------------------------------------------------------------------
# 版本号：取 workspace package version（与 release.yml 同一段 awk）
# ---------------------------------------------------------------------------
nova_version() {
  local v
  v="$(awk -F'"' '/^\[workspace\.package\]$/{f=1} f && /^version = /{print $2; exit}' \
    "$NOVA_PKG_ROOT/Cargo.toml")"
  [[ -n "$v" ]] || nova_die "读不到 Cargo.toml 的 workspace.package.version"
  printf '%s' "$v"
}

# ---------------------------------------------------------------------------
# Rust：rustup 装 stable（与 CI 的 dtolnay/rust-toolchain@stable 同口径），
# 不用发行版自带的 rustc（太老，且 rust-toolchain.toml 会把 cargo 指回 rustup）。
# 本函数会跑 curl / sh（rustup 安装脚本）/ cargo --version 等**联网或外部**命令：
# key 已在 build.sh 顶部收掉，这些子进程继承的环境里没有 NOVA_TMDB_KEY。
# ---------------------------------------------------------------------------
nova_ensure_rust() {
  export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
  if ! command -v cargo >/dev/null 2>&1; then
    if command -v rustup >/dev/null 2>&1; then
      rustup toolchain install stable --profile minimal >/dev/null ||
        nova_die "rustup 装 stable 失败"
    elif command -v curl >/dev/null 2>&1; then
      # 与 CI（dtolnay/rust-toolchain@stable）同口径：现场装 rustup + stable
      # minimal，不用发行版自带的 rustc。不回显任何环境信息。
      nova_log "装 rustup（stable, minimal profile）"
      curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
        | sh -s -- -y --profile minimal --default-toolchain stable --no-modify-path \
        >/dev/null
      export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
    else
      nova_die "没有 cargo / rustup，也没有 curl 可以下 rustup：先装 rustup（https://rustup.rs）"
    fi
  fi
  command -v cargo >/dev/null 2>&1 || nova_die "rustup 装完仍找不到 cargo"
  nova_log "cargo: $(cargo --version)"
}

# ---------------------------------------------------------------------------
# 编译 + key 核对
# ---------------------------------------------------------------------------
# 跑完把路径放在全局 NOVA_BIN 里（不用 stdout 返回：函数里还有 cargo 的输出）。
# key 的完整生命周期都在本函数内：无 key fetch → key 只给 build 那一条命令 →
# 匿名 FD 核对 → unset 销毁。全程关 xtrace（bash -x 会把赋值按展开后的值回显），
# 结束前恢复调用方原本的 xtrace 状态。
nova_build_binary() {
  local _xtrace=0
  case $- in *x*) _xtrace=1 ;; esac
  set +x

  # 二进制位置跟随 CARGO_TARGET_DIR（相对路径按 cargo 的口径相对仓库根）。
  local target_dir="${CARGO_TARGET_DIR:-$NOVA_PKG_ROOT/target}"
  case "$target_dir" in
    /*) ;;
    *) target_dir="$NOVA_PKG_ROOT/$target_dir" ;;
  esac
  local bin="$target_dir/release/$NOVA_BIN_NAME"
  if [[ "${NOVA_SKIP_BUILD:-0}" == "1" ]]; then
    nova_warn "跳过编译（NOVA_SKIP_BUILD=1）"
  else
    [[ -n "${NOVA_KEY_SAVE:-}" ]] || nova_die "nova_require_key 没跑过"
    # 先**无 key**拉依赖：cargo fetch 会联网（传输层可能把整个环境透出去），
    # key 绝不在场；之后的编译走 --offline，不再有任何带 key 的网络命令。
    (cd "$NOVA_PKG_ROOT" && cargo fetch --locked)
    nova_log "编译 release 二进制：cargo build --release --offline --locked -p nova-app（CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-<默认 target/>}）"
    # key 只经环境变量交给这一次编译；不进 argv、不落文件、不回显
    # （本函数已关 xtrace）。
    (cd "$NOVA_PKG_ROOT" &&
      NOVA_TMDB_KEY="$NOVA_KEY_SAVE" cargo build --release --offline --locked -p nova-app)
  fi
  [[ -x "$bin" ]] || nova_die "找不到可执行文件 ${bin}（先跑 cargo build --release -p nova-app）"

  # 无论新编还是复用，二进制里必须含**当前这个** key。
  # 核对走匿名 FD（进程替换）：key 字节只经文件描述符进 grep，不进 argv、
  # 不落文件、不回显。
  if ! grep -qF -f <(printf '%s' "$NOVA_KEY_SAVE") "$bin"; then
    nova_die "二进制里没有当前的 NOVA_TMDB_KEY：先重新编译（unset NOVA_SKIP_BUILD 再跑一次）。这里不会显示 key。"
  fi
  # key 的使命到此结束：下面打包只用编译好的文件，不再需要它——立刻销毁，
  # 之后 dpkg-shlibdeps / rpmbuild / makepkg 等所有子进程都与 key 无关。
  unset -v NOVA_KEY_SAVE

  if (( _xtrace )); then set -x; fi
  NOVA_BIN="$bin"
}

# ---------------------------------------------------------------------------
# 安装路径（所有发行版一致）：desktop 文件与图标复用 packaging/appimage/ 下的资源
# ---------------------------------------------------------------------------
#   /usr/bin/nova-desktop
#   /usr/share/applications/nova.desktop
#   /usr/share/icons/hicolor/{scalable,256x256}/apps/nova.{svg,png}
# 许可文件的落点按发行版惯例由各 build.sh 自己装。
nova_stage_base() {
  local stage="$1" bin="$2"
  install -d -m 0755 \
    "$stage/usr/bin" \
    "$stage/usr/share/applications" \
    "$stage/usr/share/icons/hicolor/scalable/apps" \
    "$stage/usr/share/icons/hicolor/256x256/apps"
  install -m 0755 "$bin" "$stage/usr/bin/$NOVA_BIN_NAME"
  install -m 0644 "$NOVA_APPIMAGE_DIR/nova.desktop" \
    "$stage/usr/share/applications/nova.desktop"
  install -m 0644 "$NOVA_APPIMAGE_DIR/nova.svg" \
    "$stage/usr/share/icons/hicolor/scalable/apps/nova.svg"
  install -m 0644 "$NOVA_APPIMAGE_DIR/nova.png" \
    "$stage/usr/share/icons/hicolor/256x256/apps/nova.png"
}

# ---------------------------------------------------------------------------
# sha256：包旁边写一份 <文件名>.sha256（release artifact 只传包和 .sha256）
# ---------------------------------------------------------------------------
nova_sha256() {
  local file="$1" base hash size
  base="$(basename -- "$file")"
  hash="$(sha256sum "$file" | awk '{print $1}')"
  printf '%s  %s\n' "$hash" "$base" >"$file.sha256"
  size="$(stat -c %s "$file")"
  nova_log "$(basename -- "$file")  $size 字节  sha256=$hash"
}
