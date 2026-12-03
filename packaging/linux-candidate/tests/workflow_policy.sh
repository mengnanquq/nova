#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 候选工作流的硬性口径（文本级检查；不依赖 PyYAML，lint job 里可直接跑）：
#   - 只在 push 到 release/integration 与 workflow_dispatch 触发；
#   - 固定 ubuntu-24.04（与发布 AppImage 的 glibc 基线一致）；
#   - **无密钥 / 无 environment**：不出现 `secrets.`、不挂 environment；
#   - **无缓存**：不用 actions/cache / Swatinem/rust-cache / cache: true；
#   - 构建是无密钥的公开测试占位符（32 位十六进制），且 build.sh 走
#     NOVA_REQUIRE_LICENSE_FILES=1、不接受 NOVA_SKIP_BUILD；
#   - 验收跑 packaging/linux-candidate/accept-appimage.sh appimage ... --require-key；
#   - 只上传脱敏报告/哈希：upload-artifact 的块里不出现 AppImage / dist/ / target/，
#     且必须包含 accept-report.txt、hashes.json、native-smoke.json、appimage-abi.tsv；
#   - lint job 必须跑本目录 tests/run.sh（红/绿）。

set -uo pipefail

TEST_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd -- "$TEST_DIR/../../.." && pwd)
WF="$REPO/.github/workflows/linux-candidate.yml"
PLACEHOLDER="0123456789abcdef0123456789abcdef"

FAILED=0
fail() { printf '红   %s\n' "$*" >&2; FAILED=1; }
ok() { printf '绿   %s\n' "$*"; }
need() { # $1=label $2=file
  if [[ -f "$2" ]]; then ok "存在 $1"; else fail "缺 ${1}（${2}）"; fi
}

need "workflow 文件" "$WF"
if [[ ! -f "$WF" ]]; then
  exit 1
fi

# 去掉注释（这些口径允许写在注释里），只检查真正会执行的文本。
CODE=$(mktemp)
trap 'rm -f "$CODE"' EXIT
awk '{ sub(/#.*/, ""); print }' "$WF" >"$CODE"

contains() { grep -qF -- "$2" "$CODE"; }
not_contains() { ! grep -qF -- "$2" "$CODE"; }
contains_re() { grep -qE -- "$2" "$CODE"; }
not_contains_re() { ! grep -qE -- "$2" "$CODE"; }

check_contains() { if contains "$1" "$2"; then ok "$3"; else fail "${3}（缺「${2}」）"; fi; }
check_absent() { if not_contains "$2" "$1"; then ok "$3"; else fail "${3}（出现了「${2}」）"; fi; }

check_contains "release/integration" "release/integration" "push 触发包含 release/integration"
check_contains "workflow_dispatch" "workflow_dispatch" "支持手动 dispatch"
check_contains "runs-on-2404" "runs-on: ubuntu-24.04" "固定 ubuntu-24.04"
check_contains "placeholder" "\"$PLACEHOLDER\"" "使用公开测试占位符（非真实凭据）"
check_contains "license-strict" 'NOVA_REQUIRE_LICENSE_FILES: "1"' "发布口径逐库许可（缺失即失败）"
check_contains "accept-appimage" "packaging/linux-candidate/accept-appimage.sh appimage" \
  "验收入口是 accept-appimage.sh appimage"
check_contains "require-key" "--require-key" "验收核对内置 key（不回显）"
check_contains "key-kind" "--key-kind public-placeholder" "报告标注公开占位符"
check_contains "tests" "packaging/linux-candidate/tests/run.sh" "lint 跑本目录红/绿测试"
check_contains "weston" "weston" "安装 weston（headless Wayland）"
check_contains "libmpv-dev" "libmpv-dev" "安装构建/宿主 libmpv 依赖"
check_contains "binutils" "binutils" "安装 readelf/nm（ABI 门禁）"
check_contains "mesa" "libgl1-mesa-dri" "安装 Mesa 软件渲染（llvmpipe）"

