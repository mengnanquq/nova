#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""collect.http_request：只读 token 只给 https://api.github.com，且不跟随重定向；
main() 启动即从环境 pop（子进程拿不到）。不联网。"""
from __future__ import annotations

import os
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import collect  # noqa: E402

FAILS = 0


def check(cond: bool, msg: str) -> None:
    global FAILS
    print(("ok   " if cond else "FAIL ") + msg)
    FAILS += 0 if cond else 1


def auth(url: str) -> str | None:
    req = collect.http_request(url)
    return req.unredirected_hdrs.get("Authorization") or req.headers.get("Authorization")


def main() -> int:
    os.environ["NOVA_GITHUB_API_TOKEN"] = "  ghs_fixture  "
    try:
        collect.main(["digest"])  # 只为触发 main() 开头的 pop；digest 缺参会 die
    except (SystemExit, collect.Fail):
        pass
    check("NOVA_GITHUB_API_TOKEN" not in os.environ, "main() 把 token 从环境里移除（子进程继承不到）")
    api = "https://api.github.com/repos/o/r/releases/tags/t"
    check(auth(api) == "Bearer ghs_fixture", "api.github.com 带 Bearer（已去首尾空白）")
    req = collect.http_request(api)
    check("Authorization" in req.unredirected_hdrs and "Authorization" not in req.headers,
          "Authorization 是 unredirected header（重定向到别处不带）")
    for url in ("https://github.com/o/r/archive/x.tar.gz", "http://api.github.com/x",
                "https://api.github.com.evil.example/x", "https://objects.githubusercontent.com/x",
                "https://www.freedesktop.org/x"):
        check(auth(url) is None, f"不给 {url} 带 token")
    collect._GITHUB_API_TOKEN = None
    check(auth(api) is None, "没有 token 时匿名")
    print("全部通过" if not FAILS else f"{FAILS} 项失败")
    return 1 if FAILS else 0


if __name__ == "__main__":
    sys.exit(main())
