#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""Windows 真窗口后端：枚举 / 前台校验 / 只抓目标窗口 / **定向**键鼠消息。

安全边界（与 README 的硬约束一一对应）：

- **不用全局输入队列**：没有 `SendInput` / `keybd_event` / `SetCursorPos` /
  剪贴板。键鼠通过 `PostMessageW` 直接投递到被测 HWND（`WM_SETFOCUS` /
  `WM_KEYDOWN` / `WM_KEYUP` / `WM_MOUSEMOVE` / `WM_LBUTTONDOWN` /
  `WM_LBUTTONUP`），消息目标在内核里就是那一个 HWND，不会进入前台窗口的输入
  队列。`WM_MOUSEMOVE` 是必需的：Slint 的 winit 适配层用最近一次
  `CursorMoved` 给鼠标事件定位。
- **文字的原子入队**：一个字符 = `WM_KEYDOWN`（真实 VK + 扫描码）→ 我们自己的
  `WM_CHAR`（文字来源）→ `WM_KEYUP`。这三条必须在目标线程取走第一条之前全部
  入队，否则 winit 的 `WM_KEYDOWN → WM_CHAR` 配对会落空、字符被当成 IME 消息
  丢掉（run 47043357661）。做法是 `post_atomic`：**暂停目标窗口所属的 UI 线程**
  → 投递整组消息 → 恢复线程（`finally` 里成对恢复）。挂起的是被测进程自己的
  线程，不是全局输入，也不碰前台。真机已否定「只投一条 `WM_KEYDOWN`
  (`VK_PACKET`) 让目标自己翻译」的方案（run 47056576819：0 字符）。
- **只抓目标窗口**：`PrintWindow(hwnd, ...)`；失败才回退到
  `GetDC(hwnd)+BitBlt`。代码里没有全桌面 DC 或桌面窗口截图路径。抓之前还
  要求目标窗口在前台、且它客户区中心点下的根窗口就是目标窗口，
  否则 blocked，避免抓到一个被别的窗口盖住的画面。
- **每条消息都先核验目标归属**：HWND 属于被测 PID、不是桌面 / Shell、窗口仍
  存在；点击坐标还必须命中本 PID 的同一个根窗口。
- 所有句柄都在本模块用完即释放（DC / DIB / 桌面句柄）。

本模块只在 Windows 上实例化；纯逻辑（消息序列构造、lParam 位域、字符→键映射、
坐标换算）都是模块级函数，Linux 上可单测。
"""

from __future__ import annotations

import ctypes
import os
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
    """目标窗口不在前台 / 不能确认它是目标：此时不发送任何输入。

    这是安全边界，不是「换一个窗口再试」的提示。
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
VK_PACKET = 0xE7
VK_TAB = 0x09
VK_RETURN = 0x0D
VK_ESCAPE = 0x1B
VK_SPACE = 0x20
VK_DOWN = 0x28
VK_UP = 0x26
VK_LEFT = 0x25
VK_RIGHT = 0x27
WM_KEYDOWN = 0x0100
WM_KEYUP = 0x0101
WM_CHAR = 0x0102
WM_SETFOCUS = 0x0007
WM_MOUSEMOVE = 0x0200
WM_LBUTTONDOWN = 0x0201
WM_LBUTTONUP = 0x0202
WM_CLOSE = 0x0010
WM_NULL = 0x0000

MK_LBUTTON = 0x0001
# `MapVirtualKeyW` 的转换类型：`VK -> 扫描码`（简单 / 带 E0 高位）。
MAPVK_VK_TO_VSC = 0
MAPVK_VK_TO_VSC_EX = 4
# `SendMessageTimeoutW` 的标志与超时（见 `Win32._flush` 的同步屏障）。
SMTO_BLOCK = 0x0001
SMTO_ABORTIFHUNG = 0x0002
FLUSH_TIMEOUT_MS = 2000
ERROR_TIMEOUT = 1460
# `OpenThread` 只取挂起 / 恢复权限；`SuspendThread` 失败返回 (DWORD)-1。
THREAD_SUSPEND_RESUME = 0x0002
SUSPEND_FAILED = 0xFFFFFFFF
# `SuspendThread` 是**异步生效**的：内核用 IPI 让目标处理器在下一次返回用户态
# 之前把它停住（通常几微秒）。投递前留一点余量，让它真的停下来再开始入队。
SUSPEND_SETTLE_S = 0.0005
RESUME_ATTEMPTS = 3

