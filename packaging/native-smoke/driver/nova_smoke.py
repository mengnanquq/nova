#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""原生冒烟：让**最终包里的 Nova** 对一个私有 loopback 夹具真的播放并留下证据。

组成（都在 packaging/native-smoke/ 内，只用 Python 标准库）：

    fixture/jellyfin_loopback.py   私有 Jellyfin 子集，只监听 127.0.0.1，临时账户
    fixture/clip.mp4 + manifest    签入的合成色块素材（四象限、2 秒相位轮转）
    driver/nova_smoke.py           本文件：隔离启动、驱动、取证、判定、清理
    driver/debug_client.py         Unix socket 调试通道客户端
    driver/png_probe.py            纯标准库 PNG 解码 + 四象限颜色
    driver/evidence.py             纯函数判定（单元测试红/绿对照）

用法：

    packaging/native-smoke/native-smoke.sh capability [--binary PATH]
    packaging/native-smoke/native-smoke.sh run --binary PATH [--report FILE]
    packaging/native-smoke/native-smoke.sh selftest

退出码：0 = 通过；1 = 证据不通过；2 = 环境能力不足（blocked，附精确原因）；
3 = 用法 / 装配错误。`blocked` 永远不会被当成通过。

证据口径（细节见 README）：

- 传输层：夹具真的发出签入素材的完整字节（sha256 + 覆盖度 + Range 请求）；
- 会话层：产品自己 POST `/Sessions/Playing`（Started）、Progress / Stopped；
- 画面层：Nova 自己窗口的 `capture` 回包里，四象限平均色按**引擎自报位置**
  对应的相位轮转 —— 这条同时排除了「界面背景动画在动、视频没播」。
  窗口句柄为空 / 截不到图 → 判失败，不降级通过。
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import pathlib
import platform as platform_mod
import re
import secrets
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import time
from urllib.parse import urlsplit

HERE = pathlib.Path(__file__).resolve().parent
PACKAGE = HERE.parent  # packaging/native-smoke
FIXTURE_DIR = PACKAGE / "fixture"
CLIP = FIXTURE_DIR / "clip.mp4"
MANIFEST = FIXTURE_DIR / "clip_manifest.json"

sys.path.insert(0, str(HERE))
sys.path.insert(0, str(FIXTURE_DIR))
import debug_client  # noqa: E402
import evidence  # noqa: E402
import jellyfin_loopback  # noqa: E402
import png_probe  # noqa: E402

EXIT_PASS = 0
EXIT_EVIDENCE = 1
EXIT_BLOCKED = 2
EXIT_SETUP = 3

USER_NAME = "smoke-user"
ITEM_ID = "smoke-item-0001"
LIBRARY_ID = "smoke-lib-movies"
REPORT_SCHEMA = "nova-native-smoke/run/1"

# Unix socket 路径上限：Linux 108、macOS 104（含结尾 NUL）。留余量，并且
# 用单字符文件名，避免 macOS 的 /var/folders/… 长临时路径把 socket 顶爆。
SOCKET_NAME = "s"
MAX_SUN_PATH = 100

# 证据/日志里**不该出现**的标记（出现即判失败并脱敏输出）。
LEAK_MARKERS = (
    "api_key=",
    "AccessToken",
    'Token="',
    "X-Emby-Token",
    "X-Plex-Token",
    "Bearer ",
    "password=",
    "signature=",
)


class Blocked(RuntimeError):
    """环境能力不足：精确说明缺什么，绝不降级成通过。"""


class SetupError(RuntimeError):
    """harness 自己装配失败（参数、临时目录、进程启动）。"""


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: pathlib.Path) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def display_kind() -> str:
    if sys.platform == "darwin":
        return "macos-windowserver"
    if os.environ.get("WAYLAND_DISPLAY"):
        return "wayland"
    if os.environ.get("DISPLAY"):
        return "x11"
    return "none"


def wayland_socket_path() -> pathlib.Path | None:
    """把 WAYLAND_DISPLAY 解析成实际 socket 路径（相对名基于 XDG_RUNTIME_DIR）。"""
    name = os.environ.get("WAYLAND_DISPLAY", "")
    if not name:
        return None
    if os.path.isabs(name):
        return pathlib.Path(name)
    runtime = os.environ.get("XDG_RUNTIME_DIR", "")
    if not runtime:
        return None
    return pathlib.Path(runtime) / name


def capability(binary: str | None) -> dict:
    """当前机器能不能给出「窗口内像素」证据；不能就精确说缺什么。"""
    reasons: list[str] = []
    caveats: list[str] = []
    system = platform_mod.system()
    info = {
        "schema": "nova-native-smoke/capability/1",
        "system": system,
        "display": display_kind(),
        "evidence": "nova-window-readback",
        "unix_socket": hasattr(socket, "AF_UNIX"),
        "binary": None,
        "supported": False,
        "reasons": reasons,
        "caveats": caveats,
    }
    if system == "Windows":
        reasons.append(
            "Windows 不提供调试通道（debug.rs 在非 Unix 上显式失败），本修订也没有"
            "实现/验证无调试通道的界面自动化。因此 Windows 仍是 blocked(2)，"
            "不会伪造通过；可行的后续方案（UI Automation 驱动真实窗口 + 进程内夹具 + "
            "自身窗口截图）见 README，未在 Windows runner 验证前不声明支持。"
        )
    if not hasattr(socket, "AF_UNIX"):
        reasons.append("当前 Python 没有 AF_UNIX：无法连接 Nova 的调试 socket。")
    if system == "Linux":
        kind = display_kind()
        if kind == "x11":
            reasons.append(
                "只接受 Wayland：检测到 DISPLAY（X11），本 harness 不支持 X11。"
                "请在 Wayland 合成器（CI 用 Weston headless）下运行；"
                "缺 Wayland 时这里保持 blocked(2)，不会降级通过。"
            )
        elif kind == "none":
            reasons.append(
                "没有 WAYLAND_DISPLAY：winit 建不出窗口，调试通道也不会就绪。"
                "CI 必须用 Wayland（例如 Weston headless："
                "`weston --backend=headless-backend.so --socket=wayland-nova`，"
                "并设置 WAYLAND_DISPLAY / XDG_RUNTIME_DIR）；"
                "X11 不在支持范围内。缺 Wayland 时保持 blocked(2)。"
            )
        else:
            path = wayland_socket_path()
            if path is None:
                reasons.append(
                    "WAYLAND_DISPLAY 是相对名但 XDG_RUNTIME_DIR 未设置："
                    "无法确认 Wayland socket 存在，按 blocked(2) 处理。"
                )
            elif not path.exists():
                reasons.append(
                    f"Wayland socket 不存在：{path.name}（在 XDG_RUNTIME_DIR 下）。"
                    "合成器没起来 / 变量指错时保持 blocked(2)，不尝试回退到 X11。"
                )
    if system == "Darwin":
        caveats.append(
            "macOS：调试通道是 Unix socket（支持）；窗口需要 GUI 会话（WindowServer）。"
            "证据只来自 Nova 自己的窗口回读（take_snapshot / GL readback），"
            "**不需要**屏幕录制权限，也不会截别的窗口。runner 没有 GUI 会话时"
            "会报 blocked / 失败，不会伪装通过。"
        )
    if binary:
        path = pathlib.Path(binary).expanduser()
        info["binary"] = {"path_sha256": sha256_bytes(str(path.resolve()).encode()),
                          "exists": path.is_file()}
        if not path.is_file():
            reasons.append(f"被测二进制不存在：{path.name}")
        elif not os.access(path, os.X_OK):
            reasons.append(f"被测二进制不可执行：{path.name}")
        else:
            probe = probe_binary(path)
            info["binary"].update(probe)
            if not probe.get("ok"):
                reasons.append("`--version` 失败：这个文件不像最终包里的 nova-desktop")
    info["supported"] = not reasons
    return info


def probe_binary(path: pathlib.Path) -> dict:
    env = minimal_env({})
    try:
        proc = subprocess.run([str(path), "--version"], capture_output=True,
                              timeout=20, env=env, text=True)
    except (OSError, subprocess.TimeoutExpired) as error:
        return {"ok": False, "error": type(error).__name__}
    version = proc.stdout.strip().splitlines()[0] if proc.stdout.strip() else ""
    ok = proc.returncode == 0 and version.startswith("nova-desktop ")
    return {"ok": ok, "version": version, "sha256": sha256_file(path)}


def minimal_env(extra: dict) -> dict:
    """只带运行必需变量的环境（不继承调用者的 NOVA_* / 代理 / 凭据）。"""
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "LANG": os.environ.get("LANG", "C.UTF-8"),
        "LC_ALL": os.environ.get("LC_ALL", ""),
    }
    for name in ("SYSTEMROOT", "WINDIR", "TMPDIR", "TEMP", "TMP"):
        if name in os.environ:
            env[name] = os.environ[name]
    # 显示服务器是「用哪块屏幕」，不是用户数据：保留，否则窗口建不出来。
    for name in ("WAYLAND_DISPLAY", "DISPLAY", "XDG_RUNTIME_DIR", "XAUTHORITY"):
        if name in os.environ:
            env[name] = os.environ[name]
    env.update(extra)
    return env


