#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 候选链自身的红/绿测试入口（不编译 Nova、不联网、不碰 dist/ 与 target/）。
#
#   bash packaging/linux-candidate/tests/run.sh
#
# 每个脚本都跑完再汇总（`set -e` 下第一个红会吞掉后面的问题）。

set -uo pipefail

TEST_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)

rc=0
for script in workflow_policy.sh accept_red_green.sh; do
  printf '\n===== %s =====\n' "$script"
  if ! bash "$TEST_DIR/$script"; then
    rc=1
  fi
done

if [[ $rc -ne 0 ]]; then
  printf '\n有测试失败\n' >&2
else
  printf '\n全部测试通过\n'
fi
exit "$rc"
