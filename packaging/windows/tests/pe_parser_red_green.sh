#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# 红/绿：pe.py 的每个子命令都要在**已知内容**的夹具上给出已知结论。
# 夹具由 make_pe.py 现场拼（不联网、不用真实 DLL），因此期望值不依赖任何外部产物。
#
# 运行：bash packaging/windows/tests/pe_parser_red_green.sh

set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../../.."

PE="packaging/windows/pe.py"
MAKE="packaging/windows/tests/make_pe.py"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
FAILED=0

ok() { printf '绿   %s\n' "$*"; }
xx() {
    printf '红   %s\n' "$*" >&2
    FAILED=1
}

# 期望退出码是 $1，且输出（stdout+stderr）里有 $2。
expect() {
    local want_rc="$1" needle="$2" name="$3"
    shift 3
    local out rc
    out="$("$@" 2>&1)"
    rc=$?
    if [ "$rc" -ne "$want_rc" ]; then
        xx "${name}：期望退出 ${want_rc}，实际 ${rc}"
        printf '%s\n' "$out" | tail -n 5 >&2
        return
    fi
    if [ -n "$needle" ] && ! printf '%s' "$out" | grep -qF "$needle"; then
        xx "${name}：退出 ${rc}，但输出里没有「${needle}」"
        printf '%s\n' "$out" | tail -n 5 >&2
        return
    fi
    ok "${name}"
}

echo "== 夹具 =="
mkdir -p "$TMP/bundle" "$TMP/system"
python3 "$MAKE" --out "$TMP/bundle/bundle.dll" --dll sysdep.dll --export mpv_create \
    --export mpv_client_api_version
# bundle.dll 自己还要 sysdep.dll——它也必须随包，否则闭包应该红。
python3 "$MAKE" --out "$TMP/bundle/sysdep.dll" --dll kernel32.dll
python3 "$MAKE" --out "$TMP/app.exe" --dll bundle.dll --dll system-only.dll
python3 "$MAKE" --out "$TMP/wrongarch.dll" --machine arm64 --dll whatever.dll
printf 'this is not a PE file\n' >"$TMP/notpe.bin"
# system-only.dll 只有放进"系统目录"才解析得到——用来区分 bundle / system 两种语义。
printf 'placeholder\n' >"$TMP/system/system-only.dll"
# 递归到底会碰到 kernel32.dll：真实机器上它在 System32，夹具里同样放"系统目录"。
printf 'placeholder\n' >"$TMP/system/kernel32.dll"

echo "== 1) 架构 =="
expect 0 "x86_64" "x86_64 夹具报 x86_64" python3 "$PE" machine "$TMP/app.exe"
expect 0 "" "x86_64 + --expect x86_64 通过" \
    python3 "$PE" machine "$TMP/app.exe" --expect x86_64
expect 1 "期望 arm64" "架构不符必须红" \
    python3 "$PE" machine "$TMP/app.exe" --expect arm64
expect 0 "arm64" "arm64 夹具报 arm64" python3 "$PE" machine "$TMP/wrongarch.dll"

# 非 PE 文件必须给出干净的失败信息，不能甩 Python traceback。
OUT="$(python3 "$PE" machine "$TMP/notpe.bin" 2>&1)"
RC=$?
if [ "$RC" -ne 1 ]; then
    xx "非 PE 文件期望退出 1，实际 ${RC}"
elif printf '%s' "$OUT" | grep -q "Traceback"; then
    xx "非 PE 文件甩了 traceback：${OUT}"
elif ! printf '%s' "$OUT" | grep -q "不是 PE 文件"; then
    xx "非 PE 文件没有说明原因：${OUT}"
else
    ok "非 PE 文件 → 干净的 1"
fi

echo "== 2) 导入表 =="
IMPORTS="$(python3 "$PE" imports "$TMP/app.exe")"
if printf '%s' "$IMPORTS" | grep -qF "bundle.dll" \
    && printf '%s' "$IMPORTS" | grep -qF "system-only.dll"; then
    ok "导入表列出两个依赖"
else
    xx "导入表不全：${IMPORTS}"
fi

echo "== 3) 导出表与 .def =="
EXPORTS="$(python3 "$PE" exports "$TMP/bundle/bundle.dll")"
if printf '%s' "$EXPORTS" | grep -qx "mpv_create" \
    && printf '%s' "$EXPORTS" | grep -qx "mpv_client_api_version"; then
    ok "导出表列出两个符号"
else
    xx "导出表不对：${EXPORTS}"