def canonical_root(path: pathlib.Path) -> pathlib.Path:
    """把临时根规范成真实路径（`Path.resolve`）。

    为什么必须做：macOS 上 `/var` 是指向 `/private/var` 的符号链接，`TMPDIR`
    默认就是 `/var/folders/…`。如果 env 里留下的是 `/var/…`、而判定时拿的是
    `/private/var/…`（或反过来），同一个目录就会被判成「不在临时目录里」
    （CI run 47028072885：`HOME 不在临时目录里：/var/folders/…/home`）。

    一律**在派生任何子路径之前**规范化一次：这样 env 里的每一项、socket 路径、
    `run.isolation` 的「在临时根里」判定用的都是同一种写法，不依赖调用方是否
    已经 resolve 过。

    解析失败（符号链接环之类）就原样返回：后续 `mkdir` / 建 socket 会给出
    逐条精确的错误，不需要在这里猜。
    """
    try:
        return path.resolve()
    except (OSError, RuntimeError):
        return path


def isolated_env(workroot: pathlib.Path) -> dict:
    """所有可变状态都指向临时目录；令牌只在进程内（memory）。

    `workroot` 先规范成真实路径（见[`canonical_root`]）：交给子进程的每个路径都
    与真实目录逐字一致，`run.isolation` 里的「在临时根里」也就不会因为符号链接
    而时红时绿。
    """
    workroot = canonical_root(workroot)
    home = workroot / "home"
    data = workroot / "data"
    tmp = workroot / "tmp"
    for path in (home, data, tmp):
        path.mkdir(parents=True, exist_ok=True)
    env = minimal_env({
        "HOME": str(home),
        "USERPROFILE": str(home),
        "APPDATA": str(home / "AppData" / "Roaming"),
        "LOCALAPPDATA": str(home / "AppData" / "Local"),
        "XDG_DATA_HOME": str(home / ".local" / "share"),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_STATE_HOME": str(home / ".local" / "state"),
        "TMPDIR": str(tmp),
        "TEMP": str(tmp),
        "TMP": str(tmp),
        "NOVA_DATA_DIR": str(data),
        # 关键：绝不读写真实系统密钥环 / 真实账号。
        "NOVA_CREDENTIALS": "memory",
        "NOVA_LOG": "warn",
        # 回环请求不要被调用者的 HTTP(S)_PROXY 劫持。
        "NO_PROXY": "127.0.0.1,localhost,::1",
        "no_proxy": "127.0.0.1,localhost,::1",
        # 不让 Slint 通过 AT-SPI 连到用户会话的总线。
        "NO_AT_BRIDGE": "1",
    })
    return env


_SENSITIVE_PATTERNS = (
    re.compile(r"(api_key=)[^&\s\"']+", re.IGNORECASE),
    re.compile(r'(Token=")[^"]+'),
    re.compile(r"(Bearer\s+)[A-Za-z0-9._~+/=-]+"),
    re.compile(r"(password=)[^&\s\"']+", re.IGNORECASE),
)


def mask(text: str, workroot: pathlib.Path, secrets_: list[str]) -> str:
    """把已知凭据值、路径、以及 URL / 头里的凭据样式统一脱敏。"""
    for pattern in _SENSITIVE_PATTERNS:
        text = pattern.sub("<redacted>", text)
    for value in secrets_:
        if value:
            text = text.replace(value, "<已脱敏>")
    return text.replace(str(workroot), "<work>")


class SensitiveReport(RuntimeError):
    """导出的报告 / 控制台文本里仍有凭据：按 fail closed 处理。"""


# 只允许导出的顶层字段（显式白名单；新增字段必须同时加到这里）。
PUBLIC_KEYS = ("schema", "verdict", "run", "fixture", "samples", "expect",
               "app_log_tail", "diagnostics")

# 导出前的「凭据样式」检查：必须带真实值才算命中，避免把 `marker:api_key=`
# 这类标签误判成泄漏（标签本身不是凭据）。
_EXPORT_PATTERNS = (
    re.compile(r"api_key=[^&\s\"']+", re.IGNORECASE),
    re.compile(r'Token="[A-Za-z0-9._~+/=-]{8,}"'),
    re.compile(r"Bearer\s+[A-Za-z0-9._~+/=-]+"),
    re.compile(r"password=[^&\s\"']+", re.IGNORECASE),
)


def public_report(report: dict) -> dict:
    return {key: report[key] for key in PUBLIC_KEYS if key in report}


def _export_hits(text: str, secrets_: list[tuple[str, str]]) -> list[str]:
    labels: list[str] = []
    for label, value in secrets_:
        if value and value in text:
            labels.append(label)
    for pattern in _EXPORT_PATTERNS:
        if pattern.search(text):
            labels.append("credential-shaped")
    return sorted(set(labels))


def assert_exportable(text: str, secrets_: list[tuple[str, str]]) -> None:
    labels = _export_hits(text, secrets_)
    if labels:
        raise SensitiveReport(
            "导出被拒绝：报告 / 输出含敏感值（" + ", ".join(labels)
            + "）；未写入任何文件，也不打印原文。")


def build_console(public: dict) -> str:
    """控制台摘要只从白名单报告里取字段（不 dump 原始 report）。"""
    verdict = public["verdict"]
    run = public["run"]
    checks = verdict.get("checks") or []
    lines = [
        f"nova native smoke — {run['platform']['system']} / "
        f"{run['platform']['display']} / {run['binary']['version']}",
        f"binary sha256={run['binary']['sha256']} "
        f"elapsed={run['elapsed_s']}s",
        f"{'PASS' if verdict.get('passed') else 'FAIL'} "
        f"({sum(1 for item in checks if item.get('ok'))}/{len(checks)} checks)",
    ]
    for item in checks:
        mark = "ok  " if item.get("ok") else "FAIL"
        lines.append(f"  [{mark}] {item.get('id')}: {item.get('detail')}")
    for reason in verdict.get("reasons") or []:
        lines.append(f"  reason: {reason}")
    # 采样时间线：控制层多久才隐藏 / 每遍几张 / 是否补播过。这几项直接决定
    # 样本够不够（CI run 47047289886 只拿到 2 张），打在 job 日志里比翻 JSON 快。
    sampling = run.get("sampling") or {}
    for pass_index, item in enumerate(sampling.get("passes") or []):
        controls = item.get("controls") or {}
        lines.append(
            f"  sampling[{pass_index}]: controls_hidden={controls.get('hidden')} "
            f"waited_ms={controls.get('waited_ms')} samples={item.get('samples')} "
            f"color_verified={item.get('color_verified')} "
            f"positions_ms={item.get('positions_ms')}")
    if sampling.get("replayed"):
        lines.append(f"  sampling: 已补播一次（{sampling.get('replay_reason')}）:"
                     f" {sampling.get('replay')}")
    tail = public.get("app_log_tail") or ""
    if tail:
        lines.append("  app log (last lines, 已脱敏)：")
        for line in tail.splitlines()[-8:]:
            lines.append(f"    {line}")
    return "\n".join(lines) + "\n"


# ---- 失败诊断（DebugError / Timeout 等「证据不通过」路径） ----
#
# 失败时最需要的是「产品自己说了什么」，而这些内容以前只留在临时目录里、随
# `close()` 一起删掉：CI run 47028072885 的 run 只输出一句
# `{"ok": false, "error": "播放失败：…"}`，判断不了成因。下面把三类事实压成
# 白名单结构，**全部过 `mask()` + `assert_exportable()`** 之后再打印 / 写盘：
#
# 1. `app_log_tail`：产品自己写到 stderr 的日志尾部（`start_app` 把它重定向到
#    `<workroot>/app.log`）。mpv 的错误码与最后三条 mpv 日志就在
#    `播放失败，分类=…，mpv 日志尾部=…` 这一行（`worker::on_end_file`）；
# 2. `metrics`：最后一次 `metrics` / `capture` 回包里的非敏感字段（条目 id、
#    标题、源 id 一律不导出）；
# 3. `engine_category`：从日志里抽出来的 mpv 错误类别（`PlaybackError` 分类名）。
DIAGNOSTIC_SCHEMA = "nova-native-smoke/diagnostics/1"
DIAGNOSTIC_LOG_LIMIT = 6000
DIAGNOSTIC_TAIL_LINES = 40

DIAGNOSTIC_METRICS_KEYS = (
    "state", "playing", "paused", "buffering", "ended", "error",
    "position_ms", "duration_ms", "advance_ms", "first_frame_ms",
    "first_frame_at_ms", "hwdec_requested", "hwdec_active",
    "video_codec", "audio_codec", "width", "height",
    "frame_drop_count", "decoder_frame_drop_count", "paused_for_cache",
    "demuxer_cache_duration_s", "engine_buffering", "rendered_frames",
    "fps", "rate", "volume", "muted",
)
DIAGNOSTIC_NET_KEYS = (
    "speed_bps", "peak_speed_bps", "speed_mbps", "fw_bytes", "total_bytes",
    "stream_pos", "file_size", "bitrate_bps", "throughput_ok",
)
DIAGNOSTIC_FRAME_KEYS = (
    "width", "height", "mean_luma", "variance", "looks_like_video",
)

