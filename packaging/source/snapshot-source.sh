#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 从 git 提交导出 Nova 自身源码快照。
#
# 只使用 `git archive <commit>`：未跟踪文件、`.git/`、`target/`、`.dev/` 都不会进去。
# 这不是“复制工作目录”，所以本地环境里的凭证、构建缓存、临时文件没有机会混入。
#
# 用法：
#   snapshot-source.sh --repo <仓库> --commit <rev> --out <目录> [--require-clean]

set -euo pipefail

repo=""
commit="HEAD"
out=""
require_clean=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --repo) repo="$2"; shift 2 ;;
    --commit) commit="$2"; shift 2 ;;
    --out) out="$2"; shift 2 ;;
    --require-clean) require_clean=1; shift ;;
    -h|--help) sed -n '2,20p' "$0"; exit 0 ;;
    *) printf 'xx snapshot：未知参数 %s\n' "$1" >&2; exit 2 ;;
  esac
done

[[ -n "$repo" && -n "$out" ]] || { printf 'xx snapshot：需要 --repo 与 --out\n' >&2; exit 2; }
[[ -d "$repo/.git" || -f "$repo/.git" ]] || { printf 'xx snapshot：%s 不是 git 仓库\n' "$repo" >&2; exit 1; }

repo=$(cd -- "$repo" && pwd)
commit=$(git -C "$repo" rev-parse --verify "$commit^{commit}") ||
  { printf 'xx snapshot：解析不了提交 %s\n' "$commit" >&2; exit 1; }

if [[ "$require_clean" == "1" ]]; then
  dirty=$(git -C "$repo" status --porcelain --untracked-files=no)
  if [[ -n "$dirty" ]]; then
    printf 'xx snapshot：工作区有未提交的跟踪文件改动，拒绝导出（先提交）：\n%s\n' "$dirty" >&2
    exit 1
  fi
fi

if [[ -e "$out" && -n "$(find "$out" -mindepth 1 -maxdepth 1 -print -quit 2>/dev/null)" ]]; then
  printf 'xx snapshot：输出目录非空：%s\n' "$out" >&2
  exit 1
fi
mkdir -p "$out"

git -C "$repo" archive --format=tar "$commit" | tar -x -C "$out"
printf '%s\n' "$commit" >"$out/GIT-COMMIT.txt"

# git archive 不会带 .git；这里再确认没有把本地忽略目录带进来。
for bad in .git target .dev; do
  if [[ -e "$out/$bad" ]]; then
    printf 'xx snapshot：快照里出现 %s\n' "$bad" >&2
    exit 1
  fi
done

count=$(find "$out" -type f | wc -l)
printf '==> snapshot：%s（%s 个文件）\n' "$commit" "$count" >&2
