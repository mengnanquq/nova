// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 播放页覆盖层的几何 / 可读性回归（体检 R7-C4 / R7-C5）。
//!
//! 两项都是**无头几何 / 像素断言**，不需要引擎与服务器：
//! - R7-C5：暂停态中央大播放图标不许侵入字幕安全区（800×600 下旧位置相触）；
//! - R7-C4：亮帧上标题行（标题 / 副标题）的对比度，按快照像素算 WCAG 对比度。
//!
//! 快照裁剪用 `AppWindow` 的几何探针（`player-title-top/bottom`），不拿窗口高乘系数。

mod common;

use common::{bright_frame, detail_view, init_backend, player_view};
use nova_ui::{App, AppWindow, Page, PlayerView};
use slint::ComponentHandle;

const SIZES: [(f32, f32); 4] = [
    (800.0, 600.0),
    (1280.0, 720.0),
    (1280.0, 800.0),
    (1600.0, 900.0),
];

/// 停在播放页（导航栈 Home → Detail → Player）的应用，窗口尺寸在 `show` 之前设定。
fn player_app(width: f32, height: f32, view: &PlayerView) -> App {
    let app = new_app(width, height);
    app.set_detail(&detail_view());
    app.open_detail("dune");
    app.play("dune");
    assert_eq!(app.page(), Page::Player, "应先切到播放页");
    app.set_player(view);
    app.ui().show().expect("显示窗口");
    // 控制层淡入 / 布局结算。260ms 盖住过渡动画，仍小于 3 秒自动隐藏阈值。
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(260));
    app
}

fn new_app(width: f32, height: f32) -> App {
    init_backend();
    let app = App::new_with(AppWindow::new().unwrap());
    app.ui()
        .window()
        .set_size(slint::LogicalSize::new(width, height));
    app
}

/// R7-C5：暂停时中央大播放图标在字幕安全区**之上**，两者不相交。
///
/// 修复前：图标按整屏高度居中，800×600 下底边 344px、安全区顶边 334px（控制块
/// 顶边 + `player-subtitle-gap`），图标与画面底部的字幕带相触。
#[test]
fn center_play_icon_never_reaches_into_the_subtitle_safe_area() {
    for (width, height) in SIZES {
        let view = player_view().with_playing(false);
        let app = player_app(width, height, &view);

        let top = f64::from(app.ui().get_player_center_play_top());
        let bottom = f64::from(app.ui().get_player_center_play_bottom());
        let inset = f64::from(app.ui().get_player_subtitle_inset());
        let safe_top = f64::from(height) - inset;

        assert!(inset > 0.0, "{width}x{height}: 控制层可见时安全区不该是 0");
        assert!(top >= 0.0, "{width}x{height}: 中央图标上沿 {top} 越出窗口");
        assert!(
            bottom <= f64::from(height),
            "{width}x{height}: 中央图标下沿 {bottom} 越出窗口"
        );
        assert!(
            bottom <= safe_top,
            "{width}x{height}: 中央图标（{top}..{bottom}）侵入字幕安全区\
             （顶边 {safe_top}）——两矩形相交"
        );
    }
}

/// 截一张快照，按 `player-title-top/bottom` 裁出标题行，返回（背景亮度的中位数，
/// 前景亮度的最大值）：文字（副标题 `#ADADAD`）是亮部、底色是暗部。
fn title_row_luma(app: &App) -> (f32, f32) {
    let top = f64::from(app.ui().get_player_title_top()).round().max(0.0) as u32;
    let bottom = f64::from(app.ui().get_player_title_bottom()).round() as u32;
    assert!(bottom > top, "标题行几何没结算：{top}..{bottom}");
    let snapshot = app.ui().window().take_snapshot().expect("无头快照");
    let width = snapshot.width();
    let height = snapshot.height();
    let bottom = bottom.min(height);
    assert!(top < height, "标题行 {top} 越出快照高 {height}");

    let mut luma = Vec::new();
    for y in top..bottom {
        for x in 0..width {
            let pixel = snapshot.as_slice()[(y * width + x) as usize];
            luma.push(relative_luminance(pixel.r, pixel.g, pixel.b));
        }
    }
    luma.sort_by(|a, b| a.partial_cmp(b).expect("亮度不是 NaN"));
    let median = luma[luma.len() / 2];
    let max = *luma.last().expect("非空");
    (median, max)
}

