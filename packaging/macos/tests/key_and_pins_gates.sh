#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# 红/绿：证明 macOS build.sh 的门**真的会拦**，而不是"看起来会拦"。
# 全部在临时夹具上跑：不联网、不编译、不碰 dist/ 与 target/，在非 macOS 上也能跑
# （平台门会挡在解压/编译之前）。
#
# 运行：bash packaging/macos/tests/key_and_pins_gates.sh

set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../../.."

BUILD="packaging/macos/build.sh"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
FAILED=0

note_ok() { printf '绿   %s\n' "$*"; }
note_xx() {
    printf '红   %s\n' "$*" >&2
    FAILED=1
}

expect_fail() {
    local name="$1" needle="$2"
    shift 2
    local out rc
    out="$("$@" 2>&1)"
    rc=$?
    if [ "$rc" -eq 0 ]; then
        note_xx "${name}：期望非 0，实际 0"
        printf '%s\n' "$out" | tail -n 5 >&2
        return
    fi
    if ! printf '%s' "$out" | grep -qF "$needle"; then
        note_xx "${name}：退出 ${rc}，但输出里没有「${needle}」"
        printf '%s\n' "$out" | tail -n 5 >&2
        return
    fi
    note_ok "${name}（退出 ${rc}，命中「${needle}」）"
}

echo "== 1) key 门 =="
expect_fail "builtin 无 NOVA_TMDB_KEY" "NOVA_TMDB_KEY" \
    bash "$BUILD" --key-mode builtin
expect_fail "非法 --key-mode" "builtin|env|none" \
    bash "$BUILD" --key-mode 自定义

echo "== 2) 参数门 =="
expect_fail "未知参数" "usage: build.sh" bash "$BUILD" --definitely-not-a-flag
expect_fail "非法 --arch" "arm64 或 universal" bash "$BUILD" --arch riscv

echo "== 3) 非敏感标记不含 key =="
FAKE_KEY="FAKE-SECRET-VALUE-DO-NOT-LEAK-654321"
MARKER_OUT="$(NOVA_TMDB_KEY="$FAKE_KEY" bash "$BUILD" --key-mode env --print-marker 2>&1)"
if printf '%s' "$MARKER_OUT" | grep -qF "$FAKE_KEY"; then
    note_xx "--print-marker 把 key 本身打出来了：${MARKER_OUT}"
elif ! printf '%s' "$MARKER_OUT" | grep -qF "tmdb_key_mode"; then
    note_xx "--print-marker 没有 tmdb_key_mode 字段：${MARKER_OUT}"
elif ! printf '%s' "$MARKER_OUT" | grep -qF '"tmdb_key_set":true'; then
    note_xx "--print-marker 没反映 key 已注入：${MARKER_OUT}"
else
    note_ok "--print-marker 只含非敏感标记：${MARKER_OUT}"
fi
NOKEY_OUT="$(bash "$BUILD" --key-mode none --print-marker 2>&1)"
if printf '%s' "$NOKEY_OUT" | grep -qF '"tmdb_key_set":false'; then
    note_ok "--print-marker none → tmdb_key_set:false"
else
    note_xx "--print-marker none 没报 false：${NOKEY_OUT}"
fi

echo "== 4) pin 读取与形状 =="
PINS_OUT="$(bash "$BUILD" --print-pins 2>&1)"
if printf '%s' "$PINS_OUT" | grep -qE '^checksums_sha256 [0-9a-f]{64}$'; then
    note_ok "checksums_sha256 是 64 位小写十六进制"
else
    note_xx "checksums_sha256 形状不对"
fi
if printf '%s' "$PINS_OUT" | grep -qE '^asset_count 15$'; then
    note_ok "15 个框架都在 pin 里"
else
    note_xx "asset_count 不是 15：$(printf '%s' "$PINS_OUT" | grep asset_count || echo '（缺）')"
fi
if printf '%s' "$PINS_OUT" | grep -qE '^mpv_tag darwin-[0-9]{8}-mpv[0-9.]+-ff[0-9.]+-g[0-9a-f]+$'; then
    note_ok "mpv_tag 是 darwin release 标签"
else
    note_xx "mpv_tag 形状不对"
fi
if printf '%s' "$PINS_OUT" | grep -qE '^checksums_url https://github\.com/labyrinth-apps/libmpv-builds/releases/download/'; then
    note_ok "checksums_url 指向固定的上游 release"
else
    note_xx "checksums_url 不是固定的上游地址"
fi
ASSET_LINE="$(printf '%s\n' "$PINS_OUT" | grep '^asset ' | head -n1)"
if printf '%s' "$ASSET_LINE" | grep -qE '^asset libmpv-xcframeworks_darwin-[0-9]{8}-.*\.zip [0-9a-f]{64}$'; then
    note_ok "asset 行形状正常：$(printf '%s' "$ASSET_LINE" | awk '{ print $2 }')"
else
    note_xx "asset 行形状不对：${ASSET_LINE}"
fi

echo "== 5) 输出目录必须干净 =="
DIRTY="$TMP/dirty"
mkdir -p "$DIRTY"
touch "$DIRTY/leftover.zip"
expect_fail "dist 非空" "不为空" bash "$BUILD" --dist "$DIRTY"

