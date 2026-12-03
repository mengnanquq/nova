#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# Windows x64 原生包验收：先把**命名最终包**解出来，再对解包结果做检查——验的是真正
# 要发的那份字节，不是构建机上的临时目录。所有检查跑完再汇总，避免只看到第一个红灯。
#
#   0. 包本身    nova-*-windows-x64.zip 存在，外层 .sha256 能对上            [门禁]
#   1. 架构      exe 与随包 DLL 的 PE machine 必须是 x86_64（只读）         [门禁]
#   2. 依赖闭包  包内 DLL + System32 全部解析得到（只读、不下载、不改系统） [门禁]
#   3. 包内清单  SHA256SUMS 自校验（只读）                                  [门禁]
#   4. 许可文件  LICENSE / NOTICE / SVG 齐全
#   ─── 执行门禁：0~3 任一失败就**不执行被测二进制**（不跑 --version / 用法 /
#       GUI / 播放冒烟）。哈希不通过不能只 fail++ 就继续往下跑。
#   5. 版本      nova-desktop.exe --version 能出、含工作区版本              [执行]
#   6. 用法错误  未知参数必须报 USAGE 且退出非 0（docs/testing.md 的用例）   [执行]
#   7. 签名状态  只**报告**有没有 Authenticode 签名（我们不签，也不绕过校验）
#   8. GUI 启动  起进程、等原生窗口句柄出现、确认还活着，再优雅关闭
#                ——**这只是启动验收，不是播放证据**（窗口句柄 + --version 都不算）
#   9. 播放证据  只认 packaging/windows-smoke/windows-smoke.sh：
#                selftest → capability → run --binary <解包产物> --report <json>。
#                门禁关闭时直接红（不执行）；blocked(2) 明确记录、不算通过；
#                退出 0 **且** report 是本次运行、schema 正确、verdict.passed=true
#                才记绿。不创建任何调试端点，report 还要自证 debug_socket_used=false。
#
# 退出码：0 全过；1 有失败项。

set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."

usage() {
    cat <<'USAGE'
usage: accept.sh [--dist <dir>] [--package <zip>] [--require-playback-smoke] [--no-gui]

  --dist <dir>               放包的目录，默认 dist（里面找唯一的 nova-*-windows-x64.zip）
  --package <zip>            直接指定要验的包
  --require-playback-smoke   要求播放证据（windows-smoke：selftest + capability + run，
                             缺脚本 / blocked / report 不合格都红）
  --no-gui                   跳过 GUI 启动检查（只在没有桌面会话时才允许用）
USAGE
}

DIST_DIR="dist"
PACKAGE=""
REQUIRE_SMOKE=0
DO_GUI=1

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
SYS32="$(cygpath -u "${SystemRoot:-C:\\Windows}")/System32"
if python3 "$PE_TOOL" closure "$EXE" "$PKG_DIR/libmpv-2.dll" \
    --bundle "$PKG_DIR" --system "$SYS32" >/dev/null; then
    ok "包内 DLL + System32 全部解析"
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
for f in LICENSE tmdb-logo.NOTICE tmdb-logo.svg; do
    if [ -f "$PKG_DIR/$f" ]; then
        ok "有 $f"
    else
        fail "缺 $f"
    fi
done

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
param([string]$Exe, [string]$DataDir, [string]$ErrFile, [string]$OutFile)
$ErrorActionPreference = 'Stop'
$env:NOVA_DATA_DIR = $DataDir
$env:NOVA_CREDENTIALS = 'memory'
$env:NOVA_LOG = 'info'
$p = Start-Process -FilePath $Exe -PassThru -RedirectStandardError $ErrFile -RedirectStandardOutput $OutFile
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
    GUI_KV="$(powershell -NoProfile -ExecutionPolicy Bypass -File "$(cygpath -w "$GUI_PS")" \
        -Exe "$(cygpath -w "$EXE")" -DataDir "$(cygpath -w "$GUI_DATA")" \
        -ErrFile "$(cygpath -w "$GUI_ERR")" -OutFile "$(cygpath -w "$GUI_OUT")" 2>&1 | tr -d '\r' || true)"
    kv() { printf '%s\n' "$GUI_KV" | sed -n "s/^$1=//p" | tail -n1; }
    PID="$(kv pid)"
    HANDLE="$(kv window)"
    ALIVE="$(kv alive_5s)"
    EXIT_CODE="$(kv exit_code)"
    CLOSED="$(kv closed)"
    GUI_OK=1
    if [ -z "$PID" ]; then
        fail "起不了 nova-desktop 进程：$(printf '%s' "$GUI_KV" | tail -n 5 | tr '\n' ' ')"
        GUI_OK=0
    elif [ -n "$HANDLE" ] && [ "$HANDLE" != "0" ]; then
        ok "窗口出现：HWND=${HANDLE}（pid ${PID}，$(kv window_after_s)s）"
        if [ "$ALIVE" = "yes" ]; then
            ok "窗口进程 5s 后仍存活"
        else
            fail "窗口进程 5s 内退出了（退出码 ${EXIT_CODE:-未知}）"
            GUI_OK=0
        fi
    else
        fail "120s 内没有出现原生窗口（pid ${PID}，退出码 ${EXIT_CODE:-仍在运行}）"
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
    SMOKE_REPORT="${RUNNER_TEMP:-${TMPDIR:-/tmp}}/windows-smoke.json"
    mkdir -p "$(dirname "$SMOKE_REPORT")" 2>/dev/null || true
        echo "-- (a) selftest（纯函数单测：无窗口、无二进制、不联网） --"
        if bash "$SMOKE" selftest >"$WORK/windows-smoke-selftest.log" 2>&1; then
            ok "windows-smoke selftest 通过"
        else
            fail "windows-smoke selftest 红"
            tail -n 20 "$WORK/windows-smoke-selftest.log" >&2
        fi

        echo "-- (b) capability（先探测能力，再决定实际执行） --"
        CAP_RC=0
        CAP_OUT="$(bash "$SMOKE" capability --binary "$EXE" 2>&1)" || CAP_RC=$?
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
            bash "$SMOKE" run --binary "$EXE" --report "$SMOKE_REPORT" || RUN_RC=$?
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
        echo "- 播放证据：$([ "$REQUIRE_SMOKE" -eq 1 ] && echo '要求（windows-smoke，见报告）' || echo '未要求（窗口句柄/--version 只算启动验收）')"
        echo "- 失败项：${FAILURES}"
    } >>"$GITHUB_STEP_SUMMARY"
fi
if [ "$FAILURES" -gt 0 ]; then
    echo "失败 ${FAILURES} 项" >&2
    exit 1
fi
echo "全部通过"