# “添加服务器”对话框的布局常数：面板 440px 宽、内容高度约 404px（两者都居中），
# 面板内边距 `space-6=40px`，地址输入框从内容顶部约 100px 处开始、高 `input-height=36px`。
# 与 `crates/nova-ui/ui/components/add_server.slint` + `theme.slint` 对齐。
DIALOG_WIDTH = 440
DIALOG_HEIGHT = 404
DIALOG_ADDRESS_LEFT = 40
DIALOG_ADDRESS_TOP = 100
DIALOG_ADDRESS_WIDTH = 360
DIALOG_ADDRESS_HEIGHT = 36

# 常用键的物理扫描码；winit 用 lParam 里的扫描码构造 physical key。
KEY_SCANCODES = {
    VK_TAB: (0x0F, False),
    VK_RETURN: (0x1C, False),
    VK_ESCAPE: (0x01, False),
    VK_SPACE: (0x39, False),
    VK_DOWN: (0x50, True),
    VK_UP: (0x48, True),
    VK_LEFT: (0x4B, True),
    VK_RIGHT: (0x4D, True),
}


if IS_WINDOWS:
    # 64 位 Windows 上 HWND / HDC / HGDIOBJ / HANDLE 都是指针宽度；wintypes 已按
    # 平台声明（c_void_p），这里直接沿用，不手写 c_uint32 之类会在 x64 上截断。
    LPARAM = wintypes.LPARAM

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
    user32.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT,
                                    wintypes.WPARAM, wintypes.LPARAM]
    user32.PostMessageW.restype = wintypes.BOOL
    user32.MapVirtualKeyW.argtypes = [wintypes.UINT, wintypes.UINT]
    user32.MapVirtualKeyW.restype = wintypes.UINT
    user32.VkKeyScanW.argtypes = [wintypes.WCHAR]
    user32.VkKeyScanW.restype = ctypes.c_short
    # 句柄一律 `wintypes.HANDLE`（= `c_void_p`）：Win64 的 HANDLE 是 64 位，
    # 声明成 int / c_uint32 会在返回时被截断成无效句柄。
    kernel32.OpenThread.argtypes = [wintypes.DWORD, wintypes.BOOL,
                                    wintypes.DWORD]
    kernel32.OpenThread.restype = wintypes.HANDLE
    kernel32.SuspendThread.argtypes = [wintypes.HANDLE]
    kernel32.SuspendThread.restype = wintypes.DWORD
    kernel32.ResumeThread.argtypes = [wintypes.HANDLE]
    kernel32.ResumeThread.restype = wintypes.DWORD
    kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    kernel32.CloseHandle.restype = wintypes.BOOL
    # `SendMessageTimeoutW` 只用来发一条无副作用的 `WM_NULL` 同步屏障（`_flush`）：
    # 目标仍然只有被测 HWND，不碰全局输入队列。最后一个参数是 `PDWORD_PTR`。
    user32.SendMessageTimeoutW.argtypes = [
        wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM,
        wintypes.UINT, wintypes.UINT, ctypes.POINTER(ctypes.c_size_t)]
    user32.SendMessageTimeoutW.restype = ctypes.c_ssize_t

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


def _last_error_code() -> int:
    """`GetLastError` 的快照；非 Windows 上 ctypes 没有这个接口，返回 0。"""
    getter = getattr(ctypes, "get_last_error", None)
    return int(getter()) if getter is not None else 0


def _last_error() -> str:
    if not IS_WINDOWS:
        return "n/a"
    return f"WinError {_last_error_code()}"


def _hwnd_value(hwnd) -> int:
    return int(hwnd or 0)


