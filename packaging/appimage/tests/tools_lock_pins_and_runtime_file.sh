#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 回归测试：真正打包前必须按 packaging/source/tools.lock 核对 appimagetool 与
# type2-runtime 的 sha256，并把**这一次核对过的** runtime 用 `--runtime-file` 固定
# 交给 appimagetool；旧解包缓存不得信任。全部用假数据（假工具 AppImage、合成 ELF
# runtime、假 key、假 lock），不联网、不编译、不碰 target/release，也不碰仓库的 .dev/
# 与 dist/。合成 runtime 的 .digest_md5 由 runtime_prefix.py 按上游算法填充；真实
# appimagetool 的 digest 回归在 runtime_prefix_real_appimagetool.sh。
#
# 修复前应当红：
#   - build.sh 不读 tools.lock，缓存里有什么就解包什么；
#   - 调 appimagetool 时没有 `--runtime-file`，runtime 由工具自己下载；
#   - 解包目录存在就跳过，旧 AppRun 会一直被复用。
#
# 断言：
#   1) 绿色：pin 正确 → 成功；旧解包目录里的 AppRun 被重新解包覆盖；argv 里有
#      `--runtime-file <本次 runtime>`；产物头部除 .digest_md5 外与 runtime 相同，
#      记录里的 raw/prefix/完整 AppImage sha256 都对得上；
#   2) 再次运行前把解包目录里的 AppRun 换成毒药，仍然成功（每次都重新解包）；
#   3) appimagetool pin 不匹配 → 非 0、提示 sha256/tools.lock、工具没有被执行、无产物；
#   4) type2-runtime pin 不匹配 → 非 0、工具没有被执行、无产物；
#   5) 缺 tools.lock → 非 0 且提示 tools.lock。
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd -- "$SCRIPT_DIR/../../.." && pwd)
BUILD_SH="$ROOT/packaging/appimage/build.sh"

FAKE_KEY=0123456789abcdef0123456789abcdef
OUT_NAME=Test-x86_64.AppImage

FAILURES=0
fail() { printf 'FAIL: %s\n' "$*" >&2; FAILURES=$((FAILURES + 1)); }
ok() { printf 'ok   %s\n' "$*"; }
skip() { printf 'skip %s\n' "$*"; }

if [[ ! -x "$BUILD_SH" ]]; then
  printf 'FAIL: %s 不存在或不可执行\n' "$BUILD_SH" >&2
  exit 1
fi
if [[ ! -x /bin/true ]]; then
  printf 'FAIL: 没有 /bin/true 可当假二进制\n' >&2
  exit 1
fi

TMP=$(mktemp -d "${TMPDIR:-/tmp}/nova-appimage-tools.XXXXXX")
cleanup() { rm -rf "$TMP"; }
trap cleanup EXIT

# 仓库 .dev/ 与 dist/ 的快照：本测试必须完全不碰它们（用 NOVA_* 覆盖到 $TMP）。
repo_snapshot() {
  local dir
  for dir in "$ROOT/.dev" "$ROOT/dist"; do
    if [[ -d "$dir" ]]; then
      find "$dir" -mindepth 1 -printf '%p %s\n' | LC_ALL=C sort
    else
      printf '<absent> %s\n' "$dir"
    fi
  done
}
BEFORE=$(repo_snapshot)

# ---- 假二进制（真 ELF + 假 key），走 NOVA_SKIP_BUILD=1 复用路径 ----------------
BIN="$TMP/bin/nova-desktop"
mkdir -p "$(dirname -- "$BIN")"
cp /bin/true "$BIN"
printf '%s' "$FAKE_KEY" >>"$BIN"

