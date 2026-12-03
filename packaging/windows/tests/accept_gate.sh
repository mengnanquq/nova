#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# 红/绿：accept.sh 的**执行门禁**（哈希没过就不许跑二进制）与播放报告校验器。
#
#   红 1  外层 .sha256 被改（其余前置全过）→ 门禁必须关：--version / 用法 / GUI /
#         播放冒烟一律“跳过（执行门禁关闭）”，播放项直接红
#   红 2  假 exe 会落 marker：门禁关时 marker **必须不存在**（真的一次都没执行）
#   绿    前置全过 → 门禁开，且明确打印“允许执行二进制”，随后真的去执行
#   报告  check_smoke_report.py 的红/绿（schema / passed / 新鲜度 / 调试端口字段）
#
# 全程在 $TMP 里造包，不联网、不编译、不碰 dist/、不写源码树。
# 运行：bash packaging/windows/tests/accept_gate.sh

set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../../.."

ACCEPT="packaging/windows/accept.sh"
MAKE_PE="packaging/windows/tests/make_pe.py"
CHECK="packaging/windows/check_smoke_report.py"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
FAILED=0

note_ok() { printf '绿   %s\n' "$*"; }
note_xx() {
    printf '红   %s\n' "$*" >&2
    FAILED=1
}

# 会落 marker 的假 exe：门禁没关的话，accept.sh 执行它就一定会留下痕迹。
make_script_exe() {
    local path="$1"
    cat >"$path" <<'EOF'
#!/usr/bin/env bash
printf 'ran:%s\n' "$*" >>"${MARKER_PATH:?}"
case "${1:-}" in
--version) echo "nova-desktop 0.1.0"; exit 0 ;;
*) printf 'nova-desktop — Nova 桌面应用\n错误：用法错误：未知选项 `%s`\n' "${1:-}" >&2; exit 2 ;;
esac
EOF
    chmod +x "$path"
}

# 前置（架构 / 闭包）要用的真实 PE 夹具：make_pe.py 现场拼，不依赖外部产物。
make_pe_exe() {
    python3 "$MAKE_PE" --out "$1" --machine x86_64 --dll libmpv-2.dll
}

make_pkg() {
    local dir="$1" exe="$2"
    mkdir -p "$dir"
    cp "$exe" "$dir/nova-desktop.exe"
    if [ ! -f "$dir/libmpv-2.dll" ]; then
        python3 "$MAKE_PE" --out "$dir/libmpv-2.dll" --machine x86_64 --export mpv_create
    fi
    printf 'fake license\n' >"$dir/LICENSE"
    printf 'fake notice\n' >"$dir/tmdb-logo.NOTICE"
    printf 'fake svg\n' >"$dir/tmdb-logo.svg"
    (cd "$dir" && sha256sum nova-desktop.exe libmpv-2.dll LICENSE \
        tmdb-logo.NOTICE tmdb-logo.svg >SHA256SUMS)
    # 显式列文件，别把正在生成的 zip 自己也归进去。
    (cd "$dir" && 7z a -tzip "$TMP/pkg.zip" nova-desktop.exe libmpv-2.dll \
        LICENSE tmdb-logo.NOTICE tmdb-logo.svg SHA256SUMS >/dev/null)
    mv "$TMP/pkg.zip" "$dir/nova-0.1.0-windows-x64.zip"
    (cd "$dir" && sha256sum nova-0.1.0-windows-x64.zip >nova-0.1.0-windows-x64.zip.sha256)
}

echo "== 红 1：外层 .sha256 被改（其余前置都过）→ 门禁关、播放项红 =="
D1="$TMP/d1"
mkdir -p "$D1"
make_pe_exe "$TMP/exe1.exe"
make_pkg "$D1" "$TMP/exe1.exe"
printf '0000000000000000000000000000000000000000000000000000000000000000  nova-0.1.0-windows-x64.zip\n' \
    >"$D1/nova-0.1.0-windows-x64.zip.sha256"
OUT1="$(bash "$ACCEPT" --dist "$D1" --require-playback-smoke --no-gui 2>&1)"
RC1=$?
if [ "$RC1" -ne 0 ]; then note_ok "前置哈希不过 → 退出 ${RC1}"; else note_xx "前置哈希不过却退出 0"; fi
if printf '%s' "$OUT1" | grep -q "外层 .sha256 校验失败"; then
    note_ok "报出了外层 .sha256 校验失败"
else
    note_xx "没报外层 .sha256 校验失败"
fi
if printf '%s' "$OUT1" | grep -q "不执行\*\*被测二进制"; then
    note_ok "打印了执行门禁关闭"
else
    note_xx "没打印执行门禁关闭"
    printf '%s\n' "$OUT1" | tail -n 10 >&2
fi
# 版本 / 用法 / GUI 三项都是“跳过（执行门禁关闭）”；播放项是自己的明确红。
SKIPPED="$(printf '%s' "$OUT1" | grep -c '跳过（执行门禁关闭）')"
if [ "$SKIPPED" -ge 3 ]; then
    note_ok "版本/用法/GUI 三项都跳过了（${SKIPPED} 处）"
