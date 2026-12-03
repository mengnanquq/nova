#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 真实 appimagetool + 真实 raw type2 runtime + 极小合成 AppDir 的回归。
#
# 不编译 Nova、不读 target/release、不需要 NOVA_TMDB_KEY；只验证 runtime_prefix.py
# 对真实上游产物的判断：
#   1) 两个不同 payload 都能通过；digest 不同但前缀除 .digest_md5 外逐字相同；
#   2) 改动 .upd_info / .sha256_sig 各 1 字节必须红（签名/更新保留段不许变）；
#   3) 伪造 .digest_md5 必须红；
#   4) 完整 AppImage sha256 记录与实际文件一致。
#
# 对工具和 raw runtime 都先核对 tools.lock 中的独立 SHA-256。可用 NOVA_TEST_CACHE 指定
# 下载缓存；CI 无网络时设 NOVA_SKIP_NETWORK_TESTS=1 跳过。
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd -- "$SCRIPT_DIR/../../.." && pwd)
HELPER="$ROOT/packaging/appimage/runtime_prefix.py"
AT_PIN="$(awk -F '\t' '$1 == "appimagetool" {print $5; exit}' "$ROOT/packaging/source/tools.lock")"

FAILURES=0
fail() { printf 'FAIL: %s\n' "$*" >&2; FAILURES=$((FAILURES + 1)); }
ok() { printf 'ok   %s\n' "$*"; }
skip() { printf 'skip %s\n' "$*"; }

if [[ "${NOVA_SKIP_NETWORK_TESTS:-0}" == "1" ]]; then
  skip "NOVA_SKIP_NETWORK_TESTS=1：跳过真实 appimagetool 回归"
  exit 0
fi
for cmd in curl python3 sha256sum stat cmp grep awk; do
  command -v "$cmd" >/dev/null 2>&1 || { printf 'FAIL: 缺 %s\n' "$cmd" >&2; exit 1; }
done
[[ -f "$HELPER" ]] || { printf 'FAIL: 缺 %s\n' "$HELPER" >&2; exit 1; }
[[ -n "$AT_PIN" ]] || { printf 'FAIL: tools.lock 缺 appimagetool pin\n' >&2; exit 1; }
command -v file >/dev/null 2>&1 || { printf 'FAIL: 缺 file（appimagetool 自检需要）\n' >&2; exit 1; }

TMP=$(mktemp -d "${TMPDIR:-/tmp}/nova-runtime-prefix-real.XXXXXX")
trap 'rm -rf "$TMP"' EXIT
CACHE="${NOVA_TEST_CACHE:-$TMP/cache}"
mkdir -p "$CACHE"

AT_IMG="$CACHE/appimagetool-x86_64.AppImage"
RT="$CACHE/type2-runtime-x86_64"
if [[ ! -f "$AT_IMG" ]]; then
  curl -fL --retry 3 --connect-timeout 20 --max-time 180 -o "$AT_IMG.part" \
    https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage ||
    { fail "下载 appimagetool 失败"; exit 1; }
  mv "$AT_IMG.part" "$AT_IMG"
fi
got_at="$(sha256sum "$AT_IMG" | awk '{print $1}')"
if [[ "$got_at" != "$AT_PIN" ]]; then
  fail "appimagetool sha256 与 tools.lock 不一致（pin ${AT_PIN}，实际 ${got_at}）"
  exit 1
fi
ok "appimagetool sha256 与 tools.lock 一致"

if [[ ! -f "$RT" ]]; then
  curl -fL --retry 3 --connect-timeout 20 --max-time 180 -o "$RT.part" \
    https://github.com/AppImage/type2-runtime/releases/download/continuous/runtime-x86_64 ||
    { fail "下载 type2 runtime 失败"; exit 1; }
  mv "$RT.part" "$RT"
fi
RT_SHA="$(sha256sum "$RT" | awk '{print $1}')"
rt_pin="$(awk -F '\t' '$1 == "type2-runtime" {print $5; exit}' "$ROOT/packaging/source/tools.lock")"
if [[ "$RT_SHA" != "$rt_pin" ]]; then
  fail "runtime sha256 与 tools.lock 不一致（pin ${rt_pin}，实际 ${RT_SHA}）"
  exit 1
