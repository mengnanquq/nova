#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""证据白名单与落盘守卫。

报告只允许出现：**计数、颜色、尺寸、位置、版本 / sha256、布尔判定、相对文件名
与命中标签**。以下内容一律不允许进入报告：

- 密码 / 令牌 / `api_key=` / `Token="` / `Bearer `；
- 服务器 URL、端口、用户名（夹具的固定 `smoke-user` 也不写）；
- 临时目录 / 用户目录 / 绝对路径；
- 窗口截图（根本不落盘）。

`write_report` 在写盘前做最后一次字符串扫描；命中就**不写**并抛
`ReportNotSafe`，让上层以证据失败退出。
"""

from __future__ import annotations

import json
import pathlib

from isolation import forbidden_report_tokens

REPORT_SCHEMA = "nova-windows-smoke/run/1"

TOP_KEYS = {"schema", "verdict", "run", "fixture", "samples", "expect"}
RUN_KEYS = {"binary", "platform", "isolation", "window", "fixture_probe",
            "leaks", "elapsed_s", "failure"}
SAMPLE_KEYS = {"t_offset_ms", "position_ms", "phase", "phase_usable",
               "window", "video", "capture", "foreground_owned",
               "nonblack_ratio", "mean_luma", "variance", "unique_colors",
               "colors", "classified", "capture_ok"}
EXPECT_KEYS = {"video", "phase_ms", "palette", "duration_ms", "clip_bytes",
               "clip_sha256", "item_id", "library_id"}
VERDICT_KEYS = {"schema", "passed", "checks", "reasons", "summary"}

ALLOWED_BINARY = {"version", "sha256"}
ALLOWED_PLATFORM = {"system", "session_id_nonzero", "interactive_desktop",
                    "opengl_dll", "capture_method", "desktop_capture_used",
                    "foreground_verified"}
ALLOWED_ISOLATION = {"data_dir_within_workroot", "credentials", "env_scrubbed",
                     "debug_socket_used", "base_url_loopback",
                     "home_within_workroot", "temp_within_workroot",
                     "inherited_nova_env"}
ALLOWED_WINDOW = {"pid_owned", "hwnd_is_desktop", "foreground_owned",
                  "focus_owned", "capture_failures", "client"}
ALLOWED_PROBE = {"rejected_unauthenticated"}
ALLOWED_LEAKS = {"files", "scanned_files", "skipped_files", "hits",
                 "artifacts_removed"}


class ReportNotSafe(ValueError):
    """证据里出现了不该落盘的内容。"""


def _assert_subset(actual: dict, allowed: set[str], label: str) -> None:
    extra = sorted(set(actual) - allowed)
    if extra:
        raise ReportNotSafe(f"{label} 含白名单外字段：{extra}")


def validate_shape(report: dict) -> None:
    if not isinstance(report, dict):
        raise ReportNotSafe("报告不是对象")
    _assert_subset(report, TOP_KEYS, "report")
    if report.get("schema") != REPORT_SCHEMA:
        raise ReportNotSafe("报告 schema 不对")
    run = report.get("run") or {}
    _assert_subset(run, RUN_KEYS, "run")
    _assert_subset(run.get("binary") or {}, ALLOWED_BINARY, "run.binary")
    _assert_subset(run.get("platform") or {}, ALLOWED_PLATFORM, "run.platform")
    _assert_subset(run.get("isolation") or {}, ALLOWED_ISOLATION, "run.isolation")
    _assert_subset(run.get("window") or {}, ALLOWED_WINDOW, "run.window")
    _assert_subset(run.get("fixture_probe") or {}, ALLOWED_PROBE, "run.fixture_probe")
    _assert_subset(run.get("leaks") or {}, ALLOWED_LEAKS, "run.leaks")
    _assert_subset(report.get("verdict") or {}, VERDICT_KEYS, "verdict")
    _assert_subset(report.get("expect") or {}, EXPECT_KEYS, "expect")
    for index, sample in enumerate(report.get("samples") or []):
        _assert_subset(sample, SAMPLE_KEYS, f"samples[{index}]")
        for name, entry in (sample.get("classified") or {}).items():
            _assert_subset(entry, {"name", "best", "second", "ok"},
                           f"samples[{index}].classified.{name}")


def write_report(path: pathlib.Path, report: dict,
                 secrets_: list[str], workroot: pathlib.Path | None = None) -> dict:
    validate_shape(report)
    serialized = json.dumps(report, ensure_ascii=False, indent=2) + "\n"
    hits = forbidden_report_tokens(serialized, secrets_, workroot)
    if hits:
        raise ReportNotSafe("证据里出现禁止内容：" + ", ".join(hits))
    path = pathlib.Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(serialized, encoding="utf-8")
    return {"bytes": len(serialized.encode("utf-8")), "hits": []}


def report_has_forbidden(report: dict, secrets_: list[str],
                         workroot: pathlib.Path | None = None) -> list[str]:
    serialized = json.dumps(report, ensure_ascii=False)
    return forbidden_report_tokens(serialized, secrets_, workroot)
