#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 回归测试：build.sh 必须把 NOVA_TMDB_KEY 从导出环境里摘出来，只保留非导出的
# shell 变量；并且：
#   1. 第一个外部子进程（dirname）看不到 key；
#   2. cargo fetch --locked 在没有 key 的环境里跑；
#   3. 只有 cargo build --release --offline --locked -p nova-app 这一次拿到 key；
#   4. 二进制核对用 FD（argv 里没有 key/临时文件）；
#   5. 调用方开了 allexport 也一样。
#
# 用假 key 哨兵 + 假 cargo/ldd + PATH 探针实测；不编译、不碰 target/dist。
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd -- "$SCRIPT_DIR/../../.." && pwd)
BUILD_SH="$ROOT/packaging/appimage/build.sh"

SENTINEL=0123456789abcdef0123456789abcdef
FAILURES=0
fail() {
  printf 'FAIL: %s\n' "$*" >&2
  FAILURES=$((FAILURES + 1))
}
ok() { printf 'ok   %s\n' "$*"; }

TMP=$(mktemp -d /tmp/nova-key-probe.XXXXXX)
trap 'rm -rf "$TMP"' EXIT

# 最小仓库副本：build.sh 的 SCRIPT_DIR/ROOT 关系不变；不复制 target/。
mkdir -p "$TMP/repo/packaging" "$TMP/repo/crates/nova-ui/ui/assets"
cp -a "$ROOT/packaging/appimage" "$TMP/repo/packaging/appimage"
cp "$ROOT/LICENSE" "$TMP/repo/LICENSE"
cp "$ROOT/crates/nova-ui/ui/assets/tmdb-logo.NOTICE" \
  "$ROOT/crates/nova-ui/ui/assets/tmdb-logo.svg" \
  "$TMP/repo/crates/nova-ui/ui/assets/"

BIN="$TMP/work/nova-desktop"
PROBE_LOG="$TMP/probe.log"
OUT="$TMP/out"
: >"$PROBE_LOG"
export PROBE_LOG
export NOVA_BIN="$BIN"

