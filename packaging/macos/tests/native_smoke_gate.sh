#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# 红/绿：证明 accept.sh 的播放证据入口**真的会拦**。
#
# `packaging/native-smoke/native-smoke.sh` 由另一路提供、已经合入上游。本测试
# **绝不碰真实 checkout 下的那份脚本**：两个用例都在 `$TMP/sandbox` 这个隔离副本里
# 跑（副本自带 packaging/macos/accept.sh + Cargo.toml + dist/，accept.sh 会 cd 到
# 自己上面两层，所以副本里相对路径就是仓库根），缺脚本/桩都在副本里造，真实
# `packaging/` 的内容由前后的目录摘要核对，保证一个字节都没被改。
#
#   红 A：副本里没有 native-smoke.sh + 要求播放证据 → 必须红（不能静默跳过）；
#   绿 B：副本里放桩 → 必须按指定接口调用：
#         run --binary <解包后的 .app/Contents/MacOS/nova-desktop>
#             --report <.../native-smoke.json>
#         且桩生成非空 report 后，这一项才算 OK。
#
# 其他验收项（架构/版本/闭包/签名）在 Linux 上本来就不具备，会红——本测试只看
# 第 9 项（播放证据）这一条，不看整体退出码。
#
# 运行：bash packaging/macos/tests/native_smoke_gate.sh

set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../../.."

ACCEPT="packaging/macos/accept.sh"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
FAILED=0

# 本机没有 lipo/otool/codesign/shasum：用测试桩让 accept 的前置检查能真跑起来，
# 这样门禁才会开、才能验到 native-smoke 那一段（桩只进本测试的 PATH）。
. packaging/macos/tests/platform_stubs.sh
make_platform_stubs "$TMP/bin"
export PATH="$TMP/bin:$PATH"

if command -v sha256sum >/dev/null 2>&1; then HASH=sha256sum; else HASH=shasum; fi

# 真实源码树的摘要：跑完两个用例后必须一模一样，否则就是测试改了源码目录。
repo_digest() {
    find packaging Cargo.toml -type f 2>/dev/null | LC_ALL=C sort |
        while IFS= read -r f; do "$HASH" "$f"; done | "$HASH" | awk '{print $1}'
}

note_ok() { printf '绿   %s\n' "$*"; }
note_xx() {
    printf '红   %s\n' "$*" >&2
    FAILED=1
}

# 造一个能被 accept.sh 解包的最小假包：Nova.app + 里面的可执行文件 + 包内 SHA256SUMS。
make_fake_package() {
    local dist="$1" stage="$TMP/stage-$RANDOM"
    mkdir -p "$stage/Nova.app/Contents/MacOS" "$stage/Nova.app/Contents/Resources"
    cat >"$stage/Nova.app/Contents/MacOS/nova-desktop" <<'EOF'
#!/usr/bin/env bash
# 假二进制：只用于验证 accept.sh 的调用链，不冒充 Nova。
if [ "${1:-}" = "--version" ]; then echo "Nova 0.0.0-fake"; exit 0; fi
echo "USAGE: fake"; exit 2
EOF
    chmod +x "$stage/Nova.app/Contents/MacOS/nova-desktop"
    printf 'fake license\n' >"$stage/Nova.app/Contents/Resources/LICENSE"
    printf 'fake notice\n' >"$stage/Nova.app/Contents/Resources/tmdb-logo.NOTICE"
    printf 'fake svg\n' >"$stage/Nova.app/Contents/Resources/tmdb-logo.svg"
    (cd "$stage" && find Nova.app -type f | sort | while IFS= read -r f; do
        "$HASH" "$f"
    done >SHA256SUMS)
    mkdir -p "$dist"
    (cd "$stage" && tar -czf "$dist/nova-0.0.0-macos-arm64.tar.gz" Nova.app SHA256SUMS)
    (cd "$dist" && "$HASH" nova-0.0.0-macos-arm64.tar.gz >nova-0.0.0-macos-arm64.tar.gz.sha256)
}

