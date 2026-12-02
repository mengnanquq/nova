#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""生成原生冒烟用的色块素材（fixture/clip.mp4）。

素材是**签入仓库**的：CI 与打包机上没有 ffmpeg，运行时也不能联网。
这个脚本只记录素材是怎么来的（可复现的 ffmpeg 命令 + 参数），
真正被断言的是 fixture/clip_manifest.json 里的 sha256 / 尺寸 / 时长。

用法（需要 ffmpeg 与 libx264）：
    python3 packaging/native-smoke/tools/make_clip.py
    # 覆盖已签入的素材时，必须同时更新 manifest 里的 sha256（脚本会打印）

设计：
- 640x360、30fps、8 秒、四象限，每 2 秒换一次相位（1 个相位 4 种颜色轮转）；
- 相位 p 的四象限调色板索引：TL=p、TR=p+1、BL=p+2、BR=p+3（mod 4）；
- 调色板顺序 R / G / B / W。因此**任意一帧的四个象限颜色组合唯一确定相位**，
  观察到的相位又能和引擎报告的 position_ms 对上——这是「画面里真的是这段视频，
  不是界面在动」的判据（判据本身在 driver/evidence.py）。
- 附一条静音 AAC 音轨：真实 Jellyfin 条目不会只有视频流，也让 PlaybackInfo 的
  音轨映射走正常路径。
"""

from __future__ import annotations

import json
import pathlib
import shutil
import struct
import subprocess
import sys
import tempfile
import zlib

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parent
OUT = ROOT / "fixture" / "clip.mp4"
MANIFEST = ROOT / "fixture" / "clip_manifest.json"

WIDTH, HEIGHT = 640, 360
FPS = 30
PHASE_SECONDS = 2
PHASES = 5  # 5 段 × 2 秒 = 10 秒；第 5 段回到相位 0（相位按 mod 4 循环）
# 不用纯 0 / 255：H.264 的 yuv420p + 有限范围量化会让纯色在回读时偏一点，
# 取一组彼此距离够远、又留了余量的颜色。
PALETTE = [
    ("R", (220, 40, 40)),
    ("G", (40, 190, 70)),
    ("B", (50, 70, 215)),
    ("W", (235, 235, 235)),
]


def png_rgb(width: int, height: int, pixel) -> bytes:
    """写一张 8 位 RGB PNG（filter 0），只用于喂给 ffmpeg。"""
    rows = bytearray()
    for y in range(height):
        rows.append(0)
        for x in range(width):
            rows.extend(pixel(x, y))

    def chunk(tag: bytes, payload: bytes) -> bytes:
        return (
            struct.pack(">I", len(payload))
            + tag
            + payload
            + struct.pack(">I", zlib.crc32(tag + payload) & 0xFFFFFFFF)
        )

    header = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + chunk(
        b"IDAT", zlib.compress(bytes(rows), 9)
    ) + chunk(b"IEND", b"")


def phase_image(phase: int) -> bytes:
    def pixel(x: int, y: int) -> tuple[int, int, int]:
        left = x < WIDTH // 2
        top = y < HEIGHT // 2
        index = (phase + (0 if top and left else 1 if top else 2 if left else 3)) % 4
        return PALETTE[index][1]

    return png_rgb(WIDTH, HEIGHT, pixel)


def build() -> dict:
    ffmpeg = shutil.which("ffmpeg")
    if not ffmpeg:
        raise SystemExit("缺 ffmpeg：这个脚本只用于（重新）生成签入的素材")
    with tempfile.TemporaryDirectory(prefix="nova-clip-") as tmp:
        tmpdir = pathlib.Path(tmp)
        lines = []
        for phase in range(PHASES):
            path = tmpdir / f"phase{phase}.png"
            path.write_bytes(phase_image(phase))
            lines.append(f"file '{path.name}'")
            lines.append(f"duration {PHASE_SECONDS}")
        # concat demuxer 以每条 `duration` 为准；最后一条的 duration 同样生效，
        # 不要再重复列一次（重复会把素材拉长 2 秒）。
        (tmpdir / "list.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")
        subprocess.run(
            [
                ffmpeg, "-hide_banner", "-v", "error", "-y",
                "-f", "concat", "-safe", "0", "-i", "list.txt",
                "-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo",
                "-r", str(FPS),
                "-c:v", "libx264", "-profile:v", "main", "-level", "3.1",
                "-preset", "veryslow", "-crf", "20", "-pix_fmt", "yuv420p",
                "-g", str(FPS * 2),
                "-c:a", "aac", "-b:a", "32k", "-ac", "2",
                "-shortest", "-movflags", "+faststart",
                str(OUT),
            ],
            cwd=tmpdir,
            check=True,
        )
    import hashlib

    data = OUT.read_bytes()
    manifest = {
        "schema": "nova-native-smoke/clip/1",
        "note": "签入的素材是权威；sha256 用于证明 fixture 真的把这份字节发出去了。",
        "path": "clip.mp4",
        "sha256": hashlib.sha256(data).hexdigest(),
        "bytes": len(data),
        "width": WIDTH,
        "height": HEIGHT,
        "fps": FPS,
        "duration_ms": PHASES * PHASE_SECONDS * 1000,
        "phase_ms": PHASE_SECONDS * 1000,
        "palette": [{"name": name, "rgb": list(rgb)} for name, rgb in PALETTE],
        "quadrants": ["TL", "TR", "BL", "BR"],
        "phase_schedule": "phase p: TL=p, TR=p+1, BL=p+2, BR=p+3 (mod 4)",
        "generator": "tools/make_clip.py",
    }
    MANIFEST.write_text(
        json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    return manifest


if __name__ == "__main__":
    sys.exit(0 if build() else 1)
