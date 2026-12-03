#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# Windows x64 原生包构建：取固定的 MSYS2 UCRT64 libmpv 闭包 → 造 MSVC 能用的链接候选
# → 编译 nova-desktop.exe → 收集随包动态库与许可 → 校验依赖闭包 → 链接/加载冒烟 →
# 出 dist/ 与 .sha256。
#
# 只做构建：不签名、不公证、不发布、不上传、不改系统安全设置。
# 真实 TMDB key 只从环境变量 NOVA_TMDB_KEY 读（只在受保护的发布步骤里注入），
# **本脚本永不打印 key**；`builtin` 模式额外确认它**已经**编进二进制字节里
# （key 走文件描述符喂 grep，不进 argv、不回显）。
#
# 供应商（2026-12-03 起）：**MSYS2 UCRT64 闭包**，取代 zhongfly/mpv-winbuild 的单个 7z。
# 取证与锁定包在 packaging/native-sources/windows-provider/（README.md、
# provider.lock.json、fetch.py），那个目录归源码线维护；本脚本只读它的 lock、
# 只调用它的 fetch.py，不改它一行。二进制侧只认三件事：
#   **包 sha256 + OpenPGP 分离签名 + 抽出来的每个 DLL 的 sha256** 全部与 lock 一致。
# `release_blocking`（构建不带 --sources，只剩「未请求源码归档」）由 native-source 负责，本脚本不替它判，
# 但也绝不把硬错误混进「未请求源码归档」里吞掉——见下面 fetch 退出码分段的注释。
#
# 平台前提（x86_64 Windows 的 Git Bash，也就是 GitHub 的 windows-2025 runner）：
#   7z（打 zip）、curl 不需要（下载走 fetch.py 的 urllib）、sha256sum、rustc/cargo
#   （MSVC 目标）、python3 **3.14**（fetch.py 用 tarfile 读 .pkg.tar.zst 的 zstd）、
#   gpg（fetch.py 用 msys2-keyring 验每个包的分离签名）、
#   lib.exe 或 llvm-dlltool 至少一个、以及 MSVC 的 cl + vcvars64.bat（ABI 冒烟要用
#   真实 mpv/client.h 编译）——缺哪个都明确报错，不静默降级。

set -euo pipefail

# --- key 作用域收口（必须在**第一条外部命令**之前，且只用 shell 内建） ---
# 外层可能带着 NOVA_TMDB_KEY（只在受保护的发布步骤里注入）。它不能留在环境里：
# 后面 python3 / gpg / 7z / cargo / rustc / grep … 每一个子进程都会继承。做法：
#   1. 先关掉 allexport——防调用方用 `bash -a` 跑本脚本，把私有变量自动导出；
#   2. 用**未导出的 shell 私有变量**接住它，再把环境里那份 unset 掉；
#   3. 之后只在两处明确交出去：builtin 校验的**文件描述符**对比（不进 argv）、
#      预取依赖之后的 `cargo build --locked --offline`（只给那一条命令的前缀赋值）；
#   4. 用完立刻 unset 销毁。
# 全程不用 export -p / printenv（会把 key 打进日志），grep 也绝不从 argv 拿 key。
set +a
NOVA_TMDB_KEY_PRIVATE="${NOVA_TMDB_KEY-}"
unset NOVA_TMDB_KEY

# 下载/解包/验签全部是 Python（fetch.py + provider.py）。别让它们在 checkout 里留
# __pycache__：lock 与产物都不该出现解释器缓存，二进制包更不该被它污染。
export PYTHONDONTWRITEBYTECODE=1

# 仓库根用 BASH_SOURCE 推成**绝对路径**：后面所有仓库内源文件（pins.lock、pe.py、
# provider.py、LICENSE、tmdb-logo.* …）都拼在 $ROOT 下，不靠「脚本开头 cd 过一次」
# 这种隐式 cwd。2026-12-02 的 run 46933681168 就是拿 cwd 猜源文件猜错的
# （tmdb-logo.* 根本不在根目录）。
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"

usage() {
    cat <<'USAGE'
usage: build.sh [--key-mode builtin|env|none] [--dist <dir>] [--jobs <n>]
                [--print-pins] [--print-marker] [--probe-sdk <dir>]

  --key-mode builtin   编译期注入 NOVA_TMDB_KEY（发布用；只在受保护的发布步骤里给）
  --key-mode env       编译期不注入 key，运行期由用户设置（默认，也是无密钥预检用的）
  --key-mode none      不注入，并明确报告「没有内建 key」
  --dist <dir>         输出目录（必须不存在或为空），默认 dist；里面只放命名最终包
                       与它的 .sha256、build-report.txt
  --jobs <n>           cargo 并发，默认 CARGO_BUILD_JOBS，再默认 9
  --print-pins         打印 pins.lock 的 key=value 后退出（供 workflow 汇总）
  --print-marker       打印非敏感标记后退出（供 workflow 汇总）
  --probe-sdk <dir>    只跑「SDK 布局是否齐全」这一段然后退出（libmpv.dll.a +
                       include/mpv/client.h）：不联网、不编译、不碰 dist/，给 tests/
                       做回归（布局变了要先红）
USAGE
}

