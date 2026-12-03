#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 一次生成可验证的发布源码归档：
#   Nova 源码 + AppImage 每个捆绑库的 dpkg 源码（含补丁）+ 公共许可证正文 +
#   Cargo.lock/vendor + 外部工具来源 + type2 raw runtime + 可选宿主运行时 +
#   SHA256/分卷。
#
# 设计给发布 runner 直接用；本机没有 apt 时可用 docker 跑 noble 步骤。
#
#   packaging/source/collect.sh \
#     --version 0.1.0 \
#     --manifest squashfs-root/usr/share/licenses/nova/bundled-libraries.txt \
#     --binary squashfs-root/usr/bin/nova-desktop \
#     --runtime-file .dev/cache/type2-runtime-x86_64   # 上游 raw，不是 shipped 前缀 \
#     --out dist/source \
#     --volume-size 1900M
#
# 退出码非 0 表示没有产出完整归档（不会留下半个 --out）。绝不读取/打印
# NOVA_TMDB_KEY；收集前主动 unset 常见凭证变量。

set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd -- "$SCRIPT_DIR/../.." && pwd)

REPO="$ROOT"
MANIFEST=""
BINARY=""
VERSION=""
OUT=""
WORK=""
COMMIT="HEAD"
VOLUME_SIZE="1900M"
APT_MODE="auto"
SUITE="noble"
MIRROR=""
CARGO_HOME_OPT=""
INCLUDE_HOST_SOURCES=0
RUNTIME_FILE=""
ALLOW_MISSING_RUNTIME=0
ALLOW_DIRTY=0
KEEP_WORK=0
NO_TOOLS=0
declare -a TOOL_BINARIES=()

log() { printf '==> %s\n' "$*" >&2; }
die() { printf 'xx collect：%s\n' "$*" >&2; exit 1; }

while [[ $# -gt 0 ]]; do
  case "$1" in
    --repo) REPO="$2"; shift 2 ;;
    --manifest) MANIFEST="$2"; shift 2 ;;
    --binary) BINARY="$2"; shift 2 ;;
    --version) VERSION="$2"; shift 2 ;;
    --out) OUT="$2"; shift 2 ;;
    --work) WORK="$2"; shift 2 ;;
    --commit) COMMIT="$2"; shift 2 ;;
    --volume-size) VOLUME_SIZE="$2"; shift 2 ;;
    --apt-mode) APT_MODE="$2"; shift 2 ;;
    --suite) SUITE="$2"; shift 2 ;;
    --apt-mirror) MIRROR="$2"; shift 2 ;;
    --cargo-home) CARGO_HOME_OPT="$2"; shift 2 ;;
    --include-host-runtime-sources) INCLUDE_HOST_SOURCES=1; shift ;;
    --runtime-file) RUNTIME_FILE="$2"; shift 2 ;;
    --allow-missing-runtime) ALLOW_MISSING_RUNTIME=1; shift ;;
    --tool-binary) TOOL_BINARIES+=("$2"); shift 2 ;;
    --no-tools) NO_TOOLS=1; shift ;;
    --allow-dirty) ALLOW_DIRTY=1; shift ;;
    --keep-work) KEEP_WORK=1; shift ;;
    -h|--help) sed -n '2,30p' "$0"; exit 0 ;;
    *) die "未知参数 $1" ;;
  esac
done

[[ -n "$MANIFEST" && -n "$OUT" ]] || die "需要 --manifest 与 --out"
[[ -f "$MANIFEST" ]] || die "清单不存在：$MANIFEST"
if [[ "$INCLUDE_HOST_SOURCES" == "1" && -z "$BINARY" ]]; then
  die "--include-host-runtime-sources 需要 --binary"
