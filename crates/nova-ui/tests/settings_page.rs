// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 设置页（刮削开关、TMDB key、来源许可）的界面回归。
//!
//! 断言用 `App::targets()` / `App::handle_key()`（与调试通道 `targets` / 键盘事件
//! 同一条实现），所以这里绿了就说明真机上点得到、键盘走得到。

mod common;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use common::{home_filled, init_backend, library_view};
use nova_ui::{App, AppWindow, FocusLayer, LibraryTab, Page, Route, TARGET_KINDS, TargetInfo};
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

/// 真实媒体库的 11 个标签（全中文名，1280px 下都放得下）。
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
        seen.contains("settings.key.input"),
        "缺少 TMDB key 输入框（清单：{seen:?}）"
    );
    // 「保存」/「删除 key」是条件子树：空输入 + 没有 key 时一个都不该在清单里。
    assert!(
        !seen.contains("settings.key.save") && !seen.contains("settings.key.delete"),
        "`空输入 + 未保存 key` 时不该有保存 / 删除按钮（清单：{seen:?}）"
    );
}

/// §9-12（toggle / 返回部分）：`↑` / `↓` 在设置页的焦点槽之间移动（跳过不存在的
/// 槽），`Enter` 各激活一次。
///
/// 槽位固定：`0` 开关、`1` Key 输入框、`2` 保存、`3` 删除 key、`4` 返回。
/// 没有输入、没有 key 时 `2` / `3` 不存在，`↓` 从输入框直接落到「返回」。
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
    assert!(
        !app.ui().get_nav_active(),
        "前提：鼠标打开设置页，还没开始键盘导航"
    );
    assert_eq!(app.ui().get_settings_focus(), 0, "进入设置页焦点在开关上");

    press(&app, Key::DownArrow);
    assert!(app.ui().get_nav_active(), "按过方向键后键盘导航态打开");
    assert_eq!(app.ui().get_settings_focus(), 1, "↓ 走到 Key 输入框");
    press(&app, Key::DownArrow);
    assert_eq!(
        app.ui().get_settings_focus(),
        4,
        "空输入 + 没有 key：↓ 跳过「保存」/「删除 key」直接到「返回」"
    );
    press(&app, Key::UpArrow);
    assert_eq!(app.ui().get_settings_focus(), 1, "↑ 跳回输入框");
    press(&app, Key::UpArrow);
    assert_eq!(app.ui().get_settings_focus(), 0, "↑ 走回开关");

    press(&app, Key::Return);
    assert_eq!(toggles.get(), 1, "开关上的 Enter 必须触发**恰好一次**回调");
    assert_eq!(app.page(), Page::Settings, "切开关不离开设置页");
    assert_eq!(app.current_route(), Some(Route::Settings));
    assert!(
        app.ui().get_nav_active(),
        "切开关不换页，键盘导航态不能丢（否则内容层的放大指示会灭）"
    );

    press(&app, Key::DownArrow);
    press(&app, Key::DownArrow);
    press(&app, Key::Return);
    assert_eq!(toggles.get(), 1, "「返回」上的 Enter 不该再触发开关回调");
    assert_eq!(app.page(), Page::Home, "「返回」回到进入设置前的页面");
    assert_eq!(app.current_route(), Some(Route::Home));
}

/// 让设置页认为「已经有 key」（`tmdb_key_set` 由上层 / 密钥环决定）。
fn with_saved_key(app: &App) {
    let mut view = app.settings_view();
    view.tmdb_key_set = true;
    view.key_status = "已保存到系统密钥环".to_string();
    app.set_settings(&view);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));
}

/// §9-11：「保存」只在输入框非空时出现，「删除 key」只在已保存 key 时出现。
#[test]
fn save_and_delete_buttons_follow_the_input_and_the_saved_key() {
    let app = setup_settings();
    let targets = settle(&app);
    let ids: Vec<String> = targets.into_iter().map(|target| target.id).collect();
    assert!(!ids.iter().any(|id| id == "settings.key.save"), "{ids:?}");
    assert!(!ids.iter().any(|id| id == "settings.key.delete"), "{ids:?}");

    // 输入一个字：只有「保存」出现。
    app.ui().set_settings_key_text("0".into());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));
    let ids: Vec<String> = settle(&app).into_iter().map(|t| t.id).collect();
    assert!(ids.iter().any(|id| id == "settings.key.save"), "{ids:?}");
    assert!(!ids.iter().any(|id| id == "settings.key.delete"), "{ids:?}");

    // 输入清空 + 已保存 key：只有「删除 key」。
    app.ui().set_settings_key_text("".into());
    with_saved_key(&app);
    let ids: Vec<String> = settle(&app).into_iter().map(|t| t.id).collect();
    assert!(!ids.iter().any(|id| id == "settings.key.save"), "{ids:?}");
    assert!(ids.iter().any(|id| id == "settings.key.delete"), "{ids:?}");

    // 两个条件都成立：两个都在，而且都在清单里唯一的坐标上。
    app.ui()
        .set_settings_key_text("0123456789abcdef0123456789abcdef".into());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));
    let ids: Vec<String> = settle(&app).into_iter().map(|t| t.id).collect();
    assert!(ids.iter().any(|id| id == "settings.key.save"), "{ids:?}");
    assert!(ids.iter().any(|id| id == "settings.key.delete"), "{ids:?}");
}

