#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""Windows 无调试端口的桌面验收。

对**解压后的最终包** `nova-desktop.exe`：

1. 隔离用户数据（`NOVA_DATA_DIR` / HOME / LOCALAPPDATA / TEMP 全在临时根目录）
   与内存凭据（`NOVA_CREDENTIALS=memory`），**不传** `--debug-socket`；
2. 在 driver 进程的线程里起共享的 loopback Jellyfin 夹具（密码 / 令牌只在内存）；
3. 用 Win32 `SendInput` 把键鼠发给**自己启动的 PID / HWND**：每次输入前校验
   `GetForegroundWindow` + `GetGUIThreadInfo().hwndFocus` 都属于被测 PID，失败
   就 blocked，绝不把输入打进别的窗口；
4. 从产品界面完成登录 → 目录 → 搜索条目 → 打开详情 → 播放；
5. 用 `PrintWindow` / `GetDC(hwnd)+BitBlt` **只抓目标窗口客户区**（不抓桌面），
   四象限平均色按服务端进度回执推算的相位做判定；
6. 传输层（带认证的 Range 拉流覆盖 + sha256）+ 会话层（Started / Progress /
   Stopped）+ 画面层三者交叉，缺一不可。

退出码：0 通过 / 1 证据不通过 / 2 环境能力不足（blocked） / 3 装配错误。
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import pathlib
import platform as platform_mod
import secrets
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

HERE = pathlib.Path(__file__).resolve().parent
PACKAGE = HERE.parent
REPO = PACKAGE.parent.parent
NATIVE_SMOKE = REPO / "packaging" / "native-smoke"
FIXTURE_DIR = NATIVE_SMOKE / "fixture"
CLIP = FIXTURE_DIR / "clip.mp4"
MANIFEST = FIXTURE_DIR / "clip_manifest.json"

sys.path.insert(0, str(HERE))
sys.path.insert(0, str(FIXTURE_DIR))

import evidence  # noqa: E402
import isolation  # noqa: E402
import report as report_mod  # noqa: E402
import window_probe  # noqa: E402
import win32  # noqa: E402

EXIT_PASS = 0
EXIT_EVIDENCE = 1
EXIT_BLOCKED = 2
EXIT_SETUP = 3

USER_NAME = "smoke-user"
ITEM_NAME = "色块校验片"
ITEM_ID = "smoke-item-0001"
LIBRARY_ID = "smoke-lib-movies"
REPORT_SCHEMA = report_mod.REPORT_SCHEMA
WINDOW_TIMEOUT_S = 45
CAPTURE_INTERVAL_S = 0.35
CONTROL_HIDE_DELAY_S = 3.4


class Blocked(RuntimeError):
    """环境能力不足：精确说明缺什么，绝不降级成通过。"""


class SetupError(RuntimeError):
    """harness 自己装配失败（参数、临时目录、进程启动、素材不一致）。"""


class StepError(RuntimeError):
    """UI / 取证步骤没有走通：最终判证据失败（退出码 1）。"""


def sha256_file(path: pathlib.Path) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def tail_text(path: pathlib.Path, limit: int = 4000) -> str:
    try:
        data = path.read_bytes()[-limit:]
    except OSError:
        return ""
    return data.decode("utf-8", "replace")


def probe_binary(path: pathlib.Path,
                 env: dict[str, str] | None = None) -> dict:
    """运行 `--version`；只拿版本行与 sha256，不启动窗口。"""
    info = {"present": path.is_file(), "version": "", "sha256": "",
            "ok": False}
    if not path.is_file():
        return info
    info["sha256"] = sha256_file(path)
    if not win32.IS_WINDOWS:
        # 不尝试在非 Windows 上执行 Windows PE。
        return info
    try:
        completed = subprocess.run(
            [str(path), "--version"], capture_output=True, timeout=30,
            env=env or isolation.scrubbed_environment(), text=True,
            errors="replace")
    except (OSError, subprocess.TimeoutExpired) as error:
        info["error"] = type(error).__name__
        return info
    lines = [line.strip() for line in (completed.stdout or "").splitlines()
             if line.strip()]
    version = lines[0] if lines else ""
    info["version"] = version
    info["ok"] = completed.returncode == 0 and version.startswith("nova-desktop ")
    return info


