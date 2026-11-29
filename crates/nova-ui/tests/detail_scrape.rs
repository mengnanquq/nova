// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 详情页的刮削署名与纠错按钮（S3b）。
//!
//! 这一类用例都是**新功能测试**：修复前 `DetailView` 没有 `credit_lines` /
//! `show_unmatch` / `show_rematch` 这些字段，详情页既没有署名文字，也没有
//! `detail.scrape.unmatch` / `detail.scrape.rematch` 这两个目标与回调——本文件的每条
//! 断言在实现前都拿不到对应的元素 / 目标 / 回调，所以“实现前失败”是显然的。
//!
//! 覆盖：按钮只在对应条件下存在（`targets` 查 id）、署名文本逐行渲染、TMDB notice、
//! 焦点行计数与 Left/Right、点击与 Enter 真的触发回调。

mod common;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use common::{detail_view, init_backend, install_backdrops, series_detail_view};
use nova_ui::{App, AppWindow, DetailView};
use slint::ComponentHandle;
use slint::Model as _;
use slint::platform::{Key, WindowEvent};

const WINDOW_W: f32 = 1280.0;
const WINDOW_H: f32 = 900.0;

fn window() -> App {
    init_backend();
    let app = App::new_with(AppWindow::new().expect("创建窗口"));
    app.ui().set_window_w(WINDOW_W);
    app.ui().set_window_h(WINDOW_H);
    app.ui()
        .window()
        .set_size(slint::LogicalSize::new(WINDOW_W, WINDOW_H));
    app
}

/// 打开详情页并结算布局（`show()` 之后才会有几何）。
fn show(app: &App, view: &DetailView, id: &str) {
    install_backdrops(app, &[id]);
    app.set_detail(view);
    app.open_detail(id);
    app.ui().show().expect("显示窗口");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(400));
}

/// 推进两轮目标登记（条件子树的登记要两拍，见 `interaction_targets`）。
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
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(40));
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
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(40));
}

/// 界面上那几行署名的文字（`CreditLineData.text`）。
fn credit_lines(app: &App) -> Vec<String> {
    let model = app.ui().get_detail().credit_lines;
    (0..model.row_count())
        .filter_map(|index| model.row_data(index))
        .map(|line| line.text.to_string())
        .collect()
}

/// 可点击的那些署名行（`url` 非空）的 (文字, 链接)。
fn credit_links(app: &App) -> Vec<(String, String)> {
    let model = app.ui().get_detail().credit_lines;
    (0..model.row_count())
        .filter_map(|index| model.row_data(index))
        .filter(|line| !line.url.is_empty())
        .map(|line| (line.text.to_string(), line.url.to_string()))
        .collect()
}

/// 电影详情 + 有刮削署名与两个纠错按钮。
fn scraped_movie() -> DetailView {
    let mut view = DetailView::new("dune", "沙丘：第二部");
    view.meta_line = "2024 · 科幻".to_string();
    view.overview = Some("保罗·厄崔迪走上复仇之路。".to_string());
    view.play_label = "播放".to_string();
    view.credit_lines = vec![
        nova_ui::CreditLink::new(
            "简介：维基百科（CC BY-SA 4.0）",
            "https://zh.wikipedia.org/wiki/沙丘",
        ),
        nova_ui::CreditLink::new("图片：TVmaze", "https://www.tvmaze.com/shows/18"),
        nova_ui::CreditLink::new(
            "This application uses TMDB and the TMDB APIs but is not endorsed, certified, or otherwise approved by TMDB.",
            "",
        ),
    ];
    view.show_unmatch = true;
    view.show_rematch = true;
    view
}

