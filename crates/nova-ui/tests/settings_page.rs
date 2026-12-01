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
    setup_window(1280.0, 800.0)
}

/// 指定窗口尺寸的首页（真机复验里的 800×600 / 1280×800 两档）。
fn setup_window(width: f32, height: f32) -> App {
    init_backend();
    let app = App::new_with(AppWindow::new().expect("创建窗口"));
    app.ui()
        .window()
        .set_size(slint::LogicalSize::new(width, height));
    app.ui().set_window_w(width);
    app.ui().set_window_h(height);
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
    open_settings_from(setup())
}

fn open_settings_from(app: App) -> App {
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
        "settings.crash.export",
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
        "0123456789abcdef0123456789abcdef",
        "保存回调本身**不清空**输入框（只有写进密钥环之后由上层清）"
    );

    // 写进密钥环之后 `nova-app` 调 `clear_settings_key_input`：输入清空、
    // 焦点收回输入槽（「保存」随输入一起消失，焦点不能停在画不出来的控件上）。
    app.clear_settings_key_input();
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));
    assert_eq!(
        app.ui().get_settings_key_text(),
        "",
        "保存成功后输入框立刻清空（明文只活在一次调用里）"
    );
    assert_eq!(
        app.ui().get_settings_focus(),
        1,
        "「保存」随输入消失，焦点回到输入框"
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
    assert_eq!(
        app.ui().get_settings_key_text(),
        secret,
        "保存回调不清空输入框（写密钥环是后台任务，结果还没回来）"
    );
    // 成功结果落地（`nova-app` 的 `apply_key_outcome`）才清空。
    app.clear_settings_key_input();
    assert_eq!(app.ui().get_settings_key_text(), "", "保存成功后清空");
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

/// TMDB 条款要求的 notice 原文（与 `nova-app` 的 `scrape::TMDB_NOTICE` 同一段）。
const TMDB_NOTICE: &str = "This application uses TMDB and the TMDB APIs but is not \
endorsed, certified, or otherwise approved by TMDB.";

/// 内容区视口（`SettingsPage` 的 Flickable 上下沿，测试只读探针）。
fn viewport(app: &App) -> (f32, f32) {
    (
        app.ui().get_settings_viewport_top(),
        app.ui().get_settings_viewport_bottom(),
    )
}

/// 焦点槽 → 目标 id（顺序与 `SettingsView::present_slots` 一致）。
fn focus_path(credits: usize) -> Vec<String> {
    let mut path: Vec<String> = [
        "settings.scrape.toggle",
        "settings.key.input",
        "settings.key.save",
        "settings.key.delete",
        "settings.back",
        "settings.crash.export",
    ]
    .iter()
    .map(|id| (*id).to_owned())
    .collect();
    for index in 0..credits {
        path.push(format!("settings.credit.{index}"));
    }
    path
}

/// 800×600 下从开关一路 `↓` 走到**最后一条许可链接**：焦点每一步都在视口里，
/// 走到最后一条时 notice 原文完整可见，`Enter` 只触发 opener。
///
/// 修复前：许可链接没有焦点槽（`↓` 停在「返回」上），页面也从不滚动，
/// 800×600 下「数据来源与许可」整段在折叠线以下、键盘到不了也看不见。
#[test]
fn keyboard_walks_to_the_last_license_link_and_scrolls_it_into_view() {
    let app = open_settings_from(setup_window(800.0, 600.0));
    let mut view = app.settings_view();
    view.tmdb_key_set = true;
    view.key_status = "已保存到系统密钥环".to_string();
    view.tmdb_notice = TMDB_NOTICE.to_string();
    app.set_settings(&view);
    app.ui()
        .set_settings_key_text("0123456789abcdef0123456789abcdef".into());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));
    settle(&app);

    let (viewport_top, viewport_bottom) = viewport(&app);
    assert!(
        viewport_bottom > viewport_top,
        "探针前提：内容视口有高度（{viewport_top}..{viewport_bottom}）"
    );
    // 前提：一进页面时 notice 在折叠线以下——不滚动就看不见，这条用例才有意义。
    assert!(
        app.ui().get_settings_notice_bottom() > viewport_bottom,
        "800×600 下 notice 应当在折叠线以下（探针：{} / 视口底 {viewport_bottom}）",
        app.ui().get_settings_notice_bottom()
    );

    let opened = Rc::new(RefCell::new(Vec::<String>::new()));
    let sink = Rc::clone(&opened);
    app.on_credit_open(move |url| sink.borrow_mut().push(url.to_string()));
    let toggles = Rc::new(Cell::new(0));
    {
        let toggles = Rc::clone(&toggles);
        app.on_settings_toggle(move || toggles.set(toggles.get() + 1));
    }
    let saved = Rc::new(Cell::new(0));
    {
        let saved = Rc::clone(&saved);
        app.on_settings_key_save(move |_| saved.set(saved.get() + 1));
    }
    let deleted = Rc::new(Cell::new(0));
    {
        let deleted = Rc::clone(&deleted);
        app.on_settings_key_delete(move || deleted.set(deleted.get() + 1));
    }

    let path = focus_path(view.credits.len());
    assert_eq!(app.ui().get_settings_focus(), 0, "进入设置页焦点在开关上");
    for (step, id) in path.iter().enumerate() {
        if step > 0 {
            press(&app, Key::DownArrow);
            settle(&app);
        }
        assert_eq!(
            app.ui().get_settings_focus(),
            step as i32,
            "第 {step} 步应当停在 {id}"
        );
        let target = app
            .target(id)
            .unwrap_or_else(|| panic!("第 {step} 步的目标 {id} 不在清单里"));
        assert!(
            target.y >= viewport_top - 0.5,
            "第 {step} 步（{id}）的上沿在视口外：{} < {viewport_top}",
            target.y
        );
        assert!(
            target.y + target.height <= viewport_bottom + 0.5,
            "第 {step} 步（{id}）的下沿在视口外：{} > {viewport_bottom}",
            target.y + target.height
        );
        assert!(
            opened.borrow().is_empty(),
            "只是移动焦点，不能打开任何链接：{:?}",
            opened.borrow()
        );
    }

    // 最后一条许可链接上 `Enter`：只走 opener，不碰开关 / 保存 / 删除。
    let last = path.last().expect("至少有一条许可链接").clone();
    let index = view.credits.len() - 1;
    press(&app, Key::Return);
    assert_eq!(
        opened.borrow().as_slice(),
        [view.credits[index].url.clone()],
        "Enter 要把最后一条链接的 URL 交给上层（恰好一次）"
    );
    assert_eq!(toggles.get(), 0, "Enter 落在链接上不该切开关");
    assert_eq!(saved.get(), 0, "Enter 落在链接上不该保存");
    assert_eq!(deleted.get(), 0, "Enter 落在链接上不该删除");
    assert_eq!(app.page(), Page::Settings, "打开链接不离开设置页");

    // 走到底时 notice 原文完整可见（上下沿都在视口里，且真的有高度）。
    let notice_top = app.ui().get_settings_notice_top();
    let notice_bottom = app.ui().get_settings_notice_bottom();
    assert!(
        notice_bottom > notice_top,
        "notice 应当有文字（{notice_top}..{notice_bottom}）"
    );
    assert!(
        notice_top >= viewport_top - 0.5 && notice_bottom <= viewport_bottom + 0.5,
        "走到最后一条链接后 notice 要被完整滚进视口：{notice_top}..{notice_bottom} \
         vs 视口 {viewport_top}..{viewport_bottom}（最后一条是 {last}）"
    );
}