fi
DEF="$(python3 "$PE" def "$TMP/bundle/bundle.dll")"
if printf '%s' "$DEF" | grep -qF "LIBRARY bundle.dll" \
    && printf '%s' "$DEF" | grep -qF "EXPORTS" \
    && printf '%s' "$DEF" | grep -qx "	mpv_create"; then
    ok ".def 有 LIBRARY/EXPORTS/符号"
else
    xx ".def 形状不对：${DEF}"
fi

echo "== 4) 依赖闭包的红/绿 =="
# 红：system-only.dll 不在 bundle 里、也不在系统目录里 → 必须报未解析、退出 2。
expect 2 "未解析" "缺系统依赖 → 未解析" \
    python3 "$PE" closure "$TMP/app.exe" --bundle "$TMP/bundle"
# 绿：把它放进"系统目录"（只验存在、不递归）→ 退出 0。
expect 0 "全部解析" "系统依赖齐了 → 通过" \
    python3 "$PE" closure "$TMP/app.exe" --bundle "$TMP/bundle" --system "$TMP/system"
# 递归：bundle.dll 自己还要 sysdep.dll，也必须解析得到（它在同一个 bundle 目录里）。
OUT="$(python3 "$PE" closure "$TMP/app.exe" --bundle "$TMP/bundle" --system "$TMP/system" 2>&1)"
RC=$?
if [ "$RC" -eq 0 ] && printf '%s' "$OUT" | grep -qF "bundle.dll"; then
    ok "闭包递归进了 bundle.dll"
else
    xx "闭包没有递归解析 bundle.dll（退出 ${RC}）：${OUT}"
fi
# 红：把 bundle 目录换成空目录 → app.exe 的直接依赖就断了（退出 2，不是用法错 1）。
mkdir -p "$TMP/empty-bundle"
expect 2 "未解析" "bundle 里没有 DLL → 未解析" \
    python3 "$PE" closure "$TMP/app.exe" --bundle "$TMP/empty-bundle" --system "$TMP/system"

echo "== 5) API set：只认系统加载器的回答，其它平台 fail closed =="
# run 47003508394：nova-desktop.exe / libmpv-2.dll 导入 api-ms-win-core-winrt-error-*，
# 这是加载器虚拟映射的契约名，System32 里没有同名文件。
cat >"$TMP/apiset_check.py" <<'PY'
import importlib.util
import sys

spec = importlib.util.spec_from_file_location("pe", sys.argv[1])
pe = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pe)
assert pe._is_api_set("API-MS-WIN-core-winrt-error-l1-1-0.dll")
assert pe._is_api_set("ext-ms-win-foo-l1-1-0.dll")
assert not pe._is_api_set("kernel32.dll")
assert not pe._is_api_set("api-ms.dll")
real = sys.platform
try:
    pe.sys.platform = "linux"
    assert pe._loader_resolves_api_set("api-ms-win-core-winrt-error-l1-1-0.dll") is False
    pe.sys.platform = "win32"
    assert pe._loader_resolves_api_set("kernel32.dll") is False, "非 API set 名不许走加载器"
finally:
    pe.sys.platform = real
if real == "win32":
    assert pe._loader_resolves_api_set("api-ms-win-core-synch-l1-1-0.dll") is True
    assert pe._loader_resolves_api_set("api-ms-win-nova-does-not-exist-l1-1-0.dll") is False
    print("win32 加载器实测")
else:
    print("非 Windows：只验 fail closed")
PY
if APISET_OUT="$(python3 "$TMP/apiset_check.py" "$PE" 2>&1)"; then
    ok "API set 判定：前缀精确、非 Windows 不放行（${APISET_OUT}）"
else
    xx "API set 判定不对：${APISET_OUT}"
fi

echo "== 6) stdout 是 cp1252 时不因非 ASCII 崩 =="
mkdir -p "$TMP/b-中"
cp "$TMP/bundle/"*.dll "$TMP/b-中/" 2>/dev/null || true
ENC_OUT="$(PYTHONIOENCODING=cp1252 python3 "$PE" closure "$TMP/app.exe" --bundle "$TMP/b-中" --system "$TMP/system" 2>&1)"
ENC_RC=$?
if [ "$ENC_RC" -eq 0 ] && ! printf '%s' "$ENC_OUT" | grep -q UnicodeEncodeError; then
    ok "cp1252 stdout 下闭包照常完成"
else
    xx "cp1252 stdout 下崩了（退出 ${ENC_RC}）：${ENC_OUT}"
fi

echo "== 结果 =="
if [ "$FAILED" -ne 0 ]; then
    echo "有红灯" >&2
    exit 1
fi
echo "全部绿灯"
