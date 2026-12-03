#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# 红/绿：软件 GL（Mesa llvmpipe）注入链路 + mesa pin 形状。
#
#   pin 1  packaging/windows/mesa-pins.lock 的形状（固定 tag、release-msvc、64 位 sha256、
#          DLL 清单非空）；mesa-shim.sh version / verify 能读
#   pin 2  形状被破坏的 pin（latest / 非十六进制 sha256 / 资产名与版本不符）→ 必须红
#   fetch  用假归档（假 DLL）走 fetch：哈希不符红、哈希相符绿、解出来的是 pin 列的那几份
#   注入 1  accept.sh --gl-shim：运行目录 = 包内文件 + shim；输出 OK GL 行；exe 从运行
#          目录启动；包内文件字节不变
#   注入 2  包里有 opengl32.dll → 判红，且不许执行二进制
#   注入 3  shim 缺 DLL → 判红（不静默降级成“没注入”）
#   注入 4  不给 --gl-shim → 运行目录就是包内目录，不出现 GL 注入行
#   注入 5  注入改动了包内文件（shim 里带一份假 libmpv-2.dll）→ 运行目录 SHA256SUMS
#          复核必须红
#   注入 6  GUI 因「OpenGL 2.0 driver」退出且没给 --gl-shim → 结论记 blocked、仍失败
#   注入 7  给了 --gl-shim 时，GUI 子进程里 GALLIUM_DRIVER=llvmpipe、工作目录是运行目录
#
# 全程在 $TMP 里造包，不联网、不编译、不碰 dist/。Windows 专属的路径（powershell /
# cygpath / System32）用测试夹具桩顶替，只验证 accept.sh 自己的逻辑。
# 运行：bash packaging/windows/tests/gl_shim.sh

set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../../.."

ACCEPT="packaging/windows/accept.sh"
SHIM_TOOL="packaging/windows/mesa-shim.sh"
PINS="packaging/windows/mesa-pins.lock"
MAKE_PE="packaging/windows/tests/make_pe.py"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
FAILED=0

note_ok() { printf '绿   %s\n' "$*"; }
note_xx() {
    printf '红   %s\n' "$*" >&2
    FAILED=1
}

# pin 的 DLL 清单（测试里要照它造假 shim，口径与 accept.sh 一致）。
PIN_DLLS="$(awk '$1 == "mesa_dlls" { $1 = ""; sub(/^ /, ""); print; exit }' "$PINS")"

# ---------------------------------------------------------------- 假包 / 假 shim

make_pkg() {
    local dir="$1" extra_dll="$2"
    mkdir -p "$dir"
    # 假 exe 不导入 libmpv-2.dll：闭包检查在这台 Linux 上解析不到 System32 的
    # KERNEL32 等系统 DLL（Windows runner 上才有），导入它只会让前置门禁一直红。
    python3 "$MAKE_PE" --out "$dir/nova-desktop.exe" --machine x86_64
    python3 "$MAKE_PE" --out "$dir/libmpv-2.dll" --machine x86_64 --export mpv_create
    printf 'fake license\n' >"$dir/LICENSE"
    printf 'fake notice\n' >"$dir/tmdb-logo.NOTICE"
    printf 'fake svg\n' >"$dir/tmdb-logo.svg"
    if [ -n "$extra_dll" ]; then
        printf 'pretend this is a software GL driver\n' >"$dir/$extra_dll"
    fi
    # 第 4a 步要求每个 MSYS2 包的许可正文随包：夹具里也放一份，否则红/绿会被
    # 「缺 licenses/msys2」这种无关失败污染（那一项由 accept_gate.sh 专门验红）。
    mkdir -p "$dir/licenses/msys2/mingw-w64-ucrt-x86_64-fake-1.0.0-1/fake"
    printf 'fake MIT text\n' >"$dir/licenses/msys2/mingw-w64-ucrt-x86_64-fake-1.0.0-1/fake/LICENSE"
    printf 'package\tversion\tlicense\tsigner_fingerprint\tlicense_files\n' \
        >"$dir/licenses/msys2/INDEX.tsv"
    printf 'mingw-w64-ucrt-x86_64-fake-1.0.0-1\t1.0.0-1\tspdx:MIT\t5F944B02\tfake/LICENSE\n' \
        >>"$dir/licenses/msys2/INDEX.tsv"
    local lock_sha
    lock_sha="$(awk '$1 == "mpv_provider_lock_sha256" { print $2; exit }' packaging/windows/pins.lock)"
    printf '# 第三方组件清单（夹具）\n\n- provider lock sha256：`%s`\n' "$lock_sha" \
        >"$dir/THIRD-PARTY.md"
    (cd "$dir" && sha256sum nova-desktop.exe libmpv-2.dll LICENSE THIRD-PARTY.md \
        tmdb-logo.NOTICE tmdb-logo.svg >SHA256SUMS)
    local list="nova-desktop.exe libmpv-2.dll LICENSE THIRD-PARTY.md \
tmdb-logo.NOTICE tmdb-logo.svg licenses SHA256SUMS"
    [ -n "$extra_dll" ] && list="$list $extra_dll"
    # shellcheck disable=SC2086
    (cd "$dir" && 7z a -tzip "$TMP/pkg.zip" $list >/dev/null)
    mv "$TMP/pkg.zip" "$dir/nova-0.1.0-windows-x64.zip"
    (cd "$dir" && sha256sum nova-0.1.0-windows-x64.zip >nova-0.1.0-windows-x64.zip.sha256)
}

