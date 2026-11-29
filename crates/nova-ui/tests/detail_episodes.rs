// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 剧集详情页的选集面板：季选择器、集行、焦点 / 滚动、单集起播与「迟到详情」。
//!
//! 这里的用例分两类（任务要求每类都写明）：
//! - **新功能测试**：选集面板 / 季选择器 / 单集起播本身是新做的，修复前根本没有
//!   这些目标与回调（`detail.season` / `detail.episode.*` / `play-episode`），
//!   所以“修复前失败”是显然的；
//! - **回归测试**：`play()` 的 R7-D3 路由纠正（电影必须保留）与「迟到详情」的
//!   归属校验（剧集不能在新路由下播旧列表里的集）——修复前分别会播错片 /
//!   轮到别的剧的集。

mod common;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use common::{episode_row, init_backend, install_backdrops, install_thumbs, series_detail_view};
use nova_ui::{App, AppWindow, Page, Route};
use slint::ComponentHandle;
use slint::Model as _;
use slint::platform::{Key, WindowEvent};

const WINDOW_W: f32 = 1280.0;
const WINDOW_H: f32 = 800.0;

fn window() -> App {
    window_sized(WINDOW_W, WINDOW_H)
}

fn window_sized(width: f32, height: f32) -> App {
    init_backend();
    let app = App::new_with(AppWindow::new().expect("创建窗口"));
    app.ui().set_window_w(width);
    app.ui().set_window_h(height);
    app.ui()
        .window()
        .set_size(slint::LogicalSize::new(width, height));
    app
}

/// 打开剧集详情页并结算布局（`show()` 之后才会有几何）。
fn show_series(app: &App, view: &nova_ui::DetailView) {
    install_backdrops(app, &["s1"]);
    app.set_detail(view);
    app.open_detail("s1");
    app.ui().show().expect("显示窗口");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(400));
}

/// 推进两轮目标登记（条件子树 / `for` 元素的登记要两拍，见 `interaction_targets`）。
fn settle(app: &App) {
    for _ in 0..2 {
        app.refresh_targets();
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(40));
    }
}

fn press(app: &App, key: Key) {
    let window = app.ui().window();
    let text: slint::SharedString = key.into();
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
}

fn press_n(app: &App, key: Key, count: usize) {
    for _ in 0..count {
        press(app, key);
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(40));
    }
}

/// 按窗口坐标点击（与调试通道 `click` 同一条路径：先移动、再按 / 放）。
fn click(app: &App, x: f32, y: f32) {
    let position = slint::LogicalPosition::new(x, y);
    for event in [
        WindowEvent::PointerMoved { position },
        WindowEvent::PointerPressed {
            position,
            button: slint::platform::PointerEventButton::Left,
        },
        WindowEvent::PointerReleased {
            position,
            button: slint::platform::PointerEventButton::Left,
        },
    ] {
        app.ui().window().dispatch_event(event);
    }
}

fn season_count(app: &App) -> i32 {
    app.ui().get_detail().seasons.row_count() as i32
}

fn episode_count(app: &App) -> usize {
    app.ui().get_detail().episodes.row_count()
}

/// 新功能测试：只有一季时没有季选择器（没有可切的东西），多季时才有。
#[test]
fn season_selector_appears_only_with_multiple_seasons() {
    let app = window();
    let mut single = series_detail_view();
    single.seasons.truncate(1);
    show_series(&app, &single);
    settle(&app);
    assert_eq!(season_count(&app), 1);
    assert!(
        app.target("detail.season").is_none(),
        "一季时不该有季选择器（清单：{:?}）",
        app.targets().iter().map(|t| &t.id).collect::<Vec<_>>()
    );

    let app = window();
    show_series(&app, &series_detail_view());
    settle(&app);
    assert_eq!(season_count(&app), 3);
    assert!(
        app.target("detail.season").is_some(),
        "多季时的季选择器必须进目标清单"
    );
}

