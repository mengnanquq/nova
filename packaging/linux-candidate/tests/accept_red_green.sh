#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 红/绿：packaging/linux-candidate/accept-appimage.sh 的检查是否真的会拦。
#
# 全程只在本机临时目录里造夹具（真 ELF + 真 libmpv + 真许可形状），不编译 Nova、
# 不跑 appimagetool、不下载、不碰 dist/ 与 target/、不涉及任何真实凭据。
#
# 绿：AppRun 解析包内 libmpv + 许可齐全 + native-smoke 桩给出通过报告 → 验收通过，
#     且报告/哈希里没有构建机绝对路径。
# 红：
#   - AppRun 不注入 LD_LIBRARY_PATH（回落到宿主 libmpv）→ 必须红；
#   - AppRun 指向诱饵 libmpv → 必须红；
#   - --require-key 但没设置/二进制里没有当前 key → 必须红；
#   - 许可正文缺失、清单 sha256 被改 → 必须红；
#   - native-smoke 返回 2（blocked）/ 1（证据不通过）/ 报告口径不一致 → 必须红，
#     blocked 不能被写成通过；
#   - 传入裸二进制（不是 type2 AppImage）→ 必须红；
#   - runtime 前缀与 tools.lock 的 pin 不一致 → 必须红；
#   - NOVA_SKIP_BUILD=1（复用旧产物）→ 必须红；
#   - 没有 Wayland → blocked(2)，不是通过。
#
# appimage 模式用一个**合成的 type2 AppImage**（真 ELF runtime + 假解包动作）走通
# type2 魔数、--appimage-extract、runtime 前缀与树级检查；它不验证 appimagetool
# 的算法（那个由 packaging/appimage/tests/runtime_prefix_real_appimagetool.sh 回归）。
#
# 缺 cc / libmpv-dev / 真 libmpv 时直接 FAIL（不跳过）：夹具造不出来不能算通过。

set -uo pipefail

TEST_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd -- "$TEST_DIR/../../.." && pwd)
ACCEPT="$REPO/packaging/linux-candidate/accept-appimage.sh"
PLACEHOLDER="0123456789abcdef0123456789abcdef"

FAILED=0
fail() { printf '红   %s\n' "$*" >&2; FAILED=1; }
ok() { printf '绿   %s\n' "$*"; }

[[ -x "$ACCEPT" ]] || { printf 'FAIL: 缺可执行的 %s\n' "$ACCEPT" >&2; exit 1; }
[[ -f "$REPO/LICENSE" ]] || { printf 'FAIL: 缺仓库 LICENSE\n' >&2; exit 1; }

# 这些变量不能从调用方漏进来（尤其 NOVA_SKIP_BUILD / 真 key）。
unset NOVA_TMDB_KEY NOVA_SKIP_BUILD NOVA_MAX_GLIBC NOVA_MAX_GLIBCXX NOVA_MAX_CXXABI \
  NOVA_MIN_MPV 2>/dev/null || true
# 本机编译器/glibc 可能高于 noble 基线；夹具 ELF 跟着宿主编译器走，把上限放开只给
# ABI 门禁的夹具用例用。真正的 2.39 上限由 packaging/appimage/tests/ 单独测。
export NOVA_MAX_GLIBC=99 NOVA_MAX_GLIBCXX=99 NOVA_MAX_CXXABI=99

export REPO
# shellcheck source=fixture_appdir.sh
source "$TEST_DIR/fixture_appdir.sh"
fixture_init

TMP=$(mktemp -d)
WL_PID=""
cleanup() {
  if [[ -n "$WL_PID" ]]; then
    kill "$WL_PID" 2>/dev/null || true
    wait "$WL_PID" 2>/dev/null || true
  fi
  rm -rf -- "$TMP"
}
trap cleanup EXIT

# 诱饵：让 AppRun 解析到“不是包内”的 libmpv（真库的副本）。
FIXTURE_DECOY="$TMP/decoy"
mkdir -p "$FIXTURE_DECOY"
cp -L -- "$FIXTURE_LIBMPV_SRC" "$FIXTURE_DECOY/libmpv.so.2"

