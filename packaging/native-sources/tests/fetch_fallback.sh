#!/usr/bin/env bash
# collect.Fetcher 内容寻址回退的红/绿（本地 HTTP，不联网）。
set -euo pipefail
PYTHONDONTWRITEBYTECODE=1 python3 "$(dirname "$0")/fetch_fallback.py"
