#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 回归：release.yml 的**发布侧**门禁。
#   - 真实 key 的 job（build / build-pkg / native-candidate）全部 needs env-probe，
#     且分支 dry-run 进不去；env-guard 只读实时核验 environment 元数据（无 attestation）；
#   - native-candidate 是正式 builtin 构建（不是无密钥候选）；验收/播放 job 不碰 key；
#   - native-accept 对解包后的产物跑 windows-smoke / native-smoke，只收 JSON 报告；
#   - native-source 用 --require-proven（Windows 缺口必须真实拒绝，不得加开关跳过）；
#   - asset-gate 装配扁平目录、逐件 sha256、草稿门禁（实际运行报告 + 绑定）；
#   - release 有 contents:write 却不 checkout、不执行附件代码，只做数据式校验；
#   - 只有 release job 有 contents: write（build 侧不拿写权限、不缓存 target/）。
#
# 不做完整 YAML 解析（CI 不保证有 PyYAML）：按顶层 job 缩进切块做文本断言。

set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd -- "$SCRIPT_DIR/../../.." && pwd)
WF="$ROOT/.github/workflows/release.yml"

FAILURES=0
fail() { printf 'FAIL: %s\n' "$*" >&2; FAILURES=$((FAILURES + 1)); }
ok() { printf 'ok   %s\n' "$*"; }

[[ -f "$WF" ]] || { printf 'FAIL: 缺 %s\n' "$WF" >&2; exit 1; }

TMP=$(mktemp -d "${TMPDIR:-/tmp}/nova-release-gate.XXXXXX")
trap 'rm -rf "$TMP"' EXIT

job_block() {
  local name="$1"
  awk -v start="  ${name}:" '
    $0 == start {inside=1; print; next}
    inside && /^  [a-z][a-z0-9-]*:[[:space:]]*$/ {exit}
    inside {print}
  ' "$WF"
}

for job in preflight env-guard env-probe key-scope-audit build build-pkg native-candidate \
           native-accept native-source appimage-accept asset-gate release; do
  job_block "$job" >"$TMP/$job"
  [[ -s "$TMP/$job" ]] && ok "存在 job $job" || fail "缺 job $job"
done

has() {
  if grep -qF -- "$2" "$1"; then ok "$3"; else fail "${3}（缺 ${2}）"; fi
}
hasnt() {
  if grep -qE -- "$2" "$1"; then fail "${3}（意外命中 ${2}）"; else ok "$3"; fi
}
hasnt_code() { # 忽略注释行，只看会执行的文本
  if grep -vE '^[[:space:]]*#' -- "$1" | grep -qE -- "$2"; then
    fail "${3}（意外命中 ${2}）"
  else
    ok "$3"
  fi
}

# ---- 真实 key 的前提：environment 实时只读核验 ----------------------------
hasnt "$TMP/env-guard" 'environment:' "env-guard 自己不挂 environment"
hasnt "$TMP/env-guard" 'secrets\.' "env-guard 不引用 secrets"
has "$TMP/env-guard" 'release_assets.py env-probe' "env-guard 实时核验 environment 元数据"
has "$TMP/env-guard" 'actions/checkout@' "env-guard 先 checkout（env-probe 是仓库脚本，run 47159289289）"
has "$TMP/env-guard" 'persist-credentials: false' "env-guard 的 checkout 不留凭据"
has "$TMP/env-guard" 'TMDB key' "env-guard 核验的是 TMDB key environment"
hasnt "$TMP/env-guard" 'attestation' "env-guard 不再读自报 attestation JSON"
hasnt "$TMP/env-guard" 'administration' "env-guard 不申请 administration 权限"
hasnt "$TMP/env-guard" 'permissions: write' "env-guard 不拿写权限"
has "$TMP/env-guard" "github.ref == 'refs/heads/master'" "env-guard 只在 master 上跑"
has "$TMP/env-guard" "startsWith(github.ref_name, 'v')" "env-guard 只在 v* tag 上跑"
has "$TMP/env-guard" 'env -u GH_TOKEN' "env-guard 不把 token 交给核验步骤"
has "$TMP/env-guard" '-u GITHUB_TOKEN' "env-guard 同时去掉 GITHUB_TOKEN"
has "$TMP/env-guard" 'Record anonymous probe result' "env-guard 如实记录匿名探针结果"

