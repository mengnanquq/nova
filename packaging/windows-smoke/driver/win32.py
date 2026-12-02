#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""Windows 真窗口后端：枚举 / 前台校验 / 只抓目标窗口 / 只向目标窗口发键鼠。

边界（与 README 的硬约束一一对应）：

- **只抓目标窗口**：`PrintWindow(hwnd, ...)`，失败才回退到 `GetDC(hwnd)` +
  `BitBlt`。代码里没有 `GetDC(NULL)` / `GetDesktopWindow()` 截图路径；目标 HWND
  是桌面 / Shell 时直接拒绝。
- **只向目标窗口发输入**：`SendInput` 是全局的，所以每一次按键 / 点击之前都
  校验 `GetForegroundWindow()` 与 `GetGUIThreadInfo().hwndFocus` 都属于被测
  PID，失败就抛 `FocusBlocked`，**不降级、不向别的窗口发送**。
- **不注入、不读进程内存**：只用公开 Win32 API；不 `OpenProcess` 写内存，不
  `SetWindowsHookEx`。
- 所有句柄都在本模块用完即释放（DC / DIB / 桌面句柄）。

本模块只在 Windows 上实例化；纯逻辑在 `window_probe.py`，Linux 上可单测。
"""

from __future__ import annotations

import ctypes
import os
import sys
import time

IS_WINDOWS = os.name == "nt"

if IS_WINDOWS:
    from ctypes import wintypes

    user32 = ctypes.WinDLL("user32", use_last_error=True)
    gdi32 = ctypes.WinDLL("gdi32", use_last_error=True)
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
else:  # pragma: no cover - Linux 上只做导入，不调用
    wintypes = None
    user32 = gdi32 = kernel32 = None


class Win32Error(RuntimeError):
    """Win32 调用失败（装配 / 环境问题）。"""


class FocusBlocked(RuntimeError):
    """无法把目标窗口置为前台并取得焦点。

    这是**安全边界**：此时不能发送任何键鼠事件，否则可能打进别的窗口。
    """


class WindowGone(RuntimeError):
    """目标窗口已销毁（进程退出 / 窗口被关）。"""


# ---- 常量 ----
SW_RESTORE = 9
GW_OWNER = 4
GA_ROOT = 2
PW_RENDERFULLCONTENT = 2
DIB_RGB_COLORS = 0
BI_RGB = 0
SRCCOPY = 0x00CC0020
KEYEVENTF_KEYUP = 0x0002
KEYEVENTF_UNICODE = 0x0004
INPUT_KEYBOARD = 1
INPUT_MOUSE = 0
MOUSEEVENTF_LEFTDOWN = 0x0002
MOUSEEVENTF_LEFTUP = 0x0004
VK_CONTROL = 0x11
VK_TAB = 0x09
VK_RETURN = 0x0D
VK_ESCAPE = 0x1B
VK_SPACE = 0x20
VK_DOWN = 0x28
VK_UP = 0x26
VK_LEFT = 0x25
VK_RIGHT = 0x27
SM_CXSCREEN = 0
SM_CYSCREEN = 1
WM_CLOSE = 0x0010


if IS_WINDOWS:
    ULONG_PTR = wintypes.WPARAM

    class RECT(ctypes.Structure):
        _fields_ = [("left", wintypes.LONG), ("top", wintypes.LONG),
                    ("right", wintypes.LONG), ("bottom", wintypes.LONG)]

    class POINT(ctypes.Structure):
        _fields_ = [("x", wintypes.LONG), ("y", wintypes.LONG)]

    class GUITHREADINFO(ctypes.Structure):
        _fields_ = [
            ("cbSize", wintypes.DWORD),
            ("flags", wintypes.DWORD),
            ("hwndActive", wintypes.HWND),
            ("hwndFocus", wintypes.HWND),
            ("hwndCapture", wintypes.HWND),
            ("hwndMenuOwner", wintypes.HWND),
            ("hwndMoveSize", wintypes.HWND),
            ("hwndCaret", wintypes.HWND),
            ("rcCaret", RECT),
        ]

    class BITMAPINFOHEADER(ctypes.Structure):
        _fields_ = [
            ("biSize", wintypes.DWORD),
            ("biWidth", wintypes.LONG),
            ("biHeight", wintypes.LONG),
            ("biPlanes", wintypes.WORD),
            ("biBitCount", wintypes.WORD),
            ("biCompression", wintypes.DWORD),
            ("biSizeImage", wintypes.DWORD),
            ("biXPelsPerMeter", wintypes.LONG),
            ("biYPelsPerMeter", wintypes.LONG),
            ("biClrUsed", wintypes.DWORD),
            ("biClrImportant", wintypes.DWORD),
        ]

    class RGBQUAD(ctypes.Structure):
        _fields_ = [("rgbBlue", ctypes.c_ubyte), ("rgbGreen", ctypes.c_ubyte),
                    ("rgbRed", ctypes.c_ubyte), ("rgbReserved", ctypes.c_ubyte)]

    class BITMAPINFO(ctypes.Structure):
        _fields_ = [("bmiHeader", BITMAPINFOHEADER),
                    ("bmiColors", RGBQUAD * 1)]

    class KEYBDINPUT(ctypes.Structure):
        _fields_ = [
            ("wVk", wintypes.WORD),
            ("wScan", wintypes.WORD),
            ("dwFlags", wintypes.DWORD),
            ("time", wintypes.DWORD),
            ("dwExtraInfo", ULONG_PTR),
        ]

    class MOUSEINPUT(ctypes.Structure):
        _fields_ = [
            ("dx", wintypes.LONG),
            ("dy", wintypes.LONG),
            ("mouseData", wintypes.DWORD),
            ("dwFlags", wintypes.DWORD),
            ("time", wintypes.DWORD),
            ("dwExtraInfo", ULONG_PTR),
        ]

    class HARDWAREINPUT(ctypes.Structure):
        _fields_ = [("uMsg", wintypes.DWORD),
                    ("wParamL", wintypes.WORD),
                    ("wParamH", wintypes.WORD)]

    class INPUT_UNION(ctypes.Union):
        _fields_ = [("ki", KEYBDINPUT), ("mi", MOUSEINPUT), ("hi", HARDWAREINPUT)]

    class INPUT(ctypes.Structure):
        _fields_ = [("type", wintypes.DWORD), ("u", INPUT_UNION)]

    WNDENUMPROC = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND,
                                     wintypes.LPARAM)

    user32.EnumWindows.argtypes = [WNDENUMPROC, wintypes.LPARAM]
    user32.EnumWindows.restype = wintypes.BOOL
    user32.GetWindowThreadProcessId.argtypes = [wintypes.HWND,
                                                ctypes.POINTER(wintypes.DWORD)]
    user32.GetWindowThreadProcessId.restype = wintypes.DWORD
    user32.IsWindowVisible.argtypes = [wintypes.HWND]
    user32.IsWindowVisible.restype = wintypes.BOOL
    user32.IsWindow.argtypes = [wintypes.HWND]
    user32.IsWindow.restype = wintypes.BOOL
    user32.IsIconic.argtypes = [wintypes.HWND]
    user32.IsIconic.restype = wintypes.BOOL
    user32.GetWindow.argtypes = [wintypes.HWND, wintypes.UINT]
    user32.GetWindow.restype = wintypes.HWND
    user32.GetWindowRect.argtypes = [wintypes.HWND, ctypes.POINTER(RECT)]
    user32.GetWindowRect.restype = wintypes.BOOL
    user32.GetClientRect.argtypes = [wintypes.HWND, ctypes.POINTER(RECT)]
    user32.GetClientRect.restype = wintypes.BOOL
    user32.ClientToScreen.argtypes = [wintypes.HWND, ctypes.POINTER(POINT)]
    user32.ClientToScreen.restype = wintypes.BOOL
    user32.GetWindowTextLengthW.argtypes = [wintypes.HWND]
    user32.GetWindowTextLengthW.restype = ctypes.c_int
    user32.GetWindowTextW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
    user32.GetWindowTextW.restype = ctypes.c_int
    user32.GetClassNameW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
    user32.GetClassNameW.restype = ctypes.c_int
    user32.GetForegroundWindow.argtypes = []
    user32.GetForegroundWindow.restype = wintypes.HWND
    user32.SetForegroundWindow.argtypes = [wintypes.HWND]
    user32.SetForegroundWindow.restype = wintypes.BOOL
    user32.SetFocus.argtypes = [wintypes.HWND]
    user32.SetFocus.restype = wintypes.HWND
    user32.BringWindowToTop.argtypes = [wintypes.HWND]
    user32.BringWindowToTop.restype = wintypes.BOOL
    user32.ShowWindow.argtypes = [wintypes.HWND, ctypes.c_int]
    user32.ShowWindow.restype = wintypes.BOOL
    user32.AttachThreadInput.argtypes = [wintypes.DWORD, wintypes.DWORD,
                                         wintypes.BOOL]
    user32.AttachThreadInput.restype = wintypes.BOOL
    user32.GetGUIThreadInfo.argtypes = [wintypes.DWORD,
                                        ctypes.POINTER(GUITHREADINFO)]
    user32.GetGUIThreadInfo.restype = wintypes.BOOL
    user32.GetDesktopWindow.argtypes = []
    user32.GetDesktopWindow.restype = wintypes.HWND
    user32.GetShellWindow.argtypes = []
    user32.GetShellWindow.restype = wintypes.HWND
    user32.GetDC.argtypes = [wintypes.HWND]
    user32.GetDC.restype = wintypes.HDC
    user32.ReleaseDC.argtypes = [wintypes.HWND, wintypes.HDC]
    user32.ReleaseDC.restype = ctypes.c_int
    user32.PrintWindow.argtypes = [wintypes.HWND, wintypes.HDC, wintypes.UINT]
    user32.PrintWindow.restype = wintypes.BOOL
    user32.WindowFromPoint.argtypes = [POINT]
    user32.WindowFromPoint.restype = wintypes.HWND
    user32.GetAncestor.argtypes = [wintypes.HWND, wintypes.UINT]
    user32.GetAncestor.restype = wintypes.HWND
    user32.OpenInputDesktop.argtypes = [wintypes.DWORD, wintypes.BOOL,
                                        wintypes.DWORD]
    user32.OpenInputDesktop.restype = wintypes.HANDLE
    user32.CloseDesktop.argtypes = [wintypes.HANDLE]
    user32.CloseDesktop.restype = wintypes.BOOL
    user32.GetSystemMetrics.argtypes = [ctypes.c_int]
    user32.GetSystemMetrics.restype = ctypes.c_int
    user32.SetCursorPos.argtypes = [ctypes.c_int, ctypes.c_int]
    user32.SetCursorPos.restype = wintypes.BOOL
    user32.SendInput.argtypes = [wintypes.UINT, ctypes.POINTER(INPUT),
                                 ctypes.c_int]
    user32.SendInput.restype = wintypes.UINT

    gdi32.CreateCompatibleDC.argtypes = [wintypes.HDC]
    gdi32.CreateCompatibleDC.restype = wintypes.HDC
    gdi32.CreateDIBSection.argtypes = [wintypes.HDC,
                                       ctypes.POINTER(BITMAPINFO),
                                       wintypes.UINT,
                                       ctypes.POINTER(ctypes.c_void_p),
                                       wintypes.HANDLE, wintypes.DWORD]
    gdi32.CreateDIBSection.restype = wintypes.HBITMAP
    gdi32.SelectObject.argtypes = [wintypes.HDC, wintypes.HGDIOBJ]
    gdi32.SelectObject.restype = wintypes.HGDIOBJ
    gdi32.DeleteObject.argtypes = [wintypes.HGDIOBJ]
    gdi32.DeleteObject.restype = wintypes.BOOL
    gdi32.DeleteDC.argtypes = [wintypes.HDC]
    gdi32.DeleteDC.restype = wintypes.BOOL
    gdi32.BitBlt.argtypes = [wintypes.HDC, ctypes.c_int, ctypes.c_int,
                             ctypes.c_int, ctypes.c_int, wintypes.HDC,
                             ctypes.c_int, ctypes.c_int, wintypes.DWORD]
    gdi32.BitBlt.restype = wintypes.BOOL

    kernel32.GetCurrentThreadId.argtypes = []
    kernel32.GetCurrentThreadId.restype = wintypes.DWORD
    kernel32.ProcessIdToSessionId.argtypes = [wintypes.DWORD,
                                              ctypes.POINTER(wintypes.DWORD)]
    kernel32.ProcessIdToSessionId.restype = wintypes.BOOL


def _check_windows() -> None:
    if not IS_WINDOWS:
        raise Win32Error("当前不是 Windows：Win32 窗口后端不可用")


def _last_error() -> str:
    if not IS_WINDOWS:
        return "n/a"
    return f"WinError {ctypes.get_last_error()}"


def _hwnd_value(hwnd) -> int:
    return int(hwnd or 0)


class Win32:
    """对 `user32` / `gdi32` / `kernel32` 的最小封装。"""

    def __init__(self, sleep=time.sleep) -> None:
        _check_windows()
        self._sleep = sleep
        self.desktop_hwnds = (_hwnd_value(user32.GetDesktopWindow()),
                              _hwnd_value(user32.GetShellWindow()))

    # ---- 进程 / 会话 ----
    def session_id(self, pid: int | None = None) -> int:
        _check_windows()
        session = wintypes.DWORD()
        if not kernel32.ProcessIdToSessionId(int(pid or os.getpid()),
                                             ctypes.byref(session)):
            raise Win32Error(f"ProcessIdToSessionId 失败（{_last_error()}）")
        return int(session.value)

    def input_desktop_available(self) -> bool:
        """`OpenInputDesktop` 成功 = 当前进程能访问交互式输入桌面。

        session 0 / 服务会话 / 没有桌面的 runner 会失败；这里不尝试创建桌面。
        """
        _check_windows()
        handle = user32.OpenInputDesktop(0, False, 0x0001)  # DESKTOP_READOBJECTS
        if not handle:
            return False
        try:
            return True
        finally:
            user32.CloseDesktop(handle)

    def opengl_available(self) -> bool:
        """只检查 `opengl32.dll` 与 `wglCreateContext` 是否可加载。

        真正的 GL 3.2 上下文由产品自己建；这里只把「机器上根本没有 OpenGL」
        提前判成 blocked，避免把缺库误报成「产品不播放」。
        """
        _check_windows()
        try:
            library = ctypes.WinDLL("opengl32.dll")
        except OSError:
            return False
        try:
            library.wglCreateContext
        except AttributeError:
            return False
        return True

    # ---- 窗口枚举 ----
    def windows_of_pid(self, pid: int) -> list[dict]:
        """枚举所有顶层窗口，只保留本 PID 的；过滤在纯函数里做。"""
        _check_windows()
        pid = int(pid)
        found: list[dict] = []
        callback_type = WNDENUMPROC

        def callback(hwnd, _lparam):
            window_pid = wintypes.DWORD()
            user32.GetWindowThreadProcessId(hwnd, ctypes.byref(window_pid))
            if int(window_pid.value) != pid:
                return True
            found.append(self._describe(hwnd, int(window_pid.value)))
            return True

        callback_ref = callback_type(callback)
        if not user32.EnumWindows(callback_ref, 0):
            raise Win32Error(f"EnumWindows 失败（{_last_error()}）")
        return found

    def _describe(self, hwnd, pid: int) -> dict:
        rect = RECT()
        client = RECT()
        user32.GetWindowRect(hwnd, ctypes.byref(rect))
        user32.GetClientRect(hwnd, ctypes.byref(client))
        title_length = max(0, int(user32.GetWindowTextLengthW(hwnd)))
        title_buffer = ctypes.create_unicode_buffer(title_length + 1)
        user32.GetWindowTextW(hwnd, title_buffer, title_length + 1)
        class_buffer = ctypes.create_unicode_buffer(256)
        user32.GetClassNameW(hwnd, class_buffer, 256)
        return {
            "hwnd": _hwnd_value(hwnd),
            "pid": int(pid),
            "title": title_buffer.value,
            "class_name": class_buffer.value,
            "visible": bool(user32.IsWindowVisible(hwnd)),
            "iconic": bool(user32.IsIconic(hwnd)),
            "owner": _hwnd_value(user32.GetWindow(hwnd, GW_OWNER)),
            "window_rect": [int(rect.left), int(rect.top),
                            max(0, int(rect.right - rect.left)),
                            max(0, int(rect.bottom - rect.top))],
            "client_w": max(0, int(client.right - client.left)),
            "client_h": max(0, int(client.bottom - client.top)),
        }

    def is_window(self, hwnd: int) -> bool:
        return bool(user32.IsWindow(wintypes.HWND(hwnd)))

    def is_desktop(self, hwnd: int) -> bool:
        return int(hwnd) in self.desktop_hwnds

    def client_rect(self, hwnd: int) -> tuple[int, int]:
        client = RECT()
        if not user32.GetClientRect(wintypes.HWND(hwnd), ctypes.byref(client)):
            raise WindowGone(f"GetClientRect 失败（{_last_error()}）")
        return max(1, int(client.right - client.left)), max(1, int(client.bottom - client.top))

    # ---- 前台 / 焦点 ----
    def focus_state(self, hwnd: int, pid: int) -> dict:
        """当前前台 / 焦点归属。用于发送输入前的硬校验。"""
        _check_windows()
        foreground = _hwnd_value(user32.GetForegroundWindow())
        foreground_pid = 0
        foreground_thread = 0
        if foreground:
            value = wintypes.DWORD()
            foreground_thread = int(user32.GetWindowThreadProcessId(
                wintypes.HWND(foreground), ctypes.byref(value)))
            foreground_pid = int(value.value)
        focus = 0
        focus_pid = 0
        if foreground_thread:
            info = GUITHREADINFO()
            info.cbSize = ctypes.sizeof(GUITHREADINFO)
            if user32.GetGUIThreadInfo(foreground_thread, ctypes.byref(info)):
                focus = _hwnd_value(info.hwndFocus)
                if focus:
                    value = wintypes.DWORD()
                    user32.GetWindowThreadProcessId(wintypes.HWND(focus),
                                                    ctypes.byref(value))
                    focus_pid = int(value.value)
        target = int(hwnd)
        target_pid = int(pid)
        return {
            "foreground_hwnd": foreground,
            "foreground_pid": foreground_pid,
            "focus_hwnd": focus,
            "focus_pid": focus_pid,
            "foreground_owned": foreground == target and foreground_pid == target_pid,
            # 有些单 HWND 的 GUI 应用（winit / Slint 就是这种）没有子控件焦点：
            # `hwndFocus == 0`，键盘事件仍然发给前台顶层窗口。此时只有顶层
            # 确实是目标窗口才接受；否则一律拒绝。
            "focus_owned": (focus_pid == target_pid and focus != 0)
            or (focus == 0 and foreground == target and foreground_pid == target_pid),
        }

    def ensure_foreground(self, hwnd: int, pid: int, attempts: int = 4) -> dict:
        """确保目标窗口在前台且焦点属于它；失败抛 `FocusBlocked`。

        先直接试；不行再用 `AttachThreadInput` 临时把当前线程附到前台线程上
        （Windows 的前台锁会把 `SetForegroundWindow` 静默拒绝）。**无论哪条路**
        最后都以 `GetForegroundWindow` + `GetGUIThreadInfo` 的实际结果为准。
        """
        _check_windows()
        hwnd = int(hwnd)
        pid = int(pid)
        if self.is_desktop(hwnd):
            raise FocusBlocked("目标 HWND 是桌面 / Shell 窗口，拒绝向它发送输入")
        if not self.is_window(hwnd):
            raise WindowGone("目标窗口已不存在")
        state = self.focus_state(hwnd, pid)
        if state["foreground_owned"] and state["focus_owned"]:
            return state
        current_thread = int(kernel32.GetCurrentThreadId())
        for _ in range(max(1, attempts)):
            if self.is_desktop(hwnd) or not self.is_window(hwnd):
                raise WindowGone("目标窗口在置前过程中消失")
            if user32.IsIconic(wintypes.HWND(hwnd)):
                user32.ShowWindow(wintypes.HWND(hwnd), SW_RESTORE)
            foreground = _hwnd_value(user32.GetForegroundWindow())
            foreground_thread = 0
            if foreground:
                value = wintypes.DWORD()
                foreground_thread = int(user32.GetWindowThreadProcessId(
                    wintypes.HWND(foreground), ctypes.byref(value)))
            attached = False
            if foreground_thread and foreground_thread != current_thread:
                attached = bool(user32.AttachThreadInput(
                    current_thread, foreground_thread, True))
            try:
                user32.BringWindowToTop(wintypes.HWND(hwnd))
                user32.SetForegroundWindow(wintypes.HWND(hwnd))
                user32.SetFocus(wintypes.HWND(hwnd))
            finally:
                if attached:
                    user32.AttachThreadInput(current_thread, foreground_thread, False)
            self._sleep(0.12)
            state = self.focus_state(hwnd, pid)
            if state["foreground_owned"] and state["focus_owned"]:
                return state
        state = self.focus_state(hwnd, pid)
        if not state["foreground_owned"]:
            raise FocusBlocked(
                "无法把被测窗口置为前台：当前前台窗口不属于被测 PID。"
                "为避免把键鼠打进别的窗口，已停止发送输入。")
        raise FocusBlocked(
            "被测窗口在前台，但键盘焦点不在它上面（GetGUIThreadInfo 的 "
            "hwndFocus 不属于被测 PID）。为避免误输入，已停止。")

    # ---- 抓取（只抓目标窗口） ----
    def capture_window(self, hwnd: int, pid: int) -> dict:
        """抓目标窗口的客户区。

        返回 `{"width","height","channels":4,"pixels":BGRA,"method"}`。
        像素是自顶向下（`biHeight = -h`），alpha 在 GDI 抓取里通常为 0。
        """
        _check_windows()
        hwnd = int(hwnd)
        if self.is_desktop(hwnd):
            raise Win32Error("拒绝抓取桌面 / Shell 窗口")
        value = wintypes.DWORD()
        user32.GetWindowThreadProcessId(wintypes.HWND(hwnd), ctypes.byref(value))
        if int(value.value) != int(pid):
            raise Win32Error("目标 HWND 不属于被测 PID，拒绝抓取")

        window_rect = RECT()
        if not user32.GetWindowRect(wintypes.HWND(hwnd), ctypes.byref(window_rect)):
            raise WindowGone(f"GetWindowRect 失败（{_last_error()}）")
        client_w, client_h = self.client_rect(hwnd)
        origin = POINT(0, 0)
        if not user32.ClientToScreen(wintypes.HWND(hwnd), ctypes.byref(origin)):
            raise WindowGone(f"ClientToScreen 失败（{_last_error()}）")
        offset_x = int(origin.x) - int(window_rect.left)
        offset_y = int(origin.y) - int(window_rect.top)

        window_w = max(1, int(window_rect.right - window_rect.left))
        window_h = max(1, int(window_rect.bottom - window_rect.top))
        full = self._grab(hwnd, window_w, window_h, method="printwindow")
        cropped = None
        if full is not None:
            try:
                cropped = _crop_bgra(full, offset_x, offset_y, client_w, client_h,
                                     window_w, window_h)
            except ValueError:
                cropped = None
        if _bgra_has_content(cropped) if cropped is not None else False:
            return {"width": client_w, "height": client_h, "channels": 4,
                    "pixels": cropped, "method": "printwindow"}
        # PrintWindow 对某些 OpenGL / DWM 窗口会返回全黑；回退到窗口自己的 DC
        # （仍然是目标窗口，不是桌面）。
        direct = self._grab(hwnd, client_w, client_h, method="window-dc-bitblt")
        if direct is not None and _bgra_has_content(direct):
            return {"width": client_w, "height": client_h, "channels": 4,
                    "pixels": direct, "method": "window-dc-bitblt"}
        # 两条路都拿不到内容：仍然把最后一张返回给上层，让上层判 blocked。
        if cropped is not None:
            return {"width": client_w, "height": client_h, "channels": 4,
                    "pixels": cropped, "method": "printwindow"}
        if direct is not None:
            return {"width": client_w, "height": client_h, "channels": 4,
                    "pixels": direct, "method": "window-dc-bitblt"}
        raise Win32Error("PrintWindow / BitBlt 都没有产出像素")

    def _grab(self, hwnd: int, width: int, height: int, method: str) -> bytes | None:
        width = int(width)
        height = int(height)
        if width <= 0 or height <= 0 or width > 16384 or height > 16384:
            return None
        memory_dc = gdi32.CreateCompatibleDC(None)
        if not memory_dc:
            raise Win32Error(f"CreateCompatibleDC 失败（{_last_error()}）")
        dib = None
        old = None
        try:
            info = BITMAPINFO()
            info.bmiHeader.biSize = ctypes.sizeof(BITMAPINFOHEADER)
            info.bmiHeader.biWidth = width
            info.bmiHeader.biHeight = -height  # 自顶向下
            info.bmiHeader.biPlanes = 1
            info.bmiHeader.biBitCount = 32
            info.bmiHeader.biCompression = BI_RGB
            bits = ctypes.c_void_p()
            dib = gdi32.CreateDIBSection(memory_dc, ctypes.byref(info),
                                         DIB_RGB_COLORS, ctypes.byref(bits),
                                         None, 0)
            if not dib or not bits.value:
                raise Win32Error(f"CreateDIBSection 失败（{_last_error()}）")
            old = gdi32.SelectObject(memory_dc, dib)
            if method == "printwindow":
                # 只对目标 HWND 调 PrintWindow，不碰桌面 DC。
                ok = user32.PrintWindow(wintypes.HWND(hwnd), memory_dc,
                                        PW_RENDERFULLCONTENT)
                if not ok:
                    # 某些窗口只支持旧标志；再试一次 0。
                    ok = user32.PrintWindow(wintypes.HWND(hwnd), memory_dc, 0)
                if not ok:
                    return None
            else:
                # GetDC(hwnd) 是目标窗口的客户区 DC，不是屏幕 DC。
                source = user32.GetDC(wintypes.HWND(hwnd))
                if not source:
                    return None
                try:
                    if not gdi32.BitBlt(memory_dc, 0, 0, width, height,
                                        source, 0, 0, SRCCOPY):
                        return None
                finally:
                    user32.ReleaseDC(wintypes.HWND(hwnd), source)
            # DIB section 的 bits 由 GDI 写入；直接拷贝，避免 GetDIBits 的第二次转换。
            return ctypes.string_at(bits, width * height * 4)
        finally:
            if old:
                gdi32.SelectObject(memory_dc, old)
            if dib:
                gdi32.DeleteObject(dib)
            gdi32.DeleteDC(memory_dc)

    # ---- 输入（SendInput，逐事件校验前台） ----
    def _send_inputs(self, inputs: list[INPUT]) -> None:
        if not inputs:
            return
        array = (INPUT * len(inputs))(*inputs)
        sent = user32.SendInput(len(inputs), array, ctypes.sizeof(INPUT))
        if sent != len(inputs):
            raise Win32Error(f"SendInput 只发送了 {sent}/{len(inputs)} 个事件（{_last_error()}）")

    def _guard(self, hwnd: int, pid: int) -> dict:
        """发送前硬校验；返回 `focus_state` 供调用方记录。"""
        state = self.focus_state(hwnd, pid)
        if not state["foreground_owned"]:
            raise FocusBlocked(
                "按键前检查失败：前台窗口不属于被测 PID；拒绝向其他窗口发送输入。")
        if not state["focus_owned"]:
            raise FocusBlocked(
                "按键前检查失败：键盘焦点不属于被测 PID；拒绝发送输入。")
        return state

    def send_vk(self, hwnd: int, pid: int, vk: int) -> None:
        self._guard(hwnd, pid)
        down = INPUT(type=INPUT_KEYBOARD,
                     u=INPUT_UNION(ki=KEYBDINPUT(wVk=vk, wScan=0, dwFlags=0,
                                                 time=0, dwExtraInfo=0)))
        up = INPUT(type=INPUT_KEYBOARD,
                   u=INPUT_UNION(ki=KEYBDINPUT(wVk=vk, wScan=0,
                                               dwFlags=KEYEVENTF_KEYUP,
                                               time=0, dwExtraInfo=0)))
        self._send_inputs([down, up])
        self._guard(hwnd, pid)

    def send_ctrl(self, hwnd: int, pid: int, vk: int) -> None:
        self._guard(hwnd, pid)
        events = [
            INPUT(type=INPUT_KEYBOARD,
                  u=INPUT_UNION(ki=KEYBDINPUT(wVk=VK_CONTROL, wScan=0, dwFlags=0,
                                              time=0, dwExtraInfo=0))),
            INPUT(type=INPUT_KEYBOARD,
                  u=INPUT_UNION(ki=KEYBDINPUT(wVk=vk, wScan=0, dwFlags=0,
                                              time=0, dwExtraInfo=0))),
            INPUT(type=INPUT_KEYBOARD,
                  u=INPUT_UNION(ki=KEYBDINPUT(wVk=vk, wScan=0,
                                              dwFlags=KEYEVENTF_KEYUP,
                                              time=0, dwExtraInfo=0))),
            INPUT(type=INPUT_KEYBOARD,
                  u=INPUT_UNION(ki=KEYBDINPUT(wVk=VK_CONTROL, wScan=0,
                                              dwFlags=KEYEVENTF_KEYUP,
                                              time=0, dwExtraInfo=0))),
        ]
        self._send_inputs(events)
        self._guard(hwnd, pid)

    def send_text(self, hwnd: int, pid: int, text: str) -> None:
        """逐字符发送 Unicode `WM_CHAR`；每个字符前都校验前台 / 焦点。"""
        for character in text:
            self._guard(hwnd, pid)
            code = ord(character)
            if code > 0xFFFF:
                raise Win32Error("send_text 只接受 BMP 字符（本冒烟的地址 / 账号 / 口令都是 ASCII）")
            down = INPUT(type=INPUT_KEYBOARD,
                         u=INPUT_UNION(ki=KEYBDINPUT(
                             wVk=0, wScan=code, dwFlags=KEYEVENTF_UNICODE,
                             time=0, dwExtraInfo=0)))
            up = INPUT(type=INPUT_KEYBOARD,
                       u=INPUT_UNION(ki=KEYBDINPUT(
                           wVk=0, wScan=code,
                           dwFlags=KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                           time=0, dwExtraInfo=0)))
            self._send_inputs([down, up])
            self._guard(hwnd, pid)

    def click_client(self, hwnd: int, pid: int, x: int, y: int) -> dict:
        """点击目标窗口客户区内的一个点（先确认该点下确实是本 PID 的窗口）。"""
        self._guard(hwnd, pid)
        point = POINT(int(x), int(y))
        if not user32.ClientToScreen(wintypes.HWND(hwnd), ctypes.byref(point)):
            raise WindowGone(f"ClientToScreen 失败（{_last_error()}）")
        hit = _hwnd_value(user32.WindowFromPoint(point))
        if hit:
            value = wintypes.DWORD()
            user32.GetWindowThreadProcessId(wintypes.HWND(hit), ctypes.byref(value))
            root = _hwnd_value(user32.GetAncestor(wintypes.HWND(hit), GA_ROOT))
            if int(value.value) != int(pid) or root != int(hwnd):
                raise FocusBlocked(
                    "点击位置下方的窗口不属于被测 PID / 不是目标窗口；拒绝发送点击。")
        else:
            raise FocusBlocked("点击位置下方没有窗口；拒绝发送点击。")
        user32.SetCursorPos(int(point.x), int(point.y))
        down = INPUT(type=INPUT_MOUSE,
                     u=INPUT_UNION(mi=MOUSEINPUT(dx=0, dy=0, mouseData=0,
                                                 dwFlags=MOUSEEVENTF_LEFTDOWN,
                                                 time=0, dwExtraInfo=0)))
        up = INPUT(type=INPUT_MOUSE,
                   u=INPUT_UNION(mi=MOUSEINPUT(dx=0, dy=0, mouseData=0,
                                               dwFlags=MOUSEEVENTF_LEFTUP,
                                               time=0, dwExtraInfo=0)))
        self._send_inputs([down, up])
        return self._guard(hwnd, pid)

    # ---- 收尾 ----
    def close_window(self, hwnd: int, pid: int) -> None:
        """只向目标窗口发 `WM_CLOSE`；不杀进程（进程由 Session.terminate 收尾）。"""
        _check_windows()
        if self.is_desktop(int(hwnd)):
            raise Win32Error("拒绝关闭桌面 / Shell 窗口")
        value = wintypes.DWORD()
        user32.GetWindowThreadProcessId(wintypes.HWND(int(hwnd)), ctypes.byref(value))
        if int(value.value) != int(pid):
            raise Win32Error("目标 HWND 不属于被测 PID，拒绝关闭")
        user32.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT,
                                        wintypes.WPARAM, wintypes.LPARAM]
        user32.PostMessageW(wintypes.HWND(int(hwnd)), WM_CLOSE, 0, 0)


def _crop_bgra(pixels: bytes, left: int, top: int, width: int, height: int,
               source_width: int = 0, source_height: int = 0) -> bytes:
    """从 BGRA 大图裁剪客户区。尺寸由像素长度反推（自顶向下）。"""
    total = len(pixels) // 4
    if source_width and source_height:
        sw, sh = int(source_width), int(source_height)
    else:
        # 本模块只在 PrintWindow 全窗抓取时调用；调用方会先按 window_w/h 生成，
        # 所以这里用常见比例反推不可靠，改由 capture_window 显式传入。
        raise ValueError("crop_bgra 需要源尺寸")
    if sw * sh != total:
        raise ValueError("源尺寸与像素长度不符")
    if left < 0 or top < 0 or width <= 0 or height <= 0:
        raise ValueError("裁剪区域非法")
    if left + width > sw or top + height > sh:
        raise ValueError("裁剪区域越界")
    stride = sw * 4
    out_stride = width * 4
    out = bytearray(out_stride * height)
    for row in range(height):
        src = (top + row) * stride + left * 4
        dst = row * out_stride
        out[dst:dst + out_stride] = pixels[src:src + out_stride]
    return bytes(out)


def _bgra_has_content(pixels: bytes | None) -> bool:
    """快速判断 BGRA 里是否有非黑像素（用于 PrintWindow / BitBlt 回退选择）。

    这里只做粗筛；正式判据在 `window_probe.capture_usable`（亮度方差 / 颜色数）。
    """
    if not pixels:
        return False
    stride = max(1, len(pixels) // 4096)
    stride -= stride % 4 or 0
    if stride < 4:
        stride = 4
    seen = 0
    for index in range(0, len(pixels) - 3, stride):
        b, g, r = pixels[index], pixels[index + 1], pixels[index + 2]
        if b > 12 or g > 12 or r > 12:
            seen += 1
            if seen >= 8:
                return True
    return False
