#!/usr/bin/env bash
# collect.http_request 的 GitHub API token 作用域红/绿（不联网）。
set -euo pipefail
PYTHONDONTWRITEBYTECODE=1 python3 "$(dirname "$0")/github_api_token.py"
