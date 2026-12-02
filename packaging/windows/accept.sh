#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# Windows x64 原生包验收：先把**命名最终包**解出来，再对解包结果做检查——验的是真正
# 要发的那份字节，不是构建机上的临时目录。所有检查跑完再汇总，避免只看到第一个红灯。
#
#   0. 包本身    nova-*-windows-x64.zip 存在，外层 .sha256 能对上
#   1. 架构      exe 与随包 DLL 的 PE machine 必须是 x86_64
#   2. 版本      nova-desktop.exe --version 能出、含工作区版本
#   3. 用法错误  未知参数必须报 USAGE 且退出非 0（docs/testing.md 的用例）
#   4. 依赖闭包  包内 DLL + System32 全部解析得到（不下载、不改系统）
#   5. 许可文件  LICENSE / NOTICE / SVG / SHA256SUMS 齐全且自校验通过
#   6. 签名状态  只**报告**有没有 Authenticode 签名（我们不签，也不绕过校验）
#   7. GUI 启动  起进程、等原生窗口句柄出现、确认还活着，再优雅关闭
#                ——**这只是启动验收，不是播放证据**（窗口句柄 + --version 都不算）
#   8. 播放证据  Windows **未实现**：无命名管道，后续走独立交互驱动（crates/ 侧），
#                不在 packaging 分支范围内。要求时直接红，不拿未实现的端点、
#                不拿窗口句柄、不拿宿主 mpv CLI 凑证据
#
# 退出码：0 全过；1 有失败项。

set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."

