#!/usr/bin/env python3
"""Offline invariants for provider.lock.json. No network, no package extraction."""
import json
import re
import sys
from pathlib import Path

here = Path(__file__).resolve().parent
lock_path = here.parent / "provider.lock.json"
lock = json.loads(lock_path.read_text(encoding="utf-8"))
fail = []


def check(cond, msg):
    if not cond:
        fail.append(msg)


check(lock.get("schema") == 2, "schema 必须为 2")
check(lock.get("candidate", {}).get("status") == "CANDIDATE_NOT_ACCEPTED", "候选状态必须显式")
check(lock["forensics"]["run"]["run_id"] == 46641997545, "zhongfly run id 变了")
check(lock["forensics"]["run"]["conclusion"] == "success", "run 结论变了")
check("insufficient" in lock["forensics"]["conclusion"], "取证结论必须明确 insufficient")
check(lock["forensics"]["logs_artifact"]["inner_logs_7z_sha256"].startswith("65e2af94"), "logs.7z hash")
check(lock["forensics"]["mpv_winbuild_cmake"]["commit"] == "7e36e1eab5094a642c5a3c1771551f06b5ec3224", "构建脚本 commit")
check(lock["forensics"]["recipe_refs"]["floating"] >= 90, "浮动 recipe 统计")

packages = lock["closure"]["packages"]
dlls = lock["closure"]["dlls"]
check(len(packages) == 112, f"包数应为 112，实际 {len(packages)}")
check(len(dlls) == 140, f"DLL 数应为 140，实际 {len(dlls)}")
check(len({p["package"] for p in packages}) == len(packages), "包名重复")

HEX = re.compile(r"^[0-9a-f]{64}$")
for p in packages:
    check(HEX.match(p.get("sha256", "")), f"{p['package']}: 包 sha256 格式")
    check(p.get("url", "").startswith("https://"), f"{p['package']}: 包 URL")
    check(p.get("signature", {}).get("ok") is True, f"{p['package']}: 签名未验证")
    check(HEX.match(p.get("signature", {}).get("sha256", "")), f"{p['package']}: 签名 sha256")
    check(bool(re.fullmatch(r"[0-9a-f]{40}", p.get("recipe_commit") or "")), f"{p['package']}: recipe commit 非 40 位")
    check(bool(p.get("recipe", {}).get("path")), f"{p['package']}: 缺 recipe 路径")
    kinds = {s.get("kind") for s in p.get("sources", [])}
    check(bool(kinds & {"url", "vcs", "recipe_file"}), f"{p['package']}: 没有任何可下载 source")
    check(bool(p.get("license")), f"{p['package']}: 缺 license 元数据")

names = {d["name"].lower() for d in dlls}
check("libmpv-2.dll" in names, "闭包缺 libmpv-2.dll")
for d in dlls:
    check(HEX.match(d.get("sha256", "")), f"{d['name']}: DLL sha256 格式")
    check(bool(d.get("package")), f"{d['name']}: 缺提供者包")
check({d["package"] for d in dlls} == {p["package"] for p in packages}, "DLL 提供者集合与包集合不一致")

cand = lock["candidate"]
check(HEX.match(cand.get("mpv_sha256", "")), "mpv 包 hash")
check(cand.get("mpv_recipe_commit") == "6859e2b2f3fe4daba3f2913f22ce56d8cd300740", "mpv recipe")
check(cand.get("keyring", {}).get("sha256", "").startswith("a9a02c41"), "keyring hash")
check("OPENGL32.dll" in cand["capabilities"]["opengl"]["libmpv_direct_imports"], "OpenGL 导入缺失")
check(lock.get("consumer_artifacts", {}).get("libmpv.dll.a", {}).get("sha256", "").startswith("147c27ee"), "importlib hash")

ids = {g.get("id") for g in lock.get("gaps", [])}
for want in ("msys2-build-time-deps-not-retained", "sources-not-archived", "source-refs-unresolved", "importlib-msvc", "runtime-closure-size", "wine-only-smoke"):
    check(want in ids, f"缺缺口：{want}")

refs = [s for p in packages for s in p.get("sources", [])]
check(len(refs) == 374, f"source ref 总数应为 374，实际 {len(refs)}")
unresolved = [s for s in refs if "$" in s.get("ref", "")]
check(not unresolved, f"未展开 ref 应为 0，实际 {len(unresolved)}：{[s['ref'] for s in unresolved][:3]}")
kinds = {s.get("kind") for s in refs}
check(kinds == {"url", "signature", "recipe_file", "vcs"}, f"source kind 集合异常：{kinds}")
for s in refs:
    if s["kind"] in ("url", "vcs"):
        check(bool(s.get("declared_sha256")) or s["kind"] == "vcs", f"{s['ref']}: URL source 缺声明 sha256")
vcs = [s for s in refs if s.get("kind") == "vcs"]
check(len(vcs) == 7, f"VCS ref 应为 7，实际 {len(vcs)}")

if fail:
    print("FAIL")
    for f in fail:
        print(" -", f)
    raise SystemExit(1)
print(f"OK: {len(packages)} packages, {len(dlls)} dlls, {len(refs)} source refs")
