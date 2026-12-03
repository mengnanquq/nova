#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
#
# release-assets 的红/绿测试：装配、严格校验、草稿门禁、environment 保护门禁。
# 全部在临时目录里跑（假产物由 tests/make_fixture.py 生成），不联网、不碰 dist/、
# 不读 secret、不建 Release。
#
#   bash packaging/release-assets/tests/red_green.sh
#
# 退出码：0 全部符合预期；1 有断言不符。

set -uo pipefail

HERE="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
TOOL="$HERE/../release_assets.py"
FIXTURE="$HERE/make_fixture.py"
COMMIT="$(printf 'a%.0s' {1..40})"
OTHER_COMMIT="$(printf 'b%.0s' {1..40})"
VERSION="0.1.0"

for bin in python3 zstd split tar sha256sum; do
  command -v "$bin" >/dev/null 2>&1 || { echo "缺工具 ${bin}（测试需要真实 tar/zstd/split）" >&2; exit 77; }
done

WORK="$(mktemp -d "${TMPDIR:-/tmp}/nova-release-assets-test.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

FAILS=0
pass() { printf 'ok   %s\n' "$*"; }
fail() { printf 'FAIL %s\n' "$*" >&2; FAILS=$((FAILS + 1)); }

# expect <rc> <描述> <命令...>：要求命令返回码 == rc，且 rc != 0 时必须有可读报错。
expect() {
  local want="$1" desc="$2"
  shift 2
  local out rc
  out="$("$@" 2>&1)"
  rc=$?
  if [[ "$rc" != "$want" ]]; then
    fail "${desc}（期望 rc=${want}，实际 rc=${rc}）"
    printf '%s\n' "$out" | tail -n 5 | sed 's/^/     /' >&2
    return 1
  fi
  pass "$desc"
}

assemble() { # $1=产物根 $2=输出目录 [额外参数...]
  local fx="$1" out="$2"
  shift 2
  python3 "$TOOL" assemble \
    --linux-dist "$fx/linux" \
    --linux-source "$fx/linux-source" \
    --native-source "$fx/native-source" \
    --windows "$fx/windows" \
    --macos "$fx/macos" \
    --out "$out" \
    --version "$VERSION" \
    --commit "$COMMIT" "$@"
}

# 每次都从干净的假产物开始：一个目录里改坏一件，只测那一件。
fresh() {
  local dir="$1"
  python3 "$FIXTURE" --root "$dir" --commit "$COMMIT" --version "$VERSION" >/dev/null
}

echo "== 绿：装配 + 校验 + 重命名后的 verify.sh 真跑 =="
FX="$WORK/green"
fresh "$FX"
expect 0 "装配 8 个 Linux 包 + AppImage + Windows + macOS + 两个源码归档" assemble "$FX" "$WORK/out-green"
expect 0 "逐件 sha256、无白名单外文件" \
  python3 "$TOOL" verify --dir "$WORK/out-green" --manifest "$WORK/out-green/RELEASE-MANIFEST.json"
expect 0 "重命名后的源码 verify.sh 仍可用（--run-verify）" \
  python3 "$TOOL" verify --dir "$WORK/out-green" --manifest "$WORK/out-green/RELEASE-MANIFEST.json" --run-verify
if [[ -f "$WORK/out-green/Nova-$VERSION-source.SHA256SUMS" \
   && -f "$WORK/out-green/native-sources-$VERSION.SHA256SUMS" \
   && -f "$WORK/out-green/Nova-$VERSION-source.PACK-INFO.json" \
   && -f "$WORK/out-green/native-sources-$VERSION.PACK-INFO.json" ]]; then
  pass "两边的 SHA256SUMS / PACK-INFO 各自带前缀，没有互相覆盖"
else
  fail "源码归档的 sidecar 没有全部带前缀"
fi
if grep -qF "'Nova-$VERSION-source.SHA256SUMS'" "$WORK/out-green/Nova-$VERSION-source.verify.sh"; then
  pass "Linux verify.sh 已改指向重命名后的 SHA256SUMS"
else
  fail "Linux verify.sh 没有改指向重命名后的 SHA256SUMS"
