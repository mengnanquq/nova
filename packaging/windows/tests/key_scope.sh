#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# key 作用域回归（Windows 打包脚本）。
#
# 红/绿实测：外层带着 NOVA_TMDB_KEY 跑 `build.sh`，**真跑**它的 lock 门 → 取 MSYS2
# 闭包（fetch.py）→ 产物核对（provider.py verify）→ 收许可 → 组 SDK → 链接冒烟这一
# 整段，然后断言：
#   1. 每一个子进程都没继承到 key（环境变量与任何名字里带 TMDB 的导出变量都没有）；
#   2. 没有任何子进程的 argv 里出现过 key；
#   3. 关键阶段的子进程**真的跑过**（python3 的 lock 门 / fetch / verify / licenses、
#      cp、以及链接冒烟的 cmd），不是空跑。
#
# 供应商换成 MSYS2 UCRT64 之后，下载/验签/解包全在 Python 里（fetch.py 用 urllib + gpg），
# 所以这里不再假 curl/7z/sha256sum：整套供应商接口换成 tests/msys2_fixture.py 造的
# **同形状小夹具**（2 包 / 2 DLL + 桩 fetch.py），而 provider.py / build.sh 是**真代码**。
# 这样 key 作用域这一段既跑得动、又不会把被测的门换成假门。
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
export KEY_SCOPE_RAN="$RAN" KEY_SCOPE_INHERIT="$INH" KEY_SCOPE_ARGV="$ARGV_LOG" \
    KEY_SCOPE_SENTINEL="$SENTINEL"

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
    touch tr python3 cargo rustc 7z gpg xargs; do
    wrap_real "$c" || true
done

wrap_fake uname 'case "${1:-}" in -m) printf "x86_64\n" ;; *) printf "MINGW64_NT-10.0\n" ;; esac'
wrap_fake cygpath 'printf "%s\n" "${2:-${1:-}}"'
wrap_fake cmd 'exit 1'

# MSVC 环境桩：让 find_vcvars64 找得到 vcvars64.bat（脚本随后会在 cmd 里失败并退出）。
VCROOT="$TMP/vc"
mkdir -p "$VCROOT/Auxiliary/Build"
: >"$VCROOT/Auxiliary/Build/vcvars64.bat"
export VCINSTALLDIR="$VCROOT"

# --- 夹具仓库：布局与真仓库一致，供应商 lock/fetch.py 换成本地夹具 ---
FIXTURE="$TMP/fixture"
REPO="$TMP/repo"
python3 packaging/windows/tests/msys2_fixture.py --dir "$FIXTURE" >/dev/null
mkdir -p "$REPO/packaging/windows" "$REPO/packaging/native-sources/windows-provider"
cp packaging/windows/build.sh "$REPO/packaging/windows/build.sh"
cp packaging/windows/pe.py "$REPO/packaging/windows/pe.py"
cp packaging/windows/provider.py "$REPO/packaging/windows/provider.py"
cp "$FIXTURE/provider.lock.json" "$REPO/packaging/native-sources/windows-provider/provider.lock.json"
cp "$FIXTURE/fetch.py" "$REPO/packaging/native-sources/windows-provider/fetch.py"
cp -a "$FIXTURE/out" "$REPO/packaging/native-sources/windows-provider/out"
printf 'version = "9.9.9"\n' >"$REPO/Cargo.toml"
printf 'fake license\n' >"$REPO/LICENSE"
FIXTURE_LOCK_SHA="$(sha256sum "$FIXTURE/provider.lock.json" | cut -d' ' -f1)"
cat >"$REPO/packaging/windows/pins.lock" <<EOF
mpv_provider msys2-ucrt64
mpv_provider_lock packaging/native-sources/windows-provider/provider.lock.json
mpv_provider_lock_sha256 $FIXTURE_LOCK_SHA
mpv_provider_keyring_fingerprint 5F944B027F7FE2091985AA2EFA11531AA0AA7F57
mpv_package mingw-w64-ucrt-x86_64-mpv-0.42.0-2
mpv_version 0.42.0
mpv_builder_repo msys2/MINGW-packages
mpv_builder_recipe_commit 6859e2b2f3fe4daba3f2913f22ce56d8cd300740
mpv_source_repo mpv-player/mpv
mpv_source_rev v0.42.0
EOF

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
        env PATH="$FAKEBIN:$PATH" NOVA_PROVIDER_CACHE="$cache" NOVA_TMDB_KEY="$SENTINEL" \
            bash -a "$REPO/packaging/windows/build.sh" \
            --key-mode "${KEY_MODE_FOR_RUN:-env}" --dist "$TMP/dist-$RANDOM" >"$TMP/run.out" 2>&1
    else
        env PATH="$FAKEBIN:$PATH" NOVA_PROVIDER_CACHE="$cache" NOVA_TMDB_KEY="$SENTINEL" \
            bash "$REPO/packaging/windows/build.sh" \
            --key-mode "${KEY_MODE_FOR_RUN:-env}" --dist "$TMP/dist-$RANDOM" >"$TMP/run.out" 2>&1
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

