#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# 红/绿：Windows 包的 MSYS2 UCRT64 供应商门禁（provider.py）。
#
# 背景：Windows 版 libmpv 从 zhongfly 的 7z 换成 MSYS2 UCRT64 闭包
# （112 个包 / 140 个非系统 DLL，取证与锁在
# packaging/native-sources/windows-provider/）。二进制侧只认三件事：
#   **包 sha256 + OpenPGP 分离签名 + 抽出来的每个 DLL 的 sha256** 全部与 lock 一致。
# `release_blocking`（候选未接受 / 未归档源码）归源码线，二进制侧不替它判定——但也
# 绝不把「签名失败 / 哈希不符」这类硬错误混进那两条里吞掉。
#
# 真实闭包要下 ~150 MB，本地测试不下载：用 tests/msys2_fixture.py 造一份**同形状、
# 最小规模**的夹具（2 包 / 2 DLL），再逐项改坏去验红灯。PE 闭包（pe.py closure）
# 另有测试，这里不解 PE。
#
# 运行：bash packaging/windows/tests/msys2_provider.sh

set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../../.."

TOOL="packaging/windows/provider.py"
FIXTURE="packaging/windows/tests/msys2_fixture.py"
REAL_LOCK="packaging/native-sources/windows-provider/provider.lock.json"
PINS="packaging/windows/pins.lock"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
FAILED=0

note_ok() { printf '绿   %s\n' "$*"; }
note_xx() {
    printf '红   %s\n' "$*" >&2
    FAILED=1
}

expect_ok() { # 名称，输出里必须出现的片段，命令…
    local name="$1" needle="$2"
    shift 2
    local out rc
    out="$("$@" 2>&1)"
    rc=$?
    if [ "$rc" -ne 0 ]; then
        note_xx "${name}：期望 0，实际 ${rc}"
        printf '%s\n' "$out" | tail -n 8 >&2
        return
    fi
    if [ -n "$needle" ] && ! printf '%s' "$out" | grep -qF "$needle"; then
        note_xx "${name}：退出 0，但输出里没有「${needle}」"
        printf '%s\n' "$out" | tail -n 8 >&2
        return
    fi
    note_ok "$name"
}

expect_fail() { # 名称，输出里必须出现的片段，命令…
    local name="$1" needle="$2"
    shift 2
    local out rc
    out="$("$@" 2>&1)"
    rc=$?
    if [ "$rc" -eq 0 ]; then
        note_xx "${name}：期望非 0，实际 0"
        printf '%s\n' "$out" | tail -n 8 >&2
        return
    fi
    if [ -n "$needle" ] && ! printf '%s' "$out" | grep -qF "$needle"; then
        note_xx "${name}：退出 ${rc}，但输出里没有「${needle}」"
        printf '%s\n' "$out" | tail -n 8 >&2
        return
    fi
    note_ok "${name}（退出 ${rc}）"
}

# 夹具重建：每个用例都从干净副本开始，避免互相污染。
FX="$TMP/fx"
python3 "$FIXTURE" --dir "$FX" >/dev/null || {
    echo "红：造夹具失败" >&2
    exit 1
}
fresh() { # $1 = 目标目录
    rm -rf "$1"
    cp -a "$FX" "$1"
}
mutate_json() { # $1 文件，$2 python 表达式（doc 是已解析的 JSON）
    python3 - "$1" "$2" <<'PY'
import json
import sys

path, expr = sys.argv[1], sys.argv[2]
doc = json.load(open(path, encoding="utf-8"))
# 表达式里用 doc 读写；不 eval 其它任何东西（测试自己的字符串，不是外部输入）。
exec(expr)
open(path, "w", encoding="utf-8").write(json.dumps(doc, ensure_ascii=False, indent=1) + "\n")
PY
}

echo "== 1) lock 门：pins 记录的 sha256 必须与 lock 字节一致 =="
expect_ok "真实 lock 与 pins 一致" "lock sha256" \
    python3 "$TOOL" lock-gate --lock "$REAL_LOCK" --pins "$PINS"

fresh "$TMP/lg1"
python3 - "$TMP/lg1/pins.lock" <<'PY'
import sys
from pathlib import Path

p = Path(sys.argv[1])
lines = []
for line in p.read_text(encoding="utf-8").splitlines():
    if line.startswith("mpv_provider_lock_sha256 "):
        line = "mpv_provider_lock_sha256 " + "0" * 64
    lines.append(line)
