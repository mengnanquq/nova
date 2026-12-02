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
    r"rustup\s+\S+|pip\s+install|npm\s+install|bash\s+\S*verify)"
)
KEY_REF = re.compile(r"\bNOVA_TMDB_KEY\b")
UNSET_KEY = re.compile(
    r"\bunset\s+(?:-v\s+)?(?:[A-Za-z_][A-Za-z0-9_]*\s+)*NOVA_TMDB_KEY\b")
# 新隔离模式：先收进**未导出**的 NOVA_KEY_SAVE，再 unset 环境里的
# NOVA_TMDB_KEY。只声明变量不算隔离；必须同时看到 unset。
SAVE_KEY = re.compile(r"\b(?:NOVA_KEY_SAVE|TMDB_KEY_RAW|TMDB_KEY_TRIMMED)=")
KEY_ASSIGN = re.compile(
    r"(?:^|;|\s)(?:export\s+)?NOVA_TMDB_KEY=")
# 真正的环境读取：`${NOVA_TMDB_KEY…}` / `$NOVA_TMDB_KEY`。提示文案里的
# `export NOVA_TMDB_KEY=…` 不算（它没有 `$`，也不是可执行赋值）。
KEY_ENV_USE = re.compile(r"\$\{NOVA_TMDB_KEY\b|\$NOVA_TMDB_KEY\b")


def _strip_comment(line: str) -> str:
    """去掉行内注释，避免注释里的 `unset NOVA_TMDB_KEY` 被当成真实隔离。"""
    state: str | None = None
    i = 0
    while i < len(line):
        ch = line[i]
        if state is None:
            if ch == "'":
                state = "'"
            elif ch == '"':
                state = '"'
            elif ch == "#" and (i == 0 or line[i - 1] in " \t"):
                return line[:i]
        elif state == "'":
            if ch == "'":
                state = None
        elif ch == "\\":
            i += 1
        elif ch == '"':
            state = None
        i += 1
    return line


def audit_file(path: Path) -> dict:
    text = path.read_text(encoding="utf-8", errors="replace").splitlines()
    raw = [(i, line) for i, line in enumerate(text, start=1)
           if not line.lstrip().startswith("#")]
    code = [(i, _strip_comment(line)) for i, line in raw]
    key_lines = [i for i, line in code if KEY_REF.search(line)]
    # 真正的环境读取：`${NOVA_TMDB_KEY…}` / `$NOVA_TMDB_KEY`。提示文案里的
    # `export NOVA_TMDB_KEY=…` 不算（它没有 `$`）。
    key_env_use = [i for i, line in code if KEY_ENV_USE.search(line)]
    # 真实赋值（只用于报告/解释；是否暴露以下面的环境读取为准）。
    key_assigns = [i for i, line in code if KEY_ASSIGN.search(line)]
    unset_lines = [i for i, line in code if UNSET_KEY.search(line)]
    first_unset = unset_lines[0] if unset_lines else None
    has_save = any(SAVE_KEY.search(line) for _, line in code)
    # 新隔离模式：build.sh 顶部把 key 收进未导出变量并 unset 环境副本，
    # 这些内建操作发生在任何外部命令之前。
    isolated = bool(has_save and first_unset is not None)
    # common.sh 是 sourced helper：它自己不接收环境里的 NOVA_TMDB_KEY，只读
    # 未导出的 NOVA_KEY_SAVE；调用方 build.sh 的隔离块先于 source 执行。
    helper_without_env_key = bool(has_save and not key_env_use)
    findings = []
    for i, line in raw:
        stripped = line.strip()
        if "command -v" in stripped or stripped.startswith("for "):
            continue
        if not NETWORK.search(stripped):
            continue
        if first_unset is not None and i > first_unset:
            continue
        if helper_without_env_key:
            continue
        # 文件既没有从环境读 key、也没有把 key 写进 shell 状态 → 子进程环境
        # 不可能有 key；这是 common.sh 这类只读 NOVA_KEY_SAVE 的 helper。
        if not key_env_use and not key_assigns:
            continue
        findings.append(
            {
                "line": i,
                "command": stripped[:160],
                "key_referenced_lines": key_lines[:5],
                "unset_at": first_unset,
                "isolation": "NOVA_KEY_SAVE+unset" if isolated else "none",
            }
        )
    return {
        "file": path.as_posix(),
        "references_key": bool(key_lines),
        "assigns_env_key": bool(key_assigns),
        "reads_env_key": bool(key_env_use),
        "uses_unexported_save": has_save,
        "unsets_key_at": first_unset,
        "exposures": findings,
        "ok": not findings,
    }


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[2])
    ap.add_argument("--out", type=Path, default=None, help="写 JSON 报告（不含 key 值）")
    ap.add_argument("--strict", action="store_true",
                    help="发现暴露点时退出 1（CI 门禁必须用）")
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
                    f"（文件里首个 unset 在 {e['unset_at'] or '没有'}）",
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