/// 新功能测试：集行的数量与字段来自视图模型（集号 / 标题 / 时长 / 简介 / 进度），
/// 每一集都登记成 `detail.episode.<i>`。
#[test]
fn episode_rows_carry_the_model_fields() {
    let app = window();
    show_series(&app, &series_detail_view());
    settle(&app);

    let model = app.ui().get_detail().episodes;
    assert_eq!(model.row_count(), 3);
    let third = model.row_data(2).expect("第三集");
    assert_eq!(third.number, "3");
    assert_eq!(third.title, "收网");
    assert_eq!(third.duration, "45 分钟");
    assert!(!third.overview.is_empty());
    assert_eq!(third.progress, -1.0, "没有进度的集不画进度条");

    let second = model.row_data(1).expect("第二集");
    assert!((second.progress - 0.5).abs() < f32::EPSILON);

    // 目标：至少第一行在首屏（面板在 hero 下部，往下几行要滚动才进视口）。
    assert_eq!(episode_count(&app), 3);
    assert!(
        app.target("detail.episode.0").is_some(),
        "第一集必须登记成目标（清单：{:?}）",
        app.targets().iter().map(|t| &t.id).collect::<Vec<_>>()
    );
}

/// 新功能测试：`↓` / `↑` 在集之间移动焦点，并把焦点行滚进视口。
///
/// 焦点行：`0` = 「我的列表」，`1` = 季选择器（多季），`2..` = 每一集。
/// 修复前剧集页只有一行（`focus_rows = vec![1]`），`↓` 根本不会动。
#[test]
fn arrow_keys_move_between_episodes_and_scroll_them_into_view() {
    let app = window();
    show_series(&app, &series_detail_view());
    settle(&app);
    let base = app.ui().get_detail_episode_base();
    assert_eq!(base, 2, "多季时季选择器占一格，第一集从 2 开始");
    assert_eq!(app.focus_index(), 0, "初始焦点在「我的列表」");

    press_n(&app, Key::DownArrow, 1);
    assert_eq!(app.focus_index(), 1, "第一次 ↓ 到季选择器");
    press_n(&app, Key::DownArrow, 1);
    assert_eq!(app.focus_index() as i32, base, "再按 ↓ 到第一集");
    press_n(&app, Key::DownArrow, 1);
    assert_eq!(app.focus_index() as i32, base + 1, "↓ 逐集移动");

    // 焦点行完整落在视口里（探针是视口相对坐标）。
    let top = f64::from(app.ui().get_detail_focus_top());
    let bottom = f64::from(app.ui().get_detail_focus_bottom());
    let viewport = f64::from(app.ui().get_detail_viewport_h());
    assert!(top >= 0.0, "焦点行上沿在视口里：{top}");
    assert!(
        bottom <= viewport,
        "焦点行下沿在视口里：{bottom} / {viewport}"
    );

    press_n(&app, Key::UpArrow, 1);
    assert_eq!(app.focus_index() as i32, base, "↑ 回到上一集");
}

/// 新功能测试：更长的集列表里，`↓` 走到下面几集时页面跟着滚（不是原地不动）。
#[test]
fn long_episode_list_scrolls_with_the_focus() {
    let app = window();
    let mut view = series_detail_view();
    view.seasons.truncate(1); // 单季：第一集是 1，便于数下标
    view.episodes = (1..=12)
        .map(|index| {
            episode_row(
                &format!("s1-1-{index}"),
                &index.to_string(),
                &format!("第 {index} 集"),
            )
        })
        .collect();
    show_series(&app, &view);
    settle(&app);
    assert_eq!(app.ui().get_detail_episode_base(), 1);
    assert_eq!(app.ui().get_detail_scroll_y(), 0.0, "起点在顶部");

    press_n(&app, Key::DownArrow, 6);
    assert_eq!(app.focus_index(), 6, "焦点在第 6 集");
    assert!(
        app.ui().get_detail_scroll_y() < 0.0,
        "走到下面几集时页面必须滚动（scroll-y = {}）",
        app.ui().get_detail_scroll_y()
    );
    let top = f64::from(app.ui().get_detail_focus_top());
    let bottom = f64::from(app.ui().get_detail_focus_bottom());
    let viewport = f64::from(app.ui().get_detail_viewport_h());
    assert!(
        top >= 0.0 && bottom <= viewport,
        "焦点行要在视口内：{top}..{bottom} / {viewport}"
    );
}

/// 新功能测试：`Enter` 播放焦点所在的那一集（不是剧集本体）。
#[test]
fn enter_plays_the_focused_episode() {
    let app = window();
    show_series(&app, &series_detail_view());
    settle(&app);
    let base = app.ui().get_detail_episode_base() as usize;

    // 焦点放到第三集（= 季选择器之后的第 3 行）。
    app.ui().set_detail_focus((base + 2) as i32);
    press(&app, Key::Return);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(40));

    assert_eq!(app.page(), Page::Player, "Enter 应当起播");
    assert_eq!(
        app.current_route(),
        Some(Route::Player {
            item_id: "s1-1-3".to_string()
        }),
        "播放的必须是焦点所在的那一集"
    );
}

