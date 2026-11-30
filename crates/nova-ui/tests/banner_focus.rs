// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 顶部横幅的动作按钮是否**键盘 / 遥控器可达**。
//!
//! 修复前：横幅上的「重试」/「换地址」/「重新登录」是 `Rectangle` + `TouchArea`，
//! 不在任何焦点层里——纯键盘用户看得到、按不到（`docs/ui-architecture.md` 的
//! 「顶部横幅」一节曾把这条当成已知限制）。
//!
//! 修复后横幅是 chrome 链的**最上层**（`FocusLayer::Banner`）：横幅画在导航栏
//! 上方，所以从内容层一路 `↑` 的顺序是 内容 → hero → 顶栏 → 横幅。
//!
//! ```text
//!   横幅（banner）  Enter = 点那个按钮（同一条 `banner-action` 回调）
//!      ↑↓
//!   顶栏（navbar）  ← / → 标签 ↔ 搜索 ↔ 设置
//! ```
//!
//! 横幅没有动作按钮（「正在重新连接…」）时这一层**没有槽位**：进不去，停在里面的
//! 焦点会被 `App::set_banner` 退回顶栏，不会悬空。

mod common;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use common::{home_filled, init_backend, library_view};
use nova_ui::{App, AppWindow, BannerData, BannerLevel, FocusLayer, Page};
use slint::ComponentHandle;
use slint::platform::Key;

fn setup(width: f32, height: f32) -> App {
    init_backend();
    let app = App::new_with(AppWindow::new().expect("创建窗口"));
    app.ui()
        .window()
        .set_size(slint::LogicalSize::new(width, height));
    app.ui().set_window_w(width);
    app.ui().set_window_h(height);
    app
}

/// 媒体库页（导航栈：首页 → 该库）：没有 hero，所以 `↑` 一次就到顶栏。
fn setup_library() -> App {
    let app = setup(960.0, 600.0);
    app.set_home(&home_filled());
    app.show_home();
    let view = library_view();
    app.set_library(&view);
    app.open_library(&view);
    app
}

fn press(app: &App, key: Key) {
    let text: slint::SharedString = key.into();
    app.press_key(text).expect("按键");
}

fn settle(app: &App) {
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(600));
    let _ = app;
}

fn retry_banner() -> BannerData {
    BannerData::new("无法刷新服务器数据：网络错误", BannerLevel::Warning).with_action("重试")
}

/// 「正在重新连接…」：同一条横幅、**没有**动作按钮。
fn retrying_banner() -> BannerData {
    BannerData::new(
        "正在重新连接…（刷新进行中：成功即收起横幅，失败会回到「重试」）",
        BannerLevel::Warning,
    )
}

/// 横幅出现后，`↑` 走到顶栏、再 `↑` 走到横幅，`Enter` 触发与点击同一个回调。
#[test]
fn banner_action_is_reachable_with_the_keyboard() {
    let app = setup_library();
    assert_eq!(app.focus_layer(), FocusLayer::Content, "前提：焦点在内容层");

    // 真实入口：横幅由上层推下来（`Shell::set_banner`）。
    app.set_banner(Some(retry_banner()));
    assert!(app.ui().get_banner_visible());
    assert_eq!(
        app.ui().get_banner_action_label().as_str(),
        "重试",
        "前提：横幅上确实有一个动作按钮"
    );

    press(&app, Key::UpArrow);
    assert_eq!(
        app.focus_layer(),
        FocusLayer::Navbar,
        "媒体库网格首行 ↑ = 顶栏"
    );

    press(&app, Key::UpArrow);
    assert_eq!(
        app.focus_layer(),
        FocusLayer::Banner,
        "顶栏再往上 = 横幅（横幅画在导航栏上方）"
    );
    assert_eq!(app.banner_focus(), 0, "横幅只有槽位 0");
    assert_eq!(
        app.focus_layer().name(),
        "banner",
        "调试通道 `view.focus_layer` 用的名字"
    );

    // 焦点环的门控与顶栏一致：只有键盘导航时才亮。
    assert!(app.ui().get_nav_active(), "键盘导航中");

    let fired = Rc::new(RefCell::new(Vec::new()));
    {
        let fired = fired.clone();
        app.on_banner_action(move || fired.borrow_mut().push(()));
    }
    press(&app, Key::Return);
    assert_eq!(fired.borrow().len(), 1, "Enter = 点那个按钮");
    assert_eq!(
        app.focus_layer(),
        FocusLayer::Content,
        "触发动作后焦点回内容层，不留在横幅上"
    );
}

