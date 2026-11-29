// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 交互扫描（"死按钮"）回归测试。
//!
//! 用无头 testing 后端 + `App::sweep()`（与 `--debug-socket` 的 `sweep` / `dead`
//! 同一条实现）：对当前页面每个可交互目标做"悬停 → 点击"，比较状态摘要，然后
//! 把应用恢复到原页。**点击后状态没有任何变化**的目标记为 `dead`。
//!
//! 约定：
//! - `dead` 不是失败——有的目标本来就只改局部状态（悬停态）或是当前项的同页
//!   空操作（点已经选中的标签）。但**每个 dead 都必须出现在下面的 `KNOWN_DEAD`
//!   里并写明原因**；出现新的 dead 说明新控件没接行为，测试红灯。
//! - `KNOWN_DEAD` 里列了但实际不 dead 的条目也会失败（清单过时要删掉）。
//!
//! 本测试自己接了一小部分 `nova-app` 的回调（排序 / 标签 / 清空搜索），
//! 因为 `Shell` 需要真实事件循环才能构造。这些替身只做"重建视图"，
//! 与 `crates/nova-app/src/ui.rs` 的实现一一对应；真实实现的端到端验证见
//! `docs/debugging.md` 的真机操作步骤。

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use nova_app::Local;
use nova_app::env::{CredentialMode, Env};
use nova_app::ui::{PlayerAudio, restore_player_audio};
use nova_app::views::LibrarySort;
use nova_core::{
    AuthState, ImageSet, ItemId, Language, MediaItem, MediaKind, ProviderIds, ServerId, ServerInfo,
    ServerKind, UserData,
};
use nova_provider::Library;
use nova_storage::Database;
use nova_ui::{App, AppWindow, Page, Route, SweepReport, TrackItem};
use slint::ComponentHandle;

/// 一个页面在**本测试环境**里已知"点击后没有任何可观测变化"的目标。
///
/// 每条都必须能解释清楚；新增条目要同时想清楚"是不是让按钮变成死了"。
///
/// `page` 写 `"*"` 表示**条件性**目标：它只在特定状态下才出现在清单里
/// （搜索框已聚焦 / 对话框已打开），所以这里只豁免、不要求每次扫描都出现。
const KNOWN_DEAD: &[(&str, &str, &str)] = &[
    // `home.nav.tab.0`（当前「首页」标签）不进这里：它由扫描器按「当前所在标签」
    // 识别成 `no_op`（`App::is_current_library_tab`）。顶栏多出「设置」入口后，
    // 点它之前 `home.nav.settings` 已经清掉过 `search-focused`，所以这条标签的
    // 点击不会再靠"撤销搜索框聚焦态"间接产生变化。
    (
        "*",
        "library.nav.search-input",
        "顶栏搜索框已经聚焦（Ctrl+F / 路由留下的状态）时再点它：只是把光标移到点击处，\
         摘要不跟踪光标位置，所以合理地无变化",
    ),
    (
        "*",
        "dialog.address",
        "对话框打开时地址框已自动聚焦（`open_add_server` 会 focus 它）；再点它只是移动\
         光标，摘要不跟踪光标位置，所以合理地无变化",
    ),
];

/// 一个页面的扫描结果摘要。
struct Scan {
    page: String,
    changed: usize,
    ids: Vec<String>,
    dead: Vec<(String, String, String)>,
    /// 是否因为"页面回不去"提前收尾（恢复器失败）。
    aborted: bool,
    /// 提前收尾的原因（`aborted` 为真时必为 `Some`）。
    abort_reason: Option<String>,
    /// 点击后没能恢复原状的目标（空 = 每一项都恢复了）。
    unrestored: Vec<String>,
    /// 因为会发起真实网络认证而被跳过不点的目标（`SWEEP_NEVER_CLICK`）。
    skipped: Vec<String>,
    /// 点完属于"预期内空操作"的目标（例如当前所在的库标签）。
    no_ops: Vec<String>,
    /// 标了 `no_op` 但状态**确实变了**的目标（应为空：预期空操作只许标在没变化的目标上）。
    no_ops_that_changed: Vec<String>,
}

fn server_info() -> ServerInfo {
    ServerInfo {
        id: ServerId::new("srv-sweep"),
        kind: ServerKind::Jellyfin,
        name: "扫描测试服务器".to_owned(),
        base_url: "http://127.0.0.1:8096".to_owned(),
        version: None,
        user_id: None,
        auth: AuthState::Unauthorized,
        metadata_language: Language::undetermined(),
    }
}

fn movie(id: &str, title: &str, year: u16, progress: u64) -> MediaItem {
    MediaItem {
        parent_index_number: None,
        id: ItemId::new(id),
        kind: MediaKind::Movie,
        title: title.to_owned(),
        sort_title: title.to_owned(),
        original_title: None,
        year: Some(year),
        overview: Some("简介".to_owned()),
        genres: vec!["科幻".to_owned()],
        runtime: Some(Duration::from_secs(7200)),
        parent_id: None,
        index_number: None,
        index_number_end: None,
        child_count: None,
        images: ImageSet::default(),
        user_data: UserData {
            played: false,
            resume_position: Duration::from_secs(progress),
            play_count: 0,
            favorite: false,
            played_percentage: None,
            last_played_date: None,
        },
        provider_ids: ProviderIds::default(),
        date_created: None,
    }
}