make_shim() {
    local dir="$1" skip="${2:-}"
    mkdir -p "$dir"
    local dll
    for dll in $PIN_DLLS; do
        [ "$dll" = "$skip" ] && continue
        printf 'fake mesa driver %s\n' "$dll" >"$dir/$dll"
    done
    printf '26.3.1\n' >"$dir/mesa-version.txt"
}

# Windows 专属工具的桩：powershell / cygpath / SystemRoot 指到 $TMP 里。
# powershell 桩只回 key=value 行，不启动任何东西；它能证明 accept.sh 传了哪些参数。
make_win_stubs() {
    local bindir="$1"
    mkdir -p "$bindir"
    cat >"$bindir/cygpath" <<'EOF'
#!/usr/bin/env bash
# 桩：-u/-w 都把参数原样带回去（Linux 上本来就是同一个路径）。
case "${1:-}" in
-u | -w) shift ;;
esac
printf '%s\n' "$*"
EOF
    cat >"$bindir/powershell" <<'EOF'
#!/usr/bin/env bash
# 桩：把调用参数落到 $PS_LOG，然后按 $PS_MODE 回 key=value 行。
{
    printf 'ARGS:'
    for a in "$@"; do printf ' [%s]' "$a"; done
    printf '\n'
} >>"${PS_LOG:?}"
case "${PS_MODE:-nogui}" in
alive)
    echo "pid=4242"
    echo "window=123456"
    echo "window_after_s=2"
    echo "alive_5s=yes"
    echo "closed=graceful"
    echo "exit_code=0"
    ;;
nogui)
    echo "pid=4244"
    echo "window=0"
    echo "window_after_s=120"
    echo "exit_code=2"
    echo "closed=already-gone"
    ;;
esac
EOF
    chmod +x "$bindir/cygpath" "$bindir/powershell"
}

# 跑 accept.sh，PATH 前置桩目录、SystemRoot 指到假 System32。
# 被测二进制本来也执行不了（假 PE + Linux），--version 那一步失败属预期；
# 这里要验的是 accept.sh 自己的注入逻辑，所以只断言到「前置门禁开了」为止。
run_accept() {
    env PATH="$TMP/bin:$PATH" SystemRoot="$TMP/sysroot" \
        PS_LOG="$TMP/ps.log" PS_MODE="${PS_MODE:-nogui}" \
        bash "$ACCEPT" "$@"
}

# 从 accept.sh 的输出里抠出运行目录（OK 行里带的那个路径）。
run_dir_of() {
    printf '%s\n' "$1" | sed -n 's/^OK   运行目录 = 包内文件 + 软件 GL shim.*: //p' | tail -n1
}

# --------------------------------------------------------------------- pin 形状

echo "== pin 1：mesa-pins.lock 形状 + mesa-shim.sh 能读 =="
SHIM_VERSION="$(bash "$SHIM_TOOL" version 2>&1)"
if [ "$SHIM_VERSION" = "$(awk '$1 == "mesa_version" { print $2; exit }' "$PINS")" ]; then
    note_ok "mesa-shim.sh version → ${SHIM_VERSION}"
else
    note_xx "mesa-shim.sh version 读出 '${SHIM_VERSION}'，与 pin 不一致"
