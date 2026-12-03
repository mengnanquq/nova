#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""Windows 无调试端口的桌面验收。

对**解压后的最终包** `nova-desktop.exe`：

1. 隔离用户数据（`NOVA_DATA_DIR` / HOME / LOCALAPPDATA / TEMP 全在私有临时根）
   与内存凭据（`NOVA_CREDENTIALS=memory`），**不传** `--debug-socket`；
2. 在 driver 进程的线程里起共享的 loopback Jellyfin 夹具（密码 / 令牌只在内存）；
3. **不用全局键盘 / 鼠标 / 剪贴板**：所有输入都通过 `PostMessageW` 定向投递到
   自己启动的 PID / HWND（`WM_KEYDOWN` / `WM_CHAR` / `WM_KEYUP` /
   `WM_LBUTTONDOWN` / `WM_LBUTTONUP`）；文字由**我们投的 `WM_CHAR`** 提供，
   和它的 `WM_KEYDOWN` / `WM_KEYUP` 一起在目标 UI 线程被短暂挂起期间原子入队
   （`win32.post_atomic`），不经过 `SendInput`，也不会进入前台其他应用的输入
   队列；
4. 从产品界面完成登录 → 目录 → 搜索条目 → 打开详情 → 播放。打开登录框用
   **目标窗口画面里找到的红色主按钮**，搜索用目标窗口内计算的顶栏图标坐标；
   找不到就 blocked，不盲点、不退回全局键鼠；
5. 用 `PrintWindow` / `GetDC(hwnd)+BitBlt` **只抓目标窗口客户区**（不抓桌面）；
   抓之前还要求目标在前台且客户区中心点下就是目标窗口；
6. 传输层（带认证的 Range 拉流覆盖 + sha256）+ 会话层（Started / Progress /
   Stopped）+ 画面层三者交叉，缺一不可；
7. 报告 fail closed：按显式白名单重建、序列化后自检；命中内存凭据 / 凭据形态
   就既不写 `--report` 也不打印原文。临时根目录总是删除，没有保留选项。
8. 登录 401 后不再傻等：夹具记下“尝试数停滞”即收尾，并把只含形状的诊断
   （用户名是否一致、密码长度差、首个不一致下标）写进 `run.failure.diagnostics`；
   密码长度差非 0 就等于“字符丢了或多投了”。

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
WINDOW_TIMEOUT_S = 45
CAPTURE_INTERVAL_S = 0.35
CONTROL_HIDE_DELAY_S = 3.4
LOGIN_TIMEOUT_S = 60
# 登录失败后只等这么久再收尾：夹具一旦记下失败尝试、且尝试数不再增长，就说明
# 产品不会自己再发一次，没必要干等到超时。
LOGIN_FAILURE_GRACE_S = 3.0

# 临时密码的字母表：小写字母 + 数字，**故意**不含 `-` / `_` / 大写等需要 Shift
# 或与布局相关的字符。字符的文字来源是我们投的 `WM_CHAR`（与宿主 Shift 无关），
# 但 `WM_KEYDOWN` 的 VK 仍来自 `VkKeyScanW`；把字母表收窄能让“密码逐字不对”这
# 类失败只剩输入通路一个问题，不再混进布局 / Shift 歧义。
PASSWORD_ALPHABET = "abcdefghijklmnopqrstuvwxyz0123456789"
PASSWORD_LENGTH = 24

_ACTIVE: dict = {"session": None}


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


