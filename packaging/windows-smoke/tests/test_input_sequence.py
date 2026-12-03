"""定向键鼠消息序列的契约：按 winit 0.30.13 的读法构造 lParam、按它的配对规则
排顺序。

这些用例不建窗口：`win32.py` 里「怎么排消息」是纯函数（`build_key_press_sequence`
/ `build_text_messages` / `build_click_sequence` / `character_lparam` /
`dialog_address_point`），Linux 上直接单测；只有真正调 `PostMessageW` /
`SendMessageTimeoutW` 的发送方法需要 Windows，那部分靠
`test_delivery_contract.py` 的静态契约兜住。
"""

from __future__ import annotations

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

    def test_text_message_is_a_single_vk_packet_keydown(self) -> None:
        # 一个字符 = 一条消息。多一条 WM_CHAR 就够让 winit 的配对出现竞态，
        # 多一条 WM_KEYUP 就会把字符挤掉（run 47043357661 的根因）。
        sequence = win32.build_text_messages("a")
        self.assertEqual(len(sequence), 1)
        message, wparam, lparam = sequence[0]
        self.assertEqual(message, win32.WM_KEYDOWN)
        self.assertEqual(wparam, win32.VK_PACKET)
        # bit0-15 重复次数=1，bit16-31 是 UTF-16 码元。
        self.assertEqual(bits(lparam)["repeat"], 1)
        self.assertEqual((int(lparam) & 0xFFFFFFFF) >> 16, ord("a"))
        self.assertEqual(bits(lparam)["scancode"], ord("a") & 0xFF)

    def test_text_message_carries_shifted_characters_verbatim(self) -> None:
        # `_` / `:` / 大写都要原样带过去：它们不再依赖 VkKeyScanW 的 Shift 状态，
        # 也不再依赖宿主真实键盘是否按住 Shift。
        for character in ("_", ":", "/", "-", "A", "Z", "0", "色"):
            with self.subTest(character=character):
                _message, wparam, lparam = win32.build_text_messages(character)[0]
                self.assertEqual(wparam, win32.VK_PACKET)
                self.assertEqual((int(lparam) & 0xFFFFFFFF) >> 16,
                                 ord(character))
                self.assertEqual(int(lparam) & 0xFFFF, 1)

    def test_text_message_keeps_surrogate_range_code_units(self) -> None:
        # CJK 的码元高位会落到 bit24 以上：那是码元本身，不能当扩展位 / 重复位。
        for character in ("色", "\u4e2d", "\u8272"):
            with self.subTest(character=character):
                lparam = win32.character_lparam(character)
                self.assertEqual((lparam & 0xFFFFFFFF) >> 16, ord(character))
                self.assertGreaterEqual(lparam & 0x80000000, 0)

    def test_text_message_rejects_non_bmp(self) -> None:
        with self.assertRaises(win32.Win32Error):
            win32.build_text_messages("\U0001F600")

    def test_no_layout_lookup_is_left_in_the_shipped_code_path(self) -> None:
        # 文字走 VK_PACKET：`post_text` 不再问 `VkKeyScanW` 布局 / Shift 状态。
        source = (pathlib.Path(win32.__file__).read_text(encoding="utf-8"))
        self.assertNotIn("VkKeyScanW(", source)
        self.assertEqual(win32.build_text_messages(":")[0][1], win32.VK_PACKET)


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
    """桩掉所有 Win32 调用，只记录 `_post` 发出的消息（Linux 可跑）。"""

    def __init__(self) -> None:
        self._sleep = lambda _seconds: None
        self.desktop_hwnds = (0, 0)
        self.sent: list[tuple[int, int, int]] = []
        self.flushes: list[tuple[int, int]] = []
        self.scancode_calls: list[tuple[int, int]] = []

    # ---- 前台 / 归属 ----
    def focus_state(self, hwnd: int, pid: int) -> dict:
        return {"foreground_hwnd": int(hwnd), "foreground_pid": int(pid),
                "focus_hwnd": 0, "focus_pid": 0}

    def _target_pid(self, hwnd: int) -> int:
        return 42

    def is_desktop(self, hwnd: int) -> bool:
        return False

    def is_window(self, hwnd: int) -> bool:
        return True

    def _post(self, hwnd: int, pid: int, message: int, wparam: int,
              lparam: int) -> None:
        self.sent.append((int(message), int(wparam), int(lparam)))

    def vk_to_scancode(self, vk: int) -> int:
        return 0x1C

    def _flush(self, hwnd: int, pid: int) -> None:
        self.flushes.append((int(hwnd), int(pid)))

    def messages(self) -> list[int]:
        return [message for message, _, _ in self.sent]


