#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# 红/绿：证明 accept.sh 的播放证据入口**真的会拦**。
#
# 背景：`packaging/native-smoke/native-smoke.sh` 由另一路提供（正在修安全边界、
# 尚未合入）。本测试只验两件事，全程在临时夹具上跑，不联网、不编译、不碰 dist/：
#   红 A：脚本不存在 + 要求播放证据 → 必须红（不能静默跳过这项）；
#   绿 B：脚本存在（用桩代替）→ 必须按指定接口调用：
#         run --binary <解包后的 .app/Contents/MacOS/nova-desktop>
#             --report <.../native-smoke.json>
#         且桩生成非空 report 后，这一项才算 OK。
#
# 其他验收项（架构/版本/闭包/签名）在 Linux 上本来就不具备，会红——本测试只看
# 第 7 项（播放证据）这一条，不看整体退出码。
#
# 运行：bash packaging/macos/tests/native_smoke_gate.sh

set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../../.."

ACCEPT="packaging/macos/accept.sh"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
FAILED=0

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
        shasum -a 256 "$f" 2>/dev/null || sha256sum "$f"
    done >SHA256SUMS)
    mkdir -p "$dist"
    (cd "$stage" && tar -czf "$dist/nova-0.0.0-macos-arm64.tar.gz" Nova.app SHA256SUMS)
    (cd "$dist" && (shasum -a 256 nova-0.0.0-macos-arm64.tar.gz 2>/dev/null ||
        sha256sum nova-0.0.0-macos-arm64.tar.gz) >nova-0.0.0-macos-arm64.tar.gz.sha256)
}

# 跑一次 accept 的第 7 项，把输出存起来供断言。
run_accept() {
    local dist="$1" report_dir="$2"
    RUNNER_TEMP="$report_dir" bash "$ACCEPT" \
        --dist "$dist" --arch arm64 --no-gui --require-playback-smoke 2>&1
}

echo "== 红 A：native-smoke 不存在时，要求播放证据必须红 =="
DIST_A="$TMP/dist-a"
make_fake_package "$DIST_A"
if [ -f packaging/native-smoke/native-smoke.sh ]; then
    note_xx "packaging/native-smoke/native-smoke.sh 已经存在了——本用例的前置（尚未合入）变了，改用别的方式验缺失分支"
else
    OUT_A="$(run_accept "$DIST_A" "$TMP/report-a")"
    if printf '%s' "$OUT_A" | grep -q "缺 packaging/native-smoke/native-smoke.sh"; then
        note_ok "缺脚本 → 第 7 项明确红（不静默跳过）"
    else
        note_xx "缺脚本却没有报「缺 packaging/native-smoke/native-smoke.sh」"
        printf '%s\n' "$OUT_A" | tail -n 8 >&2
    fi
    if printf '%s' "$OUT_A" | grep -q "OK   native-smoke"; then
        note_xx "缺脚本却把 native-smoke 这项判成了 OK"
    else
        note_ok "缺脚本不会被记成 OK"
    fi
fi

echo "== 绿 B：桩存在时，必须按指定接口调用并读 report =="
DIST_B="$TMP/dist-b"
make_fake_package "$DIST_B"
STUB_DIR="$TMP/stub"
mkdir -p "$STUB_DIR/packaging/native-smoke" "$STUB_DIR/packaging/macos" "$STUB_DIR/dist"
cp "$ACCEPT" "$STUB_DIR/packaging/macos/accept.sh"
cp -R packaging/macos/check-closure.sh "$STUB_DIR/packaging/macos/" 2>/dev/null || true
cp -R Cargo.toml "$STUB_DIR/" 2>/dev/null || true
# accept.sh 会 cd 到自己上面两层，所以按同样布局把仓库最小骨架复制过去。
STUB_LOG="$STUB_DIR/argv.log"
cat >"$STUB_DIR/packaging/native-smoke/native-smoke.sh" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$*" >"$STUB_LOG"
report=""
prev=""
for a in "\$@"; do
    [ "\$prev" = "--report" ] && report="\$a"
    prev="\$a"
done
[ -n "\$report" ] || exit 1
printf '{"fake":"native-smoke-report"}\n' >"\$report"
exit 0
EOF
chmod +x "$STUB_DIR/packaging/native-smoke/native-smoke.sh"
cp -R "$DIST_B/." "$STUB_DIR/dist/"
OUT_B="$(cd "$STUB_DIR" && RUNNER_TEMP="$STUB_DIR/rt" bash packaging/macos/accept.sh \
    --dist dist --arch arm64 --no-gui --require-playback-smoke 2>&1)"
if [ ! -f "$STUB_LOG" ]; then
    note_xx "桩没被调用"
    printf '%s\n' "$OUT_B" | tail -n 8 >&2
else
    ARGV="$(cat "$STUB_LOG")"
    case "$ARGV" in
    "run --binary "*"Nova.app/Contents/MacOS/nova-desktop --report "*"native-smoke.json")
        note_ok "接口正确：run --binary <解包产物>/Nova.app/Contents/MacOS/nova-desktop --report <…>/native-smoke.json"
        ;;
    *)
        note_xx "接口不对：${ARGV}"
        ;;
    esac
    if printf '%s' "$OUT_B" | grep -q "OK   native-smoke 通过"; then
        note_ok "桩返回 0 且 report 非空 → 第 7 项记 OK"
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

echo "== 结果 =="
if [ "$FAILED" -ne 0 ]; then
    echo "有红灯" >&2
    exit 1
fi
echo "全部绿灯"