# 隔离副本：accept.sh + 它 cd 上两层后会用到的相对路径 + 假包。with_stub=1 时才放桩。
make_sandbox() {
    local dist="$1" with_stub="$2" s="$TMP/sandbox"
    rm -rf "$s"
    mkdir -p "$s/packaging/macos" "$s/dist" "$s/rt"
    cp "$ACCEPT" "$s/packaging/macos/accept.sh"
    if [ -f packaging/macos/check-closure.sh ]; then
        cp packaging/macos/check-closure.sh "$s/packaging/macos/"
    fi
    # accept.sh 会跑这个校验器（报告要过 schema 才算绿），一并放进副本。
    if [ -f packaging/macos/check_smoke_report.py ]; then
        cp packaging/macos/check_smoke_report.py "$s/packaging/macos/"
    fi
    if [ -f Cargo.toml ]; then cp Cargo.toml "$s/"; fi
    cp "$dist/nova-0.0.0-macos-arm64.tar.gz" "$s/dist/"
    cp "$dist/nova-0.0.0-macos-arm64.tar.gz.sha256" "$s/dist/"
    if [ "$with_stub" = "1" ]; then
        mkdir -p "$s/packaging/native-smoke"
        cat >"$s/packaging/native-smoke/native-smoke.sh" <<EOF
#!/usr/bin/env bash
# 桩：selftest / capability 直接过；run 记下 argv，并写一份 schema 合规的 report
# （accept.sh 会拿 check_smoke_report.py 复验 schema 与 passed）。
cmd="\${1:-}"
[ "\$#" -gt 0 ] && shift
case "\$cmd" in
selftest | capability) exit 0 ;;
run) ;;
*) exit 1 ;;
esac
printf '%s\n' "run \$*" >"$s/argv.log"
report=""
prev=""
for a in "\$@"; do
    [ "\$prev" = "--report" ] && report="\$a"
    prev="\$a"
done
[ -n "\$report" ] || exit 1
printf '%s\n' '{"schema":"nova-native-smoke/run/1","verdict":{"schema":"nova-native-smoke/verdict/1","passed":true,"checks":[{"id":"stub","ok":true}],"reasons":[],"summary":{}},"run":{}}' >"\$report"
exit 0
EOF
        chmod +x "$s/packaging/native-smoke/native-smoke.sh"
    fi
    if [ "$with_stub" = "fail" ]; then
        # 失败桩：run 退 1，并在 --report 写一份 driver 形状的**失败报告**（与真实
        # 输出同样：verdict.passed=false + diagnostics）。用来钉住两件事：回退码非 0
        # 必须红；accept.sh 要把失败报告压成摘要打到 job 日志里。
        mkdir -p "$s/packaging/native-smoke"
        cat >"$s/packaging/native-smoke/native-smoke.sh" <<EOF
#!/usr/bin/env bash
cmd="\${1:-}"
[ "\$#" -gt 0 ] && shift
case "\$cmd" in
selftest | capability) exit 0 ;;
run) ;;
*) exit 1 ;;
esac
report=""
prev=""
for a in "\$@"; do
    [ "\$prev" = "--report" ] && report="\$a"
    prev="\$a"
done
printf '%s\n' '{}' >&2
printf '%s\n' '{"ok": false, "error": "播放失败：播放引擎内部出错，重试通常能恢复；若反复出现请查看日志"}' >&2
[ -n "\$report" ] || exit 1
cat >"\$report" <<'JSON'
{
  "schema": "nova-native-smoke/run/1",
  "verdict": {
    "schema": "nova-native-smoke/verdict/1",
    "passed": false,
    "checks": [{"id": "stage_play", "ok": false, "detail": "播放失败：播放引擎内部出错"}],
    "reasons": ["播放失败：播放引擎内部出错，重试通常能恢复；若反复出现请查看日志"],
    "summary": {}
  },
  "run": {
    "schema": "nova-native-smoke/run/1",
    "failure": {"stage": "play", "reason": "播放失败：播放引擎内部出错"}
  },
  "diagnostics": {
    "schema": "nova-native-smoke/diagnostics/1",
    "stage": "play",
    "engine_category": "Engine",
    "engine_line": "WARN 播放失败，分类=Engine（mpv 播放失败 code -20）",
    "metrics": {"state": "Failed", "position_ms": 0,
                "hwdec_requested": "videotoolbox", "hwdec_active": null,
                "rendered_frames": 0, "error": "播放引擎内部出错"},
    "app": {"log_bytes": 286, "exit_code": null, "debug_channel": true},
    "app_log_tail": "[error] vo: VO 初始化失败"
  }
}
JSON
exit 1
EOF
        chmod +x "$s/packaging/native-smoke/native-smoke.sh"
    fi
    printf '%s' "$s"
}

run_accept() {
    local sandbox="$1"
    shift
    (cd "$sandbox" && RUNNER_TEMP="$sandbox/rt" bash packaging/macos/accept.sh \
        --dist dist --arch arm64 --no-gui --require-playback-smoke "$@" 2>&1)
}

