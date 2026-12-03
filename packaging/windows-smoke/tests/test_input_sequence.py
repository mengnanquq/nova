"""定向键鼠消息序列的契约：按 winit 0.30.13 的读法构造 lParam、按它的配对规则
排顺序。

这些用例不建窗口：`win32.py` 里「怎么排消息」是纯函数（`build_key_press_sequence`
/ `build_text_key_sequence` / `build_click_sequence` / `character_key` /
`dialog_address_point`），Linux 上直接单测；只有真正调 `PostMessageW` 的发送
方法需要 Windows，那部分靠 `test_delivery_contract.py` 的静态契约兜住。
"""

from __future__ import annotations

import ctypes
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
        sequence = win32.build_text_key_sequence(0x41, 0x1E, False, "a")
        self.assertEqual([message for message, _, _ in sequence],
                         [win32.WM_KEYDOWN, win32.WM_CHAR, win32.WM_KEYUP])
        self.assertEqual(sequence[0][1], 0x41)      # wParam = VK
        self.assertEqual(sequence[1][1], ord("a"))  # wParam = UTF-16 码元
        self.assertEqual(bits(sequence[0][2])["scancode"], 0x1E)

    def test_text_sequence_keydown_carries_no_vk_packet(self) -> None:
        sequence = win32.build_text_key_sequence(0x41, 0x1E, False, "a")
        self.assertNotEqual(sequence[0][1], win32.VK_PACKET)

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
        # 当前布局没有这个字符（VkKeyScanW == -1）=> VK_PACKET + 扫描码 0。
        vk, scancode, extended = win32.character_key(
            "。", key_scan=lambda code: -1,
            to_scancode=lambda vk: 0x0000)
        self.assertEqual((vk, scancode, extended), (win32.VK_PACKET, 0, False))

    def test_character_key_rejects_non_bmp(self) -> None:
        with self.assertRaises(win32.Win32Error):
            win32.character_key("\U0001F600")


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

    def _char_key(self, character: str) -> tuple[int, int, bool]:
        return (0x41, 0x1E, False)

    def messages(self) -> list[int]:
        return [message for message, _, _ in self.sent]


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


class SendSequenceTests(unittest.TestCase):
    """发送方法实际排进队列的消息顺序（winit 的配对规则）。"""

    def test_post_text_sends_focus_then_down_char_up_per_char(self) -> None:
        backend = RecordingBackend()
        backend.post_text(100, 42, "ab")
        self.assertEqual(backend.messages(), [
            win32.WM_SETFOCUS,
            win32.WM_KEYDOWN, win32.WM_CHAR, win32.WM_KEYUP,
            win32.WM_KEYDOWN, win32.WM_CHAR, win32.WM_KEYUP,
        ])
        chars = [wparam for message, wparam, _ in backend.sent
                 if message == win32.WM_CHAR]
        self.assertEqual(chars, [ord("a"), ord("b")])

    def test_post_text_keydown_is_not_vk_packet(self) -> None:
        backend = RecordingBackend()
        backend.post_text(100, 42, "a")
        down = next(item for item in backend.sent
                    if item[0] == win32.WM_KEYDOWN)
        self.assertNotEqual(down[1], win32.VK_PACKET)
        self.assertEqual(bits(down[2])["scancode"], 0x1E)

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
