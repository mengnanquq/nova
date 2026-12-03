#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""私有 Jellyfin 夹具的单测（真 HTTP，127.0.0.1，进程内）。

覆盖四件会**悄悄把冒烟变成假绿**的事：

1. 认证必须真的强制：缺令牌 / 错令牌 → 401，且计数里能看到拒绝；
2. 拉流必须是签入素材的**完整字节**：200 / Range 206 的切片都要和 clip.mp4 一致；
3. 请求日志里不能出现 query 串（`api_key` 就在里面）或令牌 / 密码；
4. 凭据只在内存：不给 state_dir 时一个文件都不写；给了也只写计数，
   目录里找不到令牌 / 密码（也不存在 `token` 文件）。
"""

from __future__ import annotations

import hashlib
import importlib.util
import json
import os
import pathlib
import subprocess
import sys
import tempfile
import time
import unittest
import urllib.error
import urllib.request

ROOT = pathlib.Path(__file__).resolve().parents[1]
CLIP = ROOT / "fixture" / "clip.mp4"
MANIFEST = json.loads((ROOT / "fixture" / "clip_manifest.json").read_text())


def load_fixture_module():
    spec = importlib.util.spec_from_file_location(
        "nova_smoke_fixture", ROOT / "fixture" / "jellyfin_loopback.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


class FixtureCase(unittest.TestCase):
    """每个用例一套新的夹具（线程内状态 + 独立临时目录）。"""

    @classmethod
    def setUpClass(cls) -> None:
        cls.module = load_fixture_module()

    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory(prefix="nova-smoke-fixture-test-")
        self.dir = pathlib.Path(self.tmp.name) / "state"
        self.password = "unit-test-password"
        self.fixture = self.module.Fixture(CLIP, state_dir=self.dir,
                                           password=self.password)
        self.state = self.fixture.state
        self.base = self.fixture.start()

    def tearDown(self) -> None:
        self.fixture.stop()
        self.tmp.cleanup()

    def get(self, path: str, *, token: str | None = None,
            headers: dict | None = None, full: bool = True):
        request = urllib.request.Request(self.base + path)
        if token is not None:
            request.add_header(
                "Authorization",
                f'MediaBrowser Client="Nova", Device="test", DeviceId="d", '
                f'Version="0.1.0", Token="{token}"')
        for key, value in (headers or {}).items():
            request.add_header(key, value)
        try:
            with urllib.request.urlopen(request, timeout=10) as response:
                body = response.read() if full else b""
                return response.status, dict(response.headers), body
        except urllib.error.HTTPError as error:
            return error.code, dict(error.headers), error.read()

    def post(self, path: str, payload: dict, *, token: str | None = None):
        data = json.dumps(payload).encode()
        request = urllib.request.Request(self.base + path, data=data,
                                         method="POST")
        request.add_header("Content-Type", "application/json")
        if token is not None:
            request.add_header("X-Emby-Token", token)
        try:
            with urllib.request.urlopen(request, timeout=10) as response:
                return response.status, response.read()
        except urllib.error.HTTPError as error:
            return error.code, error.read()

    # ---- 公开信息 ----
    def test_public_info_needs_no_token(self) -> None:
        status, _, body = self.get("/System/Info/Public")
        payload = json.loads(body)
        self.assertEqual(status, 200)
        self.assertEqual(payload["ProductName"], "Jellyfin Server")
        self.assertTrue(payload["Version"])
        self.assertTrue(payload["StartupWizardCompleted"])

    def wait_for_stream_log(self) -> dict:
        """拉流是在响应写完之后才记日志的：轮询到那一行再断言，别赌线程时序。"""
        deadline = time.monotonic() + 5
        log = self.dir / "requests.jsonl"
        while time.monotonic() < deadline:
            # 文件本身也是第一条请求写完后才创建的（macOS runner 上实测撞上过）。
            if not log.exists():
                time.sleep(0.01)
                continue
            records = [json.loads(line) for line in log.read_text().splitlines()
                       if line.strip()]
            streams = [item for item in records if item.get("route") == "stream"]
            if streams:
                return streams[-1]
            time.sleep(0.01)
        self.fail("stream 请求始终没有写进 requests.jsonl")

    # ---- 认证 ----
    def test_views_require_a_token_and_count_rejections(self) -> None:
        status, _, _ = self.get("/Users/smoke-user-0001/Views")
        self.assertEqual(status, 401)
        self.assertGreaterEqual(self.state.token_rejections, 1)

        status, _, body = self.get("/Users/smoke-user-0001/Views",
                                   token=self.state.token)
        self.assertEqual(status, 200)
        self.assertEqual(json.loads(body)["Items"][0]["Id"], "smoke-lib-movies")

    def test_authenticate_rejects_wrong_password_and_returns_the_token(self) -> None:
        status, _ = self.post("/Users/AuthenticateByName",
                              {"Username": "smoke-user", "Pw": "wrong"})
        self.assertEqual(status, 401)

        status, body = self.post("/Users/AuthenticateByName",
                                 {"Username": "smoke-user", "Pw": self.password})
        self.assertEqual(status, 200)
        payload = json.loads(body)
        self.assertEqual(payload["AccessToken"], self.state.token)
        self.assertEqual(payload["User"]["Name"], "smoke-user")
        self.assertEqual(self.state.auth_successes, 1)
        self.assertEqual(self.state.auth_failures, 1)

    def test_failed_login_records_shape_only_diagnostics(self) -> None:
        """401 之后只留“形状”：用户名是否一致、长度差、首个不一致下标。"""
        wrong = self.password[:-1] + "X" * 1  # 同长度、最后一个字符不同
        status, _ = self.post("/Users/AuthenticateByName",
                              {"Username": "smoke-user", "Pw": wrong})
        self.assertEqual(status, 401)
        diagnostic = self.state.summary()["auth"]["diagnostic"]
        self.assertTrue(diagnostic["user_match"])
        self.assertTrue(diagnostic["pw_length_match"])
        self.assertEqual(diagnostic["pw_length_delta"], 0)
        self.assertEqual(diagnostic["pw_first_mismatch"], len(self.password) - 1)
        # 诊断里不能出现密码本身，也不能出现收到的密码。
        text = json.dumps(diagnostic)
        self.assertNotIn(self.password, text)
        self.assertNotIn(wrong, text)

    def test_diagnostic_reports_a_short_password_and_a_wrong_username(self) -> None:
        status, _ = self.post("/Users/AuthenticateByName",
                              {"Username": "not-the-user",
                               "Pw": self.password[:-3]})
        self.assertEqual(status, 401)
        diagnostic = self.state.summary()["auth"]["diagnostic"]
        self.assertFalse(diagnostic["user_match"])
        self.assertFalse(diagnostic["pw_length_match"])
        self.assertEqual(diagnostic["pw_length_delta"], -3)
        # 前缀一致、只是少了一截 => 下标落在较短的一侧。
        self.assertEqual(diagnostic["pw_first_mismatch"], len(self.password) - 3)

    def test_diagnostic_handles_missing_or_non_string_password(self) -> None:
        status, _ = self.post("/Users/AuthenticateByName",
                              {"Username": "smoke-user"})
        self.assertEqual(status, 401)
        diagnostic = self.state.summary()["auth"]["diagnostic"]
        self.assertIsNone(diagnostic["pw_length_delta"])
        self.assertIsNone(diagnostic["pw_first_mismatch"])
        self.assertFalse(diagnostic["pw_length_match"])

    def test_api_key_query_authenticates_the_stream(self) -> None:
        status, headers, body = self.get(
            f"/Videos/smoke-item-0001/stream?Static=true&MediaSourceId=src"
            f"&api_key={self.state.token}")
        self.assertEqual(status, 200)
        self.assertEqual(hashlib.sha256(body).hexdigest(), MANIFEST["sha256"])
        self.assertEqual(headers.get("Accept-Ranges"), "bytes")
        self.assertEqual(headers.get("Content-Type"), "video/mp4")
        self.assertEqual(self.state.stream_auth_query, 1)
        self.assertEqual(self.state.stream_auth_header, 0)

    def test_authorization_header_authenticates_the_stream(self) -> None:
        # 产品当前的做法：直链里的 api_key 被摘掉，令牌走认证头（不进 mpv 日志）。
        status, _, _ = self.get(
            "/Videos/smoke-item-0001/stream?Static=true&MediaSourceId=src",
            token=self.state.token)
        self.assertEqual(status, 200)
        self.assertEqual(self.state.stream_auth_header, 1)
        self.assertEqual(self.state.stream_auth_query, 0)
        stream = self.wait_for_stream_log()
        self.assertEqual(stream["auth_source"], "header")
        self.assertEqual(stream["query_keys"], ["MediaSourceId", "Static"])

    # ---- 拉流 ----
    def test_full_stream_is_the_exact_committed_clip(self) -> None:
        status, _, body = self.get(
            f"/Videos/smoke-item-0001/stream?api_key={self.state.token}")
        self.assertEqual(status, 200)
        self.assertEqual(body, CLIP.read_bytes())
        self.assertEqual(self.state.coverage_ratio(), 1.0)

    def test_range_requests_return_exact_slices(self) -> None:
        clip = CLIP.read_bytes()
        token = self.state.token
        status, headers, body = self.get(
            f"/Videos/smoke-item-0001/stream?api_key={token}",
            headers={"Range": "bytes=100-199"})
        self.assertEqual(status, 206)
        self.assertEqual(body, clip[100:200])
        self.assertEqual(headers.get("Content-Range"),
                         f"bytes 100-199/{len(clip)}")
        # 后缀 Range（mpv 探测文件尾时会用）
        status, headers, body = self.get(
            f"/Videos/smoke-item-0001/stream?api_key={token}",
            headers={"Range": "bytes=-64"})
        self.assertEqual(status, 206)
        self.assertEqual(body, clip[-64:])
        # 越界 → 416，而不是默默给 0 字节
        status, headers, _ = self.get(
            f"/Videos/smoke-item-0001/stream?api_key={token}",
            headers={"Range": f"bytes={len(clip) + 10}-"})
        self.assertEqual(status, 416)
        self.assertEqual(headers.get("Content-Range"), f"bytes */{len(clip)}")

    def test_stream_without_a_token_is_rejected(self) -> None:
        status, _, _ = self.get("/Videos/smoke-item-0001/stream")
        self.assertEqual(status, 401)
        self.assertEqual(self.state.stream_bytes_served, 0)

    # ---- 目录 / 播放信息 ----
    def test_catalog_endpoints_shape(self) -> None:
        token = self.state.token
        status, _, body = self.get("/Users/smoke-user-0001/Items", token=token)
        self.assertEqual(status, 200)
        items = json.loads(body)["Items"]
        self.assertEqual(items[0]["Id"], "smoke-item-0001")
        self.assertEqual(items[0]["Type"], "Movie")

        status, _, body = self.get("/Users/smoke-user-0001/Items/Resume",
                                   token=token)
        self.assertEqual(status, 200)
        self.assertEqual(json.loads(body)["Items"], [])

        # 详情端点：Nova 的 provider 在 PlaybackInfo 之外还会走
        # `/Users/{uid}/Items/{itemId}`（4 段路径），它漏实现时播放会直接失败。
        status, _, body = self.get(
            "/Users/smoke-user-0001/Items/smoke-item-0001", token=token)
        self.assertEqual(status, 200)
        self.assertEqual(json.loads(body)["Id"], "smoke-item-0001")
        self.assertEqual(self.state.entry_lookups, 1)

        status, _, body = self.get(
            "/Items/smoke-item-0001/PlaybackInfo?UserId=smoke-user-0001",
            token=token)
        self.assertEqual(status, 200)
        payload = json.loads(body)
        self.assertTrue(payload["PlaySessionId"].startswith("smoke-play-"))
        source = payload["MediaSources"][0]
        self.assertEqual(source["Id"], "smoke-source-0001")
        self.assertEqual(source["RunTimeTicks"], 100_000_000)
        self.assertEqual(source["Size"], len(CLIP.read_bytes()))
        kinds = [stream["Type"] for stream in source["MediaStreams"]]
        self.assertEqual(kinds, ["Video", "Audio"])
        self.assertEqual(source["MediaStreams"][0]["Width"], MANIFEST["width"])

    def test_unknown_routes_are_404_and_recorded(self) -> None:
        status, _, _ = self.get("/Nope/Here")
        self.assertEqual(status, 404)
        self.assertIn("/Nope/Here", self.state.unknown_routes)

    # ---- 会话上报 ----
    def test_session_reports_are_recorded_with_positions(self) -> None:
        token = self.state.token
        status, _ = self.post("/Sessions/Playing", {
            "ItemId": "smoke-item-0001", "MediaSourceId": "smoke-source-0001",
            "PlaySessionId": "ps-1", "PositionTicks": 12_000_000,
            "IsPaused": False}, token=token)
        self.assertEqual(status, 204)
        status, _ = self.post("/Sessions/Playing/Progress", {
            "ItemId": "smoke-item-0001", "MediaSourceId": "smoke-source-0001",
            "PlaySessionId": "ps-1", "PositionTicks": 45_000_000,
            "IsPaused": False}, token=token)
        self.assertEqual(status, 204)
        status, _ = self.post("/Sessions/Playing/Stopped", {
            "ItemId": "smoke-item-0001", "MediaSourceId": "smoke-source-0001",
            "PlaySessionId": "ps-1", "PositionTicks": 60_000_000,
            "IsPaused": True}, token=token)
        self.assertEqual(status, 204)
        summary = self.state.summary()
        self.assertEqual(summary["sessions"]["started"][0]["position_ms"], 1200)
        self.assertEqual(summary["sessions"]["progress"][0]["position_ms"], 4500)
        self.assertEqual(summary["sessions"]["stopped"][0]["position_ms"], 6000)
        self.assertTrue(summary["sessions"]["started"][0][
            "play_session_present"])

    def test_session_report_without_token_is_rejected(self) -> None:
        status, _ = self.post("/Sessions/Playing",
                              {"ItemId": "smoke-item-0001"})
        self.assertEqual(status, 401)
        self.assertEqual(self.state.session_started, [])

    # ---- 日志与 summary 的脱敏 ----
    def test_request_log_has_no_query_string_or_credentials(self) -> None:
        token = self.state.token
        self.get(f"/Videos/smoke-item-0001/stream?api_key={token}&Static=true")
        self.wait_for_stream_log()
        self.post("/Users/AuthenticateByName",
                  {"Username": "smoke-user", "Pw": self.password})
        text = (self.dir / "requests.jsonl").read_text()
        self.assertNotIn(token, text)
        self.assertNotIn(self.password, text)
        self.assertNotIn("api_key=", text)
        self.assertNotIn("smoke-user", text)  # 用户名也不进日志
        # 只记参数名
        for line in text.splitlines():
            record = json.loads(line)
            self.assertNotIn("?", json.dumps(record))
            self.assertIn(record["route"], {
                "stream", "authenticate", "system_public"})

    def test_summary_contains_counts_but_no_credentials(self) -> None:
        token = self.state.token
        self.get(f"/Videos/smoke-item-0001/stream?api_key={token}")
        self.post("/Users/AuthenticateByName",
                  {"Username": "smoke-user", "Pw": self.password})
        summary = self.state.summary()
        text = json.dumps(summary)
        self.assertNotIn(token, text)
        self.assertNotIn(self.password, text)
        self.assertNotIn("api_key=", text)
        self.assertEqual(summary["clip"]["sha256"], MANIFEST["sha256"])
        self.assertEqual(summary["auth"]["successes"], 1)


class FixtureSecretHandlingCase(unittest.TestCase):
    """凭据生命周期：只在内存，不落盘、不进 argv / 环境变量 / stdout。"""

    @classmethod
    def setUpClass(cls) -> None:
        cls.module = load_fixture_module()

    def test_library_mode_without_state_dir_writes_nothing(self) -> None:
        fixture = self.module.Fixture(CLIP)
        self.assertIsNone(fixture.state.log_path)
        self.assertIsNone(fixture.state.summary_path)
        self.assertTrue(fixture.token)
        self.assertTrue(fixture.password)
        fixture.start()
        fixture.stop()
        # 没有 state_dir 就既没有请求日志也没有 summary；凭据只活在内存里。
        self.assertIsNone(fixture.state.log_path)
        self.assertIsNone(fixture.state.summary_path)

    def test_state_dir_never_contains_token_password_or_auth_url(self) -> None:
        with tempfile.TemporaryDirectory(prefix="nova-smoke-state-") as tmp:
            state_dir = pathlib.Path(tmp) / "state"
            fixture = self.module.Fixture(CLIP, state_dir=state_dir)
            base = fixture.start()
            try:
                request = urllib.request.Request(
                    f"{base}/Videos/smoke-item-0001/stream?api_key={fixture.token}")
                with urllib.request.urlopen(request, timeout=10) as response:
                    response.read()
            finally:
                fixture.stop()
            names = {path.name for path in state_dir.iterdir()}
            self.assertNotIn("token", names)
            self.assertNotIn("password", names)
            for path in state_dir.rglob("*"):
                if not path.is_file():
                    continue
                text = path.read_text(encoding="utf-8", errors="replace")
                self.assertNotIn(fixture.token, text, path.name)
                self.assertNotIn(fixture.password, text, path.name)
                self.assertNotIn("api_key=", text, path.name)
                self.assertNotIn("http://", text, path.name)
            summary = json.loads((state_dir / "fixture_summary.json").read_text())
            self.assertEqual(summary["clip"]["coverage"], 1.0)

    def test_token_is_per_instance_and_never_reused(self) -> None:
        first = self.module.Fixture(CLIP)
        second = self.module.Fixture(CLIP)
        self.assertNotEqual(first.token, second.token)
        self.assertNotEqual(first.password, second.password)

    def test_manual_mode_does_not_accept_password_on_the_command_line(self) -> None:
        with self.assertRaises(SystemExit) as caught:
            self.module.parse_args(["--clip", str(CLIP), "--password", "secret"])
        self.assertNotEqual(caught.exception.code, 0)

    def test_manual_mode_refuses_environment_and_pipes_for_password(self) -> None:
        env = dict(os.environ)
        env["NOVA_SMOKE_FIXTURE_PASSWORD"] = "from-environment"
        proc = subprocess.run(
            [sys.executable, str(ROOT / "fixture" / "jellyfin_loopback.py"),
             "--clip", str(CLIP)],
            stdin=subprocess.DEVNULL, capture_output=True, text=True,
            env=env, timeout=30)
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("终端", proc.stderr)
        self.assertNotIn("from-environment", proc.stdout + proc.stderr)
        self.assertNotIn("password", proc.stdout.lower())


if __name__ == "__main__":
    unittest.main()
