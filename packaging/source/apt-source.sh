#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 在 Debian/Ubuntu（发布基线 noble）里，把 bundled-libraries.txt 的每个库解析成
# 准确的 dpkg 源码包，取回 .dsc + 上游 tarball + debian 补丁 + 许可证正文；
# 同时归档构建工具（appimagetool / squashfs-tools）与可选的宿主运行时来源。
#
# 设计约束：
#   - 只从 apt 包管理器取源；不访问清单里的任意 URL。允许的 apt host 在 allowlist.txt。
#   - 包/版本查不到、源码版本对不上、.dsc 文件 hash 不符、缺 copyright、缺公共许可证
#     正文、补丁目录损坏、工具 pin 不匹配——全部 fail closed，不产出半个归档。
#   - 不读/不打印 NOVA_TMDB_KEY 等凭证；不执行维护者脚本（不 build，只 dpkg-source -x）。
#
# 用法（通常由 collect.sh 调用）：
#   apt-source.sh --manifest <规范化清单> --out <目录> --work <目录> \
#                 --suite noble [--tools tools.lock] [--no-tools] \
#                 [--tool-binary name=path] [--runtime-file path] \
#                 [--runtime-binary path] [--include-host-runtime-sources]
#
# 输出目录布局：
#   apt/<src>-<ver>/{*.dsc,*.orig.tar.*,*.debian.tar.*,patches/,copyright,
#                    binary-copyright/,SOURCE-INFO.json}
#   tools/<name>/{TOOL-INFO.json,source/,licenses/}      # git 工具（type2-runtime 另含 runtime）
#   tools/<name>/TOOL-INFO.json                          # apt/record 工具（源在 apt/ 下）
#   licenses/common/<license>.txt                        # 实际正文，不是路径引用
#   runtime-libraries.tsv                                # 宿主运行时（可选）
#   runtime/...                                           # 宿主运行时源码（可选）

set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)

MANIFEST=""
OUT=""
WORK=""
SUITE="noble"
MIRROR=""
ALLOWLIST="$SCRIPT_DIR/allowlist.txt"
TOOLS="$SCRIPT_DIR/tools.lock"
NO_TOOLS=0
REQUIRE_INSTALLED=1
RUNTIME_BINARY=""
RUNTIME_FILE=""
HOST_LIBS="$SCRIPT_DIR/../appimage/host-libs.txt"
INCLUDE_HOST_SOURCES=0
declare -a TOOL_BINARIES=()

log() { printf '==> %s\n' "$*" >&2; }
die() { printf 'xx apt：%s\n' "$*" >&2; exit 1; }

while [[ $# -gt 0 ]]; do
  case "$1" in
    --manifest) MANIFEST="$2"; shift 2 ;;
    --out) OUT="$2"; shift 2 ;;
    --work) WORK="$2"; shift 2 ;;
    --suite) SUITE="$2"; shift 2 ;;
    --apt-mirror) MIRROR="$2"; shift 2 ;;
    --allowlist) ALLOWLIST="$2"; shift 2 ;;
    --tools) TOOLS="$2"; shift 2 ;;
    --no-tools) NO_TOOLS=1; shift ;;
    --allow-uninstalled) REQUIRE_INSTALLED=0; shift ;;
    --tool-binary) TOOL_BINARIES+=("$2"); shift 2 ;;
    --runtime-file) RUNTIME_FILE="$2"; shift 2 ;;
    --runtime-binary) RUNTIME_BINARY="$2"; shift 2 ;;
    --host-libs) HOST_LIBS="$2"; shift 2 ;;
    --include-host-runtime-sources) INCLUDE_HOST_SOURCES=1; shift ;;
    -h|--help) sed -n '2,40p' "$0"; exit 0 ;;
    *) die "未知参数 $1" ;;
  esac
done

[[ -n "$MANIFEST" && -n "$OUT" && -n "$WORK" ]] || die "需要 --manifest/--out/--work"
[[ -f "$MANIFEST" ]] || die "清单不存在：$MANIFEST"
[[ -f "$ALLOWLIST" ]] || die "allowlist 不存在：$ALLOWLIST"
if [[ -n "$RUNTIME_FILE" ]]; then
  [[ -f "$RUNTIME_FILE" ]] || die "找不到 --runtime-file：$RUNTIME_FILE"
fi