p.write_text("\n".join(lines) + "\n", encoding="utf-8")
PY
expect_fail "pins 里的 lock sha256 不符" "不是 pin 里那份 lock" \
    python3 "$TOOL" lock-gate --lock "$TMP/lg1/provider.lock.json" --pins "$TMP/lg1/pins.lock"

fresh "$TMP/lg2"
printf '\n' >>"$TMP/lg2/provider.lock.json"
expect_fail "lock 被悄悄改了一个字节" "不是 pin 里那份 lock" \
    python3 "$TOOL" lock-gate --lock "$TMP/lg2/provider.lock.json" --pins "$TMP/lg2/pins.lock"

fresh "$TMP/lg3"
python3 - "$TMP/lg3/pins.lock" <<'PY'
import sys
from pathlib import Path

p = Path(sys.argv[1])
lines = []
for line in p.read_text(encoding="utf-8").splitlines():
    if line.startswith("mpv_package "):
        line = "mpv_package mingw-w64-ucrt-x86_64-mpv-9.9.9-9"
    lines.append(line)
p.write_text("\n".join(lines) + "\n", encoding="utf-8")
PY
expect_fail "pins 的 mpv_package 与 lock 不一致" "mpv_package" \
    python3 "$TOOL" lock-gate --lock "$TMP/lg3/provider.lock.json" --pins "$TMP/lg3/pins.lock"

# 供应商未被接受：即使 pins 跟着改成新 lock 的 sha256，也必须红（不是 sha 门挡住的）。
fresh "$TMP/lg4"
mutate_json "$TMP/lg4/provider.lock.json" 'doc["candidate"]["status"] = "CANDIDATE_NOT_ACCEPTED"'
new_sha="$(sha256sum "$TMP/lg4/provider.lock.json" | cut -d' ' -f1)"
sed -i "s/^mpv_provider_lock_sha256 .*/mpv_provider_lock_sha256 ${new_sha}/" "$TMP/lg4/pins.lock"
expect_fail "lock 的供应商未被接受（status≠ACCEPTED）" "ACCEPTED" \
    python3 "$TOOL" lock-gate --lock "$TMP/lg4/provider.lock.json" --pins "$TMP/lg4/pins.lock"

fresh "$TMP/lg5"
mutate_json "$TMP/lg5/provider.lock.json" 'doc["schema"] = 2'
new_sha="$(sha256sum "$TMP/lg5/provider.lock.json" | cut -d' ' -f1)"
sed -i "s/^mpv_provider_lock_sha256 .*/mpv_provider_lock_sha256 ${new_sha}/" "$TMP/lg5/pins.lock"
expect_fail "lock 回退到旧 schema 2" "schema" \
    python3 "$TOOL" lock-gate --lock "$TMP/lg5/provider.lock.json" --pins "$TMP/lg5/pins.lock"

# Windows runner 默认 autocrlf=true：lock 必须被 .gitattributes 钉成 LF 检出，否则 Windows 上
# 算出的 sha256 与 pins 不符（run 47112588515 的红）。
lock_eol="$(git check-attr eol -- packaging/native-sources/windows-provider/provider.lock.json | awk '{print $NF}')"
if [ "$lock_eol" = "lf" ]; then
    note_ok "provider.lock.json 在 .gitattributes 里钉成 eol=lf（Windows 检出不改字节）"
else
    note_xx "provider.lock.json 没钉 eol=lf（Windows autocrlf 会改字节，lock 门必红）：${lock_eol}"
fi

echo "== 2) 产物核对：包 sha256 / 签名 / DLL sha256 =="
fresh "$TMP/v0"
expect_ok "夹具产物通过（含 objdump 缺失的容忍）" "全部一致" \
    python3 "$TOOL" verify --out "$TMP/v0/out" --lock "$TMP/v0/provider.lock.json"

fresh "$TMP/v1"
printf 'TAMPERED\n' >>"$TMP/v1/out/runtime/libfoo-1.dll"
expect_fail "DLL 字节被篡改" "libfoo-1.dll" \
    python3 "$TOOL" verify --out "$TMP/v1/out" --lock "$TMP/v1/provider.lock.json"

fresh "$TMP/v2"
rm "$TMP/v2/out/runtime/libmpv-2.dll"
expect_fail "缺 libmpv-2.dll" "libmpv-2.dll" \
    python3 "$TOOL" verify --out "$TMP/v2/out" --lock "$TMP/v2/provider.lock.json"