fi
if grep -qE '^mesa_url https://github\.com/pal1000/mesa-dist-win/releases/download/[0-9]+\.[0-9]+\.[0-9]+/mesa3d-[0-9.]+-release-msvc\.7z$' "$PINS"; then
    note_ok "mesa_url 指向固定 tag 的 release-msvc 资产"
else
    note_xx "mesa_url 形状不对：$(grep '^mesa_url' "$PINS")"
fi
if grep -qE '^mesa_sha256 [0-9a-f]{64}$' "$PINS"; then
    note_ok "mesa_sha256 是 64 位小写十六进制"
else
    note_xx "mesa_sha256 形状不对"
fi
if [ -n "$PIN_DLLS" ] && printf '%s' "$PIN_DLLS" | grep -qw 'opengl32.dll' \
    && printf '%s' "$PIN_DLLS" | grep -qw 'libgallium_wgl.dll'; then
    note_ok "mesa_dlls 含 opengl32.dll + libgallium_wgl.dll：${PIN_DLLS}"
else
    note_xx "mesa_dlls 不对：'${PIN_DLLS}'"
fi
# 上游依据必须写进注释里（出处不能只活在提交信息里）。
if grep -q 'pal1000/mesa-dist-win/blob/master/readme.md' "$PINS" \
    && grep -q 'libgallium_wgl.dll' "$PINS"; then
    note_ok "pin 注释里写明了 DLL 清单的上游出处"
else
    note_xx "pin 注释里没有 DLL 清单的上游出处"
fi
SHIM_FIX="$TMP/shim-fix"
make_shim "$SHIM_FIX"
if bash "$SHIM_TOOL" verify --dir "$SHIM_FIX" >/dev/null 2>&1; then
    note_ok "mesa-shim.sh verify：齐全的 shim → 绿"
else
    note_xx "mesa-shim.sh verify：齐全的 shim 却判红"
fi
if bash "$SHIM_TOOL" verify --dir "$TMP/shim-missing" >/dev/null 2>&1; then
    note_xx "mesa-shim.sh verify：空 shim 却判绿"
else
    note_ok "mesa-shim.sh verify：缺 DLL → 红"
fi

echo "== pin 2：形状被破坏的 pin 必须红 =="
BADPINS="$TMP/bad-pins"
write_bad_pins() {
    sed "$1" "$PINS" >"$BADPINS"
}
expect_bad_pin() {
    local name="$1" sed_expr="$2" needle="$3"
    write_bad_pins "$sed_expr"
    local out rc
    out="$(bash "$SHIM_TOOL" version --pins "$BADPINS" 2>&1)"
    rc=$?
    if [ "$rc" -eq 0 ]; then
        note_xx "${name}：形状不对却退出 0"
        return
    fi
    if ! printf '%s' "$out" | grep -qF "$needle"; then
        note_xx "${name}：退出 ${rc}，但没说清原因（缺「${needle}」）"
        printf '%s\n' "$out" | tail -n 3 >&2
        return
    fi
    note_ok "${name}（退出 ${rc}）"
}
expect_bad_pin "URL 用 releases/latest" \
    's#^mesa_url .*#mesa_url https://github.com/pal1000/mesa-dist-win/releases/latest/download/mesa3d-26.3.1-release-msvc.7z#' \
    "releases/latest"
expect_bad_pin "sha256 不是十六进制" \
    's/^mesa_sha256 .*/mesa_sha256 not-a-hash/' \
    "64 位小写十六进制"
expect_bad_pin "资产名与版本不符" \
    's/^mesa_release .*/mesa_release 26.3.0/' \
    "mesa_asset 与 mesa_release 不一致"
expect_bad_pin "DLL 清单为空" \
    's/^mesa_dlls .*/mesa_dlls/' \
    "缺 mesa_dlls"

# ------------------------------------------------------------------------ fetch

echo "== fetch：假归档（假 DLL）上的红/绿 =="
FETCH_ROOT="$TMP/fetch"
mkdir -p "$FETCH_ROOT/src/x64" "$FETCH_ROOT/cache"
for dll in $PIN_DLLS; do
    printf 'fake mesa driver %s\n' "$dll" >"$FETCH_ROOT/src/x64/$dll"
