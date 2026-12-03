#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""原生冒烟：让**最终包里的 Nova** 对一个私有 loopback 夹具真的播放并留下证据。

组成（都在 packaging/native-smoke/ 内，只用 Python 标准库）：

    fixture/jellyfin_loopback.py   私有 Jellyfin 子集，只监听 127.0.0.1，临时账户
    fixture/clip.mp4 + manifest    签入的合成色块素材（四象限、2 秒相位轮转）
    driver/nova_smoke.py           本文件：隔离启动、驱动、取证、判定、清理
    driver/debug_client.py         Unix socket 调试通道客户端
    driver/png_probe.py            纯标准库 PNG 解码 + 四象限颜色
    driver/evidence.py             纯函数判定（单元测试红/绿对照）

用法：

    packaging/native-smoke/native-smoke.sh capability [--binary PATH]
    packaging/native-smoke/native-smoke.sh run --binary PATH [--report FILE]
    packaging/native-smoke/native-smoke.sh selftest

退出码：0 = 通过；1 = 证据不通过；2 = 环境能力不足（blocked，附精确原因）；
3 = 用法 / 装配错误。`blocked` 永远不会被当成通过。

证据口径（细节见 README）：

- 传输层：夹具真的发出签入素材的完整字节（sha256 + 覆盖度 + Range 请求）；
- 会话层：产品自己 POST `/Sessions/Playing`（Started）、Progress / Stopped；
- 画面层：Nova 自己窗口的 `capture` 回包里，四象限平均色按**引擎自报位置**
  对应的相位轮转 —— 这条同时排除了「界面背景动画在动、视频没播」。
  窗口句柄为空 / 截不到图 → 判失败，不降级通过。
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import pathlib
import platform as platform_mod
import re
import secrets
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import time
from urllib.parse import urlsplit

HERE = pathlib.Path(__file__).resolve().parent
PACKAGE = HERE.parent  # packaging/native-smoke
FIXTURE_DIR = PACKAGE / "fixture"
CLIP = FIXTURE_DIR / "clip.mp4"
MANIFEST = FIXTURE_DIR / "clip_manifest.json"

sys.path.insert(0, str(HERE))
sys.path.insert(0, str(FIXTURE_DIR))
import debug_client  # noqa: E402
import evidence  # noqa: E402
import jellyfin_loopback  # noqa: E402
import png_probe  # noqa: E402

EXIT_PASS = 0
EXIT_EVIDENCE = 1
EXIT_BLOCKED = 2
EXIT_SETUP = 3

USER_NAME = "smoke-user"
ITEM_ID = "smoke-item-0001"
LIBRARY_ID = "smoke-lib-movies"
REPORT_SCHEMA = "nova-native-smoke/run/1"

# Unix socket 路径上限：Linux 108、macOS 104（含结尾 NUL）。留余量，并且
# 用单字符文件名，避免 macOS 的 /var/folders/… 长临时路径把 socket 顶爆。
SOCKET_NAME = "s"
MAX_SUN_PATH = 100

# 证据/日志里**不该出现**的标记（出现即判失败并脱敏输出）。
LEAK_MARKERS = (
    "api_key=",
    "AccessToken",
    'Token="',
    "X-Emby-Token",
    "X-Plex-Token",
    "Bearer ",
    "password=",
    "signature=",
)


class Blocked(RuntimeError):
    """环境能力不足：精确说明缺什么，绝不降级成通过。"""


class SetupError(RuntimeError):
    """harness 自己装配失败（参数、临时目录、进程启动）。"""


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: pathlib.Path) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def display_kind() -> str:
    if sys.platform == "darwin":
        return "macos-windowserver"
    if os.environ.get("WAYLAND_DISPLAY"):
        return "wayland"
    if os.environ.get("DISPLAY"):
        return "x11"
    return "none"


def wayland_socket_path() -> pathlib.Path | None:
    """把 WAYLAND_DISPLAY 解析成实际 socket 路径（相对名基于 XDG_RUNTIME_DIR）。"""
    name = os.environ.get("WAYLAND_DISPLAY", "")
    if not name:
        return None
    if os.path.isabs(name):
        return pathlib.Path(name)
    runtime = os.environ.get("XDG_RUNTIME_DIR", "")
    if not runtime:
        return None
    return pathlib.Path(runtime) / name


