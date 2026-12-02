#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 回归（需要 docker + 网络）：noble 的 dpkg 源码必须真的取到，而且带 Debian 补丁。
#
# 用 libmpv2（发布基线）做最小真实样本：
#   - .dsc / .orig.tar.* / .debian.tar.* 齐全，sha256 与 .dsc 一致；
#   - debian/patches/series 与补丁文件进入归档（不能只存“上游 URL”）；
#   - debian/copyright 随源，且 /usr/share/common-licenses 的**正文**被复制，
#     不是只留一个路径引用；
#   - 未知包、版本不匹配必须 fail closed，且不产生半个输出目录；
#   - 同一源码的多个二进制包（libmpv2 + libmpv-dev）只归档一份源码。
#
# 修复前没有 apt-source 步骤：清单里的包/版本只能靠人工打开上游页面。
set -euo pipefail
# shellcheck source=common.sh
. "$(dirname -- "${BASH_SOURCE[0]}")/common.sh"

APT_SRC="$SRC_DIR/apt-source.sh"
[[ -f "$APT_SRC" ]] || { printf 'FAIL: 缺 %s\n' "$APT_SRC" >&2; exit 1; }

if ! command -v docker >/dev/null 2>&1; then
  printf 'SKIP: 没有 docker，跳过 noble 集成测试\n'
  exit 0
fi

CID="nova-source-test-apt-$$"
cleanup_container() { docker rm -f "$CID" >/dev/null 2>&1 || true; }
trap 'cleanup_container; cleanup' EXIT

out="$TMP/out"
work="$TMP/work"
mkdir -p "$out" "$work"

if ! timeout 900 docker run --rm --name "$CID" \
  --cpus=3 --memory=8g --memory-swap=8g \
  -v "$SRC_DIR:/src:ro" -v "$TMP:/test" \
  -e DEBIAN_FRONTEND=noninteractive \
  -e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" \
  ubuntu:24.04 bash -ec '
    set -euo pipefail
    trap "chown -R \$HOST_UID:\$HOST_GID /test 2>/dev/null || true" EXIT
    apt-get update -qq >/dev/null
    apt-get install -y -qq --no-install-recommends \
      ca-certificates libmpv2 libmpv-dev dpkg-dev python3 xz-utils >/dev/null

    ver="$(dpkg-query -W -f=\${Version} libmpv2)"
    lib="$(dpkg -L libmpv2 | awk "/\\/libmpv\\.so\\.2$/ {print; exit}")"
    [[ -n "$lib" ]] || { echo "找不到 libmpv.so.2" >&2; exit 1; }
    sha="$(sha256sum "$(readlink -f "$lib")" | awk "{print \$1}")"
    printf "libmpv.so.2\t%s\tlibmpv2\t%s\n" "$sha" "$ver" >/test/manifest.tsv
    printf "libmpv.so.2\t%s\tlibmpv2\t%s\n" "$sha" "$ver" >/test/manifest-dedup.tsv
    devlib="/usr/lib/x86_64-linux-gnu/libmpv.so"
    devsha="$(sha256sum "$(readlink -f "$devlib")" | awk "{print \$1}")"
    printf "libmpv.so\t%s\tlibmpv-dev\t%s\n" "$devsha" "$ver" >>/test/manifest-dedup.tsv

    /src/apt-source.sh --manifest /test/manifest.tsv --out /test/out \
      --work /test/work --suite noble --no-tools

    # 未知包：必须失败，且不能留下这次运行的输出目录。
    mkdir -p /test/bad-out /test/bad-work
    printf "libdoesnotexist.so.1\t%s\tlibdoesnotexist\t9.9.9\n" "$sha" >/test/bad.tsv
    if /src/apt-source.sh --manifest /test/bad.tsv --out /test/bad-out \
      --work /test/bad-work --suite noble --no-tools; then
      echo "未知包没有失败" >&2
      exit 1
    fi
    [[ -z "$(ls -A /test/bad-out)" ]] || { echo "未知包留下了输出" >&2; exit 1; }

    # 版本不匹配：必须失败。
    mkdir -p /test/badver-out /test/badver-work
    sed "s/\t${ver}$/\t0.0.0-not-a-real-version/" /test/manifest.tsv >/test/badver.tsv
    if /src/apt-source.sh --manifest /test/badver.tsv --out /test/badver-out \
      --work /test/badver-work --suite noble --no-tools; then
      echo "错误版本没有失败" >&2
      exit 1
    fi

    # 同一源码的多个二进制包只归档一份。
    /src/apt-source.sh --manifest /test/manifest-dedup.tsv --out /test/out-dedup \
      --work /test/work-dedup --suite noble --no-tools
  ' 2>&1; then
  fail "noble 集成容器失败"
  sed 's/^/      /' "$TMP/last.out" >&2 || true
else
  dsc=$(find "$out/apt" -name 'mpv_*.dsc' -print -quit)
  [[ -n "$dsc" ]] && ok "取到 mpv 的 .dsc" || fail "没有 .dsc"
  d=$(dirname "$dsc")
  compgen -G "$d/mpv_*.orig.tar.*" >/dev/null && ok "有 orig.tar.*" || fail "缺 orig.tar.*"
  compgen -G "$d/mpv_*.debian.tar.*" >/dev/null && ok "有 debian.tar.*" || fail "缺 debian.tar.*"
  [[ -s "$d/patches/series" ]] && ok "有 debian/patches/series" || fail "缺 patches/series"
  patch_count=$(grep -vc '^#' "$d/patches/series" || true)
  [[ "$patch_count" -ge 1 ]] && ok "补丁数 $patch_count" || fail "series 里没有补丁"
  find "$d/patches" -name '*.patch' -type f | grep -q . && ok "补丁文件已复制" || fail "补丁文件没有复制"
  [[ -f "$d/SOURCE-INFO.json" ]] && ok "有 SOURCE-INFO.json" || fail "缺 SOURCE-INFO.json"

  lic=$(find "$out/apt" -type f -name 'copyright' -print -quit)
  [[ -n "$lic" ]] && ok "有 copyright" || fail "缺 copyright"
  if find "$out/licenses/common" -type f -print -quit | grep -q .; then
    if grep -R -q 'GNU GENERAL PUBLIC LICENSE' "$out/licenses/common"; then
      ok "公共许可证正文已复制"
    else
      fail "公共许可证里没有正文"
    fi
  else
    fail "没有复制任何公共许可证正文"
  fi

  # 同一源码只应有一个 mpv 源目录。
  count=$(find "$out/apt" -maxdepth 1 -type d -name 'mpv-*' | wc -l)
  [[ "$count" == 1 ]] && ok "同一源码只归档一份" || fail "mpv 源目录数应为 1，实际 $count"
  dedup_count=$(find "$TMP/out-dedup/apt" -maxdepth 1 -type d -name 'mpv-*' | wc -l)
  [[ "$dedup_count" == 1 ]] && ok "libmpv2 + libmpv-dev 去重" || fail "去重失败：$dedup_count"
fi

finish
