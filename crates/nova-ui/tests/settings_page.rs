// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 设置页（S4a：骨架 + 客户端刮削开关）的界面回归。
//!
//! 断言用 `App::targets()` / `App::handle_key()`（与调试通道 `targets` / 键盘事件
//! 同一条实现），所以这里绿了就说明真机上点得到、键盘走得到。

mod common;

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use common::{home_filled, init_backend};
use nova_ui::{App, AppWindow, FocusLayer, Page, Route, TARGET_KINDS, TargetInfo};
use slint::ComponentHandle;
use slint::platform::Key;

fn setup() -> App {
    init_backend();
    let app = App::new_with(AppWindow::new().expect("创建窗口"));
    app.ui()
        .window()
        .set_size(slint::LogicalSize::new(1280.0, 800.0));
    app.ui().set_window_w(1280.0);
    app.ui().set_window_h(800.0);
    app.set_home(&home_filled());
    app.show_home();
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

fn press(app: &App, key: Key) {
    let text: slint::SharedString = key.into();
    app.press_key(text).expect("按键");
}

/// 从首页打开设置页（导航栈：首页 → 设置）。
fn setup_settings() -> App {
    let app = setup();
    app.open_settings();
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(200));
    app
}

/// §9-10：设置页的目标登记完整、id 唯一、kind 合法、矩形可点。
#[test]
fn settings_page_targets_are_registered_and_unique() {
    let app = setup_settings();
    assert_eq!(app.page(), Page::Settings, "前提：停在设置页");
    assert_eq!(app.current_route(), Some(Route::Settings));

    let targets = settle(&app);
    assert!(!targets.is_empty(), "设置页不能是空清单");

    let mut seen = std::collections::BTreeSet::new();
    for target in &targets {
        assert!(
            target.id.starts_with("settings."),
            "设置页清单混进了别的页面的目标：{}",
            target.id
        );
        assert!(
            seen.insert(target.id.clone()),
            "target id 重复：{}",
            target.id
        );
        assert!(
            TARGET_KINDS.contains(&target.kind.as_str()),
            "{} 的 kind `{}` 不在允许集合 {:?}",
            target.id,
            target.kind,
            TARGET_KINDS
        );
        assert!(
            target.width > 0.0 && target.height > 0.0,
            "{} 的矩形是零面积",
            target.id
        );
        assert!(
            target.center_in_window(1280.0, 800.0),
            "{} 的中心不在窗口内",
            target.id
        );
    }
    for id in [
        "settings.scrape.toggle",
        "settings.back",
        // 顶栏标签照常可点（从设置页直接切库）。
        "settings.nav.tab.0",
    ] {
        assert!(seen.contains(id), "缺少目标 {id}（清单：{seen:?}）");
    }
    // 设置页顶栏不给自已再挂入口，也没有搜索框。
    assert!(
        !seen.contains("settings.nav.settings"),
        "设置页不该有自己的「设置」入口"
    );
    assert!(
        !seen.iter().any(|id| id.starts_with("settings.nav.search")),
        "设置页顶栏没有搜索框"
    );
    assert!(
        !seen.contains("settings.key.input"),
        "S4a 不放 key 输入框（没有功能的控件不能上界面）"
    );
}

/// §9-12（toggle 部分）：`↑` / `↓` 在设置页两行之间移动，`Enter` 各激活一次。
#[test]
fn arrows_walk_the_settings_rows_and_enter_activates_each() {
    let app = setup_settings();
    let toggles = Rc::new(Cell::new(0));
    {
        let toggles = Rc::clone(&toggles);
        app.on_settings_toggle(move || toggles.set(toggles.get() + 1));
    }

    assert_eq!(
        app.focus_layer(),
        FocusLayer::Content,
        "前提：内容层持有焦点"
    );
    assert_eq!(app.ui().get_settings_focus(), 0, "进入设置页焦点在开关上");

    press(&app, Key::DownArrow);
    assert_eq!(app.ui().get_settings_focus(), 1, "↓ 走到「返回」");
    press(&app, Key::UpArrow);
    assert_eq!(app.ui().get_settings_focus(), 0, "↑ 走回开关");

    press(&app, Key::Return);
    assert_eq!(toggles.get(), 1, "开关上的 Enter 必须触发**恰好一次**回调");
    assert_eq!(app.page(), Page::Settings, "切开关不离开设置页");
    assert_eq!(app.current_route(), Some(Route::Settings));

    press(&app, Key::DownArrow);
    press(&app, Key::Return);
    assert_eq!(toggles.get(), 1, "「返回」上的 Enter 不该再触发开关回调");
    assert_eq!(app.page(), Page::Home, "「返回」回到进入设置前的页面");
    assert_eq!(app.current_route(), Some(Route::Home));
}

/// §9-13：页面上的返回按钮与 `Esc` 都回到进入设置页之前的路由。
#[test]
fn back_button_returns_to_the_previous_route() {
    let app = setup_settings();
    settle(&app);
    let back = app.target("settings.back").expect("返回按钮");
    let (x, y) = back.center();
    app.click_at(x, y).expect("点返回");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(200));

    assert_eq!(app.page(), Page::Home, "点「返回」要回到首页");
    assert_eq!(app.current_route(), Some(Route::Home));

    // Esc 走同一条 `go_back`（不经过返回按钮）。
    app.open_settings();
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(200));
    assert_eq!(app.page(), Page::Settings);
    press(&app, Key::Escape);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(200));
    assert_eq!(app.page(), Page::Home, "Esc 要回到首页");
    assert_eq!(app.current_route(), Some(Route::Home));
}

/// 返回时焦点回到**进入设置前**的顶栏槽位（不是被重置成内容层）。
#[test]
fn returning_from_settings_restores_the_navbar_focus() {
    let app = setup();
    // 内容层首行 ↑ = 顶栏（首页先 hero——这里首页 hero 没有简介时直接进顶栏；
    // `home_filled` 的 hero 有简介，所以按两次）。
    press(&app, Key::UpArrow);
    if app.focus_layer() != FocusLayer::Navbar {
        press(&app, Key::UpArrow);
    }
    assert_eq!(app.focus_layer(), FocusLayer::Navbar, "前提：焦点在顶栏");
    let tabs = app.ui().get_debug_nav_tabs() as usize;
    for _ in 0..(tabs + 1) {
        press(&app, Key::RightArrow);
    }
    assert_eq!(app.nav_focus(), tabs + 1, "顶栏焦点走到「设置」槽");

    press(&app, Key::Return);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(200));
    assert_eq!(app.page(), Page::Settings, "Enter 打开设置页");
    assert!(
        app.ui().get_settings_back_available(),
        "设置页的返回按钮应当可用（栈不止一层）"
    );

    press(&app, Key::Escape);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(200));
    assert_eq!(app.page(), Page::Home, "Esc 回原页面");
    assert_eq!(app.focus_layer(), FocusLayer::Navbar, "焦点层回到顶栏");
    assert_eq!(app.nav_focus(), tabs + 1, "焦点回到「设置」槽位");
}