/// 导出崩溃日志：`Enter` 恰好触发一次回调；成功显示完整路径，失败显示原因。
///
/// 报告本身不含 panic 文案 / URL / 凭证 / 媒体路径（白名单在 `nova-app::crash`），
/// 所以这里只钉界面：路径是用户唯一能拿到导出文件位置的地方，不能省略。
#[test]
fn enter_on_the_crash_export_row_exports_once_and_shows_the_outcome() {
    let app = setup_settings();
    let exports = Rc::new(Cell::new(0));
    {
        let exports = Rc::clone(&exports);
        app.on_settings_crash_export(move || exports.set(exports.get() + 1));
    }
    // 0 开关 → 1 输入框 →（保存 / 删除不存在）4 返回 → 5 导出。
    for _ in 0..3 {
        press(&app, Key::DownArrow);
        settle(&app);
    }
    assert_eq!(app.ui().get_settings_focus(), 5, "导出按钮紧跟「返回」之后");
    assert_eq!(exports.get(), 0, "只是移动焦点，不能导出");

    press(&app, Key::Return);
    assert_eq!(exports.get(), 1, "Enter 只能触发一次导出");
    assert_eq!(app.page(), Page::Settings, "导出不离开设置页");

    let mut view = app.settings_view();
    view.crash_export = Some(Ok(
        "/home/user/.local/share/nova/crash/exports/nova-crash-1.txt".into(),
    ));
    app.set_settings(&view);
    assert!(
        app.ui()
            .get_settings_crash_status()
            .contains("crash/exports/nova-crash-1.txt"),
        "成功要给用户完整路径（实际：{}）",
        app.ui().get_settings_crash_status()
    );
    assert!(app.ui().get_settings_crash_error().is_empty());

    view.crash_export = Some(Err("没有本地崩溃记录可导出。".into()));
    app.set_settings(&view);
    assert!(app.ui().get_settings_crash_status().is_empty());
    assert!(
        app.ui()
            .get_settings_crash_error()
            .contains("没有本地崩溃记录"),
        "失败要显示原因（实际：{}）",
        app.ui().get_settings_crash_error()
    );
}

