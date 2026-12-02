#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 把已准备好的源码树打成可分卷、可独立校验的归档。
#
#   pack-archive.sh --src <目录> --name <归档名> --out <目录> \
#                   --volume-size <字节或 1900M> --version <版本> --commit <commit>
#
# 产物：
#   <name>.tar.zst.part-00 …      分卷（每卷 ≤ volume-size）
#   SHA256SUMS                    每一卷的 sha256
#   <name>.tar.zst.sha256         重组后整包的 sha256
#   verify.sh                     只带这些文件即可校验/解包的脚本
#   PACK-INFO.json                体积、卷数、时间（不含本机路径/用户名）
#
# 归档里的 SOURCE-MANIFEST.tsv 覆盖除它自己以外的每个文件；verify.sh 解包后会再跑一次
# 逐文件 sha256。任何缺失/篡改都非 0 退出。

set -euo pipefail

src=""
name=""
out=""
volume_size=""
version=""
commit=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --src) src="$2"; shift 2 ;;
    --name) name="$2"; shift 2 ;;
    --out) out="$2"; shift 2 ;;
    --volume-size) volume_size="$2"; shift 2 ;;
    --version) version="$2"; shift 2 ;;
    --commit) commit="$2"; shift 2 ;;
    -h|--help) sed -n '2,26p' "$0"; exit 0 ;;
    *) printf 'xx pack：未知参数 %s\n' "$1" >&2; exit 2 ;;
  esac
done

log() { printf '==> %s\n' "$*" >&2; }
die() { printf 'xx pack：%s\n' "$*" >&2; exit 1; }

[[ -d "$src" && -n "$name" && -n "$out" && -n "$volume_size" ]] ||
  die "需要 --src/--name/--out/--volume-size"
[[ "$name" =~ ^[A-Za-z0-9._-]+$ ]] || die "归档名只允许字母数字 . _ -：$name"

case "$volume_size" in
  *[Mm]) volume_size=$(( ${volume_size%[Mm]} * 1024 * 1024 )) ;;
  *[Gg]) volume_size=$(( ${volume_size%[Gg]} * 1024 * 1024 * 1024 )) ;;
  *[Kk]) volume_size=$(( ${volume_size%[Kk]} * 1024 )) ;;
esac
[[ "$volume_size" =~ ^[0-9]+$ && "$volume_size" -gt 0 ]] || die "无效的 --volume-size：$volume_size"

command -v zstd >/dev/null 2>&1 || die "缺 zstd（apt-get install -y zstd）"
command -v split >/dev/null 2>&1 || die "缺 split（coreutils）"

src=$(cd -- "$src" && pwd)
mkdir -p "$out"
out=$(cd -- "$out" && pwd)
if [[ -n "$(find "$out" -mindepth 1 -maxdepth 1 -print -quit)" ]]; then
  die "输出目录非空：$out"
fi

