#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# key 作用域回归（Windows 打包脚本）。
#
# 红/绿实测：外层带着 NOVA_TMDB_KEY 跑 `build.sh`，**真跑**它的下载 → pin 核哈希 →
# sha256.txt/API 交叉核对 → 解压 → 链接冒烟这一整段，然后断言：
#   1. 每一个子进程都没继承到 key（环境变量与任何名字里带 TMDB 的导出变量都没有）；
#   2. 没有任何子进程的 argv 里出现过 key；
#   3. 关键阶段的子进程**真的跑过**（curl / sha256sum / 7z / cmd），不是空跑。
#
# 为了让这段在非 Windows 的机器上也能跑，测试用假子进程替换网络与 Windows 专属工具：
#   - curl      → 按 URL 吐假字节 / 假 sha256.txt / 假 Releases API JSON；
#   - sha256sum → 对 pin 里的那份归档回 pin 的哈希（模拟「下载到的就是 pin 那份字节」）；
#   - 7z x      → 铺出解压后的最小布局；
#   - uname     → 回 MINGW64_NT-*（否则脚本在平台门就停了，后面的阶段跑不到）；
#   - cygpath/cmd → cmd 直接失败，让脚本停在链接冒烟（不产出任何 dist/ 文件）。
# 这些假只用来**让阶段真的被执行到**；pin 本身是否可信由 key_and_pins_gates.sh 与
# build.sh 自己的核哈希负责，本测试不断言它们。
#
# 注意：本测试不创建任何调试端口，也不需要提权。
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
PIN="$(grep '^mpv_dev_sha256 ' packaging/windows/pins.lock | cut -d' ' -f2)"
ARCHIVE_NAME="$(basename "$(grep '^mpv_dev_url ' packaging/windows/pins.lock | cut -d' ' -f2)")"
export KEY_SCOPE_RAN="$RAN" KEY_SCOPE_INHERIT="$INH" KEY_SCOPE_ARGV="$ARGV_LOG" \
    KEY_SCOPE_SENTINEL="$SENTINEL" KEY_SCOPE_PIN="$PIN" KEY_SCOPE_ARCHIVE="$ARCHIVE_NAME"

FAKEBIN="$TMP/bin"
mkdir -p "$FAKEBIN"

# 通用记账前缀：谁跑了 / 谁看到了 key / 谁的 argv 里有 key。写在每个包装脚本最前面。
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

# 透传包装：记账后 exec 真命令（真命令路径在改 PATH 之前解析好，避免自递归）。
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

# 假命令：记账后跑测试给的行为体。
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
    touch tr python3 cargo rustc; do
    wrap_real "$c" || true
done

wrap_fake uname 'case "${1:-}" in -m) printf "x86_64\n" ;; *) printf "MINGW64_NT-10.0\n" ;; esac'

wrap_fake curl '
out=""; url=""; prev=""
for a in "$@"; do
    [ "$prev" = "-o" ] && out="$a"
    case "$a" in http://* | https://*) url="$a" ;; esac
    prev="$a"
done
case "$url" in
*api.github.com*)
    body="{\"assets\":[{\"name\":\"$KEY_SCOPE_ARCHIVE\",\"digest\":\"sha256:$KEY_SCOPE_PIN\"}]}"
    ;;
*.txt)
    body=$(printf "%s  %s\n" "$KEY_SCOPE_PIN" "$KEY_SCOPE_ARCHIVE")
    ;;
*)
    body="FAKE-ARCHIVE-BYTES"
    ;;
esac
if [ -n "$out" ]; then printf "%s\n" "$body" >"$out"; else printf "%s\n" "$body"; fi
exit 0
'

wrap_fake sha256sum '
for a in "$@"; do
    case "$a" in
    *"$KEY_SCOPE_ARCHIVE"*)
        printf "%s  %s\n" "$KEY_SCOPE_PIN" "$a"
        exit 0
        ;;
    esac
done
exec '"$(command -v sha256sum || true)"' "$@"
'

wrap_fake 7z '
if [ "${1:-}" = "x" ]; then
    out="."
    for a in "$@"; do
        case "$a" in -o*) out="${a#-o}" ;; esac
    done
    mkdir -p "$out/include/mpv"
    printf "FAKE-LIBMPV-DLL-A\n" >"$out/libmpv.dll.a"
    printf "FAKE-LIBMPV-DLL\n" >"$out/libmpv-2.dll"
    printf "/* fake client.h */\n" >"$out/include/mpv/client.h"
    printf "FAKE-LICENSE\n" >"$out/LICENSE"
    exit 0
