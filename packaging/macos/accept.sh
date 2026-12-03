#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# macOS 原生包验收：先把**命名最终包**解出来，再对解包结果做检查——验的是真正要发的
# 那份字节。所有项跑完再汇总。
#   0. 包本身    nova-*-macos-*.tar.gz 存在、外层 .sha256 能对上           [门禁]
#   1. 架构      切片必须含 arm64（universal 时另有 x86_64，标注未验证）   [门禁]
#   2. 闭包      每条依赖要么是系统路径，要么在包里（只读）                [门禁]
#   3. 包内清单  SHA256SUMS 自校验（只读）                                 [门禁]
#   4. 许可文件  LICENSE / NOTICE / SVG 齐全
#   ─── 执行门禁：0~3 任一失败就**不执行被测二进制**（不跑 --version / 用法 /
#       GUI / 播放冒烟）。哈希不通过不能只 fail++ 就继续往下跑。
#   5. 版本      --version 能出、含工作区版本                              [执行]
#   6. 用法错误  未知参数报 USAGE 且退出非 0                               [执行]
#   7. 签名      ad-hoc 验签通过，并**明确记录它不是 Developer ID**
#   8. GUI 启动  起进程、确认进程在、再退出——**这只是启动验收，不是播放证据**
#   9. 播放证据  只认 packaging/native-smoke/native-smoke.sh：
#                selftest → capability → run --binary <解包产物> --report <json>。
#                门禁关闭时直接红（不执行）；blocked(2) 明确记录、不算通过；
#                退出 0 **且** report 是本次运行、schema 正确、verdict.passed=true
#                才记绿。缺脚本直接红，不静默跳过；窗口句柄 + `--version` 不算播放，
#                宿主 mpv CLI 也不算。失败时把 driver 写的失败报告压成摘要再打一次
#                （stage / mpv 错误类别 / metrics / 产品日志尾部；内容已由 driver
#                脱敏并过导出闸门）。
#
# 退出码：0 全过；1 有失败项。

set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."

usage() {
    cat <<'USAGE'
usage: accept.sh [--dist <dir>] [--package <tar.gz>] [--arch arm64|universal] [--require-playback-smoke] [--no-gui] [--smoke-report <json>]

  --dist <dir>               放包的目录，默认 dist（里面找唯一的 nova-*-macos-*.tar.gz）
  --package <tar.gz>         直接指定要验的包
  --arch arm64|universal     期望架构，默认 arm64
  --require-playback-smoke   要求播放证据：调 packaging/native-smoke/native-smoke.sh
                             （selftest + capability + run；缺脚本 / blocked /
                             report 不合格都红）
  --no-gui                   跳过 GUI 启动检查（只在没有桌面会话时才允许用）
USAGE
}

DIST_DIR="dist"
PACKAGE=""
ARCH="arm64"
REQUIRE_SMOKE=0
DO_GUI=1
SMOKE_REPORT_ARG=""

while [ $# -gt 0 ]; do
    case "$1" in
    --dist) DIST_DIR="${2:?--dist 需要一个路径}"; shift 2 ;;
    --package) PACKAGE="${2:?--package 需要一个路径}"; shift 2 ;;
    --arch) ARCH="${2:?--arch 需要一个值}"; shift 2 ;;
    --require-playback-smoke) REQUIRE_SMOKE=1; shift ;;
    --no-gui) DO_GUI=0; shift ;;
    --smoke-report) SMOKE_REPORT_ARG="${2:?--smoke-report 需要一个路径}"; shift 2 ;;
    -h | --help) usage; exit 0 ;;
    *) echo "错误：未知参数 $1" >&2; usage >&2; exit 1 ;;
    esac
done

FAILURES=0
# 执行门禁：前置（哈希 / 架构 / 闭包）全过才允许跑被测二进制。
EXEC_GATE=1
# 播放证据失败时的摘要（写进 GITHUB_STEP_SUMMARY；细节已经在 stderr 里）。
SMOKE_FAILURE_NOTE=""
ok() { printf 'OK   %s\n' "$*"; }
fail() {
    printf 'xx   %s\n' "$*" >&2
    FAILURES=$((FAILURES + 1))
}
gate_fail() {
    fail "$1"
    EXEC_GATE=0
}

