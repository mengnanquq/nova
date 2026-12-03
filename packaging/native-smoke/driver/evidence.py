#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""冒烟证据判定（纯函数，无 I/O，便于单元测试红/绿对照）。

输入三类事实：

- `fixture`：私有 loopback 夹具自己记的计数（拉流字节、覆盖度、会话上报、认证拒绝）；
- `samples`：Nova 自己窗口的回包 + 自截图四象限像素（`capture` 命令）；
- `run`：二进制身份、平台、隔离检查、泄漏扫描结果。

输出 `{"passed", "checks", "reasons", "summary"}`。**任何一条不满足都不算通过**，
尤其是：没有窗口像素、没有拉到视频字节、色块时序对不上——这三种都只会在
`reasons` 里写清楚为什么，绝不降级成「通过」。

判据刻意分成「传输层证据」（夹具真的发出了这份素材）与「画面层证据」（窗口里
真的是这段视频的色块），两者缺一不可：

- 只有传输层 → 可能播放器拿到了流却没渲染（黑屏 / 只有界面）；
- 只有画面层 → 可能是界面背景动画恰好是彩色的（没有视频流，色块也不会按
  引擎位置轮转）。所以画面层还要求色块与**引擎自己报告的位置**一致。
"""

from __future__ import annotations

SCHEMA = "nova-native-smoke/verdict/1"

# 模糊阈值：最近色与次近色的距离差小于它，就认为「这一块分不清」。
AMBIGUOUS_MARGIN = 30.0
# 最近色距离上限：超过就说明画面根本不是这套调色板（通用亮色背景会被抓出来）。
MAX_PALETTE_DISTANCE = 60.0
# 采样点距离相位边界不足这个值时不做颜色判定（H.264 帧边界 + 回读时刻的抖动）。
PHASE_GUARD_MS = 250
# 至少要几个「通过颜色判定」的样本，以及至少覆盖几个不同相位。
MIN_VERIFIED_SAMPLES = 3
MIN_DISTINCT_PHASES = 2
# 位置推进下限（毫秒）。
MIN_ADVANCE_MS = 2000


def check(checks: list, identifier: str, ok: bool, detail: str) -> None:
    checks.append({"id": identifier, "ok": bool(ok), "detail": detail})


def quadrant_verdict(classified: dict, name: str) -> tuple[str, bool, float, float]:
    """从 driver 记下的分类结果里取一项：`(颜色名, 是否可判定, 最近距离, 次近距离)`。"""
    entry = classified.get(name) or {}
    return (str(entry.get("name") or "?"), bool(entry.get("ok")),
            float(entry.get("best") or 1e9), float(entry.get("second") or 0.0))


def expected_quadrants(phase: int, palette: list[dict]) -> dict[str, str]:
    names = [entry["name"] for entry in palette]
    return {
        "TL": names[phase % 4],
        "TR": names[(phase + 1) % 4],
        "BL": names[(phase + 2) % 4],
        "BR": names[(phase + 3) % 4],
    }


def color_verified(samples: list[dict],
                   expect: dict) -> tuple[list[dict], list[str]]:
    """筛出「四象限颜色与引擎位置对应的相位一致」的样本。

    返回 `(verified, rejected)`：`verified` 每项是
    `{position_ms, phase, want, got, margins, colors}`，`rejected` 是给人看的
    「为什么不算」。判定口径只此一份：

    - `evaluate` 用它算 `expected_color_phases`；
    - driver 用它数「可判定样本」决定要不要从头再放一次（`nova_smoke.py` 的
      `capture_samples`）。driver **不能**另写一套更松的口径来凑样本数，
      所以这里必须是同一个函数。

    契合 `position` 的相位边界不足 `PHASE_GUARD_MS` 的样本不作颜色判定（H.264 帧边界
    + 回读时刻抖动），但会把 `phase_boundary_distance_ms` 写回样本文本（诊断用）。
    """
    palette = expect.get("palette") or []
    phase_ms = int(expect.get("phase_ms") or 2000)
    verified: list[dict] = []
    rejected: list[str] = []
    for sample in samples:
        position = int(sample.get("position_ms") or 0)
        distance_to_boundary = min(position % phase_ms,
                                   phase_ms - (position % phase_ms))
        sample["phase_boundary_distance_ms"] = distance_to_boundary
        if distance_to_boundary < PHASE_GUARD_MS:
            rejected.append(f"pos={position}ms 贴近相位边界（{distance_to_boundary}ms）")
            continue
        colors = sample.get("colors") or {}
        classified = sample.get("classified") or {}
        if set(classified) != {"TL", "TR", "BL", "BR"}:
            rejected.append(f"pos={position}ms 四象限分类不完整")
            continue
        phase = (position // phase_ms) % 4
        want = expected_quadrants(phase, palette)
        verdicts = {name: quadrant_verdict(classified, name) for name in want}
        got = {name: verdicts[name][0] for name in want}
        margins = {name: verdicts[name][3] - verdicts[name][2] for name in want}
        if not all(verdicts[name][1] for name in want):
            rejected.append(f"pos={position}ms 有象限颜色模糊或偏离调色板：" + str(dict(
                (name, {"got": verdicts[name][0],
                        "best": round(verdicts[name][2], 1),
                        "second": round(verdicts[name][3], 1)}) for name in want)))
            continue
        if got != want:
            rejected.append(f"pos={position}ms 期望 {want} 实际 {got}")
            continue
        verified.append({"position_ms": position, "phase": phase, "want": want,
                         "got": got, "margins": margins, "colors": colors})
    return verified, rejected


def evaluate(run: dict, fixture: dict, samples: list[dict], expect: dict) -> dict:
    checks: list[dict] = []
    reasons: list[str] = []

    def fail(message: str) -> None:
        if message not in reasons:
            reasons.append(message)

    # ---- 1. 二进制身份：证据必须指向「最终包里的那个 Nova」 ----
    version = str(run.get("binary", {}).get("version") or "")
    digest = str(run.get("binary", {}).get("sha256") or "")
    check(checks, "binary_identity",
          version.startswith("nova-desktop ") and len(digest) == 64,
          f"version={version!r} sha256={'present' if len(digest) == 64 else 'missing'}")
    if not version.startswith("nova-desktop "):
        fail("被测二进制没有打印可识别的 `nova-desktop <version>`：这不一定是最终包里的 Nova")

    # ---- 2. 夹具隔离：临时数据目录、0600 socket、只在回环 ----
    isolation = run.get("isolation", {})
    check(checks, "isolation",
          bool(isolation.get("data_dir_within_workroot"))
          and isolation.get("socket_mode") == "0600"
          and isolation.get("base_url_is_loopback") is True
          and isolation.get("credentials") == "memory",
          "临时数据目录 / socket 0600 / 127.0.0.1 / NOVA_CREDENTIALS=memory")
    if not isolation.get("socket_mode") == "0600":
        fail("调试 socket 不是 0600（或没有拿到权限）：本机其他用户可以连上它")
    if isolation.get("credentials") != "memory":
        fail("没有使用 NOVA_CREDENTIALS=memory：可能读写真实系统密钥环")

    # ---- 3. 登录：真的用临时账户认证，令牌被夹具强制校验过 ----
    auth = fixture.get("auth", {})
    expected_user = expect.get("user")
    probe = run.get("fixture_probe", {})
    check(checks, "login",
          auth.get("successes", 0) >= 1
          and auth.get("failures", 0) == 0
          and (auth.get("user") == expected_user)
          and probe.get("rejected_unauthenticated") is True,
          f"successes={auth.get('successes')} failures={auth.get('failures')} "
          f"fixture_rejects_unauthenticated="
          f"{probe.get('rejected_unauthenticated')}")
    if auth.get("successes", 0) < 1:
        fail("Nova 没有通过临时账户登录到夹具（认证成功 0 次）")
    if probe.get("rejected_unauthenticated") is not True:
        fail("夹具没有拒绝缺令牌的探针请求：无法证明认证真的被强制")

    # ---- 4. 目录：媒体库 / 条目来自夹具 ----
    catalog = fixture.get("catalog", {})
    check(checks, "catalog",
          catalog.get("libraries", 0) >= 1 and catalog.get("entries", 0) >= 1
          and catalog.get("entry_lookups", 0) >= 1,
          f"libraries={catalog.get('libraries')} entries={catalog.get('entries')} "
          f"entry_lookups={catalog.get('entry_lookups')}")
    if catalog.get("entries", 0) < 1:
        fail("Nova 没有从夹具读到任何条目（媒体库为空或映射失败）")

    # ---- 5. 传输层：夹具真的把这份素材发完了（sha256 + 覆盖度） ----
    clip = fixture.get("clip", {})
    expect_bytes = int(expect.get("clip_bytes") or 0)
    coverage = float(clip.get("coverage") or 0.0)
    served = int(clip.get("served_bytes") or 0)
    sha_ok = clip.get("sha256") == expect.get("clip_sha256")
    check(checks, "stream_served",
          sha_ok
          and clip.get("requests", 0) >= 1
          and clip.get("range_requests", 0) >= 1
          and coverage >= 0.99
          and served >= expect_bytes,
          f"requests={clip.get('requests')} ranges={clip.get('range_requests')} "
          f"served={served}/{expect_bytes} coverage={coverage:.3f} sha_ok={sha_ok}")
    if not sha_ok:
        fail("夹具发出的素材 sha256 与签入的 clip.mp4 不一致：证据对不上素材")
    if clip.get("requests", 0) < 1:
        fail("没有任何 `/Videos/{id}/stream` 请求：Nova 没有拉视频（只是渲染了界面）")
    elif coverage < 0.99:
        fail(f"素材只被拉走 {coverage:.1%}：没有完整播放证据")
    token_used = (int(clip.get("auth_header_requests") or 0)
                  + int(clip.get("auth_query_requests") or 0))
    if token_used < 1:
        fail("拉流请求没有经过令牌认证（既没有认证头也没有 api_key）："
             "无法证明是产品的真实播放路径")

    # ---- 6. 会话上报：产品自己走了 Started / Progress / Stopped ----
    sessions = fixture.get("sessions", {})
    started = sessions.get("started", []) or []
    finished = (sessions.get("stopped", []) or []) + (sessions.get("progress", []) or [])
    expected_item = expect.get("item_id")
    started_ok = [event for event in started
                  if event.get("item_id") == expected_item]
    max_positions = [event.get("position_ms") or 0 for event in finished]
    check(checks, "session_reported",
          bool(started_ok) and bool(finished) and max(max_positions or [0]) >= 1000
          and all(event.get("play_session_present") for event in started_ok),
          f"started={len(started)} matched={len(started_ok)} "
          f"finished={len(finished)} max_position_ms={max(max_positions or [0])}")
    if not started_ok:
        fail("没有收到本条目 `/Sessions/Playing` 上报：产品没有按真实播放会话走")
    if not finished:
        fail("没有收到 Progress / Stopped 上报：播放会话没有收尾证据")

    # ---- 7. 窗口像素：窗口句柄为空 / 截不到图 → 直接不合格 ----
    usable = []
    for sample in samples:
        window = sample.get("window") or [0, 0]
        png = sample.get("png") or [0, 0]
        if (window[0] or 0) > 0 and (window[1] or 0) > 0 \
                and (png[0] or 0) > 0 and (png[1] or 0) > 0:
            usable.append(sample)
    if len(usable) < MIN_VERIFIED_SAMPLES:
        fail(f"只拿到 {len(usable)} 张有效窗口自截（需要 ≥{MIN_VERIFIED_SAMPLES}）："
             "窗口句柄为空或截不到图，不能算通过")
    check(checks, "window_pixels", len(usable) >= MIN_VERIFIED_SAMPLES,
          f"usable_screenshots={len(usable)}/{len(samples)} "
          f"window={usable[0].get('window') if usable else None} "
          f"png={usable[0].get('png') if usable else None}")

    # ---- 8. 引擎几何 / 帧渲染：确实有视频帧被画进窗口 ----
    video_expect = expect.get("video") or [0, 0]
    geometry_ok = [sample for sample in usable
                   if (sample.get("video") or [0, 0]) == video_expect]
    video_like = [sample for sample in usable
                  if sample.get("looks_like_video") and (sample.get("rendered_frames") or 0) > 0]
    check(checks, "video_frames",
          len(geometry_ok) >= MIN_VERIFIED_SAMPLES and len(video_like) >= 2,
          f"geometry_match={len(geometry_ok)} looks_like_video={len(video_like)} "
          f"video={video_expect}")
    if len(video_like) < 2:
        fail("视频区的回读不像真实画面（全黑 / 只有界面文字）：没有视频帧证据")

    # ---- 9. 位置推进 ----
    positions = [sample.get("position_ms") or 0 for sample in usable]
    advance = (max(positions) - min(positions)) if positions else 0
    monotonic = all(b >= a for a, b in zip(positions, positions[1:]))
    check(checks, "position_advance", advance >= MIN_ADVANCE_MS and monotonic,
          f"advance_ms={advance} monotonic={monotonic} positions={positions}")
    if advance < MIN_ADVANCE_MS:
        fail(f"媒体位置只推进了 {advance}ms（需要 ≥{MIN_ADVANCE_MS}ms）：不能证明在播放")

    # ---- 10. 画面层：四象限色块与引擎位置对应的相位一致 ----
    verified, rejected = color_verified(usable, expect)
    # 冻结帧 / 静态图的显式判据：位置在推进，但四象限颜色**完全不变化**。
    # 这比「对不上期望相位」更早、更准确地把「界面/静态图」与「视频」分开。
    observed = []
    for sample in usable:
        classified = sample.get("classified") or {}
        if set(classified) == {"TL", "TR", "BL", "BR"} and all(
                quadrant_verdict(classified, name)[1] for name in
                ("TL", "TR", "BL", "BR")):
            observed.append(tuple(quadrant_verdict(classified, name)[0]
                                  for name in ("TL", "TR", "BL", "BR")))
    frozen = len(observed) >= 3 and len(set(observed)) == 1
    check(checks, "frames_change", not frozen,
          f"distinct_observed_patterns={len(set(observed))}")
    if frozen:
        fail("四象限颜色在整个采样窗口里完全不变（冻结帧 / 静态图），不能算在播放")

    distinct_phases = sorted({item["phase"] for item in verified})
    patterns = {tuple(item["got"][name] for name in ("TL", "TR", "BL", "BR"))
                for item in verified}
    check(checks, "expected_color_phases",
          len(verified) >= MIN_VERIFIED_SAMPLES
          and len(distinct_phases) >= MIN_DISTINCT_PHASES
          and len(patterns) >= 2,
          f"verified={len(verified)} phases={distinct_phases} "
          f"distinct_patterns={len(patterns)} rejected={rejected[:4]}")
    if len(verified) < MIN_VERIFIED_SAMPLES:
        fail(f"只有 {len(verified)} 个样本的色块时序可判定（需要 ≥{MIN_VERIFIED_SAMPLES}）；"
             f"边界附近的样本：{rejected[:3]}")
    elif len(distinct_phases) < MIN_DISTINCT_PHASES or len(patterns) < 2:
        fail("样本落在同一相位上：无法证明画面在按时序变化（可能是冻结帧）")
    if rejected and len(verified) < MIN_VERIFIED_SAMPLES:
        fail("色块与期望相位对不上：" + "；".join(rejected[:3]))

    # ---- 11. 「界面在动、视频没播」的显式判负 ----
    gui_only = (clip.get("requests", 0) < 1 or coverage < 0.5) and len(verified) < 2
    check(checks, "not_gui_only_motion", not gui_only,
          "拉流字节与色块时序至少有一条成立"
          if not gui_only else "两者都不成立")
    if gui_only:
        fail("只有界面在动：没有拉到视频字节，四象限也不符合期望色块")

    # ---- 11b. 控制层确实自动隐藏过（不能被「补播」掩盖） ----
    # 驱动侧为「样本不足就从头再放一次」放宽的是**要不要补播**，不是证据判据；
    # 但有一种真回归会被补播掩盖：控制层永远不自动隐藏（3s 无输入隐藏失效 /
    # 底部渐变一直盖住下半部）。所以这里单独判：至少有一遍在片尾之前观测到
    # 控制层真的隐藏过（口径见 `nova_smoke.pass_hidden_before_tail`）。
    sampling = run.get("sampling") or {}
    autohide = sampling.get("autohide_before_tail")
    check(checks, "controls_autohide", autohide is True,
          f"autohide_before_tail={autohide}")
    if autohide is not True:
        fail("没有任何一遍在片尾之前观察到控制层自动隐藏（3s 无输入隐藏失效？）："
             + str(sampling.get("autohide_reason")
                   or "run.sampling 里没有 autohide_before_tail"))

    # ---- 12. 泄漏扫描（密码 / 令牌 / 带凭据的 URL） ----
    leaks = run.get("leaks", {})
    scan_complete = (bool(leaks.get("complete"))
                     and int(leaks.get("scanned_files") or 0) > 0)
    check(checks, "no_secret_leak",
          not leaks.get("hits") and scan_complete,
          f"scanned={leaks.get('scanned_files')} complete={scan_complete} "
          f"unreadable={leaks.get('unreadable') or []} "
          f"hit_count={len(leaks.get('hits') or [])}")
    if leaks.get("hits"):
        fail(f"证据/日志里出现了凭据痕迹：{leaks['hits']}")
    if not scan_complete:
        fail("泄漏扫描不完整（有不可读文件 / 没扫到任何文件）：不能判通过")

    # ---- 13. 平台能力：证据只来自 Nova 自己的窗口回读 ----
    platform = run.get("platform", {})
    linux_wayland = (platform.get("system") != "Linux"
                     or platform.get("display") == "wayland")
    check(checks, "platform_evidence",
          platform.get("evidence") == "nova-window-readback"
          and bool(platform.get("system"))
          and linux_wayland,
          f"system={platform.get('system')} display={platform.get('display')} "
          f"evidence={platform.get('evidence')}")
    if platform.get("evidence") != "nova-window-readback":
        fail("证据不是来自 Nova 自己的窗口回读（不是操作系统截屏、不是别的窗口）")
    if not linux_wayland:
        fail("Linux 上只接受 Wayland（X11 的证据不算通过）")

    passed = all(item["ok"] for item in checks) and not reasons
    summary = {
        "checks": {item["id"]: item["ok"] for item in checks},
        "verified_color_samples": len(verified),
        "phases": distinct_phases,
        "positions_ms": positions,
        "stream_coverage": coverage,
    }
    return {
        "schema": SCHEMA,
        "passed": passed,
        "checks": checks,
        "reasons": reasons,
        "summary": summary,
    }
