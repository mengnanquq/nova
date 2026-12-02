#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""校验 Cargo.lock 与 cargo vendor 输出，保存逐 crate 许可证证据。

fail closed 条件：
  - Cargo.lock 里的 registry/git 包在 vendor/ 找不到；
  - vendor 里多出 lock 没有的目录；
  - `.cargo-checksum.json` 的 package hash 与 lock 不一致；
  - files 里任何一个文件的 sha256 重算不一致，或有未列出的普通文件；
  - crate 既没有许可证文件，也没有可解析的 SPDX 表达式；
  - SPDX 表达式需要的正文在 `--spdx-dir` / `--common-licenses` 里找不到。
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import shutil
import sys
import tomllib
from pathlib import Path

LICENSE_PREFIXES = ("licen", "copying", "notice", "unlicense", "copyright")
HEX64 = re.compile(r"^[0-9a-f]{64}$")
SPDX_SPLIT = re.compile(r"\s+(?:OR|AND)\s+|/", re.IGNORECASE)


def log(msg: str) -> None:
    print(msg, file=sys.stderr)


def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def license_files(root: Path) -> list[Path]:
    # crate 根目录的 LICENSE*/COPYING* 最常见；Slint 等把自定义正文放在
    # LICENSES/ 子目录（含 LicenseRef-*），必须递归收进来，否则会误判缺正文。
    found = []
    for p in sorted(root.rglob("*")):
        if not p.is_file():
            continue
        low = p.name.lower()
        parent = p.parent.name.lower()
        if low.startswith(LICENSE_PREFIXES) or (parent in {"licenses", "licences", "license"} and p.suffix.lower() in {".txt", ".md", ".rst", ""}):
            found.append(p)
    return found


def norm_license_token(value: str) -> str:
    value = re.sub(r"[^a-z0-9]+", "", value.lower())
    return value.removeprefix("licenseref")


def matching_license_file(lic: str, files: list[Path], cdir: Path) -> Path | None:
    want = norm_license_token(lic)
    for p in files:
        if norm_license_token(p.stem) == want:
            return p
    for p in files:
        got = norm_license_token(p.stem)
        if got and (got in want or want in got):
            return p
    return None


def spdx_ids(expr: str) -> list[str]:
    # 去掉括号；WITH 例外只取左侧许可证。表达式里常见的 `MIT OR Apache-2.0`。
    expr = expr.replace("(", " ").replace(")", " ")
    ids: list[str] = []
    for part in SPDX_SPLIT.split(expr):
        part = part.strip()
        if not part:
            continue
        part = re.split(r"\s+WITH\s+", part, maxsplit=1, flags=re.IGNORECASE)[0].strip()
        if part and part not in ids:
            ids.append(part)
    return ids


COMMON_MAP = {
    "Apache-2.0": "Apache-2.0",
    "MPL-2.0": "MPL-2.0",
    "GPL-1.0": "GPL-1",
    "GPL-1.0-only": "GPL-1",
    "GPL-1.0-or-later": "GPL-1",
    "GPL-2.0": "GPL-2",
    "GPL-2.0-only": "GPL-2",
    "GPL-2.0-or-later": "GPL-2",
    "GPL-3.0": "GPL-3",
    "GPL-3.0-only": "GPL-3",
    "GPL-3.0-or-later": "GPL-3",
    "LGPL-2.0": "LGPL-2",
    "LGPL-2.0-only": "LGPL-2",
    "LGPL-2.0-or-later": "LGPL-2",
    "LGPL-2.1": "LGPL-2.1",
    "LGPL-2.1-only": "LGPL-2.1",
    "LGPL-2.1-or-later": "LGPL-2.1",
    "LGPL-3.0": "LGPL-3",
    "LGPL-3.0-only": "LGPL-3",
    "LGPL-3.0-or-later": "LGPL-3",
    "AGPL-3.0": "AGPL-3",
    "AGPL-3.0-only": "AGPL-3",
    "AGPL-3.0-or-later": "AGPL-3",
    "GFDL-1.2": "GFDL-1.2",
    "GFDL-1.3": "GFDL-1.3",
    "BSD-3-Clause": "BSD",
}


