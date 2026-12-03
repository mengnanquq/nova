#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 候选 AppImage 的**最终产物验收**（可复用给发布链）。只读被验产物，不编译、
# 不联网、不接触任何真实凭据，也不发布任何包。
#
# 用法：
#   packaging/linux-candidate/accept-appimage.sh appimage \
#       --appimage dist/Nova-x86_64.AppImage \
#       --runtime .dev/cache/type2-runtime-x86_64 \
#       [--expected-version 0.1.0] [--report-dir DIR] [--key-kind public-placeholder] \
#       [--require-key] [--git-sha SHA]
#
#   packaging/linux-candidate/accept-appimage.sh tree \
#       --root squashfs-root [--appimage-sha256 SHA] [其余同上]
#
# 两种模式都会做（顺序即报告里的章节号）：
#   1. 解包 / 定位被测树；
#   2. 显示：起 Weston headless（本验过的基线是 weston 13.x），或确认调用方已给 Wayland；
#   3. **AppRun 解析到包内 libmpv** 的运行时实证（LD_DEBUG=libs，不是看 ldd / 宿主库）；
#   4. 内置 key 只核对“存在”（不回显值）；
#   5. 逐库许可（bundled-libraries.txt ↔ third-party-licenses.tsv ↔ 实际文件 hash）；
#   6. 包内 ELF 的 ABI 门禁（packaging/appimage/abi-gate.sh，逐 ELF + --check-runtime）；
#   7. Weston/Wayland 下用 packaging/native-smoke/ 跑 **Nova 自己的窗口回读**证据；
#      blocked(2) / 证据不通过(1) / 装配失败(3) 一律判红。
# `appimage` 模式额外解包最终 AppImage、核对 type2 魔数与 runtime 前缀
# （packaging/appimage/runtime_prefix.py，按 tools.lock 的 pin）。
#
# 退出码：0 通过；1 失败/不完整；2 blocked（**不算通过**）；3 装配/用法错误。
#
# 只给 tests/ 用的开关（正式链不要用）：
#   --smoke-script PATH   替换 native-smoke 入口（红/绿桩）
#   --no-weston           不启动 weston，要求调用方已提供可用的 Wayland socket
#   --keep-work           保留临时目录（排障用；不要上传）
#   NOVA_LINUX_CANDIDATE_TOOLS_LOCK  覆盖 tools.lock 路径（只给 tests/ 隔离用；
#     正式链必须用仓库里的 packaging/source/tools.lock）
#
# 报告只写**脱敏**文本与哈希：绝对路径替换成 <work>/<root>/<appimage>，不含任何
# key（包括占位符）与原始日志。

set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd -- "$SCRIPT_DIR/../.." && pwd)

COMMAND=""
APPIMAGE=""
ROOT=""
RUNTIME=""
REPORT_DIR=""
WORK_PARENT="${TMPDIR:-/tmp}"
EXPECTED_VERSION=""
SMOKE_SCRIPT="$REPO/packaging/native-smoke/native-smoke.sh"
START_WESTON=1
REQUIRE_KEY=0
KEEP_WORK=0
KEY_KIND="unset"
GIT_SHA="${GITHUB_SHA:-}"
TOOLS_LOCK="${NOVA_LINUX_CANDIDATE_TOOLS_LOCK:-$REPO/packaging/source/tools.lock}"
WESTON_SOCKET="wayland-nova"
WESTON_TIMEOUT=20

WORK_ROOT=""
WESTON_PID=""
WESTON_VERSION="未取得"
LLVMPIPE="未确认"
DISPLAY_SOURCE="未启动"
SMOKE_RESULT="未运行"
SMOKE_RC=""
SMOKE_REPORT="$REPORT_DIR"

APP_SHA=""
APP_BYTES=""
APPRUN_SHA=""
BIN_SHA=""
MPV_SHA=""
RUNTIME_SHA=""
RUNTIME_PIN=""
RUNTIME_PREFIX_SHA=""
DIGEST_SHIPPED=""
ABI_GLIBC=""
ABI_GLIBCXX=""
ABI_CXXABI=""
ABI_ELFS=""
LICENSE_BUNDLED=""
LICENSE_RECORDS=""
LICENSE_MISSING=""
KEY_VERIFIED="no"

R=()
SEC=0
add() { R+=("$*"); }
section() {
  SEC=$((SEC + 1))
  add ""
  add "== $SEC. $* =="
}

log() { printf '==> %s\n' "$*" >&2; }
warn() { printf '!!  %s\n' "$*" >&2; }

usage() {
  sed -n '2,40p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
  exit "${1:-0}"
}

# ---------------------------------------------------------------------------
# 参数
# ---------------------------------------------------------------------------
while [[ $# -gt 0 ]]; do
  case "$1" in
    appimage|tree) COMMAND="$1"; shift ;;
    --appimage) APPIMAGE="${2:-}"; shift 2 ;;
    --root) ROOT="${2:-}"; shift 2 ;;
    --runtime) RUNTIME="${2:-}"; shift 2 ;;
    --appimage-sha256) APP_SHA="${2:-}"; shift 2 ;;
    --report-dir) REPORT_DIR="${2:-}"; shift 2 ;;
    --work-dir) WORK_PARENT="${2:-}"; shift 2 ;;
    --expected-version) EXPECTED_VERSION="${2:-}"; shift 2 ;;
    --smoke-script) SMOKE_SCRIPT="${2:-}"; shift 2 ;;
    --key-kind) KEY_KIND="${2:-}"; shift 2 ;;
    --git-sha) GIT_SHA="${2:-}"; shift 2 ;;
    --require-key) REQUIRE_KEY=1; shift ;;
    --no-weston) START_WESTON=0; shift ;;
    --keep-work) KEEP_WORK=1; shift ;;
    -h|--help) usage 0 ;;
    *) printf 'xx  未知参数：%s（--help 看用法）\n' "$1" >&2; exit 3 ;;
  esac