# `PlaybackError` 的分类名（`crates/nova-playback/src/error.rs`）。只认这几个：
# 日志里其它 `分类=` 字样不算数。
ENGINE_CATEGORIES = ("Unsupported", "Network", "Auth", "NotFound", "Decode",
                     "Stalled", "Engine")
_CATEGORY_PATTERN = re.compile(r"分类=([A-Za-z]+)")
# 没有分类行时，至少把最后一条产品自己的错误行带上（只有界面文案）。
_ERROR_LINE_PATTERN = re.compile(
    r"(引擎错误|engine\.open 失败|会话判定卡死|loadfile 失败)")


def safe_metrics(reply: dict | None) -> dict:
    """把一次 `metrics` / `capture` 回包压成白名单字段。

    不导出 `item` / `source` / `title`（条目 id 与片名不属于诊断所需），也不导出
    任何 URL：回包里本来就没有地址，这里的白名单是第二道闸。
    """
    if not isinstance(reply, dict):
        return {}
    kept = {key: reply[key] for key in DIAGNOSTIC_METRICS_KEYS if key in reply}
    net = reply.get("net")
    if isinstance(net, dict):
        kept["net"] = {key: net[key] for key in DIAGNOSTIC_NET_KEYS if key in net}
    frame = reply.get("frame")
    if isinstance(frame, dict):
        kept["frame"] = {key: frame[key]
                         for key in DIAGNOSTIC_FRAME_KEYS if key in frame}
    return kept


def mpv_error_category(log_text: str) -> dict:
    """从产品日志里抽出 mpv 的错误类别。

    产品在两处把类别写进日志（都是 warn）：

    - `worker::on_end_file`：`播放失败，分类=Engine("mpv 播放失败（code -20: …）")，\
      mpv 日志尾部=[…]`——带 mpv 自己的错误码与最后三条 mpv 日志，最有用；
    - `player/mod.rs`：`引擎错误 error=…` / `engine.open 失败 error=…`——只有界面
      文案（对应 `PlaybackError::hint()`）。

    一行都没有时 `category="unknown"`：那是「产品没记日志」，不是「没有错误」，
    与「mpv 报了个没分类的错误」必须分得开。
    """
    category = "unknown"
    line = ""
    for raw in log_text.splitlines():
        found = _CATEGORY_PATTERN.search(raw)
        if found and found.group(1) in ENGINE_CATEGORIES:
            category = found.group(1)
            line = raw.strip()
    if not line:
        for raw in log_text.splitlines():
            if _ERROR_LINE_PATTERN.search(raw):
                line = raw.strip()
    return {"category": category, "line": line}


def _masked(session: "Session", value):
    """递归把字符串交给 `Session.redact`（临时根 + 内存里的密码 / 令牌）。"""
    if isinstance(value, str):
        return session.redact(value)
    if isinstance(value, dict):
        return {key: _masked(session, item) for key, item in value.items()}
    if isinstance(value, list):
        return [_masked(session, item) for item in value]
    return value


def failure_diagnostics(session: "Session") -> dict:
    """失败现场的可导出快照（每个字符串都已脱敏）。

    只读 `<workroot>/app.log`：日志本身可能带直链 / 令牌 / 用户名，所以这里先
    `tail_text` 截尾，再整体过 `Session.redact`。
    """
    log_path = session.workroot / "app.log"
    log_text = tail_text(log_path, DIAGNOSTIC_LOG_LIMIT)
    try:
        log_bytes = log_path.stat().st_size
    except OSError:
        log_bytes = 0
    lines = [line.rstrip() for line in log_text.splitlines() if line.strip()]
    category = mpv_error_category(log_text)
    diagnostics = {
        "schema": DIAGNOSTIC_SCHEMA,
        "stage": session.stage,
        "engine_category": category["category"],
        "engine_line": category["line"],
        "metrics": safe_metrics(session.last_metrics),
        "app": {
            "log_bytes": log_bytes,
            # None = 被测进程当时还在跑（是被 harness 停掉的），不是「退出码 0」。
            "exit_code": session.app_exit_code,
            "debug_channel": session.client is not None,
        },
        "app_log_tail": "\n".join(lines[-DIAGNOSTIC_TAIL_LINES:]),
    }
    return _masked(session, diagnostics)


def build_failure_console(diagnostics: dict) -> str:
    """失败时打到 stderr 的可读摘要（只从白名单诊断里取字段）。"""
    lines = [
        "nova native smoke — 失败诊断（已脱敏）",
        f"  stage={diagnostics.get('stage')}"
        f" mpv 错误类别={diagnostics.get('engine_category')}",
    ]
    if diagnostics.get("engine_line"):
        lines.append(f"  产品日志里的分类行：{diagnostics['engine_line']}")
    app = diagnostics.get("app") or {}
    exit_code = app.get("exit_code")
    lines.append(f"  产品日志 {app.get('log_bytes')} 字节，"
                 f"进程退出码 {'（仍在运行，被 harness 停掉）' if exit_code is None else exit_code}，"
                 f"调试通道 {'可用' if app.get('debug_channel') else '不可用'}")
    metrics = diagnostics.get("metrics") or {}
    if metrics:
        lines.append("  最后一次 metrics（白名单字段）：")
        for name, value in metrics.items():
            lines.append(f"    {name}={json.dumps(value, ensure_ascii=False)}")
    tail = diagnostics.get("app_log_tail") or ""
    if tail:
        lines.append("  产品日志尾部：")
        lines.extend(f"    {line}" for line in tail.splitlines())
    else:
        lines.append("  产品日志尾部：（空）")
    return "\n".join(lines) + "\n"


def validate_socket_path(path: pathlib.Path) -> pathlib.Path:
    """Unix socket 路径必须短于 sun_path；macOS 尤其容易被长临时目录顶爆。"""
    length = len(os.fsencode(str(path)))
    if length >= MAX_SUN_PATH:
        raise SetupError(
            f"Unix socket 路径太长：{length} 字节（上限 {MAX_SUN_PATH}，"
            "macOS sun_path 为 104）。请用更短的 --work-dir（例如 /tmp/…）；"
            "harness 不会退回命名管道 / TCP。")
    return path


def short_temp_root() -> pathlib.Path:
    """优先用短的临时根：macOS 默认 TMPDIR 是 /var/folders/…，容易超 sun_path。"""
    if sys.platform == "darwin":
        for candidate in ("/private/tmp", "/tmp"):
            base = pathlib.Path(candidate)
            if base.is_dir() and os.access(base, os.W_OK):
                return base
    return pathlib.Path(tempfile.gettempdir())


def make_workroot(prefix: str = "nvs-") -> pathlib.Path:
    root = pathlib.Path(tempfile.mkdtemp(prefix=prefix, dir=short_temp_root()))
    os.chmod(root, 0o700)
    # 规范成真实路径：macOS 的候选根是 `/private/tmp`（`/tmp` 也指向它），
    # 不规范化时 socket 路径与报告里的路径会带着符号链接那一段。
    return canonical_root(root)


def tail_text(path: pathlib.Path, limit: int = 6000) -> str:
    try:
        data = path.read_bytes()[-limit:]
    except OSError:
        return ""
    return data.decode("utf-8", "replace")


def scan_leaks(files: list[pathlib.Path], secrets_: list[tuple[str, str]]) -> dict:
    """扫证据文件里有没有凭据痕迹；返回文件**名字**与命中标签（不含值）。"""
    hits: set[str] = set()
    for path in files:
        try:
            text = path.read_text(encoding="utf-8", errors="replace")
        except OSError:
            continue
        for label, value in secrets_:
            if value and value in text:
                hits.add(f"{path.name}:{label}")
        for marker in LEAK_MARKERS:
            if marker in text:
                hits.add(f"{path.name}:marker:{marker}")
    return {"files": sorted({path.name for path in files}), "hits": sorted(hits)}


SCAN_CHUNK = 1024 * 1024
SCAN_OVERLAP = 4096


def _needles(secrets_: list[tuple[str, str]]) -> list[tuple[str, bytes]]:
    values = [(label, value.encode("utf-8"))
              for label, value in secrets_ if value]
    values += [(f"marker:{marker}", marker.encode("utf-8"))
               for marker in LEAK_MARKERS]
    return values


def scan_tree(root: pathlib.Path, secrets_: list[tuple[str, str]]) -> dict:
    """流式扫整个临时根目录（产品日志 / 数据库 / 缓存 / 截图都在内）。

    - 不按大小跳过：分块读（1 MiB + 重叠），大文件也扫完；
    - 读不了的条目记进 `unreadable`：扫描不完整时**不允许**判「无泄漏」；
    - 只报相对文件名与命中标签，不报内容 / 绝对路径。
    """
    needles = _needles(secrets_)
    keep = max((len(needle) for _, needle in needles), default=1)
    hits: set[str] = set()
    files: list[str] = []
    unreadable: list[str] = []
    traversal_errors: list[str] = []

    def on_walk_error(error: OSError) -> None:
        traversal_errors.append(type(error).__name__)

    for dirpath, _dirnames, filenames in os.walk(root, onerror=on_walk_error):
        for filename in sorted(filenames):
            path = pathlib.Path(dirpath) / filename
            relative = path.relative_to(root).as_posix()
            try:
                mode = path.lstat().st_mode
            except OSError:
                continue
            # 调试 socket / FIFO / 设备 / 符号链接没有「已存盘内容」，跳过；
            # 普通文件（含 SQLite、PNG、日志）才需要完整扫描。
            if stat.S_ISLNK(mode) or not stat.S_ISREG(mode):
                continue
            files.append(relative)
            carry = b""
            try:
                with open(path, "rb") as handle:
                    while True:
                        chunk = handle.read(SCAN_CHUNK)
                        if not chunk:
                            break
                        blob = carry + chunk
                        for label, needle in needles:
                            if needle in blob:
                                hits.add(f"{relative}:{label}")
                        carry = blob[-(keep - 1):] if keep > 1 else b""
            except (FileNotFoundError, IsADirectoryError):
                # 产品退出时删掉的文件：磁盘上已经不存在，不算未验证。
                files.pop()
                continue
            except OSError:
                unreadable.append(relative)
    if traversal_errors:
        unreadable.extend(f"<walk:{name}>" for name in traversal_errors)

    return {"files": files[:12], "scanned_files": len(files),
            "unreadable": sorted(unreadable), "hits": sorted(hits)}