def build_key_lparam(scancode: int, extended: bool, previous_down: bool,
                     transition_up: bool, repeat: int = 1) -> int:
    """按 Windows `WM_KEYUP/DOWN` 的 lParam 位域构造参数。"""
    # WM_KEY* 的 lParam：bit0-15 重复次数，bit16-23 扫描码，bit24 扩展位。
    # winit 用 bit30 ^ bit31 判 `repeat`（`keyboard.rs` 的 `destructure_key_lparam`），
    # 所以首次按下必须 `previous_down=0 / transition_up=0`。
    word = (max(1, int(repeat)) & 0xFFFF) | ((int(scancode) & 0xFF) << 16)
    if extended:
        word |= 0x01000000
    if previous_down:
        word |= 0x40000000
    if transition_up:
        word |= 0x80000000
        word |= 0x40000000
    # LPARAM 在 32/64 位 Windows 上都是有符号的；显式转成 int32，避免
    # ctypes 在 32 位 Python 上把 0xC0000001 当溢出。
    return word - (1 << 32) if word & 0x80000000 else word


def build_key_press_sequence(vk: int, scancode: int, extended: bool,
                             repeat: int = 1) -> list[tuple[int, int, int]]:
    """一次真实按键的定向消息序列：`WM_KEYDOWN` → `WM_KEYUP`。

    lParam 按 winit 的读法构造（`keyboard.rs:destructure_key_lparam`）：
    重复次数=1、有扫描码、扩展位按实际、按下时 bit30/31 都为 0，
    抬起时 `previous=1 / transition=1`。
    """
    down = build_key_lparam(scancode, extended, False, False, repeat)
    up = build_key_lparam(scancode, extended, True, True, repeat)
    return [(WM_KEYDOWN, int(vk), down), (WM_KEYUP, int(vk), up)]


def build_text_key_sequence(vk: int, scancode: int, extended: bool,
                            character: str) -> list[tuple[int, int, int]]:
    """一个字符的三条定向消息：`WM_KEYDOWN` → `WM_CHAR` → `WM_KEYUP`。

    文字来源是**我们自己**投的 `WM_CHAR`。真机证据（run 47056576819）：只投一条
    `WM_KEYDOWN(VK_PACKET)`、让目标的 `TranslateMessage` 按 lParam 里的码元生成
    字符——这在 Wine 上成立，但在真实 Windows 上一次字符都没有产生（夹具 0 个
    请求 / 0 次登录尝试）：真机的 `TranslateMessage` 不从 `PostMessage` 投的
    消息里取 VK_PACKET 的码元（那是内核输入包里的数据，`SendInput` 才有），
    所以只投 keydown 等于什么都不输入。旧的三消息方案在 run 47040090400 /
    47047289886 都是 15/15，也印证了文字来自我们投的 `WM_CHAR`。

    顺序不能变：winit 的 `KeyEventBuilder` 处理 `WM_KEYDOWN` 时用
    `PeekMessageW(hwnd, WM_KEYFIRST..WM_KEYLAST)` 看下一条按键消息，只有紧跟
    `WM_CHAR`（或 `WM_DEADCHAR`）才把字符挂到这个按键事件上；否则它立刻 finalize
    一个没有文字的事件，随后到达的 `WM_CHAR` 因为 `event_info` 为空被当成 IME
    消息丢掉（run 47043357661 的登录 0 成功）。

    所以这三条**必须在目标线程取走第一条之前全部入队**——由
    `Win32.post_atomic`（挂起目标 UI 线程期间投递）保证，不能裸投。
    """
    down, up = build_key_press_sequence(vk, scancode, extended)
    return [down, (WM_CHAR, ord(character), 1), up]


def build_mouse_lparam(x: int, y: int) -> int:
    """客户区坐标的鼠标消息 lParam：低 16 位 x、高 16 位 y。"""
    return ((int(y) & 0xFFFF) << 16) | (int(x) & 0xFFFF)


def dialog_address_point(client: tuple[int, int]) -> tuple[int, int]:
    """“添加服务器”对话框里地址输入框的客户区坐标（取框内靠左的点）。

    布局常数来自 `components/add_server.slint` 与 `theme.slint`：面板 440px 宽、
    垂直居中；内容从 `space-6(40px)` 开始，依次是标题（`font-22`）、`space-4(16px)`、
    标签（`font-12`）、`space-1(4px)`、输入框（`input-height 36px`）。x 取输入框内
    靠左处，避免落到居中显示的文字上。坐标只用于向目标 HWND 投递点击，错了也只
    会落在目标窗口里。
    """
    width, height = int(client[0]), int(client[1])
    left = (width - DIALOG_WIDTH) // 2
    top = (height - DIALOG_HEIGHT) // 2
    x = left + DIALOG_ADDRESS_LEFT + 24
    y = top + DIALOG_ADDRESS_TOP + DIALOG_ADDRESS_HEIGHT // 2
    return (max(0, min(x, width - 1)), max(0, min(y, height - 1)))