/// 预置数据的状态目录：一部在看的片 + 若干部不同年份/标题的电影。
fn seeded_local(dir: &Path) -> Rc<Local> {
    {
        let db = Database::open(dir.join("nova.db")).expect("建库");
        db.upsert_server(&server_info(), 1).expect("写服务器");
        let items = vec![
            movie("dune2", "沙丘：第二部", 2024, 1800),
            movie("arrival", "降临", 2016, 0),
            movie("br2049", "银翼杀手 2049", 2017, 0),
            movie("parasite", "寄生虫", 2019, 0),
            movie("alien", "异形", 1979, 0),
            movie("heat", "盗火线", 1995, 0),
            movie("tenet", "信条", 2020, 0),
            movie("gravity", "地心引力", 2013, 0),
            movie("interstellar", "星际穿越", 2014, 0),
            movie("memento", "记忆碎片", 2000, 0),
        ];
        db.upsert_items(&ServerId::new("srv-sweep"), &items, 2)
            .expect("写条目");
    }
    let env = Env {
        data_dir: dir.to_path_buf(),
        credentials: CredentialMode::Memory,
    };
    let local = Local::open_with(&env, None, None).expect("打开状态目录");
    // 媒体库标签来自刷新结果（离线时没有 SQLite 表），这里直接给内存里塞两个，
    // 让顶栏标签成为真实的可点目标。
    local.set_libraries(vec![
        Library {
            id: ItemId::new("movies"),
            name: "电影".to_owned(),
            kind: MediaKind::Movie,
            collection_type: Some("movies".to_owned()),
            item_count: None,
        },
        Library {
            id: ItemId::new("shows"),
            name: "剧集".to_owned(),
            kind: MediaKind::Series,
            collection_type: Some("tvshows".to_owned()),
            item_count: None,
        },
    ]);
    Rc::new(local)
}

/// 无头后端（软件光栅器，不依赖合成器）。
fn init_backend() {
    let backend = i_slint_backend_testing::TestingBackend::new(
        i_slint_backend_testing::TestingBackendOptions {
            mock_time: true,
            threading: false,
            renderer_name: Some("software".into()),
        },
    );
    let _ = slint::platform::set_platform(Box::new(backend));
}

/// 把界面接到本地缓存上（与 `nova-app` 的 Shell 同一套视图构建），
/// 并接住排序 / 标签 / 清空搜索这三个上层的回调。
fn build_app(local: &Rc<Local>, page: Page, billboard_ratio: f32) -> Rc<App> {
    init_backend();
    let app = Rc::new(App::new_with(AppWindow::new().expect("创建窗口")));
    app.ui().set_window_w(1280.0);
    app.ui().set_window_h(800.0);
    app.ui()
        .window()
        .set_size(slint::LogicalSize::new(1280.0, 800.0));

    let home = local.home(None).expect("首页");
    app.set_home(&home);
    let tabs = local.tabs();
    let library_id = tabs
        .iter()
        .find(|tab| !tab.id.is_empty())
        .map(|tab| tab.id.clone())
        .unwrap_or_default();
    let _ = &library_id;
    let sort = Rc::new(RefCell::new(LibrarySort::default()));
    let library = local
        .library(&library_id, None, *sort.borrow())
        .expect("媒体库");
    app.set_library(&library);
    if let Some(first) = home.hero.as_ref().map(|card| card.item_id.clone()) {
        if let Ok(Some(detail)) = local.detail(&first) {
            app.set_detail(&detail);
        }
    }
    if let Ok(view) = local.search_view("沙丘", 60) {
        app.set_search(&view);
    }

    // ---- 上层回调的替身（真实实现在 `crates/nova-app/src/ui.rs`）----
    {
        let handler_app = Rc::clone(&app);
        let local = Rc::clone(local);
        let library_id = library_id.clone();
        let sort = Rc::clone(&sort);
        app.on_sort(move || {
            let next = sort.borrow().next();
            *sort.borrow_mut() = next;
            if let Ok(view) = local.library(&library_id, None, next) {
                handler_app.set_library(&view);
            }
        });
    }
    {
        let handler_app = Rc::clone(&app);
        let local = Rc::clone(local);
        app.on_tab_activated(move |id| {
            if id == nova_app::local::HOME_TAB_ID {
                if let Ok(home) = local.home(None) {
                    handler_app.set_home(&home);
                }
                // 与 `Shell::activate_tab` 一致：还要真的回首页（只重建数据的话
                // 在媒体库点「首页」什么都不会发生，那是个死按钮）。
                handler_app.show_home();
                return;
            }
            if let Ok(view) = local.library(id, None, LibrarySort::default()) {
                let _ = handler_app.open_library(&view);
            }
        });
    }
    {
        let handler_app = Rc::clone(&app);
        app.on_search_clear(move || {
            handler_app.set_search_text("");
        });
    }
    {
        // 「我的列表」：真实实现（`Shell::toggle_detail_mylist`）写本地库再重建详情。
        // 这里用同一个本地库做替身，验证点击确实会改状态。
        let handler_app = Rc::clone(&app);
        let local = Rc::clone(local);
        let item = home
            .hero
            .as_ref()
            .map(|card| card.item_id.clone())
            .unwrap_or_default();
        app.on_detail_my_list_toggle(move || {
            if item.is_empty() {
                return;
            }
            let _ = local.toggle_mylist(&item);
            if let Ok(Some(view)) = local.detail(&item) {
                handler_app.set_detail(&view);
            }
        });
    }

    app.ui().set_billboard_ratio(billboard_ratio);
    if page == Page::Detail {
        // 详情页要压栈（`go_back` 才有地方可回），所以走真实的导航入口。
        if let Some(item) = home.hero.as_ref().map(|card| card.item_id.clone()) {
            let _ = app.open_detail(&item);
        } else {
            app.show_page(page);
        }
    } else {
        app.show_page(page);
    }
    app.ui().show().expect("显示窗口");
    // 入场动画结算（testing 后端不会自己走时间）。
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1200));
    app
}