# 当前会话（只在本进程内）：错误路径统一用它脱敏，避免把凭据打进 stderr。
_ACTIVE: dict = {"session": None}


class Session:
    """一次冒烟的临时目录 / 进程 / socket。所有清理都在 `close()`。"""

    def __init__(self, binary: pathlib.Path, workroot: pathlib.Path) -> None:
        self.binary = binary
        self.workroot = workroot
        self.shots = workroot / "shots"
        self.shots.mkdir(parents=True, exist_ok=True)
        self.socket_path = validate_socket_path(workroot / SOCKET_NAME)
        self.password = secrets.token_urlsafe(18)
        self.token_value = ""
        self.fixture: jellyfin_loopback.Fixture | None = None
        self.fixture_summary: dict = {}
        self.app_proc: subprocess.Popen | None = None
        self.port: int | None = None
        self.socket_mode = ""
        self.client: debug_client.DebugClient | None = None
        self.app_env: dict = {}
        self.base_url = ""
        # 失败诊断用的现场：走到哪个阶段、最后一次 metrics 回包、产品退出码。
        # 都只在内存里，`close()` 之后临时目录就没了，诊断只能从这里取。
        self.stage = "init"
        self.last_metrics: dict | None = None
        self.app_exit_code: int | None = None
        # 本次已经拿到的部分样本：失败报告里会带上（不含密码 / 令牌 / 路径）。
        self.samples: list[dict] = []
        # 采样时间线的现场：控制层多久才隐藏 / 每遍拿到几张 / 是否补播过。
        # 进报告的 `run.sampling`（白名单里的 `run` 整体导出）。
        self.sampling: dict = {}
        self._closed = False
        _ACTIVE["session"] = self

    def secrets(self) -> list[str]:
        """仅在内存里的两个凭据值；只用于脱敏与扫泄漏，不写盘。"""
        return [value for value in (self.password, self.token_value) if value]

    def redact(self, text: str) -> str:
        return mask(text, self.workroot, self.secrets())

    # ---- 启动 ----
    def start_fixture(self) -> None:
        # 同进程、线程内运行：密码 / 令牌从不经过 argv、环境变量、文件或管道。
        self.stage = "fixture"
        self.fixture = jellyfin_loopback.Fixture(CLIP, password=self.password)
        self.token_value = self.fixture.token
        self.base_url = self.fixture.start()
        self.port = int(urlsplit(self.base_url).port or 0)

    def start_app(self) -> None:
        env = isolated_env(self.workroot)
        self.app_env = env
        self.stage = "start-app"
        log = open(self.workroot / "app.log", "wb")
        self.app_proc = subprocess.Popen(
            [str(self.binary), "--debug-socket", str(self.socket_path)],
            env=env, stdout=log, stderr=log, stdin=subprocess.DEVNULL,
        )
        log.close()
        deadline = time.monotonic() + 40
        while time.monotonic() < deadline:
            if self.app_proc.poll() is not None:
                raise SetupError(
                    "Nova 在调试通道就绪前退出（exit="
                    f"{self.app_proc.returncode}）：\n"
                    + tail_text(self.workroot / "app.log", 3000))
            try:
                mode = self.socket_path.stat().st_mode
            except OSError:
                time.sleep(0.2)
                continue
            if stat.S_ISSOCK(mode):
                self.socket_mode = oct(mode & 0o777)[2:].rjust(4, "0")
                self.client = debug_client.DebugClient(str(self.socket_path))
                return
            time.sleep(0.2)
        raise SetupError("Nova 40s 内没有创建调试 socket（窗口没建出来 / 启动失败）：\n"
                         + tail_text(self.workroot / "app.log", 3000))

    # ---- 诊断取数（只在内存里，不影响产物） ----
    def note_stage(self, stage: str) -> None:
        """记下当前阶段：失败诊断要能说清「卡在哪一步」。"""
        self.stage = stage

    def metrics_reply(self, client: debug_client.DebugClient,
                      timeout: float = 30.0) -> dict:
        """取一次 `metrics`，并把回包记下来（失败时它就是最后一份现场）。"""
        reply = client.call({"cmd": "metrics"}, timeout=timeout)
        if isinstance(reply, dict):
            self.last_metrics = reply
        return reply

    def collect_fixture_summary(self) -> dict:
        """夹具还在跑时也取一份 summary（失败报告用；不影响正常收尾）。"""
        if self.fixture is not None and not self.fixture_summary:
            try:
                self.fixture_summary = self.fixture.summary()
            except Exception:  # noqa: BLE001 - 诊断用，取不到就算了
                return self.fixture_summary
        return self.fixture_summary

    # ---- 清理 ----
    def stop_app(self) -> None:
        if not self.app_proc:
            return
        # 先记「我们自己动手之前它是不是还活着」：被 terminate 掉的退出码（-SIGTERM）
        # 说明不了问题，真正有诊断价值的是「它自己先退了」时的那个返回值
        # （-11 SIGSEGV 之类）。None = 仍在运行，是被 harness 停掉的。
        if self.app_exit_code is None:
            self.app_exit_code = self.app_proc.poll()
        if self.app_exit_code is None:
            self.app_proc.terminate()
            try:
                self.app_proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.app_proc.kill()
                self.app_proc.wait(timeout=5)
        self.app_proc = None

    def stop_fixture(self) -> None:
        if self.fixture is None:
            return
        self.fixture.stop()
        # summary 直接从内存取：不存在 summary / 日志文件被误留的问题。
        self.fixture_summary = self.fixture.summary()
        self.fixture = None

    def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        _ACTIVE["session"] = None
        # 无论正常 / 异常，临时目录都只删，不保留（避免留下未经扫描的日志 / DB）。
        try:
            self.stop_app()
        except Exception:
            pass
        try:
            self.stop_fixture()
        except Exception:
            pass
        finally:
            shutil.rmtree(self.workroot, ignore_errors=True)


# ---- 驱动 ----
def dialog(client: debug_client.DebugClient) -> dict:
    return client.must({"cmd": "view"}).get("dialog") or {}


def fill_field(client: debug_client.DebugClient, field: str, text: str) -> None:
    for _ in range(4):
        client.must({"cmd": "type", "text": text, "target": f"dialog.{field}"})
        state = dialog(client)
        if field == "password":
            if state.get("password_len") == len(text):
                return
        elif state.get(field) == text:
            return
        # 清空重试：点输入框，按足够多的 Backspace（空字段上无副作用）。
        client.call({"cmd": "click", "target": f"dialog.{field}"})
        current = state.get("password_len") if field == "password" else len(str(state.get(field) or ""))
        for _ in range(int(current) + len(text) + 4):
            client.call({"cmd": "key", "key": "Backspace"})
    raise SetupError(f"对话框输入框 `dialog.{field}` 填不进去（Nova 的调试通道拒绝了输入）")


def login(client: debug_client.DebugClient, base_url: str) -> None:
    """用界面上的真实入口登录：Ctrl+N → 三个输入框 → 「连接」。"""
    client.must({"cmd": "key", "key": "n", "ctrl": True})
    debug_client.wait_for(lambda: dialog(client).get("open"), 15,
                          label="添加服务器对话框打开")
    fill_field(client, "address", base_url)
    fill_field(client, "user", USER_NAME)


def connect_account(client: debug_client.DebugClient, password: str) -> None:
    fill_field(client, "password", password)
    client.must({"cmd": "click", "target": "dialog.connect"})
    debug_client.wait_for(
        lambda: client.call({"cmd": "servers"}).get("count", 0) >= 1,
        120, label="登录并落盘服务器记录")


def wait_catalog(client: debug_client.DebugClient) -> dict:
    def probe():
        libraries = client.call({"cmd": "libraries"})
        if libraries.get("count", 0) < 1:
            return None
        library = (libraries.get("libraries") or [{}])[0]
        items = client.call({"cmd": "items", "parent": library.get("id"),
                             "limit": 10})
        entries = items.get("items") or []
        if not entries:
            return None
        return {"library": library, "items": entries}

    return debug_client.wait_for(probe, 180, label="媒体库 / 条目刷新完成")