PIN_FILE="$ROOT/packaging/windows/pins.lock"
PE_TOOL="$ROOT/packaging/windows/pe.py"
PROVIDER_TOOL="$ROOT/packaging/windows/provider.py"
PROVIDER_FETCH="$ROOT/packaging/native-sources/windows-provider/fetch.py"
LINK_SMOKE_C="$ROOT/packaging/windows/link-smoke.c"
KEY_MODE="env"
DIST_DIR="dist"
JOBS="${CARGO_BUILD_JOBS:-9}"
PROBE_SDK=""

# MSYS2 的 mpv 包给的是 `libmpv.dll.a`（GNU import library，GNU ld 的名字固定）+
# `include/mpv/*.h`。fetch.py 把这两样抽进 `sdk/`；这里只验「在不在、够不够」——
# 布局错了要在配 MSVC 之前就红，而不是编译到一半才炸。
check_mpv_sdk() {
    local dir="${1%/}"
    if [ ! -f "$dir/libmpv.dll.a" ]; then
        echo "错误：${dir} 里没有 libmpv.dll.a（供应商 SDK 布局变了？）" >&2
        return 1
    fi
    if [ ! -f "$dir/include/mpv/client.h" ]; then
        echo "错误：${dir}/include/mpv/client.h 不存在——ABI 冒烟要编译真实头文件，" \
            "没有它就无法自检（供应商 SDK 布局变了？）" >&2
        return 1
    fi
    return 0
}

pin() {
    local key="$1"
    local value
    value="$(grep -E "^${key} " "$PIN_FILE" | cut -d' ' -f2-)"
    if [ -z "$value" ]; then
        echo "错误：pins.lock 里没有 ${key}" >&2
        exit 1
    fi
    printf '%s' "$value"
}

marker_for() {
    # 非敏感标记：只说 key 从哪来，绝不含 key 本身、长度或前缀。
    # 读法：`tmdb_key_mode` 才是「包里有没有 key」的依据——只有 builtin 会把 key
    # 编进二进制；`env` 模式下 `tmdb_key_set` 只表示**调用方给过**这个变量
    # （capture 在脚本开头就发生了，环境里那份已经 unset），不表示它进了包。
    case "$1" in
    builtin) printf '{"tmdb_key_mode":"builtin","tmdb_key_set":true}' ;;
    env)
        if [ -n "${NOVA_TMDB_KEY_PRIVATE:-}" ]; then
            printf '{"tmdb_key_mode":"env","tmdb_key_set":true}'
        else
            printf '{"tmdb_key_mode":"env","tmdb_key_set":false}'
        fi
        ;;
    none) printf '{"tmdb_key_mode":"none","tmdb_key_set":false}' ;;
    *)
        echo "错误：--key-mode 只接受 builtin|env|none，收到 $1" >&2
        return 1
        ;;
    esac
}

while [ $# -gt 0 ]; do
    case "$1" in
    --key-mode)
        KEY_MODE="${2:?--key-mode 需要一个值}"
        shift 2
        ;;
    --dist)
        DIST_DIR="${2:?--dist 需要一个路径}"
        shift 2
        ;;
    --jobs)
        JOBS="${2:?--jobs 需要一个数字}"
        shift 2
        ;;
    --print-pins)
        grep -E '^[a-z_0-9]+ ' "$PIN_FILE" || true
        exit 0
        ;;
    --print-marker)
        marker_for "$KEY_MODE"
        echo
        exit 0
        ;;
    --probe-sdk)
        PROBE_SDK="${2:?--probe-sdk 需要一个路径}"
        shift 2
        ;;
    --print-version)
        echo "错误：--print-version 已去掉；版本由 accept.sh 解包后跑 --version 报" >&2
        exit 1
        ;;
    -h | --help)
        usage
        exit 0
        ;;
    *)
        echo "错误：未知参数 $1" >&2
        usage >&2
        exit 1
        ;;
    esac
done

marker_for "$KEY_MODE" >/dev/null # 提前校验 --key-mode

