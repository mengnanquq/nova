#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 2 小时播放长跑（soak）的运行入口。见 docs/testing.md「2 小时播放长跑（soak）」。
#
# 用法：
#   scripts/playback-soak.sh smoke  [--seconds N]   前台短跑（默认 25s）+ 两条负向对照
#   scripts/playback-soak.sh start  [--seconds N]   起正式长跑（默认 7300s，systemd unit）
#   scripts/playback-soak.sh status [--run DIR]     单元状态 + 最新心跳
#   scripts/playback-soak.sh verify [--run DIR]     校验证据（0=通过 2=还在跑 1=失败）
#   scripts/playback-soak.sh stop   [--run DIR]     停单元
#   scripts/playback-soak.sh clean                  停单元并删掉自己那一个运行目录
#
# 素材与日志只在 mktemp 建的**用户私有**目录里（0700，名字随机，不进 git）；运行目录
# 记在 $XDG_STATE_HOME/nova-playback-soak/last-run，`clean` 只删这一个（校验所有权 +
# 标记文件），不会对用户可任设的路径做 `rm -rf`。正式跑由独立 user systemd transient
# unit 承载并带 `RuntimeMaxSec`，工具/代理断开也不会留下没人杀的进程。
#
# 环境变量（都有默认值）：
#   NOVA_SOAK_SECONDS         7300（正式跑；验收下限 7200，多出的 100s 给首帧/收尾）
#   NOVA_SOAK_MEDIA_SECONDS   8100（素材时长，必须 > 正式跑）
#   NOVA_SOAK_RUNTIME_MAX     7800（systemd RuntimeMaxSec，约 2h10m）
#   NOVA_SOAK_SMOKE_SECONDS   25
#   CARGO_TARGET_DIR          $WT/target
#   NOVA_SOAK_BIN             复用一个已经编译好的 soak 测试二进制（可选）

set -euo pipefail

WT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
STATE="${XDG_STATE_HOME:-$HOME/.local/state}/nova-playback-soak"
POINTER="$STATE/last-run"
MARKER=".nova-playback-soak-run"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$WT/target}"

SECONDS_RUN="${NOVA_SOAK_SECONDS:-7300}"
MEDIA_SECONDS="${NOVA_SOAK_MEDIA_SECONDS:-8100}"
RUNTIME_MAX="${NOVA_SOAK_RUNTIME_MAX:-7800}"
SMOKE_SECONDS="${NOVA_SOAK_SMOKE_SECONDS:-25}"
BIN="${NOVA_SOAK_BIN:-}"

SOAK_TEST="soak_continuous_playback_meets_wall_clock_budget"

log() { printf '%s\n' "$*" >&2; }
die() { log "错误：$*"; exit 1; }
need() { command -v "$1" >/dev/null 2>&1 || die "缺少命令 $1"; }

usage() { sed -n '7,14p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; }

COMMAND="${1:-}"
[ -n "$COMMAND" ] || { usage; exit 1; }
shift || true

RUN_DIR=""
SECONDS_GIVEN=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --seconds) shift; [ "$#" -gt 0 ] || die "--seconds 缺少值"; SECONDS_RUN="$1"; SECONDS_GIVEN=1 ;;
    --run) shift; [ "$#" -gt 0 ] || die "--run 缺少值"; RUN_DIR="$1" ;;
    --help|-h) usage; exit 0 ;;
    *) die "不认识的参数：$1" ;;
  esac
  shift
done

# ---- 运行目录（用户私有、随机名、可校验） --------------------------------

state_init() { mkdir -p -m 700 "$STATE"; }

# 只认自己建的目录：名字前缀 + 所有权 + 标记文件，三者都对才算。
assert_own_run() {
  local dir="$1"
  [ -d "$dir" ] || die "运行目录不存在：$dir"
  case "$(basename "$dir")" in
    nova-playback-soak-*) ;;
    *) die "拒绝操作：$dir 不是本脚本建的运行目录（名字前缀不对）" ;;
  esac
  [ -f "$dir/$MARKER" ] || die "拒绝操作：$dir 里没有标记文件 $MARKER"
  [ "$(stat -c %u "$dir")" = "$(id -u)" ] || die "拒绝操作：$dir 不属于当前用户"
}

new_run_dir() {
  state_init
  local stamp dir
  stamp="$(date -u +%Y%m%dT%H%M%SZ)"
  # mktemp 建 0700 且名字随机：不用共享可预测路径，不跟随既有符号链接。
  dir="$(mktemp -d "${TMPDIR:-/tmp}/nova-playback-soak-${stamp}-XXXXXXXX")"
  printf 'nova playback soak run\n' > "$dir/$MARKER"
  printf '%s\n' "$dir" > "$POINTER"
  printf '%s\n' "$dir"
}

