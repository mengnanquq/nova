#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# 红/绿：证明 build.sh 的门**真的会拦**，而不是"看起来会拦"。
# 全部在临时夹具上跑：不联网、不下载、不编译、不碰 dist/ 与 target/。
#   每个用例先说明"期望它拦下什么"，再看实际退出码与输出。
#
# 运行：bash packaging/windows/tests/key_and_pins_gates.sh

set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../../.."

BUILD="packaging/windows/build.sh"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
FAILED=0

note_ok() { printf '绿   %s\n' "$*"; }
note_xx() {
    printf '红   %s\n' "$*" >&2
    FAILED=1
}

# 期望命令失败，且输出里有指定片段。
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

# 期望命令成功，且输出里有指定片段。
expect_ok() {
    local name="$1" needle="$2"
    shift 2
    local out rc
    out="$("$@" 2>&1)"
    rc=$?
    if [ "$rc" -ne 0 ]; then
        note_xx "${name}：期望 0，实际 ${rc}"
        printf '%s\n' "$out" | tail -n 5 >&2
        return
    fi
    if [ -n "$needle" ] && ! printf '%s' "$out" | grep -qF "$needle"; then
        note_xx "${name}：退出 0，但输出里没有「${needle}」"
        printf '%s\n' "$out" | tail -n 5 >&2
        return
    fi
    note_ok "${name}"
}

echo "== 1) key 门 =="
# builtin 却没有 key：必须在动任何东西之前失败，并把变量名说出来。
expect_fail "builtin 无 NOVA_TMDB_KEY" "NOVA_TMDB_KEY" \
    bash "$BUILD" --key-mode builtin

# 非法 key-mode：参数校验必须先于一切。
expect_fail "非法 --key-mode" "builtin|env|none" \
    bash "$BUILD" --key-mode 自定义

echo "== 2) 参数门 =="
expect_fail "未知参数" "usage: build.sh" bash "$BUILD" --definitely-not-a-flag

echo "== 3) 非敏感标记不含 key =="
FAKE_KEY="FAKE-SECRET-VALUE-DO-NOT-LEAK-123456"
MARKER_OUT="$(NOVA_TMDB_KEY="$FAKE_KEY" bash "$BUILD" --key-mode env --print-marker 2>&1)"
if printf '%s' "$MARKER_OUT" | grep -qF "$FAKE_KEY"; then
    note_xx "--print-marker 把 key 本身打出来了：${MARKER_OUT}"
elif ! printf '%s' "$MARKER_OUT" | grep -qF "tmdb_key_mode"; then
    note_xx "--print-marker 没有 tmdb_key_mode 字段：${MARKER_OUT}"
elif ! printf '%s' "$MARKER_OUT" | grep -qF '"tmdb_key_set":true'; then
    note_xx "--print-marker 没有反映 key 已注入：${MARKER_OUT}"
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
if printf '%s' "$PINS_OUT" | grep -qE '^mpv_dev_sha256 [0-9a-f]{64}$'; then
    note_ok "mpv_dev_sha256 是 64 位小写十六进制"
else
    note_xx "mpv_dev_sha256 形状不对：$(printf '%s' "$PINS_OUT" | grep mpv_dev_sha256 || echo '（缺）')"
fi
if printf '%s' "$PINS_OUT" | grep -qE '^mpv_dev_url https://github\.com/zhongfly/mpv-winbuild/releases/download/'; then
    note_ok "mpv_dev_url 指向固定的上游 release"
else
    note_xx "mpv_dev_url 不是固定的上游 release 地址"
fi
if printf '%s' "$PINS_OUT" | grep -qE '^mpv_dev_sha256_txt https://github\.com/'; then
    note_ok "mpv_dev_sha256_txt 也在 pin 里"
else
    note_xx "缺 mpv_dev_sha256_txt"
fi
if printf '%s' "$PINS_OUT" | grep -qE '^mpv_version [0-9]+\.[0-9]+\.[0-9]+'; then
    note_ok "mpv_version 形状正常"
else
    note_xx "mpv_version 形状不对"
fi

echo "== 5) 输出目录必须干净 =="
DIRTY="$TMP/dirty"
mkdir -p "$DIRTY"
touch "$DIRTY/leftover.zip"
expect_fail "dist 非空" "不为空" bash "$BUILD" --dist "$DIRTY"

echo "== 6) --print-version 已去掉（版本由 accept.sh 解包后报） =="
expect_fail "--print-version 已去掉" "已去掉" \
    bash "$BUILD" --dist "$TMP/nope" --print-version

