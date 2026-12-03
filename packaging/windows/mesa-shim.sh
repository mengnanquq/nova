#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# Mesa 软件 GL（llvmpipe）的获取与核哈希——**只给验收用**，不随包分发。
#
# 为什么：GitHub 的 windows runner 没有 GPU，系统 OpenGL 只有 GDI 的 1.1，产品的
# FemtoVG 渲染器要求 OpenGL ≥ 2.0，GUI 起来 1 秒内就退出（退出码 1）。验收要在
# runner 上真的把窗口跑起来，只能在**运行副本**里放一份 Mesa llvmpipe。
#
#   fetch     按 packaging/windows/mesa-pins.lock 下载归档（或复用缓存件），
#             先核 sha256，再解出 x64 目录里的 mesa_dlls 到 --out。
#   verify    只校验已解出来的 shim 目录（缺 DLL / 多出别的 DLL / pin 形状不对都红）。
#
# 缓存命中规则：缓存目录里存在与 URL basename 同名的文件就直接用它，仍然核 sha256
# （下载件被换掉也会被拦下）。没有缓存才联网。
#
# 退出码：0 成功；1 校验失败 / 下载失败；2 用法或环境错误。
#
# 用法：
#   mesa-shim.sh fetch --out <dir> [--cache <dir>] [--pins <file>]
#   mesa-shim.sh verify --dir <dir> [--pins <file>]
#   mesa-shim.sh version [--pins <file>]      # 打印 mesa_version（给 accept.sh 用）

set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."

PINS="packaging/windows/mesa-pins.lock"
PIN_KEYS="mesa_version mesa_release mesa_asset mesa_url mesa_sha256 mesa_archive_dir mesa_dlls"

die() {
    printf '错误：%s\n' "$1" >&2
    exit "${2:-1}"
}

usage() {
    cat <<'USAGE'
usage: mesa-shim.sh fetch --out <dir> [--cache <dir>] [--pins <file>]
       mesa-shim.sh verify --dir <dir> [--pins <file>]
       mesa-shim.sh version [--pins <file>]
USAGE
    exit 2
}

# pin <键>：只认第一个匹配行；值不含空白（mesa_dlls 是空格分隔的清单，整行取出）。
pin() {
    awk -v k="$1" '$1 == k { $1 = ""; sub(/^ /, ""); print; exit }' "$PINS"
}

load_pins() {
    [ -f "$PINS" ] || die "缺 pin 文件：${PINS}" 2
    local key value
    for key in $PIN_KEYS; do
        value="$(pin "$key")"
        [ -n "$value" ] || die "pin 文件缺 ${key}：${PINS}" 2
    done
    MESA_VERSION="$(pin mesa_version)"
    MESA_RELEASE="$(pin mesa_release)"
    MESA_ASSET="$(pin mesa_asset)"
    MESA_URL="$(pin mesa_url)"
    MESA_SHA256="$(pin mesa_sha256)"
    MESA_ARCHIVE_DIR="$(pin mesa_archive_dir)"
    MESA_DLLS="$(pin mesa_dlls)"
}

# pin 形状：URL 固定 tag、资产名与版本一致、sha256 是 64 位小写十六进制、
# DLL 清单非空且都是 .dll。形状不对就别往下走——放宽比对是最危险的做法。
check_pin_shape() {
    case "$MESA_SHA256" in
    *[!0-9a-f]* | "") die "mesa_sha256 不是 64 位小写十六进制：${MESA_SHA256}" 2 ;;
    esac
    [ "${#MESA_SHA256}" -eq 64 ] || die "mesa_sha256 长度不是 64：${#MESA_SHA256}" 2
    case "$MESA_URL" in
    https://github.com/pal1000/mesa-dist-win/releases/download/*) ;;
    *) die "mesa_url 必须指向 pal1000/mesa-dist-win 的固定 release：${MESA_URL}" 2 ;;
    esac
    case "$MESA_URL" in
    */releases/latest/*) die "mesa_url 不能用 releases/latest（字节会变）：${MESA_URL}" 2 ;;
    esac
    case "$MESA_ASSET" in
    *"-${MESA_RELEASE}-release-msvc.7z") ;;
    *) die "mesa_asset 与 mesa_release 不一致（要 release-msvc）：${MESA_ASSET}" 2 ;;
    esac
    case "$MESA_URL" in
    */"${MESA_ASSET}") ;;
    *) die "mesa_url 的 basename 与 mesa_asset 不一致：${MESA_URL}" 2 ;;
    esac
    case "$MESA_URL" in
    */"${MESA_RELEASE}"/"${MESA_ASSET}") ;;
    *) die "mesa_url 的 tag 与 mesa_release 不一致：${MESA_URL}" 2 ;;
    esac
    [ -n "$MESA_ARCHIVE_DIR" ] || die "mesa_archive_dir 为空" 2
    [ -n "$MESA_DLLS" ] || die "mesa_dlls 为空" 2
    local dll
    for dll in $MESA_DLLS; do
        case "$dll" in
        *.dll) ;;
        *) die "mesa_dlls 里有非 .dll 项：${dll}" 2 ;;
        esac
    done
    return 0
}

