"""定向键鼠消息序列的契约：按 winit 0.30.13 的读法构造 lParam、按它的配对规则
排顺序。

这些用例不建窗口：`win32.py` 里「怎么排消息」是纯函数（`build_key_press_sequence`
/ `build_text_key_sequence` / `build_click_sequence` / `character_lparam` /
`character_key` / `dialog_address_point`），Linux 上直接单测；发送方法用
`RecordingBackend` 桩掉 Win32 调用，断言「挂起 → 投递 → 恢复」的顺序；只有真正
调 `PostMessageW` / `SuspendThread` 的实现需要 Windows，那部分由这里的 ctypes
原型用例与 `test_delivery_contract.py` 的静态契约一起兜住。
"""

from __future__ import annotations

import ast
import ctypes
import pathlib
import unittest
import unittest.mock

import win32
import window_probe
import windows_smoke


def bits(lparam: int) -> dict:
    value = int(lparam) & 0xFFFFFFFF
    return {
        "repeat": value & 0xFFFF,
        "scancode": (value >> 16) & 0xFF,
        "extended": bool(value & 0x01000000),
        "previous": bool(value & 0x40000000),
        "transition": bool(value & 0x80000000),
    }


class KeySequenceTests(unittest.TestCase):
    """winit `keyboard.rs::destructure_key_lparam` 读的是 bit16-23 / bit24 /
    bit30 / bit31；`repeat` = bit30 ^ bit31。"""

    def test_keydown_has_scancode_and_is_not_a_repeat(self) -> None:
        sequence = win32.build_key_press_sequence(win32.VK_RETURN, 0x1C, False)
        self.assertEqual([message for message, _, _ in sequence],
                         [win32.WM_KEYDOWN, win32.WM_KEYUP])
        down = bits(sequence[0][2])
        self.assertEqual(down["scancode"], 0x1C)
        self.assertEqual(down["repeat"], 1)
        self.assertFalse(down["extended"])
        # winit 的 `repeat` = previous ^ transition：首次按下必须是 0。
        self.assertFalse(down["previous"])
        self.assertFalse(down["transition"])

    def test_keyup_sets_previous_and_transition(self) -> None:
        sequence = win32.build_key_press_sequence(win32.VK_RETURN, 0x1C, False)
        up = bits(sequence[1][2])
        self.assertEqual(up["scancode"], 0x1C)
        self.assertTrue(up["previous"])
        self.assertTrue(up["transition"])

    def test_extended_key_keeps_bit24(self) -> None:
        sequence = win32.build_key_press_sequence(win32.VK_DOWN, 0x50, True)
        self.assertTrue(bits(sequence[0][2])["extended"])
        self.assertTrue(bits(sequence[1][2])["extended"])

    def test_text_sequence_is_down_char_up(self) -> None:
        # 真机（run 47056576819）否定了「只投 keydown 让目标翻译」：文字必须由
        # 我们投的 WM_CHAR 提供，所以一个字符是三条消息、顺序固定。
        sequence = win32.build_text_key_sequence(0x41, 0x1E, False, "a")
        self.assertEqual([message for message, _, _ in sequence],
                         [win32.WM_KEYDOWN, win32.WM_CHAR, win32.WM_KEYUP])
        self.assertEqual(sequence[0][1], 0x41)      # wParam = 真实 VK
        self.assertEqual(sequence[1][1], ord("a"))  # wParam = UTF-16 码元
        self.assertEqual(bits(sequence[0][2])["scancode"], 0x1E)
        self.assertEqual(bits(sequence[2][2])["previous"], True)
        self.assertEqual(bits(sequence[2][2])["transition"], True)

    def test_text_sequence_rejects_non_bmp_characters(self) -> None:
        with self.assertRaises(win32.Win32Error):
            win32.character_key("\U0001F600")

    def test_character_key_uses_layout_then_falls_back(self) -> None:
        # VkKeyScanW 返回低字节虚拟键码 + 高字节 shift 状态。
        vk, scancode, extended = win32.character_key(
            "a", key_scan=lambda code: 0x0041,
            to_scancode=lambda vk: 0x001E)
        self.assertEqual((vk, scancode, extended), (0x41, 0x1E, False))
        # 扩展键：MAPVK_VK_TO_VSC_EX 把 E0 标在高位。
        vk, scancode, extended = win32.character_key(
            "/", key_scan=lambda code: 0x006F,
            to_scancode=lambda vk: 0xE035)
        self.assertEqual((vk, scancode, extended), (0x6F, 0x35, True))
        # 当前布局没有这个字符（VkKeyScanW == -1）=> VK_PACKET + 扫描码 0，
        # 文字仍然由我们投的 WM_CHAR 提供（CJK 搜索词就走这条）。
        vk, scancode, extended = win32.character_key(
            "。", key_scan=lambda code: -1,
            to_scancode=lambda vk: 0x0000)
        self.assertEqual((vk, scancode, extended), (win32.VK_PACKET, 0, False))

    def test_shipped_code_still_uses_the_layout_lookup(self) -> None:
        # 回归：VK_PACKET-only 方案在真机上一个字符都进不去，文字路径必须继续走
        # VkKeyScanW/MapVirtualKeyW + 自己的 WM_CHAR。
        source = pathlib.Path(win32.__file__).read_text(encoding="utf-8")
        self.assertIn("vk_key_scan(user32.VkKeyScanW", source)
        self.assertIn("def _char_key", source)
        sequence = win32.build_text_key_sequence(win32.VK_PACKET, 0, False, "色")
        self.assertEqual(sequence[1], (win32.WM_CHAR, ord("色"), 1))


