#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# Windows x64 原生包验收：先把**命名最终包**解出来，再对解包结果做检查——验的是真正
# 要发的那份字节，不是构建机上的临时目录。所有检查跑完再汇总，避免只看到第一个红灯。
#
#   0. 包本身    nova-*-windows-x64.zip 存在，外层 .sha256 能对上            [门禁]
#   1. 架构      exe 与随包 DLL 的 PE machine 必须是 x86_64（只读）         [门禁]
#   2. 依赖闭包  **包内全部 PE** + System32 全部解析得到（只读、不下载）    [门禁]
#   3. 包内清单  SHA256SUMS 自校验（只读）                                  [门禁]
#   4. 许可文件  LICENSE / THIRD-PARTY.md / NOTICE / SVG 齐全；
#   4a. MSYS2 许可  licenses/msys2/<pkg>/ 每个包都有非空目录 + INDEX.tsv 行数一致，
#                THIRD-PARTY.md 必须指向 pins 里钉死的 provider lock sha256
#   4b. 软件 GL  给了 --gl-shim 时：包（zip 与解包目录）里不得出现 mesa_dlls 里的
#                DLL（opengl32.dll / libgallium_wgl.dll）；shim 里必须有 pin 列出的 DLL；
#                运行目录（= 包内文件 + shim DLL）必须能按包内 SHA256SUMS 原样复核通过
#                [门禁]
#                没给 --gl-shim 时什么都不注入（本机有真 GL 才可能过 GUI）。
#   ─── 执行门禁：0~3 任一失败就**不执行被测二进制**（不跑 --version / 用法 /
#       GUI / 播放冒烟）。哈希不通过不能只 fail++ 就继续往下跑。
#   5. 版本      nova-desktop.exe --version 能出、含工作区版本              [执行]
#   6. 用法错误  未知参数必须报 USAGE 且退出非 0（docs/testing.md 的用例）   [执行]
#   7. 签名状态  只**报告**有没有 Authenticode 签名（我们不签，也不绕过校验）
#   8. GUI 启动  起进程、等原生窗口句柄出现、确认还活着，再优雅关闭
#                （有 --gl-shim 时从**运行目录**启动，子进程内 GALLIUM_DRIVER=llvmpipe）
#                ——**这只是启动验收，不是播放证据**（窗口句柄 + --version 都不算）
#   9. 播放证据  只认 packaging/windows-smoke/windows-smoke.sh：
#                selftest → capability → run --binary <解包产物> --report <json>。
#                门禁关闭时直接红（不执行）；blocked(2) 明确记录、不算通过；
#                退出 0 **且** report 是本次运行、schema 正确、verdict.passed=true
#                才记绿。不创建任何调试端点，report 还要自证 debug_socket_used=false。
#
# 退出码：0 全过；1 有失败项。
#
# --gl-shim <dir>：把 Mesa llvmpipe 的 DLL 注入到**单独的运行副本**里（目录 = 包内
#   文件 + shim DLL），GUI / 播放冒烟都从副本启动。软件 GL 只用于验收，**不随包
#   分发**：包里有 opengl32.dll 直接判失败。没给这个选项、GUI 又因为
#   「OpenGL 2.0 driver」退出时，结论记 blocked（本机无 OpenGL ≥ 2.0），仍计入失败。

set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."

usage() {
    cat <<'USAGE'
usage: accept.sh [--dist <dir>] [--package <zip>] [--require-playback-smoke] [--no-gui]
                 [--gl-shim <dir>] [--smoke-report <json>]

  --dist <dir>               放包的目录，默认 dist（里面找唯一的 nova-*-windows-x64.zip）
  --package <zip>            直接指定要验的包
  --require-playback-smoke   要求播放证据（windows-smoke：selftest + capability + run，
                             缺脚本 / blocked / report 不合格都红）
  --no-gui                   跳过 GUI 启动检查（只在没有桌面会话时才允许用）
  --smoke-report <json>      播放冒烟报告写到哪（默认 $RUNNER_TEMP/windows-smoke.json）
  --gl-shim <dir>            软件 GL（Mesa llvmpipe）DLL 目录，见 packaging/windows/
                             mesa-shim.sh；只在临时运行副本里注入，不随包分发
USAGE
}

DIST_DIR="dist"
PACKAGE=""
REQUIRE_SMOKE=0
DO_GUI=1
GL_SHIM=""
SMOKE_REPORT_ARG=""