has "$TMP/key-scope-audit" 'name: key scope audit (blocking)' "key-scope-audit 是阻塞 job"
has "$TMP/key-scope-audit" 'audit_key_scope.py' "key-scope-audit 调静态审计脚本"
has "$TMP/key-scope-audit" '--strict' "key-scope-audit 用 --strict"
hasnt "$TMP/key-scope-audit" 'continue-on-error' "key-scope-audit 不再 continue-on-error"
hasnt "$TMP/key-scope-audit" 'environment:' "key-scope-audit 不挂 environment"
hasnt "$TMP/key-scope-audit" 'secrets\.' "key-scope-audit 不接触 secret"
hasnt "$TMP/key-scope-audit" 'build\.sh' "key-scope-audit 不执行 build.sh"

has "$TMP/env-probe" "needs.env-guard.result != 'skipped'" "env-probe 在分支 dry-run 上跳过（不判红）"
has "$TMP/env-probe" 'needs.env-guard.result' "env-probe 要求 env-guard 绿"
hasnt "$TMP/env-probe" 'secrets\.' "env-probe 不引用 secrets"

# ---- 真实 key 的 job 必须等 env-probe ------------------------------------
for job in build build-pkg native-candidate; do
  has "$TMP/$job" 'needs: [preflight, env-probe, key-scope-audit]' "$job 在真实 key 之前等 env-probe + key 审计"
  has "$TMP/$job" "needs.env-probe.result == 'success'" "$job 只在 env-probe 通过后运行"
  has "$TMP/$job" "needs.key-scope-audit.result == 'success'" "$job 只在 key 作用域审计通过后运行"
  has "$TMP/$job" 'environment: TMDB key' "$job 挂受保护的 environment"
done

# ---- native-candidate 是正式 builtin 构建 ---------------------------------
has "$TMP/native-candidate" '--key-mode builtin' "native-candidate 用 --key-mode builtin（正式包）"
hasnt "$TMP/native-candidate" '--key-mode env' "native-candidate 不再是无密钥候选"
has "$TMP/native-candidate" 'dist/commit.txt' "native-candidate 写同一个 commit 标记"
has "$TMP/native-candidate" 'dist/key-marker.txt' "native-candidate 交出 key marker（不伪造）"
has "$TMP/native-candidate" 'windows-2025' "native-candidate 有 Windows x64 runner"
has "$TMP/native-candidate" 'python-version: "3.14"' "native-candidate 的 Windows 固定 Python 3.14（fetch.py 读 .pkg.tar.zst）"
has "$TMP/native-candidate" 'import compression.zstd' "native-candidate 断言 python3 能解 zstd"
has "$TMP/native-candidate" 'command -v gpg' "native-candidate 先确认 gpg 可用（验签不可跳过）"
has "$TMP/native-candidate" 'macos-15' "native-candidate 有 macOS arm64 runner"

# step env 里的 NOVA_TMDB_KEY 是导出的：内联 run 必须在首个外部命令前 unset。
# build 有 Check + Verify 两处；build-pkg / native-candidate 各有 Check 一处。
for job in build build-pkg native-candidate; do
  has "$TMP/$job" 'unset NOVA_TMDB_KEY' "$job 的内联 key 步骤先摘掉导出的环境变量"
done
for pair in build:2 build-pkg:1 native-candidate:1; do
  job="${pair%%:*}" want="${pair##*:}"
  got=$(grep -cF 'unset NOVA_TMDB_KEY' "$TMP/$job" || true)
  if [ "$got" -ge "$want" ]; then
    ok "$job 有 $got 处 unset（至少 $want 处）"
  else
    fail "$job 只有 $got 处 unset（至少 $want 处）"
  fi
done
if awk '
  /- name: Verify key in AppImage/ {f=1}
  !f || /^[[:space:]]*#/ {next}
  /unset NOVA_TMDB_KEY/ {u=NR}
  /grep -qF/ {g=NR; exit}
  END {exit !(u && g && u < g)}