resolve_run() {
  if [ -n "$RUN_DIR" ]; then
    assert_own_run "$RUN_DIR"
    printf '%s\n' "$RUN_DIR"
    return 0
  fi
  [ -s "$POINTER" ] || die "没有记录中的运行目录（先 start/smoke，或 --run 指定）"
  local dir
  dir="$(cat "$POINTER")"
  assert_own_run "$dir"
  printf '%s\n' "$dir"
}

# ---- 素材（临时目录里现生成，>2h 单文件，真有运动） ----------------------

ensure_media() {
  local dir="$1" media base f1 f2 loops
  need ffmpeg
  need ffprobe
  media="$dir/media-${MEDIA_SECONDS}s.mp4"
  base="$dir/base-30s.mp4"
  if [ -s "$media" ] && [ -s "$dir/media.txt" ]; then
    printf '%s\n' "$media"
    return 0
  fi
  log "生成 30s 基础片（testsrc + 横向移动红块）…"
  ffmpeg -v error -f lavfi -i "testsrc=duration=30:size=640x360:rate=30" \
    -f lavfi -i "sine=frequency=440:duration=30" \
    -vf "drawbox=x='mod(t*200,550)':y=120:w=90:h=90:color=red@1:t=fill" \
    -c:v libx264 -preset veryfast -crf 32 -g 60 -pix_fmt yuv420p \
    -c:a aac -b:a 64k -ac 2 -y "$base"
  f1="$(ffmpeg -v error -ss 1 -i "$base" -frames:v 1 -f rawvideo -pix_fmt gray - 2>/dev/null | md5sum | cut -d' ' -f1)"
  f2="$(ffmpeg -v error -ss 20 -i "$base" -frames:v 1 -f rawvideo -pix_fmt gray - 2>/dev/null | md5sum | cut -d' ' -f1)"
  [ "$f1" != "$f2" ] || die "基础片第 1s 与第 20s 的帧完全相同（没有运动）"

  loops=$(( MEDIA_SECONDS / 30 ))
  log "用 -stream_loop + -c copy 拼成 ${MEDIA_SECONDS}s（${loops} 段，不重新编码）…"
  ffmpeg -v error -stream_loop "$(( loops - 1 ))" -i "$base" -c copy -t "$MEDIA_SECONDS" -y "$media"
  {
    echo "media=$media"
    echo "duration_target=${MEDIA_SECONDS}s"
    echo "generated_utc=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    echo "base_motion_md5_1s=$f1"
    echo "base_motion_md5_20s=$f2"
    ffprobe -v error -show_entries format=duration,size,bit_rate \
      -show_entries stream=codec_type,codec_name,width,height,r_frame_rate,nb_frames,duration \
      -of default=nw=1 "$media"
  } > "$dir/media.txt"
  printf '%s\n' "$media"
}

# ---- 编译（只编 soak 目标：feature 门控，普通 cargo test 永远不碰） -------

build_binary() {
  if [ -n "$BIN" ]; then
    [ -x "$BIN" ] || die "NOVA_SOAK_BIN=$BIN 不可执行"
    printf '%s\n' "$BIN"
    return 0
  fi
  need cargo
  need jq
  local bin
  bin="$(cd "$WT" && cargo test -p nova-playback-mpv --features soak --test soak --no-run \
      --message-format=json 2>/dev/null \
    | jq -r 'select(.reason=="compiler-artifact" and .target.name=="soak" and .executable!=null) | .executable' \
    | tail -1)"
  [ -n "$bin" ] && [ -x "$bin" ] || die "找不到 soak 测试可执行文件（cargo --no-run 失败？）"
  printf '%s\n' "$bin"
}

# ---- smoke：短跑 + 两条负向对照 -----------------------------------------

cmd_smoke() {
  [ "$SECONDS_GIVEN" -eq 1 ] || SECONDS_RUN="$SMOKE_SECONDS"
  local dir media bin
  dir="$(new_run_dir)"
  media="$(ensure_media "$dir")"
  bin="$(build_binary)"
  log "== 短跑：${SECONDS_RUN}s（单独标注，不冒充正式验收） =="
  NOVA_SOAK_MEDIA="$media" NOVA_SOAK_DIR="$dir" NOVA_SOAK_SECONDS="$SECONDS_RUN" \
    NOVA_SOAK_LABEL="smoke-${SECONDS_RUN}s" \
    "$bin" --ignored --nocapture --exact "$SOAK_TEST"
  log "== 负向对照 1：素材比预算短 → 必须判 early_eof =="
  "$bin" --ignored --nocapture --exact soak_negative_control_short_clip_is_rejected
  log "== 负向对照 2：主动 pause → 必须判停滞（有进程没播） =="
  "$bin" --ignored --nocapture --exact soak_negative_control_paused_playback_is_rejected
  log "smoke 通过（短跑 + 两条负向对照都能判失败）；证据：$dir"
}