if [ "$KEY_MODE" = "builtin" ] && [ -z "${NOVA_TMDB_KEY_PRIVATE:-}" ]; then
    echo "错误：--key-mode builtin 但环境里没有 NOVA_TMDB_KEY（key 只经 env 注入）" >&2
    exit 1
fi

# 轻量自检入口：只跑 SDK 布局探测就退出，必须放在下载/平台门/ dist 门**之前**，
# 这样任何机器（含 Linux 的 lint job）都能真跑这一段真实代码。
if [ -n "$PROBE_SDK" ]; then
    if check_mpv_sdk "$PROBE_SDK"; then
        echo "MPV_SDK=${PROBE_SDK%/}"
        exit 0
    fi
    find "$PROBE_SDK" -maxdepth 3 -type f 2>/dev/null | head -n 20 >&2
    exit 1
fi

if [ ! -d "$DIST_DIR" ]; then
    mkdir -p "$DIST_DIR"
elif [ -n "$(ls -A "$DIST_DIR" 2>/dev/null)" ]; then
    echo "错误：${DIST_DIR} 不为空——先清掉，避免旧产物和新产物混成一份" >&2
    exit 1
fi

# 下面这段全是**纯本地**门（读 pins、算 sha256、调 provider.py 的 lock 门），放在
# 平台检查之前，这样在非 Windows 的机器上也能红/绿测到它（不会联网、更不会编译）。
for tool in sha256sum python3; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "错误：缺工具 ${tool}" >&2
        exit 1
    fi
done

echo "== 版本 =="
APP_VERSION="$(awk -F'"' '/^version/ { print $2; exit }' "$ROOT/Cargo.toml")"
if [ -z "$APP_VERSION" ]; then
    echo "错误：读不出 Cargo.toml 的版本" >&2
    exit 1
fi
echo "APP_VERSION=${APP_VERSION}"

MPV_VERSION="$(pin mpv_version)"
MPV_PROVIDER="$(pin mpv_provider)"
MPV_PACKAGE="$(pin mpv_package)"
MPV_PROVIDER_LOCK_REL="$(pin mpv_provider_lock)"
PROVIDER_LOCK="$ROOT/${MPV_PROVIDER_LOCK_REL}"
echo "LIBMPV=${MPV_VERSION}（provider ${MPV_PROVIDER}，包 ${MPV_PACKAGE}）"

echo "== 供应商 lock 门（pins 记录的 lock sha256 必须与字节一致） =="
if [ ! -f "$PROVIDER_FETCH" ]; then
    echo "错误：缺 ${PROVIDER_FETCH}——供应商消费接口不在了，拒绝猜一个替代品" >&2
    exit 1
fi
python3 "$PROVIDER_TOOL" lock-gate --lock "$PROVIDER_LOCK" --pins "$PIN_FILE"

# 到这里为止全是本地检查（没有网络、没有编译）；从这里开始才需要 Git Bash / MSVC。
case "$(uname -s)" in
MINGW64_NT-* | MINGW32_NT-* | MSYS_NT-*) ;;
*)
    echo "错误：本脚本只在 x86_64 Windows 的 Git Bash 上跑（uname: $(uname -s)）" >&2
    exit 1
    ;;
esac
for tool in 7z cargo rustc python3; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "错误：缺工具 ${tool}" >&2
        exit 1
    fi
done
# gpg 是验签的**硬前提**：fetch.py 用 lock 里固定的 msys2-keyring 逐包验分离签名，
# 没有 gpg 就没有签名证据，不允许降级成「跳过签名」。
if ! command -v gpg >/dev/null 2>&1; then
    echo "错误：缺 gpg——fetch.py 要用 msys2-keyring 验每个 MSYS2 包的 OpenPGP 分离签名，" \
        "不允许跳过。Git for Windows 自带 /usr/bin/gpg.exe；否则请先装 GnuPG。" >&2
    exit 1
fi

WORK="$(mktemp -d)"
cleanup() { rm -rf "$WORK"; }
trap cleanup EXIT
PROVIDER_OUT="$WORK/provider"
PROVIDER_CACHE="${NOVA_PROVIDER_CACHE:-$HOME/.cache/nova-msys2-provider}"
mkdir -p "$PROVIDER_CACHE"

