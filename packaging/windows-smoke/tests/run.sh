#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# Windows 桌面验收的单测（纯 Python 标准库，无窗口、无二进制、不联网）。
# 红/绿都在这层：窗口选择、像素统计、相位判定、证据负例、隔离 / 脱敏、
# 共享夹具契约。
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$here/.."
if [ "${1:-}" = "--" ]; then
  shift
fi
exec python3 -m unittest discover -s tests -t . -v "$@"
