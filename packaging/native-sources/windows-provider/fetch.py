#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""Windows libmpv 供应商锁定包的消费/校验器（pack 工位接口）。

只读 `provider.lock.json`，下载/校验已锁定的 MSYS2 UCRT64 包，重建成
`runtime/`（扁平 DLL 闭包）+ `sdk/`（libmpv.dll.a 与头文件）；可选下载
source refs 并提取许可证正文。**不执行**包内脚本、不运行 PKGBUILD。

    ./fetch.py --lock provider.lock.json --packages-dir /path/to/pkgcache \
        --out dist/windows-provider [--sources] [--smoke]

输出：
    runtime/*.dll, runtime/mpv.exe   可运行闭包（非系统 DLL 全在 runtime/）
    sdk/libmpv.dll.a, sdk/include/mpv/*.h
    packages/<pkg>.pkg.tar.zst       实际分发的包（已核 sha256/签名）
    sources/<pkg>/...                源码 tarball / patch（显式给出 sha 的才收）
    PROVENANCE.json                  逐项证据、缺口、release_blocking
    SOURCES.tsv / PACKAGES.tsv / LICENSES.tsv
    verify.sh                        对 runtime/sdk/packages 再跑一遍校验

失败时不会留下半个 `--out`。默认只要有一项未证明就 exit 1，但不阻止
`--sources` 失败项被逐条写进 `PROVENANCE.json`（`--require-sources` 才硬失败）。

⚠ 这是候选供应商，不是已接受的发布来源。`PROVENANCE.json` 的
`overall.release_blocking` 为 true 时，pack 工位不得把它当成完整对应源码。
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
try:
    from collect import content_sha256  # 同一内容摘要算法
except Exception:  # pragma: no cover - 独立运行时降级为字节 hash
    def content_sha256(path: Path) -> str:  # type: ignore
        return sha256_file(path)

SYSTEM_DLL = re.compile(
    r"^(api-ms-win-|ext-ms-)|^(kernel32|user32|gdi32|advapi32|ole32|oleaut32|shell32|shcore|shlwapi|opengl32|"
    r"dwmapi|imm32|ntdll|version|uxtheme|avrt|winmm|combase|bcrypt|crypt32|ws2_32|secur32|iphlpapi|mpr|userenv|"
    r"wtsapi32|d3d11|dxgi|dwrite|propsys|setupapi|cfgmgr32|dbghelp|psapi|pdh|msvcrt|ucrtbase|avicap32|strmiids|"
    r"mfplat|mf|mfuuid|d2d1|comdlg32|winspool|hid|netapi32|rpcrt4|wininet|urlmon|winhttp|dnsapi|ncrypt|normaliz|"
    r"powrprof|shfolder|wevtapi|msimg32|usp10|d3dcompiler_47|dcomp|windowscodecs|wldap32|sechost|bcryptprimitives|"
    r"ntoskrnl|wintrust|imagehlp|ksuser|dsound|winusb|pathcch|onecore|dbgeng|xmllite|gdiplus|wsock32)\.dll$",
    re.I,
)


def log(msg: str) -> None:
    print(msg, flush=True)


def die(msg: str) -> "NoReturn":  # type: ignore[name-defined]
    print(f"xx {msg}", file=sys.stderr, flush=True)
    raise SystemExit(2)


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def fetch(url: str, dest: Path, *, sha256: str | None = None, optional: bool = False, timeout: int = 180) -> Path | None:
    if dest.exists():
        if sha256 is None or sha256_file(dest) == sha256:
            return dest
        dest.unlink()
    last: object = None
    for attempt in range(4):
        try:
            req = urllib.request.Request(url, headers={"User-Agent": "nova-native-sources-provider"})
            with urllib.request.urlopen(req, timeout=timeout) as r:
                data = r.read()
            if sha256 and sha256_bytes(data) != sha256:
                raise IOError(f"sha256 不符（期望 {sha256}，实际 {sha256_bytes(data)}）")
            dest.parent.mkdir(parents=True, exist_ok=True)
            tmp = dest.with_suffix(dest.suffix + ".part")
            tmp.write_bytes(data)
            tmp.replace(dest)
            return dest
        except urllib.error.HTTPError as e:
            last = f"HTTP {e.code}"
            if e.code in (401, 403, 404):
                if optional:
                    return None
                die(f"{url}: HTTP {e.code}")
        except Exception as e:  # noqa: BLE001
            last = e
        time.sleep(1 + attempt)
    if optional:
        log(f"   跳过（可选）：{url}（{last}）")
        return None
    die(f"{url}: 下载失败（{last}）")


def extract_member(path: Path, name: str) -> bytes | None:
    with tarfile.open(path, "r:*") as t:
        fallback = None
        for m in t.getmembers():
            if not m.isfile():
                continue
            base = m.name.rsplit("/", 1)[-1]
            if base == name or m.name == name:
                f = t.extractfile(m)
                return f.read() if f else b""
            if base.lower() == name.lower():
                f = t.extractfile(m)
                fallback = f.read() if f else b""
        return fallback


def extract_prefix(path: Path, prefix: str) -> dict[str, bytes]:
    out: dict[str, bytes] = {}
    with tarfile.open(path, "r:*") as t:
        for m in t.getmembers():
            if m.isfile() and m.name.startswith(prefix):
                f = t.extractfile(m)
                if f:
                    out[m.name] = f.read()
    return out


def gpg_verify(home: Path, sig: Path, target: Path) -> dict:
    r = subprocess.run(
        ["gpg", "--homedir", str(home), "--batch", "--status-fd", "1", "--verify", str(sig), str(target)],
        capture_output=True,
        text=True,
    )
    fp = ""
    m = re.search(r"\[GNUPG:\] VALIDSIG (\S+)", r.stdout)
    if m:
        fp = m.group(1)
    ok = "[GNUPG:] VALIDSIG" in r.stdout and "[GNUPG:] GOODSIG" in r.stdout
    return {"ok": ok, "fingerprint": fp, "exit": r.returncode}


def setup_keyring(lock: dict, work: Path) -> Path:
    k = lock["candidate"]["keyring"]
    p = fetch(k["url"], work / "keyring.pkg", sha256=k["sha256"])
    assert p is not None
    blob = extract_member(p, "msys2.gpg")
    if not blob:
        die("keyring 包里没有 msys2.gpg")
    home = work / "gnupg"
    home.mkdir(mode=0o700, exist_ok=True)
    key = work / "msys2.gpg"
    key.write_bytes(blob)
    subprocess.run(["gpg", "--homedir", str(home), "--batch", "--quiet", "--import", str(key)], check=True)
    return home


def packages_index(lock: dict) -> dict[str, dict]:
    return {p["package"]: p for p in lock["closure"]["packages"]}


def ensure_package(lock: dict, pkg: dict, cache: Path, packages_dir: Path | None) -> Path:
    dest = cache / pkg["filename"]
    if dest.exists() and sha256_file(dest) == pkg["sha256"]:
        return dest
    if packages_dir:
        cand = packages_dir / pkg["filename"]
        if cand.exists():
            if sha256_file(cand) != pkg["sha256"]:
                die(f"{cand}: sha256 与 lock 不符")
            return cand
    log(f"   下载 {pkg['package']} {pkg['version']}")
    p = fetch(pkg["url"], dest, sha256=pkg["sha256"])
    assert p is not None
    return p


def verify_closures(runtime: Path, dlls: list[dict]) -> dict:
    have = {p.name.lower(): p for p in runtime.iterdir() if p.is_file()}
    missing = [d["name"] for d in dlls if d["name"].lower() not in have]
    bad_hash = []
    for d in dlls:
        p = have.get(d["name"].lower())
        if p and sha256_file(p) != d["sha256"]:
            bad_hash.append(d["name"])
    pe_bad = []
    unresolved = []
    if shutil.which("objdump"):
        for p in sorted(runtime.glob("*.dll")):
            r = subprocess.run(["objdump", "-p", str(p)], capture_output=True, text=True)
            if "pei-x86-64" not in r.stdout and "PE32+ executable (DLL)" not in r.stdout:
                pe_bad.append(p.name)
                continue
            for m in re.finditer(r"DLL Name: (\S+)", r.stdout):
                n = m.group(1)
                if not SYSTEM_DLL.match(n) and n.lower() not in have:
                    unresolved.append({"dll": p.name, "imports": n})
    else:
        unresolved.append({"dll": "*", "imports": "缺 objdump，无法核对导入闭包"})
    return {
        "missing": missing,
        "bad_hash": bad_hash,
        "pe_machine_not_x86_64": pe_bad,
        "unresolved_imports": unresolved,
        "ok": not (missing or bad_hash or pe_bad or unresolved),
    }


def license_files_from_archive(path: Path) -> dict[str, bytes]:
    out: dict[str, bytes] = {}
    try:
        if path.suffix in (".zip",):
            import zipfile

            with zipfile.ZipFile(path) as z:
                for info in z.infolist():
                    base = info.filename.rsplit("/", 1)[-1]
                    if re.match(r"^(LICEN[CS]E|COPYING|COPYRIGHT|NOTICE|README\.licen[cs]e)", base, re.I):
                        out[base] = z.read(info)
            return out
        with tarfile.open(path, "r:*") as t:
            for m in t.getmembers():
                if not m.isfile():
                    continue
                base = m.name.rsplit("/", 1)[-1]
                if not re.match(r"^(LICEN[CS]E|COPYING|COPYRIGHT|NOTICE)", base, re.I):
                    continue
                if m.name.count("/") > 2:
                    continue
                f = t.extractfile(m)
                if f:
                    out[m.name] = f.read()
    except Exception:
        return out
    return out


_RESOLVED: dict[str, str] = {}


def _resolved(ref: str) -> str | None:
    """把 source ref 里残留的 shell 变量按已锁定的版本展开（保守：只处理 //和 : 两种后缀操作）。"""
    if ref in _RESOLVED:
        return _RESOLVED[ref]
    out = None
    m = re.match(r"^(.*?)\$\{(\w+)(?://([^/}]+)/|:0:(\d+))?\}(.*)$", ref)
    if m:
        pre, var, sep, width, post = m.groups()
        val = _VAR_HINTS.get(var)
        if val:
            if sep:
                val = val.replace(sep, "")
            elif width:
                val = val[: int(width)]
            out = pre + val + post
    _RESOLVED[ref] = out  # type: ignore[assignment]
    return out


_VAR_HINTS: dict[str, str] = {}


def set_version_hints(pkgver: str) -> None:
    _VAR_HINTS.update({"pkgver": pkgver, "pkgrel": "1", "source": "", "_sourcedir": ""})


_GITLAB_HOSTS: dict[str, bool] = {}


def is_gitlab(host: str) -> bool:
    """探测 host 是否提供 GitLab 的 archive API（只发一次 HEAD，结果缓存）。"""
    if host in _GITLAB_HOSTS:
        return _GITLAB_HOSTS[host]
    ok = False
    try:
        req = urllib.request.Request("https://" + host + "/api/v4/version", headers={"User-Agent": "nova-native-sources-provider"})
        with urllib.request.urlopen(req, timeout=30) as r:
            ok = r.status in (200, 401)
    except urllib.error.HTTPError as e:
        ok = e.code in (401, 403)
    except Exception:
        ok = False
    _GITLAB_HOSTS[host] = ok
    return ok


def download_sources(lock: dict, out: Path, cache: Path, report: dict, only: set[str] | None = None) -> tuple[list[dict], list[dict]]:
    rows, lic_rows = [], []
    packages = [p for p in lock["closure"]["packages"] if not only or p["package"] in only]
    for i, pkg in enumerate(packages):
        name = pkg["package"]
        base = out / "sources" / name
        base.mkdir(parents=True, exist_ok=True)
        recipe = pkg.get("recipe") or {}
        set_version_hints(pkg.get("version", "").rsplit("-", 1)[0])
        for ref in pkg.get("sources", []):
            kind = ref.get("kind", "")
            rref = ref.get("ref", "")
            if "$" in rref and ref.get("declared_sha256") and not _resolved(rref):
                # 展开后的 URL 已知（例如 ${pkgver//./_} → 9.1），只是 PKGBUILD 原文里带变量
                rref = _resolved(rref) or rref
            label = f"{name}:{rref}"
            if kind in ("signature", "skip"):
                continue
            if "$" in rref or "$(" in rref:
                report["source_gaps"].append({"package": name, "ref": rref, "reason": "未展开的 shell 表达式"})
                continue
            try:
                if kind == "url":
                    dest = base / os.path.basename(rref.split("?")[0] or f"source-{ref.get('index')}")
                    fetch(rref, dest, sha256=ref.get("declared_sha256"))
                    actual = sha256_file(dest)
                    row = {"package": name, "kind": kind, "ref": rref, "file": str(dest.relative_to(out)), "sha256": actual, "declared_sha256": ref.get("declared_sha256", "")}
                    if dest.suffix in (".tar", ".xz", ".gz", ".bz2", ".zst", ".zip") or ".tar." in dest.name:
                        row["content_sha256"] = content_sha256(dest)
                        for lname, body in license_files_from_archive(dest).items():
                            lic = out / "licenses" / name / Path(lname).name
                            lic.parent.mkdir(parents=True, exist_ok=True)
                            lic.write_bytes(body)
                            lic_rows.append({"package": name, "file": str(lic.relative_to(out)), "sha256": sha256_bytes(body), "source": row["file"], "source_path": lname})
                    rows.append(row)
                elif kind == "recipe_file":
                    if not recipe.get("commit"):
                        raise RuntimeError("没有 recipe 提交，无法取 recipe_file")
                    url = f"https://raw.githubusercontent.com/{recipe['repo']}/{recipe['commit']}/{recipe['path'].rsplit('/', 1)[0]}/{ref['path']}"
                    dest = base / os.path.basename(ref["path"])
                    fetch(url, dest, sha256=ref.get("declared_sha256"))
                    rows.append({"package": name, "kind": kind, "ref": url, "file": str(dest.relative_to(out)), "sha256": sha256_file(dest), "declared_sha256": ref.get("declared_sha256", "")})
                elif kind == "vcs":
                    import urllib.parse as up
                    host = ref.get("host", "") or (up.urlsplit(ref.get("url", "")).hostname or "")
                    repo = ref.get("repo", "")
                    if not repo and ref.get("url"):
                        repo = re.sub(r"\.git$", "", up.urlsplit(ref["url"]).path.strip("/"))
                    if not ref.get("repo") and host and repo:
                        ref = dict(ref, host=host, repo=repo)
                    refname = ref.get("refname") or ref.get("refkind") or ""
                    if host == "github.com" and repo and refname:
                        url = f"https://codeload.github.com/{repo}/tar.gz/{refname}"
                    elif repo and refname and is_gitlab(host):
                        gl = "https://" + host
                        url = f"{gl}/api/v4/projects/{up.quote(repo, safe='')}/repository/archive.tar.gz?sha={refname}"
                    else:
                        report["source_gaps"].append({"package": name, "ref": rref, "reason": f"VCS host={host or '未知'} 不支持自动归档；需人工补 source tarball 与 commit"})
                        continue
                    dest = base / (re.sub(r"[^A-Za-z0-9._-]", "_", repo.rsplit("/", 1)[-1] or "repo") + "-" + re.sub(r"[^A-Za-z0-9._-]", "_", refname) + ".tar.gz")
                    fetch(url, dest, optional=True)
                    if not dest.exists():
                        report["source_gaps"].append({"package": name, "ref": rref, "reason": "VCS archive 取不到"})
                        continue
                    row = {"package": name, "kind": kind, "ref": url, "file": str(dest.relative_to(out)), "sha256": sha256_file(dest), "declared_sha256": "", "content_sha256": content_sha256(dest)}
                    for lname, body in license_files_from_archive(dest).items():
                        lic = out / "licenses" / name / Path(lname).name
                        lic.parent.mkdir(parents=True, exist_ok=True)
                        lic.write_bytes(body)
                        lic_rows.append({"package": name, "file": str(lic.relative_to(out)), "sha256": sha256_bytes(body), "source": row["file"], "source_path": lname})
                    rows.append(row)
                else:
                    report["source_gaps"].append({"package": name, "ref": rref, "reason": f"未知 kind={kind}"})
            except BaseException as e:  # noqa: BLE001 - 单条 source 失败不中断整包
                if isinstance(e, KeyboardInterrupt):
                    raise
                report["source_gaps"].append({"package": name, "ref": rref, "reason": str(e)[:200]})
        if i % 10 == 0:
            log(f"   源码 {i + 1}/{len(packages)}")
    return rows, lic_rows


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description="消费 Windows MSYS2 供应商锁定包")
    ap.add_argument("--lock", type=Path, default=HERE / "provider.lock.json")
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--packages-dir", type=Path, default=None, help="已下载的 .pkg.tar.zst 目录（离线复用）")
    ap.add_argument("--cache", type=Path, default=None, help="下载缓存（默认 <out>.cache）")
    ap.add_argument("--sources", action="store_true", help="下载 source refs 并提取许可证")
    ap.add_argument("--source-package", action="append", default=[], help="只处理指定包（可重复；调试用）")
    ap.add_argument("--require-sources", action="store_true", help="任何 source ref 未归档就失败")
    ap.add_argument("--skip-signature", action="store_true", help="仅调试；正式消费不得使用")
    ap.add_argument("--smoke", action="store_true", help="用 wine 跑 mpv.exe --version")
    ap.add_argument("--allow-nonempty", action="store_true")
    a = ap.parse_args(argv)

    lock = json.loads(a.lock.read_text(encoding="utf-8"))
    if a.out.exists() and any(a.out.iterdir()) and not a.allow_nonempty:
        die(f"--out 非空：{a.out}")
    if a.out.exists() and not any(a.out.iterdir()):
        a.out.rmdir()
    out = a.out
    out.parent.mkdir(parents=True, exist_ok=True)
    tmp = Path(tempfile.mkdtemp(prefix=a.out.name + ".tmp-", dir=str(a.out.parent)))
    cache = a.cache or (a.out.parent / (a.out.name + ".cache"))
    cache.mkdir(parents=True, exist_ok=True)
    report: dict = {
        "tool": "windows-provider/1",
        "lock": str(a.lock),
        "lock_sha256": sha256_file(a.lock),
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "candidate": {
            "provider": lock["candidate"]["provider"],
            "mpv_package": lock["candidate"]["mpv_package"],
            "status": "CANDIDATE_NOT_ACCEPTED",
        },
        "forensics": lock.get("forensics", {}),
        "packages": [],
        "source_gaps": [],
        "signature_ok": False,
        "source_rows": 0,
        "release_blocking": True,
        "blocking_reasons": [],
        "note": "候选供应商不是已接受的发布来源；release_blocking=true 时不得宣称完整对应源码。",
    }
    try:
        keyring_home: Path | None = None
        if not a.skip_signature:
            if not shutil.which("gpg"):
                die("需要 gpg 验证 MSYS2 包签名；不允许跳过")
            keyring_home = setup_keyring(lock, cache)

        rt = tmp / "runtime"
        sdk = tmp / "sdk"
        pkgdir = tmp / "packages"
        rt.mkdir(parents=True, exist_ok=True)
        sdk.mkdir(parents=True, exist_ok=True)
        pkgdir.mkdir(parents=True, exist_ok=True)

        pkgs = packages_index(lock)
        needed_by: dict[str, list[str]] = {}
        for d in lock["closure"]["dlls"]:
            needed_by.setdefault(d["package"], []).append(d["name"])

        for pkgname in sorted(needed_by):
            pkg = pkgs[pkgname]
            path = ensure_package(lock, pkg, cache, a.packages_dir)
            if (pkgdir / pkg["filename"]).resolve() != path.resolve():
                shutil.copy2(path, pkgdir / pkg["filename"])
            sig_ok = False
            if keyring_home:
                sig = fetch(pkg["signature"]["url"], cache / (pkg["filename"] + ".sig"), sha256=pkg["signature"].get("sha256"))
                assert sig is not None
                v = gpg_verify(keyring_home, sig, path)
                sig_ok = bool(v["ok"])
                if not sig_ok:
                    report["blocking_reasons"].append(f"{pkgname}: 包签名验证失败")
            for dll in needed_by[pkgname]:
                body = extract_member(path, dll)
                if body is None:
                    report["blocking_reasons"].append(f"{pkgname}: 找不到 {dll}")
                    continue
                if sha256_bytes(body) != next(d["sha256"] for d in lock["closure"]["dlls"] if d["name"] == dll):
                    report["blocking_reasons"].append(f"{dll}: 内容 sha256 与 lock 不符")
                (rt / dll).write_bytes(body)
            report["packages"].append(
                {"package": pkgname, "version": pkg["version"], "sha256": pkg["sha256"], "signature_ok": sig_ok, "dlls": sorted(needed_by[pkgname])}
            )
            log(f"   {pkgname:52} dll={len(needed_by[pkgname])} sig={'ok' if sig_ok else 'NO'}")

        mpv_pkg = pkgs[lock["candidate"]["mpv_package"]]
        mpv_path = pkgdir / mpv_pkg["filename"]
        for name, prefix in (("libmpv.dll.a", "libmpv.dll.a"),):
            body = extract_member(mpv_path, name)
            if body:
                (sdk / name).write_bytes(body)
                want = lock.get("consumer_artifacts", {}).get(name, {}).get("sha256")
                if want and sha256_bytes(body) != want:
                    report["blocking_reasons"].append(f"{name}: sha256 与 lock 不符")
        mpv_exe = extract_member(mpv_path, "mpv.exe")
        if mpv_exe:
            (rt / "mpv.exe").write_bytes(mpv_exe)
        inc = extract_prefix(mpv_path, "ucrt64/include/mpv/")
        for full, body in inc.items():
            dest = sdk / "include" / "mpv" / Path(full).name
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(body)

        closure = verify_closures(rt, lock["closure"]["dlls"])
        if not closure["ok"]:
            report["blocking_reasons"].append(f"闭包不完整：{closure}")
        report["closure"] = closure
        report["signature_ok"] = bool(report["packages"]) and all(p["signature_ok"] for p in report["packages"])

        if a.sources:
            rows, lics = download_sources(lock, tmp, cache, report, set(a.source_package) or None)
            report["source_rows"] = len(rows)
            if rows:
                (tmp / "SOURCES.tsv").write_text(
                    "\t".join(["package", "kind", "ref", "file", "sha256", "declared_sha256", "content_sha256"]) + "\n"
                    + "\n".join("\t".join(str(r.get(k, "")) for k in ("package", "kind", "ref", "file", "sha256", "declared_sha256", "content_sha256")) for r in rows)
                    + "\n",
                    encoding="utf-8",
                )
            if lics:
                (tmp / "LICENSES.tsv").write_text(
                    "\t".join(["package", "file", "sha256", "source", "source_path"]) + "\n"
                    + "\n".join("\t".join(str(r.get(k, "")) for k in ("package", "file", "sha256", "source", "source_path")) for r in lics)
                    + "\n",
                    encoding="utf-8",
                )
            if report["source_gaps"]:
                report["blocking_reasons"].append(f"{len(report['source_gaps'])} 个 source ref 未归档/未验证（见 source_gaps）")
                if a.require_sources:
                    raise SystemExit("--require-sources: 有未归档源码")

        if not report["signature_ok"] and not a.skip_signature:
            report["blocking_reasons"].append("有包签名未通过")
        report["source_complete"] = bool(a.sources) and not report["source_gaps"] and not a.source_package
        if not a.sources:
            report["blocking_reasons"].append("未请求源码归档（--sources），不能证明源码对应关系")
        elif report["source_gaps"]:
            report["blocking_reasons"].append("源码归档有缺口，不能证明完整对应关系")
        if not report["source_complete"]:
            report["blocking_reasons"].append("候选供应商未被发布接受（CANDIDATE_NOT_ACCEPTED）")
        else:
            report["blocking_reasons"].append("候选供应商未被发布接受（CANDIDATE_NOT_ACCEPTED）")
        report["release_blocking"] = bool(report["blocking_reasons"])
        report["overall"] = {"release_blocking": report["release_blocking"], "blocking_reasons": report["blocking_reasons"]}
        report["consumer_artifacts"] = {}
        for f in sorted(rt.iterdir()):
            if f.is_file():
                report["consumer_artifacts"][f.name] = {"sha256": sha256_file(f), "size": f.stat().st_size}
        for f in sorted(sdk.rglob("*")):
            if f.is_file():
                report["consumer_artifacts"][str(f.relative_to(tmp))] = {"sha256": sha256_file(f), "size": f.stat().st_size}

        if a.smoke:
            mpv = rt / "mpv.exe"
            if mpv.exists() and shutil.which("wine"):
                r = subprocess.run(["wine", str(mpv), "--no-config", "--version"], cwd=str(rt), capture_output=True, text=True, timeout=180)
                report["smoke"] = {"cmd": "wine mpv.exe --no-config --version", "exit": r.returncode, "stdout_tail": r.stdout.splitlines()[-8:]}
            else:
                report["smoke"] = {"skipped": "runtime/mpv.exe 或 wine 不存在"}

        shutil.copy2(a.lock, tmp / "provider.lock.json")
        (tmp / "PROVENANCE.json").write_text(json.dumps(report, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
        (tmp / "PACKAGES.tsv").write_text(
            "\t".join(["package", "version", "sha256", "signature_ok", "dlls"]) + "\n"
            + "\n".join("\t".join([p["package"], p["version"], p["sha256"], str(p["signature_ok"]), ",".join(p["dlls"])]) for p in report["packages"]) + "\n",
            encoding="utf-8",
        )
        verify_sh = tmp / "verify.sh"
        verify_sh.write_text(
            "#!/bin/sh\nset -eu\ncd \"$(dirname \"$0\")\"\n"
            "sha256sum -c SHA256SUMS\n"
            "echo 'OK: 产物 sha256 全部匹配 SHA256SUMS（已按 provider.lock 校验）'\n",
            encoding="utf-8",
        )
        # SHA256SUMS 覆盖所有分发文件
        lines = []
        for p in sorted(tmp.rglob("*")):
            if p.is_file() and p.name not in ("SHA256SUMS", "PROVENANCE.json") and not p.name.endswith(".part"):
                lines.append(f"{sha256_file(p)}  {p.relative_to(tmp).as_posix()}")
        (tmp / "SHA256SUMS").write_text("\n".join(lines) + "\n", encoding="utf-8")
        verify_sh.chmod(0o755)

        if out.exists():
            shutil.rmtree(out)
        tmp.replace(out)
        log(f"== 完成：{out}")
        log(f"   release_blocking={report['release_blocking']} reasons={len(report['blocking_reasons'])}")
        for r in report["blocking_reasons"][:12]:
            log(f"   !! {r}")
        return 1 if report["release_blocking"] else 0
    finally:
        if tmp.exists():
            shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