# ---------------------------------------------------------------- native-smoke 桩
write_smoke_stub() { # $1=输出；$2=ok|blocked|evidence|mismatch
  local out="$1" kind="$2"
  cat >"$out" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
kind="__KIND__"
[[ "${1:-}" == "run" ]] || exit 3
shift
binary=""; report=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --binary) binary="${2:-}"; shift 2 ;;
    --report) report="${2:-}"; shift 2 ;;
    --work-dir) shift 2 ;;
    *) shift ;;
  esac
done
[[ -n "$binary" && -n "$report" ]] || exit 3
case "$kind" in
  blocked)
    printf '{"ok":false,"blocked":true,"reason":"夹具：没有 Wayland"}\n' >&2
    exit 2
    ;;
  evidence)
    printf '{"schema":"nova-native-smoke/run/1","verdict":{"passed":false,"checks":[],"reasons":["夹具：窗口像素为空"]},"run":{"binary":{"version":"nova-desktop 0.1.0","sha256":"x"},"platform":{"system":"Linux","display":"wayland","evidence":"nova-window-readback"}}}\n' >"$report"
    exit 1
    ;;
esac
python3 - "$binary" "$report" "$kind" <<'PY'
import hashlib
import json
import sys

binary, report, kind = sys.argv[1], sys.argv[2], sys.argv[3]
sha = hashlib.sha256(open(binary, "rb").read()).hexdigest()
if kind == "mismatch":
    sha = "0" * 64
checks = [
    "binary_identity", "isolation", "login", "catalog", "stream_served",
    "session_reported", "window_pixels", "video_frames", "position_advance",
    "frames_change", "expected_color_phases", "not_gui_only_motion",
    "no_secret_leak", "platform_evidence",
]
obj = {
    "schema": "nova-native-smoke/run/1",
    "verdict": {
        "passed": True,
        "checks": [{"id": name, "ok": True, "detail": "夹具"} for name in checks],
        "reasons": [],
    },
    "run": {
        "binary": {"version": "nova-desktop 0.1.0", "sha256": sha},
        "platform": {"system": "Linux", "display": "wayland",
                     "evidence": "nova-window-readback"},
    },
    "fixture": {},
    "samples": [],
    "expect": {},
}
json.dump(obj, open(report, "w", encoding="utf-8"), ensure_ascii=False)
PY
STUB
  sed -i "s/__KIND__/$kind/" "$out"
  chmod +x "$out"
}
write_smoke_stub "$TMP/smoke-ok.sh" ok
write_smoke_stub "$TMP/smoke-blocked.sh" blocked
write_smoke_stub "$TMP/smoke-evidence.sh" evidence
write_smoke_stub "$TMP/smoke-mismatch.sh" mismatch

# ---------------------------------------------------------------- Wayland 夹具
start_wayland() {
  export XDG_RUNTIME_DIR="$TMP/rt"
  export WAYLAND_DISPLAY="wltest"
  mkdir -p "$XDG_RUNTIME_DIR"
  chmod 700 "$XDG_RUNTIME_DIR"
  python3 - "$XDG_RUNTIME_DIR" "$WAYLAND_DISPLAY" <<'PY' &
import os
import socket
import sys
import time

path = os.path.join(sys.argv[1], sys.argv[2])
server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
server.bind(path)
server.listen(8)
time.sleep(600)
PY
  WL_PID=$!
  local i
  for i in $(seq 1 50); do
    [[ -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ]] && return 0
    sleep 0.1
  done
  fail "Wayland 夹具 socket 没建出来"
  return 1
}

stop_wayland() {
  if [[ -n "$WL_PID" ]]; then
    kill "$WL_PID" 2>/dev/null || true
    wait "$WL_PID" 2>/dev/null || true
    WL_PID=""
  fi
  unset WAYLAND_DISPLAY XDG_RUNTIME_DIR 2>/dev/null || true
}