echo "== 取 MSYS2 UCRT64 闭包（fetch.py：包 sha256 + 分离签名 + 每个 DLL 的 sha256） =="
# fetch.py 的退出码有三种，必须分开处理（README §6 的口径）：
#   0 = 包、签名、闭包、对应源码全部证明（只有带 --sources 才可能；构建不带）；
#   1 = **产物已完整生成**，但 release_blocking=true。供应商已于 2026-12-03 接受
#       （lock status=ACCEPTED），构建不带 --sources，所以正常就是 1，且唯一合法原因是
#       「未请求源码归档」——对应源码由 release.yml native-source 用 --require-proven
#       单独产出与核验。二进制侧不替它判定，但也**不吞**这个 1——
#       接着由 provider.py verify 独立判定「包 sha256 + 签名 + DLL sha256 三项全过」，
#       并把 release_blocking 里任何**非**源码侧的原因（签名失败、哈希不符…）判成硬错误；
#   2 = 硬错误（哈希/签名/闭包/下载失败），不产出——直接红。
FETCH_RC=0
python3 "$PROVIDER_FETCH" --lock "$PROVIDER_LOCK" --out "$PROVIDER_OUT" \
    --cache "$PROVIDER_CACHE" || FETCH_RC=$?
case "$FETCH_RC" in
0) echo "fetch.py 退出 0：没有 release_blocking" ;;
1)
    echo "fetch.py 退出 1：产物完整，release_blocking 只应是「未请求源码归档」——" \
        "不吞这个 1，下一步独立判定二进制侧"
    ;;
2)
    echo "错误：fetch.py 退出 2 = 硬错误（包 sha256 / 签名 / 闭包 / 下载失败），拒绝继续" >&2
    exit 1
    ;;
*)
    echo "错误：fetch.py 退出 ${FETCH_RC}（未知退出码，不做任何假设）" >&2
    exit 1
    ;;
esac

echo "== 核对供应商产物（二进制侧只认：包 sha256 + 签名 + DLL sha256） =="
python3 "$PROVIDER_TOOL" verify --out "$PROVIDER_OUT" --lock "$PROVIDER_LOCK"

echo "== 第三方许可（每个 MSYS2 包一份 + 第三方清单） =="
THIRD_PARTY="$WORK/third-party"
mkdir -p "$THIRD_PARTY"
python3 "$PROVIDER_TOOL" licenses --out "$PROVIDER_OUT" --lock "$PROVIDER_LOCK" \
    --lock-rel "$MPV_PROVIDER_LOCK_REL" \
    --dest "$THIRD_PARTY/licenses/msys2" --third-party "$THIRD_PARTY/THIRD-PARTY.md"

echo "== 组 SDK（头文件 + import library + libmpv-2.dll） =="
# 链接头文件与 import library 来自同一个 SDK；libmpv-2.dll 从验证过的 runtime/ 取，
# 保证「编进去的头文件」与「随包发的 DLL」是同一份 lock 下的同一次产物。
MPV_DIR="$WORK/mpv-sdk"
mkdir -p "$MPV_DIR"
cp -r "$PROVIDER_OUT/sdk/include" "$MPV_DIR/include"
cp "$PROVIDER_OUT/sdk/libmpv.dll.a" "$MPV_DIR/libmpv.dll.a"
cp "$PROVIDER_OUT/runtime/libmpv-2.dll" "$MPV_DIR/libmpv-2.dll"
if ! check_mpv_sdk "$MPV_DIR"; then
    echo "错误：SDK 布局不完整，拒绝继续" >&2
    exit 1
fi
echo "MPV_DIR=${MPV_DIR}（include/ + libmpv.dll.a + libmpv-2.dll）"

echo "== 找 MSVC 工具 =="
find_msvc_tool() {
    local want="$1" root="" p=""
    if [ -n "${VCINSTALLDIR:-}" ] && [ -f "$VCINSTALLDIR/bin/Hostx64/x64/$want" ]; then
        printf '%s' "$VCINSTALLDIR/bin/Hostx64/x64/$want"
        return 0
    fi
    local vswhere="/c/Program Files (x86)/Microsoft Visual Studio/Installer/vswhere.exe"
    if [ -x "$vswhere" ]; then
        root="$("$vswhere" -latest -products '*' \
            -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 \
            -property installationPath 2>/dev/null | head -n1 || true)"
        if [ -n "$root" ]; then
            p="$(ls -d "$root"/VC/Tools/MSVC/*/bin/Hostx64/x64 2>/dev/null | sort | tail -n1)/$want"
            if [ -f "$p" ]; then
                printf '%s' "$p"
                return 0
            fi
        fi
    fi
    for p in \
        "/c/Program Files/Microsoft Visual Studio"/*/VC/Tools/MSVC/*/bin/Hostx64/x64/$want \
        "/c/Program Files (x86)/Microsoft Visual Studio"/*/VC/Tools/MSVC/*/bin/Hostx64/x64/$want; do
        if [ -f "$p" ]; then
            printf '%s' "$p"
            return 0
        fi
    done
    return 0
}

