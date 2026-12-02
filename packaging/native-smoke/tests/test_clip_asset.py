#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""签入素材的自检：`fixture/clip.mp4` 必须真的是 manifest 描述的那段视频。

为什么值得一条测试：冒烟判据把「色块相位」与 `manifest.phase_ms` 绑在一起，
素材一旦被换成别的分辨率 / 时长 / 内容，证据就会系统性错位——而 sha256 不匹配
只能说明「变了」，不能说明「哪变了」。这里用最小 MP4 解析核对尺寸与时长，
再用 sha256 钉死字节；两者一致才允许 `run`。
"""

from __future__ import annotations

import hashlib
import json
import pathlib
import struct
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]
CLIP = ROOT / "fixture" / "clip.mp4"
MANIFEST = ROOT / "fixture" / "clip_manifest.json"

CONTAINERS = {b"moov", b"trak", b"mdia", b"minf", b"stbl", b"moof", b"traf"}


def boxes(data: bytes, start: int, end: int):
    """遍历 [start, end) 内的 MP4 box，产出 (type, box_start, payload_start, box_end)。"""
    cursor = start
    while cursor + 8 <= end:
        (size,) = struct.unpack(">I", data[cursor:cursor + 4])
        box_type = data[cursor + 4:cursor + 8]
        header = 8
        if size == 1:
            if cursor + 16 > end:
                return
            (size,) = struct.unpack(">Q", data[cursor + 8:cursor + 16])
            header = 16
        elif size == 0:
            size = end - cursor
        if size < header or cursor + size > end:
            return
        yield box_type, cursor, cursor + header, cursor + size
        cursor += size


def find(data: bytes, start: int, end: int, wanted: bytes):
    for box_type, box_start, payload, box_end in boxes(data, start, end):
        if box_type == wanted:
            return box_start, payload, box_end
        if box_type in CONTAINERS:
            found = find(data, payload, box_end, wanted)
            if found:
                return found
    return None


def media_facts(data: bytes) -> dict:
    mvhd = find(data, 0, len(data), b"mvhd")
    if not mvhd:
        raise AssertionError("素材里没有 mvhd")
    _, payload, _ = mvhd
    version = data[payload]
    if version == 1:
        timescale, duration = struct.unpack(">IQ", data[payload + 20:payload + 32])
    else:
        timescale, duration = struct.unpack(">II", data[payload + 12:payload + 20])
    stsd = find(data, 0, len(data), b"stsd")
    if not stsd:
        raise AssertionError("素材里没有 stsd")
    _, stsd_payload, stsd_end = stsd
    # stsd 是 FullBox：version/flags(4) + entry_count(4)，之后才是 sample entry
    entries = list(boxes(data, stsd_payload + 8, stsd_end))
    if not entries:
        raise AssertionError("stsd 里没有采样描述")
    sample_type, sample_start, _, _ = entries[0]
    if sample_type != b"avc1":
        raise AssertionError(f"采样描述不是 avc1：{sample_type!r}")
    # VisualSampleEntry：16 字节 entry 头 + 16 字节预留，然后 width/height 各 2 字节。
    width, height = struct.unpack(">HH", data[sample_start + 32:sample_start + 36])
    return {
        "width": width,
        "height": height,
        "duration_ms": round(duration / timescale * 1000),
        "sample_entry": sample_type.decode("ascii"),
    }


class ClipAssetCase(unittest.TestCase):
    def setUp(self) -> None:
        self.data = CLIP.read_bytes()
        self.manifest = json.loads(MANIFEST.read_text(encoding="utf-8"))

    def test_manifest_sha256_matches_the_committed_bytes(self) -> None:
        self.assertEqual(hashlib.sha256(self.data).hexdigest(),
                         self.manifest["sha256"])
        self.assertEqual(len(self.data), self.manifest["bytes"])

    def test_dimensions_and_duration_match_the_manifest(self) -> None:
        facts = media_facts(self.data)
        self.assertEqual(facts["width"], self.manifest["width"])
        self.assertEqual(facts["height"], self.manifest["height"])
        self.assertAlmostEqual(facts["duration_ms"],
                               self.manifest["duration_ms"], delta=200)

    def test_phase_schedule_covers_the_whole_clip(self) -> None:
        phases = self.manifest["duration_ms"] // self.manifest["phase_ms"]
        self.assertGreaterEqual(phases, 4,
                                "至少要覆盖 4 个相位，颜色时序才有区分度")
        self.assertEqual(self.manifest["phase_ms"] % 250, 0,
                         "相位长度要是 250ms 的整数倍（与判定里的边界守卫一致）")
        names = [entry["name"] for entry in self.manifest["palette"]]
        self.assertEqual(names, ["R", "G", "B", "W"])
        # 四象限在一个相位的颜色互不相同，否则「区域」证据没有意义。
        self.assertEqual(len(set(names)), 4)

    def test_manifest_declares_no_personal_data(self) -> None:
        text = MANIFEST.read_text(encoding="utf-8")
        for marker in ("/home/", "C:\\\\Users", "token", "password"):
            self.assertNotIn(marker, text)


if __name__ == "__main__":
    unittest.main()