/// §9-12（保存 / 删除）：`Enter` 在「保存」「删除 key」上各触发**恰好一个**回调。
#[test]
fn enter_on_the_key_rows_saves_and_deletes_once() {
    let app = setup_settings();
    let saved = Rc::new(RefCell::new(Vec::<String>::new()));
    let deleted = Rc::new(Cell::new(0));
    {
        let saved = Rc::clone(&saved);
        app.on_settings_key_save(move |text| saved.borrow_mut().push(text.to_string()));
    }
    {
        let deleted = Rc::clone(&deleted);
        app.on_settings_key_delete(move || deleted.set(deleted.get() + 1));
    }
    with_saved_key(&app);
    app.ui()
        .set_settings_key_text("0123456789abcdef0123456789abcdef".into());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));

    // 0 开关 → 1 输入框 → 2 保存。
    press(&app, Key::DownArrow);
    assert_eq!(app.ui().get_settings_focus(), 1);
    press(&app, Key::DownArrow);
    assert_eq!(app.ui().get_settings_focus(), 2, "↓ 落到「保存」");
    press(&app, Key::Return);
    assert_eq!(
        saved.borrow().as_slice(),
        ["0123456789abcdef0123456789abcdef"],
        "保存回调必须**恰好一次**，并且拿到输入框里的明文"
    );
    assert_eq!(deleted.get(), 0, "保存不该触发删除");
    assert_eq!(
        app.ui().get_settings_key_text(),
        "",
        "保存后输入框立刻清空（明文只活在一次调用里）"
    );
    assert_eq!(
        app.ui().get_settings_focus(),
        1,
        "「保存」随输入消失，焦点回到输入框（不能停在画不出来的控件上）"
    );

    // 再 ↓：输入框空了、key 还在 → 直接落到「删除 key」（槽 3）。
    press(&app, Key::DownArrow);
    assert_eq!(
        app.ui().get_settings_focus(),
        3,
        "↓ 跳过「保存」到「删除 key」"
    );
    press(&app, Key::Return);
    assert_eq!(deleted.get(), 1, "删除回调必须**恰好一次**");
    assert_eq!(saved.borrow().len(), 1, "删除不该触发保存");
}

/// §9-14：输入框打码、明文只出现在输入框属性里（`state_digest` 只有指纹），
/// 且保存之后立刻清空。
///
/// Slint 的 `TextInput.input-type` 没有运行时可读的探针，所以「打码」这一条用
/// 源码断言（与 `interaction_targets.rs` 扫 `TouchArea` 同一做法）：
/// `settings.slint` 里 Key 输入框必须是 `input-type: InputType.password`。
#[test]
fn key_input_is_masked_and_clears_after_save() {
    let source = include_str!("../ui/settings.slint");
    assert!(
        source.contains("input-type: InputType.password"),
        "Key 输入框必须打码（input-type: InputType.password）"
    );
    assert!(
        source.contains("text <=> root.key-text"),
        "输入框的文本要能被上层读写（保存后由上层清空）"
    );

    let app = setup_settings();
    settle(&app);
    let secret = "0123456789abcdef0123456789abcdef";
    app.ui().set_settings_key_text(secret.into());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));
    assert_eq!(
        app.ui().get_settings_key_text(),
        secret,
        "前提：明文在输入框里"
    );
    let digest = app.state_digest();
    assert!(
        !digest.contains(secret),
        "状态摘要里不能出现 key 明文：{digest}"
    );
    assert!(
        digest.contains("key_fp=len=32"),
        "状态摘要只放指纹（长度）：{digest}"
    );

    let saved = Rc::new(Cell::new(0));
    {
        let saved = Rc::clone(&saved);
        app.on_settings_key_save(move |_| saved.set(saved.get() + 1));
    }
    press(&app, Key::DownArrow);
    press(&app, Key::DownArrow);
    press(&app, Key::Return);
    assert_eq!(saved.get(), 1);
    assert_eq!(app.ui().get_settings_key_text(), "", "保存后立刻清空");
}

