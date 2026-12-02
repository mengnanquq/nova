#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# 最小播放验收（fixture 版）：用**打包后的 Nova 自己**播一段合成片，并用**外部证据**
# 判定它真的在出画面。
#
# 判据（三条都必须满足，缺一条就是红）：
#   1. 进程与原生窗口持续存在（macOS：`pgrep` + 窗口位置可取）；
#   2. **外部**窗口位图采样 ≥2 次：既不是纯黑也不是纯色，且两次采样内容不同
#      ——这证明"有画面在动"，而不是"进程活着但窗口是空的"；
#   3. fixture 服务端的访问日志里出现过这条媒体 URL——证明是 Nova 来取的流。
#
# 明确**不算**证据的三件事（本脚本一律不做、也不认）：
#   - 在 runner 上用宿主 mpv CLI 播同一个文件——那只证明 mpv 能播，不证明 Nova 能播；
#   - 只看 Nova 自己的 `metrics`/`capture` 输出——那是被测方自述，只当辅助信息记录；
#   - 进程还在、窗口还在但没有外部画面采样——那只证明它没崩。
#
# Windows：本脚本**不支持**（传 `--exe` 会明确红）。原因见下面 B——Windows 的调试
# 通道被显式关闭，外部发不出 `play`，没有可用的驱动入口；这里不去调用未实现的端点，
# 也不拿宿主 mpv CLI 顶替。
#
# 与最终验收的关系（2026-12-02）：**最终包的播放证据入口是
# `packaging/native-smoke/native-smoke.sh`**（另一路在修安全边界、尚未合入；
# `accept.sh --require-playback-smoke` 调它，缺了就红）。本脚本保留为独立自检：
# 外部位图采样 + fixture 服务端访问日志，供需要“外部画面证据”时单独跑，
# **不作为 accept 的证据源**，也不替代 native-smoke 的结论。
#
# 已知前置（2026-12-02 的状态，缺哪条就明确红，不猜、不绕）：
#   A. Nova 的播放入口是**服务器条目**：调试通道 `play <item>` 要求本地缓存里已有该条目，
#      没有"直接播本地文件"的入口（docs/debugging.md）。所以必须有 fixture 服务端：
#      给出最小媒体库 + 一个指向本地合成片的条目。
#   B. Windows 上调试通道显式不支持（release/port-app：`--debug-socket` 被忽略），
#      外部发不出 `play`——要补一条驱动入口属于 crates/ 的改动，不在 packaging 分支范围内。
#   C. macOS 上取窗口位置要辅助功能权限、截屏要屏幕录制权限；runner 上通常没授权，
#      届时必须报"缺权限"，绝不能把"截不到图"当成通过。
#
# 退出码：0 证据齐全；1 前置缺失或证据不足（末尾列出缺什么）。

set -uo pipefail

usage() {
    cat <<'USAGE'
usage: playback-smoke.sh [--app <Nova.app>]
                         [--fixture-dir <dir>] [--samples <n>] [--seconds <n>]

  --app <路径>         macOS 的 Nova.app（本脚本只支持 macOS）
  --exe <路径>         Windows 的 nova-desktop.exe——会**明确拒绝**，见文件头说明
  --fixture-dir <dir>  合成片与采样目录，默认 $TMPDIR/nova-playback-fixture
  --samples <n>        外部窗口采样次数，默认 3（至少 2）
  --seconds <n>        每次采样之间的秒数，默认 4
USAGE
}

APP=""
EXE=""
FIXTURE_DIR="${TMPDIR:-/tmp}/nova-playback-fixture"
SAMPLES=3
GAP=4

while [ $# -gt 0 ]; do
    case "$1" in
    --app) APP="${2:?--app 需要一个路径}"; shift 2 ;;
    --exe) EXE="${2:?--exe 需要一个路径}"; shift 2 ;;
    --fixture-dir) FIXTURE_DIR="${2:?--fixture-dir 需要一个路径}"; shift 2 ;;
    --samples) SAMPLES="${2:?--samples 需要一个数字}"; shift 2 ;;
    --seconds) GAP="${2:?--seconds 需要一个数字}"; shift 2 ;;
    -h | --help) usage; exit 0 ;;
    *) echo "错误：未知参数 $1" >&2; usage >&2; exit 1 ;;
    esac
done

FAILURES=0
MISSING=()
ok() { printf 'OK   %s\n' "$*"; }
fail() {
    printf 'xx   %s\n' "$*" >&2
    FAILURES=$((FAILURES + 1))
}
missing() {
    printf '缺   %s\n' "$*" >&2
    MISSING+=("$1")
    FAILURES=$((FAILURES + 1))
}

if [ -z "$APP" ] && [ -z "$EXE" ]; then
    echo "错误：至少给 --app 或 --exe" >&2
    exit 1
fi

echo "== 0) 前置条件 =="
# A. fixture 服务端是否就位（由调用方或 CI 另一个步骤提供）。
if [ -n "${NOVA_FIXTURE_READY:-}" ] && [ -f "$NOVA_FIXTURE_READY" ]; then
    ok "fixture 服务端就绪标记：$NOVA_FIXTURE_READY"
elif [ -n "${NOVA_FIXTURE_BASE_URL:-}" ]; then
    ok "fixture 服务端地址：${NOVA_FIXTURE_BASE_URL}"
else
    missing "fixture 服务端：既没有 NOVA_FIXTURE_BASE_URL 也没有就绪标记——没有服务端就没有可播的条目"
fi

# B. 合成片：与 docs/testing 的口径一致（testsrc2 + sine，非用户媒体）。
mkdir -p "$FIXTURE_DIR"
CLIP="$FIXTURE_DIR/clip.mp4"
if [ -f "$CLIP" ] && [ -s "$CLIP" ]; then
    ok "合成片已存在：$CLIP"
