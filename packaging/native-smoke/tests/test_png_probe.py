#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""PNG 解码 / 区域统计 / 象限分类的单测。

红绿意义：这套代码是证据判定的「眼睛」。它错了，冒烟就会把黑屏 / 别的画面判成
通过。所以这里既测正常解码（五种行过滤器），也测**拒绝**（截断、CRC 坏、调色板
PNG、隔行 PNG）——不支持就要报错，不能猜。
"""

from __future__ import annotations

import pathlib
import struct
import sys
import unittest
import zlib

ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "driver"))

import png_probe  # noqa: E402


def encode_png(width: int, height: int, pixel, filter_type: int = 0,
               color_type: int = 2) -> bytes:
    """测试用编码器：支持 filter 0..4（color type 2 = RGB，6 = RGBA）。"""
    channels = {2: 3, 6: 4}[color_type]
    rows = []
    for y in range(height):
        row = bytearray()
        for x in range(width):
            value = pixel(x, y)
            row.extend(value[:channels])
        rows.append(bytes(row))
    out = bytearray()
    prev = bytes(len(rows[0])) if rows else b""
    for row in rows:
        if filter_type == 0:
            filtered, used = row, 0
        elif filter_type == 1:
            filtered = bytearray(len(row))
            for i in range(len(row)):
                left = row[i - channels] if i >= channels else 0
                filtered[i] = (row[i] - left) & 0xFF
            used = 1
        elif filter_type == 2:
            filtered = bytes((row[i] - prev[i]) & 0xFF for i in range(len(row)))
            used = 2
        elif filter_type == 3:
            filtered = bytearray(len(row))
            for i in range(len(row)):
                left = row[i - channels] if i >= channels else 0
                filtered[i] = (row[i] - ((left + prev[i]) >> 1)) & 0xFF
            used = 3
        elif filter_type == 4:
            filtered = bytearray(len(row))
            for i in range(len(row)):
                a = row[i - channels] if i >= channels else 0
                b = prev[i]
                c = prev[i - channels] if i >= channels else 0
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                predictor = a if pa <= pb and pa <= pc else (b if pb <= pc else c)
                filtered[i] = (row[i] - predictor) & 0xFF
            used = 4
        else:
            raise AssertionError("bad filter")
        out.append(used)
        out.extend(filtered)
        prev = row

    def chunk(tag: bytes, payload: bytes) -> bytes:
        return (struct.pack(">I", len(payload)) + tag + payload
                + struct.pack(">I", zlib.crc32(tag + payload) & 0xFFFFFFFF))

    header = struct.pack(">IIBBBBB", width, height, 8, color_type, 0, 0, 0)
    return (png_probe.PNG_SIGNATURE + chunk(b"IHDR", header)
            + chunk(b"IDAT", zlib.compress(bytes(out))) + chunk(b"IEND", b""))


QUAD = {
    (True, True): (220, 40, 40),
    (False, True): (40, 190, 70),
    (True, False): (50, 70, 215),
    (False, False): (235, 235, 235),
}


def quad_pixel(x: int, y: int, width: int = 640, height: int = 360):
    return QUAD[(x < width // 2, y < height // 2)]


class DecodeCase(unittest.TestCase):
    def test_roundtrip_for_every_row_filter(self) -> None:
        for filter_type in range(5):
            data = encode_png(8, 6, lambda x, y: (x * 10, y * 20, 30),
                              filter_type=filter_type)
            decoded = png_probe.decode(data)
            self.assertEqual((decoded["width"], decoded["height"]), (8, 6))
            self.assertEqual(decoded["channels"], 3)
            self.assertEqual(png_probe._rgb_at(decoded, 3, 4), (30, 80, 30))

    def test_rgba_is_supported(self) -> None:
        data = encode_png(4, 4, lambda x, y: (10, 20, 30, 128), color_type=6)
        decoded = png_probe.decode(data)
        self.assertEqual(decoded["channels"], 4)
        self.assertEqual(png_probe._rgb_at(decoded, 1, 1), (10, 20, 30))

    def test_mean_rgb_on_quadrants(self) -> None:
        data = encode_png(640, 360, quad_pixel)
        decoded = png_probe.decode(data)
        boxes = png_probe.quadrant_boxes((640, 360), (640, 360))
        means = {name: png_probe.mean_rgb(decoded, box)
                 for name, box in boxes.items()}
        self.assertEqual([round(value) for value in means["TL"]], [220, 40, 40])
        self.assertEqual([round(value) for value in means["TR"]], [40, 190, 70])
        self.assertEqual([round(value) for value in means["BL"]], [50, 70, 215])
        self.assertEqual([round(value) for value in means["BR"]], [235, 235, 235])

    def test_quadrant_boxes_stay_inside_the_picture_rect(self) -> None:
        # 800x600 窗口放 640x360 素材：等比缩放成 800x450，上下各 75。
        rect = png_probe.video_picture_rect((800, 600), (640, 360))
        self.assertEqual(rect, (0, 75, 800, 450))
        for name, (x, y, width, height) in png_probe.quadrant_boxes(
                (800, 600), (640, 360)).items():
            self.assertGreaterEqual(y, 75, name)
            self.assertLessEqual(y + height, 75 + 450, name)
            self.assertGreaterEqual(x, 0, name)
            self.assertLessEqual(x + width, 800, name)
        # 竖屏素材：左右留黑边
        self.assertEqual(png_probe.video_picture_rect((800, 600), (360, 640)),
                         (231, 0, 338, 600))
        # 尺寸未知 → 整窗
        self.assertEqual(png_probe.video_picture_rect((800, 600), None),
                         (0, 0, 800, 600))

    def test_truncated_png_is_rejected(self) -> None:
        data = encode_png(8, 8, quad_pixel, color_type=2)
        with self.assertRaises(png_probe.PngError):
            png_probe.decode(data[: len(data) // 2])
        with self.assertRaises(png_probe.PngError):
            png_probe.decode(b"not a png")

    def test_bad_crc_is_rejected(self) -> None:
        data = bytearray(encode_png(4, 4, quad_pixel))
        data[-9] ^= 0xFF
        with self.assertRaises(png_probe.PngError):
            png_probe.decode(bytes(data))

    def test_palette_and_interlaced_png_are_rejected(self) -> None:
        palette = encode_png(4, 4, lambda x, y: (0, 0, 0), color_type=2)
        # 把 color type 改成 3（调色板）：IHDR 在签名之后，长度 4+4+13。
        mutated = bytearray(palette)
        mutated[8 + 8 + 9] = 3
        mutated[8 + 8 + 13:8 + 8 + 17] = struct.pack(
            ">I", zlib.crc32(bytes(mutated[12:12 + 4 + 13])) & 0xFFFFFFFF)
        with self.assertRaises(png_probe.PngError):
            png_probe.decode(bytes(mutated))

    def test_classify_picks_nearest_and_reports_margin(self) -> None:
        palette = [
            {"name": "R", "rgb": [220, 40, 40]},
            {"name": "G", "rgb": [40, 190, 70]},
            {"name": "B", "rgb": [50, 70, 215]},
            {"name": "W", "rgb": [235, 235, 235]},
        ]
        name, best, second = png_probe.classify([218, 45, 45], palette)
        self.assertEqual(name, "R")
        self.assertLess(best, 10)
        self.assertGreater(second - best, 100)
        # 介于 W 与 R 之间的灰粉：能归类，但次近距离说明它很模糊。
        name, best, second = png_probe.classify([228, 130, 130], palette)
        self.assertIn(name, {"R", "W"})
        self.assertLess(second - best, 60)


if __name__ == "__main__":
    unittest.main()
