#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""Windows 桌面验收的纯函数判定（无 I/O，单测直接红 / 绿）。

和 `packaging/native-smoke/driver/evidence.py` 的口径保持一致，但位置来源换成
**服务端进度回执 + 本地单调时钟**（Windows 没有调试通道，拿不到引擎自报的
`position_ms`）：

- 传输层：夹具真的把签入素材的完整字节发完（Range / 覆盖度 / sha256 / 认证来源）；
- 会话层：`POST /Sessions/Playing`（Started）+ `Progress`（暂停锚点）+ `Stopped`；
- 画面层：**只抓被测窗口**的四象限平均色，按服务端回执推算的相位轮转。

任何一条不满足都不算通过。尤其是：抓不到窗口像素、没有拉流、色块相位不对、
冻结帧、后台窗口输入 —— 都不会降级成「通过」。
"""

from __future__ import annotations

from window_probe import (
    AMBIGUOUS_MARGIN,
    MAX_PALETTE_DISTANCE,
    expected_quadrants,
    phase_is_usable,
)

SCHEMA = "nova-windows-smoke/verdict/1"

PHASE_GUARD_MS = 300
MIN_VERIFIED_SAMPLES = 3
MIN_DISTINCT_PHASES = 2
MIN_ADVANCE_MS = 2000
MIN_NONBLACK_RATIO = 0.05
WINDOW_CAPTURE_METHODS = {"printwindow", "window-dc-bitblt"}


def check(checks: list, identifier: str, ok: bool, detail: str) -> None:
    checks.append({"id": identifier, "ok": bool(ok), "detail": detail})


def _fixture_auth_ok(fixture: dict, expected_user: str | None) -> bool:
    auth = fixture.get("auth") or {}
    if auth.get("successes", 0) < 1 or auth.get("failures", 0) != 0:
        return False
    # 夹具的 user 只用于内部核对；报告里不保存用户名。
    if expected_user is not None and auth.get("user") != expected_user:
        return False
    return True


def _session_summary(fixture: dict) -> dict:
    sessions = fixture.get("sessions") or {}
    started = sessions.get("started") or []
    progress = sessions.get("progress") or []
    stopped = sessions.get("stopped") or []
    positions = [int(event.get("position_ms") or 0)
                 for event in progress
                 if event.get("position_ms") is not None]
    return {"started": started, "progress": progress, "stopped": stopped,
            "positions": positions}


def _color_signature(colors: dict) -> tuple:
    return tuple(tuple(round(float(value), 1) for value in colors[name])
                 for name in ("TL", "TR", "BL", "BR") if name in colors)


def _frames_changed(samples: list[dict]) -> bool:
    signatures = [_color_signature(sample.get("colors") or {})
                  for sample in samples if sample.get("colors")]
    if len(signatures) < 2:
        return False
    for left_index, left in enumerate(signatures):
        for right in signatures[left_index + 1:]:
            if len(left) != len(right):
                continue
            if any(abs(a - b) >= 12.0
                   for row_left, row_right in zip(left, right)
                   for a, b in zip(row_left, row_right)):
                return True
    return False


def evaluate(run: dict, fixture: dict, samples: list[dict], expect: dict) -> dict:
    checks: list[dict] = []
    reasons: list[str] = []

    def fail(message: str) -> None:
        if message not in reasons:
            reasons.append(message)

    # ---- 1. 二进制身份 ----
    version = str((run.get("binary") or {}).get("version") or "")
    digest = str((run.get("binary") or {}).get("sha256") or "")
    binary_ok = version.startswith("nova-desktop ") and len(digest) == 64
    check(checks, "binary_identity", binary_ok,
          f"version={version!r} sha256={'present' if len(digest) == 64 else 'missing'}")
    if not binary_ok:
        fail("被测二进制没有打印可识别的 `nova-desktop <version>` / 缺 sha256")

    # ---- 2. 隔离 ----
    isolation = run.get("isolation") or {}
    isolation_ok = (
        bool(isolation.get("data_dir_within_workroot"))
        and bool(isolation.get("home_within_workroot"))
        and bool(isolation.get("temp_within_workroot"))
        and isolation.get("credentials") == "memory"
        and isolation.get("base_url_loopback") is True
        and isolation.get("debug_socket_used") is False
        and isolation.get("env_scrubbed") is True
        and isolation.get("inherited_nova_env") is False
    )
    check(checks, "isolation", isolation_ok,
          "临时数据 / HOME / TEMP 均在 workroot；memory 凭据；仅回环；未用调试通道")
    if isolation.get("credentials") != "memory":
        fail("没有使用 NOVA_CREDENTIALS=memory：可能读写真实系统密钥环")
    if isolation.get("debug_socket_used") is not False:
        fail("启动参数里出现了调试通道；Windows 验收不允许走调试入口")
    if isolation.get("env_scrubbed") is not True:
        fail("子进程环境没有完全清掉调用者的 NOVA_* / 代理 / 凭据变量")

    # ---- 3. 平台 / 交互式桌面 / 窗口归属 ----
    platform = run.get("platform") or {}
    window = run.get("window") or {}
    platform_ok = (
        platform.get("system") == "Windows"
        and platform.get("session_id_nonzero") is True
        and platform.get("interactive_desktop") is True
        and platform.get("opengl_dll") is True
        and platform.get("input_method") == "postmessage"
        and platform.get("desktop_capture_used") is False
        and platform.get("capture_method") in WINDOW_CAPTURE_METHODS
        and platform.get("foreground_verified") is True
    )
    check(checks, "platform_evidence", platform_ok,
          f"system={platform.get('system')} capture={platform.get('capture_method')} "
          f"session0={not platform.get('session_id_nonzero')} "
          f"desktop_capture={platform.get('desktop_capture_used')}")
    if platform.get("system") != "Windows":
        fail("证据不是在 Windows 交互式桌面上产生的")
    if platform.get("desktop_capture_used") is not False:
        fail("证据里出现了全桌面截图路径；本 harness 只允许抓目标窗口")
    if platform.get("session_id_nonzero") is not True:
        fail("当前进程在会话 0（服务会话），不是交互式桌面")
    if platform.get("interactive_desktop") is not True:
        fail("没有可访问的交互式输入桌面")
    if platform.get("opengl_dll") is not True:
        fail("没有可用的桌面 OpenGL：产品窗口无法按预期渲染")
    if platform.get("input_method") != "postmessage":
        fail("输入不是 PostMessage 定向投递（禁止全局键盘 / 剪贴板）")

    window_ok = (
        window.get("pid_owned") is True
        and window.get("hwnd_is_desktop") is False
        and window.get("foreground_owned") is True
        and window.get("focus_owned") is True
        and int(window.get("capture_failures") or 0) == 0
    )
    check(checks, "window_owned", window_ok,
          f"pid_owned={window.get('pid_owned')} desktop={window.get('hwnd_is_desktop')} "
          f"foreground={window.get('foreground_owned')} focus={window.get('focus_owned')} "
          f"capture_failures={window.get('capture_failures')}")
    if window.get("pid_owned") is not True:
        fail("抓到的窗口不属于被测 PID")
    if window.get("hwnd_is_desktop") is not False:
        fail("目标 HWND 是桌面 / Shell 窗口")
    if window.get("foreground_owned") is not True or window.get("focus_owned") is not True:
        fail("键鼠输入时无法证明前台 / 焦点属于被测窗口")
    if int(window.get("capture_failures") or 0) != 0:
        fail("有窗口抓取失败；不把失败样本当作证据")

    # ---- 4. 登录 ----
    probe = run.get("fixture_probe") or {}
    auth_ok = (_fixture_auth_ok(fixture, expect.get("user"))
               and probe.get("rejected_unauthenticated") is True)
    auth = fixture.get("auth") or {}
    check(checks, "login", auth_ok,
          f"successes={auth.get('successes')} failures={auth.get('failures')} "
          f"rejects_unauthenticated={probe.get('rejected_unauthenticated')}")
    if auth.get("successes", 0) < 1:
        fail("Nova 没有通过临时账户登录到夹具（认证成功 0 次）")
    if probe.get("rejected_unauthenticated") is not True:
        fail("夹具没有拒绝缺令牌的探针请求：无法证明认证真的被强制")

    # ---- 5. 目录 ----
    catalog = fixture.get("catalog") or {}
    catalog_ok = (catalog.get("libraries", 0) >= 1
                  and catalog.get("entries", 0) >= 1
                  and catalog.get("entry_lookups", 0) >= 1
                  and catalog.get("views", 0) >= 1
                  and catalog.get("items", 0) >= 1)
    check(checks, "catalog", catalog_ok,
          f"libraries={catalog.get('libraries')} entries={catalog.get('entries')} "
          f"entry_lookups={catalog.get('entry_lookups')} "
          f"views={catalog.get('views')} items={catalog.get('items')}")
    if catalog.get("views", 0) < 1 or catalog.get("items", 0) < 1:
        fail("Nova 没有向夹具请求媒体库 / 条目（目录没有真的同步）")
    if catalog.get("entry_lookups", 0) < 1:
        fail("Nova 没有从夹具读取条目详情（目录 / 详情页没走通）")

    # ---- 6. 传输层 ----
    clip = fixture.get("clip") or {}
    expect_bytes = int(expect.get("clip_bytes") or 0)
    coverage = float(clip.get("coverage") or 0.0)
    served = int(clip.get("served_bytes") or 0)
    sha_ok = clip.get("sha256") == expect.get("clip_sha256")
    auth_requests = (int(clip.get("auth_header_requests") or 0)
                     + int(clip.get("auth_query_requests") or 0))
    stream_ok = (sha_ok and clip.get("requests", 0) >= 1
                 and clip.get("range_requests", 0) >= 1
                 and coverage >= 0.99 and served >= expect_bytes
                 and auth_requests >= 1)
    check(checks, "stream_served", stream_ok,
          f"requests={clip.get('requests')} ranges={clip.get('range_requests')} "
          f"served={served}/{expect_bytes} coverage={coverage:.3f} "
          f"sha_ok={sha_ok} authenticated={auth_requests}")
    if not sha_ok:
        fail("夹具发出的素材 sha256 与签入的 clip.mp4 不一致")
    if clip.get("requests", 0) < 1:
        fail("没有任何 `/Videos/{id}/stream` 请求：Nova 没有拉视频")
    elif coverage < 0.99:
        fail(f"素材只被拉走 {coverage:.1%}：没有完整播放证据")
    if auth_requests < 1:
        fail("拉流请求没有携带任何认证（认证头或 api_key）")

    # ---- 7. 会话回执 ----
    sessions = _session_summary(fixture)
    expected_item = expect.get("item_id")
    started = [event for event in sessions["started"]
               if not expected_item or event.get("item_id") == expected_item]
    stopped = [event for event in sessions["stopped"]
               if not expected_item or event.get("item_id") == expected_item]
    positions = sessions["positions"]
    advance = (max(positions) - min(positions)) if positions else 0
    session_ok = (bool(started) and bool(stopped) and bool(positions)
                  and advance >= MIN_ADVANCE_MS)
    check(checks, "session_reported", session_ok,
          f"started={len(started)} progress={len(positions)} "
          f"stopped={len(stopped)} advance_ms={advance}")
    if not started:
        fail("没有收到本条目的 `/Sessions/Playing`（Started）")
    if not stopped:
        fail("没有收到本条目的 `/Sessions/Stopped`：会话没有正常结束")
    if not positions:
        fail("没有收到任何带位置的 `/Sessions/Playing/Progress`：无法证明播放推进")
    elif advance < MIN_ADVANCE_MS:
        fail(f"服务端进度只推进了 {advance}ms（< {MIN_ADVANCE_MS}ms）")

    # ---- 8. 窗口像素 ----
    valid_samples = [sample for sample in samples
                     if sample.get("capture_ok") is True
                     and int((sample.get("window") or [0, 0])[0]) > 0
                     and int((sample.get("window") or [0, 0])[1]) > 0
                     and sample.get("foreground_owned") is True]
    pixel_ok = len(valid_samples) >= MIN_VERIFIED_SAMPLES
    check(checks, "window_pixels", pixel_ok,
          f"samples={len(valid_samples)} (need >= {MIN_VERIFIED_SAMPLES})")
    if not pixel_ok:
        fail("有效窗口像素样本不足 3 张（窗口抓取失败 / 前台丢失）")

    # ---- 9. 画面确实不是全黑 / 只有界面 ----
    nonblack = [float(sample.get("nonblack_ratio") or 0.0)
                for sample in valid_samples]
    video_ok = any(value >= MIN_NONBLACK_RATIO for value in nonblack)
    check(checks, "video_frames", video_ok,
          f"max_nonblack={max(nonblack) if nonblack else 0:.3f} "
          f"(need >= {MIN_NONBLACK_RATIO})")
    if not video_ok:
        fail("窗口视频区域几乎全黑：没有可判定的视频画面")

    # ---- 10. 位置推进 ----
    estimated = [int(sample.get("position_ms") or 0)
                 for sample in valid_samples]
    estimated_advance = ((max(estimated) - min(estimated))
                         if len(estimated) >= 2 else 0)
    position_ok = estimated_advance >= MIN_ADVANCE_MS
    check(checks, "position_advance", position_ok,
          f"advance_ms={estimated_advance} (need >= {MIN_ADVANCE_MS})")
    if not position_ok:
        fail(f"采样位置只推进了 {estimated_advance}ms（< {MIN_ADVANCE_MS}ms）")

    # ---- 11. 冻结帧 ----
    changed = _frames_changed(valid_samples)
    check(checks, "frames_change", changed,
          f"quadrant_colors_changed={changed}")
    if not changed:
        fail("四象限颜色在采样窗口内完全不变：画面冻结（不是在播放）")

    # ---- 12. 期望色块相位 ----
    palette = expect.get("palette") or []
    phase_ms = int(expect.get("phase_ms") or 0)
    verified = 0
    phases: set[int] = set()
    for sample in valid_samples:
        if sample.get("phase_usable") is not True:
            continue
        position = int(sample.get("position_ms") or 0)
        if not phase_is_usable(position, phase_ms, PHASE_GUARD_MS):
            continue
        phase = int(sample.get("phase") if sample.get("phase") is not None
                    else position // phase_ms % 4)
        expected = expected_quadrants(phase, palette)
        classified = sample.get("classified") or {}
        if not all((classified.get(name) or {}).get("ok") is True
                   for name in ("TL", "TR", "BL", "BR")):
            continue
        if all((classified.get(name) or {}).get("name") == expected[name]
               for name in ("TL", "TR", "BL", "BR")):
            verified += 1
            phases.add(phase)
    phases_ok = (verified >= MIN_VERIFIED_SAMPLES
                 and len(phases) >= MIN_DISTINCT_PHASES)
    check(checks, "expected_color_phases", phases_ok,
          f"verified={verified} phases={sorted(phases)} "
          f"(need >= {MIN_VERIFIED_SAMPLES} samples / >= {MIN_DISTINCT_PHASES} phases)")
    if verified < MIN_VERIFIED_SAMPLES:
        fail("四象限颜色符合期望相位的样本不足 3 个")
    if len(phases) < MIN_DISTINCT_PHASES:
        fail("颜色样本没有覆盖至少 2 个相位：无法排除静止色块 / 界面背景")

    # ---- 13. 不是「只有界面在动」 ----
    not_gui_only = stream_ok and phases_ok
    check(checks, "not_gui_only_motion", not_gui_only,
          f"stream={stream_ok} phases={phases_ok}")
    if not not_gui_only:
        fail("传输层或画面层至少一条不成立：不能证明是这段视频在播放")

    # ---- 14. 凭据泄漏 ----
    leaks = run.get("leaks") or {}
    scan_complete = (bool(leaks.get("complete"))
                     and int(leaks.get("scanned_files") or 0) > 0)
    leak_ok = not leaks.get("hits") and scan_complete
    check(checks, "no_secret_leak", leak_ok,
          f"scanned={leaks.get('scanned_files')} complete={scan_complete} "
          f"unreadable={leaks.get('unreadable') or []} "
          f"hit_count={len(leaks.get('hits') or [])}")
    if leaks.get("hits"):
        fail("临时目录里出现了密码 / 令牌 / 认证 URL 的痕迹（目录已删除）")
    if not scan_complete:
        fail("泄漏扫描不完整（有不可读文件 / 没扫到任何文件）：不能判通过")

    passed = all(item["ok"] for item in checks) and not reasons
    return {
        "schema": SCHEMA,
        "passed": bool(passed),
        "checks": checks,
        "reasons": reasons,
        "summary": {
            "verified_color_samples": verified,
            "phases": sorted(phases),
            "positions_ms": estimated,
            "clip_coverage": round(coverage, 6),
            "served_bytes": served,
        },
    }


# 明确导出阈值，单测和 README 引用同一份数字。
THRESHOLDS = {
    "ambiguous_margin": AMBIGUOUS_MARGIN,
    "max_palette_distance": MAX_PALETTE_DISTANCE,
    "phase_guard_ms": PHASE_GUARD_MS,
    "min_verified_samples": MIN_VERIFIED_SAMPLES,
    "min_distinct_phases": MIN_DISTINCT_PHASES,
    "min_advance_ms": MIN_ADVANCE_MS,
    "min_nonblack_ratio": MIN_NONBLACK_RATIO,
}