def capability(binary: str | None) -> dict:
    """当前机器能不能给出「窗口内像素」证据；不能就精确说缺什么。"""
    reasons: list[str] = []
    caveats: list[str] = []
    system = platform_mod.system()
    info = {
        "schema": "nova-native-smoke/capability/1",
        "system": system,
        "display": display_kind(),
        "evidence": "nova-window-readback",
        "unix_socket": hasattr(socket, "AF_UNIX"),
        "binary": None,
        "supported": False,
        "reasons": reasons,
        "caveats": caveats,
    }
    if system == "Windows":
        reasons.append(
            "Windows 不提供调试通道（debug.rs 在非 Unix 上显式失败），本修订也没有"
            "实现/验证无调试通道的界面自动化。因此 Windows 仍是 blocked(2)，"
            "不会伪造通过；可行的后续方案（UI Automation 驱动真实窗口 + 进程内夹具 + "
            "自身窗口截图）见 README，未在 Windows runner 验证前不声明支持。"
        )
    if not hasattr(socket, "AF_UNIX"):
        reasons.append("当前 Python 没有 AF_UNIX：无法连接 Nova 的调试 socket。")
    if system == "Linux":
        kind = display_kind()
        if kind == "x11":
            reasons.append(
                "只接受 Wayland：检测到 DISPLAY（X11），本 harness 不支持 X11。"
                "请在 Wayland 合成器（CI 用 Weston headless）下运行；"
                "缺 Wayland 时这里保持 blocked(2)，不会降级通过。"
            )
        elif kind == "none":
            reasons.append(
                "没有 WAYLAND_DISPLAY：winit 建不出窗口，调试通道也不会就绪。"
                "CI 必须用 Wayland（例如 Weston headless："
                "`weston --backend=headless-backend.so --socket=wayland-nova`，"
                "并设置 WAYLAND_DISPLAY / XDG_RUNTIME_DIR）；"
                "X11 不在支持范围内。缺 Wayland 时保持 blocked(2)。"
            )
        else:
            path = wayland_socket_path()
            if path is None:
                reasons.append(
                    "WAYLAND_DISPLAY 是相对名但 XDG_RUNTIME_DIR 未设置："
                    "无法确认 Wayland socket 存在，按 blocked(2) 处理。"
                )
            elif not path.exists():
                reasons.append(
                    f"Wayland socket 不存在：{path.name}（在 XDG_RUNTIME_DIR 下）。"
                    "合成器没起来 / 变量指错时保持 blocked(2)，不尝试回退到 X11。"
                )
    if system == "Darwin":
        caveats.append(
            "macOS：调试通道是 Unix socket（支持）；窗口需要 GUI 会话（WindowServer）。"
            "证据只来自 Nova 自己的窗口回读（take_snapshot / GL readback），"
            "**不需要**屏幕录制权限，也不会截别的窗口。runner 没有 GUI 会话时"
            "会报 blocked / 失败，不会伪装通过。"
        )
    if binary:
        path = pathlib.Path(binary).expanduser()
        info["binary"] = {"path_sha256": sha256_bytes(str(path.resolve()).encode()),
                          "exists": path.is_file()}
        if not path.is_file():
            reasons.append(f"被测二进制不存在：{path.name}")
        elif not os.access(path, os.X_OK):
            reasons.append(f"被测二进制不可执行：{path.name}")
        else:
            probe = probe_binary(path)
            info["binary"].update(probe)
            if not probe.get("ok"):
                reasons.append("`--version` 失败：这个文件不像最终包里的 nova-desktop")
    info["supported"] = not reasons
    return info


def probe_binary(path: pathlib.Path) -> dict:
    env = minimal_env({})
    try:
        proc = subprocess.run([str(path), "--version"], capture_output=True,
                              timeout=20, env=env, text=True)
    except (OSError, subprocess.TimeoutExpired) as error:
        return {"ok": False, "error": type(error).__name__}
    version = proc.stdout.strip().splitlines()[0] if proc.stdout.strip() else ""
    ok = proc.returncode == 0 and version.startswith("nova-desktop ")
    return {"ok": ok, "version": version, "sha256": sha256_file(path)}


def minimal_env(extra: dict) -> dict:
    """只带运行必需变量的环境（不继承调用者的 NOVA_* / 代理 / 凭据）。"""
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "LANG": os.environ.get("LANG", "C.UTF-8"),
        "LC_ALL": os.environ.get("LC_ALL", ""),
    }
    for name in ("SYSTEMROOT", "WINDIR", "TMPDIR", "TEMP", "TMP"):
        if name in os.environ:
            env[name] = os.environ[name]
    # 显示服务器是「用哪块屏幕」，不是用户数据：保留，否则窗口建不出来。
    for name in ("WAYLAND_DISPLAY", "DISPLAY", "XDG_RUNTIME_DIR", "XAUTHORITY"):
        if name in os.environ:
            env[name] = os.environ[name]
    env.update(extra)
    return env


def canonical_root(path: pathlib.Path) -> pathlib.Path:
    """把临时根规范成真实路径（`Path.resolve`）。

    为什么必须做：macOS 上 `/var` 是指向 `/private/var` 的符号链接，`TMPDIR`
    默认就是 `/var/folders/…`。如果 env 里留下的是 `/var/…`、而判定时拿的是
    `/private/var/…`（或反过来），同一个目录就会被判成「不在临时目录里」
    （CI run 47028072885：`HOME 不在临时目录里：/var/folders/…/home`）。

    一律**在派生任何子路径之前**规范化一次：这样 env 里的每一项、socket 路径、
    `run.isolation` 的「在临时根里」判定用的都是同一种写法，不依赖调用方是否
    已经 resolve 过。

    解析失败（符号链接环之类）就原样返回：后续 `mkdir` / 建 socket 会给出
    逐条精确的错误，不需要在这里猜。
    """
    try:
        return path.resolve()
    except (OSError, RuntimeError):
        return path


