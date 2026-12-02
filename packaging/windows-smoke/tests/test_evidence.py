from __future__ import annotations

import copy
import unittest

import evidence
import support


class EvidenceGreenTest(unittest.TestCase):
    def test_complete_evidence_passes(self) -> None:
        verdict = evidence.evaluate(support.good_run(), support.good_fixture(),
                                    support.good_samples(), support.good_expect())
        self.assertTrue(verdict["passed"], verdict["reasons"])
        self.assertEqual(verdict["reasons"], [])
        self.assertGreaterEqual(verdict["summary"]["verified_color_samples"], 3)
        self.assertGreaterEqual(len(verdict["summary"]["phases"]), 2)


class EvidenceRedTest(unittest.TestCase):
    def evaluate(self, run=None, fixture=None, samples=None, expect=None):
        return evidence.evaluate(run or support.good_run(),
                                 fixture or support.good_fixture(),
                                 samples if samples is not None else support.good_samples(),
                                 expect or support.good_expect())

    def assert_failed(self, verdict, check_id: str) -> None:
        self.assertFalse(verdict["passed"])
        failed = [item["id"] for item in verdict["checks"] if not item["ok"]]
        self.assertIn(check_id, failed, failed)
        self.assertTrue(verdict["reasons"])

    def test_no_window_pixels_fails(self) -> None:
        self.assert_failed(self.evaluate(samples=[]), "window_pixels")

    def test_desktop_capture_is_never_evidence(self) -> None:
        run = support.good_run()
        run["platform"]["desktop_capture_used"] = True
        self.assert_failed(self.evaluate(run=run), "platform_evidence")

    def test_session_zero_is_blocked_evidence(self) -> None:
        run = support.good_run()
        run["platform"]["session_id_nonzero"] = False
        self.assert_failed(self.evaluate(run=run), "platform_evidence")

    def test_foreground_lost_fails(self) -> None:
        run = support.good_run()
        run["window"]["foreground_owned"] = False
        self.assert_failed(self.evaluate(run=run), "window_owned")

    def test_capture_failure_fails_even_with_other_samples(self) -> None:
        run = support.good_run()
        run["window"]["capture_failures"] = 1
        self.assert_failed(self.evaluate(run=run), "window_owned")

    def test_wrong_phase_colors_fail(self) -> None:
        samples = support.good_samples()
        for item in samples:
            item["classified"]["TL"]["name"] = "W"
            item["classified"]["TL"]["ok"] = True
        self.assert_failed(self.evaluate(samples=samples),
                           "expected_color_phases")

    def test_only_one_phase_fails(self) -> None:
        # 位置推进但仍然只覆盖一个相位（2300 / 2600 / 2900 都在 phase 1）。
        samples = [support.sample(2300), support.sample(2600),
                   support.sample(2900)]
        self.assert_failed(self.evaluate(samples=samples),
                           "expected_color_phases")

    def test_frozen_frame_fails(self) -> None:
        samples = support.good_samples()
        frozen = copy.deepcopy(samples[0])
        for item in samples:
            item["colors"] = copy.deepcopy(frozen["colors"])
        self.assert_failed(self.evaluate(samples=samples), "frames_change")

    def test_incomplete_stream_fails(self) -> None:
        fixture = support.good_fixture()
        fixture["clip"]["coverage"] = 0.72
        fixture["clip"]["served_bytes"] = 15000
        self.assert_failed(self.evaluate(fixture=fixture), "stream_served")

    def test_unauthenticated_stream_fails(self) -> None:
        fixture = support.good_fixture()
        fixture["clip"]["auth_header_requests"] = 0
        fixture["clip"]["auth_query_requests"] = 0
        self.assert_failed(self.evaluate(fixture=fixture), "stream_served")

    def test_fixture_probe_must_reject_missing_token(self) -> None:
        run = support.good_run()
        run["fixture_probe"]["rejected_unauthenticated"] = False
        self.assert_failed(self.evaluate(run=run), "login")

    def test_missing_progress_advance_fails(self) -> None:
        samples = [support.sample(4000), support.sample(4300),
                   support.sample(4600)]
        self.assert_failed(self.evaluate(samples=samples), "position_advance")

    def test_missing_session_stopped_fails(self) -> None:
        fixture = support.good_fixture()
        fixture["sessions"]["stopped"] = []
        self.assert_failed(self.evaluate(fixture=fixture), "session_reported")

    def test_missing_progress_positions_fails(self) -> None:
        fixture = support.good_fixture()
        fixture["sessions"]["progress"] = []
        self.assert_failed(self.evaluate(fixture=fixture), "session_reported")

    def test_missing_opengl_fails(self) -> None:
        run = support.good_run()
        run["platform"]["opengl_dll"] = False
        self.assert_failed(self.evaluate(run=run), "platform_evidence")

    def test_global_input_method_fails(self) -> None:
        run = support.good_run()
        run["platform"]["input_method"] = "sendinput"
        self.assert_failed(self.evaluate(run=run), "platform_evidence")

    def test_incomplete_leak_scan_fails(self) -> None:
        run = support.good_run()
        run["leaks"]["complete"] = False
        run["leaks"]["unreadable"] = ["app.log"]
        self.assert_failed(self.evaluate(run=run), "no_secret_leak")

    def test_zero_scanned_files_fails(self) -> None:
        run = support.good_run()
        run["leaks"]["scanned_files"] = 0
        self.assert_failed(self.evaluate(run=run), "no_secret_leak")

    def test_missing_catalog_request_fails(self) -> None:
        fixture = support.good_fixture()
        fixture["catalog"]["views"] = 0
        self.assert_failed(self.evaluate(fixture=fixture), "catalog")

    def test_leak_fails(self) -> None:
        run = support.good_run()
        run["leaks"]["hits"] = ["app.log:fixture_token"]
        self.assert_failed(self.evaluate(run=run), "no_secret_leak")

    def test_debug_socket_contradicts_windows_acceptance(self) -> None:
        run = support.good_run()
        run["isolation"]["debug_socket_used"] = True
        self.assert_failed(self.evaluate(run=run), "isolation")

    def test_wrong_binary_fails(self) -> None:
        run = support.good_run()
        run["binary"]["version"] = "some-other-app 1.0"
        self.assert_failed(self.evaluate(run=run), "binary_identity")

    def test_all_black_video_region_fails(self) -> None:
        samples = support.good_samples()
        for item in samples:
            item["nonblack_ratio"] = 0.0
        self.assert_failed(self.evaluate(samples=samples), "video_frames")


if __name__ == "__main__":
    unittest.main()