/// TMDB logo 紧挨着 notice，排在许可行之后——不再像 TVmaze 的标识。
///
/// 修复前 logo 是「数据来源与许可」标题下的第一行，紧贴 TVmaze 那一行。
#[test]
fn tmdb_logo_sits_with_the_notice_not_with_the_tvmaze_line() {
    let app = setup_settings();
    let mut view = app.settings_view();
    view.tmdb_notice = TMDB_NOTICE.to_string();
    app.set_settings(&view);
    settle(&app);

    let logo_top = app.ui().get_settings_license_logo_top();
    let logo_bottom = app.ui().get_settings_license_logo_bottom();
    let notice_top = app.ui().get_settings_notice_top();
    assert!(
        logo_bottom > logo_top,
        "探针前提：logo 有高度（{logo_top}..{logo_bottom}）"
    );

    let tvmaze = app.target("settings.credit.0").expect("TVmaze 那一行");
    let last_id = format!("settings.credit.{}", view.credits.len() - 1);
    let last = app.target(&last_id).expect("最后一条许可链接");

    assert!(
        logo_top >= last.y + last.height - 0.5,
        "logo 要排在最后一条许可行之后：logo {logo_top}，{last_id} 下沿 {}",
        last.y + last.height
    );
    let to_notice = notice_top - logo_bottom;
    let to_tvmaze = logo_top - (tvmaze.y + tvmaze.height);
    assert!(to_notice >= 0.0, "logo 在 notice 上面（间距 {to_notice}）");
    assert!(
        to_notice < to_tvmaze,
        "logo 与 notice 的垂直间距（{to_notice}）必须小于与 TVmaze 行的距离（{to_tvmaze}）"
    );
}

/// 保存失败（形状校验 / 写密钥环）时输入内容必须留着，只有真的写进密钥环才清空。
///
/// 修复前：`on_settings_key_save` 回调一返回就无条件清空输入框并把焦点放回输入槽，
/// 形状不对或者密钥环写失败时用户已经看不到自己填的内容了。
#[test]
fn key_input_is_kept_until_the_save_actually_succeeds() {
    let app = setup_settings();
    let saved = Rc::new(RefCell::new(Vec::<String>::new()));
    {
        let saved = Rc::clone(&saved);
        app.on_settings_key_save(move |text| saved.borrow_mut().push(text.to_string()));
    }
    let secret = "0123456789abcdef0123456789abcdef";
    app.ui().set_settings_key_text(secret.into());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));
    settle(&app);
    press(&app, Key::DownArrow);
    press(&app, Key::DownArrow);
    assert_eq!(app.ui().get_settings_focus(), 2, "↓ 落到「保存」");
    press(&app, Key::Return);
    assert_eq!(saved.borrow().as_slice(), [secret], "保存回调恰好一次");
    assert_eq!(
        app.ui().get_settings_key_text(),
        secret,
        "回调只是把明文交出去，结果还没回来：输入框不能清空"
    );

    // 形状校验失败：`nova-app` 只贴一条错误文案（明文不回显）。
    let mut view = app.settings_view();
    let shape_error =
        "TMDB key 格式不对：需要 v4 读取令牌（eyJ 开头）或 32 位十六进制的 v3 api_key。没有写入。";
    view.key_error = Some(shape_error.to_string());
    app.set_settings(&view);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));
    assert_eq!(app.ui().get_settings_key_error(), shape_error);
    assert_eq!(
        app.ui().get_settings_key_text(),
        secret,
        "形状校验失败：输入内容要留着（改一个字符就能重试）"
    );

    // 写密钥环失败：同样保留输入，只换错误文案。
    let keyring_error = "无法写入密钥环：测试注入的写入失败（本次运行内不会使用这个 key）";
    view.key_error = Some(keyring_error.to_string());
    app.set_settings(&view);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));
    assert_eq!(app.ui().get_settings_key_error(), keyring_error);
    assert_eq!(
        app.ui().get_settings_key_text(),
        secret,
        "写密钥环失败：输入内容要留着"
    );

    // 写进密钥环之后：`nova-app` 调 `clear_settings_key_input` 清空并把焦点收回输入槽。
    app.clear_settings_key_input();
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));
    assert_eq!(app.ui().get_settings_key_text(), "", "成功后清空");
    assert_eq!(app.ui().get_settings_focus(), 1, "焦点回到 Key 输入框");
}

