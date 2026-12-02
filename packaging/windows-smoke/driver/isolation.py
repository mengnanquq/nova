#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""隔离 / 脱敏 / 泄漏扫描（纯标准库，可在任意平台单测）。

硬约束：

- 不继承调用者的 `NOVA_*`、代理、疑似凭据环境变量；
- 被测进程的 `HOME` / `USERPROFILE` / `LOCALAPPDATA` / `APPDATA` / `TEMP` /
  `NOVA_DATA_DIR` 全部落在本次临时根目录里；
- `NOVA_CREDENTIALS=memory`，不读写真实系统密钥环；
- 夹具密码 / 令牌只在内存；扫到落盘痕迹就整目录删除（没有保留选项），
  证据里只留相对文件名与命中标签，不留原值。
"""

from __future__ import annotations

import json
import os
import pathlib
import re
from urllib.parse import urlsplit

# 证据 / 日志里不该出现的标记（出现即判失败并脱敏输出）。
LEAK_MARKERS = (
    "api_key=",
    "ApiKey=",
    "AccessToken",
    'Token="',
    "X-Emby-Token",
    "X-MediaBrowser-Token",
    "X-Plex-Token",
    "Bearer ",
    "password=",
    "signature=",
)

_SENSITIVE_PATTERNS = (
    re.compile(r"(api_key=)[^&\s\"']+", re.IGNORECASE),
    re.compile(r"(ApiKey=)[^&\s\"']+"),
    re.compile(r'(Token=")[^"]+'),
    re.compile(r"(Bearer\s+)[A-Za-z0-9._~+/=-]+"),
    re.compile(r"(password=)[^&\s\"']+", re.IGNORECASE),
)

# 环境变量名里出现这些词的一律不传给子进程（宁可少传，也不把调用者的凭据带进去）。
_SECRET_ENV_NAME = re.compile(
    r"(?i)(password|passwd|token|secret|api[_-]?key|credential|private[_-]?key)")
# 这些是 Windows / 运行时必需变量，即使名字里带 token 也不动（目前没有，但显式豁免）。
_ENV_ALLOW = {
    "PATH", "PATHEXT", "SYSTEMROOT", "WINDIR", "SYSTEMDRIVE", "COMSPEC",
    "TEMP", "TMP", "NUMBER_OF_PROCESSORS", "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_IDENTIFIER", "OS", "USERNAME", "USERDOMAIN", "USERPROFILE",
    "HOMEDRIVE", "HOMEPATH", "LOCALAPPDATA", "APPDATA", "PROGRAMDATA",
    "PROGRAMFILES", "PROGRAMFILES(X86)", "COMMONPROGRAMFILES",
    "COMMONPROGRAMFILES(X86)", "SYSTEMROOT", "WINDIR",
}


def _looks_secret(name: str) -> bool:
    upper = name.upper()
    if upper in _ENV_ALLOW:
        return False
    if upper.startswith("NOVA_"):
        return True
    if upper in {"HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "FTP_PROXY",
                 "NO_PROXY", "http_proxy", "https_proxy", "all_proxy",
                 "ftp_proxy", "no_proxy"}:
        return True
    return bool(_SECRET_ENV_NAME.search(name))


def scrubbed_environment(base: dict[str, str] | None = None) -> dict[str, str]:
    """复制调用者环境，但去掉 `NOVA_*`、代理与疑似凭据变量。"""
    source = dict(os.environ if base is None else base)
    return {name: value for name, value in source.items()
            if not _looks_secret(name)}


def build_env(workroot: pathlib.Path,
              base: dict[str, str] | None = None) -> dict[str, str]:
    """给被测 nova-desktop 的隔离环境。

    密码 / 令牌**从不进入**这里；它们只存在于 driver 进程内存与夹具线程里。
    """
    workroot = pathlib.Path(workroot)
    home = workroot / "home"
    data = workroot / "data"
    temp = workroot / "tmp"
    local = home / "AppData" / "Local"
    roaming = home / "AppData" / "Roaming"
    for path in (home, data, temp, local, roaming):
        path.mkdir(parents=True, exist_ok=True)
    env = scrubbed_environment(base)
    env.update({
        "HOME": str(home),
        "USERPROFILE": str(home),
        "LOCALAPPDATA": str(local),
        "APPDATA": str(roaming),
        "TEMP": str(temp),
        "TMP": str(temp),
        # 产品规则：NOVA_DATA_DIR 永远优先。
        "NOVA_DATA_DIR": str(data),
        # 关键：令牌只在本进程内，不读写真实系统密钥环。
        "NOVA_CREDENTIALS": "memory",
        "NOVA_LOG": "warn",
        # 回环请求不要被调用者的代理劫持。
        "NO_PROXY": "127.0.0.1,localhost,::1",
        "no_proxy": "127.0.0.1,localhost,::1",
    })
    return env


def path_inside(path: str | os.PathLike, root: pathlib.Path) -> bool:
    try:
        return pathlib.Path(path).resolve().is_relative_to(
            pathlib.Path(root).resolve())
    except (OSError, ValueError):
        return False


def loopback_url(url: str) -> bool:
    try:
        host = urlsplit(url).hostname
    except ValueError:
        return False
    return host in {"127.0.0.1", "::1", "localhost"}


def mask(text: str, workroot: pathlib.Path | None, secrets_: list[str]) -> str:
    """把已知凭据、临时根路径、URL / 头里的凭据样式统一脱敏。"""
    for pattern in _SENSITIVE_PATTERNS:
        text = pattern.sub(lambda match: match.group(1) + "<redacted>", text)
    for value in secrets_:
        if value:
            text = text.replace(value, "<已脱敏>")
    if workroot is not None:
        text = text.replace(str(workroot), "<work>")
    return text


SCAN_CHUNK = 1024 * 1024
SCAN_OVERLAP = 4096


def _needles(secrets_: list[tuple[str, str]]) -> list[tuple[str, bytes]]:
    values = [(label, value.encode("utf-8"))
              for label, value in secrets_ if value]
    values += [(f"marker:{marker}", marker.encode("utf-8"))
               for marker in LEAK_MARKERS]
    return values


def scan_tree(root: pathlib.Path,
              secrets_: list[tuple[str, str]]) -> dict:
    """流式扫整个临时根目录；只报相对文件名与命中标签。

    - 不按大小跳过：1 MiB 分块 + 重叠，大文件也扫完；
    - 读不了的条目记进 `unreadable`；扫描不完整时调用方不得判「无泄漏」；
    - 符号链接 / FIFO / socket / 设备没有已存盘内容，跳过；
    - 不报内容、不报绝对路径。
    """
    import stat

    root = pathlib.Path(root)
    needles = _needles(secrets_)
    keep = max((len(needle) for _, needle in needles), default=1)
    hits: set[str] = set()
    files: list[str] = []
    unreadable: list[str] = []
    traversal_errors: list[str] = []

    def on_walk_error(error: OSError) -> None:
        traversal_errors.append(type(error).__name__)

    if not root.exists():
        return {"files": [], "scanned_files": 0, "unreadable": [],
                "hits": [], "artifacts_removed": []}

    for dirpath, _dirnames, filenames in os.walk(root, onerror=on_walk_error):
        for filename in sorted(filenames):
            path = pathlib.Path(dirpath) / filename
            relative = path.relative_to(root).as_posix()
            try:
                mode = path.lstat().st_mode
            except OSError:
                unreadable.append(relative)
                continue
            if stat.S_ISLNK(mode) or not stat.S_ISREG(mode):
                continue
            files.append(relative)
            carry = b""
            scanned = False
            try:
                with open(path, "rb") as handle:
                    while True:
                        chunk = handle.read(SCAN_CHUNK)
                        if not chunk:
                            break
                        blob = carry + chunk
                        for label, needle in needles:
                            if needle in blob:
                                hits.add(f"{relative}:{label}")
                        carry = blob[-(keep - 1):] if keep > 1 else b""
                scanned = True
            except OSError:
                # 打开/读取失败 = 这个文件没有被完整扫描；不能留在 files 里
                # 被当成已扫描（否则 unreadable 和 scanned_files 会自相矛盾）。
                unreadable.append(relative)
            if not scanned:
                if relative in files:
                    files.remove(relative)
                if relative not in unreadable:
                    unreadable.append(relative)
    if traversal_errors:
        unreadable.extend(f"<walk:{name}>" for name in traversal_errors)
    return {"files": files[:12], "scanned_files": len(files),
            "unreadable": sorted(unreadable), "hits": sorted(hits),
            "artifacts_removed": []}


def scrub_artifacts(root: pathlib.Path,
                    secrets_: list[tuple[str, str]]) -> dict:
    """扫到痕迹就删掉整个私有临时根目录；不在命中文件上做局部删除。"""
    report = scan_tree(root, secrets_)
    if report["hits"]:
        import shutil
        shutil.rmtree(root, ignore_errors=True)
        report["artifacts_removed"] = ["<workroot>"]
    return report


def forbidden_report_tokens(serialized: str, secrets_: list[str],
                            workroot: pathlib.Path | None = None) -> list[str]:
    """检查最终证据文本里有没有不该出现的值 / 路径 / URL。"""
    hits: list[str] = []
    if workroot is not None and str(workroot):
        root = str(workroot)
        # JSON 会转义 Windows 反斜杠；两种形态都要查，避免只查原始路径漏掉。
        variants = {root, json.dumps(root)[1:-1], root.replace("\\", "/")}
        if any(value and value in serialized for value in variants):
            hits.append("workroot_path")
    for index, value in enumerate(secrets_):
        if value and value in serialized:
            hits.append(f"secret[{index}]")
    for marker in LEAK_MARKERS:
        if marker in serialized:
            hits.append(f"marker:{marker}")
    for needle in ("http://", "https://", "\\\\Users\\\\", "\\Users\\"):
        if needle in serialized:
            hits.append(f"pattern:{needle}")
    return sorted(set(hits))
