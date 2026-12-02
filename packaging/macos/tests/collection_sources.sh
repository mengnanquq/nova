#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# 收集段回归（macOS 打包）。
#
# 真实事故：run 46933681168 里 Windows 侧 `install: cannot stat 'tmdb-logo.NOTICE'`
# 把 windows-build 打红——文件其实在 `crates/nova-ui/ui/assets/`，脚本却按 cwd 去仓库
# 根目录找；macOS build.sh 是同一写法，必红。两条防线：
#   1. 静态：build.sh 里每一个 `install -m <mode> <src>` 的源都必须写成 `$VAR…`，
#      不许出现裸相对路径（裸路径 = 拿 cwd 猜，换个工作目录就散架）；
#   2. 运行：把组装段整段抠出来，用桩文件在**故意不是仓库根**的 cwd 下真跑一遍，
#      每个 install 源要么是桩、要么是仓库里的真文件——缺一个立刻红。
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
cd "$ROOT"

BUILD="packaging/macos/build.sh"
fail=0
note() { printf '  - %s\n' "$1"; }

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

echo "== 1) 静态：install 源必须是 \$VAR 形式 =="
if ! python3 - "$BUILD" <<'PY'
import re
import pathlib
import sys

text = pathlib.Path(sys.argv[1]).read_text(encoding="utf-8")
joined, buf = [], ""
for line in text.splitlines():
    if line.endswith("\\"):
        buf += line[:-1] + " "
        continue
    joined.append(buf + line)
    buf = ""
if buf:
    joined.append(buf)

bad = []
seen = 0
for line in joined:
    m = re.match(r"\s*install\s+-m\s+\S+\s+(\S+)", line)
    if not m:
        continue
    seen += 1
    src = m.group(1).strip("\"'")
    if not src.startswith("$"):
        bad.append((src, line.strip()))
if seen == 0:
    print("红：一条 install 都没解析到——测试本身失效了")
    sys.exit(1)
for src, line in bad:
    print(f"红：install 源是裸相对路径 {src!r}（靠 cwd 猜）：{line}")
sys.exit(1 if bad else 0)
PY
then
    fail=1
else
    note "install 源都是 \$VAR 形式（没有靠 cwd 猜的裸路径）"
fi

echo "== 2) ROOT 必须由 BASH_SOURCE 推出来（绝对路径，不猜 cwd） =="
if ! grep -qF 'ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"' "$BUILD"; then
    echo "红：build.sh 里没有 ROOT=\"\$(cd \"\$(dirname \"\${BASH_SOURCE[0]}\")/../..\" && pwd)\""
    fail=1
else
    note "ROOT 由 BASH_SOURCE 推出"
fi

echo "== 3) 运行：桩 + 非仓库根 cwd 下真跑组装段 =="
BLOCK="$(awk '/^echo "== 组装 Nova.app/{f=1} /^FRAMEWORK_COUNT=0/{f=0} f' "$BUILD")"
if [ -z "$BLOCK" ] || ! printf '%s\n' "$BLOCK" | grep -q 'install -m'; then
    echo "红：没抠到组装段（脚本结构变了？把标记改了要同步改这个测试）"
    fail=1
else
    mkdir -p "$TMP/target/aarch64-apple-darwin/release" "$TMP/work"
    printf 'FAKE-BINARY\n' >"$TMP/target/aarch64-apple-darwin/release/nova-desktop"
    {
        printf 'set -euo pipefail\n'
        printf 'ROOT=%q\n' "$ROOT"
        printf 'WORK=%q\n' "$TMP/work"
        printf 'ARCH=%q\n' "arm64"
        printf 'RUST_TARGET=%q\n' "aarch64-apple-darwin"
        printf 'TARGET_DIR=%q\n' "$TMP/target"
        printf '%s\n' "$BLOCK"
    } >"$TMP/driver.sh"
    # cwd 故意不放仓库根：任何「拿 cwd 找源文件」的写法都会在这里红。
    if (cd "$TMP" && bash "$TMP/driver.sh" >"$TMP/out" 2>&1); then
        note "组装段在非仓库根 cwd 下跑通"
    else
        echo "红：组装段跑不通（cwd=${TMP}）："
        tail -n 15 "$TMP/out"
        fail=1
    fi
    for f in Contents/MacOS/nova-desktop Contents/Resources/LICENSE \
        Contents/Resources/tmdb-logo.NOTICE Contents/Resources/tmdb-logo.svg; do
        if [ ! -f "$TMP/work/Nova.app/$f" ]; then
            echo "红：Nova.app 里缺 $f"
            fail=1
        fi
    done
    [ "$fail" -eq 0 ] && note "Nova.app 四个文件齐全（含 tmdb-logo.NOTICE/svg）"
fi

if [ "$fail" -eq 0 ]; then
    echo "OK 组装段：install 源可解析、不依赖 cwd、产物齐全"
else
    echo "xx  组装段源路径回归失败"
    exit 1
fi