# ---- 合成 ELF runtime：含唯一的 16 字节 .digest_md5（初始全零） ----------------
RUNTIME="$TMP/type2-runtime-x86_64"
RUNTIME_OFFSET=8192
python3 - "$RUNTIME" "$RUNTIME_OFFSET" <<'PY'
import struct, sys
out, digest_off = sys.argv[1], int(sys.argv[2])
names = [b"", b".digest_md5", b".upd_info", b".sha256_sig", b".sig_key", b".shstrtab"]
shstr = b"\0"
name_off = {}
for name in names[1:]:
    name_off[name] = len(shstr)
    shstr += name + b"\0"
data = bytearray(20000)
shstr_off = len(data)
data += shstr
while len(data) % 8:
    data.append(0)
shoff = len(data)
ehdr = bytearray(64)
ehdr[0:16] = b"\x7fELF" + bytes([2, 1, 1, 0]) + b"\0" * 8
struct.pack_into("<HHIQQQIHHHHHH", ehdr, 16, 2, 62, 1, 0, 0, shoff, 0,
                 64, 56, 0, 64, len(names), len(names) - 1)
data[:64] = ehdr
secs = [struct.pack("<IIQQQQIIQQ", 0, 0, 0, 0, 0, 0, 0, 0, 0, 0)]
for name, off, size in (
        (b".digest_md5", digest_off, 16),
        (b".upd_info", digest_off + 16, 1024),
        (b".sha256_sig", digest_off + 1040, 1024),
        (b".sig_key", digest_off + 2064, 8192)):
    secs.append(struct.pack("<IIQQQQIIQQ", name_off[name], 1, 3, off, off, size,
                            0, 0, 1, 0))
secs.append(struct.pack("<IIQQQQIIQQ", name_off[b".shstrtab"], 3, 0, 0,
                        shstr_off, len(shstr), 0, 0, 1, 0))
assert shoff == len(data)
data += b"".join(secs)
open(out, "wb").write(data)
PY
RUNTIME_SIZE=$(stat -c %s -- "$RUNTIME")
RUNTIME_SHA=$(sha256sum -- "$RUNTIME" | awk '{print $1}')
HELPER="$ROOT/packaging/appimage/runtime_prefix.py"
[[ -f "$HELPER" ]] || { printf 'FAIL: 缺 %s\n' "$HELPER" >&2; exit 1; }

# helper 的结构校验：.digest_md5 必须唯一、恰好 16 字节。
python3 - "$RUNTIME" "$TMP/bad-size" "$TMP/bad-dup" <<'PY'
import struct, sys
src, bad_size, bad_dup = sys.argv[1:]
data = bytearray(open(src, "rb").read())
shoff = struct.unpack_from("<Q", data, 0x28)[0]
# section 1 是 .digest_md5，section 2 是 .upd_info
digest_name = data[shoff + 64:shoff + 68]
size = bytearray(data)
struct.pack_into("<Q", size, shoff + 64 + 32, 15)
open(bad_size, "wb").write(size)
dup = bytearray(data)
dup[shoff + 128:shoff + 132] = digest_name
open(bad_dup, "wb").write(dup)
PY
if python3 "$HELPER" inspect --runtime "$TMP/bad-size" >"$TMP/bad-size.out" 2>&1; then
  fail "helper 接受了 15 字节的 .digest_md5"
elif grep -q '必须是 16 字节' "$TMP/bad-size.out"; then
  ok "helper 拒绝非 16 字节的 .digest_md5"
else
  fail "非 16 字节错误不明显：$(tail -2 "$TMP/bad-size.out")"
fi
if python3 "$HELPER" inspect --runtime "$TMP/bad-dup" >"$TMP/bad-dup.out" 2>&1; then
  fail "helper 接受了重复的 .digest_md5"
elif grep -q '不唯一' "$TMP/bad-dup.out"; then
  ok "helper 拒绝重复的 .digest_md5"
else
  fail "重复 section 错误不明显：$(tail -2 "$TMP/bad-dup.out")"
fi