def build_click_sequence(x: int, y: int) -> list[tuple[int, int, int]]:
    """一次定向点击：先 `WM_MOUSEMOVE`，再按下 / 抬起。

    `WM_MOUSEMOVE` 不是可选的：Slint 的 winit 适配层用**最近一次
    `CursorMoved`** 的位置给鼠标事件定位（`i-slint-backend-winit` 的
    `winitwindowadapter.rs`：`MouseInput` 分支读 `self.cursor_pos`，该字段初值
    是 `(0, 0)`，只在 `CursorMoved` 里更新）。只发 `WM_LBUTTONDOWN` 会让点击
    落在窗口左上角。winit 的 `WM_MOUSEMOVE` 直接用 lParam 的客户区坐标
    （`event_loop.rs` 的 `WM_MOUSEMOVE` 分支），所以定向发一条就够。
    """
    lparam = build_mouse_lparam(x, y)
    return [(WM_MOUSEMOVE, 0, lparam),
            (WM_LBUTTONDOWN, MK_LBUTTON, lparam),
            (WM_LBUTTONUP, 0, lparam)]


def character_key(character: str, key_scan=None, to_scancode=None) -> tuple[int, int, bool]:
    """把 BMP 字符映射成 `(vk, 扫描码, 扩展位)`；无映射时回退 `VK_PACKET`。

    `key_scan` / `to_scancode` 是 `VkKeyScanW` / `MapVirtualKeyW` 的注入点
    （Linux 上单测直接传桩）。winit 用 lParam 里的扫描码构造 `physical_key`；
    布局里没有这个字符（`VkKeyScanW` 返回 -1）时退回 `VK_PACKET` + 扫描码 0，
    文字仍然由我们投的 `WM_CHAR` 提供。
    """
    if len(character) != 1:
        raise Win32Error("character_key 只接受单个字符")
    code = ord(character)
    if code > 0xFFFF:
        raise Win32Error("character_key 只接受 BMP 字符")
    vk = 0
    if key_scan is not None:
        packed = int(key_scan(code))
        # `VkKeyScanW` 返回 -1 = 当前布局没有这个字符；低字节是虚拟键码，
        # 高字节是需要的 Shift 状态（我们不用它：文字来自我们投的 WM_CHAR）。
        if packed != -1:
            vk = packed & 0xFF
    if not vk:
        return (VK_PACKET, 0, False)
    scancode = int(to_scancode(vk)) if to_scancode is not None else 0
    # `MAPVK_VK_TO_VSC_EX` 把扩展键标在 0xE0 高位上。
    extended = (scancode & 0xE000) != 0
    return (vk, scancode & 0xFF, extended)


def vk_key_scan(function, code: int) -> int:
    """以 `VkKeyScanW` 的原型（参数 `WCHAR`、返回 `SHORT`）调用 `function`。

    ctypes 的 `wintypes.WCHAR` 参数只收长度为 1 的 `str`，传 `int` 会抛
    `ArgumentError`（run 47033562088 就是这么失败的：桩化单测绕过了这一层）。
    """
    return int(function(chr(int(code))))


def focus_allowed(state: dict, hwnd: int, pid: int) -> bool:
    """纯函数：当前前台 / 焦点是否允许把消息投给这个窗口。"""
    target = int(hwnd)
    target_pid = int(pid)
    return (int(state.get("foreground_hwnd") or 0) == target
            and int(state.get("foreground_pid") or 0) == target_pid
            and int(state.get("focus_pid") or 0) in (0, target_pid))


def click_allowed(hit_pid: int, hit_root: int, hwnd: int, pid: int) -> bool:
    """纯函数：鼠标坐标下方的根窗口是否就是目标窗口。"""
    return int(hit_pid) == int(pid) and int(hit_root) == int(hwnd)