# ---- start：正式长跑，外部时限兜底 --------------------------------------

cmd_start() {
  need systemd-run
  need systemctl
  need jq
  [ "$SECONDS_RUN" -ge 7200 ] || die "正式跑至少 7200s 真实墙钟，当前 --seconds=$SECONDS_RUN"
  [ "$RUNTIME_MAX" -gt "$SECONDS_RUN" ] || die "NOVA_SOAK_RUNTIME_MAX=$RUNTIME_MAX 必须大于跑动时长"
  local dir media bin stamp unit
  dir="$(new_run_dir)"
  media="$(ensure_media "$dir")"
  bin="$(build_binary)"
  stamp="$(basename "$dir" | sed 's/^nova-playback-soak-\([0-9TZ]*\)-.*/\1/')"
  unit="nova-playback-soak-${stamp}"

  systemd-run --user --unit="$unit" --description="Nova playback soak $stamp" \
    --property=Type=exec --property=RuntimeMaxSec="$RUNTIME_MAX" \
    --property=TimeoutStopSec=60 --property=Nice=5 \
    --working-directory="$WT" \
    --setenv="CARGO_TARGET_DIR=$CARGO_TARGET_DIR" \
    --setenv="NOVA_SOAK_MEDIA=$media" \
    --setenv="NOVA_SOAK_DIR=$dir" \
    --setenv="NOVA_SOAK_SECONDS=$SECONDS_RUN" \
    --setenv="NOVA_SOAK_LABEL=soak-$stamp" \
    "$bin" --ignored --nocapture --exact "$SOAK_TEST" >/dev/null

  printf '%s\n' "$unit" > "$dir/unit.txt"
  printf '%s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" > "$dir/start.txt"
  log "单元：$unit"
  log "UTC 开始：$(cat "$dir/start.txt")"
  log "目标：连续 ${SECONDS_RUN}s 真实墙钟（验收下限 7200s），1x，ao=null，EGL surfaceless"
  log "外部时限：RuntimeMaxSec=${RUNTIME_MAX}s；运行目录：$dir"
  log "查看：scripts/playback-soak.sh status --run $dir"

  # 启动成功 ≠ 在播：等到「已出首帧 + 位置/帧数都 > 0」才报 running。
  local waited=0 state
  while [ "$waited" -lt 90 ]; do
    if [ -s "$dir/status.json" ]; then
      state="$(jq -r .state "$dir/status.json")"
      if [ "$state" = "fail" ]; then
        die "刚开始就判失败：$(jq -c .fails "$dir/status.json")（journalctl --user -u $unit）"
      fi
      if [ "$state" = "running" ] \
        && jq -e '(.rendered_frames > 0) and (.position_seconds > 0)' "$dir/status.json" >/dev/null; then
        log "已确认在播：$(jq -r '"elapsed=\(.elapsed_seconds)s pos=\(.position_seconds)s frames=\(.rendered_frames) hwdec=\(.hwdec)"' "$dir/status.json")"
        log "校验：scripts/playback-soak.sh verify --run $dir"
        return 0
      fi
    fi
    sleep 3
    waited=$((waited + 3))
    systemctl --user is-active --quiet "$unit" || die "单元已退出（journalctl --user -u $unit）"
  done
  die "90s 内没拿到「在播」心跳（$dir/status.json）；journalctl --user -u $unit"
}

# ---- status / verify / stop / clean ------------------------------------

cmd_status() {
  local dir unit
  dir="$(resolve_run)"
  unit="$(cat "$dir/unit.txt" 2>/dev/null || true)"
  echo "运行目录：$dir"
  echo "UTC 开始：$(cat "$dir/start.txt" 2>/dev/null || echo '?')"
  if [ -n "$unit" ]; then
    systemctl --user show "$unit" -p ActiveState -p Result \
      -p ExecMainStartTimestamp -p RuntimeMaxUSec 2>/dev/null || true
  fi
  if [ -s "$dir/status.json" ]; then jq . "$dir/status.json"; fi
  if [ -s "$dir/metrics.csv" ]; then
    echo '--- metrics.csv（最后 3 行）---'
    tail -3 "$dir/metrics.csv"
  fi
  if [ -n "$unit" ]; then
    echo '--- journal（最后 3 行）---'
    journalctl --user -u "$unit" -n 3 --no-pager 2>/dev/null || true
  fi
}

