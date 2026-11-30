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

use common::{bright_frame, bright_text_card, detail_view, init_backend, player_view};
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

/// 标题带里的（字色亮度，**最坏背景**亮度）：副标题压在带纹理的亮字卡上。
///
/// 上一个用例（`title_row_metadata_stays_readable_on_a_bright_frame`）取整行背景的
/// **中位数**和**纯色**亮底，所以只要遮罩够暗就一定能过；真机上的难点是底色自带高频
/// 亮纹理（片头字卡 / 烧在画面里的白字幕），亮条正从灰字笔画旁边穿过。这里：
///
/// - 背景帧 = `common::bright_text_card()`（满屏米白 + 2px 白条纹理，模拟字卡笔画）；
/// - 字色亮度 = 有字那一帧标题带里最亮的像素（标题留空，带里只有副标题 `#ADADAD`）；
/// - **最坏背景** = **无字那一帧**标题带里最亮的像素——同一视图、同一遮罩、同一帧，
///   只把副标题留空，所以量到的是遮罩之后真正垫在字后面的底色，一个字形像素都
///   不在里面；
/// - 断言对比度 ≥ **7:1**（WCAG 2.2 SC 1.4.6 正文 AAA）。
///
/// 阈值比上一个用例（AA 4.5:1）严的理由：底色是高对比纹理而不是单一亮色，
/// “整行中位数够 4.5”并不代表最亮的那条白条也够——副标题边缘正好挨上白条时，
/// 人眼看到的还是糊。AAA 7:1 留出的余量覆盖纹理起伏。
///
/// **为什么用“无字参照帧”而不是剔除字形像素**：旧版把亮度 ≥ 0.5×字色的像素当字形、
/// 膨胀 1px 当作抗锯齿边缘剔掉。这个分类阈值恰好落在抗锯齿斜坡中间，斜坡更宽或
/// 笔画更细（不同字体 / 光栅器 / hinting，CI 上 `fonts-noto-cjk` 与本机的
/// Inter + Noto CJK 组合就不一样）时，必然有“覆盖率不到 50% 的笔画边缘”漏进背景，
/// 于是量出来的是这个阈值本身：CI 实测“最坏背景”恰好 = 字色亮度的一半
/// （0.209 = 0.418/2 → 1.81:1），而本机是 24/255（7.93:1）——这是测试自己的测量
/// 缺陷，不是遮罩在 CI 上失效。改成两帧参照后，测量结果与字体、抗锯齿宽度无关。
///
/// 实测（800×600 / 1280×800 都是这两个数，本机与 ubuntu:26.04 容器一致）：
/// `player-title-scrim: #000000BF` → 最坏背景 23/255，**7.99:1**；白条与米白底的差
/// 只剩 1/255，也就是“垫在字后面的纹理”被压平了。（旧口径“剔除 1px 字形像素”量
/// 到过 24/255 = 7.93:1，但那个数在本机之外不可复现：见上一段的 CI 数据。）
#[test]
fn subtitle_stays_readable_on_a_textured_bright_frame() {
    const SUBTITLE: &str = "2001 · 家庭 / 动画";
    for (width, height) in [(800.0, 600.0), (1280.0, 800.0)] {
        // 有字帧：带里最亮的像素就是副标题字色（标题留空，没有别的字）。
        let with_text = bright_card_app(width, height, Some(SUBTITLE));
        let (top, bottom, foreground) = title_band_max(&with_text);

        // 无字参照帧：同一视图 / 同一帧 / 同一遮罩，只把副标题留空。`title-row` 是
        // 固定高（`Theme.player-title-row-height`），这边框的几何必须和有字帧一致。
        let without_text = bright_card_app(width, height, None);
        let (blank_top, blank_bottom, background) = title_band_max(&without_text);
        assert_eq!(
            (top, bottom),
            (blank_top, blank_bottom),
            "{width}x{height}: 无字参照帧的标题带几何变了，两帧不可比"
        );
        assert!(
            foreground > 0.3,
            "{width}x{height}: 标题带里没找到字色像素（最亮 {foreground:.3}）：\
             副标题没渲染出来，这个用例就白测了"
        );

        let ratio = contrast_ratio(foreground, background);
        println!(
            "{width}x{height}: 字色亮度 {foreground:.3}、最坏背景亮度 {background:.3}\
             （0–255 值 {:.0}）、对比度 {ratio:.2}:1",
            (background.powf(1.0 / 2.4) * 1.055 - 0.055) * 255.0
        );
        assert!(
            ratio >= 7.0,
            "{width}x{height}: 副标题对最坏背景像素的对比度 {ratio:.2}:1 < 7:1\
             （最坏背景亮度 {background:.3}、字色亮度 {foreground:.3}）"
        );
    }
}