' "$WF"; then
  ok "Verify key 在 grep 前 unset（grep 环境无 key）"
else
  fail "Verify key 没有在 grep 前 unset"
fi

hasnt "$TMP/native-accept" 'environment:' "native-accept 不挂 environment"
hasnt "$TMP/native-accept" 'secrets\.' "native-accept 不引用 secrets"
has "$TMP/native-accept" 'windows/accept.sh --dist dist --require-playback-smoke' "native-accept Windows 经 accept.sh 第 9 步跑 windows-smoke"
has "$TMP/native-accept" 'macos/accept.sh --dist dist --arch arm64 --require-playback-smoke' "native-accept macOS 经 accept.sh 第 9 步跑 native-smoke"
has "$TMP/native-accept" '--smoke-report' "native-accept 把 harness 报告写到按最终包命名的路径"
has "$TMP/native-accept" 'mesa-shim.sh fetch' "Windows 取 pin 过的 Mesa 软件 GL"
has "$TMP/native-accept" '--gl-shim' "Windows 软件 GL 只注入 accept.sh 运行副本"
hasnt "$TMP/native-accept" '--no-gui' "native-accept 不再跳过 GUI"
has "$TMP/native-accept" 'tar -xzf' "macOS 先解包最终 tar.gz 再验"
has "$TMP/native-accept" '7z x' "Windows 先解包最终 zip 再验"
has "$TMP/native-accept" 'sha256sum -c' "native-accept 先校验最终包 sha256"
has "$TMP/native-accept" '.windows-smoke.json' "Windows 报告按 .windows-smoke.json 留档"
has "$TMP/native-accept" '.native-smoke.json' "macOS 报告按 .native-smoke.json 留档"
hasnt "$TMP/native-accept" '^ *path:.*accept\.log' "native-accept 不传 accept.log"

# ---- 原生源码归档：--require-proven 是硬门 --------------------------------
hasnt "$TMP/native-source" 'environment:' "native-source 不挂 environment"
hasnt "$TMP/native-source" 'secrets\.' "native-source 不引用 secrets"
has "$TMP/native-source" '--require-proven' "native-source 用 --require-proven"
hasnt_code "$TMP/native-source" 'tar -t[a-z]* -? *\| *head' "native-source 不用 tar -t | head（SIGPIPE 让 pipefail 判红，run 47143810393）"
has "$TMP/native-source" '--commit "$GITHUB_SHA"' "native-source 绑定同一个 commit"
has "$TMP/native-source" 'Nova-native-source' "native-source 上传自己的 artifact"
has "$TMP/native-source" 'PROVENANCE.json' "native-source 交出 PROVENANCE 供门禁核对"
hasnt "$TMP/native-source" 'allow-dirty' "native-source 不接受脏工作区"

# ---- AppImage 最终产物验收（播放证据来自解包后的 AppRun） ------------------
hasnt "$TMP/appimage-accept" 'environment:' "appimage-accept 不挂 environment"
hasnt "$TMP/appimage-accept" 'secrets\.' "appimage-accept 不引用 secrets"
has "$TMP/appimage-accept" 'accept-appimage.sh appimage' "appimage-accept 验下载的 AppImage"
has "$TMP/appimage-accept" '--runtime "$PWD/source-inputs/type2-runtime-x86_64"' "appimage-accept 按 pin 复核 runtime 前缀"
has "$TMP/appimage-accept" 'name: Nova-source-inputs' "appimage-accept 先下载 raw type2 runtime"
has "$TMP/appimage-accept" 'Nova-x86_64.AppImage.native-smoke.json' "AppImage 报告按最终包名留档"
has "$TMP/appimage-accept" 'Nova-x86_64.AppImage.accept.json' "AppImage 交出 accept 绑定（hashes.json）"
has "$TMP/appimage-accept" '--key-kind real' "appimage-accept 标注真实 key 产物"
hasnt_code "$TMP/appimage-accept" '^[[:space:]]+--require-key([[:space:]]|$)' "appimage-accept 不读取当前 job 的 key"
hasnt "$TMP/appimage-accept" '^ *path:.*accept-report\.txt' "appimage-accept 不传控制台报告"
hasnt "$TMP/appimage-accept" '^ *path:.*accept-console\.txt' "appimage-accept 不传控制台摘要"
hasnt "$TMP/appimage-accept" '^ *path:.*environment\.txt' "appimage-accept 不传环境摘要"
hasnt "$TMP/appimage-accept" '\*\.tsv' "appimage-accept 不传 ABI 表"

