from __future__ import annotations

import contextlib
import io
import json
import pathlib
import tempfile
import unittest
from unittest import mock

import win32
import windows_smoke


class CapabilityTests(unittest.TestCase):
    def test_non_windows_is_blocked_not_green(self) -> None:
        # 这是平台边界用例，不是「当前 runner 恰好是什么系统」的探测器：
        # GitHub 的 Windows runner 确实可能有交互桌面，capability 应该返回 0。
        # 所以显式把平台桩成非 Windows，保证任何宿主上都在测同一条路径。
        with mock.patch.object(win32, "IS_WINDOWS", False), \
                mock.patch.object(windows_smoke.platform_mod, "system",
                                  return_value="Linux"):
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                code = windows_smoke.main(["capability"])
        self.assertEqual(code, windows_smoke.EXIT_BLOCKED)
        info = json.loads(output.getvalue())
        self.assertFalse(info["supported"])
        self.assertTrue(info["reasons"])
        self.assertIn("不是 Windows", " ".join(info["reasons"]))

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
            with mock.patch.object(win32, "IS_WINDOWS", False):
                with contextlib.redirect_stderr(stderr):
                    code = windows_smoke.main(
                        ["run", "--binary", str(missing)])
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

    def test_empty_work_dir_gets_a_private_child_dir(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = windows_smoke.make_workroot(temp)
            self.assertTrue(root.is_dir())
            self.assertNotEqual(root, pathlib.Path(temp))
            self.assertTrue(root.name.startswith("nova-windows-smoke-"))


class SessionCleanupTests(unittest.TestCase):
    def test_close_removes_only_private_workroot(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            parent = pathlib.Path(temp)
            root = parent / "run"
            root.mkdir()
            (root / "app.log").write_text("x", encoding="utf-8")
            session = windows_smoke.Session(pathlib.Path("missing.exe"), root)
            session.close()
            self.assertFalse(root.exists())
            self.assertTrue(parent.exists())

    def test_work_dir_keeps_parent_and_removes_child(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            # Windows 的 TemporaryDirectory() 可能返回 8.3 短路径
            # （RUNNER~1），而 make_workroot 会 resolve 成规范路径；比较前
            # 必须用同一口径。真正的语义是「子目录在 --work-dir 下、只删子目录」。
            parent = pathlib.Path(temp).resolve()
            root = windows_smoke.make_workroot(temp)
            self.assertEqual(root.parent, parent)
            self.assertTrue(root.is_relative_to(parent))
            self.assertNotEqual(root, parent)
            session = windows_smoke.Session(pathlib.Path("missing.exe"), root)
            session.close()
            self.assertTrue(parent.exists())
            self.assertFalse(root.exists())

    def test_keep_is_not_an_option(self) -> None:
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            code = windows_smoke.main(["run", "--binary", "x", "--keep"])
        self.assertEqual(code, windows_smoke.EXIT_SETUP)
        self.assertIn("--keep", stderr.getvalue())

    def test_bad_arguments_use_setup_exit_code(self) -> None:
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(windows_smoke.main([]),
                             windows_smoke.EXIT_SETUP)
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(windows_smoke.main(["--help"]),
                             windows_smoke.EXIT_PASS)


if __name__ == "__main__":
    unittest.main()