def capability(binary: str | None = None) -> dict:
    """当前机器能不能做「无调试端口 + 窗口内像素」的 Windows 验收。"""
    reasons: list[str] = []
    system = platform_mod.system()
    info = {
        "schema": "nova-windows-smoke/capability/1",
        "system": system,
        "session_id_nonzero": None,
        "interactive_desktop": None,
        "opengl_dll": None,
        "binary": None,
        "supported": False,
        "reasons": reasons,
    }
    if not win32.IS_WINDOWS:
        reasons.append(
            "只能在 Windows 交互式桌面上运行；当前系统不是 Windows。"
            "本 harness 不安装 / 不启动虚拟机，非 Windows 上保持 blocked(2)。")
    else:
        try:
            backend = win32.Win32()
            session = backend.session_id()
            info["session_id_nonzero"] = session != 0
            info["interactive_desktop"] = backend.input_desktop_available()
            info["opengl_dll"] = backend.opengl_available()
        except win32.Win32Error as error:
            reasons.append(f"Win32 初始化失败：{error}")
        else:
            if session == 0:
                reasons.append(
                    "当前进程在会话 0（服务会话）：没有交互式桌面，"
                    "无法创建真实窗口 / 发送键鼠。请在有登录桌面的会话里运行。")
            if not info["interactive_desktop"]:
                reasons.append(
                    "OpenInputDesktop 失败：当前会话没有可访问的交互式输入桌面"
                    "（锁屏 / 无桌面 / runner 用服务会话）。")
            if not info["opengl_dll"]:
                reasons.append(
                    "opengl32.dll / wglCreateContext 不可用：产品在 Windows 上要求"
                    "桌面 OpenGL 3.2，缺库时窗口建不出来。")
    if binary:
        path = pathlib.Path(binary).expanduser()
        probe = probe_binary(path)
        info["binary"] = {
            "present": probe["present"],
            "version": probe["version"],
            "sha256": probe["sha256"],
        }
        if not probe["present"]:
            reasons.append("被测 `nova-desktop.exe` 不存在")
        elif not probe["ok"]:
            reasons.append("`nova-desktop.exe --version` 失败：这个文件不像最终包里的 Nova")
    info["supported"] = not reasons
    return info


def make_workroot(work_dir: str = "") -> pathlib.Path:
    if work_dir:
        base = pathlib.Path(work_dir).expanduser().resolve()
        if base.exists() and any(base.iterdir()):
            raise SetupError("--work-dir 必须是空目录（harness 会删除它的内容）")
        base.mkdir(parents=True, exist_ok=True)
        root = pathlib.Path(tempfile.mkdtemp(prefix="run-", dir=base))
    else:
        root = pathlib.Path(tempfile.mkdtemp(prefix="nwsm-"))
    return root


def wait_for(predicate, timeout: float, label: str,
             interval: float = 0.1, process: subprocess.Popen | None = None,
             log_path: pathlib.Path | None = None):
    deadline = time.monotonic() + float(timeout)
    last = None
    while time.monotonic() < deadline:
        if process is not None and process.poll() is not None:
            detail = ""
            if log_path is not None:
                detail = isolation.mask(tail_text(log_path, 2500), None, [])
            raise StepError(
                f"{label}：Nova 在步骤完成前退出（exit={process.returncode}）"
                + (f"；日志尾部：{detail}" if detail else ""))
        try:
            last = predicate()
        except (OSError, win32.Win32Error) as error:
            last = None
            _ = error
        if last:
            return last
        time.sleep(interval)
    raise StepError(f"{label}：{timeout:.0f}s 内没有完成")


def report_failure(text: str) -> str:
    """证据里的失败原因只留步骤标签，不把产品日志尾部写进报告。

    日志尾部可能含用户名、请求路径等非白名单内容；完整日志只在 --keep 的临时
    目录里，报告里最多保留「哪一步失败」。
    """
    return str(text).split("；日志尾部：", 1)[0].strip()