# 找 vcvars64.bat：冒烟要用 cl 编译真实 mpv/client.h，而 cl 不在 PATH 上，只能先进
# MSVC 开发环境。找不到就明确报错（上面的 find_msvc_tool 只找 lib.exe/llvm-dlltool）。
find_vcvars64() {
    local bat="" root=""
    if [ -n "${VCINSTALLDIR:-}" ]; then
        bat="${VCINSTALLDIR%/}/Auxiliary/Build/vcvars64.bat"
        if [ -f "$bat" ]; then
            printf '%s' "$bat"
            return 0
        fi
    fi
    local vswhere="/c/Program Files (x86)/Microsoft Visual Studio/Installer/vswhere.exe"
    if [ -x "$vswhere" ]; then
        root="$("$vswhere" -latest -products '*' \
            -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 \
            -property installationPath 2>/dev/null | head -n1 || true)"
        if [ -n "$root" ] && [ -f "$root/VC/Auxiliary/Build/vcvars64.bat" ]; then
            printf '%s' "$root/VC/Auxiliary/Build/vcvars64.bat"
            return 0
        fi
    fi
    for bat in \
        "/c/Program Files/Microsoft Visual Studio"/*/VC/Auxiliary/Build/vcvars64.bat \
        "/c/Program Files (x86)/Microsoft Visual Studio"/*/VC/Auxiliary/Build/vcvars64.bat; do
        if [ -f "$bat" ]; then
            printf '%s' "$bat"
            return 0
        fi
    done
    return 1
}
LIB_EXE="$(find_msvc_tool lib.exe)"
DLLTOOL="$(find_msvc_tool llvm-dlltool.exe)"
if [ -z "$DLLTOOL" ] && [ -x "/c/Program Files/LLVM/bin/llvm-dlltool.exe" ]; then
    DLLTOOL="/c/Program Files/LLVM/bin/llvm-dlltool.exe"
fi
echo "lib.exe=${LIB_EXE:-（没有）}"
echo "llvm-dlltool=${DLLTOOL:-（没有）}"

echo "== 造 MSVC 能用的链接候选 =="
# 供应商给的是 GNU 的 libmpv.dll.a（没有 MSVC .lib，见 provider lock 的
# `importlib-msvc` 缺口）。依次试四条路，第一条成功就停；最后一条（直接拿 GNU 的
# .dll.a 当 mpv.lib）在链接期才会暴露问题，所以无论走哪条，后面都有「链接 + 加载冒烟」
# 兜底判定。
LIB_CANDIDATE=""
MACHINE_DEF=""
if python3 "$PE_TOOL" def "$MPV_DIR/libmpv-2.dll" >"$WORK/mpv.def" 2>/dev/null; then
    MACHINE_DEF="$WORK/mpv.def"
else
    echo "警告：读不出 libmpv-2.dll 的导出表" >&2
fi

if [ -n "$LIB_EXE" ] && [ -n "$MACHINE_DEF" ]; then
    if "$LIB_EXE" -nologo -def:"$MACHINE_DEF" -machine:x64 -out:"$MPV_DIR/mpv.lib" \
        >/dev/null 2>&1 && [ -s "$MPV_DIR/mpv.lib" ]; then
        LIB_CANDIDATE="MSVC lib.exe（.def → mpv.lib）"
    fi
fi
if [ -z "$LIB_CANDIDATE" ] && [ -n "$DLLTOOL" ] && [ -n "$MACHINE_DEF" ]; then
    rm -f "$MPV_DIR/mpv.lib"
    if "$DLLTOOL" -d "$MACHINE_DEF" -l "$MPV_DIR/mpv.lib" -m i386:x86-64 >/dev/null 2>&1 \
        && [ -s "$MPV_DIR/mpv.lib" ]; then
        LIB_CANDIDATE="llvm-dlltool（.def → mpv.lib）"
    fi
fi
if [ -z "$LIB_CANDIDATE" ]; then
    rm -f "$MPV_DIR/mpv.lib"
    cp "$MPV_DIR/libmpv.dll.a" "$MPV_DIR/mpv.lib"
    LIB_CANDIDATE="上游 libmpv.dll.a 改名 mpv.lib（MSVC 是否接受由冒烟判定）"
fi

if [ ! -s "$MPV_DIR/mpv.lib" ]; then
    echo "错误：没有造出 mpv.lib（lib.exe=${LIB_EXE:-无}，llvm-dlltool=${DLLTOOL:-无}）" >&2
    exit 1
fi
echo "链接候选：${LIB_CANDIDATE}（$(wc -c <"$MPV_DIR/mpv.lib") 字节）"

