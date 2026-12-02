#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 回归：release.yml 的发布链必须把「AppImage 构建」与「许可/源码归档」分开，且
# source-archive 是**无 secret job**；artifact 只传白名单、发布前校验 checksums。
#
# 这里不做完整 YAML 解析（CI 不保证有 PyYAML）：按顶层 job 的缩进切块，再做文本断言。
# 断言的是本仓库自己的格式约定，能抓住“把 environment/secrets 写进归档 job”、“artifact
# 路径写宽了”、“漏接 collect.sh/--commit/--runtime-file”、“Release 没挂源码归档”等回归。
#
# 修复前应红：release.yml 里根本没有 source-archive job，也没有 --runtime-file/--commit。
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd -- "$SCRIPT_DIR/../../.." && pwd)
WF="$ROOT/.github/workflows/release.yml"

FAILURES=0
fail() { printf 'FAIL: %s\n' "$*" >&2; FAILURES=$((FAILURES + 1)); }
ok() { printf 'ok   %s\n' "$*"; }

[[ -f "$WF" ]] || { printf 'FAIL: 缺 %s\n' "$WF" >&2; exit 1; }

TMP=$(mktemp -d "${TMPDIR:-/tmp}/nova-release-workflow.XXXXXX")
trap 'rm -rf "$TMP"' EXIT

# 取顶层 job 块：从 `  <name>:` 到下一个顶层 job 行（缩进 2 的空格+小写名+冒号）。
job_block() {
  local name="$1"
  awk -v start="  ${name}:" '
    $0 == start {inside=1; print; next}
    inside && /^  [a-z][a-z0-9-]*:[[:space:]]*$/ {exit}
    inside {print}
  ' "$WF"
}
job_block build >"$TMP/build"
job_block source-archive >"$TMP/source"
job_block release >"$TMP/release"
job_block build-pkg >"$TMP/build-pkg"

for f in build source release build-pkg; do
  [[ -s "$TMP/$f" ]] || fail "release.yml 里找不到 job $f"
done
[[ -s "$TMP/source" ]] && ok "存在独立的 source-archive job" ||
  fail "没有 source-archive job（源码/许可归档没接入发布链）"

has() { # $1=文件 $2=固定串 $3=标签
  if grep -qF -- "$2" "$1"; then ok "$3"; else fail "${3}（缺 ${2}）"; fi
}
hasnt() { # $1=文件 $2=ERE $3=标签
  if grep -qE -- "$2" "$1"; then fail "${3}（意外命中 ${2}）"; else ok "$3"; fi
}

# ---- build：先核磁盘、发布模式、传工具、strict artifact ---------------------
has "$TMP/build" 'Check disk space' "build job 先核对磁盘"
has "$TMP/build" 'NOVA_REQUIRE_LICENSE_FILES: "1"' "build job 用发布模式要求逐库许可随包"
has "$TMP/build" 'Stage source-collection inputs' "build job 给无 secret job 准备输入"
has "$TMP/build" 'cp -p .dev/cache/type2-runtime-x86_64 source-inputs/' \
  "build job 把 raw runtime 传给 source job"
has "$TMP/build" 'cp -p dist/Nova-x86_64.AppImage.runtime.json source-inputs/' \
  "build job 把 runtime 前缀记录传给 source job"
has "$TMP/build" 'name: Nova-source-inputs' "build job 上传 source-inputs artifact"
has "$TMP/build" 'source-inputs/type2-runtime-x86_64' "source-inputs artifact 含 raw runtime"
has "$TMP/build" 'source-inputs/Nova-x86_64.AppImage.runtime.json' \
  "source-inputs artifact 含 runtime 记录"
has "$TMP/build" 'Free build-only directories' "build job 打包后删 target/AppDir 腾磁盘"
hasnt "$TMP/build" 'target/\*' "build job 的 artifact 里没有 target/ 通配"
hasnt "$TMP/build" '\.dev/\*' "build job 的 artifact 里没有 .dev/ 通配"

# ---- source-archive：无 secret、同一 SHA、接 collect.sh、工具 pin -------------
hasnt "$TMP/source" 'environment:' "source-archive 不写 environment"
hasnt "$TMP/source" 'secrets\.' "source-archive 不引用 secrets"
hasnt "$TMP/source" 'NOVA_TMDB_KEY' "source-archive 不碰 NOVA_TMDB_KEY"
has "$TMP/source" 'needs: build' "source-archive 依赖 build"
has "$TMP/source" 'packaging/source/collect.sh' "source-archive 调用 collect.sh"
has "$TMP/source" '--commit "$GITHUB_SHA"' "source-archive 用同一个 git SHA"
has "$TMP/source" '--manifest "$RUNNER_TEMP/nova-source-inputs/bundled-libraries.txt"' \
  "source-archive 把最终产物 manifest 交给 collect.sh"