def wait_playing(session: "Session", video: list[int]) -> dict:
    """等出画；失败时产品自己的 `error` 文案就是异常文本（分类见 app.log）。"""
    client = session.client
    assert client is not None

    def probe():
        metrics = session.metrics_reply(client)
        position = metrics.get("position_ms") or 0
        if metrics.get("session") and position > 0 \
                and [metrics.get("width"), metrics.get("height")] == video:
            return metrics
        if metrics.get("error"):
            # 产品只把界面文案放进 `error`（`PlaybackError::hint()`）；分类与 mpv
            # 日志在 `app.log` 里，由 `failure_diagnostics` 一起取出。
            raise debug_client.DebugError(f"播放失败：{metrics.get('error')}")
        return None

    return debug_client.wait_for(probe, 45, label="出画（position>0 且视频尺寸已知）")


def build_sample(reply: dict, path: pathlib.Path, palette: list[dict]) -> dict:
    frame = reply.get("frame") or {}
    window = [int(frame.get("width") or 0), int(frame.get("height") or 0)]
    video = reply.get("width"), reply.get("height")
    sample = {
        "t_ms": int(time.time() * 1000),
        "ok": bool(reply.get("ok")),
        "error": reply.get("error"),
        "position_ms": int(reply.get("position_ms") or 0),
        "video": [video[0] or 0, video[1] or 0],
        "window": window,
        "png": [0, 0],
        "looks_like_video": bool(frame.get("looks_like_video")),
        "mean_luma": frame.get("mean_luma"),
        "variance": frame.get("variance"),
        "rendered_frames": int(reply.get("rendered_frames") or 0),
        "hwdec_active": reply.get("hwdec_active"),
        "colors": {},
        "classified": {},
    }
    if path.is_file() and window[0] > 0 and window[1] > 0:
        try:
            decoded = png_probe.decode(path.read_bytes())
        except (png_probe.PngError, OSError) as error:
            sample["probe_error"] = str(error)
            return sample
        sample["png"] = [decoded["width"], decoded["height"]]
        video_size = (sample["video"][0], sample["video"][1])
        try:
            colors = png_probe.quadrant_samples(decoded, tuple(window), video_size)
        except png_probe.PngError as error:
            sample["probe_error"] = str(error)
            return sample
        sample["colors"] = {name: [round(value, 1) for value in rgb]
                            for name, rgb in colors.items()}
        for name, rgb in colors.items():
            best_name, best, second = png_probe.classify(rgb, palette)
            sample["classified"][name] = {
                "name": best_name,
                "best": round(best, 2),
                "second": round(second, 2),
                "ok": best <= evidence.MAX_PALETTE_DISTANCE
                and (second - best) >= evidence.AMBIGUOUS_MARGIN,
            }
    return sample


def probe_fixture_auth(base_url: str) -> dict:
    """证明夹具真的强制认证：不带令牌的请求必须 401（否则冒烟就是假绿）。"""
    import urllib.error
    import urllib.request
    url = f"{base_url}/Users/smoke-user-0001/Views"
    try:
        with urllib.request.urlopen(url, timeout=10) as response:
            status = response.status
    except urllib.error.HTTPError as error:
        status = error.code
    return {"rejected_unauthenticated": status == 401,
            "status": status}


# ---- 采样时间线（背景见 `capture_samples` 的文档串） ----

# 控制层自动隐藏是产品行为：3s 无输入（`crates/nova-ui/src/viewmodel/player.rs` 的
# `AUTO_HIDE_DELAY`），由播放页的 `Timer` 按**真实墙钟**推进 idle（`pages::player::
# `PlayerTickClock`）；缓冲 / 暂停 / 错误卡 / 菜单展开时不隐藏（`PlayerView::
# `can_auto_hide`）。所以这里**轮询**而不是死等一个常数：能隐藏就立刻开始采样，
# 隐藏不了就留下「为什么没隐藏」的现场。
CONTROLS_HIDE_TIMEOUT_S = 8.0
# 轮询间隔只影响「从隐藏到第一张样本」的抖动（0.1s 量级）：`view` 是本地 socket 的
# 只读命令，比一次窗口回读（实测 ~1.1s）便宜两个数量级。
CONTROLS_POLL_INTERVAL_S = 0.1
# `capture` 的 `seconds` 是「首帧之后**又**播了多少秒才回读」——判定用的是
# `first_frame_at_ms`（见 `crates/nova-app/src/ui.rs` 的 `FrameKind::Capture`），
# 不是从命令发出算起。起播慢的机器上首帧早就在几秒之前，0.5 已经是「立刻回读」，
# 再大只会白等。`max_first_frame` 保持 10s（首帧预算，只进 capture 自己的判定）。
CAPTURE_SECONDS = 0.5
CAPTURE_MAX_FIRST_FRAME_S = 10.0
# 一遍采样最多取几张；位置过了「片尾 - 800ms」就停（给回读延迟留余量）。
MAX_SAMPLES_PER_PASS = 6
TAIL_MARGIN_MS = 800
# 补播次数上限：**只能补一次**（并且必须如实写进 `run.sampling`）。
MAX_REPLAYS = 1
# `view.player` 里与「控制层到底在不在」相关的字段。字段名以
# `crates/nova-app/src/ui.rs` 的 `player_probe` 为准：`view.player` **没有** `paused`
# ——旧实现在这里读它，于是报告里那句 `paused=None` 从来没有含义（`playing` 就是播放
# 状态）。也没必要改从 `metrics` 读：`metrics` 会把窗口回读一起做（一次 ≈1.1s），
# 而这里每 0.1s 轮询一次。`ended` / `position_ms` / 菜单展开决定「注定不会隐藏」时的
# 原因：播完（`can_auto_hide` 恒假）与菜单展开都不可能再等到自动隐藏。
CONTROLS_FIELDS = ("playing", "buffering", "controls_visible", "ended",
                   "position_ms", "audio_menu", "subtitle_menu")


def read_controls(client) -> dict | None:
    """读播放页探针 `view.player`（`docs/debugging.md` §1.1.8：release 开放）。

    取不到（通道报错 / 回包里没有 `player`）就返回 `None`，**不抛**：控制层可见性
    只是采样的前提条件，不是证据本身；真有问题时 `capture` 会自己报错。
    """
    try:
        reply = client.call({"cmd": "view"}, timeout=15)
    except debug_client.DebugError:
        return None
    player = reply.get("player") if isinstance(reply, dict) else None
    if not isinstance(player, dict):
        return None
    probe = {name: player.get(name) for name in CONTROLS_FIELDS}
    probe["has_error"] = bool(player.get("error"))
    return probe


def stopped_reason(probe: dict) -> str:
    """控制层**不可能**再自动隐藏的原因（片尾 / 不在播）。"""
    if probe.get("ended"):
        return (f"播放已经到片尾（ended=true position_ms={probe.get('position_ms')}）："
                "`can_auto_hide` 对 Ended 恒为假，控制层不会再自动隐藏；"
                "这一遍按未隐藏继续采样。")
    return (f"播放已经不在播（playing={probe.get('playing')} "
            f"position_ms={probe.get('position_ms')}）：暂停时 `can_auto_hide` 为假，"
            "控制层不会再自动隐藏；这一遍按未隐藏继续采样。")


def wait_controls_hidden(client, *, now=time.monotonic, sleep=time.sleep,
                         timeout: float = CONTROLS_HIDE_TIMEOUT_S,
                         interval: float = CONTROLS_POLL_INTERVAL_S) -> dict:
    """等控制层自动隐藏（底部渐变 + 标题带会盖住画面下半部）。

    返回 `{"hidden", "waited_ms", "polls", "last", "reason"}`。超时不抛错：
    照样往下采样，让证据（以及 `reason`）说清楚当时控制层在不在。

    三条早退 / 收口路径（都是 CI run 47115243656 那次的现场）：

    * 看到 `controls_visible=false` → 隐藏，立刻开始采样；
    * 看到 `ended=true` 或 `playing=false` → **立即**按未隐藏返回：片尾 / 暂停时
      `can_auto_hide` 恒为假，再等满 8s 没有任何意义（而且会把采样推得更贴片尾）；
    * 超时后再**确认一次**：最后一次轮询与超时判定之间可能刚好隐藏（实测就差一拍），
      那时还当未隐藏去看样本，就会把已经隐藏的事实漏掉。
    """
    began = now()
    polls = 0
    probe: dict | None = None
    while True:
        probe = read_controls(client)
        polls += 1
        waited_ms = int((now() - began) * 1000)
        if probe is not None and probe.get("controls_visible") is False:
            return {"hidden": True, "waited_ms": waited_ms, "polls": polls,
                    "last": probe, "reason": None}
        if probe is not None and (probe.get("ended") or probe.get("playing") is False):
            return {"hidden": False, "waited_ms": waited_ms, "polls": polls,
                    "last": probe, "reason": stopped_reason(probe)}
        if waited_ms >= timeout * 1000:
            # 超时后再看一眼：只在最后一次轮询之后才隐藏的情况真的会发生（一拍 0.1s，
            # 而产品侧的隐藏时刻不跟我们的轮询对齐）。
            probe = read_controls(client)
            polls += 1
            waited_ms = int((now() - began) * 1000)
            if probe is not None and probe.get("controls_visible") is False:
                return {"hidden": True, "waited_ms": waited_ms, "polls": polls,
                        "last": probe, "reason": None}
            if probe is None:
                reason = ("`view` 回包里没有播放页探针（player 为空）："
                          "无法确认控制层是否隐藏；按未隐藏继续采样。")
            elif probe.get("ended") or probe.get("playing") is False:
                reason = stopped_reason(probe)
            else:
                reason = (
                    f"控制层在 {waited_ms / 1000:.1f}s 内没有隐藏"
                    f"（playing={probe.get('playing')}"
                    f" buffering={probe.get('buffering')}"
                    f" ended={probe.get('ended')}"
                    f" position_ms={probe.get('position_ms')}"
                    f" audio_menu={probe.get('audio_menu')}"
                    f" subtitle_menu={probe.get('subtitle_menu')}"
                    f" has_error={probe.get('has_error')}）：缓冲 / 暂停 / 片尾 / 菜单"
                    "展开 / 错误卡都会阻止自动隐藏（can_auto_hide）；下半部可能被 UI 盖住。"
                )
            return {"hidden": False, "waited_ms": waited_ms, "polls": polls,
                    "last": probe, "reason": reason}
        sleep(interval)