done
# dxil.dll 只有 GLonD3D12 需要：归档里有，但 fetch 不该把它取出来。
printf 'extra driver that should not be copied\n' >"$FETCH_ROOT/src/x64/dxil.dll"
printf 'manual\n' >"$FETCH_ROOT/src/readme.txt"
(cd "$FETCH_ROOT/src" && 7z a -t7z "$FETCH_ROOT/cache/mesa3d-26.3.1-release-msvc.7z" x64 readme.txt >/dev/null)
REAL_SHA="$(sha256sum "$FETCH_ROOT/cache/mesa3d-26.3.1-release-msvc.7z" | awk '{ print $1 }')"

# 用 pin 的副本换 sha256：fetch 只认 pin 里的值，所以“哈希不符”能被造出来。
cp "$PINS" "$FETCH_ROOT/pins.lock"
sed 's/^mesa_sha256 .*/mesa_sha256 0000000000000000000000000000000000000000000000000000000000000000/' \
    "$PINS" >"$FETCH_ROOT/pins.lock"
OUT_BAD="$TMP/fetch-bad"
OUT_BAD_LOG="$(bash "$SHIM_TOOL" fetch --out "$OUT_BAD" --cache "$FETCH_ROOT/cache" \
    --pins "$FETCH_ROOT/pins.lock" 2>&1)"
RC_BAD=$?
if [ "$RC_BAD" -ne 0 ] && printf '%s' "$OUT_BAD_LOG" | grep -q "sha256 不是 pin 里那份字节"; then
    note_ok "归档 sha256 与 pin 不符 → 红（退出 ${RC_BAD}），且没解包"
else
    note_xx "归档 sha256 不符却没拦住（退出 ${RC_BAD}）：${OUT_BAD_LOG}"
fi
if [ -e "$OUT_BAD/opengl32.dll" ]; then
    note_xx "哈希没过却已经把 DLL 放进了 --out"
else
    note_ok "哈希没过时 --out 里没有任何 DLL"
fi

sed "s/^mesa_sha256 .*/mesa_sha256 ${REAL_SHA}/" "$PINS" >"$FETCH_ROOT/pins.lock"
OUT_OK="$TMP/fetch-ok"
OUT_OK_LOG="$(bash "$SHIM_TOOL" fetch --out "$OUT_OK" --cache "$FETCH_ROOT/cache" \
    --pins "$FETCH_ROOT/pins.lock" 2>&1)"
RC_OK=$?
if [ "$RC_OK" -eq 0 ] && printf '%s' "$OUT_OK_LOG" | grep -q "Mesa 归档 sha256 与 pin 一致"; then
    note_ok "哈希相符 → 绿，并打印了核哈希结果"
else
    note_xx "哈希相符却失败（退出 ${RC_OK}）：${OUT_OK_LOG}"
fi
GOT_LIST="$(cd "$OUT_OK" && ls *.dll 2>/dev/null | sort | tr '\n' ' ' | sed 's/ $//')"
WANT_LIST="$(printf '%s\n' $PIN_DLLS | sort | tr '\n' ' ' | sed 's/ $//')"
if [ "$GOT_LIST" = "$WANT_LIST" ]; then
    note_ok "只解出 pin 列的 DLL：${GOT_LIST}（dxil.dll 没被取）"
else
    note_xx "解出来的 DLL 清单不对：'${GOT_LIST}'，期望 '${WANT_LIST}'"
fi
if [ -f "$OUT_OK/mesa-version.txt" ]; then
    note_ok "fetch 写了 mesa-version.txt（accept.sh 靠它写版本）"
else
    note_xx "fetch 没写 mesa-version.txt"
fi

# --------------------------------------------------------------- 注入（accept.sh）

make_win_stubs "$TMP/bin"
mkdir -p "$TMP/sysroot/System32"

echo "== 注入 1：--gl-shim → 运行目录 = 包内文件 + shim，SHA256SUMS 在运行目录复核 =="
D1="$TMP/d1"
make_pkg "$D1" ""
OUT1="$(run_accept --dist "$D1" --gl-shim "$SHIM_FIX" --no-gui 2>&1)"
RC1=$?
if printf '%s' "$OUT1" | grep -qF "OK   GL：注入软件 GL（Mesa llvmpipe 26.3.1，仅测试副本，不随包分发）"; then
    note_ok "输出了结构化 GL 行（含版本、注明不随包分发）"
else
    note_xx "没有结构化 GL 行"
    printf '%s\n' "$OUT1" | tail -n 15 >&2