has "$TMP/source" '--binary "$RUNNER_TEMP/nova-source-inputs/nova-desktop"' \
  "source-archive 把最终产物二进制交给 collect.sh"
has "$TMP/source" '--runtime-file "$PWD/source-inputs/type2-runtime-x86_64"' \
  "source-archive 把经核验的 raw runtime 交给 collect.sh"
has "$TMP/source" 'packaging/appimage/runtime_prefix.py verify' \
  "source-archive 用 helper 核验最终 AppImage 的 runtime 前缀"
has "$TMP/source" '--runtime-sha256 "$want_runtime"' \
  "source-archive 把 raw runtime 的整文件 pin 交给 helper"
has "$TMP/source" 'cmp source-inputs/Nova-x86_64.AppImage.runtime.json' \
  "source-archive 复核 build 传来的 runtime 记录"
has "$TMP/source" 'dist/source/*.runtime.json' "源码归档 artifact 含 runtime 记录"
has "$TMP/source" '--tool-binary "appimagetool=' "source-archive 把 build 用过的 appimagetool 交给 collect.sh"
has "$TMP/source" '--apt-mode docker' \
  "source-archive 在干净容器里取源码（不受 runner 的第三方 apt 源影响）"
has "$TMP/source" '--apt-mirror http://archive.ubuntu.com/ubuntu' \
  "source-archive 固定到 allowlist 里的 apt 源"
hasnt "$TMP/source" '--appimage-offset' "source-archive 不执行 AppImage 取 offset"
has "$TMP/source" 'sha256sum -c SHA256SUMS' "source-archive 校验分卷 checksums"
has "$TMP/source" 'sha256sum -c Nova-x86_64.AppImage.sha256' "source-archive 先校验 AppImage checksum"
has "$TMP/source" 'name: Nova-x86_64-source' "source-archive 上传源码归档 artifact"
has "$TMP/source" 'dist/source/*.tar.zst.part-*' "源码归档 artifact 白名单含分卷"
has "$TMP/source" 'dist/source/SHA256SUMS' "源码归档 artifact 白名单含 SHA256SUMS"
has "$TMP/source" 'dist/source/verify.sh' "源码归档 artifact 白名单含 verify.sh"
hasnt "$TMP/source" 'dist/source/\*$' "源码归档 artifact 不是宽通配 dist/source/*"
hasnt "$TMP/source" '\.dev/' "源码归档 artifact 里没有 .dev/"

# ---- release：只挂扁平暂存（含源码归档），仍然 draft ----------------------
has "$TMP/release" 'source-archive' "release job 依赖 source-archive"
has "$TMP/release" 'name: release-staging' "release 下载扁平暂存（源码归档已装配进去）"
has "$TMP/release" 'SHA256SUMS.release' "release 逐件校验扁平暂存的 SHA256SUMS.release"
has "$TMP/release" 'sha256sum -c SHA256SUMS.release' "release 只做数据式 checksum 校验"
hasnt "$TMP/release" 'name: Nova-x86_64-source' "release 不再重复下载源码归档"
hasnt "$TMP/release" 'dist/source/' "release 不再直接读 dist/source"
hasnt "$TMP/release" '--run-verify' "release 不执行附件里的 verify.sh"
has "$TMP/release" 'release-gate.json' "release 复核 gate 报告"
has "$TMP/release" '--draft' "release 仍然是草稿（不自动发布）"
hasnt "$TMP/release" 'target/\*' "release 附件里没有 target/ 通配"
hasnt "$TMP/release" '\.dev/\*' "release 附件里没有 .dev/ 通配"

# ---- 不执行未核验 AppImage 取 offset --------------------------------------
if grep -qF -- '--appimage-offset' "$ROOT/packaging/appimage/build.sh"; then
  fail "build.sh 仍用 --appimage-offset 取 runtime（会执行未核验产物）"
else
  ok "build.sh 不用 --appimage-offset"
fi
if grep -qF -- '--appimage-offset' "$WF"; then
  fail "release.yml 仍用 --appimage-offset 取 runtime"
else
  ok "release.yml 不用 --appimage-offset"
fi

# ---- 全局：不缓存 target/ -------------------------------------------------
if grep -qE 'uses:[[:space:]]*(Swatinem/rust-cache|actions/cache)' "$WF"; then
  fail "release.yml 出现了缓存 action（target/ 里的 key 会外泄）"
else
  ok "release.yml 没有缓存 target/ 的 action"
fi

if [[ $FAILURES -ne 0 ]]; then
  printf '%d 项失败\n' "$FAILURES" >&2
  exit 1
fi
printf '全部通过\n'