elif command -v ffmpeg >/dev/null 2>&1; then
    if ffmpeg -hide_banner -loglevel error -y \
        -f lavfi -i "testsrc2=size=640x360:rate=30" \
        -f lavfi -i "sine=frequency=440:sample_rate=48000" \
        -t 10 -c:v libx264 -pix_fmt yuv420p -c:a aac "$CLIP"; then
        ok "合成片已生成：$CLIP"
    else
        missing "合成片：ffmpeg 生成失败"
    fi
else
    missing "合成片：没有 ffmpeg，也没有现成的 $CLIP"
fi

# C. 驱动入口：Windows 上没有调试通道，发不出 play。
if [ -n "$EXE" ]; then
    missing "驱动入口：Windows 的调试通道被显式关闭（release/port-app），外部发不出 play；需要 crates/ 侧改动，不在 packaging 分支范围内"
fi

if [ "$FAILURES" -gt 0 ]; then
    echo "" >&2
    echo "前置缺失，播放验收无法进行（不猜、不绕、不用宿主 mpv 顶替）：" >&2
    if [ "${#MISSING[@]}" -gt 0 ]; then
        for item in "${MISSING[@]}"; do
            echo "  - $item" >&2
        done
    fi
    exit 1
fi

echo "== 1) 启动 Nova 并进入播放 =="
DRIVER="${NOVA_PLAYBACK_DRIVER:-}"
if [ -z "$DRIVER" ]; then
    missing "驱动脚本：NOVA_PLAYBACK_DRIVER 未指定（谁来发 play 命令？）"
    echo "缺驱动，无法继续" >&2
    exit 1
fi
if ! bash "$DRIVER" --app "$APP" --clip "$CLIP"; then
    fail "驱动脚本没能把 Nova 带进播放状态"
    exit 1
fi
ok "驱动脚本报告已进入播放"

echo "== 2) 外部窗口画面采样 =="
mkdir -p "$FIXTURE_DIR"

capture_once() {
    capture_macos "$1"
}

if [ "$SAMPLES" -lt 2 ]; then
    echo "采样次数改成至少 2（收到 ${SAMPLES}）"
    SAMPLES=2
fi

DIGESTS=()
NONFLAT=0
i=1
while [ "$i" -le "$SAMPLES" ]; do
    stat_line="$(capture_once "$i")"
    echo "采样 ${i}/${SAMPLES}：${stat_line}"
    case "$stat_line" in
    colors=*)
        color_count="$(printf '%s' "$stat_line" | sed -n 's/.*colors=\([0-9]*\).*/\1/p')"
        digest_value="$(printf '%s' "$stat_line" | sed -n 's/.*digest=\([0-9]*\).*/\1/p')"
        if [ "${color_count:-0}" -gt 1 ]; then
            NONFLAT=$((NONFLAT + 1))
        fi
        DIGESTS+=("${digest_value:-0}")
        ;;
    no-window-bounds*)
        fail "取不到窗口位置：${stat_line}（macOS 需要辅助功能权限，按缺权限处理，不算通过）"
        ;;
    capture-failed*)
        fail "截不到窗口：${stat_line}（按缺权限处理，不算通过）"
        ;;
    no-window)
        fail "没有可采样的原生窗口"
        ;;
    *)
        fail "第 ${i} 次采样失败：${stat_line}"
        ;;
    esac
    if [ "$i" -lt "$SAMPLES" ]; then
        sleep "$GAP"
    fi
    i=$((i + 1))
done

DIFFERENT=0
if [ "${#DIGESTS[@]}" -ge 2 ]; then
    first_digest="${DIGESTS[0]}"
    rest_index=1
    while [ "$rest_index" -lt "${#DIGESTS[@]}" ]; do
        if [ "${DIGESTS[$rest_index]}" != "$first_digest" ]; then
            DIFFERENT=1
        fi
        rest_index=$((rest_index + 1))
    done
fi

if [ "$NONFLAT" -ge 2 ]; then
    ok "外部采样非纯色：${NONFLAT}/${SAMPLES}"
else
    fail "外部采样几乎全是纯色/黑帧：${NONFLAT}/${SAMPLES}（窗口在但没有画面）"
fi
if [ "$DIFFERENT" -eq 1 ]; then
    ok "两次采样内容不同（有画面在动）"
else
    fail "两次采样内容完全一样（可能是静止的空窗口）"
fi

echo "== 3) fixture 服务端访问证据 =="
if [ -n "${NOVA_FIXTURE_LOG:-}" ] && [ -f "$NOVA_FIXTURE_LOG" ]; then
    if grep -qF "$(basename "$CLIP")" "$NOVA_FIXTURE_LOG"; then
        ok "服务端日志里出现过合成片的请求"
    else
        fail "服务端日志里没有合成片的请求——Nova 没真的来取过媒体"
    fi
else
    missing "服务端访问日志：NOVA_FIXTURE_LOG 未提供（没法证明是 Nova 来取的流）"
fi

echo "== 结果 =="
if [ "$FAILURES" -gt 0 ]; then
    echo "播放验收未通过（${FAILURES} 项）：" >&2
    if [ "${#MISSING[@]}" -gt 0 ]; then
        for item in "${MISSING[@]}"; do
            echo "  - $item" >&2
        done
    fi
    echo "提醒：宿主 mpv CLI 播同一文件**不算** Nova 的播放证据，本脚本也不做这件事。" >&2
    exit 1
fi
echo "播放验收通过（外部画面采样 + 服务端访问日志）"