/// 新功能测试：署名逐行渲染（每条一行，末尾是 TMDB notice）；**有来源页的行**
/// 可点击并登记成 `detail.credit.N`，notice 行（没有 url）不可点击。
///
/// 点击会拉起浏览器，所以这个目标在 `SWEEP_NEVER_CLICK_PREFIXES` 里；
/// 这里只断言回调拿到的 URL（CI 不真的开浏览器）。
#[test]
fn credits_render_one_line_each_and_only_link_the_rows_with_a_page() {
    let app = window();
    show(&app, &scraped_movie(), "dune");
    settle(&app);

    assert_eq!(
        credit_lines(&app),
        vec![
            "简介：维基百科（CC BY-SA 4.0）",
            "图片：TVmaze",
            "This application uses TMDB and the TMDB APIs but is not endorsed, certified, or otherwise approved by TMDB.",
        ],
        "署名必须按视图模型逐行渲染（最后一行是 TMDB notice）"
    );
    assert_eq!(
        credit_links(&app),
        vec![
            (
                "简介：维基百科（CC BY-SA 4.0）".to_string(),
                "https://zh.wikipedia.org/wiki/沙丘".to_string()
            ),
            (
                "图片：TVmaze".to_string(),
                "https://www.tvmaze.com/shows/18".to_string()
            ),
        ],
        "只有带来源页的行才有链接"
    );

    let ids: Vec<String> = app.targets().into_iter().map(|target| target.id).collect();
    assert!(
        ids.iter().any(|id| id == "detail.credit.0"),
        "有来源页的署名行必须登记成可点目标：{ids:?}"
    );
    assert!(
        ids.iter().any(|id| id == "detail.credit.1"),
        "第二行（TVmaze）也要可点：{ids:?}"
    );
    assert!(
        !ids.iter().any(|id| id == "detail.credit.2"),
        "TMDB notice 行没有 url，不该登记成目标：{ids:?}"
    );

    // 点第一行：回调拿到的是那个 URL（测试只记录，不打开浏览器）。
    let opened = Rc::new(RefCell::new(Vec::<String>::new()));
    let sink = Rc::clone(&opened);
    app.on_credit_open(move |url| sink.borrow_mut().push(url.to_string()));
    let target = app.target("detail.credit.0").expect("第一行可点");
    click(
        &app,
        target.x + target.width / 2.0,
        target.y + target.height / 2.0,
    );
    assert_eq!(
        opened.borrow().as_slice(),
        ["https://zh.wikipedia.org/wiki/沙丘"]
    );
}

/// 新功能测试：没有署名时整块不渲染（不留空行 / 不留空白块）。
#[test]
fn credits_are_absent_without_scrape_data() {
    let app = window();
    let mut view = scraped_movie();
    view.credit_lines.clear();
    view.show_unmatch = false;
    view.show_rematch = false;
    show(&app, &view, "dune");
    settle(&app);
    assert!(credit_lines(&app).is_empty());
    assert!(app.target("detail.scrape.unmatch").is_none());
    assert!(app.target("detail.scrape.rematch").is_none());
}

/// 新功能测试：两个按钮都在时目标 id 与文案正确。
#[test]
fn unmatch_and_rematch_targets_exist_in_the_first_state() {
    let app = window();
    show(&app, &scraped_movie(), "dune");
    settle(&app);

    let unmatch = app
        .target("detail.scrape.unmatch")
        .unwrap_or_else(|| panic!("缺「解除匹配」，清单：{:?}", app.targets()));
    assert_eq!(unmatch.kind, "button");
    assert_eq!(unmatch.label, "解除匹配");

    let rematch = app
        .target("detail.scrape.rematch")
        .unwrap_or_else(|| panic!("缺「重新自动匹配」"));
    assert_eq!(rematch.label, "重新自动匹配");
    // 两个按钮都在按钮行的末尾（右侧）：解除匹配在重新自动匹配左边。
    assert!(
        unmatch.x < rematch.x,
        "解除匹配应在重新自动匹配左边：{} / {}",
        unmatch.x,
        rematch.x
    );
}

/// 新功能测试：解除匹配后只剩「恢复匹配」（同一个 id，文案变了），再恢复回来
/// 又变回两个按钮——界面完全由视图模型驱动，不留 `visible:false` 的死控件。
#[test]
fn dismissed_state_shows_only_restore_and_comes_back() {
    let app = window();
    let scraped = scraped_movie();
    show(&app, &scraped, "dune");
    settle(&app);

    let mut dismissed = scraped.clone();
    dismissed.credit_lines.clear();
    dismissed.show_unmatch = false;
    dismissed.rematch_label = "恢复匹配".to_string();
    app.set_detail(&dismissed);
    settle(&app);
    assert!(
        app.target("detail.scrape.unmatch").is_none(),
        "解除后「解除匹配」不实例化"
    );
    let restore = app
        .target("detail.scrape.rematch")
        .expect("解除后必须有「恢复匹配」");
    assert_eq!(restore.label, "恢复匹配");
    assert!(credit_lines(&app).is_empty(), "解除后署名消失");

    app.set_detail(&scraped);
    settle(&app);
    assert!(app.target("detail.scrape.unmatch").is_some());
    assert_eq!(credit_lines(&app).len(), 3);
}