while [ $# -gt 0 ]; do
    case "$1" in
    --dist)
        DIST_DIR="${2:?--dist 需要一个路径}"
        shift 2
        ;;
    --package)
        PACKAGE="${2:?--package 需要一个路径}"
        shift 2
        ;;
    --require-playback-smoke)
        REQUIRE_SMOKE=1
        shift
        ;;
    --no-gui)
        DO_GUI=0
        shift
        ;;
    --gl-shim)
        GL_SHIM="${2:?--gl-shim 需要一个目录}"
        shift 2
        ;;
    --smoke-report)
        SMOKE_REPORT_ARG="${2:?--smoke-report 需要一个路径}"
        shift 2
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

FAILURES=0
# 执行门禁：前置（哈希 / 架构 / 闭包）全过才允许跑被测二进制。
EXEC_GATE=1
ok() { printf 'OK   %s\n' "$*"; }
fail() {
    printf 'xx   %s\n' "$*" >&2
    FAILURES=$((FAILURES + 1))
}
gate_fail() {
    fail "$1"
    EXEC_GATE=0
}

# ---- --gl-shim 校验（在动包之前）----
# 不完整的 shim 不许静默降级成“没注入”：一次也不执行 GUI，直接红。
# DLL 清单以 packaging/windows/mesa-pins.lock 的 mesa_dlls 为唯一事实来源
# （mesa-shim.sh 取的也是那几个），这里不另外写一份。
MESA_PINS="packaging/windows/mesa-pins.lock"
GL_DLLS=""
GL_VERSION=""
GL_INJECT=0
if [ -n "$GL_SHIM" ]; then
    if [ ! -d "$GL_SHIM" ]; then
        echo "错误：--gl-shim 的目录不存在：${GL_SHIM}" >&2
        exit 1
    fi
    if [ ! -f "$MESA_PINS" ]; then
        echo "错误：缺 ${MESA_PINS}，不知道软件 GL 该注入哪几个 DLL" >&2
        exit 1
    fi
    GL_DLLS="$(awk '$1 == "mesa_dlls" { $1 = ""; sub(/^ /, ""); print; exit }' "$MESA_PINS")"
    if [ -z "$GL_DLLS" ]; then
        echo "错误：${MESA_PINS} 里没有 mesa_dlls，不知道软件 GL 该注入哪几个 DLL" >&2
        exit 1
    fi
    GL_VERSION="$(head -n 1 "$GL_SHIM/mesa-version.txt" 2>/dev/null | tr -d '\r\n')"
    if [ -z "$GL_VERSION" ]; then
        echo "错误：${GL_SHIM} 缺 mesa-version.txt（mesa-shim.sh fetch 会写它）" >&2
        echo "      没有版本就不注入：报告里说不清注入的是哪一版，不如不绿" >&2
        exit 1
    fi
    GL_MISSING=""
    for dll in $GL_DLLS; do
        [ -f "$GL_SHIM/$dll" ] || GL_MISSING="${GL_MISSING} ${dll}"
    done
    if [ -n "$GL_MISSING" ]; then
        echo "错误：--gl-shim 目录缺 DLL：${GL_MISSING# }（清单：${MESA_PINS} 的 mesa_dlls）" >&2
        echo "      不注入不完整的 shim，也不假装“没传 --gl-shim”" >&2
        exit 1
    fi
    GL_INJECT=1
fi

# 找命名最终包（只能有一个，多了就分不清在验哪份）。
PKG_ZIP="$PACKAGE"
if [ -z "$PKG_ZIP" ]; then
    matches=()
    for f in "$DIST_DIR"/nova-*-windows-x64.zip; do
        [ -f "$f" ] && matches+=("$f")
    done
    if [ "${#matches[@]}" -eq 1 ]; then
        PKG_ZIP="${matches[0]}"
    elif [ "${#matches[@]}" -eq 0 ]; then
        echo "错误：$DIST_DIR 里没有 nova-*-windows-x64.zip（先跑 build.sh）" >&2
        exit 1
    else
        echo "错误：$DIST_DIR 里有 ${#matches[@]} 个包，分不清验哪份" >&2
        exit 1
    fi
fi
if [ ! -f "$PKG_ZIP" ]; then
    echo "错误：$PKG_ZIP 不存在" >&2
    exit 1
fi

echo "== 0) 包与外层 sha256 =="
PKG_BASE="$(basename "$PKG_ZIP")"
PKG_PARENT="$(cd "$(dirname "$PKG_ZIP")" && pwd)"
SHA_FILE="${PKG_ZIP}.sha256"
if [ ! -f "$SHA_FILE" ]; then
    gate_fail "缺 ${PKG_BASE}.sha256"