fn scan(app: &Rc<App>) -> Scan {
    // 目标登记要跑两轮（见 `App::refresh_targets` 的说明与交互目标测试）。
    for _ in 0..2 {
        app.refresh_targets();
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(40));
    }
    let report: SweepReport = app.sweep();
    Scan {
        page: report.page.clone(),
        changed: report.entries.iter().filter(|entry| entry.changed).count(),
        ids: report
            .entries
            .iter()
            .map(|entry| entry.id.clone())
            .collect(),
        dead: report
            .dead()
            .iter()
            .map(|entry| (report.page.clone(), entry.id.clone(), entry.label.clone()))
            .collect(),
        aborted: report.aborted,
        abort_reason: report.abort_reason.clone(),
        unrestored: report
            .entries
            .iter()
            .filter(|entry| !entry.restored)
            .map(|entry| entry.id.clone())
            .collect(),
        skipped: report
            .entries
            .iter()
            .filter(|entry| entry.skipped)
            .map(|entry| entry.id.clone())
            .collect(),
        no_ops: report
            .entries
            .iter()
            .filter(|entry| entry.no_op)
            .map(|entry| entry.id.clone())
            .collect(),
        no_ops_that_changed: report
            .entries
            .iter()
            .filter(|entry| entry.no_op && entry.changed)
            .map(|entry| entry.id.clone())
            .collect(),
    }
}

fn assert_known_dead(scan: &Scan) {
    let known: Vec<&str> = KNOWN_DEAD
        .iter()
        .filter(|(page, _, _)| *page == scan.page)
        .map(|(_, id, _)| *id)
        .collect();
    // `"*"` 条目是条件性目标（运行时才在清单里），只豁免、不要求出现。
    let conditional: Vec<&str> = KNOWN_DEAD
        .iter()
        .filter(|(page, _, _)| *page == "*")
        .map(|(_, id, _)| *id)
        .collect();
    for (page, id, label) in &scan.dead {
        assert!(
            known.contains(&id.as_str()) || conditional.contains(&id.as_str()),
            "{page}: `{id}`（label：{label}）点击后状态没有任何变化——新死按钮？\
             确认它确实不需要行为后，才把它加进 KNOWN_DEAD 并写明原因"
        );
    }
    for id in known {
        assert!(
            scan.dead.iter().any(|(_, dead_id, _)| dead_id == id),
            "{}: KNOWN_DEAD 里的 {id} 现在有反应了，请从清单里删掉",
            scan.page
        );
    }
}

#[test]
fn library_sweep_has_live_controls_and_no_unknown_dead_targets() {
    let dir = tempfile::tempdir().expect("临时目录");
    let local = seeded_local(dir.path());
    let app = build_app(&local, Page::Library, 0.88);

    let scan = scan(&app);
    assert_eq!(scan.page, "library");
    // 排序按钮 / 卡片 / 标签 / 搜索入口都应该有反应。
    assert!(
        scan.changed >= 6,
        "媒体库只有 {} 个目标产生了状态变化（dead：{:?}）",
        scan.changed,
        scan.dead
    );
    assert_known_dead(&scan);

    // 排序按钮是这次修复的核心：点一下排序标签必须真的变。
    let before = app.target("library.sort").expect("排序按钮").label;
    let sort = app.target("library.sort").expect("排序按钮");
    let (x, y) = sort.center();
    app.click_at(x, y).expect("点击排序");
    let after = app.target("library.sort").map(|target| target.label);
    assert!(after.is_some(), "点完排序按钮后目标清单不应为空");
    assert_ne!(
        Some(before.clone()),
        after,
        "点排序按钮前后标签一样（{before}）——排序回调整理又变回空实现了吗？"
    );
}

#[test]
fn home_sweep_has_live_controls_and_no_unknown_dead_targets() {
    let dir = tempfile::tempdir().expect("临时目录");
    let local = seeded_local(dir.path());
    // 压缩 billboard，让行区进入首屏（首页 hero 占 88vh）。
    let app = build_app(&local, Page::Home, 0.2);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(600));

    let scan = scan(&app);
    assert_eq!(scan.page, "home");
    assert!(
        scan.changed >= 4,
        "首页只有 {} 个目标产生了状态变化（dead：{:?}）",
        scan.changed,
        scan.dead
    );
    assert_known_dead(&scan);
}

#[test]
fn detail_sweep_has_live_controls_and_no_unknown_dead_targets() {
    let dir = tempfile::tempdir().expect("临时目录");
    let local = seeded_local(dir.path());
    let app = build_app(&local, Page::Detail, 0.88);

    let scan = scan(&app);
    assert_eq!(scan.page, "detail");
    // 返回 / 播放 / 我的列表 / 版本下拉都应该有反应。
    assert!(
        scan.changed >= 3,
        "详情页只有 {} 个目标产生了状态变化（dead：{:?}）",
        scan.changed,
        scan.dead
    );
    assert_known_dead(&scan);
}

#[test]
fn library_sweep_with_focused_search_input_has_no_unexplained_dead_targets() {
    let dir = tempfile::tempdir().expect("临时目录");
    let local = seeded_local(dir.path());
    let app = build_app(&local, Page::Library, 0.88);
    // 让顶栏搜索框处于"已经聚焦"的状态（Ctrl+F / 从搜索页路由回来时的真实状态）。
    // 点一个已经聚焦的输入框只会移动光标——摘要里没有光标位置，所以它是合理 dead。
    app.ui().set_search_focused(true);
    app.ui().invoke_focus_search_input();
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(40));

    let scan = scan(&app);
    assert_eq!(scan.page, "library");
    assert!(
        scan.ids.iter().any(|id| id == "library.nav.search-input"),
        "聚焦后顶栏搜索框应进入目标清单：{:?}",
        scan.ids
    );
    assert!(
        scan.dead
            .iter()
            .any(|(_, id, _)| id == "library.nav.search-input"),
        "已聚焦的顶栏搜索框再点一次本来就是无变化（理由见 KNOWN_DEAD）"
    );
    assert_known_dead(&scan);
}