echo "== 6) 核哈希的红/绿（本地、零网络） =="
FAKE_REPO="$TMP/fake-repo"
mkdir -p "$FAKE_REPO/packaging/macos" "$TMP/cache"
cp "$BUILD" "$FAKE_REPO/packaging/macos/build.sh"
printf 'version = "9.9.9"\n' >"$FAKE_REPO/Cargo.toml"
printf 'fake license\n' >"$FAKE_REPO/LICENSE"
FAKE_NAME="libmpv-xcframeworks_darwin-20000101-mpv0.0.0-ff0.0-gdeadbeef_macos-universal-video-default_Mpv.zip"
# 必须是**合法 zip**：在 macOS 上（Darwin）平台门会放行，脚本会真去 unzip；
# 给它一个假字节串只会死在 `unzip` 的退出码 9 上，那测的是夹具不是代码。
# 里面故意不含 Mpv.framework 的二进制，好让 macOS 停在「解压布局」那一关。
python3 - "$TMP/cache/$FAKE_NAME" <<'PYEOF'
import sys, zipfile
with zipfile.ZipFile(sys.argv[1], "w") as z:
    z.writestr("placeholder.txt", "not a real framework")
PYEOF
FAKE_ASSET_SHA256="$(sha256sum "$TMP/cache/$FAKE_NAME" | cut -d' ' -f1)"
printf '%s  %s\n' "$FAKE_ASSET_SHA256" "$FAKE_NAME" >"$TMP/cache/checksums.txt"
FAKE_CHECKSUMS_SHA256="$(sha256sum "$TMP/cache/checksums.txt" | cut -d' ' -f1)"

write_pins() {
    cat >"$FAKE_REPO/packaging/macos/pins.lock" <<EOF
mpv_version 0.0.0
mpv_ffmpeg_version 0.0
mpv_tag darwin-20000101-mpv0.0.0-ff0.0-gdeadbeef
mpv_repo labyrinth-apps/libmpv-builds
mpv_source_rev deadbeefdeadbeefdeadbeefdeadbeefdeadbeef
mpv_min_macos 13.5
mpv_flavour video-default
checksums_url https://github.com/labyrinth-apps/libmpv-builds/releases/download/darwin-20000101-mpv0.0.0-ff0.0-gdeadbeef/checksums.txt
checksums_sha256 $1
asset ${FAKE_NAME} $2
EOF
}

# 6a) 红：asset 的 sha256 与手里字节不一致 → 必须在平台门之前拦下。
write_pins "$FAKE_CHECKSUMS_SHA256" "0000000000000000000000000000000000000000000000000000000000000000"
expect_fail "asset sha256 与 pin 不符" "不是 pin 里那份字节" \
    env NOVA_MPVCACHE="$TMP/cache" bash "$FAKE_REPO/packaging/macos/build.sh" \
    --dist "$TMP/dist-red"

# 6b) 红：checksums.txt 自身与 pin 不符。
write_pins "1111111111111111111111111111111111111111111111111111111111111111" "$FAKE_ASSET_SHA256"
expect_fail "checksums.txt sha256 与 pin 不符" "checksums.txt 的 sha256" \
    env NOVA_MPVCACHE="$TMP/cache" bash "$FAKE_REPO/packaging/macos/build.sh" \
    --dist "$TMP/dist-red2"

# 6c) 绿：两道哈希都对 → 本地门必须放行，进入下一阶段。
#    下一阶段因平台而异：非 macOS 停在平台门（「只在 macOS 上跑」），macOS 会
#    真走到解压布局那一关（「没找到 Mpv.framework」）。两种都算绿，但**必须**
#    是这两者之一——既不能还卡在 pin 门，也不能停在别的地方。
write_pins "$FAKE_CHECKSUMS_SHA256" "$FAKE_ASSET_SHA256"
OUT_C="$(env NOVA_MPVCACHE="$TMP/cache" bash "$FAKE_REPO/packaging/macos/build.sh" \
    --dist "$TMP/dist-green" 2>&1)"
RC_C=$?
if [ "$RC_C" -eq 0 ]; then
    note_xx "核哈希通过后竟然一路成功（夹具不该编译出真包）"
elif printf '%s' "$OUT_C" | grep -qF "不是 pin 里那份字节"; then
    note_xx "核哈希通过却仍报「不是 pin 里那份字节」——pin 门没放行"
elif printf '%s' "$OUT_C" | grep -qF "checksums.txt 的 sha256"; then
    note_xx "核哈希通过却仍报 checksums.txt 不符——pin 门没放行"
elif printf '%s' "$OUT_C" | grep -qE "只在 macOS 上跑|没找到 Mpv.framework|需要在 arm64 机器上跑"; then
    note_ok "pin 门放行，进入下一阶段：$(printf '%s' "$OUT_C" | grep -oE '只在 macOS 上跑|没找到 Mpv.framework|需要在 arm64 机器上跑' | head -n1)"
else
    note_xx "pin 门放行后的失败点不是预期的下一阶段："
    printf '%s\n' "$OUT_C" | tail -n 5 >&2
fi

echo "== 结果 =="
if [ "$FAILED" -ne 0 ]; then
    echo "有红灯" >&2
    exit 1
fi
echo "全部绿灯"