def _public_fixture(summary: dict) -> dict:
    """只保留计数 / 位置 / sha256；丢掉 URL、用户名、请求路由表。"""
    clip = summary.get("clip") or {}
    auth = summary.get("auth") or {}
    sessions = summary.get("sessions") or {}
    catalog = summary.get("catalog") or {}

    def events(name: str) -> list[dict]:
        result = []
        for event in sessions.get(name) or []:
            result.append({
                "item_id": event.get("item_id"),
                "position_ms": event.get("position_ms"),
                "paused": bool(event.get("paused")),
                "play_session_present": bool(event.get("play_session_present")),
            })
        return result

    return {
        "clip": {
            "sha256": clip.get("sha256"),
            "bytes": clip.get("bytes"),
            "served_bytes": clip.get("served_bytes"),
            "coverage": clip.get("coverage"),
            "requests": clip.get("requests"),
            "range_requests": clip.get("range_requests"),
            "auth_header_requests": clip.get("auth_header_requests"),
            "auth_query_requests": clip.get("auth_query_requests"),
        },
        "auth": {
            "successes": auth.get("successes", 0),
            "failures": auth.get("failures", 0),
            "token_rejections": auth.get("token_rejections", 0),
        },
        "sessions": {
            "started": events("started"),
            "progress": events("progress"),
            "stopped": events("stopped"),
        },
        "catalog": {
            "libraries": catalog.get("libraries", 0),
            "entries": catalog.get("entries", 0),
            "entry_lookups": catalog.get("entry_lookups", 0),
            "views": int((summary.get("requests") or {}).get("views", 0)),
            "items": int((summary.get("requests") or {}).get("items", 0)),
            "resume": int((summary.get("requests") or {}).get("resume", 0)),
        },
    }


class Session:
    """一次验收的临时目录 / 夹具 / 被测进程。所有清理都在 `close()`。"""

    def __init__(self, binary: pathlib.Path, workroot: pathlib.Path,
                 keep: bool) -> None:
        self.binary = binary
        self.workroot = workroot
        self.keep = keep
        self.password = secrets.token_urlsafe(18)
        self.token_value = ""
        self.base_url = ""
        self.fixture = None
        self.app_proc: subprocess.Popen | None = None
        self.app_log = workroot / "app.log"
        self.app_env: dict[str, str] = {}
        self._closed = False

    def secrets(self) -> list[str]:
        return [value for value in (self.password, self.token_value) if value]

    def redact(self, text: str) -> str:
        return isolation.mask(text, self.workroot, self.secrets())

    def start_fixture(self) -> None:
        if not FIXTURE_DIR.is_dir():
            raise SetupError("找不到共享夹具 packaging/native-smoke/fixture")
        import jellyfin_loopback  # noqa: PLC0415 - 共享夹具按需导入
        self.fixture = jellyfin_loopback.Fixture(CLIP, password=self.password)
        self.token_value = self.fixture.token
        self.base_url = self.fixture.start()

    def start_app(self) -> None:
        self.app_env = isolation.build_env(self.workroot)
        log = open(self.app_log, "wb")
        try:
            self.app_proc = subprocess.Popen(
                [str(self.binary)], env=self.app_env, cwd=str(self.workroot),
                stdin=subprocess.DEVNULL, stdout=log, stderr=log)
        finally:
            log.close()

    def stop_app(self) -> None:
        if self.app_proc is None:
            return
        if self.app_proc.poll() is None:
            self.app_proc.terminate()
            try:
                self.app_proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.app_proc.kill()
                self.app_proc.wait(timeout=5)
        self.app_proc = None

    def stop_fixture(self) -> dict:
        if self.fixture is None:
            return {}
        self.fixture.stop()
        summary = self.fixture.summary()
        self.fixture = None
        return summary

    def close(self, preserve: pathlib.Path | None = None) -> None:
        if self._closed:
            return
        self._closed = True
        self.stop_app()
        self.stop_fixture()
        if self.keep:
            return
        if preserve is not None and isolation.path_inside(preserve, self.workroot):
            # 调用者把 --report 放在临时根目录里：保留目录，否则刚写的证据会被删。
            return
        shutil.rmtree(self.workroot, ignore_errors=True)


class EventLog:
    """把夹具内存里的会话事件打上本地单调时钟（只用内存，不落盘）。"""

    def __init__(self, session: Session) -> None:
        self.session = session
        self.started: list[dict] = []
        self.progress: list[dict] = []
        self.stopped: list[dict] = []
        self._started_seen = 0
        self._progress_seen = 0
        self._stopped_seen = 0

    def poll(self) -> None:
        if self.session.fixture is None:
            return
        state = self.session.fixture.state
        now = time.monotonic()
        with state.lock:
            raw_started = list(state.session_started)
            raw_progress = list(state.session_progress)
            raw_stopped = list(state.session_stopped)
        self.started.extend(self._attach(raw_started, self._started_seen, now))
        self._started_seen = len(raw_started)
        self.progress.extend(self._attach(raw_progress, self._progress_seen, now))
        self._progress_seen = len(raw_progress)
        self.stopped.extend(self._attach(raw_stopped, self._stopped_seen, now))
        self._stopped_seen = len(raw_stopped)

    @staticmethod
    def _attach(events: list[dict], seen: int, now: float) -> list[dict]:
        attached = []
        for event in events[seen:]:
            copy = dict(event)
            copy["t_mono"] = now
            attached.append(copy)
        return attached