def isolated_env(workroot: pathlib.Path) -> dict:
    """所有可变状态都指向临时目录；令牌只在进程内（memory）。

    `workroot` 先规范成真实路径（见[`canonical_root`]）：交给子进程的每个路径都
    与真实目录逐字一致，`run.isolation` 里的「在临时根里」也就不会因为符号链接
    而时红时绿。
    """
    workroot = canonical_root(workroot)
    home = workroot / "home"
    data = workroot / "data"
    tmp = workroot / "tmp"
    for path in (home, data, tmp):
        path.mkdir(parents=True, exist_ok=True)
    env = minimal_env({
        "HOME": str(home),
        "USERPROFILE": str(home),
        "APPDATA": str(home / "AppData" / "Roaming"),
        "LOCALAPPDATA": str(home / "AppData" / "Local"),
        "XDG_DATA_HOME": str(home / ".local" / "share"),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_STATE_HOME": str(home / ".local" / "state"),
        "TMPDIR": str(tmp),
        "TEMP": str(tmp),
        "TMP": str(tmp),
        "NOVA_DATA_DIR": str(data),
        # 关键：绝不读写真实系统密钥环 / 真实账号。
        "NOVA_CREDENTIALS": "memory",
        "NOVA_LOG": "warn",
        # 回环请求不要被调用者的 HTTP(S)_PROXY 劫持。
        "NO_PROXY": "127.0.0.1,localhost,::1",
        "no_proxy": "127.0.0.1,localhost,::1",
        # 不让 Slint 通过 AT-SPI 连到用户会话的总线。
        "NO_AT_BRIDGE": "1",
    })
    return env


_SENSITIVE_PATTERNS = (
    re.compile(r"(api_key=)[^&\s\"']+", re.IGNORECASE),
    re.compile(r'(Token=")[^"]+'),
    re.compile(r"(Bearer\s+)[A-Za-z0-9._~+/=-]+"),
    re.compile(r"(password=)[^&\s\"']+", re.IGNORECASE),
)


def mask(text: str, workroot: pathlib.Path, secrets_: list[str]) -> str:
    """把已知凭据值、路径、以及 URL / 头里的凭据样式统一脱敏。"""
    for pattern in _SENSITIVE_PATTERNS:
        text = pattern.sub("<redacted>", text)
    for value in secrets_:
        if value:
            text = text.replace(value, "<已脱敏>")
    return text.replace(str(workroot), "<work>")


class SensitiveReport(RuntimeError):
    """导出的报告 / 控制台文本里仍有凭据：按 fail closed 处理。"""


# 只允许导出的顶层字段（显式白名单；新增字段必须同时加到这里）。
PUBLIC_KEYS = ("schema", "verdict", "run", "fixture", "samples", "expect",
               "app_log_tail")

# 导出前的「凭据样式」检查：必须带真实值才算命中，避免把 `marker:api_key=`
# 这类标签误判成泄漏（标签本身不是凭据）。
_EXPORT_PATTERNS = (
    re.compile(r"api_key=[^&\s\"']+", re.IGNORECASE),
    re.compile(r'Token="[A-Za-z0-9._~+/=-]{8,}"'),
    re.compile(r"Bearer\s+[A-Za-z0-9._~+/=-]+"),
    re.compile(r"password=[^&\s\"']+", re.IGNORECASE),
)


def public_report(report: dict) -> dict:
    return {key: report[key] for key in PUBLIC_KEYS if key in report}


def _export_hits(text: str, secrets_: list[tuple[str, str]]) -> list[str]:
    labels: list[str] = []
    for label, value in secrets_:
        if value and value in text:
            labels.append(label)
    for pattern in _EXPORT_PATTERNS:
        if pattern.search(text):
            labels.append("credential-shaped")
    return sorted(set(labels))


def assert_exportable(text: str, secrets_: list[tuple[str, str]]) -> None:
    labels = _export_hits(text, secrets_)
    if labels:
        raise SensitiveReport(
            "导出被拒绝：报告 / 输出含敏感值（" + ", ".join(labels)
            + "）；未写入任何文件，也不打印原文。")


def build_console(public: dict) -> str:
    """控制台摘要只从白名单报告里取字段（不 dump 原始 report）。"""
    verdict = public["verdict"]
    run = public["run"]
    checks = verdict.get("checks") or []
    lines = [
        f"nova native smoke — {run['platform']['system']} / "
        f"{run['platform']['display']} / {run['binary']['version']}",
        f"binary sha256={run['binary']['sha256']} "
        f"elapsed={run['elapsed_s']}s",
        f"{'PASS' if verdict.get('passed') else 'FAIL'} "
        f"({sum(1 for item in checks if item.get('ok'))}/{len(checks)} checks)",
    ]
    for item in checks:
        mark = "ok  " if item.get("ok") else "FAIL"
        lines.append(f"  [{mark}] {item.get('id')}: {item.get('detail')}")
    for reason in verdict.get("reasons") or []:
        lines.append(f"  reason: {reason}")
    tail = public.get("app_log_tail") or ""
    if tail:
        lines.append("  app log (last lines, 已脱敏)：")
        for line in tail.splitlines()[-8:]:
            lines.append(f"    {line}")
    return "\n".join(lines) + "\n"