class SendSequenceTests(unittest.TestCase):
    """发送方法实际排进队列的消息顺序（winit 的配对规则）。"""

    def test_post_text_sends_one_keydown_per_character(self) -> None:
        backend = RecordingBackend()
        backend.post_text(100, 42, "ab")
        self.assertEqual(backend.messages(), [
            win32.WM_SETFOCUS,
            win32.WM_KEYDOWN, win32.WM_KEYDOWN,
        ])
        self.assertEqual([wparam for message, wparam, _ in backend.sent
                          if message == win32.WM_KEYDOWN],
                         [win32.VK_PACKET, win32.VK_PACKET])
        self.assertEqual([(int(lparam) & 0xFFFFFFFF) >> 16
                          for message, _, lparam in backend.sent
                          if message == win32.WM_KEYDOWN],
                         [ord("a"), ord("b")])

    def test_post_text_never_posts_its_own_char_or_keyup(self) -> None:
        # 回归：这两条消息以前和 WM_KEYDOWN 一起投，会被目标线程的
        # TranslateMessage 抢在前面，导致丢字 / 重字 / 变成未按 Shift 的字符。
        backend = RecordingBackend()
        backend.post_text(100, 42, "aB_:")
        self.assertNotIn(win32.WM_CHAR, backend.messages())
        self.assertNotIn(win32.WM_KEYUP, backend.messages())

    def test_post_text_flushes_the_target_queue_after_each_character(self) -> None:
        backend = RecordingBackend()
        backend.post_text(100, 42, "abc")
        self.assertEqual(backend.flushes, [(100, 42)] * 3)

    def test_injected_text_never_depends_on_shift_state(self) -> None:
        backend = RecordingBackend()
        backend.post_text(100, 42, "http://127.0.0.1:8096")
        down = [item for item in backend.sent if item[0] == win32.WM_KEYDOWN]
        self.assertTrue(down)
        for _message, wparam, _lparam in down:
            self.assertEqual(wparam, win32.VK_PACKET)
        colon = [int(lparam) & 0xFFFFFFFF for _message, _wparam, lparam in down
                 if (int(lparam) & 0xFFFFFFFF) >> 16 == ord(":")]
        self.assertTrue(colon)

    def test_post_key_sends_focus_down_up(self) -> None:
        backend = RecordingBackend()
        backend.post_key(100, 42, win32.VK_TAB)
        self.assertEqual(backend.messages(), [win32.WM_SETFOCUS,
                                              win32.WM_KEYDOWN,
                                              win32.WM_KEYUP])
        self.assertEqual(bits(backend.sent[1][2])["scancode"], 0x0F)

    def test_post_key_maps_unknown_vk_to_scancode(self) -> None:
        backend = RecordingBackend()
        backend.post_key(100, 42, 0x41)
        self.assertEqual(bits(backend.sent[1][2])["scancode"], 0x1C)

    def test_post_key_never_uses_the_vk_as_scancode(self) -> None:
        # 回归：以前未知键会把 VK 直接当扫描码（`(vk, False)`）。
        backend = RecordingBackend()
        backend.post_key(100, 42, 0x41)
        self.assertNotEqual(bits(backend.sent[1][2])["scancode"], 0x41)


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