/// 来源许可：每行一个 `settings.credit.N` 目标，点它把 URL 交给上层（拉起浏览器
/// 由上层做，测试只记录），并显示 TMDB 的 logo / notice 文案。
#[test]
fn credit_links_are_registered_and_click_opens_the_url() {
    let app = setup_settings();
    let mut view = app.settings_view();
    view.tmdb_notice = "This application uses TMDB and the TMDB APIs but is not endorsed, certified, or otherwise approved by TMDB.".to_string();
    view.key_status = "未设置（留空则完全不使用 TMDB）".to_string();
    app.set_settings(&view);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));
    assert_eq!(
        app.ui().get_settings_tmdb_notice(),
        view.tmdb_notice,
        "notice 要显示条款原文"
    );
    assert_eq!(app.ui().get_settings_key_status(), view.key_status);

    let targets = settle(&app);
    for index in 0..view.credits.len() {
        assert!(
            targets
                .iter()
                .any(|target| target.id == format!("settings.credit.{index}")),
            "缺少第 {index} 行许可链接：{targets:?}"
        );
    }

    let opened = Rc::new(RefCell::new(Vec::<String>::new()));
    let sink = Rc::clone(&opened);
    app.on_credit_open(move |url| sink.borrow_mut().push(url.to_string()));
    let target = app.target("settings.credit.0").expect("第一行许可链接");
    let (x, y) = target.center();
    app.click_at(x, y).expect("点第一行许可链接");
    assert_eq!(
        opened.borrow().as_slice(),
        [view.credits[0].url.clone()],
        "点击要把这一行的 URL 交给上层"
    );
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
    // 焦点环的门控是 `nav-active && focus-layer == Navbar`：少了前者环画不出来。
    assert!(
        app.ui().get_nav_active(),
        "返回后必须保留键盘导航态（否则同一帧内焦点环是灭的）"
    );
    assert_eq!(app.ui().get_focus_layer(), 2, "焦点环只在顶栏层（2）绘制");
}

/// 从设置页点标签离开不是 `go_back`：栈顶的设置页要换成目标库，不能留在栈里。
///
/// 修复前：`open_library` 走 `push`，栈是 `[Home, Settings, Library]`——
/// 点「华语电影」进去后按 `Esc` 先退回设置页，而且 `settings_return` 还残留着
/// 上一次进设置页的现场。这里用与 `nova-app::activate_tab` 相同的两步模拟：
/// 点标签目标拿到 id，再 `open_library` 贴那个库。
#[test]
fn leaving_settings_by_tab_replaces_the_settings_route() {
    init_backend();
    let app = App::new_with(AppWindow::new().expect("创建窗口"));
    app.ui()
        .window()
        .set_size(slint::LogicalSize::new(1280.0, 800.0));
    app.ui().set_window_w(1280.0);
    app.ui().set_window_h(800.0);
    let mut home = home_filled();
    home.library_tabs = real_tabs();
    app.set_home(&home);
    app.show_home();
    app.ui().show().expect("显示窗口");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1200));
    app.open_settings();
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(300));
    assert_eq!(
        app.current_route(),
        Some(Route::Settings),
        "前提：停在设置页"
    );
    assert!(
        app.settings_return_route().is_some(),
        "前提：进入设置页时记了返回现场"
    );

    let clicked = Rc::new(std::cell::RefCell::new(None));
    {
        let clicked = Rc::clone(&clicked);
        app.on_tab_activated(move |id| *clicked.borrow_mut() = Some(id.to_owned()));
    }
    let target = settle(&app)
        .into_iter()
        .find(|target| target.id == "settings.nav.tab.6")
        .expect("设置页的「华语电影」标签必须可点");
    app.click_at(
        target.x + target.width / 2.0,
        target.y + target.height / 2.0,
    )
    .expect("点「华语电影」标签");
    assert_eq!(
        clicked.borrow().as_deref(),
        Some("tab-6"),
        "点标签要带着库 id 回调"
    );

    // `nova-app::activate_tab` 拿到 id 后就是这一步。
    let mut view = library_view();
    view.id = "tab-6".to_owned();
    view.title = "华语电影".to_owned();
    view.library_tabs = real_tabs();
    view.current_tab = 6;
    assert!(app.open_library(&view));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(300));
    assert_eq!(app.page(), Page::Library);
    assert_eq!(
        app.current_route(),
        Some(Route::Library {
            id: "tab-6".to_owned(),
            title: "华语电影".to_owned(),
        }),
        "设置页要被目标库替换掉，不能留在栈里"
    );
    assert!(
        app.settings_return_route().is_none(),
        "离开设置页后 `settings_return` 不能残留"
    );
    assert!(
        !app.ui().get_restore_chrome_focus(),
        "离开设置页后 `restore-chrome-focus` 不能残留"
    );

    press(&app, Key::Escape);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(300));
    assert_eq!(app.page(), Page::Home, "Esc 回到进入设置页之前的首页");
    assert_eq!(app.current_route(), Some(Route::Home));
}