done

[[ -n "$COMMAND" ]] || usage 3
[[ "$COMMAND" == "appimage" && -n "$APPIMAGE" ]] ||
  [[ "$COMMAND" == "tree" && -n "$ROOT" ]] ||
  { usage 3; }

case "$KEY_KIND" in
  unset|public-placeholder|real) ;;
  *) printf 'xx  --key-kind 只认 unset|public-placeholder|real\n' >&2; exit 3 ;;
esac

for tool in python3 sha256sum readelf nm; do
  command -v "$tool" >/dev/null 2>&1 ||
    { printf 'xx  需要 %s\n' "$tool" >&2; exit 3; }
done

if [[ -z "$REPORT_DIR" ]]; then
  REPORT_DIR="${RUNNER_TEMP:-$WORK_PARENT}/linux-candidate-accept"
fi
mkdir -p "$REPORT_DIR"
SMOKE_REPORT="$REPORT_DIR/native-smoke.json"

WORK_PARENT="${WORK_PARENT%/}"
mkdir -p "$WORK_PARENT"
WORK_ROOT=$(mktemp -d "$WORK_PARENT/nova-candidate-XXXXXX")

cleanup() {
  if [[ -n "$WESTON_PID" ]] && kill -0 "$WESTON_PID" 2>/dev/null; then
    kill "$WESTON_PID" 2>/dev/null || true
    wait "$WESTON_PID" 2>/dev/null || true
  fi
  if [[ "$KEEP_WORK" == "1" ]]; then
    printf '!!  临时目录保留在 %s（不要上传）\n' "$WORK_ROOT" >&2
  else
    rm -rf -- "$WORK_ROOT"
  fi
}
trap cleanup EXIT

# 绝对路径脱敏：报告与哈希里不出现构建机路径。
san() {
  local args=(-e "s|${WORK_ROOT}|<work>|g" -e "s|${REPORT_DIR}|<reports>|g")
  [[ -n "$ROOT" ]] && args+=(-e "s|${ROOT}|<root>|g")
  [[ -n "$APPIMAGE" ]] && args+=(-e "s|${APPIMAGE}|<appimage>|g")
  [[ -n "$RUNTIME" ]] && args+=(-e "s|${RUNTIME}|<runtime>|g")
  sed "${args[@]}"
}

add_scope() {
  add ""
  add "== 本报告能证明 =="
  add "- 被测文件就是本次检查的那份最终产物（appimage 模式从 AppImage 解包；报告记录了各层 sha256）。"
  add "- AppRun 在运行时解析到**包内** usr/lib/libmpv.so.2（LD_DEBUG 实证），不是宿主 libmpv，"
  add "  也不是打包前 target/release 里的二进制（AppRun 的 exec 目标是解包树里的 usr/bin/nova-desktop）。"
  add "- 包内 ELF 的符号版本上限、NEEDED 闭包、libmpv SONAME/版本/符号（ABI 门禁逐 ELF）。"
  add "- 每个捆绑库都有可随包的版权/许可文本，且索引里的文件 hash 与包内一致。"
  if [[ "$COMMAND" == "appimage" ]]; then
    add "- AppImage 的 type2 runtime 前缀与 tools.lock 的 raw runtime 逐字节一致（只允许 .digest_md5 变化）。"
  fi
  add "- 在 Wayland（${DISPLAY_SOURCE}）下，Nova 自己的窗口回读给出了播放证据（native-smoke 的传输层 +"
  add "  会话层 + 画面层三项交叉）；blocked/证据不通过都不会被写成通过。"
  add ""
  add "== 本报告不能证明（只报真实范围） =="
  add "- 真实显示器上的上屏 / vsync / 撕裂；本验收是 headless 合成器（Weston headless）。"
  add "- 硬件解码、零拷贝上屏、真实音频输出、音画同步、HDR 上屏：runner 没有 GPU / 声卡。"
  add "- GL 实现：${LLVMPIPE}；即使本报告说通过，结论也只覆盖这次 headless 合成器 + 这台 runner 的 GL 栈。"
  add "- 干净宿主能否运行：本脚本的 --check-runtime 在**构建机**上跑（构建依赖齐全），"
  add "  干净 ubuntu-24.04 容器验证由 release.yml 负责，不在本验收内。"
  add "- 其他发行版 / 其他合成器（KWin / GNOME）/ 真实片源 / 长时间稳定性。"
  add "- 这不是发布包：候选链使用公开测试占位符 key，产物不上传、不发布；带真实 key 的发布构建另走受保护流程。"
}