elif (cd "$PKG_PARENT" && sha256sum -c "$(basename "$SHA_FILE")" >/dev/null 2>&1); then
    ok "外层 .sha256 自校验通过：${PKG_BASE}"
else
    gate_fail "外层 .sha256 校验失败：${PKG_BASE}"
fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
PKG_DIR="$WORK/pkg"
mkdir -p "$PKG_DIR"
if command -v 7z >/dev/null 2>&1; then
    7z x -y -o"$PKG_DIR" "$PKG_ZIP" >/dev/null || gate_fail "解包失败：${PKG_ZIP}"
else
    gate_fail "缺 7z，解不了包"
fi

EXE="$PKG_DIR/nova-desktop.exe"
if [ ! -f "$EXE" ]; then
    echo "错误：解包后没有 $EXE" >&2
    exit 1
fi

echo "== 0b) 包本身不得含软件 GL（opengl32.dll / libgallium_wgl.dll 只许进运行副本） =="
# 软件 GL 是**验收夹具**，不是产品依赖：它一旦进了发布包，就是在拿别人的渲染器
# 顶替产品自己的产物。查的 DLL 名以 mesa-pins.lock 的 `mesa_dlls` 为唯一事实来源
# （shim 就是那两个；漏查一个就等于给「shim 混进包」留了后门），zip 条目与解包目录
# 都查（大小写不敏感）。MSYS2 闭包里**没有** opengl32/libgallium（GL 走系统
# opengl32.dll，由显卡驱动提供），所以这条不会误伤真实依赖。
GL_NAMES="$(awk '$1 == "mesa_dlls" { $1 = ""; sub(/^ /, ""); print; exit }' "$MESA_PINS" 2>/dev/null)"
[ -n "$GL_NAMES" ] || GL_NAMES="opengl32.dll"
GL_IN_PKG=""
for gl_name in $GL_NAMES; do
    if 7z l "$PKG_ZIP" 2>/dev/null | grep -qiF "$gl_name"; then
        GL_IN_PKG="${GL_IN_PKG:-}${GL_IN_PKG:+、}zip 条目 ${gl_name}"
    fi
    if find "$PKG_DIR" -iname "$gl_name" -print -quit 2>/dev/null | grep -q .; then
        GL_IN_PKG="${GL_IN_PKG:-}${GL_IN_PKG:+、}解包目录 ${gl_name}"
    fi
done
if [ -n "$GL_IN_PKG" ]; then
    gate_fail "包里出现软件 GL 的 DLL（${GL_IN_PKG}）——软件 GL 只许注入验收运行副本，绝不随包分发"
else
    ok "包（zip 条目 + 解包目录）不含软件 GL 的 DLL（${GL_NAMES}）"
fi

APP_VERSION="$(awk -F'"' '/^version/ { print $2; exit }' Cargo.toml)"
PE_TOOL="packaging/windows/pe.py"

echo "== 1) 架构（只读 PE 头，不执行） =="
for f in "$PKG_DIR/nova-desktop.exe" "$PKG_DIR/libmpv-2.dll"; do
    if [ ! -f "$f" ]; then
        gate_fail "缺 $(basename "$f")"
        continue
    fi
    got="$(python3 "$PE_TOOL" machine "$f" 2>/dev/null)"
    if [ "$got" = "x86_64" ]; then
        ok "$(basename "$f") 是 x86_64"
    else
        gate_fail "$(basename "$f") 的架构是 '${got:-（读不出）}'，期望 x86_64"
    fi
done