# ---- 假 appimagetool：`--appimage-extract` 解出一个会记录 argv 的 AppRun --------
TOOL_IMG="$TMP/appimagetool-x86_64.AppImage"
cat >"$TOOL_IMG" <<'FAKE_TOOL'
#!/bin/sh
set -e
if [ "$1" = "--appimage-extract" ]; then
  mkdir -p squashfs-root
  cat >squashfs-root/AppRun <<'FAKE_APPRUN'
#!/bin/sh
set -e
if [ -n "${FAKE_ARGS_FILE:-}" ]; then
  printf '%s\n' "$@" >"$FAKE_ARGS_FILE"
fi
rt=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--runtime-file" ]; then rt="$a"; fi
  prev="$a"
done
if [ -z "$rt" ] || [ ! -f "$rt" ]; then
  echo "fake appimagetool: 缺 --runtime-file 或文件不存在：$rt" >&2
  exit 3
fi
eval "out=\${$#}"
cat "$rt" >"$out"
printf 'FAKE-PAYLOAD\n' >>"$out"
digest="$(python3 "$FAKE_HELPER" digest --appimage "$out")"
python3 - "$out" "$FAKE_RUNTIME_OFFSET" "$digest" <<'PATCH'
import sys
path, off, digest = sys.argv[1], int(sys.argv[2]), sys.argv[3]
b = bytearray(open(path, "rb").read())
b[off:off + 16] = bytes.fromhex(digest)
open(path, "wb").write(b)
PATCH
chmod 0755 "$out"
FAKE_APPRUN
  chmod 0755 squashfs-root/AppRun
  exit 0
fi
echo "fake appimagetool: 未预期的参数：$*" >&2
exit 1
FAKE_TOOL
chmod 0755 "$TOOL_IMG"
TOOL_SHA=$(sha256sum -- "$TOOL_IMG" | awk '{print $1}')

COMMIT=$(printf 'a%.0s' {1..40})
write_lock() { # $1=appimagetool sha  $2=type2-runtime sha
  local file="$TMP/tools.lock"
  {
    printf '# name\tkind\tsource\tref\tbinary_sha256\tnote\n'
    printf 'appimagetool\tgit\thttps://github.com/AppImage/appimagetool.git\t%s\t%s\t测试用假工具\n' "$COMMIT" "$1"
    printf 'type2-runtime\tgit\thttps://github.com/AppImage/type2-runtime.git\t%s\t%s\t测试用假 runtime\n' "$COMMIT" "$2"
  } >"$file"
  printf '%s' "$file"
}

ARGS_FILE="$TMP/args.txt"
run_build() { # $1=lock 路径  $2=日志标签
  local lock="$1" tag="$2"
  rm -f "$ARGS_FILE"
  ( cd "$ROOT" && env \
      NOVA_SKIP_BUILD=1 NOVA_BIN="$BIN" NOVA_TMDB_KEY="$FAKE_KEY" \
      NOVA_OUT_NAME="$OUT_NAME" \
      NOVA_TOOLS_LOCK="$lock" \
      NOVA_APPIMAGETOOL_APPIMAGE="$TOOL_IMG" \
      NOVA_RUNTIME_FILE="$RUNTIME" \
      NOVA_WORK_DIR="$TMP/work" NOVA_CACHE_DIR="$TMP/cache" NOVA_DIST_DIR="$TMP/dist" \
      NOVA_PKG_TOOL=none \
      FAKE_ARGS_FILE="$ARGS_FILE" FAKE_RUNTIME_OFFSET="$RUNTIME_OFFSET" \
      FAKE_HELPER="$HELPER" FAKE_STALE_MARKER="${FAKE_STALE_MARKER:-}" \
      NOVA_SKIP_FINAL_PACKAGE_VERIFY=1 \
      "$BUILD_SH" ) >"$TMP/out-$tag" 2>&1
}

assert_no_output() { # $1=标签
  if [[ -e "$TMP/dist/$OUT_NAME" ]]; then
    fail "${1}：pin 不匹配却产出了 $OUT_NAME"
  else
    ok "${1}：没有留下产物"
  fi
}