class VkKeyScanPrototypeTests(unittest.TestCase):
    """用与 user32.VkKeyScanW 相同的 ctypes 原型（WCHAR → SHORT）回调 Python，
    在 Linux 上也能验证参数转换（run 47033562088：传 int 给 WCHAR 抛 ArgumentError）。"""

    def _prototype(self, impl):
        proto = ctypes.CFUNCTYPE(ctypes.c_short, ctypes.c_wchar)
        return proto(impl)

    def test_passes_a_single_character_string(self) -> None:
        seen = []

        def impl(ch):
            seen.append(ch)
            return 0x0141

        self.assertEqual(win32.vk_key_scan(self._prototype(impl), ord("A")), 0x0141)
        self.assertEqual(seen, ["A"])

    def test_minus_one_survives_short_return(self) -> None:
        self.assertEqual(
            win32.vk_key_scan(self._prototype(lambda ch: -1), ord("\u00e9")), -1)

    def test_raw_int_argument_is_rejected_by_prototype(self) -> None:
        # 对照：旧写法直接把 int 传给 WCHAR 原型就会失败。
        with self.assertRaises(ctypes.ArgumentError):
            self._prototype(lambda ch: 0)(ord("A"))


class ThreadHandlePrototypeTests(unittest.TestCase):
    """`OpenThread` / `SuspendThread` / `ResumeThread` 的原型契约。

    真机风险有两个：把 HANDLE 声明成 `int` / `c_uint32` 会在 Win64 上把 64 位
    句柄截断；把 `DWORD` 返回值声明成有符号类型会让 `(DWORD)-1` 与失败判据对不上。
    这里用与 win32.py 相同的 ctypes 原型复现这两件事，并对源码里的声明做静态钉。
    """

    POINTER_SIZE = ctypes.sizeof(ctypes.c_void_p)
    BIG_HANDLE = 0x7FF812345678

    def test_handle_restype_round_trips_a_64bit_value(self) -> None:
        proto = ctypes.CFUNCTYPE(ctypes.c_void_p, ctypes.c_uint32, ctypes.c_int,
                                 ctypes.c_uint32)
        if self.POINTER_SIZE < 8:  # pragma: no cover - 32 位解释器上没有 64 位句柄
            self.assertEqual(proto(lambda tid, inherit, access: 0x1234)(7, 0, 2),
                             0x1234)
            return
        self.assertEqual(proto(lambda tid, inherit, access: self.BIG_HANDLE)(7, 0, 2),
                         self.BIG_HANDLE)

    def test_int_restype_would_truncate_the_handle(self) -> None:
        # 反例：声明成 c_uint32 / c_int 就只剩低 32 位（真机上会拿到坏句柄）。
        truncated = ctypes.CFUNCTYPE(ctypes.c_uint32)(
            lambda: self.BIG_HANDLE)()
        self.assertNotEqual(truncated, self.BIG_HANDLE)
        self.assertEqual(truncated, self.BIG_HANDLE & 0xFFFFFFFF)

    def test_handle_argument_accepts_a_full_width_handle(self) -> None:
        seen = []

        def impl(handle):
            seen.append(handle)
            return 0

        proto = ctypes.CFUNCTYPE(ctypes.c_uint32, ctypes.c_void_p)(impl)
        proto(self.BIG_HANDLE)
        self.assertEqual(seen[0], self.BIG_HANDLE)

    def test_dword_restype_matches_the_suspend_failure_sentinel(self) -> None:
        proto = ctypes.CFUNCTYPE(ctypes.c_uint32)
        self.assertEqual(proto(lambda: -1)(), win32.SUSPEND_FAILED)
        self.assertEqual(proto(lambda: 0)(), 0)
        self.assertNotEqual(proto(lambda: 1)(), win32.SUSPEND_FAILED)

    def test_source_declares_handle_and_dword_types(self) -> None:
        # 静态钉住 win32.py 里的声明：句柄必须是 wintypes.HANDLE（c_void_p），
        # 计数必须是 wintypes.DWORD；不能出现 int / c_uint32 / c_int。
        tree = ast.parse(pathlib.Path(win32.__file__).read_text(encoding="utf-8"),
                         filename="win32.py")
        declared: dict[str, str] = {}
        for node in ast.walk(tree):
            if not isinstance(node, ast.Assign) or len(node.targets) != 1:
                continue
            target = node.targets[0]
            if not isinstance(target, ast.Attribute):
                continue
            owner = target.value
            if not isinstance(owner, ast.Attribute):
                continue
            name = f"{ast.unparse(owner)}.{target.attr}"
            declared[name] = ast.unparse(node.value)
        expected = {
            "kernel32.OpenThread.argtypes":
                "[wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]",
            "kernel32.OpenThread.restype": "wintypes.HANDLE",
            "kernel32.SuspendThread.argtypes": "[wintypes.HANDLE]",
            "kernel32.SuspendThread.restype": "wintypes.DWORD",
            "kernel32.ResumeThread.argtypes": "[wintypes.HANDLE]",
            "kernel32.ResumeThread.restype": "wintypes.DWORD",
            "kernel32.CloseHandle.argtypes": "[wintypes.HANDLE]",
            "kernel32.CloseHandle.restype": "wintypes.BOOL",
        }
        for name, value in expected.items():
            with self.subTest(name=name):
                self.assertEqual(declared.get(name), value)