write_outputs() {
  mkdir -p "$REPORT_DIR"
  printf '%s\n' "${R[@]}" | san >"$REPORT_DIR/accept-report.txt"

  export NVCA_MODE="$COMMAND"
  export NVCA_GIT_SHA="$GIT_SHA"
  export NVCA_VERSION="$EXPECTED_VERSION"
  export NVCA_APP_SHA="$APP_SHA"
  export NVCA_APP_BYTES="$APP_BYTES"
  export NVCA_APPRUN_SHA="$APPRUN_SHA"
  export NVCA_BIN_SHA="$BIN_SHA"
  export NVCA_MPV_SHA="$MPV_SHA"
  export NVCA_RUNTIME_SHA="$RUNTIME_SHA"
  export NVCA_RUNTIME_PIN="$RUNTIME_PIN"
  export NVCA_RUNTIME_PREFIX_SHA="$RUNTIME_PREFIX_SHA"
  export NVCA_DIGEST_SHIPPED="$DIGEST_SHIPPED"
  export NVCA_ABI_GLIBC="$ABI_GLIBC"
  export NVCA_ABI_GLIBCXX="$ABI_GLIBCXX"
  export NVCA_ABI_CXXABI="$ABI_CXXABI"
  export NVCA_ABI_ELFS="$ABI_ELFS"
  export NVCA_LICENSE_BUNDLED="$LICENSE_BUNDLED"
  export NVCA_LICENSE_RECORDS="$LICENSE_RECORDS"
  export NVCA_LICENSE_MISSING="$LICENSE_MISSING"
  export NVCA_DISPLAY_SOURCE="$DISPLAY_SOURCE"
  export NVCA_WESTON_VERSION="$WESTON_VERSION"
  export NVCA_LLVMPIPE="$LLVMPIPE"
  export NVCA_SMOKE_RESULT="$SMOKE_RESULT"
  export NVCA_SMOKE_RC="$SMOKE_RC"
  export NVCA_KEY_REQUIRED="$REQUIRE_KEY"
  export NVCA_KEY_VERIFIED="$KEY_VERIFIED"
  export NVCA_KEY_KIND="$KEY_KIND"

  python3 - "$REPORT_DIR/hashes.json" "$SMOKE_REPORT" <<'PY'
import hashlib
import json
import os
import pathlib
import sys

env = os.environ
out = pathlib.Path(sys.argv[1])
smoke = pathlib.Path(sys.argv[2])

def e(name):
    return env.get(name, "")

def maybe_int(value):
    try:
        return int(value)
    except (TypeError, ValueError):
        return None

smoke_sha = ""
if smoke.is_file():
    smoke_sha = hashlib.sha256(smoke.read_bytes()).hexdigest()

obj = {
    "schema": "nova-linux-candidate/accept/1",
    "mode": e("NVCA_MODE"),
    "git_sha": e("NVCA_GIT_SHA"),
    "version": e("NVCA_VERSION"),
    "appimage": {
        "sha256": e("NVCA_APP_SHA"),
        "bytes": maybe_int(e("NVCA_APP_BYTES")),
    },
    "extracted": {
        "apprun_sha256": e("NVCA_APPRUN_SHA"),
        "nova_desktop_sha256": e("NVCA_BIN_SHA"),
        "libmpv_sha256": e("NVCA_MPV_SHA"),
    },
    "runtime": {
        "raw_sha256": e("NVCA_RUNTIME_SHA"),
        "pin": e("NVCA_RUNTIME_PIN"),
        "shipped_prefix_sha256": e("NVCA_RUNTIME_PREFIX_SHA"),
        "digest_md5_shipped": e("NVCA_DIGEST_SHIPPED"),
    },
    "abi": {
        "max_glibc": e("NVCA_ABI_GLIBC"),
        "max_glibcxx": e("NVCA_ABI_GLIBCXX"),
        "max_cxxabi": e("NVCA_ABI_CXXABI"),
        "elfs": maybe_int(e("NVCA_ABI_ELFS")),
        "report": "appimage-abi.tsv" if (out.parent / "appimage-abi.tsv").is_file() else "",
    },
    "licenses": {
        "bundled_libraries": maybe_int(e("NVCA_LICENSE_BUNDLED")),
        "records": maybe_int(e("NVCA_LICENSE_RECORDS")),
        "missing": maybe_int(e("NVCA_LICENSE_MISSING")),
    },
    "display": {
        "source": e("NVCA_DISPLAY_SOURCE"),
        "weston": e("NVCA_WESTON_VERSION"),
        "gl": e("NVCA_LLVMPIPE"),
    },
    "smoke": {
        "result": e("NVCA_SMOKE_RESULT"),
        "exit_code": maybe_int(e("NVCA_SMOKE_RC")),
        "report": "native-smoke.json" if smoke.is_file() else "",
        "report_sha256": smoke_sha,
    },
    "key": {
        "required": e("NVCA_KEY_REQUIRED") == "1",
        "verified_in_binary": e("NVCA_KEY_VERIFIED") == "yes",
        "kind": e("NVCA_KEY_KIND"),
    },
}
out.write_text(json.dumps(obj, ensure_ascii=False, indent=2, sort_keys=True) + "\n",
               encoding="utf-8")
PY
}

finish() { # $1=退出码 $2=结论
  local code="$1" verdict="$2"
  add_scope
  add ""
  add "结论：$verdict"
  write_outputs
  printf '%s\n' "${R[@]}" | san
  exit "$code"
}

die() {
  printf 'xx  %s\n' "$*" >&2
  add ""
  add "失败原因：$*"
  finish 1 "失败 / 不完整"
}

blocked() {
  printf 'xx  blocked：%s\n' "$*" >&2
  add ""
  add "blocked 原因：$*"
  finish 2 "blocked（环境能力不足，**不算通过**）"
}

read_workspace_version() {
  awk -F'"' '/^\[workspace\.package\]$/{f=1} f && /^version = /{print $2; exit}' \
    "$REPO/Cargo.toml"
}

tool_pin_sha() { # $1=name
  awk -F'\t' -v n="$1" '$1 == n {print $5; exit}' "$TOOLS_LOCK"
}

add "Nova Linux 候选 AppImage 验收（linux-candidate）"
add "时间（UTC）：$(date -u +%Y-%m-%dT%H:%M:%SZ)"
[[ -n "$GIT_SHA" ]] && add "提交：$GIT_SHA"
add "模式：$COMMAND"

log "验收模式：$COMMAND"

# ---------------------------------------------------------------------------
# 0) 拒绝复用 / 跳过编译的产物
# ---------------------------------------------------------------------------
if [[ "${NOVA_SKIP_BUILD:-0}" == "1" ]]; then
  die "NOVA_SKIP_BUILD=1：候选验收只接受本次从源码编出来的产物，不接受复用 target/ 里的旧二进制"
fi

if [[ -z "$EXPECTED_VERSION" ]]; then
  EXPECTED_VERSION=$(read_workspace_version)
