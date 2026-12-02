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
        report.validate_shape(good_report())

    def test_extra_top_level_field_rejected(self) -> None:
        value = good_report()
        value["workroot"] = "C:\\secret"
        with self.assertRaises(report.ReportNotSafe):
            report.validate_shape(value)

    def test_extra_sample_field_rejected(self) -> None:
        value = good_report()
        value["samples"][0]["png_path"] = "C:\\shot.png"
        with self.assertRaises(report.ReportNotSafe):
            report.validate_shape(value)

    def test_wrong_schema_rejected(self) -> None:
        value = good_report()
        value["schema"] = "other"
        with self.assertRaises(report.ReportNotSafe):
            report.validate_shape(value)


class SafetyTests(unittest.TestCase):
    def test_clean_report_writes(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            path = pathlib.Path(temp) / "evidence.json"
            result = report.write_report(path, good_report(), ["s3cret"],
                                         pathlib.Path(temp) / "work")
            self.assertTrue(path.is_file())
            self.assertEqual(result["hits"], [])
            self.assertNotIn("http://", path.read_text(encoding="utf-8"))

    def test_secret_value_blocks_write(self) -> None:
        value = good_report()
        value["run"]["failure"] = {"stage": "drive", "reason": "password s3cret"}
        with tempfile.TemporaryDirectory() as temp:
            path = pathlib.Path(temp) / "evidence.json"
            with self.assertRaises(report.ReportNotSafe):
                report.write_report(path, value, ["s3cret"], None)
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
                report.write_report(path, value, [], None)
            self.assertFalse(path.exists())

    def test_report_has_forbidden_is_non_destructive(self) -> None:
        value = good_report()
        self.assertEqual(report.report_has_forbidden(value, [], None), [])
        value["run"]["failure"] = {"stage": "x", "reason": "api_key=abc"}
        hits = report.report_has_forbidden(value, [], None)
        self.assertTrue(any("api_key=" in hit for hit in hits))


if __name__ == "__main__":
    unittest.main()
