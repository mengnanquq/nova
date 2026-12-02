#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# 回归：Cargo.lock ↔ cargo vendor 的逐 crate 校验与许可证证据。
#
# 要求（对应发布阻塞）：
#   1. vendor 目录里的 `.cargo-checksum.json` 的 package hash 必须等于 Cargo.lock 的
#      checksum，且 files 里每个文件的 sha256 都要重算核对——不能只信目录名；
#   2. 每个 crate 必须有许可证文件；没有文件时只允许用 Cargo.toml 的 SPDX 表达式 +
#      本地公共许可证正文补齐，正文缺失就 fail closed；
#   3. 无许可证信息、被篡改的 vendor、多出来的 vendor 目录都必须失败。
#
# 修复前没有这套校验：把任意 crate 目录塞进 vendor/ 也会被当成“源码齐全”。
set -euo pipefail
# shellcheck source=common.sh
. "$(dirname -- "${BASH_SOURCE[0]}")/common.sh"

VERIFY="$SRC_DIR/verify_vendor.py"
[[ -f "$VERIFY" ]] || { printf 'FAIL: 缺 %s\n' "$VERIFY" >&2; exit 1; }

command -v cargo >/dev/null 2>&1 || { printf 'FAIL: 需要 cargo 来做真实 vendor 夹具\n' >&2; exit 1; }
command -v python3 >/dev/null 2>&1 || { printf 'FAIL: 需要 python3\n' >&2; exit 1; }

# --- 1) 真实 cargo vendor：itoa（已在本机 registry 缓存里） ---------------------
proj="$TMP/proj"
mkdir -p "$proj/src"
cat >"$proj/Cargo.toml" <<'EOF'
[package]
name = "vendor-fixture"
version = "0.1.0"
edition = "2021"

[dependencies]
itoa = "=1.0.19"
EOF
: >"$proj/src/lib.rs"
(
  cd "$proj"
  cargo generate-lockfile --offline >/dev/null
  cargo vendor --offline --versioned-dirs vendor >/dev/null
)
mkdir -p "$TMP/spdx"
printf 'MIT fixture text\n' >"$TMP/spdx/MIT.txt"
if expect_success "真实 vendor 校验" python3 "$VERIFY" \
  --lock "$proj/Cargo.lock" --vendor "$proj/vendor" \
  --licenses "$TMP/rust-licenses" --index "$TMP/rust-crates.tsv" \
  --spdx-dir "$TMP/spdx" --common-licenses "$TMP/no-common"; then
  grep -q $'^itoa\t1.0.19\t' "$TMP/rust-crates.tsv" \
    && ok "itoa 进入 rust-crates.tsv" || fail "rust-crates.tsv 里没有 itoa"
  find "$TMP/rust-licenses/itoa-1.0.19" -type f | grep -q . \
    && ok "itoa 的许可证文件已复制" || fail "itoa 的许可证文件没有复制"
fi

# --- 2) 篡改 vendor 的 package hash：必须失败 ----------------------------------
cp -a "$proj/vendor" "$TMP/vendor-bad"
python3 - "$TMP/vendor-bad/itoa-1.0.19/.cargo-checksum.json" <<'PY'
import json, sys
p = sys.argv[1]
d = json.load(open(p))
d["package"] = "0" * 64
json.dump(d, open(p, "w"))
PY
if expect_fail "篡改 package hash" python3 "$VERIFY" \
  --lock "$proj/Cargo.lock" --vendor "$TMP/vendor-bad" \
  --licenses "$TMP/bad-lic" --index "$TMP/bad.tsv" \
  --spdx-dir "$TMP/spdx" --common-licenses "$TMP/no-common"; then
  grep -qi 'checksum\|校验' "$TMP/last.out" && ok "篡改 package hash 被拒绝" || fail "篡改失败信息不明显"
fi