usage() {
    cat <<'USAGE'
usage: accept.sh [--dist <dir>] [--package <zip>] [--require-playback-smoke] [--no-gui]

  --dist <dir>               放包的目录，默认 dist（里面找唯一的 nova-*-windows-x64.zip）
  --package <zip>            直接指定要验的包
  --require-playback-smoke   要求播放证据（Windows 上会明确红：未实现）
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
ok() { printf 'OK   %s\n' "$*"; }
fail() {
    printf 'xx   %s\n' "$*" >&2
    FAILURES=$((FAILURES + 1))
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
    fail "缺 ${PKG_BASE}.sha256"
elif (cd "$PKG_PARENT" && sha256sum -c "$(basename "$SHA_FILE")" >/dev/null 2>&1); then
    ok "外层 .sha256 自校验通过：${PKG_BASE}"
else
    fail "外层 .sha256 校验失败：${PKG_BASE}"
fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
PKG_DIR="$WORK/pkg"
mkdir -p "$PKG_DIR"
if command -v 7z >/dev/null 2>&1; then
    7z x -y -o"$PKG_DIR" "$PKG_ZIP" >/dev/null || fail "解包失败：${PKG_ZIP}"
else
    fail "缺 7z，解不了包"
fi

EXE="$PKG_DIR/nova-desktop.exe"
if [ ! -f "$EXE" ]; then
    echo "错误：解包后没有 $EXE" >&2
    exit 1
fi

APP_VERSION="$(awk -F'"' '/^version/ { print $2; exit }' Cargo.toml)"
PE_TOOL="packaging/windows/pe.py"

echo "== 1) 架构 =="
for f in "$PKG_DIR/nova-desktop.exe" "$PKG_DIR/libmpv-2.dll"; do
    got="$(python3 "$PE_TOOL" machine "$f" 2>/dev/null)"
    if [ "$got" = "x86_64" ]; then
        ok "$(basename "$f") 是 x86_64"
    else
        fail "$(basename "$f") 的架构是 '${got:-（读不出）}'，期望 x86_64"
    fi
done

echo "== 2) 版本 =="
VERSION_OUT="$("$EXE" --version 2>&1)"
VERSION_RC=$?
if [ $VERSION_RC -ne 0 ]; then
    fail "--version 退出码 ${VERSION_RC}：${VERSION_OUT}"
elif printf '%s' "$VERSION_OUT" | grep -qF "Nova ${APP_VERSION}"; then
    ok "--version → ${VERSION_OUT}"
else
    fail "--version 输出里没有 'Nova ${APP_VERSION}'：${VERSION_OUT}"
fi

echo "== 3) 用法错误 =="
USAGE_OUT="$("$EXE" --definitely-not-a-real-flag 2>&1)"
USAGE_RC=$?
if [ $USAGE_RC -eq 0 ]; then
    fail "未知参数竟然退出 0"
elif printf '%s' "$USAGE_OUT" | grep -q "USAGE"; then
    ok "未知参数 → 退出 ${USAGE_RC}、输出 USAGE"
else
    fail "未知参数的输出里没有 USAGE：${USAGE_OUT}"
fi

echo "== 4) 依赖闭包 =="
SYS32="$(cygpath -u "${SystemRoot:-C:\\Windows}")/System32"
if python3 "$PE_TOOL" closure "$EXE" "$PKG_DIR/libmpv-2.dll" \
    --bundle "$PKG_DIR" --system "$SYS32" >/dev/null; then
    ok "包内 DLL + System32 全部解析"
else
    fail "依赖闭包有未解析项（见上面的未解析行）"
fi

echo "== 5) 许可与校验清单 =="
for f in LICENSE tmdb-logo.NOTICE tmdb-logo.svg SHA256SUMS; do
    if [ -f "$PKG_DIR/$f" ]; then
        ok "有 $f"
    else
        fail "缺 $f"
    fi
done
if [ -f "$PKG_DIR/SHA256SUMS" ]; then
    if (cd "$PKG_DIR" && sha256sum -c SHA256SUMS >/dev/null 2>&1); then
        ok "SHA256SUMS 自校验通过"
    else
        fail "SHA256SUMS 自校验失败"
    fi
fi

echo "== 6) 签名状态（只报告，不作为通过条件） =="
SIG_LINE="$(powershell -NoProfile -Command "
\$s = Get-AuthenticodeSignature -FilePath '$(cygpath -w "$EXE")'
Write-Output ('Status=' + \$s.Status + '; Signer=' + \$(if (\$s.SignerCertificate) { \$s.SignerCertificate.Subject } else { 'none' }))
" 2>/dev/null | tr -d '\r' | tail -n1 || true)"
echo "Authenticode: ${SIG_LINE:-（读不到）} —— 本产物不带发行者签名，属预期"
if printf '%s' "$SIG_LINE" | grep -q "Status=NotSigned"; then
    ok "未签名（与「无发布者签名」的口径一致）"
fi

echo "== 7) GUI 启动（只证明能起，不是播放） =="
if [ "$DO_GUI" -eq 0 ]; then
    echo "跳过（--no-gui）"
else
    PID="$(powershell -NoProfile -Command \
        "(Start-Process -FilePath '$(cygpath -w "$EXE")' -PassThru).Id" 2>/dev/null | tr -d '\r' | tail -n1 || true)"
    if [ -z "$PID" ]; then
        fail "起不了 nova-desktop 进程"
    else
        HANDLE=""
        STARTED_AT="$(date +%s)"
        while :; do
            HANDLE="$(powershell -NoProfile -Command \
                "(Get-Process -Id $PID -ErrorAction SilentlyContinue).MainWindowHandle" \
                2>/dev/null | tr -d '\r' | tail -n1 || true)"
            if [ -n "$HANDLE" ] && [ "$HANDLE" != "0" ]; then
                break
            fi
            ALIVE="$(powershell -NoProfile -Command \
                "if (Get-Process -Id $PID -ErrorAction SilentlyContinue) { 'yes' } else { 'no' }" \
                2>/dev/null | tr -d '\r' | tail -n1 || true)"
            if [ "$ALIVE" = "no" ]; then
                break
            fi
            if [ $(( $(date +%s) - STARTED_AT )) -ge 120 ]; then
                break
            fi
            sleep 1
        done
        if [ -n "$HANDLE" ] && [ "$HANDLE" != "0" ]; then
            ok "窗口出现：HWND=${HANDLE}（pid ${PID}，$(( $(date +%s) - STARTED_AT ))s）"
            sleep 5
            ALIVE="$(powershell -NoProfile -Command \
                "if (Get-Process -Id $PID -ErrorAction SilentlyContinue) { 'yes' } else { 'no' }" \
                2>/dev/null | tr -d '\r' | tail -n1 || true)"
            if [ "$ALIVE" = "yes" ]; then
                ok "窗口进程 5s 后仍存活"
            else
                fail "窗口进程 5s 内退出了（启动后崩溃）"
            fi
        else
            fail "120s 内没有出现原生窗口（pid ${PID}）"
        fi
        # 优雅关闭：先 CloseMainWindow，15s 没退再 Stop-Process；结果如实记录。
        CLOSED="$(powershell -NoProfile -Command "
\$p = Get-Process -Id $PID -ErrorAction SilentlyContinue
if (-not \$p) { 'already-gone'; exit }
try { \$null = \$p.CloseMainWindow() } catch { }
Start-Sleep -Seconds 15
if (Get-Process -Id $PID -ErrorAction SilentlyContinue) {
  Stop-Process -Id $PID -Force
  'force-killed'
} else {
  'graceful'
}" 2>/dev/null | tr -d '\r' | tail -n1 || true)"
        echo "关闭方式：${CLOSED:-（未知）}（强制关闭不算失败，记录在这里）"
    fi
fi

echo "== 8) 播放证据 =="
if [ "$REQUIRE_SMOKE" -eq 0 ]; then
    echo "未要求（没传 --require-playback-smoke）——播放不在本检查范围"
else
    # Windows 没有命名管道、调试端点也显式关闭，外部发不出 play；驱动要等
    # crates/ 侧的**独立交互驱动**（不在 packaging 分支范围内）。这里不去调用
    # 未实现的端点，也不拿窗口句柄 + --version、更不拿宿主 mpv CLI 顶替——直接红。
    fail "Windows 播放证据未实现：无命名管道，需 crates/ 侧的独立交互驱动（尚未提供），不在 packaging 分支范围内"
fi

echo "== 结果 =="
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
    {
        echo "### Windows x64 验收（${PKG_BASE} @${APP_VERSION}）"
        echo ""
        echo "- 包 / sha256 / 架构 / 版本 / 用法 / 闭包 / 许可：见报告"
        echo "- Authenticode：\`${SIG_LINE:-未读到}\`（不带发行者签名）"
        echo "- 播放证据：$([ "$REQUIRE_SMOKE" -eq 1 ] && echo '要求（Windows 未实现，已红）' || echo '未要求（窗口句柄/--version 只算启动验收）')"
        echo "- 失败项：${FAILURES}"
    } >>"$GITHUB_STEP_SUMMARY"
fi
if [ "$FAILURES" -gt 0 ]; then
    echo "失败 ${FAILURES} 项" >&2
    exit 1
fi
echo "全部通过"
