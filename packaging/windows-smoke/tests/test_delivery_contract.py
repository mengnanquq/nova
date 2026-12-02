"""钉住「输入只定向投递」与「证据只来自产品画面」的静态契约。

这些用例不建窗口、不联网：它们读 driver 源码与 win32 常量，防止以后有人为了
图方便把全局 `SendInput` / 剪贴板 / 全桌面截图加回来。
"""

from __future__ import annotations

import pathlib
import re
import unittest

import win32

DRIVER = pathlib.Path(__file__).resolve().parent.parent / "driver"
FORBIDDEN_CALLS = ("user32.SendInput", "user32.keybd_event",
                   "user32.mouse_event", "user32.SetCursorPos",
                   "GetDC(None)", "GetDC(0)", "GetDC(NULL)",
                   "GetClipboardData(", "SetClipboardData(",
                   "OpenClipboard(", "SendMessageW", "SendMessageTimeoutW")


def driver_sources() -> dict[str, str]:
    return {path.name: path.read_text(encoding="utf-8")
            for path in sorted(DRIVER.glob("*.py"))}


class NoGlobalInputTests(unittest.TestCase):
    def test_no_global_input_or_desktop_capture_calls(self) -> None:
        for name, text in driver_sources().items():
            for needle in FORBIDDEN_CALLS:
                self.assertNotIn(needle, text, f"{name} 出现了 {needle}")

    def test_input_uses_postmessage_only(self) -> None:
        text = (DRIVER / "win32.py").read_text(encoding="utf-8")
        self.assertIn("PostMessageW", text)
        self.assertNotIn("user32.SendInput", text)

    def test_password_is_sent_as_targeted_wm_char(self) -> None:
        text = (DRIVER / "win32.py").read_text(encoding="utf-8")
        body = text.split("def post_text")[1].split("def click_client")[0]
        self.assertIn("WM_CHAR", body)
        self.assertIn("VK_PACKET", body)
        smoke = (DRIVER / "windows_smoke.py").read_text(encoding="utf-8")
        login = smoke.split("def login(")[1].split("def search_item")[0]
        self.assertIn("post_text", login)
        self.assertIn("password", login)
        self.assertNotIn("environ", login)


class ScanCodeTests(unittest.TestCase):
    def test_scancodes_are_physical_keys(self) -> None:
        self.assertEqual(win32.KEY_SCANCODES[win32.VK_TAB][0], 0x0F)
        self.assertEqual(win32.KEY_SCANCODES[win32.VK_RETURN][0], 0x1C)
        self.assertEqual(win32.KEY_SCANCODES[win32.VK_SPACE][0], 0x39)
        self.assertTrue(win32.KEY_SCANCODES[win32.VK_DOWN][1])


class WorkrootContractTests(unittest.TestCase):
    def test_no_keep_flag_in_code(self) -> None:
        for name, text in driver_sources().items():
            self.assertNotIn("args.keep", text, name)
            self.assertNotIn("self.keep", text, name)
            self.assertNotIn('add_argument("--keep"', text, name)

    def test_focus_failure_is_blocked_not_evidence(self) -> None:
        text = (DRIVER / "windows_smoke.py").read_text(encoding="utf-8")
        self.assertIn("except win32.FocusBlocked as error:", text)
        after = text.split("except win32.FocusBlocked as error:", 1)[1]
        self.assertIn("raise Blocked(", after.split("except ", 1)[0])

    def test_report_must_stay_outside_workroot(self) -> None:
        text = (DRIVER / "windows_smoke.py").read_text(encoding="utf-8")
        self.assertIn("--report 不能写进临时目录", text)

    def test_session_close_always_removes_workroot(self) -> None:
        text = (DRIVER / "windows_smoke.py").read_text(encoding="utf-8")
        body = text.split("def close(self)")[1].split("class EventLog")[0]
        self.assertIn("shutil.rmtree(self.workroot", body)
        self.assertNotIn("preserve", body)


if __name__ == "__main__":
    unittest.main()