fi
if printf '%s' "$OUT1" | grep -qF "SHA256SUMS 在运行目录上复核通过"; then
    note_ok "SHA256SUMS 复核在运行目录上执行"
else
    note_xx "没看到运行目录上的 SHA256SUMS 复核"
fi
# 清单来自 mesa-pins.lock 的 mesa_dlls（现在两个都查：opengl32 + libgallium_wgl）。
if printf '%s' "$OUT1" | grep -qF "不含软件 GL 的 DLL"; then
    note_ok "包内没有软件 GL 的 DLL → 绿"
else
    note_xx "包内软件 GL 的 DLL 检查没有输出"
fi
# 运行目录已被删（accept.sh 的 trap 清掉 $WORK），所以从 OK 行里拿路径，
# 并验证“运行目录不在解包目录里”这一事实：路径必须含 /run 段。
RUN1="$(run_dir_of "$OUT1")"
case "$RUN1" in
*/run) note_ok "运行目录是单独目录：${RUN1}" ;;
*) note_xx "没解析出运行目录（OK 行：$(printf '%s' "$OUT1" | grep '运行目录' | tail -n1)）" ;;
esac
# 本机是 Linux，包里的假 PE 根本执行不了 --version（这一步失败属预期），
# 所以这里只断言“前置 + 注入”这几段是绿的，不断言整体退出码。
if printf '%s' "$OUT1" | grep -q "允许执行二进制"; then
    note_ok "前置全过 → 门禁开，注入没有把门禁弄红"
else
    note_xx "前置全过却没开门禁（退出 ${RC1}）"
    printf '%s\n' "$OUT1" | tail -n 20 >&2
fi

echo "== 注入 2：包里有 opengl32.dll → 判红，且不执行二进制 =="
D2="$TMP/d2"
make_pkg "$D2" "opengl32.dll"
OUT2="$(run_accept --dist "$D2" --gl-shim "$SHIM_FIX" --no-gui 2>&1)"
RC2=$?
if [ "$RC2" -ne 0 ]; then
    note_ok "退出 ${RC2}"
else
    note_xx "包里有 opengl32.dll 却退出 0"
fi
if printf '%s' "$OUT2" | grep -q "包里出现软件 GL 的 DLL"; then
    note_ok "报出了「包里出现软件 GL 的 DLL」"
else
    note_xx "没报包里出现软件 GL 的 DLL"
fi
if printf '%s' "$OUT2" | grep -q "不执行\*\*被测二进制"; then
    note_ok "执行门禁关闭（软件 GL 不许把门禁顶开）"
else
    note_xx "执行门禁没关"
fi
if printf '%s' "$OUT2" | grep -q "OK   GL：注入"; then
    note_xx "包里有 opengl32.dll 却仍然报注入成功"
else
    note_ok "没有报注入成功"
fi

echo "== 注入 3：shim 缺 DLL → 判红（不静默降级成“没注入”） =="
SHIM_BROKEN="$TMP/shim-broken"
make_shim "$SHIM_BROKEN" "libgallium_wgl.dll"
D3="$TMP/d3"
make_pkg "$D3" ""
OUT3="$(run_accept --dist "$D3" --gl-shim "$SHIM_BROKEN" --no-gui 2>&1)"
RC3=$?
if [ "$RC3" -ne 0 ]; then
    note_ok "退出 ${RC3}"
else
    note_xx "shim 缺 DLL 却退出 0"
fi
if printf '%s' "$OUT3" | grep -q "缺 DLL：libgallium_wgl.dll"; then
    note_ok "点名了缺哪个 DLL"
else
    note_xx "没说缺哪个 DLL"
    printf '%s\n' "$OUT3" | tail -n 10 >&2
fi
if printf '%s' "$OUT3" | grep -q "未传 --gl-shim"; then
    note_xx "缺 DLL 时降级成了“未传 --gl-shim”"
else
    note_ok "没有降级成“未传 --gl-shim”"
fi
if printf '%s' "$OUT3" | grep -q "不注入不完整的 shim"; then
    note_ok "明确拒绝注入不完整的 shim（并在动包之前退出）"
else
    note_xx "没有拒绝注入不完整的 shim（可能带着残缺 shim 继续跑了）"
fi
if printf '%s' "$OUT3" | grep -q "== 0) 包与外层 sha256 =="; then
    note_xx "shim 残缺却已经开始处理包（校验应当先于一切）"
else
    note_ok "shim 残缺时在动包之前就退出了"
