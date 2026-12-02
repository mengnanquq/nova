"""单测用的「好证据」构造器。"""

from __future__ import annotations

import copy

PALETTE = [
    {"name": "R", "rgb": [220, 40, 40]},
    {"name": "G", "rgb": [40, 200, 60]},
    {"name": "B", "rgb": [40, 80, 220]},
    {"name": "W", "rgb": [235, 235, 235]},
]
PHASE_MS = 2000
DURATION_MS = 10000
VIDEO = [640, 360]


def expected_colors(phase: int) -> dict:
    names = [entry["name"] for entry in PALETTE]
    return {
        "TL": names[phase % 4],
        "TR": names[(phase + 1) % 4],
        "BL": names[(phase + 2) % 4],
        "BR": names[(phase + 3) % 4],
    }


def sample(position_ms: int, *, phase_ok: bool = True) -> dict:
    phase = (position_ms // PHASE_MS) % 4
    expected = expected_colors(phase)
    colors = {}
    classified = {}
    for name, color_name in expected.items():
        entry = next(item for item in PALETTE if item["name"] == color_name)
        colors[name] = list(entry["rgb"])
        classified[name] = {"name": color_name, "best": 1.0,
                            "second": 100.0, "ok": True}
    if not phase_ok:
        # 把 TL 换成一个错误但可分类的颜色。
        wrong = "B" if expected["TL"] != "B" else "W"
        colors["TL"] = list(next(item for item in PALETTE
                                 if item["name"] == wrong)["rgb"])
        classified["TL"]["name"] = wrong
    return {
        "t_offset_ms": position_ms,
        "position_ms": position_ms,
        "phase": phase,
        "phase_usable": 300 <= position_ms % PHASE_MS <= PHASE_MS - 300,
        "window": [800, 600],
        "video": list(VIDEO),
        "capture": "printwindow",
        "foreground_owned": True,
        "nonblack_ratio": 0.42,
        "mean_luma": 88.2,
        "variance": 910.5,
        "unique_colors": 24,
        "colors": colors,
        "classified": classified,
        "capture_ok": True,
    }


def good_samples() -> list[dict]:
    return [sample(3600), sample(5600), sample(7600), sample(8600)]


def good_fixture() -> dict:
    return {
        "clip": {
            "sha256": "a" * 64,
            "bytes": 21958,
            "served_bytes": 21958,
            "coverage": 1.0,
            "requests": 3,
            "range_requests": 3,
            "auth_header_requests": 3,
            "auth_query_requests": 0,
        },
        "auth": {"successes": 1, "failures": 0, "token_rejections": 2},
        "sessions": {
            "started": [{"item_id": "smoke-item-0001", "position_ms": 0,
                         "paused": False, "play_session_present": True}],
            "progress": [
                {"item_id": "smoke-item-0001", "position_ms": 1200,
                 "paused": True, "play_session_present": True},
                {"item_id": "smoke-item-0001", "position_ms": 1200,
                 "paused": False, "play_session_present": True},
                {"item_id": "smoke-item-0001", "position_ms": 8200,
                 "paused": False, "play_session_present": True},
            ],
            "stopped": [{"item_id": "smoke-item-0001", "position_ms": 9200,
                         "paused": False, "play_session_present": True}],
        },
        "catalog": {"libraries": 1, "entries": 1, "entry_lookups": 1,
                    "views": 1, "items": 2},
    }


def good_run() -> dict:
    return {
        "binary": {"version": "nova-desktop 0.1.0", "sha256": "b" * 64},
        "platform": {
            "system": "Windows",
            "session_id_nonzero": True,
            "interactive_desktop": True,
            "opengl_dll": True,
            "capture_method": "printwindow",
            "input_method": "postmessage",
            "desktop_capture_used": False,
            "foreground_verified": True,
        },
        "isolation": {
            "data_dir_within_workroot": True,
            "home_within_workroot": True,
            "temp_within_workroot": True,
            "credentials": "memory",
            "env_scrubbed": True,
            "debug_socket_used": False,
            "base_url_loopback": True,
            "inherited_nova_env": False,
        },
        "window": {
            "pid_owned": True,
            "hwnd_is_desktop": False,
            "foreground_owned": True,
            "focus_owned": True,
            "capture_failures": 0,
            "client": [800, 600],
        },
        "fixture_probe": {"rejected_unauthenticated": True},
        "leaks": {"files": ["app.log"], "scanned_files": 2, "unreadable": [],
                  "complete": True, "hits": [], "artifacts_removed": []},
        "elapsed_s": 20.0,
    }


def good_expect() -> dict:
    return {
        "item_id": "smoke-item-0001",
        "library_id": "smoke-lib-movies",
        "video": list(VIDEO),
        "phase_ms": PHASE_MS,
        "palette": copy.deepcopy(PALETTE),
        "duration_ms": DURATION_MS,
        "clip_bytes": 21958,
        "clip_sha256": "a" * 64,
    }