#[test]
fn dialog_sweep_restores_the_dialog_between_targets() {
    let dir = tempfile::tempdir().expect("临时目录");
    let local = seeded_local(dir.path());
    let app = build_app(&local, Page::Library, 0.88);
    // 替身：上层 `nova-app` 的提交处理器会立即进入"连接中"（真实网络在后台）。
    {
        let handler_app = Rc::clone(&app);
        app.on_add_server_submit(move |_address, _user, _password| {
            handler_app.begin_add_server_connecting();
        });
    }
    app.open_add_server("http://127.0.0.1:8096", "nova");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(200));

    let scan = scan(&app);
    assert_eq!(scan.page, "library");
    // 清单里只有对话框（下层被遮罩挡住，不应混进来）。
    assert!(
        scan.ids.iter().all(|id| id.starts_with("dialog.")),
        "对话框打开时清单混进了下层目标：{:?}",
        scan.ids
    );
    for id in [
        "dialog.address",
        "dialog.user",
        "dialog.password",
        "dialog.cancel",
    ] {
        assert!(scan.ids.iter().any(|entry| entry == id), "缺少目标 {id}");
    }
    // 关键回归：点「取消」关掉对话框后，后续目标仍能点到对话框里的控件，
    // 而不是落到被遮罩的页面上得出"全 dead"。
    assert_eq!(
        scan.dead
            .iter()
            .map(|(_, id, _)| id.as_str())
            .collect::<Vec<_>>(),
        ["dialog.address"],
        "对话框页只允许已自动聚焦的地址框是 dead（理由见 KNOWN_DEAD）"
    );
    assert_known_dead(&scan);
    // 扫描结束应恢复成"对话框还开着"（而不是像以前那样被 restore 关掉）。
    assert!(
        app.add_server_open(),
        "sweep 结束后应恢复对话框打开态（扫描前的状态）"
    );
    assert_eq!(app.add_server_address(), "http://127.0.0.1:8096");
    assert_eq!(app.add_server_user(), "nova");
}

/// 体检 R7-D4：`sweep` 会点到播放器控制层的 `player.volume` 滑杆与 `player.mute`。
///
/// 调试通道的 `sweep` 包装（[`nova_app::ui::restore_player_audio`]）必须在扫描后把
/// 两者放回去：否则体检一次就改了用户的音量 / 把片子留成静音，下次看片会误以为
/// 是残留问题。这里用与真实点击**同一条**界面回调制造扫描的副作用，再断言恢复。
#[test]
fn sweep_restores_the_player_volume_and_mute() {
    let dir = tempfile::tempdir().expect("临时目录");
    let local = seeded_local(dir.path());
    let app = build_app(&local, Page::Player, 0.88);

    // 用户偏好：40% 音量、静音（两个都不是默认值，恢复错误一眼可见）。
    let mut view = app.player_view();
    view.volume = 0.42;
    view.muted = true;
    app.set_player(&view);
    let before = PlayerAudio::from_view(&app.player_view());
    assert_eq!(before.volume, 0.42);
    assert!(before.muted);

    // 扫描点到音量滑杆 / 静音按钮时会走这两条回调。
    app.ui().invoke_player_volume_set(0.93);
    app.ui().invoke_player_mute_toggle();
    assert_ne!(
        PlayerAudio::from_view(&app.player_view()),
        before,
        "前提：扫描确实会改音量 / 静音，否则这条用例测不到东西"
    );

    assert!(
        restore_player_audio(&app, before),
        "扫描改了音量 / 静音就必须恢复"
    );
    assert_eq!(
        PlayerAudio::from_view(&app.player_view()),
        before,
        "扫描后音量与静音都要回到扫描前的值（顺序：先音量再静音）"
    );
    // 体检 R9-C3：返回值是“**扫描结束时音频与扫描前一致**”，不是“恢复器动过界面
    // 没有”。已经一致时也必须返回 true，否则没有音频改动的页面（库 / 搜索 / 详情）
    // 永远报 `audio_restored=false`，看起来像恢复失败。
    assert!(
        restore_player_audio(&app, before),
        "已经是快照值 = 一致，必须返回 true（R9-C3）"
    );
}

/// 体检 R8-C2：顶栏标签把栈顶换成另一个库之后，sweep 必须能回到被扫描的库页。
///
/// 修复前恢复器只用 `state.library` 重建路由：那时它已经被点击改成了"剧集"，
/// 于是 `current_route()` 永远对不上原来的"电影" → `restored=false`、扫描提前收尾，
/// 标签之后的排序按钮 / 卡片全都没扫到。
#[test]
fn sweep_restores_the_library_page_after_switching_tabs() {
    let dir = tempfile::tempdir().expect("临时目录");
    let local = seeded_local(dir.path());
    let app = build_app(&local, Page::Home, 0.2);
    let view = local
        .library("movies", None, LibrarySort::default())
        .expect("媒体库");
    assert!(app.open_library(&view), "打开媒体库");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(200));
    let route = app.current_route();
    assert_eq!(
        route,
        Some(Route::Library {
            id: "movies".to_owned(),
            title: "电影".to_owned(),
        }),
        "前提：扫描前停在「电影」库"
    );

    let scan = scan(&app);
    assert_eq!(scan.page, "library");
    assert!(
        !scan.aborted,
        "切库后扫描不应中断（没恢复的项：{:?}）",
        scan.unrestored
    );
    assert!(
        scan.unrestored.is_empty(),
        "每个目标点完都要能回到原页：{:?}",
        scan.unrestored
    );
    // 「首页」「剧集」两个标签都会换掉栈顶；它们之后的清单仍然要扫到。
    for id in ["library.nav.tab.0", "library.nav.tab.2", "library.sort"] {
        assert!(
            scan.ids.iter().any(|entry| entry == id),
            "切换标签后应继续扫描到 {id}（清单：{:?}）",
            scan.ids
        );
    }
    assert_eq!(app.page(), Page::Library, "扫描结束应回到库页");
    assert_eq!(app.current_route(), route, "路由应回到扫描前的那个库");
}

