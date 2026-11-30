#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 发行版原生包（.deb / .rpm / .pkg.tar.zst）共用的步骤，由
# packaging/{deb,rpm,arch}/build.sh source，不单独执行。
#
# 与 packaging/appimage/build.sh 同口径：
#   - NOVA_TMDB_KEY 在任何文件操作 / 编译之前检查（build.sh source 本文件后第一件事）；
#   - key 不回显、不打印长度或前缀、不进 argv，只经环境变量交给 cargo、经文件描述符
#     交给 grep；
#   - 编译固定 `cargo build --release --locked -p nova-app`；
#   - 编译（或复用）后核对二进制里确实含当前 key。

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
# 只去首尾空白，与 Rust 的 `str::trim()` 同口径（`build.rs` 的 `is_valid`、
# `tmdb_key::builtin_tmdb_key` 都会 trim）。中间的空白必须留着：带内部空白的值会被
# build.rs 判成形状不合法而编译失败。结果放在普通（未 export）的 NOVA_KEY 里，
# 后面显式逐条命令传出去，不落进子进程环境。
nova_require_key() {
  local key="${NOVA_TMDB_KEY:-}"
  key="${key#"${key%%[![:space:]]*}"}"
  key="${key%"${key##*[![:space:]]}"}"
  [[ -n "$key" ]] || nova_die "NOVA_TMDB_KEY 未设置：发布包要内置 TMDB key。先导出环境变量再运行，例如：
  export NOVA_TMDB_KEY='<32 位十六进制的 v3 api_key，或 eyJ 开头的 v4 读取令牌>'
  packaging/<deb|rpm|arch>/build.sh
没有 key 就留在开发构建里（设置页会显示 key 输入框）；发布包不接受空值。"
  NOVA_KEY="$key"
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
nova_build_binary() {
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
    [[ -n "${NOVA_KEY:-}" ]] || nova_die "nova_require_key 没跑过"
    nova_log "编译 release 二进制：cargo build --release --locked -p nova-app（CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-<默认 target/>}）"
    # key 只经环境变量交给这次编译；不回显、不留痕到文件。
    (cd "$NOVA_PKG_ROOT" &&
      NOVA_TMDB_KEY="$NOVA_KEY" cargo build --release --locked -p nova-app)
  fi
  [[ -x "$bin" ]] || nova_die "找不到可执行文件 $bin（先跑 cargo build --release -p nova-app）"

  # 无论新编还是复用，二进制里必须含**当前这个** key。
  # key 只经进程替换交给 grep（文件描述符），不进 argv，也不回显。
  if ! grep -qF -f <(printf '%s' "$NOVA_KEY") "$bin"; then
    nova_die "二进制里没有当前的 NOVA_TMDB_KEY：先重新编译（unset NOVA_SKIP_BUILD 再跑一次）。这里不会显示 key。"
  fi
  # key 的使命到此结束：下面打包只用编译好的文件，不再需要它。
  unset NOVA_KEY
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
