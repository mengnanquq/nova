// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 没有 `Primary` 的条目：卡片上是服务端 `Thumb` / `Backdrop` 兜底图，按
//! `image-fit: cover` **居中裁进竖版海报槽**，不是整张缩小后加黑边。
//!
//! 兜底图都是 16:9，海报槽是 5:7（`Theme.poster-ratio-w/h`），所以这里用一张
//! 「左右两侧红 / 中间绿」的 16:9 图当输入，渲染后逐像素分类：
//!
//! - 绿：必须看得见（图真的画在卡上，不是首字母占位），且绿色区域就是海报槽
//!   本身（宽高比 5:7，没有黑边）；
//! - 红：两条竖条，位置落在「16:9 源图居中裁进 5:7」时**必然被裁掉**的那两侧
//!   （可见宽度只有源图的约 40%，即 x ∈ [0.30, 0.70]）。`contain`（缩小加黑边，
//!   整张图都在槽里）与 `fill`（拉伸）都会把红条留在槽内，所以只统计图区内的红
//!   就能同时钉住「按 cover 裁」与「裁的是中间」；界面别处（导航）的红在图区之外，
//!   不会误判。

mod common;

use std::time::Duration;

use common::{init_backend, library_view};
use nova_ui::{App, AppWindow, CardView, ImageKey};
use slint::{ComponentHandle, Rgba8Pixel, SharedPixelBuffer};

const W: f32 = 1280.0;
const H: f32 = 800.0;

/// 竖版海报槽的宽高比（`theme.slint` 的 `poster-ratio-w` / `-h`）。
const POSTER_RATIO: f64 = 5.0 / 7.0;

/// 16:9 的兜底图：两侧各有一段红色竖条（x ∈ [15%, 28%] 与 [72%, 85%]），其余绿色。
///
/// 居中裁进 5:7 只保留中间约 40% 的宽度（x ∈ [30%, 70%]）——全部落在绿色里，
/// 所以图区内一个红像素都不该有。
fn wide_fallback() -> slint::Image {
    let width = 640u32;
    let height = 360u32;
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
    let pixels = buffer.make_mut_slice();
    for y in 0..height {
        for x in 0..width {
            let fx = x as f32 / width as f32;
            let red_band = (0.15..0.28).contains(&fx) || (0.72..0.85).contains(&fx);
            let rgb = if red_band {
                [232, 32, 32]
            } else {
                [16, 196, 64]
            };
            pixels[(y * width + x) as usize] = Rgba8Pixel {
                r: rgb[0],
                g: rgb[1],
                b: rgb[2],
                a: 255,
            };
        }
    }
    slint::Image::from_rgba8(buffer)
}

fn is_green(pixel: &Rgba8Pixel) -> bool {
    pixel.g >= 140 && pixel.r <= 80 && pixel.b <= 110
}

fn is_red(pixel: &Rgba8Pixel) -> bool {
    pixel.r >= 170 && pixel.g <= 90 && pixel.b <= 90
}

#[test]
fn a_wide_fallback_poster_is_center_cropped_into_the_portrait_slot() {
    init_backend();
    let app = App::new_with(AppWindow::new().expect("创建窗口"));
    app.ui().set_window_w(W);
    app.ui().set_window_h(H);
    app.ui().window().set_size(slint::LogicalSize::new(W, H));

    let mut view = library_view();
    view.cards = vec![CardView::new("f1", "没有 Primary 的片子")];
    // 兜底图走的是**海报键**：`ImageSpec::from_key` 在没有 `Primary` 时把 Thumb /
    // Backdrop 的地址装进同一个键，界面这一侧看到的仍然是一张海报。
    app.set_image(&ImageKey::poster("f1"), wide_fallback());
    app.open_library(&view);
    // 入场动画（淡入 + 上浮）推到终态，否则量到的是中间帧。
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1000));

    let snapshot = app.ui().window().take_snapshot().expect("快照");
    let width = snapshot.width() as usize;
    let pixels = snapshot.as_slice();

    // 第一遍：绿色像素的包围盒 = 图区。
    let (mut left, mut top, mut right, mut bottom) = (usize::MAX, usize::MAX, 0usize, 0usize);
    let mut green = 0usize;
    for (index, pixel) in pixels.iter().enumerate() {
        if !is_green(pixel) {
            continue;
        }
        green += 1;
        let (x, y) = (index % width, index / width);
        left = left.min(x);
        top = top.min(y);
        right = right.max(x);
        bottom = bottom.max(y);
    }
    assert!(green > 0, "兜底图没有画出来（卡片还停在首字母占位）");

    // 第二遍：图区内的红。
    let red = (top..=bottom)
        .flat_map(|y| (left..=right).map(move |x| (x, y)))
        .filter(|&(x, y)| is_red(&pixels[y * width + x]))
        .count();
    assert_eq!(
        red, 0,
        "源图左右两侧的红出现在海报槽里：不是居中裁切（contain 会整张缩小后加黑边，fill 会拉伸）"
    );

    let bbox_w = (right - left + 1) as f64;
    let bbox_h = (bottom - top + 1) as f64;
    assert!(
        (bbox_w / bbox_h - POSTER_RATIO).abs() < 0.03,
        "图区应是 5:7 的海报槽（实测 {bbox_w}×{bbox_h}，比例 {:.3}）：有黑边就说明没铺满",
        bbox_w / bbox_h
    );
}