fi
if grep -qF "native-sources-$VERSION.WHOLE.sha256" "$WORK/out-green/native-sources-$VERSION.verify.sh"; then
  pass "原生 verify.sh 已改指向重命名后的 WHOLE.sha256"
else
  fail "原生 verify.sh 没有改指向重命名后的 WHOLE.sha256"
fi
expect 0 "扁平目录的 SHA256SUMS.release 自校验" \
  bash -c "cd '$WORK/out-green' && sha256sum -c SHA256SUMS.release >/dev/null"
expect 0 "verify-release.sh 可用" bash "$WORK/out-green/verify-release.sh"

echo "== 红：缺件 =="
FX="$WORK/missing-deb"
fresh "$FX"
rm -f "$FX/linux/nova_${VERSION}_amd64-ubuntu-26.04.deb" \
      "$FX/linux/nova_${VERSION}_amd64-ubuntu-26.04.deb.sha256"
expect 1 "少一个 deb（只有 7 个 Linux 包）必须拒绝" assemble "$FX" "$WORK/out-missing-deb"

FX="$WORK/missing-sidecar"
fresh "$FX"
rm -f "$FX/windows/nova-${VERSION}-windows-x64.zip.sha256"
expect 1 "Windows 缺逐件 .sha256 必须拒绝" assemble "$FX" "$WORK/out-missing-sidecar"

FX="$WORK/missing-commit"
fresh "$FX"
rm -f "$FX/macos/commit.txt"
expect 1 "缺 commit.txt 必须拒绝（不能假定是同一个 commit）" assemble "$FX" "$WORK/out-missing-commit"

FX="$WORK/missing-part"
fresh "$FX"
rm -f "$FX/native-source/SHA256SUMS"
expect 1 "原生源码归档缺 SHA256SUMS 必须拒绝" assemble "$FX" "$WORK/out-missing-part"

FX="$WORK/missing-provenance"
fresh "$FX"
rm -f "$FX/native-source/PROVENANCE.json"
expect 1 "原生源码归档缺 PROVENANCE.json 必须拒绝（不得用开关跳过）" \
  assemble "$FX" "$WORK/out-missing-provenance"

FX="$WORK/missing-evidence"
fresh "$FX"
expect 0 "（前置）装配成功" assemble "$FX" "$WORK/out-missing-evidence"
mkdir -p "$WORK/ev-missing"
expect 1 "缺播放证据目录时门禁必须拒绝" \
  python3 "$TOOL" gate --manifest "$WORK/out-missing-evidence/RELEASE-MANIFEST.json" \
    --evidence "$WORK/ev-missing"

echo "== 红：重复件 / basename 冲突 =="
FX="$WORK/dupe-deb"
fresh "$FX"
cp "$FX/linux/nova_${VERSION}_amd64-debian-13.deb" "$FX/linux/nova_${VERSION}_amd64-debian-13-copy.deb"
cp "$FX/linux/nova_${VERSION}_amd64-debian-13.deb.sha256" \
   "$FX/linux/nova_${VERSION}_amd64-debian-13-copy.deb.sha256"
sed -i "s/nova_${VERSION}_amd64-debian-13\.deb/nova_${VERSION}_amd64-debian-13-copy.deb/" \
  "$FX/linux/nova_${VERSION}_amd64-debian-13-copy.deb.sha256"
expect 1 "多一个 deb（9 个 Linux 包）必须拒绝" assemble "$FX" "$WORK/out-dupe-deb"

FX="$WORK/dupe-appimage"
fresh "$FX"
cp "$FX/linux/Nova-x86_64.AppImage" "$FX/linux/Nova-x86_64-copy.AppImage"
cp "$FX/linux/Nova-x86_64.AppImage.sha256" "$FX/linux/Nova-x86_64-copy.AppImage.sha256"
sed -i 's/Nova-x86_64\.AppImage/Nova-x86_64-copy.AppImage/' "$FX/linux/Nova-x86_64-copy.AppImage.sha256"
expect 1 "两个 AppImage 必须拒绝" assemble "$FX" "$WORK/out-dupe-appimage"