fresh "$TMP/v3"
printf 'SURPRISE\n' >"$TMP/v3/out/runtime/libsurprise-9.dll"
expect_fail "闭包里混进 lock 之外的 DLL" "libsurprise-9.dll" \
    python3 "$TOOL" verify --out "$TMP/v3/out" --lock "$TMP/v3/provider.lock.json"

fresh "$TMP/v4"
mutate_json "$TMP/v4/out/PROVENANCE.json" 'doc["signature_ok"] = False'
expect_fail "PROVENANCE 报签名未通过" "签名" \
    python3 "$TOOL" verify --out "$TMP/v4/out" --lock "$TMP/v4/provider.lock.json"

fresh "$TMP/v5"
mutate_json "$TMP/v5/out/PROVENANCE.json" 'doc["packages"][0]["signature_ok"] = False'
expect_fail "某包的签名未通过" "签名" \
    python3 "$TOOL" verify --out "$TMP/v5/out" --lock "$TMP/v5/provider.lock.json"

fresh "$TMP/v6"
mutate_json "$TMP/v6/out/PROVENANCE.json" \
    'doc["blocking_reasons"] = doc["blocking_reasons"] + ["mingw-w64-ucrt-x86_64-foo-1.0.0-1: 包签名验证失败"]'
expect_fail "硬错误被塞进 release_blocking（不许当源码侧阻塞吞掉）" "签名验证失败" \
    python3 "$TOOL" verify --out "$TMP/v6/out" --lock "$TMP/v6/provider.lock.json"

# 「候选未接受」不再是可放行的源码侧原因：fetch.py 报它就是硬错误。
fresh "$TMP/v6b"
mutate_json "$TMP/v6b/out/PROVENANCE.json" \
    'doc["blocking_reasons"] = doc["blocking_reasons"] + ["候选供应商状态是 CANDIDATE_NOT_ACCEPTED，不是 ACCEPTED"]'
expect_fail "release_blocking 报供应商未接受 → 硬红" "ACCEPTED" \
    python3 "$TOOL" verify --out "$TMP/v6b/out" --lock "$TMP/v6b/provider.lock.json"

fresh "$TMP/v7"
mutate_json "$TMP/v7/out/PROVENANCE.json" 'doc["lock_sha256"] = "0" * 64'
expect_fail "PROVENANCE 记录的 lock sha256 与 lock 不符" "lock" \
    python3 "$TOOL" verify --out "$TMP/v7/out" --lock "$TMP/v7/provider.lock.json"

fresh "$TMP/v8"
printf 'TAMPERED\n' >>"$TMP/v8/out/sdk/libmpv.dll.a"
expect_fail "import library 被篡改" "libmpv.dll.a" \
    python3 "$TOOL" verify --out "$TMP/v8/out" --lock "$TMP/v8/provider.lock.json"

fresh "$TMP/v9"
mutate_json "$TMP/v9/out/PROVENANCE.json" \
    'doc["closure"]["bad_hash"] = ["libfoo-1.dll"]'
expect_fail "fetch.py 闭包摘要里有哈希不符" "bad_hash" \
    python3 "$TOOL" verify --out "$TMP/v9/out" --lock "$TMP/v9/provider.lock.json"

echo "== 3) 许可收集：每个包的许可正文 / .PKGINFO 兜底 / 第三方清单 =="
fresh "$TMP/lic"
LIC="$TMP/lic-out"
expect_ok "收许可 + 生成清单" "licenses/msys2" \
    python3 "$TOOL" licenses --out "$TMP/lic/out" --lock "$TMP/lic/provider.lock.json" \
    --dest "$LIC/licenses/msys2" --third-party "$LIC/THIRD-PARTY.md"

MPV_DIR_NAME="mingw-w64-ucrt-x86_64-mpv-0.42.0-2"
FOO_DIR_NAME="mingw-w64-ucrt-x86_64-foo-1.0.0-1"
if [ -f "$LIC/licenses/msys2/$MPV_DIR_NAME/mpv/LICENSE.GPL" ]; then
    note_ok "有许可正文的包：$MPV_DIR_NAME/mpv/LICENSE.GPL"
else
    note_xx "没抽到 $MPV_DIR_NAME/mpv/LICENSE.GPL"
fi
if grep -qF "Fake GPL text for mpv" "$LIC/licenses/msys2/$MPV_DIR_NAME/mpv/LICENSE.GPL" 2>/dev/null; then
    note_ok "许可正文字节原样落盘"