fi
[[ -n "$EXPECTED_VERSION" ]] || die "读不到 Cargo.toml 的 workspace.package.version；用 --expected-version 指定"
add "期望版本：nova-desktop $EXPECTED_VERSION"

# ---------------------------------------------------------------------------
# 1) appimage 模式：type2 魔数 + 解包 + runtime 前缀
# ---------------------------------------------------------------------------
if [[ "$COMMAND" == "appimage" ]]; then
  [[ -f "$APPIMAGE" ]] || die "找不到 --appimage 指向的文件"
  [[ -x "$APPIMAGE" ]] || die "--appimage 不可执行（AppImage 必须可执行）"
  APPIMAGE=$(cd -- "$(dirname -- "$APPIMAGE")" && pwd)/$(basename -- "$APPIMAGE")

  # type2 魔数（offset 8..10 = 'A' 'I' 0x02）：先证明它真的是 AppImage，
  # 而不是一个裸二进制 / 预先编好的 nova-desktop。
  if ! python3 - "$APPIMAGE" <<'PY'
import sys
with open(sys.argv[1], "rb") as handle:
    head = handle.read(11)
sys.exit(0 if head[8:11] == b"AI\x02" else 1)
PY
  then
    die "不是 AppImage type 2（offset 8 不是 'AI\\x02'）：拒绝把裸二进制/预编译文件当最终包验收"
  fi
  section "最终 AppImage"
  APP_SHA=$(sha256sum -- "$APPIMAGE" | awk '{print $1}')
  APP_BYTES=$(stat -c %s -- "$APPIMAGE")
  add "- 文件：<appimage>"
  add "- sha256：$APP_SHA"
  add "- 字节数：$APP_BYTES"

  mkdir -p "$WORK_ROOT/extract"
  log "解包最终 AppImage（--appimage-extract，不用 FUSE）"
  extract_rc=0
  ( cd "$WORK_ROOT/extract" && timeout 300 "$APPIMAGE" --appimage-extract ) \
    >"$WORK_ROOT/extract.log" 2>&1 || extract_rc=$?
  if [[ $extract_rc -ne 0 ]]; then
    die "AppImage 解包失败（退出码 ${extract_rc}）：$(tail -n 5 "$WORK_ROOT/extract.log" | san | tr '\n' ' ')"
  fi
  ROOT="$WORK_ROOT/extract/squashfs-root"
  [[ -d "$ROOT" ]] || die "解包后没有 squashfs-root"
  add "- 解包根：<root>（由最终 AppImage 的 --appimage-extract 得到）"

  # runtime 前缀：raw runtime 必须等于 tools.lock 的 pin；最终 AppImage 只允许改
  # .digest_md5（16 字节）。helper 独立解析 ELF、独立复算 MD5，不执行产物。
  [[ -n "$RUNTIME" ]] || RUNTIME="$REPO/.dev/cache/type2-runtime-x86_64"
  [[ -f "$RUNTIME" ]] || die "缺 raw type2-runtime：${RUNTIME}（build.sh 会把按 tools.lock 核对过的文件放在 .dev/cache/；用 --runtime 指定）"
  [[ -r "$TOOLS_LOCK" ]] || die "缺工具来源锁：$TOOLS_LOCK"
  RUNTIME_PIN=$(tool_pin_sha type2-runtime)
  [[ "$RUNTIME_PIN" =~ ^[0-9a-f]{64}$ ]] || die "tools.lock 里 type2-runtime 的 sha256 不是 64 位"
  log "核对 runtime 前缀（pin 来自 packaging/source/tools.lock）"
  prefix_rc=0
  python3 "$REPO/packaging/appimage/runtime_prefix.py" verify \
    --runtime "$RUNTIME" \
    --runtime-sha256 "$RUNTIME_PIN" \
    --appimage "$APPIMAGE" \
    --expect-appimage-sha256 "$APP_SHA" \
    --record "$REPORT_DIR/runtime-prefix.json" \
    >"$WORK_ROOT/runtime-prefix.out" 2>&1 || prefix_rc=$?
  if [[ $prefix_rc -ne 0 ]]; then
    die "runtime 前缀核验失败：$(tail -n 5 "$WORK_ROOT/runtime-prefix.out" | san | tr '\n' ' ')"
  fi
  read -r RUNTIME_SHA RUNTIME_PREFIX_SHA DIGEST_SHIPPED < <(
    python3 - "$REPORT_DIR/runtime-prefix.json" <<'PY'
import json
import sys
obj = json.load(open(sys.argv[1], encoding="utf-8"))
print(obj["runtime_sha256"], obj["shipped_prefix_sha256"],
      obj["digest_md5"]["shipped_hex"])
PY
  )
  [[ "$RUNTIME_SHA" == "$RUNTIME_PIN" ]] ||
    die "runtime 记录的 sha256 与 tools.lock pin 不一致"
  section "type2 runtime 前缀"
  add "- raw runtime sha256：${RUNTIME_SHA}（== tools.lock pin）"
  add "- shipped prefix sha256：$RUNTIME_PREFIX_SHA"
  add "- .digest_md5（shipped）：${DIGEST_SHIPPED}（上游算法复算一致）"
else
  [[ -d "$ROOT" ]] || die "--root 不是目录：$ROOT"
  ROOT=$(cd -- "$ROOT" && pwd)
  section "解包树（tree 模式）"
  add "- 根：<root>"
  if [[ -n "$APP_SHA" ]]; then
    add "- 调用方提供的 AppImage sha256：$APP_SHA"
  else
    add "- 未提供 AppImage sha256（tree 模式；runtime 前缀也没核对）"
  fi
fi