def palette_expect(manifest: dict) -> dict:
    """`evidence.color_verified` 只需要调色板与相位长度。"""
    return {"palette": manifest["palette"], "phase_ms": manifest["phase_ms"]}


def pass_controls_hidden(controls: dict, samples: list[dict]) -> bool:
    """这一遍是不是观测到控制层**确实**隐藏过（补播闸门用）。

    两个来源任一即可，因为它们都是「控制层真的不在」的观测：

    * 等隐藏那一拍的快照 `controls.hidden`（轮询看到 `controls_visible=false`）；
    * 本遍任一样本自带的 `controls_visible`（取这张图之前读的同一字段）。

    CI run 47115243656 红在那张快照上：超时那一刻 `hidden=false`，但**下一拍**就已经
    隐藏了，样本里 `controls_visible=false`。只看快照会拒绝补播，于是把「已经恢复」的
    现场当成「控制层永不隐藏」，样本不足直接判红。

    注意：这里**不放宽任何证据判据**，只决定「要不要从头再放一次」；样本仍要 ≥3 个
    可判定、≥2 相位。
    """
    if bool(controls.get("hidden")):
        return True
    return any(sample.get("controls_visible") is False for sample in samples)


def pass_hidden_before_tail(controls: dict, samples: list[dict],
                            duration_ms: int) -> bool:
    """这一遍是否在片尾**之前**观测到控制层隐藏过（显式检查用）。

    和 [`pass_controls_hidden`] 同一口径，但加一条时间限制：贴着片尾的观测不算数——
    那时 `can_auto_hide` 已经恒假，控制层“消失”不能归功于 3s 自动隐藏。
    位置缺失时按“采样开始前就已经隐藏”算（轮询的隐藏会早于第一张样本）。
    """
    limit = duration_ms - TAIL_MARGIN_MS
    last = controls.get("last") or {}
    if bool(controls.get("hidden")):
        position = last.get("position_ms")
        if position is None or int(position) < limit:
            return True
    return any(sample.get("controls_visible") is False
               and int(sample.get("position_ms") or 0) < limit
               for sample in samples)


def capture_pass(session: "Session", manifest: dict, *,
                 first_index: int = 0) -> list[dict]:
    """连续 `capture`（一次窗口回读 ≈ 一帧 + PNG 写盘，不能再省）。

    每张样本额外记下**取这张之前**控制层是否可见：如果中途又弹出来（任何输入都会
    唤醒控制层），报告里能直接看出下半部为什么暗。
    """
    client = session.client
    assert client is not None
    shots = session.shots
    palette = manifest["palette"]
    duration_ms = int(manifest["duration_ms"])
    samples: list[dict] = []
    failures = 0
    for offset in range(MAX_SAMPLES_PER_PASS):
        controls = read_controls(client)
        path = shots / f"sample{first_index + offset}.png"
        reply = client.call({"cmd": "capture", "seconds": CAPTURE_SECONDS,
                             "path": str(path),
                             "max_first_frame": CAPTURE_MAX_FIRST_FRAME_S},
                            timeout=60)
        if not isinstance(reply, dict):
            break
        session.last_metrics = reply
        sample = build_sample(reply, path, palette)
        sample["controls_visible"] = (None if controls is None
                                      else controls.get("controls_visible"))
        samples.append(sample)
        if not reply.get("ok"):
            failures += 1
            if failures >= 2:
                break
        if sample["position_ms"] >= duration_ms - TAIL_MARGIN_MS:
            break
    return samples


def wait_restarted(session: "Session", video: list[int], duration_ms: int, *,
                   now=time.monotonic, sleep=time.sleep,
                   timeout: float = 45.0, interval: float = 0.25) -> dict:
    """等**新**会话真的从头出画（旧会话还停在片尾，位置 > 0 说明不了问题）。"""
    client = session.client
    assert client is not None
    deadline = now() + timeout
    last: int | None = None
    while True:
        metrics = session.metrics_reply(client)
        last = int(metrics.get("position_ms") or 0)
        if metrics.get("session") \
                and [metrics.get("width"), metrics.get("height")] == video \
                and 0 < last < max(duration_ms - 1000, 1):
            return metrics
        if now() >= deadline:
            raise TimeoutError(
                f"补播后 {timeout:.0f}s 内没有回到开头"
                f"（最后 position_ms={last}）：产品拒绝了 resume=0 的重新起播")
        sleep(interval)


def restart_playback(session: "Session", manifest: dict, *,
                     now=time.monotonic, sleep=time.sleep) -> dict:
    """从头再放一次：走产品自己的起播入口 `play`（`resume: 0`），不新增任何入口。"""
    client = session.client
    assert client is not None
    client.must({"cmd": "play", "item": ITEM_ID, "resume": 0}, timeout=30)
    metrics = wait_restarted(session, [manifest["width"], manifest["height"]],
                             int(manifest["duration_ms"]), now=now, sleep=sleep)
    session.sampling["replay"] = {"cmd": "play resume=0",
                                 "position_ms": int(metrics.get("position_ms") or 0)}
    return metrics


def capture_samples(session: "Session", manifest: dict, *,
                    now=time.monotonic, sleep=time.sleep) -> list[dict]:
    """起播 → 等控制层隐藏 → 连续 `capture`；样本不足时**只补播一次**。

    时间线（CI run 47047289886，macOS arm64，10s 素材）：

    * `wait_playing` 只要求「位置 > 0 且拿到视频尺寸」，返回时位置已经到了几秒
      （那次运行产品自己上报的 Started 就是 `position_ms=2300`）；
    * `capture` 的 `seconds` 是「首帧之后又播了多少秒才回读」，**不给**采样留时间；
      每次调用的真实成本是一次窗口回读（那次运行两张样本的墙钟差 1127ms，
      位置前进 1200ms）；
    * 旧逻辑先 `sleep(3.2)` 死等控制层自动隐藏，于是第一张样本落在 8.1s、第二张
      9.3s，`position >= duration-800` 就把采样停掉 —— 只有 2 个样本，
      `position_advance=1200 < 2000`、`window_pixels=2 < 3` 全红。

    现在的顺序：一拿到播放就轮询 `view.player.controls_visible`（只读命令）直到
    它**真的**隐藏，立刻开始采样；一遍下来 `evidence.color_verified` 数出的可判定
    样本仍不足 `MIN_VERIFIED_SAMPLES` 时，用 `play ... resume=0` 从头再放一次，
    **最多一次**。补播会清掉上一遍的样本（`position_advance` 要求位置单调），但
    上一遍的统计如实写进 `run.sampling`，报告不隐瞒。

    补播闸门用「本遍**最后观测到的状态**」而不是超时那一刻的快照（见
    [`pass_controls_hidden`]）：CI run 47115243656 就是快照 `hidden=false`、下一拍
    样本 `controls_visible=false`，旧闸门因此拒绝补播，把已经恢复的现场判成红。

    但闸门不能把「控制层永不隐藏」这种真回归盖住：每遍额外记
    `controls_hidden_before_tail`，会话级结论落在 `sampling.autohide_before_tail`，
    由 `evidence.evaluate` 的 `controls_autohide` 单独判红。

    没有做「位置已进尾段就少取那几张注定撞片尾的临界样本」：那时这一遍通常只差
    0～1 张，省下的一次窗口回读（实测 ≈1.1s）抵不上风险——闸门的第二个观测来源正是
    这几张样本，跳过它们会让「超时快照漏拍」的现场无从补播。尾部浪费已经被
    [`capture_pass`] 的 `duration - TAIL_MARGIN` 早停限死在 1～2 张以内。
    """
    client = session.client
    assert client is not None
    # 直接用会话里的列表：中途失败时这些样本要进失败报告。
    samples = session.samples
    sampling = session.sampling
    passes: list[dict] = sampling.setdefault("passes", [])
    sampling.setdefault("replayed", False)
    expect = palette_expect(manifest)
    duration_ms = int(manifest["duration_ms"])
    index = 0
    replays = 0
    autohide_before_tail = False
    while True:
        controls = wait_controls_hidden(client, now=now, sleep=sleep)
        collected = capture_pass(session, manifest, first_index=index)
        index += len(collected)
        samples.extend(collected)
        verified, rejected = evidence.color_verified(collected, expect)
        enough = len(verified) >= evidence.MIN_VERIFIED_SAMPLES
        # 补播只在「同一条件下可能变好」时做：控制层确实隐藏过（否则第二遍面对的
        # 是完全一样的遮挡），且还没补过。「隐藏过」看本遍最后观测到的状态（
        # `controls.hidden` 或任一样本的 `controls_visible=false`），不是超时那刻
        # 的快照——CI run 47115243656 就是快照看不到、下一拍样本里已经隐藏。
        hidden_now = pass_controls_hidden(controls, collected)
        hidden_early = pass_hidden_before_tail(controls, collected, duration_ms)
        autohide_before_tail = autohide_before_tail or hidden_early
        replay_now = replays < MAX_REPLAYS and hidden_now and not enough
        passes.append({
            "controls": controls,
            "controls_hidden": hidden_now,
            "controls_hidden_before_tail": hidden_early,
            "samples": len(collected),
            "positions_ms": [sample["position_ms"] for sample in collected],
            "color_verified": len(verified),
            "phases": sorted({item["phase"] for item in verified}),
            "rejected": rejected[:4],
            "kept": not replay_now,
        })
        if not replay_now:
            break
        replays += 1
        sampling["replayed"] = True
        sampling["replay_reason"] = (
            f"第 {len(passes)} 遍只拿到 {len(verified)} 个四象限可判定样本"
            f"（需要 ≥{evidence.MIN_VERIFIED_SAMPLES}，素材只有 "
            f"{int(manifest['duration_ms']) / 1000:.0f}s）；用产品自己的起播入口"
            f"从头再放一次（`play` + `resume: 0`），以补 {MAX_REPLAYS} 次为限。")
        # 位置必须单调（`position_advance` 判据）：上一遍的样本不进最终证据，
        # 它们的统计已经写进 `sampling.passes`。
        del samples[:]
        restart_playback(session, manifest, now=now, sleep=sleep)
    sampling["samples"] = len(samples)
    # 显式检查的材料：至少有一遍在片尾之前观测到控制层真的自动隐藏过。没有的话就是
    # 「3s 无输入隐藏」失效（或被 UI 盖住的那一刻永远没隐藏），不能因为补播后颜色
    # 对上了就算通过（`evidence.evaluate` 的 `controls_autohide`）。
    sampling["autohide_before_tail"] = autohide_before_tail
    if not autohide_before_tail:
        sampling["autohide_reason"] = (
            "没有任何一遍在片尾之前观察到控制层自动隐藏（等隐藏的轮询均超时，样本里"
            "也都是 controls_visible=true）：3s 无输入自动隐藏失效，或下半部一直"
            "被 UI 盖住。颜色对得上也不能算通过。")
    return samples


