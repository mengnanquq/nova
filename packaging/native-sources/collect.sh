#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 包装 collect.py：3 核 / 6 GiB 硬限（本任务约定），并按需清理凭证变量。
# 上游脚本一律只读取/归档，不执行。

set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)

unset NOVA_TMDB_KEY GITHUB_TOKEN GH_TOKEN AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY 2>/dev/null || true

# 6 GiB 虚拟内存硬限；失败时给出提示但不假装设置成功。
if ! ulimit -v $((6 * 1024 * 1024)) 2>/dev/null; then
  printf '!! 无法设置 6GiB 内存上限（ulimit -v），继续但请自行观察内存\n' >&2
fi

# 3 核硬限；机器 cpuset 不允许 0-2 时退回不绑核（仍只用 --jobs 3 下载线程）。
TASKSET=()
if command -v taskset >/dev/null 2>&1 && taskset -c 0-2 true 2>/dev/null; then
  TASKSET=(taskset -c 0-2)
fi

export ZSTD_NBTHREADS=3
exec nice -n 10 "${TASKSET[@]}" python3 "$SCRIPT_DIR/collect.py" --jobs 3 "$@"
