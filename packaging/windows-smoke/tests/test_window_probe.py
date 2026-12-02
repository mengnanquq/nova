from __future__ import annotations

import unittest

import support
import window_probe


def candidate(**overrides) -> dict:
    value = {
        "hwnd": 100,
        "pid": 42,
        "title": "nova-desktop",
        "class_name": "Window Class",
        "visible": True,
        "owner": 0,
        "client_w": 800,
        "client_h": 600,
        "window_rect": [0, 0, 800, 600],
    }
    value.update(overrides)
    return value


class ChooseMainWindowTests(unittest.TestCase):
    def test_picks_owned_visible_slint_window(self) -> None:
        picked = window_probe.choose_main_window(
            [candidate()], 42, desktop_hwnds=(1, 2))
        self.assertIsNotNone(picked)
        self.assertEqual(picked["hwnd"], 100)
        self.assertTrue(picked["title_match"])

    def test_never_picks_other_pid_or_desktop(self) -> None:
        self.assertIsNone(window_probe.choose_main_window(
            [candidate(pid=7)], 42))
        self.assertIsNone(window_probe.choose_main_window(
            [candidate(hwnd=1)], 42, desktop_hwnds=(1,)))

    def test_ignores_hidden_popup_and_empty_client(self) -> None:
        self.assertIsNone(window_probe.choose_main_window(
            [candidate(visible=False)], 42))
        self.assertIsNone(window_probe.choose_main_window(
            [candidate(owner=99)], 42))
        self.assertIsNone(window_probe.choose_main_window(
            [candidate(client_w=0)], 42))

    def test_largest_client_wins(self) -> None:
        picked = window_probe.choose_main_window(
            [candidate(hwnd=100, client_w=320, client_h=200),
             candidate(hwnd=101, client_w=1280, client_h=720)], 42)
        self.assertEqual(picked["hwnd"], 101)

    def test_window_class_fallback_but_console_is_rejected(self) -> None:
        picked = window_probe.choose_main_window(
            [candidate(title="", class_name="Window Class")], 42)
        self.assertIsNotNone(picked)
        self.assertIsNone(window_probe.choose_main_window(
            [candidate(title="", class_name="ConsoleWindowClass")], 42))


class PixelTests(unittest.TestCase):
    def test_video_picture_rect_letterboxes(self) -> None:
        self.assertEqual(window_probe.video_picture_rect((800, 600), (640, 360)),
                         (0, 75, 800, 450))
        self.assertEqual(window_probe.video_picture_rect((1280, 720), (640, 360)),
                         (0, 0, 1280, 720))

    def test_decode_bgra_is_top_down_rgb(self) -> None:
        # 2x1：第一个像素蓝，第二个红。
        pixels = bytes([255, 0, 0, 0, 0, 0, 255, 0])
        image = window_probe.decode_bgra(pixels, 2, 1)
        self.assertEqual(image["channels"], 3)
        self.assertEqual(tuple(image["pixels"]), (0, 0, 255, 255, 0, 0))

    def test_crop_keeps_rows_in_order(self) -> None:
        image = {"width": 2, "height": 2, "channels": 3,
                 "pixels": bytes([1, 2, 3, 4, 5, 6,
                                  7, 8, 9, 10, 11, 12])}
        cropped = window_probe.crop_rgb(image, 1, 1, 1, 1)
        self.assertEqual(tuple(cropped["pixels"]), (10, 11, 12))

    def test_all_black_is_not_usable(self) -> None:
        image = {"width": 32, "height": 18, "channels": 3,
                 "pixels": bytes(32 * 18 * 3)}
        usable, metrics = window_probe.capture_usable(image)
        self.assertFalse(usable)
        self.assertEqual(metrics["nonblack_ratio"], 0.0)

    def test_colored_window_is_usable(self) -> None:
        pixels = bytearray()
        for y in range(18):
            for x in range(32):
                pixels.extend((220 if x < 16 else 40,
                               40 if y < 9 else 200,
                               40 if x % 2 else 220))
        image = {"width": 32, "height": 18, "channels": 3,
                 "pixels": bytes(pixels)}
        usable, metrics = window_probe.capture_usable(image)
        self.assertTrue(usable, metrics)
        self.assertGreaterEqual(metrics["unique_colors"], 4)

    def test_quadrant_colors_and_classification(self) -> None:
        # 每个象限整块填一个调色板颜色，验证探针顺序与分类。
        width, height = 80, 60
        palette = support.PALETTE
        expected = support.expected_colors(0)
        boxes = window_probe.quadrant_boxes((width, height), (width, height))
        color_by_name = {entry["name"]: entry["rgb"] for entry in palette}
        pixels = bytearray(width * height * 3)
        for name, (x, y, w, h) in boxes.items():
            rgb = color_by_name[expected[name]]
            for py in range(y, y + h):
                for px in range(x, x + w):
                    offset = (py * width + px) * 3
                    pixels[offset:offset + 3] = bytes(rgb)
        image = {"width": width, "height": height, "channels": 3,
                 "pixels": bytes(pixels)}
        colors = window_probe.quadrant_samples(image, (width, height),
                                               (width, height))
        classified = window_probe.classify_sample(colors, palette)
        for name in ("TL", "TR", "BL", "BR"):
            self.assertEqual(classified[name]["name"], expected[name])
            self.assertTrue(classified[name]["ok"], classified[name])


class PhaseTests(unittest.TestCase):
    def test_expected_quadrants_rotate(self) -> None:
        self.assertEqual(support.expected_colors(0),
                         window_probe.expected_quadrants(0, support.PALETTE))
        self.assertEqual(support.expected_colors(3),
                         window_probe.expected_quadrants(3, support.PALETTE))

    def test_phase_guard(self) -> None:
        self.assertFalse(window_probe.phase_is_usable(100, 2000))
        self.assertTrue(window_probe.phase_is_usable(600, 2000))
        self.assertFalse(window_probe.phase_is_usable(1900, 2000))

    def test_estimate_position_uses_monotonic_anchor(self) -> None:
        anchor = {"t_mono": 100.0, "position_ms": 1200, "paused": False}
        self.assertEqual(window_probe.estimate_position(anchor, 102.5, 10000),
                         3700)
        paused = {"t_mono": 100.0, "position_ms": 1200, "paused": True}
        self.assertEqual(window_probe.estimate_position(paused, 105.0, 10000),
                         1200)

    def test_estimate_position_clamps_to_duration(self) -> None:
        anchor = {"t_mono": 0.0, "position_ms": 9000, "paused": False}
        self.assertEqual(window_probe.estimate_position(anchor, 10.0, 10000),
                         10000)


if __name__ == "__main__":
    unittest.main()