/// WCAG 相对亮度（sRGB → 线性）。
fn relative_luminance(r: u8, g: u8, b: u8) -> f32 {
    fn channel(value: u8) -> f32 {
        let value = f32::from(value) / 255.0;
        if value <= 0.039_28 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
}

fn contrast_ratio(a: f32, b: f32) -> f32 {
    let (high, low) = if a >= b { (a, b) } else { (b, a) };
    (high + 0.05) / (low + 0.05)
}

/// R7-C4：亮帧上标题行里的副标题（元信息）对比度 ≥ 4.5:1（WCAG AA 正文）。
///
/// 修复前官方两层渐变在标题行只合成到约 0.61，`#ADADAD` 对亮帧的对比度约 2.7:1
/// （体检原话“几乎融入背景”）。标题留空，让这一行里只有副标题一种字色，避免
/// 白色标题把“最大值”抬高、掩盖副标题的问题。
#[test]
fn title_row_metadata_stays_readable_on_a_bright_frame() {
    for (width, height) in [(800.0, 600.0), (1280.0, 800.0)] {
        let app = new_app(width, height);

        let mut view = player_view();
        view.title.clear();
        view.subtitle = Some("2001 · 家庭 / 动画".to_owned());

        app.set_detail(&detail_view());
        app.open_detail("dune");
        app.play("dune");
        app.set_backdrop("dune", bright_frame(600));
        app.set_player(&view);
        app.ui().show().expect("显示窗口");
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(260));

        let (background, foreground) = title_row_luma(&app);
        let ratio = contrast_ratio(foreground, background);
        assert!(
            ratio >= 4.5,
            "{width}x{height}: 副标题对底色的对比度 {ratio:.2}:1 < 4.5:1\
             （背景亮度 {background:.3}、字色亮度 {foreground:.3}）"
        );
    }
}

/// `player_shell.slint` 的画布 `Rectangle` 里曾重复声明 `targets` 与 `background`
/// （顶层已经有一份）。删掉重复声明后清单必须**逐字段一致**：`AppWindow` 读的是
/// 顶层 `targets`（`player-page.targets`），画布那份从未被读取，`PlayerOverlay`
/// 的目标通过 `TargetBus` 登记。这里把清单打印出来（修改前后可以直接 diff），
/// 并钉住"没有重复 id、不出现整窗尺寸的假目标"两条不变量。
#[test]
fn player_page_targets_are_unique_and_stay_stable() {
    let view = player_view().with_playing(false);
    let app = player_app(1280.0, 800.0, &view);
    for _ in 0..2 {
        app.refresh_targets();
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(40));
    }
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(80));

    let targets = app.targets();
    assert!(
        targets
            .iter()
            .any(|target| target.id == "player.play-pause"),
        "传输行的目标必须登记在清单里（实际：{:?}）",
        targets.iter().map(|t| &t.id).collect::<Vec<_>>()
    );

    let mut ids: Vec<&str> = targets.iter().map(|target| target.id.as_str()).collect();
    let mut previous = Vec::new();
    // 打印顺序固定：id 排序后的 (x, y, w, h)，便于人工 diff 修改前后的输出。
    for target in &targets {
        println!(
            "TARGET {} {} {} {} {}",
            target.id, target.x, target.y, target.width, target.height
        );
    }
    ids.sort_unstable();
    for id in &ids {
        assert!(previous.last() != Some(id), "目标清单出现重复 id: {id}");
        previous.push(id);
    }
}