echo "== 2) 依赖闭包（只读，不下载、不改系统） =="
# 包内**全部 PE** 都当根：libmpv 现在是动态链接的 140 个 DLL 的扁平闭包，只从
# exe + libmpv-2.dll 出发会漏掉「谁也没导入、但确实在包里」的 DLL。api-set
# （api-ms-win-* / ext-ms-*）由 pe.py 让真实系统加载器判定。
SYS32="$(cygpath -u "${SystemRoot:-C:\\Windows}")/System32"
CLOSURE_ROOTS=("$EXE")
for dll in "$PKG_DIR"/*.dll; do
    [ -f "$dll" ] && CLOSURE_ROOTS+=("$dll")
done
if python3 "$PE_TOOL" closure "${CLOSURE_ROOTS[@]}" \
    --bundle "$PKG_DIR" --system "$SYS32" >/dev/null; then
    ok "包内全部 PE（${#CLOSURE_ROOTS[@]} 个根）+ System32 全部解析"
else
    gate_fail "依赖闭包有未解析项（见上面的未解析行）"
fi

echo "== 3) 包内校验清单 SHA256SUMS（只读） =="
if [ -f "$PKG_DIR/SHA256SUMS" ]; then
    if (cd "$PKG_DIR" && sha256sum -c SHA256SUMS >/dev/null 2>&1); then
        ok "SHA256SUMS 自校验通过"
    else
        gate_fail "SHA256SUMS 自校验失败"
    fi
else
    gate_fail "缺包内 SHA256SUMS"
fi

echo "== 4) 许可文件 =="
for f in LICENSE THIRD-PARTY.md tmdb-logo.NOTICE tmdb-logo.svg; do
    if [ -f "$PKG_DIR/$f" ]; then
        ok "有 $f"
    else
        fail "缺 $f"
    fi
done

# 4a) 每个 MSYS2 包的许可正文都要随包（build.sh 从已验签的 .pkg.tar.zst 里抽）。
#     没有它 = 140 个 DLL 的许可义务没人履行；也不许拿一个空目录充数。
LIC_ROOT="$PKG_DIR/licenses/msys2"
LIC_DIRS=0
LIC_EMPTY=""
if [ -d "$LIC_ROOT" ]; then
    for d in "$LIC_ROOT"/*/; do
        [ -d "$d" ] || continue
        LIC_DIRS=$((LIC_DIRS + 1))
        if ! find "$d" -type f -print -quit 2>/dev/null | grep -q .; then
            LIC_EMPTY="${LIC_EMPTY} $(basename "$d")"
        fi
    done
fi
if [ "$LIC_DIRS" -eq 0 ]; then
    fail "缺 licenses/msys2/<pkg>/（每个 MSYS2 包的许可正文都要随包）"
elif [ -n "$LIC_EMPTY" ]; then
    fail "licenses/msys2 下这些包的目录是空的：${LIC_EMPTY# }"
else
    ok "licenses/msys2 有 ${LIC_DIRS} 个包的许可目录，且都不是空的"
fi
# 机器可读索引必须与目录一一对应（少一行 = 有包没交代来源）。
LIC_INDEX="$LIC_ROOT/INDEX.tsv"
if [ -f "$LIC_INDEX" ]; then
    LIC_ROWS=$(( $(wc -l <"$LIC_INDEX") - 1 ))
    if [ "$LIC_ROWS" -eq "$LIC_DIRS" ]; then
        ok "licenses/msys2/INDEX.tsv 的 ${LIC_ROWS} 行与目录数一致"
    else
        fail "licenses/msys2/INDEX.tsv 有 ${LIC_ROWS} 行，但目录有 ${LIC_DIRS} 个"
    fi
else
    fail "缺 licenses/msys2/INDEX.tsv（包名 / 版本 / license / 签名指纹 / 正文路径）"
fi
# 第三方清单必须指向**同一把** provider lock（pins 里钉死的 sha256），否则清单
# 可能来自另一份闭包。
if [ -f "$PKG_DIR/THIRD-PARTY.md" ]; then
    LOCK_SHA="$(awk '$1 == "mpv_provider_lock_sha256" { print $2; exit }' packaging/windows/pins.lock 2>/dev/null)"
    if [ -z "$LOCK_SHA" ]; then
        fail "读不出 packaging/windows/pins.lock 的 mpv_provider_lock_sha256"
    elif ! grep -qF "$LOCK_SHA" "$PKG_DIR/THIRD-PARTY.md"; then
        fail "THIRD-PARTY.md 没有指向 pins 钉死的 provider lock（${LOCK_SHA}）"
    else
        ok "THIRD-PARTY.md 指向 pins 钉死的 provider lock"
    fi
fi

echo "== 4b) 运行目录（软件 GL 注入，仅测试副本） =="
# 运行目录 = **包内文件的副本** + shim DLL。复制完再按包内 SHA256SUMS 复核一遍：
# 注入只能**新增** DLL，不能改动包内任何一个字节（否则包就不是刚验的那份了）。
RUN_DIR="$PKG_DIR"
RUN_EXE="$EXE"
if [ "$GL_INJECT" -ne 1 ]; then
    echo "未传 --gl-shim：不注入软件 GL（运行目录就是包内目录）"
elif [ "$EXEC_GATE" -ne 1 ]; then
    # 前置（含「包里不许有 opengl32.dll」）已经红了：不执行二进制，也就没必要注入。
    echo "跳过（执行门禁关闭）"