# ---------------------------------------------------------------- 夹具树
export FIXTURE_KEY="$PLACEHOLDER"
fixture_make_tree "$TMP/good" internal
fixture_make_tree "$TMP/host" host
fixture_make_tree "$TMP/decoy" decoy
FIXTURE_KEY=""
fixture_make_tree "$TMP/nokey" internal
export FIXTURE_KEY="$PLACEHOLDER"

# ---------------------------------------------------------------- 断言工具
STATUS=0
OUT=""
run_accept() { # 参数给 accept-appimage.sh
  local reports="$TMP/reports/$RANDOM-$RANDOM"
  STATUS=0
  OUT=$("$ACCEPT" "$@" --report-dir "$reports" 2>&1) || STATUS=$?
  LAST_REPORTS="$reports"
}

expect_ok() {
  local label="$1"
  if [[ $STATUS -eq 0 ]]; then
    ok "$label"
  else
    fail "${label}：应当通过，实际 rc=${STATUS}：$(printf '%s' "$OUT" | tail -n 20)"
  fi
}

expect_fail() { # $1=label $2=期望码（1/2） $3=提示里必须出现
  local label="$1" want="$2" needle="$3"
  if [[ $STATUS -eq 0 ]]; then
    fail "${label}：应当失败（rc=${want}），实际通过"
    return
  fi
  if [[ $STATUS -ne "$want" ]]; then
    fail "${label}：期望 rc=${want}，实际 ${STATUS}：$(printf '%s' "$OUT" | tail -n 10)"
    return
  fi
  if [[ "$OUT" == *"$needle"* ]]; then
    ok "${label}（rc=${STATUS}，提示含「${needle}」）"
  else
    fail "${label}：失败了（rc=${STATUS}）但提示里没有「${needle}」：$(printf '%s' "$OUT" | tail -n 20)"
  fi
}

tree_args=(tree --expected-version 0.1.0 --no-weston)

# ---------------------------------------------------------------- 绿
start_wayland || exit 1
NOVA_TMDB_KEY="$PLACEHOLDER" run_accept "${tree_args[@]}" --root "$TMP/good" \
  --require-key --key-kind public-placeholder --smoke-script "$TMP/smoke-ok.sh"
expect_ok "AppRun + 包内 libmpv + 逐库许可 + smoke 通过"
if [[ $STATUS -eq 0 ]]; then
  report="$LAST_REPORTS/accept-report.txt"
  if [[ -f "$report" ]] && grep -q '结论：通过' "$report"; then
    ok "报告写出「结论：通过」"
  else
    fail "报告没有写出通过结论"
  fi
  if [[ -f "$report" ]] && ! grep -qF -- "$TMP" "$report"; then
    ok "报告里没有构建机绝对路径（已脱敏）"
  else
    fail "报告里仍然出现构建机绝对路径"
  fi
  if [[ -f "$LAST_REPORTS/hashes.json" ]] &&
    ! grep -qF -- "$TMP" "$LAST_REPORTS/hashes.json"; then
    ok "hashes.json 里没有构建机绝对路径"
  else
    fail "hashes.json 缺失或含绝对路径"
  fi
  if [[ -f "$LAST_REPORTS/native-smoke.json" ]]; then
    ok "native-smoke 报告随验收一起留档"
  else
    fail "缺 native-smoke.json"
  fi
  if python3 - "$LAST_REPORTS/hashes.json" <<'PY'
import json
import sys
obj = json.load(open(sys.argv[1], encoding="utf-8"))
assert obj["extracted"]["libmpv_sha256"]
assert obj["licenses"]["missing"] == 0
assert obj["smoke"]["result"].startswith("通过")
assert obj["key"]["verified_in_binary"] is True
PY
  then
    ok "hashes.json 记录 libmpv/许可/smoke/key 的关键结论"
  else
    fail "hashes.json 的关键字段不对"
  fi
fi