# 播放证据失败时，把 driver 写的失败报告压成一段可读摘要。
#
# 报告里的每个字符串都已经过 driver 的 mask()（临时根 / 内存里的密码与令牌 /
# `api_key=` 之类）与 assert_exportable()；这里只做展示，不改写任何字段，也不
# 把整个报告 cat 出来（只取白名单诊断里那几项）。
show_failure_report() {
    local report="$1"
    [ -f "$report" ] || return 0
    command -v python3 >/dev/null 2>&1 || return 0
    python3 - "$report" <<'PY' || true
import json
import sys

path = sys.argv[1]
try:
    with open(path, encoding="utf-8") as handle:
        data = json.load(handle)
except (OSError, ValueError) as error:
    print(f"-- 失败报告读不出来：{type(error).__name__}", file=sys.stderr)
    raise SystemExit(0)
if not isinstance(data, dict):
    print("-- 失败报告不是 JSON 对象", file=sys.stderr)
    raise SystemExit(0)
verdict = data.get("verdict") or {}
run = data.get("run") or {}
failure = run.get("failure") or {}
diag = data.get("diagnostics") or {}
print("-- 失败报告摘要（driver 已脱敏）--")
print(f"   schema={data.get('schema')} passed={verdict.get('passed')}")
if failure:
    print(f"   stage={failure.get('stage')} reason={failure.get('reason')}")
for reason in verdict.get("reasons") or []:
    print(f"   reason: {reason}")
if diag:
    print(f"   mpv 错误类别={diag.get('engine_category')}")
    if diag.get("engine_line"):
        print(f"   分类行：{diag.get('engine_line')}")
    app = diag.get("app") or {}
    print(f"   产品日志 {app.get('log_bytes')} 字节，"
          f"退出码 {app.get('exit_code')}，"
          f"调试通道 {'可用' if app.get('debug_channel') else '不可用'}")
    metrics = diag.get("metrics") or {}
    for name in ("state", "position_ms", "first_frame_ms", "width", "height",
                 "hwdec_requested", "hwdec_active", "video_codec",
                 "rendered_frames", "error"):
        if name in metrics:
            print(f"   metrics.{name}={json.dumps(metrics[name], ensure_ascii=False)}")
    tail = diag.get("app_log_tail") or ""
    if tail:
        print("   产品日志尾部：")
        for line in tail.splitlines()[-20:]:
            print(f"     {line}")
PY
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
    gate_fail "缺 ${PKG_BASE}.sha256"
elif (cd "$PKG_PARENT" && shasum -a 256 -c "$(basename "$SHA_FILE")" >/dev/null 2>&1); then
    ok "外层 .sha256 自校验通过：${PKG_BASE}"
else
    gate_fail "外层 .sha256 校验失败：${PKG_BASE}"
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

echo "== 1) 架构（只读，不执行） =="
ARCHS="$(lipo -archs "$EXE" 2>/dev/null || echo '读不出')"
case "$ARCH" in
arm64)
    if printf '%s' "$ARCHS" | grep -qw arm64; then
        ok "可执行文件含 arm64（实际：${ARCHS}）"
    else
        gate_fail "期望 arm64，实际：${ARCHS}"
    fi
    ;;
universal)
    if printf '%s' "$ARCHS" | grep -qw arm64 && printf '%s' "$ARCHS" | grep -qw x86_64; then
        ok "universal 切片齐全（${ARCHS}）——x86_64 部分**未验证**"
    else
        gate_fail "期望 arm64 + x86_64，实际：${ARCHS}"
    fi
    ;;
esac

echo "== 2) 动态库闭包（只读） =="
MACHOS=()
while IFS= read -r f; do
    if file -b "$f" | grep -q 'Mach-O'; then
        MACHOS+=("$f")
    fi
done < <(find "$APP/Contents" -type f | sort)
if [ "${#MACHOS[@]}" -eq 0 ]; then
    gate_fail "包里一个 Mach-O 都没找到"
elif bash packaging/macos/check-closure.sh --bundle "$APP/Contents" "${MACHOS[@]}" >/dev/null; then
    ok "闭包完整（${#MACHOS[@]} 个 Mach-O）"
else
    gate_fail "闭包不完整（见上面的未解析行）"
fi

echo "== 3) 包内校验清单 SHA256SUMS（只读） =="
if [ -f "$PKG_ROOT/SHA256SUMS" ]; then
    if (cd "$PKG_ROOT" && shasum -a 256 -c SHA256SUMS >/dev/null 2>&1); then
        ok "包内 SHA256SUMS 自校验通过"
    else
        gate_fail "包内 SHA256SUMS 自校验失败"
    fi
else
    gate_fail "缺包内 SHA256SUMS"
fi

echo "== 4) 许可文件 =="
for f in LICENSE tmdb-logo.NOTICE tmdb-logo.svg; do
    if [ -f "$APP/Contents/Resources/$f" ]; then
        ok "有 Resources/$f"
    else
        fail "缺 Resources/$f"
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

echo "== 7) 签名（只报告，不作为通过条件） =="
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

