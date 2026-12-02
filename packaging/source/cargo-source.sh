#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 用 Cargo.lock 导出准确的 Rust 依赖源码（cargo vendor），逐 crate 校验 checksum，
# 并保存每个 crate 的许可证文件/公共正文。
#
#   cargo-source.sh --project <源码树> --out <目录> --work <目录> \
#                   [--cargo-home <已有 cargo home>] [--spdx-dir <目录>]
#
# 安全：
#   - 只用 `cargo vendor --locked`，不复制整个 ~/.cargo，也不把 CARGO_HOME 打进归档；
#   - 不复制 target/、.git/、临时目录；
#   - 许可证正文来自 crate 自带文件或 packaging/source/spdx/、/usr/share/common-licenses；
#     缺正文 fail closed。

set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
PROJECT=""
OUT=""
WORK=""
CARGO_HOME_OPT=""
SPDX_DIR="$SCRIPT_DIR/spdx"

log() { printf '==> %s\n' "$*" >&2; }
die() { printf 'xx cargo：%s\n' "$*" >&2; exit 1; }

while [[ $# -gt 0 ]]; do
  case "$1" in
    --project) PROJECT="$2"; shift 2 ;;
    --out) OUT="$2"; shift 2 ;;
    --work) WORK="$2"; shift 2 ;;
    --cargo-home) CARGO_HOME_OPT="$2"; shift 2 ;;
    --spdx-dir) SPDX_DIR="$2"; shift 2 ;;
    -h|--help) sed -n '2,20p' "$0"; exit 0 ;;
    *) die "未知参数 $1" ;;
  esac
done

[[ -d "$PROJECT" && -n "$OUT" && -n "$WORK" ]] || die "需要 --project/--out/--work"
[[ -f "$PROJECT/Cargo.lock" ]] || die "$PROJECT 缺 Cargo.lock"
command -v cargo >/dev/null 2>&1 || die "找不到 cargo"
command -v python3 >/dev/null 2>&1 || die "找不到 python3"

mkdir -p "$OUT" "$WORK"

if [[ -n "$CARGO_HOME_OPT" ]]; then
  export CARGO_HOME="$CARGO_HOME_OPT"
else
  export CARGO_HOME="$WORK/cargo-home"
  mkdir -p "$CARGO_HOME"
fi
export CARGO_NET_RETRY=3
export CARGO_HTTP_TIMEOUT=60
export CARGO_BUILD_JOBS=3

VENDOR="$WORK/vendor"
rm -rf "$VENDOR"
log "cargo vendor（--locked --versioned-dirs）"
if ! (cd "$PROJECT" && cargo vendor --locked --versioned-dirs "$VENDOR") \
    >"$WORK/cargo-vendor.log" 2>&1; then
  tail -40 "$WORK/cargo-vendor.log" >&2 || true
  die "cargo vendor 失败"
fi

# 合并仓库内 SPDX 正文与宿主已有的 SPDX 目录；公共许可证由 verify_vendor 单独找。
SPDX_MERGED="$WORK/spdx"
rm -rf "$SPDX_MERGED"
mkdir -p "$SPDX_MERGED"
cp -a "$SPDX_DIR/." "$SPDX_MERGED/" 2>/dev/null || true
if [[ -d /usr/share/licenses/spdx ]]; then
  cp -a /usr/share/licenses/spdx/. "$SPDX_MERGED/" 2>/dev/null || true
fi

COMMON="/usr/share/common-licenses"
python3 "$SCRIPT_DIR/verify_vendor.py" \
  --lock "$PROJECT/Cargo.lock" \
  --vendor "$VENDOR" \
  --licenses "$OUT/rust-licenses" \
  --index "$OUT/rust-crates.tsv" \
  --spdx-dir "$SPDX_MERGED" \
  --common-licenses "$COMMON" || die "Cargo 依赖校验/许可证收集失败"

rm -rf "$OUT/vendor"
mv "$VENDOR" "$OUT/vendor"
cp -p "$PROJECT/Cargo.lock" "$OUT/Cargo.lock"
cp -p "$PROJECT/Cargo.toml" "$OUT/Cargo.toml"
[[ -f "$PROJECT/rust-toolchain.toml" ]] && cp -p "$PROJECT/rust-toolchain.toml" "$OUT/"

{
  printf 'cargo %s\n' "$(cargo -V)"
  printf 'rustc %s\n' "$(rustc -V)"
  printf '\n== rustc -vV ==\n'
  rustc -vV
} >"$OUT/toolchain.txt" 2>&1 || true

locked_sha=$(sha256sum "$PROJECT/Cargo.lock" | awk '{print $1}')
crate_count=$(grep -vc '^#' "$OUT/rust-crates.tsv" || true)
python3 - "$OUT/CARGO-INFO.json" "$locked_sha" "$crate_count" "$PROJECT/Cargo.lock" <<'PY'
import datetime, json, sys
out, sha, count, lock = sys.argv[1:]
json.dump({
    "format": 1,
    "lockfile": "Cargo.lock",
    "lockfile_sha256": sha,
    "vendored_crates": int(count),
    "vendor_layout": "vendor/<name>-<version>",
    "source": "crates.io registry (Cargo.lock source/checksum)",
    "note": "每个 crate 的 package checksum 与文件 sha256 已用 verify_vendor.py 重算核对",
    "resolved_at": datetime.datetime.now(datetime.UTC).strftime("%Y-%m-%dT%H:%M:%SZ"),
}, open(out, "w", encoding="utf-8"), indent=2, ensure_ascii=False)
open(out, "a", encoding="utf-8").write("\n")
PY

# 不允许构建目录混进 Rust 源码归档。target 只拦归档根目录（crate 源码里可能
# 确实有名为 target 的子目录，如 cc-1.11.3/src/target，不能误删/误判）。
[[ -e "$OUT/target" ]] && die "Rust 归档根目录出现 target"
[[ -e "$OUT/.cargo" ]] && die "Rust 归档根目录出现 .cargo"
# crate 自身可能带 .cargo/config 等文件（已由 .cargo-checksum.json 校验），
# 不算“把宿主 ~/.cargo 全目录打进来”；只拒绝任何 .git。
if find "$OUT" -name .git -print -quit | grep -q .; then
  die "Rust 归档里出现 .git"
fi

log "Rust 依赖源码就绪：$crate_count 个 crate"