# ---- UI 驱动（全部输入都过 Win32 前台 / 焦点校验） ----
def click_probe(backend: win32.Win32, hwnd: int, pid: int) -> None:
    """在目标窗口右下角做一次无害点击，证明鼠标通道也只打给自己。"""
    width, height = backend.client_rect(hwnd)
    backend.click_client(hwnd, pid, max(2, width - 8), max(2, height - 8))


def login(backend: win32.Win32, hwnd: int, pid: int, base_url: str,
          password: str) -> None:
    backend.send_ctrl(hwnd, pid, ord("N"))
    time.sleep(0.9)
    backend.send_text(hwnd, pid, base_url)
    time.sleep(0.2)
    backend.send_vk(hwnd, pid, win32.VK_TAB)
    time.sleep(0.2)
    backend.send_text(hwnd, pid, USER_NAME)
    time.sleep(0.2)
    backend.send_vk(hwnd, pid, win32.VK_TAB)
    time.sleep(0.2)
    backend.send_text(hwnd, pid, password)
    time.sleep(0.2)
    backend.send_vk(hwnd, pid, win32.VK_RETURN)


def search_item(backend: win32.Win32, hwnd: int, pid: int) -> None:
    backend.send_ctrl(hwnd, pid, ord("F"))
    time.sleep(0.5)
    backend.send_text(hwnd, pid, ITEM_NAME)
    time.sleep(0.5)
    backend.send_vk(hwnd, pid, win32.VK_RETURN)
    time.sleep(1.0)


def open_result(backend: win32.Win32, hwnd: int, pid: int) -> None:
    """搜索页焦点到结果网格第一张卡，Enter 打开详情。"""
    backend.send_vk(hwnd, pid, win32.VK_DOWN)
    time.sleep(0.3)
    backend.send_vk(hwnd, pid, win32.VK_RETURN)


def stop_playback(backend: win32.Win32, hwnd: int, pid: int) -> None:
    try:
        backend.send_vk(hwnd, pid, win32.VK_ESCAPE)
    except (win32.FocusBlocked, win32.WindowGone, win32.Win32Error):
        # 收尾路径不阻塞；会话是否 Stopped 由证据判定。
        pass


def build_sample(image: dict, method: str, video: tuple[int, int],
                 palette: list[dict], phase_ms: int, position_ms: int,
                 foreground_owned: bool) -> dict:
    width = int(image["width"])
    height = int(image["height"])
    rgb = window_probe.decode_bgra(image["pixels"], width, height)
    colors = window_probe.quadrant_samples(rgb, (width, height), video)
    classified = window_probe.classify_sample(colors, palette)
    picture = window_probe.video_picture_rect((width, height), video)
    metrics = window_probe.image_metrics(rgb, picture)
    phase = window_probe.phase_for(position_ms, phase_ms)
    return {
        "t_offset_ms": 0,
        "position_ms": int(position_ms),
        "phase": int(phase),
        "phase_usable": bool(window_probe.phase_is_usable(position_ms, phase_ms)),
        "window": [width, height],
        "video": [int(video[0]), int(video[1])],
        "capture": method,
        "foreground_owned": bool(foreground_owned),
        "nonblack_ratio": metrics["nonblack_ratio"],
        "mean_luma": metrics["mean_luma"],
        "variance": metrics["variance"],
        "unique_colors": metrics["unique_colors"],
        "colors": {name: [round(value, 1) for value in values]
                   for name, values in colors.items()},
        "classified": classified,
        "capture_ok": True,
    }


def probe_fixture_auth(base_url: str) -> dict:
    """不带令牌探一次 `/Users/Me`；只记录是否 401，不记录 URL。"""
    request = urllib.request.Request(base_url.rstrip("/") + "/Users/Me")
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(request, timeout=5) as response:
            return {"rejected_unauthenticated": response.status != 401}
    except urllib.error.HTTPError as error:
        try:
            error.close()
        except OSError:
            pass
        return {"rejected_unauthenticated": error.code == 401}
    except (OSError, urllib.error.URLError):
        return {"rejected_unauthenticated": False}


