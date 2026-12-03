#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""最小私有 Jellyfin loopback fixture（只用标准库）。

用途：给已打包的 Nova 一个**只在本机回环**、**完全临时**的媒体服务器，让最终
包的 Nova 自己完成「登录 → 库 → 条目 → PlaybackInfo → 拉流 → 上报会话」的
真实代码路径。它不是 Jellyfin 的替代品，只实现 Nova 客户端实际会打的那几个端点。

硬约束（与 README「隔离」一节同源）：

- 只监听 `127.0.0.1`，端口默认由内核分配（`--port 0`）；
- 令牌与密码只存在于进程内存：**不写盘、不进 argv、不进环境变量、不打印、
  不进日志**；自动化路径里 driver 与本模块同进程（`Fixture` 线程内运行），
  连进程间传递都不需要；
- 请求日志（仅当调用方显式给 `--state-dir` 时）只记方法 / 端点名 / 状态 /
  字节数 / Range，**不记 query 串**（播放直链的 `api_key` 就在 query 里）；
- summary 只有计数、覆盖度、素材 sha256 与会话位置，没有 URL、用户名以外的身份
  信息，也没有任何凭据；认证失败时另加一组**形状诊断**（用户名是否一致、密码
  长度差、首个不一致下标），它们都不包含字符本身；
- 手动模式（`python3 jellyfin_loopback.py --clip …`）只用 `getpass` 从终端读密码，
  不回显、不接受 argv / 环境变量；需要终端，否则直接拒绝。

端点（Nova 0.1.0 客户端实际用到的）：

    GET  /System/Info/Public
    POST /Users/AuthenticateByName            （401 = 用户名/密码不对）
    GET  /Users/Me
    GET  /Users/{uid}/Views
    GET  /Users/{uid}/Items                   （ParentId / IncludeItemTypes / Recursive …）
    GET  /Users/{uid}/Items/Resume
    GET  /Users/{uid}/Items/{itemId}
    GET  /Items/{id}/PlaybackInfo
    GET  /Videos/{id}/stream                   （支持 Range；认证：api_key 查询或认证头）
    POST /Sessions/Playing | /Progress | /Stopped
    GET  /Shows/NextUp                        （空列表）
    GET  /Items/{id}/Images/{kind}            （404：库里没有图，Nova 走占位兜底）