# --- 3) 篡改 vendor 里的文件内容：files 逐文件 hash 必须发现 -------------------
cp -a "$proj/vendor" "$TMP/vendor-tamper"
printf '\n// tampered\n' >>"$TMP/vendor-tamper/itoa-1.0.19/src/lib.rs"
if expect_fail "篡改源文件" python3 "$VERIFY" \
  --lock "$proj/Cargo.lock" --vendor "$TMP/vendor-tamper" \
  --licenses "$TMP/tamper-lic" --index "$TMP/tamper.tsv" \
  --spdx-dir "$TMP/spdx" --common-licenses "$TMP/no-common"; then
  grep -qi 'sha256\|校验\|篡改' "$TMP/last.out" && ok "篡改源文件被拒绝" || fail "篡改源文件失败信息不明显"
fi

# --- 4) 无许可证文件、SPDX 正文缺失：fail closed --------------------------------
H=1111111111111111111111111111111111111111111111111111111111111111
mkdir -p "$TMP/synth/vendor/foo-1.0.0/src" "$TMP/synth/spdx-empty"
cat >"$TMP/synth/Cargo.lock" <<EOF
version = 4

[[package]]
name = "foo"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "$H"
EOF
cat >"$TMP/synth/vendor/foo-1.0.0/Cargo.toml" <<'EOF'
[package]
name = "foo"
version = "1.0.0"
edition = "2021"
license = "MIT"
EOF
: >"$TMP/synth/vendor/foo-1.0.0/src/lib.rs"
python3 - "$TMP/synth/vendor/foo-1.0.0" "$H" <<'PY'
import hashlib, json, pathlib, sys
root = pathlib.Path(sys.argv[1])
files = {}
for p in sorted(root.rglob("*")):
    if p.is_file() and p.name != ".cargo-checksum.json":
        files[str(p.relative_to(root))] = hashlib.sha256(p.read_bytes()).hexdigest()
json.dump({"files": files, "package": sys.argv[2]}, open(root / ".cargo-checksum.json", "w"))
PY
if expect_fail "SPDX 正文缺失" python3 "$VERIFY" \
  --lock "$TMP/synth/Cargo.lock" --vendor "$TMP/synth/vendor" \
  --licenses "$TMP/synth-lic" --index "$TMP/synth.tsv" \
  --spdx-dir "$TMP/synth/spdx-empty" --common-licenses "$TMP/no-common"; then
  grep -q 'MIT' "$TMP/last.out" && ok "缺 MIT 正文时失败" || fail "缺 SPDX 正文的失败信息里没有 MIT"
fi

# 补上正文后必须通过，并把正文复制进许可证目录。
printf 'MIT public license text\n' >"$TMP/synth/spdx-empty/MIT.txt"
if expect_success "SPDX 正文补齐" python3 "$VERIFY" \
  --lock "$TMP/synth/Cargo.lock" --vendor "$TMP/synth/vendor" \
  --licenses "$TMP/synth-lic" --index "$TMP/synth.tsv" \
  --spdx-dir "$TMP/synth/spdx-empty" --common-licenses "$TMP/no-common"; then
  grep -q 'MIT public license text' "$TMP/synth-lic/foo-1.0.0/MIT.txt" \
    && ok "SPDX 正文已随 crate 保存" || fail "SPDX 正文没有复制"
fi

# --- 5) 完全没有许可证信息：fail closed ----------------------------------------
mkdir -p "$TMP/nolic/vendor/bar-2.0.0/src" "$TMP/nolic/spdx"
cat >"$TMP/nolic/Cargo.lock" <<EOF
version = 4

[[package]]
name = "bar"
version = "2.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "$H"
EOF
cat >"$TMP/nolic/vendor/bar-2.0.0/Cargo.toml" <<'EOF'
[package]
name = "bar"
version = "2.0.0"
edition = "2021"
EOF
: >"$TMP/nolic/vendor/bar-2.0.0/src/lib.rs"
python3 - "$TMP/nolic/vendor/bar-2.0.0" "$H" <<'PY'
import hashlib, json, pathlib, sys
root = pathlib.Path(sys.argv[1])
files = {str(p.relative_to(root)): hashlib.sha256(p.read_bytes()).hexdigest()
         for p in sorted(root.rglob("*")) if p.is_file() and p.name != ".cargo-checksum.json"}
