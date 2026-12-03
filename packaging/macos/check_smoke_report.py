#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
"""macOS 播放证据报告的验收器：必须是**本次运行**产出、schema 正确、passed=true。

accept.sh 只有在 native-smoke 退出 0 **且本脚本也退出 0** 时才把播放证据记成绿；
任何一条不满足都算红。检查项：

  1. report 存在、非空、且 mtime 不早于本次 run 开始（防止拿上一次的旧文件顶替）；
  2. 是 JSON 对象，顶层 schema == nova-native-smoke/run/1；
  3. verdict.schema == nova-native-smoke/verdict/1、verdict.passed 严格为 true；
  4. verdict.checks 非空且每条 ok 为真；verdict.reasons 必须为空；
  5. 若 report 里带 run.isolation.debug_socket_used，则必须为 false
     （macOS 的驱动走产品本来就开放的 Unix socket 调试通道，这里只做一致性核对，
     不像 Windows 那样要求字段一定存在）。

用法：check_smoke_report.py --report <文件> --started-at <epoch 秒>
退出码：0 合格；1 不合格（原因打到 stdout，accept.sh 原样展示）。
"""
from __future__ import annotations

import argparse
import json
import os
import sys

RUN_SCHEMA = "nova-native-smoke/run/1"
VERDICT_SCHEMA = "nova-native-smoke/verdict/1"


def main() -> int:
    # Windows runner 控制台是 cp1252：中文结论一 print 就崩（run 47040090400 里
    # harness 15/15 通过后，在这里 UnicodeEncodeError 被记成“report 不合格”）。
    for stream in (sys.stdout, sys.stderr):
        reconfigure = getattr(stream, "reconfigure", None)
        if reconfigure is not None:
            reconfigure(errors="backslashreplace")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--report", required=True)
    parser.add_argument("--started-at", type=float, required=True)
    args = parser.parse_args()

    errors: list[str] = []
    try:
        stat = os.stat(args.report)
    except OSError as error:
        print(f"report 不可用：{type(error).__name__}: {error}")
        return 1
    if stat.st_size == 0:
        errors.append("report 是空文件")
    # 文件系统时间戳精度按 1 秒容忍，其余一律要求“晚于本次 run 开始”。
    if stat.st_mtime + 1.0 < args.started_at:
        errors.append(
            "report 不是本次运行产出的"
            f"（mtime {stat.st_mtime:.0f} < started-at {args.started_at:.0f}）")

    try:
        with open(args.report, encoding="utf-8") as handle:
            data = json.load(handle)
    except (OSError, ValueError) as error:
        print(f"report 不是合法 JSON：{type(error).__name__}: {error}")
        return 1
    if not isinstance(data, dict):
        print("report 顶层不是 JSON 对象")
        return 1

    if data.get("schema") != RUN_SCHEMA:
        errors.append(f"顶层 schema 是 {data.get('schema')!r}，期望 {RUN_SCHEMA!r}")

    verdict = data.get("verdict")
    if not isinstance(verdict, dict):
        errors.append("缺 verdict 对象")
    else:
        if verdict.get("schema") != VERDICT_SCHEMA:
            errors.append(
                f"verdict.schema 是 {verdict.get('schema')!r}，期望 {VERDICT_SCHEMA!r}")
        if verdict.get("passed") is not True:
            errors.append(f"verdict.passed 不是 true（实际：{verdict.get('passed')!r}）")
        checks = verdict.get("checks")
        if not isinstance(checks, list) or not checks:
            errors.append("verdict.checks 不是非空数组")
        else:
            bad = [i for i, item in enumerate(checks)
                   if not isinstance(item, dict) or not item.get("ok")]
            if bad:
                errors.append(f"verdict.checks 里有 {len(bad)} 条不通过（下标 {bad[:5]}）")
        reasons = verdict.get("reasons")
        if not isinstance(reasons, list):
            errors.append("verdict.reasons 不是数组")
        elif reasons:
            errors.append(f"verdict.passed=true 却带着 {len(reasons)} 条 reasons")

    run = data.get("run")
    if isinstance(run, dict):
        isolation = run.get("isolation")
        if isinstance(isolation, dict) and "debug_socket_used" in isolation:
            if isolation.get("debug_socket_used") is not False:
                errors.append(
                    "run.isolation.debug_socket_used 不是 false"
                    f"（实际：{isolation.get('debug_socket_used')!r}）")

    if errors:
        print("report 不合格：")
        for line in errors:
            print(f"  - {line}")
        return 1
    print(f"report 合格：schema={RUN_SCHEMA} passed=true "
          f"checks={len(verdict['checks'])}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