/// 回归（R7-D3）：整片起播仍然以**路由**为准——详情数据晚到一拍、渲染出来的
/// `detail.item-id` 还是上一部片时，点击「播放」不能播错片。
///
/// 构造方式：路由停在 `Detail{dune}`，而渲染出来的详情是 `other`，直接派发
/// `play-item("other")`（界面按钮传的就是渲染出来的 id）。修复前（不纠正）会压入
/// `Player{other}`。
#[test]
fn movie_play_still_corrects_to_the_route_item() {
    let app = window();
    let mut stale = common::detail_view();
    stale.item_id = "other".to_string();
    stale.title = "上一部片".to_string();
    install_backdrops(&app, &["other"]);
    app.set_detail(&stale);
    app.open_detail("dune");
    assert_eq!(
        app.current_route(),
        Some(Route::Detail {
            item_id: "dune".to_string()
        }),
        "前提：路由是 dune"
    );

    app.ui().invoke_play_item("other".into());
    assert_eq!(
        app.current_route(),
        Some(Route::Player {
            item_id: "dune".to_string()
        }),
        "R7-D3 的路由纠正必须保留：不能播渲染数据里的 other"
    );
}

/// 回归（迟到详情）：剧集详情里点到的集必须属于**当前路由剧集**已经渲染出来的
/// 集列表。路由已经换成 A、界面还贴着 B 的集列表时，Enter 不能把 B 的集播出去。
///
/// 修复前 `play_current` 只有「剧集 → 切我的列表」一条路径，不会误播；新加的
/// `play_episode` 如果只信渲染出来的列表就会在这里起播。用例锁住归属校验。
#[test]
fn late_series_detail_cannot_play_episodes_from_another_series() {
    let app = window();
    let late = series_detail_view(); // item_id = s1，集 id 是 s1-1-*
    install_backdrops(&app, &["s1"]);
    app.set_detail(&late);
    app.open_detail("s9"); // 路由换成另一部剧
    assert_eq!(
        app.current_route(),
        Some(Route::Detail {
            item_id: "s9".to_string()
        })
    );

    let base = app.ui().get_detail_episode_base() as usize;
    app.ui().set_detail_focus((base + 2) as i32);
    press(&app, Key::Return);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(40));

    assert_eq!(app.page(), Page::Detail, "不能起播旧详情的集");
    assert_eq!(
        app.current_route(),
        Some(Route::Detail {
            item_id: "s9".to_string()
        }),
        "路由必须留在当前剧集上"
    );
}

/// 新功能测试：季选择器的键盘交互——`Enter` 展开、`↓`/`↑` 移动光标、
/// `Enter` 确认（回调带出季 id，焦点留在季选择器上，再按 `Enter` 重新展开）、
/// `Esc` 关闭。
#[test]
fn season_selector_keyboard_expands_selects_and_closes() {
    let app = window();
    show_series(&app, &series_detail_view());
    settle(&app);

    let picked = Rc::new(RefCell::new(Vec::<String>::new()));
    let sink = Rc::clone(&picked);
    app.on_season_selected(move |id| sink.borrow_mut().push(id.to_string()));

    // 焦点到季选择器（1），Enter 展开。
    press_n(&app, Key::DownArrow, 1);
    assert_eq!(app.focus_index(), 1);
    press(&app, Key::Return);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(40));
    assert!(app.ui().get_detail_season_open(), "Enter 应当展开季选择器");
    assert_eq!(app.ui().get_detail_season_cursor(), 0, "光标从当前季开始");

    // ↓ 到第二季，Enter 确认。
    press_n(&app, Key::DownArrow, 1);
    assert_eq!(app.ui().get_detail_season_cursor(), 1);
    press(&app, Key::Return);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(40));
    assert!(!app.ui().get_detail_season_open(), "确认后菜单收起");
    assert_eq!(picked.borrow().as_slice(), ["s1-2"], "回调要带季 id");
    assert_eq!(
        app.focus_index(),
        1,
        "切季后焦点停在季选择器上（不跟数据跳到第一集）"
    );
    // 再按一次 Enter：焦点还在季选择器上 → 重新打开菜单（不是起播）。
    press(&app, Key::Return);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(80));
    assert!(
        app.ui().get_detail_season_open(),
        "焦点在季选择器上时 Enter 重新打开菜单"
    );
    press(&app, Key::Escape);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(40));
    assert!(!app.ui().get_detail_season_open());

    // Esc：展开后第一次 Esc 只关菜单，不返回上一页。
    app.ui().set_detail_focus(1);
    press(&app, Key::Return);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(40));
    assert!(app.ui().get_detail_season_open());
    press(&app, Key::Escape);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(40));
    assert!(!app.ui().get_detail_season_open(), "Esc 收起季选择器");
    assert_eq!(app.page(), Page::Detail, "第一次 Esc 不离开详情页");
}

