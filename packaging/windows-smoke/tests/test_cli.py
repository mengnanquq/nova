from __future__ import annotations

import contextlib
import io
import json
import pathlib
import tempfile
import unittest

import win32
import windows_smoke


class CapabilityTests(unittest.TestCase):
    def test_non_windows_is_blocked_not_green(self) -> None:
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            code = windows_smoke.main(["capability"])
        self.assertEqual(code, windows_smoke.EXIT_BLOCKED)
        info = json.loads(output.getvalue())
        self.assertFalse(info["supported"])
        self.assertTrue(info["reasons"])

    def test_missing_binary_is_blocked(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            missing = pathlib.Path(temp) / "missing.exe"
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                code = windows_smoke.main(["capability", "--binary", str(missing)])
            self.assertEqual(code, windows_smoke.EXIT_BLOCKED)
            info = json.loads(output.getvalue())
            self.assertFalse(info["supported"])
            self.assertFalse(info["binary"]["present"])

    def test_run_on_non_windows_is_blocked_before_launch(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            missing = pathlib.Path(temp) / "missing.exe"
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr):
                code = windows_smoke.main(["run", "--binary", str(missing)])
            self.assertEqual(code, windows_smoke.EXIT_BLOCKED)
            payload = json.loads(stderr.getvalue())
            self.assertTrue(payload["blocked"])


class WorkrootTests(unittest.TestCase):
    def test_nonempty_work_dir_is_setup_error(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            path = pathlib.Path(temp)
            (path / "keep.txt").write_text("x", encoding="utf-8")
            with self.assertRaises(windows_smoke.SetupError):
                windows_smoke.make_workroot(str(path))

    def test_empty_work_dir_gets_a_child_run_dir(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = windows_smoke.make_workroot(temp)
            self.assertTrue(root.is_dir())
            self.assertNotEqual(root, pathlib.Path(temp))
            self.assertTrue(root.name.startswith("run-"))


class SessionCleanupTests(unittest.TestCase):
    def test_close_removes_workroot(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = pathlib.Path(temp) / "run"
            root.mkdir()
            session = windows_smoke.Session(pathlib.Path("missing.exe"), root,
                                            keep=False)
            session.close()
            self.assertFalse(root.exists())

    def test_close_keeps_workroot_when_report_is_inside(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = pathlib.Path(temp) / "run"
            root.mkdir()
            report_path = root / "evidence.json"
            report_path.write_text("{}", encoding="utf-8")
            session = windows_smoke.Session(pathlib.Path("missing.exe"), root,
                                            keep=False)
            session.close(preserve=report_path)
            self.assertTrue(report_path.exists())


class Win32GuardTests(unittest.TestCase):
    def test_win32_backend_refuses_on_non_windows(self) -> None:
        if win32.IS_WINDOWS:
            self.skipTest("Windows 上后端可实例化")
        with self.assertRaises(win32.Win32Error):
            win32.Win32()

    def test_bgra_content_probe(self) -> None:
        self.assertFalse(win32._bgra_has_content(None))
        self.assertFalse(win32._bgra_has_content(bytes(4096)))
        colored = bytearray(4096)
        for index in range(0, len(colored), 4):
            colored[index:index + 4] = bytes([0, 0, 200, 0])
        self.assertTrue(win32._bgra_has_content(bytes(colored)))


if __name__ == "__main__":
    unittest.main()
