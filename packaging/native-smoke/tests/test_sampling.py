#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""采样时间线的单测（桩调试通道 + 模拟时钟 + 真 PNG，不需要窗口 / 二进制 / 网络）。

钉住 CI run 47047289886（macOS arm64，10s 素材）那次只拿到 2 个样本的时间线，
并证明新的采样顺序能拿到 ≥3 个「四象限可判定」样本、覆盖 ≥2 个相位：

* `wait_playing` 返回时位置已经在几秒上（那次运行产品自己上报的 Started 就是
  `position_ms=2300`）；
* `capture` 的 `seconds` 是「首帧之后又播了多少秒才回读」，**不给**采样留时间；
  每次调用的真实成本是一次窗口回读（两张样本的墙钟差 1127ms、位置前进 1200ms）；
* 旧逻辑先 `sleep(3.2)` 死等控制层自动隐藏，于是两张样本落在 8.1s / 9.3s，
  `position_advance=1200 < 2000`、`window_pixels=2 < 3` 全红。

桩 `PlaybackStub` 按**模拟时钟**回答 `view` / `metrics` / `capture` / `play`，
并真的写出一张四象限 PNG（按引擎位置对应的相位上色），所以
`build_sample` → `png_probe` → `evidence` 整条判定链都是真的：
不 sleep 真实时间、不建窗口、不骗任何阈值。
"""

from __future__ import annotations

import json
import pathlib
import struct
import sys
import tempfile
import unittest
import zlib

ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "driver"))

import debug_client  # noqa: E402
import evidence  # noqa: E402
import nova_smoke  # noqa: E402

try:  # `python3 -m unittest discover -s tests -t .` 下是包内导入
    from tests import test_evidence as fixtures  # noqa: E402
except ImportError:  # 直接 `python3 tests/test_sampling.py`
    import test_evidence as fixtures  # noqa: E402

MANIFEST = json.loads(
    (ROOT / "fixture" / "clip_manifest.json").read_text(encoding="utf-8"))
DURATION_MS = int(MANIFEST["duration_ms"])
PHASE_MS = int(MANIFEST["phase_ms"])
PALETTE = {entry["name"]: tuple(int(v) for v in entry["rgb"])
           for entry in MANIFEST["palette"]}
# 桩的窗口与素材同尺寸：`png_probe.video_picture_rect` 不做 letterbox，四象限
# 就落在像素坐标的四分之一上。
WINDOW = (640, 360)
# 控制层可见时底部渐变 / 标题带盖住画面下半部（CI 那次 BL≈[29,44,32]、BR≈[6,8,24]）：
# 桩按「下半部只剩两成亮度」模拟这个遮挡，让「控制层还在」真的会被判负。
SCRIM_KEEP = 0.2
QUADRANTS = ("TL", "TR", "BL", "BR")


def quadrant_png(phase: int, *, controls_visible: bool,
                 width: int = WINDOW[0], height: int = WINDOW[1]) -> bytes:
    """按相位画一张四象限 PNG（真 PNG；`png_probe` 会真的解码它）。"""
    want = evidence.expected_quadrants(phase, MANIFEST["palette"])
    colors = {name: PALETTE[want[name]] for name in QUADRANTS}
    if controls_visible:
        colors["BL"] = tuple(int(value * SCRIM_KEEP) for value in colors["BL"])
        colors["BR"] = tuple(int(value * SCRIM_KEEP) for value in colors["BR"])
    half_w, half_h = width // 2, height // 2
    rows = bytearray()
    for y in range(height):
        rows.append(0)  # filter: None
        bottom = y >= half_h
        for x in range(width):
            right = x >= half_w
            name = ("BL" if bottom else "TL") if not right else \
                   ("BR" if bottom else "TR")
            rows.extend(colors[name])

    def chunk(tag: bytes, payload: bytes) -> bytes:
        return (struct.pack(">I", len(payload)) + tag + payload
                + struct.pack(">I", zlib.crc32(tag + payload) & 0xFFFFFFFF))

    header = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header)
            + chunk(b"IDAT", zlib.compress(bytes(rows), 1)) + chunk(b"IEND", b""))


class PlaybackStub:
    """桩调试通道：时间线来自 CI run 47047289886 的实测值。

    - `t = 0` = `play` 命令生效（位置 ≈ 已播墙钟：1200ms 位置 / 1127ms 墙钟）；
    - `first_frame_s`：首帧延迟（那次运行产品在位置 ≈2.3s 时才发出 `Started`）；
    - `replay_first_frame_s`：补播时的首帧延迟（缓存已热，所以更短）；
    - `auto_hide_s`：控制层在首帧之后多久自动隐藏（`AUTO_HIDE_DELAY` = 3s）；
    - `readback_s`：一次 `capture` / `metrics` 的真实成本（那次运行 1127ms）；
    - `buffering_until_s`：缓冲到这一刻（缓冲期间 `can_auto_hide` 为假 → 控制层不隐藏）；
    - `first_play_buffering_until_s`：同上，但只影响第一遍。
    """

    def __init__(self, *, first_frame_s: float = 2.3,
                 replay_first_frame_s: float | None = None,
                 auto_hide_s: float = 3.0, readback_s: float = 1.127,
                 duration_ms: int = DURATION_MS, buffering_until_s: float = 0.0,
                 first_play_buffering_until_s: float = 0.0) -> None:
        self.t = 0.0
        self.first_frame_s = first_frame_s
        self.replay_first_frame_s = (first_frame_s if replay_first_frame_s is None
                                     else replay_first_frame_s)
        self.auto_hide_s = auto_hide_s
        self.readback_s = readback_s
        self.duration_ms = duration_ms
        self.buffering_until_s = buffering_until_s
        self.first_play_buffering_until_s = first_play_buffering_until_s
        self.plays = 0
        self.captures: list[dict] = []
        self.commands: list[str] = []

    # ---- 模拟时钟 ----
    def now(self) -> float:
        return self.t

    def sleep(self, seconds: float) -> None:
        self.t += seconds

    # ---- 播放模型 ----
    def first_frame_latency(self) -> float:
        return self.first_frame_s if self.plays == 0 else self.replay_first_frame_s

    def position_ms(self) -> int:
        # `round`：模拟时钟是浮点累加，9.299999… 不该被截成 9299。
        return int(round(min(max(self.t * 1000.0, 0.0), float(self.duration_ms))))

    def phase(self) -> int:
        return (self.position_ms() // PHASE_MS) % 4

    def buffering(self) -> bool:
        limit = self.buffering_until_s
        if self.plays == 0:
            limit = max(limit, self.first_play_buffering_until_s)
        return self.t < limit

    def controls_visible(self) -> bool:
        hidden_at = max(self.first_frame_latency() + self.auto_hide_s,
                        self.buffering_until_s)
        if self.plays == 0:
            hidden_at = max(hidden_at, self.first_play_buffering_until_s)
        return self.t < hidden_at

    # ---- DebugClient 的子集 ----
    def call(self, payload: dict, timeout: float = 15.0) -> dict:
        command = payload.get("cmd")
        self.commands.append(command)
        if command == "view":
            return {"ok": True, "player": {
                "playing": True,
                "paused": False,
                "buffering": self.buffering(),
                "controls_visible": self.controls_visible(),
                "error": None,
            }}
        if command == "capture":
            self.t += self.readback_s
            visible = self.controls_visible()
            path = pathlib.Path(str(payload.get("path") or ""))
            if path.name:
                path.write_bytes(quadrant_png(self.phase(),
                                              controls_visible=visible))
            self.captures.append({
                "position_ms": self.position_ms(),
                "seconds": payload.get("seconds"),
                "max_first_frame": payload.get("max_first_frame"),
            })
            return self.frame_reply()
        if command == "metrics":
            self.t += self.readback_s
            return self.frame_reply()
        if command == "play":
            self.plays += 1
            self.t = 0.0
            return {"ok": True, "resume_ms": payload.get("resume"),
                    "item": payload.get("item")}
        return {"ok": True}

    def must(self, payload: dict, timeout: float = 15.0) -> dict:
        reply = self.call(payload, timeout)
        if not reply.get("ok"):
            raise debug_client.DebugError(f"桩拒绝了 {payload.get('cmd')}")
        return reply

    def frame_reply(self) -> dict:
        return {
            "ok": True,
            "session": True,
            "position_ms": self.position_ms(),
            "width": MANIFEST["width"],
            "height": MANIFEST["height"],
            "rendered_frames": len(self.captures),
            "hwdec_active": "videotoolbox",
            "frame": {"width": WINDOW[0], "height": WINDOW[1],
                      "mean_luma": 64.0, "variance": 900.0,
                      "looks_like_video": True},
        }


class StubSession:
    """`nova_smoke.capture_samples` 用到的那几个属性（duck typing）。"""

    def __init__(self, client: PlaybackStub, shots: pathlib.Path) -> None:
        self.client = client
        self.shots = shots
        self.samples: list[dict] = []
        self.sampling: dict = {}
        self.last_metrics: dict | None = None
        self.stage = "capture"

    def metrics_reply(self, client, timeout: float = 30.0) -> dict:
        reply = client.call({"cmd": "metrics"}, timeout)
        self.last_metrics = reply
        return reply


def evaluate(samples: list[dict]) -> dict:
    return evidence.evaluate(fixtures.make_run(), fixtures.make_fixture(),
                             samples, fixtures.expect())


class SamplingCase(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="nova-sample-")
        self.shots = pathlib.Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def session(self, stub: PlaybackStub) -> StubSession:
        return StubSession(stub, self.shots)

    def run_samples(self, stub: PlaybackStub) -> tuple[StubSession, list[dict]]:
        session = self.session(stub)
        samples = nova_smoke.capture_samples(session, MANIFEST,
                                            now=stub.now, sleep=stub.sleep)
        return session, samples


class LegacyTimelineCase(SamplingCase):
    """旧逻辑（固定 `sleep(3.2)` + `seconds=1.0`）在同一份时间线上的结果。"""

    def legacy_samples(self, stub: PlaybackStub) -> list[dict]:
        samples: list[dict] = []
        stub.t = 3.7  # `wait_playing` 返回：位置 3700ms（Started 已在 2300ms 发出）
        stub.sleep(3.2)  # 旧逻辑：死等控制层自动隐藏
        for index in range(6):
            path = self.shots / f"legacy{index}.png"
            reply = stub.call({"cmd": "capture", "seconds": 1.0,
                               "path": str(path), "max_first_frame": 10})
            samples.append(nova_smoke.build_sample(
                reply, path, MANIFEST["palette"]))
            if samples[-1]["position_ms"] >= DURATION_MS - 800:
                break
        return samples

    def test_legacy_timeline_reproduces_the_ci_run(self) -> None:
        # 位置前进 1200ms / 次：CI 那次两张样本就是 8100ms、9300ms。
        samples = self.legacy_samples(PlaybackStub(readback_s=1.2))
        self.assertEqual([sample["position_ms"] for sample in samples],
                         [8100, 9300])

    def test_legacy_samples_are_red(self) -> None:
        verdict = evaluate(self.legacy_samples(PlaybackStub(readback_s=1.2)))
        self.assertFalse(verdict["passed"])
        reasons = " ".join(verdict["reasons"])
        self.assertIn("只拿到 2 张有效窗口自截", reasons)
        self.assertIn("媒体位置只推进了 1200ms", reasons)
        # 8100ms 贴着 8s 相位边界（相守卫 250ms）→ 只剩一个可判定样本。
        self.assertEqual(verdict["summary"]["verified_color_samples"], 1)

    def test_legacy_stays_red_with_the_measured_1127ms_cadence(self) -> None:
        """不是卡在 1.2s 这个整数上的巧合：按实测 1127ms 回读也还是红。"""
        samples = self.legacy_samples(PlaybackStub(readback_s=1.127))
        verdict = evaluate(samples)
        self.assertFalse(verdict["passed"])
        self.assertIn("媒体位置只推进了 1973ms",
                      " ".join(verdict["reasons"]))


class NewTimelineCase(SamplingCase):
    """新逻辑：轮询控制层 → 立刻采样 → 不够时最多补播一次。"""

    def test_same_timeline_now_yields_three_verified_samples(self) -> None:
        stub = PlaybackStub(readback_s=1.127)  # 那次运行实测的墙钟 / 次
        stub.t = 3.7  # 与旧逻辑同一个起点
        session, samples = self.run_samples(stub)
        positions = [sample["position_ms"] for sample in samples]
        self.assertGreaterEqual(len(samples), 4, positions)
        verified, rejected = evidence.color_verified(
            samples, nova_smoke.palette_expect(MANIFEST))
        self.assertGreaterEqual(len(verified), evidence.MIN_VERIFIED_SAMPLES,
                                (rejected, positions))
        self.assertGreaterEqual(len({item["phase"] for item in verified}),
                                evidence.MIN_DISTINCT_PHASES)
        self.assertGreaterEqual(max(positions) - min(positions),
                                evidence.MIN_ADVANCE_MS)
        verdict = evaluate(samples)
        self.assertTrue(verdict["passed"], verdict["reasons"])
        self.assertFalse(session.sampling["replayed"])
        self.assertEqual(stub.plays, 0)
        # 控制层隐藏之后才开始采样（那次运行 8.1s 的第一张样本就是这么丢的）。
        first = session.sampling["passes"][0]
        self.assertTrue(first["controls"]["hidden"])
        self.assertGreater(first["controls"]["waited_ms"], 0)
        self.assertFalse(samples[0]["controls_visible"])
        self.assertGreater(positions[0], 5000)

    def test_capture_keeps_the_first_frame_budget_and_uses_small_seconds(self) -> None:
        stub = PlaybackStub(readback_s=1.127)
        stub.t = 3.7
        self.run_samples(stub)
        self.assertTrue(stub.captures)
        for call in stub.captures:
            # `max_first_frame` 是「首帧预算」，语义不变（只为慢机器放宽到 10s）；
            # `seconds` 只是「首帧之后又等多久」，取小值让样本尽早落地。
            self.assertEqual(call["max_first_frame"],
                             nova_smoke.CAPTURE_MAX_FIRST_FRAME_S)
            self.assertEqual(call["seconds"], nova_smoke.CAPTURE_SECONDS)
            self.assertLess(call["seconds"], 1.0)

    def test_controls_that_never_hide_are_recorded_and_block_replay(self) -> None:
        # 缓冲一直挡着自动隐藏（`can_auto_hide` 为假）：等满超时后照常采样，
        # 但把「为什么没隐藏」写进报告，并且**不**补播（第二遍面对同样的遮挡）。
        stub = PlaybackStub(readback_s=1.127, buffering_until_s=60.0)
        stub.t = 3.7
        session, samples = self.run_samples(stub)
        first = session.sampling["passes"][0]
        self.assertFalse(first["controls"]["hidden"])
        # 超时按配置的 8s 收口（轮询粒度 0.1s，所以最多多等一拍）。
        self.assertGreaterEqual(first["controls"]["waited_ms"],
                                int(nova_smoke.CONTROLS_HIDE_TIMEOUT_S * 1000))
        self.assertLess(first["controls"]["waited_ms"],
                        int(nova_smoke.CONTROLS_HIDE_TIMEOUT_S * 1000) + 200)
        self.assertIn("没有隐藏", first["controls"]["reason"])
        self.assertIn("buffering=True", first["controls"]["reason"])
        self.assertFalse(session.sampling["replayed"])
        self.assertNotIn("replay", session.sampling)
        self.assertEqual(stub.plays, 0)
        # 下半部被 UI 盖住 → 四象限对不上，证据不会假装通过。
        self.assertTrue(all(sample["controls_visible"] for sample in samples))
        self.assertFalse(evaluate(samples)["passed"])

    def test_replay_happens_at_most_once_and_is_recorded(self) -> None:
        # 第一遍起播特别慢（缓冲到 7.7s，仍在 8s 超时内）：只剩两张样本，
        # 且第二张贴在相位边界上 → 可判定样本不足 → 从头再放一次；补播时缓存已热，
        # 首帧更快、控制层按 3s 正常隐藏，样本够了。
        stub = PlaybackStub(readback_s=1.2, first_play_buffering_until_s=7.7,
                            replay_first_frame_s=0.9)
        stub.t = 3.7
        session, samples = self.run_samples(stub)
        sampling = session.sampling
        self.assertTrue(sampling["replayed"])
        self.assertEqual(stub.plays, 1)  # 只补一次
        self.assertEqual(len(sampling["passes"]), 2)
        self.assertFalse(sampling["passes"][0]["kept"])
        self.assertTrue(sampling["passes"][1]["kept"])
        self.assertIn("以补 1 次为限", sampling["replay_reason"])
        self.assertEqual(nova_smoke.MAX_REPLAYS, 1)
        self.assertEqual(sampling["replay"]["cmd"], "play resume=0")
        # 第一遍的统计仍留在报告里（不隐瞒），最终证据只保留第二遍
        # （`position_advance` 要求位置单调）。
        self.assertGreater(min(sampling["passes"][0]["positions_ms"]), 8000)
        self.assertEqual([sample["position_ms"] for sample in samples],
                         sampling["passes"][1]["positions_ms"])
        verdict = evaluate(samples)
        self.assertTrue(verdict["passed"], verdict["reasons"])


class ClockCase(unittest.TestCase):
    """`wait_controls_hidden` 本身的边界：已经隐藏 / 探针缺失 / 通道报错。"""

    class Clock:
        def __init__(self) -> None:
            self.t = 0.0
            self.sleeps: list[float] = []

        def now(self) -> float:
            return self.t

        def sleep(self, seconds: float) -> None:
            self.sleeps.append(seconds)
            self.t += seconds

    def test_hidden_controls_return_immediately(self) -> None:
        stub = PlaybackStub()
        stub.t = 20.0  # 早就不在自动隐藏窗口里
        clock = self.Clock()
        result = nova_smoke.wait_controls_hidden(stub, now=clock.now,
                                                sleep=clock.sleep)
        self.assertTrue(result["hidden"])
        self.assertEqual(result["waited_ms"], 0)
        self.assertEqual(clock.sleeps, [])

    def test_probe_without_player_is_reported_not_fatal(self) -> None:
        class NoPlayerProbe:
            def call(self, payload: dict, timeout: float = 15.0) -> dict:
                return {"ok": True, "dialog": {}}

        clock = self.Clock()
        result = nova_smoke.wait_controls_hidden(NoPlayerProbe(), now=clock.now,
                                                sleep=clock.sleep)
        self.assertFalse(result["hidden"])
        self.assertIn("没有播放页探针", result["reason"])
        self.assertGreaterEqual(result["polls"], 40)
        self.assertGreaterEqual(result["waited_ms"],
                                int(nova_smoke.CONTROLS_HIDE_TIMEOUT_S * 1000))

    def test_broken_channel_is_tolerated(self) -> None:
        class Broken:
            def call(self, payload: dict, timeout: float = 15.0) -> dict:
                raise debug_client.DebugError("调试通道不可用")

        self.assertIsNone(nova_smoke.read_controls(Broken()))


if __name__ == "__main__":
    unittest.main()