/// 体检 R8-C2：`search.clear` 会清空查询词并回首页，sweep 仍要能回到搜索页。
///
/// 修复前恢复器从"已经被清空"的 `state.search` 重建路由，查询词对不上
/// （`Search { term: "" }` vs 原来的 `"沙丘"`）→ `restored=false`。
#[test]
fn sweep_restores_the_search_page_after_clearing_the_query() {
    let dir = tempfile::tempdir().expect("临时目录");
    let local = seeded_local(dir.path());
    let app = build_app(&local, Page::Home, 0.2);
    let view = local.search_view("沙丘", 60).expect("搜索视图");
    assert!(!view.cards.is_empty(), "前提：「沙丘」有结果");
    app.open_search(&view);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(200));
    let route = app.current_route();

    // 替身按真实 `Shell::clear_search` 的口径：清空视图 + 回首页。
    {
        let handler_app = Rc::clone(&app);
        let local = Rc::clone(&local);
        app.on_search_clear(move || {
            let empty = local.search_view("", 60).unwrap_or_default();
            handler_app.set_search(&empty);
            handler_app.set_search_text("");
            handler_app.show_home();
        });
    }

    let scan = scan(&app);
    assert_eq!(scan.page, "search");
    assert!(
        !scan.aborted,
        "清空搜索后扫描不应中断（没恢复的项：{:?}）",
        scan.unrestored
    );
    assert!(
        scan.unrestored.is_empty(),
        "每个目标点完都要能回到搜索页：{:?}",
        scan.unrestored
    );
    for id in ["search.clear", "search.nav.tab.0", "search.nav.tab.2"] {
        assert!(
            scan.ids.iter().any(|entry| entry == id),
            "清空搜索后应继续扫描到 {id}（清单：{:?}）",
            scan.ids
        );
    }
    assert_eq!(app.page(), Page::Search, "扫描结束应回到搜索页");
    assert_eq!(app.current_route(), route, "路由应回到原来的查询词");
    assert_eq!(app.search_view().term, "沙丘", "搜索视图也要恢复");
    assert_eq!(app.search_text(), "沙丘", "搜索框文字也要恢复");
}

/// 体检 R9-C9：播放页 sweep **不点 `player.back`、也不重开会话**。
///
/// 修复前 `player.back` 会被点，点完离开会话，恢复器再 `play` 把路由压回去：
/// 真机上就是替用户结束原会话（交 `Exit`、`session_seq+1`）、在 UI 线程上
/// `block_on` 取直链、重开 mpv、从服务端续播点起播并上报 Started——体检把用户
/// 的会话换掉了，还写进服务端记录（R9-C2 的“恢复”代价）。
///
/// 现在 `player.back` 在 `SWEEP_NEVER_CLICK` 里跳过（`skipped`），恢复器也没有
/// `play` 重建路径，所以整轮扫描只会有扫描开始前那一次 `on_play`（会话代号不变），
/// 页面与路由全程停在播放页。这里不断言 dead：播放页有一批目标本来就改不了
/// 状态摘要，它们是不是 dead 与本条回归无关。
#[test]
fn player_sweep_never_reopens_the_playback_session() {
    let dir = tempfile::tempdir().expect("临时目录");
    let local = seeded_local(dir.path());
    let app = build_app(&local, Page::Detail, 0.88);
    let plays = Rc::new(RefCell::new(Vec::new()));
    {
        let plays = Rc::clone(&plays);
        app.on_play(move |id| plays.borrow_mut().push(id.to_owned()));
    }
    let Some(Route::Detail { item_id }) = app.current_route() else {
        panic!("前提：扫描前停在详情页（{:?}）", app.current_route());
    };
    assert!(app.play(&item_id), "起播：压入 Player 路由");
    let route = app.current_route();
    assert_eq!(
        route,
        Some(Route::Player {
            item_id: item_id.clone()
        }),
        "前提：扫描前停在播放页"
    );
    assert_eq!(plays.borrow().len(), 1, "前提：起播只触发过一次 on_play");

    let scan = scan(&app);
    assert_eq!(scan.page, "player");
    assert!(
        scan.ids.iter().any(|id| id == "player.back"),
        "清单里应有 player.back：{:?}",
        scan.ids
    );
    assert_eq!(
        scan.skipped,
        vec!["player.back".to_owned()],
        "点 player.back 会结束会话，sweep 必须跳过不点：{:?}",
        scan.ids
    );
    // back 在清单前部：跳过它之后后面的控件仍要被扫到（坐标不偏移）。
    for id in [
        "player.play-pause",
        "player.fullscreen",
        "player.progress",
        "player.time",
    ] {
        assert!(
            scan.ids.iter().any(|entry| entry == id),
            "player.back 之后漏掉了 {id}（清单：{:?}）",
            scan.ids
        );
    }
    assert!(!scan.aborted, "不该提前收尾：{:?}", scan.abort_reason);
    assert!(
        scan.abort_reason.is_none(),
        "没提前收尾就不该有原因：{:?}",
        scan.abort_reason
    );
    assert!(
        scan.unrestored.is_empty(),
        "每一项都要能恢复：{:?}",
        scan.unrestored
    );
    assert_eq!(
        plays.borrow().as_slice(),
        std::slice::from_ref(&item_id),
        "sweep 不该重开播放会话（不点 player.back、恢复器也不 play）：{:?}",
        plays.borrow()
    );
    assert_eq!(app.page(), Page::Player, "扫描结束要回到播放页");
    assert_eq!(
        app.current_route(),
        route,
        "路由全程停在播放页：重开播放就是换了会话"
    );
    assert!(
        app.target("player.back").is_some(),
        "扫描结束后播放页的控件仍应是可点目标"
    );
}