else
    note_xx "许可正文内容不对"
fi
FALLBACK="$LIC/licenses/msys2/$FOO_DIR_NAME/NO-LICENSE-FILES.txt"
if [ -f "$FALLBACK" ]; then
    note_ok "没有许可正文的包生成了说明文件"
else
    note_xx "没有许可正文的包缺 NO-LICENSE-FILES.txt"
fi
if grep -qF "spdx:MIT" "$FALLBACK" 2>/dev/null; then
    note_ok "说明文件里带了 .PKGINFO 的 license 字段"
else
    note_xx "说明文件里没有 .PKGINFO 的 license 字段"
fi
if [ -f "$LIC/licenses/msys2/INDEX.tsv" ]; then
    ROWS=$(( $(wc -l <"$LIC/licenses/msys2/INDEX.tsv") - 1 ))
    if [ "$ROWS" -eq 2 ]; then
        note_ok "INDEX.tsv 两个包各一行（${ROWS}）"
    else
        note_xx "INDEX.tsv 行数不对：${ROWS}，期望 2"
    fi
else
    note_xx "缺 INDEX.tsv"
fi
if [ -f "$LIC/THIRD-PARTY.md" ]; then
    MISSING=""
    for needle in "$MPV_DIR_NAME" "$FOO_DIR_NAME" "0.42.0-2" "spdx:GPL-2.0-or-later" "spdx:MIT" \
        "nova-native-sources" "5F944B027F7FE2091985AA2EFA11531AA0AA7F57"; do
        grep -qF "$needle" "$LIC/THIRD-PARTY.md" || MISSING="${MISSING} ${needle}"
    done
    LOCK_SHA="$(awk '$1 == "mpv_provider_lock_sha256" { print $2; exit }' "$TMP/lic/pins.lock")"
    grep -qF "$LOCK_SHA" "$LIC/THIRD-PARTY.md" || MISSING="${MISSING} lock_sha256"
    if [ -z "$MISSING" ]; then
        note_ok "THIRD-PARTY.md 覆盖包名/版本/license/签名指纹/源码获取/lock sha256"
    else
        note_xx "THIRD-PARTY.md 缺：${MISSING}"
    fi
else
    note_xx "缺 THIRD-PARTY.md"
fi

fresh "$TMP/lic2"
rm -f "$TMP/lic2/out/packages/"*foo*
expect_fail "缺包文件时收许可必须红" "foo" \
    python3 "$TOOL" licenses --out "$TMP/lic2/out" --lock "$TMP/lic2/provider.lock.json" \
    --dest "$TMP/lic2-lic" --third-party "$TMP/lic2-third.md"

echo "== 4) 真实 lock 的形状（112 包 / 140 DLL，且不含 opengl32/libgallium） =="
if python3 - "$REAL_LOCK" <<'PY'
import json
import sys

lock = json.load(open(sys.argv[1], encoding="utf-8"))
names = {d["name"].lower() for d in lock["closure"]["dlls"]}
assert len(lock["closure"]["packages"]) == 112, len(lock["closure"]["packages"])
assert len(names) == 140, len(names)
bad = sorted(n for n in names if n in ("opengl32.dll", "libgallium_wgl.dll") or "gallium" in n)
assert not bad, bad
PY
then
    note_ok "112 包 / 140 DLL，且没有会顶替 llvmpipe shim 的 opengl32/libgallium"
else
    note_xx "真实 lock 的闭包形状不对（或混进了 opengl32/libgallium）"
fi

echo "== 5) fetch.py 退出码 1 vs 2 在 build.sh 里必须分开（端到端、零网络） =="
# 二进制侧的口径：1 = 产物完整但 release_blocking（源码侧），要继续往下走并独立判定；
# 2 = 硬错误，立刻红；其它 = 未知，也不许当成成功。
FAKE_REPO="$TMP/repo"
rm -rf "$FAKE_REPO"
mkdir -p "$FAKE_REPO/packaging/windows" "$FAKE_REPO/packaging/native-sources/windows-provider"
cp packaging/windows/build.sh "$FAKE_REPO/packaging/windows/build.sh"
cp packaging/windows/pe.py "$FAKE_REPO/packaging/windows/pe.py"
cp packaging/windows/provider.py "$FAKE_REPO/packaging/windows/provider.py"
cp "$FX/provider.lock.json" "$FAKE_REPO/packaging/native-sources/windows-provider/provider.lock.json"
cp -a "$FX/out" "$FAKE_REPO/packaging/native-sources/windows-provider/out"
printf 'version = "9.9.9"\n' >"$FAKE_REPO/Cargo.toml"
printf 'fake license\n' >"$FAKE_REPO/LICENSE"
cp "$FX/pins.lock" "$FAKE_REPO/packaging/windows/pins.lock"
REPO_LOCK_SHA="$(sha256sum "$FX/provider.lock.json" | cut -d' ' -f1)"
python3 - "$FAKE_REPO/packaging/windows/pins.lock" "$REPO_LOCK_SHA" <<'PY2'
import sys
from pathlib import Path

