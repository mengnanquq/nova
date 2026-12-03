#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# 红/绿：accept.sh 的**执行门禁**（哈希没过就不许跑二进制）与播放报告校验器。
#
#   红  外层 .sha256 被改（其余前置用桩全部通过）→ 门禁必须关：
#       --version / 用法 / GUI 一律“跳过（执行门禁关闭）”，播放项直接红，
#       且会落 marker 的假 exe **一次都没被执行**
#   绿  前置全过 → 门禁开、假 exe 真的被执行（marker 出现）、整体退出 0
#   报告 check_smoke_report.py 的红/绿（schema / passed / 新鲜度）
#
# 本机没有 lipo/otool/codesign/shasum，用 $TMP/bin 里的**测试桩**替代——桩只在本
# 测试的 PATH 里生效，不写源码树、不改真实工具。全程不联网、不编译、不碰 dist/。
# 运行：bash packaging/macos/tests/accept_gate.sh

set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../../.."

ACCEPT="packaging/macos/accept.sh"
CHECK="packaging/macos/check_smoke_report.py"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
FAILED=0
STUB="$TMP/bin"

note_ok() { printf '绿   %s\n' "$*"; }
note_xx() {
    printf '红   %s\n' "$*" >&2
    FAILED=1
}

# ---- 测试桩（只进本测试的 PATH）------------------------------------------
. packaging/macos/tests/platform_stubs.sh
make_stubs() { make_platform_stubs "$STUB"; }

# 会落 marker 的假 exe：门禁没关的话，accept.sh 执行它就一定会留下痕迹。
make_script_exe() {
    local path="$1" version="$2"
    cat >"$path" <<EOF
#!/usr/bin/env bash
printf 'ran:%s\\n' "\$*" >>"\${MARKER_PATH:?}"
case "\${1:-}" in
--version) echo "nova-desktop ${version}"; exit 0 ;;
*) printf 'nova-desktop — Nova 桌面应用\\n错误：用法错误：未知选项 \`%s\`\\n' "\${1:-}" >&2; exit 2 ;;
esac
EOF
    chmod +x "$path"
}

make_pkg() {
    local dist="$1" exe="$2"
    local stage="$TMP/stage-$RANDOM"
    mkdir -p "$stage/Nova.app/Contents/MacOS" "$stage/Nova.app/Contents/Resources"
    cp "$exe" "$stage/Nova.app/Contents/MacOS/nova-desktop"
    printf 'fake license\n' >"$stage/Nova.app/Contents/Resources/LICENSE"
    printf 'fake notice\n' >"$stage/Nova.app/Contents/Resources/tmdb-logo.NOTICE"
    printf 'fake svg\n' >"$stage/Nova.app/Contents/Resources/tmdb-logo.svg"
    (cd "$stage" && find Nova.app -type f | LC_ALL=C sort |
        while IFS= read -r f; do shasum -a 256 "$f"; done >SHA256SUMS)
    mkdir -p "$dist"
    (cd "$stage" && tar -czf "$dist/nova-0.1.0-macos-arm64.tar.gz" Nova.app SHA256SUMS)
    (cd "$dist" && shasum -a 256 nova-0.1.0-macos-arm64.tar.gz \
        >nova-0.1.0-macos-arm64.tar.gz.sha256)
}

APP_VERSION="$(awk -F'"' '/^version/ { print $2; exit }' Cargo.toml)"
make_stubs
export PATH="$STUB:$PATH"

echo "== 红：外层 .sha256 被改（其余前置全过）→ 门禁关、没执行、播放项红 =="
D1="$TMP/d1"
MARKER1="$TMP/marker1"
rm -f "$MARKER1"
make_script_exe "$TMP/fake1" "$APP_VERSION"
make_pkg "$D1" "$TMP/fake1"
printf '0000000000000000000000000000000000000000000000000000000000000000  nova-0.1.0-macos-arm64.tar.gz\n' \
    >"$D1/nova-0.1.0-macos-arm64.tar.gz.sha256"
OUT1="$(MARKER_PATH="$MARKER1" RUNNER_TEMP="$TMP/rt1" \
    bash "$ACCEPT" --dist "$D1" --arch arm64 --no-gui --require-playback-smoke 2>&1)"
RC1=$?
if [ "$RC1" -ne 0 ]; then note_ok "前置哈希不过 → 退出 ${RC1}"; else note_xx "前置哈希不过却退出 0"; fi
if printf '%s' "$OUT1" | grep -q "外层 .sha256 校验失败"; then
    note_ok "报出了外层 .sha256 校验失败"
else
    note_xx "没报外层 .sha256 校验失败"
    printf '%s\n' "$OUT1" | tail -n 8 >&2
fi
if printf '%s' "$OUT1" | grep -q "前置（外层 sha256 / 架构 / 闭包 / 包内 SHA256SUMS）全过"; then
    note_xx "前置没过却说全过"
else
    note_ok "没有出现「前置全过」"