json.dump({"files": files, "package": sys.argv[2]}, open(root / ".cargo-checksum.json", "w"))
PY
if expect_fail "无许可证信息" python3 "$VERIFY" \
  --lock "$TMP/nolic/Cargo.lock" --vendor "$TMP/nolic/vendor" \
  --licenses "$TMP/nolic-lic" --index "$TMP/nolic.tsv" \
  --spdx-dir "$TMP/nolic/spdx" --common-licenses "$TMP/no-common"; then
  grep -q 'bar' "$TMP/last.out" && ok "无许可证信息的 crate 被拒绝" || fail "失败信息里没有 crate 名"
fi

# --- 6) vendor 里多出未出现在 lock 的目录：fail closed -------------------------
cp -a "$proj/vendor" "$TMP/vendor-extra"
mkdir -p "$TMP/vendor-extra/not-in-lock-9.9.9"
if expect_fail "多余 vendor 目录" python3 "$VERIFY" \
  --lock "$proj/Cargo.lock" --vendor "$TMP/vendor-extra" \
  --licenses "$TMP/extra-lic" --index "$TMP/extra.tsv" \
  --spdx-dir "$TMP/spdx" --common-licenses "$TMP/no-common"; then
  grep -q 'not-in-lock' "$TMP/last.out" && ok "多余 vendor 目录被拒绝" || fail "多余目录失败信息不明显"
fi

# --- 7) 自定义 LicenseRef + LICENSES/ 子目录：必须从 crate 自带正文取证 ----------
# Slint 的 license = "GPL-3.0-only OR LicenseRef-Slint-..."，正文在 LICENSES/；
# 只扫 crate 根目录会把这类 crate 误判为“缺许可证正文”。
mkdir -p "$TMP/ref/vendor/ref-1.0.0/src" "$TMP/ref/vendor/ref-1.0.0/LICENSES" "$TMP/ref/spdx"
cat >"$TMP/ref/Cargo.lock" <<EOF
version = 4

[[package]]
name = "ref"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "$H"
EOF
cat >"$TMP/ref/vendor/ref-1.0.0/Cargo.toml" <<'EOF2'
[package]
name = "ref"
version = "1.0.0"
edition = "2021"
license = "GPL-3.0-only OR LicenseRef-Ref-Special-1.0"
EOF2
printf 'custom ref license text\n' >"$TMP/ref/vendor/ref-1.0.0/LICENSES/LicenseRef-Ref-Special-1.0.md"
printf 'GPL text\n' >"$TMP/ref/vendor/ref-1.0.0/LICENSES/GPL-3.0-only.txt"
: >"$TMP/ref/vendor/ref-1.0.0/src/lib.rs"
python3 - "$TMP/ref/vendor/ref-1.0.0" "$H" <<'PY2'
import hashlib, json, pathlib, sys
root = pathlib.Path(sys.argv[1])
files = {str(p.relative_to(root)): hashlib.sha256(p.read_bytes()).hexdigest()
         for p in sorted(root.rglob("*")) if p.is_file() and p.name != ".cargo-checksum.json"}
json.dump({"files": files, "package": sys.argv[2]}, open(root / ".cargo-checksum.json", "w"))
PY2
if expect_success "LicenseRef 自带正文" python3 "$VERIFY" \
  --lock "$TMP/ref/Cargo.lock" --vendor "$TMP/ref/vendor" \
  --licenses "$TMP/ref-lic" --index "$TMP/ref.tsv" \
  --spdx-dir "$TMP/ref/spdx" --common-licenses "$TMP/no-common"; then
  grep -q 'custom ref license text' "$TMP/ref-lic/ref-1.0.0/LICENSES/LicenseRef-Ref-Special-1.0.md" \
    && ok "LicenseRef 正文已随 crate 保存" || fail "LicenseRef 正文没有复制"