/// 回归：展开的季下拉不能被集行盖住。
///
/// 季选项是声明在 `for episode` 之前的浮层：Slint 按声明顺序绘制、命中测试逆序，
/// 所以选项行与集行重叠时，点的会落到**集行**上并直接起播（本该是“选中这一季”）。
/// 这里按 `detail.season.option.1` 的目标坐标点击：必须触发切季回调、不改路由，
/// 而且 `play` 回调一次都不能响。
#[test]
fn clicking_a_season_option_does_not_hit_the_episode_rows() {
    let app = window();
    let view = series_detail_view();
    show_series(&app, &view);
    settle(&app);

    let played = Rc::new(RefCell::new(Vec::<String>::new()));
    let sink = Rc::clone(&played);
    app.on_play(move |id| sink.borrow_mut().push(id.to_string()));

    // 模拟 `Shell::apply_series`：选中一季后重贴详情（真正的切季数据由上层拉）。
    let picked = Rc::new(RefCell::new(Vec::<String>::new()));
    let base_view = view.clone();
    {
        let sink = Rc::clone(&picked);
        let app_weak = app.ui().as_weak();
        app.on_season_selected(move |id| {
            sink.borrow_mut().push(id.to_string());
            let mut next = base_view.clone();
            next.selected_season = base_view
                .seasons
                .iter()
                .position(|season| season.id == id)
                .unwrap_or(0);
            if let Some(ui) = app_weak.upgrade() {
                ui.set_detail(nova_ui::pages::convert::detail_data(
                    &next,
                    &Default::default(),
                ));
            }
        });
    }

    // 先展开季菜单。
    press_n(&app, Key::DownArrow, 1);
    assert_eq!(app.focus_index(), 1, "焦点在季选择器上");
    press(&app, Key::Return);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(80));
    settle(&app);
    assert!(app.ui().get_detail_season_open());
    let option = app
        .target("detail.season.option.1")
        .expect("展开后第二季选项必须是目标");
    click(&app, option.center().0, option.center().1);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));

    assert_eq!(
        picked.borrow().as_slice(),
        ["s1-2"],
        "点季选项应当触发切季回调"
    );
    assert!(
        played.borrow().is_empty(),
        "不能落到集行上起播（误触：{:?}）",
        played.borrow()
    );
    assert_eq!(app.page(), Page::Detail, "不能离开详情页");
    assert!(
        matches!(app.current_route(), Some(Route::Detail { .. })),
        "路由不能被改成播放页"
    );
    assert_eq!(app.ui().get_detail().selected_season, 1, "选中的季要跟着变");
}

/// 回归（真机事故）：鼠标点季选项后，焦点必须停在**季选择器**上，不能继续
/// 停在「我的列表」/ 集行上——否则用户以为焦点没动，一按 Enter 就起播第一集。
///
/// 判据：点完 option 再按 Enter，应当**重新打开季菜单**（焦点在季选择器上的语义），
/// 不能起播、也不能切「我的列表」。
#[test]
fn clicking_a_season_option_then_enter_reopens_the_menu() {
    let app = window();
    show_series(&app, &series_detail_view());
    settle(&app);

    let played = Rc::new(RefCell::new(Vec::<String>::new()));
    let sink = Rc::clone(&played);
    app.on_play(move |id| sink.borrow_mut().push(id.to_string()));

    // 鼠标打开菜单。
    let entry = app.target("detail.season").expect("季选择器入口");
    click(&app, entry.center().0, entry.center().1);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(80));
    assert!(app.ui().get_detail_season_open(), "前提：菜单已展开");
    settle(&app);

    // 鼠标点第二季。
    let option = app.target("detail.season.option.1").expect("第二季选项");
    click(&app, option.center().0, option.center().1);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(80));
    assert!(!app.ui().get_detail_season_open(), "点选项后菜单收起");
    assert_eq!(app.ui().get_detail_focus(), 1, "焦点必须停在季选择器上");

    // 再按 Enter：重新打开季菜单，而不是起播。
    press(&app, Key::Return);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(80));
    assert!(
        app.ui().get_detail_season_open(),
        "焦点在季选择器上，Enter 应当重新打开季菜单"
    );
    assert!(
        played.borrow().is_empty(),
        "不能起播（误播：{:?}）",
        played.borrow()
    );
}

