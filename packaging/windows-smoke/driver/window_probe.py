#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""纯函数：窗口目标选择、窗口内像素统计、色块相位判定。

这里**没有任何 Win32 调用**，所以可以在 Linux / macOS 上单测。真正的
`EnumWindows` / `PrintWindow` / `PostMessageW` 在 `driver/win32.py`；本模块只回答
三个问题：

1. 枚举出来的一堆窗口里，哪一个才是「我们刚启动的那个 PID 的主窗口」；
2. 一张窗口像素（BGRA / RGB，自顶向下）够不够格当证据；
3. 服务端进度回执 + 本地单调时钟，能不能算出「这一刻应该看到哪个相位」。

坐标约定与 `packaging/native-smoke/driver/png_probe.py` 完全一致：像素坐标、
左上角原点、视频等比缩放居中（letterbox）。这样两套冒烟对同一份素材给出同一
组四象限探针，不会各算一套。
"""

from __future__ import annotations

# 四象限探针（相对**视频画面矩形**的比例）。与 native-smoke 保持一致：避开正中
# 暂停图标、顶部返回箭头 / 渐变、底部控制条。
QUADRANT_BOXES = {
    "TL": (0.05, 0.28, 0.20, 0.42),
    "TR": (0.80, 0.28, 0.95, 0.42),
    "BL": (0.05, 0.58, 0.20, 0.72),
    "BR": (0.80, 0.58, 0.95, 0.72),
}

# 窗口「有内容」的最低判据：非黑像素占比与亮度方差。全黑 / 全透明只可能是
# 抓不到窗口（OpenGL / DWM 没给像素），不能拿它当「视频是黑的」证据。
MIN_NONBLACK_RATIO = 0.01
MIN_LUMA_VARIANCE = 4.0
NONBLACK_LUMA = 12

# 颜色分类阈值，与 native-smoke 的 evidence.py 同口径。
AMBIGUOUS_MARGIN = 30.0
MAX_PALETTE_DISTANCE = 60.0
# 相位边界守卫：H.264 帧边界 + 抓取时刻抖动。
PHASE_GUARD_MS = 300

# 「画面变了」的阈值（整屏平均亮度）。同一个静态画面两次抓取的抖动远小于 1；
# 对话框遮罩（`Theme.scrim`，90% 不透明的黑）会把整屏压暗几十级。
SCREEN_CHANGE_LUMA = 1.0


def choose_main_window(candidates: list[dict], pid: int,
                       desktop_hwnds: tuple[int, ...] = ()) -> dict | None:
    """从 `EnumWindows` 的候选里选出本 PID 的主窗口。

    只接受：属于 `pid`、可见、无 owner（不是弹出菜单 / 工具窗）、客户区非空、
    且标题是 Slint 默认的 `nova-desktop`（winit 的类名是 `Window Class`）。
    **绝不**接受桌面 / Shell 窗口；即使调用方传错 PID，也不会把整屏当成目标。

    多个候选时取客户区面积最大的那个（主窗口通常最大），同分时标题匹配优先。
    """
    desktop = set(int(value) for value in desktop_hwnds if value)
    best = None
    best_score = None
    for candidate in candidates:
        try:
            hwnd = int(candidate.get("hwnd") or 0)
            candidate_pid = int(candidate.get("pid") or 0)
            client_w = int(candidate.get("client_w") or 0)
            client_h = int(candidate.get("client_h") or 0)
        except (TypeError, ValueError):
            continue
        if hwnd <= 0 or hwnd in desktop:
            continue
        if candidate_pid != int(pid):
            continue
        if not candidate.get("visible"):
            continue
        if candidate.get("owner"):
            # 有 owner 的窗口是对话框 / 弹出菜单，不是主窗口。
            continue
        if client_w <= 0 or client_h <= 0:
            continue
        title = str(candidate.get("title") or "")
        class_name = str(candidate.get("class_name") or "")
        title_match = title.startswith("nova-desktop")
        class_match = class_name == "Window Class"
        if not (title_match or class_match):
            continue
        area = client_w * client_h
        score = (int(title_match), int(class_match), area, -hwnd)
        if best_score is None or score > best_score:
            best_score = score
            best = dict(candidate)
            best["title_match"] = title_match
            best["class_match"] = class_match
    return best


def video_picture_rect(window: tuple[int, int],
                       video: tuple[int, int] | None) -> tuple[int, int, int, int]:
    """视频画面在窗口客户区里的矩形（等比缩放 + 居中）。

    与 `crates/nova-app/src/player/gl.rs` 的 `video_picture_rect` 同一算法；
    `video` 未知时退回整个客户区（此时颜色判定会自然失败，不会假装通过）。
    """
    window_width, window_height = int(window[0]), int(window[1])
    if not video or video[0] <= 0 or video[1] <= 0:
        return (0, 0, max(0, window_width), max(0, window_height))
    if window_width <= 0 or window_height <= 0:
        return (0, 0, max(0, window_width), max(0, window_height))
    scale = min(window_width / video[0], window_height / video[1])
    width = max(1, min(window_width, int(round(video[0] * scale))))
    height = max(1, min(window_height, int(round(video[1] * scale))))
    return ((window_width - width) // 2, (window_height - height) // 2,
            width, height)


def quadrant_boxes(window: tuple[int, int],
                   video: tuple[int, int] | None) -> dict[str, tuple[int, int, int, int]]:
    """四个探针的像素矩形（相对窗口客户区）。"""
    px, py, pw, ph = video_picture_rect(window, video)
    boxes = {}
    for name, (fx0, fy0, fx1, fy1) in QUADRANT_BOXES.items():
        x0 = px + int(round(fx0 * pw))
        y0 = py + int(round(fy0 * ph))
        x1 = px + int(round(fx1 * pw))
        y1 = py + int(round(fy1 * ph))
        boxes[name] = (x0, y0, max(1, x1 - x0), max(1, y1 - y0))
    return boxes


def rgb_at(image: dict, x: int, y: int) -> tuple[int, int, int]:
    channels = int(image["channels"])
    stride = int(image["width"]) * channels
    offset = y * stride + x * channels
    pixels = image["pixels"]
    if channels >= 3:
        return pixels[offset], pixels[offset + 1], pixels[offset + 2]
    if channels == 1:
        value = pixels[offset]
        return value, value, value
    # 灰度 + alpha：丢掉 alpha。
    value = pixels[offset]
    return value, value, value


def mean_rgb(image: dict, box: tuple[int, int, int, int]) -> tuple[float, float, float]:
    """一个像素矩形（x, y, w, h）的平均 RGB。空矩形报错。"""
    x, y, width, height = box
    x0 = max(0, min(int(x), int(image["width"])))
    y0 = max(0, min(int(y), int(image["height"])))
    x1 = max(x0, min(int(x + width), int(image["width"])))
    y1 = max(y0, min(int(y + height), int(image["height"])))
    if x1 <= x0 or y1 <= y0:
        raise ValueError(f"区域 {box} 与 {image['width']}x{image['height']} 没有交集")
    total = [0, 0, 0]
    count = 0
    for py in range(y0, y1):
        for px in range(x0, x1):
            r, g, b = rgb_at(image, px, py)
            total[0] += r
            total[1] += g
            total[2] += b
            count += 1
    return (total[0] / count, total[1] / count, total[2] / count)


def image_metrics(image: dict,
                  box: tuple[int, int, int, int] | None = None,
                  step: int = 2) -> dict:
    """窗口像素的「有没有内容」指标：非黑占比 / 平均亮度 / 方差 / 颜色数。

    `step` 只跳采样步长，不改变判据口径；全黑 / 全透明窗口的 nonblack_ratio
    会接近 0，调用方据此判 blocked（抓不到窗口），而不是判「视频是黑的」。
    """
    width = int(image["width"])
    height = int(image["height"])
    if box is None:
        x0, y0, x1, y1 = 0, 0, width, height
    else:
        x, y, w, h = box
        x0 = max(0, min(int(x), width))
        y0 = max(0, min(int(y), height))
        x1 = max(x0, min(int(x + w), width))
        y1 = max(y0, min(int(y + h), height))
    if x1 <= x0 or y1 <= y0:
        raise ValueError("像素统计区域为空")
    step = max(1, int(step))
    total = 0
    nonblack = 0
    luma_sum = 0.0
    luma_sq = 0.0
    colors: set[tuple[int, int, int]] = set()
    for py in range(y0, y1, step):
        for px in range(x0, x1, step):
            r, g, b = rgb_at(image, px, py)
            luma = 0.2126 * r + 0.7152 * g + 0.0722 * b
            total += 1
            luma_sum += luma
            luma_sq += luma * luma
            if luma >= NONBLACK_LUMA:
                nonblack += 1
            colors.add((r >> 4, g >> 4, b >> 4))
    mean = luma_sum / total
    variance = max(0.0, luma_sq / total - mean * mean)
    return {
        "pixels_sampled": total,
        "nonblack_ratio": round(nonblack / total, 4),
        "mean_luma": round(mean, 2),
        "variance": round(variance, 2),
        "unique_colors": len(colors),
    }


def capture_usable(image: dict) -> tuple[bool, dict]:
    """抓到的窗口像素是否足以继续做证据判定。

    全黑 / 全透明 / 几乎没有颜色变化 => 抓不到目标窗口（blocked），不能继续
    把「没有像素」解释成「视频没播」。
    """
    metrics = image_metrics(image)
    usable = (metrics["nonblack_ratio"] >= MIN_NONBLACK_RATIO
              and metrics["variance"] >= MIN_LUMA_VARIANCE
              and metrics["unique_colors"] >= 4)
    return usable, metrics


def screen_changed(before: dict | None, after: dict | None,
                   min_luma_delta: float = SCREEN_CHANGE_LUMA) -> bool:
    """两帧整屏指标能不能判为「画面确实变了」。

    只用于确认一条定向点击真的进了产品（打开对话框）：对话框是
    `Theme.scrim`（`#000000E6`，90% 不透明的黑）+ 居中面板，整屏平均亮度必定
    大幅下降，而同一个静态画面两次抓取的抖动远小于阈值。任一帧缺失就不敢断言
    变化，返回 `False`。
    """
    if not before or not after:
        return False
    try:
        delta = abs(float(after["mean_luma"]) - float(before["mean_luma"]))
    except (KeyError, TypeError, ValueError):
        return False
    return delta >= float(min_luma_delta)


def decode_bgra(pixels: bytes, width: int, height: int,
                alpha_aware: bool = False) -> dict:
    """把 Win32 32bpp DIB 的自顶向下 BGRA 转成 RGB(A)。

    `PrintWindow` / `BitBlt` 给的是 BGRA；alpha 通道在 GDI 抓取里通常是 0，
    所以默认丢弃 alpha，只用 BGR。输出与 `png_probe.decode` 同形状。
    """
    width = int(width)
    height = int(height)
    if width <= 0 or height <= 0:
        raise ValueError("窗口尺寸为 0")
    expected = width * height * 4
    if len(pixels) < expected:
        raise ValueError(f"像素缓冲不足：{len(pixels)} < {expected}")
    channels = 4 if alpha_aware else 3
    out = bytearray(width * height * channels)
    for index in range(width * height):
        base = index * 4
        b, g, r = pixels[base], pixels[base + 1], pixels[base + 2]
        target = index * channels
        out[target] = r
        out[target + 1] = g
        out[target + 2] = b
        if alpha_aware:
            out[target + 3] = pixels[base + 3]
    return {"width": width, "height": height, "channels": channels,
            "pixels": bytes(out)}


def crop_rgb(image: dict, left: int, top: int, width: int, height: int) -> dict:
    """从 RGB(A) 图像里裁一块（越界直接报错，不静默补黑）。"""
    left, top = int(left), int(top)
    width, height = int(width), int(height)
    if width <= 0 or height <= 0:
        raise ValueError("裁剪尺寸为 0")
    if left < 0 or top < 0 or left + width > image["width"] or top + height > image["height"]:
        raise ValueError("裁剪区域越界")
    channels = int(image["channels"])
    stride = int(image["width"]) * channels
    out_stride = width * channels
    out = bytearray(out_stride * height)
    for row in range(height):
        source = (top + row) * stride + left * channels
        target = row * out_stride
        out[target:target + out_stride] = image["pixels"][source:source + out_stride]
    return {"width": width, "height": height, "channels": channels,
            "pixels": bytes(out)}


def palette_distance(rgb: list[float] | tuple[float, ...],
                     palette_rgb: tuple[int, int, int]) -> float:
    return sum((channel - target) ** 2
               for channel, target in zip(rgb, palette_rgb)) ** 0.5


def classify(rgb: list[float] | tuple[float, ...],
             palette: list[dict]) -> tuple[str, float, float]:
    """把平均 RGB 归类到调色板最近项，返回 `(名字, 最近距离, 次近距离)`。"""
    if not palette:
        raise ValueError("调色板为空")
    scored = sorted(
        ((palette_distance(rgb, tuple(entry["rgb"])), str(entry["name"]))
         for entry in palette),
        key=lambda item: item[0],
    )
    best_distance, best_name = scored[0]
    second = scored[1][0] if len(scored) > 1 else float("inf")
    return best_name, best_distance, second


def classify_sample(colors: dict, palette: list[dict]) -> dict:
    """对四象限平均色做分类，并把「可判定」与「分不清」分开记。"""
    classified = {}
    for name, rgb in colors.items():
        best_name, best, second = classify(rgb, palette)
        classified[name] = {
            "name": best_name,
            "best": round(best, 2),
            "second": round(second, 2),
            "ok": bool(best <= MAX_PALETTE_DISTANCE
                       and (second - best) >= AMBIGUOUS_MARGIN),
        }
    return classified


def quadrant_samples(image: dict, window: tuple[int, int],
                     video: tuple[int, int] | None) -> dict:
    boxes = quadrant_boxes(window, video)
    return {name: list(mean_rgb(image, box)) for name, box in boxes.items()}


def phase_for(position_ms: int, phase_ms: int) -> int:
    if phase_ms <= 0:
        raise ValueError("phase_ms 必须为正")
    return max(0, int(position_ms)) // int(phase_ms) % 4


def expected_quadrants(phase: int, palette: list[dict]) -> dict[str, str]:
    names = [str(entry["name"]) for entry in palette]
    if len(names) != 4:
        raise ValueError("调色板必须有 4 个颜色（R/G/B/W）")
    phase %= 4
    return {
        "TL": names[phase % 4],
        "TR": names[(phase + 1) % 4],
        "BL": names[(phase + 2) % 4],
        "BR": names[(phase + 3) % 4],
    }


def phase_is_usable(position_ms: int, phase_ms: int,
                    guard_ms: int = PHASE_GUARD_MS) -> bool:
    """位置是否离相位边界足够远（边界附近不做颜色判定）。"""
    if phase_ms <= 0:
        return False
    position_ms = max(0, int(position_ms))
    offset = position_ms % int(phase_ms)
    return guard_ms <= offset <= int(phase_ms) - guard_ms


def estimate_position(anchor: dict, now_s: float,
                      duration_ms: int | None = None) -> int:
    """从一条服务端进度锚点估算「现在」的播放位置。

    `anchor = {"t_mono": 收到回执的单调时钟秒, "position_ms": 回执位置,
               "paused": bool}`。暂停时位置不动；播放时按单调时钟线性外推。
    不使用墙钟（会被校时 / 休眠影响），也不使用进程外的时间。
    """
    position = max(0, int(anchor.get("position_ms") or 0))
    if anchor.get("paused"):
        estimated = position
    else:
        elapsed_ms = max(0.0, (float(now_s) - float(anchor["t_mono"])) * 1000.0)
        estimated = position + int(round(elapsed_ms))
    if duration_ms is not None:
        estimated = min(estimated, max(0, int(duration_ms)))
    return estimated


def pick_anchor(events: list[dict], now_s: float,
                duration_ms: int | None = None) -> dict | None:
    """从按时间排序的 `{t_mono, position_ms, paused}` 里取最近一条锚点。"""
    usable = [event for event in events
              if event.get("position_ms") is not None
              and event.get("t_mono") is not None]
    if not usable:
        return None
    latest = max(usable, key=lambda event: float(event["t_mono"]))
    anchor = dict(latest)
    anchor["position_ms"] = estimate_position(anchor, now_s, duration_ms)
    anchor["t_mono"] = float(now_s)
    return anchor


# ---- 连接按钮定位（只用于向目标窗口发送定向点击） ----
# 空态主按钮使用 `Theme.accent: #E50914`。这里不依赖截图落盘，只在内存里找
# 红色大色块，再把中心坐标交给 `PostMessage(WM_LBUTTON*)`。坐标永远在目标
# 窗口客户区内，不会变成全局鼠标。
ACCENT_MIN_WIDTH = 48
ACCENT_MIN_HEIGHT = 20
ACCENT_MIN_RATIO = 1.4
ACCENT_R = (180, 255)
ACCENT_G = (0, 90)
ACCENT_B = (0, 90)


def _accent(r: int, g: int, b: int) -> bool:
    return (ACCENT_R[0] <= r <= ACCENT_R[1]
            and ACCENT_G[0] <= g <= ACCENT_G[1]
            and ACCENT_B[0] <= b <= ACCENT_B[1]
            and r - g >= 100 and r - b >= 100)


def find_accent_button(image: dict, step: int = 2,
                       min_width: int = ACCENT_MIN_WIDTH,
                       min_height: int = ACCENT_MIN_HEIGHT,
                       min_ratio: float = ACCENT_MIN_RATIO) -> dict | None:
    """在目标窗口画面里找最大的红色按钮区域。

    只看客户区下半部分，避开顶栏 / 横幅上的红色动作；返回 `{"box": [x,y,w,h],
    "center": [x,y], "pixels": n}`。找不到就返回 `None`，调用方 blocked，绝不
    退回全局鼠标或盲点。
    """
    width = int(image["width"])
    height = int(image["height"])
    step = max(1, int(step))
    start_y = int(height * 0.40)
    points: set[tuple[int, int]] = set()
    for py in range(start_y, height, step):
        for px in range(0, width, step):
            r, g, b = rgb_at(image, px, py)
            if _accent(r, g, b):
                points.add((px // step, py // step))
    if not points:
        return None

    boxes: list[tuple[int, int, int, int]] = []
    while points:
        seed = points.pop()
        stack = [seed]
        min_x = max_x = seed[0]
        min_y = max_y = seed[1]
        count = 1
        while stack:
            gx, gy = stack.pop()
            for dx in (-1, 0, 1):
                for dy in (-1, 0, 1):
                    if dx == 0 and dy == 0:
                        continue
                    neighbour = (gx + dx, gy + dy)
                    if neighbour in points:
                        points.remove(neighbour)
                        stack.append(neighbour)
                        count += 1
                        min_x = min(min_x, neighbour[0])
                        max_x = max(max_x, neighbour[0])
                        min_y = min(min_y, neighbour[1])
                        max_y = max(max_y, neighbour[1])
        boxes.append((min_x, min_y, max_x, max_y))
    candidates = []
    for min_x, min_y, max_x, max_y in boxes:
        x0 = min_x * step
        y0 = min_y * step
        box_w = (max_x - min_x + 1) * step
        box_h = (max_y - min_y + 1) * step
        if box_w < min_width or box_h < min_height:
            continue
        if box_w / max(1, box_h) < min_ratio:
            continue
        candidates.append((box_w * box_h, x0, y0, box_w, box_h))
    if not candidates:
        return None
    _, x0, y0, box_w, box_h = max(candidates)
    return {
        "box": [x0, y0, box_w, box_h],
        "center": [x0 + box_w // 2, y0 + box_h // 2],
        "pixels": box_w * box_h,
    }