def run_smoke(args: argparse.Namespace) -> dict:
    binary = pathlib.Path(args.binary).expanduser().resolve()
    capability_info = capability(str(binary))
    if not capability_info["supported"]:
        raise Blocked("；".join(capability_info["reasons"]))

    manifest = json.loads(MANIFEST.read_text(encoding="utf-8"))
    if sha256_file(CLIP) != manifest["sha256"]:
        raise SetupError("签入的 clip.mp4 与 manifest 的 sha256 不一致（素材被改过？）")

    workroot = make_workroot(args.work_dir)
    try:
        os.chmod(workroot, 0o700)
    except OSError:
        pass
    session = Session(binary, workroot, keep=args.keep)
    started = time.monotonic()
    failure: str | None = None
    failure_stage = ""
    samples: list[dict] = []
    capture_failures = 0
    capture_method = ""
    foreground_owned = True
    focus_owned = True
    window_info: dict = {}
    event_log: EventLog | None = None
    hwnd = 0
    pid = 0
    backend: win32.Win32 | None = None
    fixture_probe = {"rejected_unauthenticated": False}

    try:
        session.start_fixture()
        event_log = EventLog(session)
        session.start_app()
        if session.app_proc is None:
            raise SetupError("Nova 进程没有启动")
        pid = int(session.app_proc.pid)
        backend = win32.Win32()
        polled = wait_for(
            lambda: window_probe.choose_main_window(
                backend.windows_of_pid(pid), pid, backend.desktop_hwnds),
            WINDOW_TIMEOUT_S, "等待被测窗口出现",
            interval=0.2, process=session.app_proc, log_path=session.app_log)
        hwnd = int(polled["hwnd"])
        window_info = {
            "pid_owned": True,
            "hwnd_is_desktop": bool(backend.is_desktop(hwnd)),
            "foreground_owned": False,
            "focus_owned": False,
            "capture_failures": 0,
            "client": [int(polled["client_w"]), int(polled["client_h"])],
        }
        if window_info["hwnd_is_desktop"]:
            raise Blocked("选中的 HWND 是桌面 / Shell 窗口，拒绝继续")
        state = backend.ensure_foreground(hwnd, pid)
        window_info["foreground_owned"] = bool(state["foreground_owned"])
        window_info["focus_owned"] = bool(state["focus_owned"])

        # 先证明「抓目标窗口」这条证据链可用；全黑/透明就 blocked，而不是把
        # 「抓不到」误判成「视频没播」。
        probe_image = None
        probe_metrics = {}
        last_error = ""
        for _ in range(4):
            try:
                probe_image = backend.capture_window(hwnd, pid)
                rgb = window_probe.decode_bgra(
                    probe_image["pixels"], probe_image["width"],
                    probe_image["height"])
                usable, probe_metrics = window_probe.capture_usable(rgb)
                if usable:
                    capture_method = probe_image["method"]
                    break
                last_error = (f"method={probe_image['method']} "
                              f"nonblack={probe_metrics['nonblack_ratio']} "
                              f"variance={probe_metrics['variance']}")
            except (win32.Win32Error, win32.WindowGone) as error:
                last_error = type(error).__name__
            time.sleep(0.5)
        if probe_image is None or not capture_method:
            raise Blocked(
                "采不到目标窗口像素（PrintWindow / GetDC(hwnd)+BitBlt 都拿不到内容）："
                f"{last_error or '窗口未渲染'}。可能是无交互桌面、缺少 OpenGL 3.2、"
                "窗口被最小化 / DWM 隐藏。不会用全桌面截图兜底。")

        # 鼠标通道：一次无害点击；任何时刻发现前台不是本 PID 都会 blocked。
        click_probe(backend, hwnd, pid)

        login(backend, hwnd, pid, session.base_url, session.password)
        wait_for(
            lambda: session.fixture.summary().get("auth", {}).get("successes", 0) >= 1,
            60, "界面登录", interval=0.2, process=session.app_proc,
            log_path=session.app_log)
        time.sleep(0.8)

        def catalog_ready():
            summary = session.fixture.summary()
            requests = summary.get("requests") or {}
            return (requests.get("views", 0) >= 1
                    and requests.get("items", 0) >= 1)

        wait_for(catalog_ready, 60, "同步媒体库 / 条目", interval=0.2,
                 process=session.app_proc, log_path=session.app_log)

        items_before = int(
            (session.fixture.summary().get("requests") or {}).get("items", 0))
        search_item(backend, hwnd, pid)
        wait_for(
            lambda: int((session.fixture.summary().get("requests") or {})
                        .get("items", 0)) > items_before,
            20, "搜索结果", interval=0.2, process=session.app_proc,
            log_path=session.app_log)
        open_result(backend, hwnd, pid)
        wait_for(
            lambda: session.fixture.summary().get("catalog", {}).get("entry_lookups", 0) >= 1,
            20, "打开条目详情", interval=0.2, process=session.app_proc,
            log_path=session.app_log)
        time.sleep(0.8)
        # 详情页的 Enter = 播放（焦点 0 是「▶ 播放」/ 电影 hero 按钮）。
        backend.send_vk(hwnd, pid, win32.VK_RETURN)

        def started_event():
            assert event_log is not None
            event_log.poll()
            return next((event for event in event_log.started
                         if event.get("item_id") == ITEM_ID), None)

        started_info = wait_for(started_event, 40, "播放会话 Started",
                                interval=0.1, process=session.app_proc,
                                log_path=session.app_log)
        window_info["foreground_owned"] = True
        window_info["focus_owned"] = True
        _ = started_info

        # 暂停一次，拿一条**真实位置**的服务端回执当锚点；再恢复播放。
        time.sleep(0.9)
        backend.send_vk(hwnd, pid, win32.VK_SPACE)

        def pause_event():
            assert event_log is not None
            event_log.poll()
            return next((event for event in reversed(event_log.progress)
                         if event.get("paused")
                         and event.get("position_ms") is not None), None)

        pause = wait_for(pause_event, 6, "暂停回执", interval=0.1,
                         process=session.app_proc, log_path=session.app_log)
        resume_at = time.monotonic()
        backend.send_vk(hwnd, pid, win32.VK_SPACE)

        def resume_event():
            assert event_log is not None
            event_log.poll()
            return next((event for event in reversed(event_log.progress)
                         if not event.get("paused")
                         and event.get("t_mono", 0) >= resume_at), None)

        try:
            resumed = wait_for(resume_event, 2, "恢复回执", interval=0.1,
                               process=session.app_proc,
                               log_path=session.app_log)
            anchor = {"t_mono": float(resumed["t_mono"]),
                      "position_ms": int(resumed.get("position_ms") or 0),
                      "paused": False}
        except StepError:
            anchor = {"t_mono": resume_at,
                      "position_ms": int(pause.get("position_ms") or 0),
                      "paused": False}

        # 控制层自动隐藏（3.2s）后再采样，避免底部渐变 / 按钮盖住下两个象限。
        time.sleep(CONTROL_HIDE_DELAY_S)

        duration_ms = int(manifest["duration_ms"])
        phase_ms = int(manifest["phase_ms"])
        palette = manifest["palette"]
        video = (int(manifest["width"]), int(manifest["height"]))
        sample_deadline = time.monotonic() + 12
        while time.monotonic() < sample_deadline:
            cycle_start = time.monotonic()
            now = cycle_start
            position = window_probe.estimate_position(anchor, now, duration_ms)
            if position >= duration_ms - 800:
                break
            state = backend.ensure_foreground(hwnd, pid)
            foreground_owned = foreground_owned and bool(state["foreground_owned"])
            focus_owned = focus_owned and bool(state["focus_owned"])
            try:
                image = backend.capture_window(hwnd, pid)
                captured_at = time.monotonic()
                position = window_probe.estimate_position(
                    anchor, captured_at, duration_ms)
                sample = build_sample(image, image["method"], video, palette,
                                      phase_ms, position,
                                      bool(state["foreground_owned"]))
                sample["t_offset_ms"] = int(round(
                    (captured_at - started) * 1000))
                samples.append(sample)
                capture_method = capture_method or image["method"]
            except (win32.Win32Error, ValueError) as error:
                capture_failures += 1
                failure = failure or f"窗口抓取失败：{type(error).__name__}"
                failure_stage = failure_stage or "capture"
            except win32.WindowGone:
                raise StepError("采样期间被测窗口消失")
            elapsed = time.monotonic() - cycle_start
            time.sleep(max(0.05, CAPTURE_INTERVAL_S - elapsed))

        stop_playback(backend, hwnd, pid)

        def stopped_event():
            assert event_log is not None
            event_log.poll()
            return next((event for event in event_log.stopped
                         if event.get("item_id") == ITEM_ID), None)

        try:
            wait_for(stopped_event, 10, "会话 Stopped", interval=0.1,
                     process=session.app_proc, log_path=session.app_log)
        except StepError as error:
            failure = failure or str(error)
            failure_stage = failure_stage or "session"
    except Blocked:
        raise
    except SetupError:
        raise
    except (StepError, win32.FocusBlocked, win32.WindowGone,
            win32.Win32Error) as error:
        failure = failure or session.redact(str(error))
        failure_stage = failure_stage or "drive"
    finally:
        # 无令牌探针必须在夹具停止前做；它只记录「是否 401」，不写 URL。
        if session.fixture is not None and session.base_url:
            try:
                fixture_probe = probe_fixture_auth(session.base_url)
            except OSError:
                fixture_probe = {"rejected_unauthenticated": False}
        session.stop_app()
        summary = session.stop_fixture()

    try:
        return _finalize(args, session, workroot, binary, capability_info,
                         summary, samples, capture_failures, capture_method,
                         foreground_owned, focus_owned, window_info, failure,
                         failure_stage, started, manifest, fixture_probe)
    finally:
        report_path = (pathlib.Path(args.report).expanduser().resolve()
                       if args.report else None)
        session.close(preserve=report_path)


