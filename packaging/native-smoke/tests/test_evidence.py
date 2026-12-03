#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""证据判定的红/绿对照（纯函数，不需要窗口、不需要二进制）。

每个「红」都对应一种**假绿**：窗口为空、只有界面在动、色块冻结、素材没拉全、
凭据泄漏、认证没被强制。它们必须被判失败并给出原因；只有完整证据组合才通过。
"""

from __future__ import annotations

import pathlib
import sys
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "driver"))

import evidence  # noqa: E402

PALETTE = [
    {"name": "R", "rgb": [220, 40, 40]},
    {"name": "G", "rgb": [40, 190, 70]},
    {"name": "B", "rgb": [50, 70, 215]},
    {"name": "W", "rgb": [235, 235, 235]},
]
ITEM = "smoke-item-0001"


def make_run(**overrides) -> dict:
    run = {
        "binary": {"version": "nova-desktop 0.1.0", "sha256": "a" * 64},
        "platform": {"system": "Linux", "display": "wayland",
                     "evidence": "nova-window-readback"},
        "isolation": {"data_dir_within_workroot": True, "socket_mode": "0600",
                      "base_url_is_loopback": True, "credentials": "memory"},
        "fixture_probe": {"rejected_unauthenticated": True, "status": 401},
        "leaks": {"files": ["app.log"], "hits": [], "complete": True,
                  "scanned_files": 4, "unreadable": []},
        # 驱动侧采样现场（`nova_smoke.capture_samples`）：要通过就至少得有一遍
        # 在片尾之前看到控制层自动隐藏（`evidence.evaluate` 的 `controls_autohide`）。
        "sampling": {
            "passes": [{"controls": {"hidden": True, "waited_ms": 1699,
                                      "polls": 17,
                                      "last": {"playing": True, "ended": False,
                                               "position_ms": 6900},
                                      "reason": None},
                        "controls_hidden": True,
                        "controls_hidden_before_tail": True,
                        "samples": 4,
                        "positions_ms": [6527, 7654, 8781, 9908],
                        "color_verified": 3, "phases": [3, 4],
                        "rejected": [], "kept": True}],
            "samples": 4,
            "replayed": False,
            "autohide_before_tail": True,
        },
    }
    run.update(overrides)
    return run


def make_fixture(**overrides) -> dict:
    fixture = {
        "clip": {"sha256": "c" * 64, "bytes": 21958, "served_bytes": 21958,
                 "coverage": 1.0, "requests": 4, "range_requests": 3,
                 "auth_header_requests": 4, "auth_query_requests": 0},
        "auth": {"attempts": 1, "successes": 1, "failures": 0,
                 "token_rejections": 2, "user": "smoke-user"},
        "sessions": {
            "started": [{"item_id": ITEM, "position_ms": 0,
                         "play_session_present": True}],
            "progress": [{"item_id": ITEM, "position_ms": 3000,
                          "play_session_present": True}],
            "stopped": [{"item_id": ITEM, "position_ms": 6000,
                         "play_session_present": True}],
        },
        "catalog": {"libraries": 1, "entries": 1, "entry_lookups": 1},
    }
    fixture.update(overrides)
    return fixture


def expect(**overrides) -> dict:
    payload = {"user": "smoke-user", "item_id": ITEM,
               "library_id": "smoke-lib-movies", "video": [640, 360],
               "clip_bytes": 21958, "clip_sha256": "c" * 64,
               "phase_ms": 2000, "palette": PALETTE}
    payload.update(overrides)
    return payload


def classified_for(phase: int, *, frozen: str | None = None) -> dict:
    want = evidence.expected_quadrants(phase, PALETTE)
    out = {}
    for name in ("TL", "TR", "BL", "BR"):
        color = frozen or want[name]
        out[name] = {"name": color, "best": 2.0, "second": 190.0, "ok": True}
    return out


def make_sample(position_ms: int, *, window=(1280, 720), png=(1280, 720),
                video=(640, 360), looks_like_video=True, rendered_frames=120,
                classified=None, phase=None) -> dict:
    phase_index = (position_ms // 2000) % 4 if phase is None else phase
    return {
        "t_ms": position_ms,
        "ok": True,
        "position_ms": position_ms,
        "video": list(video),
        "window": list(window),
        "png": list(png),
        "looks_like_video": looks_like_video,
        "mean_luma": 100.0,
        "variance": 4000.0,
        "rendered_frames": rendered_frames,
        "hwdec_active": "vaapi",
        "colors": {},
        "classified": classified if classified is not None
        else classified_for(phase_index),
    }


def samples_good() -> list[dict]:
    return [make_sample(1300), make_sample(3300), make_sample(5300),
            make_sample(7300)]


def evaluate(run=None, fixture=None, samples=None, exp=None) -> dict:
    return evidence.evaluate(run or make_run(), fixture or make_fixture(),
                             samples if samples is not None else samples_good(),
                             exp or expect())


class GreenCase(unittest.TestCase):
    def test_full_evidence_passes(self) -> None:
        verdict = evaluate()
        self.assertTrue(verdict["passed"], verdict["reasons"])
        self.assertEqual(verdict["summary"]["verified_color_samples"], 4)
        self.assertEqual(verdict["summary"]["phases"], [0, 1, 2, 3])
        for item in verdict["checks"]:
            self.assertTrue(item["ok"], item)

    def test_boundary_samples_are_skipped_but_pass_with_enough_clean_ones(self) -> None:
        samples = sorted(samples_good() + [make_sample(2000), make_sample(4000)],
                         key=lambda sample: sample["position_ms"])
        verdict = evaluate(samples=samples)
        self.assertTrue(verdict["passed"], verdict["reasons"])
        self.assertEqual(verdict["summary"]["verified_color_samples"], 4)


class RedCase(unittest.TestCase):
    def test_empty_window_handle_cannot_pass(self) -> None:
        samples = [make_sample(1300, window=(0, 0), png=(0, 0)),
                   make_sample(3300, window=(0, 0), png=(0, 0)),
                   make_sample(5300, window=(0, 0), png=(0, 0))]
        verdict = evaluate(samples=samples)
        self.assertFalse(verdict["passed"])
        joined = " ".join(verdict["reasons"])
        self.assertIn("窗口句柄为空", joined)
        self.assertFalse(verdict["summary"]["checks"]["window_pixels"])

    def test_gui_only_motion_without_video_fails(self) -> None:
        # 界面在动（样本位置在推进）、但没有拉到视频、四象限也不是期望色块。
        fixture = make_fixture(clip={
            "sha256": "c" * 64, "bytes": 21958, "served_bytes": 0,
            "coverage": 0.0, "requests": 0, "range_requests": 0,
            "auth_header_requests": 0, "auth_query_requests": 0})
        samples = [make_sample(pos, classified=classified_for(0))
                   for pos in (1300, 3300, 5300, 7300)]
        verdict = evaluate(fixture=fixture, samples=samples)
        self.assertFalse(verdict["passed"])
        joined = " ".join(verdict["reasons"])
        self.assertIn("没有拉到视频字节", joined)
        self.assertIn("只有界面在动", joined)

    def test_frozen_frame_on_the_same_phase_fails(self) -> None:
        samples = [make_sample(pos, phase=0) for pos in (1300, 2700, 4900, 7100)]
        # 位置推进仍然成立，但色块停在相位 0：这是冻结帧，不是播放。
        verdict = evaluate(samples=samples)
        self.assertFalse(verdict["passed"])
        self.assertIn("冻结帧", " ".join(verdict["reasons"]))

    def test_wrong_colors_fail(self) -> None:
        samples = [make_sample(pos, classified=classified_for((pos // 2000 + 2) % 4))
                   for pos in (1300, 3300, 5300, 7300)]
        verdict = evaluate(samples=samples)
        self.assertFalse(verdict["passed"])
        self.assertIn("色块", " ".join(verdict["reasons"]))

    def test_partial_stream_coverage_fails(self) -> None:
        fixture = make_fixture(clip={
            "sha256": "c" * 64, "bytes": 21958, "served_bytes": 5000,
            "coverage": 0.3, "requests": 2, "range_requests": 2,
            "auth_header_requests": 2, "auth_query_requests": 0})
        verdict = evaluate(fixture=fixture)
        self.assertFalse(verdict["passed"])
        self.assertIn("素材只被拉走", " ".join(verdict["reasons"]))

    def test_clip_hash_mismatch_fails(self) -> None:
        fixture = make_fixture()
        fixture["clip"]["sha256"] = "d" * 64
        verdict = evaluate(fixture=fixture)
        self.assertFalse(verdict["passed"])
        self.assertIn("sha256", " ".join(verdict["reasons"]))

    def test_stream_without_token_auth_fails(self) -> None:
        fixture = make_fixture()
        fixture["clip"]["auth_header_requests"] = 0
        fixture["clip"]["auth_query_requests"] = 0
        verdict = evaluate(fixture=fixture)
        self.assertFalse(verdict["passed"])
        self.assertIn("令牌认证", " ".join(verdict["reasons"]))

    def test_missing_session_report_fails(self) -> None:
        fixture = make_fixture(sessions={"started": [], "progress": [],
                                         "stopped": []})
        verdict = evaluate(fixture=fixture)
        self.assertFalse(verdict["passed"])
        self.assertIn("Sessions/Playing", " ".join(verdict["reasons"]))

    def test_unreported_position_fails(self) -> None:
        fixture = make_fixture(sessions={
            "started": [{"item_id": ITEM, "position_ms": 0,
                         "play_session_present": True}],
            "progress": [], "stopped": []})
        verdict = evaluate(fixture=fixture)
        self.assertFalse(verdict["passed"])
        self.assertIn("Progress / Stopped", " ".join(verdict["reasons"]))

    def test_auth_probe_not_rejected_fails(self) -> None:
        run = make_run(fixture_probe={"rejected_unauthenticated": False,
                                     "status": 200})
        verdict = evaluate(run=run)
        self.assertFalse(verdict["passed"])
        self.assertIn("认证", " ".join(verdict["reasons"]))

    def test_secret_leak_fails(self) -> None:
        run = make_run(leaks={"files": ["app.log"], "scanned_files": 4,
                              "complete": True, "unreadable": [],
                              "hits": ["app.log:fixture_token"]})
        verdict = evaluate(run=run)
        self.assertFalse(verdict["passed"])
        self.assertIn("凭据痕迹", " ".join(verdict["reasons"]))

    def test_incomplete_scan_cannot_pass(self) -> None:
        run = make_run(leaks={"files": ["app.log"], "hits": [], "complete": False,
                              "scanned_files": 1,
                              "unreadable": ["data/nova.db"]})
        verdict = evaluate(run=run)
        self.assertFalse(verdict["passed"])
        self.assertIn("扫描不完整", " ".join(verdict["reasons"]))

    def test_empty_scan_cannot_pass_even_with_no_hits(self) -> None:
        run = make_run(leaks={"files": [], "hits": [], "complete": True,
                              "scanned_files": 0, "unreadable": []})
        verdict = evaluate(run=run)
        self.assertFalse(verdict["passed"])
        self.assertIn("扫描不完整", " ".join(verdict["reasons"]))

    def test_non_memory_credentials_fail(self) -> None:
        run = make_run()
        run["isolation"]["credentials"] = "auto"
        verdict = evaluate(run=run)
        self.assertFalse(verdict["passed"])
        self.assertIn("密钥环", " ".join(verdict["reasons"]))

    def test_socket_mode_must_be_0600(self) -> None:
        run = make_run()
        run["isolation"]["socket_mode"] = "0644"
        verdict = evaluate(run=run)
        self.assertFalse(verdict["passed"])
        self.assertIn("0600", " ".join(verdict["reasons"]))

    def test_wrong_binary_identity_fails(self) -> None:
        run = make_run(binary={"version": "nova-desktop", "sha256": ""})
        verdict = evaluate(run=run)
        self.assertFalse(verdict["passed"])
        self.assertIn("nova-desktop <version>", " ".join(verdict["reasons"]))

    def test_black_video_region_fails_even_with_good_colors(self) -> None:
        # 色块分类来自真实像素，若回读全黑，looks_like_video 与颜色都不会成立；
        # 这里模拟「统计说没画面」的极端组合，必须判失败。
        samples = [make_sample(pos, looks_like_video=False, rendered_frames=0,
                               classified={}) for pos in (1300, 3300, 5300)]
        verdict = evaluate(samples=samples)
        self.assertFalse(verdict["passed"])
        self.assertIn("不像真实画面", " ".join(verdict["reasons"]))

    def test_all_samples_near_phase_boundary_is_insufficient(self) -> None:
        samples = [make_sample(pos) for pos in (100, 1990, 4100, 5900)]
        verdict = evaluate(samples=samples)
        self.assertFalse(verdict["passed"])
        self.assertIn("相位", " ".join(verdict["reasons"]))

    def test_controls_that_never_hid_cannot_pass_even_with_good_samples(self) -> None:
        """控制层永不自动隐藏：画面证据齐全也不能绿（不能被「补播」掩盖）。

        这一条是显式检查：`run.sampling.autohide_before_tail` 必须为真。
        """
        run = make_run()
        run["sampling"] = {"passes": [], "samples": 4, "replayed": True,
                          "autohide_before_tail": False,
                          "autohide_reason": "没有任何一遍在片尾之前观察到控制层自动隐藏"}
        verdict = evaluate(run=run)
        self.assertFalse(verdict["passed"])
        autohide = [item for item in verdict["checks"]
                    if item["id"] == "controls_autohide"]
        self.assertEqual(len(autohide), 1, verdict["checks"])
        self.assertFalse(autohide[0]["ok"])
        self.assertIn("自动隐藏", " ".join(verdict["reasons"]))

    def test_missing_sampling_section_cannot_pass(self) -> None:
        """没有采样现场（旧报告 / 被截断）也不能当默认通过。"""
        run = make_run()
        run.pop("sampling")
        verdict = evaluate(run=run)
        self.assertFalse(verdict["passed"])
        self.assertIn("autohide_before_tail", " ".join(verdict["reasons"]))

    def test_color_verified_is_the_same_rule_as_evaluate(self) -> None:
        """driver 数「可判定样本」用的就是这一份：口径不能比 verdict 松。"""
        samples = [make_sample(1300), make_sample(2000), make_sample(5300)]
        verified, rejected = evidence.color_verified(samples, expect())
        self.assertEqual([item["position_ms"] for item in verified],
                         [1300, 5300])
        self.assertTrue(any("相位边界" in text for text in rejected))
        self.assertEqual(samples[1]["phase_boundary_distance_ms"], 0)
        verdict = evaluate(samples=samples)  # 只有 2 个可判定样本 → 红
        self.assertFalse(verdict["passed"])
        self.assertEqual(verdict["summary"]["verified_color_samples"],
                         len(verified))


if __name__ == "__main__":
    unittest.main()