# ---------------------------------------------------------------------------
# 0) 输出目录：先写 staging，全部成功后才原子换到 --out
# ---------------------------------------------------------------------------
mkdir -p "$(dirname -- "$OUT")" "$WORK"
if [[ -e "$OUT" && -n "$(find "$OUT" -mindepth 1 -maxdepth 1 -print -quit 2>/dev/null)" ]]; then
  die "输出目录非空：$OUT"
fi
STAGE="$OUT.tmp.$$"
rm -rf "$STAGE"
mkdir -p "$STAGE/apt" "$STAGE/tools" "$STAGE/licenses/common"
cleanup() { rm -rf "$STAGE"; }
trap cleanup EXIT

mkdir -p "$WORK/logs" "$WORK/download" "$WORK/git"

# ---------------------------------------------------------------------------
# 1) 依赖 + deb-src
# ---------------------------------------------------------------------------
ensure_apt_deps() {
  local missing=0 c
  for c in apt-get apt-cache dpkg-query dpkg-source python3 sha256sum; do
    command -v "$c" >/dev/null 2>&1 || missing=1
  done
  if [[ "$missing" == "1" ]]; then
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -qq
    apt-get install -y -qq --no-install-recommends \
      dpkg-dev python3 xz-utils ca-certificates git >/dev/null
  fi
}

ensure_deb_src() {
  if apt-cache showsrc mpv >/dev/null 2>&1; then
    return 0
  fi
  log "配置 deb-src（从现有二进制源派生，suite=${SUITE}）"
  local list=/etc/apt/sources.list.d/nova-source-deb-src.list
  : >"$list"
  while IFS='|' read -r ident site release component; do
    [[ "$ident" == "Packages" ]] || continue
    [[ -n "$site" && -n "$release" && -n "$component" ]] || continue
    case "$site" in
      http://*|https://*) ;;
      *) die "apt 源不是 http(s)：$site" ;;
    esac
    printf 'deb-src %s %s %s\n' "$site" "$release" "$component" >>"$list"
  done < <(apt-get indextargets --format '$(IDENTIFIER)|$(SITE)|$(RELEASE)|$(COMPONENT)')
  sort -u -o "$list" "$list"
  [[ -s "$list" ]] || die "无法从现有 apt 源派生 deb-src"
  apt-get update -qq
  apt-cache showsrc mpv >/dev/null 2>&1 || die "deb-src 已配置但仍读不到 Sources 索引（suite=${SUITE}）"
}

check_apt_hosts() {
  python3 - "$ALLOWLIST" <<'PY'
import subprocess, sys
from urllib.parse import urlsplit
allowed = set()
for line in open(sys.argv[1], encoding="utf-8"):
    line = line.strip()
    if line and not line.startswith("#"):
        p = line.split()
        if len(p) == 2 and p[0] == "apt":
            allowed.add(p[1].lower())
if not allowed:
    print("xx apt：allowlist 没有 apt 条目", file=sys.stderr); raise SystemExit(1)
out = subprocess.run(["apt-get", "indextargets", "--format", "$(SITE)"],
                     capture_output=True, text=True, check=True).stdout
hosts = set()
for line in out.splitlines():
    line = line.strip()
    if not line: continue
    u = urlsplit(line)
    if u.scheme not in ("http", "https") or not u.hostname:
        print(f"xx apt：不支持的 apt 源 {line!r}", file=sys.stderr); raise SystemExit(1)
    hosts.add(u.hostname.lower())
bad = sorted(hosts - allowed)
if bad:
    print(f"xx apt：apt 源 host 不在白名单：{bad}", file=sys.stderr); raise SystemExit(1)
print(f"==> apt：源 host {sorted(hosts)} 均在白名单", file=sys.stderr)
PY
}

ensure_apt_deps
if [[ -n "$MIRROR" ]]; then
  log "使用 apt 镜像：$MIRROR"
  for f in /etc/apt/sources.list.d/ubuntu.sources /etc/apt/sources.list.d/debian.sources /etc/apt/sources.list; do
    [[ -f "$f" ]] && mv "$f" "$f.nova-disabled"
  done
  cat >/etc/apt/sources.list.d/nova-source-mirror.sources <<EOF
Types: deb deb-src
URIs: $MIRROR
Suites: $SUITE ${SUITE}-updates ${SUITE}-security
Components: main universe restricted multiverse
Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg
EOF
  apt-get update -qq
fi
ensure_deb_src
check_apt_hosts

# ---------------------------------------------------------------------------
# 2) 清单规范化 + 解析源码包
# ---------------------------------------------------------------------------
NORM="$WORK/manifest.tsv"
python3 "$SCRIPT_DIR/validate_manifest.py" --input "$MANIFEST" --output "$NORM"