def validate_socket_path(path: pathlib.Path) -> pathlib.Path:
    """Unix socket 路径必须短于 sun_path；macOS 尤其容易被长临时目录顶爆。"""
    length = len(os.fsencode(str(path)))
    if length >= MAX_SUN_PATH:
        raise SetupError(
            f"Unix socket 路径太长：{length} 字节（上限 {MAX_SUN_PATH}，"
            "macOS sun_path 为 104）。请用更短的 --work-dir（例如 /tmp/…）；"
            "harness 不会退回命名管道 / TCP。")
    return path


def short_temp_root() -> pathlib.Path:
    """优先用短的临时根：macOS 默认 TMPDIR 是 /var/folders/…，容易超 sun_path。"""
    if sys.platform == "darwin":
        for candidate in ("/private/tmp", "/tmp"):
            base = pathlib.Path(candidate)
            if base.is_dir() and os.access(base, os.W_OK):
                return base
    return pathlib.Path(tempfile.gettempdir())


def make_workroot(prefix: str = "nvs-") -> pathlib.Path:
    root = pathlib.Path(tempfile.mkdtemp(prefix=prefix, dir=short_temp_root()))
    os.chmod(root, 0o700)
    # 规范成真实路径：macOS 的候选根是 `/private/tmp`（`/tmp` 也指向它），
    # 不规范化时 socket 路径与报告里的路径会带着符号链接那一段。
    return canonical_root(root)


def tail_text(path: pathlib.Path, limit: int = 6000) -> str:
    try:
        data = path.read_bytes()[-limit:]
    except OSError:
        return ""
    return data.decode("utf-8", "replace")


def scan_leaks(files: list[pathlib.Path], secrets_: list[tuple[str, str]]) -> dict:
    """扫证据文件里有没有凭据痕迹；返回文件**名字**与命中标签（不含值）。"""
    hits: set[str] = set()
    for path in files:
        try:
            text = path.read_text(encoding="utf-8", errors="replace")
        except OSError:
            continue
        for label, value in secrets_:
            if value and value in text:
                hits.add(f"{path.name}:{label}")
        for marker in LEAK_MARKERS:
            if marker in text:
                hits.add(f"{path.name}:marker:{marker}")
    return {"files": sorted({path.name for path in files}), "hits": sorted(hits)}


SCAN_CHUNK = 1024 * 1024
SCAN_OVERLAP = 4096


def _needles(secrets_: list[tuple[str, str]]) -> list[tuple[str, bytes]]:
    values = [(label, value.encode("utf-8"))
              for label, value in secrets_ if value]
    values += [(f"marker:{marker}", marker.encode("utf-8"))
               for marker in LEAK_MARKERS]
    return values


def scan_tree(root: pathlib.Path, secrets_: list[tuple[str, str]]) -> dict:
    """流式扫整个临时根目录（产品日志 / 数据库 / 缓存 / 截图都在内）。

    - 不按大小跳过：分块读（1 MiB + 重叠），大文件也扫完；
    - 读不了的条目记进 `unreadable`：扫描不完整时**不允许**判「无泄漏」；
    - 只报相对文件名与命中标签，不报内容 / 绝对路径。
    """
    needles = _needles(secrets_)
    keep = max((len(needle) for _, needle in needles), default=1)
    hits: set[str] = set()
    files: list[str] = []
    unreadable: list[str] = []
    traversal_errors: list[str] = []

    def on_walk_error(error: OSError) -> None:
        traversal_errors.append(type(error).__name__)

    for dirpath, _dirnames, filenames in os.walk(root, onerror=on_walk_error):
        for filename in sorted(filenames):
            path = pathlib.Path(dirpath) / filename
            relative = path.relative_to(root).as_posix()
            try:
                mode = path.lstat().st_mode
            except OSError:
                continue
            # 调试 socket / FIFO / 设备 / 符号链接没有「已存盘内容」，跳过；
            # 普通文件（含 SQLite、PNG、日志）才需要完整扫描。
            if stat.S_ISLNK(mode) or not stat.S_ISREG(mode):
                continue
            files.append(relative)
            carry = b""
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
            except (FileNotFoundError, IsADirectoryError):
                # 产品退出时删掉的文件：磁盘上已经不存在，不算未验证。
                files.pop()
                continue
            except OSError:
                unreadable.append(relative)
    if traversal_errors:
        unreadable.extend(f"<walk:{name}>" for name in traversal_errors)

    return {"files": files[:12], "scanned_files": len(files),
            "unreadable": sorted(unreadable), "hits": sorted(hits)}


