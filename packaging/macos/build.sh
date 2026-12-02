#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# macOS 原生包构建：下载固定哈希的 libmpv xcframework 集合 → 编译 nova-desktop →
# 组装 Nova.app（可执行文件 + 15 个框架 + 许可文件）→ 校验动态库闭包 → ad-hoc 签名
# → 出 dist/ 与 .sha256。
#
# 只做构建：不签名发布、不公证、不绕过任何系统保护。
# 签名用的是 **ad-hoc**（`codesign --sign -`，arm64 上不签就起不来），它**不是**
# 开发者证书签名，产物里会明确写出来；要变成 Developer ID + 公证是另一件事，不在本次范围。
#
# 真实 TMDB key 只从环境变量 NOVA_TMDB_KEY 读（只在受保护的发布步骤里注入），
# **本脚本永不打印 key**；`builtin` 模式额外确认它**已经**编进二进制字节里
# （key 走文件描述符喂 grep，不进 argv、不回显）。

set -euo pipefail

# --- key 作用域收口（必须在**第一条外部命令**之前，且只用 shell 内建） ---
# 外层可能带着 NOVA_TMDB_KEY（只在受保护的发布步骤里注入）。它不能留在环境里：
# 后面 curl / unzip / tar / cargo / rustc / python3 / shasum … 每一个子进程都会继承。
# 做法：
#   1. 先关掉 allexport——防调用方用 `bash -a` 跑本脚本，把私有变量自动导出；
#   2. 用**未导出的 shell 私有变量**接住它，再把环境里那份 unset 掉；
#   3. 之后只在两处明确交出去：builtin 校验的**文件描述符**对比（不进 argv）、
#      预取依赖之后的 `cargo build --locked --offline`（只给那一条命令的前缀赋值）；
#   4. 用完立刻 unset 销毁。
# 全程不用 export -p / printenv（会把 key 打进日志），grep 也绝不从 argv 拿 key。
set +a
NOVA_TMDB_KEY_PRIVATE="${NOVA_TMDB_KEY-}"
unset NOVA_TMDB_KEY

# 仓库根用 BASH_SOURCE 推成**绝对路径**：后面所有仓库内源文件（pins.lock、
# check-closure.sh、LICENSE、tmdb-logo.* …）都拼在 $ROOT 下，不靠「脚本开头 cd 过一次」
# 这种隐式 cwd。2026-12-02 的 run 46933681168 就是拿 cwd 猜源文件猜错的
# （tmdb-logo.* 根本不在仓库根目录），Windows 侧先红，macOS 同一写法必红。
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"

usage() {
    cat <<'USAGE'
usage: build.sh [--key-mode builtin|env|none] [--dist <dir>] [--arch arm64|universal]
                [--jobs <n>] [--print-pins] [--print-marker]

  --key-mode builtin   编译期注入 NOVA_TMDB_KEY（发布用；key 必须已在环境变量里）
  --key-mode env       编译期不注入 key，运行期由用户设置（默认）
  --key-mode none      不注入，并明确报告「没有内建 key」
  --arch arm64         Apple Silicon（默认，本次要验的架构）
  --arch universal     再编一份 x86_64 并 lipo 合并（**未验证**，只允许显式打开）
  --dist <dir>         输出目录（必须不存在或为空），默认 dist
  --jobs <n>           cargo 并发，默认 CARGO_BUILD_JOBS，再默认 9
USAGE
}

PIN_FILE="$ROOT/packaging/macos/pins.lock"
CHECK_CLOSURE="$ROOT/packaging/macos/check-closure.sh"
KEY_MODE="env"
DIST_DIR="dist"
ARCH="arm64"
JOBS="${CARGO_BUILD_JOBS:-9}"

pin() {
    local key="$1" value
    value="$(grep -E "^${key} " "$PIN_FILE" | cut -d' ' -f2-)"
    if [ -z "$value" ]; then
        echo "错误：pins.lock 里没有 ${key}" >&2
        exit 1
    fi
    printf '%s' "$value"
}