# 已安装的二进制版本必须与清单一致：这样“归档的源码”和“实际打包进 AppImage 的库”
# 是同一个版本，而不是构建机后来升级后的版本。
installed_status() {
  dpkg-query -W -f='${db:Status-Abbrev}\t${Version}' "$1" 2>/dev/null || true
}

check_installed() {
  local pkg="$1" ver="$2" status
  status=$(installed_status "$pkg")
  if [[ "$status" != $'ii \t'"$ver" && "$status" != $'ii\t'"$ver" ]]; then
    die "包 $pkg 未安装或版本不是 ${ver}（实际：${status:-未安装}）"
  fi
  return 0
}

# docker/干净容器里清单中的库可能还没装。按精确版本装上，后面才能核对
# “实际打包进 AppImage 的库”与“归档源码”是同一个版本，并取二进制 copyright。
if [[ "$REQUIRE_INSTALLED" == "1" ]]; then
  declare -a need=()
  while IFS=$'\t' read -r file sha pkg ver; do
    [[ "$file" == \#* || -z "$file" ]] && continue
    status=$(installed_status "$pkg")
    if [[ "$status" != $'ii \t'"$ver" && "$status" != $'ii\t'"$ver" ]]; then
      need+=("$pkg=$ver")
    fi
  done <"$NORM"
  if [[ ${#need[@]} -gt 0 ]]; then
    log "安装清单里的 ${#need[@]} 个精确版本包（用于核对 copyright/版本）"
    export DEBIAN_FRONTEND=noninteractive
    if ! apt-get install -y -qq --no-install-recommends "${need[@]}" \
        >"$WORK/logs/apt-install-manifest.log" 2>&1; then
      tail -40 "$WORK/logs/apt-install-manifest.log" >&2 || true
      die "安装清单指定版本的包失败"
    fi
  fi
fi


declare -A SOURCES=()
declare -A SOURCE_BINS=()
declare -a SOURCE_KEYS=()

while IFS=$'\t' read -r file sha pkg ver; do
  [[ "$file" == \#* || -z "$file" ]] && continue
  if [[ "$REQUIRE_INSTALLED" == "1" ]]; then
    check_installed "$pkg" "$ver"
  fi
  resolved=$(python3 "$SCRIPT_DIR/apt_resolve.py" --pkg "$pkg" --ver "$ver") ||
    die "无法解析 $pkg=$ver 的源码包"
  IFS=$'\t' read -r src srcver _ <<<"$resolved"
  key="$src-$srcver"
  if [[ -z "${SOURCES[$key]:-}" ]]; then
    SOURCES[$key]="$src"$'\t'"$srcver"
    SOURCE_BINS[$key]="$pkg"
    SOURCE_KEYS+=("$key")
  else
    SOURCE_BINS[$key]+=",$pkg"
  fi
done <"$NORM"

[[ ${#SOURCE_KEYS[@]} -gt 0 ]] || die "清单没有可解析的库"

# ---------------------------------------------------------------------------
# 3) 取源码 + 补丁 + 许可证
# ---------------------------------------------------------------------------
common_license_name() {
  # upstream copyright 常用 SPDX 风格文件名（GPL-3.0），Debian 的公共许可证目录
  # 用 GPL-3；这里做等价映射，保留原始引用到 REFERENCES.tsv。
  case "$1" in
    GPL-1.0*) printf 'GPL-1' ;;
    GPL-2.0*) printf 'GPL-2' ;;
    GPL-3.0*) printf 'GPL-3' ;;
    LGPL-2.0*) printf 'LGPL-2' ;;
    LGPL-2.1*) printf 'LGPL-2.1' ;;
    LGPL-3.0*) printf 'LGPL-3' ;;
    AGPL-3.0*) printf 'AGPL-3' ;;
    GFDL-1.2*) printf 'GFDL-1.2' ;;
    GFDL-1.3*) printf 'GFDL-1.3' ;;
    *) printf '%s' "$1" ;;
  esac
}