sha256_of() {
    sha256sum "$1" | awk '{ print $1 }'
}

# 解出来的 shim 目录必须**正好**是 pin 里那几份 DLL：缺一个红，多出别的 DLL 也红
# （多出来就说明注入面扩大了，不是本脚本想要的样子）。
verify_dir() {
    local dir="$1" dll missing=0 extra
    [ -d "$dir" ] || die "shim 目录不存在：${dir}"
    for dll in $MESA_DLLS; do
        if [ ! -f "$dir/$dll" ]; then
            printf 'xx   shim 缺 %s：%s\n' "$dll" "$dir" >&2
            missing=1
        fi
    done
    for extra in "$dir"/*.dll; do
        [ -f "$extra" ] || continue
        case " $(printf '%s' "$MESA_DLLS") " in
        *" $(basename "$extra") "*) ;;
        *)
            printf 'xx   shim 里有 pin 之外的 DLL：%s\n' "$(basename "$extra")" >&2
            missing=1
            ;;
        esac
    done
    [ "$missing" -eq 0 ] || return 1
    printf 'OK   shim 齐全：%s（Mesa %s）\n' "$(printf '%s' "$MESA_DLLS" | tr ' ' ',')" "$MESA_VERSION"
    return 0
}

cmd_version() {
    while [ $# -gt 0 ]; do
        case "$1" in
        --pins) PINS="${2:?--pins 需要一个路径}"; shift 2 ;;
        *) usage ;;
        esac
    done
    load_pins
    check_pin_shape
    printf '%s\n' "$MESA_VERSION"
}

cmd_verify() {
    local dir=""
    while [ $# -gt 0 ]; do
        case "$1" in
        --dir) dir="${2:?--dir 需要一个路径}"; shift 2 ;;
        --pins) PINS="${2:?--pins 需要一个路径}"; shift 2 ;;
        *) usage ;;
        esac
    done
    [ -n "$dir" ] || usage
    load_pins
    check_pin_shape
    verify_dir "$dir"
}

cmd_fetch() {
    local out="" cache=""
    while [ $# -gt 0 ]; do
        case "$1" in
        --out) out="${2:?--out 需要一个路径}"; shift 2 ;;
        --cache) cache="${2:?--cache 需要一个路径}"; shift 2 ;;
        --pins) PINS="${2:?--pins 需要一个路径}"; shift 2 ;;
        *) usage ;;
        esac
    done
    [ -n "$out" ] || usage
    load_pins
    check_pin_shape

    local work
    work="$(mktemp -d)"
    # shellcheck disable=SC2064
    trap "rm -rf '$work'" EXIT

    local archive=""
    if [ -n "$cache" ] && [ -f "$cache/$MESA_ASSET" ]; then
        archive="$cache/$MESA_ASSET"
        echo "复用缓存件：$archive"
    else
        command -v curl >/dev/null 2>&1 || die "缺 curl，下载不了 Mesa" 2
        archive="$work/$MESA_ASSET"
        echo "下载 Mesa：$MESA_URL"
        curl -fL --retry 3 --retry-delay 2 --connect-timeout 30 -o "$archive" "$MESA_URL" ||
            die "下载失败：${MESA_URL}"
        if [ -n "$cache" ]; then
            mkdir -p "$cache" && cp "$archive" "$cache/$MESA_ASSET" || true
        fi
    fi

    local got
    got="$(sha256_of "$archive")"
    if [ "$got" != "$MESA_SHA256" ]; then
        die "Mesa 归档的 sha256 不是 pin 里那份字节：期望 ${MESA_SHA256}，实际 ${got}（文件：${archive}；如果是缓存件，删掉它重试）"
    fi
    echo "OK   Mesa 归档 sha256 与 pin 一致：${got}"

    command -v 7z >/dev/null 2>&1 || die "缺 7z，解不了 Mesa 归档" 2
    local raw="$work/raw"
    mkdir -p "$raw"
    7z x -y -o"$raw" "$archive" >/dev/null || die "解压 Mesa 归档失败：${archive}"
    local src="$raw/$MESA_ARCHIVE_DIR"
    [ -d "$src" ] || die "Mesa 归档里没有 ${MESA_ARCHIVE_DIR}/ 目录（布局变了？）"

    mkdir -p "$out"
    local dll
    for dll in $MESA_DLLS; do
        [ -f "$src/$dll" ] || die "Mesa 归档 ${MESA_ARCHIVE_DIR}/ 里没有 ${dll}"
        cp "$src/$dll" "$out/$dll"
    done
    verify_dir "$out" || exit 1
    printf 'OK   Mesa %s shim 就绪：%s\n' "$MESA_VERSION" "$out"
    printf '%s\n' "$MESA_VERSION" >"$out/mesa-version.txt"
}

[ $# -gt 0 ] || usage
command="$1"
shift
case "$command" in
fetch) cmd_fetch "$@" ;;
verify) cmd_verify "$@" ;;
version) cmd_version "$@" ;;
*) usage ;;
esac