/// 回归：季菜单的展开态不能跨条目残留。
///
/// 打开季菜单后离开（条目变化），再打开另一部**单季**剧集：菜单必须已经收起，
/// `↓` 才能正常把焦点移到集上（残留的展开态会把方向键截去移动季光标）。
#[test]
fn season_menu_state_does_not_leak_to_the_next_detail() {
    let app = window();
    show_series(&app, &series_detail_view());
    settle(&app);
    press_n(&app, Key::DownArrow, 1);
    press(&app, Key::Return);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(80));
    assert!(app.ui().get_detail_season_open(), "前提：季菜单已展开");

    // 换条目：单季剧集（没有季选择器）。
    let mut other = series_detail_view();
    other.item_id = "s2".to_string();
    other.seasons.truncate(1);
    other.episodes = vec![episode_row("s2-1-1", "1", "新的开始")];
    app.set_detail(&other);
    app.open_detail("s2");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(80));
    settle(&app);
    assert!(!app.ui().get_detail_season_open(), "换条目后季菜单必须收起");

    // 方向键要能正常移动焦点：0 = 「我的列表」→ 1 = 第一集。
    assert_eq!(app.focus_index(), 0);
    press_n(&app, Key::DownArrow, 1);
    assert_eq!(app.focus_index(), 1, "↓ 应当把焦点移到第一集");
}

/// 新功能测试：季选择器在没有集时也要显示（默认季拉取失败还能切别的季），
/// 集列表为空时给一行空态文案；焦点行同步保留季选择器一格。
#[test]
fn season_selector_stays_available_without_episodes() {
    let app = window();
    let mut view = series_detail_view();
    view.episodes.clear();
    show_series(&app, &view);
    settle(&app);

    assert_eq!(app.ui().get_detail_episode_base(), 2, "季选择器仍占一格");
    assert!(
        app.target("detail.season").is_some(),
        "没有集时季选择器仍要能点（清单：{:?}）",
        app.targets().iter().map(|t| &t.id).collect::<Vec<_>>()
    );
    press_n(&app, Key::DownArrow, 1);
    assert_eq!(app.focus_index(), 1, "焦点能到季选择器");
    press(&app, Key::Return);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(80));
    assert!(app.ui().get_detail_season_open(), "没有集时季菜单也能展开");
}

/// 回归：切季后焦点停在季选择器上，并且**选择器要回到视口里**（第一集可能早就
/// 被滚出视口了；季菜单是流动布局，展开 / 收起还会改内容高度）。
#[test]
fn switching_season_brings_the_selector_back_into_view() {
    let app = window();
    let mut view = series_detail_view();
    view.episodes = (1..=12)
        .map(|index| {
            episode_row(
                &format!("s1-1-{index}"),
                &index.to_string(),
                &format!("第 {index} 集"),
            )
        })
        .collect();
    show_series(&app, &view);
    settle(&app);
    let base = app.ui().get_detail_episode_base() as usize;
    let viewport = f64::from(app.ui().get_detail_viewport_h());

    // 焦点滚到很下面的集（季选择器已经离开视口）。
    app.ui().set_detail_focus((base + 9) as i32);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(80));
    assert!(app.ui().get_detail_scroll_y() < 0.0, "前提：页面已滚下去");

    // 焦点回到季选择器：选择器要滚进视口。
    app.ui().set_detail_focus(1);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(80));
    let top = f64::from(app.ui().get_detail_season_top());
    let bottom = f64::from(app.ui().get_detail_season_bottom());
    assert!(
        top >= 0.0 && bottom <= viewport,
        "季选择器要在视口里：{top}..{bottom} / {viewport}"
    );

    // 键盘确认切季：焦点留在季选择器上，选择器仍在视口里。
    press(&app, Key::Return);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(80));
    press_n(&app, Key::DownArrow, 1);
    press(&app, Key::Return);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));
    assert!(!app.ui().get_detail_season_open());
    assert_eq!(app.ui().get_detail_focus(), 1, "切季后焦点停在季选择器上");
    let top = f64::from(app.ui().get_detail_season_top());
    let bottom = f64::from(app.ui().get_detail_season_bottom());
    assert!(
        top >= 0.0 && bottom <= viewport,
        "切季后季选择器仍要在视口里：{top}..{bottom} / {viewport}"
    );
}

