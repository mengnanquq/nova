#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""纯标准库的 PNG 读取 + 像素区域统计。

为什么自己解 PNG：冒烟机（CI runner / 打包机）不保证有 Pillow / numpy，
而证据判定需要**具体像素**（色块在哪个区域、什么颜色），不是「看起来像视频」。
只支持 Nova 自截实际写出的那一种：8 位、非隔行、RGB / RGBA / 灰度（png crate
默认输出 RGBA8），五种行过滤器全支持。

坐标约定：所有区域都是**像素**，左上角原点，与滑动窗口的 `take_snapshot`
（自顶向下行序）一致；与 `crates/nova-app/src/player/gl.rs` 的 `video_picture_rect`
同一套等比缩放 + 居中的算法。
"""

from __future__ import annotations

import struct
import zlib

PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"

# 四象限探针（相对**视频画面矩形**的比例）。避开：
# - 画面正中（暂停时的大播放图标 / 占位文字）；
# - 画面上下边（顶部返回箭头 / 渐变、底部标题 / 进度条 / 按钮行）——
#   与 Nova 自己的 `video_sample_boxes` 同一思路，只是把左右两翼再上下切开，
#   这样四个象限各自都能取到一块干净的区域。
QUADRANT_BOXES = {
    "TL": (0.05, 0.28, 0.20, 0.42),
    "TR": (0.80, 0.28, 0.95, 0.42),
    "BL": (0.05, 0.58, 0.20, 0.72),
    "BR": (0.80, 0.58, 0.95, 0.72),
}


class PngError(ValueError):
    """PNG 不合法 / 超出本模块支持的形状。"""


def decode(data: bytes) -> dict:
    """解出一张 PNG。

    返回 `{"width", "height", "channels", "pixels"}`，`pixels` 是 RGB(A) 或灰度
    原始字节（自顶向下、无过滤器）。不认识的形状直接报错——宁可让证据判失败，
    也不要猜一种解释去「通过」。
    """
    if not data.startswith(PNG_SIGNATURE):
        raise PngError("不是 PNG（签名不符）")
    pos = len(PNG_SIGNATURE)
    header = None
    idat = bytearray()
    while pos + 8 <= len(data):
        (length,) = struct.unpack(">I", data[pos:pos + 4])
        tag = data[pos + 4:pos + 8]
        payload = data[pos + 8:pos + 8 + length]
        crc = data[pos + 8 + length:pos + 12 + length]
        if len(payload) != length or len(crc) != 4:
            raise PngError("PNG 截断")
        (expected,) = struct.unpack(">I", crc)
        if zlib.crc32(tag + payload) & 0xFFFFFFFF != expected:
            raise PngError(f"PNG 块 {tag!r} CRC 不符")
        pos += 12 + length
        if tag == b"IHDR":
            header = struct.unpack(">IIBBBBB", payload)
        elif tag == b"IDAT":
            idat.extend(payload)
        elif tag == b"IEND":
            break
    if header is None:
        raise PngError("缺 IHDR")
    width, height, depth, color_type, compression, filter_method, interlace = header
    if width == 0 or height == 0:
        raise PngError("PNG 尺寸为 0")
    if width * height > 64 * 1000 * 1000:
        raise PngError("PNG 过大（超过 6400 万像素）")
    if depth != 8:
        raise PngError(f"只支持 8 位深：depth={depth}")
    if compression != 0 or filter_method != 0:
        raise PngError("只支持标准压缩 / 过滤方法")
    if interlace != 0:
        raise PngError("不支持隔行 PNG")
    channels_by_type = {0: 1, 2: 3, 3: 1, 4: 2, 6: 4}
    if color_type not in (0, 2, 4, 6):
        raise PngError(f"不支持的 color type：{color_type}（调色板 PNG 不解）")
    channels = channels_by_type[color_type]
    try:
        raw = zlib.decompress(bytes(idat))
    except zlib.error as error:
        raise PngError(f"IDAT 解压失败：{error}") from error
    stride = width * channels
    expected_len = (stride + 1) * height
    if len(raw) != expected_len:
        raise PngError(f"解压长度 {len(raw)} ≠ 期望 {expected_len}")
    out = bytearray(stride * height)
    prev = bytearray(stride)
    src = 0
    for y in range(height):
        filter_type = raw[src]
        src += 1
        line = bytearray(raw[src:src + stride])
        src += stride
        if filter_type == 1:
            for i in range(channels, stride):
                line[i] = (line[i] + line[i - channels]) & 0xFF
        elif filter_type == 2:
            for i in range(stride):
                line[i] = (line[i] + prev[i]) & 0xFF
        elif filter_type == 3:
            for i in range(stride):
                left = line[i - channels] if i >= channels else 0
                line[i] = (line[i] + ((left + prev[i]) >> 1)) & 0xFF
        elif filter_type == 4:
            for i in range(stride):
                a = line[i - channels] if i >= channels else 0
                b = prev[i]
                c = prev[i - channels] if i >= channels else 0
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                if pa <= pb and pa <= pc:
                    predictor = a
                elif pb <= pc:
                    predictor = b
                else:
                    predictor = c
                line[i] = (line[i] + predictor) & 0xFF
        elif filter_type != 0:
            raise PngError(f"未知行过滤器：{filter_type}")
        out[y * stride:(y + 1) * stride] = line
        prev = line
    return {"width": width, "height": height, "channels": channels,
            "pixels": bytes(out)}


def _rgb_at(decoded: dict, x: int, y: int) -> tuple[int, int, int]:
    channels = decoded["channels"]
    stride = decoded["width"] * channels
    offset = y * stride + x * channels
    pixels = decoded["pixels"]
    if channels >= 3:
        return pixels[offset], pixels[offset + 1], pixels[offset + 2]
    if channels == 1:
        value = pixels[offset]
        return value, value, value
    # 灰度 + alpha：丢掉 alpha。
    value = pixels[offset]
    return value, value, value


def mean_rgb(decoded: dict, box: tuple[int, int, int, int]) -> tuple[float, float, float]:
    """一个像素矩形（x, y, w, h）的平均 RGB。空矩形报错。"""
    x, y, width, height = box
    x0 = max(0, min(x, decoded["width"]))
    y0 = max(0, min(y, decoded["height"]))
    x1 = max(x0, min(x + width, decoded["width"]))
    y1 = max(y0, min(y + height, decoded["height"]))
    if x1 <= x0 or y1 <= y0:
        raise PngError(f"区域 {box} 与 {decoded['width']}x{decoded['height']} 没有交集")
    total = [0, 0, 0]
    count = 0
    for py in range(y0, y1):
        for px in range(x0, x1):
            r, g, b = _rgb_at(decoded, px, py)
            total[0] += r
            total[1] += g
            total[2] += b
            count += 1
    return (total[0] / count, total[1] / count, total[2] / count)


def video_picture_rect(window: tuple[int, int],
                       video: tuple[int, int] | None) -> tuple[int, int, int, int]:
    """视频画面在窗口里的矩形，与 `player::gl::video_picture_rect` 一致。

    `video` 未知（引擎还没报 `video-params`）时退回整窗。
    """
    window_width, window_height = window
    if not video or video[0] <= 0 or video[1] <= 0:
        return (0, 0, window_width, window_height)
    if window_width <= 0 or window_height <= 0:
        return (0, 0, window_width, window_height)
    scale = min(window_width / video[0], window_height / video[1])
    width = max(1, min(window_width, int(round(video[0] * scale))))
    height = max(1, min(window_height, int(round(video[1] * scale))))
    return ((window_width - width) // 2, (window_height - height) // 2,
            width, height)


def quadrant_boxes(window: tuple[int, int],
                   video: tuple[int, int] | None) -> dict[str, tuple[int, int, int, int]]:
    """四个象限探针的像素矩形（相对视频画面矩形换算）。"""
    px, py, pw, ph = video_picture_rect(window, video)
    boxes = {}
    for name, (fx0, fy0, fx1, fy1) in QUADRANT_BOXES.items():
        x0 = px + int(round(fx0 * pw))
        y0 = py + int(round(fy0 * ph))
        x1 = px + int(round(fx1 * pw))
        y1 = py + int(round(fy1 * ph))
        boxes[name] = (x0, y0, max(1, x1 - x0), max(1, y1 - y0))
    return boxes


def quadrant_samples(decoded: dict, window: tuple[int, int] | None = None,
                     video: tuple[int, int] | None = None) -> dict[str, list[float]]:
    """对一张自截图取四象限平均 RGB。

    `window` 缺省用 PNG 自己的尺寸（`capture` 回包里的 `frame.width/height`
    就是它）；`video` 用引擎报告的 `metrics.width/height`。
    """
    size = window or (decoded["width"], decoded["height"])
    boxes = quadrant_boxes(size, video)
    return {name: list(mean_rgb(decoded, box)) for name, box in boxes.items()}


def palette_distance(rgb: list[float], palette_rgb: tuple[int, int, int]) -> float:
    return sum((channel - target) ** 2
               for channel, target in zip(rgb, palette_rgb)) ** 0.5


def classify(rgb: list[float],
             palette: list[dict]) -> tuple[str, float, float]:
    """把平均 RGB 归类到调色板里最近的一项。

    返回 `(名字, 最近距离, 次近距离)`。两个距离太接近时调用方应当判「模糊」，
    而不是默默接受——这正是「背景动画碰巧像某个颜色」会被抓住的地方。
    """
    scored = sorted(
        ((palette_distance(rgb, tuple(entry["rgb"])), entry["name"])
         for entry in palette),
        key=lambda item: item[0],
    )
    best_distance, best_name = scored[0]
    second = scored[1][0] if len(scored) > 1 else float("inf")
    return best_name, best_distance, second