/// 动作真的落地时（「重试」→ 「正在重新连接…」）焦点不能留在已经没有按钮的横幅上。
#[test]
fn focus_leaves_the_banner_when_the_action_swaps_it_for_a_retrying_notice() {
    let app = setup_library();
    app.set_banner(Some(retry_banner()));
    press(&app, Key::UpArrow);
    press(&app, Key::UpArrow);
    assert_eq!(app.focus_layer(), FocusLayer::Banner, "前提：停在横幅层");

    // 横幅回调在上层的效果：换成没有动作的「正在重新连接…」。
    let retrying = retrying_banner();
    app.set_banner(Some(retrying));
    assert!(
        app.ui().get_banner_action_label().is_empty(),
        "前提：「正在重新连接…」没有按钮"
    );
    assert_eq!(
        app.focus_layer(),
        FocusLayer::Navbar,
        "按钮没了：焦点退回顶栏（有槽位），不悬空"
    );
    assert_eq!(app.banner_focus(), 0, "横幅槽位保留，下次进来还是它");

    // 顶栏还在正常工作：`→` 还能换标签。
    press(&app, Key::RightArrow);
    assert_eq!(app.nav_focus(), 1, "退回顶栏后方向键照常工作");

    // 再 `↑` 进不去横幅层（没有槽位），顶栏是最高层。
    press(&app, Key::UpArrow);
    assert_eq!(
        app.focus_layer(),
        FocusLayer::Navbar,
        "没有动作按钮时进不了横幅层"
    );
}

/// 横幅整个消失（刷新成功 / 用户关掉）时，停在横幅层的焦点退回顶栏。
#[test]
fn focus_falls_back_to_the_navbar_when_the_banner_disappears() {
    let app = setup_library();
    app.set_banner(Some(retry_banner()));
    press(&app, Key::UpArrow);
    press(&app, Key::UpArrow);
    assert_eq!(app.focus_layer(), FocusLayer::Banner, "前提：停在横幅层");

    app.set_banner(None);
    assert!(!app.ui().get_banner_visible(), "前提：横幅已收起");
    assert_eq!(app.focus_layer(), FocusLayer::Navbar, "焦点回顶栏，不悬空");
    assert_eq!(app.nav_focus(), 0, "顶栏焦点仍是当前标签（库页的标签 0）");

    // `Esc` 仍然只退一层：先回内容层，再返回上一页。
    press(&app, Key::Escape);
    assert_eq!(app.focus_layer(), FocusLayer::Content);
    assert_eq!(app.page(), Page::Library, "第一下 Esc 没有返回上一页");
    press(&app, Key::Escape);
    assert_eq!(app.page(), Page::Home);
}

/// 进过横幅层之后，横幅没有动作按钮时 `↑` 只停在顶栏（不会进一个没有控件的层）。
#[test]
fn a_banner_without_an_action_is_not_a_focus_layer() {
    let app = setup_library();
    app.set_banner(Some(BannerData::new(
        "未连接服务器：在应用内连接服务器",
        BannerLevel::Info,
    )));
    assert!(app.ui().get_banner_visible(), "前提：横幅是显示的");
    assert!(app.ui().get_banner_action_label().is_empty());

    press(&app, Key::UpArrow);
    assert_eq!(app.focus_layer(), FocusLayer::Navbar);
    press(&app, Key::UpArrow);
    assert_eq!(
        app.focus_layer(),
        FocusLayer::Navbar,
        "没有动作按钮：顶栏就是最高层"
    );
    assert_eq!(app.focus_layer().name(), "navbar");
}

/// 横幅层 `↓` 回顶栏（不是直接回内容层），`Enter` 在横幅层之外仍然是原来的语义。
#[test]
fn down_from_the_banner_returns_to_the_navbar() {
    let app = setup_library();
    app.set_banner(Some(retry_banner()));
    press(&app, Key::UpArrow);
    press(&app, Key::UpArrow);
    assert_eq!(app.focus_layer(), FocusLayer::Banner);

    press(&app, Key::DownArrow);
    assert_eq!(app.focus_layer(), FocusLayer::Navbar, "↓ 先回顶栏");
    press(&app, Key::DownArrow);
    assert_eq!(app.focus_layer(), FocusLayer::Content, "再 ↓ 回内容层");
    assert_eq!(app.page(), Page::Library, "全程没有换页");
    settle(&app);
}

/// 横幅上的动作按钮仍然在可交互目标清单里（调试通道 `targets` 能看见它），
/// 并且点击与 Enter 走同一条回调。
#[test]
fn the_banner_target_is_still_registered_for_the_debug_channel() {
    let app = setup_library();
    app.set_banner(Some(retry_banner()));
    app.ui().show().expect("显示窗口");
    settle(&app);

    let fired = Rc::new(RefCell::new(0));
    {
        let fired = fired.clone();
        app.on_banner_action(move || *fired.borrow_mut() += 1);
    }
    // 鼠标路径：`banner.action` 是横幅按钮自己登记的条件子树目标。
    app.refresh_targets();
    assert!(
        app.click_target("banner.action").is_some(),
        "横幅动作按钮必须在 `targets` 里：{:?}",
        app.targets()
            .iter()
            .map(|target| target.id.clone())
            .collect::<Vec<_>>()
    );
    assert_eq!(*fired.borrow(), 1, "点击触发同一条回调");
}

/// 详情页：不画顶栏，横幅是它上面唯一的一层 chrome —— hero 按钮行按 `↑` 直接到
/// 横幅（修复前这两页没有 chrome 层，横幅动作只有鼠标能点）。
fn setup_detail() -> App {
    let app = setup(960.0, 600.0);
    app.set_home(&home_filled());
    app.show_home();
    app.set_detail(&common::detail_view());
    assert!(app.open_detail("dune"), "前提：进详情页");
    assert_eq!(app.page(), Page::Detail);
    app
}