else
    RUN_DIR="$WORK/run"
    mkdir -p "$RUN_DIR"
    cp -a "$PKG_DIR/." "$RUN_DIR/"
    INJECTED=0
    # 整个 shim 目录里的 DLL 都拷：mesa-shim.sh 已把 shim 做成“正好 pin 的那几份”，
    # 但万一以后 shim 里多出同名的包内 DLL（比如 libmpv-2.dll），下面这次
    # SHA256SUMS 复核会当场把它抓出来，不会默默用第三方字节顶替产品依赖。
    for shim_dll in "$GL_SHIM"/*.dll; do
        [ -f "$shim_dll" ] || continue
        cp "$shim_dll" "$RUN_DIR/$(basename "$shim_dll")"
        INJECTED=$((INJECTED + 1))
    done
    RUN_EXE="$RUN_DIR/nova-desktop.exe"
    ok "运行目录 = 包内文件 + 软件 GL shim（${INJECTED} 个 DLL）: ${RUN_DIR}"
    if [ ! -f "$RUN_DIR/SHA256SUMS" ]; then
        gate_fail "运行目录里没有包内 SHA256SUMS，无法核对注入后的字节"
    elif (cd "$RUN_DIR" && sha256sum -c SHA256SUMS >/dev/null 2>&1); then
        ok "SHA256SUMS 在运行目录上复核通过（exe 与包内文件字节仍与包一致）"
    else
        gate_fail "运行目录 SHA256SUMS 复核失败（注入改动了包内文件？）"
    fi
    ok "GL：注入软件 GL（Mesa llvmpipe ${GL_VERSION}，仅测试副本，不随包分发）"
fi

echo "== 执行门禁 =="
if [ "$EXEC_GATE" -eq 1 ]; then
    ok "前置（外层 sha256 / 架构 / 闭包 / 包内 SHA256SUMS）全过 → 允许执行二进制"
else
    echo "前置校验未过：**不执行**被测二进制（跳过 --version / 用法 / GUI / 播放冒烟）" >&2
fi

echo "== 5) 版本（执行） =="
if [ "$EXEC_GATE" -ne 1 ]; then
    echo "跳过（执行门禁关闭）"
else
    VERSION_OUT="$("$EXE" --version 2>&1)"
    VERSION_RC=$?
    if [ $VERSION_RC -ne 0 ]; then
        fail "--version 退出码 ${VERSION_RC}：${VERSION_OUT}"
    elif [ "$(printf '%s' "$VERSION_OUT" | tr -d '\r')" = "nova-desktop ${APP_VERSION}" ]; then
        # 与 crates/nova-app/src/lib.rs（`nova-desktop {CARGO_PKG_VERSION}`）及
        # linux-candidate/accept-appimage.sh 同一口径：整行精确相等。
        ok "--version → ${VERSION_OUT}"
    else
        fail "--version 输出不是 'nova-desktop ${APP_VERSION}'：${VERSION_OUT}"
    fi
fi

echo "== 6) 用法错误（执行） =="
if [ "$EXEC_GATE" -ne 1 ]; then
    echo "跳过（执行门禁关闭）"
else
    USAGE_OUT="$("$EXE" --definitely-not-a-real-flag 2>&1)"
    USAGE_RC=$?
    if [ $USAGE_RC -eq 0 ]; then
        fail "未知参数竟然退出 0"
    elif printf '%s' "$USAGE_OUT" | grep -qF "nova-desktop — Nova 桌面应用" \
        && printf '%s' "$USAGE_OUT" | grep -qF "未知选项"; then
        # 产品的 USAGE 文本（crates/nova-app/src/args.rs）首行 + 错误说明都要在。
        ok "未知参数 → 退出 ${USAGE_RC}、打印用法与「未知选项」"
    else
        fail "未知参数的输出里没有用法文本或「未知选项」：${USAGE_OUT}"
    fi
fi

echo "== 7) 签名状态（只报告，不作为通过条件） =="
SIG_LINE="$(powershell -NoProfile -Command "
\$s = Get-AuthenticodeSignature -FilePath '$(cygpath -w "$EXE")'
Write-Output ('Status=' + \$s.Status + '; Signer=' + \$(if (\$s.SignerCertificate) { \$s.SignerCertificate.Subject } else { 'none' }))
" 2>/dev/null | tr -d '\r' | tail -n1 || true)"
echo "Authenticode: ${SIG_LINE:-（读不到）} —— 本产物不带发行者签名，属预期"
if printf '%s' "$SIG_LINE" | grep -q "Status=NotSigned"; then
    ok "未签名（与「无发布者签名」的口径一致）"
fi

echo "== 8) GUI 启动（只证明能起，不是播放） =="
if [ "$EXEC_GATE" -ne 1 ]; then
    echo "跳过（执行门禁关闭）"
elif [ "$DO_GUI" -eq 0 ]; then
    echo "跳过（--no-gui）"
else
    # 整段在一个 PowerShell 里做：Start-Process 后立刻取 Handle（否则进程退出后
    # ExitCode 读不到），stderr/stdout 落 $WORK，数据目录隔离到 $WORK/gui-data、
    # 凭据只在内存——验收不碰 runner 用户的真实数据目录。输出只有 key=value 行。
    GUI_DATA="$WORK/gui-data"
    mkdir -p "$GUI_DATA"
    GUI_ERR="$WORK/gui.stderr.txt"
    GUI_OUT="$WORK/gui.stdout.txt"
    GUI_PS="$WORK/gui.ps1"
    cat >"$GUI_PS" <<'PS1'
param([string]$Exe, [string]$DataDir, [string]$ErrFile, [string]$OutFile, [string]$WorkDir, [string]$Gallium)
$ErrorActionPreference = 'Stop'
$env:NOVA_DATA_DIR = $DataDir
$env:NOVA_CREDENTIALS = 'memory'
$env:NOVA_LOG = 'info'
# 软件 GL（Mesa llvmpipe）：只在**本进程（子进程树）**里生效，不污染调用方；
# 包与运行目录里不放系统级注册，卸载就是删临时目录。
if ($Gallium) { $env:GALLIUM_DRIVER = $Gallium }
# 工作目录 = 运行目录：DLL 搜索顺序里 exe 所在目录优先，shim 才会被产品加载。
$p = Start-Process -FilePath $Exe -WorkingDirectory $WorkDir -PassThru -RedirectStandardError $ErrFile -RedirectStandardOutput $OutFile
$null = $p.Handle
"pid=$($p.Id)"
$sw = [Diagnostics.Stopwatch]::StartNew()
$h = 0
while ($sw.Elapsed.TotalSeconds -lt 120) {
  $p.Refresh()
  if ($p.HasExited) { break }
  if ($p.MainWindowHandle -ne 0) { $h = $p.MainWindowHandle; break }
  Start-Sleep -Milliseconds 500
}
"window=$h"
"window_after_s=$([int]$sw.Elapsed.TotalSeconds)"
if ($h -ne 0) {
  Start-Sleep -Seconds 5
  $p.Refresh()
  "alive_5s=$(if ($p.HasExited) { 'no' } else { 'yes' })"
}
if ($p.HasExited) {
  "exit_code=$($p.ExitCode)"
  "closed=already-gone"
} else {
  try { $null = $p.CloseMainWindow() } catch { }
  if ($p.WaitForExit(15000)) { "closed=graceful"; "exit_code=$($p.ExitCode)" }
  else { Stop-Process -Id $p.Id -Force; "closed=force-killed" }
}
PS1
    # GALLIUM_DRIVER 只在 GUI 子进程的 PowerShell 里设（见上面的 gui.ps1），
    # accept.sh 自己的环境里不出现它——验收跑完不会留下任何 GL 相关的副作用。
    GUI_GALLIUM=""
    [ "$GL_INJECT" -eq 1 ] && GUI_GALLIUM="llvmpipe"
    GUI_KV="$(powershell -NoProfile -ExecutionPolicy Bypass -File "$(cygpath -w "$GUI_PS")" \
        -Exe "$(cygpath -w "$RUN_EXE")" -DataDir "$(cygpath -w "$GUI_DATA")" \
        -ErrFile "$(cygpath -w "$GUI_ERR")" -OutFile "$(cygpath -w "$GUI_OUT")" \
        -WorkDir "$(cygpath -w "$RUN_DIR")" -Gallium "$GUI_GALLIUM" \
        2>&1 | tr -d '\r' || true)"
    kv() { printf '%s\n' "$GUI_KV" | sed -n "s/^$1=//p" | tail -n1; }
    PID="$(kv pid)"
    HANDLE="$(kv window)"
    ALIVE="$(kv alive_5s)"
    EXIT_CODE="$(kv exit_code)"
    CLOSED="$(kv closed)"
    # 先判断「是不是宿主没有 OpenGL ≥ 2.0」：产品的 FemtoVG 渲染器会明确报
    # 「requires an OpenGL 2.0 driver」（GDI 只给 1.1）。这决定失败文案怎么写——
    # 但**结论仍然是失败**，blocked 只是把原因说清楚，绝不当通过。
    GL_BLOCKED=0
    GL_CONCLUSION=""
    if grep -qiF 'OpenGL 2.0 driver' "$GUI_ERR" "$GUI_OUT" 2>/dev/null; then
        GL_BLOCKED=1
        if [ "$GL_INJECT" -eq 1 ]; then
            GL_CONCLUSION="已注入软件 GL（Mesa llvmpipe ${GL_VERSION}）仍报无 OpenGL ≥2.0——不算通过"
        else
            GL_CONCLUSION="blocked：本机无 OpenGL ≥2.0（不算通过）；用 --gl-shim 注入 Mesa llvmpipe 再验"
        fi
    fi
    GUI_OK=1
    if [ -z "$PID" ]; then
        fail "起不了 nova-desktop 进程：$(printf '%s' "$GUI_KV" | tail -n 5 | tr '\n' ' ')"
        GUI_OK=0
    elif [ -n "$HANDLE" ] && [ "$HANDLE" != "0" ]; then
        ok "窗口出现：HWND=${HANDLE}（pid ${PID}，$(kv window_after_s)s）"
        if [ "$ALIVE" = "yes" ]; then
            ok "窗口进程 5s 后仍存活"
        else
            fail "窗口进程 5s 内退出了（退出码 ${EXIT_CODE:-未知}）${GL_CONCLUSION:+；${GL_CONCLUSION}}"
            GUI_OK=0
        fi
    else
        fail "120s 内没有出现原生窗口（pid ${PID}，退出码 ${EXIT_CODE:-仍在运行}）${GL_CONCLUSION:+；${GL_CONCLUSION}}"
        GUI_OK=0
    fi
    echo "关闭方式：${CLOSED:-（未知）}；退出码：${EXIT_CODE:-（无）}（强制关闭不算失败，记录在这里）"
    if [ "$GUI_OK" -ne 1 ]; then
        # 诊断：产品自己的 stderr 尾部（隔离数据目录、无凭据、无 key）与本地崩溃报告
        # （crash.rs 只写白名单字段）。只进 job 日志，不进 accept-summary / artifact。
        # 注意重定向顺序：先 >&2 再 2>/dev/null（反过来会把输出一起丢进 /dev/null）。
        for stream in "$GUI_ERR" "$GUI_OUT"; do
            echo "-- nova-desktop $(basename "$stream")（$(wc -c <"$stream" 2>/dev/null || echo 缺) 字节）尾部 --" >&2
            tail -n 40 "$stream" >&2 2>/dev/null || true
        done
        for report in "$GUI_DATA"/crash/crash-*.txt; do
            [ -f "$report" ] || continue
            echo "-- 崩溃报告 $(basename "$report") --" >&2
            cat "$report" >&2
        done
        if [ "$GL_BLOCKED" -eq 1 ]; then
            echo "结论：${GL_CONCLUSION}（上面已经计入失败项，不重复计数）" >&2
        fi
    fi
fi

echo "== 9) 播放证据（windows-smoke，对解包产物） =="
if [ "$REQUIRE_SMOKE" -eq 0 ]; then
    echo "未要求（没传 --require-playback-smoke）——播放不在本检查范围"
else
  if [ ! -f "packaging/windows-smoke/windows-smoke.sh" ]; then
    # 缺脚本是**前置事实**，与执行门禁无关：先报它，不能因为哈希没过就把这条吞掉。
    fail "缺 packaging/windows-smoke/windows-smoke.sh——要求播放证据时必须红，不静默跳过"
  elif [ "$EXEC_GATE" -ne 1 ]; then
    # 哈希没过就不许跑二进制，这一项因此**不能**算过：不拿窗口句柄、不拿 --version、
    # 不拿宿主 mpv CLI 顶替，直接红。
    fail "前置校验未过，未执行 windows-smoke——播放证据缺失（不拿别的顶替）"
  else
    SMOKE="packaging/windows-smoke/windows-smoke.sh"
    SMOKE_REPORT="${SMOKE_REPORT_ARG:-${RUNNER_TEMP:-${TMPDIR:-/tmp}}/windows-smoke.json}"
    mkdir -p "$(dirname "$SMOKE_REPORT")" 2>/dev/null || true
        # 注入软件 GL 时，GALLIUM_DRIVER 只作为**这一条子进程**（及其子进程树）的环境：
        # bash 的 `VAR=… 命令` 前缀不会留在 accept.sh 自己的环境里；harness 的
        # isolation.build_env 会照常透传非敏感变量（GALLIUM_DRIVER 不在黑名单），
        # 所以被测 exe 拿到的是 llvmpipe。不改 harness 任何判定逻辑。
        if [ "$GL_INJECT" -eq 1 ]; then
            smoke() { GALLIUM_DRIVER=llvmpipe bash "$SMOKE" "$@"; }
        else
            smoke() { bash "$SMOKE" "$@"; }
        fi
        echo "-- (a) selftest（纯函数单测：无窗口、无二进制、不联网） --"
        if bash "$SMOKE" selftest >"$WORK/windows-smoke-selftest.log" 2>&1; then
            ok "windows-smoke selftest 通过"
        else
            fail "windows-smoke selftest 红"
            tail -n 20 "$WORK/windows-smoke-selftest.log" >&2
        fi

        echo "-- (b) capability（先探测能力，再决定实际执行） --"
        CAP_RC=0
        # 被测二进制一律用**运行目录里那份**（有 shim 时 = 运行副本，没 shim 时 = 包内目录）：
        # harness 用 --binary 路径直接起 exe，所以 exe 旁边的 shim DLL 会被 Windows
        # 按「exe 所在目录优先」的搜索顺序加载。harness 本身一行不改。
        CAP_OUT="$(smoke capability --binary "$RUN_EXE" 2>&1)" || CAP_RC=$?
        if [ "$CAP_RC" -eq 0 ]; then
            ok "capability：这台机器能做真实验收"
        elif [ "$CAP_RC" -eq 2 ]; then
            # blocked 永远不算通过：把确切原因原样记下来，不吞成绿。
            fail "capability blocked(2)：环境能力不足——明确记录，不算通过；本轮不执行 run"
            printf '%s\n' "$CAP_OUT" | tail -n 10 >&2
        else
            fail "capability 退出 ${CAP_RC}（harness 装配错误）；本轮不执行 run"
            printf '%s\n' "$CAP_OUT" | tail -n 10 >&2
        fi

        if [ "$CAP_RC" -eq 0 ]; then
            echo "-- (c) run（实际执行被测二进制） --"
            # 删掉旧 report，保证接下来拿到的一定是本次运行产出的那份。
            rm -f "$SMOKE_REPORT"
            SMOKE_STARTED_AT="$(date +%s)"
            RUN_RC=0
            smoke run --binary "$RUN_EXE" --report "$SMOKE_REPORT" || RUN_RC=$?
            case "$RUN_RC" in
            0)
                if python3 packaging/windows/check_smoke_report.py \
                    --report "$SMOKE_REPORT" --started-at "$SMOKE_STARTED_AT"; then
                    ok "windows-smoke 通过：rc=0 且 report 是本次运行、schema 正确、passed=true（${SMOKE_REPORT}）"
                else
                    fail "windows-smoke rc=0 但 report 不合格（缺失 / 过期 / schema / passed / 调试端口字段）"
                fi
                ;;
            2)
                fail "windows-smoke run blocked(2)：环境能力不足——明确记录，不算通过"
                ;;
            *)
                fail "windows-smoke run 退出 ${RUN_RC}（report：${SMOKE_REPORT}）"
                ;;
            esac
        fi
    fi
fi

echo "== 结果 =="
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
    {
        echo "### Windows x64 验收（${PKG_BASE} @${APP_VERSION}）"
        echo ""
        echo "- 包 / sha256 / 架构 / 闭包 / SHA256SUMS / 许可：见报告"
        echo "- 执行门禁：$([ "$EXEC_GATE" -eq 1 ] && echo '开启（前置全过）' || echo '关闭（前置未过，未执行二进制）')"
        echo "- Authenticode：\`${SIG_LINE:-未读到}\`（不带发行者签名）"
        if [ "$GL_INJECT" -eq 1 ]; then
            echo "- GL：注入软件 GL（Mesa llvmpipe ${GL_VERSION}，仅测试副本，不随包分发；来源 packaging/windows/mesa-pins.lock）"
        else
            echo "- GL：未注入软件 GL（没传 --gl-shim；本机需自带 OpenGL ≥ 2.0）"
        fi
        if [ "${GL_BLOCKED:-0}" -eq 1 ]; then
            echo "- GUI：blocked：本机无 OpenGL ≥2.0（不算通过）"
        fi
        echo "- 播放证据：$([ "$REQUIRE_SMOKE" -eq 1 ] && echo '要求（windows-smoke，见报告）' || echo '未要求（窗口句柄/--version 只算启动验收）')"
        echo "- 失败项：${FAILURES}"
    } >>"$GITHUB_STEP_SUMMARY"
fi
if [ "$FAILURES" -gt 0 ]; then
    echo "失败 ${FAILURES} 项" >&2
    exit 1
fi
echo "全部通过"