# 探针：任何外部命令启动时如果还能看到 key（或私有变量被导出），记 LEAK。
# 不记录 key 的值，只记录 present/absent。
mkdir -p "$TMP/probe-bin"
# 探针只包一层 `bash -c` 再 exec 原命令，避免 exec 失败时把错误吞掉/串台。
cat >"$TMP/probe-bin/probe" <<'EOF'
#!/usr/bin/env bash
cmd=${0##*/}
if [[ -n "${NOVA_TMDB_KEY-}" || -n "${TMDB_KEY_TRIMMED-}" || -n "${TMDB_KEY_RAW-}" ]]; then
  printf 'LEAK cmd=%s nova=%s trimmed=%s raw=%s\n' \
    "$cmd" "${NOVA_TMDB_KEY:+present}" "${TMDB_KEY_TRIMMED:+present}" \
    "${TMDB_KEY_RAW:+present}" >>"$PROBE_LOG"
else
  printf 'PROBE cmd=%s\n' "$cmd" >>"$PROBE_LOG"
fi
exec "/usr/bin/$cmd" "$@"
EOF
chmod +x "$TMP/probe-bin/probe"
# 覆盖 build.sh 会走到的主要外部命令；没有的命令不建，避免误报。
# dirname 必须排第一：它是 build.sh 在摘掉 key 之后调用的第一个外部命令。
for cmd in dirname basename install cp mv rm mkdir chmod chown ln readlink \
  head cut sort tr grep sed awk find sha256sum stat du ldd python3 file; do
  [[ -x "/usr/bin/$cmd" ]] && ln -s "$TMP/probe-bin/probe" "$TMP/probe-bin/$cmd"
done

# 假 ldd：返回一个真实存在的系统库，让 AppDir 能走到许可表/退出点；同时记录
# 它是否看到 key。ldd 在 key 被摘掉之后才调用，因此必须是 absent。
rm -f "$TMP/probe-bin/ldd"
cat >"$TMP/probe-bin/ldd" <<'EOF'
#!/bin/sh
printf 'LDD nova=%s trimmed=%s\n' "${NOVA_TMDB_KEY:+present}" \
  "${TMDB_KEY_TRIMMED:+present}" >>"$PROBE_LOG"
printf '\tlibz.so.1 => /usr/lib/libz.so.1 (0x00007f0000000000)\n'
EOF
chmod +x "$TMP/probe-bin/ldd"

# 假 cargo：fetch 必须没有 key；build 必须拿到 key，并生成含该 key 的可执行文件。
cat >"$TMP/probe-bin/cargo" <<'EOF'
#!/usr/bin/env bash
set -u
nova=${NOVA_TMDB_KEY:+present}; nova=${nova:-absent}
trimmed=${TMDB_KEY_TRIMMED:+present}; trimmed=${trimmed:-absent}
raw=${TMDB_KEY_RAW:+present}; raw=${raw:-absent}
printf 'CARGO argv=[%s] nova=%s trimmed=%s raw=%s\n' "$*" \
  "$nova" "$trimmed" "$raw" >>"$PROBE_LOG"
case "$1" in
  fetch) exit 0 ;;
  build)
    [[ -n "${NOVA_BIN:-}" && -n "${NOVA_TMDB_KEY:-}" ]] || exit 2
    # 不调用 PATH 里的 dirname/mkdir/chmod：这些都是探针，cargo build 本来就该
    # 拿到 key，别把它自己的子进程误记成 build.sh 泄漏。
    bin_dir=${NOVA_BIN%/*}
    /usr/bin/mkdir -p -- "$bin_dir"
    printf '#!/bin/sh\n# builtin key: %s\nexit 0\n' "$NOVA_TMDB_KEY" >"$NOVA_BIN"
    /usr/bin/chmod +x -- "$NOVA_BIN"
    exit 0
    ;;
esac
exit 3
EOF
chmod +x "$TMP/probe-bin/cargo"

printf 'set -a\n' >"$TMP/allexport.bash"

run_case() { # $1=label  $2=normal|allexport
  local label="$1" mode="$2" status=0
  : >"$PROBE_LOG"
  rm -f -- "$BIN"
  local -a envargs=(
    "PATH=$TMP/probe-bin:$PATH"
    "NOVA_TMDB_KEY=$SENTINEL"
    "NOVA_APPDIR_ONLY=1"
    "NOVA_PKG_TOOL=none"
    "NOVA_BIN=$BIN"
    "NOVA_WORK_DIR=$TMP/workdir"
    "NOVA_CACHE_DIR=$TMP/cache"
    "NOVA_DIST_DIR=$TMP/dist"
    "PROBE_LOG=$PROBE_LOG"
  )
  if [[ "$mode" == "allexport" ]]; then
    envargs+=("BASH_ENV=$TMP/allexport.bash")
  fi
  ( cd "$TMP/repo" && env "${envargs[@]}" "$BUILD_SH" ) >"$OUT" 2>&1 || status=$?
  if [[ $status -ne 0 ]]; then
    fail "${label}：build.sh 退出 $status"
    tail -20 "$OUT" >&2 || true
    return
  fi
  if grep -q '^LEAK ' "$PROBE_LOG"; then
    fail "${label}：有外部子进程看到 key/私有变量"
    grep '^LEAK ' "$PROBE_LOG" >&2 || true
  else
    ok "${label}：所有探针子进程都没有看到 key"
  fi
  if grep -qF -- "$SENTINEL" "$PROBE_LOG"; then
    fail "${label}：探针日志里出现了 key 明文"
  else
    ok "${label}：探针日志没有 key 明文"
  fi
  if grep -qF -- "$SENTINEL" "$OUT"; then
    fail "${label}：build.sh 输出里出现了 key 明文"
  else
    ok "${label}：build.sh 输出没有 key 明文"
  fi
  if ! grep -q '^PROBE cmd=dirname$' "$PROBE_LOG"; then
    fail "${label}：没有探测到首个 dirname 子进程"
  else
    ok "${label}：dirname 子进程已被探测"
  fi
  if ! grep -qx 'CARGO argv=\[fetch --locked\] nova=absent trimmed=absent raw=absent' "$PROBE_LOG"; then
    fail "${label}：cargo fetch 不是无 key 的 cargo fetch --locked"
  else
    ok "${label}：cargo fetch --locked 在无 key 环境执行"
  fi
  if ! grep -qx 'CARGO argv=\[build --release --offline --locked -p nova-app\] nova=present trimmed=absent raw=absent' "$PROBE_LOG"; then
    fail "${label}：cargo build 不是 --offline --locked 且只拿到 key"
  else
    ok "${label}：只有 cargo build --release --offline --locked 拿到 key"
  fi
  if [[ ! -x "$BIN" ]] || ! grep -qF -- "$SENTINEL" "$BIN"; then
    fail "${label}：假 cargo 没有生成含 key 的二进制"
  else
    ok "${label}：假 cargo 生成含 key 的二进制足够供 FD 核对"
  fi
}

run_case "正常导出环境" normal
run_case "allexport 环境" allexport

if [[ $FAILURES -ne 0 ]]; then
  printf '%d 项失败\n' "$FAILURES" >&2
  exit 1
fi
printf '全部通过\n'
