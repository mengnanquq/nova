#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 只给 packaging/linux-candidate/tests/ 用：造一个最小 AppDir 树（绿色夹具）。
#
# 目的不是冒充 Nova，而是让验收脚本的**树级检查**在没有 cargo 编译、没有
# appimagetool、没有网络的情况下可以红/绿对照：
#   - usr/bin/nova-desktop：真 ELF，真的 NEEDED libmpv.so.2、真的引用 mpv_create；
#   - usr/lib：真 libmpv + 它不在宿主白名单里的整条 ldd 闭包（与 build.sh 同口径）；
#   - AppRun：与 build.sh 写出的那份同语义（LD_LIBRARY_PATH 指向包内 usr/lib）；
#   - 许可：LICENSE / tmdb-logo.* 用仓库原件，逐库清单与许可索引按真实形状生成。
#
# 这不是产品构建，也不写进 dist/；用完即删。缺 cc / libmpv-dev / 真 libmpv 时
# 直接 FAIL（不跳过），因为「夹具造不出来」不能算用例通过。

set -euo pipefail

FIXTURE_MPV_VERSION=""
FIXTURE_LIBMPV_SRC=""
FIXTURE_DECOY=""

fixture_die() { printf 'FAIL: 夹具：%s\n' "$*" >&2; exit 1; }

fixture_tools() {
  local tool
  for tool in cc pkg-config ldconfig readelf nm objcopy sha256sum cp ldd; do
    command -v "$tool" >/dev/null 2>&1 || fixture_die "缺 $tool"
  done
  pkg-config --exists mpv || fixture_die "缺 libmpv-dev（pkg-config mpv 不通）"
}

fixture_libmpv_src() {
  local path=""
  # 不用 `... | awk '... exit'`：awk 提前退出会让 ldconfig 收到 SIGPIPE，pipefail
  # 把整条赋值判成失败（实测：本机明明有 libmpv，却被当成没有）。
  local -a hits=()
  mapfile -t hits < <(ldconfig -p 2>/dev/null | awk '/libmpv\.so\.2 /{print $NF}')
  path="${hits[0]:-}"
  if [[ -z "$path" || ! -f "$path" ]]; then
    mapfile -t hits < <(find /usr/lib /lib -maxdepth 4 -name 'libmpv.so.2' -type f 2>/dev/null)
    path="${hits[0]:-}"
  fi
  [[ -n "$path" && -f "$path" ]] || fixture_die "本机没有真实的 libmpv.so.2（本测试必须有：不跳过）"
  printf '%s' "$path"
}

fixture_mpv_version() {
  local src="$1" embed
  embed=$(grep -a -m1 -oE 'mpv [0-9]+\.[0-9]+([.][0-9]+)?' -- "$src" 2>/dev/null || true)
  embed="${embed#mpv }"
  # 有的发行版 libmpv 不带版本串；验收只看清单版本 >= 0.37，这里给一个合法值。
  printf '%s' "${embed:-0.42.0}"
}