BIN="$ROOT/usr/bin/nova-desktop"
APPRUN="$ROOT/AppRun"
[[ -f "$BIN" ]] || die "缺 usr/bin/nova-desktop（不是 AppImage 的 AppDir 树？）"
[[ -x "$APPRUN" ]] || die "缺可执行的 AppRun（没有 AppRun 就无法证明入口会加载包内库）"
BIN_SHA=$(sha256sum -- "$BIN" | awk '{print $1}')
APPRUN_SHA=$(sha256sum -- "$APPRUN" | awk '{print $1}')
MPV_FILE="$ROOT/usr/lib/libmpv.so.2"
[[ -f "$MPV_FILE" ]] || die "包里没有 usr/lib/libmpv.so.2（无法确认播放 ABI）"
MPV_SHA=$(sha256sum -- "$MPV_FILE" | awk '{print $1}')

# ---------------------------------------------------------------------------
# 3) 显示：Weston headless（或调用方提供的 Wayland）
# ---------------------------------------------------------------------------
section "显示与合成器"

wayland_path() {
  local name="${WAYLAND_DISPLAY:-}"
  [[ -n "$name" ]] || return 1
  if [[ "$name" == /* ]]; then
    printf '%s' "$name"
  else
    [[ -n "${XDG_RUNTIME_DIR:-}" ]] || return 1
    printf '%s/%s' "$XDG_RUNTIME_DIR" "$name"
  fi
}

if wl=$(wayland_path) && [[ -S "$wl" ]]; then
  DISPLAY_SOURCE="外部 Wayland socket（调用方提供，未启动 weston）"
  export WAYLAND_DISPLAY XDG_RUNTIME_DIR
  add "- 显示：$DISPLAY_SOURCE"
  add "- weston 版本：未取得（不是本脚本启动）"
  add "- GL 实现：$LLVMPIPE"
else
  [[ "$START_WESTON" == "1" ]] ||
    blocked "没有可用的 Wayland（--no-weston 且 WAYLAND_DISPLAY/socket 不可用）"
  command -v weston >/dev/null 2>&1 ||
    blocked "缺 weston：无法起 headless Wayland（apt install weston；X11 不在支持范围）"

  XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-$WORK_ROOT/runtime}"
  mkdir -p "$XDG_RUNTIME_DIR"
  chmod 700 "$XDG_RUNTIME_DIR"
  export XDG_RUNTIME_DIR
  export WAYLAND_DISPLAY="$WESTON_SOCKET"
  unset DISPLAY XAUTHORITY

  WESTON_VERSION=$(weston --version 2>/dev/null | head -n 1)
  [[ -n "$WESTON_VERSION" ]] || WESTON_VERSION="未知"
  case "$WESTON_VERSION" in
    weston\ 13.*) ;;
    *)
      die "weston 版本是 '$WESTON_VERSION'；本验收只在 weston 13.x（Ubuntu 24.04 noble）上验证过"
      ;;
  esac

  log "启动 Weston headless（${WESTON_VERSION}）"
  # 只给 weston 自己强制软件渲染；Nova 进程不会继承这个变量（native-smoke 只保留
  # 显示相关变量），因此报告不会声称“Nova 被强制 llvmpipe”。
  LIBGL_ALWAYS_SOFTWARE=1 weston \
    --backend=headless-backend.so \
    --socket="$WAYLAND_DISPLAY" \
    --width=1280 --height=720 --idle-time=0 \
    --log="$WORK_ROOT/weston.log" \
    >"$WORK_ROOT/weston.out" 2>&1 &
  WESTON_PID=$!

  ready=0
  for _ in $(seq 1 $((WESTON_TIMEOUT * 10))); do
    if [[ -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ]]; then
      ready=1
      break
    fi
    if ! kill -0 "$WESTON_PID" 2>/dev/null; then
      tail_text=$(tail -n 8 "$WORK_ROOT/weston.log" 2>/dev/null | san | tr '\n' ' ')
      blocked "weston 启动后立即退出：${tail_text:-<无日志>}"
    fi
    sleep 0.1
  done
  [[ "$ready" == "1" ]] ||
    blocked "Weston headless 在 ${WESTON_TIMEOUT}s 内没有建出 Wayland socket（${WAYLAND_DISPLAY}）"
  DISPLAY_SOURCE="Weston headless（${WESTON_VERSION}，backend=headless-backend.so）"

  # llvmpipe：只在 Weston 自己的日志里看到才算确认；看不到就写“未确认”，不猜。
  gl_lines=$(grep -aiE 'llvmpipe|GL_RENDERER|GL renderer|renderer:' "$WORK_ROOT/weston.log" 2>/dev/null |
    head -n 4 | san || true)
  if grep -aiq 'llvmpipe' "$WORK_ROOT/weston.log" 2>/dev/null; then
    LLVMPIPE="已确认：Weston 日志报告 llvmpipe（软件渲染）"
  else
    LLVMPIPE="未确认（Weston 日志里没有 llvmpipe/GL renderer 读数；不声称）"
  fi
  add "- 显示：$DISPLAY_SOURCE"
  add "- weston 版本：${WESTON_VERSION}（本验收的已验证基线是 13.x）"
  add "- GL 实现：$LLVMPIPE"
  if [[ -n "$gl_lines" ]]; then
    while IFS= read -r line; do add "  weston 日志：$line"; done <<<"$gl_lines"
  fi
fi

# ---------------------------------------------------------------------------
# 4) AppRun 解析到包内 libmpv 的运行时实证
# ---------------------------------------------------------------------------
section "AppRun / 包内 libmpv（不是宿主、不是预编译文件）"
add "- AppRun sha256：$APPRUN_SHA"
add "- usr/bin/nova-desktop sha256：$BIN_SHA"
add "- usr/lib/libmpv.so.2 sha256：$MPV_SHA"

readelf --dynamic --wide -- "$BIN" >"$WORK_ROOT/bin-dynamic.txt" 2>&1 ||
  die "readelf 读不出 nova-desktop 的动态段"
grep -q '\[libmpv\.so\.2\]' "$WORK_ROOT/bin-dynamic.txt" ||
  die "nova-desktop 的 NEEDED 里没有 libmpv.so.2"
add "- nova-desktop 的 NEEDED：libmpv.so.2（有）"

if ! LD_DEBUG=libs env -u DISPLAY -u XAUTHORITY -u LD_LIBRARY_PATH -u LD_PRELOAD \
  timeout 120 "$APPRUN" --version >"$WORK_ROOT/apprun.out" 2>"$WORK_ROOT/ld-debug.log"; then
  die "AppRun --version 失败：$(tail -n 5 "$WORK_ROOT/ld-debug.log" | san | tr '\n' ' ')"
fi
version_out=$(head -n 1 "$WORK_ROOT/apprun.out")
[[ "$version_out" == "nova-desktop $EXPECTED_VERSION" ]] ||
  die "AppRun --version 是 '$version_out'，与期望的 'nova-desktop $EXPECTED_VERSION' 不一致"
add "- AppRun --version：$version_out"

# LD_DEBUG 必须明确给出 libmpv 的加载路径；读不到就 fail closed，不拿 ldd 顶替。
mpv_init=$(sed -n 's/.*calling init: \(.*libmpv\.so[^ ]*\).*/\1/p' "$WORK_ROOT/ld-debug.log" | sort -u)
mapfile -t mpv_paths <<<"$mpv_init"
if [[ ${#mpv_paths[@]} -ne 1 || -z "${mpv_paths[0]:-}" ]]; then
  die "LD_DEBUG 里 libmpv 的加载路径不是唯一一条（实际：${mpv_init:-<无>}）；无法证明用的是包内那份"
fi
resolved=$(readlink -f -- "${mpv_paths[0]}")
want=$(readlink -f -- "$MPV_FILE")
if [[ "$resolved" != "$want" ]]; then
  die "AppRun 解析到的 libmpv 不是包内那份：${mpv_paths[0]}（宿主/其他路径；期望 <root>/usr/lib/libmpv.so.2）"
fi
add "- 运行时 libmpv 解析：<root>/usr/lib/libmpv.so.2（LD_DEBUG=libs 实证，== 包内文件）"
if command -v ldconfig >/dev/null 2>&1 && ldconfig -p 2>/dev/null | grep -q 'libmpv\.so\.2'; then
  add "- 构建机上同时存在宿主 libmpv（LD_DEBUG 仍解析到包内那份，不是宿主）"
fi

# ---------------------------------------------------------------------------
# 5) 内置 key：只核对“存在”，不回显值（公开占位符也不打印）
# ---------------------------------------------------------------------------
section "内置 TMDB key（只核对存在，不打印值）"
case "$KEY_KIND" in
  public-placeholder) add "- 本次是**公开测试占位符**：不是 TMDB 凭据，产物不上传、不发布" ;;
  real) add "- 本次标注为真实发布 key（值不打印）" ;;
  *) add "- key 性质：未标注" ;;
esac
if [[ "$REQUIRE_KEY" == "1" ]]; then
  key="${NOVA_TMDB_KEY:-}"
  key="${key#"${key%%[![:space:]]*}"}"
  key="${key%"${key##*[![:space:]]}"}"
  [[ -n "$key" ]] || die "--require-key：NOVA_TMDB_KEY 未设置（不打印值）"
  if ! grep -qF -f <(printf '%s' "$key") -- "$BIN"; then
    unset key
    die "解包后的 nova-desktop 里没有当前的 NOVA_TMDB_KEY：这不是本次构建的产物（值不打印）"
  fi
  unset key
  KEY_VERIFIED="yes"
  add "- 解包后的 nova-desktop 含当前 NOVA_TMDB_KEY：是（值不打印）"
else
  add "- 未要求核对（--require-key 未给）；这不影响 AppRun/libmpv/ABI 的结论"
fi

# ---------------------------------------------------------------------------
# 6) 逐库许可（在最终产物上复核，不只信 build.sh 的中间 AppDir）
# ---------------------------------------------------------------------------
section "逐库许可（最终产物内复核）"
lic_summary=""
lic_err="$WORK_ROOT/license.err"
if ! lic_summary=$(python3 - "$ROOT" "$REPO" 2>"$lic_err" <<'PY'
import hashlib
import pathlib
import re
import sys

root = pathlib.Path(sys.argv[1])
repo = pathlib.Path(sys.argv[2])
base = root / "usr/share/licenses/nova"

def die(message):
    print(message, file=sys.stderr)
    sys.exit(1)

def rows(path):
    if not path.is_file():
        die(f"缺许可文件：{path.name}")
    out = []
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line or line.startswith("#"):
            continue
        out.append(line.split("\t"))
    return out

def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()

# (a) 必带文件，且与仓库原件逐字节一致（空壳/旧副本不算）
for name in ("LICENSE", "tmdb-logo.NOTICE", "tmdb-logo.svg"):
    got = base / name
    want = (repo / "LICENSE") if name == "LICENSE" else \
        (repo / "crates/nova-ui/ui/assets" / name)
    if not got.is_file() or not got.stat().st_size:
        die(f"缺/空：usr/share/licenses/nova/{name}")
    if not want.is_file():
        die(f"仓库里没有对照原件：{want.name}")
    if got.read_bytes() != want.read_bytes():
        die(f"usr/share/licenses/nova/{name} 与仓库原件不一致")

# (b) 捆绑库清单：4 列、hash 与实际文件一致、没有漏登记的包内库
manifest = rows(base / "bundled-libraries.txt")
if not manifest:
    die("bundled-libraries.txt 没有库条目")
listed = {}
for cols in manifest:
    if len(cols) != 4:
        die(f"bundled-libraries.txt 不是 4 列：{cols!r}")
    name, want_sha, pkg, ver = cols
    if not name or not want_sha or not pkg or not ver:
        die(f"bundled-libraries.txt 有空的列：{cols!r}")
    if re.search(r"\s", pkg) or re.search(r"\s", ver):
        die(f"bundled-libraries.txt 的包/版本列含空白：{cols!r}")
    target = root / "usr/lib" / name
    if not target.is_file():
        die(f"清单里的库不在包里：usr/lib/{name}")
    if sha(target) != want_sha:
        die(f"清单 sha256 与包内文件不一致：usr/lib/{name}")
    listed[name] = (pkg, ver)

present = {p.name for p in (root / "usr/lib").iterdir() if p.is_file()}
missing_rows = present - set(listed)
if missing_rows:
    die("包内有库没有登记进 bundled-libraries.txt：" + ", ".join(sorted(missing_rows)))

if "libmpv.so.2" not in listed:
    die("bundled-libraries.txt 没有 libmpv.so.2 条目")

def upstream(version):
    version = version.split(":")[-1].split("-")[0]
    parts = []
    for piece in version.split("."):
        match = re.match(r"(\d+)", piece)
        if not match:
            break
        parts.append(int(match.group(1)))
    return tuple(parts)

mpv_ver = listed["libmpv.so.2"][1]
if mpv_ver == "未知":
    die("libmpv.so.2 的发行版版本是 未知，无法确认 >= 0.37")
if upstream(mpv_ver) < (0, 37):
    die(f"libmpv 版本 {mpv_ver} 低于下限 0.37")

# (c) 逐库许可索引：5 列、状态 ok、文件与 hash 对得上
index = rows(base / "third-party-licenses.tsv")
if not index:
    die("third-party-licenses.tsv 没有记录")
records = set()
missing = 0
for cols in index:
    if len(cols) != 5:
        die(f"third-party-licenses.tsv 不是 5 列：{cols!r}")
    pkg, ver, files, sums, status = cols
    if status != "ok":
        missing += 1
        die(f"{pkg} {ver} 的许可文本状态是 {status}")
    if files == "-" or not files:
        die(f"{pkg} {ver} 没有许可文件")
    names, wants = files.split(","), sums.split(",")
    if len(names) != len(wants):
        die(f"{pkg} {ver} 的许可文件与 hash 数量不一致")
    for rel, want in zip(names, wants):
        path = base / "third-party" / rel
        if not path.is_file() or not path.stat().st_size:
            die(f"缺许可正文：third-party/{rel}")
        if sha(path) != want:
            die(f"许可正文 hash 不对：third-party/{rel}")
    records.add((pkg, ver))

for name, (pkg, ver) in listed.items():
    if (pkg, ver) not in records:
        die(f"捆绑库 {name} 的来源包 {pkg} {ver} 没有逐库许可记录")

common_missing = base / "third-party/missing-common-licenses.txt"
if common_missing.is_file() and common_missing.read_text(encoding="utf-8").strip():
    die("有 Debian common-licenses 引用没随包：third-party/missing-common-licenses.txt 非空")

print(f"{len(manifest)}\t{len(records)}\t{missing}")
PY
); then
  die "逐库许可复核失败：$(tail -n 3 "$lic_err" | san | tr '\n' ' ')"
fi
IFS=$'\t' read -r LICENSE_BUNDLED LICENSE_RECORDS LICENSE_MISSING <<<"$lic_summary"
add "- 捆绑库：$LICENSE_BUNDLED 个（每个都在清单里且 sha256 与包内一致）"
add "- 逐库许可记录：$LICENSE_RECORDS 条，全部 status=ok、正文 hash 一致"
add "- LICENSE / tmdb-logo.NOTICE / tmdb-logo.svg 与仓库原件逐字节一致"
add "- 缺许可记录：$LICENSE_MISSING"

# 宿主白名单里的库不能混进包内（与 build.sh 的自查同口径）。
leaked=""
while IFS= read -r f; do
  base_name=$(basename -- "$f")
  while IFS= read -r pat; do
    pat="${pat%$'\r'}"
    [[ -z "$pat" || "$pat" == \#* ]] && continue
    if [[ "$base_name" =~ $pat ]]; then
      leaked+="$base_name "
      break
    fi
  done <"$REPO/packaging/appimage/host-libs.txt"
done < <(find "$ROOT/usr/lib" -maxdepth 1 -type f | LC_ALL=C sort)
if [[ -n "$leaked" ]]; then
  die "AppDir 里混入了必须由宿主提供的库：$leaked"
fi
add "- 宿主白名单库没有被打进包里（自查看不到混入）"

# ---------------------------------------------------------------------------
# 7) ABI 门禁（逐 ELF + 当前环境 ldd）
# ---------------------------------------------------------------------------
section "ABI 门禁（逐 ELF）"
abi_log="$WORK_ROOT/abi-gate.log"
if ! bash "$REPO/packaging/appimage/abi-gate.sh" --root "$ROOT" --check-runtime \
  --report "$REPORT_DIR/appimage-abi.tsv" >"$abi_log" 2>&1; then
  die "ABI 门禁失败：$(tail -n 8 "$abi_log" | san | tr '\n' ' ')"
fi
add "- abi-gate.sh --check-runtime：通过（构建机自检；干净容器由 release.yml 负责）"
ABI_ELFS=$(awk -F '\t' '!/^#/ && NF {n++} END {print n+0}' "$REPORT_DIR/appimage-abi.tsv")
ABI_GLIBC=$(awk -F '\t' '!/^#/ && $2 != "" {print $2}' "$REPORT_DIR/appimage-abi.tsv" |
  LC_ALL=C sort -V | tail -n 1)
ABI_GLIBCXX=$(awk -F '\t' '!/^#/ && $3 != "" {print $3}' "$REPORT_DIR/appimage-abi.tsv" |
  LC_ALL=C sort -V | tail -n 1)
ABI_CXXABI=$(awk -F '\t' '!/^#/ && $4 != "" {print $4}' "$REPORT_DIR/appimage-abi.tsv" |
  LC_ALL=C sort -V | tail -n 1)
add "- 扫描 ELF：$ABI_ELFS 个；最高 GLIBC=${ABI_GLIBC:-未读到} GLIBCXX=${ABI_GLIBCXX:-未读到} CXXABI=${ABI_CXXABI:-未读到}"
add "- 逐 ELF 报告：appimage-abi.tsv（不含路径前缀与凭据）"

# ---------------------------------------------------------------------------
# 8) Nova 自身合成片的播放证据（native-smoke）
# ---------------------------------------------------------------------------
section "Nova 自身窗口回读的播放证据（native-smoke）"
[[ -x "$SMOKE_SCRIPT" ]] ||
  die "缺可执行的 native-smoke 入口：${SMOKE_SCRIPT}（不会静默跳过播放证据）"
add "- 被测入口：<root>/AppRun（解包后的最终产物；AppRun 负责把 LD_LIBRARY_PATH 指向包内 usr/lib）"

smoke_log="$WORK_ROOT/smoke.log"
smoke_rc=0
(
  unset DISPLAY XAUTHORITY
  exec "$SMOKE_SCRIPT" run \
    --binary "$APPRUN" \
    --report "$SMOKE_REPORT" \
    --work-dir "$WORK_ROOT/smoke"
) >"$smoke_log" 2>&1 || smoke_rc=$?
SMOKE_RC="$smoke_rc"
add "- native-smoke 退出码：${smoke_rc}（0=通过；1=证据不通过；2=blocked；3=装配）"

smoke_tail=$(tail -n 40 "$smoke_log" | san)

case "$smoke_rc" in
  0)
    if ! verify_out=$(python3 - "$SMOKE_REPORT" "$EXPECTED_VERSION" "$APPRUN_SHA" <<'PY'
import json
import sys

report = sys.argv[1]
version = sys.argv[2]
apprun_sha = sys.argv[3]

try:
    with open(report, encoding="utf-8") as handle:
        obj = json.load(handle)
except (OSError, json.JSONDecodeError) as error:
    print(f"native-smoke 返回 0，但报告读不出来：{type(error).__name__}")
    sys.exit(1)

verdict = obj.get("verdict") or {}
run = obj.get("run") or {}
platform = run.get("platform") or {}
binary = run.get("binary") or {}

if verdict.get("passed") is not True:
    print("verdict.passed 不是 true：" + "; ".join(verdict.get("reasons") or []))
    sys.exit(1)

checks = {item.get("id"): bool(item.get("ok")) for item in verdict.get("checks") or []}
required = [
    "binary_identity", "isolation", "login", "catalog", "stream_served",
    "session_reported", "window_pixels", "video_frames", "position_advance",
    "frames_change", "expected_color_phases", "not_gui_only_motion",
    "no_secret_leak", "platform_evidence",
]
missing = [name for name in required if name not in checks]
bad = [name for name in required if checks.get(name) is not True]
if missing:
    print("报告缺检查项：" + ", ".join(missing))
    sys.exit(1)
if bad:
    print("检查项未通过：" + ", ".join(bad))
    sys.exit(1)

if platform.get("display") != "wayland":
    print(f"证据不是 Wayland（display={platform.get('display')!r}）")
    sys.exit(1)
if platform.get("evidence") != "nova-window-readback":
    print(f"证据不是 Nova 自己的窗口回读（evidence={platform.get('evidence')!r}）")
    sys.exit(1)
if binary.get("sha256") != apprun_sha:
    print("证据里的 binary sha256 不是本次解包的 AppRun")
    sys.exit(1)
if binary.get("version") != f"nova-desktop {version}":
    print(f"证据里的版本不是 nova-desktop {version}：{binary.get('version')!r}")
    sys.exit(1)
if verdict.get("reasons"):
    print("verdict 仍带 reasons（不应通过）：" + "; ".join(verdict["reasons"]))
    sys.exit(1)
print("ok")
PY
    ); then
      SMOKE_RESULT="失败（报告口径不一致）"
      add "- native-smoke 报告复核：$verify_out"
      add "$smoke_tail"
      die "native-smoke 报告与本次产物/证据口径不一致（${verify_out}）"
    fi
    SMOKE_RESULT="通过（必需检查全部为真，证据来自 Nova 自己的窗口回读）"
    add "- 报告复核：binary_identity / Wayland / nova-window-readback / 版本 / sha256 全部吻合"
    add "- 结果：通过"
    ;;
  2)
    SMOKE_RESULT="blocked（不算通过）"
    add "$smoke_tail"
    blocked "native-smoke 报 blocked：$(printf '%s\n' "$smoke_tail" | tail -n 3 | tr '\n' ' ')"
    ;;
  3)
    SMOKE_RESULT="装配失败"
    add "$smoke_tail"
    die "native-smoke 装配失败（退出码 3），无法给出播放证据"
    ;;
  *)
    SMOKE_RESULT="失败（证据不通过）"
    if [[ -f "$SMOKE_REPORT" ]]; then
      reasons=$(python3 - "$SMOKE_REPORT" <<'PY' 2>/dev/null || true
import json
import sys
try:
    obj = json.load(open(sys.argv[1], encoding="utf-8"))
    print("；".join((obj.get("verdict") or {}).get("reasons") or []))
except Exception:
    pass
PY
      )
      [[ -n "$reasons" ]] && add "- report reasons：$reasons"
    fi
    add "$smoke_tail"
    die "native-smoke 证据不通过（退出码 ${smoke_rc}）"
    ;;
esac

finish 0 "通过（范围见“本报告能证明 / 不能证明”）"