/// 体检 R9-C9：错误卡上的「重试」`sweep` 也不能点。
///
/// `Player::retry` 在没有 `request` 时走 `begin()`：先 `end_session(Switch)`、
/// `session_seq+1`，再重新上报 Started—一点一下就是“把旧会话换成新的”，
/// 与 `player.back` 同一类会话级副作用。修复前它在清单里会被真的点，
/// 结果里既不是 `skipped`（漏了清单）也不是有行为（测试里只能看到无变化）。
#[test]
fn player_sweep_skips_retry_on_the_error_card() {
    let dir = tempfile::tempdir().expect("临时目录");
    let local = seeded_local(dir.path());
    let app = build_app(&local, Page::Player, 0.88);
    let mut view = app.player_view();
    view.error = Some("服务器不可达，检查网络或服务器状态。".to_owned());
    view.error_action = Some("重试".to_owned());
    app.set_player(&view);

    let scan = scan(&app);
    assert_eq!(scan.page, "player");
    assert!(
        scan.ids.iter().any(|id| id == "player.retry"),
        "错误卡应在清单里登记「重试」：{:?}",
        scan.ids
    );
    assert!(
        scan.skipped.iter().any(|id| id == "player.retry"),
        "点 retry 会 end_session + 重开会话，sweep 必须跳过不点：{:?}",
        scan.skipped
    );
    assert!(
        !scan.dead.iter().any(|(_, id, _)| id == "player.retry"),
        "跳过 ≠ dead：{:?}",
        scan.dead
    );
}

/// 体检 R9-C11：错误卡状态下 sweep 也不点「播放」键——它在错误态下就是「重试」。
///
/// `player.play-pause`（与 `player.center-play`）走 `player_play_pause`，而
/// `player.error` 非空时这个函数**直接转 `player_retry`**：`Player::retry` 在
/// `request == None` 时先 `end_session(Switch)`、`session_seq+1`，再重新上报
/// Started——点一下就是「结束会话 + 重开会话」，与 `player.retry` / `player.back`
/// 同一类副作用。修复前它只受静态清单管（非错误态必须照常点，所以进不了清单），
/// 错误卡状态下被真的点了：`on_player_retry` 被触发，真实实现里还会重开一次会话。
///
/// 非错误态下同一个键只是播放 / 暂停，必须照常点——这条按状态跳过不能扩大到整个
/// 播放页。
#[test]
fn player_sweep_skips_play_pause_on_the_error_card() {
    let dir = tempfile::tempdir().expect("临时目录");
    let local = seeded_local(dir.path());

    // ---- 错误卡状态：播放键 = 重试，一律不点 ----
    let app = build_app(&local, Page::Player, 0.88);
    let retries = Rc::new(RefCell::new(0usize));
    let toggles = Rc::new(RefCell::new(0usize));
    let plays = Rc::new(RefCell::new(0usize));
    {
        let retries = Rc::clone(&retries);
        app.on_player_retry(move || *retries.borrow_mut() += 1);
    }
    {
        let toggles = Rc::clone(&toggles);
        app.on_player_play_pause(move |_| *toggles.borrow_mut() += 1);
    }
    {
        let plays = Rc::clone(&plays);
        app.on_play(move |id| {
            let _ = id;
            *plays.borrow_mut() += 1;
        });
    }
    let mut view = app.player_view();
    view.playing = true;
    view.error = Some("服务器不可达，检查网络或服务器状态。".to_owned());
    view.error_action = Some("重试".to_owned());
    app.set_player(&view);

    let error_scan = scan(&app);
    assert_eq!(error_scan.page, "player");
    assert!(
        error_scan.ids.iter().any(|id| id == "player.play-pause"),
        "错误卡状态下播放键仍应登记在清单里：{:?}",
        error_scan.ids
    );
    assert!(
        error_scan
            .skipped
            .iter()
            .any(|id| id == "player.play-pause"),
        "错误卡状态下播放键 = 重试，sweep 必须跳过不点：{:?}",
        error_scan.skipped
    );
    assert!(
        error_scan.skipped.iter().any(|id| id == "player.retry"),
        "错误卡上的「重试」本来就该跳过：{:?}",
        error_scan.skipped
    );
    assert!(
        !error_scan
            .dead
            .iter()
            .any(|(_, id, _)| id == "player.play-pause"),
        "跳过 ≠ dead：{:?}",
        error_scan.dead
    );
    assert_eq!(*retries.borrow(), 0, "sweep 不该触发任何一次重试");
    assert_eq!(
        *toggles.borrow(),
        0,
        "错误卡状态下播放键不切播放状态（它走的是重试）"
    );
    assert_eq!(*plays.borrow(), 0, "扫完播放页也不该重开会话（on_play）");
    assert!(
        !error_scan.aborted,
        "不该提前收尾：{:?}",
        error_scan.abort_reason
    );
    assert!(
        error_scan.unrestored.is_empty(),
        "每一项都要能恢复：{:?}",
        error_scan.unrestored
    );
    assert_eq!(app.page(), Page::Player, "扫描结束要回到播放页");

    // ---- 非错误态：同一个键只是播放 / 暂停，照常点 ----
    let app = build_app(&local, Page::Player, 0.88);
    let retries = Rc::new(RefCell::new(0usize));
    let toggles = Rc::new(RefCell::new(0usize));
    {
        let retries = Rc::clone(&retries);
        app.on_player_retry(move || *retries.borrow_mut() += 1);
    }
    {
        let toggles = Rc::clone(&toggles);
        app.on_player_play_pause(move |_| *toggles.borrow_mut() += 1);
    }
    // `playing = true`：中央大播放图标（暂停时才出现）不在清单里，只数播放键。
    let mut view = app.player_view();
    view.playing = true;
    app.set_player(&view);

    let plain = scan(&app);
    assert!(
        !plain
            .skipped
            .iter()
            .any(|id| id == "player.play-pause" || id == "player.center-play"),
        "非错误态播放键照常点，不该跳过：{:?}",
        plain.skipped
    );
    assert_eq!(
        *toggles.borrow(),
        1,
        "非错误态点一次播放键应切一次播放状态：{:?}",
        plain.ids
    );
    assert_eq!(*retries.borrow(), 0, "非错误态不该走重试");
}