BEFORE="$(repo_digest)"
case "$TMP" in
"$(pwd)"/*) note_xx "临时目录落在源码树里（${TMP}），后续写入会污染 checkout" ;;
esac

echo "== 红 A：隔离副本里没有 native-smoke.sh 时，要求播放证据必须红 =="
DIST_A="$TMP/dist-a"
make_fake_package "$DIST_A"
SBX_A="$(make_sandbox "$DIST_A" 0)"
OUT_A="$(run_accept "$SBX_A")"
if printf '%s' "$OUT_A" | grep -q "缺 packaging/native-smoke/native-smoke.sh"; then
    note_ok "缺脚本 → 第 9 项明确红（不静默跳过）"
else
    note_xx "缺脚本却没有报「缺 packaging/native-smoke/native-smoke.sh」"
    printf '%s\n' "$OUT_A" | tail -n 8 >&2
fi
if printf '%s' "$OUT_A" | grep -q "OK   native-smoke"; then
    note_xx "缺脚本却把 native-smoke 这项判成了 OK"
else
    note_ok "缺脚本不会被记成 OK"
fi

echo "== 绿 B：隔离副本里有桩时，必须按指定接口调用并读 report =="
DIST_B="$TMP/dist-b"
make_fake_package "$DIST_B"
SBX_B="$(make_sandbox "$DIST_B" 1)"
OUT_B="$(run_accept "$SBX_B")"
if [ ! -f "$SBX_B/argv.log" ]; then
    note_xx "桩没被调用"
    printf '%s\n' "$OUT_B" | tail -n 8 >&2
else
    ARGV="$(cat "$SBX_B/argv.log")"
    case "$ARGV" in
    "run --binary "*"Nova.app/Contents/MacOS/nova-desktop --report "*"native-smoke.json")
        note_ok "接口正确：run --binary <解包产物>/Nova.app/Contents/MacOS/nova-desktop --report <…>/native-smoke.json"
        ;;
    *)
        note_xx "接口不对：${ARGV}"
        ;;
    esac
    if printf '%s' "$OUT_B" | grep -q "OK   native-smoke 通过"; then
        note_ok "桩返回 0 且 report 非空 → 第 9 项记 OK"
    else
        note_xx "桩返回 0 却没记 OK"
        printf '%s\n' "$OUT_B" | tail -n 8 >&2
    fi
    if printf '%s' "$OUT_B" | grep -q "缺 packaging/native-smoke"; then
        note_xx "桩存在却还报缺脚本"
    else
        note_ok "桩存在时不再报缺脚本"
    fi
fi

echo "== 绿 D：--smoke-report 指定的路径就是 harness 收到的 --report（release.yml 按最终包命名）=="
DIST_D="$TMP/dist-d"
make_fake_package "$DIST_D"
SBX_D="$(make_sandbox "$DIST_D" 1)"
WANT_D="$TMP/named/nova-0.1.0-macos-arm64.tar.gz.native-smoke.json"
mkdir -p "$(dirname "$WANT_D")"
OUT_D="$(run_accept "$SBX_D" --smoke-report "$WANT_D")"
case "$(cat "$SBX_D/argv.log" 2>/dev/null)" in
*"--report ${WANT_D}") note_ok "harness 收到 --report ${WANT_D}" ;;
*) note_xx "harness 没收到指定的 report 路径：$(cat "$SBX_D/argv.log" 2>/dev/null)" ;;
esac
if [ -s "$WANT_D" ] && printf '%s' "$OUT_D" | grep -q "OK   native-smoke 通过"; then
    note_ok "报告写在指定路径且第 9 项 OK"
else
    note_xx "指定路径没有报告或第 9 项没 OK"
fi

echo "== 红 C：run 失败(1) + 失败报告 → 第 9 项红，并把失败报告摘要打出来 =="
DIST_C="$TMP/dist-c"
make_fake_package "$DIST_C"
SBX_C="$(make_sandbox "$DIST_C" fail)"
OUT_C="$(run_accept "$SBX_C")"
RC_C=$?
if [ "$RC_C" -ne 0 ]; then
    note_ok "run 失败 → accept.sh 退出 ${RC_C}"
else
    note_xx "run 失败却整体退出 0"
fi
if printf '%s' "$OUT_C" | grep -q "native-smoke run 退出 1"; then
    note_ok "报出了 run 的退出码（1）"
else
    note_xx "没报 run 的退出码"
    printf '%s\n' "$OUT_C" | tail -n 8 >&2
fi
if printf '%s' "$OUT_C" | grep -q "OK   native-smoke 通过"; then
    note_xx "run 失败却把播放证据记成了 OK"
else
    note_ok "失败没有被记成 OK"
fi
for needle in "失败报告摘要" "stage=play" "mpv 错误类别=Engine" \
    "hwdec_requested" "vo: VO 初始化失败"; do
    if printf '%s' "$OUT_C" | grep -qF "$needle"; then
        note_ok "失败报告摘要里有「${needle}」"
    else
        note_xx "失败报告摘要里缺「${needle}」"
        printf '%s\n' "$OUT_C" | tail -n 12 >&2
    fi
done


AFTER="$(repo_digest)"
if [ "$BEFORE" = "$AFTER" ] && [ -n "$BEFORE" ]; then
    note_ok "packaging/ + Cargo.toml 摘要在两个用例前后一致（${BEFORE}）"
else
    note_xx "测试改了源码树：前=${BEFORE} 后=${AFTER}"
fi

echo "== 结果 =="
if [ "$FAILED" -ne 0 ]; then
    echo "有红灯" >&2
    exit 1
fi
echo "全部绿灯"