fi
# type2 runtime 是随 AppImage 分发的 ELF，和 appimagetool 构建工具不同；这里接收
# packaging/appimage 工位传入的**上游 raw** runtime（不是 AppImage 前缀 shipped 版本）。
# 没有它就不能证明实际分发的 runtime 对应哪份源码。仅测试可用 --allow-missing-runtime。
if [[ -z "$RUNTIME_FILE" && "$ALLOW_MISSING_RUNTIME" != "1" ]]; then
  die "缺少 --runtime-file（AppImage type2 raw runtime）；发布归档必须提供，测试才可加 --allow-missing-runtime"
fi
if [[ -n "$RUNTIME_FILE" ]]; then
  [[ -f "$RUNTIME_FILE" ]] || die "找不到 --runtime-file：$RUNTIME_FILE"
  RUNTIME_FILE=$(cd -- "$(dirname -- "$RUNTIME_FILE")" && pwd)/$(basename -- "$RUNTIME_FILE")
  [[ "$NO_TOOLS" == "1" ]] && die "--runtime-file 需要 tools.lock，不能与 --no-tools 同用"
fi
REPO=$(cd -- "$REPO" && pwd)
[[ -d "$REPO/.git" || -f "$REPO/.git" ]] || die "不是 git 仓库：$REPO"

# 凭证变量不进入任何子进程。工具/包管理器不需要它们。
unset NOVA_TMDB_KEY TMDB_KEY NOVA_PASSWORD NOVA_TOKEN NOVA_API_KEY NOVA_SECRET \
  GITHUB_TOKEN GH_TOKEN AWS_SECRET_ACCESS_KEY AWS_ACCESS_KEY_ID 2>/dev/null || true

if [[ -z "$VERSION" ]]; then
  VERSION=$(awk -F'"' '/^\[workspace\.package\]$/{f=1} f && /^version = /{print $2; exit}' "$REPO/Cargo.toml")
fi
[[ -n "$VERSION" ]] || die "读不到版本，请传 --version"
COMMIT=$(git -C "$REPO" rev-parse --verify "$COMMIT^{commit}") || die "解析不了 commit"
SHORT=${COMMIT:0:12}
ARCHIVE_NAME="Nova-$VERSION-source"

if [[ "$ALLOW_DIRTY" != "1" ]]; then
  dirty=$(git -C "$REPO" status --porcelain --untracked-files=no)
  [[ -z "$dirty" ]] || die "工作区有未提交的跟踪文件改动，拒绝归档（先提交或用 --allow-dirty 仅做本地测试）：
$dirty"
fi

# --work 是“父目录”，不是可删除的工作目录；真正的 work 是它下面的 mktemp 子目录。
# 绝不 rm -rf 调用方给的目录本身（保留非空哨兵）。
if [[ -n "$WORK" ]]; then
  mkdir -p "$WORK"
  WORK_PARENT=$(cd -- "$WORK" && pwd)
else
  WORK_PARENT="$REPO/.dev/source-dist"
  mkdir -p "$WORK_PARENT"
  WORK_PARENT=$(cd -- "$WORK_PARENT" && pwd)
fi

# --out 也先归一化；如果已存在，必须是非符号链接的空目录。绝不能 rm -rf 它。
[[ -n "$OUT" && "$OUT" != "/" ]] || die "非法 --out：$OUT"
OUT_PARENT_INPUT=$(dirname -- "$OUT")
OUT_BASE=$(basename -- "$OUT")
[[ -n "$OUT_BASE" && "$OUT_BASE" != "." && "$OUT_BASE" != "/" ]] || die "非法 --out：$OUT"
mkdir -p "$OUT_PARENT_INPUT"
OUT_PARENT=$(cd -- "$OUT_PARENT_INPUT" && pwd)
OUT="$OUT_PARENT/$OUT_BASE"
if [[ -e "$OUT" || -L "$OUT" ]]; then
  [[ -d "$OUT" && ! -L "$OUT" ]] || die "--out 已存在且不是普通目录：$OUT"
  [[ -z "$(find "$OUT" -mindepth 1 -maxdepth 1 -print -quit 2>/dev/null)" ]] ||
    die "输出目录非空：$OUT"
fi

