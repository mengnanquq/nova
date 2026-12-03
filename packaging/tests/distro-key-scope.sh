#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 红/绿回归：distro 包脚本（deb / rpm / arch）的 NOVA_TMDB_KEY 作用域隔离。
#
# 背景：调用方常以 `export NOVA_TMDB_KEY=…` 提供 key。build.sh 必须在任何外部
# 命令之前把它收进不可导出的临时变量并 unset 掉环境里的 NOVA_TMDB_KEY——否则
# 下载（curl / rustup 安装脚本 / cargo fetch）、解压、以及 dpkg / rpmbuild /
# makepkg / sed / awk 等所有子进程都会继承到它；key 只应出现在编译那一条
# `cargo build --release --offline --locked` 命令上，核对（匿名 FD）完即销毁。
#
# 本测试**不读真实 key、不编译、不跑 Docker、不碰仓库的 target/ 与 dist/**：
#   - key 是本测试生成的哨兵值，只存在于本进程与私有临时目录里；
#   - 所有外部命令都是替身（同一个记录器 + 符号链接），只记录「见没见到
#     key」（true/false）、子命令名与「是不是哨兵」（布尔），绝不记录值；
#   - 仓库脚本被复制进私有临时目录的假仓库里运行，.dev/ 与 dist/ 都落在
#     临时目录，CARGO_TARGET_DIR 也指进临时目录；
#   - grep 替身只做记录后转发系统真 grep（绝对路径），其余替身按名分发。
#
# 红/绿矩阵：
#   绿：带哨兵 key 正常打包——deb / rpm / arch 全流程出包；断言
#       keyenv=true 全场只出现在 cargo build 那一条、fetch 先于 build；
#   绿：冷启动（PATH 里没有 cargo / rustup，走 curl | sh 装 rustup 的分支），
#       curl 与 sh 都见不到 key；
#   绿：NOVA_SKIP_BUILD=1 复用二进制——没有任何 cargo 调用，所有子进程都
#       见不到 key（隔离同样生效）；
#   绿：调用方预 export 了同名杂值变量（NOVA_KEY_SAVE / NOVA_KEY）时被收块
#       unset，cargo build 拿到的仍是哨兵本身；
#   绿：xtrace + allexport（bash -x / SHELLOPTS=allexport）下全流程通过，
#       且替身记录与 xtrace 输出里都搜不到哨兵值；
#   红：缺 key 必须在任何外部命令之前失败（替身记录为空）；NOVA_SKIP_BUILD=1
#       复用不含当前 key 的二进制必须在打包前失败。
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
REPO_ROOT=$(cd -- "$SCRIPT_DIR/../.." && pwd)

SENTINEL=d15ea5edc0ffee00deadbeefcafebabe
JUNK_SAVE=JUNK_nova_keysave_must_never_leak
JUNK_KEY=JUNK_nova_key_must_never_leak
VERSION=$(awk -F'"' '/^\[workspace\.package\]$/{f=1} f && /^version = /{print $2; exit}' \
  "$REPO_ROOT/Cargo.toml")
[[ -n "$VERSION" ]] || { printf 'FAIL: 读不到 Cargo.toml 的 workspace.package.version\n' >&2; exit 1; }

TMP=$(mktemp -d)
trap 'rm -rf -- "$TMP"' EXIT
LOGDIR="$TMP/logs"
mkdir -p "$LOGDIR"
REAL_GREP=$(command -v grep)

PASS=0
ok() { printf 'ok    %s\n' "$*"; PASS=$((PASS + 1)); }
die() { printf 'FAIL  %s\n' "$*" >&2; exit 1; }

