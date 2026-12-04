// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 播放页缓冲转圈（官方 `.nf-loading-spinner`）。
//!
//! 官方播放器样式表原文：
//!
//! ```css
//! .nf-loading-spinner{animation:load_spinner .9s linear infinite;
//!   background-image:url(https://assets.nflxext.com/en_us/pages/wiplayer/site-spinner.png);…}
//! .PlayerSpinner--container,.nf-loading-spinner{height:7vh;min-height:5rem;min-width:5rem;width:7vh}
//! @keyframes load_spinner{0%{transform:rotate(0deg)}50%{transform:rotate(180deg)}to{transform:rotate(1turn)}}
//! ```
//!
//! 钉住的事实：缓冲中（含起播超过 400ms 的 `Opening`，上层同样置 `buffering`）出现**居中的
//! 红色转圈**，尺寸 `max(7vh, 5rem)`、0.9 秒一圈匀速顺时针；不缓冲时整个元素不存在（不在
//! 后台空转重绘）；不再有“缓冲中…”文字角标；首帧前的“视频画面”占位在转圈期间让位。
//!
//! 注意：
//! - testing backend 的软件光栅器 `rotate` 是空实现（`i-slint-renderer-software`
//!   `TODO (#6068)`），所以像素断言看的是 0° 姿态的弧；旋转角由几何探针单独断言；
//! - 本仓库不开 Slint 调试信息，`ElementHandle` 查不到元素，存在性 / 方框走 `AppWindow`
//!   上的探针（与 `player_overlay_geometry.rs` 同一做法）。

mod common;

use std::time::Duration;

use common::{detail_view, init_backend, player_view};
use nova_ui::{App, AppWindow, Page, PlayerView};
use slint::ComponentHandle;

fn player_app(width: f32, height: f32, view: &PlayerView) -> App {
    init_backend();
    let app = App::new_with(AppWindow::new().unwrap());
    app.ui()
        .window()
        .set_size(slint::LogicalSize::new(width, height));
    app.set_detail(&detail_view());
    app.open_detail("dune");
    app.play("dune");
    assert_eq!(app.page(), Page::Player, "应先切到播放页");
    app.set_player(view);
    app.ui().show().expect("显示窗口");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(260));
    app
}

/// 转圈方框（窗口坐标 x, y, 边长）；不显示时为 `None`。
fn spinner_box(app: &App) -> Option<(f32, f32, f32)> {
    let ui = app.ui();
    ui.get_player_spinner_shown().then(|| {
        (
            ui.get_player_spinner_x(),
            ui.get_player_spinner_y(),
            ui.get_player_spinner_size(),
        )
    })
}

/// 方框内的“官方红”覆盖量（官方 site-spinner.png 的不透明像素是 (229, 9, 20) 一色）。
///
/// 返回 (覆盖像素当量, 方框像素数)。小窗口下弧只有 2–3px 宽、大半是抗锯齿边缘，
/// 所以按黑底上的红色强度 `(r - max(g, b)) / 220` 累加，而不是数“纯红”像素。
fn red_coverage(app: &App, x: f32, y: f32, size: f32) -> (f32, usize) {
    let snapshot = app.ui().window().take_snapshot().expect("无头快照");
    let width = snapshot.width();
    let height = snapshot.height();
    let mut red = 0f32;
    let mut area = 0usize;
    for py in y.max(0.0) as u32..((y + size) as u32).min(height) {
        for px in x.max(0.0) as u32..((x + size) as u32).min(width) {
            let p = snapshot.as_slice()[(py * width + px) as usize];
            area += 1;
            let chroma = f32::from(p.r) - f32::from(p.g.max(p.b));
            red += (chroma / 220.0).clamp(0.0, 1.0);
        }
    }
    (red, area)
}

/// 官方 `html.watch-video-root{font-size}` 断点表（rem 基数）。
fn watch_rem(width: f32, height: f32) -> f32 {
    if width <= 640.0 {
        5.3
    } else if width <= 854.0 {
        6.0
    } else if width <= 960.0 {
        6.6
    } else if width <= 1024.0 {
        7.2
    } else if width <= 1152.0 {
        8.0
    } else if width <= 1280.0 || height <= 720.0 {
        9.0
    } else {
        10.0
    }
}