# --- 场景 2：完整阶段（lock 门 / 取闭包 / 核产物 / 收许可 / 链接冒烟） ---
echo "场景 2：完整阶段（夹具供应商 + 真 provider.py + 假链接子进程）"
run_build ""
for need in python3 cp cmd; do
    if ! grep -qx "$need" "$RAN"; then
        echo "红：阶段子进程 ${need} 没跑到——测试覆盖不到那段，别当通过"
        fail=1
    else
        note "阶段子进程 ${need} 确实跑过"
    fi
done
PY_CALLS="$(grep -cx 'python3' "$RAN" || true)"
if [ "${PY_CALLS:-0}" -ge 4 ]; then
    note "python3 至少跑了 ${PY_CALLS} 次（lock 门 / fetch / verify / licenses / summary）"
else
    echo "红：python3 只跑了 ${PY_CALLS} 次——有阶段被跳过，覆盖不完整"
    fail=1
fi
for needle in "夹具 fetch.py" "OK verify" "OK licenses" "链接冒烟失败"; do
    if grep -qF "$needle" "$TMP/run.out"; then
        note "走到了「${needle}」"
    else
        echo "红：没走到「${needle}」（阶段被跳过或顺序变了）"
        tail -n 20 "$TMP/run.out" >&2
        fail=1
    fi
done
if grep -qF "$SENTINEL" "$TMP/run.out"; then
    echo "红：build.sh 的输出里出现了 key 本身"
    fail=1
else
    note "build.sh 的输出里没有 key"
fi
check_clear "场景 2"

# --- 场景 3：调用方用 bash -a（allexport）+ builtin 模式 ---
echo "场景 3：bash -a（allexport）+ --key-mode builtin"
KEY_MODE_FOR_RUN=builtin run_build "-a"
for need in python3 cp cmd; do
    grep -qx "$need" "$RAN" || { echo "红：场景 3 没跑到阶段子进程 ${need}"; fail=1; }
done
check_clear "场景 3"
unset KEY_MODE_FOR_RUN

# --- 结构守卫：key 只允许在「cargo 命令前缀」出现一次，且绝不 export ---
echo "结构守卫"
if [ "$(grep -c 'NOVA_TMDB_KEY="\$NOVA_TMDB_KEY_PRIVATE"' "$REPO/packaging/windows/build.sh")" != "1" ]; then
    echo "红：NOVA_TMDB_KEY 应当只在 cargo 命令前缀里出现一次"
    fail=1
else
    note "key 只在 cargo 命令前缀里出现一次"
fi
if grep -qE '^[[:space:]]*export[[:space:]]+NOVA_TMDB_KEY' "$REPO/packaging/windows/build.sh"; then
    echo "红：build.sh 里有 export NOVA_TMDB_KEY"
    fail=1
else
    note "没有 export NOVA_TMDB_KEY"
fi
if grep -qE '^[[:space:]]*(export[[:space:]]+-p|printenv)([[:space:]]|$)' "$REPO/packaging/windows/build.sh"; then
    echo "红：build.sh 用了 export -p / printenv（会把 key 打进日志）"
    fail=1
else
    note "没有 export -p / printenv"
fi
# 下载/验签/解包是第三方进程：它们必须在 key 已经收口之后才跑，且命令行里绝不出现 key。
if grep -nE '^\s*(python3|gpg|7z|curl) ' "$REPO/packaging/windows/build.sh" \
    | grep -qF "$SENTINEL"; then
    echo "红：key 出现在外部命令的命令行里"
    fail=1
else
    note "外部命令的命令行里没有 key"
fi

if [ "$fail" -eq 0 ]; then
    echo "OK key 作用域：任何子进程都继承不到 NOVA_TMDB_KEY，argv 与输出里也没有"
else
    echo "xx  key 作用域回归失败"
    exit 1
fi