# ---- 报告里的公共小节（成功 / 失败报告共用同一份 schema） ----
def platform_section() -> dict:
    return {
        "system": platform_mod.system(),
        "release": platform_mod.release(),
        "display": display_kind(),
        "evidence": "nova-window-readback",
    }


def binary_section(capability_info: dict) -> dict:
    probe = capability_info.get("binary") or {}
    return {
        "version": probe.get("version", ""),
        "sha256": probe.get("sha256", ""),
        # 二进制路径不导出（含用户名 / 安装位置）。
        "path_scrubbed": "<packaged binary>",
    }


def isolation_section(session: "Session") -> dict:
    """子进程的关键路径是否都在临时根里（两侧都 resolve，见 `canonical_root`）。"""
    child_env = session.app_env
    workroot = session.workroot

    def inside(name: str) -> bool:
        value = child_env.get(name, "")
        try:
            return pathlib.Path(value).resolve().is_relative_to(workroot)
        except (OSError, ValueError):
            return False

    return {
        "data_dir_within_workroot": inside("NOVA_DATA_DIR"),
        "socket_mode": session.socket_mode,
        "base_url_is_loopback": urlsplit(session.base_url).hostname
        in ("127.0.0.1", "::1", "localhost"),
        "credentials": child_env.get("NOVA_CREDENTIALS", ""),
        "home_within_workroot": inside("HOME") and inside("XDG_DATA_HOME"),
        "temp_within_workroot": inside("TMPDIR"),
    }


def expect_section(manifest: dict) -> dict:
    return {
        "user": USER_NAME,
        "item_id": ITEM_ID,
        "library_id": LIBRARY_ID,
        "video": [manifest["width"], manifest["height"]],
        "clip_bytes": manifest["bytes"],
        "clip_sha256": manifest["sha256"],
        "phase_ms": manifest["phase_ms"],
        "palette": manifest["palette"],
    }


def failure_report(session: "Session", reason: str, capability_info: dict,
                   manifest: dict, started: float) -> dict:
    """证据不通过时的结构化报告：**同一份 schema**，只是 `verdict.passed=false`。

    与成功报告的差别只有两处：`run.failure`（Windows 报告里已有同名字段）与顶层
    `diagnostics`（白名单诊断）。两者都在 `PUBLIC_KEYS` 里显式列出。
    """
    diagnostics = failure_diagnostics(session)
    return {
        "schema": REPORT_SCHEMA,
        "verdict": {
            "schema": evidence.SCHEMA,
            "passed": False,
            "checks": [{"id": f"stage_{session.stage}", "ok": False,
                        "detail": reason}],
            "reasons": [reason],
            "summary": {},
        },
        "run": {
            "schema": REPORT_SCHEMA,
            "binary": binary_section(capability_info),
            "platform": platform_section(),
            "isolation": isolation_section(session),
            "elapsed_s": round(time.monotonic() - started, 1),
            "sampling": session.sampling,
            "failure": {"stage": session.stage, "reason": reason},
        },
        "fixture": session.collect_fixture_summary(),
        "samples": session.samples,
        "expect": expect_section(manifest),
        "app_log_tail": diagnostics["app_log_tail"],
        "diagnostics": diagnostics,
    }


def render_failure(args: argparse.Namespace, session: "Session", reason: str,
                   capability_info: dict, manifest: dict,
                   started: float) -> str:
    """失败时打到 stderr 的文本：白名单 JSON + 可读摘要。

    顺序刻意是「先自检、再写盘、再打印」：

    1. 报告先按白名单重建、序列化，过一次 `assert_exportable`——不通过就整份丢掉，
       只输出类别标签（fail closed，既不写文件也不打印原文）；
    2. 打印文本（JSON + 摘要）再过一次 `mask` 与 `_export_hits`，命中同样整份丢掉；
    3. 只有前两步都过硬之后才写 `--report`，失败报告也不会成为泄漏渠道。
    """
    secret_pairs = [("fixture_password", session.password),
                    ("fixture_token", session.token_value)]
    try:
        report = failure_report(session, reason, capability_info, manifest, started)
        public = public_report(report)
        serialized = json.dumps(public, ensure_ascii=False, indent=2) + "\n"
        assert_exportable(serialized, secret_pairs)
    except SensitiveReport as error:
        return _refusal(reason, str(error))

    notes: list[str] = []
    report_path: pathlib.Path | None = None
    if args.report:
        candidate = pathlib.Path(args.report).expanduser().resolve()
        if candidate.is_relative_to(session.workroot):
            notes.append("--report 指向临时目录：已跳过（跑完一定会被清理）")
        else:
            report_path = candidate

    diagnostics = public.get("diagnostics") or {}
    payload = {
        "ok": False,
        "error": reason,
        "report": str(report_path) if report_path else None,
        "diagnostics": diagnostics,
    }
    text = json.dumps(payload, ensure_ascii=False, indent=2) + "\n"
    text += build_failure_console(diagnostics)
    text = mask(text, session.workroot, session.secrets())
    if hits := _export_hits(text, secret_pairs):
        return _refusal(reason, "、".join(hits))

    if report_path is not None:
        try:
            report_path.parent.mkdir(parents=True, exist_ok=True)
            report_path.write_text(serialized, encoding="utf-8")
        except OSError as error:
            notes.append(f"失败报告写不出去：{type(error).__name__}")
    for note in notes:
        text += f"  note: {note}\n"
    return text


def _refusal(reason: str, labels: str) -> str:
    """诊断自检没过：只回失败原因与类别标签，不带任何诊断内容。"""
    return json.dumps({"ok": False, "error": reason,
                       "diagnostics_refused": labels},
                      ensure_ascii=False, indent=2) + "\n"