/// 新功能测试：没有缩略图时不占位——缩略图那块位置不被预留，文字顶到集号右侧；
/// 有缩略图时同一块区域会被图占住。
///
/// 断言用**真实渲染结果**：取一帧快照，在集行中线、缩略图区域的中间采样一个像素。
/// 没有图时那里是详情页底色（行是透明底），有图时是程序化缩略图的颜色。
#[test]
fn episode_without_thumb_does_not_reserve_space() {
    let app = window();
    let view = series_detail_view();
    // 不装 backdrop：没有背景图时详情页的底板是**纯纵向**渐变，同一行里背景色
    // 与 x 无关，才能把“这块空着”与“这块被图占住”用像素区分开。
    app.set_detail(&view);
    app.open_detail("s1");
    app.ui().show().expect("显示窗口");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(400));
    settle(&app);

    let row = app.target("detail.episode.0").expect("第一集目标");
    let (_, row_center_y) = row.center();
    // 缩略图区域的水平中点：行内容 = 集号列（40）+ 间距（12）+ 缩略图（224）。
    let thumb_center_x = row.x + 12.0 + 40.0 + 12.0 + 112.0;
    // 同一行右侧的空白处作参照（行高亮是透明底，两者应当同色）。
    let blank = sample(&app, row.x + row.width - 24.0, row_center_y);
    let reserved = sample(&app, thumb_center_x, row_center_y);
    assert_eq!(
        reserved, blank,
        "没有缩略图时这块位置不该被占住（应与其他空白处同色）"
    );

    // 装上缩略图后重贴同一份视图：这块位置应当变成图片。
    install_thumbs(&app, &["s1-1-1", "s1-1-2", "s1-1-3"]);
    app.set_detail(&view);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(200));
    let rendered = sample(&app, thumb_center_x, row_center_y);
    assert_ne!(
        rendered, blank,
        "有缩略图时这块位置必须画上图片（实测 {rendered:?}，空白 {blank:?}）"
    );
}

/// 取一帧快照并在窗口坐标 `(x, y)` 处采样 RGB。
fn sample(app: &App, x: f32, y: f32) -> [u8; 3] {
    let buffer = app.ui().window().take_snapshot().expect("软件渲染器快照");
    let width = buffer.width() as i64;
    let px = i64::from(x.round() as i32).clamp(0, width - 1) as u32;
    let py = i64::from(y.round() as i32).clamp(0, i64::from(buffer.height()) - 1) as u32;
    let pixel = buffer.as_slice()[(py * buffer.width() + px) as usize];
    [pixel.r, pixel.g, pixel.b]
}

/// S4：剧集算出下一集后 hero 有了播放按钮——焦点行 `0` 从「我的列表」换成
/// 「▶ 播放」，`Enter` 起播的是 `play_target`（下一集），不是路由里的剧集本体。
#[test]
fn series_hero_enter_plays_the_next_episode() {
    let app = window();
    let mut view = series_detail_view();
    view.playable = true;
    view.play_target = Some("s1-1-2".to_string());
    view.play_label = "继续 第1季第2集".to_string();
    show_series(&app, &view);
    settle(&app);

    let played = Rc::new(RefCell::new(None::<String>));
    let sink = Rc::clone(&played);
    app.on_play(move |id| *sink.borrow_mut() = Some(id.to_string()));

    // 多季 → 季选择器占 1，第一集从 2 开始；hero 播放按钮仍是 0。
    assert_eq!(app.ui().get_detail_episode_base(), 2);
    app.ui().set_detail_focus(0);
    press(&app, Key::Return);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(40));

    assert_eq!(
        played.borrow().as_deref(),
        Some("s1-1-2"),
        "hero 播放按钮要起播 play_target（下一集），不是剧集本体"
    );
    assert!(matches!(
        app.current_route(),
        Some(Route::Player { item_id }) if item_id == "s1-1-2"
    ));
}