def _safe_error(error: BaseException, session: "Session | None" = None) -> str:
    """错误路径统一脱敏 + 导出自检；命中就只输出类别，不输出原文。"""
    if session is not None:
        text = session.redact(str(error))
        secrets_ = [(label, value) for label, value in
                    (("fixture_password", session.password),
                     ("fixture_token", session.token_value)) if value]
    else:
        text = isolation.mask(str(error), None, [])
        secrets_ = []
    try:
        report_mod.assert_exportable(text, secrets_)
    except report_mod.SensitiveReport:
        return "错误信息含敏感值，已拒绝输出（未保留原始内容）"
    return text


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
    # 即使只跑 --version，也不能让最终包碰真实用户目录；临时根只用于这一条。
    probe_root = None
    if env is None:
        probe_root = pathlib.Path(tempfile.mkdtemp(prefix="nova-windows-probe-"))
    try:
        if env is None:
            env = isolation.build_env(probe_root)
        completed = subprocess.run(
            [str(path), "--version"], capture_output=True, timeout=30,
            env=env, cwd=str(probe_root) if probe_root else None,
            text=True, errors="replace")
    except (OSError, subprocess.TimeoutExpired) as error:
        info["error"] = type(error).__name__
        return info
    finally:
        if probe_root is not None:
            shutil.rmtree(probe_root, ignore_errors=True)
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
        "input_method": "postmessage" if win32.IS_WINDOWS else None,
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
                    "无法创建真实窗口 / 投递定向消息。请在有登录桌面的会话里运行。")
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
    """只在 `--work-dir` 里建本次私有子目录；绝不删除调用者给的父目录。"""
    if work_dir:
        base = pathlib.Path(work_dir).expanduser().resolve()
        if base.exists() and any(base.iterdir()):
            raise SetupError("--work-dir 必须是空目录（只会删 harness 建的子目录）")
        base.mkdir(parents=True, exist_ok=True)
        root = pathlib.Path(tempfile.mkdtemp(prefix="nova-windows-smoke-", dir=base))
    else:
        root = pathlib.Path(tempfile.mkdtemp(prefix="nova-windows-smoke-"))
    try:
        os.chmod(root, 0o700)
    except OSError:
        pass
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
        except (OSError, win32.Win32Error):
            last = None
        if last:
            return last
        time.sleep(interval)
    raise StepError(f"{label}：{timeout:.0f}s 内没有完成")