copy_common_licenses() {
  local copyright="$1"
  # copyright 文件里可能引用多个公共许可证；把正文复制进来，不能只留路径。
  local ref name orig mapped src target
  while IFS= read -r ref; do
    [[ -n "$ref" ]] || continue
    orig=${ref##*/}
    # copyright 里常见句末引用：/usr/share/common-licenses/Apache-2.0.
    while [[ "$orig" == *[.,\;\:\)] ]]; do orig=${orig%?}; done
    name="$orig"
    src="/usr/share/common-licenses/$name"
    if [[ ! -f "$src" ]]; then
      mapped=$(common_license_name "$orig")
      if [[ -f "/usr/share/common-licenses/$mapped" ]]; then
        name="$mapped"
        src="/usr/share/common-licenses/$name"
      fi
    fi
    [[ -f "$src" ]] || die "copyright 引用了不存在的公共许可证：$ref"
    target="$STAGE/licenses/common/$name.txt"
    install -m 0644 "$src" "$target"
    if [[ "$orig" != "$name" ]]; then
      printf '%s\t%s\n' "$orig" "$name.txt" >>"$STAGE/licenses/common/REFERENCES.tsv"
    fi
  done < <(grep -oE '/usr/share/common-licenses/[A-Za-z0-9._+-]+' "$copyright" 2>/dev/null | sort -u || true)
}

copy_binary_copyrights() {
  local key="$1" dest="$2" bins="$3" pkg doc
  local -a _bins
  IFS=',' read -ra _bins <<<"$bins"
  for pkg in "${_bins[@]}"; do
    [[ -n "$pkg" ]] || continue
    # libgfortran5 等包的 copyright 是 /usr/share/doc/<pkg>/copyright 符号链接，
    # 不一定出现在 dpkg -L 的输出里；优先直接路径，其次 dpkg -L，最后支持 .gz。
    local direct="/usr/share/doc/$pkg/copyright"
    local doc=""
    if [[ -f "$direct" ]]; then
      doc="$direct"
    elif [[ -f "$direct.gz" ]]; then
      doc="$direct.gz"
    else
      doc=$(dpkg -L "$pkg" 2>/dev/null | grep -E '/copyright(\.gz)?$' | head -1 || true)
    fi
    if [[ -n "$doc" && -f "$doc" ]]; then
      if [[ "$doc" == *.gz ]]; then
        zcat -- "$doc" >"$dest/binary-copyright/$pkg.copyright"
      else
        install -m 0644 "$doc" "$dest/binary-copyright/$pkg.copyright"
      fi
      copy_common_licenses "$dest/binary-copyright/$pkg.copyright"
      continue
    fi
    if [[ "$REQUIRE_INSTALLED" == "1" ]]; then
      die "$pkg 缺 /usr/share/doc/$pkg/copyright，拒绝归档"
    fi
  done
}