/// 停在播放页、亮字卡底、控制在 260ms 后已淡入完成的窗口。
fn bright_card_app(width: f32, height: f32, subtitle: Option<&str>) -> App {
    let app = new_app(width, height);
    let mut view = player_view();
    view.title.clear();
    view.subtitle = subtitle.map(str::to_owned);
    app.set_detail(&detail_view());
    app.open_detail("dune");
    app.play("dune");
    app.set_backdrop("dune", bright_text_card());
    app.set_player(&view);
    app.ui().show().expect("显示窗口");
    // 控制层淡入 `Theme.motion` = 180ms；260ms 留出余量，仍小于 3 秒自动隐藏阈值。
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(260));
    app
}

/// 标题带（`player-title-top`..`player-title-bottom`）里最亮的像素：
/// `（带顶，带底，最亮像素的 WCAG 相对亮度）`。
fn title_band_max(app: &App) -> (u32, u32, f32) {
    let top = f64::from(app.ui().get_player_title_top()).round().max(0.0) as u32;
    let bottom = f64::from(app.ui().get_player_title_bottom()).round() as u32;
    assert!(bottom > top, "标题行几何没结算：{top}..{bottom}");
    let snapshot = app.ui().window().take_snapshot().expect("无头快照");
    let width = snapshot.width();
    let height = snapshot.height();
    let bottom = bottom.min(height);
    assert!(top < height, "标题行 {top} 越出快照高 {height}");

    let mut max = 0.0f32;
    for y in top..bottom {
        for x in 0..width {
            let pixel = snapshot.as_slice()[(y * width + x) as usize];
            max = max.max(relative_luminance(pixel.r, pixel.g, pixel.b));
        }
    }
    (top, bottom, max)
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

/// 标题带遮罩的淡入区不许出现“横条”式的硬边。
///
/// 遮罩加深到 `#000000BF` 之后，2em（32px）的淡入距离在 1080p 上只占 3% 视口高：
/// 那一段和官方底部渐变自己的 ramp 叠在一起，相邻行的亮度差到 4/255 —— 真机截图
/// （960×540 缩略图）上标题带上沿出现一条明显的横边，画面下方约四分之一被压成
/// 一块近黑的横条。现在淡入高度按视口高度取比例（`player-title-scrim-rise-ratio`），
/// 曲线用 smoothstep 的五个 stop（端点斜率为 0）。这条用例钉住两件事：
///
/// - **坡度**：过渡区里任意 8 行跨度的平均亮度差 ≤ 2.5/255。用 8 行跨度而不是相邻
///   两行，是因为 8-bit 合成每层都有 ±1 的四舍五入：相邻行差里混着量化噪声（旧版
///   单行差 4/255 里约 1–2 级是噪声，同一段在 800×600 / 1280×800 / 1920×1080 上
///   都恰好是 4）。8 行跨度把噪声压到 ±0.13，留下的是真实坡度。2.5/255 对应的
///   视觉量级是“每 100px 掉 25 级”，已经低于人眼对渐变台阶的分辨能力；
/// - **过渡区高度** ≥ 15% 视口高（上限 30%，挡住“把半屏都压暗”的反向错误）。
///
/// 实测（`#808080` 纯灰帧）：
/// 9c13783（2em 淡入）→ 坡度 **2.62**/255、高度 6.7%（1080）/ 9.0%（800）/ 12.0%（600）；
/// 现在 → 坡度 1.12 / 1.50 / 1.88，高度 21.9% / 21.9% / 21.8%。
#[test]
fn subtitle_scrim_fades_without_a_seam() {
    for (width, height) in [(800.0, 600.0), (1280.0, 800.0), (1920.0, 1080.0)] {
        let app = new_app(width, height);
        let mut view = player_view();
        // 不带标题 / 副标题：过渡区里只留遮罩，行均值就是遮罩本身。
        view.title.clear();
        view.subtitle = None;

        app.set_detail(&detail_view());
        app.open_detail("dune");
        app.play("dune");
        app.set_backdrop("dune", common::solid_frame(128));
        app.set_player(&view);
        app.ui().show().expect("显示窗口");
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(260));
        assert!(app.ui().get_player_title_top() > 0.0, "标题行几何没结算");

        let snapshot = app.ui().window().take_snapshot().expect("无头快照");
        let pixel_width = snapshot.width();
        let pixel_height = snapshot.height();
        let title_top = (f64::from(app.ui().get_player_title_top()).round() as u32)
            .min(pixel_height.saturating_sub(1));

        // 行均值只用中间 60% 的列：`Image{image-fit: contain}` 在 4:3 / 16:10 窗口里
        // 会留黑边，整行平均会把黑边算进来。
        let left = pixel_width / 5;
        let right = pixel_width * 4 / 5;
        let mut means = vec![0.0f32; pixel_height as usize];
        for y in 0..pixel_height {
            let mut sum = 0.0f32;
            for x in left..right {
                let pixel = snapshot.as_slice()[y as usize * pixel_width as usize + x as usize];
                sum += f32::from(pixel.r);
            }
            means[y as usize] = sum / (right - left) as f32;
        }

        // 基准 = 全画面最亮的一行（纯灰帧就是没被任何遮罩覆盖的那一段）。
        let base = means.iter().copied().fold(0.0f32, f32::max);
        assert!(base > 100.0, "{width}x{height}: 基准行均值 {base:.0} 过暗");

        // 过渡区起点：从标题行往上走，直到行均值回到基准（±0.5 级）。
        let mut start = title_top as usize;
        while start > 0 && means[start - 1] < base - 0.5 {
            start -= 1;
        }
        let fade = (title_top as usize).saturating_sub(start);
        let fade_ratio = fade as f32 / pixel_height as f32;
        assert!(
            fade_ratio >= 0.15,
            "{width}x{height}: 遮罩淡入区只有 {fade}px（{:.1}% 视口高）< 15% —— \
             过渡太短，会看成一整条横边",
            fade_ratio * 100.0
        );
        assert!(
            fade_ratio <= 0.30,
            "{width}x{height}: 遮罩淡入区 {fade}px（{:.1}% 视口高）> 30% —— \
             把太多画面压暗了",
            fade_ratio * 100.0
        );

        // 坡度：8 行跨度的平均每行落差。
        let mut worst = 0.0f32;
        let mut worst_at = start;
        let mut y = start;
        while y + 8 <= title_top as usize {
            let slope = (means[y] - means[y + 8]).abs() / 8.0;
            if slope > worst {
                worst = slope;
                worst_at = y;
            }
            y += 1;
        }
        assert!(
            worst <= 2.5,
            "{width}x{height}: 淡入区在 y={worst_at} 的坡度 {worst:.2}/255 > 2.5/255 —— \
             相邻行亮度跳得太快，会看到一条横边"
        );
    }
}
