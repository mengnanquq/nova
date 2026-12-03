#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# Nova Windows 桌面验收入口（只转发到 Python，不需要构建、不联网、不装依赖）。
#
#   packaging/windows-smoke/windows-smoke.sh capability [--binary PATH]
#   packaging/windows-smoke/windows-smoke.sh run --binary PATH [--report FILE] [--work-dir DIR]
#   packaging/windows-smoke/windows-smoke.sh selftest [-v]
#
# 退出码：0 通过 / 1 证据不通过 / 2 环境能力不足（blocked） / 3 装配错误。
# 非 Windows 上 run / capability 固定 blocked(2)，不会假装通过。
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
command="${1:-}"
[ "$#" -gt 0 ] && shift

case "$command" in
  run|capability)
    exec python3 "$here/driver/windows_smoke.py" "$command" "$@"
    ;;
  selftest)
    exec "$here/tests/run.sh" "$@"
    ;;
  ""|-h|--help|help)
    sed -n '2,12p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
    exit 64
    ;;
  *)
    echo "未知子命令：${command}（用 --help 看用法）" >&2
    exit 64
    ;;
esac