class FlushBarrierTests(unittest.TestCase):
    """`_flush`：只向目标 HWND 发一条 `WM_NULL`，超时按 blocked 处理。"""

    class _Backend(win32.Win32):
        def __init__(self, results: list[bool]) -> None:
            self._sleep = lambda _seconds: None
            self.desktop_hwnds = (0, 0)
            self.results = list(results)
            self.calls: list[tuple] = []

        def _target_pid(self, hwnd: int) -> int:
            return 42

        def is_desktop(self, hwnd: int) -> bool:
            return False

        def is_window(self, hwnd: int) -> bool:
            return True

    def _run(self, results: list[bool]) -> "FlushBarrierTests._Backend":
        backend = self._Backend(results)

        def fake_send(hwnd, message, wparam, lparam, flags, timeout, result):
            backend.calls.append((int(hwnd), int(message), int(wparam),
                                  int(lparam), int(flags), int(timeout)))
            return 1 if backend.results.pop(0) else 0

        with unittest.mock.patch.object(win32, "user32") as user32_stub, \
                unittest.mock.patch.object(win32, "wintypes") as wintypes_stub:
            wintypes_stub.HWND.side_effect = lambda value: value
            user32_stub.SendMessageTimeoutW.side_effect = fake_send
            backend._flush(100, 42)
        return backend

    def test_barrier_is_a_wm_null_to_the_target_hwnd(self) -> None:
        backend = self._run([True])
        self.assertEqual(len(backend.calls), 1)
        hwnd, message, wparam, lparam, flags, timeout = backend.calls[0]
        self.assertEqual(hwnd, 100)
        self.assertEqual(message, win32.WM_NULL)
        self.assertEqual((wparam, lparam), (0, 0))
        # 阻塞式（SMTO_BLOCK）+ 目标挂起就放弃，且有明确超时。
        self.assertTrue(flags & win32.SMTO_BLOCK)
        self.assertTrue(flags & win32.SMTO_ABORTIFHUNG)
        self.assertEqual(timeout, win32.FLUSH_TIMEOUT_MS)

    def test_barrier_refuses_foreign_or_desktop_windows(self) -> None:
        backend = self._Backend([True])
        backend._target_pid = lambda hwnd: 7  # type: ignore[method-assign]
        with unittest.mock.patch.object(win32, "user32") as user32_stub:
            with self.assertRaises(win32.FocusBlocked):
                backend._flush(100, 42)
        self.assertFalse(user32_stub.SendMessageTimeoutW.called)

    def test_barrier_timeout_is_blocked_not_success(self) -> None:
        with unittest.mock.patch.object(win32, "user32") as user32_stub, \
                unittest.mock.patch.object(win32, "wintypes") as wintypes_stub:
            wintypes_stub.HWND.side_effect = lambda value: value
            user32_stub.SendMessageTimeoutW.return_value = 0
            backend = self._Backend([])
            with self.assertRaises(win32.FocusBlocked) as caught:
                backend._flush(100, 42)
        self.assertIn("SendMessageTimeoutW", str(caught.exception))


