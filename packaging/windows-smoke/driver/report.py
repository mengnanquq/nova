#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""证据白名单与 fail-closed 导出。

报告先按**显式白名单**重建，再对序列化文本自检；只要出现内存里的密码 / 令牌
原值，或 `api_key=…` / `Token="…"` / `Bearer …` / `password=…` 形态，就抛
`SensitiveReport`：**不写文件、不打印原文**，只输出类别标签。
"""

from __future__ import annotations

import json
import pathlib
import re

from isolation import LEAK_MARKERS

REPORT_SCHEMA = "nova-windows-smoke/run/1"

PUBLIC_KEYS = ("schema", "verdict", "run", "fixture", "samples", "expect")
TOP_KEYS = set(PUBLIC_KEYS)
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
                    "foreground_verified", "input_method"}
ALLOWED_ISOLATION = {"data_dir_within_workroot", "credentials", "env_scrubbed",
                     "debug_socket_used", "base_url_loopback",
                     "home_within_workroot", "temp_within_workroot",
                     "inherited_nova_env"}
ALLOWED_WINDOW = {"pid_owned", "hwnd_is_desktop", "foreground_owned",
                  "focus_owned", "capture_failures", "client"}
ALLOWED_PROBE = {"rejected_unauthenticated"}
ALLOWED_LEAKS = {"files", "scanned_files", "unreadable", "complete", "hits",
                 "artifacts_removed"}
ALLOWED_FAILURE = {"stage", "reason", "diagnostics"}
# 登录诊断只允许这几个字段：计数、布尔、长度差、首个不一致下标。
# **没有**密码 / 用户名原文，也**没有**字符类别序列（那等于把字符集结构写进
# 公开报告）。
ALLOWED_DIAGNOSTICS = {"attempts", "successes", "failures", "user_match",
                       "pw_length_match", "pw_length_delta",
                       "pw_first_mismatch"}

# 只对「带真实值」的凭据形态检查；不会把 `marker:api_key=` 标签当泄漏。
_EXPORT_PATTERNS = (
    re.compile(r"api_key=[^&\s'\"]+", re.IGNORECASE),
    re.compile(r'Token="[A-Za-z0-9._~+/=-]{8,}"'),
    re.compile(r"Bearer\s+[A-Za-z0-9._~+/=-]+"),
    re.compile(r"password=[^&\s'\"]+", re.IGNORECASE),
    re.compile(r"https?://", re.IGNORECASE),
    re.compile(r"\\\\Users\\\\|\\Users\\"),
)


class ReportNotSafe(ValueError):
    """证据里出现了不该落盘 / 不该打印的内容。"""


class SensitiveReport(ReportNotSafe):
    """报告 / 控制台仍有凭据：fail closed。"""


def public_report(report: dict) -> dict:
    """只保留显式白名单字段；白名单外字段直接丢弃。"""
    return {key: report[key] for key in PUBLIC_KEYS if key in report}


def export_hits(text: str, secrets_: list[tuple[str, str]]) -> list[str]:
    labels: list[str] = []
    for label, value in secrets_:
        if value and value in text:
            labels.append(label)
    for pattern in _EXPORT_PATTERNS:
        if pattern.search(text):
            labels.append("credential-shaped")
    # 标记本身（例如报告里的 hit 标签）不是凭据；只在它带着值时才阻断。
    # 这里复用 LEAK_MARKERS 只做显式提醒，不把纯标签当失败。
    _ = LEAK_MARKERS
    return sorted(set(labels))


def assert_exportable(text: str, secrets_: list[tuple[str, str]]) -> None:
    labels = export_hits(text, secrets_)
    if labels:
        raise SensitiveReport(
            "导出被拒绝：报告 / 输出含敏感值（" + ", ".join(labels)
            + "）；未写入任何文件，也不打印原文。")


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
    failure = run.get("failure")
    if failure is not None:
        _assert_subset(failure, ALLOWED_FAILURE, "run.failure")
        _assert_subset(failure.get("diagnostics") or {}, ALLOWED_DIAGNOSTICS,
                       "run.failure.diagnostics")
    _assert_subset(report.get("verdict") or {}, VERDICT_KEYS, "verdict")
    _assert_subset(report.get("expect") or {}, EXPECT_KEYS, "expect")
    for index, sample in enumerate(report.get("samples") or []):
        _assert_subset(sample, SAMPLE_KEYS, f"samples[{index}]")
        for name, entry in (sample.get("classified") or {}).items():
            _assert_subset(entry, {"name", "best", "second", "ok"},
                           f"samples[{index}].classified.{name}")


def serialize(report: dict, secrets_: list[tuple[str, str]]) -> str:
    """白名单重建 + 序列化 + 自检；返回可直接写盘的文本。"""
    public = public_report(report)
    validate_shape(public)
    text = json.dumps(public, ensure_ascii=False, indent=2) + "\n"
    assert_exportable(text, secrets_)
    return text


def write_report(path: pathlib.Path, report: dict,
                 secrets_: list[tuple[str, str]]) -> dict:
    """只写白名单 JSON；任何自检失败都在打开文件之前抛出。"""
    text = serialize(report, secrets_)
    path = pathlib.Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")
    return {"bytes": len(text.encode("utf-8")), "hits": []}