/// 体检 R9-C8：播放页的菜单行（`player.menu.audio.*` / `player.menu.subtitle.*`）
/// 一律按前缀跳过。
///
/// 点一行会 `close_menus()`，选中某条轨道还会写偏好（`remember_language` /
/// `remember_subtitle_off`）并上报 `TrackChange`——三件都撤不回来；更直接的后果是
/// 菜单一关，清单里后面那些菜单行的坐标就落到画面上，扫出一堆假 dead。
#[test]
fn player_sweep_skips_the_track_menu_rows() {
    let dir = tempfile::tempdir().expect("临时目录");
    let local = seeded_local(dir.path());
    let app = build_app(&local, Page::Player, 0.88);
    let mut view = app.player_view();
    view.audio_tracks = vec![
        TrackItem::new(0, "国语 · AC3 5.1"),
        TrackItem::new(1, "英语 · AAC 2.0"),
    ];
    view.subtitle_tracks = vec![TrackItem::new(0, "简体中文 (SRT)")];
    view.open_audio_menu();
    app.set_player(&view);

    let audio_scan = scan(&app);
    assert_eq!(audio_scan.page, "player");
    let rows: Vec<&String> = audio_scan
        .ids
        .iter()
        .filter(|id| id.starts_with("player.menu.audio."))
        .collect();
    assert!(
        rows.iter()
            .any(|id| id.as_str() == "player.menu.audio.row.0"),
        "音轨菜单展开时应有菜单行：{:?}",
        audio_scan.ids
    );
    for id in &rows {
        assert!(
            audio_scan.skipped.iter().any(|skipped| skipped == *id),
            "菜单行 {id} 不能被点（关菜单 / 写偏好 / 上报 TrackChange）：{:?}",
            audio_scan.skipped
        );
    }
    // 菜单行没被点，就不该有菜单行被记成 dead（点进度条 / seek 也会收菜单，
    // 但那是正常的播放操作；菜单行本身一律跳过）。
    assert!(
        !audio_scan
            .dead
            .iter()
            .any(|(_, id, _)| id.starts_with("player.menu.audio.")),
        "菜单行不该被记成 dead：{:?}",
        audio_scan.dead
    );

    // 字幕菜单同样按前缀跳过（含「关闭」与两行延迟）。
    let mut view = app.player_view();
    view.open_subtitle_menu();
    app.set_player(&view);
    let subtitle_scan = scan(&app);
    for id in [
        "player.menu.subtitle.off",
        "player.menu.subtitle.row.0",
        "player.menu.subtitle.delay-up",
        "player.menu.subtitle.delay-down",
    ] {
        assert!(
            subtitle_scan.ids.iter().any(|entry| entry == id),
            "字幕菜单展开时应登记 {id}（清单：{:?}）",
            subtitle_scan.ids
        );
        assert!(
            subtitle_scan.skipped.iter().any(|entry| entry == id),
            "{id} 必须跳过不点：{:?}",
            subtitle_scan.skipped
        );
    }
    assert!(
        !subtitle_scan
            .dead
            .iter()
            .any(|(_, id, _)| id.starts_with("player.menu.subtitle.")),
        "字幕菜单行不该被记成 dead：{:?}",
        subtitle_scan.dead
    );
}

/// 体检 R9-C6：点**当前所在库**的标签是预期内的空操作（重建同一份视图），不该记成
/// dead；它的下标随库顺序变化，没法像 `KNOWN_DEAD` 那样写死 id，所以由扫描器识别。
#[test]
fn library_sweep_marks_the_current_tab_as_an_expected_noop() {
    let dir = tempfile::tempdir().expect("临时目录");
    let local = seeded_local(dir.path());
    let app = build_app(&local, Page::Home, 0.2);
    // 经真实导航入口进库页：路由栈顶才是 `Library{movies}`（`show_page` 只改外壳）。
    let view = local
        .library("movies", None, LibrarySort::default())
        .expect("媒体库");
    assert!(app.open_library(&view), "打开媒体库");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(200));
    assert_eq!(
        app.current_route(),
        Some(Route::Library {
            id: "movies".to_owned(),
            title: "电影".to_owned(),
        }),
        "前提：当前库是「电影」，对应 library.nav.tab.1"
    );

    let scan = scan(&app);
    assert_eq!(scan.page, "library");
    assert_eq!(
        scan.no_ops,
        vec!["library.nav.tab.1".to_owned()],
        "只有当前所在库的标签是预期空操作（清单：{:?}）",
        scan.ids
    );
    assert!(
        scan.no_ops_that_changed.is_empty(),
        "`no_op` 只能标在状态确实没变的目标上：{:?}",
        scan.no_ops_that_changed
    );
    assert!(
        !scan.dead.iter().any(|(_, id, _)| id == "library.nav.tab.1"),
        "当前库标签不该再记成 dead：{:?}",
        scan.dead
    );
    assert!(scan.dead.is_empty(), "库页不该有 dead：{:?}", scan.dead);
    // 别的标签仍然要扫（切库会换视图），不能把整排标签都当成 no-op。
    for id in ["library.nav.tab.0", "library.nav.tab.2"] {
        assert!(scan.ids.iter().any(|entry| entry == id), "缺少标签 {id}");
        assert!(
            !scan.no_ops.iter().any(|entry| entry == id),
            "{id} 不是当前库标签，不该被豁免成 no-op"
        );
    }
}