/// 800 宽下许可行折行时行高要跟着长：`height: credit-text.preferred-height` 不能把
/// 多出来的行裁掉（S4b 复审点名这一处）。
///
/// 自校准做法：同一份视图里放一行短文案与一行长文案，同一字号下长的那行必须明显
/// 更高。修复前若是按单行高度写死，两行会一样高（长行最后一行被裁）。
#[test]
fn credit_rows_grow_when_the_text_wraps_at_800px() {
    let app = open_settings_from(setup_window(800.0, 1000.0));
    let mut view = app.settings_view();
    let long = "许可说明".repeat(40);
    view.credits = vec![
        nova_ui::CreditLink::new("短", "https://www.tvmaze.com/api"),
        nova_ui::CreditLink::new(long, "https://www.tvmaze.com/api"),
    ];
    app.set_settings(&view);
    settle(&app);

    let short = app.target("settings.credit.0").expect("短行");
    let long = app.target("settings.credit.1").expect("长行");
    assert!(
        long.height >= short.height * 2.5,
        "800 宽折行后行高要跟着长（短 {:.1} / 长 {:.1}）",
        short.height,
        long.height
    );
}

/// 内置 key 的构建（发布包）：key 区**整块不实例化**（没有输入 / 保存 / 删除目标），
/// 只有状态行；槽位相应前移，`↓` 仍能一路走到最后一条许可链接。
#[test]
fn builtin_key_build_has_no_key_area_and_focus_reaches_the_last_credit() {
    let app = setup_settings();
    let mut view = app.settings_view();
    view.tmdb_key_set = true;
    view.tmdb_key_source = nova_ui::TmdbKeySource::Builtin;
    view.key_status = nova_app_builtin_status();
    app.set_settings(&view);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));

    let targets = settle(&app);
    let ids: Vec<&str> = targets.iter().map(|target| target.id.as_str()).collect();
    assert!(
        !ids.iter().any(|id| id.starts_with("settings.key.")),
        "内置 key 时不该有 key 区目标：{ids:?}"
    );
    for id in [
        "settings.scrape.toggle",
        "settings.back",
        "settings.credit.0",
    ] {
        assert!(ids.contains(&id), "缺少目标 {id}（清单：{ids:?}）");
    }
    assert_eq!(
        app.ui().get_settings_key_status(),
        view.key_status,
        "状态行要说明 key 已内置于本构建"
    );
    assert!(
        !app.ui().get_settings_key_status().contains("0123456789"),
        "状态行不能带 key 片段"
    );

    // 槽位：0 开关、1 返回、2 导出、3 起是许可链接（Rust 算，不写死）。
    assert_eq!(app.ui().get_settings_focus(), 0);
    assert_eq!(view.export_slot(), 2);
    assert_eq!(view.credits_slot(), 3);
    press(&app, Key::DownArrow);
    assert_eq!(app.ui().get_settings_focus(), 1, "↓ 直接落到「返回」");
    press(&app, Key::DownArrow);
    assert_eq!(
        app.ui().get_settings_focus(),
        2,
        "「返回」之后是导出（内置 key 时没有 key 槽）"
    );
    let opened = Rc::new(RefCell::new(Vec::<String>::new()));
    {
        let opened = Rc::clone(&opened);
        app.on_credit_open(move |url| opened.borrow_mut().push(url.to_string()));
    }
    for index in 0..view.credits.len() {
        press(&app, Key::DownArrow);
        assert_eq!(
            app.ui().get_settings_focus(),
            view.credit_slot(index) as i32,
            "第 {index} 条许可链接"
        );
    }
    let last = view.credits.len() - 1;
    press(&app, Key::DownArrow);
    assert_eq!(
        app.ui().get_settings_focus(),
        view.credit_slot(last) as i32,
        "最后一条再 ↓ 不动"
    );
    press(&app, Key::Return);
    assert_eq!(
        opened.borrow().as_slice(),
        [view.credits[last].url.clone()],
        "最后一条链接上的 Enter 只触发那一条 opener"
    );

    // 状态摘要：只说来源，不含任何 key（内置 key 进不了界面，这里再钉一次）。
    let digest = app.state_digest();
    assert!(digest.contains("key_source=builtin"), "{digest}");
    assert!(
        !digest
            .split(|c: char| !c.is_ascii_hexdigit())
            .any(|token| token.len() == 32),
        "摘要里不能有 32 位十六进制串：{digest}"
    );
}

/// 内置 key 构建的状态行原文（与 `nova_app::settings::BUILTIN_KEY_STATUS` 一致；
/// `nova-ui` 的测试不依赖 `nova-app`，所以这里照抄一份）。
fn nova_app_builtin_status() -> String {
    "TMDB：已内置于本构建".to_string()
}
