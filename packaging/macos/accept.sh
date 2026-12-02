#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# macOS 原生包验收：先把**命名最终包**解出来，再对解包结果做检查——验的是真正要发的
# 那份字节。所有项跑完再汇总。
#   0. 包本身   nova-*-macos-*.tar.gz 存在、外层 .sha256 能对上
#   1. 架构     可执行文件的切片必须包含 arm64（universal 时另有 x86_64，标注未验证）
#   2. 版本     --version 能出、含工作区版本
#   3. 用法错误 未知参数报 USAGE 且退出非 0
#   4. 闭包     每条依赖要么是系统路径，要么在包里
#   5. 签名     ad-hoc 验签通过，并**明确记录它不是 Developer ID**
#   6. GUI 启动 起进程、确认进程在、再退出——**这只是启动验收，不是播放证据**
#   7. 播放证据 只认 `packaging/native-smoke/native-smoke.sh run --binary <解包产物> \
#                --report <native-smoke.json>` 的结论（另一路在修安全边界、尚未合入；
#                脚本不存在就直接红，不静默跳过）。**窗口句柄 + `--version` 不算播放**，
#                宿主 mpv CLI 也不算
#   8. 校验清单 包内 SHA256SUMS 自校验 + 许可文件齐全
#
# 退出码：0 全过；1 有失败项。

set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."

usage() {
    cat <<'USAGE'
usage: accept.sh [--dist <dir>] [--package <tar.gz>] [--arch arm64|universal] [--require-playback-smoke] [--no-gui]

  --dist <dir>               放包的目录，默认 dist（里面找唯一的 nova-*-macos-*.tar.gz）
  --package <tar.gz>         直接指定要验的包
  --arch arm64|universal     期望架构，默认 arm64
  --require-playback-smoke   要求播放证据：调 packaging/native-smoke/native-smoke.sh
                             （缺这个脚本就红，不静默跳过）
  --no-gui                   跳过 GUI 启动检查（只在没有桌面会话时才允许用）
USAGE
}

DIST_DIR="dist"
PACKAGE=""
ARCH="arm64"
REQUIRE_SMOKE=0
DO_GUI=1

while [ $# -gt 0 ]; do
    case "$1" in
    --dist) DIST_DIR="${2:?--dist 需要一个路径}"; shift 2 ;;
    --package) PACKAGE="${2:?--package 需要一个路径}"; shift 2 ;;
    --arch) ARCH="${2:?--arch 需要一个值}"; shift 2 ;;
    --require-playback-smoke) REQUIRE_SMOKE=1; shift ;;
    --no-gui) DO_GUI=0; shift ;;
    -h | --help) usage; exit 0 ;;
    *) echo "错误：未知参数 $1" >&2; usage >&2; exit 1 ;;
    esac
done

FAILURES=0
ok() { printf 'OK   %s\n' "$*"; }
fail() {
    printf 'xx   %s\n' "$*" >&2
    FAILURES=$((FAILURES + 1))
}

# 找命名最终包（只能有一个，多了就分不清在验哪份）。
PKG_TAR="$PACKAGE"
if [ -z "$PKG_TAR" ]; then
    matches=()
    for f in "$DIST_DIR"/nova-*-macos-*.tar.gz; do
        [ -f "$f" ] && matches+=("$f")
    done
    if [ "${#matches[@]}" -eq 1 ]; then
        PKG_TAR="${matches[0]}"
    elif [ "${#matches[@]}" -eq 0 ]; then
        echo "错误：$DIST_DIR 里没有 nova-*-macos-*.tar.gz（先跑 build.sh）" >&2
        exit 1
    else
        echo "错误：$DIST_DIR 里有 ${#matches[@]} 个包，分不清验哪份" >&2
        exit 1
    fi
fi
if [ ! -f "$PKG_TAR" ]; then
    echo "错误：$PKG_TAR 不存在" >&2
    exit 1
fi