FX="$WORK/dupe-source"
fresh "$FX"
cp "$FX/native-source/WHOLE.sha256" "$FX/native-source/WHOLE-copy.sha256"
expect 1 "原生归档多出未列明的 sidecar 必须拒绝" assemble "$FX" "$WORK/out-dupe-source"

FX="$WORK/whitelist"
fresh "$FX"
printf 'secret\n' >"$FX/windows/NOVA_TMDB_KEY.txt"
expect 1 "输入目录出现白名单外文件必须拒绝" assemble "$FX" "$WORK/out-whitelist"

echo "== 红：调包 / 错 SHA / 错 commit =="
FX="$WORK/swap"
fresh "$FX"
# 用另一份内容替换 deb，但保留原 .sha256：典型“调包”。
printf 'tampered\n' >"$FX/linux/nova_${VERSION}_amd64-ubuntu-24.04.deb"
expect 1 "最终包字节与 .sha256 不符必须拒绝" assemble "$FX" "$WORK/out-swap"

FX="$WORK/badsha-sidecar"
fresh "$FX"
sed -i 's/^[0-9a-f]\{64\}/'"$(printf '0%.0s' {1..64})"'/' "$FX/linux/Nova-x86_64.AppImage.sha256"
expect 1 "AppImage 的 .sha256 被改成别的 hash 必须拒绝" assemble "$FX" "$WORK/out-badsha-sidecar"

FX="$WORK/badpart"
fresh "$FX"
part="$(find "$FX/native-source" -name '*.tar.zst.part-*' | head -n 1)"
printf 'X' >>"$part"
expect 1 "分卷被改一个字节必须拒绝" assemble "$FX" "$WORK/out-badpart"

FX="$WORK/badcommit"
fresh "$FX"
printf '%s\n' "$OTHER_COMMIT" >"$FX/macos/commit.txt"
expect 1 "macOS 产物的 commit 与发布 commit 不同必须拒绝" assemble "$FX" "$WORK/out-badcommit"

FX="$WORK/badpackinfo"
fresh "$FX"
python3 - "$FX/linux-source/PACK-INFO.json" <<'PY'
import json, sys
p = sys.argv[1]
d = json.load(open(p, encoding="utf-8"))
d["commit"] = "b" * 40
json.dump(d, open(p, "w", encoding="utf-8"), indent=2)
PY
expect 1 "Linux 源码归档 PACK-INFO.commit 不同必须拒绝" assemble "$FX" "$WORK/out-badpackinfo"

FX="$WORK/badruntime"
fresh "$FX"
python3 - "$FX/linux-source/Nova-x86_64.AppImage.runtime.json" <<'PY'
import json, sys
p = sys.argv[1]
d = json.load(open(p, encoding="utf-8"))
d["digest_md5"]["shipped_hex"] = "f" * 32
json.dump(d, open(p, "w", encoding="utf-8"), indent=2)
PY
expect 1 "runtime 记录 digest 与算法结果不符必须拒绝" assemble "$FX" "$WORK/out-badruntime"

FX="$WORK/blocking-native"
python3 "$FIXTURE" --root "$FX" --commit "$COMMIT" --version "$VERSION" --native-blocking >/dev/null
expect 1 "原生源码归档 release_blocking=true（Windows 缺口未补）必须拒绝" \
  assemble "$FX" "$WORK/out-blocking-native"

FX="$WORK/bad-deviation"
fresh "$FX"
python3 - "$FX/native-source/PROVENANCE.json" <<'PY'
import json, sys
p = sys.argv[1]
d = json.load(open(p, encoding="utf-8"))
d["platforms"]["windows"]["accepted_deviations"][0]["blocking"] = True
json.dump(d, open(p, "w", encoding="utf-8"), indent=2)
PY
expect 1 "known_deviation 被标成 blocking 必须拒绝（偏差不能当豁免）" \
  assemble "$FX" "$WORK/out-bad-deviation"