fi

echo "== 注入 4：不给 --gl-shim → 不注入 =="
D4="$TMP/d4"
make_pkg "$D4" ""
OUT4="$(run_accept --dist "$D4" --no-gui 2>&1)"
RC4=$?
if printf '%s' "$OUT4" | grep -q "允许执行二进制"; then
    note_ok "不注入也没影响前置门禁"
else
    note_xx "不给 --gl-shim 时前置门禁没开（退出 ${RC4}）"
    printf '%s\n' "$OUT4" | tail -n 15 >&2
fi
if printf '%s' "$OUT4" | grep -q "未传 --gl-shim：不注入软件 GL"; then
    note_ok "明确说明不注入"
else
    note_xx "没有说明不注入"
fi
if printf '%s' "$OUT4" | grep -q "OK   GL：注入"; then
    note_xx "没传 --gl-shim 却报了注入"
else
    note_ok "没有注入行"
fi

echo "== 注入 5：注入改动了包内文件 → 运行目录 SHA256SUMS 复核必须红 =="
# shim 里塞一份“假 libmpv-2.dll”：它会把运行目录里的真 libmpv-2.dll 覆盖掉。
SHIM_CLOBBER="$TMP/shim-clobber"
make_shim "$SHIM_CLOBBER"
printf 'this is not the packaged libmpv-2.dll\n' >"$SHIM_CLOBBER/libmpv-2.dll"
D5="$TMP/d5"
make_pkg "$D5" ""
OUT5="$(run_accept --dist "$D5" --gl-shim "$SHIM_CLOBBER" --no-gui 2>&1)"
RC5=$?
if [ "$RC5" -ne 0 ]; then
    note_ok "退出 ${RC5}"
else
    note_xx "包内文件被 shim 改掉却退出 0"
fi
if printf '%s' "$OUT5" | grep -q "运行目录 SHA256SUMS 复核失败"; then
    note_ok "复核在运行目录上把改动抓出来了"
else
    note_xx "运行目录 SHA256SUMS 复核没抓住改动"
    printf '%s\n' "$OUT5" | tail -n 15 >&2
fi
if printf '%s' "$OUT5" | grep -q "不执行\*\*被测二进制"; then
    note_ok "执行门禁关闭（复核失败就不许执行）"
else
    note_xx "复核失败却仍然执行了二进制"
fi

echo "== 注入 6：GUI 因「OpenGL 2.0 driver」退出且没给 --gl-shim → blocked、仍失败 =="
D6="$TMP/d6"
make_pkg "$D6" ""
# powershell 桩只会回 key=value，产品的 stderr 得由我们放进 $WORK——所以这里用一个
# 直接写 stderr 文件的桩变体：把产品那行报错写进 -ErrFile，并报“窗口出来了但马上退出”。
cat >"$TMP/bin/powershell" <<'EOF'
#!/usr/bin/env bash
{
    printf 'ARGS:'
    for a in "$@"; do printf ' [%s]' "$a"; done
    printf '\n'
} >>"${PS_LOG:?}"
# 找到 -ErrFile 的下一个参数，往里写产品的那行报错（模拟无 OpenGL 2.0 的机器）。
prev=""
for a in "$@"; do
    if [ "$prev" = "-ErrFile" ]; then
        printf '错误：界面错误：The FemtoVG renderer requires an OpenGL 2.0 driver\n' >"$a"
    fi
    prev="$a"
done
# 真实场景：窗口出来了、进程 1 秒内就退出（退出码 1）。
echo "pid=4243"
echo "window=123456"
echo "window_after_s=1"
echo "alive_5s=no"
echo "exit_code=1"
echo "closed=already-gone"
EOF
chmod +x "$TMP/bin/powershell"
OUT6="$(run_accept --dist "$D6" 2>&1)"
RC6=$?
if [ "$RC6" -ne 0 ]; then
    note_ok "退出 ${RC6}（blocked 仍计入失败）"
else
    note_xx "无 OpenGL 2.0 却退出 0"
fi
if printf '%s' "$OUT6" | grep -q "blocked：本机无 OpenGL ≥2.0（不算通过）"; then
    note_ok "结论写明 blocked：本机无 OpenGL ≥2.0（不算通过）"
else
    note_xx "没写 blocked 结论"
    printf '%s\n' "$OUT6" | tail -n 12 >&2