echo "== 8) GUI 启动 =="
if [ "$EXEC_GATE" -ne 1 ]; then
    echo "跳过（执行门禁关闭）"
elif [ "$DO_GUI" -eq 0 ]; then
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

echo "== 9) 播放证据（native-smoke，对解包产物） =="
if [ "$REQUIRE_SMOKE" -eq 0 ]; then
    echo "未要求（没传 --require-playback-smoke）——播放不在本检查范围"
else
  if [ ! -f "packaging/native-smoke/native-smoke.sh" ]; then
    # 缺脚本是**前置事实**，与执行门禁无关：先报它，不能因为哈希没过就把这条吞掉。
    fail "缺 packaging/native-smoke/native-smoke.sh——要求播放证据时必须红，不静默跳过"
  elif [ "$EXEC_GATE" -ne 1 ]; then
    # 哈希没过就不许跑二进制，这一项因此**不能**算过：不拿窗口句柄、不拿 --version、
    # 不拿 metrics/capture 自述、不拿宿主 mpv CLI 顶替，直接红。
    fail "前置校验未过，未执行 native-smoke——播放证据缺失（不拿别的顶替）"
  else
    NATIVE_SMOKE="packaging/native-smoke/native-smoke.sh"
    SMOKE_REPORT="${SMOKE_REPORT_ARG:-${RUNNER_TEMP:-${TMPDIR:-/tmp}}/native-smoke.json}"
    mkdir -p "$(dirname "$SMOKE_REPORT")" 2>/dev/null || true
        echo "-- (a) selftest（纯函数单测：无窗口、无二进制、不联网） --"
        if bash "$NATIVE_SMOKE" selftest >"$WORK/native-smoke-selftest.log" 2>&1; then
            ok "native-smoke selftest 通过"
        else
            fail "native-smoke selftest 红"
            tail -n 20 "$WORK/native-smoke-selftest.log" >&2
        fi

        echo "-- (b) capability（先探测能力，再决定实际执行） --"
        CAP_RC=0
        CAP_OUT="$(bash "$NATIVE_SMOKE" capability --binary "$EXE" 2>&1)" || CAP_RC=$?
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
            bash "$NATIVE_SMOKE" run --binary "$EXE" --report "$SMOKE_REPORT" || RUN_RC=$?
            case "$RUN_RC" in
            0)
                if python3 packaging/macos/check_smoke_report.py \
                    --report "$SMOKE_REPORT" --started-at "$SMOKE_STARTED_AT"; then
                    ok "native-smoke 通过：rc=0 且 report 是本次运行、schema 正确、passed=true（${SMOKE_REPORT}）"
                else
                    fail "native-smoke rc=0 但 report 不合格（缺失 / 过期 / schema / passed）"
                fi
                ;;
            2)
                fail "native-smoke run blocked(2)：环境能力不足——明确记录，不算通过"
                SMOKE_FAILURE_NOTE="run blocked(2)：环境能力不足（没有证据，不算通过）"
                ;;
            *)
                fail "native-smoke run 退出 ${RUN_RC}（report：${SMOKE_REPORT}）"
                # driver 已经把下面的内容脱敏 + 过导出闸门；这里只让它在 job 日志里
                # 有结构地再出现一次（顺便证明失败报告真的写了）。
                show_failure_report "$SMOKE_REPORT"
                SMOKE_FAILURE_NOTE="run 退出 ${RUN_RC}；stage / mpv 错误类别 / metrics / 日志尾部见上方「失败报告摘要」"
                ;;
            esac
        fi
    fi
fi

echo "== 结果 =="
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
    {
        echo "### macOS ${ARCH} 验收（${PKG_BASE} @${APP_VERSION}）"
        echo ""
        echo "- 包 / sha256 / 架构 / 闭包 / SHA256SUMS / 许可：见报告"
        echo "- 执行门禁：$([ "$EXEC_GATE" -eq 1 ] && echo '开启（前置全过）' || echo '关闭（前置未过，未执行二进制）')"
        echo "- 架构：${ARCHS}"
        echo "- 签名：\`${SIG_LINE}\`（ad-hoc，非 Developer ID、未公证）"
        echo "- 播放证据：$([ "$REQUIRE_SMOKE" -eq 1 ] && echo 'native-smoke（selftest + capability + run）' || echo '未要求')"
        if [ -n "$SMOKE_FAILURE_NOTE" ]; then
            echo "- 播放证据失败：${SMOKE_FAILURE_NOTE}"
        fi
        echo "- 失败项：${FAILURES}"
    } >>"$GITHUB_STEP_SUMMARY"
fi
if [ "$FAILURES" -gt 0 ]; then
    echo "失败 ${FAILURES} 项" >&2
    exit 1
fi
echo "全部通过"