class ClickSequenceTests(unittest.TestCase):
    def test_click_moves_first_then_presses(self) -> None:
        sequence = win32.build_click_sequence(120, 240)
        self.assertEqual([message for message, _, _ in sequence],
                         [win32.WM_MOUSEMOVE, win32.WM_LBUTTONDOWN,
                          win32.WM_LBUTTONUP])
        for _, _, lparam in sequence:
            self.assertEqual(lparam & 0xFFFF, 120)
            self.assertEqual((lparam >> 16) & 0xFFFF, 240)
        self.assertEqual(sequence[1][1], win32.MK_LBUTTON)
        self.assertEqual(sequence[2][1], 0)

    def test_dialog_address_point_is_inside_client(self) -> None:
        for width, height in ((800, 600), (1280, 720), (1920, 1080)):
            x, y = win32.dialog_address_point((width, height))
            self.assertTrue(0 <= x < width, (width, x))
            self.assertTrue(0 <= y < height, (height, y))
            # 地址框在面板左侧、面板上部：x 应偏左，y 在上半区。
            self.assertLess(x, width // 2)
            self.assertLess(y, height // 2)

    def test_dialog_address_point_is_clamped(self) -> None:
        x, y = win32.dialog_address_point((10, 10))
        self.assertGreaterEqual(x, 0)
        self.assertGreaterEqual(y, 0)
        self.assertLess(x, 10)
        self.assertLess(y, 10)


class ScreenChangedTests(unittest.TestCase):
    def test_scrim_darkening_counts_as_change(self) -> None:
        before = {"mean_luma": 60.0}
        after = {"mean_luma": 12.0}
        self.assertTrue(window_probe.screen_changed(before, after))

    def test_static_screen_is_not_a_change(self) -> None:
        self.assertFalse(window_probe.screen_changed({"mean_luma": 60.0},
                                                     {"mean_luma": 60.2}))

    def test_missing_frame_is_not_a_change(self) -> None:
        self.assertFalse(window_probe.screen_changed(None, {"mean_luma": 1.0}))
        self.assertFalse(window_probe.screen_changed({"mean_luma": 1.0}, None))


class RecordingBackend(win32.Win32):
    """桩掉所有 Win32 调用，按发生顺序记录事件（Linux 可跑）。

    `events` 里既记 `post` 也记 `open/suspend/resume/close/flush`，用来断言
    “挂起 → 三条消息 → 恢复”的原子性与异常路径下的成对恢复。
    """

    THREAD_ID = 4242
    SELF_THREAD_ID = 1
    OWNER_PID = 42

    def __init__(self, fail: str = "", fail_message: int | None = None) -> None:
        self._sleep = lambda _seconds: None
        self.desktop_hwnds = (0, 0)
        self.events: list[tuple] = []
        self.fail = fail
        self.fail_message = fail_message

    # ---- 前台 / 归属 ----
    def focus_state(self, hwnd: int, pid: int) -> dict:
        return {"foreground_hwnd": int(hwnd), "foreground_pid": int(pid),
                "focus_hwnd": 0, "focus_pid": 0}

    def _target_pid(self, hwnd: int) -> int:
        return self.OWNER_PID

    def is_desktop(self, hwnd: int) -> bool:
        return False

    def is_window(self, hwnd: int) -> bool:
        return True

    def current_thread_id(self) -> int:
        return self.SELF_THREAD_ID

    def window_thread_id(self, hwnd: int, pid: int) -> int:
        self.events.append(("window_thread", int(hwnd), int(pid)))
        return self.THREAD_ID

    # ---- 线程挂起（桩）----
    def _open_thread(self, thread_id: int):
        if self.fail == "open":
            raise win32.FocusBlocked("OpenThread 失败（桩）")
        self.events.append(("open", int(thread_id)))
        return f"handle:{thread_id}"

    def _close_thread(self, handle) -> None:
        self.events.append(("close", handle))

    def _suspend(self, handle) -> int:
        if self.fail == "suspend":
            raise win32.FocusBlocked("SuspendThread 失败（桩）")
        self.events.append(("suspend", handle))
        return 0

    def _resume(self, handle) -> int:
        self.events.append(("resume", handle))
        if self.fail == "resume":
            raise win32.FocusBlocked("ResumeThread 连续 3 次失败（桩）")
        return 1

    # ---- 投递 ----
    def _post(self, hwnd: int, pid: int, message: int, wparam: int,
              lparam: int) -> None:
        self.events.append(("post", int(message), int(wparam), int(lparam)))
        if self.fail == "post" and int(message) == self.fail_message:
            raise win32.FocusBlocked("PostMessageW 被拒绝（桩）")

    def vk_to_scancode(self, vk: int) -> int:
        return 0x1C

    def _char_key(self, character: str) -> tuple[int, int, bool]:
        return (0x41, 0x1E, False)

    def _flush(self, hwnd: int, pid: int) -> None:
        self.events.append(("flush", int(hwnd), int(pid)))

    # ---- 断言辅助 ----
    def messages(self) -> list[int]:
        return [event[1] for event in self.events if event[0] == "post"]

    def sent(self) -> list[tuple[int, int, int]]:
        return [(event[1], event[2], event[3]) for event in self.events
                if event[0] == "post"]

    def sequence(self) -> list[str]:
        return [event[0] for event in self.events]


class SendSequenceTests(unittest.TestCase):
    """发送方法实际排进队列的消息顺序（winit 的配对规则 + 原子入队）。"""

    def test_post_text_sends_focus_then_down_char_up_per_char(self) -> None:
        backend = RecordingBackend()
        backend.post_text(100, 42, "ab")
        self.assertEqual(backend.messages(), [
            win32.WM_SETFOCUS,
            win32.WM_KEYDOWN, win32.WM_CHAR, win32.WM_KEYUP,
            win32.WM_KEYDOWN, win32.WM_CHAR, win32.WM_KEYUP,
        ])
        chars = [wparam for message, wparam, _ in backend.sent()
                 if message == win32.WM_CHAR]
        self.assertEqual(chars, [ord("a"), ord("b")])

    def test_post_text_flushes_the_target_queue_after_each_character(self) -> None:
        backend = RecordingBackend()
        backend.post_text(100, 42, "abc")
        self.assertEqual([event for event in backend.events
                          if event[0] == "flush"], [("flush", 100, 42)] * 3)

    def test_post_key_sends_focus_down_up(self) -> None:
        backend = RecordingBackend()
        backend.post_key(100, 42, win32.VK_TAB)
        self.assertEqual(backend.messages(), [win32.WM_SETFOCUS,
                                              win32.WM_KEYDOWN,
                                              win32.WM_KEYUP])
        self.assertEqual(bits(backend.sent()[1][2])["scancode"], 0x0F)

    def test_post_key_maps_unknown_vk_to_scancode(self) -> None:
        backend = RecordingBackend()
        backend.post_key(100, 42, 0x41)
        self.assertEqual(bits(backend.sent()[1][2])["scancode"], 0x1C)

    def test_post_key_never_uses_the_vk_as_scancode(self) -> None:
        # 回归：以前未知键会把 VK 直接当扫描码（`(vk, False)`）。
        backend = RecordingBackend()
        backend.post_key(100, 42, 0x41)
        self.assertNotEqual(bits(backend.sent()[1][2])["scancode"], 0x41)


class AtomicPostTests(unittest.TestCase):
    """三条消息必须在目标 UI 线程被挂起期间一次入队（run 47043357661 的竞态）。"""

    def test_text_group_is_posted_while_the_target_thread_is_suspended(self) -> None:
        backend = RecordingBackend()
        backend.post_text(100, 42, "a")
        sequence = backend.sequence()
        suspend = sequence.index("suspend")
        resume = sequence.index("resume", suspend)
        keydown = sequence.index("post", suspend)
        char = sequence.index("post", keydown + 1)
        keyup = sequence.index("post", char + 1)
        self.assertLess(suspend, keydown)
        self.assertLess(keydown, char)
        self.assertLess(char, keyup)
        self.assertLess(keyup, resume)
        # 三条消息之间不能再有别的动作（尤其是不能提前恢复线程）。
        self.assertEqual(backend.messages()[1:4],
                         [win32.WM_KEYDOWN, win32.WM_CHAR, win32.WM_KEYUP])
        self.assertEqual(backend.sent()[2][1], ord("a"))
        # 线程句柄成对关闭，且挂起在前、关闭在后。
        self.assertEqual(sequence[suspend - 1], "open")
        self.assertLess(resume, sequence.index("close"))

    def test_every_character_gets_its_own_suspend_resume_pair(self) -> None:
        backend = RecordingBackend()
        backend.post_text(100, 42, "abc")
        self.assertEqual(backend.sequence().count("suspend"), 3)
        self.assertEqual(backend.sequence().count("resume"), 3)

    def test_post_key_is_atomic_too(self) -> None:
        backend = RecordingBackend()
        backend.post_key(100, 42, win32.VK_TAB)
        sequence = backend.sequence()
        suspend = sequence.index("suspend")
        self.assertLess(suspend, sequence.index("post", suspend))
        self.assertLess(sequence.index("post", suspend),
                        sequence.index("resume", suspend))

    def test_resume_runs_even_when_a_post_raises(self) -> None:
        backend = RecordingBackend(fail="post", fail_message=win32.WM_CHAR)
        with self.assertRaises(win32.FocusBlocked):
            backend.post_text(100, 42, "a")
        sequence = backend.sequence()
        self.assertIn("suspend", sequence)
        self.assertIn("resume", sequence)
        self.assertLess(sequence.index("suspend"), sequence.index("resume"))
        self.assertIn("close", sequence)
        # 恢复之后不再继续投这个字符的剩余消息。
        self.assertNotIn(win32.WM_KEYUP, backend.messages())

    def test_suspend_failure_blocks_without_posting_anything(self) -> None:
        backend = RecordingBackend(fail="suspend")
        with self.assertRaises(win32.FocusBlocked):
            backend.post_atomic(100, 42, win32.build_text_key_sequence(
                0x41, 0x1E, False, "a"))
        self.assertEqual(backend.messages(), [])
        self.assertNotIn("resume", backend.sequence())
        self.assertIn("close", backend.sequence())

    def test_open_failure_blocks_without_posting_any_input(self) -> None:
        backend = RecordingBackend(fail="open")
        with self.assertRaises(win32.FocusBlocked):
            backend.post_text(100, 42, "a")
        # `WM_SETFOCUS` 是投递前的焦点提示，不是文字输入；按键 / 字符一条都不许投。
        for message in (win32.WM_KEYDOWN, win32.WM_CHAR, win32.WM_KEYUP):
            self.assertNotIn(message, backend.messages())
        self.assertNotIn("suspend", backend.sequence())

    def test_resume_failure_is_reported_not_swallowed(self) -> None:
        backend = RecordingBackend(fail="resume")
        with self.assertRaises(win32.FocusBlocked):
            backend.post_text(100, 42, "a")
        self.assertIn("resume", backend.sequence())


class _Wintypes:
    """Linux 上 `win32.wintypes` 是 None；给需要真 ctypes 类型的桩用。"""

    DWORD = ctypes.c_ulong
    HWND = staticmethod(lambda value: value)  # type: ignore[assignment]


class WindowThreadTests(unittest.TestCase):
    """`window_thread_id`：只要不是“被测 pid 的另一个线程”就拒绝挂起。"""

    class _Backend(win32.Win32):
        def __init__(self) -> None:
            self._sleep = lambda _seconds: None
            self.desktop_hwnds = (0, 0)
            self.self_thread = 1

        def current_thread_id(self) -> int:
            return self.self_thread

        def is_desktop(self, hwnd: int) -> bool:
            return False

        def is_window(self, hwnd: int) -> bool:
            return True

    def _call(self, thread_id: int, owner_pid: int,
              self_thread: int = 1) -> int:
        backend = self._Backend()
        backend.self_thread = self_thread
        with unittest.mock.patch.object(win32, "user32") as user32_stub, \
                unittest.mock.patch.object(win32, "wintypes", _Wintypes):
            def fake_get(hwnd, out):
                # 第二个参数是 byref(DWORD())：桩把窗口所属 pid 写进去。
                out._obj.value = owner_pid
                return thread_id

            user32_stub.GetWindowThreadProcessId.side_effect = fake_get
            return backend.window_thread_id(100, 42)

    def test_returns_the_window_thread_when_it_belongs_to_the_pid(self) -> None:
        self.assertEqual(self._call(4242, 42), 4242)

    def test_refuses_a_window_belonging_to_another_pid(self) -> None:
        with self.assertRaises(win32.FocusBlocked):
            self._call(4242, 7)

    def test_refuses_to_suspend_our_own_thread(self) -> None:
        with self.assertRaises(win32.FocusBlocked):
            self._call(1, 42, self_thread=1)

    def test_zero_thread_id_is_window_gone(self) -> None:
        with self.assertRaises(win32.WindowGone):
            self._call(0, 42)


class ResumeRetryTests(unittest.TestCase):
    """`ResumeThread` 失败会重试；一直失败才报错（目标线程会一直挂着）。"""

    class _Backend(win32.Win32):
        def __init__(self, results: list[int]) -> None:
            self._sleep = lambda _seconds: None
            self.desktop_hwnds = (0, 0)
            self.results = list(results)
            self.calls = 0

        def _close_thread(self, handle) -> None:
            return None

    def _resume(self, results: list[int]) -> int:
        backend = self._Backend(results)

        def fake_resume(handle):
            backend.calls += 1
            return backend.results.pop(0)

        with unittest.mock.patch.object(win32, "kernel32") as kernel32_stub:
            kernel32_stub.ResumeThread.side_effect = fake_resume
            return backend._resume("handle")

    def test_retries_until_the_thread_is_resumed(self) -> None:
        self.assertEqual(
            self._resume([win32.SUSPEND_FAILED, win32.SUSPEND_FAILED, 1]), 1)

    def test_gives_up_loudly_after_the_configured_attempts(self) -> None:
        with self.assertRaises(win32.FocusBlocked):
            self._resume([win32.SUSPEND_FAILED] * win32.RESUME_ATTEMPTS)


class SuspendSettleTests(unittest.TestCase):
    def test_settles_before_posting(self) -> None:
        """挂起是异步生效的：投递前必须留一点余量让目标真的停下来。"""
        slept: list[float] = []
        backend = RecordingBackend()
        backend._sleep = lambda seconds: slept.append(seconds)
        backend.post_atomic(100, 42, win32.build_text_key_sequence(
            0x41, 0x1E, False, "a"))
        self.assertEqual(slept, [win32.SUSPEND_SETTLE_S])
        self.assertGreater(win32.SUSPEND_SETTLE_S, 0)

    def test_no_settle_when_the_group_is_empty(self) -> None:
        slept: list[float] = []
        backend = RecordingBackend()
        backend._sleep = lambda seconds: slept.append(seconds)
        backend.post_atomic(100, 42, [])
        self.assertEqual(slept, [win32.SUSPEND_SETTLE_S])


class ClickSequenceSendTests(unittest.TestCase):
    class _Point(ctypes.Structure):
        _fields_ = [("x", ctypes.c_long), ("y", ctypes.c_long)]

    def test_click_client_moves_before_pressing(self) -> None:
        backend = RecordingBackend()
        backend.client_rect = lambda hwnd: (800, 600)  # type: ignore[method-assign]
        sent: list[tuple[int, int, int]] = []
        backend._post = lambda hwnd, pid, message, wparam, lparam: sent.append(
            (int(message), int(wparam), int(lparam)))  # type: ignore[method-assign]
        created: list[ClickSequenceSendTests._Point] = []

        def point_factory(x: int, y: int) -> "ClickSequenceSendTests._Point":
            point = ClickSequenceSendTests._Point(x, y)
            created.append(point)
            return point

        # 跳过 ClientToScreen / WindowFromPoint 这些 Win32 调用。
        original = backend._require_foreground
        backend._require_foreground = lambda hwnd, pid: {  # type: ignore[method-assign]
            "foreground_hwnd": hwnd, "foreground_pid": pid}
        try:
            with unittest.mock.patch.object(win32, "user32") as user32_stub, \
                    unittest.mock.patch.object(win32, "wintypes") as wintypes_stub, \
                    unittest.mock.patch.object(win32, "POINT", point_factory,
                                                create=True):
                wintypes_stub.HWND.side_effect = lambda value: value
                user32_stub.ClientToScreen.return_value = True
                user32_stub.WindowFromPoint.return_value = 100
                user32_stub.GetAncestor.return_value = 100
                backend.click_client(100, 42, 120, 240)
        finally:
            backend._require_foreground = original  # type: ignore[method-assign]
        # ClientToScreen / HitTest 收到的是客户区坐标，不能被改成屏幕坐标。
        self.assertEqual([(point.x, point.y) for point in created], [(120, 240)])
        self.assertEqual([message for message, _, _ in sent],
                         [win32.WM_SETFOCUS, win32.WM_MOUSEMOVE,
                          win32.WM_LBUTTONDOWN, win32.WM_LBUTTONUP])


class FocusedBorderTests(unittest.TestCase):
    """地址框聚焦判定只读产品自己画的边框（`add_server.slint`）。"""

    WIDTH, HEIGHT = 1280, 800
    ACCENT = (229, 9, 20)
    PANEL = (28, 28, 32)

    def canvas(self, border: tuple[int, int, int] | None) -> dict:
        pixels = bytearray([24, 24, 28] * self.WIDTH * self.HEIGHT)
        left = (self.WIDTH - windows_smoke.DIALOG_WIDTH) // 2
        top = (self.HEIGHT - windows_smoke.DIALOG_HEIGHT) // 2
        x0 = left + windows_smoke.ADDRESS_LEFT
        y0 = top + windows_smoke.ADDRESS_TOP
        width = windows_smoke.ADDRESS_WIDTH
        height = windows_smoke.ADDRESS_HEIGHT

        def fill(x, y, w, h, rgb) -> None:
            for py in range(y, y + h):
                for px in range(x, x + w):
                    offset = (py * self.WIDTH + px) * 3
                    pixels[offset:offset + 3] = bytes(rgb)

        fill(x0, y0, width, height, self.PANEL)
        if border is not None:
            fill(x0, y0, width, 1, border)
            fill(x0, y0 + height - 1, width, 1, border)
        return {"width": self.WIDTH, "height": self.HEIGHT, "channels": 3,
                "pixels": bytes(pixels)}

    def test_accent_border_means_focused(self) -> None:
        self.assertTrue(windows_smoke._is_input_focused(self.canvas(self.ACCENT)))

    def test_grey_border_means_not_focused(self) -> None:
        self.assertFalse(windows_smoke._is_input_focused(
            self.canvas((128, 128, 128))))

    def test_plain_panel_means_not_focused(self) -> None:
        self.assertFalse(windows_smoke._is_input_focused(self.canvas(None)))

    def test_address_point_lands_inside_the_address_box(self) -> None:
        width, height = self.WIDTH, self.HEIGHT
        x, y = win32.dialog_address_point((width, height))
        left = (width - windows_smoke.DIALOG_WIDTH) // 2
        top = (height - windows_smoke.DIALOG_HEIGHT) // 2
        x0 = left + windows_smoke.ADDRESS_LEFT
        y0 = top + windows_smoke.ADDRESS_TOP
        self.assertTrue(x0 <= x < x0 + windows_smoke.ADDRESS_WIDTH, (x, x0))
        self.assertTrue(y0 <= y < y0 + windows_smoke.ADDRESS_HEIGHT, (y, y0))


class DialogOpenTests(unittest.TestCase):
    """点击后必须确认画面真的变了，否则不盲打键盘。"""

    WIDTH, HEIGHT = 800, 600
    ACCENT = (229, 9, 20)

    def frame(self, dim: float = 1.0) -> dict:
        width, height = self.WIDTH, self.HEIGHT
        pixels = bytearray()
        for y in range(height):
            for x in range(width):
                inside = (360 <= x < 520 and 380 <= y < 424)
                rgb = self.ACCENT if inside else (24, 24, 28)
                pixels.extend([int(rgb[2] * dim), int(rgb[1] * dim),
                               int(rgb[0] * dim), 0])
        return {"width": width, "height": height, "channels": 4,
                "pixels": bytes(pixels), "method": "printwindow"}

    class Backend:
        def __init__(self, frames: list[dict]) -> None:
            self.frames = frames
            self.index = 0
            self.clicks: list[tuple[int, int]] = []

        def ensure_foreground(self, hwnd: int, pid: int) -> dict:
            return {}

        def capture_window(self, hwnd: int, pid: int) -> dict:
            frame = self.frames[min(self.index, len(self.frames) - 1)]
            self.index += 1
            return frame

        def click_client(self, hwnd: int, pid: int, x: int, y: int) -> None:
            self.clicks.append((int(x), int(y)))

    def test_click_that_changes_nothing_blocks_with_evidence(self) -> None:
        frame = self.frame()
        backend = self.Backend([frame])
        # 同一个静态画面：点击后亮度不变。
        with unittest.mock.patch.object(windows_smoke.time, "sleep"):
            with self.assertRaises(windows_smoke.Blocked) as caught:
                windows_smoke.open_connect_dialog(backend, 100, 42)  # type: ignore[arg-type]
        self.assertIn("定向点击没有打开", str(caught.exception))
        self.assertIn("画面没变", str(caught.exception))
        self.assertTrue(backend.clicks)

    def test_scrim_appearing_counts_as_opened_dialog(self) -> None:
        backend = self.Backend([self.frame(), self.frame(dim=0.2)])
        with unittest.mock.patch.object(windows_smoke.time, "sleep"):
            windows_smoke.open_connect_dialog(backend, 100, 42)  # type: ignore[arg-type]
        self.assertEqual(len(backend.clicks), 1)


if __name__ == "__main__":
    unittest.main()
