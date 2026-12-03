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


check(lock.get("schema") == 3, "schema 必须为 3")
cand = lock.get("candidate", {})
check(cand.get("status") == "ACCEPTED", "候选状态必须是 ACCEPTED（项目所有者 2026-12-03 的决定）")
decision = cand.get("decision") or {}
check(decision.get("decided_by") == "项目所有者", "接受决定必须写决策人（项目所有者）")
check(decision.get("decided_on") == "2026-12-03", "接受决定必须写日期 2026-12-03")
check("MSYS2" in (decision.get("statement") or ""), "接受决定的表述必须写明 MSYS2")
deviations = cand.get("known_deviations") or []
check(any(d.get("id") == "build-time-deps-not-shipped" for d in deviations), "必须保留构建时依赖偏差（ffmpeg 9.0.2 / 9.1）")
for d in deviations:
    check(d.get("blocking") is False, f"known_deviations[{d.get('id')}] 必须是 non-blocking")
    check(d.get("accepted_by") == "项目所有者", f"known_deviations[{d.get('id')}] 缺接受人")
    check(d.get("accepted_on") == "2026-12-03", f"known_deviations[{d.get('id')}] 缺接受日期")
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
for s in vcs:
    name = s.get("filename") or s.get("url")
    check(bool(re.fullmatch(r"[0-9a-f]{40}", s.get("commit") or "")), f"{name}: VCS commit 必须是完整 40 位")
    check(bool(re.fullmatch(r"[0-9a-f]{40}", s.get("tree") or "")), f"{name}: VCS tree 必须是完整 40 位")
    check(s.get("refkind") in ("commit", "tag"), f"{name}: refkind 必须是 commit/tag")
    arch = s.get("archive") or {}
    check(HEX.match(arch.get("sha256") or ""), f"{name}: archive sha256 缺失")
    check(bool(arch.get("name")) and "/" not in arch.get("name", "/"), f"{name}: archive 名必须是纯文件名")
    check((arch.get("size") or 0) > 0, f"{name}: archive size 必须 > 0")
    check(s.get("verification") in ("VERIFIED_HASH", "VERIFIED_COMMIT"), f"{name}: verification 级别异常")
    if s.get("declared_sha256"):
        same = s["declared_sha256"] == arch.get("sha256")
        check(
            (same and s["verification"] == "VERIFIED_HASH")
            or (not same and s["verification"] == "VERIFIED_COMMIT"),
            f"{name}: verification 与声明 sha256 不一致",
        )
        check(bool(s.get("verification_note")), f"{name}: 缺 verification 说明")
    else:
        check(s["verification"] == "VERIFIED_COMMIT", f"{name}: 没有声明 sha256 时必须记 VERIFIED_COMMIT")
        check("SKIP" in (s.get("verification_note") or ""), f"{name}: 缺 SKIP 说明")
    if s.get("refkind") == "tag":
        check(bool(re.fullmatch(r"[0-9a-f]{40}", s.get("tag_object") or "")), f"{name}: tag 对象必须是 40 位")
check(sum(1 for s in vcs if s["verification"] == "VERIFIED_HASH") == 6, "应有 6 个 VERIFIED_HASH 的 VCS 源")
check(sum(1 for s in vcs if s["verification"] == "VERIFIED_COMMIT") == 1, "应有 1 个 VERIFIED_COMMIT 的 VCS 源（libsoxr）")

if fail:
    print("FAIL")
    for f in fail:
        print(" -", f)
    raise SystemExit(1)
print(f"OK: {len(packages)} packages, {len(dlls)} dlls, {len(refs)} source refs")
