#!/bin/sh
# Offline guard tests for fetch.py: no network, no package downloads.
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
fetch="$here/../fetch.py"
tmp=$(mktemp -d "${TMPDIR:-/tmp}/wp-test.XXXXXX")
trap 'rm -rf "$tmp"' EXIT INT TERM

python3 -m py_compile "$fetch"
python3 "$fetch" --help >/dev/null

# 1) 非空 --out 必须拒绝，且不改动已有内容
mkdir "$tmp/out"
echo keep >"$tmp/out/sentinel"
if python3 "$fetch" --out "$tmp/out" --packages-dir "$tmp/none" >"$tmp/log" 2>&1; then
    echo "FAIL: 非空 --out 被接受"
    exit 1
fi
grep -q "非空" "$tmp/log"
[ "$(cat "$tmp/out/sentinel")" = keep ] || { echo "FAIL: sentinel 被改"; exit 1; }
[ "$(ls -A "$tmp/out" | wc -l)" -eq 1 ] || { echo "FAIL: 非空 out 留下额外文件"; exit 1; }

# 2) 缺 gpg 时不允许跳过签名（用 PATH 隐藏 gpg）
mkdir "$tmp/bin"
for x in python3 sha256sum; do ln -s "$(command -v "$x")" "$tmp/bin/$x"; done
if PATH="$tmp/bin" python3 "$fetch" --out "$tmp/out2" --packages-dir "$tmp/none" >"$tmp/log2" 2>&1; then
    echo "FAIL: 无 gpg 仍继续"
    exit 1
fi
grep -q "需要 gpg" "$tmp/log2"
[ ! -e "$tmp/out2" ] || { echo "FAIL: 失败留下 --out"; exit 1; }

echo "OK: fetch.py guards"
