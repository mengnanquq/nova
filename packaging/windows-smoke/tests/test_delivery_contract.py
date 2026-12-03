"""钉住「输入只定向投递」与「证据只来自产品画面」的静态契约。

这些用例不建窗口、不联网：它们读 driver 源码与 win32 常量，防止以后有人为了
图方便把全局 `SendInput` / 剪贴板 / 全桌面截图加回来。
"""

from __future__ import annotations

import ast
import pathlib
import unittest

import win32
import windows_smoke

DRIVER = pathlib.Path(__file__).resolve().parent.parent / "driver"
FORBIDDEN_CALLS = ("user32.SendInput", "user32.keybd_event",
                   "user32.mouse_event", "user32.SetCursorPos",
                   "GetDC(None)", "GetDC(0)", "GetDC(NULL)",
                   "GetClipboardData(", "SetClipboardData(",
                   "OpenClipboard(", "SendMessageW", "SendMessageA",
                   "SendMessageCallback", "SendNotifyMessage",
                   "PostThreadMessageW", "GetKeyboardState", "SetKeyboardState")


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

def win32_tree() -> ast.Module:
    return ast.parse((DRIVER / "win32.py").read_text(encoding="utf-8"),
                     filename="win32.py")


def function_node(tree: ast.Module, name: str) -> ast.AST:
    for node in ast.walk(tree):
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) \
                and node.name == name:
            return node
    raise AssertionError(f"win32.py 里没有函数 {name}")


def code_names(node: ast.AST) -> set[str]:
    """函数体里（去掉 docstring）被引用的 `xxx.NAME` / `NAME` 标识符。"""
    names: set[str] = set()
    for child in ast.walk(node):
        if isinstance(child, ast.Attribute):
            names.add(child.attr)
        elif isinstance(child, ast.Name):
            names.add(child.id)
    # docstring 里的赤裸字符串不算引用（ast 也不会把它当 Name），
    # 但形如 `WM_CHAR` 的字符串常量要单独排除：
    for child in ast.walk(node):
        if isinstance(child, ast.Constant) and isinstance(child.value, str):
            names.discard(child.value)
    return names


class TextInjectionTests(unittest.TestCase):
    def test_password_is_sent_as_targeted_vk_packet_keydown(self) -> None:
        tree = win32_tree()
        names = code_names(function_node(tree, "post_text"))
        # 文字：一条 WM_KEYDOWN(VK_PACKET)；字符消息交给目标自己的
        # TranslateMessage，驱动不再自己投 WM_CHAR / WM_KEYUP。
        self.assertIn("build_text_messages", names)
        self.assertIn("_flush", names)
        self.assertNotIn("WM_CHAR", names)
        self.assertNotIn("WM_KEYUP", names)
        self.assertNotIn("VkKeyScanW", names)
        smoke = (DRIVER / "windows_smoke.py").read_text(encoding="utf-8")
        login = smoke.split("def login(")[1].split("def search_item")[0]
        self.assertIn("post_text", login)
        self.assertIn("password", login)
        self.assertNotIn("environ", login)

    def test_text_message_builder_never_emits_char_or_keyup(self) -> None:
        names = code_names(function_node(win32_tree(), "build_text_messages"))
        self.assertIn("VK_PACKET", names)
        self.assertNotIn("WM_CHAR", names)
        self.assertNotIn("WM_KEYUP", names)

    def test_the_only_sent_message_is_a_targeted_wm_null_barrier(self) -> None:
        """`SendMessageTimeoutW` 只允许出现在 `_flush`，且只能发 `WM_NULL`。

        同步屏障的价值只在于“等目标窗口把队列处理完”，它不带任何输入语义；
        目标仍然是被测 HWND，不是前台窗口，也不是全局输入队列。
        """
        tree = win32_tree()
        calls = [node for node in ast.walk(tree)
                 if isinstance(node, ast.Call)
                 and isinstance(node.func, ast.Attribute)
                 and node.func.attr == "SendMessageTimeoutW"]
        self.assertEqual(len(calls), 1, "SendMessageTimeoutW 只允许有一处调用")
        flush = function_node(tree, "_flush")
        self.assertIn(calls[0], list(ast.walk(flush)))
        # 参数里必须是 WM_NULL（无副作用的同步屏障）。
        keywords = {keyword.arg for keyword in calls[0].keywords}
        self.assertNotIn("message", keywords)
        message_args = [arg for arg in calls[0].args
                        if getattr(arg, "attr", getattr(arg, "id", None))
                        == "WM_NULL"]
        self.assertTrue(message_args, "屏障消息必须显式是 WM_NULL")
        for name, source in driver_sources().items():
            if name == "win32.py":
                continue
            self.assertNotIn("SendMessageTimeoutW", source, name)

    def test_run_smoke_waits_for_login_and_records_the_diagnosis(self) -> None:
        """登录失败路径必须走 `await_login` 并把形状诊断带进报告。"""
        tree = ast.parse((DRIVER / "windows_smoke.py").read_text(encoding="utf-8"),
                         filename="windows_smoke.py")
        names = code_names(function_node(tree, "run_smoke"))
        self.assertIn("await_login", names)
        self.assertIn("failure_progress", names)
        node = function_node(tree, "run_smoke")
        calls = [item for item in ast.walk(node)
                 if isinstance(item, ast.Call)
                 and isinstance(item.func, ast.Name)
                 and item.func.id == "await_login"]
        self.assertEqual(len(calls), 1, "run_smoke 必须用 await_login 等登录")
        source = (DRIVER / "windows_smoke.py").read_text(encoding="utf-8")
        # 回归：以前是 `wait_for(... 60, "界面登录")`，401 之后会白等一分钟。
        self.assertNotIn('60, "界面登录"', source)

    def test_failure_report_carries_the_diagnostic(self) -> None:
        tree = ast.parse((DRIVER / "windows_smoke.py").read_text(encoding="utf-8"),
                         filename="windows_smoke.py")
        node = function_node(tree, "_finalize")
        calls = [item for item in ast.walk(node)
                 if isinstance(item, ast.Call)
                 and isinstance(item.func, ast.Name)
                 and item.func.id == "login_diagnostic"]
        self.assertEqual(len(calls), 1, "_finalize 必须过一遍诊断白名单")
        # 必须喂“原始进度”（里面才有夹具那份形状诊断），不能喂已拍平的字典，
        # 否则 user_match / 长度差会静默变成 None。
        self.assertEqual([arg.id for arg in calls[0].args
                          if isinstance(arg, ast.Name)], ["failure_progress"])

    def test_password_alphabet_needs_no_shift(self) -> None:
        """临时密码只用小写字母 + 数字：从源头去掉 Shift / 布局歧义。"""
        self.assertEqual(set(windows_smoke.PASSWORD_ALPHABET),
                         set("abcdefghijklmnopqrstuvwxyz0123456789"))
        source = (DRIVER / "windows_smoke.py").read_text(encoding="utf-8")
        self.assertIn("PASSWORD_ALPHABET", source)
        # 回归：以前用 token_urlsafe（字母表含 `-` 与 `_`，需要 Shift / 键位反查）。
        self.assertNotIn("secrets.token_urlsafe", source)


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