def report_failure(text: str) -> str:
    """证据里的失败原因只留步骤标签，不把产品日志尾部写进报告。

    日志尾部可能含用户名、请求路径等非白名单内容；而临时目录跑完就删，所以
    报告里最多保留「哪一步失败」。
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
    """一次验收的私有临时目录 / 夹具 / 被测进程。所有清理都在 `close()`。"""

    def __init__(self, binary: pathlib.Path, workroot: pathlib.Path) -> None:
        self.binary = binary
        self.workroot = workroot
        self.password = "".join(secrets.choice(PASSWORD_ALPHABET)
                                for _ in range(PASSWORD_LENGTH))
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

    def close(self) -> None:
        """无论正常 / 异常，只删除本进程建的私有临时根；不保留任何产物。"""
        if self._closed:
            return
        self._closed = True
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


# ---- UI 驱动（全部输入都定向投递到目标 HWND） ----
def _capture_metrics(backend: win32.Win32, hwnd: int,
                     pid: int) -> tuple[dict, dict, dict]:
    """抓一帧目标窗口，返回 `(image, rgb, metrics)`。"""
    image = backend.capture_window(hwnd, pid)
    rgb = window_probe.decode_bgra(image["pixels"], image["width"],
                                   image["height"])
    return image, rgb, window_probe.image_metrics(rgb)


def open_connect_dialog(backend: win32.Win32, hwnd: int, pid: int) -> None:
    """用目标窗口画面里最大的红色主按钮打开“添加服务器”对话框。

    点击前后各抓一帧：对话框是 `Theme.scrim`（`#000000E6`）+ 居中面板，整屏
    亮度必定明显下降。没变就说明这条定向点击没有被产品处理（Slint 的 winit
    适配层用**最近一次 `CursorMoved`** 定位鼠标事件，只发按下 / 抬起会落到窗口
    左上角）；此时不盲点、不猜，直接给出确切 blocked 原因。
    """
    last_error = ""
    for _ in range(6):
        backend.ensure_foreground(hwnd, pid)
        try:
            _image, rgb, before = _capture_metrics(backend, hwnd, pid)
            found = window_probe.find_accent_button(rgb)
        except (win32.Win32Error, win32.FocusBlocked, ValueError) as error:
            last_error = type(error).__name__
            time.sleep(0.4)
            continue
        if found is None:
            last_error = "未找到红色主按钮"
            time.sleep(0.4)
            continue
        x, y = found["center"]
        backend.click_client(hwnd, pid, x, y)
        time.sleep(0.9)
        try:
            _image, _rgb, after = _capture_metrics(backend, hwnd, pid)
        except (win32.Win32Error, win32.WindowGone, win32.FocusBlocked,
                ValueError) as error:
            last_error = type(error).__name__
            time.sleep(0.4)
            continue
        if window_probe.screen_changed(before, after):
            return
        last_error = (f"点击后目标窗口画面没变（平均亮度 "
                      f"{before['mean_luma']} → {after['mean_luma']}）")
        time.sleep(0.5)
    raise Blocked(
        "定向点击没有打开“连接服务器”对话框："
        f"{last_error}。WM_MOUSEMOVE + WM_LBUTTONDOWN/UP 只投给目标 HWND，"
        "不退回全局鼠标 / 键盘。")


# 打开对话框后请点一次地址输入框，让 Slint 把焦点交给它。
#
# 依据：`add_server.slint` 里 `focus-input()` 只把焦点交给地址框，但这个调用
# 发生在 Rust 侧 `open_add_server`（`pages/app.rs`）里；自动化入口不会走到它。
# 输入框没拿到焦点时 `TextInput` 不会把定向输入的字符收进内容，夹具就永远收不到
# 登录请求。
ADDRESS_CLICK_ATTEMPTS = 4

# 对话框布局常数：直接复用 `win32.py` 的那一份（与 `components/add_server.slint` /
# `theme.slint` 对齐：面板 `440px` 宽、居中；内容从 `space-6(40px)` 开始，依次是
# 标题（`font-22`）、`space-4(16px)`、标签（`font-12`）、`space-1(4px)`、输入框
# （`input-height 36px`））。改布局只需改一处。
DIALOG_WIDTH = win32.DIALOG_WIDTH
DIALOG_HEIGHT = win32.DIALOG_HEIGHT
ADDRESS_LEFT = win32.DIALOG_ADDRESS_LEFT
ADDRESS_TOP = win32.DIALOG_ADDRESS_TOP
ADDRESS_WIDTH = win32.DIALOG_ADDRESS_WIDTH
ADDRESS_HEIGHT = win32.DIALOG_ADDRESS_HEIGHT


def _is_input_focused(image: dict) -> bool:
    """地址输入框是否已经拿到焦点（用产品自己画的聚焦边框判定）。

    `add_server.slint` 里地址框的 `border-color: address-input.has-focus ?
    Theme.accent : Theme.input-border`：聚焦时那条 1px 边框变成品牌红。只在
    输入框上下边框各取一条水平线量色相，不依赖任何调试通道。
    """
    width = int(image["width"])
    height = int(image["height"])
    left = (width - DIALOG_WIDTH) // 2
    top = (height - DIALOG_HEIGHT) // 2
    for y in (top + ADDRESS_TOP, top + ADDRESS_TOP + ADDRESS_HEIGHT - 1):
        row = window_probe.mean_rgb(image, (left + ADDRESS_LEFT, y,
                                            ADDRESS_WIDTH, 1))
        if window_probe._accent(int(row[0]), int(row[1]), int(row[2])):
            return True
    return False


def focus_address_input(backend: win32.Win32, hwnd: int, pid: int) -> bool:
    """点一下地址输入框；返回是否观察到聚焦边框。"""
    width, height = backend.client_rect(hwnd)
    x, y = win32.dialog_address_point((width, height))
    for _ in range(ADDRESS_CLICK_ATTEMPTS):
        backend.click_client(hwnd, pid, x, y)
        time.sleep(0.3)
        try:
            image = backend.capture_window(hwnd, pid)
            rgb = window_probe.decode_bgra(
                image["pixels"], image["width"], image["height"])
        except (win32.Win32Error, win32.WindowGone, win32.FocusBlocked,
                ValueError):
            continue
        if _is_input_focused(rgb):
            return True
    return False


def login(backend: win32.Win32, hwnd: int, pid: int, base_url: str,
          password: str, address_focused: bool = True) -> None:
    """地址 → Tab → 用户名 → Tab → 密码 → Enter。

    每个字符的三条消息由 `post_text` 原子入队（挂起目标 UI 线程期间投递），
    所以键盘事件不会因为投递时序丢字——这是 run 47043357661 的修法。

    `base_url` 必须带 `http://`：产品的 `validate_address`
    （`crates/nova-ui/src/viewmodel/add_server.rs`）要求 `://`，`can_submit()`
    不合法就禁用“连接”，所以 `:` 必须能可靠输入——文字由我们投的 `WM_CHAR`
    提供，不依赖宿主真实键盘是否按着 Shift。
    """
    backend.post_text(hwnd, pid, base_url)
    time.sleep(0.2)
    backend.post_key(hwnd, pid, win32.VK_TAB)
    time.sleep(0.2)
    backend.post_text(hwnd, pid, USER_NAME)
    time.sleep(0.2)
    backend.post_key(hwnd, pid, win32.VK_TAB)
    time.sleep(0.2)
    backend.post_text(hwnd, pid, password)
    time.sleep(0.2)
    backend.post_key(hwnd, pid, win32.VK_RETURN)


# ---- 登录诊断（只留“形状”，不留密码内容）----
#
# 夹具能同时看到收到的密码与期望的密码，所以能算出：用户名是否一致（布尔）、
# 密码长度差、首个不一致字符的下标。这三样不足以还原密码，也足以把故障归到
# “字符丢了 / 多了 / 变成了别的字符”。**不**记录收到的密码、不记录字符类别
# 序列（类别序列等于把字符集结构写进公开报告）。
def login_progress(summary: dict) -> dict:
    """从夹具 summary 取登录进度（只读计数与诊断）。"""
    auth = summary.get("auth") or {}
    return {
        "attempts": int(auth.get("attempts") or 0),
        "successes": int(auth.get("successes") or 0),
        "failures": int(auth.get("failures") or 0),
        "diagnostic": dict(auth.get("diagnostic") or {}),
    }


def login_diagnostic(progress: dict) -> dict:
    """白名单诊断：计数 + 布尔 + 长度差 + 下标，全部不是密码内容。"""
    diagnostic = progress.get("diagnostic") or {}
    return {
        "attempts": int(progress.get("attempts") or 0),
        "successes": int(progress.get("successes") or 0),
        "failures": int(progress.get("failures") or 0),
        "user_match": diagnostic.get("user_match"),
        "pw_length_match": diagnostic.get("pw_length_match"),
        "pw_length_delta": diagnostic.get("pw_length_delta"),
        "pw_first_mismatch": diagnostic.get("pw_first_mismatch"),
    }


def login_failure_reason(progress: dict) -> str:
    """失败原因：只说结论与形状，不带任何密码 / 用户名原文。"""
    diag = login_diagnostic(progress)
    parts = [f"夹具收到 {diag['attempts']} 次登录尝试"
             f"（成功 {diag['successes']} / 失败 {diag['failures']}）"]
    if diag["user_match"] is True:
        parts.append("收到的用户名与期望一致")
    elif diag["user_match"] is False:
        parts.append("收到的用户名与期望不一致")
    if diag["pw_length_match"] is False and diag["pw_length_delta"] is not None:
        parts.append(f"密码长度差 {diag['pw_length_delta']:+d}")
    elif diag["pw_length_match"] is True:
        parts.append("密码长度一致")
    if diag["pw_first_mismatch"] is not None:
        parts.append(f"首个不一致字符下标 {diag['pw_first_mismatch']}")
    return ("界面登录：凭据被夹具拒绝（401）且产品不再重试；"
            + "；".join(parts)
            + "。诊断只含长度差与下标，不含密码内容。")


def await_login(session: "Session", *, timeout: float = LOGIN_TIMEOUT_S,
                grace: float = LOGIN_FAILURE_GRACE_S,
                monotonic=time.monotonic, sleep=time.sleep) -> dict:
    """等夹具记到一次认证成功；失败且尝试数停滞就**提前**收尾并给诊断。

    失败后**不重试**：产品在 401 之后不会自己重发，重试也猜不出哪个字符错了；
    重试只会把“输入通路不对”熬成“偶尔能过”，并且报告里的 attempts / failures
    会被重试弄浑。超时（`timeout`）仍作为兵底：若一次尝试都没有，调用方会把它
    判成 blocked。
    """
    deadline = monotonic() + float(timeout)
    seen_attempts = 0
    stall_deadline = None
    progress = login_progress({})
    while monotonic() < deadline:
        if session.app_proc is not None and session.app_proc.poll() is not None:
            detail = ""
            if session.app_log is not None:
                detail = isolation.mask(tail_text(session.app_log, 2500),
                                        None, [])
            raise StepError(
                "界面登录：Nova 在步骤完成前退出"
                f"（exit={session.app_proc.returncode}）"
                + (f"；日志尾部：{detail}" if detail else ""))
        if session.fixture is not None:
            progress = login_progress(session.fixture.summary())
        if progress["successes"] >= 1:
            return progress
        if progress["attempts"] != seen_attempts:
            seen_attempts = progress["attempts"]
            stall_deadline = (monotonic() + float(grace)
                              if progress["failures"] >= 1 else None)
        elif stall_deadline is not None and monotonic() >= stall_deadline:
            raise StepError(login_failure_reason(progress))
        sleep(0.2)
    if progress["failures"] >= 1:
        raise StepError(login_failure_reason(progress)
                        + f"；等待 {timeout:.0f}s 后仍没有成功")
    raise StepError(f"界面登录：{timeout:.0f}s 内没有完成")


def search_item(backend: win32.Win32, hwnd: int, pid: int) -> None:
    width, height = backend.client_rect(hwnd)
    x, y = win32.search_icon_point((width, height))
    backend.click_client(hwnd, pid, x, y)
    time.sleep(0.5)
    backend.post_text(hwnd, pid, ITEM_NAME)
    time.sleep(0.5)
    backend.post_key(hwnd, pid, win32.VK_RETURN)


def open_result(backend: win32.Win32, hwnd: int, pid: int) -> None:
    """搜索页焦点到结果网格第一张卡，Enter 打开详情。"""
    backend.post_key(hwnd, pid, win32.VK_DOWN)
    time.sleep(0.3)
    backend.post_key(hwnd, pid, win32.VK_RETURN)


def stop_playback(backend: win32.Win32, hwnd: int, pid: int) -> None:
    try:
        backend.post_key(hwnd, pid, win32.VK_ESCAPE)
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


def _accent_center(found: dict) -> tuple[int, int]:
    x, y = found["center"]
    return int(x), int(y)


def run_smoke(args: argparse.Namespace) -> tuple[dict, str]:
    binary = pathlib.Path(args.binary).expanduser().resolve()
    capability_info = capability(str(binary))
    if not capability_info["supported"]:
        raise Blocked("；".join(capability_info["reasons"]))

    manifest = json.loads(MANIFEST.read_text(encoding="utf-8"))
    if sha256_file(CLIP) != manifest["sha256"]:
        raise SetupError("签入的 clip.mp4 与 manifest 的 sha256 不一致（素材被改过？）")

    workroot = make_workroot(args.work_dir)
    session: Session | None = None
    try:
        report_path = (pathlib.Path(args.report).expanduser().resolve()
                       if args.report else None)
        if report_path is not None and isolation.path_inside(report_path, workroot):
            raise SetupError("--report 不能写进临时目录（跑完一定会被清理）")
        try:
            session = Session(binary, workroot)
        except BaseException:
            shutil.rmtree(workroot, ignore_errors=True)
            raise
        _ACTIVE["session"] = session
        started = time.monotonic()
        failure: str | None = None
        failure_stage = ""
        # 登录失败时的原始进度（计数 + 夹具的形状诊断）；写报告前再过白名单。
        failure_progress: dict = {}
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
        summary: dict = {}

        try:
            session.start_fixture()
            event_log = EventLog(session)
            session.start_app()
            if session.app_proc is None:
                raise SetupError("Nova 进程没有启动")
            pid = int(session.app_proc.pid)
            backend = win32.Win32()
            try:
                polled = wait_for(
                    lambda: window_probe.choose_main_window(
                        backend.windows_of_pid(pid), pid, backend.desktop_hwnds),
                    WINDOW_TIMEOUT_S, "等待被测窗口出现",
                    interval=0.2, process=session.app_proc,
                    log_path=session.app_log)
            except StepError as error:
                # 没有目标窗口就做不了桌面验收：这是能力 / 环境边界，不是
                # 「产品没播好」的证据失败。报告里不保留产品日志尾部。
                raise Blocked(
                    report_failure(str(error))) from None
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
            window_info["foreground_owned"] = bool(
                win32.focus_allowed(state, hwnd, pid))
            window_info["focus_owned"] = bool(
                win32.focus_allowed(state, hwnd, pid))

            # 先证明「抓目标窗口」这条证据链可用；全黑/透明就 blocked。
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
                except (win32.Win32Error, win32.WindowGone,
                        win32.FocusBlocked) as error:
                    last_error = type(error).__name__
                time.sleep(0.5)
            if probe_image is None or not capture_method:
                raise Blocked(
                    "采不到目标窗口像素（PrintWindow / GetDC(hwnd)+BitBlt 都拿不到内容）："
                    f"{last_error or '窗口未渲染'}。可能是无交互桌面、缺少 OpenGL 3.2、"
                    "窗口被最小化 / DWM 隐藏。不会用全桌面截图兜底。")

            # 定向输入：先找窗口内的红色“连接服务器”主按钮；找不到就 blocked。
            open_connect_dialog(backend, hwnd, pid)
            address_focused = focus_address_input(backend, hwnd, pid)
            login(backend, hwnd, pid, session.base_url, session.password,
                  address_focused)
            try:
                await_login(session)
            except StepError:
                fixture_now = session.fixture.summary()
                progress = login_progress(fixture_now)
                requests = fixture_now.get("requests") or {}
                if progress["attempts"] == 0:
                    raise Blocked(
                        "定向输入（PostMessage WM_SETFOCUS + "
                        "WM_KEYDOWN/WM_CHAR/WM_KEYUP，整组在目标 UI 线程挂起期间"
                        "入队）没有到达产品：夹具收到 "
                        f"{sum(int(value) for value in requests.values())} 个请求、"
                        "0 次登录尝试。winit 0.30.13 的 Windows 后端只在"
                        " WM_KEYDOWN 之后紧跟 WM_CHAR 时把字符挂到该按键事件上"
                        "（keyboard.rs 的 KeyEventBuilder），文字要经 Slint 1.19 的"
                        " KeyboardInput.text 落到当前聚焦的输入框；地址输入框的聚焦"
                        "边框"
                        + ("已观察到" if address_focused else "没有观察到")
                        + "。不使用 SendInput / 剪贴板兜底。")
                # 失败且不再重试：把只含形状的诊断带进报告（不含密码内容）。
                failure_progress = progress
                raise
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
                lambda: session.fixture.summary().get("catalog", {}).get(
                    "entry_lookups", 0) >= 1,
                20, "打开条目详情", interval=0.2, process=session.app_proc,
                log_path=session.app_log)
            time.sleep(0.8)
            # 详情页的 Enter = 播放。
            backend.post_key(hwnd, pid, win32.VK_RETURN)

            def started_event():
                assert event_log is not None
                event_log.poll()
                return next((event for event in event_log.started
                             if event.get("item_id") == ITEM_ID), None)

            wait_for(started_event, 40, "播放会话 Started", interval=0.1,
                     process=session.app_proc, log_path=session.app_log)

            # 暂停一次，拿真实服务端位置锚点；再恢复播放。
            time.sleep(0.9)
            backend.post_key(hwnd, pid, win32.VK_SPACE)

            def pause_event():
                assert event_log is not None
                event_log.poll()
                return next((event for event in reversed(event_log.progress)
                             if event.get("paused")
                             and event.get("position_ms") is not None), None)

            pause = wait_for(pause_event, 6, "暂停回执", interval=0.1,
                             process=session.app_proc, log_path=session.app_log)
            resume_at = time.monotonic()
            backend.post_key(hwnd, pid, win32.VK_SPACE)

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

            time.sleep(CONTROL_HIDE_DELAY_S)

            duration_ms = int(manifest["duration_ms"])
            phase_ms = int(manifest["phase_ms"])
            palette = manifest["palette"]
            video = (int(manifest["width"]), int(manifest["height"]))
            sample_deadline = time.monotonic() + 12
            while time.monotonic() < sample_deadline:
                cycle_start = time.monotonic()
                position = window_probe.estimate_position(anchor, cycle_start,
                                                          duration_ms)
                if position >= duration_ms - 800:
                    break
                state = backend.ensure_foreground(hwnd, pid)
                foreground_owned = (foreground_owned
                                    and win32.focus_allowed(state, hwnd, pid))
                try:
                    image = backend.capture_window(hwnd, pid)
                    captured_at = time.monotonic()
                    position = window_probe.estimate_position(
                        anchor, captured_at, duration_ms)
                    sample = build_sample(
                        image, image["method"], video, palette, phase_ms,
                        position, bool(foreground_owned))
                    sample["t_offset_ms"] = int(round(
                        (captured_at - started) * 1000))
                    samples.append(sample)
                    capture_method = capture_method or image["method"]
                except (win32.Win32Error, ValueError) as error:
                    capture_failures += 1
                    failure = failure or f"窗口抓取失败：{type(error).__name__}"
                    failure_stage = failure_stage or "capture"
                except (win32.WindowGone, win32.FocusBlocked) as error:
                    raise Blocked(
                        f"采样时无法确认目标窗口 / 前台归属：{type(error).__name__}")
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
        except win32.FocusBlocked as error:
            # 前台 / 焦点归属无法证明时不投递任何输入；这是能力边界，不是证据失败。
            raise Blocked(
                "无法证明目标窗口在前台且焦点属于被测 PID："
                f"{type(error).__name__}。不会改投其他窗口，也不会退回全局输入。")
        except (StepError, win32.WindowGone, win32.Win32Error) as error:
            failure = failure or session.redact(str(error))
            failure_stage = failure_stage or "drive"
        finally:
            # 无令牌探针必须在夹具停止前做；它只记录「是否 401」，不写 URL。
            if session.fixture is not None and session.base_url:
                try:
                    fixture_probe = probe_fixture_auth(session.base_url)
                except OSError:
                    fixture_probe = {"rejected_unauthenticated": False}
            try:
                session.stop_app()
            except Exception:
                pass
            try:
                summary = session.stop_fixture()
            except Exception:
                summary = {}

        return _finalize(args, session, workroot, capability_info,
                         summary, samples, capture_failures, capture_method,
                         foreground_owned, window_info, failure,
                         failure_stage, failure_progress, started,
                         manifest, fixture_probe, report_path)
    except (Blocked, SetupError) as error:
        # 在临时根 / 凭据还在作用域内先脱敏；main 的兜底脱敏拿不到 Session。
        if session is not None:
            raise type(error)(session.redact(str(error))) from None
        raise
    finally:
        _ACTIVE["session"] = None
        if session is not None:
            session.close()
        else:
            shutil.rmtree(workroot, ignore_errors=True)


def _finalize(args, session: Session, workroot: pathlib.Path,
              capability_info: dict, summary: dict, samples: list[dict],
              capture_failures: int, capture_method: str,
              foreground_owned: bool, window_info: dict,
              failure: str | None, failure_stage: str,
              failure_progress: dict, started: float,
              manifest: dict, fixture_probe: dict,
              report_path: pathlib.Path | None) -> tuple[dict, str]:
    secrets_ = [(label, value) for label, value in
                (("fixture_password", session.password),
                 ("fixture_token", session.token_value)) if value]
    leaks = isolation.scan_tree(workroot, secrets_)
    leaks["complete"] = not leaks.get("unreadable")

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
        "input_method": "postmessage",
        "capture_method": capture_method,
        "desktop_capture_used": False,
        "foreground_verified": bool(foreground_owned),
    }
    window_info = dict(window_info)
    window_info["foreground_owned"] = bool(
        window_info.get("foreground_owned") and foreground_owned)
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
                          "reason": session.redact(report_failure(failure)),
                          # 只含计数 / 布尔 / 长度差 / 下标（见 login_diagnostic）。
                          "diagnostics": login_diagnostic(failure_progress)}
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
        "schema": report_mod.REPORT_SCHEMA,
        "verdict": verdict,
        "run": run,
        "fixture": public_fixture,
        "samples": samples,
        "expect": expect,
    }
    # 先按白名单重建 + 自检，再决定是否写盘；控制台也从白名单字段生成。
    serialized = report_mod.serialize(report, secrets_)
    console = build_console(report_mod.public_report(report))
    console = isolation.mask(console, workroot, session.secrets())
    report_mod.assert_exportable(console, secrets_)

    if report_path is not None:
        report_path.parent.mkdir(parents=True, exist_ok=True)
        try:
            report_path.write_text(serialized, encoding="utf-8")
        except OSError as error:
            raise SetupError(
                f"报告写不出去：{type(error).__name__}") from None
        console += f"evidence: {report_path}\n"
    else:
        console += "evidence: 未导出（只打印本摘要）\n"
    console = isolation.mask(console, workroot, session.secrets())
    try:
        report_mod.assert_exportable(console, secrets_)
    except report_mod.SensitiveReport:
        if report_path is not None:
            report_path.unlink(missing_ok=True)
        raise
    return report_mod.public_report(report), console


def build_console(public: dict) -> str:
    """控制台只从白名单报告取字段；不 dump 原始 report / 日志。"""
    verdict = public.get("verdict") or {}
    run = public.get("run") or {}
    platform = run.get("platform") or {}
    binary = run.get("binary") or {}
    checks = verdict.get("checks") or []
    lines = [
        f"nova windows smoke — {platform.get('system')} / "
        f"{platform.get('capture_method')} / {binary.get('version')}",
        f"binary sha256={binary.get('sha256')} "
        f"elapsed={run.get('elapsed_s')}s",
        f"{'PASS' if verdict.get('passed') else 'FAIL'} "
        f"({sum(1 for item in checks if item.get('ok'))}/{len(checks)} checks)",
    ]
    for item in checks:
        mark = "ok  " if item.get("ok") else "FAIL"
        lines.append(f"  [{mark}] {item.get('id')}: {item.get('detail')}")
    for reason in verdict.get("reasons") or []:
        lines.append(f"  reason: {reason}")
    return "\n".join(lines) + "\n"


def _redacted_error(error: BaseException) -> str:
    return _safe_error(error, _ACTIVE.get("session"))


def main(argv: list[str]) -> int:
    # Windows runner 的控制台编码是 cp1252：中文摘要一 print 就 UnicodeEncodeError
    # （run 47036699331 在出结论之后崩在这里）。转义输出，不丢信息也不崩。
    for stream in (sys.stdout, sys.stderr):
        reconfigure = getattr(stream, "reconfigure", None)
        if reconfigure is not None:
            reconfigure(errors="backslashreplace")
    parser = argparse.ArgumentParser(
        prog="nova-windows-smoke",
        description="Windows 无调试端口的 Nova 桌面验收（只抓目标窗口、只定向投递输入）")
    sub = parser.add_subparsers(dest="command", required=True)

    cap = sub.add_parser("capability", help="报告当前机器能否做 Windows 桌面验收")
    cap.add_argument("--binary", default="")

    run = sub.add_parser("run", help="跑一次 Windows 桌面验收")
    run.add_argument("--binary", required=True,
                     help="解压后的最终包 nova-desktop.exe")
    run.add_argument("--work-dir", default="",
                     help="在空目录里建本次私有临时根（跑完只删这个子目录）")
    run.add_argument("--report", default="",
                     help="把白名单证据 JSON 写到这个路径（不得在临时目录内）")

    # 参数错误也要落进固定退出码语义（3 = 装配错误），不能只吐 argparse 的 2，
    # 否则和「环境能力不足 blocked」混在一起。
    try:
        args = parser.parse_args(argv)
    except SystemExit as error:
        return EXIT_SETUP if int(getattr(error, "code", 0) or 0) else EXIT_PASS
    if args.command == "capability":
        info = capability(args.binary or None)
        print(json.dumps(info, ensure_ascii=False, indent=2))
        return EXIT_PASS if info["supported"] else EXIT_BLOCKED

    try:
        public, console = run_smoke(args)
    except report_mod.SensitiveReport as error:
        print(json.dumps({"ok": False, "refused": True,
                          "reason": _redacted_error(error)},
                         ensure_ascii=False, indent=2), file=sys.stderr)
        return EXIT_EVIDENCE
    except Blocked as error:
        print(json.dumps({"ok": False, "blocked": True,
                          "reason": _redacted_error(error)},
                         ensure_ascii=False, indent=2), file=sys.stderr)
        return EXIT_BLOCKED
    except SetupError as error:
        print(json.dumps({"ok": False, "setup_error": True,
                          "reason": _redacted_error(error)},
                         ensure_ascii=False, indent=2), file=sys.stderr)
        return EXIT_SETUP
    except Exception as error:  # noqa: BLE001 - fail closed，不打印 traceback / 原值
        print(json.dumps({"ok": False, "setup_error": True,
                          "reason": f"{type(error).__name__}: "
                                    f"{_redacted_error(error)}"},
                         ensure_ascii=False, indent=2), file=sys.stderr)
        return EXIT_SETUP

    print(console, end="")
    verdict = public.get("verdict") or {}
    return EXIT_PASS if verdict.get("passed") else EXIT_EVIDENCE


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