认证方式与 Jellyfin 一致：`Authorization: MediaBrowser …, Token="…"`，
兼容 `X-Emby-Token` / `api_key` 查询参数。令牌错了就是 401 —— 证据里要有
「缺令牌被拒」的计数，否则「放行一切」的假服务器也能让冒烟通过。
"""

from __future__ import annotations

import argparse
import getpass
import hashlib
import json
import os
import pathlib
import secrets
import signal
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlsplit

USER_ID = "smoke-user-0001"
USER_NAME = "smoke-user"
SERVER_ID = "smoke-server-0001"
LIBRARY_ID = "smoke-lib-movies"
ITEM_ID = "smoke-item-0001"
SOURCE_ID = "smoke-source-0001"
PLAY_SESSION_PREFIX = "smoke-play-"
SERVER_NAME = "Nova Smoke Fixture"
SERVER_VERSION = "10.10.7"

# Range 覆盖统计用位图粒度：字节。素材只有二十几 KB，逐字节记也无所谓。
COVERAGE_CHUNK = 1

# 认证诊断只允许导出这些「形状」信息：长度差、首个不一致位置、长度是否一致。
# 绝不导出收到 / 期望的密码本身，也不导出字符类别序列（那等于把字符集结构
# 写进公开报告）；用户名的逐字符比对只留布尔结论。
AUTH_DIAGNOSTIC_KEYS = ("user_match", "pw_length_delta", "pw_first_mismatch",
                        "pw_length_match")


def _password_diagnostic(expect: str, got: str | None) -> dict:
    """收到 vs 期望的密码差异，**只**用长度差与首个不一致下标描述。

    - `pw_length_delta`：`len(收到) - len(期望)`；收不到密码时为 `None`；
    - `pw_first_mismatch`：首个不一致字符的**下标**；完全一致为 `None`；
    - `pw_length_match`：两侧长度是否一致。

    这三个值都不足以还原密码：长度差不含字符信息，下标只在「已知期望密码」时
    才有意义，而期望密码只在夹具内存里。
    """
    if not isinstance(got, str):
        return {"pw_length_delta": None, "pw_first_mismatch": None,
                "pw_length_match": False}
    delta = len(got) - len(expect)
    first = None
    for index in range(min(len(got), len(expect))):
        if got[index] != expect[index]:
            first = index
            break
    if first is None and delta != 0:
        # 前缀完全一致、只是多 / 少了一截（例如尾部字符丢了）。
        first = min(len(got), len(expect))
    return {"pw_length_delta": delta, "pw_first_mismatch": first,
            "pw_length_match": delta == 0}


def ms_now() -> int:
    return int(time.time() * 1000)


class FixtureState:
    """进程内可变状态：只在这个 fixture 里，不落盘（summary 除外）。"""

    def __init__(self, clip_path: pathlib.Path, state_dir: pathlib.Path | None,
                 user: str, password: str) -> None:
        self.clip = clip_path.read_bytes()
        self.clip_sha256 = hashlib.sha256(self.clip).hexdigest()
        self.clip_bytes = len(self.clip)
        # 素材 10 秒；码率按实际字节算，PlaybackInfo 里的 Bitrate 才不会是假的。
        self.bitrate = int(len(self.clip) * 8 / 10)
        self.state_dir = state_dir
        self.user = user
        self.password = password
        # 只存在内存里；不提供任何「导出/落盘」接口。
        self.token = secrets.token_hex(24)
        self.lock = threading.Lock()
        self.started_at = ms_now()
        # 证据计数
        self.requests: dict[str, int] = {}
        self.stream_requests = 0
        self.stream_range_requests = 0
        self.stream_bytes_served = 0
        self.stream_auth_header = 0
        self.stream_auth_query = 0
        self.coverage = bytearray(len(self.clip))
        self.coverage_chunks = (len(self.clip) + COVERAGE_CHUNK - 1) // COVERAGE_CHUNK
        self.auth_attempts = 0
        self.auth_successes = 0
        self.auth_failures = 0
        self.token_rejections = 0
        # 认证诊断：只留最近一次尝试的**形状**（见 `_password_diagnostic`）。
        self.auth_diagnostic: dict = {"user_match": None,
                                      "pw_length_delta": None,
                                      "pw_first_mismatch": None,
                                      "pw_length_match": None}
        self.session_started: list[dict] = []
        self.session_progress: list[dict] = []
        self.session_stopped: list[dict] = []
        self.entry_lookups = 0
        self.unknown_routes: list[str] = []
        # 自动化路径不给 state_dir：请求只计数、不落盘（连日志文件都没有）。
        self.log_path = state_dir / "requests.jsonl" if state_dir else None
        self.summary_path = state_dir / "fixture_summary.json" if state_dir else None
        self._log_lock = threading.Lock()
        self._closed = False

    # ---- 素材 ----
    def clip_range(self, start: int, end_inclusive: int) -> bytes:
        start = max(0, min(start, len(self.clip) - 1))
        end_inclusive = max(start, min(end_inclusive, len(self.clip) - 1))
        return self.clip[start:end_inclusive + 1]

    def mark_coverage(self, start: int, end_inclusive: int) -> None:
        lo = start // COVERAGE_CHUNK
        hi = end_inclusive // COVERAGE_CHUNK
        for index in range(lo, min(hi, self.coverage_chunks - 1) + 1):
            self.coverage[index] = 1

    def coverage_ratio(self) -> float:
        if not self.coverage_chunks:
            return 1.0
        return sum(self.coverage) / self.coverage_chunks

    # ---- 日志（绝不记 query 串）----
    def log(self, method: str, route: str, status: int, *, bytes_sent: int = 0,
            range_header: str | None = None, authorized: bool | None = None,
            query_keys: tuple[str, ...] = (),
            auth_source: str | None = None) -> None:
        record = {
            "t_ms": ms_now() - self.started_at,
            "method": method,
            "route": route,
            "status": status,
            "bytes": bytes_sent,
        }
        if range_header:
            record["range"] = range_header
        if authorized is not None:
            record["authorized"] = authorized
        if query_keys:
            # 只记参数**名字**：值里可能有 api_key，键名本身没有凭据。
            record["query_keys"] = sorted(query_keys)
        if auth_source:
            record["auth_source"] = auth_source
        if self.log_path is None:
            return
        line = json.dumps(record, ensure_ascii=True) + "\n"
        with self._log_lock:
            with open(self.log_path, "a", encoding="utf-8") as handle:
                handle.write(line)

    def bump(self, route: str) -> None:
        self.requests[route] = self.requests.get(route, 0) + 1

    def summary(self) -> dict:
        with self.lock:
            healthy = self.coverage_ratio()
            return {
                "schema": "nova-native-smoke/fixture-summary/1",
                "clip": {
                    "sha256": self.clip_sha256,
                    "bytes": len(self.clip),
                    "served_bytes": self.stream_bytes_served,
                    "coverage": round(healthy, 6),
                    "requests": self.stream_requests,
                    "range_requests": self.stream_range_requests,
                    "auth_header_requests": self.stream_auth_header,
                    "auth_query_requests": self.stream_auth_query,
                },
                "auth": {
                    "attempts": self.auth_attempts,
                    "successes": self.auth_successes,
                    "failures": self.auth_failures,
                    "token_rejections": self.token_rejections,
                    "user": self.user,
                    "diagnostic": {key: self.auth_diagnostic.get(key)
                                   for key in AUTH_DIAGNOSTIC_KEYS},
                },
                "sessions": {
                    "started": list(self.session_started),
                    "progress": list(self.session_progress),
                    "stopped": list(self.session_stopped),
                },
                "catalog": {
                    "libraries": 1,
                    "entries": 1,
                    "entry_lookups": self.entry_lookups,
                },
                "requests": dict(sorted(self.requests.items())),
                "unknown_routes": sorted(set(self.unknown_routes)),
                "item": {"id": ITEM_ID, "source": SOURCE_ID,
                         "library": LIBRARY_ID, "user": USER_ID},
            }

    def write_summary(self) -> None:
        with self.lock:
            if self._closed:
                return
            self._closed = True
        if self.summary_path is None:
            return
        payload = self.summary()
        tmp = self.summary_path.with_suffix(".tmp")
        tmp.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n",
                       encoding="utf-8")
        os.replace(tmp, self.summary_path)


def library_json() -> dict:
    return {
        "Items": [{
            "Name": "电影",
            "ServerId": SERVER_ID,
            "Id": LIBRARY_ID,
            "IsFolder": True,
            "Type": "CollectionFolder",
            "CollectionType": "movies",
            "DateCreated": "2026-01-01T00:00:00.0000000Z",
        }],
        "TotalRecordCount": 1,
        "StartIndex": 0,
    }


def item_json(state: "FixtureState", runtime_ticks: int = 100_000_000) -> dict:
    return {
        "Name": "色块校验片",
        "ServerId": SERVER_ID,
        "Id": ITEM_ID,
        "IsFolder": False,
        "Type": "Movie",
        "MediaType": "Video",
        "ParentId": LIBRARY_ID,
        "RunTimeTicks": runtime_ticks,
        "ProductionYear": 2026,
        "SortName": "Color Blocks",
        "Overview": "Nova 原生冒烟夹具：四象限按 2 秒相位轮转的合成素材。",
        "Container": "mp4",
        "UserData": {
            "PlaybackPositionTicks": 0,
            "PlayCount": 0,
            "IsFavorite": False,
            "Played": False,
        },
        "MediaSources": [source_json(state, runtime_ticks)],
    }


def source_json(state: "FixtureState", runtime_ticks: int) -> dict:
    return {
        "Protocol": "File",
        "Id": SOURCE_ID,
        "Path": "/fixture/clip.mp4",
        "Type": "Default",
        "Container": "mp4",
        "Size": state.clip_bytes,
        "Name": "clip.mp4",
        "IsRemote": False,
        "RunTimeTicks": runtime_ticks,
        "Bitrate": state.bitrate,
        "SupportsDirectPlay": True,
        "SupportsDirectStream": True,
        "SupportsTranscoding": False,
        "MediaStreams": [
            {"Type": "Video", "Index": 0, "Codec": "h264",
             "Width": 640, "Height": 360, "RealFrameRate": 30.0,
             "IsDefault": True, "IsInterlaced": False, "BitRate": state.bitrate},
            {"Type": "Audio", "Index": 1, "Codec": "aac", "Language": "und",
             "Channels": 2, "SampleRate": 48000, "BitRate": 32000,
             "IsDefault": True},
        ],
    }


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "NovaSmokeFixture/1"
    sys_version = ""

    # 父类会把每条请求打成一行日志（含完整路径 → 可能带 api_key），全部关掉。
    def log_message(self, *args, **kwargs) -> None:  # noqa: D102 - 有意静默
        return

    # ---- 小工具 ----
    @property
    def state(self) -> FixtureState:
        return self.server.state  # type: ignore[attr-defined]

    def _path(self) -> tuple[str, dict[str, list[str]]]:
        split = urlsplit(self.path)
        return split.path.rstrip("/") or "/", parse_qs(split.query, keep_blank_values=True)

    def _token(self, query: dict[str, list[str]]) -> tuple[str | None, str]:
        """取令牌，并标明来自哪里：`header`（产品当前做法）/ `query` / `none`。"""
        header = self.headers.get("Authorization", "")
        marker = 'Token="'
        if marker in header:
            rest = header.split(marker, 1)[1]
            value = rest.split('"', 1)[0]
            if value:
                return value, "header"
        for name in ("X-Emby-Token", "X-MediaBrowser-Token"):
            value = self.headers.get(name)
            if value:
                return value.strip(), "header"
        for name in ("api_key", "ApiKey", "Token"):
            values = query.get(name)
            if values and values[0]:
                return values[0], "query"
        return None, "none"

    def _authorized(self, query: dict[str, list[str]], *, route: str) -> bool:
        token, source = self._token(query)
        if token == self.state.token:
            self._auth_source = source
            return True
        with self.state.lock:
            self.state.token_rejections += 1
        self.state.log(self.command, route, 401, authorized=False)
        self._json(401, {"error": "Unauthorized"})
        return False

    def _json(self, status: int, payload: dict) -> None:
        body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _body_json(self) -> dict:
        try:
            length = int(self.headers.get("Content-Length") or 0)
        except ValueError:
            return {}
        if length <= 0 or length > 64 * 1024:
            return {}
        raw = self.rfile.read(length)
        try:
            parsed = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            return {}
        return parsed if isinstance(parsed, dict) else {}

    def _ticks_to_ms(self, ticks) -> int | None:
        try:
            value = int(ticks)
        except (TypeError, ValueError):
            return None
        return max(0, value // 10_000)

    def _session_event(self, kind: str) -> None:
        body = self._body_json()
        event = {
            "item_id": str(body.get("ItemId") or ""),
            "source_id": str(body.get("MediaSourceId") or ""),
            "position_ms": self._ticks_to_ms(body.get("PositionTicks")),
            "paused": bool(body.get("IsPaused")),
            "play_session_present": bool(body.get("PlaySessionId")),
        }
        with self.state.lock:
            getattr(self.state, f"session_{kind}").append(event)
        self.state.bump(f"sessions_{kind}")
        self.state.log(self.command, f"sessions_{kind}", 204,
                       query_keys=())
        self.send_response(204)
        self.send_header("Content-Length", "0")
        self.end_headers()

    # ---- 路由 ----
    def do_GET(self) -> None:  # noqa: N802 - BaseHTTPRequestHandler 约定
        path, query = self._path()
        parts = [part for part in path.split("/") if part]
        query_keys = tuple(query.keys())

        if path == "/System/Info/Public":
            self.state.bump("system_public")
            self.state.log("GET", "system_public", 200, query_keys=query_keys)
            return self._json(200, {
                "Id": SERVER_ID,
                "ServerName": SERVER_NAME,
                "Version": SERVER_VERSION,
                "ProductName": "Jellyfin Server",
                "OperatingSystem": os.name,
                "StartupWizardCompleted": True,
            })

        if parts[:2] == ["Users", "Me"]:
            if not self._authorized(query, route="users_me"):
                return
            self.state.bump("users_me")
            self.state.log("GET", "users_me", 200, authorized=True,
                           query_keys=query_keys)
            return self._json(200, {"Id": USER_ID, "Name": self.state.user,
                                    "ServerId": SERVER_ID})

        if len(parts) >= 3 and parts[0] == "Users" and parts[2] == "Views":
            if not self._authorized(query, route="views"):
                return
            self.state.bump("views")
            self.state.log("GET", "views", 200, authorized=True,
                           query_keys=query_keys)
            return self._json(200, library_json())

        if len(parts) >= 3 and parts[0] == "Users" and parts[2] == "Items":
            if len(parts) == 3:
                if not self._authorized(query, route="items"):
                    return
                self.state.bump("items")
                self.state.log("GET", "items", 200, authorized=True,
                               query_keys=query_keys)
                parent = (query.get("ParentId") or [""])[0]
                if parent and parent != LIBRARY_ID:
                    return self._json(200, {"Items": [], "TotalRecordCount": 0,
                                            "StartIndex": 0})
                return self._json(200, {"Items": [item_json(self.state)],
                                        "TotalRecordCount": 1, "StartIndex": 0})
            if parts[3] == "Resume":
                if not self._authorized(query, route="resume"):
                    return
                self.state.bump("resume")
                self.state.log("GET", "resume", 200, authorized=True,
                               query_keys=query_keys)
                return self._json(200, {"Items": [], "TotalRecordCount": 0,
                                        "StartIndex": 0})
            # `/Users/{uid}/Items/{itemId}` 是 4 段（detail 在 parts[3]）。
            if len(parts) == 4:
                if not self._authorized(query, route="item_detail"):
                    return
                with self.state.lock:
                    self.state.entry_lookups += 1
                self.state.bump("item_detail")
                self.state.log("GET", "item_detail", 200, authorized=True,
                               query_keys=query_keys)
                if parts[3] != ITEM_ID:
                    return self._json(404, {"error": "Not Found"})
                return self._json(200, item_json(self.state))

        if len(parts) == 3 and parts[0] == "Items" and parts[2] == "PlaybackInfo":
            if not self._authorized(query, route="playback_info"):
                return
            self.state.bump("playback_info")
            self.state.log("GET", "playback_info", 200, authorized=True,
                           query_keys=query_keys)
            if parts[1] != ITEM_ID:
                return self._json(404, {"error": "Not Found"})
            payload = item_json(self.state)
            return self._json(200, {
                "PlaySessionId": PLAY_SESSION_PREFIX + secrets.token_hex(8),
                "MediaSources": payload["MediaSources"],
            })

        if len(parts) == 4 and parts[0] == "Items" and parts[2] == "Images":
            # 库里没有图：404 让 Nova 走占位兜底（不下载、不写图片缓存）。
            self.state.bump("images")
            self.state.log("GET", "images", 404, query_keys=query_keys)
            return self._json(404, {"error": "Not Found"})

        if len(parts) == 3 and parts[0] == "Videos" and parts[2] == "stream":
            return self._stream(parts[1], query, query_keys)

        if len(parts) == 2 and parts[0] == "Shows" and parts[1] == "NextUp":
            if not self._authorized(query, route="next_up"):
                return
            self.state.bump("next_up")
            self.state.log("GET", "next_up", 200, authorized=True,
                           query_keys=query_keys)
            return self._json(200, {"Items": [], "TotalRecordCount": 0,
                                    "StartIndex": 0})

        self.state.unknown_routes.append(path)
        self.state.log("GET", "unknown", 404, query_keys=query_keys)
        return self._json(404, {"error": "Not Found"})

    def do_POST(self) -> None:  # noqa: N802
        path, query = self._path()
        parts = [part for part in path.split("/") if part]
        query_keys = tuple(query.keys())

        if path == "/Users/AuthenticateByName":
            return self._authenticate(query_keys)
        if path == "/Sessions/Playing":
            if not self._authorized(query, route="session_started"):
                return
            return self._session_event("started")
        if path == "/Sessions/Playing/Progress":
            if not self._authorized(query, route="session_progress"):
                return
            return self._session_event("progress")
        if path == "/Sessions/Playing/Stopped":
            if not self._authorized(query, route="session_stopped"):
                return
            return self._session_event("stopped")

        self.state.unknown_routes.append(path)
        self.state.log("POST", "unknown", 404, query_keys=query_keys)
        return self._json(404, {"error": "Not Found"})

    def _authenticate(self, query_keys: tuple[str, ...]) -> None:
        body = self._body_json()
        name = str(body.get("Username") or "")
        password = body.get("Pw")
        if password is None:
            password = body.get("Password")
        with self.state.lock:
            self.state.auth_attempts += 1
        ok = name == self.state.user and isinstance(password, str) and \
            secrets.compare_digest(password, self.state.password)
        # 诊断只记形状：用户名是否一致（布尔）、密码长度差、首个不一致下标。
        # 不记收到的密码 / 用户名原文，也不记字符类别序列。
        diagnostic = _password_diagnostic(self.state.password, password)
        diagnostic["user_match"] = name == self.state.user
        with self.state.lock:
            self.state.auth_diagnostic = diagnostic
        # 无论成败都不记密码 / 用户名原文以外的东西；日志里只留计数。
        self.state.bump("authenticate")
        self.state.log("POST", "authenticate", 200 if ok else 401,
                       query_keys=query_keys)
        if not ok:
            with self.state.lock:
                self.state.auth_failures += 1
            return self._json(401, {"error": "Unauthorized"})
        with self.state.lock:
            self.state.auth_successes += 1
        return self._json(200, {
            "User": {"Name": self.state.user, "ServerId": SERVER_ID,
                     "Id": USER_ID,
                     "Policy": {"IsAdministrator": False, "IsHidden": False}},
            "SessionInfo": {"Id": secrets.token_hex(16), "UserId": USER_ID,
                            "UserName": self.state.user, "Client": "Nova",
                            "IsActive": True},
            "AccessToken": self.state.token,
            "ServerId": SERVER_ID,
        })

    def _stream(self, item_id: str, query: dict[str, list[str]],
                query_keys: tuple[str, ...]) -> None:
        state = self.state
        if item_id != ITEM_ID:
            state.log("GET", "stream", 404, query_keys=query_keys)
            return self._json(404, {"error": "Not Found"})
        if not self._authorized(query, route="stream"):
            return
        with state.lock:
            if getattr(self, "_auth_source", "none") == "query":
                state.stream_auth_query += 1
            else:
                state.stream_auth_header += 1
        total = len(state.clip)
        range_header = self.headers.get("Range")
        with state.lock:
            state.stream_requests += 1
            if range_header:
                state.stream_range_requests += 1
        start, end = 0, total - 1
        status = 200
        if range_header and range_header.startswith("bytes="):
            status = 206
            spec = range_header[len("bytes="):].split(",")[0].strip()
            try:
                if spec.startswith("-"):
                    length = int(spec[1:])
                    start = max(0, total - length)
                    end = total - 1
                else:
                    left, _, right = spec.partition("-")
                    start = int(left)
                    end = int(right) if right else total - 1
            except ValueError:
                self.send_response(416)
                self.send_header("Content-Range", f"bytes */{total}")
                self.send_header("Content-Length", "0")
                self.end_headers()
                state.log("GET", "stream", 416, range_header=range_header,
                          authorized=True, query_keys=query_keys)
                return
            if start < 0 or start >= total or end < start:
                self.send_response(416)
                self.send_header("Content-Range", f"bytes */{total}")
                self.send_header("Content-Length", "0")
                self.end_headers()
                state.log("GET", "stream", 416, range_header=range_header,
                          authorized=True, query_keys=query_keys)
                return
            end = min(end, total - 1)
        chunk = state.clip_range(start, end)
        self.send_response(status)
        self.send_header("Content-Type", "video/mp4")
        self.send_header("Accept-Ranges", "bytes")
        self.send_header("Content-Length", str(len(chunk)))
        if status == 206:
            self.send_header("Content-Range",
                             f"bytes {start}-{end}/{total}")
        self.end_headers()
        self.wfile.write(chunk)
        self.wfile.flush()
        with state.lock:
            state.stream_bytes_served += len(chunk)
            state.mark_coverage(start, end)
        # 认证来源（header / query）只记类别，不含令牌：证据要能说明产品走的是哪条路。
        state.log("GET", "stream", status, bytes_sent=len(chunk),
                  range_header=range_header, authorized=True,
                  query_keys=query_keys,
                  auth_source=getattr(self, "_auth_source", "none"))


class Server(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def __init__(self, address, state: FixtureState) -> None:
        super().__init__(address, Handler)
        self.state = state


class Fixture:
    """进程内夹具：自动化路径由 driver 在本线程启动，凭据不出内存。

    不写令牌文件、不读环境变量里的密码；`password` 由调用方在内存里传入，
    不传就随机生成。`state_dir=None` 时连请求日志 / summary 都不落盘。
    """

    def __init__(self, clip_path: pathlib.Path, *, state_dir: pathlib.Path | None = None,
                 user: str = USER_NAME, password: str | None = None) -> None:
        if state_dir is not None:
            state_dir = pathlib.Path(state_dir)
            state_dir.mkdir(parents=True, exist_ok=True)
        self.state = FixtureState(pathlib.Path(clip_path), state_dir, user,
                                  password or secrets.token_urlsafe(18))
        self.base_url = ""
        self._server: Server | None = None
        self._thread: threading.Thread | None = None

    # 只读访问器：调用方需要时在内存里拿，不存在任何写出通道。
    @property
    def password(self) -> str:
        return self.state.password

    @property
    def token(self) -> str:
        return self.state.token

    @property
    def user(self) -> str:
        return self.state.user

    def start(self) -> str:
        if self._server is not None:
            raise RuntimeError("夹具已经启动过")
        self._server = Server(("127.0.0.1", 0), self.state)
        host, port = self._server.server_address[:2]
        self.base_url = f"http://{host}:{port}"
        self._thread = threading.Thread(
            target=self._server.serve_forever,
            kwargs={"poll_interval": 0.05},
            daemon=True,
            name="nova-smoke-fixture",
        )
        self._thread.start()
        return self.base_url

    def summary(self) -> dict:
        return self.state.summary()

    def stop(self) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
            self._server = None
        if self._thread is not None:
            self._thread.join(timeout=5)
            self._thread = None
        self.state.write_summary()


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Nova 原生冒烟的私有 loopback Jellyfin 夹具（手动模式）")
    parser.add_argument("--clip", required=True, help="签入的 clip.mp4")
    parser.add_argument("--state-dir", default="",
                        help="可选：请求日志与 summary 的目录（不含任何凭据）")
    parser.add_argument("--user", default=USER_NAME)
    return parser.parse_args(argv)


def prompt_password() -> str:
    """密码只从终端读：不读 argv、不读环境变量、不回显、不写盘。"""
    if not sys.stdin.isatty():
        raise SystemExit("手动模式需要终端：密码只用 getpass 读入，"
                         "不从 argv / 环境变量 / 文件读取。")
    first = getpass.getpass("夹具密码（不回显、不写盘）: ")
    second = getpass.getpass("再输入一次: ")
    if first != second:
        raise SystemExit("两次输入的密码不一致。")
    if len(first) < 8:
        raise SystemExit("密码至少 8 个字符（只用于本次临时账户）。")
    return first


def main(argv: list[str]) -> int:
    """手动模式：给人工验收用；自动化请不要走这里，直接 `Fixture` 线程内启动。"""
    args = parse_args(argv)
    clip_path = pathlib.Path(args.clip)
    if not clip_path.is_file():
        print(f"素材不存在：{clip_path}", file=sys.stderr)
        return 2
    password = prompt_password()
    state_dir = pathlib.Path(args.state_dir) if args.state_dir else None
    fixture = Fixture(clip_path, state_dir=state_dir, user=args.user,
                      password=password)
    stop = threading.Event()

    def shutdown(_signum=None, _frame=None) -> None:
        stop.set()

    signal.signal(signal.SIGTERM, shutdown)
    signal.signal(signal.SIGINT, shutdown)

    base_url = fixture.start()
    # 只打印 base_url / 用户名：没有令牌、没有密码、没有带认证参数的媒体直链。
    print(json.dumps({"started": True, "base_url": base_url,
                      "user": fixture.user,
                      "state_dir": str(state_dir) if state_dir else ""},
                     ensure_ascii=False), flush=True)
    try:
        while not stop.is_set():
            stop.wait(0.5)
    finally:
        fixture.stop()
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