def run_smoke(args: argparse.Namespace) -> tuple[dict, str]:
    binary = pathlib.Path(args.binary).expanduser().resolve()
    capability_info = capability(str(binary))
    if not capability_info["supported"]:
        raise Blocked("；".join(capability_info["reasons"]))
    manifest = json.loads(MANIFEST.read_text(encoding="utf-8"))
    if sha256_file(CLIP) != manifest["sha256"]:
        raise SetupError("签入的 clip.mp4 与 manifest 的 sha256 不一致（素材被改过？）")
    if args.work_dir:
        workroot = pathlib.Path(args.work_dir).expanduser().resolve()
        if workroot.exists() and any(workroot.iterdir()):
            raise SetupError(f"--work-dir 必须为空目录：{workroot.name}")
        workroot.mkdir(parents=True, exist_ok=True)
        # 套一层，避免把调用方目录当成临时根删掉。
        workroot = pathlib.Path(tempfile.mkdtemp(prefix="run-", dir=workroot))
    else:
        workroot = make_workroot()
    os.chmod(workroot, 0o700)
    try:
        validate_socket_path(workroot / SOCKET_NAME)
    except SetupError:
        shutil.rmtree(workroot, ignore_errors=True)
        raise
    try:
        session = Session(binary, workroot)
    except BaseException:
        shutil.rmtree(workroot, ignore_errors=True)
        raise
    started = time.monotonic()
    app_log = workroot / "app.log"
    try:
        session.start_fixture()
        session.start_app()
        client = session.client
        assert client is not None
        client.must({"cmd": "resize", "width": 1280, "height": 720})
        # 诊断增强（best effort）：把 `nova_playback_mpv` 的过滤降到 debug。产品里
        # 「设置 x 失败 / 命令 x 失败 / 抑制的 mpv 日志」都只在 debug 出，macOS 上
        # 不支持的 mpv 选项正是从这类行看出来的。命令被拒绝也不影响证据（不看回包）。
        client.call({"cmd": "log", "level": "debug", "target": "nova_playback_mpv"})
        session.note_stage("login")
        login(client, session.base_url)
        connect_account(client, session.password)
        session.note_stage("catalog")
        catalog = wait_catalog(client)
        entry = next((item for item in catalog["items"]
                      if item.get("id") == ITEM_ID), None)
        if entry is None:
            raise SetupError("夹具条目没有出现在 Nova 的缓存里："
                             f"实际 id={[item.get('id') for item in catalog['items']]}")
        session.note_stage("play")
        client.must({"cmd": "play", "item": ITEM_ID})
        wait_playing(session, [manifest["width"], manifest["height"]])
        session.note_stage("session")
        fixture_probe = probe_fixture_auth(session.base_url)
        session.note_stage("capture")
        samples = capture_samples(session, manifest)
        session.note_stage("evidence")
        # 收尾：Esc 结束会话（产品自己上报 Stopped），再退出。
        client.call({"cmd": "key", "key": "Escape"})
        time.sleep(0.5)
        client.call({"cmd": "quit"})
        session.stop_app()
        session.stop_fixture()

        fixture = session.fixture_summary
        if not fixture:
            raise SetupError("夹具没有返回 summary（会话 / 拉流计数缺失）")
        # 落盘产物可能有产品自己的日志 / DB / 缓存 / 截图；凭据只在内存里比对。
        log_tail = session.redact(tail_text(app_log, 4000))
        secret_pairs = [("fixture_password", session.password),
                        ("fixture_token", session.token_value)]
        leaks = scan_tree(workroot, secret_pairs)
        leaks["complete"] = not leaks["unreadable"]
        if leaks["hits"]:
            # 命中即视为泄漏：整个临时根目录都不留（也不允许导出原始报告）。
            shutil.rmtree(workroot, ignore_errors=True)

        run = {
            "schema": REPORT_SCHEMA,
            "binary": binary_section(capability_info),
            "platform": platform_section(),
            "isolation": isolation_section(session),
            "fixture_probe": fixture_probe,
            "leaks": leaks,
            "sampling": session.sampling,
            "elapsed_s": round(time.monotonic() - started, 1),
        }
        expect = expect_section(manifest)
        verdict = evidence.evaluate(run, fixture, samples, expect)
        report = {
            "schema": REPORT_SCHEMA,
            "verdict": verdict,
            "run": run,
            "fixture": fixture,
            "samples": samples,
            "expect": expect,
            "app_log_tail": log_tail if not verdict["passed"] else "",
        }
        # 显式白名单 + 导出前自检：任何原值命中都拒绝写 / 拒绝打印（fail closed）。
        public = public_report(report)
        serialized = json.dumps(public, ensure_ascii=False, indent=2) + "\n"
        assert_exportable(serialized, secret_pairs)

        console = build_console(public)
        console = mask(console, workroot, session.secrets())
        assert_exportable(console, secret_pairs)

        report_path: pathlib.Path | None = None
        if args.report:
            report_path = pathlib.Path(args.report).expanduser().resolve()
            if report_path.is_relative_to(workroot):
                raise SetupError("--report 不能写进临时目录（跑完一定会被清理）")
            report_path.parent.mkdir(parents=True, exist_ok=True)
            try:
                report_path.write_text(serialized, encoding="utf-8")
            except OSError as error:
                raise SetupError(
                    f"报告写不出去：{type(error).__name__}") from None
        # 控制台最后一行只放调用方给的路径；同样过一遍脱敏与自检。
        console += (f"evidence: {report_path}\n" if report_path
                    else "evidence: 未导出（只打印本摘要）\n")
        console = mask(console, workroot, session.secrets())
        if secret_hits := _export_hits(console, secret_pairs):
            if report_path is not None:
                report_path.unlink(missing_ok=True)
            raise SensitiveReport(
                "导出被拒绝：控制台输出含敏感值（" + ", ".join(secret_hits)
                + "）；未写入任何文件。")
        return public_report(public), console
    except (Blocked, SetupError, debug_client.DebugError, TimeoutError) as error:
        # 在 close() 清掉会话之前脱敏：错误路径也不能把凭据样式的日志尾部带出去。
        reason = session.redact(str(error))
        failure: BaseException = type(error)(reason)
        if isinstance(error, (debug_client.DebugError, TimeoutError)):
            # 已经驱动过产品：这是「证据不通过」(exit 1)。先把产品停掉、把夹具
            # summary 收上来，再生成诊断（日志尾部 / 最后一份 metrics / mpv 分类）。
            session.stop_app()
            session.collect_fixture_summary()
            text = render_failure(args, session, reason, capability_info,
                                  manifest, started)
            failure.payload_text = text  # type: ignore[attr-defined]
        raise failure from None
    except OSError as error:
        raise SetupError(session.redact(
            f"{type(error).__name__}: {error}")) from None
    finally:
        session.close()


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(
        prog="nova-smoke",
        description="Nova 原生冒烟：私有 loopback Jellyfin + 最终包窗口内像素证据")
    sub = parser.add_subparsers(dest="command", required=True)

    cap = sub.add_parser("capability", help="报告当前机器能否给出窗口内像素证据")
    cap.add_argument("--binary", default=os.environ.get("NOVA_SMOKE_BINARY", ""))

    run = sub.add_parser("run", help="跑一次冒烟（需要能建窗口的会话）")
    run.add_argument("--binary", required=True, help="最终包里的 nova-desktop")
    run.add_argument("--work-dir", default="",
                     help="在空目录里建本次的临时根（跑完只删这个子目录）")
    run.add_argument("--report", default="",
                     help="把白名单证据 JSON 写到这个路径（不得在临时目录内）")

    args = parser.parse_args(argv)
    if args.command == "capability":
        info = capability(args.binary or None)
        print(json.dumps(info, ensure_ascii=False, indent=2))
        return EXIT_PASS if info["supported"] else EXIT_BLOCKED

    def redacted(error: BaseException) -> str:
        session = _ACTIVE["session"]
        text = str(error)
        if session is not None:
            return session.redact(text)
        # 没有活动会话也要过一遍凭据样式（异常可能带着产品日志里的 URL / 头）。
        return mask(text, pathlib.Path("<no-session>"), [])

    try:
        _public, console = run_smoke(args)
    except SensitiveReport as error:
        print(json.dumps({"ok": False, "refused": True,
                          "reason": redacted(error)}, ensure_ascii=False, indent=2),
              file=sys.stderr)
        return EXIT_EVIDENCE
    except Blocked as error:
        print(json.dumps({"ok": False, "blocked": True,
                          "reason": redacted(error)}, ensure_ascii=False, indent=2),
              file=sys.stderr)
        return EXIT_BLOCKED
    except SetupError as error:
        print(json.dumps({"ok": False, "setup_error": True,
                          "reason": redacted(error)}, ensure_ascii=False, indent=2),
              file=sys.stderr)
        return EXIT_SETUP
    except (debug_client.DebugError, TimeoutError) as error:
        # 证据不通过：`run_smoke` 已经在会话还活着时生成了脱敏诊断（含产品日志尾部 /
        # 最后一次 metrics / mpv 错误类别），并已过 mask + assert_exportable。
        payload = getattr(error, "payload_text", "")
        if payload:
            print(payload, end="", file=sys.stderr)
        else:
            print(json.dumps({"ok": False, "error": redacted(error)},
                             ensure_ascii=False, indent=2), file=sys.stderr)
        return EXIT_EVIDENCE
    except OSError as error:
        print(json.dumps({"ok": False, "setup_error": True,
                          "reason": f"{type(error).__name__}: {redacted(error)}"},
                         ensure_ascii=False, indent=2), file=sys.stderr)
        return EXIT_SETUP
    except Exception as error:  # noqa: BLE001 - fail closed，不打印 traceback / 原值
        print(json.dumps({"ok": False, "setup_error": True,
                          "reason": f"{type(error).__name__}: {redacted(error)}"},
                         ensure_ascii=False, indent=2), file=sys.stderr)
        return EXIT_SETUP

    print(console, end="")
    verdict = _public.get("verdict") or {}
    return EXIT_PASS if verdict.get("passed") else EXIT_EVIDENCE


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
