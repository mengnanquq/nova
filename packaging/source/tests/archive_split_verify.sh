#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 回归：源码归档必须分卷 + 每卷 sha256 + 提供可独立运行的 verify.sh。
#
# 要求：
#   - 单卷超过阈值时切成多个 part，SHA256SUMS 覆盖每一卷，整包 hash 另存；
#   - verify.sh 在没有原目录的情况下，用 cat 分卷重组、校验整包 hash、解包；
#   - 任意一卷被篡改或缺失，verify.sh 必须非 0。
#
# 修复前没有分卷/校验：大源码包只能整包上传，传输损坏无法定位到具体卷。
set -euo pipefail
# shellcheck source=common.sh
. "$(dirname -- "${BASH_SOURCE[0]}")/common.sh"

PACK="$SRC_DIR/pack-archive.sh"
[[ -f "$PACK" ]] || { printf 'FAIL: 缺 %s\n' "$PACK" >&2; exit 1; }

src="$TMP/src"
mkdir -p "$src/apt/foo-1.0" "$src/licenses/common"
head -c 3500000 /dev/urandom >"$src/apt/foo-1.0/foo_1.0.orig.tar.xz"
printf 'GPL-3 text\n' >"$src/licenses/common/GPL-3"
printf '{"format":1}\n' >"$src/sources.json"
# 源码包内合法的相对符号链接（如 glibc patches/series.hurd-amd64）应保留并记录。
ln -s foo_1.0.orig.tar.xz "$src/apt/foo-1.0/series-link"

if expect_success "打包分卷" "$PACK" --src "$src" --name Nova-0.1.0-source --out "$TMP/out" \
  --volume-size 1048576 --version 0.1.0 --commit deadbeef; then
  parts=$(find "$TMP/out" -maxdepth 1 -name '*.part-??' | wc -l)
  [[ "$parts" -ge 3 ]] && ok "切成 $parts 卷（>1 MiB）" || fail "分卷数不对：$parts"
  [[ -f "$TMP/out/SHA256SUMS" ]] && ok "有 SHA256SUMS" || fail "缺 SHA256SUMS"
  [[ -f "$TMP/out/Nova-0.1.0-source.tar.zst.sha256" ]] && ok "有整包 sha256" || fail "缺整包 sha256"
  [[ -x "$TMP/out/verify.sh" ]] && ok "verify.sh 可执行" || fail "verify.sh 不存在或不可执行"
  grep -q 'Nova-0.1.0-source.tar.zst.part-00' "$TMP/out/SHA256SUMS" \
    && ok "SHA256SUMS 覆盖分卷" || fail "SHA256SUMS 没覆盖分卷"

  # 独立解包：换到干净目录，只带 out/ 下的文件。
  mkdir -p "$TMP/verify"
  cp -a "$TMP/out/." "$TMP/verify/"
  if expect_success "verify.sh 解包" bash "$TMP/verify/verify.sh" --dest "$TMP/extracted"; then
    cmp -s "$src/apt/foo-1.0/foo_1.0.orig.tar.xz" \
      "$TMP/extracted/Nova-0.1.0-source/apt/foo-1.0/foo_1.0.orig.tar.xz" \
      && ok "解包内容逐字节一致" || fail "解包内容不一致"
    [[ -L "$TMP/extracted/Nova-0.1.0-source/apt/foo-1.0/series-link" ]] \
      && ok "安全相对符号链接被保留" || fail "安全符号链接丢失"
    grep -q $'series-link\tfoo_1.0.orig.tar.xz' \
      "$TMP/extracted/Nova-0.1.0-source/SYMLINKS.tsv" \
      && ok "SYMLINKS.tsv 记录链接目标" || fail "SYMLINKS.tsv 没有记录链接"
  fi

  # 相对 --dest 必须相对调用者 cwd，而不是 verify.sh 所在目录。
  rm -rf "$TMP/rel-out"
  if (cd "$TMP" && expect_success "verify.sh 相对 --dest" bash "$TMP/verify/verify.sh" --dest rel-out); then
    [[ -d "$TMP/rel-out/Nova-0.1.0-source" ]] \
      && ok "相对 --dest 解到调用者 cwd" || fail "相对 --dest 落到了错误目录"
  fi

  # 篡改一卷：必须失败，而且指出是哪一卷。
  printf 'tampered' >>"$TMP/verify/Nova-0.1.0-source.tar.zst.part-01"
  if expect_fail "篡改分卷" bash "$TMP/verify/verify.sh" --dest "$TMP/extracted2"; then
    grep -q 'part-01' "$TMP/last.out" && ok "篡改卷被定位" || fail "篡改卷失败信息里没有 part-01"
  fi
fi

# 缺一卷：必须失败。
rm -rf "$TMP/out2" "$TMP/verify2"
if expect_success "打包（缺失测试）" "$PACK" --src "$src" --name Nova-0.1.0-source --out "$TMP/out2" \
  --volume-size 1048576 --version 0.1.0 --commit deadbeef; then
  mkdir -p "$TMP/verify2"
  cp -a "$TMP/out2/." "$TMP/verify2/"
  rm -f "$TMP/verify2/Nova-0.1.0-source.tar.zst.part-01"
  if expect_fail "缺分卷" bash "$TMP/verify2/verify.sh" --dest "$TMP/extracted3"; then
    grep -q 'part-01' "$TMP/last.out" && ok "缺卷被定位" || fail "缺卷失败信息里没有 part-01"
  fi
fi

finish
