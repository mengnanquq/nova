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
    def test_text_is_posted_as_a_keydown_char_keyup_group(self) -> None:
        tree = win32_tree()
        names = code_names(function_node(tree, "build_text_key_sequence"))
        # 真机（run 47056576819）否定了“只投 keydown 让目标 TranslateMessage
        # 翻译 VK_PACKET”；文字必须由我们投的 WM_CHAR 提供。
        self.assertIn("WM_CHAR", names)
        # `build_key_press_sequence` 负责 WM_KEYDOWN + WM_KEYUP 这一对。
        self.assertIn("build_key_press_sequence", names)
        sequence = win32.build_text_key_sequence(0x41, 0x1E, False, "a")
        self.assertEqual([message for message, _, _ in sequence],
                         [win32.WM_KEYDOWN, win32.WM_CHAR, win32.WM_KEYUP])

    def test_post_text_builds_the_group_and_posts_it_atomically(self) -> None:
        tree = win32_tree()
        names = code_names(function_node(tree, "post_text"))
        self.assertIn("build_text_key_sequence", names)
        self.assertIn("post_atomic", names)
        self.assertIn("_char_key", names)
        self.assertIn("_flush", names)
        smoke = (DRIVER / "windows_smoke.py").read_text(encoding="utf-8")
        login = smoke.split("def login(")[1].split("def search_item")[0]
        self.assertIn("post_text", login)
        self.assertIn("password", login)
        self.assertNotIn("environ", login)

    def test_navigation_keys_are_atomic_too(self) -> None:
        names = code_names(function_node(win32_tree(), "post_key"))
        self.assertIn("post_atomic", names)
        self.assertIn("build_key_press_sequence", names)

    def test_nothing_posts_raw_messages_outside_post_atomic(self) -> None:
        """除 `post_atomic` 之外，投递路径不能绕过挂起直接裸投。

        `_focus_messages` / `_flush` 是焦点提示与同步屏障，不投按键消息。
        """
        tree = win32_tree()
        allowed = {"post_atomic", "_focus_messages", "_post", "_flush"}
        for node in ast.walk(tree):
            if not isinstance(node, ast.Call):
                continue
            func = node.func
            name = getattr(func, "attr", getattr(func, "id", None))
            if name != "PostMessageW":
                continue
            # 只有 `_post` 直接调 win32；其余都要经过 `post_atomic`。
            holders = [item.name for item in ast.walk(tree)
                       if isinstance(item, ast.FunctionDef)
                       and node in list(ast.walk(item))]
            self.assertIn("_post", holders)
            self.assertTrue(set(holders) <= allowed, holders)

    def test_atomic_post_suspends_before_posting_and_resumes_in_finally(self) -> None:
        node = function_node(win32_tree(), "post_atomic")
        body = ast.unparse(node)
        self.assertIn("window_thread_id", body)
        self.assertIn("_open_thread", body)
        self.assertIn("_suspend", body)
        self.assertIn("_post", body)
        self.assertIn("_resume", body)
        # 顺序：挂起 → 投递 → 恢复；恢复必须在 finally 里。
        self.assertLess(body.index("self._suspend("), body.index("self._post("))
        self.assertLess(body.index("self._post("), body.index("self._resume("))
        finallys = [item for item in ast.walk(node) if isinstance(item, ast.Try)]
        self.assertTrue(finallys, "post_atomic 必须用 try/finally 成对恢复")
        self.assertTrue(any(item.finalbody for item in finallys),
                        "恢复线程必须写在 finally 里")
        resumes_in_finally = [
            item for item in finallys for stmt in item.finalbody
            for item2 in ast.walk(stmt)
            if isinstance(item2, ast.Call)
            and getattr(item2.func, "attr", "") == "_resume"]
        self.assertTrue(resumes_in_finally, "finally 里必须调 _resume")

    def test_suspend_failure_never_falls_back_to_unprotected_posting(self) -> None:
        node = function_node(win32_tree(), "post_atomic")
        body = ast.unparse(node)
        # 不允许吞掉挂起失败继续投递（没有 except 分支、也没有 if 兜底）。
        self.assertNotIn("except", body)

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
