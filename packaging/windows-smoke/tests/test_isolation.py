from __future__ import annotations

import builtins
import pathlib
import tempfile
import unittest
from unittest import mock

import isolation


class EnvironmentTests(unittest.TestCase):
    def test_scrubs_nova_proxy_and_secret_like_variables(self) -> None:
        base = {
            "PATH": "C:\\Windows",
            "NOVA_CREDENTIALS": "keyring",
            "NOVA_DATA_DIR": "C:\\real",
            "HTTP_PROXY": "http://proxy.invalid",
            "GITHUB_TOKEN": "secret-token",
            "MY_PASSWORD": "hunter2",
            "USERPROFILE": "C:\\Users\\alice",
            "LOCALAPPDATA": "C:\\Users\\alice\\AppData\\Local",
        }
        scrubbed = isolation.scrubbed_environment(base)
        self.assertNotIn("NOVA_CREDENTIALS", scrubbed)
        self.assertNotIn("NOVA_DATA_DIR", scrubbed)
        self.assertNotIn("HTTP_PROXY", scrubbed)
        self.assertNotIn("GITHUB_TOKEN", scrubbed)
        self.assertNotIn("MY_PASSWORD", scrubbed)
        self.assertEqual(scrubbed["PATH"], "C:\\Windows")

    def test_build_env_points_everything_into_workroot(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = pathlib.Path(temp)
            env = isolation.build_env(root, {"PATH": "x", "NOVA_TOKEN_X": "bad",
                                             "HTTPS_PROXY": "bad"})
            for name in ("HOME", "USERPROFILE", "LOCALAPPDATA", "APPDATA",
                         "TEMP", "TMP", "NOVA_DATA_DIR"):
                self.assertTrue(isolation.path_inside(env[name], root), name)
            self.assertEqual(env["NOVA_CREDENTIALS"], "memory")
            self.assertNotIn("NOVA_TOKEN_X", env)
            self.assertNotIn("HTTPS_PROXY", env)
            self.assertNotIn("bad", env.values())

    def test_loopback_only(self) -> None:
        self.assertTrue(isolation.loopback_url("http://127.0.0.1:1234"))
        self.assertTrue(isolation.loopback_url("http://[::1]:1234"))
        self.assertFalse(isolation.loopback_url("http://192.168.1.2:1234"))
        self.assertFalse(isolation.loopback_url("https://example.com"))


class MaskTests(unittest.TestCase):
    def test_masks_secret_values_paths_and_url_tokens(self) -> None:
        text = ("password=abc api_key=xyz Token=\"tok\" Bearer abc.def "
                "C:\\work\\run\\app.log http://127.0.0.1:1/")
        masked = isolation.mask(text, pathlib.Path("C:/work/run"), ["abc"])
        self.assertNotIn("abc", masked)
        self.assertNotIn("xyz", masked)
        self.assertNotIn("tok", masked)
        self.assertNotIn("abc.def", masked)
        self.assertNotIn("C:/work/run", masked)
        self.assertIn("<redacted>", masked)


class LeakScanTests(unittest.TestCase):
    def test_scan_reports_only_relative_file_and_label(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = pathlib.Path(temp)
            (root / "app.log").write_text("hello password=secret\n",
                                          encoding="utf-8")
            (root / "nested").mkdir()
            (root / "nested" / "nova.db").write_bytes(b"token-value")
            result = isolation.scan_tree(
                root, [("fixture_password", "secret"),
                       ("fixture_token", "token-value")])
            self.assertEqual(result["scanned_files"], 2)
            self.assertIn("app.log:fixture_password", result["hits"])
            self.assertIn("nested/nova.db:fixture_token", result["hits"])
            self.assertIn("app.log:marker:password=", result["hits"])
            serialized = " ".join(result["hits"] + result["files"])
            self.assertNotIn("secret", serialized)
            self.assertNotIn(str(root), serialized)

    def test_scrub_deletes_whole_tree_on_hit(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = pathlib.Path(temp) / "run"
            root.mkdir()
            (root / "app.log").write_text("password=secret\n", encoding="utf-8")
            result = isolation.scrub_artifacts(root, [("fixture_password", "secret")])
            self.assertTrue(result["hits"])
            self.assertFalse(root.exists())
            self.assertEqual(result["artifacts_removed"], ["<workroot>"])

    def test_clean_tree_is_kept(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = pathlib.Path(temp) / "run"
            root.mkdir()
            (root / "app.log").write_text("normal log\n", encoding="utf-8")
            result = isolation.scrub_artifacts(root, [("fixture_password", "secret")])
            self.assertFalse(result["hits"])
            self.assertTrue((root / "app.log").exists())

    def test_large_file_is_scanned_across_chunks(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = pathlib.Path(temp)
            payload = b"a" * (isolation.SCAN_CHUNK + 512) + b"needle"
            (root / "big.bin").write_bytes(payload)
            result = isolation.scan_tree(root, [("fixture_token", "needle")])
            self.assertEqual(result["scanned_files"], 1)
            self.assertEqual(result["unreadable"], [])
            self.assertIn("big.bin:fixture_token", result["hits"])

    def test_unreadable_file_is_incomplete(self) -> None:
        # chmod(0) 在 Windows 上不会让文件不可读（ACL 与 POSIX mode 不同），
        # 不能拿它当跨平台夹具。这里在 open 上注入一次 PermissionError，
        # 测的仍然是「有文件扫描失败 => unreadable 非空 => 不能判无泄漏」。
        with tempfile.TemporaryDirectory() as temp:
            root = pathlib.Path(temp)
            (root / "ok.log").write_text("normal log\n", encoding="utf-8")
            locked = root / "locked.bin"
            locked.write_bytes(b"x")
            real_open = builtins.open

            def deny_locked(file, *args, **kwargs):
                if pathlib.Path(file) == locked:
                    raise PermissionError("simulated ACL denial")
                return real_open(file, *args, **kwargs)

            with mock.patch("builtins.open", side_effect=deny_locked):
                result = isolation.scan_tree(root, [])
            # 不可读的文件不能留在 files 里（否则会按「已扫描」计数）。
            self.assertEqual(result["unreadable"], ["locked.bin"])
            self.assertEqual(result["files"], ["ok.log"])
            self.assertEqual(result["scanned_files"], 1)
            leaks = dict(result)
            leaks["complete"] = not leaks["unreadable"]
            self.assertFalse(leaks["complete"])


class ReportTokenTests(unittest.TestCase):
    def test_forbidden_tokens(self) -> None:
        text = '{"url":"http://127.0.0.1:1","path":"C:\\\\Users\\\\a","x":"abc"}'
        hits = isolation.forbidden_report_tokens(
            text, ["abc"], pathlib.Path("C:/Users/a"))
        self.assertIn("secret[0]", hits)
        self.assertIn("pattern:http://", hits)


if __name__ == "__main__":
    unittest.main()