else
    note_xx "只跳过了 ${SKIPPED} 处，期望 >=3"
fi
if printf '%s' "$OUT1" | grep -q 'xx   .*windows-smoke'; then
    note_ok "播放项明确红（不拿别的顶替）"
else
    note_xx "播放项没有明确红"
fi
if printf '%s' "$OUT1" | grep -q "允许执行二进制"; then
    note_xx "前置没过却打印了「允许执行二进制」"
else
    note_ok "没有出现「允许执行二进制」"
fi

echo "== 红 2：门禁关时，会落 marker 的假 exe 一次都没被执行 =="
D2="$TMP/d2"
mkdir -p "$D2"
MARKER="$TMP/marker2"
rm -f "$MARKER"
make_script_exe "$TMP/fake.exe"
# 用脚本当 exe：它跑起来必然落 marker；架构/闭包在这台机器上过不了，正好一起验
# “任何前置红都不得继续执行”。
make_pkg "$D2" "$TMP/fake.exe"
MARKER_PATH="$MARKER" bash "$ACCEPT" --dist "$D2" --require-playback-smoke --no-gui \
    >"$TMP/out2.log" 2>&1
RC2=$?
if [ "$RC2" -ne 0 ]; then note_ok "退出 ${RC2}"; else note_xx "竟然退出 0"; fi
if [ -e "$MARKER" ]; then
    note_xx "门禁关着，二进制却被执行了（marker：$(cat "$MARKER")）"
else
    note_ok "marker 不存在——被测二进制一次都没被执行"
fi

echo "== 绿：前置全过 → 门禁开，且随后真的去执行 =="
D3="$TMP/d3"
mkdir -p "$D3"
make_pe_exe "$TMP/exe3.exe"
make_pkg "$D3" "$TMP/exe3.exe"
OUT3="$(bash "$ACCEPT" --dist "$D3" --no-gui 2>&1)"
if printf '%s' "$OUT3" | grep -q "允许执行二进制"; then
    note_ok "前置全过 → 门禁开"
else
    note_xx "前置全过却没开门禁"
    printf '%s\n' "$OUT3" | tail -n 12 >&2
fi
if printf '%s' "$OUT3" | grep -q -- "--version 退出码"; then
    note_ok "门禁开后真的尝试执行了（本机是 Linux，PE 跑不起来属预期）"
elif printf '%s' "$OUT3" | grep -q "OK   --version"; then
    note_ok "门禁开后真的执行了 --version"
else
    note_xx "门禁开了却没有执行 --version"
fi

echo "== 播放报告校验器 check_smoke_report.py =="
R="$TMP/report.json"
GOOD='{"schema":"nova-windows-smoke/run/1","verdict":{"schema":"nova-windows-smoke/verdict/1","passed":true,"checks":[{"id":"a","ok":true}],"reasons":[],"summary":{}},"run":{"isolation":{"debug_socket_used":false}}}'
S="$(date +%s)"
printf '%s' "$GOOD" >"$R"
if python3 "$CHECK" --report "$R" --started-at "$S" >/dev/null; then
    note_ok "合格 report → 0"
else
    note_xx "合格 report 却判红"
fi
# run 47040090400：Windows 控制台 cp1252，中文结论一 print 就崩，合格 report 被记成红。
if PYTHONIOENCODING=cp1252 python3 "$CHECK" --report "$R" --started-at "$S" >/dev/null 2>&1; then
    note_ok "cp1252 控制台下合格 report 仍 → 0"
else
    note_xx "cp1252 控制台下合格 report 判红（编码崩溃？）"
fi
printf '%s' "$GOOD" | sed 's/"passed":true/"passed":false/' >"$R"
if python3 "$CHECK" --report "$R" --started-at "$S" >/dev/null; then
    note_xx "passed=false 却判绿"
else
    note_ok "passed=false → 红"
fi
printf '%s' "$GOOD" | sed 's#nova-windows-smoke/run/1#evil/1#' >"$R"
if python3 "$CHECK" --report "$R" --started-at "$S" >/dev/null; then
    note_xx "schema 不对却判绿"
else
    note_ok "schema 不对 → 红"
fi
printf '%s' "$GOOD" | sed 's/"debug_socket_used":false/"debug_socket_used":true/' >"$R"
if python3 "$CHECK" --report "$R" --started-at "$S" >/dev/null; then
    note_xx "debug_socket_used=true 却判绿"
else
    note_ok "调试端口被用过 → 红"
fi
printf '%s' "$GOOD" >"$R"
if python3 "$CHECK" --report "$R" --started-at "$((S + 3600))" >/dev/null; then
    note_xx "过期 report（上次跑剩下的）却判绿"
else
    note_ok "过期 report → 红（不许拿旧文件顶替）"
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