fi
printf "key_scope: 不支持的 7z 调用: %s\n" "$*" >&2
exit 1
'

wrap_fake cygpath 'printf "%s\n" "${2:-${1:-}}"'
wrap_fake cmd 'exit 1'

# MSVC 环境桩：让 find_vcvars64 找得到 vcvars64.bat（脚本随后会在 cmd 里失败并退出）。
VCROOT="$TMP/vc"
mkdir -p "$VCROOT/Auxiliary/Build"
: >"$VCROOT/Auxiliary/Build/vcvars64.bat"
export VCINSTALLDIR="$VCROOT"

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
    # 假子进程目录放在 PATH 最前面；key 经 env 给（与受保护发布步骤同一个口）。
    if [ "$mode" = "-a" ]; then
        env PATH="$FAKEBIN:$PATH" NOVA_MPVCACHE="$cache" NOVA_TMDB_KEY="$SENTINEL" \
            bash -a packaging/windows/build.sh \
            --key-mode "${KEY_MODE_FOR_RUN:-env}" --dist "$TMP/dist" "$@" >"$TMP/run.out" 2>&1
    else
        env PATH="$FAKEBIN:$PATH" NOVA_MPVCACHE="$cache" NOVA_TMDB_KEY="$SENTINEL" \
            bash packaging/windows/build.sh \
            --key-mode "${KEY_MODE_FOR_RUN:-env}" --dist "$TMP/dist" "$@" >"$TMP/run.out" 2>&1
    fi
    echo "  （build.sh 退出码 $?——本测试只要求它把阶段跑完，不要求它成功）"
    return 0
}

# --- 场景 1：最早的快速入口（--print-pins），第一条外部命令之前就得已经收口 ---
echo "场景 1：--print-pins（最早的外部命令窗口）"
run_build "" --print-pins
if ! grep -qx 'grep' "$RAN"; then
    echo "红：--print-pins 一条子进程都没跑到，测试本身没生效"
    fail=1
fi
check_clear "场景 1"

# --- 场景 2：完整阶段（下载/核哈希/交叉核对/解压/链接冒烟） ---
echo "场景 2：完整阶段（假网络 + 假解压 + 假链接子进程）"
run_build ""
for need in curl sha256sum 7z cmd; do
    if ! grep -qx "$need" "$RAN"; then
        echo "红：阶段子进程 ${need} 没跑到——测试覆盖不到那段，别当通过"
        fail=1
    else
        note "阶段子进程 ${need} 确实跑过"
    fi
done
if ! grep -q '链接冒烟失败' "$TMP/run.out"; then
    echo "红：没走到链接冒烟（假 cmd 没生效？），覆盖不完整"
    fail=1
fi
check_clear "场景 2"

# --- 场景 3：调用方用 bash -a（allexport）+ builtin 模式 ---
echo "场景 3：bash -a（allexport）+ --key-mode builtin"
KEY_MODE_FOR_RUN=builtin run_build "-a"
for need in curl sha256sum 7z cmd; do
    grep -qx "$need" "$RAN" || { echo "红：场景 3 没跑到阶段子进程 ${need}"; fail=1; }
done
check_clear "场景 3"
unset KEY_MODE_FOR_RUN

# --- 结构守卫：key 只允许在「cargo 命令前缀」出现一次，且绝不 export ---
echo "结构守卫"
if [ "$(grep -c 'NOVA_TMDB_KEY="\$NOVA_TMDB_KEY_PRIVATE"' packaging/windows/build.sh)" != "1" ]; then
    echo "红：NOVA_TMDB_KEY 应当只在 cargo 命令前缀里出现一次"
    fail=1
else
    note "key 只在 cargo 命令前缀里出现一次"
fi
if grep -qE '^[[:space:]]*export[[:space:]]+NOVA_TMDB_KEY' packaging/windows/build.sh; then
    echo "红：build.sh 里有 export NOVA_TMDB_KEY"
    fail=1
else
    note "没有 export NOVA_TMDB_KEY"
fi
if grep -qE '^[[:space:]]*(export[[:space:]]+-p|printenv)([[:space:]]|$)' packaging/windows/build.sh; then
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