/// 没有可播的集（离线且没缓存 / 拉取失败）时按钮下架：焦点行 `0` 回到
/// 「我的列表」，`Enter` 仍是切换列表（不会复活一个不存在的播放按钮）。
#[test]
fn series_without_episodes_keeps_my_list_on_the_first_row() {
    let app = window();
    let mut view = series_detail_view();
    view.episodes.clear();
    view.playable = false;
    view.play_target = None;
    show_series(&app, &view);
    settle(&app);

    let hits = Rc::new(RefCell::new(0));
    let sink = Rc::clone(&hits);
    app.on_detail_my_list_toggle(move || *sink.borrow_mut() += 1);

    app.ui().set_detail_focus(0);
    press(&app, Key::Return);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(40));
    assert_eq!(*hits.borrow(), 1, "焦点 0 是「我的列表」，Enter 切换列表");
    assert_eq!(app.page(), Page::Detail, "不能起播");
}

/// S4b（新功能）：剧集 hero 的 `play_target` 可能是**还没加载的那一季**的集
/// （服务端 `NextUp` 按整部剧算，与面板选中的季无关）。归属校验因此放宽为
/// 「属于这部剧」：目标等于 `nova-app` 算好的 `detail.play_target` 就能起播，
/// 不再要求它出现在渲染出来的集列表里。
///
/// 修复前：`play_episode` 只认 `detail.episodes`，hero 指向第 2 季时按 `Enter`
/// 一点反应都没有（这里断言的路由不会变成播放页）。
#[test]
fn hero_play_target_outside_the_rendered_season_plays() {
    let app = window();
    let mut view = series_detail_view();
    // 面板停在第 1 季（`s1-1-*`），hero 指向第 2 季第 1 集。
    view.playable = true;
    view.play_target = Some("s1-2-1".to_string());
    view.play_label = "播放 第2季第1集".to_string();
    show_series(&app, &view);
    settle(&app);

    let played = Rc::new(RefCell::new(Vec::<String>::new()));
    let sink = Rc::clone(&played);
    app.on_play(move |id| sink.borrow_mut().push(id.to_string()));

    app.ui().invoke_play_episode("s1-2-1".into());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(40));

    assert_eq!(
        played.borrow().as_slice(),
        ["s1-2-1"],
        "hero 的起播目标必须真的起播（放宽到「属于这部剧」）"
    );
    assert!(
        matches!(app.current_route(), Some(Route::Player { item_id }) if item_id == "s1-2-1"),
        "路由要压到这一集：{:?}",
        app.current_route()
    );
}

/// 放宽之后的边界：**别的剧**的集（既不在渲染列表里、也不是 hero 的
/// `play_target`）仍然被拒绝。归属校验只在 `nova-app` 采纳 `NextUp` 时按
/// 「集的季的父是这部剧」放宽，界面这一层不接受任意 id。
#[test]
fn episodes_from_another_series_are_still_rejected() {
    let app = window();
    let mut view = series_detail_view();
    view.playable = true;
    view.play_target = Some("s1-2-1".to_string());
    view.play_label = "播放 第2季第1集".to_string();
    show_series(&app, &view);
    settle(&app);

    let played = Rc::new(RefCell::new(Vec::<String>::new()));
    let sink = Rc::clone(&played);
    app.on_play(move |id| sink.borrow_mut().push(id.to_string()));

    app.ui().invoke_play_episode("s9-1-1".into());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(40));

    assert!(played.borrow().is_empty(), "别的剧的集不能起播");
    assert_eq!(
        app.current_route(),
        Some(Route::Detail {
            item_id: "s1".to_string()
        }),
        "路由必须留在当前剧集上"
    );
}