# ---------------------------------------------------------------- 绿：最终 AppImage 模式
fixture_make_fake_appimage "$TMP/good" "$TMP/fakeapp"
export NOVA_FAKE_ROOT="$TMP/good"
NOVA_TMDB_KEY="$PLACEHOLDER" NOVA_LINUX_CANDIDATE_TOOLS_LOCK="$FIXTURE_FAKE_LOCK" \
  run_accept appimage --appimage "$FIXTURE_FAKE_APPIMAGE" --runtime "$FIXTURE_FAKE_RUNTIME" \
  --expected-version 0.1.0 --no-weston --require-key --key-kind public-placeholder \
  --smoke-script "$TMP/smoke-ok.sh"
expect_ok "appimage 模式：type2 魔数 + 解包 + runtime 前缀 + 树级检查 + smoke"
if [[ $STATUS -eq 0 ]] && python3 - "$LAST_REPORTS/hashes.json" \
  "$FIXTURE_FAKE_APPIMAGE" "$FIXTURE_FAKE_RUNTIME" <<'PY'
import hashlib
import json
import sys

def sha(path):
    with open(path, "rb") as handle:
        return hashlib.sha256(handle.read()).hexdigest()

obj = json.load(open(sys.argv[1], encoding="utf-8"))
assert obj["mode"] == "appimage"
assert obj["appimage"]["sha256"] == sha(sys.argv[2])
assert obj["appimage"]["bytes"] > 0
assert obj["runtime"]["pin"] == obj["runtime"]["raw_sha256"] == sha(sys.argv[3])
assert obj["runtime"]["shipped_prefix_sha256"]
assert obj["extracted"]["apprun_sha256"]
PY
then
  ok "hashes.json 记录 AppImage / runtime pin / 前缀 sha256"
else
  fail "appimage 模式的 hashes.json 字段不对"
fi

# ---------------------------------------------------------------- 红：runtime pin 不一致
fixture_write_tools_lock "$TMP/fakeapp/tools-bad.lock" "$(printf '1%.0s' $(seq 1 64))"
NOVA_TMDB_KEY="$PLACEHOLDER" NOVA_LINUX_CANDIDATE_TOOLS_LOCK="$TMP/fakeapp/tools-bad.lock" \
  run_accept appimage --appimage "$FIXTURE_FAKE_APPIMAGE" --runtime "$FIXTURE_FAKE_RUNTIME" \
  --expected-version 0.1.0 --no-weston --smoke-script "$TMP/smoke-ok.sh"
expect_fail "runtime 前缀与 tools.lock 的 pin 不一致" 1 "runtime 前缀核验失败"
unset NOVA_FAKE_ROOT

# ---------------------------------------------------------------- 红：宿主/诱饵 libmpv
run_accept "${tree_args[@]}" --root "$TMP/host" --smoke-script "$TMP/smoke-ok.sh"
expect_fail "AppRun 回落到宿主 libmpv" 1 "不是包内"

run_accept "${tree_args[@]}" --root "$TMP/decoy" --smoke-script "$TMP/smoke-ok.sh"
expect_fail "AppRun 指向诱饵 libmpv" 1 "不是包内"

# ---------------------------------------------------------------- 红：key
run_accept "${tree_args[@]}" --root "$TMP/good" --require-key \
  --smoke-script "$TMP/smoke-ok.sh"
expect_fail "--require-key 但没设置 NOVA_TMDB_KEY" 1 "NOVA_TMDB_KEY 未设置"

NOVA_TMDB_KEY="$PLACEHOLDER" run_accept "${tree_args[@]}" --root "$TMP/nokey" \
  --require-key --smoke-script "$TMP/smoke-ok.sh"
expect_fail "--require-key 但二进制里没有当前 key" 1 "没有当前的 NOVA_TMDB_KEY"

# ---------------------------------------------------------------- 红：许可
cp -a "$TMP/good" "$TMP/bad-license"
rm -f "$TMP/bad-license/usr/share/licenses/nova/third-party/fixture/COPYING"
NOVA_TMDB_KEY="$PLACEHOLDER" run_accept "${tree_args[@]}" --root "$TMP/bad-license" \
  --smoke-script "$TMP/smoke-ok.sh"
