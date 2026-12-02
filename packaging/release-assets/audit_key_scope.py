#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""只读审计：哪些 build.sh 会在**下载/解压/第三方工具**运行时把 NOVA_TMDB_KEY
留在子进程环境里。

发布约束：真实 TMDB key 只允许出现在必要的编译步骤；不能传给下载、解压、验证等
第三方进程。审计是**静态文本**判断（不执行脚本、不读 key），只用来定位需要和
packager/lead 协调修的地方。

输出 JSON 只含文件路径与行号，不含任何环境变量的值。
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

# 会起第三方进程/联网的行。命中前若 key 仍在环境里，就是本次要报的暴露点。
NETWORK = re.compile(
    r"^(?:if\s+|elif\s+|!\s+)*(?:[A-Za-z_][A-Za-z0-9_]*=\S*\s+)*"
    r"(curl|wget|gh\s+api|gh\s+release|git\s+(?:fetch|clone|archive)|7z\s|unzip\s|"
    r"pip\s+install|npm\s+install|bash\s+\S*verify)"
)
KEY_REF = re.compile(r"\bNOVA_TMDB_KEY\b")
UNSET_KEY = re.compile(r"\bunset\s+(?:[A-Za-z_][A-Za-z0-9_]*\s+)*NOVA_TMDB_KEY\b")
# `NOVA_TMDB_KEY=...` 直接在命令前缀里只给该子进程，不算全局暴露。
INLINE_ONLY = re.compile(r"NOVA_TMDB_KEY=\"?[^\s]*\"?\s+[A-Za-z0-9_./-]+")


def audit_file(path: Path) -> dict:
    text = path.read_text(encoding="utf-8", errors="replace").splitlines()
    key_lines = [i + 1 for i, line in enumerate(text) if KEY_REF.search(line)]
    unset_lines = [i + 1 for i, line in enumerate(text) if UNSET_KEY.search(line)]
    first_unset = unset_lines[0] if unset_lines else None
    findings = []
    for i, line in enumerate(text, start=1):
        stripped = line.strip()
        if stripped.startswith("#") or "command -v" in stripped or stripped.startswith("for "):
            continue
        if not NETWORK.search(stripped):
            continue
        # 同一行里把 key 只喂给一个命令（`NOVA_TMDB_KEY="$K" cargo …`）仍然是编译步骤，
        # 但下载命令不应带这个前缀；这里只按“文件级环境是否已清掉”判断。
        if first_unset is not None and i > first_unset:
            continue
        # 只看 key 在这个文件里是否曾经出现；同文件里 key 只放在未 export 的普通变量
        # （如 packaging/common.sh 的 NOVA_KEY）时，需要人工确认。保守起见仍报告。
        if not key_lines:
            continue
        findings.append(
            {
                "line": i,
                "command": line.strip()[:160],
                "key_referenced_lines": key_lines[:5],
                "unset_at": first_unset,
            }
        )
    return {
        "file": path.as_posix(),
        "references_key": bool(key_lines),
        "unsets_key_at": first_unset,
        "exposures": findings,
        "ok": not findings,
    }


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[2])
    ap.add_argument("--out", type=Path, default=None, help="写 JSON 报告（不含 key 值）")
    ap.add_argument("--strict", action="store_true", help="发现暴露点时退出 1")
    args = ap.parse_args()

    candidates = sorted(
        p
        for p in list(args.root.glob("packaging/*/build.sh")) + [args.root / "packaging/common.sh"]
        if p.is_file()
    )
    reports = [audit_file(p) for p in candidates]
    bad = [r for r in reports if not r["ok"]]
    report = {
        "schema": "nova-key-scope-audit/1",
        "rule": "NOVA_TMDB_KEY 不得在下载/解压/第三方验证进程运行时留在环境里",
        "files": reports,
        "violations": [r["file"] for r in bad],
        "ok": not bad,
    }
    if args.out:
        args.out.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    for r in reports:
        if r["ok"]:
            print(f"ok   {r['file']}")
        else:
            print(f"xx   {r['file']}（{len(r['exposures'])} 处）", file=sys.stderr)
            for e in r["exposures"]:
                print(
                    f"     L{e['line']}: {e['command']}  "
                    f"（文件里最后 unset 在 {e['unset_at'] or '没有'}）",
                    file=sys.stderr,
                )
    if bad:
        print(
            "需要与 packager/lead 协调：真实 key 在这些脚本的下载/解压/验证阶段仍会进入"
            "子进程环境；不要用放宽 secret 的方式绕过。",
            file=sys.stderr,
        )
        if args.strict:
            return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