marker_for() {
    # `env` 模式下的 `tmdb_key_set` 表示**调用方给过**这个变量（capture 发生在脚本
    # 开头，环境里那份已经 unset），不表示它进了包——进包与否看 `tmdb_key_mode`。
    case "$1" in
    builtin) printf '{"tmdb_key_mode":"builtin","tmdb_key_set":true}' ;;
    env)
        if [ -n "${NOVA_TMDB_KEY_PRIVATE:-}" ]; then
            printf '{"tmdb_key_mode":"env","tmdb_key_set":true}'
        else
            printf '{"tmdb_key_mode":"env","tmdb_key_set":false}'
        fi
        ;;
    none) printf '{"tmdb_key_mode":"none","tmdb_key_set":false}' ;;
    *)
        echo "错误：--key-mode 只接受 builtin|env|none，收到 $1" >&2
        return 1
        ;;
    esac
}

while [ $# -gt 0 ]; do
    case "$1" in
    --key-mode)
        KEY_MODE="${2:?--key-mode 需要一个值}"
        shift 2
        ;;
    --dist)
        DIST_DIR="${2:?--dist 需要一个路径}"
        shift 2
        ;;
    --arch)
        ARCH="${2:?--arch 需要 arm64 或 universal}"
        shift 2
        ;;
    --jobs)
        JOBS="${2:?--jobs 需要一个数字}"
        shift 2
        ;;
    --print-pins)
        grep -E '^[a-z_0-9]+ ' "$PIN_FILE" || true
        # BSD/macOS 的 `wc -l` 会补空格（CI 上实测是 `asset_count       15`），
        # 所以不能拿它拼 key=value；用 awk 数行，两边都是 `asset_count 15`。
        grep -E '^asset ' "$PIN_FILE" | awk 'END { print "asset_count", NR }'
        exit 0
        ;;
    --print-marker)
        marker_for "$KEY_MODE"
        echo
        exit 0
        ;;
    --print-version)
        echo "错误：--print-version 已去掉；版本由 accept.sh 解包后跑 --version 报" >&2
        exit 1
        ;;
    -h | --help)
        usage
        exit 0
        ;;
    *)
        echo "错误：未知参数 $1" >&2
        usage >&2
        exit 1
        ;;
    esac
done

marker_for "$KEY_MODE" >/dev/null
case "$ARCH" in
arm64 | universal) ;;
*)
    echo "错误：--arch 只接受 arm64 或 universal，收到 ${ARCH}" >&2
    exit 1
    ;;
esac

# 先只验下载要用的工具：pin 核哈希是**纯本地门**，放在平台检查之前，
# 这样在非 macOS 的机器上也能红/绿测到它（不会真去解压、更不会编译）。
for tool in curl sha256sum unzip; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "错误：缺工具 ${tool}" >&2
        exit 1
    fi
done

if [ "$KEY_MODE" = "builtin" ] && [ -z "${NOVA_TMDB_KEY_PRIVATE:-}" ]; then
    echo "错误：--key-mode builtin 但环境里没有 NOVA_TMDB_KEY（key 只经 env 注入）" >&2
    exit 1
fi

if [ ! -d "$DIST_DIR" ]; then
    mkdir -p "$DIST_DIR"
elif [ -n "$(ls -A "$DIST_DIR" 2>/dev/null)" ]; then
    echo "错误：${DIST_DIR} 不为空——先清掉，避免旧产物和新产物混成一份" >&2
    exit 1
fi

echo "== 版本 =="
APP_VERSION="$(awk -F'"' '/^version/ { print $2; exit }' "$ROOT/Cargo.toml")"
[ -n "$APP_VERSION" ] || { echo "错误：读不出 Cargo.toml 的版本" >&2; exit 1; }
echo "APP_VERSION=${APP_VERSION}"

MPV_VERSION="$(pin mpv_version)"
MPV_TAG="$(pin mpv_tag)"
MPV_REPO="$(pin mpv_repo)"
MPV_MIN_MACOS="$(pin mpv_min_macos)"
CHECKSUMS_URL="$(pin checksums_url)"
CHECKSUMS_SHA256="$(pin checksums_sha256)"
ASSETS="$(grep -E '^asset ' "$PIN_FILE")"
ASSET_COUNT="$(printf '%s\n' "$ASSETS" | grep -c . || true)"
echo "LIBMPV=${MPV_VERSION}（${MPV_TAG}，${ASSET_COUNT} 个框架）"

WORK="$(mktemp -d)"
cleanup() { rm -rf "$WORK"; }
trap cleanup EXIT
CACHE_DIR="${NOVA_MPVCACHE:-$HOME/.cache/nova-mpv}"
mkdir -p "$CACHE_DIR"
DEPS_DIR="$WORK/deps"
MPV_DIR="$WORK/mpv"
mkdir -p "$DEPS_DIR" "$MPV_DIR"