path, sha = Path(sys.argv[1]), sys.argv[2]
lines = [
    f"mpv_provider_lock_sha256 {sha}" if line.startswith("mpv_provider_lock_sha256 ") else line
    for line in path.read_text(encoding="utf-8").splitlines()
]
path.write_text("\n".join(lines) + "\n", encoding="utf-8")
PY2
# 让平台门放行（本机是 Linux），否则跑不到 fetch 那一段。
mkdir -p "$TMP/bin"
cat >"$TMP/bin/uname" <<'EOF'
#!/usr/bin/env bash
case "${1:-}" in -m) printf 'x86_64\n' ;; *) printf 'MINGW64_NT-10.0\n' ;; esac
EOF
cat >"$TMP/bin/cmd" <<'EOF'
#!/usr/bin/env bash
exit 1
EOF
chmod +x "$TMP/bin/uname" "$TMP/bin/cmd"
write_stub() { # $1 = 退出码，$2 = 是否铺夹具（1/0）
    cat >"$FAKE_REPO/packaging/native-sources/windows-provider/fetch.py" <<EOF
import shutil, sys
from pathlib import Path
args = sys.argv[1:]
out = Path(args[args.index('--out') + 1])
here = Path(__file__).resolve().parent
if "$2" == "1":
    shutil.copytree(here / 'out', out)
print("桩 fetch.py：exit $1")
raise SystemExit($1)
EOF
}
run_repo_build() {
    env PATH="$TMP/bin:$PATH" NOVA_PROVIDER_CACHE="$TMP/cache" \
        bash "$FAKE_REPO/packaging/windows/build.sh" --key-mode env \
        --dist "$TMP/dist-$RANDOM" 2>&1
}

write_stub 2 0
expect_fail "fetch.py 退出 2（硬错误）→ 直接红、不调 verify" "硬错误" run_repo_build

write_stub 3 0
expect_fail "fetch.py 退出 3（未知）→ 直接红" "未知退出码" run_repo_build

write_stub 1 1
# 1 要能继续往下走：verify 会拦在 licenses 之前（fixture runtime 已被拷好，理应通过），
# 这条断言只看「没有把 1 当成功、也没把它当硬错误」——输出里要有 1 的说明与 verify 的
# 结论之一。
OUT_ONE="$(run_repo_build)"
if printf '%s' "$OUT_ONE" | grep -qF "fetch.py 退出 1"; then
    note_ok "退出 1 被如实说明（没有吞成成功）"
else
    note_xx "退出 1 没有说明：$(printf '%s' "$OUT_ONE" | tail -n 5)"
fi
if printf '%s' "$OUT_ONE" | grep -qF "OK verify"; then
    note_ok "退出 1 之后继续做二进制侧独立判定（verify 通过）"
else
    note_xx "退出 1 之后没走到 verify：$(printf '%s' "$OUT_ONE" | tail -n 8)"
fi

# 1 + 签名失败：verify 必须把硬错误从「源码侧的 1」里挑出来。
write_stub 1 1
python3 - "$FAKE_REPO/packaging/native-sources/windows-provider/out/PROVENANCE.json" <<'PY2'
import json
import sys

path = sys.argv[1]
doc = json.load(open(path, encoding="utf-8"))
doc["packages"][0]["signature_ok"] = False
doc["signature_ok"] = False
open(path, "w", encoding="utf-8").write(json.dumps(doc, ensure_ascii=False, indent=1) + "\n")
PY2
expect_fail "退出 1 但签名未通过 → verify 硬红" "签名" run_repo_build

echo "== 结果 =="
if [ "$FAILED" -ne 0 ]; then
    echo "有红灯" >&2
    exit 1
fi
echo "全部绿灯"
