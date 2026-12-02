#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""Nova 调试通道的最小客户端（行分隔 JSON，一行一问一答）。

只用标准库：CI 机器上没有 socat 也照样能跑。每次命令新建一条连接
（调试通道就是这样设计的：每条连接读一行、执行、回一行），超时可配。
"""

from __future__ import annotations

import json
import socket
import time


class DebugError(RuntimeError):
    """连不上 / 回包不是 JSON。"""


class DebugClient:
    def __init__(self, path: str) -> None:
        self.path = path

    def call(self, payload: dict, timeout: float = 15.0) -> dict:
        data = (json.dumps(payload, ensure_ascii=False) + "\n").encode("utf-8")
        try:
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
                sock.settimeout(timeout)
                sock.connect(self.path)
                sock.sendall(data)
                buffer = bytearray()
                while b"\n" not in buffer:
                    chunk = sock.recv(65536)
                    if not chunk:
                        break
                    buffer.extend(chunk)
        except OSError as error:
            raise DebugError(f"调试通道不可用：{error}") from error
        line = bytes(buffer).split(b"\n", 1)[0].strip()
        if not line:
            raise DebugError("调试通道没有回包")
        try:
            reply = json.loads(line.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as error:
            raise DebugError(f"回包不是 JSON：{error}") from error
        if not isinstance(reply, dict):
            raise DebugError("回包不是 JSON 对象")
        return reply

    def must(self, payload: dict, timeout: float = 15.0) -> dict:
        """`ok` 不为真就抛错（带上通道自己的错误文案，已由 Nova 脱敏）。"""
        reply = self.call(payload, timeout)
        if not reply.get("ok"):
            raise DebugError(f"命令 {payload.get('cmd')} 失败：{reply.get('error')}")
        return reply


def wait_for(probe, timeout: float, interval: float = 0.25, label: str = "条件"):
    """轮询直到 `probe()` 返回真值；超时抛错（不静默当作通过）。"""
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        value = probe()
        if value:
            return value
        last = value
        time.sleep(interval)
    raise TimeoutError(f"{label} 在 {timeout:.0f}s 内没有满足（最后结果：{last!r}）")