# 取 sha256：macOS 自带 `shasum -a 256`，runner 也可能有 coreutils 的 `sha256sum`。
# 两者都能用，但必须真的有一个——缺了就明确红，绝不能默默跳过核哈希。
if command -v sha256sum >/dev/null 2>&1; then
    sha256_of() { sha256sum "$1" | cut -d' ' -f1; }
elif command -v shasum >/dev/null 2>&1; then
    sha256_of() { shasum -a 256 "$1" | cut -d' ' -f1; }
else
    echo "错误：缺 sha256 工具（sha256sum / shasum 都没有）" >&2
    exit 1
fi

echo "== 取框架（pin 核哈希 + checksums.txt 交叉核对） =="
# checksums.txt 允许走本地缓存：它自己也要对上 pin 里的 sha256，所以缓存不构成绕过，
# 只是让离线/限流时也能跑（测试用它避免联网）。
if [ -f "$CACHE_DIR/checksums.txt" ]; then
    cp "$CACHE_DIR/checksums.txt" "$WORK/checksums.txt"
    echo "用缓存的 checksums.txt（仍按 pin 核哈希）"
else
    curl -sSfL --retry 3 -o "$WORK/checksums.txt" "$CHECKSUMS_URL"
fi
GOT_CHECKSUMS_SHA256="$(sha256_of "$WORK/checksums.txt")"
if [ "$GOT_CHECKSUMS_SHA256" != "$CHECKSUMS_SHA256" ]; then
    echo "错误：checksums.txt 的 sha256=${GOT_CHECKSUMS_SHA256}，pin 要求 ${CHECKSUMS_SHA256}" >&2
    exit 1
fi
echo "checksums.txt 与 pins.lock 一致"

while IFS= read -r line; do
    [ -n "$line" ] || continue
    name="$(printf '%s' "$line" | awk '{ print $2 }')"
    want="$(printf '%s' "$line" | awk '{ print $3 }')"
    file="$CACHE_DIR/$name"
    if [ ! -f "$file" ]; then
        echo "下载 ${name}"
        curl -sSfL --retry 3 --retry-delay 2 -o "$file" \
            "https://github.com/${MPV_REPO}/releases/download/${MPV_TAG}/${name}"
    fi
    got="$(sha256_of "$file")"
    if [ "$got" != "$want" ]; then
        echo "错误：${name} 的 sha256=${got}，pin 要求 ${want}——不是 pin 里那份字节，拒绝继续" >&2
        exit 1
    fi
    upstream="$(grep -F " ${name}" "$WORK/checksums.txt" | awk '{ print $1 }' | head -n1 || true)"
    if [ "$upstream" != "$want" ]; then
        echo "错误：上游 checksums.txt 对 ${name} 给的是 '${upstream:-（没有这一行）}'，pin 要求 ${want}" >&2
        exit 1
    fi
    echo "核对通过 ${name}"
done <<<"$ASSETS"

# 到这里为止只用 curl/sha256sum（只验字节，不解压）；从这里开始才需要 macOS 专属工具。
case "$(uname -s)" in
Darwin) ;;
*)
    echo "错误：本脚本只在 macOS 上跑（uname: $(uname -s)）" >&2
    exit 1
    ;;
esac
if [ "$ARCH" = "arm64" ] && [ "$(uname -m)" != "arm64" ]; then
    echo "错误：--arch arm64 需要在 arm64 机器上跑（uname -m: $(uname -m)）" >&2
    exit 1
fi
for tool in cargo rustc python3 otool install_name_tool codesign file curl unzip; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "错误：缺工具 ${tool}" >&2
        exit 1
    fi
done

echo "== 解压 =="
while IFS= read -r line; do
    [ -n "$line" ] || continue
    name="$(printf '%s' "$line" | awk '{ print $2 }')"
    unzip -qo "$CACHE_DIR/$name" -d "$DEPS_DIR"
done <<<"$ASSETS"

echo "== 链接目录（头文件与链接同一个 NOVA_MPV_LIB_DIR） =="
MPV_FRAMEWORK_BIN="$(find "$DEPS_DIR" -path '*Mpv.xcframework*' -path '*Mpv.framework/Versions/A/Mpv' -type f | head -n1)"
if [ -z "$MPV_FRAMEWORK_BIN" ]; then
    echo "错误：解压后没找到 Mpv.framework 的二进制" >&2
    find "$DEPS_DIR" -maxdepth 4 | head -n 40 >&2
    exit 1
