#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# key 作用域回归（macOS 打包脚本）。
#
# 红/绿实测：外层带着 NOVA_TMDB_KEY 跑 `build.sh`，**真跑**它的取 checksums.txt →
# 逐个资产核哈希 → 平台门 → 解压这一整段，然后断言：
#   1. 每一个子进程都没继承到 key（环境变量与任何名字里带 TMDB 的导出变量都没有）；
#   2. 没有任何子进程的 argv 里出现过 key；
#   3. 关键阶段的子进程**真的跑过**（curl / sha256sum / unzip），不是空跑。
#
# 为了让这段在非 macOS 的机器上也能跑，测试用假子进程替换网络与平台专属工具：
#   - curl      → 按 URL 吐假 checksums.txt（内容按 pins.lock 生成）或假资产字节；
#   - sha256sum → 回 pins.lock 里的哈希（模拟「拿到的就是 pin 那份字节」）；
#   - uname     → 回 Darwin / arm64（否则脚本在平台门就停了，解压跑不到）；
#   - unzip     → 只记账、不产出框架布局，让脚本停在「解压后没找到 Mpv.framework」；
#   - cargo 等  → 只为通过工具预检（cargo 真跑会编译整个仓库，不是本测试的目的）。
# 这些假只用来**让阶段真的被执行到**；pin 本身是否可信由 key_and_pins_gates.sh 与
# build.sh 自己的核哈希负责，本测试不断言它们。
#
# 注意：本测试不创建任何调试端口，也不需要提权；不改真实 checkout 下的任何脚本。
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
cd "$ROOT"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
RAN="$TMP/ran.log"
INH="$TMP/inherited.log"
ARGV_LOG="$TMP/argv.log"
: >"$RAN"
: >"$INH"
: >"$ARGV_LOG"

SENTINEL="TMDBKEY_SENTINEL_$(od -An -N6 -tx4 /dev/urandom | tr -d ' \n')"
PINS="$ROOT/packaging/macos/pins.lock"
export KEY_SCOPE_RAN="$RAN" KEY_SCOPE_INHERIT="$INH" KEY_SCOPE_ARGV="$ARGV_LOG" \
    KEY_SCOPE_SENTINEL="$SENTINEL" KEY_SCOPE_PINS="$PINS"

FAKEBIN="$TMP/bin"
mkdir -p "$FAKEBIN"

record_prelude() {
    cat <<'PRE'
printf '%s\n' "$KEY_SCOPE_CMD" >>"$KEY_SCOPE_RAN"
if [ -n "${NOVA_TMDB_KEY+x}" ]; then
    printf '%s\n' "$KEY_SCOPE_CMD 继承了 NOVA_TMDB_KEY" >>"$KEY_SCOPE_INHERIT"
fi
for n in $(compgen -e); do
    case "$n" in
    *TMDB* | *tmdb*)
        printf '%s\n' "$KEY_SCOPE_CMD 继承了导出的 $n" >>"$KEY_SCOPE_INHERIT"
        ;;
    esac
done
for a in "$@"; do
    case "$a" in
    *"$KEY_SCOPE_SENTINEL"*)
        printf '%s\n' "$KEY_SCOPE_CMD 的 argv 里有 key" >>"$KEY_SCOPE_ARGV"
        ;;
    esac
done
PRE
}

wrap_real() {
    local name="$1" real
    real="$(command -v "$name" 2>/dev/null || true)"
    [ -n "$real" ] || return 1
    case "$real" in "$FAKEBIN"/*) return 1 ;; esac
    {
        printf '#!/usr/bin/env bash\n'
        printf 'KEY_SCOPE_CMD=%q\n' "$name"
        record_prelude
        printf 'exec %q "$@"\n' "$real"
    } >"$FAKEBIN/$name"
    chmod +x "$FAKEBIN/$name"
}

wrap_fake() {
    local name="$1" body="$2"
    {
        printf '#!/usr/bin/env bash\n'
        printf 'KEY_SCOPE_CMD=%q\n' "$name"
        record_prelude
        printf '%s\n' "$body"
    } >"$FAKEBIN/$name"
    chmod +x "$FAKEBIN/$name"
}

for c in grep cut awk sed find sort head tail wc ls basename dirname date cp mkdir rm \
    touch tr; do
    wrap_real "$c" || true
done

wrap_fake uname 'case "${1:-}" in -m) printf "arm64\n" ;; *) printf "Darwin\n" ;; esac'

wrap_fake curl '
out=""; url=""; prev=""
for a in "$@"; do
    [ "$prev" = "-o" ] && out="$a"
    case "$a" in http://* | https://*) url="$a" ;; esac
    prev="$a"
done
if [ -z "$out" ]; then
    printf "key_scope: 假 curl 只支持 -o\n" >&2
    exit 1
fi
case "$url" in
*checksums.txt*)
    : >"$out"
    while read -r kind name hash; do
        [ "$kind" = "asset" ] || continue
        printf "%s  %s\n" "$hash" "$name" >>"$out"
    done <"$KEY_SCOPE_PINS"
    ;;
*)
    printf "FAKE-ASSET-BYTES\n" >"$out"
    ;;
esac
exit 0
'

wrap_fake sha256sum '
for a in "$@"; do
    base="${a##*/}"
    while read -r kind name hash; do
        if [ "$kind" = "checksums_sha256" ] && [ "$base" = "checksums.txt" ]; then
            # pins.lock 里是 `checksums_sha256 <sha>`，哈希在第二个字段
            printf "%s  %s\n" "$name" "$a"
            exit 0
        fi
        if [ "$kind" = "asset" ] && [ "$base" = "$name" ]; then
            # pins.lock 里是 `asset <name> <sha>`，哈希在第三个字段
            printf "%s  %s\n" "$hash" "$a"
            exit 0
        fi
    done <"$KEY_SCOPE_PINS"