fixture_is_host_lib() { # $1=basename
  local base="$1" pat
  while IFS= read -r pat; do
    pat="${pat%$'\r'}"
    [[ -z "$pat" || "$pat" == \#* ]] && continue
    [[ "$base" =~ $pat ]] && return 0
  done <"$REPO/packaging/appimage/host-libs.txt"
  return 1
}

# fixture_build_bin <输出> [追加在 ELF 尾部的公开占位符]
fixture_build_bin() {
  local out="$1" key="${2:-}" src
  cat >"$out.c" <<'CEOF'
#include <stdio.h>
#include <string.h>
void *mpv_create(void);
int main(int argc, char **argv) {
  if (argc > 1 && strcmp(argv[1], "--version") == 0) {
    fputs("nova-desktop 0.1.0\n", stdout);
    return 0;
  }
  return mpv_create() == (void *)0;
}
CEOF
  # shellcheck disable=SC2046
  cc -O0 -o "$out" "$out.c" $(pkg-config --cflags --libs mpv) ||
    fixture_die "编不出夹具二进制"
  rm -f "$out.c"
  [[ -n "$key" ]] && printf '%s' "$key" >>"$out"
  readelf --dynamic --wide -- "$out" | grep -q '\[libmpv\.so\.2\]' ||
    fixture_die "夹具二进制没有 NEEDED libmpv.so.2"
}

# fixture_make_tree <目录> <internal|host|decoy>
fixture_make_tree() {
  local dir="$1" mode="$2" src line path base sha row pkg ver
  src="$FIXTURE_LIBMPV_SRC"
  rm -rf "$dir"
  mkdir -p "$dir/usr/bin" "$dir/usr/lib" \
    "$dir/usr/share/licenses/nova/third-party/fixture"

  fixture_build_bin "$dir/usr/bin/nova-desktop" "${FIXTURE_KEY:-}"

  cp -L -- "$src" "$dir/usr/lib/libmpv.so.2"
  # 与 build.sh 同口径：只捆不在宿主白名单里的系统库。
  while IFS= read -r line; do
    line="${line#"${line%%[![:space:]]*}"}"
    case "$line" in
      *"=>"*"/"*) path="${line#*=> }"; path="${path%% (*}" ;;
      /*) path="${line%% (*}" ;;
      *) continue ;;
    esac
    [[ -f "$path" ]] || continue
    case "$path" in
      /usr/lib/*|/usr/lib64/*|/lib/*|/lib64/*) ;;
      *) continue ;;
    esac
    base=$(basename -- "$path")
    [[ "$base" == "libmpv.so.2" ]] && continue
    fixture_is_host_lib "$base" && continue
    cp -L -- "$path" "$dir/usr/lib/$base"
  done < <(ldd -- "$src" 2>/dev/null || true)

  # AppRun：与 build.sh 写出的内容同语义。red 用例故意让它用宿主/诱饵库。
  case "$mode" in
    internal)
      cat >"$dir/AppRun" <<'APPRUN'
#!/bin/sh
set -e
HERE=$(dirname "$(readlink -f "$0")")
APPDIR=${APPDIR:-$HERE}
export LD_LIBRARY_PATH="$APPDIR/usr/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export APPDIR
exec "$APPDIR/usr/bin/nova-desktop" "$@"
APPRUN
      ;;
    host)
      cat >"$dir/AppRun" <<'APPRUN'
#!/bin/sh
set -e
HERE=$(dirname "$(readlink -f "$0")")
exec "$HERE/usr/bin/nova-desktop" "$@"
APPRUN
      ;;
    decoy)
      [[ -n "$FIXTURE_DECOY" ]] || fixture_die "decoy 模式需要 FIXTURE_DECOY"
      cat >"$dir/AppRun" <<APPRUN
#!/bin/sh
set -e
HERE=\$(dirname "\$(readlink -f "\$0")")
export LD_LIBRARY_PATH="$FIXTURE_DECOY"
exec "\$HERE/usr/bin/nova-desktop" "\$@"
APPRUN
      ;;
    *) fixture_die "未知 AppRun 模式：$mode" ;;
  esac
  chmod 0755 "$dir/AppRun" "$dir/usr/bin/nova-desktop"

  # 许可文件用仓库原件（验收脚本会逐字节比对）。
  cp -p "$REPO/LICENSE" "$dir/usr/share/licenses/nova/LICENSE"
  cp -p "$REPO/crates/nova-ui/ui/assets/tmdb-logo.NOTICE" \
    "$dir/usr/share/licenses/nova/tmdb-logo.NOTICE"
  cp -p "$REPO/crates/nova-ui/ui/assets/tmdb-logo.svg" \
    "$dir/usr/share/licenses/nova/tmdb-logo.svg"

  fixture_write_licenses "$dir"
}

fixture_write_licenses() {
  local dir="$1" lic="$dir/usr/share/licenses/nova" f base sha sum
  mkdir -p "$lic/third-party/fixture"
  printf '测试夹具用的许可文本（不是真实库的授权声明）。\n' \
    >"$lic/third-party/fixture/COPYING"
  sum=$(sha256sum -- "$lic/third-party/fixture/COPYING" | awk '{print $1}')

  {
    printf '# 测试夹具清单（真实形状：4 列）\n'
    while IFS= read -r f; do
      base=$(basename -- "$f")
      sha=$(sha256sum -- "$f" | awk '{print $1}')
      if [[ "$base" == "libmpv.so.2" ]]; then
        printf '%s\t%s\tmpv\t%s\n' "$base" "$sha" "$FIXTURE_MPV_VERSION"
      else
        printf '%s\t%s\tfixture-lib\t0\n' "$base" "$sha"
      fi
    done < <(find "$dir/usr/lib" -maxdepth 1 -type f | LC_ALL=C sort)
  } >"$lic/bundled-libraries.txt"

  {
    printf '# 测试夹具许可索引（真实形状：5 列）\n'
    printf '# <包>\t<版本>\t<文件>\t<sha256>\t<状态>\n'
    printf 'mpv\t%s\tfixture/COPYING\t%s\tok\n' "$FIXTURE_MPV_VERSION" "$sum"
    printf 'fixture-lib\t0\tfixture/COPYING\t%s\tok\n' "$sum"
  } >"$lic/third-party-licenses.tsv"
}

# 写一份只给验收脚本读 pin 的 tools.lock（type2-runtime 行必须 6 列）。
fixture_write_tools_lock() { # $1=输出 $2=type2-runtime sha256
  local out="$1" sha="$2"
  {
    printf '# 测试用 tools.lock（只给 accept-appimage.sh 读 type2-runtime 的 pin）\n'
    printf '# name<TAB>kind<TAB>source<TAB>ref<TAB>binary_sha256<TAB>note\n'
    printf 'type2-runtime\tgit\thttps://example.invalid/type2-runtime.git\t%s\t%s\t测试夹具\n' \
      "$(printf '0%.0s' $(seq 1 40))" "$sha"
  } >"$out"
}

# 造一个**合成 type2 AppImage**：只验证 accept-appimage.sh 的 appimage 模式管线
# （type2 魔数 → --appimage-extract → runtime 前缀 → 树级检查）。它不验证
# appimagetool 的算法本身——那个由 packaging/appimage/tests/runtime_prefix_real_appimagetool.sh
# 用真实工具回归。
fixture_make_fake_appimage() { # $1=要被打包的 AppDir 树 $2=输出目录
  local tree="$1" outdir="$2" drv runtime raw app lock sha
  mkdir -p "$outdir"
  drv="$outdir/driver.c"
  runtime="$outdir/fake-runtime"
  raw="$outdir/fake-runtime.raw"
  app="$outdir/Fake-x86_64.AppImage"
  lock="$outdir/tools.lock"

  cat >"$drv" <<'CEOF'
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
int main(int argc, char **argv) {
  if (argc > 1 && strcmp(argv[1], "--appimage-extract") == 0) {
    const char *src = getenv("NOVA_FAKE_ROOT");
    if (!src) { fputs("missing NOVA_FAKE_ROOT\n", stderr); return 2; }
    char cmd[8192];
    snprintf(cmd, sizeof(cmd), "cp -a -- '%s' ./squashfs-root", src);
    return system(cmd) == 0 ? 0 : 3;
  }
  if (argc > 1 && strcmp(argv[1], "--version") == 0) {
    puts("nova-fake-appimage-runtime");
    return 0;
  }
  return 0;
}
CEOF
  cc -O0 -o "$runtime" "$drv" || fixture_die "编不出假 AppImage runtime"
  head -c 8193 /dev/zero >"$outdir/pad.bin"
  head -c 16 /dev/zero >"$outdir/digest.bin"
  head -c 16 /dev/zero >"$outdir/sig.bin"
  head -c 16 /dev/zero >"$outdir/key.bin"
  # 不用 alloc,load：否则 objcopy 会把段对齐到 4096，runtime 前缀算法就不会跳过
  # .digest_md5（fixture 也就无法复现真实布局）。
  objcopy \
    --add-section .pad="$outdir/pad.bin" --set-section-flags .pad=readonly,data \
    --add-section .sha256_sig="$outdir/sig.bin" --set-section-flags .sha256_sig=readonly,data \
    --add-section .sig_key="$outdir/key.bin" --set-section-flags .sig_key=readonly,data \
    --add-section .digest_md5="$outdir/digest.bin" \
    --set-section-flags .digest_md5=readonly,data \
    "$runtime" || fixture_die "objcopy 加不了 runtime 段"

  PYTHONDONTWRITEBYTECODE=1 python3 - "$REPO" "$runtime" "$raw" "$app" <<'PYFIX' || exit 1
import os
import sys

repo, runtime, raw_path, app_path = sys.argv[1:5]
sys.path.insert(0, os.path.join(repo, "packaging", "appimage"))
import runtime_prefix as rp

raw = bytearray(open(runtime, "rb").read())
raw[8:11] = b"AI\x02"  # type2 魔数（ELF 的 EI_PAD，不影响执行）
app = bytearray(raw) + b"fixture-payload\0" * 4096
elf = rp.parse_elf(app)
digest = rp.validate_digest_section(elf, app, require_zero=False)
if digest.offset % 4096 == 0:
    print("夹具失败：.digest_md5 与 4096 字节块对齐，fixture 无法复现跳过逻辑",
          file=sys.stderr)
    sys.exit(1)
expected = rp.upstream_digest(app, elf)
app[digest.offset:digest.end] = bytes.fromhex(expected)
if rp.upstream_digest(app, rp.parse_elf(app)) != app[digest.offset:digest.end].hex():
    print("夹具失败：.digest_md5 不自洽", file=sys.stderr)
    sys.exit(1)
open(raw_path, "wb").write(raw)
open(app_path, "wb").write(app)
PYFIX

  chmod +x "$app"
  sha=$(sha256sum -- "$raw" | awk '{print $1}')
  fixture_write_tools_lock "$lock" "$sha"
  FIXTURE_FAKE_APPIMAGE="$app"
  FIXTURE_FAKE_RUNTIME="$raw"
  FIXTURE_FAKE_LOCK="$lock"
}

fixture_init() {
  fixture_tools
  FIXTURE_LIBMPV_SRC=$(fixture_libmpv_src)
  FIXTURE_MPV_VERSION=$(fixture_mpv_version "$FIXTURE_LIBMPV_SRC")
  FIXTURE_DECOY="${FIXTURE_DECOY:-}"
}