fi
cp "$MPV_FRAMEWORK_BIN" "$MPV_DIR/libmpv.dylib"
MPV_HEADERS_SRC="$(dirname "$MPV_FRAMEWORK_BIN")/../Headers"
if [ -d "$MPV_HEADERS_SRC" ]; then
    mkdir -p "$MPV_DIR/include/mpv"
    cp "$MPV_HEADERS_SRC"/*.h "$MPV_DIR/include/mpv/"
else
    echo "警告：xcframework 里没有头文件目录（${MPV_HEADERS_SRC}）——libmpv2-sys 用预生成绑定，仍能编译" >&2
fi
echo "MPV_DIR=${MPV_DIR}（libmpv.dylib + include/mpv/）"

echo "== 预取依赖（不带 key：联网只发生在这一步） =="
# 预取放在编译前、且此时环境里已经没有 key：后面 `--offline` 的编译不再碰网络，
# key 也只在那一条命令的前缀里出现一次。
cargo fetch --locked --target aarch64-apple-darwin
if [ "$ARCH" = "universal" ]; then
    cargo fetch --locked --target x86_64-apple-darwin
fi

echo "== 编译 nova-app（--release，--locked --offline） =="
export NOVA_MPV_LIB_DIR="$MPV_DIR"
# -L 是 NOVA_MPV_LIB_DIR 的等价兜底（本分支可能还没合入 nova-playback-mpv 的 build.rs）；
# rpath 指向 .app 里的 Frameworks，运行期由 dyld 按 @executable_path 找。
export RUSTFLAGS="${RUSTFLAGS:-} -L native=$MPV_DIR -C link-arg=-Wl,-rpath,@executable_path/../Frameworks"
TARGET_DIR="${CARGO_TARGET_DIR:-target}"
RUST_TARGET="aarch64-apple-darwin"
if [ "$ARCH" = "universal" ]; then
    rustup target add aarch64-apple-darwin x86_64-apple-darwin >/dev/null 2>&1 || true
fi
# key 只以**命令前缀赋值**交给这一条 cargo：cargo 及其子进程拿得到，命令一结束就
# 从环境里消失；不 export 到脚本作用域，不写进 argv。
run_cargo_build() {
    if [ "$KEY_MODE" = "builtin" ]; then
        NOVA_TMDB_KEY="$NOVA_TMDB_KEY_PRIVATE" cargo build "$@"
    else
        cargo build "$@"
    fi
}
run_cargo_build --release --locked --offline -p nova-app --target "$RUST_TARGET" -j "$JOBS"
if [ "$ARCH" = "universal" ]; then
    echo "（universal：再编 x86_64——**未验证的架构**，只在显式 --arch universal 时做）"
    run_cargo_build --release --locked --offline -p nova-app --target x86_64-apple-darwin -j "$JOBS"
fi
# 编译结束**不**在这里销毁私有副本：后面的 key 落点检查（builtin 的文件描述符对比）
# 与 build-report 的非敏感 marker 还要用它；用完在脚本末尾统一销毁。

echo "== 组装 Nova.app（落在暂存目录，最后只出命名包） =="
APP="$WORK/Nova.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Frameworks" "$APP/Contents/Resources"
if [ "$ARCH" = "universal" ]; then
    lipo -create \
        "$TARGET_DIR/aarch64-apple-darwin/release/nova-desktop" \
        "$TARGET_DIR/x86_64-apple-darwin/release/nova-desktop" \
        -output "$APP/Contents/MacOS/nova-desktop"
else
    install -m 0755 "$TARGET_DIR/$RUST_TARGET/release/nova-desktop" \
        "$APP/Contents/MacOS/nova-desktop"
fi
install -m 0644 "$ROOT/LICENSE" "$APP/Contents/Resources/LICENSE"
install -m 0644 "$ROOT/crates/nova-ui/ui/assets/tmdb-logo.NOTICE" \
    "$APP/Contents/Resources/tmdb-logo.NOTICE"
install -m 0644 "$ROOT/crates/nova-ui/ui/assets/tmdb-logo.svg" \
    "$APP/Contents/Resources/tmdb-logo.svg"

FRAMEWORK_COUNT=0
while IFS= read -r fw; do
    cp -R "$fw" "$APP/Contents/Frameworks/"
    FRAMEWORK_COUNT=$((FRAMEWORK_COUNT + 1))
done < <(find "$DEPS_DIR" -name '*.framework' -type d | sort)
if [ "$FRAMEWORK_COUNT" -eq 0 ]; then
    echo "错误：一个框架都没解出来" >&2
    exit 1
fi
echo "框架 ${FRAMEWORK_COUNT} 个"

cat >"$APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleName</key><string>Nova</string>
	<key>CFBundleDisplayName</key><string>Nova</string>
	<key>CFBundleIdentifier</key><string>dev.nova.app</string>
	<key>CFBundleExecutable</key><string>nova-desktop</string>
	<key>CFBundlePackageType</key><string>APPL</string>
	<key>CFBundleShortVersionString</key><string>${APP_VERSION}</string>
	<key>CFBundleVersion</key><string>${APP_VERSION}</string>
	<key>LSMinimumSystemVersion</key><string>${MPV_MIN_MACOS}</string>
	<key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
EOF

echo "== 去掉构建机残留 rpath，确认运行期 rpath =="
# 上游框架里带着 Nix 构建机的 /nix/store/… 搜索路径：用户机器上永远不存在，
# 留着只会让人误以为包依赖 Nix，删掉（属于打包变换，输入哈希仍以 pins.lock 为准）。
# 只碰 Mach-O：框架里还有头文件、plist，otool 对它们只会报错。
MACHOS=()
while IFS= read -r f; do
    if file -b "$f" | grep -q 'Mach-O'; then
        MACHOS+=("$f")
    fi
done < <(find "$APP/Contents" -type f | sort)
if [ "${#MACHOS[@]}" -eq 0 ]; then
    echo "错误：包里一个 Mach-O 都没找到" >&2
    exit 1
fi

STRIPPED=0
for fwbin in "${MACHOS[@]}"; do
    while IFS= read -r rpath; do
        case "$rpath" in
        /nix/store/*)
            if install_name_tool -delete_rpath "$rpath" "$fwbin" 2>/dev/null; then
                STRIPPED=$((STRIPPED + 1))
            fi
            ;;
        esac
    done < <(otool -l "$fwbin" | awk '/ LC_RPATH /{getline; print $2}')
done
echo "删除 /nix/store rpath ${STRIPPED} 处（Mach-O ${#MACHOS[@]} 个）"

EXE="$APP/Contents/MacOS/nova-desktop"
if ! otool -l "$EXE" | grep -q '@executable_path/../Frameworks'; then
    echo "错误：可执行文件里没有 @executable_path/../Frameworks 的 rpath" >&2
    exit 1
fi

echo "== 动态库闭包 =="
if ! bash "$CHECK_CLOSURE" --bundle "$APP/Contents" "${MACHOS[@]}"; then
    echo "错误：闭包不完整，拒绝出包" >&2
    exit 1
fi

echo "== ad-hoc 签名（不是 Developer ID） =="
# arm64 上没有签名的 Mach-O 会被内核直接拒绝执行；ad-hoc（`--sign -`）只是本机自签，
# 不含发布者身份、不可公证、不会让 Gatekeeper 认可从网上下载的包。
SIGN_LOG="$WORK/codesign.log"
: >"$SIGN_LOG"
while IFS= read -r fw; do
    codesign --force --sign - "$fw" >>"$SIGN_LOG" 2>&1
done < <(find "$APP/Contents/Frameworks" -maxdepth 1 -name '*.framework' | sort)
codesign --force --sign - "$APP" >>"$SIGN_LOG" 2>&1
if ! codesign --verify --strict --verbose=2 "$APP" >>"$SIGN_LOG" 2>&1; then
    echo "错误：codesign --verify 没过：" >&2
    cat "$SIGN_LOG" >&2
    exit 1
fi
SIG_INFO="$(codesign -dv "$APP" 2>&1 || true)"
echo "$SIG_INFO" | sed -n '1,8p'
if ! printf '%s' "$SIG_INFO" | grep -q "Signature=adhoc"; then
    echo "错误：签名不是 adhoc——本次只允许 ad-hoc，绝不能混进发布者证书" >&2
    exit 1
fi

echo "== key 落点检查（内建 key 必须在二进制里） =="
# 注入方式（已核对 crates/nova-app）：build.rs 读 NOVA_TMDB_KEY、按 tmdb_key_shape 校验
# 形状（**不回显值/长度/前缀**），`src/tmdb_key.rs` 用 `option_env!("NOVA_TMDB_KEY")`
# 取值并 `str::trim()`；空白 = 不内置。所以 builtin 模式下 key **必须**能在二进制里
# 找到——找不到就说明注入根本没发生，包是错的。
# 对齐 release.yml 的「Verify key in AppImage」：key 只经进程替换喂给 grep（文件描述符），
# 不进 argv、不回显。builtin 之外的模式不查二进制（那两个模式本来就不注入）。
if [ "$KEY_MODE" = "builtin" ]; then
    key="${NOVA_TMDB_KEY_PRIVATE:-}"
    key="${key#"${key%%[![:space:]]*}"}"
    key="${key%"${key##*[![:space:]]}"}"
    if [ -z "$key" ]; then
        echo "::error::--key-mode builtin 但 NOVA_TMDB_KEY 是空白" >&2
        exit 1
    fi
    if ! grep -qF -f <(printf '%s' "$key") "$EXE"; then
        echo "::error::二进制里没有当前的 TMDB_KEY——内建 key 必须在包里，这正是内建的含义" >&2
        exit 1
    fi
    echo "内建 key 已在二进制里（不回显值、不回显长度）"
    unset key
fi

echo "== 打命名包 =="
PKG_NAME="nova-${APP_VERSION}-macos-${ARCH}.tar.gz"
DIST_ABS="$(cd "$DIST_DIR" && pwd)"
# 包内附 SHA256SUMS（覆盖 Nova.app 的每个文件），包外另出 .sha256。
(cd "$WORK" && find Nova.app -type f | sort | while IFS= read -r f; do
    shasum -a 256 "$f"
done >SHA256SUMS)
if ! (cd "$WORK" && tar -czf "$DIST_ABS/$PKG_NAME" Nova.app SHA256SUMS); then
    echo "错误：打 tar.gz 失败" >&2
    exit 1
fi
if [ ! -f "$DIST_DIR/$PKG_NAME" ]; then
    echo "错误：$DIST_DIR/$PKG_NAME 没生成" >&2
    exit 1
fi
(cd "$DIST_DIR" && shasum -a 256 "$PKG_NAME" >"${PKG_NAME}.sha256")

echo "== 非敏感标记与报告 =="
MARKER="$(marker_for "$KEY_MODE")"
echo "$MARKER"
REPORT="$DIST_DIR/build-report.txt"
{
    echo "nova-macos-${ARCH} 构建报告（非敏感：不含 key 的值/长度/前缀）"
    echo "version=${APP_VERSION}"
    echo "target=$RUST_TARGET"
    echo "package=${PKG_NAME}"
    echo "libmpv=${MPV_VERSION}"
    echo "libmpv_builder=$(pin mpv_repo)@$(pin mpv_tag)"
    echo "libmpv_source=$(pin mpv_source_repo)@$(pin mpv_source_tag)"
    echo "builder_input_rev=$(pin mpv_source_rev)"
    echo "frameworks=${FRAMEWORK_COUNT}"
    echo "rpath_stripped_nix=${STRIPPED}"
    echo "key_marker=${MARKER}"
    echo "signature=ad-hoc（codesign --sign -，非 Developer ID、未公证）"
    echo "runner_label=macos-15"
} >"$REPORT"
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
    {
        echo "### macOS ${ARCH} 原生包（未发布，仅 artifact）"
        echo ""
        echo "- 包：\`${PKG_NAME}\` + \`${PKG_NAME}.sha256\`"
        echo "- 版本：${APP_VERSION}"
        echo "- libmpv：${MPV_VERSION}（$(pin mpv_repo)@$(pin mpv_tag)，${FRAMEWORK_COUNT} 个框架随包）"
        echo "- 架构：${ARCH}$([ "$ARCH" = "universal" ] && echo '（x86_64 部分**未验证**）')"
        echo "- key 标记（非敏感）：\`${MARKER}\`（本次无密钥预检，不接 secrets）"
        echo "- 签名：**ad-hoc**（\`codesign --sign -\`），不是 Developer ID、未公证"
        echo "- 依赖源：$(pin mpv_source_repo)@$(pin mpv_source_tag)；builder $(pin mpv_repo)@$(pin mpv_tag)"
    } >>"$GITHUB_STEP_SUMMARY"
fi

echo "完成：$DIST_DIR/$PKG_NAME + ${PKG_NAME}.sha256 + build-report.txt"

# 最后一处使用已经结束：销毁私有副本（它全程未导出，子进程从来都看不到）。
unset NOVA_TMDB_KEY_PRIVATE
