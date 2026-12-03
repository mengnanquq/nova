#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""collect.Fetcher 的内容寻址回退：上游 503 → 镜像；镜像字节不对 → 仍失败；未锁 hash 不回退。

本地 http.server 冒充上游与 tarballs.nixos.org，不联网。
"""
from __future__ import annotations

import hashlib
import http.server
import sys
import tempfile
import threading
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import collect  # noqa: E402

GOOD = b"uchardet fixture tarball bytes\n"
SHA = hashlib.sha256(GOOD).hexdigest()
FAILS = 0


class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self) -> None:  # noqa: N802
        if self.path.startswith("/up/"):
            self.send_response(503)
            self.end_headers()
            return
        body = {"/mirror/good": GOOD, "/mirror/bad": b"tampered"}.get(self.path)
        if body is None:
            self.send_response(404)
            self.end_headers()
            return
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_a) -> None:
        pass


def check(cond: bool, msg: str) -> None:
    global FAILS
    print(("ok   " if cond else "FAIL ") + msg)
    if not cond:
        FAILS += 1


def run(job: dict) -> tuple[bool, collect.Fetcher]:
    f = collect.Fetcher(offline=False, jobs=1)
    try:
        f._one(job)
        return True, f
    except (SystemExit, collect.Fail):
        return False, f


def main() -> int:
    collect.time.sleep = lambda _s: None  # 重试间隔不拖测试
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{srv.server_address[1]}"
    with tempfile.TemporaryDirectory() as td:
        t = Path(td)
        ok, f = run({"url": f"{base}/up/a.tar.xz", "dest": t / "a" / "a.tar.xz", "sha256": SHA,
                     "fallback_urls": [f"{base}/mirror/good"], "label": "good"})
        check(ok and (t / "a" / "a.tar.xz").read_bytes() == GOOD, "上游 503 → 镜像字节一致 → 通过")
        check(f.fallback_used.get(t / "a" / "a.tar.xz") == f"{base}/mirror/good", "记录实际取用的镜像")

        ok, _ = run({"url": f"{base}/up/b.tar.xz", "dest": t / "b" / "b.tar.xz", "sha256": SHA,
                     "fallback_urls": [f"{base}/mirror/bad"], "label": "bad"})
        check(not ok and not (t / "b" / "b.tar.xz").exists(), "镜像字节与锁不符 → 失败、不落盘")

        ok, _ = run({"url": f"{base}/up/c.tar.xz", "dest": t / "c" / "c.tar.xz", "sha256": None,
                     "fallback_urls": [f"{base}/mirror/good"], "label": "nohash"})
        check(not ok, "未锁 sha256 的条目不回退")

        ok, _ = run({"url": f"{base}/up/d.tar.xz", "dest": t / "d" / "d.tar.xz", "sha256": SHA,
                     "label": "nofallback"})
        check(not ok, "没有回退 URL 时上游失败照旧失败")
    srv.shutdown()
    print("全部通过" if not FAILS else f"{FAILS} 项失败")
    return 1 if FAILS else 0


if __name__ == "__main__":
    sys.exit(main())