# 符号链接只允许指向源码树内部（scan_tree.py 已查一遍；打包前再 fail closed），
# 并单独记录 link -> target，接收者可以人工复核。绝对/逃逸/断链一律拒绝。
if find "$src" -type l -print -quit | grep -q .; then
  {
    printf '# 链接\t目标\n'
    while IFS= read -r -d '' link; do
      target=$(readlink -- "$link")
      [[ "$target" == /* ]] && die "源码树里有绝对符号链接：${link#"$src"/} -> $target"
      [[ -e "$link" ]] || die "源码树里有断链：${link#"$src"/} -> $target"
      resolved=$(realpath -m -- "$link")
      case "$resolved" in
        "$src"/*) ;;
        *) die "符号链接逃逸源码树：${link#"$src"/} -> $target" ;;
      esac
      printf '%s\t%s\n' "${link#"$src"/}" "$target"
    done < <(find "$src" -type l -print0 | sort -z)
  } >"$src/SYMLINKS.tsv"
fi

# 逐文件清单（不含清单自身），格式与 sha256sum -c 兼容：<sha256>  <相对路径>。
# 符号链接按目标内容计算 hash；目标同时也会单独列出，便于发现断链/篡改。
manifest="$src/SOURCE-MANIFEST.tsv"
tmp_manifest=$(mktemp)
{
  printf '# 源码归档逐文件清单（sha256sum -c 格式）\n'
  while IFS= read -r -d '' f; do
    rel=${f#"$src"/}
    printf '%s  %s\n' "$(sha256sum -- "$f" | awk '{print $1}')" "$rel"
  done < <(find "$src" \( -type f -o -type l \) ! -name 'SOURCE-MANIFEST.tsv*' -print0 | sort -z)
} >"$tmp_manifest"
mv "$tmp_manifest" "$manifest"
chmod 0644 "$manifest"
[[ -f "$src/SYMLINKS.tsv" ]] && chmod 0644 "$src/SYMLINKS.tsv"

tar_path="$out/$name.tar.zst"
log "打包 $tar_path"
tar --sort=name --mtime='1970-01-01 00:00:00 UTC' --owner=0 --group=0 --numeric-owner \
  -C "$src" -cf - . | zstd -T3 -12 -q -o "$tar_path"

whole_sha=$(sha256sum -- "$tar_path" | awk '{print $1}')
whole_size=$(stat -c %s -- "$tar_path")
printf '%s  %s.tar.zst\n' "$whole_sha" "$name" >"$out/$name.tar.zst.sha256"

log "分卷：每卷 $volume_size 字节"
split -b "$volume_size" -d -a 2 -- "$tar_path" "$out/$name.tar.zst.part-"
mapfile -t parts < <(find "$out" -maxdepth 1 -type f -name "$name.tar.zst.part-*" -printf '%f\n' | sort)
[[ ${#parts[@]} -gt 0 ]] || die "split 没有产生分卷"
rm -f -- "$tar_path"

(
  cd "$out"
  sha256sum -- "${parts[@]}" >SHA256SUMS
)

# 分卷文件名按固定顺序嵌入 verify.sh；缺卷时能直接指出是哪一个。
parts_bash=""
for p in "${parts[@]}"; do
  parts_bash+="  '$p'"$'\n'
done

cat >"$out/verify.sh" <<EOF
#!/usr/bin/env bash
# 由 pack-archive.sh 生成：校验并解包 $name。
set -euo pipefail
NAME='$name'
PARTS=(
$parts_bash)
DEST=""
if [[ \${1:-} == --dest ]]; then
  [[ \$# -ge 2 ]] || { echo "用法：verify.sh [--dest 目录]" >&2; exit 2; }
  DEST=\$2
elif [[ -n \${1:-} ]]; then
  DEST=\$1
else
  DEST=./verify-out
fi
# 先按调用者 cwd 把相对 --dest 变成绝对路径；脚本随后会 cd 到分卷目录。
case "\$DEST" in
  /*) ;;
  *) DEST="\$(pwd)/\$DEST" ;;
esac
cd "\$(dirname "\$0")"
missing=0
for p in "\${PARTS[@]}"; do
  if [[ ! -f \$p ]]; then
    echo "xx 缺分卷：\$p" >&2
    missing=1
  fi
done
[[ \$missing -eq 0 ]] || exit 1
sha256sum -c SHA256SUMS
actual=\$(cat "\${PARTS[@]}" | sha256sum | awk '{print \$1}')
expected=\$(awk '{print \$1}' "\$NAME.tar.zst.sha256")
if [[ \$actual != \$expected ]]; then
  echo "xx 整包 sha256 不匹配：期望 \$expected，实际 \$actual" >&2
  exit 1
fi
mkdir -p "\$DEST/\$NAME"
cat "\${PARTS[@]}" | tar --zstd -x -C "\$DEST/\$NAME"
(
  cd "\$DEST/\$NAME"
  sha256sum -c SOURCE-MANIFEST.tsv
)
echo "==> 已校验并解包到 \$DEST/\$NAME" >&2
EOF
chmod 0755 "$out/verify.sh"

python3 - "$out/PACK-INFO.json" "$name" "$version" "$commit" "$volume_size" "$whole_sha" "$whole_size" "${parts[@]}" <<'PY'
import json, sys, datetime
path, name, version, commit, vol, sha, size, *parts = sys.argv[1:]
json.dump({
    "format": 1,
    "name": name,
    "version": version,
    "commit": commit,
    "volume_size_bytes": int(vol),
    "whole_sha256": sha,
    "whole_size_bytes": int(size),
    "parts": parts,
    "generated_at": datetime.datetime.now(datetime.UTC).strftime("%Y-%m-%dT%H:%M:%SZ"),
}, open(path, "w", encoding="utf-8"), indent=2, ensure_ascii=False)
open(path, "a", encoding="utf-8").write("\n")
PY

log "完成：${#parts[@]} 卷，整包 $whole_size 字节，sha256 $whole_sha"