/// 新功能测试：点击两个按钮分别触发各自的回调（不能出现“点了没反应”）。
#[test]
fn clicking_the_scrape_buttons_invokes_their_callbacks() {
    let app = window();
    show(&app, &scraped_movie(), "dune");
    settle(&app);

    let hits = Rc::new(RefCell::new(Vec::<&'static str>::new()));
    let sink = Rc::clone(&hits);
    app.on_detail_scrape_unmatch(move || sink.borrow_mut().push("unmatch"));
    let sink = Rc::clone(&hits);
    app.on_detail_scrape_rematch(move || sink.borrow_mut().push("rematch"));

    let unmatch = app.target("detail.scrape.unmatch").expect("解除匹配");
    let (x, y) = unmatch.center();
    click(&app, x, y);
    assert_eq!(
        hits.borrow().as_slice(),
        ["unmatch"],
        "点击「解除匹配」要发回调"
    );

    let rematch = app.target("detail.scrape.rematch").expect("重新自动匹配");
    let (x, y) = rematch.center();
    click(&app, x, y);
    assert_eq!(
        hits.borrow().as_slice(),
        ["unmatch", "rematch"],
        "点击「重新自动匹配」要发回调"
    );
}

/// 新功能测试：焦点行计数与按钮一致——`Right` 从「播放」走到两个刮削按钮上，
/// `view` 读到的焦点下标就是 Rust 算的下标；`Enter` 在该槽位上触发回调
/// （而不是误触季选择器 / 我的列表）。
#[test]
fn arrows_reach_the_scrape_buttons_and_enter_activates_them() {
    let app = window();
    let mut view = series_detail_view();
    view.playable = true;
    view.play_target = Some("s1-1-1".to_string());
    view.credit_lines = vec![nova_ui::CreditLink::new(
        "简介：TVmaze",
        "https://www.tvmaze.com/shows/18",
    )];
    view.show_unmatch = true;
    view.show_rematch = true;
    show(&app, &view, "s1");
    settle(&app);

    let detail = app.ui().get_detail();
    assert_eq!(detail.unmatch_index, 1, "播放占 0，解除匹配在 1");
    assert_eq!(detail.rematch_index, 2);
    assert_eq!(detail.season_index, 3, "hero 按钮行 3 格之后才是季选择器");
    assert_eq!(
        app.ui().get_detail_episode_base(),
        4,
        "多季时季选择器占一格，第一集从 4 开始"
    );

    let hits = Rc::new(RefCell::new(Vec::<&'static str>::new()));
    let sink = Rc::clone(&hits);
    app.on_detail_scrape_unmatch(move || sink.borrow_mut().push("unmatch"));
    let sink = Rc::clone(&hits);
    app.on_detail_scrape_rematch(move || sink.borrow_mut().push("rematch"));
    // 反证：Enter 在纠错按钮上只能发它自己的回调——不能顺带起播（整片 / 单集）
    // 或展开季菜单。
    let played = Rc::new(RefCell::new(Vec::<String>::new()));
    let sink = Rc::clone(&played);
    app.on_play(move |id| sink.borrow_mut().push(id.to_string()));
    let sink = Rc::clone(&played);
    app.on_play_episode(move |id| sink.borrow_mut().push(id.to_string()));

    assert_eq!(app.focus_index(), 0, "初始焦点在「播放」");
    press(&app, Key::RightArrow);
    assert_eq!(app.focus_index(), 1, "→ 走到「解除匹配」");
    press(&app, Key::Return);
    assert_eq!(hits.borrow().as_slice(), ["unmatch"], "Enter 触发解除匹配");
    assert!(
        played.borrow().is_empty(),
        "Enter 在「解除匹配」上只能解除，不能起播：{:?}",
        played.borrow()
    );
    assert!(
        !app.ui().get_detail_season_open(),
        "Enter 在「解除匹配」上不能展开季菜单"
    );

    press(&app, Key::RightArrow);
    assert_eq!(app.focus_index(), 2, "→ 走到「重新自动匹配」");
    press(&app, Key::Return);
    assert_eq!(
        hits.borrow().as_slice(),
        ["unmatch", "rematch"],
        "Enter 触发重新自动匹配"
    );

    // 同一行到头后 `→` 不再越界（季选择器是**下一行**，要用 `↓` 才到）。
    press(&app, Key::RightArrow);
    assert_eq!(app.focus_index(), 2, "hero 按钮行只有 3 格，到头不越界");
    press(&app, Key::DownArrow);
    assert_eq!(app.focus_index(), 3, "↓ 才到季选择器（hero 行之后）");
    let hits_before = hits.borrow().len();
    press(&app, Key::Return);
    assert_eq!(
        hits.borrow().len(),
        hits_before,
        "季选择器上 Enter 只展开菜单，不该再触发刮削按钮"
    );
    assert!(app.ui().get_detail_season_open(), "季菜单应当展开");
}

/// 新功能测试：刮削开关关闭时（overlay 为空 ⇒ 视图模型两个按钮都是 false）
/// 一个按钮都不出现，按键也不会落到不存在的槽位上。
#[test]
fn buttons_are_absent_when_scrape_is_disabled() {
    let app = window();
    let mut view = scraped_movie();
    view.credit_lines.clear();
    view.show_unmatch = false;
    view.show_rematch = false;
    show(&app, &view, "dune");
    settle(&app);

    assert!(app.target("detail.scrape.unmatch").is_none());
    assert!(app.target("detail.scrape.rematch").is_none());

    let hits = Rc::new(RefCell::new(0));
    let sink = Rc::clone(&hits);
    app.on_detail_scrape_unmatch(move || *sink.borrow_mut() += 1);
    let sink = Rc::clone(&hits);
    app.on_detail_scrape_rematch(move || *sink.borrow_mut() += 1);

    for _ in 0..3 {
        press(&app, Key::RightArrow);
        press(&app, Key::Return);
    }
    assert_eq!(*hits.borrow(), 0, "没有按钮时按键不能触发刮削动作");
}

/// S3b 复审（**安全问题**）：重贴详情时焦点必须按逻辑目标换算，不能因为按钮
/// 消失而漂到集行上误播。
///
/// 修复前 `App::set_detail` 只在 `item_id` 变化时复位焦点。多季剧集上焦点停在
/// 「重新自动匹配」（hero 行第 3 格，下标 2）时重贴落地：刮削行被清掉，两个纠错
/// 按钮都不再实例化，hero 行从 3 格变 1 格，而下标 2 在新布局里正好是**第 1 集**
/// ——再按 Enter 就播第一集了。
#[test]
fn repasting_after_rematch_keeps_focus_on_the_hero_row_and_enter_does_not_play() {
    let app = window();
    let mut view = series_detail_view();
    view.playable = false;
    view.credit_lines = vec![nova_ui::CreditLink::new(
        "简介：TVmaze",
        "https://www.tvmaze.com/shows/18",
    )];
    view.show_unmatch = true;
    view.show_rematch = true;
    show(&app, &view, "s1");
    settle(&app);

    // play spy：整片与单集两条起播路径都要为空。
    let played = Rc::new(RefCell::new(Vec::<String>::new()));
    let sink = Rc::clone(&played);
    app.on_play(move |id| sink.borrow_mut().push(id.to_string()));
    let sink = Rc::clone(&played);
    app.on_play_episode(move |id| sink.borrow_mut().push(id.to_string()));
    let toggled = Rc::new(RefCell::new(0));
    let sink = Rc::clone(&toggled);
    app.on_detail_my_list_toggle(move || *sink.borrow_mut() += 1);

    press(&app, Key::RightArrow);
    press(&app, Key::RightArrow);
    assert_eq!(app.focus_index(), 2, "前提：焦点在「重新自动匹配」上");

    // 落地：清行后重贴，两个纠错按钮都不存在（hero 行 3 格 → 1 格）。
    let mut landed = view.clone();
    landed.credit_lines.clear();
    landed.show_unmatch = false;
    landed.show_rematch = false;
    app.set_detail(&landed);
    settle(&app);

    let detail = app.ui().get_detail();
    let hero_slots = detail.season_index as usize;
    assert_eq!(hero_slots, 1, "前提：落地后 hero 按钮行只剩 1 格");
    assert_eq!(
        app.ui().get_detail_episode_base(),
        2,
        "只剩季选择器占 1 格，第一集从 2 开始"
    );
    assert_eq!(
        app.focus_index(),
        0,
        "焦点必须回到 hero 按钮行（clamp 到末格）"
    );
    assert!(
        app.focus_index() < hero_slots,
        "焦点不能在季选择器 / 集行上：hero 行 {hero_slots} 格，焦点 {}",
        app.focus_index()
    );

    press(&app, Key::Return);
    assert!(
        played.borrow().is_empty(),
        "重贴后按 Enter 不能起播（否则焦点漂移就等于误播）：{:?}",
        played.borrow()
    );
    assert_eq!(
        *toggled.borrow(),
        1,
        "Enter 应当落在「我的列表」上（hero 行第 0 格）"
    );
}

/// 新功能测试（布局）：署名块与简介块必须**左沿对齐**。
///
/// 修复前署名块的嵌套 `VerticalLayout` 写死 `width: 697px`，在 1280 宽的窗口里
/// 被父布局居中：署名整块缩在中间、和左边齐平的简介/标题错开，看着像渲染坏了。
#[test]
fn credits_start_on_the_same_left_edge_as_the_overview() {
    let app = window();
    show(&app, &scraped_movie(), "dune");
    settle(&app);

    let overview = f64::from(app.ui().get_detail_overview_left());
    let credits = f64::from(app.ui().get_detail_credit_left());
    assert!(
        overview > 0.0,
        "前提：简介块在内容列里（左沿应等于内容列起点），实际 {overview}"
    );
    assert!(
        (credits - overview).abs() <= 1.0,
        "署名左沿 {credits} 必须与简介左沿 {overview} 一致（署名块不能自己定宽居中）"
    );
}

/// S3b 复审：多版本（`sources.len() > 1`）叠上两个纠错按钮的焦点槽。
///
/// 修复前 hero 按钮行的槽位数只按「播放 + 版本」算，两个纠错按钮会与季选择器
/// 撞槽 / 走不到；这里锁住完整一行：`0` 播放、`1..=n` 版本、最后两个是
/// 解除匹配 / 重新自动匹配（电影没有季选择器与集行，这一行就是全部焦点）。
#[test]
fn multi_version_row_keeps_the_scrape_slots_after_the_versions() {
    let app = window();
    let mut view = detail_view();
    assert_eq!(view.sources.len(), 3, "前提：多版本");
    view.credit_lines = vec![nova_ui::CreditLink::new(
        "简介：TVmaze",
        "https://www.tvmaze.com/shows/18",
    )];
    view.show_unmatch = true;
    view.show_rematch = true;
    show(&app, &view, "dune");
    settle(&app);

    let detail = app.ui().get_detail();
    assert_eq!(
        detail.unmatch_index, 4,
        "播放 0 + 三个版本 1..=3，解除匹配在 4"
    );
    assert_eq!(detail.rematch_index, 5);
    assert_eq!(
        detail.season_index, 6,
        "hero 按钮行 6 格（播放 + 3 版本 + 2 纠错）之后才是季选择器"
    );

    let hits = Rc::new(RefCell::new(Vec::<&'static str>::new()));
    let sink = Rc::clone(&hits);
    app.on_detail_scrape_unmatch(move || sink.borrow_mut().push("unmatch"));
    let sink = Rc::clone(&hits);
    app.on_detail_scrape_rematch(move || sink.borrow_mut().push("rematch"));
    let played = Rc::new(RefCell::new(Vec::<String>::new()));
    let sink = Rc::clone(&played);
    app.on_play(move |id| sink.borrow_mut().push(id.to_string()));

    assert_eq!(app.focus_index(), 0, "初始焦点在「播放」");
    for expected in 1..=4 {
        press(&app, Key::RightArrow);
        assert_eq!(app.focus_index(), expected, "→ 逐格走到「解除匹配」");
    }
    press(&app, Key::Return);
    assert_eq!(hits.borrow().as_slice(), ["unmatch"]);
    press(&app, Key::RightArrow);
    assert_eq!(app.focus_index(), 5, "→ 走到「重新自动匹配」");
    press(&app, Key::Return);
    assert_eq!(hits.borrow().as_slice(), ["unmatch", "rematch"]);
    press(&app, Key::RightArrow);
    assert_eq!(app.focus_index(), 5, "hero 按钮行 6 格，到头不越界");
    assert!(
        played.borrow().is_empty(),
        "两个纠错按钮上的 Enter 不能起播"
    );
}

/// 800 宽下署名行折行时行高要跟着长（`detail.slint` 用 `preferred-height`）：
/// 长文案必须明显比单行高，否则最后一行会被裁掉。
#[test]
fn credit_rows_grow_when_the_text_wraps_at_800px() {
    init_backend();
    let app = App::new_with(AppWindow::new().expect("创建窗口"));
    app.ui().set_window_w(800.0);
    app.ui().set_window_h(900.0);
    app.ui()
        .window()
        .set_size(slint::LogicalSize::new(800.0, 900.0));
    let mut view = detail_view();
    view.credit_lines = vec![
        nova_ui::CreditLink::new("短", "https://www.tvmaze.com/shows/18"),
        nova_ui::CreditLink::new("许可说明".repeat(40), "https://www.tvmaze.com/shows/18"),
    ];
    show(&app, &view, "dune");
    settle(&app);

    let short = app.target("detail.credit.0").expect("短行");
    let long = app.target("detail.credit.1").expect("长行");
    assert!(
        long.height >= short.height * 2.5,
        "800 宽折行后行高要跟着长（短 {:.1} / 长 {:.1}）",
        short.height,
        long.height
    );
}
