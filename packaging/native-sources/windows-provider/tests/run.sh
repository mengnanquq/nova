#!/bin/sh
# 全部离线：lock 不变量 + fetch.py 行为守卫 + provider 事实/缺口用例。
# 需要 gpg / git / zstd / objdump / tar；缺工具时 provider fixture 返回 77（跳过）。
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
python3 "$here/lock_invariants.py"
"$here/fetch_guards.sh"
for t in accepted_complete source_unarchived vcs_commit_mismatch status_not_accepted signature_fail gpg_import_fail console_cp1252 source_package_fallback; do
    bash "$here/$t.sh"
done