done
printf "key_scope: 假 sha256sum 收到不认识的文件: %s\n" "$*" >&2
exit 1
'

wrap_fake unzip 'exit 0'

# 工具预检用的桩：本测试跑不到真正用它们的地方（解压后就停），只要 command -v 找得到。
for t in cargo rustc python3 otool install_name_tool codesign file shasum; do
    wrap_fake "$t" 'exit 1'
done

fail=0
note() { printf '  - %s\n' "$1"; }
check_clear() {
    local stage="$1"
    if [ -s "$INH" ]; then
        echo "红：${stage} 有子进程继承到了 key："
        cat "$INH"
        fail=1
    else
        note "${stage}：没有子进程继承到 key"
    fi
    if [ -s "$ARGV_LOG" ]; then
        echo "红：${stage} 有子进程的 argv 里出现 key："
        cat "$ARGV_LOG"
        fail=1
    else
        note "${stage}：argv 里没有 key"
    fi
}

run_build() { # $1 = 调用方式（空 = 普通；-a = allexport），其余透传给 build.sh
    local mode="$1"
    shift
    : >"$RAN"
    : >"$INH"
    : >"$ARGV_LOG"
    local cache="$TMP/cache-$RANDOM"
    mkdir -p "$cache"
    if [ "$mode" = "-a" ]; then
        env PATH="$FAKEBIN:$PATH" NOVA_MPVCACHE="$cache" NOVA_TMDB_KEY="$SENTINEL" \
            bash -a packaging/macos/build.sh \
            --key-mode "${KEY_MODE_FOR_RUN:-env}" --arch arm64 --dist "$TMP/dist" "$@" \
            >"$TMP/run.out" 2>&1
    else
        env PATH="$FAKEBIN:$PATH" NOVA_MPVCACHE="$cache" NOVA_TMDB_KEY="$SENTINEL" \
            bash packaging/macos/build.sh \
            --key-mode "${KEY_MODE_FOR_RUN:-env}" --arch arm64 --dist "$TMP/dist" "$@" \
            >"$TMP/run.out" 2>&1
    fi
    echo "  （build.sh 退出码 $?——本测试只要求它把阶段跑完，不要求它成功）"
    return 0
}

echo "场景 1：--print-pins（最早的外部命令窗口）"
run_build "" --print-pins
if ! grep -qx 'grep' "$RAN"; then
    echo "红：--print-pins 一条子进程都没跑到，测试本身没生效"
    fail=1
fi
check_clear "场景 1"

echo "场景 2：完整阶段（假网络 + 假解压）"
run_build ""
for need in curl sha256sum unzip; do
    if ! grep -qx "$need" "$RAN"; then
        echo "红：阶段子进程 ${need} 没跑到——测试覆盖不到那段，别当通过"
        fail=1
    else
        note "阶段子进程 ${need} 确实跑过"
    fi
done
if ! grep -q '解压后没找到 Mpv.framework 的二进制' "$TMP/run.out"; then
    echo "红：没走到解压之后的判定（假 unzip 没生效？），覆盖不完整"
    echo "  ---- build.sh 输出（末 20 行） ----"
    tail -n 20 "$TMP/run.out"
    fail=1
fi
check_clear "场景 2"

echo "场景 3：bash -a（allexport）+ --key-mode builtin"
KEY_MODE_FOR_RUN=builtin run_build "-a"
for need in curl sha256sum unzip; do
    grep -qx "$need" "$RAN" || { echo "红：场景 3 没跑到阶段子进程 ${need}"; fail=1; }
done
check_clear "场景 3"
unset KEY_MODE_FOR_RUN

echo "结构守卫"
if [ "$(grep -c 'NOVA_TMDB_KEY="\$NOVA_TMDB_KEY_PRIVATE"' packaging/macos/build.sh)" != "1" ]; then
    echo "红：NOVA_TMDB_KEY 应当只在 cargo 命令前缀里出现一次"
    fail=1
else
    note "key 只在 cargo 命令前缀里出现一次"
fi
if grep -qE '^[[:space:]]*export[[:space:]]+NOVA_TMDB_KEY' packaging/macos/build.sh; then
    echo "红：build.sh 里有 export NOVA_TMDB_KEY"
    fail=1
else
    note "没有 export NOVA_TMDB_KEY"
fi
if grep -qE '^[[:space:]]*(export[[:space:]]+-p|printenv)([[:space:]]|$)' packaging/macos/build.sh; then
    echo "红：build.sh 用了 export -p / printenv（会把 key 打进日志）"
    fail=1
else
    note "没有 export -p / printenv"
fi
if [ -d "$TMP/dist" ] && grep -rqF -- "$SENTINEL" "$TMP/dist"; then
    echo "红：key 出现在 dist/ 产物里"
    fail=1
else
    note "dist/ 里没有 key"
fi

if [ "$fail" -eq 0 ]; then
    echo "OK key 作用域：任何子进程都继承不到 NOVA_TMDB_KEY，argv 与产物里也没有"
else
    echo "xx  key 作用域回归失败"
    exit 1
fi