WORK=$(mktemp -d "$WORK_PARENT/work.XXXXXX") || die "无法在 $WORK_PARENT 创建私有工作目录"
WORK_CREATED=1
TREE="$WORK/tree/$ARCHIVE_NAME"
OUT_STAGE=$(mktemp -d "$OUT_PARENT/.${OUT_BASE}.tmp.XXXXXX") || die "无法在 $OUT_PARENT 创建私有输出目录"
OUT_STAGE_CREATED=1
declare -a CONTAINERS=()

cleanup() {
  local rc=$?
  for c in "${CONTAINERS[@]}"; do
    docker rm -f "$c" >/dev/null 2>&1 || true
  done
  if [[ $rc -ne 0 ]]; then
    # 只删本次 mktemp 创建的目录；调用方传入的 WORK 父目录/OUT 父目录一律保留。
    [[ "${OUT_STAGE_CREATED:-0}" == "1" && -n "${OUT_STAGE:-}" ]] && rm -rf -- "$OUT_STAGE"
    if [[ "${WORK_CREATED:-0}" == "1" && -n "${WORK:-}" ]]; then
      if [[ "$KEEP_WORK" != "1" ]]; then
        rm -rf -- "$WORK"
      else
        printf '!! 保留工作目录：%s\n' "$WORK" >&2
      fi
    fi
  fi
  exit $rc
}
trap cleanup EXIT

rm -rf -- "$TREE" "$WORK/apt-out"
mkdir -p "$TREE" "$WORK/apt-work"

cp -p "$MANIFEST" "$WORK/manifest.raw"
log "版本 ${VERSION}，commit $COMMIT"
log "工作目录：$WORK"

# ---------------------------------------------------------------------------
# 1) Nova 自身源码（git archive，不用工作目录拷贝）
# ---------------------------------------------------------------------------
"$SCRIPT_DIR/snapshot-source.sh" --repo "$REPO" --commit "$COMMIT" --out "$TREE/nova"

# ---------------------------------------------------------------------------
# 2) dpkg 源码 + 工具来源（noble）
# ---------------------------------------------------------------------------
apt_args=(
  --manifest "$WORK/manifest.raw"
  --out "$WORK/apt-out"
  --work "$WORK/apt-work"
  --suite "$SUITE"
  --allowlist "$SCRIPT_DIR/allowlist.txt"
)
[[ -n "$MIRROR" ]] && apt_args+=(--apt-mirror "$MIRROR")
if [[ "$NO_TOOLS" == "1" ]]; then
  apt_args+=(--no-tools)
else
  apt_args+=(--tools "$SCRIPT_DIR/tools.lock")
fi

# appimagetool 的 pin 需要实际文件才能核对；默认找 build.sh 的缓存。
if [[ "$NO_TOOLS" != "1" ]]; then
  appimg=""
  have_appimg=0
  for spec in "${TOOL_BINARIES[@]}"; do
    if [[ "${spec%%=*}" == "appimagetool" ]]; then
      have_appimg=1
      appimg="${spec#*=}"
    fi
  done
  if [[ "$have_appimg" == "0" ]]; then
    appimg="$REPO/.dev/cache/appimagetool-x86_64.AppImage"
    TOOL_BINARIES+=("appimagetool=$appimg")
  fi
  [[ -f "$appimg" ]] || die "找不到 appimagetool 下载文件（用于核对 tools.lock 的 sha256）：$appimg"
fi
for spec in "${TOOL_BINARIES[@]}"; do
  apt_args+=(--tool-binary "$spec")
done