def find_license_text(lic: str, spdx_dir: Path, common: Path) -> Path | None:
    candidates = [
        spdx_dir / f"{lic}.txt",
        spdx_dir / lic,
    ]
    mapped = COMMON_MAP.get(lic)
    if mapped:
        candidates += [
            spdx_dir / f"{mapped}.txt",
            spdx_dir / mapped,
            common / mapped,
            common / f"{mapped}.txt",
        ]
    for p in candidates:
        if p.is_file() and p.stat().st_size > 0:
            return p
    return None


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--lock", required=True)
    ap.add_argument("--vendor", required=True)
    ap.add_argument("--licenses", required=True, help="输出：逐 crate 许可证文件目录")
    ap.add_argument("--index", required=True, help="输出：rust-crates.tsv")
    ap.add_argument("--spdx-dir", required=True)
    ap.add_argument("--common-licenses", required=True)
    args = ap.parse_args()

    lock_path = Path(args.lock)
    vendor = Path(args.vendor)
    licenses_out = Path(args.licenses)
    index_out = Path(args.index)
    spdx_dir = Path(args.spdx_dir)
    common = Path(args.common_licenses)

    for p in (lock_path, vendor):
        if not p.exists():
            log(f"xx cargo：缺少 {p}")
            return 1

    data = tomllib.loads(lock_path.read_text(encoding="utf-8"))
    packages = data.get("package", [])
    errors: list[str] = []
    index_rows: list[tuple[str, ...]] = []
    expected_dirs: set[str] = set()
    seen: set[str] = set()

    for pkg in packages:
        name = pkg.get("name")
        version = pkg.get("version")
        source = pkg.get("source")
        if not name or not version:
            errors.append("Cargo.lock 有 package 缺 name/version")
            continue
        if not source:
            # workspace/path 包（Nova 自己）不在 vendor 里；源码由 Git 快照覆盖。
            continue
        key = f"{name} {version}"
        if key in seen:
            continue
        seen.add(key)

        if source.startswith("registry+"):
            expected = pkg.get("checksum")
            if not expected or not HEX64.match(expected):
                errors.append(f"{key}: registry 包缺合法 checksum")
                continue
            kind = "registry"
        elif source.startswith("git+"):
            expected = None
            kind = "git"
        else:
            errors.append(f"{key}: 不认识的 source：{source}")
            continue

        dirname = f"{name}-{version}"
        expected_dirs.add(dirname)
        cdir = vendor / dirname
        if not cdir.is_dir():
            errors.append(f"{key}: vendor 缺目录 {dirname}")
            continue
        sum_path = cdir / ".cargo-checksum.json"
        if not sum_path.is_file():
            errors.append(f"{key}: 缺 .cargo-checksum.json")
            continue
        try:
            sums = json.loads(sum_path.read_text(encoding="utf-8"))
        except json.JSONDecodeError as e:
            errors.append(f"{key}: .cargo-checksum.json 不是合法 JSON：{e}")
            continue

        if kind == "registry":
            got = sums.get("package")
            if got != expected:
                errors.append(f"{key}: package checksum 不一致（lock {expected}，vendor {got}）")
                continue
        else:
            rev = source.rsplit("#", 1)[-1]
            if not re.fullmatch(r"[0-9a-f]{40,64}", rev):
                errors.append(f"{key}: git source 缺 commit：{source}")
                continue

        files = sums.get("files")
        if not isinstance(files, dict):
            errors.append(f"{key}: .cargo-checksum.json 缺 files")
            continue
        listed: set[str] = set()
        for rel, want in files.items():
            rel_path = Path(rel)
            if rel_path.is_absolute() or ".." in rel_path.parts:
                errors.append(f"{key}: files 里有逃逸路径 {rel!r}")
                continue
            fp = cdir / rel_path
            if not fp.is_file():
                errors.append(f"{key}: files 里列出的 {rel} 不存在")
                continue
            listed.add(rel)
            got = sha256(fp)
            if got != want:
                errors.append(f"{key}: {rel} sha256 不一致（期望 {want}，实际 {got}）")
        for fp in sorted(cdir.rglob("*")):
            if not fp.is_file():
                continue
            rel = str(fp.relative_to(cdir))
            if rel == ".cargo-checksum.json" or rel in listed:
                continue
            errors.append(f"{key}: vendor 里有未列入 checksum 的文件 {rel}")

        # 许可证：递归收集 crate 自带许可证文件；没有覆盖到的 SPDX id 再取公共正文。
        lfiles = license_files(cdir)
        expr = ""
        lic_file_field = ""
        cargo_toml = cdir / "Cargo.toml"
        if cargo_toml.is_file():
            try:
                meta = tomllib.loads(cargo_toml.read_text(encoding="utf-8"))
                pkg_meta = meta.get("package", {})
                expr = pkg_meta.get("license", "") or ""
                lic_file_field = pkg_meta.get("license-file", "") or ""
            except tomllib.TOMLDecodeError as e:
                errors.append(f"{key}: Cargo.toml 解析失败：{e}")
                continue

        dest = licenses_out / dirname
        copied: list[str] = []
        if lic_file_field:
            rel_path = Path(lic_file_field)
            if rel_path.is_absolute() or ".." in rel_path.parts:
                errors.append(f"{key}: license-file 逃逸：{lic_file_field!r}")
            else:
                src = cdir / rel_path
                if not src.is_file():
                    errors.append(f"{key}: license-file 不存在：{lic_file_field}")
                else:
                    lfiles.append(src)
                    lfiles = sorted(set(lfiles))

        ids = spdx_ids(expr) if expr else []
        if expr and not ids:
            errors.append(f"{key}: license 表达式解析不出许可证：{expr!r}")
        if not lfiles and not expr:
            errors.append(f"{key}: 既没有许可证文件，也没有 Cargo.toml license 字段")
        elif lfiles or ids:
            dest.mkdir(parents=True, exist_ok=True)
            # 先保存 crate 自带的全部许可证文件（保留相对路径，便于逐项核对）。
            for src in lfiles:
                rel = src.relative_to(cdir)
                target = dest / rel
                target.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(src, target)
                copied.append(str(rel))
            # LicenseRef-* 是 crate 自定义许可，公共许可证目录不可能有正文，
            # 必须能从 crate 自带文件匹配到；缺失就 fail closed。
            for lic in ids:
                if not lic.lower().startswith("licenseref-"):
                    continue
                if matching_license_file(lic, lfiles, cdir) is None:
                    errors.append(f"{key}: 缺 {lic} 的许可证正文（SPDX {expr!r}）")
            if not lfiles:
                for lic in ids:
                    src = find_license_text(lic, spdx_dir, common)
                    if src is None:
                        errors.append(f"{key}: 缺 {lic} 的许可证正文（SPDX {expr!r}）")
                        continue
                    safe = f"{lic}.txt"
                    shutil.copyfile(src, dest / safe)
                    copied.append(safe)

        index_rows.append(
            (
                name,
                version,
                source,
                expected or source.rsplit("#", 1)[-1],
                expr or "(license files)",
                ",".join(copied),
                dirname,
            )
        )

    actual_dirs = {p.name for p in vendor.iterdir() if p.is_dir()}
    for extra in sorted(actual_dirs - expected_dirs):
        errors.append(f"vendor 里有 Cargo.lock 没有的目录：{extra}")

    if errors:
        for e in errors:
            log(f"xx cargo：{e}")
        log(f"xx cargo：{len(errors)} 项校验失败，拒绝生成归档")
        return 1

    index_out.parent.mkdir(parents=True, exist_ok=True)
    with index_out.open("w", encoding="utf-8", newline="\n") as fh:
        fh.write("# crate\tversion\tsource\tchecksum/commit\tlicense_expr\tlicense_files\tvendor_dir\n")
        for row in sorted(index_rows):
            fh.write("\t".join(row) + "\n")
    log(f"==> cargo：{len(index_rows)} 个 crate 的源码与许可证通过校验")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