cmd_verify() {
  local dir unit state updated age
  dir="$(resolve_run)"
  unit="$(cat "$dir/unit.txt" 2>/dev/null || true)"
  [ -s "$dir/status.json" ] || die "没有 $dir/status.json"
  state="$(jq -r .state "$dir/status.json")"
  updated="$(jq -r .updated_utc "$dir/status.json")"
  age=$(( $(date -u +%s) - $(date -u -d "$updated" +%s) ))

  echo "运行目录：$dir"
  echo "单元：${unit:-?}  活跃：$( [ -n "$unit" ] && systemctl --user is-active "$unit" 2>/dev/null || echo '?')"
  echo "状态：$state  心跳 ${updated}（${age}s 前）"
  jq -r '"elapsed=\(.elapsed_seconds)s pos=\(.position_seconds)s frames=\(.rendered_frames) dropped=\(.dropped_frames) errors=\(.errors) hwdec=\(.hwdec) rss_kb=\(.rss_kb) fds=\(.open_fds) threads=\(.threads)"' "$dir/status.json"

  if [ "$state" = "running" ] && [ "$age" -gt 180 ]; then
    echo "失败：心跳 ${age}s 没更新（超过 180s）"; exit 1
  fi
  if [ -s "$dir/metrics.csv" ]; then
    awk -F, 'NR>1 { if ($2+0 <= pe || $3+0 <= pp) bad=1; pe=$2+0; pp=$3+0 } END { exit bad?1:0 }' \
      "$dir/metrics.csv" || { echo "失败：metrics.csv 里有不增长的位置/帧数"; exit 1; }
    echo "metrics.csv：$(($(wc -l < "$dir/metrics.csv") - 1)) 个采样点，位置与帧数严格单调增长"
  fi
  case "$state" in
    pass)
      jq -e '(.elapsed_seconds >= 7200) and (.fails | length == 0) and (.errors == 0)' "$dir/status.json" >/dev/null \
        || { echo "失败：status.json 不满足通过条件"; exit 1; }
      awk -v p="$(jq -r .position_seconds "$dir/status.json")" -v e="$(jq -r .elapsed_seconds "$dir/status.json")" \
        'BEGIN { r = p/e; printf "位置/墙钟比 %.4f\n", r; exit (r >= 0.95 && r <= 1.05) ? 0 : 1 }' \
        || { echo "失败：位置推进不是 1x"; exit 1; }
      echo "结论：PASS" ;;
    running) echo "结论：RUNNING（等 unit 结束后再 verify）"; exit 2 ;;
    *) echo "结论：FAIL $(jq -c .fails "$dir/status.json")"
       if [ -n "$unit" ]; then journalctl --user -u "$unit" -n 20 --no-pager 2>/dev/null || true; fi
       exit 1 ;;
  esac
}

cmd_stop() {
  local dir unit
  dir="$(resolve_run)"
  unit="$(cat "$dir/unit.txt" 2>/dev/null || true)"
  [ -n "$unit" ] || die "运行目录里没有 unit.txt"
  systemctl --user stop "$unit" 2>/dev/null || true
  echo "已停 $unit（$(systemctl --user is-active "$unit" 2>/dev/null || true)）"
}

# 只删「记录中那一个」自己建的运行目录；不做 ROOT 级 rm -rf，不碰用户任设的路径。
cmd_clean() {
  local dir unit
  if [ -n "$RUN_DIR" ]; then
    dir="$RUN_DIR"
  else
    if [ ! -s "$POINTER" ]; then
      echo "没有记录中的运行目录，什么都不删"
      return 0
    fi
    dir="$(cat "$POINTER")"
  fi
  assert_own_run "$dir"
  unit="$(cat "$dir/unit.txt" 2>/dev/null || true)"
  if [ -n "$unit" ]; then
    systemctl --user stop "$unit" 2>/dev/null || true
    systemctl --user reset-failed "$unit" 2>/dev/null || true
  fi
  rm -rf -- "$dir"
  if [ -s "$POINTER" ] && [ "$(cat "$POINTER")" = "$dir" ]; then
    rm -f -- "$POINTER"
  fi
  echo "已删除运行目录 $dir（素材/日志本来就不在 git 里）"
}

case "$COMMAND" in
  smoke) cmd_smoke ;;
  start) cmd_start ;;
  status) cmd_status ;;
  verify) cmd_verify ;;
  stop) cmd_stop ;;
  clean) cmd_clean ;;
  *) die "不认识的命令：$COMMAND（smoke / start / status / verify / stop / clean）" ;;
esac