check_absent "no-secrets" "secrets." "不引用任何 secrets"
if grep -qE '^[[:space:]]*environment:' "$CODE"; then
  fail "挂了受保护 environment（候选链必须无密钥）"
else
  ok "不挂 environment"
fi
if grep -qE 'uses:.*(actions/cache|Swatinem/rust-cache)' "$CODE"; then
  fail "使用了缓存 action（候选链要求无缓存）"
else
  ok "没有使用缓存 action"
fi
check_absent "no-cache-true" "cache: true" "没有 cache: true"
check_absent "no-skip-build" "NOVA_SKIP_BUILD" "不接受复用/跳过编译"
check_absent "no-reuse" "NOVA_SKIP_BUILD=1" "不接受复用/跳过编译"

# 占位符必须是 build.rs 认可的 32 位十六进制（build.rs：32 位 ASCII hexdigit 或 eyJ 开头）。
if [[ "$PLACEHOLDER" =~ ^[0-9a-f]{32}$ ]]; then
  ok "占位符形状：32 位小写十六进制（满足 crates/nova-app/build.rs）"
else
  fail "占位符不是 32 位十六进制"
fi
if grep -qF "$PLACEHOLDER" "$WF"; then
  ok "workflow 里的占位符与测试常量一致"
else
  fail "workflow 里的占位符与测试常量不一致（两处会漂移）"
fi

# upload-artifact 白名单：按 `\n      - ` 切 step，找出 upload-artifact 的块。
if python3 - "$WF" <<'PY'
import pathlib
import sys

text = pathlib.Path(sys.argv[1]).read_text(encoding="utf-8")
steps = text.split("\n      - ")
uploads = [step for step in steps if "uses: actions/upload-artifact" in step]
if not uploads:
    print("没有 upload-artifact 步骤")
    raise SystemExit(1)
joined = "\n".join(uploads)
for forbidden in ("AppImage", "dist/", "target/"):
    if forbidden in joined:
        print(f"upload-artifact 块里出现了 {forbidden!r}")
        raise SystemExit(1)
for required in ("accept-report.txt", "hashes.json", "appimage-abi.tsv",
                 "native-smoke.json", "runtime-prefix.json", "environment.txt"):
    if required not in joined:
        print(f"upload-artifact 白名单里缺 {required}")
        raise SystemExit(1)
# 不发布模拟包：整份 workflow 不出现发布动作。
for forbidden in ("gh release", "softprops/action-gh-release", "upload-release-asset"):
    if forbidden in text:
        print(f"workflow 里出现了发布动作：{forbidden}")
        raise SystemExit(1)
PY
then
  ok "upload-artifact 只包含脱敏报告/哈希（无 AppImage/dist/target、无发布动作）"
else
  fail "upload-artifact 白名单或“不发布”策略不满足"
fi

# YAML 至少能被解析（有 PyYAML 或 ruby 时；两者都没有则跳过并提示）。
if python3 -c 'import yaml' 2>/dev/null; then
  if python3 -c 'import yaml,sys; yaml.safe_load(open(sys.argv[1],encoding="utf-8")); print("yaml ok")' "$WF" >/dev/null; then
    ok "workflow YAML 可解析（PyYAML）"
  else
    fail "workflow YAML 解析失败（PyYAML）"
  fi
elif command -v ruby >/dev/null 2>&1; then
  if ruby -ryaml -e 'YAML.load_file(ARGV[0])' "$WF"; then
    ok "workflow YAML 可解析（ruby）"
  else
    fail "workflow YAML 解析失败（ruby）"
  fi
else
  printf 'skip 本机没有 PyYAML / ruby，跳过 YAML 解析\n'
fi

if [[ $FAILED -ne 0 ]]; then
  printf '有失败项\n' >&2
  exit 1
fi
printf '全部通过\n'