fi
if printf '%s' "$OUT6" | grep -q "窗口进程 5s 内退出了"; then
    note_ok "GUI 失败项仍然计数（没被 blocked 文案吞掉）"
else
    note_xx "GUI 失败项不见了"
fi

echo "== 注入 7：给了 --gl-shim 时 GALLIUM_DRIVER=llvmpipe、工作目录是运行目录 =="
D7="$TMP/d7"
make_pkg "$D7" ""
# 这个桩会模拟 GUI 起得来（alive），并记录收到的参数。
cat >"$TMP/bin/powershell" <<'EOF'
#!/usr/bin/env bash
{
    printf 'ARGS:'
    for a in "$@"; do printf ' [%s]' "$a"; done
    printf '\n'
} >>"${PS_LOG:?}"
# 把 accept.sh 现场生成的 gui.ps1 里“设 GALLIUM_DRIVER”的那行找出来：
# 本机没有真 PowerShell，只能验证脚本内容（真正生效在 Windows 上）。
prev=""
for a in "$@"; do
    if [ "$prev" = "-File" ] && [ -f "$a" ]; then
        if grep -qF 'GALLIUM_DRIVER' "$a"; then
            echo "PS1_GALLIUM=yes" >>"${PS_LOG:?}"
        else
            echo "PS1_GALLIUM=no" >>"${PS_LOG:?}"
        fi
    fi
    prev="$a"
done
echo "pid=4242"
echo "window=123456"
echo "window_after_s=2"
echo "alive_5s=yes"
echo "closed=graceful"
echo "exit_code=0"
EOF
chmod +x "$TMP/bin/powershell"
: >"$TMP/ps.log"
OUT7="$(run_accept --dist "$D7" --gl-shim "$SHIM_FIX" 2>&1)"
RC7=$?
RUN7="$(run_dir_of "$OUT7")"
if printf '%s' "$OUT7" | grep -q "窗口进程 5s 后仍存活"; then
    note_ok "GUI 桩报存活 → 记为窗口存活（--version 在 Linux 上失败属预期）"
else
    note_xx "GUI 桩报存活却没记成存活（退出 ${RC7}）"
    printf '%s\n' "$OUT7" | tail -n 15 >&2
fi
PS_ARGS="$(sed -n 's/^ARGS://p' "$TMP/ps.log" | grep -F -- '-Exe' | head -n1)"
if printf '%s' "$PS_ARGS" | grep -qF -- "[-Exe] [${RUN7}/nova-desktop.exe]"; then
    note_ok "GUI 从运行目录里的 exe 启动（${RUN7}/nova-desktop.exe）"
else
    note_xx "GUI 没从运行目录启动：${PS_ARGS}"
fi
if printf '%s' "$PS_ARGS" | grep -qF -- "[-Gallium] [llvmpipe]"; then
    note_ok "GUI 子进程收到 GALLIUM_DRIVER=llvmpipe"
else
    note_xx "GUI 子进程没收到 llvmpipe：${PS_ARGS}"
fi
if printf '%s' "$PS_ARGS" | grep -qF -- "[-WorkDir] [${RUN7}]"; then
    note_ok "GUI 工作目录 = 运行目录"
else
    note_xx "GUI 工作目录不是运行目录：${PS_ARGS}"
fi
if grep -qF 'PS1_GALLIUM=yes' "$TMP/ps.log"; then
    note_ok "生成的 gui.ps1 里确实设了 GALLIUM_DRIVER"
else
    note_xx "gui.ps1 里没有设 GALLIUM_DRIVER（只在命令行传参不算数）"
fi
# 没注入时不能带 llvmpipe（否则等于偷偷依赖软件 GL）。
: >"$TMP/ps.log"
run_accept --dist "$D7" >/dev/null 2>&1
PS_ARGS_NOGL="$(sed -n 's/^ARGS://p' "$TMP/ps.log" | grep -F -- '-Exe' | head -n1)"
if printf '%s' "$PS_ARGS_NOGL" | grep -qF -- "[-Gallium] []"; then
    note_ok "不给 --gl-shim 时 -Gallium 为空（不设 GALLIUM_DRIVER）"
else
    note_xx "不给 --gl-shim 却设了 GALLIUM_DRIVER：${PS_ARGS_NOGL}"
fi

echo "== 结果 =="
if [ "$FAILED" -ne 0 ]; then
    echo "有红灯" >&2
    exit 1
fi
echo "全部绿灯"
