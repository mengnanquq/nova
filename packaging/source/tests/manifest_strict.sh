#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 回归：bundled-libraries.txt 的严格校验必须 fail closed。
#
# 这个清单是逐库许可证/源码归档的唯一索引。任何一行缺列、写 `未知`、sha256 不是
# 64 位十六进制、包/版本含空白、或同名库给出两个不同 hash，都必须直接失败——
# 不能带着“未知项”生成一份看起来完整的源码包。修复前的问题是：清单只做 NF==4
# 的形状检查，未知/空值/坏 hash 会一路进入下载步骤，最后产出的归档缺库。
set -euo pipefail
# shellcheck source=common.sh
. "$(dirname -- "${BASH_SOURCE[0]}")/common.sh"

VALIDATOR="$SRC_DIR/validate_manifest.py"
[[ -f "$VALIDATOR" ]] || { printf 'FAIL: 缺 %s\n' "$VALIDATOR" >&2; exit 1; }

H1=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
H2=fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210

# 1) 正常清单：注释/空行跳过；hash 大写会被规范成小写；输出 4 列。
cat >"$TMP/good.tsv" <<EOF
# 构建时间：...
# <文件名>	<sha256>	<发行版包>	<版本>
libmpv.so.2	${H1^^}	libmpv2	0.37.0-1ubuntu4
libavcodec.so.60	$H2	libavcodec60	7:6.1.1-3ubuntu5
libmpv.so.2	$H1	libmpv2	0.37.0-1ubuntu4
EOF
if expect_success "正常清单" python3 "$VALIDATOR" --input "$TMP/good.tsv" --output "$TMP/normalized.tsv"; then
  rows=$(grep -vc '^#' "$TMP/normalized.tsv" || true)
  [[ "$rows" == 2 ]] && ok "正常清单输出 2 条（重复项合并）" || fail "正常清单应有 2 条，实际 $rows"
  grep -q $'^libmpv.so.2\t0123456789abcdef' "$TMP/normalized.tsv" \
    && ok "sha256 大写已规范成小写" || fail "sha256 没有规范成小写"
fi

# 2) 未知项：必须失败，且提示里能看出是未知项。
printf 'libfoo.so.1\t%s\t未知\t未知\n' "$H1" >"$TMP/unknown.tsv"
if expect_fail "未知项" python3 "$VALIDATOR" --input "$TMP/unknown.tsv" --output "$TMP/o.tsv"; then
  grep -q '未知' "$TMP/last.out" && ok "未知项被拒绝" || fail "未知项失败信息里没有“未知”"
fi

printf 'libbar.so.1\t%s\tunknown\t1.0\n' "$H1" >"$TMP/unknown2.tsv"
if expect_fail "unknown 占位" python3 "$VALIDATOR" --input "$TMP/unknown2.tsv" --output "$TMP/o.tsv"; then
  ok "unknown 占位被拒绝"
fi

# 3) 不是 4 列。
printf 'libbaz.so.1\t%s\tpkg\n' "$H1" >"$TMP/three.tsv"
if expect_fail "3 列" python3 "$VALIDATOR" --input "$TMP/three.tsv" --output "$TMP/o.tsv"; then
  grep -q '4 列' "$TMP/last.out" && ok "3 列被拒绝" || fail "3 列失败信息里没有“4 列”"
fi

# 4) 坏 sha256。
printf 'libqux.so.1\tdeadbeef\tpkg\t1.0\n' >"$TMP/badsha.tsv"
if expect_fail "坏 sha256" python3 "$VALIDATOR" --input "$TMP/badsha.tsv" --output "$TMP/o.tsv"; then
  grep -qi 'sha256' "$TMP/last.out" && ok "坏 sha256 被拒绝" || fail "坏 sha256 失败信息里没有 sha256"
fi

# 5) 同名库两个不同 hash：无法判定哪份源码对应哪个文件。
printf 'libdup.so.1\t%s\tpkg\t1.0\nlibdup.so.1\t%s\tpkg\t2.0\n' "$H1" "$H2" >"$TMP/dup.tsv"
if expect_fail "同名冲突" python3 "$VALIDATOR" --input "$TMP/dup.tsv" --output "$TMP/o.tsv"; then
  grep -q '重复' "$TMP/last.out" && ok "同名不同 hash 被拒绝" || fail "同名冲突失败信息里没有“重复”"
fi

# 6) 空清单（只有注释）。
printf '# 没有条目\n' >"$TMP/empty.tsv"
if expect_fail "空清单" python3 "$VALIDATOR" --input "$TMP/empty.tsv" --output "$TMP/o.tsv"; then
  grep -q '没有条目' "$TMP/last.out" && ok "空清单被拒绝" || fail "空清单失败信息里没有“没有条目”"
fi

# 7) 包/版本含空白（列会错位，release.yml 也按 NF==4 断言）。
printf 'libsp.so.1\t%s\tlib sp\t1.0\n' "$H1" >"$TMP/space.tsv"
if expect_fail "列内空白" python3 "$VALIDATOR" --input "$TMP/space.tsv" --output "$TMP/o.tsv"; then
  ok "包名含空白被拒绝"
fi

finish
