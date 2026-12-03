#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""隔离与脱敏的单测（不需要窗口 / 二进制）。

钉住三件事：

1. 子进程环境里的所有可变状态都在临时目录、令牌只在内存（`NOVA_CREDENTIALS=memory`），
   且调用者的 `NOVA_*` / 代理 / 密钥变量不会被继承；
2. 输出与证据文件里的临时路径、密码、令牌会被脱敏；泄漏扫描能同时抓到
   「原值出现」和「api_key= / Bearer 之类的标记」；
3. 能力探测在缺 Wayland / 只有 X11 / 缺调试通道时返回 **blocked**（退出码 2），
   不返回“通过”，也不建议 X11；
4. 临时目录正常 / 异常都清理；导出前的白名单自检发现原值就拒绝写 / 打印
   （fail closed），错误路径的消息也经过脱敏。
"""

from __future__ import annotations

import json
import os
import pathlib
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "driver"))

import nova_smoke  # noqa: E402


MUTABLE_ENV_NAMES = ("HOME", "USERPROFILE", "XDG_DATA_HOME", "XDG_CONFIG_HOME",
                     "XDG_CACHE_HOME", "XDG_STATE_HOME", "TMPDIR", "TEMP",
                     "TMP", "NOVA_DATA_DIR")


class EnvCase(unittest.TestCase):
    def test_isolated_env_keeps_every_mutable_path_in_the_work_root(self) -> None:
        with tempfile.TemporaryDirectory(prefix="nova-smoke-env-") as tmp:
            workroot = pathlib.Path(tmp)
            env = nova_smoke.isolated_env(workroot)
        for name in MUTABLE_ENV_NAMES:
            self.assertIn(name, env)
            # 两侧都 resolve：macOS 的 TMPDIR 是 /var/folders/…（/var 指向 /private/var），
            # 只 resolve 一侧时同一个目录会被判成「不在临时目录里」（CI run 47028072885）。
            self.assertTrue(
                pathlib.Path(env[name]).resolve().is_relative_to(workroot.resolve()),
                f"{name} 不在临时目录里：{env[name]}")
        self.assertEqual(env["NOVA_CREDENTIALS"], "memory")
        self.assertEqual(env["NO_PROXY"], "127.0.0.1,localhost,::1")
        self.assertEqual(env["no_proxy"], "127.0.0.1,localhost,::1")
        self.assertNotIn("DBUS_SESSION_BUS_ADDRESS", env)

    def test_work_root_reached_through_a_symlink_is_canonicalised(self) -> None:
        """临时根走过符号链接（macOS 的 /var → /private/var）时，env 里的路径必须是
        规范路径，否则「在临时目录里」取决于比较双方有没有 resolve。"""
        with tempfile.TemporaryDirectory(prefix="nova-smoke-link-") as tmp:
            base = pathlib.Path(tmp).resolve()
            real = base / "real"
            real.mkdir()
            alias = base / "var"
            alias.symlink_to(real, target_is_directory=True)
            linked_root = alias / "work"  # 调用方拿到的是符号链接那一侧的路径
            linked_root.mkdir()
            canonical = linked_root.resolve()
            env = nova_smoke.isolated_env(linked_root)
            saved = tempfile.tempdir
            tempfile.tempdir = str(alias)  # 等价于 TMPDIR 指向符号链接
            try:
                made = nova_smoke.make_workroot()
            finally:
                tempfile.tempdir = saved
                import shutil
                shutil.rmtree(made, ignore_errors=True)
            for name in MUTABLE_ENV_NAMES:
                value = pathlib.Path(env[name])
                self.assertTrue(
                    value.resolve().is_relative_to(canonical),
                    f"{name} 不在临时目录里：{env[name]}")
                self.assertEqual(value, value.resolve(),
                                 f"{name} 没有规范化（仍穿过符号链接）：{env[name]}")
            self.assertEqual(made, made.resolve(),
                             f"make_workroot 返回了穿过符号链接的路径：{made}")

    def test_caller_secrets_and_product_env_are_not_inherited(self) -> None:
        injected = {
            "NOVA_TMDB_KEY": "should-not-leak",
            "NOVA_JELLYFIN_URL": "http://127.0.0.1:1/",
            "HTTP_PROXY": "http://proxy.example:3128",
            "HTTPS_PROXY": "http://proxy.example:3128",
            "NOVA_CREDENTIALS": "keyring",
            "NOVA_DATA_DIR": "/somewhere/real",
        }
        saved = {name: __import__("os").environ.get(name) for name in injected}
        try:
            __import__("os").environ.update(injected)
            with tempfile.TemporaryDirectory(prefix="nova-smoke-env-") as tmp:
                env = nova_smoke.isolated_env(pathlib.Path(tmp))
        finally:
            for name, value in saved.items():
                if value is None:
                    __import__("os").environ.pop(name, None)
                else:
                    __import__("os").environ[name] = value
        for name in ("NOVA_TMDB_KEY", "NOVA_JELLYFIN_URL",
                     "HTTP_PROXY", "HTTPS_PROXY"):
            self.assertNotIn(name, env)
        self.assertEqual(env["NOVA_CREDENTIALS"], "memory")
        self.assertNotEqual(env["NOVA_DATA_DIR"], "/somewhere/real")


class RedactionCase(unittest.TestCase):
    def test_mask_removes_work_root_and_secrets(self) -> None:
        workroot = pathlib.Path("/tmp/nova-smoke-abc")
        text = f"path=/tmp/nova-smoke-abc/app.log token=SECRET pw=PASSWORD"
        masked = nova_smoke.mask(text, workroot, ["SECRET", "PASSWORD"])
        self.assertIn("<work>", masked)
        self.assertNotIn("/tmp/nova-smoke-abc", masked)
        self.assertNotIn("SECRET", masked)
        self.assertNotIn("PASSWORD", masked)

    def test_mask_redacts_url_and_header_style_secrets(self) -> None:
        text = ('GET http://h/stream?api_key=ABC123&Static=1 '
                'Authorization: Token="XYZ" Bearer abc.def password=hunter2')
        masked = nova_smoke.mask(text, pathlib.Path("/tmp/work"), [])
        for value in ("ABC123", "XYZ", "abc.def", "hunter2"):
            self.assertNotIn(value, masked)
        self.assertIn("<redacted>", masked)

    def test_scan_leaks_reports_labels_not_values(self) -> None:
        with tempfile.TemporaryDirectory(prefix="nova-smoke-leak-") as tmp:
            root = pathlib.Path(tmp)
            clean = root / "clean.log"
            clean.write_text("all good\n", encoding="utf-8")
            dirty = root / "dirty.log"
            dirty.write_text("GET /Videos/x/stream?api_key=TOPSECRET\n",
                             encoding="utf-8")
            password_file = root / "pw.log"
            password_file.write_text("password is hunter2\n", encoding="utf-8")
            report = nova_smoke.scan_leaks(
                [clean, dirty, password_file],
                [("fixture_password", "hunter2"), ("fixture_token", "TOPSECRET")])
        self.assertEqual(report["files"], ["clean.log", "dirty.log", "pw.log"])
        hits = " ".join(report["hits"])
        self.assertIn("dirty.log:fixture_token", hits)
        self.assertIn("pw.log:fixture_password", hits)
        self.assertIn("marker:api_key=", hits)
        # 报告只给标签，不给原值。
        self.assertNotIn("TOPSECRET", hits)
        self.assertNotIn("hunter2", hits)

    def test_clean_files_produce_no_hits(self) -> None:
        with tempfile.TemporaryDirectory(prefix="nova-smoke-clean-") as tmp:
            path = pathlib.Path(tmp) / "app.log"
            path.write_text("起播正常，首帧 412ms\n", encoding="utf-8")
            report = nova_smoke.scan_leaks([path], [("fixture_password", "pw")])
        self.assertEqual(report["hits"], [])


class CapabilityCase(unittest.TestCase):
    def _env(self, **values: str | None):
        names = ("DISPLAY", "WAYLAND_DISPLAY", "XDG_RUNTIME_DIR")
        saved = {name: os.environ.pop(name, None) for name in names}
        for name, value in values.items():
            if value is not None:
                os.environ[name] = value
        return saved

    def _restore(self, saved: dict) -> None:
        for name, value in saved.items():
            if value is None:
                os.environ.pop(name, None)
            else:
                os.environ[name] = value

    def test_no_wayland_is_blocked_on_linux(self) -> None:
        if sys.platform != "linux":
            self.skipTest("只在 Linux 上验证 Wayland 判据")
        saved = self._env()
        try:
            info = nova_smoke.capability(None)
            code = nova_smoke.main(["capability"])
        finally:
            self._restore(saved)
        self.assertFalse(info["supported"])
        self.assertEqual(info["display"], "none")
        self.assertTrue(any("WAYLAND_DISPLAY" in r for r in info["reasons"]))
        self.assertEqual(code, nova_smoke.EXIT_BLOCKED)

    def test_x11_only_is_blocked_and_never_suggested(self) -> None:
        if sys.platform != "linux":
            self.skipTest("只在 Linux 上验证 Wayland 判据")
        saved = self._env(DISPLAY=":99")
        try:
            info = nova_smoke.capability(None)
        finally:
            self._restore(saved)
        self.assertFalse(info["supported"])
        self.assertEqual(info["display"], "x11")
        text = " ".join(info["reasons"])
        self.assertIn("只接受 Wayland", text)
        self.assertNotIn("xvfb", text.lower())
        self.assertNotIn("Xvfb", text)

    def test_wayland_without_socket_is_blocked(self) -> None:
        if sys.platform != "linux":
            self.skipTest("只在 Linux 上验证 Wayland 判据")
        with tempfile.TemporaryDirectory(prefix="nova-wl-") as tmp:
            saved = self._env(WAYLAND_DISPLAY="wayland-nova",
                              XDG_RUNTIME_DIR=tmp)
            try:
                info = nova_smoke.capability(None)
            finally:
                self._restore(saved)
        self.assertFalse(info["supported"])
        self.assertTrue(any("socket 不存在" in r for r in info["reasons"]))

    def test_wayland_with_socket_is_supported(self) -> None:
        if sys.platform != "linux":
            self.skipTest("只在 Linux 上验证 Wayland 判据")
        with tempfile.TemporaryDirectory(prefix="nova-wl-") as tmp:
            pathlib.Path(tmp, "wayland-nova").touch()
            saved = self._env(WAYLAND_DISPLAY="wayland-nova",
                              XDG_RUNTIME_DIR=tmp)
            try:
                info = nova_smoke.capability(None)
            finally:
                self._restore(saved)
        self.assertTrue(info["supported"], info["reasons"])
        self.assertEqual(info["display"], "wayland")

    def test_missing_binary_is_blocked_with_exit_code_2(self) -> None:
        missing = str(pathlib.Path(tempfile.gettempdir()) / "nova-no-such-binary")
        info = nova_smoke.capability(missing)
        self.assertFalse(info["supported"])
        self.assertTrue(any("不存在" in reason for reason in info["reasons"]))
        code = nova_smoke.main(["run", "--binary", missing])
        self.assertEqual(code, nova_smoke.EXIT_BLOCKED)

    def test_capability_json_has_no_paths_or_environment_values(self) -> None:
        info = nova_smoke.capability(None)
        text = json.dumps(info)
        self.assertNotIn("api_key", text)
        self.assertNotIn("/home/", text)


class SocketPathCase(unittest.TestCase):
    def test_short_socket_path_is_accepted(self) -> None:
        path = pathlib.Path("/tmp/nvs-abcd/s")
        self.assertEqual(nova_smoke.validate_socket_path(path), path)

    def test_long_socket_path_is_rejected_with_macos_hint(self) -> None:
        path = pathlib.Path("/var/folders/xx/" + "a" * 120 + "/s")
        with self.assertRaises(nova_smoke.SetupError) as caught:
            nova_smoke.validate_socket_path(path)
        message = str(caught.exception)
        self.assertIn("sun_path", message)
        self.assertLess(len(os.fsencode(str(path))), 1000)

    def test_workroot_is_short_enough_for_a_socket(self) -> None:
        root = nova_smoke.make_workroot()
        try:
            self.assertLess(len(os.fsencode(str(root / nova_smoke.SOCKET_NAME))),
                            nova_smoke.MAX_SUN_PATH)
            self.assertEqual(root.stat().st_mode & 0o777, 0o700)
        finally:
            import shutil
            shutil.rmtree(root, ignore_errors=True)


class ErrorPathCase(unittest.TestCase):
    """错误路径（产品提前退出、日志里带凭据样式）也不能把敏感值打到 stderr。"""

    def test_setup_error_tail_is_masked_and_credential_shaped_values_removed(self) -> None:
        if os.name != "posix":
            self.skipTest("用一个 POSIX shell 假二进制验证启动失败路径")
        import contextlib
        import io
        with tempfile.TemporaryDirectory(prefix="nova-err-") as tmp:
            root = pathlib.Path(tmp)
            fake = root / "nova-desktop"
            fake.write_text(
                "#!/bin/sh\n"
                "case \"$1\" in\n"
                "  --version) echo 'nova-desktop 0.1.0'; exit 0;;\n"
                "esac\n"
                "echo 'GET http://127.0.0.1:1/stream?api_key=LEAKEDVALUE'\n"
                "echo 'Authorization: Token=\"LEAKEDTOKEN\"'\n"
                "exit 7\n", encoding="utf-8")
            fake.chmod(0o755)
            wayland = root / "wl"
            wayland.mkdir()
            (wayland / "wayland-nova").touch()
            saved = {name: os.environ.get(name) for name in
                     ("WAYLAND_DISPLAY", "XDG_RUNTIME_DIR", "DISPLAY")}
            try:
                os.environ["WAYLAND_DISPLAY"] = "wayland-nova"
                os.environ["XDG_RUNTIME_DIR"] = str(wayland)
                os.environ.pop("DISPLAY", None)
                stdout, stderr = io.StringIO(), io.StringIO()
                with contextlib.redirect_stdout(stdout), \
                        contextlib.redirect_stderr(stderr):
                    code = nova_smoke.main(["run", "--binary", str(fake)])
            finally:
                for name, value in saved.items():
                    if value is None:
                        os.environ.pop(name, None)
                    else:
                        os.environ[name] = value
        output = stdout.getvalue() + stderr.getvalue()
        self.assertEqual(code, nova_smoke.EXIT_SETUP)
        self.assertNotIn("LEAKEDVALUE", output)
        self.assertNotIn("LEAKEDTOKEN", output)
        self.assertIn("<redacted>", output)


class TreeScanCase(unittest.TestCase):
    def test_nested_file_with_token_is_reported_by_relative_name(self) -> None:
        with tempfile.TemporaryDirectory(prefix="nova-tree-") as tmp:
            root = pathlib.Path(tmp)
            (root / "data").mkdir()
            (root / "data" / "nova.db").write_bytes(b"x" * 10 + b"TOKENVAL" + b"y")
            (root / "clean.log").write_text("ok\n", encoding="utf-8")
            report = nova_smoke.scan_tree(
                root, [("fixture_token", "TOKENVAL")])
        self.assertEqual(report["scanned_files"], 2)
        self.assertEqual(report["hits"], ["data/nova.db:fixture_token"])
        self.assertNotIn("TOKENVAL", json.dumps(report))
        self.assertNotIn(str(root), json.dumps(report))

    def test_large_file_is_scanned_not_skipped(self) -> None:
        with tempfile.TemporaryDirectory(prefix="nova-tree-") as tmp:
            root = pathlib.Path(tmp)
            (root / "app.log").write_text("首帧 412ms\n", encoding="utf-8")
            big = root / "big.bin"
            # 跨多个 1 MiB 分块，令牌落在第一块之后，验证重叠 / 续读没有漏。
            big.write_bytes(b"x" * (nova_smoke.SCAN_CHUNK + 10) + b"TOKENVAL")
            report = nova_smoke.scan_tree(
                root, [("fixture_token", "TOKENVAL")])
        self.assertEqual(report["hits"], ["big.bin:fixture_token"])
        self.assertEqual(report["unreadable"], [])
        self.assertNotIn("skipped_files", report)

    def test_unreadable_file_is_reported_as_incomplete(self) -> None:
        if os.geteuid() == 0:
            self.skipTest("root 无视文件权限，无法构造不可读文件")
        with tempfile.TemporaryDirectory(prefix="nova-tree-") as tmp:
            root = pathlib.Path(tmp)
            (root / "ok.log").write_text("ok\n", encoding="utf-8")
            blocked = root / "blocked.db"
            blocked.write_text("data\n", encoding="utf-8")
            blocked.chmod(0)
            try:
                report = nova_smoke.scan_tree(
                    root, [("fixture_token", "TOKENVAL")])
            finally:
                blocked.chmod(0o600)
        self.assertEqual(report["unreadable"], ["blocked.db"])
        self.assertEqual(report["hits"], [])


class ExportCase(unittest.TestCase):
    def test_public_report_only_keeps_whitelisted_keys(self) -> None:
        report = {"schema": "s", "verdict": {}, "run": {}, "fixture": {},
                  "samples": [], "expect": {}, "app_log_tail": "",
                  "report_path": "/tmp/x", "session_password": "SECRET"}
        public = nova_smoke.public_report(report)
        self.assertNotIn("report_path", public)
        self.assertNotIn("session_password", public)
        self.assertEqual(set(public), set(nova_smoke.PUBLIC_KEYS))

    def test_known_secret_value_refuses_export(self) -> None:
        with self.assertRaises(nova_smoke.SensitiveReport) as caught:
            nova_smoke.assert_exportable("token=TOKENVAL", [("fixture_token", "TOKENVAL")])
        self.assertNotIn("TOKENVAL", str(caught.exception))
        self.assertIn("fixture_token", str(caught.exception))

    def test_credential_shaped_values_refuse_export(self) -> None:
        for text in ('"api_key=ABC123"', 'Token="XYZ123456"', "Bearer abc.def",
                     "password=hunter2"):
            with self.assertRaises(nova_smoke.SensitiveReport, msg=text):
                nova_smoke.assert_exportable(text, [])

    def test_marker_labels_alone_do_not_trip_export_gate(self) -> None:
        # 泄漏报告里的标签（相对文件名 + 类别）不是凭据，不能因此拒绝导出。
        text = ('{"hits": ["app.log:marker:api_key=", "x:marker:Token=", '
                '"y:marker:password="]}')
        nova_smoke.assert_exportable(text, [])

    def test_masked_output_passes_export_gate(self) -> None:
        text = nova_smoke.mask(
            'GET /stream?api_key=ABC Authorization: Token="T" '
            'Bearer b.c password=p', pathlib.Path("/tmp/work"), [])
        self.assertNotIn("ABC", text)
        nova_smoke.assert_exportable(text, [])

    def test_session_redacts_password_token_and_workroot(self) -> None:
        with tempfile.TemporaryDirectory(prefix="nova-redact-") as tmp:
            workroot = pathlib.Path(tmp)
            session = nova_smoke.Session(pathlib.Path("/bin/true"), workroot)
            session.token_value = "tok-SECRET-123"
            try:
                text = session.redact(
                    f"pw={session.password} tok-SECRET-123 at {workroot}/app.log")
            finally:
                session.close()
            self.assertNotIn(session.password, text)
            self.assertNotIn("tok-SECRET-123", text)
            self.assertNotIn(str(workroot), text)
            self.assertIn("<work>", text)
            self.assertFalse(workroot.exists(), "close() 必须删掉临时目录")


class EndToEndNegativeCase(unittest.TestCase):
    """诱发启动失败 + --report / 旧 --keep：磁盘与输出都不得留下 sentinel。"""

    SENTINEL = "E2E-SENTINEL-9f3a"

    def _fake_binary(self, root: pathlib.Path) -> pathlib.Path:
        fake = root / "nova-desktop"
        fake.write_text(
            "#!/bin/sh\n"
            "case \"$1\" in\n"
            "  --version) echo 'nova-desktop 0.1.0'; exit 0;;\n"
            "esac\n"
            f"echo 'GET http://127.0.0.1:1/stream?api_key={self.SENTINEL}'\n"
            f"echo 'Authorization: Token=\"{self.SENTINEL}\"'\n"
            f"echo 'password={self.SENTINEL}'\n"
            "exit 7\n", encoding="utf-8")
        fake.chmod(0o755)
        return fake

    def _env(self, tmp: pathlib.Path):
        wayland = tmp / "wl"
        wayland.mkdir()
        (wayland / "wayland-nova").touch()
        tmproot = tmp / "tmproot"
        tmproot.mkdir()
        env = {"WAYLAND_DISPLAY": "wayland-nova",
               "XDG_RUNTIME_DIR": str(wayland), "TMPDIR": str(tmproot)}
        saved = {name: os.environ.get(name) for name in
                 ("WAYLAND_DISPLAY", "XDG_RUNTIME_DIR", "DISPLAY", "TMPDIR")}
        os.environ.pop("DISPLAY", None)
        os.environ.update(env)
        return saved, tmproot

    def _restore(self, saved: dict) -> None:
        for name, value in saved.items():
            if value is None:
                os.environ.pop(name, None)
            else:
                os.environ[name] = value

    def test_failure_with_report_leaves_no_sentinel_or_temp_dir(self) -> None:
        if os.name != "posix":
            self.skipTest("POSIX shell 假二进制")
        import contextlib
        import io
        with tempfile.TemporaryDirectory(prefix="nova-e2e-") as tmp:
            root = pathlib.Path(tmp)
            fake = self._fake_binary(root)
            report = root / "evidence.json"
            saved, tmproot = self._env(root)
            try:
                stdout, stderr = io.StringIO(), io.StringIO()
                with contextlib.redirect_stdout(stdout), \
                        contextlib.redirect_stderr(stderr):
                    code = nova_smoke.main(
                        ["run", "--binary", str(fake), "--report", str(report)])
            finally:
                self._restore(saved)
            output = stdout.getvalue() + stderr.getvalue()
            self.assertEqual(code, nova_smoke.EXIT_SETUP)
            self.assertFalse(report.exists(), "失败时不得写出报告")
            self.assertNotIn(self.SENTINEL, output)
            self.assertIn("<redacted>", output)
            leftovers = list(tmproot.rglob("*"))
            self.assertEqual(leftovers, [], f"临时目录没清干净：{leftovers[:3]}")
            for path in root.rglob("*"):
                if path.is_file() and path != fake:
                    self.assertNotIn(self.SENTINEL,
                                     path.read_text(errors="replace"), path.name)

    def test_keep_flag_is_gone_and_writes_nothing(self) -> None:
        if os.name != "posix":
            self.skipTest("POSIX shell 假二进制")
        with tempfile.TemporaryDirectory(prefix="nova-e2e-") as tmp:
            root = pathlib.Path(tmp)
            fake = self._fake_binary(root)
            report = root / "keep-evidence.json"
            saved, tmproot = self._env(root)
            try:
                with self.assertRaises(SystemExit) as caught:
                    nova_smoke.main(
                        ["run", "--binary", str(fake), "--keep",
                         "--report", str(report)])
            finally:
                self._restore(saved)
            self.assertNotEqual(caught.exception.code, 0)
            self.assertFalse(report.exists())
            self.assertEqual(list(tmproot.rglob("*")), [])


if __name__ == "__main__":
    unittest.main()