# 当前会话（只在本进程内）：错误路径统一用它脱敏，避免把凭据打进 stderr。
_ACTIVE: dict = {"session": None}


class Session:
    """一次冒烟的临时目录 / 进程 / socket。所有清理都在 `close()`。"""

    def __init__(self, binary: pathlib.Path, workroot: pathlib.Path) -> None:
        self.binary = binary
        self.workroot = workroot
        self.shots = workroot / "shots"
        self.shots.mkdir(parents=True, exist_ok=True)
        self.socket_path = validate_socket_path(workroot / SOCKET_NAME)
        self.password = secrets.token_urlsafe(18)
        self.token_value = ""
        self.fixture: jellyfin_loopback.Fixture | None = None
        self.fixture_summary: dict = {}
        self.app_proc: subprocess.Popen | None = None
        self.port: int | None = None
        self.socket_mode = ""
        self.client: debug_client.DebugClient | None = None
        self.app_env: dict = {}
        self.base_url = ""
        self._closed = False
        _ACTIVE["session"] = self

    def secrets(self) -> list[str]:
        """仅在内存里的两个凭据值；只用于脱敏与扫泄漏，不写盘。"""
        return [value for value in (self.password, self.token_value) if value]

    def redact(self, text: str) -> str:
        return mask(text, self.workroot, self.secrets())

    # ---- 启动 ----
    def start_fixture(self) -> None:
        # 同进程、线程内运行：密码 / 令牌从不经过 argv、环境变量、文件或管道。
        self.fixture = jellyfin_loopback.Fixture(CLIP, password=self.password)
        self.token_value = self.fixture.token
        self.base_url = self.fixture.start()
        self.port = int(urlsplit(self.base_url).port or 0)

    def start_app(self) -> None:
        env = isolated_env(self.workroot)
        self.app_env = env
        log = open(self.workroot / "app.log", "wb")
        self.app_proc = subprocess.Popen(
            [str(self.binary), "--debug-socket", str(self.socket_path)],
            env=env, stdout=log, stderr=log, stdin=subprocess.DEVNULL,
        )
        log.close()
        deadline = time.monotonic() + 40
        while time.monotonic() < deadline:
            if self.app_proc.poll() is not None:
                raise SetupError(
                    "Nova 在调试通道就绪前退出（exit="
                    f"{self.app_proc.returncode}）：\n"
                    + tail_text(self.workroot / "app.log", 3000))
            try:
                mode = self.socket_path.stat().st_mode
            except OSError:
                time.sleep(0.2)
                continue
            if stat.S_ISSOCK(mode):
                self.socket_mode = oct(mode & 0o777)[2:].rjust(4, "0")
                self.client = debug_client.DebugClient(str(self.socket_path))
                return
            time.sleep(0.2)
        raise SetupError("Nova 40s 内没有创建调试 socket（窗口没建出来 / 启动失败）：\n"
                         + tail_text(self.workroot / "app.log", 3000))

    # ---- 清理 ----
    def stop_app(self) -> None:
        if not self.app_proc:
            return
        if self.app_proc.poll() is None:
            self.app_proc.terminate()
            try:
                self.app_proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.app_proc.kill()
                self.app_proc.wait(timeout=5)
        self.app_proc = None

    def stop_fixture(self) -> None:
        if self.fixture is None:
            return
        self.fixture.stop()
        # summary 直接从内存取：不存在 summary / 日志文件被误留的问题。
        self.fixture_summary = self.fixture.summary()
        self.fixture = None

    def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        _ACTIVE["session"] = None
        # 无论正常 / 异常，临时目录都只删，不保留（避免留下未经扫描的日志 / DB）。
        try:
            self.stop_app()
        except Exception:
            pass
        try:
            self.stop_fixture()
        except Exception:
            pass
        finally:
            shutil.rmtree(self.workroot, ignore_errors=True)


# ---- 驱动 ----
def dialog(client: debug_client.DebugClient) -> dict:
    return client.must({"cmd": "view"}).get("dialog") or {}


def fill_field(client: debug_client.DebugClient, field: str, text: str) -> None:
    for _ in range(4):
        client.must({"cmd": "type", "text": text, "target": f"dialog.{field}"})
        state = dialog(client)
        if field == "password":
            if state.get("password_len") == len(text):
                return
        elif state.get(field) == text:
            return
        # 清空重试：点输入框，按足够多的 Backspace（空字段上无副作用）。
        client.call({"cmd": "click", "target": f"dialog.{field}"})
        current = state.get("password_len") if field == "password" else len(str(state.get(field) or ""))
        for _ in range(int(current) + len(text) + 4):
            client.call({"cmd": "key", "key": "Backspace"})
    raise SetupError(f"对话框输入框 `dialog.{field}` 填不进去（Nova 的调试通道拒绝了输入）")


def login(client: debug_client.DebugClient, base_url: str) -> None:
    """用界面上的真实入口登录：Ctrl+N → 三个输入框 → 「连接」。"""
    client.must({"cmd": "key", "key": "n", "ctrl": True})
    debug_client.wait_for(lambda: dialog(client).get("open"), 15,
                          label="添加服务器对话框打开")
    fill_field(client, "address", base_url)
    fill_field(client, "user", USER_NAME)