def search_icon_point(client: tuple[int, int]) -> tuple[int, int]:
    """顶栏搜索图标的估算客户区坐标（仅用于点击自己的窗口）。

    `navbar.slint`：搜索控件 36px、右侧与「设置」之间 `space-5=24px`；设置文本
    约 40px；`gutter` 在非 1920 视口为宽度的 4%。顶栏固定 72px、搜索控件垂直
    居中，所以 y 取 36px，而不是按窗口高度百分比。即使有 1~2 个字宽偏差也仍
    落在 36px 的搜索控件内。点击只发给目标 HWND，坐标错了也只会落在目标窗口里，
    不会变成全局输入。
    """
    width, height = int(client[0]), int(client[1])
    gutter = 60 if width >= 1920 else max(1, int(round(width * 0.04)))
    x = max(0, width - gutter - 82)
    y = max(0, min(height - 1, 36))
    return x, y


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
        return (max(1, int(client.right - client.left)),
                max(1, int(client.bottom - client.top)))

    # ---- 目标归属 / 前台 / 焦点 ----
    def _target_pid(self, hwnd: int) -> int:
        value = wintypes.DWORD()
        user32.GetWindowThreadProcessId(wintypes.HWND(hwnd),
                                        ctypes.byref(value))
        return int(value.value)

    def focus_state(self, hwnd: int, pid: int) -> dict:
        """当前前台 / 焦点归属。用于消息投递前的核验。"""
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
                    focus_pid = self._target_pid(focus)
        target = int(hwnd)
        target_pid = int(pid)
        return {
            "foreground_hwnd": foreground,
            "foreground_pid": foreground_pid,
            "focus_hwnd": focus,
            "focus_pid": focus_pid,
            "foreground_owned": foreground == target and foreground_pid == target_pid,
            # 有些单 HWND 的 GUI 应用（winit / Slint 就是这种）没有子控件焦点：
            # `hwndFocus == 0`，消息仍然发给前台顶层窗口。此时只有顶层确实是
            # 目标窗口才接受；否则一律拒绝。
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
        if self._target_pid(hwnd) != pid:
            raise FocusBlocked("目标 HWND 不属于被测 PID，拒绝发送输入")
        state = self.focus_state(hwnd, pid)
        if focus_allowed(state, hwnd, pid):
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
                    user32.AttachThreadInput(current_thread, foreground_thread,
                                             False)
            self._sleep(0.12)
            state = self.focus_state(hwnd, pid)
            if focus_allowed(state, hwnd, pid):
                return state
        state = self.focus_state(hwnd, pid)
        if not state["foreground_owned"]:
            raise FocusBlocked(
                "无法把被测窗口置为前台：当前前台窗口不属于被测 PID。"
                "为避免把消息投给错误目标，已停止。")
        raise FocusBlocked(
            "被测窗口在前台，但键盘焦点不属于它（GetGUIThreadInfo）。")

    # ---- 抓取（只抓目标窗口） ----
    def _assert_target_at_client_center(self, hwnd: int, pid: int) -> None:
        width, height = self.client_rect(hwnd)
        point = POINT(width // 2, height // 2)
        if not user32.ClientToScreen(wintypes.HWND(hwnd), ctypes.byref(point)):
            raise WindowGone(f"ClientToScreen 失败（{_last_error()}）")
        hit = _hwnd_value(user32.WindowFromPoint(point))
        if not hit:
            raise FocusBlocked("目标窗口客户区中心点下没有窗口；拒绝抓取")
        root = _hwnd_value(user32.GetAncestor(wintypes.HWND(hit), GA_ROOT))
        if not click_allowed(self._target_pid(hit), root, hwnd, pid):
            raise FocusBlocked(
                "目标窗口客户区被其他窗口覆盖；拒绝抓取，避免把别人的画面当证据")

    def capture_window(self, hwnd: int, pid: int) -> dict:
        """抓目标窗口的客户区。

        返回 `{"width","height","channels":4,"pixels":BGRA,"method"}`。
        像素是自顶向下（`biHeight = -h`），alpha 在 GDI 抓取里通常为 0。
        """
        _check_windows()
        hwnd = int(hwnd)
        pid = int(pid)
        if self.is_desktop(hwnd):
            raise Win32Error("拒绝抓取桌面 / Shell 窗口")
        if not self.is_window(hwnd):
            raise WindowGone("目标窗口不存在")
        if self._target_pid(hwnd) != pid:
            raise Win32Error("目标 HWND 不属于被测 PID，拒绝抓取")
        state = self.focus_state(hwnd, pid)
        if not focus_allowed(state, hwnd, pid):
            raise FocusBlocked("目标窗口不在前台 / 焦点不属于它；拒绝抓取")
        self._assert_target_at_client_center(hwnd, pid)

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

    # ---- 定向消息（PostMessage，只到目标 HWND） ----
    def _message_target(self, hwnd: int, pid: int) -> None:
        if self.is_desktop(hwnd):
            raise FocusBlocked("目标 HWND 是桌面 / Shell 窗口，拒绝投递消息")
        if not self.is_window(hwnd):
            raise WindowGone("目标窗口已销毁")
        if self._target_pid(hwnd) != int(pid):
            raise FocusBlocked("目标 HWND 不属于被测 PID，拒绝投递消息")

    def _require_foreground(self, hwnd: int, pid: int) -> dict:
        self._message_target(hwnd, pid)
        state = self.focus_state(hwnd, pid)
        if not focus_allowed(state, hwnd, pid):
            raise FocusBlocked(
                "目标窗口不在前台 / 焦点不属于被测 PID；拒绝投递输入消息")
        return state

    def _post(self, hwnd: int, pid: int, message: int, wparam: int,
              lparam: int) -> None:
        self._message_target(hwnd, pid)
        if not user32.PostMessageW(wintypes.HWND(hwnd), message,
                                   wparam, lparam):
            # UIPI / 目标线程拒绝消息：无法证明输入只到目标窗口，按 blocked 处理。
            raise FocusBlocked(
                f"PostMessageW(0x{message:04x}) 被拒绝（{_last_error()}）；"
                "无法定向投递输入")

    def current_thread_id(self) -> int:
        """本进程当前线程 id（用来拒绝“挂起自己”）。"""
        return int(kernel32.GetCurrentThreadId())

    def window_thread_id(self, hwnd: int, pid: int) -> int:
        """目标窗口的 UI 线程 id；不属于期望 pid（或就是本线程）时拒绝。"""
        value = wintypes.DWORD()
        thread_id = int(user32.GetWindowThreadProcessId(
            wintypes.HWND(hwnd), ctypes.byref(value)))
        owner = int(value.value)
        if not thread_id:
            raise WindowGone("GetWindowThreadProcessId 返回 0：目标窗口没有 UI 线程")
        if owner != int(pid):
            raise FocusBlocked(
                "目标窗口所属进程不是被测 PID，拒绝挂起它的线程")
        if thread_id == self.current_thread_id():
            raise FocusBlocked(
                "目标窗口的 UI 线程就是本进程线程，拒绝挂起自己")
        return thread_id

    def _open_thread(self, thread_id: int):
        """`OpenThread(THREAD_SUSPEND_RESUME)`；失败抛 `FocusBlocked`。"""
        handle = kernel32.OpenThread(THREAD_SUSPEND_RESUME, False,
                                     int(thread_id))
        if not handle:
            raise FocusBlocked(
                f"OpenThread(THREAD_SUSPEND_RESUME) 失败（{_last_error()}）："
                "无法原子化投递输入")
        return handle

    def _close_thread(self, handle) -> None:
        if handle:
            kernel32.CloseHandle(handle)

    def _suspend(self, handle) -> int:
        """`SuspendThread`；失败抛 `FocusBlocked`（调用方不得继续投递）。"""
        count = int(kernel32.SuspendThread(handle))
        if count == SUSPEND_FAILED:
            raise FocusBlocked(
                f"SuspendThread 失败（{_last_error()}）："
                "无法保证整组消息在目标线程取走第一条之前全部入队")
        return count

    def _resume(self, handle) -> int:
        """`ResumeThread`；重试几次仍失败才抛（目标线程会一直挂住）。"""
        for attempt in range(RESUME_ATTEMPTS):
            count = int(kernel32.ResumeThread(handle))
            if count != SUSPEND_FAILED:
                return count
            if attempt + 1 < RESUME_ATTEMPTS:
                self._sleep(0.01)
        raise FocusBlocked(
            f"ResumeThread 连续 {RESUME_ATTEMPTS} 次失败（{_last_error()}）："
            "被测 UI 线程仍处于挂起状态")

    def post_atomic(self, hwnd: int, pid: int,
                    messages: list[tuple[int, int, int]]) -> None:
        """在目标 UI 线程暂停期间把一组消息**一次性**入队，然后恢复线程。

        为什么必须暂停：winit 只在 `WM_KEYDOWN` 之后**紧跟** `WM_CHAR` 时把字符
        挂到该按键事件上。三条消息是三次 `PostMessageW`，目标线程若在中间取走
        `WM_KEYDOWN`（llvmpipe 占满 CPU 的 runner 上偶尔会撞上），字符就丢了。
        暂停期间 `PostMessageW` 由 win32k 直接入队，不需要目标线程参与，所以
        恢复之后它看到的是完整的一组消息。

        安全边界：

        - 挂起的是**被测进程自己**的窗口线程（`GetWindowThreadProcessId` 拿 tid
          并核对 pid；是本线程则拒绝），不是全局输入、不抢前台、不动键位状态；
        - 暂停期间只调 `PostMessageW`（不发 `SendMessage`，不碰任何需要目标线程
          配合的 API），所以不会因为目标线程持有锁而死锁；
        - `ResumeThread` 在 `finally` 里，异常路径也一定恢复；
        - 任何一步失败都直接抛 `FocusBlocked`（上层判 blocked），**不**退回到
          无保护的裸投递。
        """
        self._require_foreground(hwnd, pid)
        thread_id = self.window_thread_id(hwnd, pid)
        handle = self._open_thread(thread_id)
        try:
            self._suspend(handle)
            try:
                # `SuspendThread` 异步生效（内核用 IPI 让目标处理器在下一次返回
                # 用户态之前停下），这里留一点余量再开始入队。
                self._sleep(SUSPEND_SETTLE_S)
                for message, wparam, lparam in messages:
                    self._post(hwnd, pid, message, wparam, lparam)
            finally:
                self._resume(handle)
        finally:
            self._close_thread(handle)

    def post_key(self, hwnd: int, pid: int, vk: int,
                 scancode: int | None = None,
                 extended: bool | None = None) -> None:
        """把一次 key down/up 定向投递到目标 HWND（同样原子入队）。"""
        self._require_foreground(hwnd, pid)
        if scancode is None:
            scancode, mapped_extended = KEY_SCANCODES.get(int(vk), (0, False))
            if not scancode:
                scancode = self.vk_to_scancode(int(vk))
        else:
            mapped_extended = bool(extended)
        if extended is not None:
            mapped_extended = bool(extended)
        self._focus_messages(hwnd, pid)
        self.post_atomic(hwnd, pid,
                         build_key_press_sequence(int(vk), int(scancode),
                                                  bool(mapped_extended)))

    def vk_to_scancode(self, vk: int) -> int:
        """`MapVirtualKeyW(vk, MAPVK_VK_TO_VSC)`；拿不到映射时返回 0。"""
        try:
            return int(user32.MapVirtualKeyW(int(vk), MAPVK_VK_TO_VSC)) & 0xFF
        except (AttributeError, OSError):
            return 0

    def _char_key(self, character: str) -> tuple[int, int, bool]:
        """字符 → `(vk, 扫描码, 扩展位)`，使用本机布局（`VkKeyScanW`）。"""
        def key_scan(code: int) -> int:
            return vk_key_scan(user32.VkKeyScanW, code)

        return character_key(character, key_scan=key_scan,
                             to_scancode=lambda vk: user32.MapVirtualKeyW(
                                 int(vk), MAPVK_VK_TO_VSC_EX))

    def _flush(self, hwnd: int, pid: int) -> None:
        """向目标 HWND 投一条 `WM_NULL` 同步屏障，等它把消息泵走一轮。

        安全边界不变：`SendMessageTimeoutW` 的目标仍然只有被测 HWND（消息体是
        无副作用的 `WM_NULL`），不进入任何全局输入队列，也不抢焦点 / 不动键位
        状态。它只用来**限流与健康检查**：每投完一个字符，确认目标还活着并且
        把队列处理掉了，再投下一个。

        正确性**不**依赖这个屏障（原子性由 `post_atomic` 的挂起/恢复保证），
        因此这里**不能**在目标线程被挂起时调用；超时按投递失败处理
        （fail closed）。
        """
        self._message_target(hwnd, pid)
        result = ctypes.c_size_t(0)
        ok = user32.SendMessageTimeoutW(
            wintypes.HWND(hwnd), WM_NULL, 0, 0,
            SMTO_ABORTIFHUNG | SMTO_BLOCK, FLUSH_TIMEOUT_MS,
            ctypes.byref(result))
        if not ok:
            if _last_error_code() == ERROR_TIMEOUT:
                raise FocusBlocked(
                    f"目标窗口 {FLUSH_TIMEOUT_MS}ms 内没有处理完消息队列："
                    "无法确认上一组输入已经被消费，已停止投递")
            raise FocusBlocked(
                f"SendMessageTimeoutW(WM_NULL) 失败（{_last_error()}）："
                "无法同步目标窗口的消息队列，已停止投递")

    def post_text(self, hwnd: int, pid: int, text: str) -> None:
        """逐字符定向发送：`WM_KEYDOWN` → `WM_CHAR` → `WM_KEYUP`，整组原子入队。

        不用 `SendInput`、不碰剪贴板；文字由我们投的 `WM_CHAR` 提供（真机证据见
        `build_text_key_sequence`）。每个字符的三条消息用 `post_atomic` 在目标 UI
        线程暂停期间一次投完，之后用一个 `WM_NULL` 屏障确认目标处理完了再投下一
        个字符。
        """
        self._focus_messages(hwnd, pid)
        for character in text:
            vk, scancode, extended = self._char_key(character)
            self.post_atomic(
                hwnd, pid,
                build_text_key_sequence(vk, scancode, extended, character))
            self._flush(hwnd, pid)

    def _focus_messages(self, hwnd: int, pid: int) -> None:
        """先给目标 HWND 补一条 `WM_SETFOCUS`，再发键盘 / 鼠标消息。

        winit 只在收到 `WM_SETFOCUS` 时才把窗口状态标为 focused 并向应用发
        `Focused(true)`（`event_loop.rs` 的 `WM_SETFOCUS` 分支）；如果后台焦点
        变化没变成窗口消息，Slint 的 winit 适配层就不会把窗口标成 active。
        这里不发 `WM_ACTIVATE`：winit 把它转给 `DefWindowProcW`，对键鼠事件没有影响。
        wparam 按文档是“失焦窗口”，这里填 0（不伪造具体窗口）；winit 不读它。
        """
        self._post(hwnd, pid, WM_SETFOCUS, 0, 0)

    def click_client(self, hwnd: int, pid: int, x: int, y: int) -> dict:
        """定向点击目标客户区内的点；坐标下的根窗口必须是同一目标。"""
        self._require_foreground(hwnd, pid)
        width, height = self.client_rect(hwnd)
        x = max(0, min(int(x), width - 1))
        y = max(0, min(int(y), height - 1))
        point = POINT(x, y)
        if not user32.ClientToScreen(wintypes.HWND(hwnd), ctypes.byref(point)):
            raise WindowGone(f"ClientToScreen 失败（{_last_error()}）")
        hit = _hwnd_value(user32.WindowFromPoint(point))
        if not hit:
            raise FocusBlocked("点击位置下方没有窗口；拒绝投递点击")
        root = _hwnd_value(user32.GetAncestor(wintypes.HWND(hit), GA_ROOT))
        if not click_allowed(self._target_pid(hit), root, hwnd, pid):
            raise FocusBlocked(
                "点击位置下方的窗口不属于被测 PID / 不是目标窗口；拒绝投递点击")
        self._focus_messages(hwnd, pid)
        for message, wparam, lparam in build_click_sequence(x, y):
            self._post(hwnd, pid, message, wparam, lparam)
        return self._require_foreground(hwnd, pid)

    # ---- 收尾 ----
    def close_window(self, hwnd: int, pid: int) -> None:
        """只向目标窗口发 `WM_CLOSE`；不杀进程（进程由 Session 收尾）。"""
        _check_windows()
        self._message_target(int(hwnd), int(pid))
        self._post(int(hwnd), int(pid), WM_CLOSE, 0, 0)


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
