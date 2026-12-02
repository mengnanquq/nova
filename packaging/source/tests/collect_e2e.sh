#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 端到端回归（docker + 网络 + cargo）：collect.sh 必须从一份真实清单产出可分卷、
# 可独立校验的源码归档，且不含 canary/构建目录。
#
# 用 libmpv2（noble）做唯一捆绑库样本，Rust 侧用 itoa（本机 registry 缓存）：
#   - docker 里安装 libmpv2 精确版本、取 mpv 源码/补丁/copyright/公共许可证；
#   - cargo-source 用 Cargo.lock 校验 vendor；
#   - collect_index 对账每个库都有源码；
#   - pack-archive 分卷，verify.sh 重组校验后解包；
#   - canary 与 .dev/target 不得进入归档。
set -euo pipefail
# shellcheck source=common.sh
. "$(dirname -- "${BASH_SOURCE[0]}")/common.sh"

COLLECT="$SRC_DIR/collect.sh"
[[ -f "$COLLECT" ]] || { printf 'FAIL: 缺 %s\n' "$COLLECT" >&2; exit 1; }
command -v docker >/dev/null 2>&1 || { printf 'SKIP: 没有 docker\n'; exit 0; }
command -v cargo >/dev/null 2>&1 || { printf 'SKIP: 没有 cargo\n'; exit 0; }

CID="nova-source-test-e2e-$$"
cleanup_container() { docker rm -f "$CID" >/dev/null 2>&1 || true; }
trap 'cleanup_container; cleanup' EXIT

# 真实 noble 的 libmpv2 当前版本（不要写死，noble-updates 会升级）。
ver=$(timeout 180 docker run --rm --name "$CID" ubuntu:24.04 bash -ec '
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq >/dev/null
  apt-cache policy libmpv2 | awk "/Candidate:/{print \$2; exit}"
')
[[ -n "$ver" && "$ver" != "(none)" ]] || { printf 'FAIL: 查不到 noble libmpv2 版本\n' >&2; exit 1; }
printf 'libmpv2 candidate=%s\n' "$ver" >&2

repo="$TMP/repo"
mkdir -p "$repo/src"
cat >"$repo/Cargo.toml" <<'EOF'
[package]
name = "collect-fixture"
version = "0.0.1"
edition = "2021"

[dependencies]
itoa = "=1.0.19"
EOF
printf 'fn main() { let mut b = itoa::Buffer::new(); println!("{}", b.format(1)); }\n' >"$repo/src/main.rs"
printf 'fixture license\n' >"$repo/LICENSE"
(cd "$repo" && cargo generate-lockfile --offline >/dev/null)
git -C "$repo" init -q
git -C "$repo" config user.name test
git -C "$repo" config user.email test@example.invalid
git -C "$repo" add -A
git -C "$repo" commit -qm fixture

zeros=$(printf '0%.0s' {1..64})
printf 'libmpv.so.2\t%s\tlibmpv2\t%s\n' "$zeros" "$ver" >"$TMP/manifest.tsv"

out="$TMP/out"
work_parent="$TMP/work-parent"
mkdir -p "$work_parent"
printf 'keep-work-parent\n' >"$work_parent/SENTINEL"
printf 'keep-out-parent\n' >"$TMP/OUT-SENTINEL"
if ! expect_success "collect e2e" env NOVA_SOURCE_CANARY=CANARY-E2E \
  "$COLLECT" --repo "$repo" --manifest "$TMP/manifest.tsv" --version 0.0.1 \
  --out "$out" --work "$work_parent" --apt-mode docker --no-tools \
  --allow-missing-runtime --cargo-home "$HOME/.cargo" --volume-size 1M; then
  printf 'FAIL: collect.sh 失败\n' >&2
else
  [[ -f "$work_parent/SENTINEL" ]] && ok "成功后 work 父目录哨兵保留" || fail "work 父目录被删"
  [[ -f "$TMP/OUT-SENTINEL" ]] && ok "成功后 out 父目录哨兵保留" || fail "out 父目录被删"
  if find "$work_parent" -mindepth 1 -maxdepth 1 -name 'work.*' -print -quit | grep -q .; then
    fail "成功路径遗留私有 work.*"
  else
    ok "成功路径清理自己的 work.*"
  fi
  [[ -f "$out/Nova-0.0.1-source.tar.zst.sha256" ]] && ok "有整包 sha256" || fail "缺整包 sha256"
  n=$(find "$out" -name '*.part-??' | wc -l)
  [[ "$n" -ge 2 ]] && ok "分卷 $n 个" || fail "分卷数不足：$n"
  [[ -x "$out/verify.sh" ]] && ok "有 verify.sh" || fail "缺 verify.sh"

  mkdir -p "$TMP/verify" "$TMP/extract"
  cp -a "$out/." "$TMP/verify/"
  if expect_success "verify e2e" bash "$TMP/verify/verify.sh" --dest "$TMP/extract"; then
    root="$TMP/extract/Nova-0.0.1-source"
    [[ -d "$root/nova" && -d "$root/apt" && -d "$root/cargo/vendor" ]] \
      && ok "归档包含 nova/apt/cargo" || fail "归档布局缺目录"
    if grep -R -q 'CANARY-E2E' "$root"; then fail "canary 进了归档"; else ok "归档里没有 canary"; fi
    [[ ! -e "$root/nova/.git" && ! -e "$root/nova/target" ]] \
      && ok "没有 .git/target" || fail "归档里混入 .git 或 target"
    if find "$root/apt" -name series -size +0c -print -quit | grep -q .; then
      ok "mpv 补丁已归档"
    else
      fail "没有 patches/series"
    fi
    if find "$root/licenses/common" -type f -exec grep -l 'GNU GENERAL PUBLIC LICENSE' {} + | grep -q .; then
      ok "公共许可证正文已归档"
    else
      fail "缺公共许可证正文"
    fi
    if python3 - "$root/sources.json" <<'PY'
import json, sys
d = json.load(open(sys.argv[1], encoding="utf-8"))
assert len(d["libraries"]) == 1, d["libraries"]
assert len(d["apt_sources"]) >= 1, d["apt_sources"]
assert len(d["rust_crates"]) >= 1, d["rust_crates"]
assert d["libraries"][0]["source"] == "mpv", d["libraries"][0]
PY
    then
      ok "sources.json 对账一致"
    else
      fail "sources.json 内容不对"
    fi
  fi
fi

finish