fi
ok "raw runtime：$RT_SHA"

chmod +x "$AT_IMG"
rm -rf "$TMP/at"
mkdir -p "$TMP/at"
( cd "$TMP/at" && "$AT_IMG" --appimage-extract >/dev/null )
AT_RUN="$TMP/at/squashfs-root/AppRun"
[[ -x "$AT_RUN" ]] || { fail "appimagetool 解包失败"; exit 1; }

python3 "$HELPER" inspect --runtime "$RT" --runtime-sha256 "$RT_SHA" >"$TMP/inspect.json" ||
  { fail "helper 不接受 raw runtime"; exit 1; }
DIGEST_OFF="$(
  python3 - "$TMP/inspect.json" <<'PY'
import json, sys
print(json.load(open(sys.argv[1], encoding="utf-8"))["digest_md5"]["offset"])
PY
)"
ok "raw runtime 的 .digest_md5 在 offset ${DIGEST_OFF}（16 字节，全零）"

make_appdir() { # $1=目录 $2=payload
  local dir="$1" payload="$2"
  mkdir -p "$dir"
  cat >"$dir/AppRun" <<'EOF'
#!/bin/sh
printf 'synthetic appdir\n'
EOF
  chmod +x "$dir/AppRun"
  cat >"$dir/tiny.desktop" <<'EOF'
[Desktop Entry]
Name=Tiny
Exec=tiny
Icon=tiny
Type=Application
Categories=Utility;
EOF
  printf '%s\n' \
    'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAusB9Y9Z1ZkAAAAASUVORK5CYII=' |
    base64 -d >"$dir/tiny.png"
  ln -sf tiny.png "$dir/.DirIcon"
  printf '%s\n' "$payload" >"$dir/payload.txt"
}

build_one() { # $1=AppDir $2=输出
  local dir="$1" out="$2"
  rm -f "$out"
  (
    # 本机测试也守 2 核 / 4 GiB 上限；mksquashfs 自己仍按 online CPU 报线程数，
    # 但 affinity 会把它限制在 0,1 两个 CPU 上。
    ulimit -v 4194304 || true
    if command -v taskset >/dev/null 2>&1; then
      taskset -c 0,1 env ARCH=x86_64 APPIMAGE_EXTRACT_AND_RUN=1 \
        "$AT_RUN" --no-appstream --comp zstd --runtime-file "$RT" "$dir" "$out"
    else
      env ARCH=x86_64 APPIMAGE_EXTRACT_AND_RUN=1 \
        "$AT_RUN" --no-appstream --comp zstd --runtime-file "$RT" "$dir" "$out"
    fi
  ) >"$TMP/build.log" 2>&1 || {
    fail "appimagetool 构建失败：$(tail -20 "$TMP/build.log")"
    return 1
  }
}

make_appdir "$TMP/AppDir-one" "payload-one"
make_appdir "$TMP/AppDir-two" "payload-two-different-and-longer"
build_one "$TMP/AppDir-one" "$TMP/one.AppImage" || exit 1
build_one "$TMP/AppDir-two" "$TMP/two.AppImage" || exit 1
ok "真实 appimagetool 已生成两个不同 payload 的 AppImage"

python3 "$HELPER" verify --runtime "$RT" --runtime-sha256 "$RT_SHA" \
  --appimage "$TMP/one.AppImage" --record "$TMP/one.runtime.json" ||
  { fail "payload one 的前缀核验失败"; exit 1; }
python3 "$HELPER" verify --runtime "$RT" --runtime-sha256 "$RT_SHA" \
  --appimage "$TMP/two.AppImage" --record "$TMP/two.runtime.json" ||
  { fail "payload two 的前缀核验失败"; exit 1; }
ok "两个不同 payload 都通过；前缀除 digest 外逐字相同"

digest_one="$(python3 - "$TMP/one.runtime.json" <<'PY'
import json, sys
print(json.load(open(sys.argv[1], encoding="utf-8"))["digest_md5"]["shipped_hex"])
PY
)"
digest_two="$(python3 - "$TMP/two.runtime.json" <<'PY'
import json, sys
print(json.load(open(sys.argv[1], encoding="utf-8"))["digest_md5"]["shipped_hex"])
PY
)"
if [[ "$digest_one" != "$digest_two" ]]; then
  ok "不同 payload 的 .digest_md5 不同（$digest_one vs ${digest_two}）"