#[test]
fn buffering_shows_a_centered_spinner_sized_like_netflix() {
    for (width, height) in [
        (800.0, 600.0),
        (1280.0, 720.0),
        (1280.0, 800.0),
        (1920.0, 1080.0),
        (640.0, 360.0),
    ] {
        let app = player_app(width, height, &player_view().with_buffering(true));
        let (x, y, size) =
            spinner_box(&app).unwrap_or_else(|| panic!("{width}x{height}：缓冲中必须显示转圈"));
        let expected = (height * 0.07).max(5.0 * watch_rem(width, height));
        assert!(
            (size - expected).abs() < 0.6,
            "{width}x{height}：边长应为 max(7vh, 5rem)={expected}，实际 {size}"
        );
        let cx = x + size / 2.0;
        let cy = y + size / 2.0;
        assert!(
            (cx - width / 2.0).abs() < 0.6 && (cy - height / 2.0).abs() < 0.6,
            "{width}x{height}：转圈应居中，实际中心 ({cx}, {cy})"
        );
    }
}

#[test]
fn no_spinner_and_no_text_badge_when_not_buffering() {
    let app = player_app(1280.0, 800.0, &player_view());
    assert!(spinner_box(&app).is_none(), "不缓冲时不许有转圈");
    // 不缓冲时画面中央不许出现红色（没有残留的静止弧）。
    let (red, _) = red_coverage(&app, 600.0, 360.0, 80.0);
    assert!(red < 0.5, "不缓冲时中央出现了红色像素：{red}");

    // 旧的“缓冲中…”文字角标在右上角（`player-gutter` 处）：黑底画面上那里不许再有亮像素。
    let app = player_app(1280.0, 800.0, &player_view().with_buffering(true));
    let snapshot = app.ui().window().take_snapshot().expect("无头快照");
    let width = snapshot.width();
    let mut bright = 0usize;
    for y in 60..120u32 {
        for x in (width - 240)..(width - 60) {
            let p = snapshot.as_slice()[(y * width + x) as usize];
            if u32::from(p.r) + u32::from(p.g) + u32::from(p.b) > 3 * 96 {
                bright += 1;
            }
        }
    }
    assert_eq!(
        bright, 0,
        "官方只有转圈、没有文字：右上角不许再有“缓冲中…”角标"
    );
}

#[test]
fn spinner_turns_clockwise_once_every_900ms() {
    let app = player_app(1280.0, 800.0, &player_view().with_buffering(true));
    let start = app.ui().get_player_spinner_rotation();
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(225));
    let quarter = app.ui().get_player_spinner_rotation();
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(675));
    let full = app.ui().get_player_spinner_rotation();

    let delta = |a: f32, b: f32| (b - a).rem_euclid(360.0);
    assert!(
        (delta(start, quarter) - 90.0).abs() < 1.0,
        "225ms 应转 90°（0.9s 一圈、匀速），实际 {start} → {quarter}"
    );
    assert!(
        delta(start, full).min(360.0 - delta(start, full)) < 1.0,
        "900ms 应正好回到起点，实际 {start} → {full}"
    );
}

#[test]
fn spinner_is_netflix_red_on_screen() {
    for (width, height) in [(1280.0, 800.0), (800.0, 600.0), (1920.0, 1080.0)] {
        let app = player_app(width, height, &player_view().with_buffering(true));
        let (x, y, size) = spinner_box(&app).expect("缓冲中必须显示转圈");
        let (red, area) = red_coverage(&app, x, y, size);
        let ratio = red / area as f32;
        // 官方弧覆盖约 1152/22500 = 5.1% 的方框面积；[3.5%, 7%] 既能判定“确实画出来了”，
        // 也挡住“画成实心圆 / 整圈 / 只剩一点”的反向错误。
        assert!(
            (0.035..=0.07).contains(&ratio),
            "{width}x{height}：转圈方框内红色覆盖 {red:.1}/{area} = {:.2}% 不在 3.5–7%",
            ratio * 100.0
        );
    }
}

#[test]
fn placeholder_gives_way_to_the_spinner_before_the_first_frame() {
    let app = player_app(1280.0, 800.0, &player_view());
    assert!(
        app.ui().get_player_placeholder_visible(),
        "无画面、不缓冲时保留“视频画面”占位"
    );
    let app = player_app(1280.0, 800.0, &player_view().with_buffering(true));
    assert!(
        !app.ui().get_player_placeholder_visible(),
        "起播转圈期间（官方是黑底 + 转圈）不叠“视频画面”占位字"
    );
}