fi

# 删掉自定义正文后必须失败，不能回退到“有 GPL 文件就算过”。
rm -f "$TMP/ref/vendor/ref-1.0.0/LICENSES/LicenseRef-Ref-Special-1.0.md"
python3 - "$TMP/ref/vendor/ref-1.0.0" "$H" <<'PY2'
import hashlib, json, pathlib, sys
root = pathlib.Path(sys.argv[1])
files = {str(p.relative_to(root)): hashlib.sha256(p.read_bytes()).hexdigest()
         for p in sorted(root.rglob("*")) if p.is_file() and p.name != ".cargo-checksum.json"}
json.dump({"files": files, "package": sys.argv[2]}, open(root / ".cargo-checksum.json", "w"))
PY2
if expect_fail "LicenseRef 正文缺失" python3 "$VERIFY" \
  --lock "$TMP/ref/Cargo.lock" --vendor "$TMP/ref/vendor" \
  --licenses "$TMP/ref-lic2" --index "$TMP/ref2.tsv" \
  --spdx-dir "$TMP/ref/spdx" --common-licenses "$TMP/no-common"; then
  grep -q 'LicenseRef-Ref-Special-1.0' "$TMP/last.out" && ok "缺自定义 LicenseRef 正文被拒绝" \
    || fail "失败信息里没有 LicenseRef"
fi

# --- 8) SPDX 里的 -or-later 不能被当成 OR 运算符 --------------------------------
# 旧分割正则会把 LGPL-2.1-or-later 拆成 LGPL-2.1- / -later，误报缺正文。
mkdir -p "$TMP/orlater/vendor/orlater-1.0.0/src" "$TMP/orlater/spdx"
cat >"$TMP/orlater/Cargo.lock" <<EOF
version = 4

[[package]]
name = "orlater"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "$H"
EOF
cat >"$TMP/orlater/vendor/orlater-1.0.0/Cargo.toml" <<'EOF2'
[package]
name = "orlater"
version = "1.0.0"
edition = "2021"
license = "MIT OR Apache-2.0 OR LGPL-2.1-or-later"
EOF2
: >"$TMP/orlater/vendor/orlater-1.0.0/src/lib.rs"
printf 'MIT text\n' >"$TMP/orlater/spdx/MIT.txt"
printf 'Apache text\n' >"$TMP/orlater/spdx/Apache-2.0.txt"
printf 'LGPL text\n' >"$TMP/orlater/spdx/LGPL-2.1.txt"
python3 - "$TMP/orlater/vendor/orlater-1.0.0" "$H" <<'PY2'
import hashlib, json, pathlib, sys
root = pathlib.Path(sys.argv[1])
files = {str(p.relative_to(root)): hashlib.sha256(p.read_bytes()).hexdigest()
         for p in sorted(root.rglob("*")) if p.is_file() and p.name != ".cargo-checksum.json"}
json.dump({"files": files, "package": sys.argv[2]}, open(root / ".cargo-checksum.json", "w"))
PY2
if expect_success "-or-later 不被拆开" python3 "$VERIFY" \
  --lock "$TMP/orlater/Cargo.lock" --vendor "$TMP/orlater/vendor" \
  --licenses "$TMP/orlater-lic" --index "$TMP/orlater.tsv" \
  --spdx-dir "$TMP/orlater/spdx" --common-licenses "$TMP/no-common"; then
  [[ -f "$TMP/orlater-lic/orlater-1.0.0/LGPL-2.1-or-later.txt" ]] \
    && ok "LGPL-2.1-or-later 正文已保存" || fail "LGPL-2.1-or-later 正文没有保存"
fi

finish