# ---------------------------------------------------------------------------
# 替身记录器：一个文件 + 一堆按命令名命名的符号链接。
# 只追加「<命令> keyenv=true|false …」到 $NOVA_SCOPE_LOG，绝不记录 key 的值；
# 行为上按替身名分发（造假二进制、造假包、转发真 grep 等）。
# ---------------------------------------------------------------------------
make_stubs() {
  local bin="$1"
  mkdir -p "$bin"
  # 冷启动场景 PATH 只有替身目录，shebang 用绝对 bash（/usr/bin/env 在那下找不到）。
  cat >"$bin/.nova-stub-recorder" <<'REC'
#!NOVA_STUB_BASH
# 替身记录器：只记录「见没见到 key」（true/false）与子命令名，绝不记录值。
name="${0##*/}"
args=("$@")
present=false
[[ -n "${NOVA_TMDB_KEY+x}" ]] && present=true
line="$name keyenv=$present"
match=""
case "$name" in
  cargo)
    line="$line subcmd=${1:-<none>}"
    if [[ "${1:-}" == build ]]; then
      if [[ -n "${NOVA_TMDB_KEY:-}" && "${NOVA_TMDB_KEY:-}" == "${NOVA_SCOPE_SENTINEL:-}" ]]; then
        match=true
      else
        match=false
      fi
    fi
    ;;
  grep)
    # 模式经 -f <文件>（正常路径是匿名 FD）进来，读出后与哨兵比对，只记布尔。
    # 带 -f 时用纯 bash 完成 -qF 语义的包含判定（decide 后先记日志再退出）；
    # 否则走底部的真 grep 转发。不能先读模式再把原 FD 转发给真 grep——
    # 匿名管道会被读空，真 grep 只能拿到空模式。
    patfile=""
    rest=()
    i=0
    while ((i < ${#args[@]})); do
      if [[ "${args[$i]}" == -f ]]; then
        patfile="${args[$((i + 1))]}"
        i=$((i + 2))
        continue
      fi
      rest+=("${args[$i]}")
      i=$((i + 1))
    done
    if [[ -n "$patfile" && -r "$patfile" ]]; then
      # 注意：$(< file) 的特殊形式不能掺其它重定向/`||`，否则退化成空命令。
      pat="$(<"$patfile")"
      if [[ -n "$pat" && "$pat" == "${NOVA_SCOPE_SENTINEL:-}" ]]; then
        match=true
      else
        match=false
      fi
      target="${rest[${#rest[@]} - 1]}"
      if [[ -n "$pat" && -f "$target" && "$(<"$target")" == *"$pat"* ]]; then
        grep_status=0
      else
        grep_status=1
      fi
    fi
    ;;
esac
[[ -n "$match" ]] && line="$line keymatch=$match"
printf '%s\n' "$line" >>"${NOVA_SCOPE_LOG:?NOVA_SCOPE_LOG 未设置}"
[[ -n "${grep_status+x}" ]] && exit "$grep_status"

case "$name" in
  grep)
    # 转发系统真 grep：其余各处 grep 行为照旧。
    exec "${NOVA_SCOPE_REAL_GREP:?}" "$@"
    ;;
  sh)
    # 模拟 rustup 安装脚本装完后的产物：把 cargo 替身落到 CARGO_HOME/bin。
    if [[ -n "${CARGO_HOME:-}" ]]; then
      selfdir="${0%/*}"
      [[ "$selfdir" == "$0" ]] && selfdir=.
      mkdir -p -- "$CARGO_HOME/bin"
      ln -sf "$selfdir/.nova-stub-recorder" "$CARGO_HOME/bin/cargo"
      chmod 0755 "$CARGO_HOME/bin/cargo"
    fi
    exit 0
    ;;
  curl | rustup | pkg-config)
    exit 0
    ;;
  cargo)
    case "${1:-}" in
      --version) printf 'cargo 9.9.9-nova-stub\n' ;;
      fetch) : ;;
      build)
        # 造「编译产物」：文本假二进制，内容含哨兵（模拟内置 key 的成品）。
        td="${CARGO_TARGET_DIR:?}"
        mkdir -p -- "$td/release"
        {
          printf 'stub nova-desktop binary (distro-key-scope test)\n'
          printf '%s\n' "${NOVA_SCOPE_SENTINEL:?}"
        } >"$td/release/nova-desktop"
        chmod 0755 "$td/release/nova-desktop"
        ;;
    esac
    exit 0
    ;;
  dpkg)
    case "${1:-}" in
      --print-architecture) printf 'amd64\n' ;;
    esac
    exit 0
    ;;
  dpkg-shlibdeps)
    printf 'shlibs:Depends=libc6 (>= 2.31), libdbus-1-3, libmpv2 (>= 0.40.0)\n'
    exit 0
    ;;
  dpkg-deb)
    case "${1:-}" in
      --build) : >"${args[${#args[@]} - 1]}" ;;
      -f) printf 'Depends: libc6 (>= 2.31), libmpv2 (>= 0.37)\n' ;;
      -c)
        printf '%s\n' \
          'drwxr-xr-x root/root 0 2026-01-01 00:00 ./usr/' \
          'drwxr-xr-x root/root 0 2026-01-01 00:00 ./usr/bin/' \
          '-rwxr-xr-x root/root 0 2026-01-01 00:00 ./usr/bin/nova-desktop'
        ;;
    esac
    exit 0
    ;;
  rpmbuild)
    # rpmbuild -bb --define "_topdir DIR" SPEC：build.sh 把 _topdir 与值作为
    # **一个** --define 参数传（rpmbuild 的口径），所以两种形态都要接。
    td=""
    i=0
    while ((i < ${#args[@]})); do
      case "${args[$i]}" in
        _topdir)
          td="${args[$((i + 1))]}"; i=$((i + 2)); continue ;;
        _topdir\ *)
          td="${args[$i]#_topdir }"; i=$((i + 1)); continue ;;
      esac
      i=$((i + 1))
    done
    mkdir -p -- "$td/RPMS/x86_64"
    printf 'stub rpm package (distro-key-scope test)\n' \
      >"$td/RPMS/x86_64/nova-$VERSION_STUB-1.nova-stub.x86_64.rpm"
    exit 0
    ;;
  rpm)
    case "${1:-}" in
      -qp)
        printf '%s\n' 'libmpv.so.2()(64bit)' 'libc.so.6()(64bit)' \
          'mpv-libs >= 0.37' 'libmpv2 >= 0.37'
        ;;
      -ql)
        printf '%s\n' '/usr/bin/nova-desktop' '/usr/share/applications/nova.desktop'
        ;;
    esac
    exit 0
    ;;
  pacman)
    case "${1:-}" in
      -Qpi)
        printf '%s\n' 'Name            : nova' 'Version         : '"$VERSION_STUB"'-1.nova-stub' \
          'Depends On      : glibc gcc-libs mpv>=0.37 dbus fontconfig libxkbcommon wayland'
        ;;
      -Qpl)
        printf '%s\n' 'usr/' 'usr/bin/' 'usr/bin/nova-desktop'
        ;;
    esac
    exit 0
    ;;
  makepkg)
    # cwd 即 BUILDDIR；造一个能命中 `nova-[0-9]*.pkg.tar.*` 的伪包文件。
    printf 'stub pkg package (distro-key-scope test)\n' >"nova-$VERSION_STUB-1-x86_64.pkg.tar.zst"
    exit 0
    ;;
  su)
    # root 跑 arch 场景时的兜底：从命令串里抠出 BUILDDIR 再造伪包文件。
    cmd="${args[${#args[@]} - 1]:-}"
    dir=""
    [[ "$cmd" =~ cd\ .\'([^\']+)\' ]] && dir="${BASH_REMATCH[1]}"
    [[ -n "$dir" ]] &&
      printf 'stub pkg package (distro-key-scope test)\n' >"$dir/nova-$VERSION_STUB-1-x86_64.pkg.tar.zst"
    exit 0
    ;;
esac
exit 0
REC
  # 冷启动场景的 PATH 只有替身目录，shebang 必须用绝对 bash（/usr/bin/env 在
  # 那种 PATH 下找不到 bash）。
  sed -i "1s|.*|#!$(command -v bash)|" "$bin/.nova-stub-recorder"
  chmod +x "$bin/.nova-stub-recorder"
  local cmd
  for cmd in curl sh cargo rustup grep pkg-config dpkg dpkg-shlibdeps dpkg-deb rpmbuild rpm pacman makepkg su; do
    ln -s .nova-stub-recorder "$bin/$cmd"
  done
}

# 假仓库：只拷贝 build.sh 需要的仓库文件，.dev/ 与 dist/ 全落在里面。
make_fake_repo() {
  local root="$1"
  mkdir -p "$root/packaging/deb" "$root/packaging/rpm" "$root/packaging/arch" \
    "$root/packaging/appimage" "$root/crates/nova-ui/ui/assets"
  cp "$REPO_ROOT/Cargo.toml" "$root/Cargo.toml"
  cp "$REPO_ROOT/LICENSE" "$root/LICENSE"
  cp "$REPO_ROOT/crates/nova-ui/ui/assets/tmdb-logo.NOTICE" \
    "$REPO_ROOT/crates/nova-ui/ui/assets/tmdb-logo.svg" \
    "$root/crates/nova-ui/ui/assets/"
  cp "$REPO_ROOT/packaging/common.sh" "$root/packaging/common.sh"
  cp "$REPO_ROOT/packaging/deb/build.sh" "$root/packaging/deb/build.sh"
  cp "$REPO_ROOT/packaging/rpm/build.sh" "$root/packaging/rpm/build.sh"
  cp "$REPO_ROOT/packaging/rpm/nova.spec.in" "$root/packaging/rpm/nova.spec.in"
  cp "$REPO_ROOT/packaging/arch/build.sh" "$root/packaging/arch/build.sh"
  cp "$REPO_ROOT/packaging/arch/PKGBUILD.in" "$root/packaging/arch/PKGBUILD.in"
  cp "$REPO_ROOT/packaging/appimage/nova.desktop" \
    "$REPO_ROOT/packaging/appimage/nova.svg" \
    "$REPO_ROOT/packaging/appimage/nova.png" \
    "$root/packaging/appimage/"
}

STUBS="$TMP/stubs"
STUBS_COLD="$TMP/stubs-cold"
make_stubs "$STUBS"
make_stubs "$STUBS_COLD"
rm -f "$STUBS_COLD/cargo" "$STUBS_COLD/rustup"
# 冷启动场景的 PATH 只有替身目录：补上 source common.sh / sh 替身需要的少数
# 真实工具（绝对路径符号链接），其余全部由内建与替身包办。
_tool=''
for _tool in dirname mkdir ln chmod; do
  ln -s "$(command -v "$_tool")" "$STUBS_COLD/$_tool"
done
# 冷启动场景的 cargo 替身不预先放好：由 sh 替身（模拟 rustup 安装脚本）在
# 「装完」后落到 CARGO_HOME/bin，和真实时序一致。
mkdir -p "$TMP/cargo-home-cold/bin"

# run_flavor <标签> <deb|rpm|arch> <假仓库根> [--xtrace] [env 赋值/-u …]
# 跑完把退出码放在 $rc 里；stdout/stderr 落到 $LOGDIR/<标签>.{out,err}。
run_flavor() {
  local tag="$1" flavor="$2" root="$3"
  shift 3
  local launcher
  launcher=(bash)
  if [[ "${1:-}" == --xtrace ]]; then
    launcher=(bash -x)
    shift
  fi
  # 拆开 env 的 -u 旗标与赋值：env 要求旗标先于一切赋值。
  local -a envflags=() envpairs=()
  while (($#)); do
    case "$1" in
      -u) envflags+=("-u" "$2"); shift 2 ;;
      *) envpairs+=("$1"); shift ;;
    esac
  done
  rc=0
  env "${envflags[@]}" "${envpairs[@]}" \
    NOVA_SCOPE_LOG="$LOGDIR/$tag.log" \
    NOVA_SCOPE_SENTINEL="$SENTINEL" \
    NOVA_SCOPE_REAL_GREP="$REAL_GREP" \
    NOVA_PKG_TARGET=novatest \
    NOVA_PKG_RELEASE=1.novatest \
    VERSION_STUB="$VERSION" \
    "${launcher[@]}" "$root/packaging/$flavor/build.sh" \
    >"$LOGDIR/$tag.out" 2>"$LOGDIR/$tag.err" || rc=$?
}

assert_rc() {
  local want="$1" got="$2" tag="$3"
  [[ "$got" == "$want" ]] ||
    { cat "$LOGDIR/$tag.err" >&2; die "${tag}：退出码期望 ${want}，实际 $got"; }
}

# 断言替身记录里某形态恰好出现 $2 次。
assert_log_count() {
  local tag="$1" want="$2" pat="$3" got
  got=$("$REAL_GREP" -c -- "$pat" "$LOGDIR/$tag.log" || true)
  [[ "$got" == "$want" ]] ||
    die "${tag}：替身记录里 '$pat' 期望 $want 次，实际 ${got}（记录：
$(cat "$LOGDIR/$tag.log")）"
}

# 断言哨兵值（或其它字符串）不出现在替身记录 / 输出 / 指定文件树里。
# （--exclude=nova-desktop：staging 区里安装好的二进制本来就内置 key，那是
# 设计行为；要防的是 key 落进记录、日志、control / spec / PKGBUILD 等文本。）
assert_absent() {
  local tag="$1" needle="$2"
  shift 2
  local f
  for f in "$@"; do
    if [[ -e "$f" ]] && "$REAL_GREP" -rFq --exclude=nova-desktop -- "$needle" "$f" 2>/dev/null; then
      die "${tag}：$f 里出现了『${needle}』（key 泄漏面没关干净）"
    fi
  done
}

assert_dist_file() {
  local tag="$1" root="$2" glob="$3" msg="$4" got
  got=$(find "$root/dist" -maxdepth 1 -name "$glob" -type f | head -n 1)
  [[ -n "$got" ]] || { cat "$LOGDIR/$tag.err" >&2; die "${tag}：${msg}（dist/ 里没有 ${glob}）"; }
  [[ -f "$got.sha256" ]] || die "${tag}：$msg 缺少随包的 $got.sha256"
}

# 断言 fetch 记录先于 build 记录（先无 key 拉依赖，随后才带 key 编译）。
assert_fetch_before_build() {
  local tag="$1" fline bline
  fline=$("$REAL_GREP" -n 'subcmd=fetch' "$LOGDIR/$tag.log" | head -n 1 | cut -d: -f1)
  bline=$("$REAL_GREP" -n 'subcmd=build' "$LOGDIR/$tag.log" | head -n 1 | cut -d: -f1)
  [[ -n "$fline" && -n "$bline" && "$fline" -lt "$bline" ]] ||
    die "${tag}：cargo fetch 必须先于 cargo build（fetch=$fline build=${bline}）"
}

# ---------------------------------------------------------------------------
# 绿 1：deb 全流程。export 注入哨兵 key（正是泄漏场景本身），断言全场只有
# cargo build 见到 key，且其余替身（下载/解压/打包工具）都见不到。
# ---------------------------------------------------------------------------
TAG=deb-green
ROOT="$TMP/repo-$TAG"
make_fake_repo "$ROOT"
run_flavor "$TAG" deb "$ROOT" \
  PATH="$STUBS:$PATH" \
  CARGO_HOME="$TMP/cargo-home" \
  CARGO_TARGET_DIR="$TMP/target-$TAG" \
  NOVA_TMDB_KEY="$SENTINEL"
assert_rc 0 "$rc" "$TAG"
assert_log_count "$TAG" 1 'cargo keyenv=true subcmd=build keymatch=true'
assert_log_count "$TAG" 1 'cargo keyenv=false subcmd=--version'
assert_log_count "$TAG" 1 'cargo keyenv=false subcmd=fetch'
assert_log_count "$TAG" 1 'keyenv=true'
assert_log_count "$TAG" 1 'grep keyenv=false keymatch=true'
assert_log_count "$TAG" 1 'pkg-config keyenv=false'
assert_log_count "$TAG" 1 '^dpkg keyenv=false'
assert_log_count "$TAG" 1 'dpkg-shlibdeps keyenv=false'
assert_log_count "$TAG" 3 'dpkg-deb keyenv=false'
assert_fetch_before_build "$TAG"
assert_dist_file "$TAG" "$ROOT" "nova_${VERSION}_amd64-novatest.deb" "应产出 .deb + .sha256"
"$REAL_GREP" -q 'libmpv2 (>= 0.37)' "$LOGDIR/$TAG.err" ||
  die "${TAG}：stderr 里没有 libmpv2 (>= 0.37)（dpkg-shlibdeps 依赖改写没跑）"
assert_absent "$TAG" "$SENTINEL" "$LOGDIR/$TAG.log" "$LOGDIR/$TAG.out" "$LOGDIR/$TAG.err" "$ROOT/.dev"
ok "${TAG}：deb 全流程出包，keyenv=true 只在 cargo build；记录/输出/.dev 无哨兵"

# ---------------------------------------------------------------------------
# 绿 2：冷启动。PATH 里没有 cargo / rustup（也不给系统真 cargo 可乘之机：
# PATH 只留替身目录），走 curl | sh 装 rustup 的分支：下载与安装脚本这两个
# 子进程都绝不能见到 key。ensure_rust 只依赖内建与这四个替身，可以在纯替身
# PATH 下直接调。
# ---------------------------------------------------------------------------
TAG=green-cold-rustup
ROOT="$TMP/repo-$TAG"
make_fake_repo "$ROOT"
: >"$LOGDIR/$TAG.log"
cold_status=0
(
  export PATH="$STUBS_COLD"
  export CARGO_HOME="$TMP/cargo-home-cold"
  export NOVA_SCOPE_LOG="$LOGDIR/$TAG.log" \
    NOVA_SCOPE_SENTINEL="$SENTINEL" \
    NOVA_SCOPE_REAL_GREP="$REAL_GREP"
  export NOVA_TMDB_KEY="$SENTINEL"
  # 复刻 build.sh 顶部的收块（全内建序列），再在无 cargo / rustup 的 PATH 下
  # 调 nova_ensure_rust。
  set +x
  set +a
  unset -v NOVA_KEY_SAVE NOVA_KEY
  NOVA_KEY_SAVE="${NOVA_TMDB_KEY:-}"
  unset -v NOVA_TMDB_KEY
  # shellcheck disable=SC1091
  . "$ROOT/packaging/common.sh"
  nova_ensure_rust
) || cold_status=$?
[[ $cold_status == 0 ]] ||
  { cat "$LOGDIR/$TAG.err" >&2; die "${TAG}：nova_ensure_rust 冷启动应成功，退出码 $cold_status"; }
assert_log_count "$TAG" 1 'curl keyenv=false'
assert_log_count "$TAG" 1 'sh keyenv=false'
assert_log_count "$TAG" 0 'rustup'
assert_log_count "$TAG" 1 'cargo keyenv=false subcmd=--version'
assert_log_count "$TAG" 0 'keyenv=true'
assert_absent "$TAG" "$SENTINEL" "$LOGDIR/$TAG.log"
ok "${TAG}：curl | sh 装 rustup 的分支不带 key"

# ---------------------------------------------------------------------------
# 绿 3：NOVA_SKIP_BUILD=1 复用二进制。整条路径没有任何 cargo 调用，所有子
# 进程（连 grep 除外）都见不到 key——隔离对复用路径同样生效。
# ---------------------------------------------------------------------------
TAG=green-skip-build
ROOT="$TMP/repo-$TAG"
make_fake_repo "$ROOT"
mkdir -p "$TMP/target-$TAG/release"
{
  printf 'stub nova-desktop binary (distro-key-scope test)\n'
  printf '%s\n' "$SENTINEL"
} >"$TMP/target-$TAG/release/nova-desktop"
chmod 0755 "$TMP/target-$TAG/release/nova-desktop"
run_flavor "$TAG" deb "$ROOT" \
  PATH="$STUBS:$PATH" \
  CARGO_HOME="$TMP/cargo-home" \
  CARGO_TARGET_DIR="$TMP/target-$TAG" \
  NOVA_SKIP_BUILD=1 \
  NOVA_TMDB_KEY="$SENTINEL"
assert_rc 0 "$rc" "$TAG"
# 没有任何 cargo fetch / build（ensure_rust 只探了一次 cargo --version）。
assert_log_count "$TAG" 1 'cargo keyenv=false subcmd=--version'
assert_log_count "$TAG" 0 'subcmd=fetch'
assert_log_count "$TAG" 0 'subcmd=build'
assert_log_count "$TAG" 0 'keyenv=true'
assert_log_count "$TAG" 1 'grep keyenv=false keymatch=true'
assert_dist_file "$TAG" "$ROOT" "nova_${VERSION}_amd64-novatest.deb" "应产出 .deb + .sha256"
"$REAL_GREP" -q '跳过编译' "$LOGDIR/$TAG.err" || die "${TAG}：stderr 里没有『跳过编译』提示"
assert_absent "$TAG" "$SENTINEL" "$LOGDIR/$TAG.log" "$LOGDIR/$TAG.err" "$ROOT/.dev"
ok "${TAG}：NOVA_SKIP_BUILD=1 无 cargo 调用，所有子进程见不到 key"

# ---------------------------------------------------------------------------
# 绿 4：调用方预 export 了同名杂值变量（已 export 的临时变量）——收块必须先
# unset 摘掉导出属性再赋值，否则哨兵会被重新 export 给所有子进程。
# ---------------------------------------------------------------------------
TAG=green-preexported-junk
ROOT="$TMP/repo-$TAG"
make_fake_repo "$ROOT"
run_flavor "$TAG" deb "$ROOT" \
  PATH="$STUBS:$PATH" \
  CARGO_HOME="$TMP/cargo-home" \
  CARGO_TARGET_DIR="$TMP/target-$TAG" \
  NOVA_KEY_SAVE="$JUNK_SAVE" \
  NOVA_KEY="$JUNK_KEY" \
  NOVA_TMDB_KEY="$SENTINEL"
assert_rc 0 "$rc" "$TAG"
assert_log_count "$TAG" 1 'cargo keyenv=true subcmd=build keymatch=true'
assert_log_count "$TAG" 1 'keyenv=true'
assert_absent "$TAG" "$JUNK_SAVE" "$LOGDIR/$TAG.log" "$LOGDIR/$TAG.err" "$ROOT/.dev"
assert_absent "$TAG" "$JUNK_KEY" "$LOGDIR/$TAG.log" "$LOGDIR/$TAG.err" "$ROOT/.dev"
assert_absent "$TAG" "$SENTINEL" "$LOGDIR/$TAG.log" "$LOGDIR/$TAG.err" "$ROOT/.dev"
ok "${TAG}：预 export 的 NOVA_KEY_SAVE / NOVA_KEY 杂值被收块 unset，cargo build 拿到哨兵本身"

# ---------------------------------------------------------------------------
# 绿 5：xtrace + allexport 下同样全绿，且 xtrace 输出（stderr）里搜不到哨兵。
# SHELLOPTS 从环境进入子 shell（等价调用方 set -a; set -x 后再跑脚本）。
# ---------------------------------------------------------------------------
TAG=green-xtrace-allexport
ROOT="$TMP/repo-$TAG"
make_fake_repo "$ROOT"
run_flavor "$TAG" deb "$ROOT" --xtrace \
  PATH="$STUBS:$PATH" \
  CARGO_HOME="$TMP/cargo-home" \
  CARGO_TARGET_DIR="$TMP/target-$TAG" \
  SHELLOPTS=allexport:xtrace \
  NOVA_TMDB_KEY="$SENTINEL"
assert_rc 0 "$rc" "$TAG"
assert_log_count "$TAG" 1 'cargo keyenv=true subcmd=build keymatch=true'
assert_log_count "$TAG" 1 'keyenv=true'
assert_absent "$TAG" "$SENTINEL" "$LOGDIR/$TAG.log" "$LOGDIR/$TAG.out" "$LOGDIR/$TAG.err" "$ROOT/.dev"
ok "${TAG}：bash -x + allexport 下全流程通过，xtrace 输出无哨兵值"

# ---------------------------------------------------------------------------
# 绿 6/7：rpm 与 arch 走到各自的打包步（rpmbuild / makepkg 替身），key 作用
# 域口径与 deb 一致。
# ---------------------------------------------------------------------------
TAG=rpm-green
ROOT="$TMP/repo-$TAG"
make_fake_repo "$ROOT"
run_flavor "$TAG" rpm "$ROOT" \
  PATH="$STUBS:$PATH" \
  CARGO_HOME="$TMP/cargo-home" \
  CARGO_TARGET_DIR="$TMP/target-$TAG" \
  NOVA_TMDB_KEY="$SENTINEL"
assert_rc 0 "$rc" "$TAG"
assert_log_count "$TAG" 1 'cargo keyenv=true subcmd=build keymatch=true'
assert_log_count "$TAG" 1 'keyenv=true'
assert_log_count "$TAG" 1 'rpmbuild keyenv=false'
assert_log_count "$TAG" 2 '^rpm keyenv=false'   # rpm -qp --requires 与 rpm -ql
assert_fetch_before_build "$TAG"
assert_dist_file "$TAG" "$ROOT" '*.rpm' "应产出 .rpm + .sha256"
assert_absent "$TAG" "$SENTINEL" "$LOGDIR/$TAG.log" "$LOGDIR/$TAG.err" "$ROOT/.dev"
ok "${TAG}：rpm 走到 rpmbuild 出包，keyenv=true 只在 cargo build"

TAG=arch-green
ROOT="$TMP/repo-$TAG"
make_fake_repo "$ROOT"
run_flavor "$TAG" arch "$ROOT" \
  PATH="$STUBS:$PATH" \
  CARGO_HOME="$TMP/cargo-home" \
  CARGO_TARGET_DIR="$TMP/target-$TAG" \
  NOVA_TMDB_KEY="$SENTINEL"
assert_rc 0 "$rc" "$TAG"
assert_log_count "$TAG" 1 'cargo keyenv=true subcmd=build keymatch=true'
assert_log_count "$TAG" 1 'keyenv=true'
assert_log_count "$TAG" 1 'makepkg keyenv=false'
assert_log_count "$TAG" 2 'pacman keyenv=false'
assert_fetch_before_build "$TAG"
assert_dist_file "$TAG" "$ROOT" '*.pkg.tar.zst' "应产出 .pkg.tar.zst + .sha256"
assert_absent "$TAG" "$SENTINEL" "$LOGDIR/$TAG.log" "$LOGDIR/$TAG.err" "$ROOT/.dev"
ok "${TAG}：arch 走到 makepkg/pacman 出包，keyenv=true 只在 cargo build"

# ---------------------------------------------------------------------------
# 红 1：缺 key 必须在任何外部命令之前就失败——替身记录必须为空（收块与
# 校验全是 shell 内建，连路径解析都还没跑到）。
# ---------------------------------------------------------------------------
for flavor in deb rpm arch; do
  TAG="red-nokey-$flavor"
  ROOT="$TMP/repo-$TAG"
  make_fake_repo "$ROOT"
  run_flavor "$TAG" "$flavor" "$ROOT" \
    PATH="$STUBS:$PATH" \
    CARGO_HOME="$TMP/cargo-home" \
    CARGO_TARGET_DIR="$TMP/target-$TAG" \
    -u NOVA_TMDB_KEY -u NOVA_KEY_SAVE -u NOVA_KEY
  assert_rc 1 "$rc" "$TAG"
  "$REAL_GREP" -q 'NOVA_TMDB_KEY 未设置' "$LOGDIR/$TAG.err" ||
    die "${TAG}：失败信息里没有『NOVA_TMDB_KEY 未设置』（stderr：
$(cat "$LOGDIR/$TAG.err")）"
  [[ ! -s "$LOGDIR/$TAG.log" ]] || die "${TAG}：缺 key 失败前就有外部命令被调用（记录：$(cat "$LOGDIR/$TAG.log")）"
  assert_absent "$TAG" "$SENTINEL" "$LOGDIR/$TAG.err" "$ROOT/.dev"
  ok "${TAG}：缺 key 在任何外部命令之前失败（替身记录为空）"
done

# ---------------------------------------------------------------------------
# 红 2：NOVA_SKIP_BUILD=1 复用**不含当前 key** 的二进制，必须在打包前失败。
# ---------------------------------------------------------------------------
TAG=red-skip-wrong-key
ROOT="$TMP/repo-$TAG"
make_fake_repo "$ROOT"
mkdir -p "$TMP/target-$TAG/release"
printf 'stub nova-desktop binary WITHOUT the current key\n' \
  >"$TMP/target-$TAG/release/nova-desktop"
chmod 0755 "$TMP/target-$TAG/release/nova-desktop"
run_flavor "$TAG" deb "$ROOT" \
  PATH="$STUBS:$PATH" \
  CARGO_HOME="$TMP/cargo-home" \
  CARGO_TARGET_DIR="$TMP/target-$TAG" \
  NOVA_SKIP_BUILD=1 \
  NOVA_TMDB_KEY="$SENTINEL"
[[ "$rc" != 0 ]] || die "${TAG}：复用不含当前 key 的二进制应当失败"
"$REAL_GREP" -q '二进制里没有当前的 NOVA_TMDB_KEY' "$LOGDIR/$TAG.err" ||
  die "${TAG}：失败信息里没有『二进制里没有当前的 NOVA_TMDB_KEY』（stderr：
$(cat "$LOGDIR/$TAG.err")）"
# 替身的 keymatch 记的是「模式是不是哨兵」（核对模式没串）；红在这里体现为
# 包含判定失败：脚本退出非零、dpkg 一族根本没被调到。
assert_log_count "$TAG" 1 'grep keyenv=false keymatch=true'
assert_log_count "$TAG" 0 '^dpkg '
assert_log_count "$TAG" 0 'keyenv=true'
assert_absent "$TAG" "$SENTINEL" "$LOGDIR/$TAG.log" "$LOGDIR/$TAG.err" "$ROOT/.dev"
ok "${TAG}：复用错 key 二进制在打包前失败（dpkg 一族没被调到）"

# ---------------------------------------------------------------------------
# 收尾：测试全程不得弄脏真仓库（不碰 target/、dist/、.dev/、packaging/）。
# ---------------------------------------------------------------------------
dirty=$(git -C "$REPO_ROOT" status --porcelain -- packaging .dev dist target || true)
[[ -z "$dirty" ]] || die "真仓库被弄脏：
$dirty"

printf '\n全部通过：%d 项断言（哨兵 key=%s 只在本测试与私有临时目录中存在）\n' \
  "$PASS" "$SENTINEL" >&2