# ---- 1) 绿色：pin 正确，且旧解包缓存里有毒 --------------------------------
GOOD_LOCK=$(write_lock "$TOOL_SHA" "$RUNTIME_SHA")
mkdir -p "$TMP/cache/appimagetool-x86_64/squashfs-root"
cat >"$TMP/cache/appimagetool-x86_64/squashfs-root/AppRun" <<'STALE'
#!/bin/sh
: >"${FAKE_STALE_MARKER:?}"
exit 99
STALE
chmod 0755 "$TMP/cache/appimagetool-x86_64/squashfs-root/AppRun"
STALE_MARKER="$TMP/stale-used"
rm -f "$STALE_MARKER"

status=0
FAKE_STALE_MARKER="$STALE_MARKER" run_build "$GOOD_LOCK" good || status=$?
if [[ $status -ne 0 ]]; then
  fail "pin 正确时 build.sh 应当成功（实际 ${status}）：$(cat "$TMP/out-good" 2>/dev/null)"
else
  ok "pin 正确时 build.sh 成功"
fi
if [[ -e "$STALE_MARKER" ]]; then
  fail "旧解包目录里的 AppRun 被复用了"
else
  ok "没有信任旧解包缓存（每次都重新解包）"
fi
if grep -qx -- '--runtime-file' "$ARGS_FILE" 2>/dev/null &&
   grep -qxF -- "$RUNTIME" "$ARGS_FILE" 2>/dev/null; then
  ok "appimagetool 收到固定的 --runtime-file $RUNTIME"
else
  fail "appimagetool 的 argv 里没有 --runtime-file 或 runtime 路径不对：$(cat "$ARGS_FILE" 2>/dev/null)"
fi
RECORD="$TMP/dist/$OUT_NAME.runtime.json"
if [[ -f "$TMP/dist/$OUT_NAME" && -f "$RECORD" ]]; then
  read -r rec_runtime_sha rec_prefix_sha rec_app_sha < <(python3 - "$RECORD" <<'PY'
import json, sys
r = json.load(open(sys.argv[1], encoding="utf-8"))
print(r["runtime_sha256"], r["shipped_prefix_sha256"], r["appimage_sha256"])
PY
)
  if [[ "$rec_runtime_sha" == "$RUNTIME_SHA" ]]; then
    ok "记录里的 raw runtime sha256 等于本次 pin"
  else
    fail "记录里的 raw runtime sha256 不对（$rec_runtime_sha != ${RUNTIME_SHA}）"
  fi
  shipped=$(head -c "$RUNTIME_SIZE" -- "$TMP/dist/$OUT_NAME" | sha256sum | awk '{print $1}')
  if [[ "$shipped" == "$rec_prefix_sha" ]]; then
    ok "记录的 shipped-prefix hash 与产物头部一致"
  else
    fail "shipped-prefix hash 不一致（期望 ${rec_prefix_sha}，实际 ${shipped}）"
  fi
  actual_app_sha=$(sha256sum -- "$TMP/dist/$OUT_NAME" | awk '{print $1}')
  if [[ "$rec_app_sha" == "$actual_app_sha" ]]; then
    ok "记录里的完整 AppImage sha256 与实际一致"
  else
    fail "完整 AppImage sha256 不一致（期望 ${rec_app_sha}，实际 ${actual_app_sha}）"
  fi
  if [[ "$(tail -c 13 -- "$TMP/dist/$OUT_NAME")" == "FAKE-PAYLOAD" ]]; then
    ok "产物包含 appimagetool 写出的 payload"
  else
    fail "产物没有 fake appimagetool 的 payload"
  fi
else
  fail "成功路径没有产物或 runtime 记录"
fi