def connect_account(client: debug_client.DebugClient, password: str) -> None:
    fill_field(client, "password", password)
    client.must({"cmd": "click", "target": "dialog.connect"})
    debug_client.wait_for(
        lambda: client.call({"cmd": "servers"}).get("count", 0) >= 1,
        120, label="登录并落盘服务器记录")


def wait_catalog(client: debug_client.DebugClient) -> dict:
    def probe():
        libraries = client.call({"cmd": "libraries"})
        if libraries.get("count", 0) < 1:
            return None
        library = (libraries.get("libraries") or [{}])[0]
        items = client.call({"cmd": "items", "parent": library.get("id"),
                             "limit": 10})
        entries = items.get("items") or []
        if not entries:
            return None
        return {"library": library, "items": entries}

    return debug_client.wait_for(probe, 180, label="媒体库 / 条目刷新完成")


def wait_playing(client: debug_client.DebugClient, video: list[int]) -> dict:
    def probe():
        metrics = client.call({"cmd": "metrics"}, timeout=30)
        position = metrics.get("position_ms") or 0
        if metrics.get("session") and position > 0 \
                and [metrics.get("width"), metrics.get("height")] == video:
            return metrics
        if metrics.get("error"):
            raise debug_client.DebugError(f"播放失败：{metrics.get('error')}")
        return None

    return debug_client.wait_for(probe, 45, label="出画（position>0 且视频尺寸已知）")


def build_sample(reply: dict, path: pathlib.Path, palette: list[dict]) -> dict:
    frame = reply.get("frame") or {}
    window = [int(frame.get("width") or 0), int(frame.get("height") or 0)]
    video = reply.get("width"), reply.get("height")
    sample = {
        "t_ms": int(time.time() * 1000),
        "ok": bool(reply.get("ok")),
        "error": reply.get("error"),
        "position_ms": int(reply.get("position_ms") or 0),
        "video": [video[0] or 0, video[1] or 0],
        "window": window,
        "png": [0, 0],
        "looks_like_video": bool(frame.get("looks_like_video")),
        "mean_luma": frame.get("mean_luma"),
        "variance": frame.get("variance"),
        "rendered_frames": int(reply.get("rendered_frames") or 0),
        "hwdec_active": reply.get("hwdec_active"),
        "colors": {},
        "classified": {},
    }
    if path.is_file() and window[0] > 0 and window[1] > 0:
        try:
            decoded = png_probe.decode(path.read_bytes())
        except (png_probe.PngError, OSError) as error:
            sample["probe_error"] = str(error)
            return sample
        sample["png"] = [decoded["width"], decoded["height"]]
        video_size = (sample["video"][0], sample["video"][1])
        try:
            colors = png_probe.quadrant_samples(decoded, tuple(window), video_size)
        except png_probe.PngError as error:
            sample["probe_error"] = str(error)
            return sample
        sample["colors"] = {name: [round(value, 1) for value in rgb]
                            for name, rgb in colors.items()}
        for name, rgb in colors.items():
            best_name, best, second = png_probe.classify(rgb, palette)
            sample["classified"][name] = {
                "name": best_name,
                "best": round(best, 2),
                "second": round(second, 2),
                "ok": best <= evidence.MAX_PALETTE_DISTANCE
                and (second - best) >= evidence.AMBIGUOUS_MARGIN,
            }
    return sample


def probe_fixture_auth(base_url: str) -> dict:
    """证明夹具真的强制认证：不带令牌的请求必须 401（否则冒烟就是假绿）。"""
    import urllib.error
    import urllib.request
    url = f"{base_url}/Users/smoke-user-0001/Views"
    try:
        with urllib.request.urlopen(url, timeout=10) as response:
            status = response.status
    except urllib.error.HTTPError as error:
        status = error.code
    return {"rejected_unauthenticated": status == 401,
            "status": status}


def capture_samples(client: debug_client.DebugClient, shots: pathlib.Path,
                    manifest: dict) -> list[dict]:
    palette = manifest["palette"]
    duration_ms = int(manifest["duration_ms"])
    samples: list[dict] = []
    failures = 0
    # 控制层在起播后 3 秒内是可见的（底部渐变 + 简介面板会盖住画面下半部）。
    # 先等它自动隐藏，再开始采样——否则下两个象限取到的是 UI 而不是视频。
    time.sleep(3.2)
    for index in range(6):
        path = shots / f"sample{index}.png"
        reply = client.call({"cmd": "capture", "seconds": 1.0,
                             "path": str(path), "max_first_frame": 10},
                            timeout=60)
        sample = build_sample(reply, path, palette)
        samples.append(sample)
        if not reply.get("ok"):
            failures += 1
            if failures >= 2:
                break
        if sample["position_ms"] >= duration_ms - 800:
            break
    return samples