run_apt_native() {
  local runner=()
  [[ -n "$RUNTIME_FILE" ]] && apt_args+=(--runtime-file "$RUNTIME_FILE")
  if [[ -n "$BINARY" ]]; then
    apt_args+=(--runtime-binary "$BINARY")
    [[ "$INCLUDE_HOST_SOURCES" == "1" ]] && apt_args+=(--include-host-runtime-sources)
  fi
  if [[ "$(id -u)" != "0" ]]; then
    command -v sudo >/dev/null 2>&1 || die "本机没有 apt 且不是 root；用 --apt-mode docker 或 sudo"
    runner=(sudo -E)
  fi
  "${runner[@]}" "$SCRIPT_DIR/apt-source.sh" "${apt_args[@]}"
  if [[ ${#runner[@]} -gt 0 ]]; then
    sudo chown -R "$(id -u):$(id -g)" "$WORK/apt-out" "$WORK/apt-work" 2>/dev/null || true
  fi
}

run_apt_docker() {
  local image="${NOVA_SOURCE_IMAGE:-ubuntu:24.04}"
  local cid="nova-source-apt-$$"
  CONTAINERS+=("$cid")
  local mounts=(
    -v "$SCRIPT_DIR:/src:ro"
    -v "$REPO:/repo:ro"
    -v "$WORK:/work"
  )
  # 只有仓库确实有 packaging/appimage 时才挂 /appimage；否则 docker 会在宿主
  # 创建 root 所有的空目录，污染 fixture 目录（e2e 曾因此清理失败）。
  [[ -d "$REPO/packaging/appimage" ]] && mounts+=(-v "$REPO/packaging/appimage:/appimage:ro")
  local runtime_arg=()
  if [[ -n "$RUNTIME_FILE" ]]; then
    runtime_arg+=(-v "$RUNTIME_FILE:/work/runtime-file:ro")
    apt_args+=(--runtime-file /work/runtime-file)
  fi
  if [[ -n "$BINARY" ]]; then
    runtime_arg+=(-v "$BINARY:/work/runtime-binary:ro")
    apt_args+=(--runtime-binary /work/runtime-binary)
    [[ "$INCLUDE_HOST_SOURCES" == "1" ]] && apt_args+=(--include-host-runtime-sources)
  fi
  # 工具文件若不在仓库内，单独挂载；否则用 /repo 下的路径。
  local i spec name path mapped
  for i in "${!TOOL_BINARIES[@]}"; do
    spec="${TOOL_BINARIES[$i]}"
    name=${spec%%=*}
    path=${spec#*=}
    case "$path" in
      "$REPO"/*)
        mapped="/repo/${path#"$REPO"/}"
        ;;
      *)
        mounts+=(-v "$path:/work/tool-$name:ro")
        mapped="/work/tool-$name"
        ;;
    esac
    TOOL_BINARIES[$i]="$name=$mapped"
  done
  # 重新构造 apt_args 里的 --tool-binary（前面已经加过，替换为容器路径），
  # 并把 allowlist/tools 换成容器内 /src。
  local -a rebuilt=()
  for ((i = 0; i < ${#apt_args[@]}; i++)); do
    case "${apt_args[$i]}" in
      --tool-binary)
        i=$((i + 1))
        continue
        ;;
      --allowlist)
        rebuilt+=(--allowlist /src/allowlist.txt)
        i=$((i + 1))
        continue
        ;;
      --tools)
        rebuilt+=(--tools /src/tools.lock)
        i=$((i + 1))
        continue
        ;;
      --manifest)
        rebuilt+=(--manifest /work/manifest.raw)
        i=$((i + 1))
        continue
        ;;
      --out)
        rebuilt+=(--out /work/apt-out)
        i=$((i + 1))
        continue
        ;;
      --work)
        rebuilt+=(--work /work/apt-work)
        i=$((i + 1))
        continue
        ;;
    esac
    rebuilt+=("${apt_args[$i]}")
  done
  for spec in "${TOOL_BINARIES[@]}"; do
    rebuilt+=(--tool-binary "$spec")
  done
  apt_args=("${rebuilt[@]}")

  local script_args
  printf -v script_args '%q ' "${apt_args[@]}"
  log "在 $image 容器里取 dpkg 源码（--cpus=3 --memory=8g）"
  docker run --rm --name "$cid" \
    --cpus=3 --memory=8g --memory-swap=8g \
    -e DEBIAN_FRONTEND=noninteractive \
    -e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" \
    "${mounts[@]}" "${runtime_arg[@]}" "$image" bash -ec "
      set -euo pipefail
      trap 'chown -R \"\$HOST_UID:\$HOST_GID\" /work 2>/dev/null || true' EXIT
      /src/apt-source.sh $script_args
    "
  CONTAINERS=("${CONTAINERS[@]/$cid}")
}

case "$APT_MODE" in
  native) run_apt_native ;;
  docker) run_apt_docker ;;
  auto)
    if command -v apt-get >/dev/null 2>&1; then
      run_apt_native
    elif command -v docker >/dev/null 2>&1; then
      run_apt_docker
    else
      die "没有 apt-get 也没有 docker，无法收集 dpkg 源码"
    fi
    ;;
  *) die "未知 --apt-mode ${APT_MODE}（auto|native|docker）" ;;
esac

[[ -d "$WORK/apt-out" ]] || die "apt-source 没有产出目录"
cp -a "$WORK/apt-out/." "$TREE/"

# ---------------------------------------------------------------------------
# 3) Cargo.lock / vendor
# ---------------------------------------------------------------------------
cargo_args=(--project "$TREE/nova" --out "$TREE/cargo" --work "$WORK/cargo-work")
[[ -n "$CARGO_HOME_OPT" ]] && cargo_args+=(--cargo-home "$CARGO_HOME_OPT")
"$SCRIPT_DIR/cargo-source.sh" "${cargo_args[@]}"

# ---------------------------------------------------------------------------
# 4) 覆盖性对账 + sources.json / README
# ---------------------------------------------------------------------------
index_args=(
  --manifest "$WORK/apt-work/manifest.tsv"
  --tree "$TREE"
  --version "$VERSION"
  --commit "$COMMIT"
  --out-json "$TREE/sources.json"
  --out-readme "$TREE/README.txt"
)
[[ "$ALLOW_MISSING_RUNTIME" == "1" ]] || index_args+=(--require-runtime)
[[ "$NO_TOOLS" == "1" ]] && index_args+=(--allow-no-tools)
python3 "$SCRIPT_DIR/collect_index.py" "${index_args[@]}" || die "源码覆盖性对账失败"

# ---------------------------------------------------------------------------
# 5) 安全扫描 + 分卷
# ---------------------------------------------------------------------------
scan_args=(--tree "$TREE")
if [[ -n "${NOVA_SOURCE_CANARY:-}" ]]; then
  scan_args+=(--canary "$NOVA_SOURCE_CANARY")
fi
python3 "$SCRIPT_DIR/scan_tree.py" "${scan_args[@]}"

"$SCRIPT_DIR/pack-archive.sh" \
  --src "$TREE" \
  --name "$ARCHIVE_NAME" \
  --out "$OUT_STAGE" \
  --volume-size "$VOLUME_SIZE" \
  --version "$VERSION" \
  --commit "$COMMIT"

# 成功也只删除自己的临时目录；如果 --out 已存在，必须仍是空目录，用 rmdir
# （非递归）后把 mktemp 结果 rename 过去。绝不对调用方目录做 rm -rf。
if [[ -e "$OUT" || -L "$OUT" ]]; then
  [[ -d "$OUT" && ! -L "$OUT" ]] || die "--out 在打包期间变成了非目录：$OUT"
  [[ -z "$(find "$OUT" -mindepth 1 -maxdepth 1 -print -quit 2>/dev/null)" ]] ||
    die "--out 在打包期间变成非空，拒绝覆盖：$OUT"
  rmdir -- "$OUT" || die "无法移除空的 --out：$OUT"
fi
mv -- "$OUT_STAGE" "$OUT"
OUT_STAGE_CREATED=0

if [[ "$KEEP_WORK" != "1" ]]; then
  rm -rf -- "$WORK"
  WORK_CREATED=0
fi
log "完成：$OUT"
ls -lh "$OUT" | sed 's/^/    /' >&2