/// 体检 R9-C8 / R9-C4：`sweep` 不能点 `dialog.connect`——它在上层是真的联网登录。
///
/// 触发链（从代码推出，R9-C4）：对话框由 Ctrl+N 打开时 `Shell::open_add_server` 会
/// 预填最近服务器的地址 / 用户名 → sweep 点 `dialog.connect` →
/// `Shell::submit_add_server` → `connect(...)` 真的发请求；结果在 sweep 结束**之后**
/// 才落地，`apply_add_server` → `set_add_server_error` 把「用户名或密码不对」写进
/// sweep 恢复出来的那个**开着的**对话框（`AddServerView::fail` 不改 `open`）。
/// 下一次体检看到的就是"没人打开却开着、带预填与上次错误"的对话框，并会再点一次
/// `dialog.connect`。这里断言扫描一次都不触发提交回调，且对话框保持扫描前的状态。
#[test]
fn sweep_never_submits_the_add_server_form() {
    let dir = tempfile::tempdir().expect("临时目录");
    let local = seeded_local(dir.path());
    let app = build_app(&local, Page::Library, 0.88);
    let submits = Rc::new(RefCell::new(0usize));
    {
        let submits = Rc::clone(&submits);
        let handler_app = Rc::clone(&app);
        app.on_add_server_submit(move |_address, _user, _password| {
            *submits.borrow_mut() += 1;
            handler_app.begin_add_server_connecting();
        });
    }
    // 上限：地址 / 用户名都有值（真实 Ctrl+N 的预填就是这种状态），密码为空。
    app.open_add_server("http://127.0.0.1:8096", "nova");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(200));

    let scan = scan(&app);
    assert_eq!(scan.page, "library");
    assert!(
        scan.ids.iter().any(|id| id == "dialog.connect"),
        "连接按钮在清单里（可提交才登记）：{:?}",
        scan.ids
    );
    assert_eq!(
        *submits.borrow(),
        0,
        "sweep 替用户发了 {} 次真实登录（R9-C8：dialog.connect 必须跳过）",
        submits.borrow()
    );
    assert_eq!(
        scan.skipped,
        vec!["dialog.connect".to_owned()],
        "跳过不点的目标要留在结果里并标 skipped"
    );
    assert!(
        !scan.dead.iter().any(|(_, id, _)| id == "dialog.connect"),
        "跳过 ≠ dead：{:?}",
        scan.dead
    );
    // R9-C4：扫描结束时对话框的开关 / 字段与扫描前一致。
    assert!(app.add_server_open(), "对话框要保持扫描前的打开态");
    assert_eq!(app.add_server_address(), "http://127.0.0.1:8096");
    assert_eq!(app.add_server_user(), "nova");
}

/// 体检 R9-C4：扫描前没开对话框的页面，扫完也不能把对话框留在屏幕上。
///
/// 留着的后果是下一次 `sweep` 扫到的全是 `dialog.*`（浮层遮住整页），
/// 而用户根本没有打开它。
#[test]
fn sweep_keeps_the_dialog_closed_when_it_started_closed() {
    let dir = tempfile::tempdir().expect("临时目录");
    let local = seeded_local(dir.path());
    let app = build_app(&local, Page::Library, 0.88);
    assert!(!app.add_server_open(), "前提：扫描前没有对话框");

    let scan = scan(&app);
    assert_eq!(scan.page, "library");
    assert!(!scan.aborted, "不该提前收尾：{:?}", scan.abort_reason);
    assert!(
        !app.add_server_open(),
        "sweep 不能凭空把「添加服务器」对话框留在屏幕上（R9-C4）"
    );
    assert!(
        scan.ids.iter().all(|id| !id.starts_with("dialog.")),
        "没有对话框时清单里不该出现 dialog.*：{:?}",
        scan.ids
    );
}

/// §9-17：设置页的 sweep 覆盖入口、返回按钮与许可链接，**跳过三个写操作**
/// （刮削开关写偏好，保存 / 删除 key 写密钥环 + 删 TMDB 缓存）。
///
/// 这三条恢复器都撤不回来（与 `dialog.connect` / `detail.scrape.*` 同类），
/// 所以它们在 `SWEEP_NEVER_CLICK` 里：结果里标 `skipped`，不判 dead；许可链接按
/// 前缀跳过（会拉起浏览器）。返回按钮与顶栏标签照常扫，扫完必须回到设置页。
#[test]
fn settings_page_sweep_skips_the_three_writing_targets() {
    let dir = tempfile::tempdir().expect("临时目录");
    let local = seeded_local(dir.path());
    let app = build_app(&local, Page::Home, 0.88);
    // 走真实的导航入口：栈变成「首页 → 设置」，返回按钮这才存在。
    app.open_settings();
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(200));

    // 造出「保存」/「删除 key」两个条件目标：已保存 key + 输入框里有待保存的内容。
    let mut view = app.settings_view();
    view.tmdb_key_set = true;
    app.set_settings(&view);
    app.ui()
        .set_settings_key_text("0123456789abcdef0123456789abcdef".into());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));

    let scan = scan(&app);
    assert_eq!(scan.page, "settings");
    assert!(!scan.aborted, "扫描不该提前收尾：{:?}", scan.abort_reason);
    assert!(
        scan.ids.iter().any(|id| id == "settings.scrape.toggle"),
        "刮削开关必须在清单里：{:?}",
        scan.ids
    );
    assert!(
        scan.ids.iter().any(|id| id == "settings.back"),
        "返回按钮必须在清单里：{:?}",
        scan.ids
    );
    for id in [
        "settings.scrape.toggle",
        "settings.key.save",
        "settings.key.delete",
    ] {
        assert!(
            scan.ids.iter().any(|target| target == id),
            "{id} 必须在清单里：{:?}",
            scan.ids
        );
        assert!(
            scan.skipped.iter().any(|target| target == id),
            "{id} 会写偏好 / 写密钥环，必须跳过点击：{:?}",
            scan.skipped
        );
    }
    assert!(
        scan.skipped
            .iter()
            .any(|id| id.starts_with("settings.credit.")),
        "许可链接会拉起浏览器，必须跳过点击：{:?}",
        scan.skipped
    );
    assert!(
        scan.dead.is_empty(),
        "设置页不该有 dead 目标：{:?}",
        scan.dead
    );
    assert!(
        scan.unrestored.is_empty(),
        "每个目标点完都要能恢复：{:?}",
        scan.unrestored
    );
    // 返回按钮真的点了、也真的回去了：扫完停在设置页。
    assert_eq!(app.page(), Page::Settings, "扫完要回到设置页");
    assert_eq!(app.current_route(), Some(Route::Settings));
}