FX="$WORK/provider-facts"
fresh "$FX"
python3 - "$FX/native-source/PROVENANCE.json" <<'PY'
import json, sys
p = sys.argv[1]
d = json.load(open(p, encoding="utf-8"))
d["platforms"]["windows"]["provider"]["facts"]["sources_archived"] = False
json.dump(d, open(p, "w", encoding="utf-8"), indent=2)
PY
expect 1 "provider facts 有一项 false 必须拒绝（release_blocking 不能自报 false）" \
  assemble "$FX" "$WORK/out-provider-facts"

FX="$WORK/short-commit"
fresh "$FX"
expect 1 "短 commit 必须拒绝" assemble "$FX" "$WORK/out-short-commit" --commit "${COMMIT:0:12}"

echo "== 红：装配后的目录被篡改 =="
FX="$WORK/tamper-after"
fresh "$FX"
expect 0 "（前置）装配成功" assemble "$FX" "$WORK/out-tamper"
printf 'evil\n' >"$WORK/out-tamper/nova-${VERSION}-windows-x64.zip"
expect 1 "装配后被替换的最终包必须被 verify 抓出" \
  python3 "$TOOL" verify --dir "$WORK/out-tamper" --manifest "$WORK/out-tamper/RELEASE-MANIFEST.json"
printf 'extra\n' >"$WORK/out-tamper/leftover-debug.log"
expect 1 "扁平目录多出白名单外文件必须被 verify 抓出" \
  python3 "$TOOL" verify --dir "$WORK/out-tamper" --manifest "$WORK/out-tamper/RELEASE-MANIFEST.json"

FX="$WORK/broken-rename"
fresh "$FX"
expect 0 "（前置）装配成功" assemble "$FX" "$WORK/out-broken-rename"
# 把重命名后的 verify.sh 改回引用原始名：必须红（证明 --run-verify 真的会跑脚本）。
sed -i "s/'Nova-$VERSION-source\.SHA256SUMS'/SHA256SUMS/" "$WORK/out-broken-rename/Nova-$VERSION-source.verify.sh"
expect 1 "重命名后的 verify.sh 引用错名时 --run-verify 必须红" \
  python3 "$TOOL" verify --dir "$WORK/out-broken-rename" \
    --manifest "$WORK/out-broken-rename/RELEASE-MANIFEST.json" --run-verify

echo "== 门禁：实际运行报告 + 绑定到下载的最终包字节 =="
FX="$WORK/gate"
fresh "$FX"
expect 0 "（前置）装配成功" assemble "$FX" "$WORK/out-gate"
MANIFEST="$WORK/out-gate/RELEASE-MANIFEST.json"
EVID="$WORK/evidence"
mkdir -p "$EVID"

