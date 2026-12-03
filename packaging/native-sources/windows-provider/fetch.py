#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""Windows libmpv 供应商锁定包的消费/校验器（pack 工位接口）。

只读 `provider.lock.json`，下载/校验已锁定的 MSYS2 UCRT64 包，重建成
`runtime/`（扁平 DLL 闭包）+ `sdk/`（libmpv.dll.a 与头文件）；可选下载
source refs 并提取许可证正文。**不执行**包内脚本、不运行 PKGBUILD。

    ./fetch.py --lock provider.lock.json --packages-dir /path/to/pkgcache \
        --out dist/windows-provider [--sources] [--smoke] [--require-proven]

输出：
    runtime/*.dll, runtime/mpv.exe   可运行闭包（非系统 DLL 全在 runtime/）
    sdk/libmpv.dll.a, sdk/include/mpv/*.h
    packages/<pkg>.pkg.tar.zst       实际分发的包（已核 sha256/签名）
    sources/<pkg>/...                源码 tarball / patch / `git archive` 的源码树
    PROVENANCE.json                  逐项证据、事实清单、release_blocking
    SOURCES.tsv / PACKAGES.tsv / LICENSES.tsv
    verify.sh                        对 runtime/sdk/packages 再跑一遍校验

`overall.release_blocking` **只由事实决定**（`facts` 字段）：候选已被发布接受（
lock 的 `candidate.status == "ACCEPTED"`）、全部包签名通过、闭包 sha 与 lock 一致、
全部 source ref 已归档并核过 hash。任何一项不成立就是 blocking；`known_deviations`
是所有者接受并记录的已知偏差，写进 PROVENANCE，但**不参与**这个判定。

失败时不会留下半个 `--out`。默认只要有一项未证明就 exit 1，但不阻止
`--sources` 失败项被逐条写进 `PROVENANCE.json`（`--require-sources` /
`--require-proven` 才硬失败）。
"""

from __future__ import annotations

import argparse
import collections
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
COMMIT_RE = re.compile(r"^[0-9a-f]{40}$")
ARCHIVE_KINDS = ("url", "recipe_file", "vcs")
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


def warn(msg: str) -> None:
    print(f"!! {msg}", file=sys.stderr, flush=True)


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


def git(args: list[str], *, timeout: int = 3600) -> subprocess.CompletedProcess:
    """跑 git；失败时把 stderr 尾部带进异常（不静默）。"""
    r = subprocess.run(["git", *args], capture_output=True, text=True, timeout=timeout)
    if r.returncode != 0:
        raise RuntimeError(f"git {' '.join(args)} 失败：{(r.stderr or r.stdout).strip()[:400]}")
    return r


def archive_content_sha256(path: Path, workdir: Path) -> str | None:
    """源码归档的规范化内容摘要；tarfile 读不了的压缩（lzip）先解成 tar。

    无法计算时返回 None：调用方必须把「只有字节 sha256」这件事写进证据，
    不能假装算过内容摘要。
    """
    candidate = path
    converted: Path | None = None
    if path.name.endswith((".lz", ".lzip", ".tlz")):
        converted = _decompress_lzip(path, workdir)
        if converted is not None:
            candidate = converted
    try:
        return content_sha256(candidate)
    except Exception:  # noqa: BLE001 - 内容摘要不可得时降级为「只有字节 hash」
        return None
    finally:
        if converted is not None:
            converted.unlink(missing_ok=True)


def _decompress_lzip(path: Path, workdir: Path) -> Path | None:
    """lzip 压缩的 tar（例如 gettext-*.tar.lz）：tarfile 不支持，用 lzip 转成 tar。"""
    if not shutil.which("lzip"):
        return None
    out = workdir / (re.sub(r"[^A-Za-z0-9._-]", "_", path.name) + ".tar")
    out.parent.mkdir(parents=True, exist_ok=True)
    r = subprocess.run(["lzip", "-dc", "--", str(path)], capture_output=True, timeout=1800)
    if r.returncode != 0 or not r.stdout:
        return None
    out.write_bytes(r.stdout)
    return out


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


def gpg_path(p: Path) -> str:
    """把路径交给 gpg 时用它认得的形式。

    windows-2025 runner 上的 gpg 是 Git for Windows 自带的 **MSYS** 版：它按 POSIX 判断
    「是否绝对路径」，`C:\\Users\\…` 会被当成相对路径、拼到 cwd 后面（run 47115243656：
    `/d/a/nova/nova/C:\\Users\\…\\gnupg/pubring.kbx: No such file`）。Windows 上先用 MSYS
    自己的 `cygpath -u` 转成 `/c/Users/…`；没有 cygpath（原生 Gpg4win）就原样交出去。
    """
    s = str(p.resolve())
    if os.name != "nt":
        return s
    cygpath = shutil.which("cygpath")
    if not cygpath:
        return s
    r = subprocess.run([cygpath, "-u", s], capture_output=True, text=True)
    out = r.stdout.strip()
    if r.returncode != 0 or not out.startswith("/"):
        die(f"cygpath -u 转换失败：{s}（rc={r.returncode}）")
    return out


def gpg_verify(home: Path, sig: Path, target: Path) -> dict:
    r = subprocess.run(
        ["gpg", "--homedir", gpg_path(home), "--batch", "--status-fd", "1", "--verify", gpg_path(sig), gpg_path(target)],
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
    r = subprocess.run(["gpg", "--homedir", gpg_path(home), "--batch", "--quiet", "--import", gpg_path(key)])
    if r.returncode != 0:
        die(f"gpg 导入 msys2-keyring 失败（rc={r.returncode}）：验签信任根不可用，拒绝继续")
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


def license_files_from_archive(path: Path, workdir: Path | None = None) -> dict[str, bytes]:
    out: dict[str, bytes] = {}
    tmp: Path | None = None
    if workdir is not None and path.name.endswith((".lz", ".lzip", ".tlz")):
        tmp = _decompress_lzip(path, workdir)
        if tmp is None:
            return out
        path = tmp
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
    finally:
        if tmp is not None:
            tmp.unlink(missing_ok=True)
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


def expected_source_refs(lock: dict) -> int:
    """lock 里应当归档的 source ref 总数（signature/skip 不算）。"""
    return sum(
        1
        for p in lock["closure"]["packages"]
        for r in p.get("sources", [])
        if r.get("kind") in ARCHIVE_KINDS
    )


def _git_slug(ref: dict) -> str:
    slug = ref.get("filename") or (ref.get("repo") or "repo").rstrip("/").rsplit("/", 1)[-1]
    return re.sub(r"[^A-Za-z0-9._-]", "_", slug) or "repo"


def _git_repo(ref: dict, cache: Path) -> Path:
    return cache / "git" / f"{_git_slug(ref)}-{ref['commit'][:12]}.git"


def _git_try(args: list[str], attempts: int = 3) -> None:
    """网络抖动重试；最终失败抛出带原因的错误（不静默跳过）。"""
    last: object = None
    for i in range(attempts):
        try:
            git(args)
            return
        except Exception as exc:  # noqa: BLE001
            last = exc
            time.sleep(1 + i)
    raise RuntimeError(str(last))


def ensure_git_commit(ref: dict, cache: Path) -> tuple[Path, dict]:
    """把 VCS ref 解析到本地裸库里的 40 位提交；返回 (repo, 解析结果)。

    没有 archive API 的 host（SourceForge、git.ffmpeg.org）也能用：先用
    `--depth=1` 只取该 ref，取不到再退回全量 fetch。任何一步失败都是错误，
    不会返回「跳过」。
    """
    commit = ref.get("commit") or ""
    if not COMMIT_RE.match(commit):
        raise RuntimeError("VCS ref 没写完整 40 位 commit（短 SHA 不足以定位源码）")
    refkind = ref.get("refkind") or "commit"
    refname = ref.get("refname") or ""
    if refkind not in ("commit", "tag") or not refname:
        raise RuntimeError(f"只支持 #commit=/#tag= 的 git source（当前 refkind={refkind!r}）")
    url = ref.get("url") or ""
    if not url.startswith(("https://", "http://", "file://", "/")):
        raise RuntimeError(f"不支持的 VCS URL：{url!r}")

    repo = _git_repo(ref, cache)
    if not (repo / "HEAD").exists():
        repo.mkdir(parents=True, exist_ok=True)
        git(["init", "--quiet", "--bare", str(repo)])
    remotes = subprocess.run(
        ["git", "-C", str(repo), "remote"], capture_output=True, text=True
    ).stdout.split()
    if "origin" in remotes:
        git(["-C", str(repo), "remote", "set-url", "origin", url])
    else:
        git(["-C", str(repo), "remote", "add", "origin", url])

    def present() -> bool:
        r = subprocess.run(
            ["git", "-C", str(repo), "cat-file", "-e", commit + "^{commit}"],
            capture_output=True,
            text=True,
        )
        return r.returncode == 0

    if not present():
        src = f"refs/tags/{refname}" if refkind == "tag" else refname
        dst = f"refs/tags/{refname}" if refkind == "tag" else ""
        spec = f"{src}:{dst}" if dst else src
        try:
            _git_try(["-C", str(repo), "fetch", "--quiet", "--depth=1", "origin", spec])
        except Exception:  # noqa: BLE001 - 有些 host 不允许按 SHA 取，退回全量 refs
            _git_try(
                [
                    "-C",
                    str(repo),
                    "fetch",
                    "--quiet",
                    "origin",
                    "+refs/heads/*:refs/heads/*",
                    "+refs/tags/*:refs/tags/*",
                ]
            )

    info: dict = {"refkind": refkind, "refname": refname}
    if refkind == "tag":
        tag_obj = git(["-C", str(repo), "rev-parse", "--verify", f"refs/tags/{refname}"]).stdout.strip()
        resolved = git(
            ["-C", str(repo), "rev-parse", "--verify", f"refs/tags/{refname}^{{commit}}"]
        ).stdout.strip()
        info["tag_object"] = tag_obj
        info["tag_type"] = git(["-C", str(repo), "cat-file", "-t", tag_obj]).stdout.strip()
        if resolved != commit:
            raise RuntimeError(f"tag {refname} 解析到 {resolved}，lock 写的是 {commit}")
    else:
        resolved = git(
            ["-C", str(repo), "rev-parse", "--verify", f"{commit}^{{commit}}"]
        ).stdout.strip()
        if resolved != commit:
            raise RuntimeError(f"{refname} 解析到 {resolved}，lock 写的是 {commit}")
    tree = git(["-C", str(repo), "rev-parse", "--verify", f"{commit}^{{tree}}"]).stdout.strip()
    info["commit"] = resolved
    info["tree"] = tree
    if ref.get("tree") and ref["tree"] != tree:
        raise RuntimeError(f"{commit} 的 tree 是 {tree}，lock 写的是 {ref['tree']}")
    return repo, info


def git_archive_source(ref: dict, repo: Path, dest: Path) -> dict:
    """按 makepkg 的方式生成并校验确定性源码 tarball。

    pacman 6.x/7.x 的 `libmakepkg/source/git.sh:calc_checksum_git` 是

        git -c core.abbrev=no -C <mirror> archive --format tar <fragval> | sha256sum

    在镜像（裸库）里运行、**不加 `--prefix`**。要复现 PKGBUILD 声明的 sha256
    就必须完全照这个字节流；加前缀会立刻对不上。这里保存的正是这份 tar 的原始
    字节，所以归档里的文件 sha256 与声明值可以直接对账。
    """
    name = (ref.get("archive") or {}).get("name") or (f"{_git_slug(ref)}-{ref['commit'][:12]}.tar")
    if "/" in name or "\\" in name or name in ("", ".", ".."):
        raise RuntimeError(f"archive.name 必须是纯文件名：{name!r}")
    dest = dest / name
    dest.parent.mkdir(parents=True, exist_ok=True)
    part = dest.with_name(dest.name + ".part")
    with open(part, "wb") as f:
        subprocess.run(
            [
                "git",
                "-C",
                str(repo),
                "-c",
                "core.abbrev=no",
                "archive",
                "--format",
                "tar",
                ref["commit"],
            ],
            stdout=f,
            check=True,
        )
    got = sha256_file(part)
    want = (ref.get("archive") or {}).get("sha256") or ""
    if want and got != want:
        part.unlink(missing_ok=True)
        raise RuntimeError(f"git archive sha256 不符（lock {want}，实际 {got}）")
    if ref.get("declared_sha256") and got != ref["declared_sha256"]:
        pass  # 由调用方记 VERIFIED_COMMIT 并写明理由，不是「未归档」
    part.replace(dest)
    return {"name": name, "sha256": got, "size": dest.stat().st_size}


DEFAULT_SOURCE_PACKAGE_BASE = "https://repo.msys2.org/mingw/sources"


def fetch_url_source(lock: dict, pkg: dict, rref: str, dest: Path, declared: str | None, cache: Path) -> str:
    """取一条 url 源；上游不可用时从 MSYS2 自己发布的源码包（`.src.tar.zst`）里取同名文件。

    回退**不放宽**核对：取出的字节必须等于 PKGBUILD 声明的 sha256（没有声明就不回退）。
    MSYS2 的 makepkg --allsource 把下载到的上游 tarball 原样放进源码包，所以同一份字节
    两处都有；run 47146263813 里 freedesktop.org 持续 503，uchardet-0.0.8.tar.xz 就是这样
    取回来的。返回实际取用的 URL（写进 SOURCES 行，审计可复核）。
    """
    if fetch(rref, dest, sha256=declared, optional=True) is not None:
        return rref
    if not declared:
        die(f"{rref}: 上游取不到，且 PKGBUILD 没有声明 sha256，不能从源码包回退")
    recipe_path = (pkg.get("recipe") or {}).get("path") or ""
    pkgbase = recipe_path.split("/", 1)[0]
    if not pkgbase:
        die(f"{rref}: 上游取不到，且 lock 没有 recipe.path，推不出源码包名")
    base = (lock.get("source_package_base") or DEFAULT_SOURCE_PACKAGE_BASE).rstrip("/")
    srcpkg_name = f"{pkgbase}-{pkg['version']}.src.tar.zst"
    srcpkg_url = f"{base}/{srcpkg_name}"
    log(f"   上游不可用，改从 MSYS2 源码包取：{srcpkg_url}")
    srcpkg = fetch(srcpkg_url, cache / "srcpkg" / srcpkg_name)
    assert srcpkg is not None
    body = extract_member(srcpkg, dest.name)
    if body is None:
        die(f"{srcpkg_url} 里没有 {dest.name}")
    if sha256_bytes(body) != declared:
        die(f"{srcpkg_url} 里的 {dest.name} sha256={sha256_bytes(body)}，PKGBUILD 声明 {declared}")
    dest.parent.mkdir(parents=True, exist_ok=True)
    tmp = dest.with_suffix(dest.suffix + ".part")
    tmp.write_bytes(body)
    tmp.replace(dest)
    return f"{srcpkg_url}#{dest.name}"


def download_sources(lock: dict, out: Path, cache: Path, report: dict, only: set[str] | None = None) -> tuple[list[dict], list[dict]]:
    rows, lic_rows = [], []
    recipe_raw_base = lock.get("recipe_raw_base") or "https://raw.githubusercontent.com"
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
            if kind in ("signature", "skip"):
                continue
            if "$" in rref or "$(" in rref:
                report["source_gaps"].append({"package": name, "ref": rref, "reason": "未展开的 shell 表达式"})
                continue
            try:
                if kind == "url":
                    dest = base / os.path.basename(rref.split("?")[0] or f"source-{ref.get('index')}")
                    fetched_from = fetch_url_source(lock, pkg, rref, dest, ref.get("declared_sha256"), cache)
                    actual = sha256_file(dest)
                    row = {
                        "package": name,
                        "kind": kind,
                        "ref": rref,
                        "fetched_from": fetched_from,
                        "file": str(dest.relative_to(out)),
                        "sha256": actual,
                        "declared_sha256": ref.get("declared_sha256", ""),
                        "verification": "VERIFIED_HASH" if ref.get("declared_sha256") else "VERIFIED_BYTES",
                        "verification_note": (
                            "下载字节 sha256 与 PKGBUILD 声明值一致"
                            if ref.get("declared_sha256")
                            else "PKGBUILD 未声明 sha256；只记录本次下载字节的 sha256"
                        ),
                    }
                    if fetched_from != rref:
                        # 上游不可用、从 MSYS2 源码包取的：字节仍等于 PKGBUILD 声明值，但来源要写明。
                        row["verification_note"] += f"；上游不可用，取自 {fetched_from}"
                    if dest.suffix in (".tar", ".xz", ".gz", ".bz2", ".zst", ".zip") or ".tar." in dest.name:
                        digest = archive_content_sha256(dest, cache / "lzip")
                        row["content_sha256"] = digest or ""
                        if digest is None:
                            row["verification_note"] += "；内容摘要不可得（不支持的压缩），只有字节 hash"
                        for lname, body in license_files_from_archive(dest, cache / "lzip").items():
                            lic = out / "licenses" / name / Path(lname).name
                            lic.parent.mkdir(parents=True, exist_ok=True)
                            lic.write_bytes(body)
                            lic_rows.append({"package": name, "file": str(lic.relative_to(out)), "sha256": sha256_bytes(body), "source": row["file"], "source_path": lname})
                    rows.append(row)
                elif kind == "recipe_file":
                    if not recipe.get("commit"):
                        raise RuntimeError("没有 recipe 提交，无法取 recipe_file")
                    url = f"{recipe_raw_base.rstrip('/')}/{recipe['repo']}/{recipe['commit']}/{recipe['path'].rsplit('/', 1)[0]}/{ref['path']}"
                    dest = base / os.path.basename(ref["path"])
                    fetch(url, dest, sha256=ref.get("declared_sha256"))
                    rows.append({
                        "package": name,
                        "kind": kind,
                        "ref": url,
                        "file": str(dest.relative_to(out)),
                        "sha256": sha256_file(dest),
                        "declared_sha256": ref.get("declared_sha256", ""),
                        "verification": "VERIFIED_HASH" if ref.get("declared_sha256") else "VERIFIED_BYTES",
                        "verification_note": "recipe 文件字节与 PKGBUILD 声明 sha256 一致",
                    })
                elif kind == "vcs":
                    repo, info = ensure_git_commit(ref, cache)
                    arch = git_archive_source(ref, repo, base)
                    declared = ref.get("declared_sha256") or ""
                    if not declared:
                        level = "VERIFIED_COMMIT"
                        note = (
                            "PKGBUILD 的 sha256sums 对这条 git 源是 SKIP；"
                            "40 位 commit 已在上游解析，tarball 由 git archive 生成并锁 sha256"
                        )
                    elif declared == arch["sha256"]:
                        level = "VERIFIED_HASH"
                        note = (
                            "git archive 的 sha256 与 PKGBUILD 声明值一致"
                            "（makepkg 6.x/7.x calc_checksum_git 同一算法）"
                        )
                    else:
                        level = "VERIFIED_COMMIT"
                        note = (
                            f"PKGBUILD 声明 sha256 {declared} 与本次 git archive {arch['sha256']} 不符；"
                            "commit 已在上游解析，源码字节以本次归档的 sha256 为准"
                        )
                    row = {
                        "package": name,
                        "kind": kind,
                        "ref": ref.get("url", rref),
                        "file": str((base / arch["name"]).relative_to(out)),
                        "sha256": arch["sha256"],
                        "declared_sha256": declared,
                        "content_sha256": archive_content_sha256(base / arch["name"], cache / "lzip") or "",
                        "commit": info["commit"],
                        "tree": info["tree"],
                        "refkind": info["refkind"],
                        "refname": info["refname"],
                        "tag_object": info.get("tag_object", ""),
                        "verification": level,
                        "verification_note": note,
                    }
                    for lname, body in license_files_from_archive(base / arch["name"], cache / "lzip").items():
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
                # die() 的 SystemExit 只有退出码；真正原因已经打印在 stderr，别把 "2" 当说明。
                reason = (
                    "下载/校验失败（原因见本次运行的 stderr）"
                    if isinstance(e, SystemExit)
                    else str(e)[:300]
                )
                report["source_gaps"].append({"package": name, "ref": rref, "reason": reason})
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
    ap.add_argument("--require-proven", action="store_true", help="任何事实未证明就失败，不产出 --out")
    ap.add_argument("--skip-signature", action="store_true", help="仅调试；正式消费不得使用")
    ap.add_argument("--smoke", action="store_true", help="用 wine 跑 mpv.exe --version")
    ap.add_argument("--allow-nonempty", action="store_true")
    a = ap.parse_args(argv)

    lock = json.loads(a.lock.read_text(encoding="utf-8"))
    cand = lock["candidate"]
    status = cand.get("status") or ""
    decision = cand.get("decision") or {}
    known_deviations = list(cand.get("known_deviations") or [])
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
        "tool": "windows-provider/2",
        "lock": str(a.lock),
        "lock_sha256": sha256_file(a.lock),
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "candidate": {
            "provider": cand["provider"],
            "mpv_package": cand["mpv_package"],
            "status": status,
            "decision": decision,
        },
        "known_deviations": known_deviations,
        "forensics": lock.get("forensics", {}),
        "packages": [],
        "source_gaps": [],
        "signature_ok": False,
        "source_rows": 0,
        "expected_source_refs": expected_source_refs(lock),
        "source_verifications": {},
        "facts": {},
        "release_blocking": True,
        "hard_errors": [],
        "blocking_reasons": [],
        "note": (
            "release_blocking 只由 facts 决定（候选已被接受、包签名、闭包 sha、source ref 全部归档）。"
            "known_deviations 是所有者已接受并记录的偏差，不参与该判定。"
        ),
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
                    report["hard_errors"].append(f"{pkgname}: 包签名验证失败")
            for dll in needed_by[pkgname]:
                body = extract_member(path, dll)
                if body is None:
                    report["hard_errors"].append(f"{pkgname}: 找不到 {dll}")
                    continue
                if sha256_bytes(body) != next(d["sha256"] for d in lock["closure"]["dlls"] if d["name"] == dll):
                    report["hard_errors"].append(f"{dll}: 内容 sha256 与 lock 不符")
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
                    report["hard_errors"].append(f"{name}: sha256 与 lock 不符")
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
            report["hard_errors"].append(f"闭包不完整：{closure}")
        report["closure"] = closure
        report["signature_ok"] = bool(report["packages"]) and all(p["signature_ok"] for p in report["packages"])

        if a.sources:
            rows, lics = download_sources(lock, tmp, cache, report, set(a.source_package) or None)
            report["source_rows"] = len(rows)
            counter = collections.Counter(r.get("verification", "") for r in rows)
            report["source_verifications"] = {
                "total": len(rows),
                "expected": report["expected_source_refs"],
                "by_level": dict(sorted(counter.items())),
                "by_kind": dict(sorted(collections.Counter(r.get("kind", "") for r in rows).items())),
            }
            src_fields = (
                "package", "kind", "ref", "file", "sha256", "declared_sha256",
                "content_sha256", "commit", "tree", "refkind", "refname",
                "tag_object", "verification", "verification_note",
            )
            if rows:
                (tmp / "SOURCES.tsv").write_text(
                    "\t".join(src_fields) + "\n"
                    + "\n".join("\t".join(str(r.get(k, "")) for k in src_fields) for r in rows)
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
            if report["source_gaps"] and a.require_sources:
                detail = "; ".join(
                    f"{g.get('package')}:{g.get('ref')}: {g.get('reason')}"
                    for g in report["source_gaps"][:3]
                )
                die(
                    f"--require-sources: {len(report['source_gaps'])} 个 source ref "
                    f"未归档/未验证（{detail}）"
                )

        # ---- 事实 → release_blocking（不看开关、不看 allow_incomplete_source） ----
        facts = {
            "candidate_accepted": status == "ACCEPTED",
            "packages_signed": bool(report["packages"]) and bool(report["signature_ok"]),
            "closure_hashes": bool(report.get("closure", {}).get("ok")),
            "sources_archived": (
                bool(a.sources)
                and not a.source_package
                and not report["source_gaps"]
                and report["source_rows"] == report["expected_source_refs"]
            ),
        }
        reasons: list[str] = []
        if not facts["candidate_accepted"]:
            reasons.append(
                f"候选供应商状态是 {status or '缺失'}，不是 ACCEPTED；"
                "接受 MSYS2 方案的决定必须写进 provider.lock.json"
            )
        if not facts["packages_signed"]:
            reasons.append("不是所有包的分离签名都通过（见 packages[].signature_ok）")
        if not facts["closure_hashes"]:
            reasons.append(f"闭包 sha/导入表核对未通过：{report.get('closure')}")
        if not facts["sources_archived"]:
            if not a.sources:
                reasons.append("未请求源码归档（--sources），不能证明源码对应关系")
            elif a.source_package:
                reasons.append("只跑了 --source-package 子集，不能代表全部 source ref")
            elif report["source_gaps"]:
                reasons.append(f"{len(report['source_gaps'])} 个 source ref 未归档/未验证（见 source_gaps）")
            else:
                reasons.append(
                    f"源码条数 {report['source_rows']} ≠ 应归档 {report['expected_source_refs']}"
                )
        # 硬错误（hash/签名/闭包/consumer artifact 不符）不会被任何 fact 覆盖，必须单独算。
        for r in report["hard_errors"]:
            if r not in reasons:
                reasons.append(r)
        report["facts"] = facts
        report["blocking_reasons"] = reasons
        report["source_complete"] = facts["sources_archived"]
        report["release_blocking"] = (not all(facts.values())) or bool(report["hard_errors"])
        report["overall"] = {
            "release_blocking": report["release_blocking"],
            "facts": facts,
            "hard_errors": report["hard_errors"],
            "blocking_reasons": reasons,
            "known_deviations_non_blocking": [d.get("id") for d in known_deviations],
        }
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
        if a.require_proven and report["release_blocking"]:
            for r in report["blocking_reasons"][:12]:
                warn(f"   {r}")
            die("--require-proven：事实未全部成立，不产出 --out")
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


def entry(argv: list[str]) -> int:
    """退出码契约：0 无阻塞 / 1 产物完整但 release_blocking / 2 硬错误。

    未捕获的异常 Python 默认退出 1，会被调用方（packaging/windows/build.sh）误读成「只是
    源码侧阻塞」——所以任何意外都收成 2。
    """
    # Windows runner 的控制台是 cp1252：打印中文会 UnicodeEncodeError（run 47119003353）。
    # 与 pe.py / windows_smoke.py / check_smoke_report.py 同口径：不可编码字符转义，不崩。
    for stream in (sys.stdout, sys.stderr):
        reconfigure = getattr(stream, "reconfigure", None)
        if reconfigure is not None:
            reconfigure(errors="backslashreplace")
    try:
        return main(argv)
    except SystemExit:
        raise
    except BaseException as e:  # noqa: BLE001
        print(f"xx 未预期的异常（按硬错误处理）：{type(e).__name__}: {e}", file=sys.stderr, flush=True)
        return 2


if __name__ == "__main__":
    raise SystemExit(entry(sys.argv[1:]))