fetch_source() {
  local src="$1" srcver="$2" binaries="$3" role="${4:-bundled-library-source}"
  local dest="$STAGE/apt/$src-$srcver"
  local dl="$WORK/download/$src-$srcver"
  log "取源码：$src=$srcver"
  mkdir -p "$dest/binary-copyright"
  local dsc tree
  dsc=$(find "$dl" -maxdepth 1 -type f -name '*.dsc' -print -quit 2>/dev/null || true)
  tree=$(find "$dl" -mindepth 1 -maxdepth 1 -type d -exec test -d '{}/debian' \; -print -quit 2>/dev/null || true)
  if [[ -n "$dsc" && -n "$tree" ]] &&
     python3 "$SCRIPT_DIR/dsc_verify.py" --dir "$dl" --dsc "$(basename -- "$dsc")" \
       >"$dest/DSC.json.tmp" 2>/dev/null; then
    mv "$dest/DSC.json.tmp" "$dest/DSC.json"
    log "复用已下载源码：$src=$srcver"
  else
    rm -rf "$dl"
    mkdir -p "$dl"
    if ! (cd "$dl" && apt-get source --only-source "$src=$srcver") \
        >"$WORK/logs/apt-source-$src-$srcver.log" 2>&1; then
      tail -40 "$WORK/logs/apt-source-$src-$srcver.log" >&2 || true
      die "apt-get source $src=$srcver 失败"
    fi
    dsc=$(find "$dl" -maxdepth 1 -type f -name '*.dsc' -print -quit)
    [[ -n "$dsc" ]] || die "$src=$srcver 没有下载到 .dsc"
    python3 "$SCRIPT_DIR/dsc_verify.py" --dir "$dl" --dsc "$(basename -- "$dsc")" \
      >"$dest/DSC.json" || die "$src=$srcver 的 .dsc 校验失败"
    tree=$(find "$dl" -mindepth 1 -maxdepth 1 -type d -exec test -d '{}/debian' \; -print -quit)
  fi
  [[ -n "$tree" && -d "$tree/debian" ]] || die "$src=$srcver 解包后没有 debian/"

  cp -p "$dsc" "$dest/"
  while IFS= read -r f; do
    cp -p "$dl/$f" "$dest/"
  done < <(python3 - "$dest/DSC.json" <<'PY'
import json, sys
for f in json.load(open(sys.argv[1], encoding="utf-8"))["files"]:
    print(f["name"])
PY
)

  # 大多数包是 debian/copyright；libxcb 等老包只有 debian/copyright.debian。
  # 两者都没有时先不失败，等复制二进制包 copyright 后再兜底；否则证明确实无来源。
  local src_copyright=""
  if [[ -f "$tree/debian/copyright" ]]; then
    src_copyright="$tree/debian/copyright"
  elif [[ -f "$tree/debian/copyright.debian" ]]; then
    src_copyright="$tree/debian/copyright.debian"
  fi
  if [[ -n "$src_copyright" ]]; then
    cp -L "$src_copyright" "$dest/copyright"
    printf '来源：%s\n' "${src_copyright#"$tree/"}" >"$dest/COPYRIGHT-SOURCE.txt"
    copy_common_licenses "$dest/copyright"
  fi
  [[ -f "$tree/debian/control" ]] && cp -L "$tree/debian/control" "$dest/control"
  [[ -f "$tree/debian/changelog" ]] && cp -L "$tree/debian/changelog" "$dest/changelog"

  local patch_count=0 patch_series=false
  if [[ -d "$tree/debian/patches" ]]; then
    cp -a "$tree/debian/patches" "$dest/patches"
    if [[ -f "$dest/patches/series" ]]; then
      patch_series=true
      patch_count=$(awk '!/^[[:space:]]*(#|$)/ {n++} END {print n+0}' "$dest/patches/series")
    else
      # 少数包（如 gcc-14）不在 series 里列补丁，而由 debian/rules 显式应用；
      # 补丁原文仍必须完整归档，不能用“没有 series”当作没有补丁。
      patch_count=$(find "$dest/patches" -type f | wc -l)
      printf '无 debian/patches/series；补丁由 debian/rules 显式应用，全部补丁原文已归档。\n' \
        >"$dest/PATCHES-NOTE.txt"
    fi
    {
      printf '# 补丁文件：sha256<TAB>字节<TAB>相对路径\n'
      while IFS= read -r -d '' f; do
        rel=${f#"$dest/"}
        printf '%s\t%s\t%s\n' "$(sha256sum -- "$f" | awk '{print $1}')" "$(stat -c %s -- "$f")" "$rel"
      done < <(find "$dest/patches" -type f -print0 | sort -z)
    } >"$dest/PATCHES.tsv"
  fi
  local saved_require="$REQUIRE_INSTALLED"
  # 宿主运行时源码不随 AppImage 分发，容器未安装对应二进制包时不应因此失败；
  # 有二进制 copyright 仍然复制，没有则以源码 copyright 为准。
  [[ "$role" == "host-runtime-source" ]] && REQUIRE_INSTALLED=0
  copy_binary_copyrights "$src-$srcver" "$dest" "$binaries"
  REQUIRE_INSTALLED="$saved_require"

  if [[ ! -f "$dest/copyright" ]]; then
    local first_bin_copyright
    first_bin_copyright=$(find "$dest/binary-copyright" -type f -print -quit 2>/dev/null || true)
    [[ -n "$first_bin_copyright" ]] ||
      die "$src=$srcver 既无 debian/copyright 也无二进制包 copyright"
    cp -L "$first_bin_copyright" "$dest/copyright"
    printf '来源：%s\n' "${first_bin_copyright#"$dest/"}" >"$dest/COPYRIGHT-SOURCE.txt"
    copy_common_licenses "$dest/copyright"
  fi

  python3 - "$dest/SOURCE-INFO.json" "$src" "$srcver" "$binaries" "$role" "$patch_count" "$SUITE" "$patch_series" <<'PY'
import datetime, json, pathlib, sys
out, src, ver, bins, role, patches, suite, has_series = sys.argv[1:]
patches = int(patches)
has_series = has_series == "true"
dest = pathlib.Path(out).parent
info = json.load(open(dest / "DSC.json", encoding="utf-8"))
patch_files = []
p = dest / "PATCHES.tsv"
if p.is_file():
    for line in p.read_text(encoding="utf-8").splitlines():
        if line.startswith("#") or not line.strip():
            continue
        sha, size, rel = line.split("\t")
        patch_files.append({"path": rel, "size": int(size), "sha256": sha})
json.dump({
    "format": 1,
    "role": role,
    "source": src,
    "version": ver,
    "suite": suite,
    "binary_packages": sorted(set(bins.split(","))),
    "dsc": info["dsc"],
    "dsc_sha256": info["dsc_sha256"],
    "files": info["files"],
    "patches": {"count": patches, "series": has_series, "files": patch_files},
    "copyright": "copyright",
    "binary_copyrights": sorted(p.name for p in (dest / "binary-copyright").glob("*") if p.is_file()),
    "resolved_at": datetime.datetime.now(datetime.UTC).strftime("%Y-%m-%dT%H:%M:%SZ"),
}, open(out, "w", encoding="utf-8"), indent=2, ensure_ascii=False)
open(out, "a", encoding="utf-8").write("\n")
PY
  log "源码就绪：$src=${srcver}（补丁 $patch_count 个）"
}

for key in "${SOURCE_KEYS[@]}"; do
  IFS=$'\t' read -r src srcver <<<"${SOURCES[$key]}"
  fetch_source "$src" "$srcver" "${SOURCE_BINS[$key]}"
done

# ---------------------------------------------------------------------------
# 4) 外部工具来源
# ---------------------------------------------------------------------------
tool_bin_path() {
  local want="$1" spec name path
  for spec in "${TOOL_BINARIES[@]}"; do
    name=${spec%%=*}
    path=${spec#*=}
    if [[ "$name" == "$want" ]]; then
      printf '%s' "$path"
      return 0
    fi
  done
  return 1
}

fetch_git_tool() {
  local name="$1" url="$2" ref="$3" digest="$4" note="$5" redistributed="${6:-false}"
  local gdir="$WORK/git/$name" dest="$STAGE/tools/$name"
  git_safe() { git -c safe.directory="$gdir" -C "$gdir" "$@"; }
  log "取 git 工具源码：$name@$ref"
  rm -rf "$dest"
  mkdir -p "$gdir" "$dest/source" "$dest/licenses"
  local reuse=false
  if [[ -d "$gdir/.git" ]] &&
     [[ "$(git_safe remote get-url origin 2>/dev/null || true)" == "$url" ]] &&
     git_safe cat-file -e "$ref^{commit}" 2>/dev/null; then
    reuse=true
    log "复用 git 工具源码：$name@$ref"
  fi
  if [[ "$reuse" == "false" ]]; then
    rm -rf "$gdir"
    mkdir -p "$gdir"
    git -C "$gdir" init -q
    git_safe remote add origin "$url"
    if ! git_safe fetch --depth 1 origin "$ref" >"$WORK/logs/git-$name.log" 2>&1; then
      tail -40 "$WORK/logs/git-$name.log" >&2 || true
      die "git fetch $url@$ref 失败"
    fi
  fi
  local got tree
  got=$(git_safe rev-parse FETCH_HEAD)
  [[ "$got" == "$ref" ]] || die "$name 的 commit 不符：pin ${ref}，实际 $got"
  tree=$(git_safe rev-parse "$ref^{tree}")
  git_safe archive "$ref" | tar -x -C "$dest/source"
  local bin
  bin=$(tool_bin_path "$name") || die "$name 需要 --tool-binary $name=<下载的工具路径> 来核对 sha256"
  [[ -f "$bin" ]] || die "$name 工具文件不存在：$bin"
  local gotsha
  gotsha=$(sha256sum -- "$bin" | awk '{print $1}')
  [[ "$gotsha" == "$digest" ]] ||
    die "$name 的工具 sha256 不匹配（pin ${digest}，实际 ${gotsha}）；更新 tools.lock 前先复核"
  if [[ "$name" == "type2-runtime" ]]; then
    # runtime 是真正随 AppImage 分发的 ELF；源码/许可证之外保留实际二进制供核对。
    install -m 0755 -- "$bin" "$dest/runtime"
    printf '%s  runtime\n' "$digest" >"$dest/runtime.sha256"
  fi
  # 工具的许可证文件（根目录常见 LICENSE* / COPYING*）
  while IFS= read -r -d '' f; do
    install -m 0644 "$f" "$dest/licenses/$(basename -- "$f")"
  done < <(find "$dest/source" -maxdepth 1 -type f \( -iname 'LICENSE*' -o -iname 'COPYING*' -o -iname 'NOTICE*' \) -print0)
  python3 - "$dest/TOOL-INFO.json" "$name" "$url" "$ref" "$tree" "$digest" "$note" "$redistributed" <<'PY'
import datetime, json, sys
out, name, url, ref, tree, sha, note, redistributed = sys.argv[1:]
redistributed = redistributed == "true"
info = {
    "format": 1, "name": name, "kind": "git", "source": url, "commit": ref,
    "tree": tree, "binary_sha256": sha, "redistributed": redistributed, "note": note,
    "source_archive": "source/",
    "resolved_at": datetime.datetime.now(datetime.UTC).strftime("%Y-%m-%dT%H:%M:%SZ"),
}
if name == "type2-runtime":
    info["runtime_file"] = "runtime"
    info["runtime_sha256"] = sha
    # tools.lock pin 的是上游 raw runtime；最终 AppImage 前缀由 appimagetool
    # 写入 .digest_md5，hash 会不同。raw→shipped 映射由 packaging/appimage job 验证。
    info["runtime_role"] = "raw"
    # 源码归档不接收 shipped 前缀；最终 AppImage 前缀由 appimagetool 写
    # .digest_md5，hash 与 raw 不同。此字段显式留空，避免把两者混为一谈。
    info["shipped_runtime_sha256"] = None
    info["shipped_runtime_note"] = "由 packaging/appimage 验证 raw→shipped 并在发布清单记录；不是 raw pin"
json.dump(info, open(out, "w", encoding="utf-8"), indent=2, ensure_ascii=False)
open(out, "a", encoding="utf-8").write("\n")
PY
}

fetch_apt_tool() {
  local name="$1" pkg="$2" ref="$3" note="$4"
  local ver="$ref" src srcver resolved key
  if [[ "$ref" == "candidate" ]]; then
    ver=$(apt-cache policy "$pkg" | awk '/Candidate:/{print $2; exit}')
    [[ -n "$ver" && "$ver" != "(none)" ]] || die "apt 工具 $pkg 没有 candidate 版本"
  fi
  resolved=$(python3 "$SCRIPT_DIR/apt_resolve.py" --pkg "$pkg" --ver "$ver") ||
    die "无法解析 apt 工具 $pkg=$ver 的源码"
  IFS=$'\t' read -r src srcver _ <<<"$resolved"
  key="$src-$srcver"
  if [[ ! -d "$STAGE/apt/$key" ]]; then
    REQUIRE_INSTALLED=0 fetch_source "$src" "$srcver" "$pkg" "external-tool-source"
  fi
  mkdir -p "$STAGE/tools/$name"
  python3 - "$STAGE/tools/$name/TOOL-INFO.json" "$name" "$pkg" "$ver" "$src" "$srcver" "$key" "$note" <<'PY'
import datetime, json, sys
out, name, pkg, ver, src, srcver, key, note = sys.argv[1:]
json.dump({
    "format": 1, "name": name, "kind": "apt", "package": pkg, "version": ver,
    "source": src, "source_version": srcver, "redistributed": False,
    "note": note, "source_archive": f"apt/{key}/",
    "resolved_at": datetime.datetime.now(datetime.UTC).strftime("%Y-%m-%dT%H:%M:%SZ"),
}, open(out, "w", encoding="utf-8"), indent=2, ensure_ascii=False)
open(out, "a", encoding="utf-8").write("\n")
PY
}

record_tool() {
  local name="$1" source="$2" ref="$3" note="$4"
  mkdir -p "$STAGE/tools/$name"
  python3 - "$STAGE/tools/$name/TOOL-INFO.json" "$name" "$source" "$ref" "$note" <<'PY'
import datetime, json, sys
out, name, source, ref, note = sys.argv[1:]
json.dump({
    "format": 1, "name": name, "kind": "record", "source": source, "version": ref,
    "redistributed": False, "note": note,
    "resolved_at": datetime.datetime.now(datetime.UTC).strftime("%Y-%m-%dT%H:%M:%SZ"),
}, open(out, "w", encoding="utf-8"), indent=2, ensure_ascii=False)
open(out, "a", encoding="utf-8").write("\n")
PY
}

if [[ "$NO_TOOLS" != "1" ]]; then
  [[ -f "$TOOLS" ]] || die "tools.lock 不存在：$TOOLS"
  require_args=(--require appimagetool)
  [[ -n "$RUNTIME_FILE" ]] && require_args+=(--require type2-runtime)
  python3 "$SCRIPT_DIR/validate_tools.py" --file "$TOOLS" --allowlist "$ALLOWLIST" \
    "${require_args[@]}"
  runtime_entry=0
  while IFS=$'\t' read -r name kind source ref digest note; do
    [[ "$name" == \#* || -z "$name" ]] && continue
    case "$kind" in
      git)
        if [[ "$name" == "type2-runtime" ]]; then
          [[ -n "$RUNTIME_FILE" ]] ||
            die "tools.lock 有 type2-runtime，但未传 --runtime-file；无法证明实际分发的 runtime"
          runtime_entry=1
          [[ -f "$RUNTIME_FILE" ]] || die "找不到 --runtime-file：$RUNTIME_FILE"
          TOOL_BINARIES+=("type2-runtime=$RUNTIME_FILE")
          fetch_git_tool "$name" "$source" "$ref" "$digest" "$note" true
        else
          fetch_git_tool "$name" "$source" "$ref" "$digest" "$note"
        fi
        ;;
      apt) fetch_apt_tool "$name" "$source" "$ref" "$note" ;;
      record) record_tool "$name" "$source" "$ref" "$note" ;;
      *) die "tools.lock 第 $name 行 kind 未知：$kind" ;;
    esac
  done <"$TOOLS"
  [[ -z "$RUNTIME_FILE" || "$runtime_entry" == "1" ]] ||
    die "传了 --runtime-file，但 tools.lock 没有 type2-runtime 条目"