# 造报告：Linux 用 nova-native-smoke/run/1（被测=解包后的 AppRun，配 accept 绑定），
# Windows 用 nova-windows-smoke/run/1，macOS 用 nova-native-smoke/run/1。
# 覆盖表达式用环境变量传入，避免 heredoc 嵌套。
write_report() { # $1=附件名 $2=平台 $3=覆盖表达式（可空）
  local asset="$1" platform="$2"
  RG_ASSET="$asset" RG_PLATFORM="$platform" RG_OVERRIDE="${3:-pass}" \
  RG_BINDING_OVERRIDE="${4:-pass}" \
  RG_OUT="$WORK/out-gate" RG_EVID="$EVID" python3 - <<'PY'
import hashlib, io, json, os, tarfile, zipfile

asset = os.environ["RG_ASSET"]
platform = os.environ["RG_PLATFORM"]
override = os.environ["RG_OVERRIDE"]
out = os.environ["RG_OUT"]
evid = os.environ["RG_EVID"]
version = "0.1.0"


def sha(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


if platform == "windows":
    with zipfile.ZipFile(os.path.join(out, asset)) as zf:
        payload = zf.read("nova-desktop.exe")
    data = {
        "schema": "nova-windows-smoke/run/1",
        "verdict": {
            "passed": True,
            "checks": [{"id": c, "ok": True, "detail": "ok"} for c in (
                "binary_identity", "isolation", "platform_evidence", "window_owned",
                "login", "catalog", "stream_served", "session_reported", "window_pixels",
                "video_frames", "position_advance", "frames_change",
                "expected_color_phases", "not_gui_only_motion", "no_secret_leak")],
            "summary": {"verified_color_samples": 4},
        },
        "run": {
            "binary": {"version": f"nova-desktop {version}", "sha256": sha(payload)},
            "platform": {"system": "Windows", "interactive_desktop": True,
                         "desktop_capture_used": False,
                         "capture_method": "printwindow"},
            "window": {"pid_owned": True, "hwnd_is_desktop": False},
        },
        "fixture": {"clip": {"coverage": 1.0, "sha256": "a" * 64}},
        "samples": [{"position_ms": 1000}, {"position_ms": 3500}, {"position_ms": 6000}],
    }
    name = asset + ".windows-smoke.json"
elif platform == "macos":
    with tarfile.open(os.path.join(out, asset), "r:gz") as tf:
        member = [m for m in tf.getmembers()
                  if m.name.endswith("Nova.app/Contents/MacOS/nova-desktop")][0]
        payload = tf.extractfile(member).read()
    data = {
        "schema": "nova-native-smoke/run/1",
        "verdict": {
            "passed": True,
            "checks": [{"id": c, "ok": True, "detail": "ok"} for c in (
                "binary_identity", "isolation", "login", "catalog", "stream_served",
                "session_reported", "window_pixels", "video_frames", "position_advance",
                "frames_change", "expected_color_phases", "not_gui_only_motion",
                "no_secret_leak", "platform_evidence")],
            "summary": {"verified_color_samples": 4},
        },
        "run": {
            "binary": {"version": f"nova-desktop {version}", "sha256": sha(payload)},
            "platform": {"system": "Darwin", "evidence": "nova-window-readback"},
        },
        "fixture": {"clip": {"coverage": 1.0, "sha256": "b" * 64}},
        "samples": [{"position_ms": 1000}, {"position_ms": 3500}, {"position_ms": 6000}],
    }
    name = asset + ".native-smoke.json"
else:
    # Linux：报告测的是解包后的 AppRun（不是 AppImage 本身），绑定文件把它们钉住。
    apprun_sha = "c" * 64
    data = {
        "schema": "nova-native-smoke/run/1",
        "verdict": {
            "passed": True,
            "checks": [{"id": c, "ok": True, "detail": "ok"} for c in (
                "binary_identity", "isolation", "login", "catalog", "stream_served",
                "session_reported", "window_pixels", "video_frames", "position_advance",
                "frames_change", "expected_color_phases", "not_gui_only_motion",
                "no_secret_leak", "platform_evidence")],
            "summary": {"verified_color_samples": 4},
        },
        "run": {
            "binary": {"version": f"nova-desktop {version}", "sha256": apprun_sha},
            "platform": {"system": "Linux", "display": "wayland",
                         "evidence": "nova-window-readback"},
        },
        "fixture": {"clip": {"coverage": 1.0, "sha256": "d" * 64}},
        "samples": [{"position_ms": 1000}, {"position_ms": 3500}, {"position_ms": 6000}],
    }
    name = asset + ".native-smoke.json"
    exec(override)
    report_path = os.path.join(evid, name)
    with open(report_path, "w", encoding="utf-8") as fh:
        json.dump(data, fh, indent=2)
    report_sha = sha(open(report_path, "rb").read())
    binding = {
        "schema": "nova-linux-candidate/accept/1",
        "mode": "appimage",
        "git_sha": os.environ["RG_COMMIT"],
        "version": version,
        "appimage": {"sha256": sha(open(os.path.join(out, asset), "rb").read())},
        "extracted": {"apprun_sha256": apprun_sha, "nova_desktop_sha256": "e" * 64},
        "smoke": {"result": "通过", "exit_code": 0, "report": "native-smoke.json",
                  "report_sha256": report_sha},
        "key": {"required": True, "verified_in_binary": True, "kind": "real"},
    }
    exec(os.environ.get("RG_BINDING_OVERRIDE", "pass"))
    with open(os.path.join(evid, asset + ".accept.json"), "w", encoding="utf-8") as fh:
        json.dump(binding, fh, indent=2)
    raise SystemExit(0)

exec(override)
with open(os.path.join(evid, name), "w", encoding="utf-8") as fh:
    json.dump(data, fh, indent=2)
PY
}

export RG_COMMIT="$COMMIT"
for item in "Nova-x86_64.AppImage:linux" \
            "nova-${VERSION}-windows-x64.zip:windows" \
            "nova-${VERSION}-macos-arm64.tar.gz:macos"; do
  write_report "${item%:*}" "${item##*:}"
done
expect 0 "三份播放载体都有报告、且绑定到下载的最终包字节时门禁通过" \
  python3 "$TOOL" gate --manifest "$MANIFEST" --evidence "$EVID" --out "$WORK/gate-ok.json" --run-id 1234-1

expect 1 "删掉 macOS 报告必须拒绝" bash -c \
  "rm -f '$EVID/nova-${VERSION}-macos-arm64.tar.gz.native-smoke.json' && \
   python3 '$TOOL' gate --manifest '$MANIFEST' --evidence '$EVID'"
write_report "nova-${VERSION}-macos-arm64.tar.gz" macos

# Windows：报告自报的 exe sha 与 zip 里解出来的 exe 不符（调包/旧产物）
write_report "nova-${VERSION}-windows-x64.zip" windows \
  "data['run']['binary']['sha256'] = 'f' * 64"
expect 1 "Windows 报告 sha 与下载 zip 里的 exe 不一致必须拒绝" \
  python3 "$TOOL" gate --manifest "$MANIFEST" --evidence "$EVID"
write_report "nova-${VERSION}-windows-x64.zip" windows

# Windows：只证明 GUI 在动
write_report "nova-${VERSION}-windows-x64.zip" windows \
  "data['verdict']['passed'] = False"
expect 1 "Windows verdict.passed=false 必须拒绝" \
  python3 "$TOOL" gate --manifest "$MANIFEST" --evidence "$EVID"
write_report "nova-${VERSION}-windows-x64.zip" windows

write_report "nova-${VERSION}-windows-x64.zip" windows \
  "data['verdict']['checks'] = [c for c in data['verdict']['checks'] if c['id'] != 'window_owned']"
expect 1 "Windows 缺必需检查 window_owned 必须拒绝" \
  python3 "$TOOL" gate --manifest "$MANIFEST" --evidence "$EVID"
write_report "nova-${VERSION}-windows-x64.zip" windows

write_report "nova-${VERSION}-windows-x64.zip" windows \
  "data['run']['platform']['desktop_capture_used'] = True"
expect 1 "Windows 用了全桌面截图必须拒绝" \
  python3 "$TOOL" gate --manifest "$MANIFEST" --evidence "$EVID"
write_report "nova-${VERSION}-windows-x64.zip" windows

# Linux：AppImage 报告 schema 混用
write_report "Nova-x86_64.AppImage" linux \
  "data['schema'] = 'nova-release-playback/1'"
expect 1 "Linux 报告 schema 混用（nova-release-playback/1）必须拒绝" \
  python3 "$TOOL" gate --manifest "$MANIFEST" --evidence "$EVID"
write_report "Nova-x86_64.AppImage" linux

# Linux：AppImage 字节换了但绑定没换（下载的包与验收的包不是同一份）
write_report "Nova-x86_64.AppImage" linux "" \
  "binding['appimage']['sha256'] = '0' * 64"
expect 1 "accept 绑定的 AppImage sha 与清单字节不一致必须拒绝" \
  python3 "$TOOL" gate --manifest "$MANIFEST" --evidence "$EVID"
write_report "Nova-x86_64.AppImage" linux

# Linux：报告的被测 AppRun 与 accept 记的 AppRun 不一致（调包）
write_report "Nova-x86_64.AppImage" linux \
  "data['run']['binary']['sha256'] = '9' * 64"
expect 1 "报告被测 AppRun sha 与 accept 记录不一致必须拒绝" \
  python3 "$TOOL" gate --manifest "$MANIFEST" --evidence "$EVID"
write_report "Nova-x86_64.AppImage" linux

# Linux：缺 accept 绑定（只有报告，无法证明下载的 AppImage == 跑过的 AppRun）
mv "$EVID/Nova-x86_64.AppImage.accept.json" "$WORK/accept.bak"
expect 1 "缺 accept 绑定文件时拒绝（不能只凭一份报告）" \
  python3 "$TOOL" gate --manifest "$MANIFEST" --evidence "$EVID"
mv "$WORK/accept.bak" "$EVID/Nova-x86_64.AppImage.accept.json"

# Linux：绑定里的 native-smoke 退出码不是 0
write_report "Nova-x86_64.AppImage" linux "" \
  "binding['smoke']['exit_code'] = 2"
expect 1 "绑定里 native-smoke 退出码非 0（blocked）必须拒绝" \
  python3 "$TOOL" gate --manifest "$MANIFEST" --evidence "$EVID"
write_report "Nova-x86_64.AppImage" linux

# macOS：拉流不完整
write_report "nova-${VERSION}-macos-arm64.tar.gz" macos \
  "data['fixture']['clip']['coverage'] = 0.5"
expect 1 "macOS 证据没拉完夹具视频必须拒绝" \
  python3 "$TOOL" gate --manifest "$MANIFEST" --evidence "$EVID"
write_report "nova-${VERSION}-macos-arm64.tar.gz" macos

# 白名单外文件
printf 'log' >"$EVID/accept.log"
expect 1 "证据目录白名单外文件（accept.log）必须拒绝" \
  python3 "$TOOL" gate --manifest "$MANIFEST" --evidence "$EVID"
rm -f "$EVID/accept.log"

expect 0 "恢复后门禁再次通过（红/绿都真跑过）" \
  python3 "$TOOL" gate --manifest "$MANIFEST" --evidence "$EVID"

echo "== 门禁：无密钥候选产物不进正式草稿 =="
FX="$WORK/nokey"
fresh "$FX"
printf '{"tmdb_key_mode":"env","tmdb_key_set":false}\n' >"$FX/macos/key-marker.txt"
expect 0 "（前置）装配成功（无密钥产物可以进 dry-run 暂存）" assemble "$FX" "$WORK/out-nokey"
expect 1 "macOS 最终包没有内建 key 时草稿门禁必须拒绝" \
  python3 "$TOOL" gate --manifest "$WORK/out-nokey/RELEASE-MANIFEST.json" --evidence "$EVID"

FX="$WORK/nomarker"
fresh "$FX"
rm -f "$FX/windows/key-marker.txt"
expect 0 "（前置）装配成功" assemble "$FX" "$WORK/out-nomarker"
expect 1 "缺 key 标记时草稿门禁必须拒绝" \
  python3 "$TOOL" gate --manifest "$WORK/out-nomarker/RELEASE-MANIFEST.json" --evidence "$EVID"

echo "== environment 实时只读核验（本地合成 HTTP server，不联网） =="
expect 0 "env-probe 红/绿（本地 server）" python3 "$HERE/test_env_probe.py"

echo "== key 环境审计（静态、只读） =="
AUD="$WORK/audit"
mkdir -p "$AUD/packaging/bad" "$AUD/packaging/good"
cat >"$AUD/packaging/bad/build.sh" <<'SH'
#!/usr/bin/env bash
NOVA_TMDB_KEY="${NOVA_TMDB_KEY:-}"
curl -sSfL -o tool https://example.invalid/tool
cargo build --release
SH
cat >"$AUD/packaging/good/build.sh" <<'SH'
#!/usr/bin/env bash
NOVA_TMDB_KEY="${NOVA_TMDB_KEY:-}"
unset NOVA_TMDB_KEY
curl -sSfL -o tool https://example.invalid/tool
cargo build --release
SH
mkdir -p "$AUD/packaging/isolated"
cat >"$AUD/packaging/isolated/build.sh" <<'SH'
#!/usr/bin/env bash
NOVA_KEY_SAVE="${NOVA_TMDB_KEY:-}"
unset NOVA_TMDB_KEY
export -n NOVA_KEY_SAVE
curl -sSfL -o tool https://example.invalid/tool
NOVA_TMDB_KEY="$NOVA_KEY_SAVE" cargo build --release
SH
mkdir -p "$AUD/packaging/conditional"
cat >"$AUD/packaging/conditional/build.sh" <<'SH'
#!/usr/bin/env bash
NOVA_TMDB_KEY="${NOVA_TMDB_KEY:-}"
curl -sSfL -o tool https://example.invalid/tool
cargo build --release
if [ "$MODE" != "builtin" ]; then
  unset NOVA_TMDB_KEY
fi
SH
mkdir -p "$AUD/packaging/commentonly"
cat >"$AUD/packaging/commentonly/build.sh" <<'SH'
#!/usr/bin/env bash
NOVA_TMDB_KEY="${NOVA_TMDB_KEY:-}"
# unset NOVA_TMDB_KEY 只是注释，不是隔离
curl -sSfL -o tool https://example.invalid/tool
cargo build --release
SH
expect 1 "审计抓到下载前未清理 key 的 build.sh" \
  python3 "$HERE/../audit_key_scope.py" --root "$AUD" --strict
expect 1 "条件分支里的 unset 不能洗白下载前的暴露" \
  python3 "$HERE/../audit_key_scope.py" --root "$AUD" --strict
expect 1 "注释里的 unset 不能被当成真实隔离" \
  python3 "$HERE/../audit_key_scope.py" --root "$AUD" --strict
rm -rf "$AUD/packaging/bad" "$AUD/packaging/conditional" "$AUD/packaging/commentonly"
expect 0 "清理 key 后再下载 + NOVA_KEY_SAVE 隔离的 build.sh 审计通过" \
  python3 "$HERE/../audit_key_scope.py" --root "$AUD" --strict

# workflow 内联 run：step env 的 NOVA_TMDB_KEY 是导出的，grep 等子进程会继承。
mkdir -p "$AUD/.github/workflows"
cat >"$AUD/.github/workflows/release.yml" <<'YAML'
name: fixture
on: push
jobs:
  build:
    runs-on: ubuntu-24.04
    steps:
      - name: Check TMDB key (missing env unset)
        env:
          NOVA_TMDB_KEY: ${{ secrets.TMDB_KEY }}
        run: |
          key="${NOVA_TMDB_KEY:-}"
          if [ -z "$key" ]; then
            exit 1
          fi
      - name: Verify key (grep before unset)
        env:
          NOVA_TMDB_KEY: ${{ secrets.TMDB_KEY }}
        run: |
          key="${NOVA_TMDB_KEY:-}"
          if ! grep -qF -f <(printf '%s' "$key") dist/bin; then
            exit 1
          fi
          unset NOVA_TMDB_KEY
YAML
expect 1 "workflow 内联 run 未在首个外部命令前 unset 必须红" \
  python3 "$HERE/../audit_key_scope.py" --root "$AUD" --strict

cat >"$AUD/.github/workflows/release.yml" <<'YAML'
name: fixture
on: push
jobs:
  build:
    runs-on: ubuntu-24.04
    steps:
      - name: Check TMDB key (builtins only, still unset)
        env:
          NOVA_TMDB_KEY: ${{ secrets.TMDB_KEY }}
        run: |
          key="${NOVA_TMDB_KEY:-}"
          unset NOVA_TMDB_KEY
          if [ -z "$key" ]; then
            exit 1
          fi
      - name: Verify key (grep after unset)
        env:
          NOVA_TMDB_KEY: ${{ secrets.TMDB_KEY }}
        run: |
          key="${NOVA_TMDB_KEY:-}"
          unset NOVA_TMDB_KEY
          if ! grep -qF -f <(printf '%s' "$key") dist/bin; then
            exit 1
          fi
      - name: Build (env passed to build.sh, audited there)
        env:
          NOVA_TMDB_KEY: ${{ secrets.TMDB_KEY }}
        run: packaging/appimage/build.sh
YAML
expect 0 "workflow 内联 run 先 unset 后 grep 通过，build.sh 步骤交给脚本审计" \
  python3 "$HERE/../audit_key_scope.py" --root "$AUD" --strict

echo
if [[ "$FAILS" -ne 0 ]]; then
  printf '%d 项不符\n' "$FAILS" >&2
  exit 1
fi
printf '全部通过\n'