#[test]
fn detail_page_reaches_the_banner_from_the_first_row() {
    let app = setup_detail();
    app.set_banner(Some(retry_banner()));
    assert!(app.ui().get_banner_visible(), "详情页照常显示横幅");
    assert_eq!(app.focus_layer(), FocusLayer::Content, "前提：焦点在内容层");

    press(&app, Key::UpArrow);
    assert_eq!(
        app.focus_layer(),
        FocusLayer::Banner,
        "详情页首行 ↑ = 横幅（没有顶栏这一层）"
    );
    assert_eq!(app.banner_focus(), 0);

    let fired = Rc::new(RefCell::new(0));
    {
        let fired = fired.clone();
        app.on_banner_action(move || *fired.borrow_mut() += 1);
    }
    press(&app, Key::Return);
    assert_eq!(*fired.borrow(), 1, "Enter = 点那个按钮");
    assert_eq!(app.page(), Page::Detail, "触发横幅动作没有换页");
    assert_eq!(
        app.focus_layer(),
        FocusLayer::Content,
        "触发后焦点回详情页内容层"
    );

    // `↓` 也直接回内容层：详情页没有顶栏，不能停在一个看不见的层上。
    press(&app, Key::UpArrow);
    assert_eq!(app.focus_layer(), FocusLayer::Banner);
    press(&app, Key::DownArrow);
    assert_eq!(app.focus_layer(), FocusLayer::Content, "↓ 回内容层");
}

/// 详情页里横幅没有动作按钮时不占层：`↑` 停在原地（不会进空层，也不会冒出一个
/// 详情页画不出来的顶栏）。
#[test]
fn detail_page_has_no_banner_layer_without_an_action() {
    let app = setup_detail();
    app.set_banner(Some(retry_banner()));
    press(&app, Key::UpArrow);
    assert_eq!(app.focus_layer(), FocusLayer::Banner, "前提：停在横幅层");

    // 横幅换成「正在重新连接…」（没有按钮）：焦点退回详情页内容层。
    app.set_banner(Some(retrying_banner()));
    assert_eq!(
        app.focus_layer(),
        FocusLayer::Content,
        "按钮没了：详情页没有顶栏可退，直接回内容层"
    );
    press(&app, Key::UpArrow);
    assert_eq!(
        app.focus_layer(),
        FocusLayer::Content,
        "没有槽位进不去横幅层"
    );
}

/// 播放页不显示横幅（播放时不打扰）；数据留在 `App::banner()` 里，退出播放后
/// 原样出现。
#[test]
fn the_banner_is_hidden_while_playing_and_comes_back_afterwards() {
    let app = setup_detail();
    app.set_banner(Some(retry_banner()));
    assert!(app.ui().get_banner_visible(), "前提：详情页显示横幅");

    assert!(app.play("dune"), "前提：起播");
    assert_eq!(app.page(), Page::Player);
    assert!(
        !app.ui().get_banner_visible(),
        "播放页不显示横幅（画面与自己的控制层不该被故障提示挡）"
    );
    assert!(
        app.banner().is_some(),
        "横幅数据仍保留在 State 里，退出播放后不用上层重推"
    );

    // 播放中状态又变了（后台刷新失败）：照样不画，但数据是最新的。
    let failed =
        BannerData::new("无法刷新服务器数据：网络不可达", BannerLevel::Warning).with_action("重试");
    app.set_banner(Some(failed.clone()));
    assert!(!app.ui().get_banner_visible(), "播放中仍然不画");

    assert!(app.go_back(), "退出播放回详情页");
    assert_eq!(app.page(), Page::Detail);
    assert!(app.ui().get_banner_visible(), "退出播放后横幅回来");
    assert_eq!(
        app.ui().get_banner_text().as_str(),
        failed.text,
        "回来的是播放期间的最新文案"
    );
    assert_eq!(app.ui().get_banner_action_label().as_str(), "重试");
}

/// 横幅隐藏后，调试通道读到的是**空文案**：`view.banner.text` / `action` 不能
/// 还留着上一句（否则“横幅已收起”与“横幅显示着上一句”分不清）。
#[test]
fn hiding_the_banner_clears_the_probe_text_and_action() {
    let app = setup_library();
    app.set_banner(Some(retry_banner()));
    assert_eq!(app.ui().get_banner_text().as_str(), retry_banner().text);
    assert_eq!(app.ui().get_banner_action_label().as_str(), "重试");

    app.set_banner(None);
    assert!(!app.ui().get_banner_visible(), "前提：横幅已收起");
    assert_eq!(
        app.ui().get_banner_text().as_str(),
        "",
        "隐藏时文案清空，不留上一句"
    );
    assert_eq!(
        app.ui().get_banner_action_label().as_str(),
        "",
        "隐藏时动作标签同样清空"
    );
    assert!(app.banner().is_none());
}