expect_fail "缺第三方许可正文" 1 "逐库许可复核失败"

cp -a "$TMP/good" "$TMP/bad-sha"
sed -i 's/^libmpv\.so\.2\t[0-9a-f]\{64\}/libmpv.so.2\t0000000000000000000000000000000000000000000000000000000000000000/' \
  "$TMP/bad-sha/usr/share/licenses/nova/bundled-libraries.txt"
NOVA_TMDB_KEY="$PLACEHOLDER" run_accept "${tree_args[@]}" --root "$TMP/bad-sha" \
  --smoke-script "$TMP/smoke-ok.sh"
expect_fail "清单 sha256 与包内文件不一致" 1 "逐库许可复核失败"

# ---------------------------------------------------------------- 红：smoke 口径
NOVA_TMDB_KEY="$PLACEHOLDER" run_accept "${tree_args[@]}" --root "$TMP/good" \
  --smoke-script "$TMP/smoke-blocked.sh"
expect_fail "native-smoke blocked(2) 不得绿" 2 "blocked"
if [[ "${OUT}" == *"不算通过"* ]]; then
  ok "blocked 报告明确写了「不算通过」"
else
  fail "blocked 报告没有写明「不算通过」"
fi
if [[ -f "$LAST_REPORTS/hashes.json" ]] && python3 - "$LAST_REPORTS/hashes.json" <<'PY'
import json
import sys
obj = json.load(open(sys.argv[1], encoding="utf-8"))
assert obj["smoke"]["result"].startswith("blocked")
assert obj["smoke"]["exit_code"] == 2
PY
then
  ok "hashes.json 如实记录 blocked / 退出码 2"
else
  fail "hashes.json 没有如实记录 blocked"
fi

NOVA_TMDB_KEY="$PLACEHOLDER" run_accept "${tree_args[@]}" --root "$TMP/good" \
  --smoke-script "$TMP/smoke-evidence.sh"
expect_fail "native-smoke 证据不通过(1)" 1 "证据不通过"

NOVA_TMDB_KEY="$PLACEHOLDER" run_accept "${tree_args[@]}" --root "$TMP/good" \
  --smoke-script "$TMP/smoke-mismatch.sh"
expect_fail "报告 binary sha256 不是本次 AppRun" 1 "口径不一致"

NOVA_TMDB_KEY="$PLACEHOLDER" run_accept "${tree_args[@]}" --root "$TMP/good" \
  --smoke-script "$TMP/no-such-smoke.sh"
expect_fail "native-smoke 入口不存在（不静默跳过）" 1 "缺可执行的 native-smoke"

# ---------------------------------------------------------------- 红：不是最终 AppImage
NOVA_TMDB_KEY="$PLACEHOLDER" run_accept appimage --appimage /bin/true \
  --runtime /bin/true --no-weston --smoke-script "$TMP/smoke-ok.sh"
expect_fail "裸二进制不是 type2 AppImage" 1 "不是 AppImage type 2"

# ---------------------------------------------------------------- 红：复用旧产物
NOVA_TMDB_KEY="$PLACEHOLDER" NOVA_SKIP_BUILD=1 run_accept "${tree_args[@]}" \
  --root "$TMP/good" --smoke-script "$TMP/smoke-ok.sh"
expect_fail "NOVA_SKIP_BUILD=1 被拒绝" 1 "NOVA_SKIP_BUILD"

# ---------------------------------------------------------------- 红：没有 Wayland
stop_wayland
NOVA_TMDB_KEY="$PLACEHOLDER" run_accept "${tree_args[@]}" --root "$TMP/good" \
  --smoke-script "$TMP/smoke-ok.sh"
expect_fail "没有 Wayland 时 blocked(2)，不是通过" 2 "Wayland"

if [[ $FAILED -ne 0 ]]; then
  printf '有失败项\n' >&2
  exit 1
fi
printf '全部通过\n'