# ---- 扁平装配 + 草稿门禁 --------------------------------------------------
hasnt "$TMP/asset-gate" 'environment:' "asset-gate 不挂 environment"
hasnt "$TMP/asset-gate" 'secrets\.' "asset-gate 不引用 secrets"
has "$TMP/asset-gate" 'release_assets.py assemble' "asset-gate 装配扁平目录"
has "$TMP/asset-gate" 'release_assets.py verify' "asset-gate 逐件校验"
has "$TMP/asset-gate" '--run-verify' "asset-gate 实跑重命名后的 verify.sh"
has "$TMP/asset-gate" 'release_assets.py gate' "asset-gate 跑草稿门禁"
has "$TMP/asset-gate" '--evidence evidence' "asset-gate 用播放证据目录"
has "$TMP/asset-gate" 'playback-evidence-' "asset-gate 下载各平台播放证据"
has "$TMP/asset-gate" 'appimage-accept' "asset-gate 依赖 AppImage 验收（播放证据）"
has "$TMP/asset-gate" 'release-staging' "asset-gate 产出扁平暂存 artifact"
hasnt "$TMP/asset-gate" 'target/\*' "asset-gate artifact 里没有 target/ 通配"
hasnt "$TMP/asset-gate" '\.dev/' "asset-gate artifact 里没有 .dev/"

# ---- release：只挂扁平暂存目录、不覆盖已公开 Release ----------------------
has "$TMP/release" 'asset-gate' "release 依赖 asset-gate"
has "$TMP/release" 'env-probe' "release 依赖 env-probe（environment 核验）"
has "$TMP/release" 'key-scope-audit' "release 依赖 key 作用域审计"
hasnt "$TMP/release" 'env-protection' "release 不再依赖自报 attestation"
hasnt "$TMP/release" 'actions/checkout' "release 不 checkout（不执行附件代码）"
has "$TMP/release" 'sha256sum -c SHA256SUMS.release' "release 只做数据式 checksum 校验"
hasnt "$TMP/release" '--run-verify' "release 不实跑附件里的 verify.sh"
hasnt "$TMP/release" 'release-staging/verify-release.sh' "release 不执行暂存目录里的脚本"
has "$TMP/release" 'name: release-staging' "release 下载扁平暂存目录"
has "$TMP/release" 'release-staging/*' "release 附件只来自扁平暂存目录"
has "$TMP/release" 'gh release view' "release 先查同名 Release"
has "$TMP/release" '--draft' "release 仍然只建草稿"
has "$TMP/release" '--verify-tag' "release 不移动 tag"
hasnt "$TMP/release" '--clobber' "release 不用 --clobber 覆盖附件"
hasnt "$TMP/release" 'gh release upload' "release 不追加/替换附件"
hasnt "$TMP/release" 'target/\*' "release 附件里没有 target/ 通配"
hasnt "$TMP/release" '\.dev/' "release 附件里没有 .dev/"
hasnt "$TMP/release" 'secrets\.' "release 不接触 secret"

# ---- 写权限只在 release job ----------------------------------------------
if awk '
  /^jobs:/ {in_jobs=1; next}
  in_jobs && /^  [a-z][a-z0-9-]*:[[:space:]]*$/ {job=$0; sub(/^  /, "", job); sub(/:.*/, "", job)}
  in_jobs && /contents: write/ {print job}
' "$WF" | grep -vx 'release' | grep -q .; then
  fail "除 release 以外的 job 拿到了 contents: write"
else
  ok "只有 release job 有 contents: write"
fi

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