# ---- 2) 再跑一次：把解包目录里的 AppRun 换成毒药，仍必须成功 ---------------
cat >"$TMP/cache/appimagetool-x86_64/squashfs-root/AppRun" <<'STALE'
#!/bin/sh
: >"${FAKE_STALE_MARKER:?}"
exit 99
STALE
chmod 0755 "$TMP/cache/appimagetool-x86_64/squashfs-root/AppRun"
rm -f "$STALE_MARKER"
status=0
FAKE_STALE_MARKER="$STALE_MARKER" run_build "$GOOD_LOCK" good2 || status=$?
if [[ $status -eq 0 && ! -e "$STALE_MARKER" ]]; then
  ok "第二次运行仍重新解包，未复用毒药 AppRun"
else
  fail "第二次运行复用了旧解包目录（status=${status}）"
fi

# ---- 3) appimagetool pin 不匹配 -------------------------------------------
BAD_TOOL_LOCK=$(write_lock "$(printf '0%.0s' {1..64})" "$RUNTIME_SHA")
rm -f "$TMP/dist/$OUT_NAME"
status=0
run_build "$BAD_TOOL_LOCK" badtool || status=$?
[[ $status -ne 0 ]] || fail "appimagetool pin 不匹配时仍成功"
if grep -qi 'sha256' "$TMP/out-badtool" && grep -q 'tools.lock' "$TMP/out-badtool"; then
  ok "appimagetool pin 不匹配时提示 sha256/tools.lock"
else
  fail "appimagetool pin 不匹配的错误信息不明显：$(cat "$TMP/out-badtool" 2>/dev/null)"
fi
if [[ -e "$ARGS_FILE" ]]; then
  fail "appimagetool pin 不匹配却执行了工具"
else
  ok "appimagetool pin 不匹配时没有执行工具"
fi
assert_no_output "appimagetool pin 不匹配"

# ---- 4) type2-runtime pin 不匹配 ------------------------------------------
BAD_RT_LOCK=$(write_lock "$TOOL_SHA" "$(printf '1%.0s' {1..64})")
ARGS_FILE="$TMP/args.txt"
rm -f "$TMP/dist/$OUT_NAME" "$ARGS_FILE"
status=0
run_build "$BAD_RT_LOCK" badrt || status=$?
[[ $status -ne 0 ]] || fail "type2-runtime pin 不匹配时仍成功"
if grep -q 'type2-runtime' "$TMP/out-badrt" && grep -qi 'sha256' "$TMP/out-badrt"; then
  ok "type2-runtime pin 不匹配时提示 runtime/sha256"
else
  fail "type2-runtime pin 不匹配的错误信息不明显：$(cat "$TMP/out-badrt" 2>/dev/null)"
fi
if [[ -e "$ARGS_FILE" ]]; then
  fail "type2-runtime pin 不匹配却执行了 appimagetool"
else
  ok "type2-runtime pin 不匹配时没有执行 appimagetool"
fi
assert_no_output "type2-runtime pin 不匹配"

# ---- 5) 缺 tools.lock ------------------------------------------------------
status=0
run_build "$TMP/no-such-tools.lock" nolock || status=$?
[[ $status -ne 0 ]] || fail "缺 tools.lock 时仍成功"
if grep -q 'tools.lock' "$TMP/out-nolock"; then
  ok "缺 tools.lock 时提示 tools.lock"
else
  fail "缺 tools.lock 的错误信息不明显：$(cat "$TMP/out-nolock" 2>/dev/null)"
fi

# ---- 全程不碰仓库的 .dev/ 与 dist/ ----------------------------------------
AFTER=$(repo_snapshot)
if [[ "$BEFORE" == "$AFTER" ]]; then
  ok "仓库 .dev/ 与 dist/ 没有变化"
else
  fail "测试改动了仓库 .dev/ 或 dist/"
fi

if [[ $FAILURES -ne 0 ]]; then
  printf '%d 项失败\n' "$FAILURES" >&2
  exit 1
fi
printf '全部通过\n'