echo "== 0) 包与外层 sha256 =="
PKG_BASE="$(basename "$PKG_TAR")"
PKG_PARENT="$(cd "$(dirname "$PKG_TAR")" && pwd)"
SHA_FILE="${PKG_TAR}.sha256"
if [ ! -f "$SHA_FILE" ]; then
    fail "缺 ${PKG_BASE}.sha256"
elif (cd "$PKG_PARENT" && shasum -a 256 -c "$(basename "$SHA_FILE")" >/dev/null 2>&1); then
    ok "外层 .sha256 自校验通过：${PKG_BASE}"
else
    fail "外层 .sha256 校验失败：${PKG_BASE}"
fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
PKG_ROOT="$WORK/pkg"
mkdir -p "$PKG_ROOT"
if ! tar -xzf "$PKG_TAR" -C "$PKG_ROOT"; then
    echo "错误：解包失败：$PKG_TAR" >&2
    exit 1
fi

APP="$PKG_ROOT/Nova.app"
EXE="$APP/Contents/MacOS/nova-desktop"
if [ ! -x "$EXE" ]; then
    echo "错误：解包后没有 $EXE" >&2
    exit 1
fi
APP_VERSION="$(awk -F'"' '/^version/ { print $2; exit }' Cargo.toml)"

echo "== 1) 架构 =="
ARCHS="$(lipo -archs "$EXE" 2>/dev/null || echo '读不出')"
case "$ARCH" in
arm64)
    if printf '%s' "$ARCHS" | grep -qw arm64; then
        ok "可执行文件含 arm64（实际：${ARCHS}）"
    else
        fail "期望 arm64，实际：${ARCHS}"
    fi
    ;;
universal)
    if printf '%s' "$ARCHS" | grep -qw arm64 && printf '%s' "$ARCHS" | grep -qw x86_64; then
        ok "universal 切片齐全（${ARCHS}）——x86_64 部分**未验证**"
    else
        fail "期望 arm64 + x86_64，实际：${ARCHS}"
    fi
    ;;
esac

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

echo "== 4) 动态库闭包 =="
MACHOS=()
while IFS= read -r f; do
    if file -b "$f" | grep -q 'Mach-O'; then
        MACHOS+=("$f")
    fi
done < <(find "$APP/Contents" -type f | sort)
if [ "${#MACHOS[@]}" -eq 0 ]; then
    fail "包里一个 Mach-O 都没找到"
elif bash packaging/macos/check-closure.sh --bundle "$APP/Contents" "${MACHOS[@]}" >/dev/null; then
    ok "闭包完整（${#MACHOS[@]} 个 Mach-O）"
else
    fail "闭包不完整（见上面的未解析行）"
fi

echo "== 5) 签名（只报告，不作为通过条件） =="
if codesign --verify --strict --verbose=2 "$APP" >/dev/null 2>&1; then
    ok "codesign --verify --strict 通过"
else
    fail "codesign --verify 没过"
fi
SIG_LINE="$(codesign -dv "$APP" 2>&1 | grep -E 'Signature|Authority|Identifier' | tr '\n' ';' || true)"
echo "签名信息：${SIG_LINE:-（读不到）}"
if printf '%s' "$SIG_LINE" | grep -q "Signature=adhoc"; then
    ok "ad-hoc 签名（**不是** Developer ID，未公证）"
elif printf '%s' "$SIG_LINE" | grep -q "Authority="; then
    fail "出现了发布者证书签名——本次要求只做 ad-hoc"
else
    fail "读不出签名类型"
fi

echo "== 6) GUI 启动 =="
if [ "$DO_GUI" -eq 0 ]; then
    echo "跳过（--no-gui）"
