// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 顶栏右侧入口的锚定不变量（S4a 复审）。
//!
//! 修复前：搜索 / 设置两个控件虽然按 `show-*` 藏起来了，却仍留在左侧的
//! `HorizontalLayout` 里，各自吞掉一份 `Theme.space-5`。设置页两个都藏起来，标签区
//! 因此凭空少 48px，本来放得下的标签被提前裁掉。右侧入口也没有“整体贴右边”的
//! 约束，任何宽度下都只能靠标签区剩余宽度去兜。
//!
//! 修复后：搜索 + 设置放进一个锚定在顶栏右边的容器；容器没有可见控件时宽度与
//! 间距都不占。标签区宽度 = 可用宽度 − 字标 − 间距 − 右侧容器宽度。
//!
//! 断言用 `App::targets()` 与顶栏几何探针（不是只看目标清单——被裁掉的标签根本
//! 不会登记成目标）。四个页面 × 三个尺寸都跑一遍，标签用真实长度的 11 个中文名。

mod common;

use std::time::Duration;

use common::{home_filled, init_backend, library_view, search_view};
use nova_ui::{App, AppWindow, LibraryTab, Page, TargetInfo, Theme};
use slint::ComponentHandle;

/// 真实媒体库的标签行（10 个库 + 「首页」）：11 个中文名的真实长度。
fn real_tabs() -> Vec<LibraryTab> {
    [
        "首页",
        "动画电影",
        "儿童节目",
        "国产电视剧",
        "国产动画片",
        "海外电影",
        "华语电影",
        "纪录片",
        "欧美电视剧",
        "日番",
        "日韩电视剧",
    ]
    .iter()
    .enumerate()
    .map(|(index, title)| LibraryTab::new(format!("tab-{index}"), *title))
    .collect()
}

fn setup(page: Page) -> App {
    init_backend();
    let app = App::new_with(AppWindow::new().expect("创建窗口"));
    let mut home = home_filled();
    home.library_tabs = real_tabs();
    app.set_home(&home);
    app.show_home();
    match page {
        Page::Home => {}
        Page::Library => {
            let mut view = library_view();
            view.library_tabs = real_tabs();
            app.set_library(&view);
            app.open_library(&view);
        }
        Page::Search => {
            let view = search_view();
            app.set_search(&view);
            app.open_search(&view);
        }
        Page::Settings => app.open_settings(),
        Page::Detail | Page::Player => unreachable!("本测试只覆盖首页 / 库页 / 搜索页 / 设置页"),
    }
    app.ui().show().expect("显示窗口");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1200));
    app
}

fn settle(app: &App) -> Vec<TargetInfo> {
    for _ in 0..2 {
        app.refresh_targets();
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(40));
    }
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(400));
    app.targets()
}

fn resize(app: &App, width: f32, height: f32) {
    app.ui()
        .window()
        .set_size(slint::LogicalSize::new(width, height));
    // testing 后端不一定为 `Window.width` 发 `changed`：镜像值也要写（见 `app.slint`）。
    app.ui().set_window_w(width);
    app.ui().set_window_h(height);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(400));
}

/// 右侧入口完整可见 + 标签视口不越过右侧容器 + 设置页没有死区。
#[test]
fn right_entrances_are_anchored_and_tabs_never_underlap() {
    for page in [Page::Home, Page::Library, Page::Search, Page::Settings] {
        let app = setup(page);
        for (width, height) in [(800.0_f32, 600.0_f32), (960.0, 600.0), (1280.0, 800.0)] {
            resize(&app, width, height);
            let width = f64::from(width);
            let gutter = f64::from(app.ui().global::<Theme>().get_gutter());
            let targets = settle(&app);

            // 1. 右侧入口（搜索 / 设置）必须完整落在窗口右缘留白之内。
            for target in targets.iter().filter(|target| {
                target.id.contains(".nav.search") || target.id.ends_with(".nav.settings")
            }) {
                assert!(
                    target.x >= -0.5,
                    "{page:?} {width}x: {} 的左沿 {} 越出窗口",
                    target.id,
                    target.x
                );
                assert!(
                    f64::from(target.x + target.width) <= width - gutter + 0.5,
                    "{page:?} {width}x: {} 的右沿 {} 越过窗口右缘留白（{}）",
                    target.id,
                    target.x + target.width,
                    width - gutter
                );
                assert!(
                    target.width > 0.0,
                    "{page:?} {width}x: {} 宽度为 0",
                    target.id
                );
            }
            // 首页 / 库页 / 搜索页都有右侧入口（搜索页只有「设置」）：
            // 目标清单不能整段是空的，否则上面的断言是空断言。
            if matches!(page, Page::Home | Page::Library) {
                assert!(
                    targets
                        .iter()
                        .any(|target| target.id.contains(".nav.search")),
                    "{page:?} {width}x: 缺少搜索入口"
                );
            }
            if page != Page::Settings {
                assert!(
                    targets
                        .iter()
                        .any(|target| target.id.ends_with(".nav.settings")),
                    "{page:?} {width}x: 缺少「设置」入口"
                );
            }

            // 2. 标签视口右沿不得越过右侧容器左沿（用几何探针，不看目标清单：
            //    被裁掉的标签不会登记）。
            let viewport_right = f64::from(app.ui().get_nav_tabs_viewport_right());
            let group_left = f64::from(app.ui().get_nav_right_group_left());
            assert!(
                viewport_right <= group_left + 0.5,
                "{page:?} {width}x: 标签视口右沿 {viewport_right} 越过右侧容器左沿 {group_left}"
            );
            assert!(
                group_left <= width - gutter + 0.5,
                "{page:?} {width}x: 右侧容器左沿 {group_left} 越过窗口右缘留白（{}）",
                width - gutter
            );

            // 3. 设置页两个入口都藏起来：标签视口必须一直延伸到右缘留白，
            //    中间不能留一段“死区”（修复前是 48px = 两份 space-5）。
            if page == Page::Settings {
                assert!(
                    (group_left - (width - gutter)).abs() <= 0.5,
                    "{width}x: 没有右侧入口时容器左沿 {group_left} 应贴住右缘留白 {}",
                    width - gutter
                );
                assert!(
                    (viewport_right - group_left).abs() <= 0.5,
                    "{width}x: 设置页标签视口右沿 {viewport_right} 与右缘 {} 之间有死区",
                    group_left
                );
            }
        }
    }
}

/// 高亮：首页 / 库页照旧，搜索页与设置页都不高亮任何标签。
#[test]
fn search_and_settings_pages_highlight_no_tab() {
    let home = setup(Page::Home);
    assert_eq!(home.ui().get_nav_current_index(), 0, "首页高亮「首页」");

    // 库页：视图里的 `current_tab` 原样透传。
    let library = setup(Page::Library);
    assert_eq!(
        library.ui().get_nav_current_index(),
        library_view().current_tab as i32,
        "库页高亮当前库"
    );

    let search = setup(Page::Search);
    assert_eq!(
        search.ui().get_nav_current_index(),
        -1,
        "搜索页不属于任何库，顶栏不高亮"
    );

    let settings = setup(Page::Settings);
    assert_eq!(
        settings.ui().get_nav_current_index(),
        -1,
        "设置页不给自己高亮一个标签（照搜索页的做法）"
    );
}