echo "== 链接 + 加载冒烟（先于整仓编译；C 客户端由真实 mpv/client.h 编译） =="
SMOKE_LIBS="$WORK/smoke"
mkdir -p "$SMOKE_LIBS"
# 冒烟 exe 与**整个扁平闭包**放同一个目录：Windows 找 DLL 的第一顺位就是 exe 同目录，
# 不用碰 PATH，也不会和 runner 上别的 mpv 混淆。libmpv-2.dll 是动态链接的，只放它一个
# 会在加载时报「找不到 avcodec-63.dll」——闭包必须整份在。
cp "$PROVIDER_OUT"/runtime/*.dll "$SMOKE_LIBS/"

# 冒烟客户端必须是 C，且必须 #include 上游 mpv/client.h 再编译链接——只有这样才是在
# 自检「头文件声明」与「mpv.lib + libmpv-2.dll」同一套 ABI。手写 FFI 声明只能证明
# “我自己写对了”：2026-12-02 的 run 46888273578 就是手写 extern 把
# `unsigned long mpv_client_api_version(void)` 写成两个出参，探针读到 0.0 直接 panic。
# Nova 自己的链接与运行由 cargo build + accept.sh 独立验收，这里不代劳。
VCVARS="$(find_vcvars64)" || {
    echo "错误：找不到 vcvars64.bat——没有 MSVC 环境，没法用真实头文件做 ABI 自检" >&2
    exit 1
}
# 落成 .bat 再执行，而不是把一长串塞进 cmd //c：路径里的空格与引号在 Git Bash → cmd
# 之间极易错位。.bat 里一律用 cygpath -w 的 Windows 路径，且任何路径都不以反斜杠结尾
# （结尾的 \" 会把引号转义掉，后面的参数全乱）。
SMOKE_BAT="$WORK/build-smoke.bat"
{
    printf '@echo off\r\n'
    printf 'call "%s" >nul 2>&1\r\n' "$VCVARS"
    printf 'if errorlevel 1 exit /b 1\r\n'
    printf 'cl /nologo /W3 /I"%s" /Fo"%s" /Fe"%s" "%s" /link /LIBPATH:"%s" mpv.lib\r\n' \
        "$(cygpath -w "$MPV_DIR/include")" \
        "$(cygpath -w "$SMOKE_LIBS/link-smoke.obj")" \
        "$(cygpath -w "$SMOKE_LIBS/link-smoke.exe")" \
        "$(cygpath -w "$LINK_SMOKE_C")" \
        "$(cygpath -w "$MPV_DIR")"
} >"$SMOKE_BAT"
if ! cmd //c "$(cygpath -w "$SMOKE_BAT")" >"$WORK/smoke-link.log" 2>&1; then
    echo "错误：链接冒烟失败——Windows 包在链接这一步就出不去，别出包。最后 30 行：" >&2
    tail -n 30 "$WORK/smoke-link.log" >&2
    exit 1
fi
if ! SMOKE_OUT="$("$SMOKE_LIBS/link-smoke.exe")"; then
    echo "错误：冒烟程序退出非 0（libmpv-2.dll 加载或符号解析失败）" >&2
    exit 1
fi
echo "$SMOKE_OUT"
case "$SMOKE_OUT" in
*"link-smoke ok: libmpv "*) ;;
*)
    echo "错误：冒烟输出不符合预期：${SMOKE_OUT}" >&2
    exit 1
    ;;
esac

echo "== 预取依赖（不带 key：联网只发生在这一步） =="
# 预取放在编译前、且此时环境里已经没有 key：后面 `--offline` 的编译不再碰网络，
# key 也只在那一条命令的前缀里出现一次。
cargo fetch --locked --target x86_64-pc-windows-msvc

echo "== 编译 nova-app（--release，--locked --offline） =="
export NOVA_MPV_LIB_DIR="$MPV_DIR"
export RUSTFLAGS="${RUSTFLAGS:-} -C target-feature=+crt-static -L native=$MPV_DIR"
TARGET_DIR="${CARGO_TARGET_DIR:-target}"
if [ "$KEY_MODE" = "builtin" ]; then
    # key 只以**命令前缀赋值**交给这一条 cargo：cargo 及其子进程拿得到，命令一结束
    # 就从环境里消失；不 export 到脚本作用域，不写进 argv。
    NOVA_TMDB_KEY="$NOVA_TMDB_KEY_PRIVATE" \
        cargo build --release --locked --offline -p nova-app \
        --target x86_64-pc-windows-msvc -j "$JOBS"
else
    cargo build --release --locked --offline -p nova-app \
        --target x86_64-pc-windows-msvc -j "$JOBS"
fi
# 编译结束**不**在这里销毁私有副本：后面的 key 落点检查（builtin 的文件描述符
# 对比）与 build-report 的非敏感 marker 还要用它；用完在脚本末尾统一销毁。
EXE="$TARGET_DIR/x86_64-pc-windows-msvc/release/nova-desktop.exe"
if [ ! -f "$EXE" ]; then
    echo "错误：找不到 $EXE" >&2
    exit 1
fi

echo "== 收集产物（先落暂存目录，最后只出命名包） =="
# 布局：nova-desktop.exe 与**全部 140 个 DLL 平铺在同一目录**（Windows 的 DLL 搜索
# 顺序里 exe 同目录优先；扁平化正是 provider lock 的 runtime 形态），外加许可与
# SHA256SUMS。不能只拷 libmpv-2.dll——那样动态闭包不完整，一启动就缺 avcodec 之类。
STAGE="$WORK/stage"
mkdir -p "$STAGE"
install -m 0755 "$EXE" "$STAGE/nova-desktop.exe"
for dll in "$PROVIDER_OUT"/runtime/*.dll; do
    install -m 0644 "$dll" "$STAGE/$(basename "$dll")"
done
mkdir -p "$STAGE/licenses"
cp -a "$THIRD_PARTY/licenses/msys2" "$STAGE/licenses/msys2"
install -m 0644 "$THIRD_PARTY/THIRD-PARTY.md" "$STAGE/THIRD-PARTY.md"
install -m 0644 "$ROOT/LICENSE" "$STAGE/LICENSE"
install -m 0644 "$ROOT/crates/nova-ui/ui/assets/tmdb-logo.NOTICE" "$STAGE/tmdb-logo.NOTICE"
install -m 0644 "$ROOT/crates/nova-ui/ui/assets/tmdb-logo.svg" "$STAGE/tmdb-logo.svg"
(cd "$STAGE" && {
    sha256sum nova-desktop.exe *.dll LICENSE THIRD-PARTY.md tmdb-logo.NOTICE tmdb-logo.svg
    find licenses -type f -print0 | sort -z | xargs -0 -r sha256sum
} >SHA256SUMS)

echo "== 依赖闭包（随包 DLL + System32） =="
SYS32="$(cygpath -u "${SystemRoot:-C:\\Windows}")/System32"
if [ ! -d "$SYS32" ]; then
    echo "错误：找不到 System32（${SYS32}）" >&2
    exit 1
fi
# 全部随包 PE 都当根：只从 exe + libmpv-2.dll 出发会漏掉「谁也没导入、但确实在包里」
# 的 DLL——门禁要求对包内全部 PE 都给出解析结果。
CLOSURE_ROOTS=("$STAGE/nova-desktop.exe")
for dll in "$STAGE"/*.dll; do
    CLOSURE_ROOTS+=("$dll")
done
if ! python3 "$PE_TOOL" closure "${CLOSURE_ROOTS[@]}" \
    --bundle "$STAGE" --system "$SYS32"; then
    echo "错误：依赖闭包有未解析的 DLL——包里缺文件或系统依赖名不对，拒绝出包" >&2
    exit 1
fi

echo "== key 落点检查（内建 key 必须在二进制里） =="
# 注入方式（已核对 crates/nova-app）：build.rs 读 NOVA_TMDB_KEY、按 tmdb_key_shape 校验
# 形状（**不回显值/长度/前缀**），`src/tmdb_key.rs` 用 `option_env!("NOVA_TMDB_KEY")`
# 取值并 `str::trim()`；空白 = 不内置。所以 builtin 模式下 key **必须**能在二进制里
# 找到——找不到就说明注入根本没发生，包是错的。
# 对齐 release.yml 的「Verify key in AppImage」：key 只经进程替换喂给 grep（文件描述符），
# 不进 argv、不回显。builtin 之外的模式不查二进制（那两个模式本来就不注入）。
if [ "$KEY_MODE" = "builtin" ]; then
    key="${NOVA_TMDB_KEY_PRIVATE:-}"
    key="${key#"${key%%[![:space:]]*}"}"
    key="${key%"${key##*[![:space:]]}"}"
    if [ -z "$key" ]; then
        echo "::error::--key-mode builtin 但 NOVA_TMDB_KEY 是空白" >&2
        exit 1
    fi
    if ! grep -qF -f <(printf '%s' "$key") "$STAGE/nova-desktop.exe"; then
        echo "::error::二进制里没有当前的 TMDB_KEY——内建 key 必须在包里，这正是内建的含义" >&2
        exit 1
    fi
    echo "内建 key 已在二进制里（不回显值、不回显长度）"
    unset key
fi

echo "== 打命名包 =="
PKG_NAME="nova-${APP_VERSION}-windows-x64.zip"
DIST_ABS="$(cd "$DIST_DIR" && pwd)"
if (cd "$STAGE" && 7z a -tzip -y "$(cygpath -w "${DIST_ABS}/${PKG_NAME}")" \
    nova-desktop.exe *.dll LICENSE THIRD-PARTY.md licenses \
    tmdb-logo.NOTICE tmdb-logo.svg SHA256SUMS >/dev/null); then
    :
else
    echo "错误：打 zip 失败" >&2
    exit 1
fi
if [ ! -f "$DIST_DIR/$PKG_NAME" ]; then
    echo "错误：$DIST_DIR/$PKG_NAME 没生成" >&2
    exit 1
fi
(cd "$DIST_DIR" && sha256sum "$PKG_NAME" >"${PKG_NAME}.sha256")

echo "== 非敏感标记与报告 =="
MARKER="$(marker_for "$KEY_MODE")"
echo "$MARKER"
MSYS_STATS="$(python3 "$PROVIDER_TOOL" summary --lock "$PROVIDER_LOCK")"
MSYS_PACKAGES="$(printf '%s\n' "$MSYS_STATS" | sed -n 's/^msys2_packages=//p')"
MSYS_DLLS="$(printf '%s\n' "$MSYS_STATS" | sed -n 's/^msys2_dlls=//p')"
echo "MSYS2 闭包：${MSYS_PACKAGES} 个包 / ${MSYS_DLLS} 个 DLL"
REPORT="$DIST_DIR/build-report.txt"
{
    echo "nova-windows-x64 构建报告（非敏感：不含 key 的值/长度/前缀）"
    echo "version=${APP_VERSION}"
    echo "target=x86_64-pc-windows-msvc"
    echo "package=${PKG_NAME}"
    echo "libmpv=${MPV_VERSION}"
    echo "libmpv_provider=${MPV_PROVIDER}"
    echo "libmpv_package=${MPV_PACKAGE}"
    echo "libmpv_provider_lock=${MPV_PROVIDER_LOCK_REL}"
    echo "libmpv_provider_lock_sha256=$(pin mpv_provider_lock_sha256)"
    echo "libmpv_builder=$(pin mpv_builder_repo)@$(pin mpv_builder_recipe_commit)"
    echo "libmpv_source=$(pin mpv_source_repo)@$(pin mpv_source_rev)"
    echo "msys2_packages=${MSYS_PACKAGES}"
    echo "msys2_dlls=${MSYS_DLLS}"
    echo "fetch_rc=${FETCH_RC}（1 = 产物完整但 release_blocking（源码侧），0 = 无阻塞）"
    echo "link_candidate=${LIB_CANDIDATE}"
    echo "closure=pe.py: 包内全部 PE 递归 + System32 只验存在"
    echo "licenses=licenses/msys2/<pkg>/ + THIRD-PARTY.md（第三方清单，含 lock sha256）"
    echo "key_marker=${MARKER}"
    echo "signature=none（无 Authenticode、无公证，不绕过系统防护）"
    echo "runner_label=windows-2025"
} >"$REPORT"
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
    {
        echo "### Windows x64 原生包（未发布，仅 artifact）"
        echo ""
        echo "- 包：\`${PKG_NAME}\` + \`${PKG_NAME}.sha256\`"
        echo "- 版本：${APP_VERSION}"
        echo "- libmpv：${MPV_VERSION}（MSYS2 UCRT64 \`${MPV_PACKAGE}\`，${MSYS_PACKAGES} 包 / ${MSYS_DLLS} DLL）"
        echo "- 供应商 lock：\`${MPV_PROVIDER_LOCK_REL}\`（sha256 \`$(pin mpv_provider_lock_sha256)\`）"
        echo "- 链接候选：${LIB_CANDIDATE}"
        echo "- key 标记（非敏感）：\`${MARKER}\`（本次无密钥预检，不接 secrets）"
        echo "- 架构：x86_64（windows-2025 / x86_64-pc-windows-msvc）"
        echo ""
        echo "本产物**没有** Authenticode 发行者签名，也没有公证；不绕过任何系统安全防护。"
        echo "第三方组件与源码获取方式见包内 \`THIRD-PARTY.md\` 与 \`licenses/msys2/\`。"
    } >>"$GITHUB_STEP_SUMMARY"
fi

echo "完成：$DIST_DIR/$PKG_NAME + ${PKG_NAME}.sha256 + build-report.txt"

# 最后一处使用已经结束：销毁私有副本（它全程未导出，子进程从来都看不到）。
unset NOVA_TMDB_KEY_PRIVATE