def run_smoke(args: argparse.Namespace) -> tuple[dict, str]:
    binary = pathlib.Path(args.binary).expanduser().resolve()
    capability_info = capability(str(binary))
    if not capability_info["supported"]:
        raise Blocked("；".join(capability_info["reasons"]))
    manifest = json.loads(MANIFEST.read_text(encoding="utf-8"))
    if sha256_file(CLIP) != manifest["sha256"]:
        raise SetupError("签入的 clip.mp4 与 manifest 的 sha256 不一致（素材被改过？）")
    if args.work_dir:
        workroot = pathlib.Path(args.work_dir).expanduser().resolve()
        if workroot.exists() and any(workroot.iterdir()):
            raise SetupError(f"--work-dir 必须为空目录：{workroot.name}")
        workroot.mkdir(parents=True, exist_ok=True)
        # 套一层，避免把调用方目录当成临时根删掉。
        workroot = pathlib.Path(tempfile.mkdtemp(prefix="run-", dir=workroot))
    else:
        workroot = make_workroot()
    os.chmod(workroot, 0o700)
    try:
        validate_socket_path(workroot / SOCKET_NAME)
    except SetupError:
        shutil.rmtree(workroot, ignore_errors=True)
        raise
    try:
        session = Session(binary, workroot)
    except BaseException:
        shutil.rmtree(workroot, ignore_errors=True)
        raise
    started = time.monotonic()
    app_log = workroot / "app.log"
    try:
        session.start_fixture()
        session.start_app()
        client = session.client
        assert client is not None
        client.must({"cmd": "resize", "width": 1280, "height": 720})
        login(client, session.base_url)
        connect_account(client, session.password)
        catalog = wait_catalog(client)
        entry = next((item for item in catalog["items"]
                      if item.get("id") == ITEM_ID), None)
        if entry is None:
            raise SetupError("夹具条目没有出现在 Nova 的缓存里："
                             f"实际 id={[item.get('id') for item in catalog['items']]}")
        client.must({"cmd": "play", "item": ITEM_ID})
        wait_playing(client, [manifest["width"], manifest["height"]])
        fixture_probe = probe_fixture_auth(session.base_url)
        samples = capture_samples(client, session.shots, manifest)
        # 收尾：Esc 结束会话（产品自己上报 Stopped），再退出。
        client.call({"cmd": "key", "key": "Escape"})
        time.sleep(0.5)
        client.call({"cmd": "quit"})
        session.stop_app()
        session.stop_fixture()

        fixture = session.fixture_summary
        if not fixture:
            raise SetupError("夹具没有返回 summary（会话 / 拉流计数缺失）")
        # 落盘产物可能有产品自己的日志 / DB / 缓存 / 截图；凭据只在内存里比对。
        log_tail = session.redact(tail_text(app_log, 4000))
        secret_pairs = [("fixture_password", session.password),
                        ("fixture_token", session.token_value)]
        leaks = scan_tree(workroot, secret_pairs)
        leaks["complete"] = not leaks["unreadable"]
        if leaks["hits"]:
            # 命中即视为泄漏：整个临时根目录都不留（也不允许导出原始报告）。
            shutil.rmtree(workroot, ignore_errors=True)

        socket_mode = session.socket_mode
        child_env = session.app_env
        def inside(name: str) -> bool:
            value = child_env.get(name, "")
            try:
                return pathlib.Path(value).resolve().is_relative_to(workroot)
            except (OSError, ValueError):
                return False
        isolation = {
            "data_dir_within_workroot": inside("NOVA_DATA_DIR"),
            "socket_mode": socket_mode,
            "base_url_is_loopback": urlsplit(session.base_url).hostname
            in ("127.0.0.1", "::1", "localhost"),
            "credentials": child_env.get("NOVA_CREDENTIALS", ""),
            "home_within_workroot": inside("HOME") and inside("XDG_DATA_HOME"),
            "temp_within_workroot": inside("TMPDIR"),
        }
        run = {
            "schema": REPORT_SCHEMA,
            "binary": {"version": capability_info["binary"].get("version", ""),
                       "sha256": capability_info["binary"].get("sha256", ""),
                       "path_scrubbed": "<packaged binary>"},
            "platform": {"system": platform_mod.system(),
                         "release": platform_mod.release(),
                         "display": display_kind(),
                         "evidence": "nova-window-readback"},
            "isolation": isolation,
            "fixture_probe": fixture_probe,
            "leaks": leaks,
            "elapsed_s": round(time.monotonic() - started, 1),
        }
        expect = {
            "user": USER_NAME,
            "item_id": ITEM_ID,
            "library_id": LIBRARY_ID,
            "video": [manifest["width"], manifest["height"]],
            "clip_bytes": manifest["bytes"],
            "clip_sha256": manifest["sha256"],
            "phase_ms": manifest["phase_ms"],
            "palette": manifest["palette"],
        }
        verdict = evidence.evaluate(run, fixture, samples, expect)
        report = {
            "schema": REPORT_SCHEMA,
            "verdict": verdict,
            "run": run,
            "fixture": fixture,
            "samples": samples,
            "expect": expect,
            "app_log_tail": log_tail if not verdict["passed"] else "",
        }
        # 显式白名单 + 导出前自检：任何原值命中都拒绝写 / 拒绝打印（fail closed）。
        public = public_report(report)
        serialized = json.dumps(public, ensure_ascii=False, indent=2) + "\n"
        assert_exportable(serialized, secret_pairs)

        console = build_console(public)
        console = mask(console, workroot, session.secrets())
        assert_exportable(console, secret_pairs)

        report_path: pathlib.Path | None = None
        if args.report:
            report_path = pathlib.Path(args.report).expanduser().resolve()
            if report_path.is_relative_to(workroot):
                raise SetupError("--report 不能写进临时目录（跑完一定会被清理）")
            report_path.parent.mkdir(parents=True, exist_ok=True)
            try:
                report_path.write_text(serialized, encoding="utf-8")
            except OSError as error:
                raise SetupError(
                    f"报告写不出去：{type(error).__name__}") from None
        # 控制台最后一行只放调用方给的路径；同样过一遍脱敏与自检。
        console += (f"evidence: {report_path}\n" if report_path
                    else "evidence: 未导出（只打印本摘要）\n")
        console = mask(console, workroot, session.secrets())
        if secret_hits := _export_hits(console, secret_pairs):
            if report_path is not None:
                report_path.unlink(missing_ok=True)
            raise SensitiveReport(
                "导出被拒绝：控制台输出含敏感值（" + ", ".join(secret_hits)
                + "）；未写入任何文件。")
        return public_report(public), console
    except (Blocked, SetupError, debug_client.DebugError, TimeoutError) as error:
        # 在 close() 清掉会话之前脱敏：错误路径也不能把凭据样式的日志尾部带出去。
        raise type(error)(session.redact(str(error))) from None
    except OSError as error:
        raise SetupError(session.redact(
            f"{type(error).__name__}: {error}")) from None
    finally:
        session.close()


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(
        prog="nova-smoke",
        description="Nova 原生冒烟：私有 loopback Jellyfin + 最终包窗口内像素证据")
    sub = parser.add_subparsers(dest="command", required=True)

    cap = sub.add_parser("capability", help="报告当前机器能否给出窗口内像素证据")
    cap.add_argument("--binary", default=os.environ.get("NOVA_SMOKE_BINARY", ""))

    run = sub.add_parser("run", help="跑一次冒烟（需要能建窗口的会话）")
    run.add_argument("--binary", required=True, help="最终包里的 nova-desktop")
    run.add_argument("--work-dir", default="",
                     help="在空目录里建本次的临时根（跑完只删这个子目录）")
    run.add_argument("--report", default="",
                     help="把白名单证据 JSON 写到这个路径（不得在临时目录内）")

    args = parser.parse_args(argv)
    if args.command == "capability":
        info = capability(args.binary or None)
        print(json.dumps(info, ensure_ascii=False, indent=2))
        return EXIT_PASS if info["supported"] else EXIT_BLOCKED

    def redacted(error: BaseException) -> str:
        session = _ACTIVE["session"]
        text = str(error)
        if session is not None:
            return session.redact(text)
        # 没有活动会话也要过一遍凭据样式（异常可能带着产品日志里的 URL / 头）。
        return mask(text, pathlib.Path("<no-session>"), [])

    try:
        _public, console = run_smoke(args)
    except SensitiveReport as error:
        print(json.dumps({"ok": False, "refused": True,
                          "reason": redacted(error)}, ensure_ascii=False, indent=2),
              file=sys.stderr)
        return EXIT_EVIDENCE
    except Blocked as error:
        print(json.dumps({"ok": False, "blocked": True,
                          "reason": redacted(error)}, ensure_ascii=False, indent=2),
              file=sys.stderr)
        return EXIT_BLOCKED
    except SetupError as error:
        print(json.dumps({"ok": False, "setup_error": True,
                          "reason": redacted(error)}, ensure_ascii=False, indent=2),
              file=sys.stderr)
        return EXIT_SETUP
    except (debug_client.DebugError, TimeoutError) as error:
        print(json.dumps({"ok": False, "error": redacted(error)},
                         ensure_ascii=False, indent=2), file=sys.stderr)
        return EXIT_EVIDENCE
    except OSError as error:
        print(json.dumps({"ok": False, "setup_error": True,
                          "reason": f"{type(error).__name__}: {redacted(error)}"},
                         ensure_ascii=False, indent=2), file=sys.stderr)
        return EXIT_SETUP
    except Exception as error:  # noqa: BLE001 - fail closed，不打印 traceback / 原值
        print(json.dumps({"ok": False, "setup_error": True,
                          "reason": f"{type(error).__name__}: {redacted(error)}"},
                         ensure_ascii=False, indent=2), file=sys.stderr)
        return EXIT_SETUP

    print(console, end="")
    verdict = _public.get("verdict") or {}
    return EXIT_PASS if verdict.get("passed") else EXIT_EVIDENCE


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