else
  fail "不同 payload 的 .digest_md5 竟然相同"
fi
for n in one two; do
  rec="$TMP/$n.runtime.json"
  img="$TMP/$n.AppImage"
  read -r rec_sha rec_prefix < <(python3 - "$rec" <<'PY'
import json, sys
r = json.load(open(sys.argv[1], encoding="utf-8"))
print(r["appimage_sha256"], r["shipped_prefix_sha256"])
PY
)
  actual_sha="$(sha256sum "$img" | awk '{print $1}')"
  prefix_sha="$(head -c "$(stat -c %s "$RT")" "$img" | sha256sum | awk '{print $1}')"
  [[ "$rec_sha" == "$actual_sha" ]] && ok "${n}：完整 AppImage sha256 记录一致" ||
    fail "${n}：完整 AppImage sha256 记录不一致"
  [[ "$rec_prefix" == "$prefix_sha" ]] && ok "${n}：shipped-prefix hash 记录一致" ||
    fail "${n}：shipped-prefix hash 记录不一致"
done

tamper_outside() { # $1=源 $2=偏移 $3=标签
  local src="$1" off="$2" label="$3"
  cp "$src" "$TMP/tamper.AppImage"
  python3 - "$TMP/tamper.AppImage" "$off" <<'PY'
import sys
path, off = sys.argv[1], int(sys.argv[2])
b = bytearray(open(path, "rb").read())
b[off] ^= 0x01
open(path, "wb").write(b)
PY
  if python3 "$HELPER" verify --runtime "$RT" --appimage "$TMP/tamper.AppImage" \
      >"$TMP/tamper.out" 2>&1; then
    fail "$label 改动后仍然通过"
  elif grep -qE 'digest_md5 之外|保留段被改动' "$TMP/tamper.out"; then
    ok "$label 改动 1 字节被拒绝"
  else
    fail "$label 改动后的报错不明显：$(tail -3 "$TMP/tamper.out")"
  fi
}
tamper_outside "$TMP/one.AppImage" $((DIGEST_OFF + 16)) ".upd_info"
tamper_outside "$TMP/one.AppImage" $((DIGEST_OFF + 1040)) ".sha256_sig"

cp "$TMP/one.AppImage" "$TMP/forge.AppImage"
python3 - "$TMP/forge.AppImage" "$DIGEST_OFF" <<'PY'
import sys
path, off = sys.argv[1], int(sys.argv[2])
b = bytearray(open(path, "rb").read())
b[off] ^= 0x01
open(path, "wb").write(b)
PY
if python3 "$HELPER" verify --runtime "$RT" --appimage "$TMP/forge.AppImage" \
    >"$TMP/forge.out" 2>&1; then
  fail "伪造 digest 仍然通过"
elif grep -q 'digest_md5 校验失败' "$TMP/forge.out"; then
  ok "伪造 .digest_md5 被拒绝"
else
  fail "伪造 digest 的报错不明显：$(tail -3 "$TMP/forge.out")"
fi

# raw runtime 的 digest 段必须为零；非零不能被当成“可信原始 runtime”。
cp "$RT" "$TMP/raw-nonzero"
python3 - "$TMP/raw-nonzero" "$DIGEST_OFF" <<'PY'
import sys
path, off = sys.argv[1], int(sys.argv[2])
b = bytearray(open(path, "rb").read())
b[off] = 0x41
open(path, "wb").write(b)
PY
if python3 "$HELPER" inspect --runtime "$TMP/raw-nonzero" >"$TMP/raw-nonzero.out" 2>&1; then
  fail "raw runtime 的 .digest_md5 非零仍然通过"
else
  grep -q '必须全为 0' "$TMP/raw-nonzero.out" && ok "raw runtime 的 .digest_md5 非零被拒绝" ||
    fail "raw runtime 非零 digest 的报错不明显：$(tail -3 "$TMP/raw-nonzero.out")"
fi

if [[ $FAILURES -ne 0 ]]; then
  printf '%d 项失败\n' "$FAILURES" >&2
  exit 1
fi
printf '全部通过\n'
