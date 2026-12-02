#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""env-probe 的红/绿测试：用本地合成 HTTP server 冒充 GitHub environment metadata。

不联网、不读 secret、不写 environment。每个用例只起一个只读 GET server，
返回固定 JSON，断言 env-probe 的结论。
"""

from __future__ import annotations

import http.server
import json
import subprocess
import sys
import threading
from pathlib import Path

TOOL = Path(__file__).resolve().parents[1] / "release_assets.py"
ENV = "TMDB key"
REPO = "owner/repo"

FAILS = 0


def ok(msg: str) -> None:
    print(f"ok   {msg}")


def bad(msg: str) -> None:
    global FAILS
    FAILS += 1
    print(f"FAIL {msg}", file=sys.stderr)


class Handler(http.server.BaseHTTPRequestHandler):
    routes: dict[str, tuple[int, object]] = {}

    def do_GET(self) -> None:  # noqa: N802 (http.server API)
        path = self.path.split("?", 1)[0]
        status, body = self.routes.get(path, (404, {"message": "not found"}))
        raw = json.dumps(body).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def log_message(self, *_args) -> None:  # 静默
        pass


def serve(routes: dict[str, tuple[int, object]]):
    Handler.routes = routes
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=srv.serve_forever, daemon=True)
    thread.start()
    return srv, f"http://127.0.0.1:{srv.server_address[1]}"


def run(api_base: str) -> tuple[int, dict]:
    out = Path(__file__).resolve().parent / ".env-probe.out.json"
    proc = subprocess.run(
        [
            sys.executable, str(TOOL), "env-probe",
            "--repo", REPO, "--environment", ENV,
            "--api-base", api_base, "--timeout", "5",
            "--out", str(out),
        ],
        capture_output=True, text=True,
    )
    data: dict = {}
    if out.is_file():
        data = json.loads(out.read_text(encoding="utf-8"))
        out.unlink()
    return proc.returncode, data


def env_path() -> str:
    from urllib.parse import quote
    return f"/repos/{REPO}/environments/{quote(ENV, safe='')}"


def policy_obj(custom: bool, protected: bool) -> dict:
    return {"protected_branches": protected, "custom_branch_policies": custom}


def good_env() -> dict:
    return {"name": ENV, "deployment_branch_policy": policy_obj(True, False)}


def good_policies() -> dict:
    return {"total_count": 2, "branch_policies": [
        {"name": "master", "type": "branch"},
        {"name": "v*", "type": "tag"},
    ]}


def case(desc: str, env_body: tuple[int, object] | None, policies: list[tuple[int, object]],
         want_ok: bool) -> None:
    routes = {env_path(): env_body or (200, good_env())}
    pol = env_path() + "/deployment-branch-policies"
    first = policies[0] if policies else (200, good_policies())
    routes[pol] = first
    srv, base = serve(routes)
    try:
        rc, data = run(base)
    finally:
        srv.shutdown()
        srv.server_close()
    okk = rc == 0
    if okk != want_ok:
        bad(f"{desc}（期望 ok={want_ok}，实际 rc={rc}，failures={data.get('failures')}）")
    else:
        ok(desc)


def main() -> int:
    # ---- 绿 -------------------------------------------------------------
    case("恰好 branch master + tag v*、custom=true、protected=false 时通过",
         (200, good_env()), [(200, good_policies())], True)

    # ---- 红：策略字段 ---------------------------------------------------
    case("deployment_branch_policy=null 时拒绝",
         (200, {"name": ENV, "deployment_branch_policy": None}), [], False)
    case("被省略 deployment_branch_policy 时拒绝", (200, {"name": ENV}), [], False)
    case("custom_branch_policies=false 时拒绝",
         (200, {"name": ENV, "deployment_branch_policy": policy_obj(False, True)}), [], False)
    case("用 protected_branches=true 代替 selected 时拒绝",
         (200, {"name": ENV, "deployment_branch_policy": policy_obj(False, True)}), [], False)
    case("protected=true 与 custom=true 同时出现时也拒绝（禁止代替）",
         (200, {"name": ENV, "deployment_branch_policy": policy_obj(True, True)}), [], False)

    # ---- 红：策略列表 ---------------------------------------------------
    case("多出 release/* 分支时拒绝", (200, good_env()),
         [(200, {"total_count": 3, "branch_policies": [
             {"name": "master", "type": "branch"},
             {"name": "v*", "type": "tag"},
             {"name": "release/*", "type": "branch"},
         ]})], False)
    case("只有 * 分支时拒绝", (200, good_env()),
         [(200, {"total_count": 1, "branch_policies": [{"name": "*", "type": "branch"}]})], False)
    case("tag 写成 * 时拒绝", (200, good_env()),
         [(200, {"total_count": 2, "branch_policies": [
             {"name": "master", "type": "branch"},
             {"name": "*", "type": "tag"},
         ]})], False)
    case("master 被写成 tag 类型时拒绝", (200, good_env()),
         [(200, {"total_count": 2, "branch_policies": [
             {"name": "master", "type": "tag"},
             {"name": "v*", "type": "tag"},
         ]})], False)
    case("policy 缺 type 时拒绝", (200, good_env()),
         [(200, {"total_count": 1, "branch_policies": [{"name": "master"}]})], False)
    case("total_count 与列表条数不一致时拒绝", (200, good_env()),
         [(200, {"total_count": 3, "branch_policies": [
             {"name": "master", "type": "branch"},
             {"name": "v*", "type": "tag"},
         ]})], False)
    case("缺 total_count（分页不确定）时拒绝", (200, good_env()),
         [(200, {"branch_policies": [
             {"name": "master", "type": "branch"},
             {"name": "v*", "type": "tag"},
         ]})], False)
    case("policy 接口 403/非 200 时拒绝（fail closed）",
         (200, good_env()), [(403, {"message": "forbidden"})], False)

    # ---- 红：environment 本体 -------------------------------------------
    case("environment metadata 404 时拒绝", (404, {"message": "Not Found"}), [], False)
    case("environment metadata 401 时拒绝", (401, {"message": "Bad credentials"}), [], False)

    # ---- 红：完全连不上 -------------------------------------------------
    rc, data = run("http://127.0.0.1:9")
    if rc == 0:
        bad("连不上 API 时必须拒绝")
    else:
        ok("连不上 API 时拒绝（fail closed）")

    if FAILS:
        print(f"{FAILS} 项不符", file=sys.stderr)
        return 1
    print("全部通过")
    return 0


if __name__ == "__main__":
    sys.exit(main())
