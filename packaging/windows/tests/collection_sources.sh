#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# 收集段回归（Windows 打包）。
#
# 真实事故：run 46933681168 里 `install: cannot stat 'tmdb-logo.NOTICE'` 把
# windows-build 打红了——文件其实在 `crates/nova-ui/ui/assets/`，脚本却按 cwd 去仓库
# 根目录找。两条防线：
#   1. 静态：build.sh 里每一个 `install -m <mode> <src>` 的源都必须写成 `$VAR…`，
#      不许出现裸相对路径（裸路径 = 拿 cwd 猜，换个工作目录就散架）；
#   2. 运行：把收集段整段抠出来，用桩文件在**故意不是仓库根**的 cwd 下真跑一遍，
#      每个 install 源要么是桩、要么是仓库里的真文件——缺一个立刻红。
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
cd "$ROOT"

BUILD="packaging/windows/build.sh"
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
# 行尾反斜杠续行先接起来，否则 `install … \` 会被当成只有两个参数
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

echo "== 2b) 已是 \$ROOT 绝对路径的变量不许再拼 \$PWD =="
# run 47001095052：LINK_SMOKE_C 改成 $ROOT/… 后，cygpath 仍写 "$PWD/$LINK_SMOKE_C"，
# 得到 D:\a\nova\nova\d\a\nova\nova\packaging\…，C1083 打不开源文件。
if grep -nE '\$PWD/\$\{?[A-Za-z_]' "$BUILD"; then
    echo "红：build.sh 把 \$PWD 拼在变量前面（变量已是绝对路径时会路径翻倍）"
    fail=1
else
    note "没有 \$PWD/\$VAR 拼接"
fi

echo "== 3) 运行：桩 + 非仓库根 cwd 下真跑收集段 =="
BLOCK="$(awk '/^echo "== 收集产物/{f=1} /^echo "== 依赖闭包/{f=0} f' "$BUILD")"
if [ -z "$BLOCK" ] || ! printf '%s\n' "$BLOCK" | grep -q 'install -m'; then
    echo "红：没抠到收集段（脚本结构变了？把标记改了要同步改这个测试）"
    fail=1
else
    # 夹具：一个 exe + 供应商 runtime/（扁平闭包）+ 第三方许可与清单。
    mkdir -p "$TMP/fake" "$TMP/work" "$TMP/provider/runtime" \
        "$TMP/third-party/licenses/msys2/mingw-w64-ucrt-x86_64-fake-1.0.0-1/fake"
    printf 'FAKE-EXE\n' >"$TMP/fake/nova-desktop.exe"
    printf 'FAKE-LIBMPV-DLL\n' >"$TMP/provider/runtime/libmpv-2.dll"
    printf 'FAKE-LIBFOO-DLL\n' >"$TMP/provider/runtime/libfoo-1.dll"
    printf 'FAKE-MIT\n' >"$TMP/third-party/licenses/msys2/mingw-w64-ucrt-x86_64-fake-1.0.0-1/fake/LICENSE"
    printf '# 第三方清单（夹具）\n' >"$TMP/third-party/THIRD-PARTY.md"
    {
        printf 'set -euo pipefail\n'
        printf 'ROOT=%q\n' "$ROOT"
        printf 'WORK=%q\n' "$TMP/work"
        printf 'EXE=%q\n' "$TMP/fake/nova-desktop.exe"
        printf 'PROVIDER_OUT=%q\n' "$TMP/provider"
        printf 'THIRD_PARTY=%q\n' "$TMP/third-party"
        printf '%s\n' "$BLOCK"
    } >"$TMP/driver.sh"
    # cwd 故意不放仓库根：任何「拿 cwd 找源文件」的写法都会在这里红。
    if (cd "$TMP" && bash "$TMP/driver.sh" >"$TMP/out" 2>&1); then
        note "收集段在非仓库根 cwd 下跑通"
    else
        echo "红：收集段跑不通（cwd=${TMP}）："
        tail -n 15 "$TMP/out"
        fail=1
    fi
    for f in nova-desktop.exe libmpv-2.dll libfoo-1.dll LICENSE THIRD-PARTY.md \
        tmdb-logo.NOTICE tmdb-logo.svg SHA256SUMS; do
        if [ ! -f "$TMP/work/stage/$f" ]; then
            echo "红：stage 里缺 $f"
            fail=1
        fi
    done
    if [ -f "$TMP/work/stage/licenses/msys2/mingw-w64-ucrt-x86_64-fake-1.0.0-1/fake/LICENSE" ]; then
        note "licenses/msys2 随包落盘"
    else
        echo "红：stage 里缺 licenses/msys2/<pkg>/…"
        fail=1
    fi
    # 包内 SHA256SUMS 必须真的能自校（含 licenses/ 里的每个文件）。
    if (cd "$TMP/work/stage" && sha256sum -c SHA256SUMS >/dev/null 2>&1); then
        note "stage 的 SHA256SUMS 自校通过（含 licenses/）"
    else
        echo "红：stage 的 SHA256SUMS 自校不过"
        fail=1
    fi
    [ "$fail" -eq 0 ] && note "stage 文件齐全（DLL 平铺 + 许可 + tmdb-logo.NOTICE/svg）"
fi

if [ "$fail" -eq 0 ]; then
    echo "OK 收集段：install 源可解析、不依赖 cwd、产物齐全"
else
    echo "xx  收集段源路径回归失败"
    exit 1
fi
