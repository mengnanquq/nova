#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# 红/绿：check-closure.sh 必须真的会拦——包里缺框架要红、dylib 的 install id 是
# 构建机绝对路径也要红；齐全时才绿。
#
# 需要 macOS（otool + clang）。在非 macOS 上明确打 `SKIP` 并退出 0，
# **那不是通过**，只是本机验不了；真正的执行在 macOS runner 的 lint job 里。
#
# 运行：bash packaging/macos/tests/closure_red_green.sh

set -uo pipefail
# 到仓库根目录：本文件在 packaging/macos/tests/，要三层 `..`。
# （之前写成两层，落在 packaging/，后面拼的 packaging/macos/check-closure.sh
#   就不存在——2026-12-02 CI 里这个测试根本没跑到，是人查出来的。）
cd "$(dirname "${BASH_SOURCE[0]}")/../../.."

if ! command -v otool >/dev/null 2>&1 || ! command -v cc >/dev/null 2>&1; then
    echo "SKIP: 缺 otool/cc（只有 macOS 有）——本机不验证，macOS runner 上会真跑"
    exit 0
fi

CLOSURE="packaging/macos/check-closure.sh"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
FAILED=0

ok() { printf '绿   %s\n' "$*"; }
xx() {
    printf '红   %s\n' "$*" >&2
    FAILED=1
}

# expect <want_rc> <needle> <name> <cmd...>
# 注意 name 和命令**分开**：早期版本把 name 和 `bash` 写反了，于是按可执行文件直接
# 调 check-closure.sh（它没有执行位，644）→ 权限拒绝，测的不是闭包逻辑。
# 这里一律显式用 `bash <script>`，不依赖文件的执行位。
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

echo "== 夹具（现场编译，不依赖任何外部产物） =="
mkdir -p "$TMP/bundle/Contents/MacOS" "$TMP/bundle/Contents/Frameworks"
cat >"$TMP/hello.c" <<'EOF'
int hello(void) { return 42; }
EOF
cat >"$TMP/main.c" <<'EOF'
int hello(void);
int main(void) { return hello() == 42 ? 0 : 1; }
EOF
# 正确的 dylib：install id 用 @rpath，依赖只有系统库。
cc -dynamiclib -o "$TMP/bundle/Contents/Frameworks/libhello.dylib" "$TMP/hello.c" \
    -install_name '@rpath/libhello.dylib' || { echo "编不出 dylib" >&2; exit 1; }
cc -o "$TMP/bundle/Contents/MacOS/app" "$TMP/main.c" \
    -L "$TMP/bundle/Contents/Frameworks" -lhello \
    -Wl,-rpath,'@executable_path/../Frameworks' || { echo "编不出 exe" >&2; exit 1; }

echo "== 1) 齐全 → 绿 =="
expect 0 "闭包完整" "齐全 → 绿" bash "$CLOSURE" --bundle "$TMP/bundle/Contents" \
    "$TMP/bundle/Contents/MacOS/app" "$TMP/bundle/Contents/Frameworks/libhello.dylib"

echo "== 2) 包里缺 dylib → 红 =="
mv "$TMP/bundle/Contents/Frameworks/libhello.dylib" "$TMP/gone.dylib"
expect 2 "未解析" "缺 dylib → 红" bash "$CLOSURE" --bundle "$TMP/bundle/Contents" \
    "$TMP/bundle/Contents/MacOS/app"
mv "$TMP/gone.dylib" "$TMP/bundle/Contents/Frameworks/libhello.dylib"

echo "== 3) install id 是绝对路径 → 红 =="
cc -dynamiclib -o "$TMP/bundle/Contents/Frameworks/libbad.dylib" "$TMP/hello.c" \
    -install_name "$TMP/bundle/Contents/Frameworks/libbad.dylib"
expect 2 "未合规" "绝对路径 id → 红" bash "$CLOSURE" --bundle "$TMP/bundle/Contents" \
    "$TMP/bundle/Contents/Frameworks/libbad.dylib"

echo "== 3b) 通用（fat）二进制：每个架构的标题行不是依赖 → 绿 =="
# run 47001095052：otool -L 对 fat 文件每个架构各输出一行不缩进的标题，
# 旧实现 tail -n +2 只跳第一行，第二个架构的标题被当成“未解析”依赖。
mkdir -p "$TMP/fat/Contents/MacOS" "$TMP/fat/Contents/Frameworks"
if cc -arch arm64 -arch x86_64 -dynamiclib -o "$TMP/fat/Contents/Frameworks/libhello.dylib" \
        "$TMP/hello.c" -install_name '@rpath/libhello.dylib' 2>/dev/null; then
    cc -arch arm64 -arch x86_64 -o "$TMP/fat/Contents/MacOS/app" "$TMP/main.c" \
        -L "$TMP/fat/Contents/Frameworks" -lhello \
        -Wl,-rpath,'@executable_path/../Frameworks' || { echo "编不出 fat exe" >&2; exit 1; }
    expect 0 "闭包完整" "fat 齐全 → 绿" bash "$CLOSURE" --bundle "$TMP/fat/Contents" \
        "$TMP/fat/Contents/MacOS/app" "$TMP/fat/Contents/Frameworks/libhello.dylib"
    mv "$TMP/fat/Contents/Frameworks/libhello.dylib" "$TMP/fat-gone.dylib"
    expect 2 "未解析" "fat 缺 dylib → 仍红" bash "$CLOSURE" --bundle "$TMP/fat/Contents" \
        "$TMP/fat/Contents/MacOS/app"
else
    xx "编不出 arm64+x86_64 fat dylib：本 runner 的 SDK 不支持双架构，fat 用例没跑"
fi

echo "== 4) 参数门 =="
expect 1 "usage:" "无参数 → 用法" bash "$CLOSURE"
expect 1 "至少要给一个 --bundle" "缺 --bundle → 红" bash "$CLOSURE" \
    "$TMP/bundle/Contents/MacOS/app"

echo "== 结果 =="
if [ "$FAILED" -ne 0 ]; then
    echo "有红灯" >&2
    exit 1
fi
echo "全部绿灯"
