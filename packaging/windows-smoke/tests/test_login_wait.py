"""登录等待与失败诊断的契约：不傻等 60s、不重试掩盖问题、不泄露密码。

夹具记录 401 之后产品不会自己再发一次，所以“失败 + 尝试数停滞”就该收尾。
这里用假的 Session / 单调时钟跑 `windows_smoke.await_login`，Linux 上可测。
"""

from __future__ import annotations

import unittest

import windows_smoke


class FakeProcess:
    def __init__(self, returncode: int | None = None) -> None:
        self.returncode = returncode

    def poll(self):
        return self.returncode


class FakeFixture:
    def __init__(self) -> None:
        self.auth = {"attempts": 0, "successes": 0, "failures": 0,
                     "diagnostic": {}}

    def summary(self) -> dict:
        return {"auth": dict(self.auth), "requests": {}}


class FakeSession:
    def __init__(self, fixture: FakeFixture) -> None:
        self.fixture = fixture
        self.app_proc = FakeProcess()
        self.app_log = None


class Clock:
    """假单调时钟：每次 `sleep` 推进时间，避免单测真的等秒级。"""

    def __init__(self) -> None:
        self.now = 0.0
        self.sleeps = 0

    def monotonic(self) -> float:
        return self.now

    def sleep(self, seconds: float) -> None:
        self.sleeps += 1
        self.now += max(float(seconds), 0.001)


def run_until_failure(session: FakeSession, clock: Clock, **kwargs):
    return windows_smoke.await_login(
        session, monotonic=clock.monotonic, sleep=clock.sleep, **kwargs)


class AwaitLoginTests(unittest.TestCase):
    def test_success_returns_progress(self) -> None:
        fixture = FakeFixture()
        fixture.auth.update({"attempts": 1, "successes": 1})
        clock = Clock()
        progress = run_until_failure(FakeSession(fixture), clock)
        self.assertEqual(progress["successes"], 1)

    def test_wrong_password_stops_right_after_the_failure(self) -> None:
        fixture = FakeFixture()
        fixture.auth.update({"attempts": 1, "failures": 1,
                             "diagnostic": {"user_match": True,
                                            "pw_length_match": False,
                                            "pw_length_delta": -1,
                                            "pw_first_mismatch": 3}})
        clock = Clock()
        with self.assertRaises(windows_smoke.StepError) as caught:
            run_until_failure(FakeSession(fixture), clock)
        # 提前收尾：远小于默认 60s 超时（只多等一个 grace）。
        self.assertLess(clock.now, 10.0)
        reasons = str(caught.exception)
        self.assertIn("401", reasons)
        self.assertIn("尝试", reasons)
        self.assertIn("长度差 -1", reasons)
        self.assertIn("下标 3", reasons)

    def test_failure_reason_never_contains_the_password(self) -> None:
        progress = {
            "attempts": 1, "successes": 0, "failures": 1,
            "diagnostic": {"user_match": False, "pw_length_match": True,
                           "pw_length_delta": 0, "pw_first_mismatch": 0},
        }
        reason = windows_smoke.login_failure_reason(progress)
        self.assertIn("用户名与期望不一致", reason)
        self.assertIn("密码长度一致", reason)
        self.assertIn("诊断只含长度差与下标", reason)

    def test_attempts_that_keep_growing_are_not_cut_short(self) -> None:
        """产品若真在自己重试，就不提前判死：等到达成或超时。"""

        clock = Clock()

        class Growing(FakeFixture):
            def summary(self) -> dict:
                # 每 5 次轮询多一次失败尝试（模拟产品重试）。
                if clock.sleeps and clock.sleeps % 5 == 0:
                    self.auth["attempts"] += 1
                    self.auth["failures"] += 1
                return super().summary()

        growing = Growing()
        with self.assertRaises(windows_smoke.StepError) as caught:
            run_until_failure(FakeSession(growing), clock, timeout=8.0,
                              grace=2.0)
        self.assertIn("401", str(caught.exception))
        self.assertIn("8s", str(caught.exception))
        self.assertGreaterEqual(growing.auth["attempts"], 2)

    def test_no_attempt_at_all_times_out(self) -> None:
        clock = Clock()
        with self.assertRaises(windows_smoke.StepError) as caught:
            run_until_failure(FakeSession(FakeFixture()), clock, timeout=6.0)
        self.assertIn("6s", str(caught.exception))

    def test_process_exit_is_reported(self) -> None:
        fixture = FakeFixture()
        session = FakeSession(fixture)
        session.app_proc = FakeProcess(returncode=9)
        with self.assertRaises(windows_smoke.StepError) as caught:
            run_until_failure(session, Clock())
        self.assertIn("exit=9", str(caught.exception))


class LoginDiagnosticsTests(unittest.TestCase):
    def test_diagnostic_whitelists_only_shapes(self) -> None:
        progress = {
            "attempts": 2, "successes": 0, "failures": 2,
            "diagnostic": {"user_match": True, "pw_length_match": False,
                           "pw_length_delta": 3, "pw_first_mismatch": 11,
                           "received_password": "should-be-dropped"},
        }
        diagnostic = windows_smoke.login_diagnostic(progress)
        self.assertEqual(set(diagnostic), {
            "attempts", "successes", "failures", "user_match",
            "pw_length_match", "pw_length_delta", "pw_first_mismatch"})
        self.assertEqual(diagnostic["pw_length_delta"], 3)
        self.assertEqual(diagnostic["pw_first_mismatch"], 11)
        self.assertNotIn("should-be-dropped", repr(diagnostic))

    def test_progress_reads_fixture_summary(self) -> None:
        progress = windows_smoke.login_progress({
            "auth": {"attempts": 3, "successes": 1, "failures": 2,
                     "diagnostic": {"user_match": True}}})
        self.assertEqual((progress["attempts"], progress["successes"],
                          progress["failures"]), (3, 1, 2))
        self.assertTrue(progress["diagnostic"]["user_match"])

    def test_missing_summary_is_zeroed(self) -> None:
        progress = windows_smoke.login_progress({})
        self.assertEqual((progress["attempts"], progress["successes"],
                          progress["failures"]), (0, 0, 0))
        self.assertEqual(windows_smoke.login_diagnostic(progress),
                         {"attempts": 0, "successes": 0, "failures": 0,
                          "user_match": None, "pw_length_match": None,
                          "pw_length_delta": None, "pw_first_mismatch": None})


if __name__ == "__main__":
    unittest.main()