fi
if printf '%s' "$OUT1" | grep -q "不执行\*\*被测二进制"; then
    note_ok "打印了执行门禁关闭"
else
    note_xx "没打印执行门禁关闭"
    printf '%s\n' "$OUT1" | tail -n 8 >&2
fi
# 版本 / 用法 / GUI 三项都应是“跳过（执行门禁关闭）”
SKIPPED="$(printf '%s' "$OUT1" | grep -c '跳过（执行门禁关闭）')"
if [ "$SKIPPED" -ge 3 ]; then
    note_ok "版本/用法/GUI 三项都跳过了（${SKIPPED} 处）"
else
    note_xx "只跳过了 ${SKIPPED} 处，期望 >=3"
    printf '%s\n' "$OUT1" | grep '==' >&2
fi
if printf '%s' "$OUT1" | grep -q 'xx   .*native-smoke'; then
    note_ok "播放项明确红（不拿窗口句柄/--version 顶替）"
else
    note_xx "播放项没有明确红"
fi
if [ -e "$MARKER1" ]; then
    note_xx "门禁关着，二进制却被执行了（marker：$(cat "$MARKER1")）"
else
    note_ok "marker 不存在——被测二进制一次都没被执行"
fi

echo "== 绿：前置全过 → 门禁开、真的执行、整体退出 0 =="
D2="$TMP/d2"
MARKER2="$TMP/marker2"
rm -f "$MARKER2"
make_script_exe "$TMP/fake2" "$APP_VERSION"
make_pkg "$D2" "$TMP/fake2"
OUT2="$(MARKER_PATH="$MARKER2" RUNNER_TEMP="$TMP/rt2" \
    bash "$ACCEPT" --dist "$D2" --arch arm64 --no-gui 2>&1)"
RC2=$?
if printf '%s' "$OUT2" | grep -q "允许执行二进制"; then
    note_ok "前置全过 → 门禁开"
else
    note_xx "前置全过却没开门禁"
    printf '%s\n' "$OUT2" | tail -n 12 >&2
fi
if [ -e "$MARKER2" ]; then
    note_ok "marker 出现——门禁开后真的执行了被测二进制（$(cat "$MARKER2")）"
else
    note_xx "门禁开了，二进制却没被执行"
fi
if [ "$RC2" -eq 0 ]; then
    note_ok "全部前置 + 执行项都过 → 退出 0"
else
    note_xx "绿用例退出 ${RC2}"
    printf '%s\n' "$OUT2" | grep '^xx' >&2
fi

echo "== 播放报告校验器 check_smoke_report.py =="
R="$TMP/report.json"
GOOD='{"schema":"nova-native-smoke/run/1","verdict":{"schema":"nova-native-smoke/verdict/1","passed":true,"checks":[{"id":"a","ok":true}],"reasons":[],"summary":{}},"run":{}}'
S="$(date +%s)"
printf '%s' "$GOOD" >"$R"
if python3 "$CHECK" --report "$R" --started-at "$S" >/dev/null; then
    note_ok "合格 report → 0（macOS 报告不带 isolation 字段也算合格）"
else
    note_xx "合格 report 却判红"
fi
if PYTHONIOENCODING=cp1252 python3 "$CHECK" --report "$R" --started-at "$S" >/dev/null 2>&1; then
    note_ok "非 UTF-8 控制台下合格 report 仍 → 0"
else
    note_xx "非 UTF-8 控制台下合格 report 判红（编码崩溃？）"
fi
printf '%s' "$GOOD" | sed 's/"passed":true/"passed":false/' >"$R"
if python3 "$CHECK" --report "$R" --started-at "$S" >/dev/null; then
    note_xx "passed=false 却判绿"
else
    note_ok "passed=false → 红"
fi
printf '%s' "$GOOD" | sed 's#nova-native-smoke/run/1#evil/1#' >"$R"
if python3 "$CHECK" --report "$R" --started-at "$S" >/dev/null; then
    note_xx "schema 不对却判绿"
else
    note_ok "schema 不对 → 红"
fi
printf '%s' "$GOOD" >"$R"
if python3 "$CHECK" --report "$R" --started-at "$((S + 3600))" >/dev/null; then
    note_xx "过期 report（上次跑剩下的）却判绿"
else
    note_ok "过期 report → 红（不许拿旧文件顶替）"
fi
printf '%s' "$GOOD" | sed 's/"run":{}/"run":{"isolation":{"debug_socket_used":true}}/' >"$R"
if python3 "$CHECK" --report "$R" --started-at "$S" >/dev/null; then
    note_xx "debug_socket_used=true 却判绿"
else
    note_ok "调试端口被用过 → 红"
fi
rm -f "$R"
if python3 "$CHECK" --report "$R" --started-at "$S" >/dev/null; then
    note_xx "report 缺失却判绿"
else
    note_ok "report 缺失 → 红"
fi

echo "== 结果 =="
if [ "$FAILED" -ne 0 ]; then
    echo "有红灯" >&2
    exit 1
fi
echo "全部绿灯"