echo "== 6b) key 检查方向与 argv 红/绿 =="
# 旧实现是反的：grep 命中就拒绝分发（与「内建 key 必须在包里」相反），而且把 key
# 直接塞进 argv（进程可见）。两条都必须消失，换成 release.yml 的文件描述符写法。
if grep -qF '分发包绝不能带 key' "$BUILD"; then
    note_xx "build.sh 还留着反向要求（grep 命中就拒绝分发）"
else
    note_ok "反向要求已移除（内建 key 就该在二进制里）"
fi
if grep -qF 'grep -qF "${NOVA_TMDB_KEY}"' "$BUILD" || grep -qF 'grep -qF "${key}"' "$BUILD"; then
    note_xx "key 还是经 argv 传给 grep（进程可见）"
else
    note_ok "没有把 key 塞进 argv 的 grep"
fi
if grep -qF 'grep -qF -f <(printf' "$BUILD"; then
    note_ok "用的是文件描述符写法：grep -qF -f <(printf …)"
else
    note_xx "没找到文件描述符写法 grep -qF -f <(printf …)"
fi
# 行为：同一段写法，有 key 的文件必须命中、没有的必须不命中。
printf 'xx-key-abc123' >"$TMP/has.bin"
printf 'something else' >"$TMP/no.bin"
_probe_key='xx-key-abc123'
if grep -qF -f <(printf '%s' "$_probe_key") "$TMP/has.bin" \
    && ! grep -qF -f <(printf '%s' "$_probe_key") "$TMP/no.bin"; then
    note_ok "有 key → 命中；没 key → 不命中（方向正确）"
else
    note_xx "探测：方向不对"
fi
unset _probe_key

echo "== 7) pin 核哈希的红/绿（本地、零网络） =="
# 造一个假仓库：脚本会 cd 到自己上面两层，所以按同样布局放 Cargo.toml 与 pins.lock。
FAKE_REPO="$TMP/fake-repo"
mkdir -p "$FAKE_REPO/packaging/windows"
cp "$BUILD" "$FAKE_REPO/packaging/windows/build.sh"
cp packaging/windows/pe.py "$FAKE_REPO/packaging/windows/pe.py"
printf 'version = "9.9.9"\n' >"$FAKE_REPO/Cargo.toml"
printf 'fake license\n' >"$FAKE_REPO/LICENSE"
URL_FILE="mpv-dev-x86_64-20000101-git-deadbeef00.7z"
URL="https://github.com/zhongfly/mpv-winbuild/releases/download/2000-01-01-deadbeef00/${URL_FILE}"
# 缓存文件名 = URL 的 basename，这样脚本按名字命中本地文件，不会去下载。
printf 'this is not the pinned mpv archive\n' >"$FAKE_REPO/${URL_FILE}"
write_pins() {
    cat >"$FAKE_REPO/packaging/windows/pins.lock" <<EOF
mpv_version 0.0.0
mpv_git deadbeef00
mpv_tag 2000-01-01-deadbeef00
mpv_dev_url ${URL}
mpv_dev_sha256 $1
mpv_dev_sha256_txt https://github.com/zhongfly/mpv-winbuild/releases/download/2000-01-01-deadbeef00/sha256.txt
EOF
}

# 7a) 红：pin 的 sha256 与手里的字节不一致 → 必须在平台检查之前就拦下。
write_pins "0000000000000000000000000000000000000000000000000000000000000000"
expect_fail "sha256 与 pin 不符" "不是 pin 里那份字节" \
    env NOVA_MPVCACHE="$FAKE_REPO" bash "$FAKE_REPO/packaging/windows/build.sh" \
    --dist "$TMP/dist-red"

# 7b) 绿：pin 与字节一致时，本地这道门放行，接着撞上平台检查（本机是 Linux）。
FAKE_SHA256="$(sha256sum "$FAKE_REPO/${URL_FILE}" | cut -d' ' -f1)"
write_pins "$FAKE_SHA256"
expect_fail "本地核哈希通过后应停在平台检查" "只在 x86_64 Windows" \
    env NOVA_MPVCACHE="$FAKE_REPO" bash "$FAKE_REPO/packaging/windows/build.sh" \
    --dist "$TMP/dist-green"

echo "== 结果 =="
if [ "$FAILED" -ne 0 ]; then
    echo "有红灯" >&2
    exit 1
fi
echo "全部绿灯"
