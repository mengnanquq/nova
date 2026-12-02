#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 原生冒烟的单测（纯 Python 标准库，无窗口、无二进制、不联网）。
# 红/绿都在这层：证据判定、PNG 解码、夹具端点、隔离 / 脱敏、素材自检。
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$here/.."
exec python3 -m unittest discover -s tests -t . -v "$@"