def _finalize(args, session: Session, workroot: pathlib.Path,
              binary: pathlib.Path, capability_info: dict, summary: dict,
              samples: list[dict], capture_failures: int, capture_method: str,
              foreground_owned: bool, focus_owned: bool, window_info: dict,
              failure: str | None, failure_stage: str, started: float,
              manifest: dict, fixture_probe: dict) -> dict:
    secrets_ = session.secrets()
    leaks = isolation.scrub_artifacts(workroot, secrets_)
    if leaks.get("hits"):
        # scrub_artifacts 已经整目录删除；--keep 也不保留。
        session.keep = False

    public_fixture = _public_fixture(summary)
    env = session.app_env
    allowed_nova = {"NOVA_DATA_DIR", "NOVA_CREDENTIALS", "NOVA_LOG"}
    inherited_nova = any(name.upper().startswith("NOVA_")
                         and name.upper() not in allowed_nova for name in env)
    forbidden_proxy = any(
        name.upper() in {"HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "FTP_PROXY"}
        for name in env)
    isolation_report = {
        "data_dir_within_workroot": isolation.path_inside(
            env.get("NOVA_DATA_DIR", ""), workroot),
        "home_within_workroot": (isolation.path_inside(env.get("HOME", ""), workroot)
                                 and isolation.path_inside(
                                     env.get("USERPROFILE", ""), workroot)),
        "temp_within_workroot": isolation.path_inside(env.get("TEMP", ""), workroot),
        "credentials": env.get("NOVA_CREDENTIALS", ""),
        "env_scrubbed": not inherited_nova and not forbidden_proxy,
        "debug_socket_used": False,
        "base_url_loopback": isolation.loopback_url(session.base_url),
        "inherited_nova_env": inherited_nova,
    }
    platform_report = {
        "system": platform_mod.system(),
        "session_id_nonzero": bool(capability_info.get("session_id_nonzero")),
        "interactive_desktop": bool(capability_info.get("interactive_desktop")),
        "opengl_dll": bool(capability_info.get("opengl_dll")),
        "capture_method": capture_method,
        "desktop_capture_used": False,
        "foreground_verified": bool(foreground_owned and focus_owned),
    }
    window_info = dict(window_info)
    window_info["foreground_owned"] = bool(
        window_info.get("foreground_owned") and foreground_owned)
    window_info["focus_owned"] = bool(
        window_info.get("focus_owned") and focus_owned)
    window_info["capture_failures"] = int(capture_failures)
    run = {
        "binary": {
            "version": capability_info.get("binary", {}).get("version", ""),
            "sha256": capability_info.get("binary", {}).get("sha256", ""),
        },
        "platform": platform_report,
        "isolation": isolation_report,
        "window": window_info,
        "fixture_probe": fixture_probe,
        "leaks": leaks,
        "elapsed_s": round(time.monotonic() - started, 1),
    }
    if failure:
        run["failure"] = {"stage": failure_stage or "drive",
                          "reason": session.redact(report_failure(failure))}
    expect = {
        "item_id": ITEM_ID,
        "library_id": LIBRARY_ID,
        "video": [int(manifest["width"]), int(manifest["height"])],
        "phase_ms": int(manifest["phase_ms"]),
        "palette": manifest["palette"],
        "duration_ms": int(manifest["duration_ms"]),
        "clip_bytes": int(manifest["bytes"]),
        "clip_sha256": manifest["sha256"],
    }
    verdict = evidence.evaluate(run, public_fixture, samples, expect)
    if failure:
        verdict["passed"] = False
        safe_failure = session.redact(report_failure(failure))
        if safe_failure not in verdict["reasons"]:
            verdict["reasons"].append(safe_failure)
    report = {
        "schema": REPORT_SCHEMA,
        "verdict": verdict,
        "run": run,
        "fixture": public_fixture,
        "samples": samples,
        "expect": expect,
    }
    report_path = ""
    if args.report:
        path = pathlib.Path(args.report).expanduser().resolve()
        report_mod.write_report(path, report, secrets_, workroot)
        report_path = str(path)
    elif args.keep and workroot.exists():
        path = workroot / "evidence.json"
        report_mod.write_report(path, report, secrets_, workroot)
        report_path = str(path)
    return {"report": report, "path": report_path}


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(
        prog="nova-windows-smoke",
        description="Windows 无调试端口的 Nova 桌面验收（只抓目标窗口、只向目标 PID 发输入）")
    sub = parser.add_subparsers(dest="command", required=True)

    cap = sub.add_parser("capability", help="报告当前机器能否做 Windows 桌面验收")
    cap.add_argument("--binary", default="")

    run = sub.add_parser("run", help="跑一次 Windows 桌面验收")
    run.add_argument("--binary", required=True,
                     help="解压后的最终包 nova-desktop.exe")
    run.add_argument("--work-dir", default="", help="把临时产物放到这个空目录里")
    run.add_argument("--report", default="", help="把证据 JSON 写到这个路径")
    run.add_argument("--keep", action="store_true",
                     help="保留临时目录（只含产品日志 / DB，不含截图）")

    args = parser.parse_args(argv)
    if args.command == "capability":
        info = capability(args.binary or None)
        print(json.dumps(info, ensure_ascii=False, indent=2))
        return EXIT_PASS if info["supported"] else EXIT_BLOCKED

    try:
        result = run_smoke(args)
    except Blocked as error:
        print(json.dumps({"ok": False, "blocked": True, "reason": str(error)},
                         ensure_ascii=False, indent=2), file=sys.stderr)
        return EXIT_BLOCKED
    except SetupError as error:
        print(json.dumps({"ok": False, "setup_error": True, "reason": str(error)},
                         ensure_ascii=False, indent=2), file=sys.stderr)
        return EXIT_SETUP
    except report_mod.ReportNotSafe as error:
        print(json.dumps({"ok": False, "evidence_error": True,
                          "reason": f"证据未写入：{error}"},
                         ensure_ascii=False, indent=2), file=sys.stderr)
        return EXIT_EVIDENCE
    except (OSError, win32.Win32Error) as error:
        print(json.dumps({"ok": False, "setup_error": True,
                          "reason": f"{type(error).__name__}: {error}"},
                         ensure_ascii=False, indent=2), file=sys.stderr)
        return EXIT_SETUP

    report = result["report"]
    verdict = report["verdict"]
    run = report["run"]
    print(f"nova windows smoke — {run['platform']['system']} / "
          f"{run['platform']['capture_method']} / {run['binary']['version']}")
    print(f"binary sha256={run['binary']['sha256']} "
          f"elapsed={run['elapsed_s']}s")
    checks = verdict["checks"]
    passed_checks = sum(1 for item in checks if item["ok"])
    print(f"{'PASS' if verdict['passed'] else 'FAIL'} "
          f"({passed_checks}/{len(checks)} checks)")
    for item in checks:
        mark = "ok  " if item["ok"] else "FAIL"
        print(f"  [{mark}] {item['id']}: {item['detail']}")
    for reason in verdict["reasons"]:
        print(f"  reason: {reason}")
    if result["path"]:
        print(f"evidence: {result['path']}")
    return EXIT_PASS if verdict["passed"] else EXIT_EVIDENCE


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