else
    open "$APP" >/dev/null 2>&1 || true
    STARTED_AT="$(date +%s)"
    PID=""
    while [ $(( $(date +%s) - STARTED_AT )) -lt 60 ]; do
        PID="$(pgrep -x nova-desktop | head -n1 || true)"
        [ -n "$PID" ] && break
        sleep 1
    done
    if [ -z "$PID" ]; then
        fail "60s 内没起来 nova-desktop 进程"
    else
        ok "进程起来了：pid ${PID}（$(( $(date +%s) - STARTED_AT ))s）"
        sleep 5
        if kill -0 "$PID" 2>/dev/null; then
            ok "进程 5s 后仍存活"
        else
            fail "进程 5s 内退出了（启动后崩溃）"
        fi
        osascript -e 'quit app "Nova"' >/dev/null 2>&1 || true
        QUIT_AT="$(date +%s)"
        while kill -0 "$PID" 2>/dev/null && [ $(( $(date +%s) - QUIT_AT )) -lt 15 ]; do
            sleep 1
        done
        if kill -0 "$PID" 2>/dev/null; then
            echo "15s 内没自己退，记录为需要手动处理（不算失败，如实记录）"
        else
            ok "退出干净"
        fi
    fi
fi

echo "== 7) 播放证据（native-smoke） =="
if [ "$REQUIRE_SMOKE" -eq 0 ]; then
    echo "未要求（没传 --require-playback-smoke）——播放不在本检查范围"
else
    # 指定口径：对**解包后的产物**跑 native-smoke（另一路提供，尚未合入）。
    # 两条硬规则：
    #   1. 脚本不存在 → 红。不能因为“另一路还没合”就当这项过了；
    #   2. 只认 native-smoke 的结论。窗口句柄（第 6 项）、--version、
    #      metrics/capture 自述、宿主 mpv CLI 都**不是**播放证据。
    # report 落在 RUNNER_TEMP（本地没这个变量时退到 TMPDIR）。
    NATIVE_SMOKE="packaging/native-smoke/native-smoke.sh"
    SMOKE_REPORT="${RUNNER_TEMP:-${TMPDIR:-/tmp}}/native-smoke.json"
    mkdir -p "$(dirname "$SMOKE_REPORT")" || true
    if [ ! -f "$NATIVE_SMOKE" ]; then
        fail "缺 ${NATIVE_SMOKE}（另一路在修安全边界、尚未合入）——要求播放证据时必须红，不静默跳过"
    elif ! bash "$NATIVE_SMOKE" run --binary "$EXE" --report "$SMOKE_REPORT"; then
        fail "native-smoke run 退出非 0（report 路径：${SMOKE_REPORT}）"
    elif [ ! -s "$SMOKE_REPORT" ]; then
        fail "native-smoke 没生成非空 report：${SMOKE_REPORT}"
    else
        ok "native-smoke 通过（report: ${SMOKE_REPORT}）——结论来自 native-smoke，不是窗口句柄/--version"
    fi
fi

echo "== 8) 许可与校验清单 =="
for f in LICENSE tmdb-logo.NOTICE tmdb-logo.svg; do
    if [ -f "$APP/Contents/Resources/$f" ]; then
        ok "有 Resources/$f"
    else
        fail "缺 Resources/$f"
    fi
done
if [ -f "$PKG_ROOT/SHA256SUMS" ]; then
    if (cd "$PKG_ROOT" && shasum -a 256 -c SHA256SUMS >/dev/null 2>&1); then
        ok "包内 SHA256SUMS 自校验通过"
    else
        fail "包内 SHA256SUMS 自校验失败"
    fi
else
    fail "缺包内 SHA256SUMS"
fi

echo "== 结果 =="
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
    {
        echo "### macOS ${ARCH} 验收（${PKG_BASE} @${APP_VERSION}）"
        echo ""
        echo "- 包 / sha256：见报告"
        echo "- 架构：${ARCHS}"
        echo "- 签名：\`${SIG_LINE}\`（ad-hoc，非 Developer ID、未公证）"
        echo "- 播放证据：$([ "$REQUIRE_SMOKE" -eq 1 ] && echo 'native-smoke（缺脚本即红）' || echo '未要求')"
        echo "- 失败项：${FAILURES}"
    } >>"$GITHUB_STEP_SUMMARY"
fi
if [ "$FAILURES" -gt 0 ]; then
    echo "失败 ${FAILURES} 项" >&2
    exit 1
fi
echo "全部通过"