else
  [[ -z "$RUNTIME_FILE" ]] || die "--runtime-file 需要 tools.lock，不能与 --no-tools 同用"
fi

# ---------------------------------------------------------------------------
# 5) 宿主运行时来源（可选）
# ---------------------------------------------------------------------------
if [[ -n "$RUNTIME_BINARY" ]]; then
  [[ -f "$RUNTIME_BINARY" ]] || die "找不到运行时二进制：$RUNTIME_BINARY"
  [[ -f "$HOST_LIBS" ]] || die "找不到 host-libs 白名单：$HOST_LIBS"
  mapfile -t host_patterns < <(grep -vE '^\s*(#|$)' "$HOST_LIBS")
  declare -A runtime_seen=()
  : >"$STAGE/runtime-libraries.tsv"
  while IFS= read -r line; do
    path=""
    if [[ "$line" =~ [[:space:]]([^[:space:]]+)[[:space:]]+\(0x ]]; then
      path="${BASH_REMATCH[1]}"
    elif [[ "$line" =~ ^[[:space:]]*(/[^[:space:]]+) ]]; then
      path="${BASH_REMATCH[1]}"
    fi
    [[ -n "$path" && -e "$path" ]] || continue
    base=$(basename -- "$path")
    [[ -n "${runtime_seen[$base]:-}" ]] && continue
    runtime_seen[$base]=1
    is_host=0
    for pat in "${host_patterns[@]}"; do
      if [[ "$base" =~ $pat ]]; then is_host=1; break; fi
    done
    if [[ "$is_host" == "1" ]]; then
      real=$(readlink -f -- "$path")
      pkg=$(dpkg -S -- "$real" 2>/dev/null | head -n1 | cut -d: -f1) || pkg=""
      [[ -n "$pkg" ]] || die "宿主运行时库 ${base}（${real}）查不到发行版包"
      ver=$(dpkg-query -W -f='${Version}' "$pkg") || die "查不到 $pkg 版本"
      sha=$(sha256sum -- "$real" | awk '{print $1}')
      printf '%s\t%s\t%s\t%s\n' "$base" "$pkg" "$ver" "$sha" >>"$STAGE/runtime-libraries.tsv"
      if [[ "$INCLUDE_HOST_SOURCES" == "1" ]]; then
        resolved=$(python3 "$SCRIPT_DIR/apt_resolve.py" --pkg "$pkg" --ver "$ver") ||
          die "无法解析宿主运行时 $pkg=$ver 的源码"
        IFS=$'\t' read -r src srcver _ <<<"$resolved"
        key="$src-$srcver"
        if [[ ! -d "$STAGE/apt/$key" ]]; then
          fetch_source "$src" "$srcver" "$pkg" "host-runtime-source"
        fi
      fi
    fi
  done < <(ldd "$RUNTIME_BINARY" 2>/dev/null)
fi

# ---------------------------------------------------------------------------
# 6) 原子发布
# ---------------------------------------------------------------------------
rm -rf "$OUT"
mv "$STAGE" "$OUT"
trap - EXIT
log "apt 来源归档完成：$OUT"
