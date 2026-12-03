from __future__ import annotations

import json
import pathlib
import tempfile
import unittest

import evidence
import report
import support


def good_report() -> dict:
    run = support.good_run()
    fixture = support.good_fixture()
    expect = support.good_expect()
    return {
        "schema": report.REPORT_SCHEMA,
        "verdict": evidence.evaluate(run, fixture, support.good_samples(), expect),
        "run": run,
        "fixture": fixture,
        "samples": support.good_samples(),
        "expect": expect,
    }


class ShapeTests(unittest.TestCase):
    def test_valid_shape(self) -> None:
        report.validate_shape(report.public_report(good_report()))

    def test_extra_top_level_field_is_trimmed(self) -> None:
        value = good_report()
        value["workroot"] = "C:\\secret"
        public = report.public_report(value)
        self.assertNotIn("workroot", public)
        report.validate_shape(public)

    def test_extra_sample_field_rejected_after_public(self) -> None:
        value = good_report()
        value["samples"][0]["png_path"] = "C:\\shot.png"
        with self.assertRaises(report.ReportNotSafe):
            report.serialize(value, [])

    def test_wrong_schema_rejected(self) -> None:
        value = good_report()
        value["schema"] = "other"
        with self.assertRaises(report.ReportNotSafe):
            report.serialize(value, [])


class FailureDiagnosticsTests(unittest.TestCase):
    """登录失败诊断：只有计数 / 布尔 / 长度差 / 下标，没有密码内容。"""

    DIAGNOSTIC = {
        "attempts": 1,
        "successes": 0,
        "failures": 1,
        "user_match": True,
        "pw_length_match": False,
        "pw_length_delta": -1,
        "pw_first_mismatch": 7,
    }

    def test_diagnostic_is_whitelisted(self) -> None:
        value = good_report()
        value["run"]["failure"] = {"stage": "drive", "reason": "登录失败",
                                   "diagnostics": dict(self.DIAGNOSTIC)}
        public = report.public_report(value)
        report.validate_shape(public)
        serialized = report.serialize(value, [])
        payload = json.loads(serialized)["run"]["failure"]["diagnostics"]
        self.assertEqual(payload, self.DIAGNOSTIC)

    def test_extra_diagnostic_field_is_rejected(self) -> None:
        value = good_report()
        value["run"]["failure"] = {
            "stage": "drive", "reason": "登录失败",
            "diagnostics": {**self.DIAGNOSTIC, "received_password": "abc"},
        }
        with self.assertRaises(report.ReportNotSafe):
            report.serialize(value, [])

    def test_diagnostic_never_carries_the_password(self) -> None:
        password = "smoke-password-value"
        value = good_report()
        value["run"]["failure"] = {
            "stage": "drive", "reason": "登录失败",
            "diagnostics": dict(self.DIAGNOSTIC, pw_first_mismatch=len(password)),
        }
        serialized = report.serialize(value, [("fixture_password", password)])
        self.assertNotIn(password, serialized)


class SafetyTests(unittest.TestCase):
    def test_clean_report_writes(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            path = pathlib.Path(temp) / "evidence.json"
            result = report.write_report(path, good_report(), [])
            self.assertTrue(path.is_file())
            self.assertEqual(result["hits"], [])
            self.assertNotIn("http://", path.read_text(encoding="utf-8"))

    def test_secret_value_blocks_write(self) -> None:
        value = good_report()
        value["run"]["failure"] = {"stage": "drive", "reason": "password s3cret"}
        with tempfile.TemporaryDirectory() as temp:
            path = pathlib.Path(temp) / "evidence.json"
            with self.assertRaises(report.ReportNotSafe):
                report.write_report(path, value, [("fixture_password", "s3cret")])
            self.assertFalse(path.exists())

    def test_url_or_path_blocks_write(self) -> None:
        value = good_report()
        value["run"]["failure"] = {
            "stage": "drive",
            "reason": "http://127.0.0.1:1 and C:\\Users\\alice\\nova.db",
        }
        with tempfile.TemporaryDirectory() as temp:
            path = pathlib.Path(temp) / "evidence.json"
            with self.assertRaises(report.ReportNotSafe):
                report.write_report(path, value, [])
            self.assertFalse(path.exists())

    def test_marker_label_alone_is_not_a_leak(self) -> None:
        value = good_report()
        value["run"]["leaks"]["hits"] = ["app.log:marker:api_key="]
        text = json.dumps(report.public_report(value), ensure_ascii=False)
        self.assertEqual(report.export_hits(text, []), [])

    def test_export_hits_require_a_value(self) -> None:
        self.assertTrue(report.export_hits("api_key=abc", []))
        self.assertTrue(report.export_hits("password=abc", []))
        self.assertTrue(report.export_hits("Bearer abc.def", []))
        self.assertFalse(report.export_hits("marker:api_key=", []))
        self.assertFalse(report.export_hits('Token="short"', []))


if __name__ == "__main__":
    unittest.main()
