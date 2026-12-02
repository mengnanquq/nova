from __future__ import annotations

import unittest

import support
import win32
import window_probe


class KeyLparamTests(unittest.TestCase):
    def test_keydown_lparam_bitfield(self) -> None:
        value = win32.build_key_lparam(0x1C, extended=False,
                                       previous_down=False, transition_up=False)
        # bit0-15 = 重复次数(1)；bit16-23 = 扫描码
        self.assertEqual(value & 0x0000FFFF, 0x0001)
        self.assertEqual((value >> 16) & 0xFF, 0x1C)
        self.assertEqual(value & 0x01000000, 0)       # not extended
        self.assertEqual(value & 0x80000000, 0)       # not transition up

    def test_extended_key_sets_bit24(self) -> None:
        value = win32.build_key_lparam(0xE04D, extended=True,
                                       previous_down=False, transition_up=False)
        self.assertTrue(value & 0x01000000)

    def test_keyup_sets_transition_bits(self) -> None:
        value = win32.build_key_lparam(0x0D, extended=False,
                                       previous_down=False, transition_up=True)
        self.assertTrue(value & 0x80000000)
        self.assertTrue(value & 0x40000000)

    def test_keyup_value_matches_winit_bitfield(self) -> None:
        value = win32.build_key_lparam(0x0D, extended=False,
                                       previous_down=False, transition_up=True)
        self.assertEqual(value & 0x0000FFFF, 0x0001)
        self.assertEqual((value >> 16) & 0xFF, 0x0D)
        self.assertTrue(value & 0x80000000)


class FocusGateTests(unittest.TestCase):
    def state(self, **overrides) -> dict:
        value = {"foreground_hwnd": 100, "foreground_pid": 42,
                 "focus_hwnd": 0, "focus_pid": 0}
        value.update(overrides)
        return value

    def test_accepts_own_foreground_with_no_child_focus(self) -> None:
        self.assertTrue(win32.focus_allowed(self.state(), 100, 42))

    def test_accepts_own_child_focus(self) -> None:
        self.assertTrue(win32.focus_allowed(
            self.state(focus_hwnd=101, focus_pid=42), 100, 42))

    def test_rejects_other_foreground(self) -> None:
        self.assertFalse(win32.focus_allowed(
            self.state(foreground_hwnd=999, foreground_pid=7), 100, 42))

    def test_rejects_foreign_focus(self) -> None:
        self.assertFalse(win32.focus_allowed(
            self.state(focus_hwnd=999, focus_pid=7), 100, 42))


class ClickGateTests(unittest.TestCase):
    def test_only_same_root_of_same_pid(self) -> None:
        self.assertTrue(win32.click_allowed(42, 100, 100, 42))
        self.assertFalse(win32.click_allowed(7, 100, 100, 42))
        self.assertFalse(win32.click_allowed(42, 999, 100, 42))


class SearchIconPointTests(unittest.TestCase):
    def test_point_is_inside_client_and_right_side(self) -> None:
        for width, height in ((800, 600), (1280, 720), (1920, 1080)):
            x, y = win32.search_icon_point((width, height))
            self.assertTrue(0 <= x < width, (width, x))
            self.assertTrue(18 <= y <= 54, (height, y))
            self.assertGreater(x, width // 2)

    def test_point_is_stable_for_negative_sizes(self) -> None:
        x, y = win32.search_icon_point((10, 10))
        self.assertGreaterEqual(x, 0)
        self.assertGreaterEqual(y, 0)


def canvas(width: int, height: int, boxes: list[tuple[tuple[int, int, int, int], tuple[int, int, int]]]) -> dict:
    pixels = bytearray([20, 20, 24] * width * height)
    for (x, y, w, h), rgb in boxes:
        for py in range(y, y + h):
            for px in range(x, x + w):
                offset = (py * width + px) * 3
                pixels[offset:offset + 3] = bytes(rgb)
    return {"width": width, "height": height, "channels": 3,
            "pixels": bytes(pixels)}


ACCENT = (229, 9, 20)


class AccentButtonTests(unittest.TestCase):
    def test_finds_main_button_in_lower_half(self) -> None:
        image = canvas(800, 600, [((360, 380, 160, 44), ACCENT)])
        found = window_probe.find_accent_button(image)
        self.assertIsNotNone(found)
        self.assertEqual(found["center"], [440, 402])
        self.assertEqual(found["box"][2], 160)

    def test_ignores_top_navbar_accent(self) -> None:
        image = canvas(800, 600, [((700, 20, 60, 20), ACCENT)])
        self.assertIsNone(window_probe.find_accent_button(image))

    def test_ignores_small_or_square_accent(self) -> None:
        image = canvas(800, 600, [((300, 400, 20, 20), ACCENT),
                                  ((500, 400, 60, 60), ACCENT)])
        self.assertIsNone(window_probe.find_accent_button(image))

    def test_plain_dark_screen_has_no_button(self) -> None:
        self.assertIsNone(window_probe.find_accent_button(canvas(800, 600, [])))

    def test_picks_the_largest_accent_area(self) -> None:
        image = canvas(800, 600, [((100, 380, 90, 30), ACCENT),
                                  ((400, 400, 200, 44), ACCENT)])
        found = window_probe.find_accent_button(image)
        self.assertEqual(found["box"], [400, 400, 200, 44])

    def test_palette_red_quadrant_is_not_mistaken_for_a_button(self) -> None:
        # 素材本身的 R 色块（220,40,40）也在红色范围：只要它不在下半部分的
        # 按钮形状里，就不应被当成按钮。
        image = canvas(800, 600, [((0, 80, 400, 100), (220, 40, 40))])
        self.assertIsNone(window_probe.find_accent_button(image))
        self.assertEqual(support.expected_colors(0)["TL"], "R")


class BackendGuardTests(unittest.TestCase):
    def test_win32_backend_refuses_on_non_windows(self) -> None:
        if win32.IS_WINDOWS:
            self.skipTest("Windows 上后端可实例化")
        with self.assertRaises(win32.Win32Error):
            win32.Win32()

    def test_bgra_content_probe(self) -> None:
        self.assertFalse(win32._bgra_has_content(None))
        self.assertFalse(win32._bgra_has_content(bytes(4096)))
        colored = bytearray(4096)
        for index in range(0, len(colored), 4):
            colored[index:index + 4] = bytes([0, 0, 200, 0])
        self.assertTrue(win32._bgra_has_content(bytes(colored)))


if __name__ == "__main__":
    unittest.main()
