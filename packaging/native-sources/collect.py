#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""从精确二进制发行包 + 上游构建记录生成「对应源码 + 许可证」归档。

只读 sources.lock；绝不执行上游构建脚本。所有 hash 在同一次运行里重算，任何
不一致都 fail closed（不留下半个 --out）。接口与已知缺口见 docs/native-sources.md。
"""

from __future__ import annotations

import argparse
import base64
import concurrent.futures
import hashlib
import json
import mmap
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from pathlib import Path

TOOL = "native-sources/1"
ROOT = Path(__file__).resolve().parents[2]
SHA_RE = re.compile(r"^[0-9a-f]{64}$")
COMMIT_RE = re.compile(r"^[0-9a-f]{40}$")
LICENSE_RE = re.compile(
    r"^(licen[cs]e|copying|copyright|notice|unlicense)([._-].*)?$", re.IGNORECASE
)

TEXT_KINDS = [
    ("LGPL-3.0", "gnu lesser general public license", "version 3"),
    ("LGPL-2.1", "gnu lesser general public license", "version 2.1"),
    ("GPL-3.0", "gnu general public license", "version 3"),
    ("GPL-2.0", "gnu general public license", "version 2"),
    ("Apache-2.0", "apache license", "version 2.0"),
    ("MIT", "mit license", ""),
    ("BSD", "redistribution and use in source and binary forms", ""),
    ("ISC", "permission to use, copy, modify, and/or distribute", ""),
    ("MPL-2.0", "mozilla public license", "version 2.0"),
    ("Unlicense", "this is free and unencumbered software", ""),
]


class Fail(Exception):
    pass


def log(msg: str) -> None:
    print(f"==> {msg}", file=sys.stderr, flush=True)


def warn(msg: str) -> None:
    print(f"!!  {msg}", file=sys.stderr, flush=True)


def die(msg: str) -> None:
    raise Fail(msg)


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def parse_size(text) -> int:
    if isinstance(text, int):
        return text
    m = re.fullmatch(r"\s*(\d+)\s*([kmg]?)i?b?\s*", str(text), re.IGNORECASE)
    if not m:
        die(f"无法解析大小：{text!r}")
    n = int(m.group(1))
    return n * {"": 1, "k": 1 << 10, "m": 1 << 20, "g": 1 << 30}[m.group(2).lower()]


def human(n: int) -> str:
    for unit in ("B", "KiB", "MiB", "GiB"):
        if n < 1024 or unit == "GiB":
            return f"{n:.0f}{unit}" if unit == "B" else f"{n:.1f}{unit}"
        n /= 1024.0
    return str(n)


# ---------------------------------------------------------------------------
# 锁文件
# ---------------------------------------------------------------------------


def load_lock(path: Path) -> dict:
    import tomllib

    try:
        data = tomllib.loads(path.read_text(encoding="utf-8"))
    except Exception as exc:  # noqa: BLE001 - 解析失败必须给出文件名
        die(f"读取锁文件失败 {path}: {exc}")
    if data.get("schema") != 1:
        die(f"{path}: 不支持的 schema={data.get('schema')!r}")
    if not data.get("platforms"):
        die(f"{path}: 没有 platforms")
    return data


def check_sha(value, label: str) -> None:
    if not isinstance(value, str) or not SHA_RE.match(value):
        die(f"{label}: sha256 必须是 64 位小写十六进制，实际 {value!r}")


def check_commit(value, label: str, required: bool = True) -> None:
    if value is None and not required:
        return
    if not isinstance(value, str) or not COMMIT_RE.match(value):
        die(
            f"{label}: 必须写完整 40 位提交（短 SHA 不足以定位源码），实际 {value!r}"
        )


def validate_platform(name: str, p: dict) -> None:
    for key in ("label", "release_tag"):
        if not p.get(key):
            die(f"platforms.{name}: 缺 {key}")
    if p.get("provider"):
        # 供应商模式：二进制/构建记录都在 provider lock 里，本文件不再重复。
        check_sha(p.get("provider_sha256"), f"{name}.provider_sha256")
        if not p["provider"]:
            die(f"platforms.{name}: provider 不能为空")
        if p.get("binary") or p.get("assets") or p.get("build_record"):
            die(
                f"platforms.{name}: 已声明 provider，就不要同时写 binary/assets/build_record"
                "（否则两套事实会漂移）"
            )
        if p.get("allow_incomplete_source") is not False:
            die(
                f"platforms.{name}: provider 平台必须显式写 allow_incomplete_source = false"
                "（阻塞只由事实决定，开关不能放行）"
            )
        return
    binary = p.get("binary")
    assets = p.get("assets") or []
    if not binary and not assets:
        die(f"platforms.{name}: 既没有 binary 也没有 assets")
    if binary:
        check_sha(binary.get("sha256"), f"{name}.binary")
        if not binary.get("url") or not binary.get("name"):
            die(f"platforms.{name}.binary: 缺 name/url")
    for i, a in enumerate(assets):
        check_sha(a.get("sha256"), f"{name}.assets[{i}]")
        if not a.get("url") or not a.get("name"):
            die(f"{name}.assets[{i}]: 缺 name/url")
    pc = p.get("published_checksums")
    if pc:
        check_sha(pc.get("sha256"), f"{name}.published_checksums")
        if not pc.get("url") or not pc.get("name"):
            die(f"{name}.published_checksums: 缺 name/url")
    br = p.get("build_record")
    if not br:
        die(f"platforms.{name}: 缺 build_record（构建脚本/构建记录是硬要求）")
    check_sha(br.get("sha256"), f"{name}.build_record")
    if not br.get("url") or not br.get("commit"):
        die(f"{name}.build_record: 缺 url/commit")
    check_commit(br.get("commit"), f"{name}.build_record.commit")
    for i, c in enumerate(p.get("components") or []):
        label = f"{name}.components[{i}]({c.get('name')})"
        if not c.get("sha256") and not c.get("content_sha256"):
            die(f"{label}: 至少要有 sha256 或 content_sha256 之一")
        if c.get("sha256"):
            check_sha(c["sha256"], label)
        if c.get("content_sha256"):
            check_sha(c["content_sha256"], label + ".content_sha256")
        if not c.get("url") or not c.get("name") or not c.get("version"):
            die(f"{label}: 缺 name/version/url")
        if c.get("commit") is not None:
            check_commit(c["commit"], label + ".commit")
        if c.get("license_required") is None:
            die(f"{label}: 必须显式写 license_required")
    for i, pt in enumerate(p.get("patches") or []):
        label = f"{name}.patches[{i}]({pt.get('name')})"
        check_sha(pt.get("sha256"), label)
        if not pt.get("url") or not pt.get("name"):
            die(f"{label}: 缺 name/url")
    attest = p.get("attestation")
    if attest:
        check_sha(attest.get("subject_sha256"), f"{name}.attestation")
        check_commit(attest.get("builder_commit"), f"{name}.attestation.builder_commit")
        if not attest.get("url") or not attest.get("workflow_path"):
            die(f"{name}.attestation: 缺 url/workflow_path")


def all_binaries(p: dict) -> list[dict]:
    out = []
    if p.get("binary"):
        out.append(p["binary"])
    out.extend(p.get("assets") or [])
    return out


# ---------------------------------------------------------------------------
# 下载与 hash
# ---------------------------------------------------------------------------


# GitHub REST API 对匿名请求按来源 IP 限流（60 次/小时）；GitHub-hosted runner 的出口 IP
# 共享，run 47175451872 里 release.json / tag-ref.json 直接 403 rate limit exceeded。
# 只读 job token 经 NOVA_GITHUB_API_TOKEN 传入：main() 一开始就从环境里 pop 掉（子进程
# 拿不到），只给 https://api.github.com 的请求加，且用 unredirected header（跟随重定向
# 到别的 host 时不带）。没有 token 时照旧匿名。
_GITHUB_API_TOKEN: str | None = None


def http_request(url: str) -> urllib.request.Request:
    req = urllib.request.Request(url, headers={"User-Agent": "nova-native-sources/1"})
    parts = urllib.parse.urlsplit(url)
    if _GITHUB_API_TOKEN and parts.scheme == "https" and parts.hostname == "api.github.com":
        req.add_unredirected_header("Authorization", f"Bearer {_GITHUB_API_TOKEN}")
    return req


# Nix fetchurl 的内容寻址镜像：按 sha256 取同一份字节（hashed mirror）。只当上游失败后的
# 回退，且只用于构建记录里本来就由 Nix fetchurl 按同一 sha256 取的源码组件。
NIX_TARBALLS_MIRROR = "https://tarballs.nixos.org/sha256"


class Fetcher:
    def __init__(self, offline: bool, jobs: int):
        self.offline = offline
        self.jobs = max(1, jobs)
        # dest -> 本次实际下载的字节 sha256（可能与锁文件不同，见 content_sha256）
        self.observed: dict[Path, str] = {}
        # dest -> 实际取用的内容寻址镜像 URL（只在上游失败时出现；写进 PROVENANCE）
        self.fallback_used: dict[Path, str] = {}

    def _one(self, job: dict) -> None:
        dest: Path = job["dest"]
        url: str = job["url"]
        expected = job.get("sha256")
        want_content = job.get("content_sha256")

        def content_ok(path: Path) -> bool:
            return bool(want_content) and content_sha256(path) == want_content

        if dest.exists():
            got = sha256_file(dest)
            if expected and got == expected and (not want_content or content_ok(dest)):
                self.observed[dest] = got
                return
            if want_content and content_ok(dest):
                log(
                    f"{job['label']}: 归档字节 sha256 与锁文件不同（{got}），"
                    "但内容摘要一致，接受上游生成归档的字节变化"
                )
                self.observed[dest] = got
                return
        dest.parent.mkdir(parents=True, exist_ok=True)
        part = dest.with_name(dest.name + ".part")

        def download() -> None:
            if url.startswith("file://"):
                src = Path(url[len("file://") :])
                if not src.is_file():
                    die(f"{job['label']}: 本地文件不存在 {src}")
                shutil.copyfile(src, part)
                return
            if not url.startswith(("http://", "https://")):
                die(f"{job['label']}: 不支持的 URL {url}")
            if self.offline:
                die(f"{job['label']}: --offline 但需要下载 {url}")
            req = http_request(url)
            with urllib.request.urlopen(req, timeout=180) as r, open(part, "wb") as f:
                shutil.copyfileobj(r, f, 1 << 20)

        # 网络短读/偶发 5xx 允许重试；file:// 与校验失败不掩盖原因。
        attempts = 1 if url.startswith("file://") else 3
        # 内容寻址回退（job["fallback_urls"]）：上游重试用尽后再试，字节核对完全相同。
        # 只给锁了 sha256 的源码组件配（Nix fetchurl 的 tarballs.nixos.org/sha256/<hash>
        # 就是同一份字节）；run 47152088305 里 freedesktop.org 证书过期 + 503 就是这种情况。
        fallbacks = list(job.get("fallback_urls") or []) if expected else []
        last = None
        for attempt in range(attempts + len(fallbacks)):
            if attempt >= attempts:
                url = fallbacks[attempt - attempts]
                log(f"{job['label']}: 上游不可用，改用内容寻址镜像 {url}（sha256 核对不变）")
                self.fallback_used[dest] = url
            part.unlink(missing_ok=True)
            try:
                download()
                size = job.get("size")
                if size is not None and part.stat().st_size != size:
                    raise RuntimeError(
                        f"大小不符（期望 {size}，实际 {part.stat().st_size}）"
                    )
                got = sha256_file(part)
                self.observed[dest] = got
                if expected and got != expected:
                    if want_content and content_ok(part):
                        log(
                            f"{job['label']}: 归档字节 sha256 与锁文件不同"
                            f"（{got}），内容摘要一致，接受"
                        )
                    else:
                        raise RuntimeError(
                            f"sha256 不符（期望 {expected}，实际 {got}）"
                        )
                if want_content and not content_ok(part):
                    raise RuntimeError(
                        f"内容摘要不符（期望 {want_content}，实际 {content_sha256(part)}）"
                    )
                os.replace(part, dest)
                return
            except (urllib.error.URLError, OSError, RuntimeError) as exc:
                last = exc
                part.unlink(missing_ok=True)
                if attempt + 1 < attempts + len(fallbacks):
                    log(f"{job['label']} 第 {attempt + 1} 次失败，重试：{exc}")
                    time.sleep(1 + min(attempt, 2))
        die(f"{job['label']}: 下载/校验失败 {url}\n  {last}")

    def run(self, jobs: list[dict]) -> None:
        # 同一目标只保留一个；未固定 hash 的证据文件不并发重复下载。
        dedup: dict[Path, dict] = {}
        for job in jobs:
            key = job["dest"]
            if key in dedup and dedup[key].get("sha256") == job.get("sha256"):
                continue
            dedup[key] = job
        jobs = list(dedup.values())
        with concurrent.futures.ThreadPoolExecutor(max_workers=self.jobs) as pool:
            futures = [pool.submit(self._one, job) for job in jobs]
            errors = []
            for fut in concurrent.futures.as_completed(futures):
                try:
                    fut.result()
                except Fail as exc:
                    errors.append(str(exc))
            if errors:
                for e in errors:
                    warn(e)
                die("下载/校验失败；未生成归档")


# ---------------------------------------------------------------------------
# 上游元数据（checksums / release / attestation / tag）
# ---------------------------------------------------------------------------


def read_checksums(path: Path) -> dict[str, str]:
    out: dict[str, str] = {}
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split()
        if len(parts) < 2:
            continue
        digest, name = parts[0].lower(), parts[-1].lstrip("*")
        out[name] = digest
    return out


def verify_published_checksums(pc: dict, binaries: list[dict], path: Path) -> None:
    table = read_checksums(path)
    for b in binaries:
        got = table.get(b["name"])
        if not got:
            die(f"上游 {pc['name']} 里没有 {b['name']}；不能只凭我方锁文件")
        if got != b["sha256"]:
            die(f"{b['name']}: 上游 checksums 与锁文件不一致\n  上游 {got}\n  锁   {b['sha256']}")


def verify_release_json(name: str, p: dict, path: Path) -> dict:
    try:
        rel = json.loads(path.read_text(encoding="utf-8"))
    except Exception as exc:  # noqa: BLE001
        die(f"{name}: release JSON 解析失败: {exc}")
    assets = {a.get("name"): a for a in rel.get("assets") or []}
    for b in all_binaries(p):
        a = assets.get(b["name"])
        if not a:
            die(f"{name}: release 里找不到资产 {b['name']}")
        digest = a.get("digest") or ""
        if digest.startswith("sha256:") and digest.split(":", 1)[1] != b["sha256"]:
            die(f"{name}: release API digest 与锁文件不一致：{b['name']}")
    body = rel.get("body") or ""
    release_based = bool(p.get("attestation")) or any(
        c.get("short_commit") for c in p.get("components") or []
    )
    if release_based:
        # GitHub artifact attestation 的发布（例如以前的 zhongfly 构建）
        mpv = next((c for c in p.get("components") or [] if c["name"] == "mpv"), None)
        if not mpv or mpv.get("commit") not in body:
            die(f"{name}: release body 没有 mpv 完整提交 {mpv and mpv.get('commit')}")
        ff = next((c for c in p.get("components") or [] if c["name"] == "ffmpeg"), None)
        if ff and ff.get("short_commit"):
            if not any(ff["short_commit"] in asset_name for asset_name in assets):
                die(f"{name}: release 资产名里找不到 ffmpeg 短提交 {ff['short_commit']}")
    else:
        br = p["build_record"]["commit"]
        if br not in (body or ""):
            die(f"{name}: release body 没有构建提交 {br}")
        for c in p.get("components") or []:
            if c["name"] in ("mpv", "ffmpeg") and c["version"] not in body:
                die(f"{name}: release body 没有 {c['name']} 版本 {c['version']}")
    return rel


def parse_attestation(name: str, p: dict, path: Path) -> dict:
    att = p["attestation"]
    try:
        doc = json.loads(path.read_text(encoding="utf-8"))
        bundles = doc.get("attestations") or []
        if not bundles:
            die(f"{name}: attestation 响应没有 attestations")
        bundle = bundles[0].get("bundle") or bundles[0]
        payload = base64.b64decode(bundle["dsseEnvelope"]["payload"])
        stmt = json.loads(payload)
    except Exception as exc:  # noqa: BLE001
        die(f"{name}: attestation 解析失败: {exc}")
    subjects = stmt.get("subject") or []
    match = [s for s in subjects if s.get("name") == att["subject_name"]]
    if not match:
        die(f"{name}: attestation 里没有 subject {att['subject_name']}")
    got = (match[0].get("digest") or {}).get("sha256")
    if got != att["subject_sha256"]:
        die(f"{name}: attestation subject digest 不符：{got}")
    bd = (stmt.get("predicate") or {}).get("buildDefinition") or {}
    workflow = (bd.get("externalParameters") or {}).get("workflow") or {}
    if workflow.get("path") != att["workflow_path"]:
        die(f"{name}: attestation workflow path 不符：{workflow.get('path')}")
    if workflow.get("ref") != att["workflow_ref"]:
        die(f"{name}: attestation workflow ref 不符：{workflow.get('ref')}")
    deps = bd.get("resolvedDependencies") or []
    commits = [
        (d.get("digest") or {}).get("gitCommit")
        for d in deps
        if (d.get("digest") or {}).get("gitCommit")
    ]
    if att["builder_commit"] not in commits:
        die(f"{name}: attestation 没有构建提交 {att['builder_commit']}（实际 {commits}）")
    return {
        "subjects": len(subjects),
        "workflow": workflow,
        "builder_commit": att["builder_commit"],
        "bundle_sha256": sha256_file(path),
        "statement_predicate_type": stmt.get("predicateType"),
    }


def verify_tag_ref(name: str, p: dict, path: Path, fetcher: Fetcher, work: Path) -> dict:
    try:
        ref = json.loads(path.read_text(encoding="utf-8"))
    except Exception as exc:  # noqa: BLE001
        die(f"{name}: tag ref 解析失败: {exc}")
    obj = ref.get("object") or {}
    commit = p["build_record"]["commit"]
    if obj.get("type") == "tag":
        # annotated tag：再取一次 tag 对象
        url = obj.get("url") or ""
        if not url:
            die(f"{name}: annotated tag 缺 url")
        dest = work / "evidence" / "tag-object.json"
        fetcher.run([{"url": url, "dest": dest, "label": f"{name} tag object"}])
        tag = json.loads(dest.read_text(encoding="utf-8"))
        obj = tag.get("object") or {}
    if obj.get("type") != "commit" or obj.get("sha") != commit:
        die(f"{name}: release tag 指向 {obj.get('type')}:{obj.get('sha')}，不是 {commit}")
    return {"tag_object": obj.get("sha"), "tag_type": obj.get("type")}


def resolve_short_commit(short: str, full: str, work: Path, comp: dict) -> dict:
    url = comp.get("commit_api_url") or (
        f"https://api.github.com/repos/FFmpeg/FFmpeg/commits/{short}"
    )
    dest = work / "evidence" / "ffmpeg-commit.json"
    dest.parent.mkdir(parents=True, exist_ok=True)
    try:
        if url.startswith("file://"):
            shutil.copyfile(url[len("file://") :], dest)
        else:
            req = http_request(url)
            with urllib.request.urlopen(req, timeout=60) as r, open(dest, "wb") as f:
                shutil.copyfileobj(r, f)
    except Exception as exc:  # noqa: BLE001
        die(f"无法把 FFmpeg 短提交 {short} 解析成完整 SHA: {exc}")
    doc = json.loads(dest.read_text(encoding="utf-8"))
    got = doc.get("sha")
    if got != full:
        die(f"FFmpeg 短提交 {short} 解析成 {got}，锁文件写的是 {full}")
    return {"short": short, "full": got, "api_commit_sha256": sha256_file(dest)}


# ---------------------------------------------------------------------------
# 构建记录
# ---------------------------------------------------------------------------


def content_sha256(path: Path) -> str:
    """源码归档的规范化内容摘要（与 gzip 头/压缩实现无关）。

    GitHub/GitLab 的 `archive/<commit>.tar.gz` 是按需生成的，字节可能因
    压缩实现/缓存后端而变；逐字节 sha256 因此不是稳定的对应关系。这里按
    「相对路径 + 类型 + 可执行位 + 文件内容/symlink 目标」计算摘要，源码内容
    相同则摘要相同。目录本身不参与（空目录在 git 里也不存在）。
    """
    entries: list[tuple[str, str, bytes | str, int]] = []
    if zipfile.is_zipfile(path):
        with zipfile.ZipFile(path) as z:
            for info in z.infolist():
                if info.is_dir():
                    continue
                mode = (info.external_attr >> 16) & 0o111
                entries.append((info.filename, "F", z.read(info), mode))
    else:
        try:
            with tarfile.open(path, "r:*") as t:
                for m in t.getmembers():
                    if m.isdir():
                        continue
                    if m.issym():
                        entries.append((m.name, "L", m.linkname, 0))
                    elif m.islnk():
                        entries.append((m.name, "H", m.linkname, 0))
                    elif m.isfile():
                        f = t.extractfile(m)
                        entries.append((m.name, "F", f.read() if f else b"", m.mode & 0o111))
        except tarfile.TarError:
            die(f"{path.name}: 不是可识别的 tar/zip 源码归档")
    names = [e[0] for e in entries]
    if not names:
        die(f"{path.name}: 源码归档是空的")
    root = names[0].split("/", 1)[0] if "/" in names[0] else ""
    if root and not all(n == root or n.startswith(root + "/") for n in names):
        root = ""
    h = hashlib.sha256()
    for name, kind, payload, mode in sorted(entries, key=lambda e: e[0]):
        rel = name[len(root) + 1 :] if root and name.startswith(root + "/") else name
        if not rel:
            continue
        if kind == "F":
            body = b"F\0" + (str(mode).encode() if mode else b"") + b"\0" + (
                hashlib.sha256(payload).digest()
            )
        else:
            body = kind.encode() + b"\0" + str(payload).encode()
        h.update(rel.encode("utf-8", "surrogateescape") + b"\0" + body + b"\0")
    return h.hexdigest()


def extract_archive(path: Path, dest: Path) -> None:
    dest.mkdir(parents=True, exist_ok=True)
    if zipfile.is_zipfile(path):
        with zipfile.ZipFile(path) as z:
            z.extractall(dest)
        return
    try:
        with tarfile.open(path, "r:*") as t:
            safe_extract(t, dest)
        return
    except tarfile.TarError:
        pass
    if shutil.which("7z"):
        subprocess.run(
            ["7z", "x", "-y", f"-o{dest}", str(path)],
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )
        return
    die(f"无法解包 {path}（需要 tar 或 7z）")


def strip_single_top(dest: Path, required: tuple[str, ...] = ()) -> None:
    """codeload/git archive 有一个顶层目录；构记录按仓库根路径访问。

    已经包含 required 里任一路径时说明归档本身没有外层目录（测试 fixture 就是
    这种），不要再去掉一层。
    """
    if any((dest / rel).exists() for rel in required):
        return
    entries = list(dest.iterdir())
    if len(entries) == 1 and entries[0].is_dir():
        top = entries[0]
        for child in list(top.iterdir()):
            os.replace(child, dest / child.name)
        top.rmdir()


def safe_extract(tar: tarfile.TarFile, dest: Path) -> None:
    base = dest.resolve()
    for member in tar.getmembers():
        target = (dest / member.name).resolve()
        if base != target and base not in target.parents:
            die(f"归档里有逃逸路径：{member.name}")
        if member.issym() or member.islnk():
            link = (target.parent / member.linkname).resolve()
            if base != link and base not in link.parents:
                die(f"归档里有逃逸符号链接：{member.name} -> {member.linkname}")
    tar.extractall(dest)


def read_member(path: Path, suffix: str) -> bytes | None:
    if zipfile.is_zipfile(path):
        with zipfile.ZipFile(path) as z:
            for info in z.infolist():
                if info.filename.endswith(suffix):
                    return z.read(info)
        return None
    try:
        with tarfile.open(path, "r:*") as t:
            for member in t.getmembers():
                if member.name.endswith(suffix) and member.isfile():
                    f = t.extractfile(member)
                    if f:
                        return f.read()
    except tarfile.TarError:
        return None
    return None


def parse_nix_lock(text: str) -> dict[str, dict]:
    table: dict[str, dict] = {}
    for m in re.finditer(
        r"^\s*([A-Za-z0-9_-]+)\s*=\s*\{([\s\S]*?)^\s*\};", text, re.MULTILINE
    ):
        attr, body = m.group(1), m.group(2)
        v = re.search(r'version\s*=\s*"([^"]+)"', body)
        u = re.search(r'url\s*=\s*"([^"]+)"', body)
        s = re.search(r'sha256\s*=\s*"([^"]+)"', body)
        if v and u and s:
            table[attr] = {"version": v.group(1), "url": u.group(1), "sha256": s.group(1)}
    if not table:
        die("构建记录里的 packages.lock.nix 解析不出任何条目")
    return table


def used_nix_attrs(record: Path, glob_pat: str) -> set[str]:
    """从 mk-out-archive 出发做可达性分析，得到真正参与 macOS video-default 的 lock 条目。

    不能简单扫描所有 mk-pkg-*：mbedtls 的包定义还在仓库里，但已经没有人引用，
    把它算进来会要求一份并不分发、也不参与构建的源码。
    """
    pkg_dir = record / "darwin/nix/packages"
    if not pkg_dir.is_dir():
        die(f"构建记录里找不到 {pkg_dir}")
    queue = [pkg_dir / "mk-out-archive"]
    seen: set[Path] = set()
    used: set[str] = set()
    while queue:
        d = queue.pop()
        if d in seen:
            continue
        seen.add(d)
        f = d / "default.nix"
        if not f.is_file():
            continue
        text = f.read_text(encoding="utf-8", errors="replace")
        for ref in re.findall(r"\.\./(mk-(?:out|pkg)-[A-Za-z0-9_-]+)/default\.nix", text):
            queue.append(pkg_dir / ref)
        if d.name.startswith("mk-pkg-"):
            name = re.search(r'^\s*name\s*=\s*"([^"]+)"', text, re.MULTILINE)
            if name and "packages.lock.nix" in text:
                used.add(name.group(1))
            used.update(re.findall(r"locks\.([A-Za-z0-9_-]+)", text))
            if "libpngPatch" in text:
                used.add("libpngPatch")
    if not used:
        die("构建记录的可达性分析没有找到任何 packages.lock.nix 条目")
    return used


def reconcile_build_record(name: str, p: dict, record: Path) -> dict:
    br = p["build_record"]
    for rel in br.get("required_files") or []:
        if not (record / rel).is_file():
            die(f"{name}: 构建记录缺 {rel}")
    info: dict = {"record_commit": br["commit"], "record_sha256": br["sha256"]}

    if name == "windows":
        wf = (record / ".github/workflows/mpv.yml").read_text(encoding="utf-8", errors="replace")
        cmake = None
        for i, line in enumerate(wf.splitlines()):
            if "repository: shinchiro/mpv-winbuild-cmake" in line:
                window = "\n".join(wf.splitlines()[i : i + 5])
                if "ref:" not in window:
                    cmake = {"pinned": False, "detail": "checkout 未写 ref（默认分支）"}
                else:
                    ref = re.search(r"ref:\s*(\S+)", window)
                    cmake = {"pinned": True, "ref": ref.group(1) if ref else None}
                break
        if cmake is None:
            die(f"{name}: 构建记录里找不到 mpv-winbuild-cmake checkout")
        info["mpv_winbuild_cmake"] = cmake
        info["gaps"] = []
        if not cmake["pinned"]:
            info["gaps"].append("unpinned-mpv-winbuild-cmake")
        # 构建记录里出现过的 patch 原文也一并归档（不执行）。
        patches = sorted(
            [str(x.relative_to(record)) for x in record.rglob("*.patch")]
        )
        info["record_patches"] = patches
        return info

    lock_path = record / br["record_lock_path"]
    lock_table = parse_nix_lock(lock_path.read_text(encoding="utf-8"))
    by_attr = {c["nix_attr"]: c for c in p.get("components") or [] if c.get("nix_attr")}
    used = used_nix_attrs(record, br["record_package_glob"])
    missing = sorted(used - set(by_attr))
    extra = sorted(set(by_attr) - used)
    if missing:
        die(f"{name}: 构建记录引用了未归档的源：{', '.join(missing)}")
    if extra:
        die(f"{name}: 锁文件多出构建记录未引用的源：{', '.join(extra)}")
    for attr, comp in by_attr.items():
        entry = lock_table.get(attr)
        if not entry:
            die(f"{name}: 构建记录的 packages.lock.nix 没有 {attr}")
        for field in ("version", "url", "sha256"):
            if entry[field] != comp[field]:
                die(
                    f"{name}: {comp['name']} 的 {field} 与构建记录不一致\n"
                    f"  构建记录 {entry[field]}\n  锁文件   {comp[field]}"
                )
    # 补丁：构建记录里被 build 脚本引用的 patch 集合必须与锁文件完全一致。
    referenced = set()
    for f in record.glob("darwin/nix/packages/*/default.nix"):
        text = f.read_text(encoding="utf-8", errors="replace")
        referenced.update(re.findall(r"patches/([A-Za-z0-9._+-]+\.patch)", text))
    declared = {pt["name"] for pt in p.get("patches") or []}
    if referenced - declared:
        die(f"{name}: 构建记录引用了未归档补丁：{', '.join(sorted(referenced - declared))}")
    if declared - referenced:
        die(f"{name}: 锁文件多出构建记录未引用的补丁：{', '.join(sorted(declared - referenced))}")
    for pt in p.get("patches") or []:
        local = record / "darwin/patches" / pt["name"]
        if not local.is_file():
            die(f"{name}: 构建记录缺补丁 {pt['name']}")
        got = sha256_file(local)
        if got != pt["sha256"]:
            die(f"{name}: 补丁 {pt['name']} 的 sha256 与构建记录不一致：{got}")
    info["record_lock_sha256"] = sha256_file(lock_path)
    info["nix_attrs"] = sorted(used)
    info["patches"] = sorted(declared)
    return info


# ---------------------------------------------------------------------------
# 许可证
# ---------------------------------------------------------------------------


def detect_text_kind(text: str) -> str:
    low = text.lower()
    for label, needle, version in TEXT_KINDS:
        if needle in low and (not version or version in low):
            return label
    return "unknown"


def component_root(name: str) -> str:
    return ""


def collect_licenses(archive: Path, dest_dir: Path, comp_name: str) -> list[dict]:
    """从源码归档的顶层提取许可证正文；返回 [{file, sha256, source_path, kind}]。"""
    found: list[dict] = []
    dest_dir.mkdir(parents=True, exist_ok=True)
    if zipfile.is_zipfile(archive):
        with zipfile.ZipFile(archive) as z:
            members = [(i.filename, z.read(i)) for i in z.infolist() if not i.is_dir()]
    else:
        try:
            with tarfile.open(archive, "r:*") as t:
                members = []
                for m in t.getmembers():
                    if not m.isfile() or m.size > 2 << 20:
                        continue
                    f = t.extractfile(m)
                    if f:
                        members.append((m.name, f.read()))
        except tarfile.TarError:
            return []
    root = None
    for path, _ in members:
        if "/" in path:
            root = path.split("/", 1)[0]
            break
    for path, data in members:
        rel = path
        if root and path.startswith(root + "/"):
            rel = path[len(root) + 1 :]
        depth = rel.count("/")
        if depth > 1:
            continue
        base = rel.rsplit("/", 1)[-1]
        if not LICENSE_RE.match(base):
            continue
        try:
            text = data.decode("utf-8")
        except UnicodeDecodeError:
            text = data.decode("latin-1")
        target = dest_dir / base
        n = 1
        while target.exists():
            n += 1
            target = dest_dir / f"{base}.{n}"
        target.write_bytes(data)
        found.append(
            {
                "file": target.name,
                "sha256": hashlib.sha256(data).hexdigest(),
                "source_path": path,
                "kind": detect_text_kind(text),
                "size": len(data),
            }
        )
    return found


# ---------------------------------------------------------------------------
# 二进制核对
# ---------------------------------------------------------------------------


def materialize_member(archive: Path, suffix: str, outdir: Path) -> Path:
    outdir.mkdir(parents=True, exist_ok=True)
    base = suffix.rsplit("/", 1)[-1]
    target = outdir / base
    if zipfile.is_zipfile(archive):
        with zipfile.ZipFile(archive) as z:
            for info in z.infolist():
                if info.filename.endswith(suffix):
                    with z.open(info) as src, open(target, "wb") as dst:
                        shutil.copyfileobj(src, dst)
                    return target
    elif shutil.which("7z"):
        subprocess.run(
            ["7z", "x", "-y", f"-o{outdir}", str(archive)],
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )
        hits = list(outdir.rglob(base))
        for hit in hits:
            if str(hit).endswith(suffix):
                return hit
        if hits:
            return hits[0]
    else:
        try:
            with tarfile.open(archive, "r:*") as t:
                for member in t.getmembers():
                    if member.name.endswith(suffix) and member.isfile():
                        f = t.extractfile(member)
                        if f:
                            target.write_bytes(f.read())
                            return target
        except tarfile.TarError:
            pass
    die(f"二进制资产 {archive.name} 里找不到 {suffix}")


def file_contains(path: Path, needles: list[str]) -> dict[str, bool]:
    result = {n: False for n in needles}
    encoded = [(n, n.encode("utf-8")) for n in needles]
    maxlen = max((len(b) for _, b in encoded), default=1)
    carry = b""
    with open(path, "rb") as f:
        while True:
            chunk = f.read(1 << 20)
            if not chunk:
                break
            buf = carry + chunk
            for n, nb in encoded:
                if not result[n] and nb in buf:
                    result[n] = True
            carry = buf[-(maxlen - 1) :] if maxlen > 1 else b""
    return result


def regex_groups(path: Path, pattern: str) -> tuple[str, ...] | None:
    rx = re.compile(pattern.encode("utf-8"))
    with open(path, "rb") as f:
        with mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_READ) as mm:
            m = rx.search(mm)
            if not m:
                return None
            return tuple(g.decode("utf-8", "replace") for g in m.groups())


def derive_expected(comp_archive: Path, derived: dict) -> str:
    texts = []
    for suffix in derived.get("files") or []:
        data = read_member(comp_archive, suffix)
        if data is None:
            die(f"{derived['id']}: 源码里找不到 {suffix}")
        texts.append(data.decode("utf-8", errors="replace"))
    defines = derived.get("defines") or []
    if defines:
        joined = "\n".join(texts)
        values = []
        for d in defines:
            m = re.search(rf"^\s*#\s*define\s+{re.escape(d)}\s+(\d+)", joined, re.MULTILINE)
            if not m:
                die(f"{derived['id']}: 源码里找不到 #define {d}")
            values.append(m.group(1))
        return derived.get("join", ".").join(values)
    for text in texts:
        for line in text.splitlines():
            line = line.strip()
            if line:
                return line
    die(f"{derived['id']}: 源码版本文件为空")


# ---------------------------------------------------------------------------
# 归档打包
# ---------------------------------------------------------------------------


def write_manifest(stage_root: Path) -> None:
    base = stage_root.name
    lines = []
    for path in sorted(stage_root.rglob("*")):
        if path.is_file() and path.name != "SOURCE-MANIFEST.tsv":
            rel = path.relative_to(stage_root).as_posix()
            lines.append(f"{sha256_file(path)}  {rel}")
    (stage_root / "SOURCE-MANIFEST.tsv").write_text("\n".join(lines) + "\n", encoding="utf-8")


VERIFY_SH = r"""#!/bin/sh
# 生成物，请勿修改。只带本目录这些文件即可校验并解包。
set -eu
cd "$(dirname "$0")"
sha256sum -c SHA256SUMS
hash=$(cat ./*.tar.zst.part-* | sha256sum | cut -d' ' -f1)
expected=$(cut -d' ' -f1 WHOLE.sha256)
[ "$hash" = "$expected" ] || { echo "整包 sha256 不符：$hash != $expected" >&2; exit 1; }
tmp=$(mktemp -d "${TMPDIR:-/tmp}/nova-native-sources.XXXXXX")
trap 'rm -rf "$tmp"' EXIT HUP INT TERM
cat ./*.tar.zst.part-* | zstd -dc | tar -xf - -C "$tmp"
root=$(find "$tmp" -mindepth 1 -maxdepth 1 -type d | head -n 1)
[ -n "$root" ] || { echo "解包后没有顶层目录" >&2; exit 1; }
(cd "$root" && sha256sum -c SOURCE-MANIFEST.tsv >/dev/null)
echo "OK: 分卷、整包与逐文件 sha256 全部匹配"
"""


def pack_archive(stage: Path, out: Path, volume_size: int) -> dict:
    if out.exists():
        die(f"--out 已存在：{out}（要求空目录/不存在）")
    out.parent.mkdir(parents=True, exist_ok=True)
    tmp = Path(tempfile.mkdtemp(prefix=f".{out.name}.tmp-", dir=out.parent))
    base = stage.name
    try:
        zst = tmp / f"{base}.tar.zst"
        tar_cmd = [
            "tar",
            "--sort=name",
            "--mtime=@0",
            "--owner=0",
            "--group=0",
            "--numeric-owner",
            "-C",
            str(stage.parent),
            "-cf",
            "-",
            base,
        ]
        with open(zst, "wb") as f:
            subprocess.run(tar_cmd, check=True, stdout=f)
        subprocess.run(
            ["zstd", "-q", "--no-progress", "-T3", "-10", "-f", str(zst)],
            check=True,
        )
        # zstd 生成 <zst>.zst；显式删掉未压缩的 tar，保证 --out 里只有发布文件。
        zst = zst.with_name(zst.name + ".zst")
        if not zst.is_file():
            die(f"zstd 没有生成 {zst}")
        Path(str(zst)[: -len(".zst")]).unlink(missing_ok=True)
        part_prefix = f"{base}.tar.zst.part-"
        subprocess.run(
            ["split", "-b", str(volume_size), "-d", "-a", "3", str(zst), str(tmp / part_prefix)],
            check=True,
        )
        zst.unlink()
        parts = sorted(tmp.glob(part_prefix + "*"))
        if not parts:
            die("split 没有产出任何分卷")
        part_lines = []
        for part in parts:
            part_lines.append(f"{sha256_file(part)}  {part.name}")
        whole = sha256_file_cat(parts)
        (tmp / "SHA256SUMS").write_text("\n".join(part_lines) + "\n", encoding="utf-8")
        (tmp / "WHOLE.sha256").write_text(f"{whole}  {base}.tar.zst\n", encoding="utf-8")
        (tmp / "verify.sh").write_text(VERIFY_SH, encoding="utf-8")
        os.chmod(tmp / "verify.sh", 0o755)
        info = {
            "tool": TOOL,
            "archive": f"{base}.tar.zst",
            "whole_sha256": whole,
            "whole_size": sum(p.stat().st_size for p in parts),
            "parts": [
                {"name": p.name, "size": p.stat().st_size, "sha256": sha256_file(p)}
                for p in parts
            ],
            "created_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        }
        (tmp / "PACK-INFO.json").write_text(
            json.dumps(info, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
        )
        subprocess.run(["bash", "verify.sh"], cwd=tmp, check=True)
        os.rename(tmp, out)
        return info
    except Exception:
        shutil.rmtree(tmp, ignore_errors=True)
        raise


def sha256_file_cat(paths: list[Path]) -> str:
    h = hashlib.sha256()
    for p in paths:
        with open(p, "rb") as f:
            for chunk in iter(lambda: f.read(1 << 20), b""):
                h.update(chunk)
    return h.hexdigest()


# ---------------------------------------------------------------------------
# 主流程
# ---------------------------------------------------------------------------


def git_commit() -> str:
    try:
        return subprocess.check_output(
            ["git", "-C", str(ROOT), "rev-parse", "HEAD"], text=True
        ).strip()
    except subprocess.CalledProcessError:
        return "unknown"


def workspace_version() -> str:
    text = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    m = re.search(r"^version\s*=\s*\"([^\"]+)\"", text, re.MULTILINE)
    return m.group(1) if m else "0.0.0"


def collect_platform(
    name: str,
    p: dict,
    root: Path,
    work: Path,
    fetcher: Fetcher,
    require_proven: bool,
) -> dict:
    plat = root / name
    (plat / "binaries").mkdir(parents=True)
    (plat / "evidence").mkdir(parents=True)
    (plat / "sources").mkdir(parents=True)
    (plat / "patches").mkdir(parents=True)
    (plat / "licenses").mkdir(parents=True)

    binaries = all_binaries(p)
    jobs = []
    for b in binaries:
        jobs.append(
            {
                "url": b["url"],
                "dest": plat / "binaries" / b["name"],
                "sha256": b["sha256"],
                "size": b.get("size"),
                "label": f"{name}/{b['name']}",
            }
        )
    pc = p.get("published_checksums")
    if pc:
        jobs.append(
            {
                "url": pc["url"],
                "dest": plat / "evidence" / pc["name"],
                "sha256": pc["sha256"],
                "size": pc.get("size"),
                "label": f"{name}/{pc['name']}",
            }
        )
    if p.get("release_json_url"):
        jobs.append(
            {
                "url": p["release_json_url"],
                "dest": plat / "evidence" / "release.json",
                "label": f"{name}/release.json",
            }
        )
    if p.get("attestation"):
        jobs.append(
            {
                "url": p["attestation"]["url"],
                "dest": plat / "evidence" / "attestation.json",
                "label": f"{name}/attestation.json",
            }
        )
    if p.get("tag_ref_url"):
        jobs.append(
            {
                "url": p["tag_ref_url"],
                "dest": plat / "evidence" / "tag-ref.json",
                "label": f"{name}/tag-ref.json",
            }
        )
    br = p["build_record"]
    jobs.append(
        {
            "url": br["url"],
            "dest": plat / "build-record" / (br["url"].rsplit("/", 1)[-1]),
            "sha256": br["sha256"],
            "label": f"{name}/build-record",
        }
    )
    for comp in p.get("components") or []:
        fname = comp["url"].rstrip("/").rsplit("/", 1)[-1] or comp["name"]
        jobs.append(
            {
                "url": comp["url"],
                "dest": plat / "sources" / comp["name"] / fname,
                "sha256": comp.get("sha256"),
                "content_sha256": comp.get("content_sha256"),
                "fallback_urls": (
                    [f"{NIX_TARBALLS_MIRROR}/{comp['sha256']}"]
                    if comp.get("nix_attr") and comp.get("sha256") and not comp.get("content_sha256")
                    else []
                ),
                "label": f"{name}/{comp['name']}",
            }
        )
    for patch in p.get("patches") or []:
        jobs.append(
            {
                "url": patch["url"],
                "dest": plat / "patches" / patch["name"],
                "sha256": patch["sha256"],
                "label": f"{name}/{patch['name']}",
            }
        )
    fetcher.run(jobs)

    evidence: list[dict] = []
    for b in binaries:
        evidence.append(
            {
                "level": "VERIFIED_HASH",
                "claim": f"{name}/{b['name']} 的 sha256 等于锁文件",
                "detail": b["sha256"],
            }
        )
    if pc:
        verify_published_checksums(pc, binaries, plat / "evidence" / pc["name"])
        evidence.append(
            {
                "level": "VERIFIED_PUBLISHED_CHECKSUM",
                "claim": "上游发布的 checksums 文件与锁文件逐项一致",
                "detail": pc["name"],
            }
        )
    if p.get("release_json_url"):
        verify_release_json(name, p, plat / "evidence" / "release.json")
        evidence.append(
            {
                "level": "ATTESTED_RELEASE_METADATA",
                "claim": "release 资产 digest / body 里的上游提交与锁文件一致",
                "detail": "evidence/release.json",
            }
        )
    att_info = None
    if p.get("attestation"):
        att_info = parse_attestation(name, p, plat / "evidence" / "attestation.json")
        evidence.append(
            {
                "level": "ATTESTED_SIGNED_PROVENANCE",
                "claim": "GitHub attestation 把二进制 digest 绑定到 workflow 与构建提交",
                "detail": att_info,
            }
        )
    if p.get("tag_ref_url"):
        tag_info = verify_tag_ref(name, p, plat / "evidence" / "tag-ref.json", fetcher, work)
        evidence.append(
            {
                "level": "ATTESTED_RELEASE_METADATA",
                "claim": "release tag 指向构建记录里的提交",
                "detail": tag_info,
            }
        )
    for comp in p.get("components") or []:
        if comp.get("short_commit"):
            info = resolve_short_commit(comp["short_commit"], comp["commit"], work, comp)
            evidence.append(
                {
                    "level": "ATTESTED_RELEASE_METADATA",
                    "claim": f"{comp['name']} 的短提交解析为完整 SHA",
                    "detail": info,
                }
            )

    record_archive = next((plat / "build-record").glob("*"))
    record = work / "record" / name
    extract_archive(record_archive, record)
    strip_single_top(record, tuple(br.get("required_files") or ()))
    record_info = reconcile_build_record(name, p, record)
    evidence.append(
        {
            "level": "VERIFIED_BUILD_RECORD",
            "claim": "构建记录 tarball 的 hash 与路径来自锁文件；源码/补丁按记录逐项对账",
            "detail": record_info,
        }
    )

    gaps: list[dict] = []
    for gap in p.get("gaps") or []:
        gaps.append(gap)
    for gid in record_info.get("gaps") or []:
        if not any(g.get("id") == gid for g in gaps):
            gaps.append(
                {
                    "id": gid,
                    "components": ["mpv-winbuild-cmake"],
                    "what_missing": "构建记录显示依赖 checkout 未固定到提交",
                    "why_blocking": "无法证明实际构建脚本/包定义来源",
                    "alternatives": ["按构建记录里的实际 commit 重新发布或自建"],
                }
            )

    license_rows: list[dict] = []
    source_rows: list[dict] = []
    for comp in p.get("components") or []:
        fname = comp["url"].rstrip("/").rsplit("/", 1)[-1] or comp["name"]
        archive = plat / "sources" / comp["name"] / fname
        if comp.get("license_required"):
            lic_dir = plat / "licenses" / comp["name"]
            found = collect_licenses(archive, lic_dir, comp["name"])
            if not found:
                die(
                    f"{name}/{comp['name']}: 源码归档里找不到许可证正文"
                    "（不接受只写 URL/SPDX 标识）"
                )
            for row in found:
                row.update({"platform": name, "component": comp["name"]})
                license_rows.append(row)
        bytes_sha = fetcher.observed.get(archive) or sha256_file(archive)
        mirror = fetcher.fallback_used.get(archive)
        if mirror:
            evidence.append(
                {
                    "level": "VERIFIED_HASH",
                    "claim": (
                        f"{comp['name']} {comp['version']}：上游 {comp['url']} 不可用，"
                        "取自内容寻址镜像，字节 sha256 与锁文件一致"
                    ),
                    "detail": {"mirror": mirror, "sha256": bytes_sha},
                }
            )
        source_rows.append(
            {
                "platform": name,
                "component": comp["name"],
                "version": comp["version"],
                "commit": comp.get("commit", ""),
                "sha256": comp.get("sha256", ""),
                "content_sha256": comp.get("content_sha256", ""),
                "bytes_sha256": bytes_sha,
                "size": archive.stat().st_size,
                "url": comp["url"],
                "role": comp.get("role", ""),
                "provenance": comp.get("provenance", ""),
                "file": archive.relative_to(plat).as_posix(),
            }
        )
        if comp.get("sha256") and bytes_sha != comp["sha256"]:
            evidence.append(
                {
                    "level": "VERIFIED_CONTENT_HASH",
                    "claim": (
                        f"{comp['name']} {comp['version']}：上游生成归档的字节变了，"
                        "但规范化内容摘要与锁文件一致"
                    ),
                    "detail": {
                        "lock_sha256": comp["sha256"],
                        "bytes_sha256": bytes_sha,
                        "content_sha256": comp.get("content_sha256"),
                    },
                }
            )
        else:
            evidence.append(
                {
                    "level": "VERIFIED_HASH",
                    "claim": f"{comp['name']} {comp['version']} 源码 tarball hash 正确",
                    "detail": {
                        "sha256": bytes_sha,
                        "content_sha256": comp.get("content_sha256"),
                    },
                }
            )

    # 从源码推导期望版本，再在真实二进制里核对。
    for deriv in p.get("derived") or []:
        comp = next(c for c in p["components"] if c["name"] == deriv["component"])
        fname = comp["url"].rstrip("/").rsplit("/", 1)[-1] or comp["name"]
        archive = plat / "sources" / comp["name"] / fname
        expected = derive_expected(archive, deriv)
        asset = asset_path(plat, deriv["scan_asset"])
        member = materialize_member(
            asset, deriv["scan_member_suffix"], work / "bin" / name / asset.stem
        )
        groups = regex_groups(member, deriv["regex"])
        if groups is None:
            die(f"{name}/{deriv['id']}: 二进制里找不到 {deriv['regex']}")
        got = ".".join(groups)
        if got != expected:
            die(f"{name}/{deriv['id']}: 二进制 {got} ≠ 源码推导 {expected}")
        evidence.append(
            {
                "level": "VERIFIED_SOURCE_DERIVATION",
                "claim": f"{deriv['id']}: 二进制内嵌版本串由锁定的源码推导并一致",
                "detail": {"expected": expected, "binary": got},
            }
        )

    for check in p.get("binary_checks") or []:
        asset = asset_path(plat, check["asset"])
        member = materialize_member(
            asset, check["member_suffix"], work / "bin" / name / asset.stem
        )
        found = file_contains(member, check["needles"])
        missing = [n for n, ok in found.items() if not ok]
        if missing:
            die(f"{name}: 二进制 {asset.name} 里缺少 {missing}")
        evidence.append(
            {
                "level": "OBSERVED_BINARY",
                "claim": f"{check['note']}（{asset.name}）",
                "detail": check["needles"],
            }
        )

    # 归档构建记录树（只读，不执行）。
    tree_dst = plat / "build-record" / "tree"
    shutil.copytree(record, tree_dst)

    write_tsv(
        plat / "SOURCES.tsv",
        [
            "platform",
            "component",
            "version",
            "commit",
            "sha256",
            "content_sha256",
            "bytes_sha256",
            "size",
            "url",
            "role",
            "provenance",
            "file",
        ],
        source_rows,
    )
    write_tsv(
        plat / "LICENSES.tsv",
        ["platform", "component", "file", "sha256", "kind", "source_path", "size"],
        license_rows,
    )
    write_tsv(
        plat / "BINARY-ASSETS.tsv",
        ["platform", "name", "sha256", "size", "url", "published"],
        [
            {
                "platform": name,
                "name": b["name"],
                "sha256": b["sha256"],
                "size": b.get("size", ""),
                "url": b["url"],
                "published": "yes" if pc else "no",
            }
            for b in binaries
        ],
    )

    source_complete = not gaps
    status = "COMPLETE" if source_complete else "INCOMPLETE"
    return {
        "platform": name,
        "label": p.get("label"),
        "release_tag": p.get("release_tag"),
        "status": status,
        "source_complete": source_complete,
        "release_blocking": not source_complete,
        "legal_review_required": True,
        "binary_assets": [
            {"name": b["name"], "sha256": b["sha256"], "size": b.get("size")}
            for b in binaries
        ],
        "build_record": {
            "repo": br.get("repo"),
            "commit": br.get("commit"),
            "sha256": br.get("sha256"),
            **record_info,
        },
        "components": [
            {
                "name": c["name"],
                "version": c["version"],
                "commit": c.get("commit", ""),
                "sha256": c.get("sha256", ""),
                "content_sha256": c.get("content_sha256", ""),
                "provenance": c.get("provenance", ""),
                "role": c.get("role", ""),
            }
            for c in p.get("components") or []
        ],
        "patches": [{"name": x["name"], "sha256": x["sha256"]} for x in p.get("patches") or []],
        "attestation": att_info,
        "evidence": evidence,
        "gaps": gaps,
    }


def read_tsv(path: Path) -> list[dict]:
    if not path.is_file():
        return []
    lines = path.read_text(encoding="utf-8").splitlines()
    if not lines:
        return []
    head = lines[0].split("\t")
    rows = []
    for line in lines[1:]:
        if not line.strip():
            continue
        rows.append(dict(zip(head, line.split("\t"))))
    return rows


def provider_path(p: dict) -> Path:
    raw = Path(p["provider"])
    return raw if raw.is_absolute() else (ROOT / raw)


def collect_provider_platform(name: str, p: dict, root: Path, work: Path) -> dict:
    """供应商模式（MSYS2）：事实与取源都交给 provider 的 fetch.py，这里只对账与暂存。

    不做「再来一套下载器」：provider.lock.json 是唯一事实来源，fetch.py 的
    `facts` 决定 release_blocking。这里重算 provider lock 的 sha256、检查
    PROVENANCE 与 sources.lock 一致，再把 sources/licenses/packages 与逐项表
    一起放进归档。
    """
    plat = root / name
    plat.mkdir(parents=True, exist_ok=True)

    lock_path = provider_path(p)
    if not lock_path.is_file():
        die(f"{name}: provider 锁文件不存在：{lock_path}")
    got = sha256_file(lock_path)
    if got != p["provider_sha256"]:
        die(
            f"{name}: provider 锁文件 sha256 与 sources.lock 不一致\n"
            f"  实际 {got}\n  sources.lock {p['provider_sha256']}"
        )
    provider = json.loads(lock_path.read_text(encoding="utf-8"))
    # 工具是仓库的一部分（不是锁文件旁边的附件）；锁文件只当数据。
    fetch_py = ROOT / "packaging/native-sources/windows-provider/fetch.py"
    if not fetch_py.is_file():
        die(f"{name}: 找不到 {fetch_py}")

    provdir = plat / "provider"
    cmd = [
        sys.executable,
        str(fetch_py),
        "--lock",
        str(lock_path),
        "--out",
        str(provdir),
        "--sources",
        "--require-sources",
        "--cache",
        str(work / "provider-cache"),
    ]
    log(f"   调用 {fetch_py.parent.name}/fetch.py --sources --require-sources")
    # 直接继承 stdin/stdout/stderr：这条命令要跑很多分钟，CI 日志必须能看到进度。
    r = subprocess.run(cmd)
    prov_file = provdir / "PROVENANCE.json"
    if not prov_file.is_file():
        die(f"{name}: provider 取源失败（rc={r.returncode}），没有 PROVENANCE（原因见上面输出）")
    prov = json.loads(prov_file.read_text(encoding="utf-8"))
    if prov.get("lock_sha256") != got:
        die(f"{name}: provider PROVENANCE.lock_sha256 与 sources.lock 不一致")
    overall = prov.get("overall") or {}
    facts = overall.get("facts") or {}
    blocking = bool(overall.get("release_blocking", True))

    gaps: list[dict] = []
    if blocking:
        for reason in overall.get("blocking_reasons") or []:
            gaps.append(
                {
                    "id": "provider-fact-unproven",
                    "what_missing": reason,
                    "why_blocking": "provider 的事实清单里有一项不为 true；不能用开关放行",
                    "alternatives": ["补齐该项事实（签名/闭包 sha/全部 source ref 归档/接受决定）后重跑"],
                }
            )
        for gap in prov.get("source_gaps") or []:
            gaps.append(
                {
                    "id": "provider-source-gap",
                    "components": [gap.get("package", "")],
                    "what_missing": f"{gap.get('package')}: {gap.get('ref')} — {gap.get('reason')}",
                    "why_blocking": "对应源码未归档就不能声称完整对应关系",
                    "alternatives": ["修好该 source ref（可用 git archive 重取）后重跑"],
                }
            )

    packages = {pkg["package"]: pkg for pkg in provider["closure"]["packages"]}
    src_in = read_tsv(provdir / "SOURCES.tsv")
    lic_in = read_tsv(provdir / "LICENSES.tsv")
    pkg_in = read_tsv(provdir / "PACKAGES.tsv")

    license_count: dict[str, int] = {}
    for row in lic_in:
        license_count[row.get("package", "")] = license_count.get(row.get("package", ""), 0) + 1
    ref_count: dict[str, int] = {}
    for row in src_in:
        ref_count[row.get("package", "")] = ref_count.get(row.get("package", ""), 0) + 1

    src_out = []
    for row in src_in:
        pkg = packages.get(row.get("package", ""), {})
        src_out.append(
            {
                "platform": name,
                "package": row.get("package", ""),
                "version": pkg.get("version", ""),
                "recipe_commit": (pkg.get("recipe") or {}).get("commit", ""),
                "ref_kind": row.get("kind", ""),
                "ref": row.get("ref", ""),
                "file": row.get("file", ""),
                "declared_sha256": row.get("declared_sha256", ""),
                "sha256": row.get("sha256", ""),
                "content_sha256": row.get("content_sha256", ""),
                "commit": row.get("commit", ""),
                "tree": row.get("tree", ""),
                "refname": row.get("refname", ""),
                "verification": row.get("verification", ""),
                "verification_note": row.get("verification_note", ""),
            }
        )
    write_tsv(
        plat / "SOURCES.tsv",
        [
            "platform", "package", "version", "recipe_commit", "ref_kind", "ref", "file",
            "declared_sha256", "sha256", "content_sha256", "commit", "tree", "refname",
            "verification", "verification_note",
        ],
        src_out,
    )
    write_tsv(
        plat / "LICENSES.tsv",
        ["platform", "package", "file", "sha256", "source", "source_path"],
        [{"platform": name, **row} for row in lic_in],
    )
    write_tsv(
        plat / "PACKAGES.tsv",
        ["platform", "package", "version", "sha256", "signature_ok", "dlls", "license_files", "source_refs"],
        [
            {
                "platform": name,
                "package": row.get("package", ""),
                "version": row.get("version", ""),
                "sha256": row.get("sha256", ""),
                "signature_ok": row.get("signature_ok", ""),
                "dlls": row.get("dlls", ""),
                "license_files": license_count.get(row.get("package", ""), 0),
                "source_refs": ref_count.get(row.get("package", ""), 0),
            }
            for row in pkg_in
        ],
    )

    verif = prov.get("source_verifications") or {}
    deviations = provider.get("candidate", {}).get("known_deviations") or prov.get("known_deviations") or []
    limitations = [
        g for g in provider.get("gaps") or [] if g.get("status") in (None, "NOT_A_SOURCE_GAP")
    ]
    evidence: list[dict] = [
        {
            "level": "VERIFIED_PROVIDER_LOCK",
            "claim": "provider 锁文件与 sources.lock 的 provider_sha256 逐字节一致，且 PROVENANCE 记录同一 hash",
            "detail": {"provider": p["provider"], "provider_sha256": got},
        },
        {
            "level": "VERIFIED_PACKAGE_SIGNATURE",
            "claim": f"{len(prov.get('packages') or [])} 个分发包的 MSYS2 分离签名全部通过（facts.packages_signed={facts.get('packages_signed')}）",
            "detail": {"facts": facts},
        },
        {
            "level": "VERIFIED_CLOSURE_HASH",
            "claim": f"{len(provider['closure']['dlls'])} 个非系统 DLL 的 sha256 与 lock 一致，导入表闭包完整",
            "detail": prov.get("closure", {}),
        },
        {
            "level": "VERIFIED_SOURCE_ARCHIVE",
            "claim": (
                f"{verif.get('total', 0)}/{verif.get('expected', 0)} 个 source ref 已归档："
                + ", ".join(f"{k}={v}" for k, v in (verif.get("by_level") or {}).items())
            ),
            "detail": {"source_verifications": verif, "source_gaps": prov.get("source_gaps") or []},
        },
        {
            "level": "ACCEPTED_PROVIDER",
            "claim": "项目所有者 2026-12-03 接受 MSYS2 UCRT64 方案",
            "detail": provider.get("candidate", {}).get("decision", {}),
        },
    ]
    for dev in deviations:
        evidence.append(
            {
                "level": "ACCEPTED_DEVIATION",
                "claim": f"{dev.get('id')}：{dev.get('deviation') or dev.get('summary')}",
                "detail": dev,
            }
        )
    for gap in gaps:
        evidence.append({"level": "UNPROVEN", "claim": gap["id"], "detail": gap})

    status = "COMPLETE" if not gaps else "INCOMPLETE"
    return {
        "platform": name,
        "label": p.get("label"),
        "release_tag": p.get("release_tag"),
        "status": status,
        "source_complete": not gaps,
        "release_blocking": bool(gaps),
        "legal_review_required": True,
        "provider": {
            "lock": p["provider"],
            "lock_sha256": got,
            "status": provider.get("candidate", {}).get("status"),
            "decision": provider.get("candidate", {}).get("decision", {}),
            "facts": facts,
            "release_blocking": blocking,
            "blocking_reasons": overall.get("blocking_reasons") or [],
        },
        "distributed_packages": {
            "packages": len(provider["closure"]["packages"]),
            "dlls": len(provider["closure"]["dlls"]),
            "runtime_dll_count": provider.get("candidate", {}).get("runtime_dll_count"),
            "runtime_bytes": provider.get("candidate", {}).get("runtime_bytes"),
            "mpv_package": provider.get("candidate", {}).get("mpv_package"),
            "mpv_sha256": provider.get("candidate", {}).get("mpv_sha256"),
        },
        "source_refs": verif,
        "accepted_deviations": deviations,
        "known_limitations": limitations,
        "components": [
            {
                "name": pkg["package"],
                "version": pkg.get("version", ""),
                "commit": (pkg.get("recipe") or {}).get("commit", ""),
                "sha256": pkg.get("sha256", ""),
            }
            for pkg in provider["closure"]["packages"]
        ],
        "evidence": evidence,
        "gaps": gaps,
    }


def asset_path(plat: Path, name: str) -> Path:
    p = plat / "binaries" / name
    if not p.is_file():
        die(f"找不到二进制资产 {p}")
    return p


def write_tsv(path: Path, fields: list[str], rows: list[dict]) -> None:
    def esc(v) -> str:
        s = "" if v is None else str(v)
        return s.replace("\t", " ").replace("\n", " ")

    lines = ["\t".join(fields)]
    for row in rows:
        lines.append("\t".join(esc(row.get(f, "")) for f in fields))
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")


def main(argv: list[str] | None = None) -> int:
    global _GITHUB_API_TOKEN
    _GITHUB_API_TOKEN = os.environ.pop("NOVA_GITHUB_API_TOKEN", "").strip() or None
    if argv is None:
        argv = sys.argv[1:]
    if argv and argv[0] == "digest":
        if len(argv) < 2:
            die("用法：collect.py digest <archive>...")
        for raw in argv[1:]:
            p = Path(raw)
            if not p.is_file():
                die(f"不存在：{p}")
            print(f"{sha256_file(p)}  {content_sha256(p)}  {p}")
        return 0
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--lock", type=Path, default=Path(__file__).with_name("sources.lock"))
    ap.add_argument("--platform", choices=["windows", "macos", "all"], default="all")
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--work", type=Path, default=None, help="父目录；工具只在其中建私有子目录")
    ap.add_argument("--volume-size", default="1900M")
    ap.add_argument("--version", default=None)
    ap.add_argument("--commit", default="HEAD")
    ap.add_argument("--jobs", type=int, default=3)
    ap.add_argument("--offline", action="store_true")
    ap.add_argument("--require-proven", action="store_true", help="源码不完整就失败，不产出归档")
    ap.add_argument("--keep-work", action="store_true")
    ap.add_argument("--allow-dirty", action="store_true")
    args = ap.parse_args(argv)

    lock_path = args.lock.resolve()
    lock = load_lock(lock_path)
    # provider 平台的 sha256 在 sources.lock 里钉住；这里先验，免得后面「归档了 A、审计看 B」。
    for name, platform in lock["platforms"].items():
        if not platform.get("provider"):
            continue
        prov = provider_path(platform)
        if prov.is_file() and sha256_file(prov) != platform.get("provider_sha256"):
            warn(
                f"{name}: provider 锁文件 sha256 与 sources.lock 不同"
                f"（{prov}）；归档会在处理该平台时失败"
            )
    platforms = list(lock["platforms"])
    if args.platform != "all":
        platforms = [args.platform]
    for name in platforms:
        if name not in lock["platforms"]:
            die(f"锁文件里没有平台 {name}")
        validate_platform(name, lock["platforms"][name])

    if not args.allow_dirty:
        try:
            dirty = subprocess.check_output(
                ["git", "-C", str(ROOT), "status", "--porcelain", "--untracked-files=no"],
                text=True,
            )
        except subprocess.CalledProcessError:
            dirty = ""
        if dirty.strip():
            die("工作区有未提交的跟踪文件改动；提交后再归档，或用 --allow-dirty（仅本地）")

    volume = parse_size(args.volume_size)
    version = args.version or workspace_version()
    commit = args.commit
    if commit == "HEAD":
        commit = git_commit()
    elif not re.fullmatch(r"[0-9a-f]{40}", commit):
        die("--commit 必须是完整 40 位提交")

    work_parent = args.work or Path(tempfile.gettempdir())
    work_parent.mkdir(parents=True, exist_ok=True)
    work = Path(tempfile.mkdtemp(prefix="native-sources-work.", dir=work_parent))
    stage = work / "stage"
    base = f"{lock.get('archive_name', 'native-sources')}-{version}"
    if args.platform != "all":
        base += f"-{args.platform}"
    root = stage / base
    root.mkdir(parents=True)
    fetcher = Fetcher(args.offline, args.jobs)
    try:
        log(f"锁文件 {lock_path}")
        log(f"版本 {version} / Nova commit {commit}")
        log(f"平台 {', '.join(platforms)}")
        reports = {}
        for name in platforms:
            log(f"处理 {name} …")
            platform = lock["platforms"][name]
            if platform.get("provider"):
                reports[name] = collect_provider_platform(name, platform, root, work)
            else:
                reports[name] = collect_platform(
                    name, platform, root, work, fetcher, args.require_proven
                )
            log(f"{name}: {reports[name]['status']}，缺口 {len(reports[name]['gaps'])} 项")

        blocking = [r for r in reports.values() if r["release_blocking"]]
        provenance = {
            "schema": 1,
            "tool": TOOL,
            "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "nova_version": version,
            "nova_commit": commit,
            "lock_file": lock_path.name,
            "lock_sha256": sha256_file(lock_path),
            "overall": {
                "release_blocking": bool(blocking),
                "blocking_platforms": [r["platform"] for r in blocking],
                "legal_review_required": True,
                "note": "本文件是可核对的事实清单，不是法律意见；签名验证见 README.txt",
            },
            "platforms": reports,
        }
        (root / "PROVENANCE.json").write_text(
            json.dumps(provenance, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
        )
        (root / "README.txt").write_text(readme_text(provenance), encoding="utf-8")
        write_manifest(root)

        if args.require_proven and blocking:
            for r in blocking:
                warn(f"{r['platform']}: 源码不完整（{len(r['gaps'])} 个缺口）")
                for g in r["gaps"]:
                    warn(f"  - {g.get('id')}: {g.get('what_missing') or g.get('reason')}")
            die("--require-proven：存在未证明的对应关系，拒绝产出归档")
        info = pack_archive(root, args.out.resolve(), volume)
        log(
            f"完成：{args.out}（{len(info['parts'])} 卷，{human(info['whole_size'])}，"
            f"整包 sha256 {info['whole_sha256']}）"
        )
        for r in reports.values():
            if r["gaps"]:
                warn(f"{r['platform']} 有 {len(r['gaps'])} 个未证明项，见 PROVENANCE.json")
        return 0
    finally:
        if args.keep_work:
            log(f"保留工作目录 {work}")
        else:
            shutil.rmtree(work, ignore_errors=True)


def readme_text(prov: dict) -> str:
    lines = [
        "Nova 原生 libmpv 依赖：对应源码与许可证归档",
        "=" * 44,
        "",
        f"生成：{prov['generated_at']}，工具 {prov['tool']}，Nova {prov['nova_version']}（{prov['nova_commit']}）。",
        "",
        "本归档包含：",
        "  <platform>/binaries/       本次随包分发的精确二进制（未修改；供应商平台见下）",
        "  <platform>/build-record/   上游构建脚本/构建记录的 tarball 与解包树（只归档，不执行）",
        "  <platform>/sources/        每个组件的原始源码 tarball / git archive 源码树（上游字节，不重打包）",
        "  <platform>/patches/        构建实际使用的补丁原文",
        "  <platform>/licenses/       从上述源码 tarball 内提取的许可证正文",
        "  <platform>/SOURCES.tsv     组件→版本/提交/tarball hash/许可证文件 的逐项清单",
        "  <platform>/LICENSES.tsv    每个许可证正文的 sha256 与在源码中的路径",
        "  <platform>/BINARY-ASSETS.tsv 二进制资产 hash 与上游 checksums 复核结果",
        "  <platform>/PACKAGES.tsv    供应商平台：实际分发的包/签名/DLL/许可证数",
        "  <platform>/provider/       供应商平台：fetch.py 的完整产物（含自己的 PROVENANCE/SHA256SUMS/verify.sh）",
        "  PROVENANCE.json            逐项证据等级、未证明项与可行替代",
        "",
        "校验：sh verify.sh  （检查分卷 sha256、重组整包 sha256、解包后逐文件 sha256）",
        "供应商平台可再跑：sh <platform>/provider/verify.sh  （对 provider 自己的产物）",
        "",
        "重要：",
        "  - 本归档不构成法律意见，也不替代发布前的许可证审核。",
        "  - PROVENANCE.json 的 source_complete=false 表示**仍有未证明的对应关系**；",
        "    不得把本归档当作完整 LGPL/GPL 对应源码。",
        "  - Windows 供应商是 MSYS2 UCRT64（2026-12-03 项目所有者接受）；已知偏差（构建时",
        "    ffmpeg 9.0.2 / 随包 9.1）记在 PROVENANCE.json 的 accepted_deviations，",
        "    口径是「以实际分发的二进制为准提供源码」，不是逐字节可复现构建。",
        "",
    ]
    for name, r in prov["platforms"].items():
        lines.append(f"[{name}] {r['status']}  release_blocking={str(r['release_blocking']).lower()}")
        if r.get("provider"):
            lines.append(f"  供应商：{r['provider']['lock']}  status={r['provider']['status']}")
            facts = r["provider"].get("facts") or {}
            if facts:
                lines.append("  事实：" + ", ".join(f"{k}={str(v).lower()}" for k, v in facts.items()))
        for dev in r.get("accepted_deviations") or []:
            lines.append(f"  已知偏差（已接受，不阻塞）：{dev.get('id')} — {dev.get('deviation') or dev.get('summary')}")
        for g in r["gaps"]:
            lines.append(f"  - 缺口 {g.get('id')}: {g.get('what_missing') or g.get('reason')}")
            for alt in g.get("alternatives") or []:
                lines.append(f"      替代：{alt}")
    lines.append("")
    return "\n".join(lines)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Fail as exc:
        print(f"xx native-sources: {exc}", file=sys.stderr)
        sys.exit(1)
    except KeyboardInterrupt:
        sys.exit(130)