/// S4b（切季窗口）：选集面板切到还没拉回来的那一季时集列表被清空，旧季的集行
/// 不能再起播——即使旧行的 id 还留在某处（迟到的一帧 / 程序化派发），归属校验也只认
/// 当前渲染出来的集，外加 hero 的 `play_target`。
#[test]
fn stale_episode_rows_are_rejected_after_the_list_is_cleared() {
    let app = window();
    let mut view = series_detail_view();
    view.selected_season = 1; // 切到「第 2 季」
    view.episodes = Vec::new(); // 这一季的集还没拉回来
    view.playable = true;
    view.play_target = Some("s1-2-1".to_string());
    view.play_label = "播放 第2季第1集".to_string();
    show_series(&app, &view);
    settle(&app);

    let played = Rc::new(RefCell::new(Vec::<String>::new()));
    let sink = Rc::clone(&played);
    app.on_play(move |id| sink.borrow_mut().push(id.to_string()));

    // 旧季（第 1 季）的集：不在渲染列表里，也不是 hero 的起播目标。
    app.ui().invoke_play_episode("s1-1-2".into());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(40));
    assert!(
        played.borrow().is_empty(),
        "清空集列表后不能播旧季的集：{:?}",
        played.borrow()
    );
    assert_eq!(app.page(), Page::Detail);
}

/// 选集面板的几何不变量：`episode-rows-top`（`body.y + body.height − 集行总高` 反推）
/// 必须等于第一条集行的**真实** y（内容坐标，误差 ≤ 1px）。
///
/// 这个反推成立的前提是「末行下沿 = 内容块下沿」（集行是选集面板的最后几个子项，
/// 面板又是内容块的最后一块）。以后有人在集行后面加 footer、或改行高 / 行距，
/// 反推值会先错，这条测试随之变红——这正是它存在的意义（`episode-rows-top` 同时
/// 参与可见集窗口的换算，错了会请求到错误的剧照）。
///
/// 真实 y 取自现成的 `probe-focus-top`（焦点行自己上报的视口相对坐标）：焦点停在
/// 第一条集行上时，内容坐标 = `probe-focus-top − probe-scroll-y`（向下滚 `content-y`
/// 为负）。不新加「行自己报 y」的探针：焦点探针已经是行自己按 `absolute-position`
/// 现算的，`for` 元素仍然不需要对外暴露 id。
#[test]
fn episode_rows_top_matches_the_first_row_position() {
    // 1) 季菜单展开：把集列表整体往下推（流动布局），标题 / 选择器高度都变了。
    let app = window();
    show_series(&app, &series_detail_view());
    app.ui().set_detail_season_open(true);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(200));
    assert!(
        app.ui().get_detail_season_open(),
        "前提：季菜单真的展开了（多季才有选择器）"
    );
    assert_episode_rows_top(&app, "季菜单展开");

    // 2) 简介折行：内容块变高、body.y 变小，集行位置跟着变。
    let app = window();
    let mut long = series_detail_view();
    long.overview = Some(
        "保罗·厄崔迪与契妮及弗雷曼人并肩作战，走上复仇之路。他必须阻止一场只有他能预见、\
         却无法避免的可怕未来。家族、爱情与宇宙命运在沙海之上交汇。"
            .repeat(6),
    );
    show_series(&app, &long);
    assert_episode_rows_top(&app, "简介折行");

    // 3) 800 宽（小窗口）：内容块被底端锚定顶到顶部安全区，布局与 1280 宽不同。
    let app = window_sized(800.0, 600.0);
    show_series(&app, &series_detail_view());
    assert_episode_rows_top(&app, "800 宽");
}

/// 断言 `episode-rows-top` 与第一条集行的真实 y 一致（内容坐标，±1px）。
fn assert_episode_rows_top(app: &App, case: &str) {
    let base = app.ui().get_detail_episode_base();
    assert!(base >= 0, "{case}: 前提：选集面板要有集行");
    // 焦点停到第一条集行：它自己会在 `changed focused` 里滚进视口并写 `probe-focus-top`。
    app.ui().set_detail_focus(base);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(200));

    let rows_top = f64::from(app.ui().get_detail_episode_rows_top());
    let focus_top = f64::from(app.ui().get_detail_focus_top());
    let scroll_y = f64::from(app.ui().get_detail_scroll_y());
    assert!(
        focus_top >= 0.0,
        "{case}: 焦点没落到第一集上（probe-focus-top = {focus_top}）"
    );
    let actual = focus_top - scroll_y;
    assert!(
        (rows_top - actual).abs() <= 1.0,
        "{case}: `episode-rows-top` = {rows_top}，第一条集行真实 y = {actual}（差 {:.1}px > 1px）；\
         集行后面加了 footer，或者行高 / 行距与 `episode-rows-height` 对不上了？",
        (rows_top - actual).abs()
    );
}
