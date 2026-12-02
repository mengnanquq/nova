// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 窗口模式：Slint 主线程 + tokio 后台线程的装配。
//!
//! # 线程模型（这是本模块存在的理由）
//!
//! ```text
//! 主线程（Slint / winit 事件循环）            tokio 工作线程
//! ────────────────────────────────           ─────────────────────────────
//! AppWindow + nova_ui::App（不可 Send）       refresh(): libraries / items / 图片下载
//! UiState（当前视图，RefCell）                db.upsert_items（spawn_blocking）
//! 收到 UiMessage ── set_home/set_image        └─ post(UiMessage) + invoke_from_event_loop
//! ```
//!
//! - Slint 的窗口与组件**只能在主线程**创建和修改，所以 `App` / `AppWindow` 从不跨线程；
//! - 网络、数据库、图片解码都在 tokio runtime 上跑，结果打包成 [`UiMessage`]；
//! - 跨线程更新走 [`slint::invoke_from_event_loop`]：后台线程把消息推进
//!   `Arc<Mutex<VecDeque<_>>>`，再请求事件循环执行一个**不捕获任何非 Send 数据**的
//!   闭包；闭包在主线程上通过 thread-local 找到 `Rc<Shell>` 并应用消息；
//! - 解码后的像素在主线程上才转成 `slint::Image`（纹理属于界面线程）。

use std::cell::{Cell, RefCell};
use std::collections::{HashSet, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};

use nova_core::{ItemId, MediaItem, MediaKind, ServerId, UserPreferences};
use nova_images::DecodedImage;
use nova_provider::{ChildrenReport, ItemQuery, MediaProvider};
use nova_secrets::SecretString;
use nova_ui::{
    AddServerError, App, AppWindow, BannerData, BannerLevel, DetailView, HomeView, ImageKey,
    LibraryView, Page, PlayerShellView, PlayerView, Route, SearchView, SettingsView, TargetInfo,
    TrackItem,
};
use slint::ComponentHandle;
use slint::platform::{Key, PointerEventButton, WindowEvent};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use crate::connect::{ConnectedServer, connect};
use crate::error::AppError;
use crate::images::{
    IMAGE_STORE_BUDGET, ImageScope, ImageService, RoutingFetcher, image_from_decoded,
};
use crate::local::Local;
use crate::player::{self, Message, Player, Post, StartResume};
use crate::refresh;
use crate::scrape::{self, MAX_CACHE_AGE_SECONDS, MAX_SLOWFILL_PER_PASS, SLOWFILL_CONCURRENCY};
use crate::status::{STATUS_ITEM_ID, Status};
use crate::views;

/// 队列上限：界面长期不处理（最小化/锁屏）时不无限积压。
const MAX_QUEUED_MESSAGES: usize = 4096;

/// 搜索输入的防抖：停手 300ms 后才打服务端（本地缓存是即时的）。
const SEARCH_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(300);

/// 调试通道定时器的节拍：命令在这个节拍上排队 / 执行 / 等待。
const DEBUG_TICK: std::time::Duration = std::time::Duration::from_millis(50);

/// 调试命令最长等待（`wait` 的上限与调试线程回信超时对齐，留 1s 余量）。
const DEBUG_WAIT_MAX_MS: u64 = 9_000;

/// 一条待执行的调试命令。
///
/// `settle` 是还需要"让界面重新登记目标"的回合数：Slint 只会在事件循环的下一回合
/// 重新求值依赖 `TargetBus.gen` 的绑定，登记回调要等那一拍才会把坐标报上来。
/// 两轮是必需的——第一轮让已存在的元素上报，第一轮之后才创建的元素（刚展开的
/// 菜单行、刚切页后的卡片）`gen` 的初值已经是新值，得再推一次才会触发 `changed`。
struct DebugTask {
    command: crate::debug::Command,
    reply: mpsc::Sender<serde_json::Value>,
    settle: u8,
    wait_ms: u64,
}

/// 一次服务端搜索最多取多少条（与 `views::SEARCH_LIMIT` 一致）。
const SEARCH_LIMIT: u32 = 60;

thread_local! {
    /// 主线程上的 Shell；只在 UI 线程（包括 `invoke_from_event_loop` 的回调）访问。
    static SHELL: RefCell<Option<Rc<Shell>>> = const { RefCell::new(None) };
}

/// 后台 → 界面的消息。
enum UiMessage {
    /// 一次刷新完成，带上重建后的视图。
    Refreshed(Box<Refreshed>),
    /// 一次刷新流程真正结束了（成功 / 失败 / 构建视图失败都发）。
    ///
    /// 只用来清"刷新在飞"的两个标志：`Refreshed` 只在成功路径上发，失败路径也要
    /// 有完成信号，否则调试通道的 `refresh` 会永远报「已有刷新在进行」。
    RefreshFinished {
        /// 这次刷新是调试通道发起的（要一并清掉 `debug_refresh_pending`）。
        debug: bool,
        /// 这次刷新的代次（见 [`Local::refresh_generation`]）：不是最新一次就整条忽略。
        refresh_generation: u64,
    },
    /// 详情页数据（按需从服务端取回后重建）。
    Detail {
        /// 发起这次详情请求时的代次（见 [`accept_detail`]）。
        generation: u64,
        /// 重建好的详情页。
        view: Box<DetailView>,
        /// 剧集的选集数据（季 / 选中季的集）；非剧集为 `None`。
        series: Option<Box<views::SeriesEpisodes>>,
    },
    /// 切季后的选集数据（[`Shell::load_season`] 用；`item_id` 是剧集）。
    Series {
        /// 代次（同 [`accept_detail`]）。
        generation: u64,
        /// 剧集 id。
        item_id: String,
        /// 这次结果对应的季 id（比对“最近请求的季”，晚到的旧季结果要丢弃）。
        season_id: String,
        /// 重建好的选集数据；`None` 表示条目已不是剧集 / 缓存没了。
        series: Option<Box<views::SeriesEpisodes>>,
    },
    /// 一次搜索的结果；`generation` 用来丢弃过期（乱序到达）的响应。
    Search {
        /// 发起这次查询时的代次。
        generation: u64,
        /// 重建好的搜索结果页。
        view: Box<SearchView>,
    },
    /// 一张图片解码完成。
    Image {
        /// 图片键。
        key: ImageKey,
        /// 解码后的像素。
        decoded: DecodedImage,
    },
    /// 播放链路的异步结果（取直链等）。
    Playback(Message),
    /// 应用内“添加服务器”的结果。
    AddServer(Box<Result<ConnectedServer, AddServerError>>),
    /// 连接状态变了（例如一次真实 401 刚把会话标成过期）。
    Status(Status),
    /// 退出播放后的收尾：`Exit` 进度已确认送达（或确认失败），服务端回拉的观看状态
    /// 已写回缓存。处理时按当前路由从缓存重建首页 / 详情（保留选集里选中的季）。
    PlaybackSettled,
    /// 一条条目的刮削结果已落地（写进了 `scrape_cache`，或确认被跳过）。
    ///
    /// 处理时按当前路由重建：详情页重新贴（保留选中季），列表页按当前路由重建。
    /// 失败不推这条消息——只写退避行，界面保持原样。
    Scrape {
        /// 发起这次刮削时的详情代次（[`accept_detail`] 丢弃过期结果）。
        generation: u64,
        /// 写行的那条条目（剧集 / 电影；季与集都归到所在剧集）。
        item_id: String,
    },
    /// 一次视图落地后延迟 1s 的「慢补」：只针对当时可见、且服务端缺图的条目。
    SlowFill,
    /// 调试通道的异步回包（`refresh` / `info remote` / 取帧失败等）。
    DebugReply(
        Box<serde_json::Value>,
        std::sync::mpsc::Sender<serde_json::Value>,
    ),
    /// 设置页刮削开关的**写库结果**（后台线程写 `prefs.scrape_enabled`）。
    ///
    /// 失败时开关回滚到库里的真值，并把原因写进页面的错误区。
    Settings(Box<SettingsOutcome>),
    /// 设置页保存 / 删除 TMDB key 的**后台结果**（密钥环 + TMDB 缓存清理）。
    ///
    /// 与开关写库一样带序号：连点保存 / 删除时旧请求可能后到，落地时按序号丢弃。
    SettingsKey(Box<SettingsKeyOutcome>),
    /// 详情页刮削纠错的**写库结果**（`db.dismiss` / `db.clear_scrape` 已在后台线程完成）。
    ///
    /// 回主线程后重贴详情（保留选中季），并在「重新自动匹配 / 恢复匹配」时
    /// 接着走与打开详情同一条 `spawn_scrape` 路径。
    ScrapeAction {
        /// 发起这次动作时的详情代次（[`accept_detail`] 丢弃过期结果）。
        generation: u64,
        /// 当前详情的条目 id。
        item_id: String,
        /// 用户点的是哪个按钮。
        action: ScrapeAction,
    },
}

/// 详情页刮削纠错的两种动作（见 [`UiMessage::ScrapeAction`]）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrapeAction {
    /// 「解除匹配」：已写 `scrape_dismissed` 并删掉缓存行。
    Unmatched,
    /// 「重新自动匹配」/「恢复匹配」：已清行（并取消标记），要重新刮一次。
    Rematched,
}

/// 设置页开关写库的结果（见 [`UiMessage::Settings`]）。
struct SettingsOutcome {
    /// 发起这次写库时的序号（[`Local::begin_scrape_write`]）。
    ///
    /// 连点开关会有多个后台写库并发，乱序回来的结果由 [`Local::apply_scrape_result`]
    /// 按序号丢弃：旧的 `actual` 不能覆盖新的。
    write_seq: u64,
    /// 落库后的真值：成功时就是刚写进去的值；失败时是库里实际的值（回滚目标）。
    pref_scrape_enabled: bool,
    /// 失败文案；`None` 表示成功。
    error: Option<String>,
}

/// 设置页保存 / 删除 TMDB key 的后台结果（见 [`UiMessage::SettingsKey`]）。
struct SettingsKeyOutcome {
    /// 发起这次操作时的序号（[`Local::begin_key_write`]）。
    write_seq: u64,
    /// 密钥环 / 缓存清理的结果（明文只在 `outcome.key` 里，`Debug` 脱敏）。
    outcome: crate::settings::KeyOutcome,
}

/// `spawn_blocking` 的 join 失败：只带错误文案，**不动**已有的 key 缓存。
///
/// 以前这里写死 `key: None`，一次 join 失败就把内存里的 key 抹掉了（刮削随即停用，
/// 设置页却还显示「已保存」）。`keep` 是发起请求时的那份 key：保存失败仍是旧 key，
/// 删除没有旧 key（删掉的意图优先）。
fn key_task_failed(
    keep: Option<SecretString>,
    action: &str,
    error: &str,
) -> crate::settings::KeyOutcome {
    crate::settings::KeyOutcome {
        key: keep,
        purged_tmdb_rows: 0,
        key_saved: false,
        error: Some(format!("{action} key 的后台任务失败：{error}")),
    }
}

/// 挂起的一次窗口自截。
///
/// 有显示器时合成器每帧都回调，`wait` 还没到期就先用 `glReadPixels` 回读窗口真实
/// back buffer；没有显示器 / 锁屏时合成器不给帧回调（`request_redraw()` 出不了帧），
/// 宽限期一过改走 `take_snapshot()` 离屏渲染——两者都只截 Nova 自己的窗口。
struct PendingShot {
    path: std::path::PathBuf,
    wait: player::gl::ShotWait,
}

/// 刷新结果。
struct Refreshed {
    status: Status,
    home: HomeView,
    library: Option<LibraryView>,
    /// 发起这次刷新时取的服务器代次（[`Local::server_generation`]）。
    ///
    /// 落地时和当前代次不一致就整份丢弃：刷新期间切了服务器，旧服务器的首页 /
    /// 状态 / 库视图不能贴到新服务器上（复审 🔴1）。
    server_generation: u64,
    /// 这次刷新是调试通道发起的：耗时（后台任务里量到"刷新 + 重建视图"结束）。
    debug_elapsed_ms: Option<u64>,
    /// 这次刷新的代次（见 [`Local::refresh_generation`]）：落地时不是最新一次就丢弃。
    ///
    /// 服务器代次管"刷新期间切了服务器"，这一层管"刷新期间又起了另一次刷新"：
    /// 旧那次晚到的结果（尤其是失败状态）不能把已经成功的新横幅刷回失败态。
    refresh_generation: u64,
}

/// 取帧请求（调试通道 `metrics` / `capture` 共用）。
///
/// `screenshot` 仍走自己的 `pending_shot`（立刻回包、写盘）；这两条命令要等**拿到帧
/// 之后**才能算指标 / 判定，所以回包是异步的：命令线程一直等到这里送回结果。
struct FrameRequest {
    kind: FrameKind,
    /// 异步回包通道。
    reply: std::sync::mpsc::Sender<serde_json::Value>,
    /// 等帧状态（有帧回调走回读，等不到改走离屏渲染）。
    wait: player::gl::ShotWait,
    /// 已经请求过回读（避免每拍都 `request_redraw`）。
    requested: bool,
    /// 命令开始等首帧的时刻（`capture` 的首帧超时用）。
    began: std::time::Instant,
}

/// 取帧的用途。
enum FrameKind {
    /// `metrics`：帧统计并进指标回包。
    Metrics,
    /// `capture`：播够秒数后回读并判定。
    Capture {
        policy: player::capture::Policy,
        path: Option<std::path::PathBuf>,
    },
}

/// 最近一次切库 / 开详情 / 搜索 / 刷新的耗时（调试通道 `timings`）。
#[derive(Clone, Copy, Debug, Default)]
struct Timings {
    library_switch_ms: Option<u64>,
    detail_cache_ms: Option<u64>,
    detail_network_ms: Option<u64>,
    search_ms: Option<u64>,
    refresh_ms: Option<u64>,
}

impl Timings {
    fn record(target: &mut Option<u64>, started: std::time::Instant) {
        *target = Some(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
    }
}

/// 当前界面持有的视图（用于图片晚到后重新应用模型）。
struct UiState {
    status: Status,
    home: HomeView,
    library: Option<LibraryView>,
    detail: Option<DetailView>,
    /// 剧集的选集数据（季 / 选中季的集）。
    ///
    /// 与 `detail` 平行：`DetailView` 里的 `seasons/episodes` 是**展示映射**
    /// （`apply_series_to_detail`），这份中间结构保留季号 / 集数 / 默认季规则，
    /// 切季（[`Shell::load_season`]）与 `debug` 通道的 `view` 读它。
    series: Option<views::SeriesEpisodes>,
    player: Option<PlayerShellView>,
    search: Option<SearchView>,
}

/// 一个播放器动作：拿到**整个槽**（可能还没有播放器，起播要建），
/// 这样「重入被挡下」时连建播放器 + 起播也能一起延后。
type PlayerAction = Box<dyn FnOnce(&mut Option<Player>)>;

/// 一次 [`Shell::after_player_borrow`] 最多补跑多少个动作。
///
/// 补跑的动作可能又触发 reflow / 又把自己排进队列：没有上限时同一次 drain 会
/// 自激成死循环，卡死主线程。到上限就 warn，剩下的留给下一拍心跳。
const MAX_CATCH_UP_ACTIONS: usize = 32;

/// 退出播放后等这一次 `Exit` 上报处理完的上限（后台任务里等，不阻塞界面）。
///
/// 超时不回拉：服务端可能还没存下新续播点，读回来只会是旧值。
const EXIT_REPORT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// 主线程上的装配体。
pub(crate) struct Shell {
    app: Rc<App>,
    local: Arc<Local>,
    runtime: Handle,
    images: Arc<ImageService>,
    channel: Arc<UiChannel>,
    state: RefCell<UiState>,
    /// 与渲染 notifier 共享的 mpv 引擎状态（所有 GL 调用都在主线程）。
    host: Rc<RefCell<player::Host>>,
    /// 挂起的一次自截（调试通道的 `screenshot` 命令）：拿到帧就写到这个路径。
    pending_shot: RefCell<Option<PendingShot>>,
    /// 播放页控制器；只在播放页打开时存在。
    ///
    /// 只能通过 [`Shell::run_player_action`] / [`Shell::after_player_borrow`] 碰：
    /// 借用与 Slint 布局求值会重入（体检 R9-C1 的 `RefCell already borrowed`）。
    player: RefCell<Option<Player>>,
    /// 重入挡下的播放器动作（顺序补跑，见 [`Shell::run_player_action`]）。
    pending_player_actions: RefCell<VecDeque<PlayerAction>>,
    /// 字幕安全区：只保留**最新值**（单槽 last-write-wins，不走 FIFO）。
    ///
    /// 全屏切换时 `apply_pending_view()` 同步触发 reflow，新的 margin 会内联执行；
    /// 若旧 margin 还排在 FIFO 里，补跑时会把它盖回去（见
    /// [`Shell::set_player_subtitle_margin`]）。
    pending_subtitle_margin: RefCell<Option<i64>>,
    /// 播放是不是还有一个**活会话**（起播后到收尾前为 `true`）。
    ///
    /// 借用期间不能借用 `player` 判断（[`Shell::has_player`] /
    /// [`Shell::live_player_view`] 的降级分支），所以单独维护一个标志：
    /// 它只在动作真正改槽时按 [`Player::session_alive`] 更新，不参与 `RefCell` 借用。
    ///
    /// 注意它**不是**“槽里有没有对象”：`Esc` 退出播放页后播放器对象仍留在槽里
    /// （复用引擎与音量 / 静音偏好），但会话已经收尾，此时两个访问器都必须报告
    /// “没有播放”（复审 🟡1）。
    player_live: Rc<Cell<bool>>,
    /// 补跑达到上限的 warn 是否已经打过（同一次连续超限只打一条）。
    ///
    /// 没有它时每次心跳都打一条，真机日志会被刷满；恢复正常后重新武装，
    /// 下一次超限还打一条（见 [`Shell::after_player_borrow`]）。
    catch_up_warned: Cell<bool>,
    /// 播放心跳（8ms）：事件泵、会话 tick、帧 watchdog。
    timer: slint::Timer,
    /// 详情页里用户选中的播放版本（`source_id`）。
    ///
    /// 起播只认它：曾经另有一条一次性的"启动参数版本"，于是"选 4K 播放出来还是
    /// 默认版本"，是审计里的一条"看着有反应其实是空转"。
    selected_source: RefCell<Option<String>>,
    /// 调试通道 `play` 一次性指定的版本（`{"cmd":"play","source":"..."}`）。
    ///
    /// 只在**下一条** `Shell::play` 生效：正常起播的版本只认详情页里用户选中的那个
    /// （且仅在详情 / 播放页上有效），显式指定不能污染之后的起播。
    pending_source: RefCell<Option<String>>,
    /// 调试通道 `play` 一次性指定的起播位置（毫秒）。
    pending_resume: RefCell<Option<std::time::Duration>>,
    /// 调试通道的取帧请求（`metrics` / `capture`，异步回包）。
    pending_frame: RefCell<Option<FrameRequest>>,
    /// 最近一次切库 / 开详情 / 搜索 / 刷新的耗时。
    timings: RefCell<Timings>,
    /// 最近一次搜索 / 详情的起点（异步结果落地时算耗时）。
    search_started: RefCell<Option<std::time::Instant>>,
    detail_started: RefCell<Option<std::time::Instant>>,
    /// 调试通道 `refresh` 是否在飞（同一时刻只允许一条，回包是异步的）。
    ///
    /// **只能由这次刷新自己的完成回包清掉**（`UiMessage::RefreshFinished`）：以前
    /// 任何一条异步调试回包（`metrics` / `capture` / `info remote`）都会把它清零，
    /// 于是刷新还在写库时又能再发一条，两条刷新互相覆盖缓存。
    debug_refresh_pending: RefCell<bool>,
    /// 在飞刷新的**条数**（自动、调试通道、横幅「重试」发起的都算）。
    ///
    /// 自动刷新在跑时调试通道的 `refresh` 直接回「已有刷新在进行」而不是排队：
    /// 排队会让命令线程干等一次整库同步（几十秒），而用户看到的结果也没区别。
    ///
    /// 用计数而不是 bool：登录 / 切服务器触发的刷新**不查**这个闸门就直接起，
    /// 两次刷新可以真的重叠。bool 时只要**新的那次先结束**就先放行第三条，而旧的
    /// 那条还在写库；计数按「这次刷新自己的结束」各减一份，先结束的那次放行不了。
    refresh_in_flight: Cell<u32>,
    /// 横幅上的「重试」发起的刷新是否在飞。
    ///
    /// 与 `refresh_in_flight` 分开：后台自动刷新也要置 in-flight（防重入），但正常
    /// 在线时的后台刷新**不打扰用户**（Netflix 式静默同步），横幅一个字都不改。
    /// 只有用户明确点了「重试」，横幅才换成["正在重新连接…"](crate::status::refreshing_banner)
    /// 并收起按钮。
    retrying: Cell<bool>,
    /// 一次性附加横幅（登录成功但系统密钥环不可用）：[`Shell::show_banner`] 优先显示它。
    ///
    /// 它不属于 `Status`（是“这次会话”的提示，不是连接状态），所以放在这里由
    /// `show_banner` 一起算；下一次状态变化（`apply_status`）就清掉，与以前
    /// 「下一次状态落地就把横幅交还给状态本身」的时序一致。
    banner_notice: RefCell<Option<BannerData>>,
    /// 本轮 `App::play` 有没有真的回调到 [`Shell::play`]。
    ///
    /// `debug_play` 用它判断"是不是测试装配（没注册回调）"，避免失败路径被起播两次：
    /// 生产里回调是**同步**的，`App::play` 返回时这个标记已经写好。
    play_requested: Cell<bool>,
    /// 搜索代次：每次输入 +1，晚到的旧结果按它丢弃（避免乱序覆盖）。
    ///
    /// 用 `Arc<AtomicU64>` 而不是普通 `Cell`：防抖与服务端请求都在 tokio 线程上，
    /// 它们需要在**发请求前**就知道自己是否已经过期。
    search_generation: Arc<AtomicU64>,
    /// 上一次防抖任务的句柄：新输入 / 清空 / 关窗时 `abort()`，避免 300ms 睡眠与
    /// 后续网络请求、写缓存继续跑。任务正常结束后不主动清理（见
    /// [`Shell::abort_search_debounce`]）。
    search_debounce: RefCell<Option<JoinHandle<()>>>,
    /// 媒体库当前的排序方式（点排序条循环切换；只作用于本地缓存）。
    library_sort: RefCell<views::LibrarySort>,
    /// 详情代次：`open_detail` / 起播 / 退出重建每次 +1，晚到的旧响应按它丢弃。
    ///
    /// 详情刷新没有取消机制：点开 A 立刻又点开 B 时，A 的响应可能后到。
    /// 只靠代次还不够（路由可能已经离开详情页），所以 [`accept_detail`] 还要看路由。
    detail_generation: RefCell<u64>,
    /// 详情 / 选集按需拉取失败的 warn 节流（服务端抖动时不刷满日志）。
    fetch_warn: Arc<WarnThrottle>,
    /// 播放代次：每开始一次播放（`play_item`）+1。
    ///
    /// 退出播放后的回拉在后台跑；回到主线程写缓存前比对它——期间用户可能已经开始
    /// 播下一条（新会话），这次回拉结果就作废。
    playback_epoch: Arc<AtomicU64>,
    /// 进入播放时的详情页现场（剧集 id / 选中季 / 焦点）。
    ///
    /// 退出后从这里恢复，而不是从 `state.series`——播放页的详情刷新曾经把
    /// `state.detail/series` 换成单集（没有季），退出就落回默认季、焦点归 0，
    /// 再按 Enter 会误播 hero 的目标（QA R-S4-1 / R-S4-2）。
    playback_return: RefCell<Option<PlaybackReturn>>,
    /// 最近一次切季请求的 `(剧集 id, 季 id)`。
    ///
    /// 切季没有取消机制：连续点季 1、季 2 时季 1 的响应可能后到，用它比对丢弃，
    /// 否则 `selected` 会被改回季 1，面板上高亮的季与集列表对不上。
    season_request: RefCell<Option<(String, String)>>,
    /// 慢补的并发闸门：同时最多 [`SLOWFILL_CONCURRENCY`] 个刮削请求。
    slowfill_permits: Arc<tokio::sync::Semaphore>,
    /// 慢补是否已经排了一轮（1s 去抖：一次落地里连贴几个视图只算一次）。
    slowfill_pending: Arc<std::sync::atomic::AtomicBool>,
    /// 正在刮的条目 id：同一轮里慢补与「打开详情」可能同时排同一条，只发一次请求。
    scrape_inflight: Arc<Mutex<HashSet<String>>>,
    /// 设置页的内联错误（写库失败时回滚开关并显示；下次成功 / 打开设置页时清空）。
    settings_error: RefCell<Option<String>>,
    /// 设置页 key 区的错误（写密钥环失败 / 形状不合法；同样在打开设置页时清空）。
    settings_key_error: RefCell<Option<String>>,
    /// 上一次「导出崩溃日志」的结果（`Ok` = 导出文件路径，`Err` = 原因）。
    ///
    /// 不随打开设置页清空：用户可能来回切页对照这个路径去找文件。
    settings_crash_export: RefCell<Option<Result<String, String>>>,
    /// 测试：替换退出播放后回拉观看状态用的 provider（生产走 `Local` 的 provider）。
    ///
    /// 回拉要求“`Exit` 已确认送达”，顺序与失败分支都要能用假 provider 断言，
    /// 而 `Local` 里放的是具体 `Provider`（不可注入）。
    #[cfg(test)]
    refetch_provider: RefCell<Option<Arc<dyn MediaProvider>>>,
}

/// 进入播放时的详情页现场：退出后用它恢复选中季与焦点（不读播放页刷新过的状态）。
#[derive(Clone)]
struct PlaybackReturn {
    detail_id: String,
    season: Option<String>,
    focus: usize,
}

/// 跨线程消息通道：队列 + 唤醒事件循环用的弱窗口句柄。
struct UiChannel {
    weak: slint::Weak<AppWindow>,
    queue: Arc<Mutex<VecDeque<UiMessage>>>,
}

impl UiChannel {
    fn new(weak: slint::Weak<AppWindow>) -> Self {
        Self {
            weak,
            queue: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    /// 推入一条消息并请求主线程处理。
    ///
    /// 闭包只捕获 `Arc` 与 `slint::Weak`（都是 `Send`），不捕获 `Rc<Shell>`；
    /// 真正的应用发生在主线程的 [`apply_message`] 里。
    fn post(self: &Arc<Self>, message: UiMessage) {
        enqueue(&self.queue, message);
        let weak = self.weak.clone();
        let queue = Arc::clone(&self.queue);
        if let Err(error) = slint::invoke_from_event_loop(move || {
            if weak.upgrade().is_none() {
                return;
            }
            drain(&queue);
        }) {
            tracing::debug!(event_loop_error = ?error, "事件循环已退出，丢弃界面更新");
        }
    }
}

/// Windows / macOS 启动时要求 Slint 先建桌面 OpenGL 3.2 上下文（见
/// `release/port-mpv` 的 `docs/playback-platforms.md` §2）。
///
/// Linux 保持现状：Slint 默认的 GLES 路径已经过真机验证；
/// 这里显式选桌面 GL 会改变 EGL/GLX 的上下文配置，不在本次移植范围内。
#[cfg(any(windows, target_os = "macos", test))]
const DESKTOP_OPENGL_VERSION: (u8, u8) = (3, 2);

/// 在创建任何 Slint 窗口/组件之前选定图形后端。
///
/// Slint 1.19 的 `BackendSelector` 是程序化的 `SLINT_BACKEND`，必须在平台尚未
/// 初始化时调用。Windows/macOS 显式要求桌面 GL 3.2：
/// - Windows 默认先要 GLES 2.0，没有 ANGLE 时会退到桌面 GL；
/// - macOS 默认先要 GLES 2.0，失败后才退到默认属性（通常是 4.1 core）。
///
/// 用 `select()` 而不是让 `BackendSelector` 在析构时隐式选择：失败要作为
/// [`AppError::Platform`] 返回，不能落进 Slint 的 `unwrap`。
#[cfg(any(windows, target_os = "macos"))]
fn select_graphics_backend() -> Result<(), AppError> {
    slint::BackendSelector::new()
        .require_opengl_with_version(DESKTOP_OPENGL_VERSION.0, DESKTOP_OPENGL_VERSION.1)
        .select()?;
    Ok(())
}

/// Linux（以及其它非桌面 GL 目标）不改变 Slint 的后端选择。
#[cfg(not(any(windows, target_os = "macos")))]
fn select_graphics_backend() -> Result<(), AppError> {
    Ok(())
}

/// 打开真实窗口并运行事件循环。
///
/// 尺寸、页面、搜索、起播、自截都由调试通道驱动（`debug_socket` 非空时可用），
/// 启动参数只决定要不要开这条通道。
pub fn run_window(
    local: Arc<Local>,
    runtime: Handle,
    debug_socket: Option<std::path::PathBuf>,
) -> Result<(), AppError> {
    // 必须在 `AppWindow::new()` 之前：Slint 的平台只能设置一次，窗口创建后再选就
    // 返回 `AlreadySet`。Linux 上这是空操作。
    select_graphics_backend()?;
    let ui = AppWindow::new()?;
    let app = Rc::new(App::new_with(ui));
    let status = local.status();
    // 离线优先：先用 SQLite 里的缓存建好首页，再启动后台刷新；状态由顶部横幅表达。
    let home = local.home(None)?;
    app.set_home(&home);
    app.set_banner(status.banner_data());

    // 图片下载器每次都按 `Local` 的即时状态取 provider：启动时没有令牌、之后
    // 应用内登录成功，或者刷新把状态从过期变成已连接，下一张图就能下载。
    let images = Arc::new(ImageService::new(
        Arc::clone(&local.image_cache),
        Arc::new(RoutingFetcher::from_local(Arc::clone(&local))),
    ));
    let channel = Arc::new(UiChannel::new(app.ui().as_weak()));
    {
        // 状态一变就投一条消息：横幅与 `state.status` 立刻跟上（`mark_expired`
        // 发生在后台任务里，不能等下一次启动或下一次刷新）。
        //
        // 注意：回调在 `Local::set_status` 里被调用，**禁止**在回调里再调
        // `set_status`：那会在 `set_status` 已经持过状态锁之后再次改状态并递归
        // 通知监听器（无限递归 / 卡死）。这里只投一条消息，不碰 `Local`。
        let status_channel = Arc::clone(&channel);
        local.set_status_listener(Arc::new(move |status: &Status| {
            status_channel.post(UiMessage::Status(status.clone()));
        }));
    }

    // 引擎与渲染回调：`MpvEngine` 只在 `RenderingSetup` 里创建（那时 GL 上下文 current），
    // 之后所有 GL 调用都发生在同一个线程的 notifier 里。
    // 真实窗口永远出声：`Host::new(true)`（`ao=null`）只留给测试装配。
    let host = Rc::new(RefCell::new(player::Host::new(false)));
    player::install_notifier(app.ui().window(), &host, app.ui().as_weak())?;

    let shell = Rc::new(Shell {
        app: Rc::clone(&app),
        local: Arc::clone(&local),
        runtime: runtime.clone(),
        images,
        channel,
        state: RefCell::new(UiState {
            status,
            home: home.clone(),
            library: None,
            detail: None,
            series: None,
            player: None,
            search: None,
        }),
        host,
        pending_shot: RefCell::new(None),
        player: RefCell::new(None),
        pending_player_actions: RefCell::new(VecDeque::new()),
        pending_subtitle_margin: RefCell::new(None),
        player_live: Rc::new(Cell::new(false)),
        catch_up_warned: Cell::new(false),
        timer: slint::Timer::default(),
        selected_source: RefCell::new(None),
        pending_source: RefCell::new(None),
        pending_resume: RefCell::new(None),
        pending_frame: RefCell::new(None),
        timings: RefCell::new(Timings::default()),
        search_started: RefCell::new(None),
        detail_started: RefCell::new(None),
        debug_refresh_pending: RefCell::new(false),
        refresh_in_flight: Cell::new(0),
        retrying: Cell::new(false),
        banner_notice: RefCell::new(None),
        play_requested: Cell::new(false),
        search_generation: Arc::new(AtomicU64::new(0)),
        search_debounce: RefCell::new(None),
        library_sort: RefCell::new(views::LibrarySort::default()),
        detail_generation: RefCell::new(0),
        fetch_warn: Arc::new(WarnThrottle::default()),
        playback_epoch: Arc::new(AtomicU64::new(0)),
        playback_return: RefCell::new(None),
        season_request: RefCell::new(None),
        slowfill_permits: Arc::new(tokio::sync::Semaphore::new(SLOWFILL_CONCURRENCY)),
        slowfill_pending: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        scrape_inflight: Arc::new(Mutex::new(HashSet::new())),
        settings_error: RefCell::new(None),
        settings_key_error: RefCell::new(None),
        settings_crash_export: RefCell::new(None),
        #[cfg(test)]
        refetch_provider: RefCell::new(None),
    });
    SHELL.with(|slot| {
        *slot.borrow_mut() = Some(Rc::clone(&shell));
    });

    install_callbacks(&shell);
    shell.prefetch_images(home.image_keys());
    // 启动时在后台刷一次：有令牌时状态是按
    // `Connected` 乐观启动的（见 `Local::open`），不验证的话「Expired + 有令牌」
    // 永远发现不了，要等到播放失败才看到一句模糊的错误。刷新只写缓存与状态，
    // 不切路由，也不改变播放页内容。
    shell.spawn_refresh(false);
    // TMDB 条款：缓存不得超过 180 天。`Local::open` 启动时已经清过一次，这里挂一个
    // 每天一次的后台任务（首 tick 立即跑，与启动那次幂等），连同图片文件一起删。
    {
        let local = Arc::clone(&local);
        runtime_for_scrape_purge(&runtime, local);
    }
    app.ui().window().on_close_requested(|| {
        if let Err(error) = slint::quit_event_loop() {
            tracing::debug!(event_loop_error = ?error, "退出事件循环失败");
        }
        slint::CloseRequestResponse::HideWindow
    });

    // 事件循环启动前可能已经有消息落进队列（刷新很快时）：先手动清一次，
    // 剩下的交给 `invoke_from_event_loop` 唤醒。
    channel_drain(&shell.channel);

    // 窗口必须显式 show 才会被后端映射、才会开始出渲染回调（`run_event_loop` 只跑循环）。
    app.ui().show()?;

    // 调试通道：socket 线程只负责收发，命令排队到 UI 线程执行（50ms 轮询）。
    let debug_timer = if let Some(path) = debug_socket {
        let (job_tx, job_rx) = std::sync::mpsc::channel::<crate::debug::Job>();
        match crate::debug::serve(path, job_tx) {
            Err(error) => {
                tracing::warn!(%error, "调试通道未启用（窗口与其余功能照常运行）");
                None
            }
            Ok(()) => {
                let job_rx = std::sync::Arc::new(std::sync::Mutex::new(job_rx));
                let weak = Rc::downgrade(&shell);
                // 需要"等一拍"的命令留在这里，下一拍继续（不阻塞 UI 线程）。
                let pending: std::rc::Rc<RefCell<VecDeque<DebugTask>>> =
                    std::rc::Rc::new(RefCell::new(VecDeque::new()));
                let timer = slint::Timer::default();
                timer.start(slint::TimerMode::Repeated, DEBUG_TICK, move || {
                    let Some(shell) = weak.upgrade() else {
                        return;
                    };
                    // 命令：逐条在 UI 线程执行，回信给调试线程。
                    let jobs: Vec<crate::debug::Job> = match job_rx.lock() {
                        Ok(receiver) => receiver.try_iter().collect(),
                        Err(poisoned) => poisoned.into_inner().try_iter().collect(),
                    };
                    {
                        let mut queue = pending.borrow_mut();
                        for (command, reply) in jobs {
                            queue.push_back(DebugTask {
                                settle: if command.needs_settle() { 2 } else { 0 },
                                wait_ms: command.wait_ms(),
                                command,
                                reply,
                            });
                        }
                    }
                    let mut queue = std::mem::take(&mut *pending.borrow_mut());
                    let mut later = VecDeque::new();
                    let tick_ms = DEBUG_TICK.as_millis() as u64;
                    while let Some(mut task) = queue.pop_front() {
                        if task.wait_ms > tick_ms {
                            task.wait_ms -= tick_ms;
                            later.push_back(task);
                        } else if task.settle > 0 {
                            // 让目标重新登记一遍，这一拍先不执行命令。
                            shell.app.refresh_targets();
                            task.settle -= 1;
                            later.push_back(task);
                        } else if let Some(reply) =
                            shell.debug_execute_replying(task.command, Some(task.reply.clone()))
                        {
                            // 异步命令返回 `None`：回包由事件循环后续节拍送出。
                            let _ = task.reply.send(reply);
                        }
                    }
                    *pending.borrow_mut() = later;
                    // 自截：回读到了 / 等帧超时改走离屏渲染，然后写盘。
                    if let Some((path, result)) = shell.take_pending_shot() {
                        match result {
                            Ok(frame) => match player::gl::write_png(&path, &frame) {
                                Ok(()) => tracing::info!(
                                    path = %path.display(),
                                    width = frame.width,
                                    height = frame.height,
                                    "调试自截已保存"
                                ),
                                Err(error) => tracing::warn!(%error, "调试自截写盘失败"),
                            },
                            Err(error) => tracing::warn!(%error, "调试自截失败"),
                        }
                    }
                    // `metrics` / `capture` 的取帧请求：回包是异步的（命令线程在等）。
                    shell.service_pending_frame();
                });
                Some(timer)
            }
        }
    } else {
        None
    };

    let result = slint::run_event_loop();
    drop(debug_timer);
    // 窗口关掉之前先把会话收尾（进度落盘），再摘掉 thread-local 的 Shell。
    if let Some(shell) = SHELL.with(|slot| slot.borrow().clone()) {
        // 窗口被直接关掉（不是 `quit` 命令）时同样要回掉还在等帧的请求。
        shell.fail_pending_frame_requests();
        shell.stop_playback();
        // 退出时取消仍在防抖窗口里的搜索，别把任务留给 runtime 收尾。
        shell.abort_search_debounce();
    }
    SHELL.with(|slot| {
        slot.borrow_mut().take();
    });
    result.map_err(AppError::from)?;
    Ok(())
}

impl Shell {
    /// 离屏渲染一张当前窗口（`take_snapshot()` 会完整跑一遍 `RenderingSetup` /
    /// `BeforeRendering` / `AfterRendering`，视频纹理也照常合成）。
    ///
    /// 不 present、不碰用户屏幕，也不需要合成器给帧回调：Slint 1.19 的 femtovg
    /// OpenGL 后端自己建一张离屏纹理渲一遍再读回（`i-slint-renderer-femtovg` 的
    /// `OpenGLBackend::take_snapshot_pixels`），锁屏 / 窗口被遮挡时这条路照样出图。
    ///
    /// 唯一做不到的是**渲染器没有图形上下文**：窗口隐藏后 Wayland 会销毁 surface，
    /// 渲染器被 suspend（canvas 为空），那时 Slint 只能回
    /// `take_snapshot is not supported by this FemtoVG backend`。窗口都隐藏了本来也没有
    /// 像素可读，所以提前给一句人话，不把后端原文丢给调用方。
    fn snapshot_frame(&self) -> Result<player::gl::Frame, String> {
        if !self.app.ui().window().is_visible() {
            return Err("窗口已隐藏（没有可回读的画面）".to_owned());
        }
        let buffer = self
            .app
            .ui()
            .window()
            .take_snapshot()
            .map_err(|error| format!("离屏渲染失败：{error}"))?;
        player::gl::Frame::from_pixel_buffer(&buffer)
    }

    /// 发起一次窗口自截：先清掉上一轮残留的回读结果，再请求回读 + 重绘。
    ///
    /// 同一时刻只挂一张（后到的覆盖先到的）；宽限期内没等到 `AfterRendering` 时，
    /// [`Self::take_pending_shot`] 会改走离屏渲染。
    fn request_shot(&self, path: std::path::PathBuf) {
        // 上一轮离屏渲染也可能顺手把回读装满过，别让这一轮直接拿到旧帧。
        let _ = self.host.borrow_mut().take_shot();
        *self.pending_shot.borrow_mut() = Some(PendingShot {
            path,
            wait: player::gl::ShotWait::start(),
        });
        self.host.borrow_mut().request_capture();
        self.app.ui().window().request_redraw();
    }

    /// 取挂起的自截结果：回读到了就返回，等帧超时则离屏渲染一张。
    ///
    /// `None` 表示还要继续等（宽限期未到、回读也还没回来）。
    ///
    /// 注意：`take_snapshot()` 会**重入渲染回调**（`BeforeRendering` 里 mpv 要画视频帧，
    /// 回调自己会 `try_borrow_mut` 那个 `host`），所以调它前必须先把 `host` 的借用放掉。
    fn take_pending_shot(&self) -> Option<(std::path::PathBuf, Result<player::gl::Frame, String>)> {
        let mut slot = self.pending_shot.borrow_mut();
        let pending = slot.as_mut()?;
        let result = self.take_frame(&mut pending.wait)?;
        let path = slot.take().map(|pending| pending.path)?;
        Some((path, result))
    }

    /// 取一帧窗口像素（回读 → 失败 / 等不到帧回调时改走离屏渲染）。
    ///
    /// `None` = 还要继续等（宽限期内、回读也还没回来）。`screenshot` / `metrics` /
    /// `capture` 三条命令共用它，保证"无合成器时出图"的行为一致。
    fn take_frame(
        &self,
        wait: &mut player::gl::ShotWait,
    ) -> Option<Result<player::gl::Frame, String>> {
        let readback = self.host.borrow_mut().take_shot();
        let result = match readback {
            Some((frame, None)) => Ok(frame),
            // 回读失败（后端不是 GL 等）：离屏渲染还能救一次。
            Some((_frame, Some(error))) => self
                .snapshot_frame()
                .map_err(|snapshot_error| format!("{error}；{snapshot_error}")),
            // 宽限期内没等到 `AfterRendering`：合成器没给帧回调（无显示器 / 锁屏），
            // 自己离屏渲染一帧；连离屏渲染都做不到（窗口已隐藏）就给一句明确的错误，
            // 别让命令线程一直等到超时。
            None if wait.snapshot_due(std::time::Instant::now()) => {
                tracing::debug!(
                    "{}ms 内没有 AfterRendering，改走 take_snapshot 离屏渲染",
                    player::gl::SHOT_FRAME_TIMEOUT.as_millis()
                );
                self.snapshot_frame()
                    .map_err(|error| player::gl::frame_timeout_error(Some(&error)))
            }
            None => return None,
        };
        // 离屏渲染那一帧如果顺手把回读也装满了，丢掉：下次请求不该拿到旧帧。
        let _ = self.host.borrow_mut().take_shot();
        Some(result)
    }

    /// 播放器的量化指标（调试通道 `metrics`）；没有活会话时 `None`。
    ///
    /// 借用中（同一拍里重入）返回 `None`：宁可让命令报"拿不到"也不 panic。
    fn player_metrics(&self) -> Option<serde_json::Value> {
        match self.player.try_borrow_mut() {
            Ok(mut slot) => slot
                .as_mut()
                .filter(|player| player.session_alive())
                .and_then(Player::metrics),
            Err(_) => None,
        }
    }

    /// 请求一次窗口回读（清掉上一轮的旧帧，再 `request_capture` + 重绘）。
    fn request_frame_readback(&self) {
        let _ = self.host.borrow_mut().take_shot();
        self.host.borrow_mut().request_capture();
        self.app.ui().window().request_redraw();
    }

    /// 挂一条取帧请求（`metrics` / `capture`）。
    ///
    /// 与自截共用同一个回读槽：同一时刻只允许一条，且 `screenshot` 在飞时直接拒绝，
    /// 免得两条命令互相偷帧（拿到别人的画面 / 谁都拿不到）。
    fn begin_frame_request(
        &self,
        kind: FrameKind,
        reply: std::sync::mpsc::Sender<serde_json::Value>,
    ) -> Result<(), String> {
        if self.pending_shot.borrow().is_some() {
            return Err("screenshot 正在取帧：等它回包后再试".to_owned());
        }
        let mut slot = self.pending_frame.borrow_mut();
        if slot.is_some() {
            return Err("另一条 metrics / capture 还在等帧：等它回包后再试".to_owned());
        }
        *slot = Some(FrameRequest {
            kind,
            reply,
            wait: player::gl::ShotWait::start(),
            requested: false,
            began: std::time::Instant::now(),
        });
        Ok(())
    }

    /// 退出前把还在等帧的请求立刻回掉。
    ///
    /// `capture` / `metrics` 的回包是异步的（命令线程在等），窗口一关就再也等不到
    /// 帧了：与其让它等到超时，不如立刻给一条明确的「界面已关闭」。
    fn fail_pending_frame_requests(&self) {
        let Some(request) = self.pending_frame.borrow_mut().take() else {
            return;
        };
        let _ = request.reply.send(serde_json::json!({
            "ok": false,
            "error": "界面已关闭",
        }));
    }

    /// 事件循环每一拍推进一次取帧请求（回包是异步的，命令线程在等）。
    fn service_pending_frame(&self) {
        if self.pending_shot.borrow().is_some() {
            // 让自截先拿这一帧；下一拍再继续。
            return;
        }
        let mut slot = self.pending_frame.borrow_mut();
        let Some(request) = slot.as_mut() else {
            return;
        };
        let mut reply: Option<serde_json::Value> = None;
        let mut want_readback = false;
        match &mut request.kind {
            FrameKind::Metrics => {
                if !request.requested {
                    request.requested = true;
                    request.wait = player::gl::ShotWait::start();
                    want_readback = true;
                } else if let Some(frame) = self.take_frame(&mut request.wait) {
                    reply = Some(match frame {
                        Ok(frame) => metrics_reply(self.player_metrics(), Some(&frame)),
                        Err(error) => serde_json::json!({
                            "ok": true,
                            "session": self.player_metrics().is_some(),
                            "metrics_error": error,
                            "frame": serde_json::Value::Null,
                            "note": "取不到窗口像素：指标仍然有效，只是没有画面亮度 / 方差",
                        }),
                    });
                }
            }
            FrameKind::Capture { policy, path } => {
                if let Some(metrics) = self.player_metrics() {
                    let age_ms = metrics
                        .get("first_frame_at_ms")
                        .and_then(|value| value.as_u64());
                    match age_ms {
                        // 还没出画：给 15s 宽限（WAN 4K HDR 首帧实测可到 4.7s）。
                        None if request.began.elapsed() > std::time::Duration::from_secs(15) => {
                            reply = Some(serde_json::json!({
                                "ok": false,
                                "error": "15s 内没有等到首帧：看 metrics.error / view.player.error",
                                "metrics": metrics,
                            }));
                        }
                        None => {}
                        Some(age) => {
                            let required_ms = (policy.seconds * 1000.0) as u64;
                            if !request.requested {
                                if age >= required_ms {
                                    request.requested = true;
                                    request.wait = player::gl::ShotWait::start();
                                    want_readback = true;
                                }
                            } else if let Some(frame) = self.take_frame(&mut request.wait) {
                                let path = path.clone();
                                reply = Some(match frame {
                                    Ok(frame) => finish_capture(policy, &metrics, &frame, path),
                                    Err(error) => serde_json::json!({
                                        "ok": false,
                                        "error": format!("回读窗口失败：{error}"),
                                        "metrics": metrics,
                                    }),
                                });
                            }
                        }
                    }
                } else {
                    reply = Some(serde_json::json!({
                        "ok": false,
                        "error": "播放会话已经结束：capture 只在播放中有效",
                    }));
                }
            }
        }
        if !want_readback && let Some(value) = reply {
            if let Some(request) = slot.take() {
                let _ = request.reply.send(value);
            }
        }
        drop(slot);
        if want_readback {
            self.request_frame_readback();
        }
    }

    /// 取直链结果回主线程的投递函数（`Send`：只塞队列 + 唤醒事件循环）。
    fn post_handle(self: &Rc<Self>) -> Post {
        let channel = Arc::clone(&self.channel);
        Arc::new(move |message| channel.post(UiMessage::Playback(message)))
    }

    /// 让播放器开始播一个条目；播放器不存在时新建（含 8ms 心跳）。
    fn play_item(
        self: &Rc<Self>,
        item_id: &str,
        source_id: Option<String>,
        resume: Option<std::time::Duration>,
        prefs: UserPreferences,
        post: &Post,
    ) {
        // 新播放会话：退出播放后还在后台跑的“回拉 → 写缓存”据此作废。
        self.playback_epoch.fetch_add(1, Ordering::SeqCst);
        // 起播也要走重入安全的入口：`Player::new` / `begin` 会读本地库、起 tokio 任务，
        // 重入时（见 [`Shell::with_player`] 的注释）不能把动作丢掉，只能延后。
        let weak = Rc::downgrade(self);
        let post = Arc::clone(post);
        let item_id = item_id.to_owned();
        self.run_player_action(Box::new(move |slot: &mut Option<Player>| {
            let Some(shell) = weak.upgrade() else {
                return;
            };
            if slot.is_none() {
                *slot = Some(Player::new(
                    Rc::clone(&shell.app),
                    Arc::clone(&shell.local),
                    shell.runtime.clone(),
                    Rc::clone(&shell.host),
                ));
            }
            if let Some(player) = slot.as_mut() {
                // 调试通道 `play` 能给一个明确位置：映射成 `At`（仍由 `begin_from`
                // 过“离片尾太近就从头”的阈值），否则走 `begin` 的自动规则。
                match resume {
                    Some(resume) => player.begin_from(
                        &item_id,
                        source_id,
                        Some(prefs),
                        StartResume::At(resume),
                        &post,
                    ),
                    None => player.begin(&item_id, source_id, Some(prefs), &post),
                }
            }
        }));
        // 播放页进场：之后 mpv 才允许往窗口 back buffer 上画。
        self.host.borrow_mut().set_player_active(true);
        self.after_player_borrow();
        self.start_timer();
    }

    /// 启动 8ms 心跳。
    fn start_timer(self: &Rc<Self>) {
        if self.timer.running() {
            return;
        }
        let weak = Rc::downgrade(self);
        self.timer.start(
            slint::TimerMode::Repeated,
            player::TICK_INTERVAL,
            move || {
                if let Some(shell) = weak.upgrade() {
                    shell.tick_playback();
                }
            },
        );
    }

    /// 心跳：泵事件、推进会话、按需重绘。
    fn tick_playback(&self) {
        if let Ok(mut slot) = self.player.try_borrow_mut() {
            if let Some(player) = slot.as_mut() {
                player.tick();
            }
        }
        self.after_player_borrow();
    }

    /// 在播放器上执行一个界面动作（播放器不存在时忽略）。
    ///
    /// 重入安全：动作执行期间 `self.player` 被借用，如果这个调用栈里又回到这里
    /// （见 [`Shell::run_player_action`]），动作会排队而不是二次借用。
    fn with_player(&self, action: impl FnOnce(&mut Player) + 'static) {
        self.run_player_action(Box::new(move |slot: &mut Option<Player>| {
            if let Some(player) = slot.as_mut() {
                action(player);
            }
        }));
        self.after_player_borrow();
    }

    /// 跑一个播放器动作；`self.player` 正被**同一个线程**的调用栈借用时排队延后。
    ///
    /// 为什么必须这样：`Player::tick` 里的 `take_snapshot()` 会在**同一个调用栈**上
    /// 同步跑完一整轮 Slint 布局求值。布局一变（全屏切换 / 窗口 resize 后控制块
    /// 贴底位置变了），`player_shell.slint` 的 `changed height` / `changed
    /// subtitle-safe-inset` 就同步回调 `player-subtitle-reflow` → `nova-ui` 的
    /// `player_push_subtitle_margin` → 本层的字幕安全区回调
    /// （[`Shell::set_player_subtitle_margin`]，last-write-wins）。
    /// 而这一拍的 `tick_playback` 正持着 `self.player` 的可变借用——直接
    /// `borrow_mut()` 就是 `RefCell already borrowed` 崩溃（体检 R9-C1：全屏切换后
    /// 窗口尺寸变化 + 合成器停帧，每拍都 `take_snapshot`，1–2 秒内必炸）。
    ///
    /// 动作**不能丢**（丢了就是「按了没反应」），所以排进队列，借用放掉后按顺序补跑。
    /// 返回 `true` 表示当场执行了。
    fn run_player_action(&self, action: PlayerAction) -> bool {
        let Ok(mut slot) = self.player.try_borrow_mut() else {
            tracing::debug!("播放器正被同一拍借用（重入），界面动作延后执行");
            self.pending_player_actions.borrow_mut().push_back(action);
            return false;
        };
        action(&mut slot);
        self.note_player_live(&slot);
        true
    }

    /// 按槽里的实际情况刷新「活会话」标志（见 [`Shell::player_live`]）。
    ///
    /// 每次动作真的改完槽都要调一次：起播把它置 `true`，退出播放页 / 收尾置
    /// `false`（槽里可能还留着播放器对象，但会话已经是 `Idle`）。
    fn note_player_live(&self, slot: &Option<Player>) {
        self.player_live
            .set(slot.as_ref().is_some_and(Player::session_alive));
    }

    /// 提交排队的视图，再补跑被重入挡下的动作。
    ///
    /// 每个「放下 `self.player` 借用」的地方都要调一次：视图提交（`App::set_player`）
    /// 与补跑的动作都可能再触发 nova-ui 的播放页回调，所以顺序是
    /// 先提交视图、再补动作、每跑完一个再来一轮。
    ///
    /// 一次最多补跑 [`MAX_CATCH_UP_ACTIONS`] 个：动作可能在执行时又入队（或触发
    /// reflow 再入队），没有上限时同一次 drain 会自激循环、卡死主线程。
    /// 到上限打 warn（**节流**：同一次连续超限只打一条，排空后再打一条恢复日志），
    /// 剩下的留给下一拍心跳。
    fn after_player_borrow(&self) {
        self.apply_pending_view();
        for _ in 0..MAX_CATCH_UP_ACTIONS {
            // 借用还被别人持着：这一拍到此为止，下一拍（心跳）接着补跑。
            let Ok(mut slot) = self.player.try_borrow_mut() else {
                return;
            };
            // 字幕安全区只要最新值：先于 FIFO 补跑，且槽里最多一个。
            if let Some(margin) = self.pending_subtitle_margin.borrow_mut().take() {
                if let Some(player) = slot.as_mut() {
                    player.set_subtitle_margin(margin);
                }
            } else {
                let next = self.pending_player_actions.borrow_mut().pop_front();
                let Some(action) = next else {
                    self.note_player_live(&slot);
                    drop(slot);
                    // 队列已经排空：超限状态恢复，下一次再超限要重新打 warn。
                    self.note_catch_up_recovered();
                    return;
                };
                action(&mut slot);
            }
            self.note_player_live(&slot);
            drop(slot);
            self.apply_pending_view();
        }
        let remaining = self.pending_player_actions.borrow().len();
        if remaining > 0 || self.pending_subtitle_margin.borrow().is_some() {
            // 节流：同一次连续超限只打一条（心跳每 8ms 一拍，不节流会把日志刷满）。
            if !self.catch_up_warned.get() {
                self.catch_up_warned.set(true);
                tracing::warn!(
                    remaining,
                    limit = MAX_CATCH_UP_ACTIONS,
                    "一次补跑达到上限，剩余播放器动作留到下一拍"
                );
            }
        } else {
            self.note_catch_up_recovered();
        }
    }

    /// 补跑排队排空后重新武装超限告警，并留下一条恢复日志（只打一次）。
    fn note_catch_up_recovered(&self) {
        if self.catch_up_warned.get() {
            self.catch_up_warned.set(false);
            tracing::info!("播放器动作补跑已恢复正常（不再超限）");
        }
    }

    /// 字幕安全区（`player-subtitle-margin`）：只保留**最新值**的合并语义。
    ///
    /// 与 FIFO 的 [`Shell::with_player`] 不同：全屏切换时 `apply_pending_view()` 会
    /// 同步触发 reflow，新的 margin 在那里内联生效；先前因重入排队的旧 margin 是
    /// 过期值，补跑会把新值盖回去（字幕停在错误高度）。所以这里用单槽
    /// last-write-wins：借用中只覆盖槽里的最新值，内联成功就清掉旧值。
    fn set_player_subtitle_margin(&self, margin: i64) {
        let Ok(mut slot) = self.player.try_borrow_mut() else {
            *self.pending_subtitle_margin.borrow_mut() = Some(margin);
            return;
        };
        if let Some(player) = slot.as_mut() {
            player.set_subtitle_margin(margin);
        }
        // 新值已经内联生效：槽里更早的值作废。
        *self.pending_subtitle_margin.borrow_mut() = None;
        drop(slot);
        self.after_player_borrow();
    }

    /// 播放是不是还有**活会话**（起播后到收尾前）。
    ///
    /// 借用中不能借用 `player`：按 [`Shell::player_live`] 判断，而不是无条件
    /// `true`——槽里从来没有播放器（还没起播）、或者会话已经收尾（`Esc` 退出后
    /// 槽里仍留着播放器对象复用引擎）时都要如实返回 `false`。
    fn has_player(&self) -> bool {
        match self.player.try_borrow() {
            Ok(slot) => slot.as_ref().is_some_and(Player::session_alive),
            Err(_) => self.player_live.get(),
        }
    }

    /// 调试通道用：读播放器的即时视图（若有**活**播放会话）。
    ///
    /// 借用中（同一拍里重入）退回界面镜像，但只有**确实有活会话**时才这样做：
    /// 会话已经收尾（典例：`Esc` 退出后播放器对象还在槽里）就返回 `None`，
    /// 不能凭镜像报出一个已经结束的会话。
    fn live_player_view(&self) -> Option<nova_ui::PlayerView> {
        match self.player.try_borrow_mut() {
            Ok(mut slot) => slot
                .as_mut()
                .filter(|player| player.session_alive())
                .map(Player::live_view),
            Err(_) if !self.player_live.get() => None,
            // 借用中（同一拍里重入）：退回界面镜像，宁可少一拍新数据也不 panic。
            Err(_) => {
                tracing::debug!("播放器正被借用，view.player 退回界面镜像");
                Some(self.app.player_view())
            }
        }
    }

    /// 把播放器排队的视图提交给界面。
    ///
    /// 必须在**放下** `player` 借用之后调用：`App::set_player` 会同步回调 nova-ui 的
    /// 播放页处理器（字幕安全区），那里会再次借用播放器。
    fn apply_pending_view(&self) {
        let view = match self.player.try_borrow_mut() {
            Ok(mut slot) => slot.as_mut().and_then(Player::take_pending_view),
            // 借用中：视图还在 `pending_view` 里，下一次 `after_player_borrow` 会提交。
            Err(_) => None,
        };
        if let Some(view) = view {
            self.app.set_player(&view);
        }
    }

    /// `Esc` 退出播放页（`nova-ui` 已先提交进度并补发，然后才回到详情页）。
    ///
    /// 播放器**对象**留在槽里：它带着引擎级状态（音量 / 静音属于用户偏好，本次运行内
    /// 跨会话保留），下次起播直接复用（见 `docs/ui-architecture.md`）。但会话已经收尾
    /// （`Player::exit` → `Session::reset` → `Idle`），所以
    /// [`Shell::player_live`] 会被刷成 `false`：`has_player()` / `live_player_view()`
    /// 不再把 `session 已收尾` 的播放器当成一个正在播的会话（复审 🟡1）。
    fn exit_player(&self, position: std::time::Duration) {
        // 正在播的条目（栈顶 `Player{item}`）：`Exit` 送达后回拉的是它。
        let played = match self.app.current_route() {
            Some(Route::Player { item_id }) | Some(Route::Detail { item_id }) => Some(item_id),
            _ => None,
        };
        self.timer.stop();
        // 播放页退场：停止往窗口画 mpv，否则回到首页会是最后一帧视频。
        self.host.borrow_mut().set_player_active(false);
        // 先用本地缓存重建一次：界面不等上报，照常退出。
        self.finish_playback_refresh();

        #[cfg(test)]
        let injected = self.refetch_provider.borrow().clone();
        #[cfg(not(test))]
        let injected: Option<Arc<dyn MediaProvider>> = None;
        // provider 可以在界面线程先选好；没有时后台任务仍然要处理 `Exit` 的结果
        // （401 要标过期），只是不回拉。
        let provider =
            injected.or_else(|| online_provider(&self.local.status(), self.local.provider_dyn()));
        let epoch = self.playback_epoch.load(Ordering::SeqCst);
        let epoch_shared = Arc::clone(&self.playback_epoch);
        let local = Arc::clone(&self.local);
        let channel = Arc::clone(&self.channel);
        let runtime = self.runtime.clone();
        let warn_throttle = Arc::clone(&self.fetch_warn);
        // 只**提交** `Exit`：完成信号与后续回拉都在闭包里交给后台任务。动作被重入
        // 延后时也一样——接收者不经过外部 `Cell`，不会被误判成“没有上报通道”。
        self.with_player(move |player| {
            let exit = player.exit(position);
            match played {
                Some(played) => spawn_resume_followup(
                    runtime,
                    ResumeFollowup {
                        played,
                        exit,
                        provider,
                        local,
                        channel,
                        epoch,
                        epoch_shared,
                        warn: warn_throttle,
                    },
                ),
                None => tracing::info!("退出播放时没有当前条目，跳过服务端回拉"),
            }
        });
    }

    /// 退出播放后的收尾（主线程）：按当前路由从缓存重建首页 / 详情。
    ///
    /// 回拉的观看状态已写进缓存（或离线时保持原样），这里只读缓存。
    fn apply_playback_settled(&self) {
        self.apply_playback_settled_with(false);
    }

    /// `returning = true`：退出播放后的**第一次**重建，按进入播放时记下的现场恢复
    /// 选中季与焦点（QA R-S4-1/R-S4-2）。后台回拉的第二次重建不再抢焦点 / 季。
    fn apply_playback_settled_with(&self, returning: bool) {
        // 详情：当前在详情页，或还在播放页（`go_back` 还没跑）时重建下面那一层。
        let detail_id = match self.app.current_route() {
            Some(Route::Detail { item_id }) => Some(item_id),
            Some(Route::Player { .. }) => below_detail_id(&self.app),
            _ => None,
        };
        if let Some(item_id) = detail_id {
            let stored = if returning {
                self.playback_return
                    .borrow()
                    .clone()
                    .filter(|saved| saved.detail_id == item_id)
            } else {
                None
            };
            // 多季剧集：退出播放保留进入时的选中季；后台重建跟随**当前**状态
            // （用户可能已经切过季）。
            let selected = match stored.as_ref() {
                Some(saved) => saved.season.clone(),
                None => {
                    let state = self.state.borrow();
                    state
                        .detail
                        .as_ref()
                        .filter(|detail| detail.item_id == item_id)
                        .and_then(|_| state.series.as_ref())
                        .and_then(|series| series.selected.clone())
                }
            };
            self.show_cached_detail(&item_id, selected.as_deref());
            if returning {
                // 现场丢失（None）也要走兜底：只要回到的是详情页，就绝不能停在
                // hero「播放」上（Enter 会误播 play_target）。
                self.restore_detail_focus(&item_id, stored.as_ref().map(|saved| saved.focus));
            }
        }
        // 首页：hero 的「继续观看 / 下一集」也要跟着刷新（栈是 `[Home, Player]`）。
        let returning_home = matches!(self.app.current_route(), Some(Route::Home) | None)
            || (matches!(self.app.current_route(), Some(Route::Player { .. }))
                && below_is_home(&self.app));
        if returning_home {
            self.rebuild_home_from_cache();
        }
    }

    /// 把详情页焦点恢复到进入播放时的那一行。
    ///
    /// 行号只在同一份剧集详情里有效；任何原因对不上时**不能**停在 hero「播放」上
    /// （那里按 Enter 会误播下一集）——多季回到季选择器，否则回到第一集行；
    /// 「我的列表」与「播放」在剧集页共用第 0 行，无法单独选中，所以不作为回退。
    fn restore_detail_focus(&self, item_id: &str, stored: Option<usize>) {
        let detail = {
            let state = self.state.borrow();
            state
                .detail
                .as_ref()
                .filter(|detail| detail.item_id == item_id)
                .cloned()
        };
        let Some(detail) = detail else {
            return;
        };
        let rows = nova_ui::pages::detail::focus_rows(&detail);
        let focus = match stored {
            Some(index) if index < rows.len() => index,
            _ if detail.seasons.len() > 1 => 1,
            _ if !detail.episodes.is_empty() => nova_ui::pages::detail::episode_base(&detail),
            _ => {
                // 只剩单部电影 / 单集详情：第 0 行就是「播放」，也是唯一一行；
                // 剧集（有季 / 集）在上面两条已经兜住了，不会走到这里。
                debug_assert!(detail.seasons.is_empty() && detail.episodes.is_empty());
                0
            }
        };
        self.app.ui().set_detail_focus(focus as i32);
    }

    /// 没有回拉时也要做一次收尾：作废旧详情结果并按缓存重建当前页。
    fn finish_playback_refresh(&self) {
        let _ = self.next_detail_generation();
        self.apply_playback_settled_with(true);
        // 现场只用一次：之后的回拉重建跟随当前状态，不再恢复旧季 / 旧焦点。
        self.playback_return.borrow_mut().take();
    }

    /// 从本地缓存重建首页（hero / 继续观看 / 最近添加），不联网。
    fn rebuild_home_from_cache(&self) {
        match self.local.home(None) {
            Ok(home) => {
                self.app.set_home(&home);
                self.prefetch_images(home.image_keys());
                self.state.borrow_mut().home = home;
            }
            Err(error) => tracing::warn!(%error, "退出播放后重建首页失败"),
        }
    }

    /// 退出播放页 / 关窗时的收尾。
    ///
    /// 约定：**外层持有 `self.player` 借用的调用方必须调用 [`Shell::after_player_borrow`]**。
    /// 这里只把收尾排进 [`Shell::run_player_action`]（借用中会延后），动作真正执行完
    /// 后的视图提交与补跑都由 `after_player_borrow` 负责；漏调就是“退出后动作不生效”。
    fn stop_playback(&self) {
        self.timer.stop();
        // 先丢掉残留的排队动作与字幕值，**再**排 stop：队列是先清后排的，所以 stop
        // 自己是队列里第一条（旧动作不会跑到 stop 前面去），而 stop 之后也不会有
        // 上一会话的 Play/Pause/Seek 或 margin 落到下一个会话里（复审 💡3）。
        // 注意不能反过来：先排 stop 再清队列，stop 自己在借用中也会进队列，会连它一起清掉。
        self.pending_player_actions.borrow_mut().clear();
        *self.pending_subtitle_margin.borrow_mut() = None;
        // 先把播放器从槽里拿走再收尾：`shutdown()` 会阻塞等进度补发落盘，
        // 这段不能占着 `self.player` 的借用（收尾期间播放页回调还要用它）。
        self.run_player_action(Box::new(move |slot: &mut Option<Player>| {
            if let Some(mut player) = slot.take() {
                player.shutdown();
            }
        }));
        self.after_player_borrow();
    }

    /// 把播放链路的异步结果交给播放器。
    fn apply_playback(&self, message: Message) {
        match message {
            Message::OpenReady {
                generation,
                request,
            } => {
                self.run_player_action(Box::new(move |slot: &mut Option<Player>| {
                    if let Some(player) = slot.as_mut() {
                        player.on_open_ready(generation, request);
                    }
                }));
                self.after_player_borrow();
            }
            Message::SubtitleFilePicked {
                generation,
                outcome,
            } => {
                // 回执本身也可能晚到（用户开着对话框换了片 / 退出播放页）：
                // 会话门在 `Player::on_subtitle_file_picked` 里，这里只管交给它。
                self.run_player_action(Box::new(move |slot: &mut Option<Player>| {
                    if let Some(player) = slot.as_mut() {
                        player.on_subtitle_file_picked(generation, outcome);
                    }
                }));
                self.after_player_borrow();
            }
            Message::SubtitleReady {
                generation,
                seq,
                stream_index,
                result,
            } => {
                self.run_player_action(Box::new(move |slot: &mut Option<Player>| {
                    if let Some(player) = slot.as_mut() {
                        player.on_server_subtitle_ready(generation, seq, stream_index, result);
                    }
                }));
                self.after_player_borrow();
            }
        }
    }

    /// 调试通道的命令执行入口（同步命令；异步命令返回"需要回包通道"的说明）。
    ///
    /// 测试与内部调用用它；真正的调试通道走 [`Self::debug_execute_replying`]，
    /// `metrics` / `capture` / `refresh` / `info remote` 会把回包交给事件循环稍后送出。
    #[cfg(test)]
    pub(crate) fn debug_execute(
        self: &Rc<Self>,
        command: crate::debug::Command,
    ) -> serde_json::Value {
        match self.debug_execute_replying(command, None) {
            Some(value) => value,
            None => serde_json::json!({
                "ok": false,
                "error": "这条命令需要异步回包（只在调试通道里可用）",
            }),
        }
    }

    /// 调试通道的命令执行入口（带回包通道）。
    ///
    /// `reply` 是 `Some` 时，异步命令（取帧 / 刷新 / 远端 info）**不返回结果**，
    /// 而是在事件循环的后续节拍里把回包送进这个通道。
    pub(crate) fn debug_execute_replying(
        self: &Rc<Self>,
        command: crate::debug::Command,
        reply: Option<std::sync::mpsc::Sender<serde_json::Value>>,
    ) -> Option<serde_json::Value> {
        use crate::debug::Command as Cmd;
        match command {
            Cmd::Play {
                item,
                source,
                resume,
            } => Some(self.debug_play(&item, source, resume)),
            Cmd::Metrics => {
                if let Some(reply) = reply {
                    return match self.begin_frame_request(FrameKind::Metrics, reply) {
                        Ok(()) => None,
                        // 取帧请求排不进去（另一条在飞）：仍然把指标给出来，只是没有画面统计。
                        Err(error) => Some(serde_json::json!({
                            "ok": true,
                            "metrics_error": error,
                            "metrics": self.player_metrics(),
                            "frame": serde_json::Value::Null,
                        })),
                    };
                }
                Some(metrics_reply(self.player_metrics(), None))
            }
            Cmd::Capture {
                seconds,
                path,
                max_first_frame,
            } => self.debug_capture(seconds, path, max_first_frame, reply),
            Cmd::Servers => Some(debug_reply(crate::debug_data::servers(&self.local))),
            Cmd::Server { id } => Some(self.debug_switch_server(&id)),
            Cmd::Libraries => Some(debug_reply(crate::debug_data::libraries(&self.local))),
            Cmd::Items {
                parent,
                limit,
                search,
            } => Some(debug_reply(crate::debug_data::items(
                &self.local,
                &self.images,
                &parent,
                limit,
                search.as_deref(),
            ))),
            Cmd::Info { item, remote } => self.debug_info(item, remote, reply),
            Cmd::Refresh { scope, force } => match reply {
                Some(reply) => {
                    self.spawn_debug_refresh(scope, force, reply);
                    None
                }
                None => Some(serde_json::json!({
                    "ok": false,
                    "error": "refresh 需要异步回包（只在调试通道里可用）",
                })),
            },
            Cmd::Offline { enable } => Some(self.debug_offline(enable)),
            Cmd::Log { level, target } => {
                Some(match crate::logging::reload(&level, target.as_deref()) {
                    Ok(spec) => serde_json::json!({ "ok": true, "filter": spec }),
                    Err(error) => serde_json::json!({ "ok": false, "error": error }),
                })
            }
            Cmd::Timings => Some(self.debug_timings()),
            other => Some(self.debug_execute_sync(other)),
        }
    }

    /// 直接起播（`{"cmd":"play"}`）：先按界面规则解析起播条目，再走同一条起播路径。
    fn debug_play(
        self: &Rc<Self>,
        item: &str,
        source: Option<String>,
        resume: Option<std::time::Duration>,
    ) -> serde_json::Value {
        let (target, note) = match crate::debug_data::resolve_play_target(&self.local, item) {
            Ok(resolved) => resolved,
            Err(error) => return serde_json::json!({ "ok": false, "error": error }),
        };
        // `App::play` 会按**当前路由**纠正起播条目（详情页上的播放按钮语义）。当前详情页
        // 是另一条时先切过去，否则尽量播到别的条目上——这正是旧 `--play` 踩过的坑。
        if let Some(Route::Detail { item_id }) = self.app.current_route()
            && item_id != target
        {
            self.app.open_detail(&target);
        }
        *self.pending_source.borrow_mut() = source.clone();
        *self.pending_resume.borrow_mut() = resume;
        // 生产路径：`App::play` 同步回调 `Shell::play`（会起播）。测试装配没有注册
        // `on_play` 回调，`App::play` 只压路由——这时补走同一条起播入口。
        self.play_requested.set(false);
        self.app.play(&target);
        if !self.play_requested.get() {
            self.play(&target);
        }
        let started = self.has_player();
        serde_json::json!({
            "ok": started,
            "requested": item,
            "item": target,
            "source": source,
            "resume_ms": resume.map(|value| value.as_millis() as u64),
            "note": note,
            "error": (!started).then_some("起播没有开始：看 view.player.error / 日志"),
        })
    }

    /// `{"cmd":"capture"}`：校验会话后挂一条取帧请求（回包在取到帧之后）。
    fn debug_capture(
        &self,
        seconds: f64,
        path: Option<std::path::PathBuf>,
        max_first_frame: Option<f64>,
        reply: Option<std::sync::mpsc::Sender<serde_json::Value>>,
    ) -> Option<serde_json::Value> {
        let Some(reply) = reply else {
            return Some(serde_json::json!({
                "ok": false,
                "error": "capture 需要异步回包（只在调试通道里可用）",
            }));
        };
        if !self.has_player() {
            return Some(serde_json::json!({
                "ok": false,
                "error": "没有播放会话：先 play 一条（或 open + key Enter）",
            }));
        }
        let mut policy = player::capture::Policy::new(seconds);
        if let Some(budget) = max_first_frame {
            policy.max_first_frame = std::time::Duration::from_secs_f64(budget);
        }
        match self.begin_frame_request(FrameKind::Capture { policy, path }, reply) {
            // 成功排进队列：**不立刻回包**，真正结果（指标 + 判定）在取到帧之后送出。
            Ok(()) => None,
            Err(error) => Some(serde_json::json!({ "ok": false, "error": error })),
        }
    }

    /// `{"cmd":"info"}`：本地缓存，或向服务端只读一次。
    fn debug_info(
        &self,
        item: String,
        remote: bool,
        reply: Option<std::sync::mpsc::Sender<serde_json::Value>>,
    ) -> Option<serde_json::Value> {
        if !remote {
            return Some(debug_reply(crate::debug_data::info(
                &self.local,
                &self.images,
                &item,
                "cache",
            )));
        }
        let Some(reply) = reply else {
            return Some(serde_json::json!({
                "ok": false,
                "error": "info remote:true 需要异步回包（只在调试通道里可用）",
            }));
        };
        let Some(provider) = online_provider(&self.local.status(), self.local.provider_dyn())
        else {
            let _ = reply.send(serde_json::json!({
                "ok": false,
                "error": "当前离线：info remote:true 需要已连接的会话",
            }));
            return None;
        };
        let local = Arc::clone(&self.local);
        let images = Arc::clone(&self.images);
        let channel = Arc::clone(&self.channel);
        self.runtime.spawn(async move {
            // 只读：不写缓存、不上报进度。
            let result = crate::debug_data::fetch_remote(provider.as_ref(), &item)
                .await
                .and_then(|(media, sources)| {
                    crate::debug_data::info_remote(&local, &images, &media, &sources)
                });
            let value = match result {
                Ok(value) => value,
                Err(error) => serde_json::json!({ "ok": false, "error": error }),
            };
            channel.post(UiMessage::DebugReply(Box::new(value), reply));
        });
        None
    }

    /// `{"cmd":"server","id":...}`：运行时切换服务器。
    ///
    /// 切换前先收掉正在播的会话（它属于旧服务器，进度得先交给旧服务器），再按新
    /// `Local` 重建首页并触发一次刷新——与"应用内登录成功"走同一条路径。
    fn debug_switch_server(self: &Rc<Self>, id: &str) -> serde_json::Value {
        if self.has_player() {
            self.stop_playback();
            self.app.show_home();
        }
        match self.local.switch_server(&ServerId::new(id.to_owned())) {
            Ok(()) => {
                // 缓存与「哪台服务器」绑定：换了会话就先丢掉，再重建首页。
                self.local.forget_home_caches();
                // 还在飞的详情 / 选集结果属于旧服务器：推进详情代次让它们作废
                // （`apply_detail` / `apply_series` 落地时比对）。
                let _ = self.next_detail_generation();
                let status = self.local.status();
                match self.local.home(None) {
                    Ok(home) => {
                        self.app.set_home(&home);
                        {
                            let mut state = self.state.borrow_mut();
                            state.home = home.clone();
                            state.library = None;
                            state.detail = None;
                            state.series = None;
                            state.search = None;
                        }
                        self.prefetch_images(home.image_keys());
                    }
                    Err(error) => tracing::warn!(%error, "切换服务器后重建首页失败"),
                }
                self.apply_status(status.clone());
                self.spawn_refresh(false);
                serde_json::json!({
                    "ok": true,
                    "server": id,
                    "status": status.headline(),
                    "connected": status.is_connected(),
                })
            }
            Err(error) => serde_json::json!({ "ok": false, "error": error.to_string() }),
        }
    }

    /// `{"cmd":"offline","enable":...}`：只在内存里开关"不联网"（release 不开放）。
    fn debug_offline(&self, enable: bool) -> serde_json::Value {
        #[cfg(debug_assertions)]
        {
            let changed = self.local.set_offline(enable);
            let status = self.local.status();
            if changed {
                self.apply_status(status.clone());
            }
            serde_json::json!({
                "ok": true,
                "offline": self.local.offline(),
                "changed": changed,
                "status": status.headline(),
            })
        }
        #[cfg(not(debug_assertions))]
        {
            let _ = enable;
            serde_json::json!({ "ok": false, "error": "release 不支持（offline 会伪造连接状态）" })
        }
    }

    /// `{"cmd":"timings"}`：最近一次切库 / 开详情 / 搜索 / 刷新的耗时。
    fn debug_timings(&self) -> serde_json::Value {
        let timings = *self.timings.borrow();
        serde_json::json!({
            "ok": true,
            "library_switch_ms": timings.library_switch_ms,
            "detail_cache_ms": timings.detail_cache_ms,
            "detail_network_ms": timings.detail_network_ms,
            "search_ms": timings.search_ms,
            "refresh_ms": timings.refresh_ms,
            "note": "各自是**最近一次**的耗时；null = 还没发生过",
        })
    }

    /// 同步命令的实现（`debug_execute_replying` 的非异步分支）。
    fn debug_execute_sync(&self, command: crate::debug::Command) -> serde_json::Value {
        let shell = self;
        use crate::debug::Command as Cmd;
        match command {
            Cmd::View => debug_view_json(shell),
            Cmd::Route { value, item } => match value.as_str() {
                "home" => {
                    shell.activate_tab(crate::local::HOME_TAB_ID);
                    serde_json::json!({ "ok": true, "route": "home" })
                }
                "library" => {
                    let tab = shell
                        .state
                        .borrow()
                        .home
                        .library_tabs
                        .iter()
                        .find(|tab| tab.id != crate::local::HOME_TAB_ID)
                        .map(|tab| tab.id.clone());
                    match tab {
                        Some(id) => {
                            shell.activate_tab(&id);
                            serde_json::json!({ "ok": true, "route": "library", "library": id })
                        }
                        None => serde_json::json!({ "ok": false, "error": "没有可用的媒体库标签" }),
                    }
                }
                "search" => {
                    // 搜索页：打开并聚焦页内搜索框（调试通道要能逐页扫描）。
                    shell.show_search(nova_ui::SearchView::new(""), true);
                    serde_json::json!({ "ok": true, "route": "search" })
                }
                "detail" | "player" => match item {
                    Some(item) if value == "detail" => {
                        // 走界面的导航入口：它会 push 路由并回调 `open_detail` 加载数据。
                        // 只调 `open_detail` 只准备数据、不切页（实测截图仍停在首页）。
                        shell.app.open_detail(&item);
                        serde_json::json!({ "ok": true, "route": "detail", "item": item })
                    }
                    Some(_) => serde_json::json!({
                        "ok": false,
                        "error": "player 路由请用 `open` 打开条目后按 Enter 起播（需要整套播放会话）",
                    }),
                    None => serde_json::json!({ "ok": false, "error": "detail 路由需要 item" }),
                },
                other => serde_json::json!({ "ok": false, "error": format!("未知路由 `{other}`") }),
            },
            Cmd::Open { item } => {
                shell.app.open_detail(&item);
                serde_json::json!({ "ok": true, "item": item })
            }
            Cmd::Scrape { enable } => debug_scrape(shell, enable),
            Cmd::Tab { library } => {
                shell.activate_tab(&library);
                serde_json::json!({ "ok": true, "library": library })
            }
            Cmd::Search { term, page } => {
                if page {
                    // 进搜索页并把查询词填好（本地缓存立即出结果 + 打一次服务端）。
                    shell.app.ui().set_search_text(term.as_str().into());
                    shell.begin_search(&term, false);
                    serde_json::json!({ "ok": true, "term": term, "route": "search" })
                } else {
                    // 兼容旧行为：只用本地缓存过滤首页。
                    shell.apply_search(&term);
                    serde_json::json!({ "ok": true, "term": term, "route": "home" })
                }
            }
            Cmd::Resize { width, height } => {
                // 等价于用户拖窗口边框：窗口系统会下发 configure，Slint 更新
                // `Window.width/height`，`changed width` 再把 vw 写回 Theme 触发重排。
                shell
                    .app
                    .ui()
                    .window()
                    .set_size(slint::LogicalSize::new(width as f32, height as f32));
                serde_json::json!({
                    "ok": true,
                    "width": width,
                    "height": height,
                    "viewport_width": shell.app.ui().window().size().width,
                })
            }
            Cmd::Screenshot { path } => {
                shell.request_shot(path.clone());
                serde_json::json!({ "ok": true, "queued": true, "path": path.display().to_string() })
            }
            Cmd::Targets => {
                let targets = shell.app.targets();
                serde_json::json!({
                    "ok": true,
                    "page": page_name(shell.app.page()),
                    "count": targets.len(),
                    "targets": targets.iter().map(target_json).collect::<Vec<_>>(),
                })
            }
            Cmd::Click { target, x, y } => match shell.resolve_point(target.as_deref(), x, y) {
                Ok((x, y, resolved)) => match shell.pointer_at(x, y, true) {
                    Ok(()) => serde_json::json!({
                        "ok": true,
                        "target": resolved.as_ref().map(|target| target.id.clone()),
                        "kind": resolved.as_ref().map(|target| target.kind.clone()),
                        "label": resolved.as_ref().map(|target| target.label.clone()),
                        "x": x,
                        "y": y,
                        "page": page_name(shell.app.page()),
                    }),
                    Err(error) => serde_json::json!({ "ok": false, "error": error }),
                },
                Err(reply) => reply,
            },
            Cmd::Hover { target, x, y } => match shell.resolve_point(target.as_deref(), x, y) {
                Ok((x, y, resolved)) => match shell.pointer_at(x, y, false) {
                    Ok(()) => serde_json::json!({
                        "ok": true,
                        "target": resolved.as_ref().map(|target| target.id.clone()),
                        "x": x,
                        "y": y,
                    }),
                    Err(error) => serde_json::json!({ "ok": false, "error": error }),
                },
                Err(reply) => reply,
            },
            Cmd::Scroll {
                target,
                x,
                y,
                dx,
                dy,
            } => match shell.resolve_point(target.as_deref(), x, y) {
                Ok((x, y, resolved)) => match shell.scroll_at(x, y, dx, dy) {
                    Ok(()) => serde_json::json!({
                        "ok": true,
                        "target": resolved.as_ref().map(|target| target.id.clone()),
                        "x": x,
                        "y": y,
                        "dx": dx,
                        "dy": dy,
                    }),
                    Err(error) => serde_json::json!({ "ok": false, "error": error }),
                },
                Err(reply) => reply,
            },
            Cmd::Key { key, ctrl, shift } => match key_event_text(&key) {
                Some(text) => {
                    let result = shell.dispatch_key_with_modifiers(&text, ctrl, shift);
                    match result {
                        Ok(()) => serde_json::json!({ "ok": true, "key": key }),
                        Err(error) => serde_json::json!({ "ok": false, "error": error }),
                    }
                }
                None => serde_json::json!({
                    "ok": false,
                    "error": format!("unknown key: {key}"),
                    "supported": [
                        "Enter", "Escape", "Left", "Right", "Up", "Down", "Space", "Tab",
                        "Backspace", "+ 单字符"
                    ],
                }),
            },
            Cmd::Type { text, target } => {
                // 缺省**不做预点击**：字符直接作为按键事件送给当前焦点（CJK 单字符
                // 与 `key` 命令同一条路）。以前在无输入目标的页面预点击会落空，
                // 看起来像"type 无效"（体检 R5 工具缺口）。只有显式给了 `target`
                // 才先点它一下（输入框不在当前焦点上时用）。
                let clicked = match target.as_deref() {
                    Some(target) => match shell.resolve_point(Some(target), None, None) {
                        Ok((x, y, resolved)) => match shell.pointer_at(x, y, true) {
                            Ok(()) => resolved.map(|target| target.id),
                            Err(error) => {
                                return serde_json::json!({ "ok": false, "error": error });
                            }
                        },
                        Err(reply) => return reply,
                    },
                    None => None,
                };
                let mut typed = 0u32;
                for character in text.chars() {
                    let key = slint::SharedString::from(character.to_string());
                    if shell.dispatch_key(key).is_err() {
                        break;
                    }
                    typed += 1;
                }
                serde_json::json!({
                    "ok": true,
                    "typed": typed,
                    "text": text,
                    "target": clicked,
                })
            }
            // `wait` 由调试定时器节拍负责"真的等"，这里只回结果。
            Cmd::Wait { ms } => {
                serde_json::json!({ "ok": true, "waited": ms.min(DEBUG_WAIT_MAX_MS) })
            }
            Cmd::Sweep => shell.sweep(false),
            Cmd::Dead => shell.sweep(true),
            Cmd::Quit => {
                // 还在等帧的 `capture` / `metrics` 立刻回包：命令线程在等，进程
                // 退出之后它只能等到超时（脚本会以为“命令失败”而不是“界面关了”）。
                shell.fail_pending_frame_requests();
                let _ = shell.app.ui().hide();
                let _ = slint::quit_event_loop();
                serde_json::json!({ "ok": true, "quit": true })
            }
            // 新增命令在 `debug_execute_replying` 里先分流；走到这里说明漏了分支。
            Cmd::Play { .. }
            | Cmd::Metrics
            | Cmd::Capture { .. }
            | Cmd::Servers
            | Cmd::Server { .. }
            | Cmd::Libraries
            | Cmd::Items { .. }
            | Cmd::Info { .. }
            | Cmd::Refresh { .. }
            | Cmd::Offline { .. }
            | Cmd::Log { .. }
            | Cmd::Timings => serde_json::json!({
                "ok": false,
                "error": "内部错误：异步命令走了同步入口",
            }),
        }
    }

    /// 注入一个窗口事件（坐标是逻辑像素）。
    fn dispatch(&self, event: WindowEvent) -> Result<(), String> {
        self.app
            .ui()
            .window()
            .dispatch_event_with_result(event)
            .map(|_| ())
            .map_err(|error| format!("注入事件失败：{error}"))
    }

    /// 移动指针；`click` 为真时再补按下 / 松开。
    fn pointer_at(&self, x: f32, y: f32, click: bool) -> Result<(), String> {
        let position = slint::LogicalPosition::new(x, y);
        self.dispatch(WindowEvent::PointerMoved { position })?;
        if click {
            self.dispatch(WindowEvent::PointerPressed {
                position,
                button: PointerEventButton::Left,
            })?;
            self.dispatch(WindowEvent::PointerReleased {
                position,
                button: PointerEventButton::Left,
            })?;
        }
        Ok(())
    }

    /// 在 `x,y` 处滚一下：先发 `PointerMoved`（真机的滚轮事件也带一个当前位置，
    /// 悬停态与命中测试都会用到它），再发 `PointerScrolled`。
    ///
    /// 符号跟 winit / Slint 原始语义：正 `dy` 是向上滚（`content-y` 加上 `dy`，
    /// 即内容下移），负 `dy` 向下滚。实测这就是真机滚轮的等效方向。
    fn scroll_at(&self, x: f32, y: f32, dx: f32, dy: f32) -> Result<(), String> {
        let position = slint::LogicalPosition::new(x, y);
        self.dispatch(WindowEvent::PointerMoved { position })?;
        self.dispatch(WindowEvent::PointerScrolled {
            position,
            delta_x: dx,
            delta_y: dy,
        })
    }

    /// 发一次按键（按下 + 松开）。
    fn dispatch_key(&self, text: slint::SharedString) -> Result<(), String> {
        self.dispatch(WindowEvent::KeyPressed { text: text.clone() })?;
        self.dispatch(WindowEvent::KeyReleased { text })
    }

    /// 带修饰键的按键注入。
    ///
    /// `WindowEvent::KeyPressed{ text }` 本身不带修饰位——Slint 的修饰状态是后端
    /// 根据"修饰键字符"的按下/抬起维护的（`key_codes::Control` 就是 `\u{11}`）。
    /// 所以要先发修饰键的按下、再发目标键、最后抬起修饰键，全局快捷键
    /// （Ctrl+F / Ctrl+N）才会命中。这一点是实测定下来的：发 `<Control>` 或
    /// `"Control"` 字符串都不生效，只有发送该控制字符可以。
    fn dispatch_key_with_modifiers(
        &self,
        text: &str,
        ctrl: bool,
        shift: bool,
    ) -> Result<(), String> {
        // `key_codes::Shift` / `key_codes::Control` 对应的控制字符。
        const SHIFT: &str = "\u{10}";
        const CONTROL: &str = "\u{11}";
        let mut held: Vec<&str> = Vec::new();
        if ctrl {
            self.dispatch(WindowEvent::KeyPressed {
                text: CONTROL.into(),
            })?;
            held.push(CONTROL);
        }
        if shift {
            self.dispatch(WindowEvent::KeyPressed { text: SHIFT.into() })?;
            held.push(SHIFT);
        }
        let result = self.dispatch_key(text.into());
        for modifier in held.into_iter().rev() {
            let _ = self.dispatch(WindowEvent::KeyReleased {
                text: modifier.into(),
            });
        }
        result
    }

    /// 把命令里的 `target` / `x,y` 解析成一个可以点的点。
    fn resolve_point(
        &self,
        target: Option<&str>,
        x: Option<f32>,
        y: Option<f32>,
    ) -> Result<(f32, f32, Option<TargetInfo>), serde_json::Value> {
        if let (Some(x), Some(y)) = (x, y) {
            return Ok((x, y, None));
        }
        let id = target.unwrap_or_default();
        match self.app.target(id) {
            Some(target) => {
                let (x, y) = target.center();
                Ok((x, y, Some(target)))
            }
            None => Err(self.unknown_target(id)),
        }
    }

    /// 目标 id 不存在时的回信：附上前 20 个可用 id，方便脚本直接改。
    fn unknown_target(&self, id: &str) -> serde_json::Value {
        let available: Vec<String> = self
            .app
            .targets()
            .iter()
            .take(20)
            .map(|target| target.id.clone())
            .collect();
        serde_json::json!({
            "ok": false,
            "error": format!("unknown target: {id}"),
            "available": available,
        })
    }

    /// 测试用装配：与 `run_window` 同一组字段，但不需要事件循环 / 渲染回调。
    ///
    /// 为什么需要它：扫描的副作用（点到播放器的音量 / 静音）只有走 [`Shell::sweep`]
    /// 才能真正测到。以前只测 `sweep_preserving_audio` 这个接缝，把 `Shell::sweep`
    /// 里的恢复调用删掉，测试照样绿。
    #[cfg(test)]
    fn for_test(app: Rc<App>, local: Arc<Local>, runtime: Handle) -> Self {
        let images = Arc::new(ImageService::new(
            Arc::clone(&local.image_cache),
            Arc::new(RoutingFetcher::from_local(Arc::clone(&local))),
        ));
        let home = local.home(None).unwrap_or_default();
        Self {
            channel: Arc::new(UiChannel::new(app.ui().as_weak())),
            state: RefCell::new(UiState {
                status: local.status(),
                home,
                library: None,
                detail: None,
                series: None,
                player: None,
                search: None,
            }),
            app,
            local,
            runtime,
            images,
            host: Rc::new(RefCell::new(player::Host::new(true))),
            pending_shot: RefCell::new(None),
            player: RefCell::new(None),
            pending_player_actions: RefCell::new(VecDeque::new()),
            pending_subtitle_margin: RefCell::new(None),
            player_live: Rc::new(Cell::new(false)),
            catch_up_warned: Cell::new(false),
            timer: slint::Timer::default(),
            selected_source: RefCell::new(None),
            pending_source: RefCell::new(None),
            pending_resume: RefCell::new(None),
            pending_frame: RefCell::new(None),
            timings: RefCell::new(Timings::default()),
            search_started: RefCell::new(None),
            detail_started: RefCell::new(None),
            debug_refresh_pending: RefCell::new(false),
            refresh_in_flight: Cell::new(0),
            retrying: Cell::new(false),
            banner_notice: RefCell::new(None),
            play_requested: Cell::new(false),
            search_generation: Arc::new(AtomicU64::new(0)),
            search_debounce: RefCell::new(None),
            library_sort: RefCell::new(views::LibrarySort::default()),
            detail_generation: RefCell::new(0),
            fetch_warn: Arc::new(WarnThrottle::default()),
            playback_epoch: Arc::new(AtomicU64::new(0)),
            playback_return: RefCell::new(None),
            season_request: RefCell::new(None),
            slowfill_permits: Arc::new(tokio::sync::Semaphore::new(SLOWFILL_CONCURRENCY)),
            slowfill_pending: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            scrape_inflight: Arc::new(Mutex::new(HashSet::new())),
            settings_error: RefCell::new(None),
            settings_key_error: RefCell::new(None),
            settings_crash_export: RefCell::new(None),
            #[cfg(test)]
            refetch_provider: RefCell::new(None),
        }
    }

    /// 测试用：塞一个真播放器进槽（不建 mpv 引擎，`Player::new` 只做准备）。
    ///
    /// 同时开一个占位会话：槽里有播放器但会话 `Idle`（已经收尾的那种）不算
    /// “有播放”，`has_player` / `live_player_view` 见 `player_live`。
    #[cfg(test)]
    fn install_player_for_test(self: &Rc<Self>) {
        let mut player = Player::new(
            Rc::clone(&self.app),
            Arc::clone(&self.local),
            self.runtime.clone(),
            Rc::clone(&self.host),
        );
        player.start_session_for_test();
        *self.player.borrow_mut() = Some(player);
        self.player_live.set(true);
    }

    /// 交互扫描：委托 [`nova_ui::App::sweep`]（纯界面逻辑，不需要 Shell 状态）。
    ///
    /// Shell 额外做三件事：
    /// - 扫描前记下窗口是否全屏（点 `player.fullscreen` 会真的切换窗口全屏），
    ///   扫描后恢复，避免调试把窗口留在全屏；
    /// - 扫描前记下音量 / 静音（点 `player.volume` / `player.mute` 是真实副作用），
    ///   扫描后恢复（见 [`sweep_preserving_audio`]），否则体检一次就改了用户的偏好；
    /// - 扫描前没有播放器、扫描后有了（点到了 hero 的播放 / 详情页的播放），
    ///   收掉 mpv 会话，避免后台继续解码。播放页**不会**走这条：`player.back` 在
    ///   `SWEEP_NEVER_CLICK` 里跳过不点、恢复器也不重开会话（体检 R9-C9），所以
    ///   播放页扫完仍是扫描前那一个会话，`had_player` 快照只用于收掉扫描期间
    ///   从别处（hero / 详情页）新开的播放器。
    fn sweep(&self, dead_only: bool) -> serde_json::Value {
        let was_fullscreen = self.app.player_fullscreen();
        let had_player = self.has_player();
        let (restored, report) = sweep_preserving_audio(&self.app, || self.app.sweep());
        // `restored` = **扫描结束时音频与扫描前一致**（体检 R9-C3）：没被改动过、无需
        // 恢复的页面也算 `true`。以前它是“恢复器有没有写过界面”，于是无音频的页面
        // 永远报 `false`，被误读成恢复失败。真正的失败（扫完仍与扫描前不同）已由
        // [`sweep_preserving_audio`] 打了 warn。
        if self.app.player_fullscreen() != was_fullscreen {
            self.app.ui().window().set_fullscreen(was_fullscreen);
        }
        if !had_player && self.has_player() {
            self.stop_playback();
        }
        // 恢复器写回的是 `nova-ui` 的视图；调试通道 `view.search` 读的是本层镜像。
        // 扫描点到 `search.clear` 时本层镜像被 `clear_search` 清成 `None`，不同步的话
        // 扫描结束明明回到了搜索页，`view.search` 还是 `null`（看不出查询词回来了没有）。
        //
        // 只在**仍在搜索页**时回填：离开搜索页（Esc 回首页 / 返回）不会清 `nova-ui`
        // 的搜索视图，而本层镜像已经被 `clear_search` 清成 `None`；不加路由门控的话，
        // 在首页 / 详情页跑一次 `sweep` 就会把旧的 SearchView 又写回镜像。
        if matches!(self.app.current_route(), Some(Route::Search { .. })) {
            let search_view = self.app.search_view();
            self.state.borrow_mut().search = (!search_view.term.is_empty()).then_some(search_view);
        }
        let dead: Vec<serde_json::Value> = report
            .dead()
            .iter()
            .map(|entry| {
                serde_json::json!({
                    "id": entry.id,
                    "kind": entry.kind,
                    "label": entry.label,
                })
            })
            .collect();
        let shown: Vec<serde_json::Value> = report
            .entries
            .iter()
            // `dead` 命令只返回真正的死目标：`skipped`（故意不点）与 `no_op`
            // （预期内的空操作）与 `report.dead()` 同口径排除（[`SweepEntry::is_dead`]），
            // 否则 `results` 里会冒出几条 `changed:false` 的好目标，看上去像 dead。
            .filter(|entry| !dead_only || entry.is_dead())
            .map(|entry| {
                serde_json::json!({
                    "id": entry.id,
                    "kind": entry.kind,
                    "label": entry.label,
                    "changed": entry.changed,
                    "restored": entry.restored,
                    "skipped": entry.skipped,
                    "no_op": entry.no_op,
                    "before": entry.before,
                    "after": entry.after,
                })
            })
            .collect();
        serde_json::json!({
            "ok": true,
            "page": report.page,
            "count": report.entries.len(),
            "changed": report.entries.iter().filter(|entry| entry.changed).count(),
            "dead": dead,
            "aborted": report.aborted,
            "abort_reason": report.abort_reason,
            "audio_restored": restored,
            "results": shown,
        })
    }

    /// 上报某个页面当前可见窗口的图片键（滚动时补发新进入视口的卡）。
    fn request_images(&self, scope: ImageScope, keys: Vec<ImageKey>) {
        request_images(
            &self.images,
            &self.local,
            scope,
            keys,
            &self.runtime,
            &self.channel,
        );
    }

    /// 首屏预热：只发前 [`crate::images::MAX_PREFETCH`] 张，其余由可见窗口补发。
    fn prefetch_images(&self, keys: Vec<ImageKey>) {
        prefetch_images(
            &self.images,
            &self.local,
            keys,
            &self.runtime,
            &self.channel,
        );
    }

    /// 首页某一行（`row = -1` 是 hero）当前的可见图片窗口。
    ///
    /// 区间 `(first, count)` 由 `.slint` 侧按行内 `content-x` / 卡宽与页面纵向
    /// 可见行算好；这里只做"行号 → 卡片"的映射。**空窗口（`count == 0`）在离屏
    /// 时也要处理**：那是页面离屏时行的上报，用来清掉 `HomeRow` 的可见集合；
    /// 非空窗口只在首页路由下受理。
    fn request_home_images(&self, row: i32, first: i32, count: i32) {
        let on_home = matches!(self.app.current_route(), Some(Route::Home) | None);
        if !on_home && count > 0 {
            return;
        }
        let (scope, keys) = {
            let state = self.state.borrow();
            if row < 0 {
                let keys = if count > 0 {
                    state.home.hero_image_keys()
                } else {
                    Vec::new()
                };
                (ImageScope::HomeHero, keys)
            } else {
                let row = row as usize;
                let first = first.max(0) as usize;
                let count = count.max(0) as usize;
                (
                    ImageScope::HomeRow(row),
                    state.home.row_image_keys(row, first, count),
                )
            }
        };
        self.request_images(scope, keys);
    }

    /// 后台刷新一次，然后重建首页与（如果停在媒体库页）当前库的视图。
    ///
    /// 库视图按**发起刷新时**打开的库与排序在后台建好（用于图片预取）；真正
    /// 替换页面时 `apply_refresh` 会按**落地时**的库与排序再建一次，因为两者之间
    /// 用户可能切了库或换了排序。
    ///
    /// `force` 只给横幅上的「重试」用：此时状态是 `RefreshFailed`，普通刷新会
    /// 直接早退（一次请求都不发），强制模式会真的重试一次。
    fn spawn_refresh(self: &Rc<Self>, force: bool) {
        self.spawn_refresh_with(force, refresh::Scope::Full, None);
    }

    /// 是否有刷新在飞（判断闸门用；界面上的 `refreshing` 也是它）。
    fn refresh_running(&self) -> bool {
        self.refresh_in_flight.get() > 0
    }

    /// 横幅上的「重试」：立刻换成“正在重新连接…”，再强制刷新一次。
    ///
    /// 三件事保证不会重复触发（鼠标再点、键盘 Enter 都到此为止）：
    ///
    /// - 刷新在飞时直接返回（自动刷新 / 上一次重试都算），不排队；
    /// - 横幅立即换成没有动作按钮的[“正在重新连接…”](crate::status::refreshing_banner)
    ///   （按钮随 `action-label` 为空而不实例化）；
    /// - `retrying` 只在这次刷新的完成信号（按代次比对）里清掉，晚到的旧结果
    ///   不会把横幅提前改回失败态。
    fn retry_refresh(self: &Rc<Self>) {
        if self.refresh_running() {
            tracing::debug!("已有一次刷新在飞，忽略横幅上的重试");
            return;
        }
        self.retrying.set(true);
        self.show_banner();
        tracing::info!("横幅动作：重新刷新");
        // 状态还在 `RefreshFailed`，普通刷新会早退，必须强制重试。
        self.spawn_refresh(true);
    }

    /// 按当前状态 + `retrying` 把横幅写进界面。
    ///
    /// 先在无借用作用域里算出 `BannerData`（不持 `state` 的借用去写 slint），
    /// 再一次性 `set_banner`。
    fn show_banner(&self) {
        let banner = if self.retrying.get() {
            Some(crate::status::refreshing_banner())
        } else if let Some(notice) = self.banner_notice.borrow().clone() {
            // 登录成功的一次性提示（密钥环不可用）优先于状态横幅，直到下一次
            // `apply_status` 把它清掉。
            Some(notice)
        } else {
            self.state.borrow().status.banner_data()
        };
        self.app.set_banner(banner);
    }

    /// 调试通道 `refresh`：按范围刷新，并在结束时异步回包（结果 + 耗时）。
    fn spawn_debug_refresh(
        self: &Rc<Self>,
        scope: crate::debug::RefreshScope,
        force: bool,
        reply: std::sync::mpsc::Sender<serde_json::Value>,
    ) {
        if *self.debug_refresh_pending.borrow() || self.refresh_running() {
            let _ = reply.send(serde_json::json!({
                "ok": false,
                "error": "已经有一次刷新在进行（自动刷新或另一条 refresh）：等它完成，或先用 timings / view 看结果",
            }));
            return;
        }
        *self.debug_refresh_pending.borrow_mut() = true;
        let scope = match scope {
            crate::debug::RefreshScope::Home => refresh::Scope::Home,
            crate::debug::RefreshScope::Full => refresh::Scope::Full,
        };
        self.spawn_refresh_with(force, scope, Some(reply));
    }

    /// 后台刷新一次，然后重建首页与（如果停在媒体库页）当前库的视图。
    ///
    /// 库视图按**发起刷新时**打开的库与排序在后台建好（用于图片预取）；真正
    /// 替换页面时 `apply_refresh` 会按**落地时**的库与排序再建一次，因为两者之间
    /// 用户可能切了库或换了排序。
    ///
    /// `force` 只给横幅上的「重试」用：此时状态是 `RefreshFailed`，普通刷新会
    /// 直接早退（一次请求都不发），强制模式会真的重试一次。
    ///
    /// `scope` 见 [`refresh::Scope`]；`debug_reply` 非空时结束时回一条带结果与耗时的
    /// JSON（`{"cmd":"refresh"}` 的回包）。
    fn spawn_refresh_with(
        self: &Rc<Self>,
        force: bool,
        scope: refresh::Scope,
        debug_reply: Option<std::sync::mpsc::Sender<serde_json::Value>>,
    ) {
        let local = Arc::clone(&self.local);
        let channel = Arc::clone(&self.channel);
        let images = Arc::clone(&self.images);
        let runtime = self.runtime.clone();
        let status = self.state.borrow().status.clone();
        let target = {
            let state = self.state.borrow();
            refresh_library_target(&self.app.current_route(), state.library.as_ref())
        };
        let sort = *self.library_sort.borrow();
        let started = std::time::Instant::now();
        // 这次刷新的服务器代次：落地时（`apply_refresh`）比对，切换过就整份丢弃。
        let server_snapshot = self.local.server_snapshot();
        // 刷新在飞：调试通道的 `refresh` 据此直接拒绝（不排队干等整库同步）。
        // 计数 +1（不是置位）：两次刷新重叠时各自的完成信号只减自己那一份。
        self.refresh_in_flight
            .set(self.refresh_in_flight.get().saturating_add(1));
        // 这次刷新的代次：落地 / 完成时比对，旧结果不盖新结果。发号器在 `Local` 上，
        // 因为刷新自己（`refresh::run`）写状态前也要比对同一个值。
        let refresh_generation = self.local.begin_refresh();
        let was_debug = debug_reply.is_some();
        self.runtime.spawn(async move {
            let report = if force {
                refresh::refresh_forced(Arc::clone(&local), status, refresh_generation).await
            } else {
                refresh::refresh_scoped(Arc::clone(&local), status, scope, refresh_generation).await
            };
            tracing::info!(
                items = report.item_count,
                status = report.status.headline(),
                scope = ?scope,
                "刷新完成"
            );
            let build_local = Arc::clone(&local);
            let build = tokio::task::spawn_blocking(
                move || -> Result<(HomeView, Option<LibraryView>), AppError> {
                    let home = build_local.home(None)?;
                    // 不再用 `tabs().first()`：标签列表第一项是哨兵「首页」，
                    // 按它建出来的是顶层全量列表（`library_view` 的退化分支）。
                    let library = match target {
                        Some(id) => Some(build_local.library(&id, None, sort)?),
                        None => None,
                    };
                    Ok((home, library))
                },
            )
            .await;
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            // 先做一份回包用的摘要：`report.status` 稍后会被 move 进 `Refreshed`。
            let report_value = report_json(&report);
            match build {
                Ok(Ok((home, library))) => {
                    let keys = image_keys(&home, library.as_ref(), &[]);
                    channel.post(UiMessage::Refreshed(Box::new(Refreshed {
                        status: report.status,
                        home,
                        library,
                        server_generation: server_snapshot.generation(),
                        debug_elapsed_ms: debug_reply.as_ref().map(|_| elapsed_ms),
                        refresh_generation,
                    })));
                    prefetch_images(&images, &local, keys, &runtime, &channel);
                    if let Some(reply) = debug_reply {
                        channel.post(UiMessage::DebugReply(
                            Box::new(serde_json::json!({
                                "ok": true,
                                "scope": match scope {
                                    refresh::Scope::Home => "home",
                                    refresh::Scope::Full => "full",
                                },
                                "elapsed_ms": elapsed_ms,
                                "report": report_value,
                            })),
                            reply,
                        ));
                    }
                }
                Ok(Err(error)) => {
                    tracing::warn!(%error, "刷新后构建视图失败");
                    if let Some(reply) = debug_reply {
                        channel.post(UiMessage::DebugReply(
                            Box::new(serde_json::json!({
                                "ok": false,
                                "error": format!("刷新完成但重建视图失败：{error}"),
                                "elapsed_ms": elapsed_ms,
                                "report": report_value,
                            })),
                            reply,
                        ));
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "刷新后构建视图任务失败");
                    if let Some(reply) = debug_reply {
                        channel.post(UiMessage::DebugReply(
                            Box::new(serde_json::json!({
                                "ok": false,
                                "error": format!("刷新后构建视图任务失败：{error}"),
                                "elapsed_ms": elapsed_ms,
                                "report": report_value,
                            })),
                            reply,
                        ));
                    }
                }
            }
            // 刷新这一次结束了：清掉 in-flight（以及调试通道的 pending）。放在最后、
            // 所有成功 / 失败分支都经过，`debug_refresh_pending` 就不会卡死。
            channel.post(UiMessage::RefreshFinished {
                debug: was_debug,
                refresh_generation,
            });
        });
    }

    fn apply_search(&self, text: &str) {
        // 空串 = 清空过滤；本地缓存查询是同步读，输入防抖交给阶段 3 的现状即可。
        let term = text.trim();
        let search = (!term.is_empty()).then_some(term);
        match self.local.home(search) {
            Ok(home) => {
                self.app.set_home(&home);
                self.prefetch_images(home.image_keys());
                self.state.borrow_mut().home = home;
            }
            Err(error) => tracing::warn!(%error, "搜索过滤本地缓存失败"),
        }
    }

    /// 一次搜索的入口：本地缓存立刻出结果，需要时再打服务端。
    ///
    /// `debounce` 为真时（用户正在输入）会先等 [`SEARCH_DEBOUNCE`] 再联网；
    /// 每次调用都把"代次"加一，晚到的旧结果由 [`Shell::apply_search_message`] 丢弃。
    fn begin_search(&self, term: &str, debounce: bool) {
        // 先取消上一次防抖任务：快速输入时旧任务不再继续 sleep / 打网络。
        self.abort_search_debounce();
        let term = term.trim();
        if term.is_empty() {
            self.clear_search();
            return;
        }
        let generation = self.search_generation.fetch_add(1, Ordering::Relaxed) + 1;
        // 离线（未登录 / 令牌过期 / 没有服务器）时不发服务端搜索：本地命中就是
        // 最终结果。以前照样发一次注定失败的请求，它的错误页会在几秒后把本地
        // 结果整页替换成“搜索失败”——而本地搜索正是离线时唯一的搜索。
        let online = online_provider(&self.local.status(), self.local.provider_dyn());
        // 1) 本地缓存即时反馈：命中就立刻是一屏结果；本地没有命中时先显示
        //    “搜索中…”，避免先闪一下“没有结果”再被服务端结果替换。
        match self.local.search_view(term, views::SEARCH_LIMIT) {
            Ok(view) => {
                let view = if view.is_empty() && online.is_some() {
                    SearchView::new(term)
                } else {
                    view
                };
                // 输入焦点跟着页面走：在顶栏敲第一个字符时，焦点落到搜索页的大输入框。
                self.show_search(view, true);
            }
            Err(error) => tracing::warn!(%error, term, "本地缓存搜索失败"),
        }
        // 2) 服务端：离线时本地结果就是最终结果。
        if let Some(provider) = online {
            // 计时从提交请求开始（防抖的 300ms 也算在内：用户等的是"敲完字到出结果"）。
            *self.search_started.borrow_mut() = Some(std::time::Instant::now());
            self.spawn_search(term.to_owned(), generation, provider, debounce);
        }
    }

    /// 把搜索结果页推到界面（切页 + 粘图片）。
    ///
    /// `focus_input` 只在**同步**路径上为真（用户刚敲字）；异步结果到达时不动焦点，
    /// 否则用户按过 Enter 之后焦点会被拽回输入框。
    fn show_search(&self, view: SearchView, focus_input: bool) {
        // 图片不再在这里按整页请求：`open_search` 落地时会按网格可见窗口上报
        // （`App::on_search_images`），大结果集也只请求视口里的那几十张。
        self.app.open_search(&view);
        self.state.borrow_mut().search = Some(view);
        if focus_input {
            self.app.ui().invoke_focus_search_input();
        }
    }

    /// 后台打一次服务端搜索：成功/失败都回一条 [`UiMessage::Search`]。
    fn spawn_search(
        &self,
        term: String,
        generation: u64,
        provider: Arc<dyn MediaProvider>,
        debounce: bool,
    ) {
        let local = Arc::clone(&self.local);
        let channel = Arc::clone(&self.channel);
        let counter = Arc::clone(&self.search_generation);
        // 服务器取样：晚到的搜索结果不能写进切换之后的服务器。
        let snapshot = self.local.server_snapshot();
        let handle = self.runtime.spawn(async move {
            if debounce {
                tokio::time::sleep(SEARCH_DEBOUNCE).await;
                // 防抖窗口里又敲了新字符：这次请求已经过期，连网络都不用发。
                if !debounce_still_current(&counter, generation) {
                    return;
                }
            }
            let query = ItemQuery {
                kinds: vec![MediaKind::Movie, MediaKind::Series],
                search: Some(term.clone()),
                limit: Some(SEARCH_LIMIT),
                ..ItemQuery::default()
            };
            let view = match provider.items(query).await {
                Ok(page) => {
                    let total = usize::try_from(page.total).unwrap_or(page.items.len());
                    let items = page.items;
                    let build_local = Arc::clone(&local);
                    let view_term = term.clone();
                    // 写缓存后再建视图：海报下载要按 `ImageKey` 回查条目。
                    let built = tokio::task::spawn_blocking(move || {
                        if let Err(error) = build_local.cache_search_items(snapshot.clone(), &items)
                        {
                            tracing::warn!(%error, "搜索结果写缓存失败");
                        }
                        // 服务端给的 `total` 只在**疑似被截断**时用本地计数兜底：
                        // `total == items.len()` 且条数正好等于请求的 limit，说明服务端
                        // 的 total 很可能就是返回条数（R6-10）。其它情况（total 明显
                        // 大于返回条数）直接用服务端的值，不白跑一次本地计数。
                        let truncated = total == items.len()
                            && items.len() >= usize::try_from(SEARCH_LIMIT).unwrap_or(usize::MAX);
                        let local_total = if truncated {
                            build_local.search_count(&view_term)
                        } else {
                            0
                        };
                        // 刮削结果只补空缺：overlay 按条目 id 一次读出来（关闭时是空的）。
                        let overlay = build_local.overlay(&build_local.item_ids(&items));
                        views::search_view_from_items(&view_term, &items, &overlay)
                            .with_total(total.max(local_total))
                    })
                    .await;
                    match built {
                        Ok(view) => view,
                        Err(error) => {
                            tracing::warn!(%error, "搜索结果构建任务失败");
                            SearchView::error(&term, "搜索失败，请稍后重试")
                        }
                    }
                }
                Err(nova_provider::ProviderError::NoToken) => {
                    // 门控之后正常走不到这里；即使走到，也只是“本机没有令牌”，
                    // 不能把会话标成过期。
                    SearchView::error(&term, "未登录：请先连接服务器")
                }
                Err(nova_provider::ProviderError::Unauthorized) => {
                    local.mark_expired();
                    SearchView::error(&term, "登录已过期，请重新登录")
                }
                Err(error) => {
                    tracing::warn!(%error, term, "服务端搜索失败");
                    SearchView::error(&term, "搜索失败，请稍后重试")
                }
            };
            // 请求期间用户又改了查询词：丢掉这次结果，别乱序覆盖新结果。
            if !debounce_still_current(&counter, generation) {
                tracing::debug!(generation, "丢弃过期的搜索结果");
                return;
            }
            channel.post(UiMessage::Search {
                generation,
                view: Box::new(view),
            });
        });
        if debounce {
            // 只记录防抖任务：Enter / 重试的非防抖请求交给代次丢弃，不必 abort。
            *self.search_debounce.borrow_mut() = Some(handle);
        }
    }

    /// 搜索结果回到主线程：代次对得上、仍停在搜索页、查询词未被改过时才应用。
    ///
    /// 三个丢弃条件都是必需的：代次拦“旧查询”与“清空后到达”；路由拦“用户已经从
    /// 结果里点进了详情页”；查询词拦“输入框已经改了但新请求还没回来”——否则晚到
    /// 的响应会把界面从别的页面拽回搜索页，或用旧词覆盖当前输入。
    fn apply_search_message(&self, generation: u64, view: SearchView) {
        let current_generation = self.search_generation.load(Ordering::Relaxed);
        let on_search_route = matches!(self.app.current_route(), Some(Route::Search { .. }));
        let current_input = self.app.search_text();
        if !accept_search_result(
            current_generation,
            generation,
            on_search_route,
            &view.term,
            &current_input,
        ) {
            tracing::debug!(generation, "丢弃代次 / 路由 / 查询词不匹配的搜索结果");
            return;
        }
        if let Some(started) = self.search_started.borrow_mut().take() {
            Timings::record(&mut self.timings.borrow_mut().search_ms, started);
        }
        self.show_search(view, false);
    }

    /// 清空搜索：取消未完成的防抖请求，回首页并恢复未过滤的首页（与清除前的行为一致）。
    fn clear_search(&self) {
        // 取消尚未发出（还在 300ms 睡眠里）的任务，别让它在清空后又联网。
        self.abort_search_debounce();
        // 代次加一：清空后到达的旧结果不能再把界面掀回搜索页。
        self.search_generation.fetch_add(1, Ordering::Relaxed);
        self.state.borrow_mut().search = None;
        self.apply_search("");
        self.app.show_home();
    }

    /// 搜索页「×」：清空关键词但留在搜索页（Esc 的“清空 + 回首页”见 [`Shell::clear_search`]）。
    ///
    /// 输入框与空视图已经由 `nova-ui` 侧换好（`App` 的 `search_clear_input` 回调）：
    /// 这里只同步本层的搜索状态。留着旧视图会让晚到的海报重贴回旧结果。
    /// 代次同样加一，清空前发出的请求回来时不能再把结果写回页面。
    fn clear_search_input(&self) {
        self.abort_search_debounce();
        self.search_generation.fetch_add(1, Ordering::Relaxed);
        self.state.borrow_mut().search = None;
    }

    /// 取消上一次防抖任务。
    ///
    /// 句柄在任务正常结束后**保留**到下一次 `begin_search` / 清空 / 关窗：
    /// 对已结束的任务 `abort()` 是 no-op，所以不需要后台任务反过来持有
    /// `Weak<Shell>` 来清理自身（否则要为这点清理额外维护一条反向引用）。
    fn abort_search_debounce(&self) {
        if let Some(handle) = self.search_debounce.borrow_mut().take() {
            handle.abort();
        }
    }

    /// 最近使用记忆：最近登录的一台服务器的地址与用户名（对话框预填用）。
    ///
    /// 只读 SQLite 里的 servers 表；**密码从不存储**，所以没有密码可预填。
    fn recent_server(&self) -> (String, String) {
        let recent = match self.local.db.servers() {
            Ok(servers) => servers
                .into_iter()
                .max_by_key(|server| server.created_at)
                .map(|server| {
                    (
                        server.info.base_url,
                        server.info.auth.user_name().unwrap_or_default().to_owned(),
                    )
                }),
            Err(error) => {
                tracing::warn!(%error, "读取最近服务器失败，按空表单打开");
                None
            }
        };
        recent.unwrap_or_default()
    }

    /// 打开“添加服务器”对话框：预填最近使用，附上钥匙环退化说明（如有）。
    fn open_add_server(&self) {
        if self.app.add_server_open() {
            return;
        }
        let (address, user) = self.recent_server();
        self.app
            .set_add_server_note(self.local.credential_note.as_deref().unwrap_or(""));
        self.app.open_add_server(&address, &user);
    }

    /// 提交：后台连接，界面立即回到“连接中”（不阻塞 UI 线程）。
    ///
    /// 密码在这里被包进 `SecretString` 并移入后台任务；之后不再出现在任何
    /// 本地变量、日志或数据库里。
    fn submit_add_server(self: &Rc<Self>, address: &str, user: &str, password: &str) {
        // 门控：连接中不受理重复提交（按钮本身也已被禁用）。
        if self.app.ui().get_add_server_state() == 1 {
            return;
        }
        let password = SecretString::new(password.to_owned());
        self.app.begin_add_server_connecting();
        let local = Arc::clone(&self.local);
        let channel = Arc::clone(&self.channel);
        let runtime = self.runtime.clone();
        let address = address.to_owned();
        let user = user.to_owned();
        runtime.spawn(async move {
            let outcome = connect(Arc::clone(&local), &address, &user, password).await;
            if let Err(error) = &outcome {
                // `error.message()` 是四类静态文案；detail 已由 provider 脱敏。
                tracing::warn!(message = error.message(), "应用内连接服务器失败");
            }
            channel.post(UiMessage::AddServer(Box::new(outcome)));
        });
    }

    /// 连接结果回到主线程：成功 → 关对话框、重建首页、后台刷新；失败 → 错误区。
    fn apply_add_server(self: &Rc<Self>, outcome: Result<ConnectedServer, AddServerError>) {
        match outcome {
            Ok(connected) => {
                self.app.close_add_server();
                // 登录成功 = 新的会话已经在连：上一次刷新失败留下的「重试」标记必须
                // 现在清掉，否则横幅会一直停在「正在重新连接…」，等一个已经作废的刷新
                // 的完成信号（它可能永远不来，见 `apply_status` 的兜底）。
                self.retrying.set(false);
                let status = self.local.status();
                match self.local.home(None) {
                    Ok(home) => {
                        self.app.set_home(&home);
                        self.apply_status(status);
                        {
                            let mut state = self.state.borrow_mut();
                            state.home = home.clone();
                            state.library = None;
                        }
                        self.prefetch_images(home.image_keys());
                    }
                    Err(error) => tracing::warn!(%error, "登录成功但重建首页失败"),
                }
                // 钥匙环不可用：明确告知“本次会话有效”，不要静默。
                //
                // 走 `show_banner` 这条唯一的横幅写入口（它把 `retrying` / 状态 /
                // 这条一次性提示一起算），不要直接 `set_banner`——绕过它就会把
                // 「重试」的横幅状态和界面上的横幅写成两份互不一致的东西。
                if !self.local.credentials_persistent {
                    *self.banner_notice.borrow_mut() = Some(BannerData::new(
                        format!(
                            "已连接 {}：系统密钥环不可用，本次会话有效，重启后需重新登录",
                            connected.info.name
                        ),
                        BannerLevel::Warning,
                    ));
                }
                self.show_banner();
                // 图片下载器跟着 `Local` 的即时状态取 provider，不必在这里切换；
                // 直接后台刷新。
                self.spawn_refresh(false);
            }
            Err(error) => {
                // 对话框还开着：错误写进错误区。关着（用户连接中途手动关框 / `sweep`
                // 把对话框按扫描前对齐成关着）时 `set_add_server_error` 不写视图模型，
                // 迟到的失败只留一条日志（体检 R9-C10）。
                if !self.app.set_add_server_error(error.clone()) {
                    tracing::warn!(
                        message = error.message(),
                        "对话框已关闭，丢弃迟到的连接失败结果"
                    );
                }
            }
        }
    }

    fn apply_refresh(&self, payload: Refreshed) {
        let Refreshed {
            status,
            home,
            library,
            server_generation,
            debug_elapsed_ms,
            refresh_generation: payload_generation,
        } = payload;
        if let Some(elapsed) = debug_elapsed_ms {
            self.timings.borrow_mut().refresh_ms = Some(elapsed);
        }
        // 代次守卫：刷新期间切了服务器（或登录接管了新会话），旧服务器的首页 / 状态 /
        // 库视图整份丢弃（复审 🔴1）。
        if server_generation != self.local.server_generation() {
            tracing::info!(
                server_generation,
                current = self.local.server_generation(),
                "刷新落地时服务器已经换了，丢弃这次结果"
            );
            return;
        }
        // 代次守卫（第二层）：旧那次刷新的结果不能盖掉新刷新的结论——否则会出现
        // 「已经成功了，横幅又被旧的失败结果刷回失败态」。
        if payload_generation != self.local.refresh_generation() {
            tracing::info!(
                payload_generation,
                current = self.local.refresh_generation(),
                "刷新落地时已有更新的刷新，丢弃这次结果"
            );
            return;
        }
        // 这次刷新有结论了：「重试」的横幅交还给状态本身（成功 → 收起来，
        // 失败 → 失败文案 +「重试」）。`RefreshFinished` 是兜底（重建视图失败时
        // 只有它，没有 `Refreshed`）。
        self.retrying.set(false);
        self.app.set_home(&home);
        // 刷新后的连接状态同步到顶部横幅（过期 / 断开时出现，恢复后消失）。
        self.apply_status(status);
        // 库页：按**落地时**打开的库与排序重建（后台刷新期间用户可能切库 / 换排序）。
        // 以前这里直接 `set_library(payload.library)`，而 payload 是“第一个标签 + 默认排序”
        // 建的，于是刷新一完成就把用户所在的库换成「首页」的顶层全量列表、排序条也回到
        // 默认值（R2-8）。
        let rebuilt = self.rebuild_library_after_refresh();
        // 图片预取：首页卡片 + 库页卡片（优先用刚重建的那份）。
        let keys = image_keys(&home, rebuilt.as_ref().or(library.as_ref()), &[]);
        {
            let mut state = self.state.borrow_mut();
            state.home = home;
            // 只在真的重建过库视图时更新缓存：不在库页时刷新不应当动它。
            if let Some(view) = rebuilt {
                state.library = Some(view);
            }
        }
        self.prefetch_images(keys);
        self.after_view_applied();
    }

    /// 一次视图落地之后：安排一轮 1s 去抖的「慢补」。
    ///
    /// 只安排一次（`slowfill_pending`）：`apply_detail` / `apply_series` /
    /// `apply_refresh` 常常连着落地，一个刷新周期里只需要跑一轮。
    fn after_view_applied(&self) {
        if !self.local.scrape_enabled() {
            return;
        }
        if self.slowfill_pending.swap(true, Ordering::SeqCst) {
            return;
        }
        let channel = Arc::clone(&self.channel);
        self.runtime.spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            channel.post(UiMessage::SlowFill);
        });
    }

    /// 慢补：只对**当前可见**、且服务端缺图的条目发起刮削。
    ///
    /// 不做整库扫描（7324 部电影一次性扫会打爆第三方限流，也违反「只针对可见」）：
    /// 取图片服务的可见窗口并集，逐键判断服务端有没有这张图，最多
    /// [`MAX_SLOWFILL_PER_PASS`] 条、并发 [`SLOWFILL_CONCURRENCY`]。
    fn slowfill_visible(&self) {
        self.slowfill_pending.store(false, Ordering::SeqCst);
        if !self.local.scrape_enabled() {
            return;
        }
        let candidates = Self::slowfill_candidates(
            self.images.visible_keys(),
            |key| self.local.image_spec(key).is_some(),
            |id| self.local.cached_item(id),
            |item| {
                let needs_stills = self.needs_stills_for(item);
                self.local.scrape_plan(item, needs_stills).is_some()
            },
        );
        if candidates.is_empty() {
            return;
        }
        tracing::debug!(count = candidates.len(), "开始一轮刮削慢补");
        let generation = *self.detail_generation.borrow();
        for item in candidates {
            spawn_scrape_task(
                &self.runtime,
                &self.local,
                &self.channel,
                Arc::clone(&self.slowfill_permits),
                Arc::clone(&self.scrape_inflight),
                item,
                generation,
                false,
            );
        }
    }

    /// 从可见图片窗口里挑这一轮要慢补的条目：每轮 ≤ [`MAX_SLOWFILL_PER_PASS`]、
    /// 同一条目只出现一次、顺序固定（便于复现与测试）。
    ///
    /// 抽成独立的关联函数是为了在不起 runtime / 网络的前提下测「上限 + 去重」这两条规则。
    fn slowfill_candidates<K, S, C, P>(
        keys: K,
        has_server_image: S,
        cached_item: C,
        should_scrape: P,
    ) -> Vec<MediaItem>
    where
        K: IntoIterator<Item = ImageKey>,
        S: Fn(&ImageKey) -> bool,
        C: Fn(&ItemId) -> Option<MediaItem>,
        P: Fn(&MediaItem) -> bool,
    {
        let mut keys: Vec<ImageKey> = keys.into_iter().collect();
        // 顺序固定，便于复现与测试（HashSet 的迭代顺序不保证）。
        keys.sort_by(|left, right| {
            left.item_id
                .cmp(&right.item_id)
                .then_with(|| format!("{:?}", left.kind).cmp(&format!("{:?}", right.kind)))
        });
        let mut seen: HashSet<ItemId> = HashSet::new();
        let mut candidates: Vec<MediaItem> = Vec::new();
        for key in keys {
            // 只有海报 / 背景图能靠刮削补；集缩略图走剧集行（不在这里触发）。
            if !matches!(
                key.kind,
                nova_ui::ImageKind::Poster | nova_ui::ImageKind::Backdrop
            ) {
                continue;
            }
            let id = ItemId::new(key.item_id.clone());
            if !seen.insert(id.clone()) {
                continue;
            }
            // 服务端还有这张图（或者条目已不在缓存里）：不用补。
            if has_server_image(&key) {
                continue;
            }
            let Some(item) = cached_item(&id) else {
                continue;
            };
            // 季 / 集在慢补里不单独请求（它们的剧照随剧集一起回来）。
            if matches!(item.kind, MediaKind::Season | MediaKind::Episode) {
                continue;
            }
            if !should_scrape(&item) {
                continue;
            }
            candidates.push(item);
            if candidates.len() >= MAX_SLOWFILL_PER_PASS {
                break;
            }
        }
        candidates
    }

    /// 剧集详情的刮削 overlay（含集剧照映射；关闭刮削时是空的）。
    fn series_overlay(&self, series_id: &str) -> crate::scrape::Overlay {
        self.local
            .overlay_detail(&[ItemId::new(series_id.to_owned())])
    }

    /// 当前打开的详情是不是这部剧、且它的集里有没有缺剧照的。
    ///
    /// 只对**正在看的这部剧**返回 true：首页别的剧的卡片不该因为这部剧缺剧照
    /// 就一起被拉一遍。
    fn needs_stills_for(&self, item: &MediaItem) -> bool {
        if item.kind != MediaKind::Series {
            return false;
        }
        let state = self.state.borrow();
        let Some(detail) = state.detail.as_ref() else {
            return false;
        };
        if detail.item_id != item.id.as_str() {
            return false;
        }
        let Some(series) = state.series.as_ref() else {
            return false;
        };
        series
            .episodes
            .iter()
            .any(|episode| episode.images.poster.as_deref().is_none_or(str::is_empty))
    }

    /// 打开详情页时的按需刮削（不等待结果，落地后走 [`UiMessage::Scrape`]）。
    fn spawn_scrape(&self, item_id: &str, generation: u64) {
        if !self.local.scrape_enabled() {
            return;
        }
        let Some(item) = self.local.cached_item(&ItemId::new(item_id)) else {
            return;
        };
        let needs_stills = self.needs_stills_for(&item);
        // 先算一次计划：不该拉时连任务都不建。
        if self.local.scrape_plan(&item, needs_stills).is_none() {
            return;
        }
        spawn_scrape_task(
            &self.runtime,
            &self.local,
            &self.channel,
            Arc::clone(&self.slowfill_permits),
            Arc::clone(&self.scrape_inflight),
            item,
            generation,
            needs_stills,
        );
    }

    /// 刮削纠错的写库结果落地：重贴详情，并在需要时重新刮一次。
    ///
    /// 两条动作都**必须在界面上看得见**：
    /// - 解除：`dismiss` 已删缓存行并写标记 → 重贴后刮削内容消失、按钮变「恢复匹配」；
    /// - 重匹配 / 恢复：`clear_scrape` 已清行 → 重贴（回到纯服务端数据）后按
    ///   `spawn_scrape` 重新刮（关闭刮削时这个入口自己返回，零请求）。
    ///
    /// **三种动作都要在重贴之前**解除图片服务的「已请求」标记
    /// （`scraped_image_keys`）：重贴后的图可能是同一个键（同一来源重新刮到同一张海报、
    /// 解除后要回到服务端图），留着“已请求”会让这几张图永远不会重新装载。
    /// 以前只有解除匹配时忘，重新匹配 / 恢复匹配落地后旧图（同一个键）再也请求不到。
    fn apply_scrape_action(&self, generation: u64, item_id: String, action: ScrapeAction) {
        if !accept_detail(
            *self.detail_generation.borrow(),
            generation,
            self.app.current_route().as_ref(),
            &item_id,
        ) {
            tracing::debug!(item = item_id, "丢弃过期 / 与当前路由不一致的刮削动作结果");
            return;
        }
        // 键要从**重贴之前**的详情读：重贴会把刮削图换成服务端图。
        self.images.forget(&self.scraped_image_keys());
        let season = self
            .state
            .borrow()
            .series
            .as_ref()
            .and_then(|series| series.selected.clone());
        self.show_cached_detail(&item_id, season.as_deref());
        if action == ScrapeAction::Rematched {
            self.spawn_scrape(&item_id, generation);
        }
    }

    /// 当前详情里所有**刮削来的**图片键（解除匹配后要让它们能重新请求）。
    fn scraped_image_keys(&self) -> Vec<ImageKey> {
        let state = self.state.borrow();
        let Some(detail) = state.detail.as_ref() else {
            return Vec::new();
        };
        detail
            .image_keys()
            .into_iter()
            .filter(|key| {
                matches!(
                    key.kind,
                    nova_ui::ImageKind::ScrapedPoster
                        | nova_ui::ImageKind::ScrapedBackdrop
                        | nova_ui::ImageKind::ScrapedThumb
                )
            })
            .collect()
    }

    /// 详情页「解除匹配」：后台写库（`dismiss` 删该条目的刮削行 + 写标记），
    /// 完成后回主线程重贴（见 [`Shell::apply_scrape_action`]）。
    ///
    /// 写库不在 UI 线程上做：这期间界面不能持着 `State` 借用、也不能写 slint 属性
    /// （见 `docs/ui-architecture.md` 的「`State` 借用约定」）。
    fn unmatch_scrape(&self) {
        let Some(item_id) = self.detail_route_item_id() else {
            return;
        };
        let Some(server) = self.local.server() else {
            return;
        };
        let generation = *self.detail_generation.borrow();
        let local = Arc::clone(&self.local);
        let channel = Arc::clone(&self.channel);
        let id = ItemId::new(item_id.clone());
        self.runtime.spawn(async move {
            let server_id = server.info.id.clone();
            let write = tokio::task::spawn_blocking(move || {
                local.db.dismiss(&server_id, &id, nova_storage::unix_now())
            })
            .await;
            match write {
                Ok(Ok(())) => channel.post(UiMessage::ScrapeAction {
                    generation,
                    item_id,
                    action: ScrapeAction::Unmatched,
                }),
                Ok(Err(error)) => tracing::warn!(%error, "写入「解除匹配」失败"),
                Err(error) => tracing::warn!(%error, "「解除匹配」的写库任务失败"),
            }
        });
    }

    /// 详情页「重新自动匹配」/「恢复匹配」：后台 `clear_scrape`（清行 + 取消已解除
    /// 标记），完成后回主线程重贴并重新刮（走与打开详情同一条 `spawn_scrape`）。
    fn rematch_scrape(&self) {
        let Some(item_id) = self.detail_route_item_id() else {
            return;
        };
        let Some(server) = self.local.server() else {
            return;
        };
        let generation = *self.detail_generation.borrow();
        let local = Arc::clone(&self.local);
        let channel = Arc::clone(&self.channel);
        let id = ItemId::new(item_id.clone());
        self.runtime.spawn(async move {
            let server_id = server.info.id.clone();
            let write =
                tokio::task::spawn_blocking(move || local.db.clear_scrape(&server_id, &id)).await;
            match write {
                Ok(Ok(())) => channel.post(UiMessage::ScrapeAction {
                    generation,
                    item_id,
                    action: ScrapeAction::Rematched,
                }),
                Ok(Err(error)) => tracing::warn!(%error, "重新匹配前清缓存失败"),
                Err(error) => tracing::warn!(%error, "重新匹配的清缓存任务失败"),
            }
        });
    }

    /// 当前路由的详情条目 id（不在详情页时为 `None`：这时刮削纠错按钮也不存在）。
    fn detail_route_item_id(&self) -> Option<String> {
        match self.app.current_route() {
            Some(Route::Detail { item_id }) => Some(item_id),
            _ => None,
        }
    }

    /// 刮削结果落地：详情页重建（保留选中季），列表页按当前路由重建。
    ///
    /// 代次 / 路由判定用 [`accept_detail`]：点开 A 立刻又点开 B 时，A 的结果不能
    /// 把 B 的详情页盖回去。列表页没有这类竞态（重建的是当前路由的数据）。
    fn apply_scrape(&self, generation: u64, item_id: String) {
        let route = self.app.current_route();
        if accept_detail(
            *self.detail_generation.borrow(),
            generation,
            route.as_ref(),
            &item_id,
        ) {
            let season = self
                .state
                .borrow()
                .series
                .as_ref()
                .and_then(|series| series.selected.clone());
            self.show_cached_detail(&item_id, season.as_deref());
            return;
        }
        match route {
            Some(Route::Detail { .. }) => tracing::debug!(
                item = item_id,
                generation,
                "丢弃过期 / 与当前路由不一致的刮削结果"
            ),
            Some(Route::Library { .. }) => {
                if let Some(view) = self.rebuild_library_after_refresh() {
                    self.state.borrow_mut().library = Some(view);
                }
            }
            Some(Route::Search { term }) => {
                if let Ok(view) = self.local.search_view(&term, views::SEARCH_LIMIT) {
                    let generation = self.search_generation.load(Ordering::Relaxed);
                    self.apply_search_message(generation, view);
                }
            }
            Some(Route::Home) | None => self.apply_search(""),
            // 播放页 / 设置页 / 添加服务器不需要列表重建：回到详情时会重新贴缓存。
            Some(Route::Player { .. }) | Some(Route::Settings) => {}
        }
    }

    /// 状态变化落地：横幅与 `state.status` 一起更新。
    ///
    /// 令牌过期是后台任务里发现的（`Local::mark_expired`），不经过刷新也会到达这里
    /// （见 `run_window` 注册的状态监听器）——横幅不必等下一次启动。
    fn apply_status(&self, status: Status) {
        // 会话恢复在线（重新登录 / 刷新成功）：之前失败的海报不再是“坏图”，
        // 清掉失败记录并重新排一次预取（只前 `MAX_PREFETCH` 张，其余在用户滚到
        // 它们时由可见窗口重新上报），否则它们会永远是首字母占位。
        if recovered_session(&self.state.borrow().status, &status) {
            self.images.clear_failures();
            self.prefetch_images(self.current_image_keys());
        }
        // 已经 `Connected` 就说明会话在线了：上一次刷新失败留下的「重试」标记在这里
        // 兜底清掉——后台任务 panic 导致 `RefreshFinished` 永远不来时，也不会一直
        // 卡在「正在重新连接…」（横幅跟着交还给状态本身）。
        if status.is_connected() && self.retrying.get() {
            self.retrying.set(false);
        }
        // 登录成功时挂的一次性提示（密钥环不可用）已被这次状态变化取代。
        self.banner_notice.borrow_mut().take();
        self.state.borrow_mut().status = status;
        // 「重试」在飞时横幅归 `retrying` 管：中途来的状态消息（刷新失败时 `Local`
        // 回写的那条，见 `refresh::failure_status`）不能把「正在重新连接…」提前换回
        // 失败文案，否则用户又看到一个可点的「重试」。
        self.show_banner();
    }

    /// 会话恢复时要重排的预取键（首页 + 库页 + 详情页）。
    ///
    /// 详情页只取「海报 + 背景图 + **当前可见窗口**里的剧照」：`DetailView::image_keys()`
    /// 是整季（200 集 ⇒ 200 张），而 `request_prefetch` 按 [`crate::images::MAX_PREFETCH`]
    /// 截断——直接交整季等于给一个 200 集的季排上 120 张屏幕上根本用不到的剧照，把
    /// 预取名额（1 个，见 `MAX_CONCURRENT_PREFETCH`）全占满。可见窗口里的剧照本来就要
    /// 重试（它们和别的键一样进了失败记录），由 `.slint` 上报的那份窗口负责。
    fn current_image_keys(&self) -> Vec<ImageKey> {
        let window = self.images.visible_scope(ImageScope::Detail);
        let state = self.state.borrow();
        let mut detail_keys = Vec::new();
        if let Some(detail) = state.detail.as_ref() {
            detail_keys.extend(detail.static_image_keys());
            detail_keys.extend(window);
        }
        image_keys(&state.home, state.library.as_ref(), &detail_keys)
    }

    /// 刷新落地时重建当前媒体库视图（按当前排序）并写进界面。
    ///
    /// 不在媒体库页面、或还没打开过任何库时不动，返回 `None`。
    fn rebuild_library_after_refresh(&self) -> Option<LibraryView> {
        let id = {
            let state = self.state.borrow();
            refresh_library_target(&self.app.current_route(), state.library.as_ref())?
        };
        let sort = *self.library_sort.borrow();
        match self.local.library(&id, None, sort) {
            Ok(view) => {
                tracing::info!(
                    library = view.id,
                    sort = view.sort_label,
                    cards = view.cards.len(),
                    "刷新后重建媒体库视图"
                );
                // `set_library` 会按条目 id 保留焦点（见 `nova_ui::rebase_focus`）。
                self.app.set_library(&view);
                Some(view)
            }
            Err(error) => {
                tracing::warn!(%error, "刷新后重建媒体库视图失败");
                None
            }
        }
    }

    fn apply_detail(
        &self,
        generation: u64,
        detail: DetailView,
        series: Option<views::SeriesEpisodes>,
    ) {
        let route = self.app.current_route();
        if !accept_detail(
            *self.detail_generation.borrow(),
            generation,
            route.as_ref(),
            &detail.item_id,
        ) {
            tracing::debug!(
                item = detail.item_id,
                generation,
                ?route,
                "丢弃过期 / 与当前路由不一致的详情结果"
            );
            return;
        }
        if let Some(started) = self.detail_started.borrow_mut().take() {
            Timings::record(&mut self.timings.borrow_mut().detail_network_ms, started);
        }
        // 选集数据进详情视图模型（`DetailView.seasons/episodes`）：必须在取图片键
        // 之前填，集缩略图（`ImageKey::thumb`）才会一起进 Detail scope。
        let mut detail = detail;
        if let Some(series) = series.as_ref() {
            // hero 播放按钮：服务端 NextUp 优先（规则在 `views::hero_play`）。
            let hero = self.local.series_hero_play(&detail.item_id);
            let overlay = self.series_overlay(&detail.item_id);
            views::apply_series_to_detail(&mut detail, series, hero.as_ref(), &overlay);
        }
        // 服务端回灌的详情永远把第一个版本标成选中（`detail_from_item` 的行为），
        // 会把用户在版本下拉里选的那个重置掉。这里补回用户的选择。
        if let Some(selected) = self.selected_source.borrow().clone()
            && detail
                .sources
                .iter()
                .any(|source| source.source_id == selected)
        {
            for source in &mut detail.sources {
                source.selected = source.source_id == selected;
            }
        }
        self.app.set_detail(&detail);
        let mut state = self.state.borrow_mut();
        state.detail = Some(detail);
        state.series = series;
        drop(state);
        // 图片由 `.slint` 的可见窗口上报（`set_detail` 推一档代次）：只请求海报 /
        // 背景图与视口附近那几集的剧照，不再按整季 200 集一次请求。
        self.after_view_applied();
    }

    /// 切季的结果落地。
    ///
    /// 与详情同一道判定（代次 + 路由）：切到别的条目之后晚到的季集不能盖回来。
    /// 落地时同时更新 `state.series` 与**详情视图里的季 / 集**（重贴界面、请求
    /// 新一季的缩略图），并把焦点**停在季选择器上**（旧季的集下标在新季里没有意义；
    /// 但焦点不能跟着数据跳到第一集，那会导致“以为还在原处、一按 Enter 就误播”）。
    fn apply_series(
        &self,
        generation: u64,
        item_id: String,
        season_id: String,
        series: Option<views::SeriesEpisodes>,
    ) {
        let route = self.app.current_route();
        if !accept_detail(
            *self.detail_generation.borrow(),
            generation,
            route.as_ref(),
            &item_id,
        ) {
            tracing::debug!(item = item_id, generation, ?route, "丢弃过期的选集结果");
            return;
        }
        // 第二道：连续点季 1、季 2 时，季 1 晚到的结果不能把 `selected` 改回去。
        if !accept_season(self.season_request.borrow().as_ref(), &item_id, &season_id) {
            tracing::debug!(
                item = item_id,
                season = season_id,
                "丢弃过期（不是最近请求的季）的选集结果"
            );
            return;
        }
        // 切季落地：更新选集数据 + **详情视图里的季 / 集**，然后重贴详情并请求
        // 新一季的缩略图。焦点停在季选择器上（不跟着数据跳到第一集）。
        let mut detail = {
            let mut state = self.state.borrow_mut();
            state.series = series;
            state.detail.clone()
        };
        let Some(series) = self.state.borrow().series.clone() else {
            return;
        };
        let Some(detail_view) = detail.as_mut() else {
            return;
        };
        if detail_view.item_id != item_id {
            return;
        }
        // hero 不跟着选中季走：`series_hero_play` 一律按**整部剧**算
        // （NextUp / 本地规则都只看默认季），切季不会改变它。
        let hero = self.local.series_hero_play(&item_id);
        let overlay = self.series_overlay(&item_id);
        views::apply_series_to_detail(detail_view, &series, hero.as_ref(), &overlay);
        // 切季后焦点**停在季选择器上**（多季时；单季没有选择器，落在第一集）。
        // 不跟着数据跳到第一集：真机上键盘焦点跟走后用户以为还在原处，一按
        // Enter 就误播第一集。选择器滚回视口，`↓` 才进第一集。
        let multi_season = detail_view.seasons.len() > 1;
        let focus = if multi_season {
            1
        } else {
            nova_ui::pages::detail::episode_base(detail_view)
        };
        self.app.set_detail(detail_view);
        self.state.borrow_mut().detail = detail;
        self.app.ui().set_detail_focus(focus as i32);
        if multi_season {
            self.app.ui().invoke_scroll_detail_to_season();
        }
        self.after_view_applied();
    }

    /// 把选集数据写进 `state.series` 与详情视图模型：重贴界面、请求新一季的缩略图。
    ///
    /// 不主动改焦点（切季结果落地停在季选择器上，切季那一刻的缓存快照也不该抢焦点），
    /// 但**焦点落在已经不存在的集行上时要收回来**：切到还没缓存的季时集列表会瞬间
    /// 清空，留下的焦点行在界面上是空的，方向键与 `Enter` 都会落空。
    ///
    /// 条目对不上（路由换了 / 详情还没到）时什么都不贴——包括 `state.series`。
    fn apply_series_data(
        &self,
        item_id: &str,
        series: views::SeriesEpisodes,
    ) -> Option<DetailView> {
        let mut detail = self.state.borrow().detail.clone();
        let Some(view) = detail.as_mut() else {
            // 详情还没读到（缓存为空 / 占位之前）：只记选集数据，等详情到位再由
            // `show_cached_detail` / `apply_series` 贴上去。
            self.state.borrow_mut().series = Some(series);
            return None;
        };
        // 条目对不上（路由换了 / 迟到结果）：`state.series` 也不写，否则调试通道与
        // 退出播放的季恢复会读到别的剧的选区。
        if view.item_id != item_id {
            return None;
        }
        let hero = self.local.series_hero_play(item_id);
        let overlay = self.series_overlay(item_id);
        views::apply_series_to_detail(view, &series, hero.as_ref(), &overlay);
        let applied = view.clone();
        self.app.set_detail(&applied);
        {
            let mut state = self.state.borrow_mut();
            state.series = Some(series);
            state.detail = Some(applied.clone());
        }
        self.clamp_detail_focus(&applied);
        self.after_view_applied();
        Some(applied)
    }

    /// 剧集详情里焦点落在已经不存在的那一行上时收回来。
    ///
    /// 多季时收到季选择器（行 1，选中季的那一刻集列表可能刚被清空）；单季时收到
    /// 最后一行（没有季选择器）。行号口径与 `.slint` / `pages::detail::focus_rows`
    /// 一致，不各算一份。
    fn clamp_detail_focus(&self, detail: &DetailView) {
        let rows = nova_ui::pages::detail::focus_rows(detail).len();
        if rows == 0 {
            return;
        }
        let current = self.app.ui().get_detail_focus().max(0) as usize;
        if current < rows {
            return;
        }
        let focus = if detail.seasons.len() > 1 {
            1
        } else {
            rows - 1
        };
        tracing::debug!(
            item = detail.item_id,
            current,
            rows,
            focus,
            "详情焦点落到已不存在的行上，收回"
        );
        self.app.ui().set_detail_focus(focus as i32);
    }

    /// 一批解码完成的图片：先全部放进 store，最后**只重贴当前路由**的视图一次。
    ///
    /// 以前每收到一张图就把 home / library / detail / search 全量重贴一遍，
    /// 深滚海外电影（4546 张）时 `convert::library_data` 每张图都重建一次整库
    /// 卡片；一批 N 张图现在只重建 1 次（其余页面的视图在切回时由 `set_page` 补上）。
    fn apply_images(&self, images: Vec<(ImageKey, DecodedImage)>) {
        for (key, decoded) in images {
            // 纹理上传属于界面线程：像素转 `slint::Image` 必须在这里做。
            let Some(image) = image_from_decoded(&decoded) else {
                continue;
            };
            self.app.set_image(&key, image);
        }
        // 内存上限：按字节预算淘汰最旧的图，但在屏上的图（各来源可见窗口的并集）
        // 一律保护。被淘汰的键解除"已请求"标记，滚回来时能重新装载。
        let evicted = {
            let protect = self.images.visible_keys();
            self.app.trim_images(&protect, IMAGE_STORE_BUDGET)
        };
        if !evicted.is_empty() {
            tracing::debug!(count = evicted.len(), "图片表超预算，淘汰旧图");
            self.images.forget(&evicted);
        }
        // 只重贴当前路由：离屏页面的模型不在这里重建。
        let route = self.app.current_route();
        let (home, library, detail, search) = {
            let state = self.state.borrow();
            (
                state.home.clone(),
                state.library.clone(),
                state.detail.clone(),
                state.search.clone(),
            )
        };
        match route {
            Some(Route::Home) | None => self.app.set_home(&home),
            Some(Route::Library { .. }) => {
                if let Some(library) = library {
                    self.app.set_library(&library);
                }
            }
            Some(Route::Detail { .. }) | Some(Route::Player { .. }) => {
                if let Some(detail) = detail {
                    self.app.set_detail(&detail);
                }
            }
            Some(Route::Search { .. }) => {
                if let Some(search) = search {
                    self.app.set_search(&search);
                }
            }
            // 设置页的视图由 `set_settings` 贴；这里不重贴（开关是即时模型）。
            Some(Route::Settings) => {}
        }
    }

    /// 页面切换后释放离开页面的图片可见窗口（`set_page` 回调）。
    ///
    /// 不释放的话 `ImageScope::HomeRow(n)` / Library / Search / Detail 的 `visible`
    /// 集合永远停在离开时的值：`is_wanted` 恒为真、排队中的请求不会取消，这些
    /// 键在 `ImageStore::trim` 里永远被当成保护对象。重新进入页面时视图重新上报，
    /// 按磁盘缓存装载（不重复下载）。
    fn release_images_for_page(&self, page: Page) {
        if page != Page::Home {
            self.images.release_home_rows();
            // 预取只在首页有意义；离开时作废排队中的预取（只占 1 个独立名额，
            // 但仍然不该在用户打开大库时继续下载首页的图）。
            self.images.cancel_prefetch();
        }
        if page != Page::Library {
            self.images.release_scope(ImageScope::Library);
        }
        if page != Page::Search {
            self.images.release_scope(ImageScope::Search);
        }
        if page != Page::Detail {
            self.images.release_scope(ImageScope::Detail);
        }
        // 回到详情页（例如从播放页返回）：Detail scope 在离开时被释放了，
        // `nova-ui` 会在 `set_page` 里推一档视图代次，由 `.slint` 按当前滚动位置
        // 重报可见窗口（海报 / 背景图 + 可见集的剧照，`begin_window` 会去重）。
    }

    fn open_detail(&self, item_id: &str) {
        if item_id == STATUS_ITEM_ID {
            return;
        }
        let generation = self.next_detail_generation();
        *self.detail_started.borrow_mut() = Some(std::time::Instant::now());
        self.show_cached_detail(item_id, None);
        // 刮削按需触发：先用缓存贴一屏，再决定要不要问第三方（关闭时一个请求都不发）。
        self.spawn_scrape(item_id, generation);
        self.spawn_detail(item_id.to_owned(), generation);
    }

    /// 用本地缓存装配详情页（含选集与 hero 播放按钮），不联网。
    ///
    /// 入口：`open_detail`（随后再联网刷新），以及退出播放时的
    /// [`Shell::apply_playback_settled`]（回拉的观看状态已写进缓存，或离线时保持原样）。
    fn show_cached_detail(&self, item_id: &str, selected_season: Option<&str>) {
        let started = std::time::Instant::now();
        // 季 / 集同样先从缓存取：离线时详情页只能靠这一份（联网后 `spawn_detail`
        // 会拉季 + 默认季的集再重建）。`selected_season` 非空时保留用户选中的季
        // （退出播放返回 / 重建详情，不能把第 3 季重置成默认季）。
        let series = {
            let read = match selected_season {
                Some(season) => self.local.series_episodes_selected(item_id, Some(season)),
                None => self.local.series_episodes(item_id),
            };
            match read {
                Ok(series) => series,
                Err(error) => {
                    tracing::warn!(%error, "读取选集缓存失败");
                    None
                }
            }
        };
        match self.local.detail(item_id) {
            Ok(Some(mut detail)) => {
                // 缓存路径同样先填选集（离线时选集面板只能靠这份缓存）。
                if let Some(series) = series.as_ref() {
                    let hero = self.local.series_hero_play(&detail.item_id);
                    let overlay = self.series_overlay(&detail.item_id);
                    views::apply_series_to_detail(&mut detail, series, hero.as_ref(), &overlay);
                }
                self.app.set_detail(&detail);
                let mut state = self.state.borrow_mut();
                state.detail = Some(detail);
                state.series = series;
                drop(state);
                Timings::record(&mut self.timings.borrow_mut().detail_cache_ms, started);
                self.after_view_applied();
            }
            Ok(None) => {
                let placeholder = detail_placeholder(item_id);
                self.app.set_detail(&placeholder);
                let mut state = self.state.borrow_mut();
                state.detail = Some(placeholder);
                state.series = series;
            }
            Err(error) => {
                // 缓存读失败时不能留下上一部剧集的季 / 集：详情页已经换成别的
                // 条目（或占位），残留的选集会让 `view` 与选集面板显示错内容。
                let mut state = self.state.borrow_mut();
                state.detail = None;
                state.series = None;
                tracing::warn!(%error, "读取详情缓存失败");
            }
        }
    }

    /// 下一次详情请求的代次。
    fn next_detail_generation(&self) -> u64 {
        let mut generation = self.detail_generation.borrow_mut();
        *generation = generation.wrapping_add(1);
        *generation
    }

    /// 详情页按需联网：`item()` + （可播条目才取）`sources()`，剧集再拉季 +
    /// 默认季的集；全部写回缓存后重建详情与选集视图。
    fn spawn_detail(&self, item_id: String, generation: u64) {
        // 门控读 `Local` 的即时状态（不是 `self.state` 里可能更旧的快照）：
        // 离线时不联网，详情页继续用缓存渲染。
        let Some(provider) = online_provider(&self.local.status(), self.local.provider_dyn())
        else {
            return;
        };
        let local = Arc::clone(&self.local);
        let channel = Arc::clone(&self.channel);
        let warn = Arc::clone(&self.fetch_warn);
        self.runtime.spawn(async move {
            let Some((detail, series)) = fetch_detail_data(provider, &item_id, &local, &warn).await
            else {
                return;
            };
            channel.post(UiMessage::Detail {
                generation,
                view: Box::new(detail),
                series: series.map(Box::new),
            });
        });
    }

    /// 切季：只拉这一季的集并重建选集数据。
    ///
    /// 先用缓存给出一份（选中的季就是调用方点的那一季，离线也有内容），在线时再
    /// `children(季)` 写回缓存重建。失败只写节流 warn，界面保持上一份内容。
    ///
    /// 不推进详情代次：切季不该让在飞的详情 / 播放刷新作废。
    ///
    /// 入口：选集面板的季选择器（`App::on_season_selected` → 这里）。
    fn load_season(self: &Rc<Self>, series_id: &str, season_id: &str) {
        // 选中季的那一刻就把缓存贴上：缓存里有这一季的集就直接显示，没有就**清空**
        // 集列表（面板显示「正在加载…」/ 空态），等拉取结果落地再贴。
        //
        // 以前这里只改 `state.series`、不重贴详情视图：选第 2 季之后界面上「第 2 季」
        // 的标签配着**第 1 季的集**好几秒，这期间按 Enter 还能播到旧季的集（QA 观察）。
        if let Ok(Some(series)) = self
            .local
            .series_episodes_selected(series_id, Some(season_id))
        {
            self.apply_series_data(series_id, series);
        }
        // 记下“最近请求的季”：连续点季 1、季 2 时，季 1 晚到的结果不能把 `selected`
        // 改回去（结果落地时比对，见 [`Shell::apply_series`]）。
        *self.season_request.borrow_mut() = Some((series_id.to_owned(), season_id.to_owned()));
        let Some(provider) = online_provider(&self.local.status(), self.local.provider_dyn())
        else {
            return;
        };
        let generation = *self.detail_generation.borrow();
        let local = Arc::clone(&self.local);
        let channel = Arc::clone(&self.channel);
        let warn = Arc::clone(&self.fetch_warn);
        let series_id = series_id.to_owned();
        let series = ItemId::new(series_id.clone());
        let season_id = season_id.to_owned();
        let season = ItemId::new(season_id.clone());
        self.runtime.spawn(async move {
            // 服务器取样：切季拉取期间切了服务器，写回要整份丢弃。
            let snapshot = local.server_snapshot();
            let Some(episodes) = fetch_children(&provider, &season, &local, &warn).await else {
                return;
            };
            let build = tokio::task::spawn_blocking(
                move || -> Result<Option<views::SeriesEpisodes>, AppError> {
                    // 失败 / 有缺失集时都不删缓存（同 `spawn_detail`）。
                    local.cache_children(
                        snapshot,
                        &season,
                        &episodes.items,
                        children_complete(&season, &episodes),
                    )?;
                    local.series_episodes_selected(series.as_str(), Some(season.as_str()))
                },
            )
            .await;
            match build {
                Ok(Ok(series)) => channel.post(UiMessage::Series {
                    generation,
                    item_id: series_id,
                    season_id,
                    series: series.map(Box::new),
                }),
                Ok(Err(error)) => tracing::warn!(%error, "切季写缓存失败"),
                Err(error) => tracing::warn!(%error, "切季构建任务失败"),
            }
        });
    }

    fn play(self: &Rc<Self>, item_id: &str) {
        // 记下"界面回调真的来了"：`debug_play` 靠它区分生产路径与测试装配。
        self.play_requested.set(true);
        // 起播条目直接用**回调传进来的 id**：nova-ui 的 `play()` 已经按路由纠正过
        // （当前路由是 `Detail{id}` 时用路由里的 id，压 `Player{target}` 之后才回调），
        // 这里再按路由重算只会得到同一个值（以前那个“从播放页路由里取 id”的
        // 校验是循环的，等于没有防线）。
        //
        // 两道防线保证这个 id 是对的：
        // 1. [`accept_detail`]：迟到的详情在写回模型之前就被丢掉，界面不会贴上一部
        //    片子的 `detail.item-id`；
        // 2. nova-ui 的 `play()`：就算界面数据还差一帧没跟上，它也按当前路由纠正
        //    起播条目（体检 R7-D3）。
        if item_id == STATUS_ITEM_ID {
            return;
        }
        // 从详情页起播时记下现场：退出后恢复选中季与焦点（播放页刷新不再写详情）。
        self.remember_playback_return();
        // 偏好只读一次：播放页初始位置与起播的续播位置 / 轨道用**同一份**，
        // 运行中改过偏好时两边不会分叉（体检 R7-D2）。
        let prefs = views::preferences_or_default(&self.local.db);
        // 代次 +1：让还在飞的上一部详情刷新作废。**不再**从播放页顺手刷详情——
        // 剧集播单集时那会把 `state.detail/series` 换成单集（QA R-S4-1）。
        let _ = self.next_detail_generation();
        match self.local.player_with_preferences(item_id, &prefs) {
            Ok(Some(player)) => {
                self.app.set_player(&player);
                self.state.borrow_mut().player = Some(player);
            }
            Ok(None) => {
                let player = PlayerShellView::new("正在加载…");
                self.app.set_player(&player);
                self.state.borrow_mut().player = Some(player);
            }
            Err(error) => tracing::warn!(%error, "读取播放页缓存失败"),
        }
        let post = self.post_handle();
        // 播放时用哪个版本：只认详情页里用户选中的版本（且只在详情 / 播放页上有效）。
        // 离开详情页后那个选择属于上一条内容，带去播下一条是错的。调试通道 `play`
        // 一次性指定的版本优先（`--source` 的等价物），只能影响这一次起播。
        let source = self.pending_source.take().or_else(|| {
            self.selected_source.borrow().clone().filter(|_| {
                matches!(
                    self.app.current_route(),
                    Some(Route::Detail { .. }) | Some(Route::Player { .. })
                )
            })
        });
        let resume = self.pending_resume.take();
        tracing::debug!(?item_id, ?source, ?resume, "开始播放条目");
        self.play_item(item_id, source, resume, prefs, &post);
    }

    /// 记下进入播放时的详情页现场（剧集 id / 选中季 / 焦点）。
    ///
    /// 只在「栈顶是播放页、下面一层是详情页，且详情页数据就是它」时记；从首页 hero
    /// 起播（下面一层是首页）不记，退出时也不会误恢复旧详情。
    fn remember_playback_return(&self) {
        let Some(detail_id) = below_detail_id(&self.app) else {
            *self.playback_return.borrow_mut() = None;
            return;
        };
        let state = self.state.borrow();
        let Some(detail) = state
            .detail
            .as_ref()
            .filter(|detail| detail.item_id == detail_id)
        else {
            drop(state);
            // 详情数据还没跟上（或换片后栈下的详情是另一部）：不要留着旧现场。
            *self.playback_return.borrow_mut() = None;
            return;
        };
        let season = if detail.seasons.len() > 1 {
            state
                .series
                .as_ref()
                .and_then(|series| series.selected.clone())
        } else {
            None
        };
        let focus = self.app.ui().get_detail_focus().max(0) as usize;
        drop(state);
        *self.playback_return.borrow_mut() = Some(PlaybackReturn {
            detail_id,
            season,
            focus,
        });
    }

    /// 设置页视图落地（nova-ui 已经压好路由并切页）。
    ///
    /// 进设置页先清掉上一次的错误：它们描述的是上一次写库 / 写密钥环尝试。
    fn open_settings(&self) {
        *self.settings_error.borrow_mut() = None;
        *self.settings_key_error.borrow_mut() = None;
        self.repaste_settings();
    }

    /// 当前设置页视图（`local` 的开关 / key 口径 + 本层持有的错误文案）。
    fn settings_view(&self) -> SettingsView {
        let mut view = self.local.settings_view();
        view.error = self.settings_error.borrow().clone();
        view.key_error = self.settings_key_error.borrow().clone();
        view.crash_export = self.settings_crash_export.borrow().clone();
        view
    }

    /// 重贴设置页视图（错误文案 / key 状态变化后调）。
    fn repaste_settings(&self) {
        let view = self.settings_view();
        self.app.set_settings(&view);
    }

    /// 这个构建是否内置了 TMDB key（发布包）：内置时 key 区整块不存在。
    fn tmdb_key_is_builtin(&self) -> bool {
        self.local.tmdb_key_source() == crate::tmdb_key::KeySource::Builtin
    }

    /// 保存 TMDB key：形状校验在 UI 线程先做，写密钥环与清缓存都在后台。
    ///
    /// 顺序是硬要求：
    /// 1. 形状不合法 → 一个字节都不写，错误立刻显示（明文不回显、不进日志）；
    /// 2. 合法 → 取序号、把明文包进 `SecretString`，交给 `spawn_blocking` 写密钥环；
    ///    换成**不同的** key 时连清 TMDB 刮削行（连同图片文件）；
    /// 3. 结果经 [`UiMessage::SettingsKey`] 回主线程，按序号落地（见
    ///    [`Local::apply_key_result`]）。
    fn save_tmdb_key(&self, raw: &str) {
        // 内置 key 的构建：设置页连输入框都没实例化（`ui/settings.slint` 的 `if`），
        // 这个回调只是还注册着。直接拒绝——不改 key、不写密钥环、不 purge、不取写序号。
        if self.tmdb_key_is_builtin() {
            tracing::info!("内置 key 的构建：忽略保存 TMDB key 的请求");
            return;
        }
        *self.settings_key_error.borrow_mut() = None;
        if let Err(error) = crate::settings::validate_tmdb_key(raw) {
            tracing::info!("TMDB key 形状不合法，未写入密钥环");
            *self.settings_key_error.borrow_mut() = Some(error);
            self.repaste_settings();
            return;
        }
        let write_seq = self.local.begin_key_write();
        let previous = self.local.tmdb_key().map(SecretString::new);
        // join 失败的分支要保留旧 key（`previous` 本身被 move 进后台任务）。
        let keep = previous.clone();
        let secret = SecretString::new(raw.trim());
        let local = Arc::clone(&self.local);
        let channel = Arc::clone(&self.channel);
        let requested = write_seq;
        self.runtime.spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                // 序号已被更新的请求取代：旧意图作废，不写密钥环。
                if local.key_write_seq() != requested {
                    return None;
                }
                Some(crate::settings::save_key(
                    &local.db,
                    &local.image_cache,
                    local.credentials.as_ref(),
                    previous.as_ref(),
                    secret.expose(),
                ))
            })
            .await;
            let outcome = match result {
                Ok(Some(outcome)) => outcome,
                Ok(None) => return,
                Err(error) => key_task_failed(keep, "保存", &error.to_string()),
            };
            channel.post(UiMessage::SettingsKey(Box::new(SettingsKeyOutcome {
                write_seq,
                outcome,
            })));
        });
    }

    /// 删除 TMDB key：后台删密钥环 + 清 TMDB 缓存，结果同样按序号落地。
    fn delete_tmdb_key(&self) {
        // 同 `save_tmdb_key`：内置 key 不能被删，也就不该 purge 掉 TMDB 缓存。
        if self.tmdb_key_is_builtin() {
            tracing::info!("内置 key 的构建：忽略删除 TMDB key 的请求");
            return;
        }
        *self.settings_key_error.borrow_mut() = None;
        let write_seq = self.local.begin_key_write();
        let local = Arc::clone(&self.local);
        let channel = Arc::clone(&self.channel);
        let requested = write_seq;
        self.runtime.spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                if local.key_write_seq() != requested {
                    return None;
                }
                Some(crate::settings::delete_key(
                    &local.db,
                    &local.image_cache,
                    local.credentials.as_ref(),
                ))
            })
            .await;
            let outcome = match result {
                Ok(Some(outcome)) => outcome,
                Ok(None) => return,
                Err(error) => key_task_failed(None, "删除", &error.to_string()),
            };
            channel.post(UiMessage::SettingsKey(Box::new(SettingsKeyOutcome {
                write_seq,
                outcome,
            })));
        });
    }

    /// 保存 / 删除 key 的后台结果落地：只有最近一次请求算数。
    ///
    /// 落地后重贴设置页与「下面那层路由」的数据：删 / 换 key 已经清掉 TMDB 行，
    /// 详情 / 首页要回到纯服务端内容；重贴前先解除刮削图片的「已请求」标记
    /// （同一个图片键之后可能换成服务端图，照 S3b 的 `apply_scrape_action`）。
    fn apply_key_outcome(&self, write_seq: u64, mut outcome: crate::settings::KeyOutcome) {
        if !self.local.apply_key_result(write_seq, outcome.key.take()) {
            tracing::debug!("丢弃过期 / 乱序的 TMDB key 结果");
            return;
        }
        if outcome.purged_tmdb_rows > 0 {
            tracing::info!(
                rows = outcome.purged_tmdb_rows,
                "删 / 换 TMDB key 后已清理刮削缓存"
            );
        }
        *self.settings_key_error.borrow_mut() = outcome.error;
        if outcome.key_saved {
            // 只有真的写进了密钥环才清空输入框：形状校验失败 / 写密钥环失败时
            // 内容要留着（用户改一个字符就能重试，不用重新粘贴）。
            self.app.clear_settings_key_input();
        }
        self.images.forget(&self.scraped_image_keys());
        self.repaste_settings();
        self.refresh_scrape_views();
    }

    /// 打开一个署名 / 许可链接（https + 白名单由 `settings::open_external` 校验）。
    fn open_credit(&self, url: &str) {
        crate::settings::open_external(url);
    }

    /// 导出本地崩溃日志：写 `<数据目录>/crash/exports/`，成功显示完整路径。
    ///
    /// 不做后台任务：只拼一个几百字节到 1 MiB 的文件，`spawn_blocking` 的调度成本
    /// 比写盘还大，而设置页在写盘期间也不该让用户以为"点了没反应"。失败（没有报告 /
    /// 目录被换成符号链接 / 没有写权限）只回填原因，不伪造路径、不改任何设置。
    fn export_crash_logs(&self) {
        let outcome = crate::crash::export(&self.local.data_dir).map(|outcome| {
            // 日志只记份数：路径是本机信息，界面已经给用户看了。
            tracing::info!(reports = outcome.reports, "已导出本地崩溃日志");
            outcome.path.display().to_string()
        });
        *self.settings_crash_export.borrow_mut() = Some(outcome);
        self.repaste_settings();
    }

    /// 设置页的刮削开关：**运行值立刻生效**，写库在后台。
    ///
    /// 顺序是硬要求：
    /// 1. 先改 `Local` 的即时值并重贴数据——关掉时 overlay 立刻消失（缓存不清）；
    /// 2. 再在后台写 `prefs.scrape_enabled`，结果经 [`UiMessage::Settings`] 回主线程；
    ///    失败时开关回滚到库里的真值，并在页面上显示错误。
    fn toggle_scrape_enabled(&self) {
        let target = !self.local.pref_scrape_enabled();
        self.local.set_scrape_pref(target);
        *self.settings_error.borrow_mut() = None;
        let view = self.settings_view();
        self.app.set_settings(&view);
        self.refresh_scrape_views();
        let write_seq = self.local.begin_scrape_write();
        let local = Arc::clone(&self.local);
        let channel = Arc::clone(&self.channel);
        self.runtime.spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                let persisted = local.persist_scrape_enabled(target);
                // 失败时回滚到**库里的实际值**（不是简单取反：连点两下时真值可能
                // 已经不是上一次的乐观值）。
                let actual = local
                    .db
                    .preferences()
                    .map(|prefs| prefs.scrape_enabled)
                    .unwrap_or(!target);
                (persisted, actual)
            })
            .await;
            let outcome = match result {
                Ok((Ok(()), actual)) => SettingsOutcome {
                    write_seq,
                    pref_scrape_enabled: actual,
                    error: None,
                },
                Ok((Err(error), actual)) => SettingsOutcome {
                    write_seq,
                    pref_scrape_enabled: actual,
                    error: Some(format!("无法保存刮削开关：{error}")),
                },
                Err(error) => SettingsOutcome {
                    write_seq,
                    pref_scrape_enabled: !target,
                    error: Some(format!("保存刮削开关的后台任务失败：{error}")),
                },
            };
            channel.post(UiMessage::Settings(Box::new(outcome)));
        });
    }

    /// 开关写库结果落地：以库里的真值为准重贴开关与数据。
    ///
    /// 只接受最近一次写库请求的结果：连点开关时旧请求可能后到，它的 `actual`
    /// 会把新值盖回去（见 [`Local::apply_scrape_result`]）。
    fn apply_settings(&self, outcome: SettingsOutcome) {
        if !self
            .local
            .apply_scrape_result(outcome.write_seq, outcome.pref_scrape_enabled)
        {
            return;
        }
        *self.settings_error.borrow_mut() = outcome.error;
        let view = self.settings_view();
        self.app.set_settings(&view);
        self.refresh_scrape_views();
    }

    /// 开关切换后重贴**当前（设置页）与之前路由**的数据：关掉时 overlay 立刻消失，
    /// 打开后回到那一页就是补齐后的内容。缓存不动（关开关只是暂停）。
    fn refresh_scrape_views(&self) {
        match self.app.settings_return_route() {
            Some(Route::Home) | None => self.rebuild_home_from_cache(),
            Some(Route::Library { .. }) => {
                if let Some(view) = self.rebuild_library_after_refresh() {
                    self.state.borrow_mut().library = Some(view);
                }
            }
            Some(Route::Search { term }) => {
                if let Ok(view) = self.local.search_view(&term, views::SEARCH_LIMIT) {
                    self.app.set_search(&view);
                    self.state.borrow_mut().search = Some(view);
                }
            }
            Some(Route::Detail { item_id }) => {
                let season = self
                    .state
                    .borrow()
                    .series
                    .as_ref()
                    .and_then(|series| series.selected.clone());
                self.show_cached_detail(&item_id, season.as_deref());
            }
            // 播放页没有缓存视图可重贴：会话已经拿到的直链 / 片源不受刮削缓存
            // 清理影响（删 / 换 key 只影响之后打开详情的显示）。设置页自己的视图由
            // `set_settings` 贴。
            Some(Route::Player { .. }) | Some(Route::Settings) => {}
        }
    }

    fn activate_tab(&self, library_id: &str) {
        let started = std::time::Instant::now();
        // `HOME_TAB_ID` 是「首页」标签：库标签要等刷新完成才出现，没有这个入口
        // 用户进了媒体库就回不到首页。
        //
        // 这里必须**同时切页**：只重建首页数据的话，在媒体库/详情页点「首页」
        // 除了后台数据刷新什么都不会发生（交互扫描会把它记成"死按钮"）。
        if library_id == crate::local::HOME_TAB_ID {
            if let Ok(home) = self.local.home(None) {
                self.app.set_home(&home);
                self.prefetch_images(home.image_keys());
                self.state.borrow_mut().home = home;
            }
            self.app.show_home();
            Timings::record(&mut self.timings.borrow_mut().library_switch_ms, started);
            return;
        }
        let sort = *self.library_sort.borrow();
        match self.local.library(library_id, None, sort) {
            Ok(view) => {
                // 图片由 `open_library` 内部的 `sync_grid_window` 按可见窗口上报。
                let _ = self.app.open_library(&view);
                self.state.borrow_mut().library = Some(view);
            }
            Err(error) => tracing::warn!(%error, "构建媒体库视图失败"),
        }
        Timings::record(&mut self.timings.borrow_mut().library_switch_ms, started);
    }

    /// 排序条：`最近添加 → 标题 A→Z → 标题 Z→A → 年份从新到旧` 循环。
    ///
    /// 只对本地缓存的条目排序并重建视图（离线也必须立刻生效）；数据来自
    /// `Local::library`，它按当前 `library_sort` 排序。
    fn cycle_library_sort(&self) {
        let next = self.library_sort.borrow().next();
        *self.library_sort.borrow_mut() = next;
        let library_id = {
            let state = self.state.borrow();
            state.library.as_ref().map(|view| view.id.clone())
        };
        let Some(library_id) = library_id else {
            tracing::debug!(sort = next.label(), "还没有媒体库视图，排序只记录状态");
            return;
        };
        match self.local.library(&library_id, None, next) {
            Ok(view) => {
                tracing::info!(sort = next.label(), cards = view.cards.len(), "媒体库排序");
                self.app.set_library(&view);
                self.state.borrow_mut().library = Some(view);
            }
            Err(error) => tracing::warn!(%error, "按新排序重建媒体库失败"),
        }
    }

    /// 详情页「我的列表」：写本地库 → 更新视图（持久化，重开详情仍生效）。
    fn toggle_detail_mylist(&self) {
        let Some(mut detail) = self.state.borrow().detail.clone() else {
            return;
        };
        match self.local.toggle_mylist(&detail.item_id) {
            Ok(state) => {
                detail.in_my_list = state;
                self.app.set_detail(&detail);
                self.state.borrow_mut().detail = Some(detail);
            }
            Err(error) => tracing::warn!(%error, "切换「我的列表」失败"),
        }
    }

    /// 选集面板选中某一季：剧集 id 取**当前路由**的详情条目（季回调只带季 id）。
    ///
    /// 路由不是剧集详情（点完季又退出了详情）时什么都不做——不能拿 `state.detail`
    /// 猜一个剧集去切季，那会把另一部剧的集写进视图。
    fn select_season(self: &Rc<Self>, season_id: &str) {
        let series_id = match self.app.current_route() {
            Some(Route::Detail { item_id }) => item_id,
            _ => return,
        };
        self.load_season(&series_id, season_id);
    }

    fn select_source(&self, source_id: &str) {
        let Some(mut detail) = self.state.borrow().detail.clone() else {
            return;
        };
        for source in &mut detail.sources {
            source.selected = source.source_id == source_id;
        }
        *self.selected_source.borrow_mut() = Some(source_id.to_owned());
        self.app.set_detail(&detail);
        self.state.borrow_mut().detail = Some(detail);
    }
}

/// 详情页还没来得及读缓存时先贴的占位（标题「正在加载…」）。
///
/// **必须不可播放**：占位不知道条目类型，`DetailView::default()` 的 `playable` 是
/// `true`，直接拿它会先闪一下能点的「播放」（剧集第一次打开时尤其明显）。真实详情
/// 一到就整页替换。
fn detail_placeholder(item_id: &str) -> DetailView {
    let mut placeholder = DetailView::new(item_id, "正在加载…");
    placeholder.playable = false;
    placeholder
}

fn install_callbacks(shell: &Rc<Shell>) {
    {
        // 图片按可见窗口请求：网格 / 首页行的可见区间变了就补发新进入视口的图。
        let weak = Rc::downgrade(shell);
        shell.app.on_library_images(move |keys| {
            if let Some(shell) = weak.upgrade() {
                shell.request_images(ImageScope::Library, keys.to_vec());
            }
        });
    }
    {
        let weak = Rc::downgrade(shell);
        shell.app.on_search_images(move |keys| {
            if let Some(shell) = weak.upgrade() {
                shell.request_images(ImageScope::Search, keys.to_vec());
            }
        });
    }
    {
        let weak = Rc::downgrade(shell);
        shell.app.on_home_images(move |row, first, count| {
            if let Some(shell) = weak.upgrade() {
                shell.request_home_images(row, first, count);
            }
        });
    }
    {
        // 详情页剧照按可见窗口请求：`.slint` 报可见集区间，上层只把行区间换成
        // 图片键（海报 / 背景图恒在集合里）。
        let weak = Rc::downgrade(shell);
        shell.app.on_detail_images(move |keys| {
            if let Some(shell) = weak.upgrade() {
                shell.request_images(ImageScope::Detail, keys.to_vec());
            }
        });
    }
    {
        // 页面切走：释放离开页面的图片可见窗口（否则这些键永远被当成在屏上的图）。
        let weak = Rc::downgrade(shell);
        shell.app.on_page_changed(move |page| {
            if let Some(shell) = weak.upgrade() {
                shell.release_images_for_page(page);
            }
        });
    }
    {
        let weak = Rc::downgrade(shell);
        shell.app.on_open_detail(move |item_id| {
            if let Some(shell) = weak.upgrade() {
                shell.open_detail(item_id);
            }
        });
    }
    {
        let weak = Rc::downgrade(shell);
        shell.app.on_play(move |item_id| {
            if let Some(shell) = weak.upgrade() {
                shell.play(item_id);
            }
        });
    }
    {
        let weak = Rc::downgrade(shell);
        shell.app.on_tab_activated(move |library_id| {
            if let Some(shell) = weak.upgrade() {
                shell.activate_tab(library_id);
            }
        });
    }
    {
        let weak = Rc::downgrade(shell);
        shell.app.on_source_selected(move |source_id| {
            if let Some(shell) = weak.upgrade() {
                shell.select_source(source_id);
            }
        });
    }
    {
        // 选集面板的季选择器：选中一季 → 切季（缓存立即生效，联网时再拉这一季）。
        let weak = Rc::downgrade(shell);
        shell.app.on_season_selected(move |season_id| {
            if let Some(shell) = weak.upgrade() {
                shell.select_season(season_id);
            }
        });
    }
    {
        // 搜索改为独立结果页：顶栏与搜索页的两个输入框走同一条链路。
        // 输入即切页 + 本地缓存即时出结果，停手 300ms 后再打服务端（防抖 + 代次）。
        let weak = Rc::downgrade(shell);
        shell.app.on_search_changed(move |text| {
            if let Some(shell) = weak.upgrade() {
                shell.begin_search(text, true);
            }
        });
        let weak = Rc::downgrade(shell);
        shell.app.on_search_input(move |text| {
            if let Some(shell) = weak.upgrade() {
                shell.begin_search(text, true);
            }
        });
        let weak = Rc::downgrade(shell);
        shell.app.on_search_submit(move || {
            if let Some(shell) = weak.upgrade() {
                let text = shell.app.search_text();
                shell.begin_search(&text, false);
            }
        });
        let weak = Rc::downgrade(shell);
        shell.app.on_search_retry(move || {
            if let Some(shell) = weak.upgrade() {
                let text = shell.app.search_text();
                shell.begin_search(&text, false);
            }
        });
        let weak = Rc::downgrade(shell);
        shell.app.on_search_clear(move || {
            if let Some(shell) = weak.upgrade() {
                shell.clear_search();
            }
        });
        // 搜索页的「×」（与 Esc 分开）：界面侧（`nova-ui`）已经清空输入框并贴上
        // 空视图，这里只同步本层状态，别让晚到的海报把旧结果重贴回去。
        let weak = Rc::downgrade(shell);
        shell.app.on_search_clear_input(move || {
            if let Some(shell) = weak.upgrade() {
                shell.clear_search_input();
            }
        });
        let weak = Rc::downgrade(shell);
        shell.app.on_search(move || {
            if let Some(shell) = weak.upgrade() {
                // Ctrl+F 在详情页 / 播放页会先切到搜索页（nova-ui 直接打开空查询页）。
                // 上层的搜索镜像也得跟着清掉：否则晚到的图片（`apply_image` 按
                // "仍在搜索页"重贴 `state.search`）会把上一次的旧结果贴回空搜索页。
                if matches!(shell.app.current_route(), Some(Route::Search { .. })) {
                    let view = shell.app.search_view();
                    shell.state.borrow_mut().search = (!view.term.is_empty()).then_some(view);
                }
                tracing::debug!("搜索框已聚焦");
            }
        });
    }
    {
        // 横幅动作按钮。文案与动作一一对应（见 `status::Status::banner_data`）：
        // - 「重试」→ 重新刷新；
        // - 「重新登录」/「换地址」→ 打开添加服务器对话框（已预填最近一次地址）：
        //   前者是输密码，后者是换一台受信任的服务器，但落到界面上都是这个对话框。
        // 未知动作只记日志，不猜：把「重试」以外的一切都当“打开对话框”会让以后
        // 新增的按钮悄悄做错事。
        let weak = Rc::downgrade(shell);
        shell.app.on_banner_action(move || {
            if let Some(shell) = weak.upgrade() {
                let action = shell
                    .app
                    .banner()
                    .and_then(|banner| banner.action_label)
                    .unwrap_or_default();
                match action.as_str() {
                    "重试" => {
                        // 立刻换成「正在重新连接…」并收起按钮；再点 / 键盘 Enter
                        // 无效（刷新在飞时直接返回）。
                        shell.retry_refresh();
                    }
                    "重新登录" | "换地址" => {
                        tracing::info!(action, "横幅动作：打开添加服务器对话框");
                        shell.open_add_server();
                    }
                    other => tracing::warn!(action = other, "未知的横幅动作，忽略"),
                }
            }
        });
    }
    {
        // 空态“连接服务器”/ Ctrl+N：打开对话框（纯界面操作，不阻塞）。
        let weak = Rc::downgrade(shell);
        shell.app.on_connect_server(move || {
            if let Some(shell) = weak.upgrade() {
                shell.open_add_server();
            }
        });
    }
    {
        // 顶栏「设置」：路由 / 切页已由 nova-ui 完成，这里只贴视图。
        let weak = Rc::downgrade(shell);
        shell.app.on_settings_open(move || {
            if let Some(shell) = weak.upgrade() {
                shell.open_settings();
            }
        });
    }
    {
        // 设置页的刮削开关：运行值立刻生效，写库在后台（结果走 UiMessage::Settings）。
        let weak = Rc::downgrade(shell);
        shell.app.on_settings_toggle(move || {
            if let Some(shell) = weak.upgrade() {
                shell.toggle_scrape_enabled();
            }
        });
    }
    {
        // 设置页「保存」：明文只经这一次调用（nova-ui 随后立刻清空输入框）。
        let weak = Rc::downgrade(shell);
        shell.app.on_settings_key_save(move |text| {
            if let Some(shell) = weak.upgrade() {
                shell.save_tmdb_key(text);
            }
        });
    }
    {
        let weak = Rc::downgrade(shell);
        shell.app.on_settings_key_delete(move || {
            if let Some(shell) = weak.upgrade() {
                shell.delete_tmdb_key();
            }
        });
    }
    {
        // 设置页「导出崩溃日志」：本地写盘（0600），成功显示路径、失败显示原因。
        let weak = Rc::downgrade(shell);
        shell.app.on_settings_crash_export(move || {
            if let Some(shell) = weak.upgrade() {
                shell.export_crash_logs();
            }
        });
    }
    {
        // 署名 / 许可链接：白名单与 https 校验在 `settings::open_external` 里。
        let weak = Rc::downgrade(shell);
        shell.app.on_credit_open(move |url| {
            if let Some(shell) = weak.upgrade() {
                shell.open_credit(url);
            }
        });
    }
    {
        // 提交：把表单交给后台连接流程；密码立即包进 SecretString。
        let weak = Rc::downgrade(shell);
        shell
            .app
            .on_add_server_submit(move |address, user, password| {
                if let Some(shell) = weak.upgrade() {
                    shell.submit_add_server(address, user, password);
                }
            });
    }
    {
        shell.app.on_add_server_close(|| {
            tracing::debug!("添加服务器对话框已取消");
        });
    }
    {
        // 排序条：点一下切到下一个排序方式，用本地缓存重建媒体库（不碰 provider）。
        let weak = Rc::downgrade(shell);
        shell.app.on_sort(move || {
            if let Some(shell) = weak.upgrade() {
                shell.cycle_library_sort();
            }
        });
    }
    {
        let weak = Rc::downgrade(shell);
        shell.app.on_detail_my_list_toggle(move || {
            if let Some(shell) = weak.upgrade() {
                shell.toggle_detail_mylist();
            }
        });
    }
    {
        // 刮削纠错：写库在后台线程，完成后经 `UiMessage::ScrapeAction` 回主线程重贴
        // （不持 `State` 借用、也不在借用期间写 slint 属性）。
        let weak = Rc::downgrade(shell);
        shell.app.on_detail_scrape_unmatch(move || {
            if let Some(shell) = weak.upgrade() {
                shell.unmatch_scrape();
            }
        });
    }
    {
        let weak = Rc::downgrade(shell);
        shell.app.on_detail_scrape_rematch(move || {
            if let Some(shell) = weak.upgrade() {
                shell.rematch_scrape();
            }
        });
    }
    {
        shell.app.on_back(|| {
            tracing::debug!("返回上一级（导航栈由 nova-ui 维护）");
        });
    }
    {
        // 字幕安全区：控制层可见时把字幕抬起（`sub-margin-y`），隐藏时归零。
        let weak = Rc::downgrade(shell);
        shell.app.on_player_subtitle_margin(move |margin| {
            if let Some(shell) = weak.upgrade() {
                // 只要最新值：旧的 FIFO 会补跑过期 margin，覆盖 reflow 刚算出的新值。
                shell.set_player_subtitle_margin(margin);
            }
        });
    }

    // ---- 播放控件：全部落到 `PlaybackEngine` ----
    {
        let weak = Rc::downgrade(shell);
        shell.app.on_player_play_pause(move |playing| {
            if let Some(shell) = weak.upgrade() {
                shell.with_player(move |player| player.set_playing(playing));
            }
        });
    }
    {
        let weak = Rc::downgrade(shell);
        shell.app.on_player_seek(move |position| {
            if let Some(shell) = weak.upgrade() {
                shell.with_player(move |player| player.seek(position));
            }
        });
    }
    {
        let weak = Rc::downgrade(shell);
        shell.app.on_player_volume(move |volume| {
            if let Some(shell) = weak.upgrade() {
                shell.with_player(move |player| player.set_volume(volume));
            }
        });
    }
    {
        let weak = Rc::downgrade(shell);
        shell.app.on_player_muted(move |muted| {
            if let Some(shell) = weak.upgrade() {
                shell.with_player(move |player| player.set_muted(muted));
            }
        });
    }
    {
        let weak = Rc::downgrade(shell);
        shell.app.on_player_rate(move |rate| {
            if let Some(shell) = weak.upgrade() {
                shell.with_player(move |player| player.set_rate(rate));
            }
        });
    }
    {
        // 字幕延迟：界面上 ±0.5s 一行一按，引擎侧写 mpv 的 `sub-delay`（可负）。
        let weak = Rc::downgrade(shell);
        shell.app.on_player_subtitle_delay(move |seconds| {
            if let Some(shell) = weak.upgrade() {
                shell.with_player(move |player| player.set_subtitle_delay(seconds));
            }
        });
    }
    {
        let weak = Rc::downgrade(shell);
        shell.app.on_player_audio_track(move |index| {
            if let Some(shell) = weak.upgrade() {
                shell.with_player(move |player| player.select_audio(index));
            }
        });
    }
    {
        let weak = Rc::downgrade(shell);
        shell.app.on_player_subtitle_track(move |index| {
            if let Some(shell) = weak.upgrade() {
                shell.with_player(move |player| player.select_subtitle(index));
            }
        });
    }
    {
        // 「加载外挂字幕…」：异步弹系统文件选择门户（XDG FileChooser），
        // 回执经 `Message::SubtitleFilePicked` 回到主线程；这里**不阻塞**。
        let weak = Rc::downgrade(shell);
        shell.app.on_player_subtitle_file(move || {
            if let Some(shell) = weak.upgrade() {
                shell.with_player(|player| {
                    player.pick_subtitle_file();
                });
            }
        });
    }
    {
        let weak = Rc::downgrade(shell);
        shell.app.on_player_retry(move || {
            if let Some(shell) = weak.upgrade() {
                shell.with_player(Player::retry);
            }
        });
    }
    {
        let weak = Rc::downgrade(shell);
        shell.app.on_player_fullscreen(move |fullscreen| {
            if let Some(shell) = weak.upgrade() {
                // Slint 的窗口全屏；播放器状态由 nova-ui 维护。
                shell.app.ui().window().set_fullscreen(fullscreen);
            }
        });
    }
    {
        // `Esc`：nova-ui 先调本回调（只提交 `Exit`；等待与回拉在后台），然后
        // 自己 `go_back()` 回详情页。
        let weak = Rc::downgrade(shell);
        shell.app.on_player_exit(move |position| {
            if let Some(shell) = weak.upgrade() {
                shell.exit_player(position);
            }
        });
    }
}

/// 页面名（调试回信里用，与 `docs/debugging.md` 的 `route` 说法一致）。
fn page_name(page: nova_ui::Page) -> &'static str {
    match page {
        nova_ui::Page::Home => "home",
        nova_ui::Page::Library => "library",
        nova_ui::Page::Detail => "detail",
        nova_ui::Page::Player => "player",
        nova_ui::Page::Search => "search",
        nova_ui::Page::Settings => "settings",
    }
}

/// 设置页焦点槽 → 控件 id（`view.settings.focus` 用；越界返回 `null`）。
///
/// 槽位与 `SettingsView::focus_rows` 同口径，**由视图模型算**：`0` 刮削开关；有
/// key 区时 `1` Key 输入框、`2` 保存、`3` 删除 key、`4` 返回；内置 key 时 key 区
/// 整块不实例化，返回紧跟开关（`1`），许可链接从 `back_slot() + 1` 起
/// （`settings.credit.i`；越界返回 `null`）。
fn settings_focus_target(index: i32, settings: &nova_ui::SettingsView) -> Option<String> {
    let slot = usize::try_from(index).ok()?;
    if slot == nova_ui::SLOT_SCRAPE_TOGGLE {
        return Some("settings.scrape.toggle".to_owned());
    }
    if settings.key_area_present() {
        match slot {
            nova_ui::SLOT_KEY_INPUT => return Some("settings.key.input".to_owned()),
            nova_ui::SLOT_KEY_SAVE => return Some("settings.key.save".to_owned()),
            nova_ui::SLOT_KEY_DELETE => return Some("settings.key.delete".to_owned()),
            _ => {}
        }
    }
    if slot == settings.back_slot() {
        return Some("settings.back".to_owned());
    }
    if slot == settings.export_slot() {
        return Some("settings.crash.export".to_owned());
    }
    let credit = slot.checked_sub(settings.credits_slot())?;
    (credit < settings.credits.len()).then(|| format!("settings.credit.{credit}"))
}

/// 设置页的调试快照：`settings::debug_json`（本地事实）+ 焦点槽 + 错误文案。
///
/// 两段错误分开给：`error` 是开关写库的，`key_error` 是保存 / 删除 key 的。
fn settings_debug_json(shell: &Shell, ui: &nova_ui::AppWindow) -> serde_json::Value {
    let mut json = crate::settings::debug_json(&shell.local);
    let index = ui.get_settings_focus();
    let target = settings_focus_target(index, &shell.app.settings_view());
    if let Some(object) = json.as_object_mut() {
        object.insert(
            "focus".to_string(),
            serde_json::json!({
                "index": index,
                "target": target,
            }),
        );
        object.insert(
            "error".to_string(),
            serde_json::json!(shell.settings_error.borrow().clone()),
        );
        object.insert(
            "key_error".to_string(),
            serde_json::json!(shell.settings_key_error.borrow().clone()),
        );
        object.insert(
            "crash_export".to_string(),
            serde_json::json!(shell.settings_crash_export.borrow().clone()),
        );
    }
    json
}

/// 一个目标 → 调试回信里的 JSON（字段名与任务书一致：`w` / `h`）。
fn target_json(target: &TargetInfo) -> serde_json::Value {
    serde_json::json!({
        "id": target.id,
        "kind": target.kind,
        "label": target.label,
        "x": target.x,
        "y": target.y,
        "w": target.width,
        "h": target.height,
    })
}

/// `view.player` 的当前轨道探针：选中项的引擎编号（mpv 的 `aid` / `sid`）与标签。
///
/// `null` 表示没有选中（字幕“关闭”）或引擎还没枚举到轨道。以前选择状态只能
/// 从菜单行 label 猜，“字幕轨再进同一部片是否保留”没法直接验证（体检第四轮）。
fn selected_track_probe(tracks: &[TrackItem]) -> serde_json::Value {
    match tracks.iter().find(|track| track.selected) {
        Some(track) => serde_json::json!({
            "index": track.index,
            "label": track.label,
        }),
        None => serde_json::Value::Null,
    }
}

/// `view.dialog`：添加服务器对话框的探针。
///
/// 密码**只给长度**（按字符数，不是字节数）：回包会进脚本与日志，回显明文
/// 等于把凭据写出去。
fn dialog_probe(
    open: bool,
    address: &str,
    user: &str,
    password: &str,
    error: &str,
) -> serde_json::Value {
    serde_json::json!({
        "open": open,
        "address": address,
        "user": user,
        "password_len": password.chars().count(),
        "error": error,
    })
}

/// 调试命令里的键名 → Slint 的按键文本。
///
/// 命名键之外只接受**单个字符**（`"k"` / `"m"` / `"沙"` 这类）。
fn key_event_text(name: &str) -> Option<slint::SharedString> {
    let named = match name {
        "Enter" | "Return" => Some(Key::Return),
        "Escape" | "Esc" => Some(Key::Escape),
        "Left" | "LeftArrow" => Some(Key::LeftArrow),
        "Right" | "RightArrow" => Some(Key::RightArrow),
        "Up" | "UpArrow" => Some(Key::UpArrow),
        "Down" | "DownArrow" => Some(Key::DownArrow),
        "Space" => Some(Key::Space),
        "Tab" => Some(Key::Tab),
        "Backspace" => Some(Key::Backspace),
        _ => None,
    };
    if let Some(key) = named {
        return Some(key.into());
    }
    let mut characters = name.chars();
    match (characters.next(), characters.next()) {
        (Some(character), None) => Some(character.to_string().into()),
        _ => None,
    }
}

/// 调试通道的命令执行入口（在 UI 线程上被调用）。
fn request_images(
    images: &Arc<ImageService>,
    local: &Arc<Local>,
    scope: ImageScope,
    keys: Vec<ImageKey>,
    runtime: &Handle,
    channel: &Arc<UiChannel>,
) {
    let deliver_channel = Arc::clone(channel);
    images.request_window(local, scope, &keys, runtime, move |key, decoded| {
        deliver_channel.post(UiMessage::Image { key, decoded });
    });
}

fn prefetch_images(
    images: &Arc<ImageService>,
    local: &Arc<Local>,
    keys: Vec<ImageKey>,
    runtime: &Handle,
    channel: &Arc<UiChannel>,
) {
    let deliver_channel = Arc::clone(channel);
    images.request_prefetch(local, keys, runtime, move |key, decoded| {
        deliver_channel.post(UiMessage::Image { key, decoded });
    });
}

/// 从「正在刮」集合里移除条目（任务结束、取消或提前返回都算）。
struct InflightGuard {
    set: Arc<Mutex<HashSet<String>>>,
    key: String,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        lock(&self.set).remove(&self.key);
    }
}

/// 后台刮一条，并把结果（或者“被跳过”）投回主线程。
///
/// 这是窗口模式下唯一的刮削任务构造点：拿到并发名额后再问一次当前状态，
/// 结果由 [`UiMessage::Scrape`] 在主线程落地（代次 / 路由判定在那边做）。
#[allow(clippy::too_many_arguments)]
fn spawn_scrape_task(
    runtime: &Handle,
    local: &Arc<Local>,
    channel: &Arc<UiChannel>,
    permits: Arc<tokio::sync::Semaphore>,
    inflight: Arc<Mutex<HashSet<String>>>,
    item: MediaItem,
    generation: u64,
    needs_stills: bool,
) {
    // 同一条目同时只刮一次：慢补与「打开详情」会各自算一次计划，命中同一部片时
    // 不该为它发两遍请求（第三方限流下尤其浪费）。
    let item_key = item.id.as_str().to_owned();
    {
        let mut set = lock(&inflight);
        if !set.insert(item_key.clone()) {
            return;
        }
    }
    let local = Arc::clone(local);
    let channel = Arc::clone(channel);
    runtime.spawn(async move {
        let _inflight = InflightGuard {
            set: inflight,
            key: item_key,
        };
        let Ok(_permit) = permits.acquire().await else {
            return;
        };
        let Some(server) = local.server() else {
            return;
        };
        let settings = local.scrape_settings();
        if !settings.enabled {
            return;
        }
        let now = nova_storage::unix_now();
        let Some(outcome) = scrape::scrape_item(
            &local.db,
            &server.info.id,
            &item,
            &settings,
            now,
            needs_stills,
        )
        .await
        else {
            return;
        };
        channel.post(UiMessage::Scrape {
            generation,
            item_id: outcome.item_id.as_str().to_owned(),
        });
    });
}

/// 只读数据查询的统一回包（`Result` → JSON）。
fn debug_reply(result: Result<serde_json::Value, String>) -> serde_json::Value {
    match result {
        Ok(value) => value,
        Err(error) => serde_json::json!({ "ok": false, "error": error }),
    }
}

/// 指标回包里的视频像素尺寸（mpv 的 `video-params`，`metrics` 平铺成 `width` / `height`）。
///
/// 它定的是画面在窗口里的矩形（[`crate::player::gl::video_picture_rect`]）：只有视频区的
/// 亮度统计才分得清“有画面”与“只剩界面文字”。
fn video_size_of(metrics: &serde_json::Value) -> Option<(u32, u32)> {
    let width = metrics.get("width").and_then(serde_json::Value::as_u64)?;
    let height = metrics.get("height").and_then(serde_json::Value::as_u64)?;
    let width = u32::try_from(width).ok()?;
    let height = u32::try_from(height).ok()?;
    (width > 0 && height > 0).then_some((width, height))
}

/// 一帧像素的统计（视频区亮度 / 方差 / 是否像真实画面）。
///
/// 统计范围是 `frame.regions` 里那两块（视频画面垂直中间一半的左右两翼），不是整窗：
/// 整窗统计会把控制层的标题 / 按钮文字算成画面。
fn frame_json(frame: &player::gl::Frame, video: Option<(u32, u32)>) -> serde_json::Value {
    let stats = frame.video_stats(video);
    serde_json::json!({
        "width": frame.width,
        "height": frame.height,
        "mean_luma": stats.mean_luma,
        "variance": stats.variance,
        "looks_like_video": stats.looks_like_video(),
        "regions": frame.video_regions(video).map(player::gl::Region::to_json),
    })
}

/// `metrics` 的回包：指标字段平铺，另加一帧画面（只统计视频区）的亮度。
fn metrics_reply(
    metrics: Option<serde_json::Value>,
    frame: Option<&player::gl::Frame>,
) -> serde_json::Value {
    let mut value = metrics.unwrap_or_else(player::metrics::empty_metrics);
    // 视频尺寸就在同一份指标里（`width` / `height`）：没有会话 / 还没出画时是 null，
    // 那就退回整窗的中间区域，照样不把控制层算进去。
    let video = video_size_of(&value);
    if let Some(object) = value.as_object_mut() {
        object.insert("ok".to_owned(), serde_json::json!(true));
        object.insert(
            "frame".to_owned(),
            frame
                .map(|frame| frame_json(frame, video))
                .unwrap_or(serde_json::Value::Null),
        );
    }
    value
}

/// `capture` 的终局：回读那一拍取指标 → 按旧工具阈值判定 → 可选写 PNG。
fn finish_capture(
    policy: &player::capture::Policy,
    metrics: &serde_json::Value,
    frame: &player::gl::Frame,
    path: Option<std::path::PathBuf>,
) -> serde_json::Value {
    let number = |key: &str| metrics.get(key).and_then(|value| value.as_u64());
    let position = std::time::Duration::from_millis(number("position_ms").unwrap_or(0));
    let duration = number("duration_ms").map(std::time::Duration::from_millis);
    // `first_frame_ms` 是**浮点**（`metrics` 用 `latency.as_secs_f64() * 1000.0` 输出，
    // 真机上就是 `2907.6` 这种）。用 `as_u64()` 读会得到 `None`，判定落到
    // `first_frame_s = -1.0`（“未知”）而**永远**判失败。按 f64 读，与输出口径一致。
    let first_frame = metrics
        .get("first_frame_ms")
        .and_then(serde_json::Value::as_f64)
        .filter(|ms| ms.is_finite() && *ms >= 0.0)
        .map(|ms| std::time::Duration::from_secs_f64(ms / 1000.0));
    let advance = std::time::Duration::from_millis(number("advance_ms").unwrap_or(0));
    let wall = std::time::Duration::from_millis(number("first_frame_at_ms").unwrap_or(0));
    let sample = player::capture::Sample {
        position,
        duration,
        first_frame,
        advance,
        wall,
        frames: number("rendered_frames").unwrap_or(0),
        // 丢帧要看两侧：显示侧（`frame-drop-count`）与解码器侧
        // （`decoder-frame-drop-count`）。只算显示侧时，解码器来不及的会话会报
        // "0 丢帧"通过验收，但画面其实在卡。
        dropped: number("frame_drop_count")
            .unwrap_or(0)
            .saturating_add(number("decoder_frame_drop_count").unwrap_or(0)),
        hwdec: metrics
            .get("hwdec_active")
            .and_then(|value| value.as_str())
            .unwrap_or("no")
            .to_owned(),
        // 只看视频区：整窗统计会把控制层文字当成画面（见 `PixelStats::looks_like_video`）。
        stats: frame.video_stats(video_size_of(metrics)),
        window: (frame.width, frame.height),
        // 线路吞吐：与 `metrics.net` 同一份数据，取**峰值**速度（单次采样是 1 秒窗口的
        // 瞬时值，首秒小样本会把快线判成吞吐不够）。读不到峰值时退回当前速度；
        // 两者都读不到就是 `None`，判定报 null。
        peak_speed_bps: net_field(metrics, "peak_speed_bps")
            .or_else(|| net_field(metrics, "speed_bps"))
            .and_then(|value| value.as_u64()),
        bitrate_bps: net_field(metrics, "bitrate_bps").and_then(|value| value.as_u64()),
    };
    let outcome = player::capture::judge(policy, &sample);
    let mut saved = None;
    if let Some(path) = &path {
        match player::gl::write_png(path, frame) {
            Ok(()) => saved = Some(path.display().to_string()),
            Err(error) => tracing::warn!(%error, "capture 的 PNG 写盘失败"),
        }
    }
    let mut value = metrics.clone();
    if let Some(object) = value.as_object_mut() {
        object.insert("ok".to_owned(), serde_json::json!(true));
        object.insert(
            "frame".to_owned(),
            frame_json(frame, video_size_of(metrics)),
        );
        object.insert("capture".to_owned(), outcome.to_json());
        object.insert(
            "path".to_owned(),
            saved
                .map(serde_json::Value::String)
                .unwrap_or(serde_json::Value::Null),
        );
    }
    value
}

/// 取 `metrics.net` 里的一个字段（没有 `net` / 没有这个键时 `None`）。
fn net_field<'a>(metrics: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    metrics
        .get("net")?
        .get(key)
        .filter(|value| !value.is_null())
}

/// 刷新结果摘要（调试通道 `refresh` 的回包；不包含任何地址 / 令牌）。
fn report_json(report: &refresh::RefreshReport) -> serde_json::Value {
    serde_json::json!({
        "status": report.status.headline(),
        "connected": report.status.is_connected(),
        "libraries": report.libraries.len(),
        "libraries_detail": report.libraries.iter().map(|library| serde_json::json!({
            "id": library.id.as_str(),
            "name": library.name,
            "kind": library.kind,
        })).collect::<Vec<_>>(),
        "item_count": report.item_count,
        "synced": report.synced.iter().map(|sync| serde_json::json!({
            "library": sync.library.as_str(),
            "name": sync.name,
            "total": sync.total,
            "cached": sync.cached,
            "removed": sync.removed,
            "complete": sync.complete,
        })).collect::<Vec<_>>(),
    })
}

/// 首页 + 库页 + 调用点指定的详情键（详情页的键由 [`Shell::current_image_keys`] 定）。
///
/// 详情页不直接要 [`DetailView::image_keys()`]：那是整季的剧照，只适合「一次拿全」
/// 的场景（快照 / forget 刮削键），不适合预取。
fn image_keys(
    home: &HomeView,
    library: Option<&LibraryView>,
    detail_keys: &[ImageKey],
) -> Vec<ImageKey> {
    let mut keys = home.image_keys();
    if let Some(library) = library {
        keys.extend(library.image_keys());
    }
    keys.extend(detail_keys.iter().cloned());
    let mut seen = HashSet::new();
    keys.retain(|key| seen.insert(key.clone()));
    keys
}

/// `{"cmd":"view"}` 的回包：当前页面 / 状态 / 焦点 / 几何 / 播放 / 设置 / 对话框探针。
///
/// 顶层逐项 `Map::insert`、每块由自己的函数构造。以前这里是一个巨大的
/// `serde_json::json!` 字面量：`json!` 按值的嵌套层数递归展开，十几块嵌套对象叠在
/// 一起就顶到宏的递归上限（`lib.rs` 曾为此挂着 `#![recursion_limit = "256"]`）。
/// 拆开之后每块只有两三层，默认的 128 层够用。
fn debug_view_json(shell: &Shell) -> serde_json::Value {
    let state = shell.state.borrow();
    let route = shell.app.current_route();
    let ui = shell.app.ui();
    let mut view = serde_json::Map::new();
    view.insert("ok".to_owned(), serde_json::Value::Bool(true));
    // 当前页面名（`home` / `library` / `detail` / `player` / `search` / `settings`，
    // 与 `targets` 回包的 `page` 同口径）。
    view.insert(
        "page".to_owned(),
        serde_json::json!(page_name(shell.app.page())),
    );
    view.insert("route".to_owned(), serde_json::json!(format!("{route:?}")));
    view.insert(
        "status".to_owned(),
        serde_json::json!(format!("{:?}", state.status)),
    );
    // 状态的人话版本（原 `--print-view` 的 `status:` / `hint:` 两行）：
    // 横幅上显示的标题与下一步提示，脚本不用再解析 `Debug` 输出。
    view.insert(
        "status_headline".to_owned(),
        serde_json::json!(state.status.headline()),
    );
    view.insert(
        "status_hint".to_owned(),
        serde_json::json!(state.status.hint()),
    );
    // 刷新是否在飞（启动后的后台刷新、调试通道 `refresh`、横幅上的「重试」都算）：
    // “界面上看不出正在刷新”的取证就靠它。`retrying` 只是其中「用户点了重试」那
    // 一段：此时横幅是“正在重新连接…”、没有动作按钮。
    view.insert(
        "refreshing".to_owned(),
        serde_json::json!(shell.refresh_running()),
    );
    view.insert(
        "retrying".to_owned(),
        serde_json::json!(shell.retrying.get()),
    );
    // 横幅实际渲染成什么（文案 + 动作按钮；空字符串 = 没有按钮）。
    view.insert("banner".to_owned(), banner_probe(ui));
    // 当前页焦点索引（键盘导航后在真机上验证焦点落点）。
    view.insert(
        "focus".to_owned(),
        serde_json::json!(shell.app.focus_index()),
    );
    // `focus` 是 Rust 侧的镜像；`focus_ui` 是 `.slint` 属性（悬停会直接改它——
    // R2-3 的"方向键从悬停卡继续"靠 UI 侧为准）。
    view.insert(
        "focus_ui".to_owned(),
        serde_json::json!([
            ui.get_home_focus(),
            ui.get_library_focus(),
            ui.get_detail_focus(),
            ui.get_search_focus(),
        ]),
    );
    view.insert(
        "nav_active".to_owned(),
        serde_json::json!(ui.get_nav_active()),
    );
    // 键盘焦点层（体检 R2-2b）：`content` / `hero` / `navbar` / `banner`。纯键盘 / 遥控器能不能
    // 到顶栏、hero 按钮与横幅动作，就靠它 + `nav_focus` / `banner_focus` 在真机上验证；`nav_focus`：
    // 0..标签数-1 = 库标签，标签数 = 搜索按钮，-1 = 不在顶栏。
    view.insert(
        "focus_layer".to_owned(),
        serde_json::json!(shell.app.focus_layer().name()),
    );
    view.insert(
        "nav_focus".to_owned(),
        serde_json::json!(ui.get_nav_focus()),
    );
    // 横幅动作按钮的焦点槽（0 = 那个按钮，-1 = 不在横幅层）；只在
    // `focus_layer == "banner"` 时非负。目标本身看 `targets` 里的 `banner.action`。
    view.insert(
        "banner_focus".to_owned(),
        serde_json::json!(ui.get_banner_focus()),
    );
    // hero 按钮行的焦点（0 = 播放、1 = 更多信息）；只在 `focus_layer == "hero"` 时
    // 有意义。
    view.insert(
        "hero_focus".to_owned(),
        serde_json::json!(ui.get_hero_focus()),
    );
    view.insert(
        "nav_tabs".to_owned(),
        serde_json::json!(ui.get_debug_nav_tabs()),
    );
    // 顶栏搜索框是否真的拿到了焦点（Ctrl+F / 点击搜索后的交接态）。
    // 以前只能靠输入字符是否落到框里间接判断（体检第二、三轮）。
    view.insert(
        "search_focused".to_owned(),
        serde_json::json!(ui.get_search_focused()),
    );
    view.insert("library_geometry".to_owned(), library_geometry(ui));
    view.insert("search_geometry".to_owned(), search_geometry(ui));
    view.insert("nav_geometry".to_owned(), nav_geometry(ui));
    view.insert(
        "detail_drop_open".to_owned(),
        serde_json::json!(ui.get_detail_drop_open()),
    );
    view.insert("home_geometry".to_owned(), home_geometry(ui));
    view.insert("home".to_owned(), home_probe(&state));
    view.insert("library".to_owned(), library_probe(&state));
    view.insert("detail".to_owned(), detail_probe(shell, &state, ui));
    view.insert("detail_geometry".to_owned(), detail_geometry(ui));
    view.insert("search".to_owned(), search_probe(&state));
    view.insert("player".to_owned(), player_probe(shell, ui));
    // 设置页：开关的两个口径 + 调试覆盖 + TMDB key 状态 + 凭证后端 +
    // 许可链接 + 焦点槽（下标 + 控件 id）+ 错误文案。**永不输出 key
    // 本身**：只有 `tmdb_key_set`（`settings::debug_json` 只给这些字段）。
    view.insert("settings".to_owned(), settings_debug_json(shell, ui));
    // 「添加服务器」对话框：密码只给长度，不回显明文。
    view.insert(
        "dialog".to_owned(),
        dialog_probe(
            ui.get_add_server_open(),
            ui.get_add_server_address().as_str(),
            ui.get_add_server_user().as_str(),
            ui.get_add_server_password().as_str(),
            ui.get_add_server_error().as_str(),
        ),
    );
    serde_json::Value::Object(view)
}

/// 横幅探针：文案 + 动作按钮标签（空字符串 = 没有按钮）。
fn banner_probe(ui: &AppWindow) -> serde_json::Value {
    serde_json::json!({
        "visible": ui.get_banner_visible(),
        "text": ui.get_banner_text().to_string(),
        "action": ui.get_banner_action_label().to_string(),
    })
}

/// 详情页几何探针（`ui/detail.slint` 的 `probe-*` → `AppWindow.detail-*`）：
/// `body_y + body_height + 112 ≈ backdrop_height` 就是"内容块叠在 hero 下半部"，
/// 详见 `tests/detail_layout.rs` 与 docs/ui-netflix-1to1.md §7。
fn detail_geometry(ui: &AppWindow) -> serde_json::Value {
    serde_json::json!({
        "body_y": ui.get_detail_body_y(),
        "body_height": ui.get_detail_body_height(),
        "backdrop_height": ui.get_detail_backdrop_height(),
        "title_top": ui.get_detail_title_top(),
        "title_bottom": ui.get_detail_title_bottom(),
        "overview_top": ui.get_detail_overview_top(),
        "overview_bottom": ui.get_detail_overview_bottom(),
        "buttons_top": ui.get_detail_buttons_top(),
        "buttons_bottom": ui.get_detail_buttons_bottom(),
    })
}

/// 网格滚动 / 焦点卡几何（`ui/library.slint` 的 `probe-*`）：验证"方向键移动焦点后
/// 网格自动滚动、焦点卡完全可见、有放大指示"。`focus_top/bottom` 是**视口相对**
/// 坐标（内容坐标 + `scroll_y`，体检 R3-2），所以"焦点卡在视口内"就是
/// `0 <= top && bottom <= viewport_h`，不用再换算。
fn library_geometry(ui: &AppWindow) -> serde_json::Value {
    serde_json::json!({
        "scroll_y": ui.get_library_scroll_y(),
        "viewport_h": ui.get_library_viewport_h(),
        "focus_top": ui.get_library_focus_top(),
        "focus_bottom": ui.get_library_focus_bottom(),
        "zoom_on": ui.get_library_zoom_on(),
    })
}

/// 搜索结果的同一组几何（`ui/search.slint` 的 `probe-*`）。
fn search_geometry(ui: &AppWindow) -> serde_json::Value {
    serde_json::json!({
        "scroll_y": ui.get_search_scroll_y(),
        "viewport_h": ui.get_search_viewport_h(),
        "focus_top": ui.get_search_focus_top(),
        "focus_bottom": ui.get_search_focus_bottom(),
        "zoom_on": ui.get_search_zoom_on(),
    })
}

/// 顶栏键盘焦点的几何（`navbar.slint` 的 `probe-*`）：窄窗口下焦点移到被截断的
/// 标签上时，`focus_tab_left/right` 必须落在 `0..tabs_viewport_w` 里，
/// `tabs_scroll_x` 变成非 0。
fn nav_geometry(ui: &AppWindow) -> serde_json::Value {
    serde_json::json!({
        "focus_tab_left": ui.get_nav_focus_tab_left(),
        "focus_tab_right": ui.get_nav_focus_tab_right(),
        "tabs_viewport_w": ui.get_nav_tabs_viewport_w(),
        "tabs_scroll_x": ui.get_nav_tabs_scroll_x(),
    })
}

/// 首页整页滚动 / 继续观看行放大（`ui/home.slint` 的 `scroll-y` / `row0-zoom-on`）：
/// 验证滚轮真的滚了、悬停真的打开了放大层。
fn home_geometry(ui: &AppWindow) -> serde_json::Value {
    serde_json::json!({
        "scroll_y": ui.get_home_scroll_y(),
        "row0_zoom_on": ui.get_row0_zoom_on(),
        // 键盘焦点行 / 焦点卡（体检 R2-2：首页纵向 + 行内横向跟随）。
        // `focus_top/bottom`（纵向）与 `focus_left/right`（焦点行自己的横向视口）都是
        // **视口相对**坐标（体检 R3-2）：纵向加外层 `content-y`，横向加该行
        // `content-x`。所以"焦点卡在视口内"就是 `0 <= top && bottom <= viewport_h`
        // （横向同理，上限换 `row_viewport_w`）；`scroll_y` / `row_scroll_x` 只报滚动
        // 偏移。
        "viewport_h": ui.get_home_viewport_h(),
        "focus_top": ui.get_home_focus_top(),
        "focus_bottom": ui.get_home_focus_bottom(),
        "row_scroll_x": ui.get_home_row_scroll_x(),
        "row_viewport_w": ui.get_home_row_viewport_w(),
        "focus_left": ui.get_home_focus_left(),
        "focus_right": ui.get_home_focus_right(),
    })
}

/// 首页探针：hero、两行的数量与标题（原 `--print-view` 打的是逐条标题；
/// 摘要只给数量时"首页为什么少了一部片"还得另找工具，这里一并给出）、标签。
fn home_probe(state: &UiState) -> serde_json::Value {
    serde_json::json!({
        "hero": state.home.hero.as_ref().map(|card| card.title.clone()),
        "hero_item": state.home.hero.as_ref().map(|card| card.item_id.clone()),
        "hero_overview_len": state.home.hero.as_ref()
            .and_then(|card| card.overview.as_ref())
            .map(|text| text.chars().count())
            .unwrap_or(0),
        "recent": state.home.recently_added.len(),
        "continue": state.home.continue_watching.len(),
        "continue_titles": state.home.continue_watching.iter()
            .map(|card| card.title.clone()).collect::<Vec<_>>(),
        "recent_titles": state.home.recently_added.iter()
            .map(|card| card.title.clone()).collect::<Vec<_>>(),
        "tabs": state.home.library_tabs.iter().map(|tab| tab.title.clone()).collect::<Vec<_>>(),
    })
}

/// 媒体库页探针（没打开过库时为 `null`）。
fn library_probe(state: &UiState) -> serde_json::Value {
    state
        .library
        .as_ref()
        .map(|view| {
            serde_json::json!({
                "title": view.title,
                "count": view.cards.len(),
                "current_tab": view.current_tab,
                "sort": view.sort_label,
                "first": view.cards.first().map(|card| card.title.clone()),
            })
        })
        .unwrap_or(serde_json::Value::Null)
}

/// 详情页探针（不在详情页时为 `null`）：hero 播放目标、选集、版本、刮削。
fn detail_probe(shell: &Shell, state: &UiState, ui: &AppWindow) -> serde_json::Value {
    let Some(view) = state.detail.as_ref() else {
        return serde_json::Value::Null;
    };
    serde_json::json!({
        "item": view.item_id,
        "title": view.title,
        // hero 播放按钮：起播条目（剧集是下一集的 id，电影是自身）与
        // 文案（`"播放 第1季第1集"` / `"继续 第1季第2集"`）。真机核对
        // 「打开剧集详情时按钮指向的是哪一集」用它。
        "play_target": view.play_target,
        "play_label": view.play_label,
        "playable": view.playable,
        // hero 的播放目标从哪来：`next_up`（服务端 NextUp）/
        // `local`（拿不到结论或服务端回空列表 → 本地规则）。
        // 真机核对“hero 到底按哪个口径算”用它。
        "play_source": shell.local.series_hero_play(&view.item_id)
            .map(|play| play.source.as_str()),
        // 是否已在「我的列表」（以界面属性为准：切换是即时生效的）。
        "in_my_list": ui.get_detail_in_my_list(),
        // 选集数据（剧集）：季号 + 每季集数、默认（选中）季、集数。
        // 与下面的 `episodes`（面板实际渲染的集）配套做真机核对。
        "seasons": state.series.as_ref().map(|series| series.seasons.iter()
            .map(|season| serde_json::json!({
                "index": season.index_number,
                "episodes": season.episode_count,
            }))
            .collect::<Vec<_>>())
            .unwrap_or_default(),
        "selected_season": state.series.as_ref().and_then(|series| series.selected_index),
        // 季菜单的展开态 / 光标位置（纯 `.slint` 局部状态，`view` 读即时属性）。
        // 真机核对“切季后焦点停在季选择器上”“Enter 重新打开菜单”用它。
        "season_open": ui.get_detail_season_open(),
        "season_cursor": ui.get_detail_season_cursor(),
        "episodes_count": state.series.as_ref().map(|series| series.episodes.len()).unwrap_or(0),
        // 选集面板实际渲染出来的集（id / 集号 / 进度）：核对"点第 3 集
        // 播的是第 3 集"与"进度条只在 progress > 0 时出现"用。
        "episodes": view.episodes.iter().map(|episode| serde_json::json!({
            "id": episode.item_id,
            "number": episode.number_label,
            "progress": episode.progress,
        })).collect::<Vec<_>>(),
        // 版本下拉：谁被选中（验证"选了版本再去播"是否真的生效）。
        "sources": view.sources.iter().map(|source| serde_json::json!({
            "id": source.source_id,
            "label": source.title,
            "selected": source.selected,
        })).collect::<Vec<_>>(),
        // 客户端刮削：开关 / 覆盖 / 解除匹配 / 各来源状态 / 实际补到
        // 哪些字段 / 署名行（S3a 起可用，S3b 只往里填 buttons）。
        "scrape": shell.local.server().map(|server| scrape::debug_json(
            &shell.local.db,
            &server.info.id,
            &shell.local.scrape_settings(),
            shell.local.scrape_override(),
            view,
        )),
    })
}

/// 搜索页探针（不在搜索页时为 `null`）。
fn search_probe(state: &UiState) -> serde_json::Value {
    state
        .search
        .as_ref()
        .map(|view| {
            serde_json::json!({
                "term": view.term,
                "state": format!("{:?}", view.state),
                "count": view.cards.len(),
                "total": view.total,
            })
        })
        .unwrap_or(serde_json::Value::Null)
}

/// 播放页探针（没有播放器时为 `null`）。
///
/// 用**即时**视图，不要读 `state.player`：后者受 `VIEW_INTERVAL` 节流，会把
/// "正在播放"读成"暂停"，据它下结论会得到完全相反的判断。以前 `view` 读不到它，
/// "点播放器按钮到底有没有生效"没法在运行中的进程里验证（审计里专门指出过）。
fn player_probe(shell: &Shell, ui: &AppWindow) -> serde_json::Value {
    let Some(view) = shell.live_player_view() else {
        return serde_json::Value::Null;
    };
    serde_json::json!({
        "playing": view.playing,
        "buffering": view.buffering,
        "volume": view.volume,
        "muted": view.muted,
        "rate": view.rate,
        "subtitle_delay": view.subtitle_delay,
        "audio_menu": view.audio_menu_open,
        "subtitle_menu": view.subtitle_menu_open,
        "position_ms": view.position.as_millis() as u64,
        "ended": view.ended,
        // 控制层当前是否可见（体检 R9-C5：控制层隐藏 / 可见两条 Enter 路径）。
        // 隐藏时 `targets` 里 `player.*` 会大量消失（控制块不再布局），
        // 想点它们得先 `key Down` 等任意键唤醒。
        "controls_visible": view.controls_visible,
        // 窗口是否真的在全屏（体检 R9-C1）：以前 `view` 读不到，
        // “点了全屏到底有没有切换过去”无法验证。取窗口真实状态，
        // 不是 nova-ui 侧“想切”的标记。
        "fullscreen": ui.window().is_fullscreen(),
        "error": view.error,
        // 当前选中的音轨 / 字幕轨（引擎编号 + 菜单里的标签）。
        // `null` = 没有选中（字幕关闭）或引擎还没枚举到轨道。
        "audio_track": selected_track_probe(&view.audio_tracks),
        "subtitle_track": selected_track_probe(&view.subtitle_tracks),
    })
}

fn channel_drain(channel: &Arc<UiChannel>) {
    drain(&channel.queue);
}

fn drain(queue: &Arc<Mutex<VecDeque<UiMessage>>>) {
    let (images, others) = {
        let mut queued = lock(queue);
        partition_queue(std::mem::take(&mut *queued))
    };
    // 非图片消息先落地（它们可能替换整页视图），再把这一批图片一次贴上去：
    // 一批 N 张图只触发 1 次视图重建（深滚大库时以前是 N 次整库重建）。
    for message in others {
        apply_message(message);
    }
    if !images.is_empty() {
        apply_images(images);
    }
}

/// 把一条消息放进队列（满了丢队首）。
///
/// 队列是有损的（`MAX_QUEUED_MESSAGES` 满了就丢最旧的一条），所以**状态消息不能
/// 跟图片抢队尾**：一次刷新落地时可能有几千张图在队列里，状态一旦被挤掉，横幅就
/// 永远停在上一个状态。这里对状态做一次合并：入队前把旧的 `Status` 全删掉，
/// 保证队列里最多一条，且一定是最新的那条。
fn enqueue(queue: &Arc<Mutex<VecDeque<UiMessage>>>, message: UiMessage) {
    let mut queue = lock(queue);
    if matches!(message, UiMessage::Status(_)) {
        queue.retain(|queued| !matches!(queued, UiMessage::Status(_)));
    }
    if queue.len() >= MAX_QUEUED_MESSAGES {
        queue.pop_front();
    }
    queue.push_back(message);
}

/// 把队列拆成"图片批次"与"其余消息"：一批图只重贴一次界面。
fn partition_queue(
    mut queue: VecDeque<UiMessage>,
) -> (Vec<(ImageKey, DecodedImage)>, Vec<UiMessage>) {
    let mut images = Vec::new();
    let mut others = Vec::new();
    while let Some(message) = queue.pop_front() {
        match message {
            UiMessage::Image { key, decoded } => images.push((key, decoded)),
            other => others.push(other),
        }
    }
    (images, others)
}

fn apply_message(message: UiMessage) {
    let Some(shell) = SHELL.with(|slot| slot.borrow().clone()) else {
        return;
    };
    match message {
        UiMessage::Refreshed(payload) => shell.apply_refresh(*payload),
        UiMessage::RefreshFinished {
            debug,
            refresh_generation,
        } => {
            // 在飞计数按「这次刷新自己的结束」减一份，不看代次：两次刷新重叠时
            // 先结束的那次只放行自己，不能把还在飞的那次一起放行（否则第三条刷新
            // 会和旧的写库并发跑）。`saturating_sub` 兜底：重复的完成信号不会把
            // 计数减成负数。
            shell
                .refresh_in_flight
                .set(shell.refresh_in_flight.get().saturating_sub(1));
            // 旧刷新的完成信号不能清掉新刷新的「重试」横幅（两次刷新重叠时才会发生）。
            if refresh_generation == shell.local.refresh_generation() {
                // 「重试」的横幅要等这次刷新**结束**才交还给状态本身：成功 → 隐藏，
                // 失败 → 恢复失败文案 +「重试」（不需要用户再点一次）。
                if shell.retrying.get() {
                    shell.retrying.set(false);
                    shell.show_banner();
                }
            } else {
                tracing::debug!(refresh_generation, "不是最新一次刷新的完成信号，忽略");
            }
            // `debug_refresh_pending` 属于**这条调试命令**，不属于刷新代次：登录 /
            // 切服务器会顶掉代次，但那条命令确实已经结束，不在这里清掉它就只有
            // 「重启」能再发下一次 `refresh`（调试通道会一直报「已有刷新在进行」）。
            if debug {
                *shell.debug_refresh_pending.borrow_mut() = false;
            }
        }
        UiMessage::Detail {
            generation,
            view,
            series,
        } => shell.apply_detail(generation, *view, series.map(|series| *series)),
        UiMessage::Series {
            generation,
            item_id,
            season_id,
            series,
        } => shell.apply_series(generation, item_id, season_id, series.map(|series| *series)),
        UiMessage::Search { generation, view } => shell.apply_search_message(generation, *view),
        // `drain` 会把图片收进批次统一处理；这里保留单张的回退路径。
        UiMessage::Image { key, decoded } => shell.apply_images(vec![(key, decoded)]),
        UiMessage::Playback(message) => shell.apply_playback(message),
        UiMessage::AddServer(outcome) => shell.apply_add_server(*outcome),
        UiMessage::Status(status) => shell.apply_status(status),
        UiMessage::PlaybackSettled => shell.apply_playback_settled(),
        // 只回包，**不动** `debug_refresh_pending`：以前任何一条异步回包都会把它
        // 清零，于是一条 `metrics` 回包就能让第二条 `refresh` 在第一次还没写完时开跑。
        UiMessage::DebugReply(value, reply) => {
            let _ = reply.send(*value);
        }
        UiMessage::Scrape {
            generation,
            item_id,
        } => shell.apply_scrape(generation, item_id),
        UiMessage::SlowFill => shell.slowfill_visible(),
        UiMessage::Settings(outcome) => shell.apply_settings(*outcome),
        UiMessage::SettingsKey(outcome) => {
            shell.apply_key_outcome(outcome.write_seq, outcome.outcome);
        }
        UiMessage::ScrapeAction {
            generation,
            item_id,
            action,
        } => shell.apply_scrape_action(generation, item_id, action),
    }
}

/// 一批图片 → 放进 store 并重贴当前路由（见 [`Shell::apply_images`]）。
fn apply_images(images: Vec<(ImageKey, DecodedImage)>) {
    let Some(shell) = SHELL.with(|slot| slot.borrow().clone()) else {
        return;
    };
    shell.apply_images(images);
}

/// 播放器的音量 / 静音快照。
///
/// 体检 R7-D4：`sweep` 会点到播放器控制层的 `player.volume` 滑杆与 `player.mute`。
/// 扫完不放回去的话，用户会发现片子被静音了、音量也被改到了别的值。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlayerAudio {
    /// 音量 `0.0..=1.0`。
    pub volume: f32,
    /// 是否静音。
    pub muted: bool,
}

impl PlayerAudio {
    /// 从播放页视图取当前音量 / 静音。
    pub fn from_view(view: &PlayerView) -> Self {
        Self {
            volume: view.volume,
            muted: view.muted,
        }
    }
}

/// 把音量 / 静音恢复到快照；返回**扫描结束时音频是否与扫描前一致**。
///
/// 走界面的公开回调（与用户拖音量 / 点静音同一条路），引擎侧的音量也跟着回去。
/// 顺序有讲究：设非零音量会自动取消静音（见 `player_volume_set`），
/// 所以先恢复音量、再按需切回静音。
///
/// 返回值的语义是“**结果**”而不是“有没有动过”（体检 R9-C3）：什么都没变、无需恢复
/// 时也返回 `true`（与扫描前一致）。以前它报“恢复器写过界面没有”，于是库里 / 搜索页 /
/// 详情页这些根本没有音频改动的页面永远报 `audio_restored=false`，体检里看起来像
/// 恢复失败。真实失败只有一个判据：扫完仍与快照不同。
pub fn restore_player_audio(app: &App, snapshot: PlayerAudio) -> bool {
    if (app.player_view().volume - snapshot.volume).abs() > f32::EPSILON {
        app.ui().invoke_player_volume_set(snapshot.volume);
    }
    if app.player_view().muted != snapshot.muted {
        app.ui().invoke_player_mute_toggle();
    }
    PlayerAudio::from_view(&app.player_view()) == snapshot
}

/// 扫描的保护包装：先给音量 / 静音拍快照，跑扫描，再把快照恢复回去。
///
/// 抽成接受回调的接缝，测试才能验证「`Shell::sweep` 的包装确实调用了恢复」；
/// 只单独测 [`restore_player_audio`] 的话，把这里的恢复调用删掉测试照样过，
/// 等于没有覆盖。
pub(crate) fn sweep_preserving_audio<R>(app: &App, sweep: impl FnOnce() -> R) -> (bool, R) {
    // 恢复动作的返回值不用：判定统一在 [`sweep_with_audio_guard`] 里做（扫完的音频
    // 与快照比），避免“恢复器动过界面没有”与“结果是否一致”两套口径并存。
    sweep_with_audio_guard(
        app,
        |app, snapshot| {
            restore_player_audio(app, snapshot);
        },
        sweep,
    )
}

/// [`sweep_preserving_audio`] 的可测内核：`restore` 是恢复动作的接缝（真实路径是
/// [`restore_player_audio`]）。
///
/// 返回的 `restored` = **扫描结束时音量 / 静音与扫描前一致**（体检 R9-C3），
/// 而不是“恢复器动过界面没有”。恢复之后仍与快照不同就是**恢复失败**——以前
/// `Shell::sweep` 把 `restored` 丢掉，用户偏好被一次体检改掉也不会留下任何日志。
fn sweep_with_audio_guard<R>(
    app: &App,
    restore: impl FnOnce(&App, PlayerAudio),
    sweep: impl FnOnce() -> R,
) -> (bool, R) {
    let snapshot = PlayerAudio::from_view(&app.player_view());
    let result = sweep();
    restore(app, snapshot);
    let restored = PlayerAudio::from_view(&app.player_view()) == snapshot;
    if !restored {
        tracing::warn!("交互扫描改了音量 / 静音，恢复后仍与扫描前不同：用户偏好可能已被改掉");
    }
    (restored, result)
}

/// 一条搜索结果是否应当上屏。
///
/// “代次 / 路由 / 查询词”三重判定只在这里实现一份：调用方只负责把当前值读出来。
/// 查询词比较前去掉首尾空白（`begin_search` 写视图时也是 trim 过的）。
pub(crate) fn accept_search_result(
    current_generation: u64,
    message_generation: u64,
    on_search_route: bool,
    message_term: &str,
    current_input: &str,
) -> bool {
    current_generation == message_generation
        && on_search_route
        && message_term.trim() == current_input.trim()
}

/// 每天一次清理过期的 TMDB 刮削缓存（条款要求缓存不超过 180 天）。
fn runtime_for_scrape_purge(runtime: &Handle, local: Arc<Local>) {
    runtime.spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(24 * 60 * 60));
        loop {
            ticker.tick().await;
            // 同步 SQLite + 删文件：放到阻塞线程池，不占 tokio worker。
            let local = Arc::clone(&local);
            if let Err(error) =
                tokio::task::spawn_blocking(move || purge_expired_tmdb_scrape(&local)).await
            {
                tracing::warn!(%error, "每日清理任务异常结束");
            }
        }
    });
}

/// 清一次超过 180 天的 TMDB 刮削缓存（启动时与每日任务共用）。
///
/// 只碰本地库与文件，不发任何第三方请求；抽出来是为了让编排测试能直接调用它。
fn purge_expired_tmdb_scrape(local: &Local) {
    let before = nova_storage::unix_now() - MAX_CACHE_AGE_SECONDS;
    match local.purge_scrape(nova_storage::ScrapeSource::Tmdb, Some(before)) {
        Ok(0) => {}
        Ok(deleted) => tracing::info!(deleted, "每日清理了过期的 TMDB 刮削缓存"),
        Err(error) => tracing::warn!(%error, "每日清理过期刮削缓存失败"),
    }
}

/// 调试通道的刮削开关（`{"cmd":"scrape","enable":true}`）。
///
/// **只写内存**：不动 `preferences`、不碰密钥环、不产生文件，所以在真实数据目录上
/// 也能开（`docs/testing.md` 的真机规则）。发布构建里直接报错，不会静默生效。
fn debug_scrape(shell: &Shell, enable: bool) -> serde_json::Value {
    #[cfg(debug_assertions)]
    {
        let changed = shell.local.set_scrape_override(enable);
        if changed {
            // 开关真的变了：按当前路由从缓存重贴一次（关掉时立刻回到纯服务端数据；
            // 打开时已缓存的刮削结果马上出现）。当前在详情页时再按需拉一次。
            match shell.app.current_route() {
                Some(Route::Detail { item_id }) => {
                    let generation = *shell.detail_generation.borrow();
                    shell.show_cached_detail(&item_id, None);
                    shell.spawn_scrape(&item_id, generation);
                }
                Some(Route::Library { .. }) => {
                    if let Some(view) = shell.rebuild_library_after_refresh() {
                        shell.state.borrow_mut().library = Some(view);
                    }
                }
                Some(Route::Search { term }) => {
                    if let Ok(view) = shell.local.search_view(&term, views::SEARCH_LIMIT) {
                        let generation = shell.search_generation.load(Ordering::Relaxed);
                        shell.apply_search_message(generation, view);
                    }
                }
                Some(Route::Home) | None => shell.apply_search(""),
                // 设置页：重贴“下面那层路由”的数据（开关显示由 `set_settings` 更新）。
                Some(Route::Settings) => {
                    shell.refresh_scrape_views();
                    let view = shell.settings_view();
                    shell.app.set_settings(&view);
                }
                Some(Route::Player { .. }) => {}
            }
        }
        serde_json::json!({
            "ok": true,
            "enabled": shell.local.scrape_enabled(),
            "override": shell.local.scrape_override(),
        })
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = (shell, enable);
        serde_json::json!({ "ok": false, "error": "release 不支持" })
    }
}

/// 一条详情结果是否应当上屏。
///
/// “代次 + 路由”双重判定只在这里实现一份：调用方只负责把当前值读出来。
///
/// 详情刷新没有取消机制：点开 A 又立刻点开 B 时，A 的响应可能后到。以前
/// `apply_detail` 不看路由也不看代次，迟到的 A 会直接盖掉 B 的详情页（海报 /
/// 标题 /
/// 播放按钮全指向 A），点「播放」就播错片（体检 R7-D3）。
///
/// **播放页路由一律拒绝**：详情结果只能写详情页的模型。剧集播单集时，把单集的
/// 详情写进 `state.detail/series` 会毁掉选中季与焦点（QA R-S4-1/R-S4-2）。
/// 播放页自己的标题 / 进度由 `Player` 的视图刷新负责，不走这条；
/// 电影同样适用（不需要在播放页上重建详情）。
pub(crate) fn accept_detail(
    current_generation: u64,
    message_generation: u64,
    route: Option<&Route>,
    item_id: &str,
) -> bool {
    if current_generation != message_generation {
        return false;
    }
    match route {
        Some(Route::Detail { item_id: current }) => current == item_id,
        _ => false,
    }
}

/// 一条切季结果是否仍对应“最近请求的那个季”。
///
/// 切季没有取消机制：连续点季 1、季 2 时季 1 的响应可能后到。`latest` 是最后一次
/// 请求的 `(剧集 id, 季 id)`；不匹配就丢弃（否则 `selected` 会被改回旧季）。
pub(crate) fn accept_season(
    latest: Option<&(String, String)>,
    item_id: &str,
    season_id: &str,
) -> bool {
    latest.is_some_and(|(series, season)| series == item_id && season == season_id)
}

/// 退出播放的后台收尾：等这一次 `Exit` 处理完 → 回拉服务端观看状态 → 写缓存 →
/// 通知主线程重建。
///
/// 在 `with_player` 的闭包里调用：动作被重入延后时也照常执行，不需要外部再读结果。
struct ResumeFollowup {
    played: String,
    exit: Option<tokio::sync::oneshot::Receiver<player::ExitOutcome>>,
    provider: Option<Arc<dyn MediaProvider>>,
    local: Arc<Local>,
    channel: Arc<UiChannel>,
    epoch: u64,
    epoch_shared: Arc<AtomicU64>,
    /// 拉 NextUp 失败时的 warn 节流（与详情刷新同一份规则）。
    warn: Arc<WarnThrottle>,
}

fn spawn_resume_followup(runtime: tokio::runtime::Handle, followup: ResumeFollowup) {
    let ResumeFollowup {
        played,
        exit,
        provider,
        local,
        channel,
        epoch,
        epoch_shared,
        warn,
    } = followup;
    let Some(exit) = exit else {
        tracing::info!(
            item = played.as_str(),
            "退出播放没有可用的上报通道，跳过服务端回拉（按缓存重建）"
        );
        return;
    };
    runtime.spawn(async move {
        let started = std::time::Instant::now();
        let outcome = match tokio::time::timeout(EXIT_REPORT_TIMEOUT, exit).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(_)) => {
                tracing::info!(
                    item = played.as_str(),
                    "退出播放：上报 worker 已关闭，跳过服务端回拉"
                );
                return;
            }
            Err(_) => {
                tracing::info!(
                    item = played.as_str(),
                    timeout_ms = u64::try_from(EXIT_REPORT_TIMEOUT.as_millis()).unwrap_or(u64::MAX),
                    "退出播放：等待进度上报超时，跳过服务端回拉"
                );
                return;
            }
        };
        tracing::debug!(
            item = played.as_str(),
            ?outcome,
            elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "退出播放：收到 Exit 结果"
        );
        match outcome {
            player::ExitOutcome::Sent => {}
            player::ExitOutcome::NotSent { unauthorized } => {
                if unauthorized {
                    local.mark_expired();
                }
                tracing::info!(
                    item = played.as_str(),
                    unauthorized,
                    "退出播放的进度未确认送达，跳过服务端回拉（等下次联网刷新）"
                );
                return;
            }
            player::ExitOutcome::NotReported => {
                // 退出时也没补到会话标识：本次什么都没发出去（不猜标识）。player 已经把
                // 本次位置写进本地缓存，所以**不回拉**（回拉只会拿服务端的旧值盖掉它）。
                // 但必须照常投递 `PlaybackSettled`：退出时那次重建（`finish_playback_refresh`）
                // 跑在写缓存**之前**，不再重建一次的话详情 / 首页就一直看不到本次续播点。
                tracing::info!(
                    item = played.as_str(),
                    "退出播放：本次进度未同步到服务端，沿用本地续播点（不回拉）"
                );
                // 代次守卫与 `Sent` 分支一致：回拉 / 写缓存期间用户可能已经开始播下一条。
                if epoch_shared.load(Ordering::SeqCst) != epoch {
                    tracing::debug!(
                        item = played.as_str(),
                        "本地续播点落地时已开始新的播放会话，跳过界面重建"
                    );
                    return;
                }
                tracing::debug!(
                    item = played.as_str(),
                    "退出播放：投递 PlaybackSettled（本地续播点）"
                );
                channel.post(UiMessage::PlaybackSettled);
                return;
            }
            player::ExitOutcome::StopFailed(error) => {
                // 401 = 令牌失效：与详情 / 刷新路径同一条规则，要把会话标成过期。
                // NoToken / 403（Forbidden）不是登录过期，`ProviderSink` 已经记了
                // debug，这里只跳过回拉。
                if matches!(error, nova_playback::ReportError::Unauthorized) {
                    local.mark_expired();
                }
                tracing::info!(
                    item = played.as_str(),
                    ?error,
                    "结束会话上报失败，跳过服务端回拉（避免读到旧续播点）"
                );
                return;
            }
        }
        tracing::debug!(
            item = played.as_str(),
            elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "退出播放：开始回拉观看状态"
        );
        let Some(provider) = provider else {
            tracing::info!(
                item = played.as_str(),
                "退出播放时没有可用的 provider，跳过服务端回拉（按缓存重建）"
            );
            return;
        };
        let id = ItemId::new(played.clone());
        let item = match provider.item(&id).await {
            Ok(item) => item,
            Err(nova_provider::ProviderError::NoToken) => {
                tracing::debug!(
                    item = played.as_str(),
                    "本机没有令牌，跳过退出播放后的观看状态回拉"
                );
                return;
            }
            Err(nova_provider::ProviderError::Unauthorized) => {
                local.mark_expired();
                tracing::info!(item = played.as_str(), "回拉观看状态时发现登录已过期");
                return;
            }
            Err(nova_provider::ProviderError::Forbidden) => {
                tracing::warn!(
                    item = played.as_str(),
                    "回拉观看状态被服务端拒绝（权限不足，不是登录过期），沿用缓存"
                );
                return;
            }
            Err(error) => {
                tracing::warn!(
                    item = played.as_str(),
                    %error,
                    "退出播放：回拉观看状态失败，沿用缓存"
                );
                return;
            }
        };
        // 代次守卫：回拉期间用户可能已经开始播下一条。
        if epoch_shared.load(Ordering::SeqCst) != epoch {
            tracing::debug!(
                item = played.as_str(),
                "回拉结果到达时已开始新的播放会话，丢弃这次结果"
            );
            return;
        }
        let played_id = id.clone();
        let build_local = Arc::clone(&local);
        let snapshot = local.server_snapshot();
        let fetch = tokio::task::spawn_blocking(move || {
            build_local.refresh_item_watch_state(snapshot, &item)
        })
        .await;
        match fetch {
            Ok(Ok(())) => tracing::debug!(
                item = played.as_str(),
                elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                "退出播放：已按服务端回拉的观看状态更新缓存"
            ),
            Ok(Err(error)) => {
                tracing::warn!(
                    %error,
                    item = played.as_str(),
                    "退出播放：写回服务端观看状态失败，沿用缓存"
                );
                return;
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    item = played.as_str(),
                    "退出播放：写回任务失败，沿用缓存"
                );
                return;
            }
        }
        // 看完一集，下一集会变：按剧集刷一次 NextUp（电影 / 本身不是集时跳过）。
        // 失败不影响回拉：不写缓存，hero 沿用上一份结论或本地规则。
        let lookup_local = Arc::clone(&local);
        let series =
            tokio::task::spawn_blocking(move || lookup_local.series_for_episode(&played_id))
                .await
                .ok()
                .flatten();
        if let Some(series) = series {
            if let Some((seq, outcome)) = fetch_next_up(&provider, &series, &local, &warn).await {
                let store_local = Arc::clone(&local);
                let store_series = series.clone();
                let stored = tokio::task::spawn_blocking(move || {
                    store_local.apply_next_up(&store_series, seq, outcome)
                })
                .await;
                match stored {
                    Ok(accepted) => tracing::debug!(
                        series = series.as_str(),
                        accepted,
                        "退出播放：已刷新这个剧集的 NextUp"
                    ),
                    Err(error) => tracing::warn!(%error, "退出播放：写回 NextUp 任务失败"),
                }
            }
        }
        // 通知主线程前再守一次：新的播放会话已经开始就不要动当前界面。
        if epoch_shared.load(Ordering::SeqCst) != epoch {
            tracing::debug!(
                item = played.as_str(),
                "回拉完成时已开始新的播放会话，跳过界面重建"
            );
            return;
        }
        tracing::debug!(
            item = played.as_str(),
            elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "退出播放：投递 PlaybackSettled"
        );
        channel.post(UiMessage::PlaybackSettled);
    });
}

/// 导航栈顶下面的路由（播放页返回后要刷新的详情 / 首页就是它）。
fn route_below_top(app: &App) -> Option<Route> {
    let nav = app.navigator();
    let stack = nav.stack();
    stack
        .len()
        .checked_sub(2)
        .and_then(|index| stack.get(index))
        .cloned()
}

/// 栈顶下面的详情页条目 id（剧集播放时栈顶是集、下面一层是剧集）。
fn below_detail_id(app: &App) -> Option<String> {
    match route_below_top(app) {
        Some(Route::Detail { item_id }) => Some(item_id),
        _ => None,
    }
}

/// 栈顶下面是不是首页（`[Home, Player]`：首页 hero 起播后返回）。
fn below_is_home(app: &App) -> bool {
    matches!(route_below_top(app), Some(Route::Home) | None)
}

/// 这次请求要不要真的联网：只有已连接（令牌可用）时才用 provider。
///
/// 搜索、详情按需刷新、图片下载共用这一道门。离线（未登录 / 令牌过期 / 没有
/// 服务器）时 `Local` 里可能仍然有 provider（构造它不要求有令牌），但它只会返回
/// [`ProviderError::NoToken`]；把这种本地状态当成服务端 401 会误写 `Expired`。
///
/// 搜索侧：本地缓存命中就是最终结果。以前照样发一次注定失败的请求，它的错误页
/// 会在几秒后把本地结果整页替换成“搜索失败”——而本地搜索正是离线时唯一的搜索
/// （也是输入时的即时反馈）。
pub(crate) fn online_provider(
    status: &Status,
    provider: Option<Arc<dyn MediaProvider>>,
) -> Option<Arc<dyn MediaProvider>> {
    if status.is_connected() {
        provider
    } else {
        None
    }
}

/// 详情 / 选集按需拉取失败时写 warn 的最小间隔（节流）。
const FETCH_WARN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// 详情 / 选集按需拉取失败的 warn 节流。
///
/// 服务端抖动时每打开一次详情都会失败：每次都 warn 会把真机日志刷满，而同一条
/// 原因一分钟内重复出现的信息量很低。这里**只抑制日志**，请求与缓存行为不变
/// （失败时季 / 集为空、**不弹错误卡**）。
struct WarnThrottle {
    /// 两条 warn 之间的最小间隔。
    interval: std::time::Duration,
    /// 上一条 warn 的时间。
    last: Mutex<Option<std::time::Instant>>,
}

impl Default for WarnThrottle {
    fn default() -> Self {
        Self {
            interval: FETCH_WARN_INTERVAL,
            last: Mutex::new(None),
        }
    }
}

impl WarnThrottle {
    /// 这次失败要不要打日志（`interval` 内只放行第一条）。
    fn allow(&self) -> bool {
        let now = std::time::Instant::now();
        let mut last = lock(&self.last);
        match *last {
            Some(previous) if now.duration_since(previous) < self.interval => false,
            _ => {
                *last = Some(now);
                true
            }
        }
    }
}

/// 一次剧集详情按需拉取的产物。
///
/// **失败与空列表必须分开**：请求失败时不能拿一个空 `Vec` 去按“完整列表”清理缓存
/// （那会把整季已缓存的集删光）。所以季永远来自一次成功的响应，集用 `Option` 表示
/// “这次到底有没有拿到”。
struct FetchedSeries {
    /// 剧集的直接子项（季）。
    seasons: ChildrenReport,
    /// 默认季的 id（没有季时为 `None`）。
    season: Option<ItemId>,
    /// 默认季的集；`None` = 这一层没拉到（失败 / 没有季），此时不写缓存。
    episodes: Option<ChildrenReport>,
}

/// 拉一个容器的直接子项（季 / 集）；失败返回 `None`。
///
/// 返回 `Some(report)` 只表示**请求成功**——`report.items` 可能是空列表，那是
/// “服务端确实没有子项”。调用方必须用 [`children_complete`] 判断能不能清理缓存。
///
/// 错误语义统一在这里：`NoToken` 只 debug（请求根本没发出去），`Unauthorized`
/// 交给 [`Local::mark_expired`]（与详情主请求同一条规则），其余错误写一条**节流的**
/// warn。调用方不弹错误卡。
async fn fetch_children(
    provider: &Arc<dyn MediaProvider>,
    parent: &ItemId,
    local: &Arc<Local>,
    warn: &WarnThrottle,
) -> Option<ChildrenReport> {
    match provider.children_report(parent).await {
        Ok(report) => Some(report),
        Err(nova_provider::ProviderError::NoToken) => {
            tracing::debug!(parent = parent.as_str(), "本机没有令牌，跳过季 / 集拉取");
            None
        }
        Err(nova_provider::ProviderError::Unauthorized) => {
            local.mark_expired();
            None
        }
        Err(error) => {
            if warn.allow() {
                tracing::warn!(parent = parent.as_str(), %error, "拉取季 / 集失败，沿用缓存");
            }
            None
        }
    }
}

/// 这次响应能不能当“完整列表”去清理本地缓存。
///
/// 只有“请求成功且没有一条因为 `LocationType=Virtual` 被丢弃”才算完整：缺失集通常
/// 意味着服务端暂时看不到文件（NAS / 挂载点掉线时整季都会变 `Virtual`），按完整列表
/// 删缓存会把已有集全清掉，恢复后还得重新拉。这种情况只 upsert、不删。
///
/// 被丢弃的条数按父项写一条 debug 日志，写明“只写不删”的原因。
fn children_complete(parent: &ItemId, report: &ChildrenReport) -> bool {
    if report.dropped_virtual == 0 {
        return true;
    }
    tracing::debug!(
        parent = parent.as_str(),
        dropped = report.dropped_virtual,
        kept = report.items.len(),
        "有缺失集（LocationType=Virtual）被丢弃，本次只写缓存不清理（服务端可能只是暂时看不到文件）"
    );
    false
}

/// 把一次按需拉取的结果写回缓存（`spawn_detail` 用）。
///
/// **只有真正拿到的层才写**：集请求失败（`episodes == None`）时连 `cache_children`
/// 都不调，已有缓存原样保留。`complete` 见 [`children_complete`]：有缺失集被丢弃
/// 时只写不删。
fn cache_fetched_series(
    local: &Local,
    snapshot: &crate::local::ServerSnapshot,
    series: &ItemId,
    fetched: &FetchedSeries,
) -> Result<(), AppError> {
    let complete = children_complete(series, &fetched.seasons);
    local.cache_children(snapshot.clone(), series, &fetched.seasons.items, complete)?;
    if let (Some(season), Some(episodes)) = (&fetched.season, &fetched.episodes) {
        let complete = children_complete(season, episodes);
        local.cache_children(snapshot.clone(), season, &episodes.items, complete)?;
    }
    Ok(())
}

/// 拉一次服务端 `NextUp`（**只发请求**，不碰缓存）：整部剧的下一集。
///
/// 返回 `(序号, 结论)`：序号由 [`Local::begin_next_up_request`] 在**发请求之前**
/// 领，落地时（[`Local::apply_next_up`]）比对——打开详情与退出播放后的刷新可能
/// 同时在飞，晚发的先回来时以那次为准，早发的旧结果丢弃。
///
/// `Some(Empty)` = 服务端回了空列表（**不等于“整部看完”**：全新剧集也是空），
/// `None` = 这次拿不到结论（离线 / 失败 / provider 不支持）：两种情况 hero 都退回
/// 本地规则，**不弹错误卡**。401 与详情 / 选集同一条规则（[`Local::mark_expired`]），
/// 403 只是权限不足。
async fn fetch_next_up(
    provider: &Arc<dyn MediaProvider>,
    series: &ItemId,
    local: &Arc<Local>,
    warn: &WarnThrottle,
) -> Option<(u64, views::NextUpOutcome)> {
    let seq = local.begin_next_up_request(series.as_str());
    match provider.next_up(series).await {
        Ok(Some(item)) => Some((seq, views::NextUpOutcome::Episode(Box::new(item)))),
        Ok(None) => Some((seq, views::NextUpOutcome::Empty)),
        Err(nova_provider::ProviderError::NoToken) => {
            tracing::debug!(series = series.as_str(), "本机没有令牌，跳过 NextUp");
            None
        }
        Err(nova_provider::ProviderError::Unauthorized) => {
            local.mark_expired();
            None
        }
        Err(nova_provider::ProviderError::Unsupported(_)) => {
            tracing::debug!(
                series = series.as_str(),
                "provider 不支持 NextUp，hero 用本地规则"
            );
            None
        }
        Err(error) => {
            if warn.allow() {
                tracing::warn!(
                    series = series.as_str(),
                    %error,
                    "拉取 NextUp 失败，hero 用本地规则"
                );
            }
            None
        }
    }
}

/// 剧集详情页按需拉取的**顺序**：`children(剧集)` → 季；`children(默认季)` → 集。
///
/// 离线（`provider == None`）时**一条请求都不发**，返回 `None`，界面继续用缓存
/// （离线浏览是设计目标）。季失败 → `None`（一层都不写缓存）；集失败 →
/// `episodes = None`，季照常写缓存、集保持原样。
async fn fetch_series(
    provider: Option<Arc<dyn MediaProvider>>,
    series: &ItemId,
    local: &Arc<Local>,
    warn: &WarnThrottle,
) -> Option<FetchedSeries> {
    let provider = provider?;
    let seasons = fetch_children(&provider, series, local, warn).await?;
    let season = views::default_season(&seasons.items).map(|season| season.id.clone());
    let episodes = match &season {
        Some(season) => fetch_children(&provider, season, local, warn).await,
        None => None,
    };
    Some(FetchedSeries {
        seasons,
        season,
        episodes,
    })
}

/// 详情页联网刷新的一次完整工作：`item()` →（可播条目才）`sources()` → 剧集拉
/// 季 + 默认季的集 → 写回缓存 → 重建成详情与选集视图。
///
/// **`sources()` 只对可播条目发**（电影 / 单集）：剧集 / 季的片源挂在单集上，
/// Emby 对它们的 `PlaybackInfo` 回 HTTP 500（`client.rs` 只把 400/404 当“容器
/// 条目，空结果”），发了也只会失败——幂等 GET 还会按 5xx 重试（最多 3 次），
/// 详情页因此多等几百毫秒，还留下一条「拉取播放源失败」的 warn。回归测试见
/// `series_detail_does_not_ask_for_playback_sources`（计数 provider）。
async fn fetch_detail_data(
    provider: Arc<dyn MediaProvider>,
    item_id: &str,
    local: &Arc<Local>,
    warn: &WarnThrottle,
) -> Option<(DetailView, Option<views::SeriesEpisodes>)> {
    // 服务器取样：这条链路从发请求到写库 / 写界面可能跨一次切服务器，
    // 落地前用 [`Local::still_current`] 比对，旧服务器的详情不写进新服务器。
    let snapshot = local.server_snapshot();
    let id = ItemId::new(item_id.to_owned());
    let item = match provider.item(&id).await {
        Ok(item) => item,
        Err(nova_provider::ProviderError::NoToken) => {
            tracing::debug!(item = id.as_str(), "本机没有令牌，跳过详情联网刷新");
            return None;
        }
        Err(nova_provider::ProviderError::Unauthorized) => {
            if local.still_current(&snapshot) {
                local.mark_expired();
            }
            return None;
        }
        Err(error) => {
            tracing::warn!(item = id.as_str(), %error, "拉取条目失败");
            return None;
        }
    };
    let sources = if item.kind.is_playable() {
        match provider.sources(&id).await {
            Ok(sources) => sources,
            Err(nova_provider::ProviderError::NoToken) => {
                tracing::debug!(item = id.as_str(), "本机没有令牌，跳过播放源刷新");
                return None;
            }
            Err(nova_provider::ProviderError::Unauthorized) => {
                if local.still_current(&snapshot) {
                    local.mark_expired();
                }
                return None;
            }
            Err(error) => {
                tracing::warn!(item = id.as_str(), %error, "拉取播放源失败，仅显示元数据");
                Vec::new()
            }
        }
    } else {
        // 剧集 / 季：片源挂在单集上，本体一条都不取（Emby 回 500）。
        Vec::new()
    };
    // 剧集：季 → 默认季的集（离线 / 失败都只是“季集为空”，不弹错误卡）。
    // 剧集：季 → 默认季的集，以及整部剧的 NextUp（hero 的下一集）。两条**同时发**
    // （`join!`），打开一次剧集详情最多就多这一个请求。
    let (fetched, next_up) = if item.kind == MediaKind::Series {
        let series = fetch_series(Some(Arc::clone(&provider)), &id, local, warn);
        let next_up = fetch_next_up(&provider, &id, local, warn);
        let (series, next_up) = tokio::join!(series, next_up);
        (series, next_up)
    } else {
        (None, None)
    };
    if !local.still_current(&snapshot) {
        tracing::debug!(item = item_id, "拉详情期间切了服务器，丢弃这次结果");
        return None;
    }
    let build_local = Arc::clone(local);
    let view_id = item_id.to_owned();
    let build = tokio::task::spawn_blocking(
        move || -> Result<Option<(DetailView, Option<views::SeriesEpisodes>)>, AppError> {
            build_local.cache_item_and_sources(snapshot.clone(), &item, &sources)?;
            if let Some(fetched) = &fetched {
                cache_fetched_series(&build_local, &snapshot, &id, fetched)?;
            }
            // 归属校验要读刚写进来的季，所以放在 `cache_fetched_series` 之后。
            if let Some((seq, outcome)) = next_up {
                build_local.apply_next_up(&id, seq, outcome);
            }
            let Some(detail) = build_local.detail(&view_id)? else {
                return Ok(None);
            };
            let series = build_local.series_episodes(&view_id)?;
            Ok(Some((detail, series)))
        },
    )
    .await;
    match build {
        Ok(Ok(Some(pair))) => Some(pair),
        Ok(Ok(None)) => {
            tracing::debug!(item = item_id, "详情写回后仍读不到条目");
            None
        }
        Ok(Err(error)) => {
            tracing::warn!(%error, "详情写缓存失败");
            None
        }
        Err(error) => {
            tracing::warn!(%error, "详情构建任务失败");
            None
        }
    }
}

/// 这次状态变化是不是“从离线恢复成在线”（重新登录 / 刷新成功）。
///
/// 只有这个方向才作废图片的永久失败记录（见 [`ImageService::clear_failures`]）：
/// 反过来（在线 → 离线）不动，否则断网时一次状态广播就把失败记录全洗掉，
/// 恢复在线后又去重试那些真的是坏图（404）的键。
pub(crate) fn recovered_session(previous: &Status, next: &Status) -> bool {
    !previous.is_connected() && next.is_connected()
}

/// 防抖醒来 / 请求返回时，代次是否仍然是最新的。
pub(crate) fn debounce_still_current(counter: &AtomicU64, generation: u64) -> bool {
    counter.load(Ordering::Relaxed) == generation
}

/// 后台刷新落地时该重建哪个媒体库视图（`None` = 不动库视图）。
///
/// 只有**停在媒体库页**且有当前库时才重建，并且用的是**当前打开的库**：以前
/// 无论在哪都用 `tabs().first()`（哨兵「首页」标签）+ 默认排序重建，刷新一完成
/// 就把用户所在的库页整包换成顶层全量列表、排序条也回到默认值。
pub(crate) fn refresh_library_target(
    route: &Option<Route>,
    current: Option<&LibraryView>,
) -> Option<String> {
    if !matches!(route, Some(Route::Library { .. })) {
        return None;
    }
    current.map(|view| view.id.clone())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::{ImageScope, accept_detail, sweep_with_audio_guard};
    use super::{LibraryView, Route, Status, online_provider, recovered_session};
    use super::{
        PlayerAudio, accept_search_result, debounce_still_current, key_task_failed,
        refresh_library_target, settings_focus_target, sweep_preserving_audio,
    };
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::atomic::AtomicU64;
    use std::sync::{Arc, Mutex};

    use nova_ui::{App, AppWindow, ImageKey, Page};

    use nova_core::{
        AuthState, ItemId, Language, MediaItem, MediaKind, ProviderIds, ServerId, ServerInfo,
        ServerKind, UserData,
    };
    use nova_provider::{ChildrenReport, Library, MediaProvider};

    use slint::ComponentHandle;
    use slint::Model as _;

    use crate::views;

    /// 播放层要求 Windows/macOS 宿主显式请求桌面 OpenGL 3.2
    /// （`release/port-mpv` 的 `docs/playback-platforms.md` §2）：常量是启动路径与
    /// 文档的共同锚点，防止有人把版本改回默认的 GLES 2.0。Linux 不选后端，函数只能
    /// 是空操作；真实上下文创建需要在 Windows/macOS 真机上验收。
    #[test]
    fn desktop_opengl_requirement_is_3_2_and_linux_is_a_noop() {
        // Linux CI 也检查 Slint 升级没有移除启动路径依赖的公开 API；不调用
        // `select()`，免得和测试后端抢全局平台。
        let _ = slint::BackendSelector::new;
        let _ = slint::BackendSelector::require_opengl_with_version;
        let _ = slint::BackendSelector::select;
        assert_eq!(super::DESKTOP_OPENGL_VERSION, (3, 2));
        #[cfg(not(any(windows, target_os = "macos")))]
        assert!(super::select_graphics_backend().is_ok());
    }

    /// 复审 🟡：`capture` 的丢帧判定要把解码器侧（`decoder-frame-drop-count`）也算上。
    ///
    /// 只算显示侧时，"解码器来不及、画面实际在卡"的会话会报 `dropped=0` 通过验收。
    #[test]
    fn capture_counts_decoder_side_frame_drops_too() {
        let frame = crate::player::gl::Frame {
            width: 2,
            height: 2,
            rgba: vec![128; 16],
            stats: crate::player::gl::PixelStats {
                mean_luma: 120.0,
                variance: 800.0,
            },
        };
        let metrics = serde_json::json!({
            "position_ms": 4_000,
            "duration_ms": 600_000,
            "first_frame_ms": 200.0,
            "advance_ms": 3_800,
            "first_frame_at_ms": 4_000,
            "rendered_frames": 120,
            "frame_drop_count": 0,
            "decoder_frame_drop_count": 37,
            "hwdec_active": "vaapi",
        });
        let policy = crate::player::capture::Policy::new(4.0);
        let outcome = super::finish_capture(&policy, &metrics, &frame, None);
        assert_eq!(
            outcome["capture"]["dropped"],
            serde_json::json!(37),
            "解码器侧丢帧必须算进 dropped：{outcome}"
        );
        assert_eq!(
            outcome["capture"]["passed"],
            serde_json::json!(false),
            "37 帧丢帧不能通过验收：{outcome}"
        );
        assert!(
            outcome["capture"]["failures"]
                .to_string()
                .contains("丢帧 37 帧"),
            "{outcome}"
        );
    }

    /// 复审 🟡：`first_frame_ms` 在 `metrics` 里是**浮点**（`as_secs_f64() * 1000.0`，
    /// 真机上的 4K 首帧实测 `2907.6` 这种）。修复前 `finish_capture` 用 `as_u64()` 读，
    /// 读不出来就当“未知”（`first_frame_s = -1.0`），首帧耗时这一项**永远**判失败。
    #[test]
    fn capture_reads_fractional_first_frame_latency() {
        let frame = crate::player::gl::Frame {
            width: 2,
            height: 2,
            rgba: vec![128; 16],
            stats: crate::player::gl::PixelStats {
                mean_luma: 120.0,
                variance: 800.0,
            },
        };
        let metrics = serde_json::json!({
            "position_ms": 4_000,
            "duration_ms": 600_000,
            // 浮点：`2907.6` 不能被 `as_u64()` 读出来。
            "first_frame_ms": 2_907.6,
            "advance_ms": 3_800,
            "first_frame_at_ms": 4_000,
            "rendered_frames": 120,
            "frame_drop_count": 0,
            "decoder_frame_drop_count": 0,
            "hwdec_active": "vaapi",
        });
        // 单独把首帧预算放宽到 5s：本用例只证“浮点被读出来了”，不是重证阈值。
        let mut policy = crate::player::capture::Policy::new(4.0);
        policy.max_first_frame = std::time::Duration::from_secs(5);
        let outcome = super::finish_capture(&policy, &metrics, &frame, None);
        let first_frame_s = outcome["capture"]["first_frame_s"]
            .as_f64()
            .expect("first_frame_s 是数字");
        assert!(
            (first_frame_s - 2.9076).abs() < 1e-3,
            "浮点首帧耗时必须被读出来，不能落到 -1（未知）：{outcome}"
        );
        assert_eq!(
            outcome["capture"]["passed"],
            serde_json::json!(true),
            "2.9s 首帧在 5s 预算内，应该通过：{outcome}"
        );
    }

    /// `capture` 的判定里要带上吞吐判断：速度够不够一眼可见，失败原因里写清 Mbps。
    #[test]
    fn capture_reports_throughput_and_names_a_slow_line() {
        let frame = crate::player::gl::Frame {
            width: 2,
            height: 2,
            rgba: vec![128; 16],
            stats: crate::player::gl::PixelStats {
                mean_luma: 120.0,
                variance: 800.0,
            },
        };
        let metrics = serde_json::json!({
            "position_ms": 4_000,
            "duration_ms": 600_000,
            // 首帧 3s 已经超过 1.5s 预算：这条用例要看的是“失败原因里有没有线路判断”。
            "first_frame_ms": 3_000.0,
            "advance_ms": 1_000,
            "first_frame_at_ms": 4_000,
            "rendered_frames": 120,
            "frame_drop_count": 0,
            "decoder_frame_drop_count": 0,
            "hwdec_active": "vaapi",
            "net": {
                // 当前速度只有 6.2 Mbps（首秒小样本），峰值是 19.2 Mbps：判定用峰值。
                "speed_bps": 775_000,
                "peak_speed_bps": 775_000,
                "bitrate_bps": 11_300_000,
                "throughput_ok": false,
            },
        });
        let policy = crate::player::capture::Policy::new(4.0);
        let outcome = super::finish_capture(&policy, &metrics, &frame, None);
        assert_eq!(
            outcome["capture"]["throughput_ok"],
            serde_json::json!(false)
        );
        let failures = outcome["capture"]["failures"].to_string();
        assert!(
            failures.contains("下载 6.2Mbps") && failures.contains("码率 11.3Mbps"),
            "{outcome}"
        );
    }

    #[test]
    fn stale_generation_is_rejected() {
        assert!(!accept_search_result(2, 1, true, "沙丘", "沙丘"));
    }

    /// 加载占位不能自己带一个「播放」按钮：`DetailView::default()` 默认能播，
    /// 剧集第一次打开时会先闪一下可点的播放（R9-A2 复查）。
    #[test]
    fn the_detail_loading_placeholder_is_not_playable() {
        let placeholder = super::detail_placeholder("s");
        assert_eq!(placeholder.item_id, "s");
        assert_eq!(placeholder.title, "正在加载…");
        assert!(!placeholder.playable, "加载占位不该有播放入口");
    }

    #[test]
    fn result_arriving_after_clear_is_rejected() {
        // 清空搜索会把代次加一：旧代次的结果不能把界面掀回搜索页。
        assert!(!accept_search_result(3, 2, true, "沙丘", ""));
    }

    #[test]
    fn result_off_the_search_route_is_rejected() {
        assert!(!accept_search_result(1, 1, false, "沙丘", "沙丘"));
    }

    #[test]
    fn result_with_a_different_term_is_rejected() {
        assert!(!accept_search_result(1, 1, true, "沙丘", "沙丘：第二部"));
    }

    #[test]
    fn matching_result_is_accepted() {
        assert!(accept_search_result(7, 7, true, "沙丘", "沙丘"));
    }

    #[test]
    fn first_search_with_zero_generation_is_accepted() {
        assert!(accept_search_result(0, 0, true, "沙丘", "沙丘"));
    }

    #[test]
    fn debounce_only_continues_for_the_current_generation() {
        let counter = AtomicU64::new(3);
        assert!(debounce_still_current(&counter, 3));
        assert!(!debounce_still_current(&counter, 2));
    }

    /// 慢补一轮最多 4 条，同一条目（同一张图的海报 / 背景图、重复上报）只出现一次。
    #[test]
    fn slowfill_batch_is_capped_and_deduplicated() {
        let mut keys = Vec::new();
        for round in 0..3 {
            for index in 0..6 {
                keys.push(nova_ui::ImageKey::poster(format!("m{index}")));
                keys.push(nova_ui::ImageKey::backdrop(format!("m{index}")));
            }
            let _ = round;
        }
        let candidates = super::Shell::slowfill_candidates(
            keys,
            |_key| false,
            |id| Some(item(id.as_str(), "片子", "lib")),
            |_item| true,
        );
        assert_eq!(
            candidates.len(),
            super::MAX_SLOWFILL_PER_PASS,
            "一轮最多 4 条"
        );
        let ids: std::collections::HashSet<&str> =
            candidates.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids.len(), candidates.len(), "同一条目不能重复进入一轮");
    }

    /// 关闭刮削时，按需 / 慢补 / 每日清理三个编排入口都不能发出第三方请求。
    ///
    /// 测试专用注入 base URL（`Local::set_scrape_bases`）把来源指向 wiremock；
    /// 关闭状态下 `received_requests` 必须为空，打开后再走一遍同一入口证明 mock 接得住。
    ///
    /// 用 `multi_thread_runtime` 而不是 `#[tokio::test]`：零请求断言要**边排空界面消息
    /// 边**等窗口（[`drain_expecting_nothing`]），同步轮询帮不上忙的 current_thread
    /// runtime 上会把这一段直接阻塞掉。
    #[test]
    fn disabled_scrape_orchestration_makes_zero_requests() {
        use crate::env::{CredentialMode, Env};
        use crate::images::ImageScope;
        use crate::local::Local;
        use nova_storage::Database;
        use wiremock::MockServer;

        init_test_backend();
        let runtime = multi_thread_runtime();
        let handle = runtime.handle().clone();
        let mock = runtime.block_on(MockServer::start());
        let dir = tempfile::tempdir().expect("临时目录");
        let server_id = ServerId::new("srv-orchestration");
        {
            let db = Database::open(dir.path().join("nova.db")).expect("建库");
            let mut server = server_info();
            server.id = server_id.clone();
            db.upsert_server(&server, 1).expect("写服务器");
            let mut items = Vec::new();
            for index in 0..6 {
                let mut movie = item(&format!("m{index}"), "片子", "lib");
                movie.provider_ids.imdb = Some(format!("tt000000{index}"));
                items.push(movie);
            }
            db.upsert_items(&server_id, &items, 1).expect("写条目");
        }
        let env = Env {
            data_dir: dir.path().to_path_buf(),
            credentials: CredentialMode::Memory,
        };
        let mut local = Local::open_with(&env, None).expect("打开状态目录");
        local.set_scrape_bases(nova_scrape::BaseUrls::all(&mock.uri()));
        let local = Arc::new(local);
        assert!(!local.scrape_enabled(), "默认关闭");

        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            handle.clone(),
        ));

        // 让 6 个条目进入可见窗口（图片任务拿不到服务端图，不会联网）。
        let keys: Vec<nova_ui::ImageKey> = (0..6)
            .flat_map(|index| {
                [
                    nova_ui::ImageKey::poster(format!("m{index}")),
                    nova_ui::ImageKey::backdrop(format!("m{index}")),
                ]
            })
            .collect();
        shell
            .images
            .request_window(&local, ImageScope::HomeRow(1), &keys, &handle, |_, _| {});

        shell.open_detail("m0");
        shell.slowfill_visible();
        super::purge_expired_tmdb_scrape(&local);
        // 零请求断言：窗口内每轮先排空界面消息再问 mock（关闭刮削时这三个入口都
        // 不会建任务，不存在可等的「已处理」信号，只能靠封窗证明）。
        drain_expecting_nothing(
            &shell,
            "scrape_enabled=false 的任何编排入口都必须零请求",
            QUIET_WINDOW,
            || {
                !runtime
                    .block_on(async { mock.received_requests().await.unwrap_or_default() })
                    .is_empty()
            },
        );

        // 打开开关再走同一个入口：必须真的请求 wiremock（证明上面为空不是假象）。
        #[cfg(debug_assertions)]
        local.set_scrape_override(true);
        shell.open_detail("m0");
        drain_until_value(
            &shell,
            "打开刮削后同一个入口应当真的请求来源",
            || {
                let seen = runtime
                    .block_on(async { mock.received_requests().await.unwrap_or_default().len() });
                (seen > 0).then_some(seen)
            },
        );
    }

    /// S3b：详情页刮削纠错用的本地库（一台服务器 + 一个带 IMDb id、缺简介的剧集）。
    ///
    /// 返回 `(local, item_id)`：`local` 已把来源指向 `mock`（传入时）并打开了调试刮削开关。
    fn local_with_scrapable_series(
        dir: &tempfile::TempDir,
        mock_uri: Option<&str>,
    ) -> Arc<crate::local::Local> {
        use crate::env::{CredentialMode, Env};
        use nova_storage::Database;

        let server_id = ServerId::new("srv-scrape-ui");
        {
            let db = Database::open(dir.path().join("nova.db")).expect("建库");
            let mut server = server_info();
            server.id = server_id.clone();
            db.upsert_server(&server, 1).expect("写服务器");
            let mut series = item("scrape-s1", "邪恶力量", "lib-tv");
            series.kind = MediaKind::Series;
            series.provider_ids.imdb = Some("tt0460681".to_owned());
            db.upsert_items(&server_id, &[series], 1).expect("写条目");
        }
        let env = Env {
            data_dir: dir.path().to_path_buf(),
            credentials: CredentialMode::Memory,
        };
        let mut local = crate::local::Local::open_with(&env, None).expect("打开本地状态");
        if let Some(uri) = mock_uri {
            local.set_scrape_bases(nova_scrape::BaseUrls::all(uri));
        }
        let local = Arc::new(local);
        #[cfg(debug_assertions)]
        local.set_scrape_override(true);
        local
    }

    /// 写一条“TVmaze 成功”的刮削行（简介 + 海报 + 一张集剧照）。
    fn write_tvmaze_row(local: &crate::local::Local) {
        use nova_storage::{ScrapeRow, ScrapeSource, ScrapeStatus};
        let row = ScrapeRow {
            source: ScrapeSource::TvMaze,
            external_id: Some("tt0460681".to_owned()),
            status: ScrapeStatus::Ok,
            overview: Some("刮削来的简介".to_owned()),
            overview_lang: Some("en".to_owned()),
            poster_url: Some("https://img/tvmaze.jpg".to_owned()),
            poster_credit: None,
            backdrop_url: None,
            backdrop_credit: None,
            page_url: None,
            episodes: None,
            fetched_at: nova_storage::unix_now(),
            fail_count: 0,
            next_retry_at: None,
        };
        assert!(
            local
                .db
                .upsert_scrape_row(
                    &ServerId::new("srv-scrape-ui"),
                    &ItemId::new("scrape-s1"),
                    &row
                )
                .expect("写刮削行"),
            "前提：行要真的写进去"
        );
    }

    /// 排空界面消息的轮询间隔。
    const UI_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(20);

    /// 等界面消息 / 条件成立的上限（`docs/testing.md`：轮询上限放宽到 10 秒）。
    const UI_SETTLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

    /// 「零副作用」断言（零请求 / 零消息 / 没写缓存）的封窗时长。
    ///
    /// 这类断言只能靠“等一段时间都没发生”来证明，也没有可观察的「已处理」信号；
    /// 窗口取 150ms：本地 mock 的请求与后台写库都在个位数毫秒内落地，这个窗口只覆盖
    /// 调度抖动，同时失败的用例不用等满 10 秒就能报错。
    const QUIET_WINDOW: std::time::Duration = std::time::Duration::from_millis(150);

    /// 逐轮「排空界面消息 → 取值」，`probe` 第一次返回 `Some` 时把它交出去。
    ///
    /// **等后台结果的轮询都要用它**，不能只轮询副作用本身：后台任务常常先写库 / 清标记
    /// （副作用 A），再投递 `UiMessage`，而副作用 B（重新调度刮削、重贴详情、清图片键）
    /// 要等那条消息被处理才发生。只等 A 的循环会在消息到达之前返回，之后又不再排空消息，
    /// 那条消息就永远没人处理（`restore_clears_the_flag_and_reschedules_the_scrape`
    /// 在 CI 上偶发失败过的根因）。
    fn drain_until_value<T>(
        shell: &Rc<super::Shell>,
        what: &str,
        mut probe: impl FnMut() -> Option<T>,
    ) -> T {
        let deadline = std::time::Instant::now() + UI_SETTLE_TIMEOUT;
        loop {
            super::channel_drain(&shell.channel);
            if let Some(value) = probe() {
                return value;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "等界面消息超时：{what}"
            );
            std::thread::sleep(UI_POLL_INTERVAL);
        }
    }

    /// 逐轮「排空界面消息 → 检查」，条件成立即返回（后台写库 → `UiMessage` → 主线程重贴）。
    fn drain_until(shell: &Rc<super::Shell>, what: &str, done: impl Fn() -> bool) {
        drain_until_value(shell, what, || done().then_some(()));
    }

    /// 证明 `window` 内「坏结果」一次都没出现：每轮先排空消息再检查，出现即失败。
    ///
    /// 零请求 / 零消息 / 没写缓存这类断言只能靠时间窗证明（见 [`QUIET_WINDOW`]）；
    /// 但每一轮也必须先排空界面消息：否则消息里排着的请求（比如重新调度刮削）根本没
    /// 机会发出去，断言会“空过”。
    fn drain_expecting_nothing(
        shell: &Rc<super::Shell>,
        what: &str,
        window: std::time::Duration,
        violated: impl Fn() -> bool,
    ) {
        let deadline = std::time::Instant::now() + window;
        loop {
            super::channel_drain(&shell.channel);
            assert!(!violated(), "不该发生却发生了：{what}");
            if std::time::Instant::now() >= deadline {
                return;
            }
            std::thread::sleep(UI_POLL_INTERVAL);
        }
    }

    /// S3b：点「解除匹配」后刮削内容消失、按钮变「恢复匹配」，库里写进了
    /// `scrape_dismissed` 并删掉了缓存行。
    ///
    /// 修复前详情页根本没有这两个按钮与回调（`detail-scrape-unmatch` /
    /// `detail_scrape_unmatch` 都不存在）。
    #[test]
    fn unmatch_writes_the_flag_and_switches_the_button_to_restore() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_scrapable_series(&dir, None);
        assert!(local.scrape_enabled(), "前提：调试开关已打开");
        write_tvmaze_row(&local);

        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = multi_thread_runtime();
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));
        // `for_test` 只构造状态：界面回调到 Shell 的接线在 `install_callbacks`。
        super::install_callbacks(&shell);

        app.open_detail("scrape-s1");
        let detail = app.ui().get_detail();
        assert!(detail.show_unmatch, "前提：有刮削内容时应有「解除匹配」");
        assert!(detail.show_rematch);
        assert!(
            app.ui().get_detail().credit_lines.row_count() > 0,
            "前提：有刮削内容时应有署名行"
        );

        app.ui().invoke_detail_scrape_unmatch();
        drain_until(
            &shell,
            "解除匹配落地（按钮切到「恢复匹配」）",
            || !app.ui().get_detail().show_unmatch,
        );

        let detail = app.ui().get_detail();
        assert!(!detail.show_unmatch, "解除后没有「解除匹配」");
        assert!(detail.show_rematch, "解除后应当有「恢复匹配」");
        assert_eq!(detail.rematch_label.as_str(), "恢复匹配");
        assert_eq!(detail.credit_lines.row_count(), 0, "解除后署名清空");
        assert!(
            local
                .db
                .is_dismissed(&ServerId::new("srv-scrape-ui"), &ItemId::new("scrape-s1"))
                .expect("查标记"),
            "解除匹配要写进 scrape_dismissed"
        );
        let overlay = local.overlay_detail(&[ItemId::new("scrape-s1")]);
        assert!(
            !overlay.has_rows(&ItemId::new("scrape-s1")),
            "解除匹配后 Overlay 必须为空"
        );
    }

    /// S3b：点「恢复匹配」后取消标记、清空缓存行，并**重新发一次刮削请求**
    /// （wiremock 收到新请求）；开关关着时一个请求都不发。
    #[test]
    fn restore_clears_the_flag_and_reschedules_the_scrape() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let runtime = multi_thread_runtime();
        let mock = runtime.block_on(wiremock::MockServer::start());
        let local = local_with_scrapable_series(&dir, Some(&mock.uri()));
        let server_id = ServerId::new("srv-scrape-ui");
        let id = ItemId::new("scrape-s1");
        local.db.dismiss(&server_id, &id, 1).expect("先标记解除");
        assert!(
            local.db.is_dismissed(&server_id, &id).expect("查标记"),
            "前提：条目已解除匹配"
        );

        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));
        // `for_test` 只构造状态：界面回调到 Shell 的接线在 `install_callbacks`。
        super::install_callbacks(&shell);

        app.open_detail("scrape-s1");
        let detail = app.ui().get_detail();
        assert!(
            !detail.show_unmatch && detail.show_rematch,
            "解除匹配的条目只有「恢复匹配」"
        );
        assert_eq!(detail.rematch_label.as_str(), "恢复匹配");

        app.ui().invoke_detail_scrape_rematch();
        // 这里等的是**写库**（副作用 A）：后台先清标记、随后才投递 `ScrapeAction`，
        // 所以条件成立**不代表**消息已落地。
        drain_until(&shell, "恢复匹配写库结果落地", || {
            !local.db.is_dismissed(&server_id, &id).unwrap_or(true)
        });

        assert!(
            !local.db.is_dismissed(&server_id, &id).expect("查标记"),
            "恢复匹配要清掉标记"
        );
        let rows = local.db.scrape_rows(&server_id, &id).expect("读行");
        // 重新刮一次会写进新的失败行（wiremock 没有挂任何响应 → 404 → Error），
        // 关键是旧行已经被清掉且真的发出了请求。
        // 副作用 B（重新调度刮削）只有 `ScrapeAction` 被处理才会发生，所以这个轮询
        // 每一轮都要先排空界面消息（`drain_until_value` 自己会排）：只轮询 mock 的
        // 请求数时，那条消息永远没人处理（慢机器上必现）。
        let what = format!("恢复匹配必须重新调度刮削（wiremock 没收到请求；行：{rows:?}）");
        let requests = drain_until_value(&shell, &what, || {
            let seen = runtime
                .block_on(async { mock.received_requests().await.unwrap_or_default().len() });
            (seen > 0).then_some(seen)
        });
        assert!(requests > 0, "恢复匹配后必须重新发请求");
    }

    /// 详情页剧照按可见窗口请求：打开一个 200 集的季，只请求视口附近那几行。
    ///
    /// 修复前 `Shell::apply_detail` / `show_cached_detail` 把
    /// `DetailView::image_keys()`（海报 + 背景图 + **整季每一集**的剧照）一次性
    /// 交给 `ImageScope::Detail`：打开一季就是 200 个下载请求。这里直接数
    /// `ImageService` 里“已发起”的剧照键。
    #[test]
    fn opening_a_200_episode_season_requests_only_the_visible_thumbnails() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let server_id = ServerId::new("srv-a");
        let episodes_on_disk = 200usize;
        {
            let db = nova_storage::Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&server_info(), 1).expect("写服务器");
            let mut series = item("eff-s1", "邪恶力量", "");
            series.kind = MediaKind::Series;
            series.parent_id = None;
            let mut season = item("eff-se1", "第 1 季", "eff-s1");
            season.kind = MediaKind::Season;
            season.index_number = Some(1);
            season.child_count = Some(episodes_on_disk as u32);
            let episodes: Vec<MediaItem> = (1..=episodes_on_disk)
                .map(|number| {
                    let mut episode = item(
                        &format!("eff-e{number:03}"),
                        &format!("第 {number} 集"),
                        "eff-se1",
                    );
                    episode.kind = MediaKind::Episode;
                    episode.index_number = Some(number as u32);
                    episode
                })
                .collect();
            db.upsert_items(&server_id, &[series, season], 1)
                .expect("写剧集与季");
            db.upsert_items(&server_id, &episodes, 1).expect("写集");
        }
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let local = Arc::new(crate::local::Local::open_with(&env, None).expect("打开状态"));
        let runtime = multi_thread_runtime();
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        app.ui()
            .window()
            .set_size(slint::LogicalSize::new(1280.0, 800.0));
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));
        super::install_callbacks(&shell);

        app.open_detail("eff-s1");
        app.ui().show().expect("显示窗口");
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(400));

        let thumbs: Vec<ImageKey> = (1..=episodes_on_disk)
            .map(|number| ImageKey::thumb(format!("eff-e{number:03}")))
            .collect();
        // 「请求集合」= `ImageScope::Detail` 当前的可见窗口并集（`begin_window` 写入，
        // 与下载成败无关）。修复前这里会是整季 200 张。
        let requested = || -> Vec<ImageKey> {
            shell
                .images
                .visible_keys()
                .into_iter()
                .filter(|key| key.kind == nova_ui::ImageKind::Thumb)
                .collect()
        };
        // 一屏（800 高，集行 150 + 行距 12）约 5 行，上下各预取 3 行 ⇒ ≤ 12 张，
        // 加一行容差。不是写死的“200 张”。
        assert!(
            requested().len() <= 12,
            "打开 200 集的季最多请求可见行 + 预取行（实际 {} 张；修复前是 200 张）",
            requested().len()
        );
        assert!(
            !requested().contains(&thumbs[episodes_on_disk - 1]),
            "最后一集在屏幕之外，不该被请求"
        );

        // 滚到底部：最后几集的剧照进入窗口、真的发起请求。
        for _ in 0..160 {
            shell
                .app
                .ui()
                .window()
                .dispatch_event(slint::platform::WindowEvent::PointerMoved {
                    position: slint::LogicalPosition::new(640.0, 400.0),
                });
            shell
                .app
                .ui()
                .window()
                .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
                    position: slint::LogicalPosition::new(640.0, 400.0),
                    delta_x: 0.0,
                    delta_y: -360.0,
                });
        }
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(400));
        assert!(
            requested().contains(&thumbs[episodes_on_disk - 1]),
            "滚到底部后最后一集的剧照必须进入请求集合（说明窗口跟着滚动走）"
        );
        assert!(
            requested().len() <= 24,
            "滚到底部后请求的剧照仍该是视口附近那几行（实际 {} 张）",
            requested().len()
        );
    }

    /// 离开详情页后 `ImageScope::Detail` 必须保持空：不能往后又被塞回常驻键。
    ///
    /// 修复前：`release_images_for_page` 释放 scope 之后，Slint 延迟触发的
    /// `changed page-active` 才上报，而 `window_image_keys` 无条件带着海报 / 背景图
    /// → 刚释放的 scope 里又出现 2 个键（`is_wanted` 恒真、`trim` 永远保护它们）。
    /// 现在离屏上报直接报空集，这次上报变成一次无害的“清空”。
    #[test]
    fn leaving_detail_does_not_repopulate_the_released_scope() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let server_id = ServerId::new("srv-a");
        {
            let db = nova_storage::Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&server_info(), 1).expect("写服务器");
            let mut series = item("eff-s1", "邪恶力量", "");
            series.kind = MediaKind::Series;
            series.parent_id = None;
            let mut season = item("eff-se1", "第 1 季", "eff-s1");
            season.kind = MediaKind::Season;
            season.index_number = Some(1);
            season.child_count = Some(2);
            let mut first = item("eff-e001", "第 1 集", "eff-se1");
            first.kind = MediaKind::Episode;
            first.index_number = Some(1);
            let mut second = item("eff-e002", "第 2 集", "eff-se1");
            second.kind = MediaKind::Episode;
            second.index_number = Some(2);
            db.upsert_items(&server_id, &[series, season, first, second], 1)
                .expect("写剧集与季");
        }
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let local = Arc::new(crate::local::Local::open_with(&env, None).expect("打开状态"));
        let runtime = multi_thread_runtime();
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        app.ui()
            .window()
            .set_size(slint::LogicalSize::new(1280.0, 800.0));
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));
        super::install_callbacks(&shell);

        app.open_detail("eff-s1");
        app.ui().show().expect("显示窗口");
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(400));

        // 只看这条详情带来的键（`visible_keys()` 是各来源的并集）。
        let detail_keys = || -> Vec<ImageKey> {
            shell
                .images
                .visible_keys()
                .into_iter()
                .filter(|key| key.item_id.starts_with("eff-"))
                .collect()
        };
        assert!(
            detail_keys().contains(&ImageKey::poster("eff-s1")),
            "前提：在前台时海报在 `ImageScope::Detail` 里（{:?}）",
            detail_keys()
        );

        // 切到首页：`on_page_changed` 里 `release_images_for_page` 当场释放 Detail scope，
        // 而 `.slint` 的 `changed page-active` 要到下一轮才上报——这正是竞态的窗口。
        app.show_page(Page::Home);
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(400));
        assert!(
            detail_keys().is_empty(),
            "离开详情页后延迟上报不能把键塞回已释放的 scope：{:?}",
            detail_keys()
        );
    }

    /// 会话恢复重排预取时，详情页只交「海报 + 背景图 + 当前可见窗口里的剧照」。
    ///
    /// 修复前走的是 `DetailView::image_keys()`（海报 + 背景图 + **整季每一集**的剧照）：
    /// `ImageService::request_prefetch` 会按 `MAX_PREFETCH`(120) 截断，等于给一个 200 集
    /// 的季一次排上 120 张屏幕上根本用不到的剧照，把只有 1 个名额的预取池占满。
    #[test]
    fn session_recovery_prefetch_does_not_queue_the_whole_season() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let server_id = ServerId::new("srv-a");
        let episodes_on_disk = 200usize;
        {
            let db = nova_storage::Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&server_info(), 1).expect("写服务器");
            let mut series = item("eff-s1", "邪恶力量", "");
            series.kind = MediaKind::Series;
            series.parent_id = None;
            let mut season = item("eff-se1", "第 1 季", "eff-s1");
            season.kind = MediaKind::Season;
            season.index_number = Some(1);
            season.child_count = Some(episodes_on_disk as u32);
            let episodes: Vec<MediaItem> = (1..=episodes_on_disk)
                .map(|number| {
                    let mut episode = item(
                        &format!("eff-e{number:03}"),
                        &format!("第 {number} 集"),
                        "eff-se1",
                    );
                    episode.kind = MediaKind::Episode;
                    episode.index_number = Some(number as u32);
                    episode
                })
                .collect();
            db.upsert_items(&server_id, &[series, season], 1)
                .expect("写剧集与季");
            db.upsert_items(&server_id, &episodes, 1).expect("写集");
        }
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let local = Arc::new(crate::local::Local::open_with(&env, None).expect("打开状态"));
        let runtime = multi_thread_runtime();
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));
        super::install_callbacks(&shell);

        app.open_detail("eff-s1");
        app.ui().show().expect("显示窗口");
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(400));

        let keys = shell.current_image_keys();
        assert!(
            keys.contains(&ImageKey::poster("eff-s1"))
                && keys.contains(&ImageKey::backdrop("eff-s1")),
            "常驻的海报 / 背景图必须留在预取里（修复前失败说明这一键也不能丢）"
        );
        let thumbs = keys
            .iter()
            .filter(|key| key.kind == nova_ui::ImageKind::Thumb)
            .count();
        assert!(
            thumbs <= 12,
            "会话恢复的预取只该带可见窗口里的剧照（≤ 12 张），实际 {thumbs} 张；\
             修复前是整季 200 张，被 `MAX_PREFETCH` 截成 120 张排队"
        );
        assert!(
            !keys.contains(&ImageKey::thumb(format!("eff-e{episodes_on_disk:03}"))),
            "最后一集在屏幕之外，不该进预取"
        );
    }

    /// S3b 复审：重新匹配 / 恢复匹配落地时**也要**忘掉当前的刮削图片键。
    ///
    /// 修复前只有 `ScrapeAction::Unmatched` 分支调 `ImageService::forget`：重新匹配
    /// 清完行后同一个键在 `RequestState` 里还是“已请求”，重贴后（再次刮到同一张图 /
    /// 回到服务端图）这张图再也不会装载。
    #[test]
    fn rematch_forgets_the_scraped_image_keys_before_repasting() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let runtime = multi_thread_runtime();
        // 用 wiremock 接住重新刮削的请求（不碰真实第三方接口）。
        let mock = runtime.block_on(wiremock::MockServer::start());
        let local = local_with_scrapable_series(&dir, Some(&mock.uri()));
        write_tvmaze_row(&local);

        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));
        super::install_callbacks(&shell);

        app.open_detail("scrape-s1");
        let keys = shell.scraped_image_keys();
        assert!(!keys.is_empty(), "前提：有刮削内容时详情页有刮削图片键");
        // 模拟界面已经为这几张刮削图上报过可见窗口（`started` 置位）。
        // 先忘一次：打开详情时 `open_detail` 已经为它们报过窗口了。
        shell.images.forget(&keys);
        let fresh = shell
            .images
            .begin_window_for_test(ImageScope::Detail, &keys);
        assert_eq!(fresh.len(), keys.len(), "前提：这些键还没请求过");

        app.ui().invoke_detail_scrape_rematch();
        // 清行落地 → 重贴（回到纯服务端数据）→ 两个纠错按钮都不存在。
        drain_until(&shell, "重新匹配后两个纠错按钮消失", || {
            !app.ui().get_detail().show_rematch
        });

        for key in &keys {
            assert!(
                !shell.images.was_requested(key),
                "重新匹配落地后 {key:?} 的「已请求」必须清掉，否则这张图再也不会装载"
            );
        }
        // 再上报一次同一批键：忘掉之后它们要能重新装载（重新变成 fresh）。
        let fresh = shell
            .images
            .begin_window_for_test(ImageScope::Detail, &keys);
        assert_eq!(fresh.len(), keys.len(), "忘掉之后这些键要能重新装载");
    }

    /// S3b 复审：写库期间离开详情页（代次 +1）后，迟到的 `ScrapeAction` 必须被
    /// 丢弃，不能把旧详情贴回来。
    ///
    /// 代次是这类动作唯一的过期判据（`accept_detail`）：离开再回到同一部剧时路由
    /// 与会话都对得上，只有代次变了。这里把详情标题改成哨兵：动作若被采纳，哨兵会被
    /// 缓存里的真标题盖掉。
    #[test]
    fn stale_scrape_action_does_not_repaste_the_detail() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_scrapable_series(&dir, None);
        write_tvmaze_row(&local);
        let runtime = multi_thread_runtime();
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));
        super::install_callbacks(&shell);

        app.open_detail("scrape-s1");
        let stale = *shell.detail_generation.borrow();
        // 离开详情页（`open_detail` / `play` 都会 +1）：旧动作的代次过期。
        let current = shell.next_detail_generation();
        assert_ne!(current, stale, "前提：代次真的前进了一格");
        {
            let mut state = shell.state.borrow_mut();
            let detail = state.detail.as_mut().expect("前提：详情已打开");
            detail.title = "哨兵标题".to_string();
        }

        // 写库完成回主线程的那条消息：代次是离开之前那一代。
        shell.channel.post(super::UiMessage::ScrapeAction {
            generation: stale,
            item_id: "scrape-s1".to_string(),
            action: super::ScrapeAction::Unmatched,
        });
        super::channel_drain(&shell.channel);
        assert_eq!(
            shell
                .state
                .borrow()
                .detail
                .as_ref()
                .map(|d| d.title.clone()),
            Some("哨兵标题".to_string()),
            "过期的刮削动作不能重贴旧详情"
        );

        // 对照：同一个动作用**当前**代次一定会落地（哨兵被缓存里的真标题盖掉），
        // 证明上面那条断言不是「什么都没发生」。
        shell.channel.post(super::UiMessage::ScrapeAction {
            generation: current,
            item_id: "scrape-s1".to_string(),
            action: super::ScrapeAction::Unmatched,
        });
        super::channel_drain(&shell.channel);
        assert_ne!(
            shell
                .state
                .borrow()
                .detail
                .as_ref()
                .map(|d| d.title.clone()),
            Some("哨兵标题".to_string()),
            "当前代次的刮削动作必须重贴详情"
        );
    }

    /// S3b：刮削开关关闭时两个按钮都不出现，即使有人直接派发这两个回调也
    /// **一个第三方请求都不发**（`spawn_scrape` 自己门控）。
    #[test]
    fn disabled_scrape_sends_no_request_even_if_the_callbacks_fire() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let runtime = multi_thread_runtime();
        let mock = runtime.block_on(wiremock::MockServer::start());
        let local = local_with_scrapable_series(&dir, Some(&mock.uri()));
        #[cfg(debug_assertions)]
        local.set_scrape_override(false);
        assert!(!local.scrape_enabled(), "前提：刮削关闭");

        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));
        // `for_test` 只构造状态：界面回调到 Shell 的接线在 `install_callbacks`。
        super::install_callbacks(&shell);

        app.open_detail("scrape-s1");
        let detail = app.ui().get_detail();
        assert!(
            !detail.show_unmatch && !detail.show_rematch,
            "关闭刮削时一个按钮都不出现"
        );
        let server_id = ServerId::new("srv-scrape-ui");
        let id = ItemId::new("scrape-s1");
        // 两个回调都只写库 + 投递消息，唯一能排刮削的地方是消息处理里的
        // `apply_scrape_action` → `spawn_scrape`。分两步等写库落地（写库先于投递
        // 消息），再在封窗内边排空消息边确认没有请求。
        app.ui().invoke_detail_scrape_unmatch();
        drain_until(&shell, "「解除匹配」写库落地", || {
            local
                .db
                .is_dismissed(&server_id, &id)
                .is_ok_and(|dismissed| dismissed)
        });
        drain_expecting_nothing(
            &shell,
            "刮削关闭时「解除匹配」不得发出第三方请求",
            QUIET_WINDOW,
            || mock_received_any(&runtime, &mock),
        );

        app.ui().invoke_detail_scrape_rematch();
        drain_until(&shell, "「恢复匹配」写库落地", || {
            local
                .db
                .is_dismissed(&server_id, &id)
                .is_ok_and(|dismissed| !dismissed)
        });
        drain_expecting_nothing(
            &shell,
            "刮削关闭时「恢复匹配」不得发出第三方请求",
            QUIET_WINDOW,
            || mock_received_any(&runtime, &mock),
        );
    }

    /// 体检 R7-D3：路由已经是 B 时，迟到的 A 详情必须被丢掉。
    ///
    /// 以前 `apply_detail` 不看路由也不看代次：点开 A 又立刻点开 B，A 的响应后到就会
    /// 把 B 的详情页（标题 / 海报 / 播放按钮）整页盖成 A。
    #[test]
    fn detail_for_another_item_is_rejected() {
        let route = Some(Route::Detail {
            item_id: "b".to_owned(),
        });
        assert!(!accept_detail(1, 1, route.as_ref(), "a"));
        assert!(accept_detail(1, 1, route.as_ref(), "b"));
    }

    /// 同一路由下的早先一次请求也不能事后翻盘（两次点开同一个条目）。
    #[test]
    fn stale_detail_generation_is_rejected() {
        let route = Some(Route::Detail {
            item_id: "b".to_owned(),
        });
        assert!(!accept_detail(2, 1, route.as_ref(), "b"));
        assert!(accept_detail(2, 2, route.as_ref(), "b"));
    }

    /// 已经离开详情页：迟到结果不能写回任何模型（下次打开别的条目会短暂显示它）。
    #[test]
    fn detail_off_the_detail_route_is_rejected() {
        let home = Some(Route::Home);
        assert!(!accept_detail(1, 1, home.as_ref(), "b"));
        assert!(!accept_detail(1, 1, None, "b"));
    }

    /// 播放页路由上的详情结果一律拒绝：剧集播单集时它会把详情换成单集
    /// （QA R-S4-1/R-S4-2）。播放页自己的标题 / 进度不靠这条刷新。
    #[test]
    fn detail_is_rejected_on_the_player_route() {
        let player = Some(Route::Player {
            item_id: "b".to_owned(),
        });
        assert!(!accept_detail(1, 1, player.as_ref(), "b"));
        assert!(!accept_detail(1, 1, player.as_ref(), "a"));
    }

    /// 体检 R7-D4：`Shell::sweep` 的保护包装必须真的调用恢复。
    ///
    /// 这里直接走包装（与 `Shell::sweep` 同一条实现），模拟扫描点到音量滑杆 /
    /// 静音按钮的副作用，再断言包装在返回扫描结果前把两者都放回去了。
    /// 删掉包装里的 `restore_player_audio` 调用，这条用例会失败。
    #[test]
    fn sweep_wrapper_restores_the_player_audio() {
        init_test_backend();
        let app = App::new_with(AppWindow::new().expect("窗口"));
        let mut view = app.player_view();
        view.volume = 0.42;
        view.muted = true;
        app.set_player(&view);
        let before = PlayerAudio::from_view(&app.player_view());

        let (restored, sweep_result) = sweep_preserving_audio(&app, || {
            app.ui().invoke_player_volume_set(0.93);
            app.ui().invoke_player_mute_toggle();
            7
        });

        assert_eq!(sweep_result, 7, "包装要原样返回扫描结果");
        assert!(restored, "扫描改了音量 / 静音，包装必须调用恢复");
        assert_eq!(
            PlayerAudio::from_view(&app.player_view()),
            before,
            "扫描结束后音量与静音都要回到扫描前的值"
        );
    }

    /// 体检 R7-D4：走真实 `Shell::sweep`（不是它内部的接缝）确认音频被放回去了。
    ///
    /// 以前只测 `sweep_preserving_audio`：把 `Shell::sweep` 里那次调用删掉，
    /// 测试依旧绿。这里直接调 `Shell::sweep`，断它返回的 `audio_restored`
    /// 与扫描后的音量 / 静音——删掉调用就会失败（音量留在扫描点到的新值上）。
    #[test]
    fn shell_sweep_restores_the_player_audio_it_clicks() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let local = Arc::new(crate::local::Local::open_with(&env, None).expect("打开本地状态"));
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        app.ui()
            .window()
            .set_size(slint::LogicalSize::new(1280.0, 800.0));
        let mut view = app.player_view();
        view.volume = 0.42;
        view.muted = true;
        app.set_player(&view);
        app.show_page(Page::Player);
        app.ui().show().expect("显示窗口");
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(1200));
        // 目标登记要跑两轮（同 `interaction_sweep` 的 `scan`）。
        for _ in 0..2 {
            app.refresh_targets();
            i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(40));
        }
        assert!(
            app.target("player.mute").is_some(),
            "前提：扫描真的会点到静音按钮"
        );

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        let before = PlayerAudio::from_view(&app.player_view());

        let report = shell.sweep(false);

        assert_eq!(report["ok"], serde_json::json!(true), "{report}");
        assert_eq!(
            report["audio_restored"],
            serde_json::json!(true),
            "扫描改过音量 / 静音，`Shell::sweep` 必须真的恢复（否则用户偏好被体检改掉）：{report}"
        );
        assert_eq!(
            PlayerAudio::from_view(&app.player_view()),
            before,
            "扫描后音量与静音都要回到扫描前的值"
        );
    }

    /// 体检 R9-C3：`audio_restored` 的语义是“**扫描结束时音频与扫描前一致**”。
    ///
    /// 扫描根本没碰音量 / 静音（库页 / 搜索页 / 详情页没有播放器）时也必须报 `true`。
    /// 以前它是“恢复器写过界面没有”，这些页面恒定报 `false`，体检里看起来像恢复失败。
    #[test]
    fn shell_sweep_reports_audio_consistent_when_nothing_touched_it() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let local = Arc::new(crate::local::Local::open_with(&env, None).expect("打开本地状态"));
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        app.ui()
            .window()
            .set_size(slint::LogicalSize::new(1280.0, 800.0));
        app.show_page(Page::Library);
        app.ui().show().expect("显示窗口");
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(200));

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        let before = PlayerAudio::from_view(&app.player_view());

        let report = shell.sweep(false);

        assert_eq!(report["ok"], serde_json::json!(true), "{report}");
        assert_eq!(
            report["audio_restored"],
            serde_json::json!(true),
            "扫描没动过音量 / 静音时音频与扫描前一致，必须报 true（R9-C3）：{report}"
        );
        assert_eq!(
            PlayerAudio::from_view(&app.player_view()),
            before,
            "库页扫描不该改音量 / 静音"
        );
        assert_eq!(
            report["aborted"],
            serde_json::json!(false),
            "库页扫描不该提前收尾：{report}"
        );
        assert_eq!(
            report["abort_reason"],
            serde_json::Value::Null,
            "没提前收尾时没有原因：{report}"
        );
    }

    /// `sweep` 恢复搜索视图后，调试通道的 `view.search` 摘要也要跟着回填。
    ///
    /// `view.search` 读的是 `nova-app` 本层的 `UiState.search` 镜像；恢复器写的是
    /// `nova-ui` 的视图模型。扫描点到 `search.clear` 时镜像被 `Shell::clear_search`
    /// 清成 `None`，不同步的话扫描结束明明回到了搜索页，`view.search` 还是 `null`。
    #[test]
    fn shell_sweep_refills_the_search_summary_after_restore() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        {
            let db = nova_storage::Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&server_info(), 1).expect("写服务器");
            db.upsert_items(
                &ServerId::new("srv-a"),
                &[item("dune", "沙丘", "lib-movies")],
                1,
            )
            .expect("写条目");
        }
        let local = Arc::new(crate::local::Local::open_with(&env, None).expect("打开本地状态"));
        local.set_libraries(vec![library("lib-movies", "电影")]);
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        app.ui()
            .window()
            .set_size(slint::LogicalSize::new(1280.0, 800.0));
        app.ui().set_window_w(1280.0);
        app.ui().set_window_h(800.0);
        app.set_home(&local.home(None).expect("首页"));
        let view = local.search_view("沙丘", 60).expect("搜索视图");
        assert!(!view.cards.is_empty(), "前提：「沙丘」有结果");
        app.open_search(&view);
        app.ui().show().expect("显示窗口");
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(1200));
        for _ in 0..2 {
            app.refresh_targets();
            i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(40));
        }
        assert!(
            app.target("search.clear").is_some(),
            "前提：扫描真的会点到清空（镜像会被清成 None）"
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));

        let report = shell.sweep(false);
        assert_eq!(report["ok"], serde_json::json!(true), "{report}");
        let view = shell.debug_execute(crate::debug::Command::View);
        assert_eq!(
            view["search"]["term"],
            serde_json::json!("沙丘"),
            "sweep 恢复搜索视图后，`view.search` 摘要也要同步回填：{view}"
        );
        assert_eq!(
            view["search"]["count"],
            serde_json::json!(1),
            "恢复后的结果数也要跟视图一致：{view}"
        );
    }

    /// 离开搜索页后，在首页跑 `sweep` 不能把旧的 SearchView 写回镜像。
    ///
    /// 修复前 `Shell::sweep` 无条件拿 `App::search_view()` 回填
    /// `UiState.search`：`clear_search`（Esc 回首页）只清本层镜像、不碰
    /// `nova-ui` 的搜索视图，于是首页扫一次就会把上一次的旧查询又写回
    /// `view.search`，调试通道看上去像"搜索还开着"。
    #[test]
    fn shell_home_sweep_keeps_the_search_summary_empty() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        {
            let db = nova_storage::Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&server_info(), 1).expect("写服务器");
            db.upsert_items(
                &ServerId::new("srv-a"),
                &[item("dune", "沙丘", "lib-movies")],
                1,
            )
            .expect("写条目");
        }
        let local = Arc::new(crate::local::Local::open_with(&env, None).expect("打开本地状态"));
        local.set_libraries(vec![library("lib-movies", "电影")]);
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        app.ui()
            .window()
            .set_size(slint::LogicalSize::new(1280.0, 800.0));
        app.ui().set_window_w(1280.0);
        app.ui().set_window_h(800.0);
        app.set_home(&local.home(None).expect("首页"));
        let view = local.search_view("沙丘", 60).expect("搜索视图");
        assert!(!view.cards.is_empty(), "前提：「沙丘」有结果");
        app.open_search(&view);
        app.ui().show().expect("显示窗口");
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(1200));
        for _ in 0..2 {
            app.refresh_targets();
            i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(40));
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));

        // Esc 回首页：本层镜像被清空，`nova-ui` 的搜索视图还留着上一次的结果。
        shell.clear_search();
        assert!(
            !app.search_view().term.is_empty(),
            "前提：`nova-ui` 还留着旧视图"
        );
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(1200));
        for _ in 0..2 {
            app.refresh_targets();
            i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(40));
        }

        let report = shell.sweep(false);
        assert_eq!(report["ok"], serde_json::json!(true), "{report}");
        let view = shell.debug_execute(crate::debug::Command::View);
        assert_eq!(
            view["search"],
            serde_json::json!(null),
            "离开搜索页后跑 sweep 不能把旧 SearchView 写回镜像：{view}"
        );
    }

    /// 体检 R8-A2：调试通道 `tab` 切库后，`view.route` 必须报**新库**。
    ///
    /// 修复前 `App::open_library` 只在"栈顶不是 `Route::Library`"时压栈，切库后
    /// 栈顶仍是第一个进的库：页面、`current_tab`、标题都对，只有 `view.route`
    /// （`App::current_route()` 的 `Debug` 输出）停在旧 id 上。那是真的路由栈没更新，
    /// 不只是探针取值不对——快照重建之类的"当前路由 == 某库"判断会因此对着旧库做。
    #[test]
    fn tab_command_moves_the_route_to_the_new_library() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let local = Arc::new(crate::local::Local::open_with(&env, None).expect("打开本地状态"));
        // 两个库标签：离线也能走 `activate_tab` → `Local::library` 这条真实路径。
        local.set_libraries(vec![
            library("lib-a", "动画电影"),
            library("lib-b", "海外电影"),
        ]);
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        app.ui()
            .window()
            .set_size(slint::LogicalSize::new(1280.0, 800.0));
        app.ui().set_window_w(1280.0);
        app.ui().set_window_h(800.0);
        app.set_home(&local.home(None).expect("首页"));
        app.show_home();
        app.ui().show().expect("显示窗口");
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(600));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));

        let route = |id: &str, title: &str| {
            format!(
                "{:?}",
                Some(Route::Library {
                    id: id.to_owned(),
                    title: title.to_owned(),
                })
            )
        };

        for (id, title) in [("lib-a", "动画电影"), ("lib-b", "海外电影")] {
            let report = shell.debug_execute(crate::debug::Command::Tab {
                library: id.to_owned(),
            });
            assert_eq!(report["ok"], serde_json::json!(true), "{report}");
            let view = shell.debug_execute(crate::debug::Command::View);
            assert_eq!(
                view["route"],
                serde_json::json!(route(id, title)),
                "`tab {id}` 之后 `view.route` 必须是新库（页面与高亮已经切过去了）：{view}"
            );
            assert_eq!(shell.app.page(), Page::Library);
        }

        // 每次切库都是替换栈顶：返回仍然只回一层（首页）。
        assert_eq!(shell.app.navigator().len(), 2, "栈里是 [首页, 库]");
        assert!(shell.app.go_back());
        assert_eq!(shell.app.page(), Page::Home, "返回落在首页，不需要先回旧库");
    }

    /// 体检 R7-D4：扫描改了音量 / 静音而恢复**没生效**时必须留下 warn。
    ///
    /// `Shell::sweep` 需要真实事件循环才能构造，所以这里走它调用的同一个包装。
    /// 以前 `restored` 被直接丢掉，恢复失败完全静默（用户偏好被体检改掉也没人知道）。
    #[test]
    fn sweep_warns_when_the_audio_never_came_back() {
        init_test_backend();
        let app = App::new_with(AppWindow::new().expect("窗口"));
        let mut view = app.player_view();
        view.volume = 0.42;
        app.set_player(&view);

        // 恢复动作故意“失败”（不写回界面）：与真实恢复走同一条判定。
        let logs = capture_logs(|| {
            let (restored, _) = sweep_with_audio_guard(
                &app,
                |_app, _snapshot| {},
                || app.ui().invoke_player_volume_set(0.93),
            );
            assert!(!restored, "扫完仍与扫描前不同时不能返回 true");
        });
        assert!(
            logs.contains("恢复后仍与扫描前不同"),
            "恢复失败必须留下 warn：{logs}"
        );

        // 正常路径（真实恢复）不报警：否则每次体检都刷一条假失败。
        let quiet = capture_logs(|| {
            let (restored, _) = sweep_preserving_audio(&app, || {
                app.ui().invoke_player_volume_set(0.31);
            });
            assert!(restored);
        });
        assert!(quiet.is_empty(), "正常恢复不该有 warn：{quiet}");
    }

    /// 收集一段代码产生的日志（`with_default` 只在本线程与当前 scope 生效）。
    fn capture_logs(run: impl FnOnce()) -> String {
        capture_logs_at(tracing::Level::WARN, run)
    }

    /// 同上，但可以调最低级别（需要看 `info` 级的恢复日志时用）。
    fn capture_logs_at(level: tracing::Level, run: impl FnOnce()) -> String {
        /// 把日志写进共享缓冲。
        #[derive(Clone, Default)]
        struct LogSink(Arc<Mutex<Vec<u8>>>);

        impl std::io::Write for LogSink {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                let mut buffer = self
                    .0
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                buffer.extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogSink {
            type Writer = Self;

            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let sink = LogSink::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(level)
            .with_writer(sink.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, run);
        let bytes = sink
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// 体检 R9-C1 的重入回归用装配：已初始化，播放器槽为空。
    fn shell_fixture() -> (Rc<super::Shell>, tempfile::TempDir, tokio::runtime::Runtime) {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let local = Arc::new(crate::local::Local::open_with(&env, None).expect("打开本地状态"));
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        app.ui()
            .window()
            .set_size(slint::LogicalSize::new(1280.0, 800.0));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        (shell, dir, runtime)
    }

    /// 同上，再塞一个（不建引擎的）真播放器。
    ///
    /// 返回值里的目录 / runtime 由调用方正常持有到用例结束：播放器的进度 worker
    /// 靠它们（以前的 `mem::forget` 把两者泄漏在进程里）。
    fn shell_with_player_for_test() -> (Rc<super::Shell>, tempfile::TempDir, tokio::runtime::Runtime)
    {
        let (shell, dir, runtime) = shell_fixture();
        shell.install_player_for_test();
        (shell, dir, runtime)
    }

    /// 体检 R9-C1：播放器正被**同一拍**借用时，界面动作要延后，不能二次借用。
    ///
    /// 真机链路：`tick_playback` 持着 `self.player` 跑 `Player::tick`，`tick` 里的
    /// `take_snapshot()` 在同一个调用栈上同步跑完一轮 Slint 布局求值；布局一变
    /// （全屏切换后窗口尺寸变了）就同步回调字幕安全区 → `Shell::with_player`。
    /// 修复前这里的 `borrow_mut()` 直接 panic（`RefCell already borrowed`，
    /// ui.rs:627），整个进程退出。
    #[test]
    fn reentrant_player_action_is_deferred_instead_of_panicking() {
        let (shell, _dir, _runtime) = shell_with_player_for_test();
        let hits: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));

        let inner_hits = Rc::clone(&hits);
        let nested = Rc::downgrade(&shell);
        shell.with_player(move |_player| {
            inner_hits.borrow_mut().push("outer");
            if let Some(shell) = nested.upgrade() {
                let inner_hits = Rc::clone(&inner_hits);
                shell.with_player(move |_player| inner_hits.borrow_mut().push("inner"));
            }
        });

        assert_eq!(
            hits.borrow().as_slice(),
            ["outer", "inner"],
            "重入的动作不能丢（丢了就是按了没反应），也不能炸借用"
        );
    }

    /// 同上，但不靠嵌套调用：借用被心跳持着时进来的动作，要排到借用放掉之后。
    #[test]
    fn player_action_deferred_while_the_slot_is_borrowed() {
        let (shell, _dir, _runtime) = shell_with_player_for_test();
        let hits: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));

        let guard = shell.player.borrow_mut();
        let sink = Rc::clone(&hits);
        shell.with_player(move |_player| sink.borrow_mut().push("deferred"));
        assert!(hits.borrow().is_empty(), "借用中不能硬来（会 panic）");
        drop(guard);

        // 借用放掉后由心跳的收尾统一补跑。
        shell.after_player_borrow();
        assert_eq!(
            hits.borrow().as_slice(),
            ["deferred"],
            "延后的动作必须在借用放掉后真的执行"
        );
    }

    /// 补跑必须有迭代上限：动作执行时又把自己排进队列，不能把一次 drain 变成死循环。
    #[test]
    fn catch_up_drain_stops_after_the_limit() {
        fn requeue(shell: &Rc<super::Shell>, runs: Rc<std::cell::Cell<usize>>) {
            let weak = Rc::downgrade(shell);
            shell.run_player_action(Box::new(move |_slot| {
                runs.set(runs.get() + 1);
                if let Some(shell) = weak.upgrade() {
                    requeue(&shell, Rc::clone(&runs));
                }
            }));
        }

        let (shell, _dir, _runtime) = shell_with_player_for_test();
        let runs = Rc::new(std::cell::Cell::new(0usize));
        let logs = capture_logs(|| {
            // 第一次（借用空闲）当场执行；之后每次执行都再排入一个，永远排不完。
            requeue(&shell, Rc::clone(&runs));
            shell.after_player_borrow();
        });

        assert_eq!(
            runs.get(),
            super::MAX_CATCH_UP_ACTIONS + 1,
            "一次 drain 最多补跑 {} 个动作（加上第一次当场执行）",
            super::MAX_CATCH_UP_ACTIONS
        );
        assert!(
            !shell.pending_player_actions.borrow().is_empty(),
            "超过上限的剩余动作要留给下一拍"
        );
        assert!(
            logs.contains("达到上限"),
            "到上限必须留下 warn，而不是静默丢弃：{logs}"
        );
    }

    /// 全屏切换时旧的 margin 不能在 drain 里盖掉新值：字幕安全区是 last-write-wins。
    ///
    /// 真机链路：`apply_pending_view()` 同步触发 reflow，新 margin 内联执行；随后
    /// drain 又补跑先前因重入入队的旧 margin，字幕被推回旧高度。
    #[test]
    fn stale_subtitle_margin_does_not_override_the_newer_value() {
        let (shell, _dir, _runtime) = shell_with_player_for_test();

        // 借用中入队的旧值（控制层隐藏 = 0）。
        let guard = shell.player.borrow_mut();
        shell.set_player_subtitle_margin(0);
        drop(guard);
        // reflow 内联算出的新值（控制层可见 = 266px，800 高画面的 33%）。
        shell.set_player_subtitle_margin(266);

        assert_eq!(
            shell.host.borrow().subtitle_margins_for_test(),
            vec![33],
            "旧 margin 不能在 drain 里补跑，把新值盖回去"
        );
    }

    /// 借用期间槽里没有播放器：降级分支不能报出一个陈旧会话。
    #[test]
    fn degraded_player_accessors_report_no_player_when_the_slot_is_empty() {
        let (shell, _dir, _runtime) = shell_fixture();

        let guard = shell.player.borrow_mut();
        assert!(
            !shell.has_player(),
            "槽里没有播放器时，借用中也必须返回 false"
        );
        assert!(
            shell.live_player_view().is_none(),
            "槽里没有播放器时不能退回界面镜像（会报出一个陈旧会话）"
        );
        drop(guard);

        assert!(!shell.has_player());
        assert!(shell.live_player_view().is_none());
    }

    /// 有播放器时，借用期间仍然退回界面镜像（不能把降级路径整个去掉）。
    #[test]
    fn degraded_player_view_falls_back_to_the_mirror_with_a_player() {
        let (shell, _dir, _runtime) = shell_with_player_for_test();

        let guard = shell.player.borrow_mut();
        assert!(shell.has_player(), "有播放器时借用中应报告存在");
        assert!(
            shell.live_player_view().is_some(),
            "有播放器时借用中退回镜像，而不是 None"
        );
        drop(guard);
    }

    /// 复审 🟡1：`Esc` 退出后槽里仍有播放器对象（复用引擎与音量），但会话已经收尾——
    /// 两个访问器（含借用中的降级分支）都必须报告“没有播放”。
    #[test]
    fn esc_exit_reports_no_live_player_even_though_the_slot_keeps_the_object() {
        let (shell, _dir, _runtime) = shell_with_player_for_test();
        assert!(shell.has_player(), "用例前提：起播后有活会话");

        shell.exit_player(std::time::Duration::ZERO);

        // 播放器对象**留在**槽里（构造时播放器只存在这里，`.Some` 为证）：
        // 它带着引擎级状态（音量 / 静音）等下一次起播复用。
        assert!(
            shell.player.borrow().is_some(),
            "播放器对象必须留在槽里复用引擎与音量"
        );
        assert!(!shell.has_player(), "会话收尾后 has_player 必须是 false");
        assert!(
            shell.live_player_view().is_none(),
            "会话收尾后不能再报出一个陈旧的会话"
        );

        // 借用中（同一拍里重入）的降级分支也要按“活会话”判，而不是“槽里有对象”。
        let guard = shell.player.borrow_mut();
        assert!(
            !shell.has_player(),
            "借用中也不能把已收尾的播放器当成活会话"
        );
        assert!(
            shell.live_player_view().is_none(),
            "借用中不能退回镜像报出已经结束的会话"
        );
        drop(guard);
    }

    /// 复审 💡3：`stop_playback` 要丢掉残留的排队动作与字幕值，但**自己**不能被清掉。
    #[test]
    fn stop_playback_drops_queued_actions_but_runs_its_own_stop() {
        let (shell, _dir, _runtime) = shell_with_player_for_test();
        let hits: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));

        // 借用中：普通动作与字幕值都只能排队，收尾动作也会进队列。
        let guard = shell.player.borrow_mut();
        let sink = Rc::clone(&hits);
        shell.with_player(move |_player| sink.borrow_mut().push("stale"));
        shell.set_player_subtitle_margin(0);
        shell.stop_playback();

        assert_eq!(
            shell.pending_player_actions.borrow().len(),
            1,
            "队列里只应剩下 stop 自己（旧动作已被清掉），而且它在队首"
        );
        assert!(
            shell.pending_subtitle_margin.borrow().is_none(),
            "残留的字幕值不能带进下一个会话"
        );
        drop(guard);

        shell.after_player_borrow();

        assert!(
            hits.borrow().is_empty(),
            "旧动作不能跑到 stop 前面去（更不能带进新会话）：{:?}",
            hits.borrow()
        );
        assert!(
            shell.player.borrow().is_none(),
            "stop 自己必须真的执行（播放器已从槽里收走）"
        );
        assert!(!shell.has_player());
    }

    /// 复审 💡4：补跑超限的 warn 要节流（同一次连续超限只打一条），排空后再打一条
    /// 恢复日志，并且重新武装（下一次超限还要打）。
    #[test]
    fn catch_up_warning_is_throttled_and_rearmed_after_recovery() {
        fn requeue(shell: &Rc<super::Shell>, runs: Rc<std::cell::Cell<usize>>) {
            let weak = Rc::downgrade(shell);
            shell.run_player_action(Box::new(move |_slot| {
                runs.set(runs.get() + 1);
                if let Some(shell) = weak.upgrade() {
                    requeue(&shell, Rc::clone(&runs));
                }
            }));
        }

        let (shell, _dir, _runtime) = shell_with_player_for_test();
        let runs = Rc::new(std::cell::Cell::new(0usize));
        let logs = capture_logs_at(tracing::Level::INFO, || {
            requeue(&shell, Rc::clone(&runs));
            // 连续两拍都超限：只该有一条 warn。
            shell.after_player_borrow();
            shell.after_player_borrow();
            assert!(shell.catch_up_warned.get(), "超限后要记住已经警告过");

            // 队列排空（新一拍不再自激）：恢复日志一条，标志重新武装。
            shell.pending_player_actions.borrow_mut().clear();
            shell.after_player_borrow();
            assert!(!shell.catch_up_warned.get(), "排空后重新武装告警");

            // 再超限一次：又该打一条（说明恢复后确实重新武装了）。
            requeue(&shell, Rc::clone(&runs));
            shell.after_player_borrow();
        });

        assert_eq!(
            logs.matches("达到上限").count(),
            2,
            "两次超限各一条 warn，中间那拍不能重复刷：{logs}"
        );
        assert_eq!(
            logs.matches("补跑已恢复正常").count(),
            1,
            "恢复只打一条日志：{logs}"
        );
    }

    fn init_test_backend() {
        let backend = i_slint_backend_testing::TestingBackend::new(
            i_slint_backend_testing::TestingBackendOptions {
                mock_time: true,
                threading: false,
                renderer_name: Some("software".into()),
            },
        );
        let _ = slint::platform::set_platform(Box::new(backend));
    }

    fn dummy_provider() -> Arc<dyn nova_provider::MediaProvider> {
        use nova_provider::{Flavor, Provider, ProviderConfig};
        let store: Arc<dyn nova_secrets::CredentialStore> =
            Arc::new(nova_secrets::MemoryStore::new());
        Arc::new(
            Provider::new(
                Flavor::Jellyfin,
                ProviderConfig::new(ServerId::new("srv-test"), "http://127.0.0.1:8096"),
                store,
            )
            .expect("构造测试 provider"),
        )
    }

    /// 内存凭证模式（`NOVA_CREDENTIALS=memory`）下没有令牌，但本地缓存完整：
    /// 打开详情 / 起播只能读缓存，不能把“本机没令牌”当成服务端 401 写进本地库。
    #[test]
    fn offline_detail_and_playback_keep_the_auth_state() {
        use crate::env::{CredentialMode, Env};
        use crate::local::Local;
        use nova_storage::Database;

        let dir = tempfile::tempdir().expect("临时目录");
        let server_id = "srv-offline-detail";
        {
            let db = Database::open(dir.path().join("nova.db")).expect("建库");
            let mut server = server_info();
            server.id = ServerId::new(server_id);
            server.auth = AuthState::Authorized {
                user_name: "阿明".to_owned(),
                credential_key: format!("jellyfin/{server_id}/token"),
            };
            db.upsert_server(&server, 1).expect("写服务器");
            db.upsert_items(
                &ServerId::new(server_id),
                &[item("m1", "沙丘", "movies")],
                1,
            )
            .expect("写条目");
            db.upsert_sources(
                &ServerId::new(server_id),
                &[nova_core::MediaSource {
                    id: nova_core::SourceId::new("src-m1"),
                    item_id: ItemId::new("m1"),
                    name: None,
                    container: None,
                    size: None,
                    bitrate: None,
                    runtime: None,
                    streams: Vec::new(),
                }],
            )
            .expect("写播放源");
        }
        let env = Env {
            data_dir: dir.path().to_path_buf(),
            credentials: CredentialMode::Memory,
        };
        let local = Local::open_with(&env, None).expect("打开状态目录");
        assert!(
            matches!(local.status(), Status::MissingToken { .. }),
            "没有令牌应当是 MissingToken：{:?}",
            local.status()
        );
        assert!(
            local.provider_dyn().is_some(),
            "provider 允许没有令牌（否则应用内登录也没法复用）"
        );

        // 打开详情 / 起播时的那道门：没有已连接状态就不应该拿到 provider。
        assert!(
            online_provider(&local.status(), local.provider_dyn()).is_none(),
            "离线时详情 / 起播不能联网"
        );
        // 缓存仍然能渲染出详情与播放页（离线浏览是设计目标）。
        let detail = local.detail("m1").expect("读详情缓存").expect("有详情");
        assert_eq!(detail.item_id, "m1");
        let player = local.player("m1").expect("读播放页缓存").expect("有播放页");
        assert_eq!(player.title, "沙丘");

        // 一次假 401 都不应该发生：数据库里的授权状态原样保留。
        let stored = local
            .db
            .server(&ServerId::new(server_id))
            .expect("读服务器")
            .expect("服务器还在");
        assert!(
            stored.info.auth.is_authorized(),
            "离线浏览不能把会话写成 Expired：{:?}",
            stored.info.auth
        );
    }

    /// 缓存的剧集：`s1` 下三个季（`s1-0` 特别篇、`s1-1` 第一季、`s1-2` 第二季）。
    ///
    /// `base_url` 指向一个**本地 TCP 监听端口**：测试自己断言“一个连接都没有进来”，
    /// 从而证明离线路径真的没发请求（而不是“连了但失败了”）。
    fn local_with_cached_series(
        dir: &tempfile::TempDir,
        base_url: &str,
    ) -> Arc<crate::local::Local> {
        local_with_cached_series_opts(dir, base_url, true)
    }

    /// 同 [`local_with_cached_series`]，但可以选择**第二季的集要不要预先缓存**。
    ///
    /// 不缓存时用来复现「选中第 2 季、集列表还没拉回来」的那段窗口。
    fn local_with_cached_series_opts(
        dir: &tempfile::TempDir,
        base_url: &str,
        cache_second_season_episodes: bool,
    ) -> Arc<crate::local::Local> {
        use crate::env::{CredentialMode, Env};
        use nova_storage::Database;

        let server_id = ServerId::new("srv-series");
        {
            let db = Database::open(dir.path().join("nova.db")).expect("建库");
            let mut server = server_info();
            server.id = server_id.clone();
            server.base_url = base_url.to_owned();
            server.auth = AuthState::Authorized {
                user_name: "阿明".to_owned(),
                credential_key: "jellyfin/srv-series/token".to_owned(),
            };
            db.upsert_server(&server, 1).expect("写服务器");
            let mut series = item("s1", "X局密档", "lib-tv");
            series.kind = MediaKind::Series;
            let mut specials = item("s1-0", "特别篇", "s1");
            specials.kind = MediaKind::Season;
            specials.index_number = Some(0);
            let mut first = item("s1-1", "第一季", "s1");
            first.kind = MediaKind::Season;
            first.index_number = Some(1);
            first.child_count = Some(2);
            let mut second = item("s1-2", "第二季", "s1");
            second.kind = MediaKind::Season;
            second.index_number = Some(2);
            let mut episode = item("s1-1-1", "第 1 集", "s1-1");
            episode.kind = MediaKind::Episode;
            episode.index_number = Some(1);
            // 集行进度 / 「继续」判定要时长（Emby 的 children 响应可能不带，
            // 这里给一份稳定的测试数据）。
            episode.runtime = Some(std::time::Duration::from_secs(2700));
            let mut episode2 = item("s1-1-2", "第 2 集", "s1-1");
            episode2.kind = MediaKind::Episode;
            episode2.index_number = Some(2);
            episode2.runtime = Some(std::time::Duration::from_secs(2700));
            let mut previous_season = item("s1-2-1", "上一季第 1 集", "s1-2");
            previous_season.kind = MediaKind::Episode;
            previous_season.index_number = Some(1);
            previous_season.runtime = Some(std::time::Duration::from_secs(2700));
            let mut previous_season2 = item("s1-2-2", "上一季第 2 集", "s1-2");
            previous_season2.kind = MediaKind::Episode;
            previous_season2.index_number = Some(2);
            previous_season2.runtime = Some(std::time::Duration::from_secs(2700));
            let mut special = item("s1-0-1", "特别篇 1", "s1-0");
            special.kind = MediaKind::Episode;
            special.index_number = Some(1);
            let mut items = vec![series, specials, first, second, episode, episode2, special];
            if cache_second_season_episodes {
                items.push(previous_season);
                items.push(previous_season2);
            }
            db.upsert_items(&server_id, &items, 1).expect("写条目");
        }
        let env = Env {
            data_dir: dir.path().to_path_buf(),
            credentials: CredentialMode::Memory,
        };
        Arc::new(crate::local::Local::open_with(&env, None).expect("打开状态目录"))
    }

    /// 计数 provider：只实现详情刷新用到的几个方法，`sources()` 每次都记一笔。
    #[derive(Clone, Copy)]
    enum ItemFailure {
        None,
        NoToken,
        Unauthorized,
        Forbidden,
    }

    struct DetailProvider {
        item: MediaItem,
        sources_calls: Mutex<Vec<String>>,
        /// `next_up()` 拿到的剧集 id（每个请求记一笔）。
        next_up_calls: Mutex<Vec<String>>,
        /// `next_up()` 的返回值（`None` = 服务端说“整部看完”）。
        next_up: Option<MediaItem>,
        /// `children_report()` 能返回的子项（按父项过滤；默认空）。
        children: Vec<MediaItem>,
        /// 顺序断言用：`item()` 被调用时记一笔。
        log: Option<Arc<Mutex<Vec<&'static str>>>>,
        item_failure: ItemFailure,
        /// 代次守卫测试用：`item()` 先等这个信号再返回，让测试有机会开始新会话。
        gate: Option<Arc<tokio::sync::Semaphore>>,
    }

    impl DetailProvider {
        fn new(item: MediaItem) -> Self {
            Self {
                item,
                sources_calls: Mutex::new(Vec::new()),
                next_up_calls: Mutex::new(Vec::new()),
                next_up: None,
                children: Vec::new(),
                log: None,
                item_failure: ItemFailure::None,
                gate: None,
            }
        }

        /// `NextUp` 返回这一集（`None` = 服务端说整部看完）。
        fn with_next_up(mut self, item: Option<MediaItem>) -> Self {
            self.next_up = item;
            self
        }

        /// `children_report()` 返回的子项（季 / 集）。
        fn with_children(mut self, children: Vec<MediaItem>) -> Self {
            self.children = children;
            self
        }

        fn next_up_calls(&self) -> Vec<String> {
            match self.next_up_calls.lock() {
                Ok(calls) => calls.clone(),
                Err(poisoned) => poisoned.into_inner().clone(),
            }
        }

        /// 回拉顺序测试用：`item()` 记一笔到共享日志。
        fn logging(item: MediaItem, log: Arc<Mutex<Vec<&'static str>>>) -> Self {
            Self {
                log: Some(log),
                ..Self::new(item)
            }
        }

        fn failing(
            item: MediaItem,
            log: Arc<Mutex<Vec<&'static str>>>,
            item_failure: ItemFailure,
        ) -> Self {
            Self {
                item_failure,
                ..Self::logging(item, log)
            }
        }

        fn gated(
            item: MediaItem,
            log: Arc<Mutex<Vec<&'static str>>>,
            gate: Arc<tokio::sync::Semaphore>,
        ) -> Self {
            Self {
                gate: Some(gate),
                ..Self::logging(item, log)
            }
        }

        fn sources_calls(&self) -> Vec<String> {
            match self.sources_calls.lock() {
                Ok(calls) => calls.clone(),
                Err(poisoned) => poisoned.into_inner().clone(),
            }
        }
    }

    #[async_trait::async_trait]
    impl nova_provider::MediaProvider for DetailProvider {
        fn kind(&self) -> ServerKind {
            ServerKind::Jellyfin
        }

        fn base_url(&self) -> &str {
            "http://127.0.0.1:1"
        }

        fn server_info(&self) -> ServerInfo {
            server_info()
        }

        async fn public_info_as_server_info(
            &self,
        ) -> Result<ServerInfo, nova_provider::ProviderError> {
            unreachable!("测试只关心详情刷新")
        }

        async fn public_info(
            &self,
        ) -> Result<nova_provider::PublicServerInfo, nova_provider::ProviderError> {
            unreachable!("测试只关心详情刷新")
        }

        async fn authenticate(
            &self,
            _user: &str,
            _password: &nova_secrets::SecretString,
        ) -> Result<ServerInfo, nova_provider::ProviderError> {
            unreachable!("测试只关心详情刷新")
        }

        async fn libraries(&self) -> Result<Vec<Library>, nova_provider::ProviderError> {
            unreachable!("测试只关心详情刷新")
        }

        async fn items(
            &self,
            _query: nova_provider::ItemQuery,
        ) -> Result<nova_provider::Page<MediaItem>, nova_provider::ProviderError> {
            unreachable!("测试只关心详情刷新")
        }

        async fn item(&self, _id: &ItemId) -> Result<MediaItem, nova_provider::ProviderError> {
            if let Some(log) = &self.log {
                match log.lock() {
                    Ok(mut entries) => entries.push("item"),
                    Err(poisoned) => poisoned.into_inner().push("item"),
                }
            }
            if let Some(gate) = &self.gate {
                let _ = gate.acquire().await;
                if let Some(log) = &self.log {
                    match log.lock() {
                        Ok(mut entries) => entries.push("item-gated"),
                        Err(poisoned) => poisoned.into_inner().push("item-gated"),
                    }
                }
            }
            match self.item_failure {
                ItemFailure::None => Ok(self.item.clone()),
                ItemFailure::NoToken => Err(nova_provider::ProviderError::NoToken),
                ItemFailure::Unauthorized => Err(nova_provider::ProviderError::Unauthorized),
                ItemFailure::Forbidden => Err(nova_provider::ProviderError::Forbidden),
            }
        }

        async fn children(
            &self,
            _id: &ItemId,
        ) -> Result<Vec<MediaItem>, nova_provider::ProviderError> {
            Ok(Vec::new())
        }

        async fn children_report(
            &self,
            id: &ItemId,
        ) -> Result<ChildrenReport, nova_provider::ProviderError> {
            Ok(ChildrenReport {
                items: self
                    .children
                    .iter()
                    .filter(|child| child.parent_id.as_ref() == Some(id))
                    .cloned()
                    .collect(),
                dropped_virtual: 0,
            })
        }

        async fn next_up(
            &self,
            series: &ItemId,
        ) -> Result<Option<MediaItem>, nova_provider::ProviderError> {
            match self.next_up_calls.lock() {
                Ok(mut calls) => calls.push(series.as_str().to_owned()),
                Err(poisoned) => poisoned.into_inner().push(series.as_str().to_owned()),
            }
            Ok(self.next_up.clone())
        }

        async fn sources(
            &self,
            id: &ItemId,
        ) -> Result<Vec<nova_core::MediaSource>, nova_provider::ProviderError> {
            match self.sources_calls.lock() {
                Ok(mut calls) => calls.push(id.as_str().to_owned()),
                Err(poisoned) => poisoned.into_inner().push(id.as_str().to_owned()),
            }
            Ok(Vec::new())
        }

        async fn stream_target(
            &self,
            _item: &ItemId,
            _source: &nova_core::SourceId,
        ) -> Result<nova_provider::StreamTarget, nova_provider::ProviderError> {
            unreachable!("测试只关心详情刷新")
        }

        async fn report_started(
            &self,
            _progress: &nova_core::PlaybackProgress,
        ) -> Result<(), nova_provider::ProviderError> {
            Ok(())
        }

        async fn report_stopped(
            &self,
            _progress: &nova_core::PlaybackProgress,
        ) -> Result<(), nova_provider::ProviderError> {
            Ok(())
        }

        async fn report_progress(
            &self,
            _progress: &nova_core::PlaybackProgress,
        ) -> Result<(), nova_provider::ProviderError> {
            Ok(())
        }

        async fn image(
            &self,
            _request: nova_provider::ImageRequest,
        ) -> Result<Vec<u8>, nova_provider::ProviderError> {
            unreachable!("测试只关心详情刷新")
        }

        async fn logout(&self) -> Result<(), nova_provider::ProviderError> {
            Ok(())
        }
    }

    /// S4 bug：打开**剧集**详情时不能对剧集本体调 `PlaybackInfo`。
    ///
    /// Emby 对剧集 / 季的 `PlaybackInfo` 回 HTTP 500（`client.rs` 只把 400 / 404 当
    /// 「容器条目，空结果」），而幂等 GET 遇到 5xx 会重试（最多 3 次）：修复前这里
    /// 白白发 3 个请求、详情页多等几百毫秒，还留一条「拉取播放源失败」的 warn。
    /// 修复后剧集 / 季的片源直接记空（`fetch_detail_data`），电影仍取一次。
    #[test]
    fn series_detail_does_not_ask_for_playback_sources() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let mut series = item("s9", "另一部剧", "lib-tv");
        series.kind = MediaKind::Series;
        let provider = Arc::new(DetailProvider::new(series));
        let dyn_provider: Arc<dyn MediaProvider> = provider.clone();
        let warn = super::WarnThrottle::default();

        let refreshed =
            runtime.block_on(super::fetch_detail_data(dyn_provider, "s9", &local, &warn));
        assert!(refreshed.is_some(), "剧集详情应当写回缓存并重建");
        assert!(
            provider.sources_calls().is_empty(),
            "剧集 / 季不该取 PlaybackInfo（Emby 回 500）：{:?}",
            provider.sources_calls()
        );
    }

    /// 同一道接缝：电影照旧取一次片源（行为不变）。
    #[test]
    fn movie_detail_still_asks_for_playback_sources_once() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let movie = item("m1", "电影", "lib-movie");
        let provider = Arc::new(DetailProvider::new(movie));
        let dyn_provider: Arc<dyn MediaProvider> = provider.clone();
        let warn = super::WarnThrottle::default();

        let refreshed =
            runtime.block_on(super::fetch_detail_data(dyn_provider, "m1", &local, &warn));
        let (detail, series) = refreshed.expect("电影详情应当写回缓存并重建");
        assert_eq!(provider.sources_calls(), ["m1"], "电影要取一次片源");
        assert!(detail.playable, "电影保留播放入口");
        assert_eq!(detail.play_target.as_deref(), Some("m1"));
        assert!(series.is_none(), "电影没有选集");
    }

    /// 离线时剧集详情只读缓存：一条请求都不发（本地监听端口零连接），
    /// 季 / 集也照样拿得到（否则离线打开剧集就是空空的一页）。
    #[tokio::test]
    async fn offline_series_detail_reads_only_the_cache() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("本地监听");
        listener.set_nonblocking(true).expect("非阻塞");
        let base_url = format!("http://{}", listener.local_addr().expect("地址"));
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, &base_url);
        assert!(
            matches!(local.status(), Status::MissingToken { .. }),
            "没有令牌应当是 MissingToken：{:?}",
            local.status()
        );
        assert!(
            local.provider_dyn().is_some(),
            "前提：provider 存在，只是不该被用"
        );

        // 详情页那道门 + 选集拉取：离线时都拿不到 provider。
        let provider = online_provider(&local.status(), local.provider_dyn());
        assert!(provider.is_none(), "离线时不能联网拉季 / 集");
        let fetched = super::fetch_series(
            provider,
            &ItemId::new("s1"),
            &local,
            &super::WarnThrottle::default(),
        )
        .await;
        assert!(fetched.is_none(), "离线时不拉季 / 集");
        assert!(
            listener.accept().is_err(),
            "离线路径不能发出任何请求（否则这里会有一条连接）"
        );

        // 缓存里的季 / 集完整：默认季 = 第一季（季号 > 0），特别篇排最后。
        let series = local
            .series_episodes("s1")
            .expect("读选集缓存")
            .expect("缓存里有剧集");
        let indexes: Vec<Option<u32>> = series.seasons.iter().map(|s| s.index_number).collect();
        assert_eq!(indexes, [Some(1), Some(2), Some(0)], "特别篇排最后");
        assert_eq!(series.selected.as_deref(), Some("s1-1"));
        assert_eq!(
            series
                .episodes
                .iter()
                .map(|episode| episode.id.as_str())
                .collect::<Vec<_>>(),
            ["s1-1-1", "s1-1-2"]
        );
    }

    /// 切季（`Shell::load_season`）离线时只重排缓存，不发请求也不动详情。
    #[test]
    fn load_season_offline_only_touches_the_cache() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));

        shell.load_season("s1", "s1-0");

        let state = shell.state.borrow();
        let series = state.series.as_ref().expect("切季后应当有选集数据");
        assert_eq!(series.selected.as_deref(), Some("s1-0"));
        assert_eq!(series.selected_index, Some(0), "特别篇的季号是 0");
        assert_eq!(
            series
                .episodes
                .iter()
                .map(|episode| episode.id.as_str())
                .collect::<Vec<_>>(),
            ["s1-0-1"],
            "切到特别篇要换成特别篇的集"
        );
    }

    /// S4b：打开剧集详情时和季 / 集一起拉一次 `NextUp`（整部剧的下一集），
    /// hero 的文案与 `play_target` 用它的结论；季号缺失时按季 id 查缓存补。
    ///
    /// 修复前 hero 只看默认季（本地规则），第 1 季看完时不会跳到第 2 季。
    #[test]
    fn series_detail_fetches_next_up_and_the_hero_uses_it() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");

        let mut series = item("s9", "另一部剧", "lib-tv");
        series.kind = MediaKind::Series;
        let mut first = item("s9-1", "第一季", "s9");
        first.kind = MediaKind::Season;
        first.index_number = Some(1);
        let mut second = item("s9-2", "第二季", "s9");
        second.kind = MediaKind::Season;
        second.index_number = Some(2);
        let mut watched = item("s9-1-1", "第 1 集", "s9-1");
        watched.kind = MediaKind::Episode;
        watched.index_number = Some(1);
        watched.user_data.played = true;
        // 服务端的下一集在第 2 季（默认季是第 1 季），**没给季号**。
        let mut next = item("s9-2-1", "第二季第 1 集", "s9-2");
        next.kind = MediaKind::Episode;
        next.index_number = Some(1);
        let provider = Arc::new(
            DetailProvider::new(series)
                .with_children(vec![first, second, watched])
                .with_next_up(Some(next)),
        );
        let dyn_provider: Arc<dyn MediaProvider> = provider.clone();
        let warn = super::WarnThrottle::default();

        let refreshed =
            runtime.block_on(super::fetch_detail_data(dyn_provider, "s9", &local, &warn));
        let (_detail, series) = refreshed.expect("剧集详情应当写回缓存并重建");
        assert_eq!(
            provider.next_up_calls(),
            ["s9"],
            "打开剧集详情要和季 / 集一起发一次 NextUp（整部剧，不是某一季）"
        );
        assert!(series.is_some(), "选集数据照常");
        // hero 由 `Shell::apply_detail` 用这份缓存填（`apply_series_to_detail`）。
        let hero = local.series_hero_play("s9").expect("hero");
        assert_eq!(
            hero.target, "s9-2-1",
            "第 1 季看完 → 第 2 季第 1 集（跨季；本地规则做不到）"
        );
        assert_eq!(hero.label, "播放 第2季第1集", "季号由缓存里的季补上");
        assert_eq!(
            hero.source,
            views::HeroPlaySource::NextUp,
            "服务端结论已经生效"
        );
        assert!(
            local
                .db
                .item(&ServerId::new("srv-series"), &ItemId::new("s9-2-1"))
                .expect("读条目")
                .is_some(),
            "NextUp 的集要写进缓存：`play_episode` 的归属校验与起播都要找得到它"
        );
    }

    /// QA 观察（S4b 顺带修）：选中第 2 季之后，集列表还带着第 1 季的集好几秒。
    ///
    /// 修复前 `load_season` 只改 `state.series`、不重贴详情视图：界面上「第 2 季」的
    /// 标签配着上一季的集，这期间按 Enter 还能播到旧季的集。修复后选中季的那一刻就
    /// 按缓存重贴：缓存里没有这一季的集 → 列表立刻清空（面板给「正在加载…」/ 空态）。
    #[test]
    fn switching_to_an_uncached_season_clears_the_old_episode_list() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        // 第 2 季的集不在缓存里（模拟还没拉回来的那一小段时间）。
        let local = local_with_cached_series_opts(&dir, "http://127.0.0.1:1", false);
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));

        shell.show_cached_detail("s1", None);
        {
            let state = shell.state.borrow();
            let detail = state.detail.as_ref().expect("详情");
            let ids: Vec<&str> = detail
                .episodes
                .iter()
                .map(|episode| episode.item_id.as_str())
                .collect();
            assert_eq!(ids, ["s1-1-1", "s1-1-2"], "前提：先贴的是第 1 季的集");
        }

        shell.load_season("s1", "s1-2");

        let state = shell.state.borrow();
        assert_eq!(
            state
                .series
                .as_ref()
                .and_then(|series| series.selected_index),
            Some(2),
            "选中季已经切到第 2 季"
        );
        let detail = state.detail.as_ref().expect("详情");
        assert!(
            detail.episodes.is_empty(),
            "缓存里没有第 2 季的集时要立刻清空列表，不能留着第 1 季的集：{:?}",
            detail
                .episodes
                .iter()
                .map(|episode| episode.item_id.as_str())
                .collect::<Vec<_>>()
        );
    }

    /// 切到还没缓存的季时集列表被清空：焦点若停在已经不存在的集行上，要收回季
    /// 选择器（行 1），否则方向键 / `Enter` 落在一个界面上不存在的行上。
    #[test]
    fn clearing_the_episode_list_moves_focus_off_the_missing_rows() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series_opts(&dir, "http://127.0.0.1:1", false);
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));

        shell.show_cached_detail("s1", None);
        let base = {
            let state = shell.state.borrow();
            let detail = state.detail.as_ref().expect("详情");
            nova_ui::pages::detail::episode_base(detail)
        };
        // 焦点停在某一集上（第 1 季有 2 集，行号 base..base+1）。
        app.ui().set_detail_focus((base + 1) as i32);

        shell.load_season("s1", "s1-2");

        let state = shell.state.borrow();
        let detail = state.detail.as_ref().expect("详情");
        assert!(detail.episodes.is_empty(), "前提：集列表已清空");
        assert_eq!(
            app.ui().get_detail_focus(),
            1,
            "焦点要收回到季选择器（行 1），不能停在不存在的集行上"
        );
    }

    /// S4b：hero 按**整部剧**算，切季不改变它（服务端 NextUp 与面板选中的季无关）。
    #[test]
    fn switching_season_does_not_change_the_hero() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        // 服务端的下一集落在第 2 季，有续播点。
        let mut next = item("s1-2-1", "上一季第 1 集", "s1-2");
        next.kind = MediaKind::Episode;
        next.index_number = Some(1);
        next.parent_index_number = Some(2);
        next.user_data.resume_position = std::time::Duration::from_secs(120);
        let seq = local.begin_next_up_request("s1");
        assert!(local.apply_next_up(
            &ItemId::new("s1"),
            seq,
            views::NextUpOutcome::Episode(Box::new(next))
        ));

        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));

        shell.show_cached_detail("s1", None);
        let before = {
            let state = shell.state.borrow();
            let detail = state.detail.as_ref().expect("详情");
            (
                detail.play_target.clone(),
                detail.play_label.clone(),
                detail.playable,
            )
        };
        assert_eq!(
            before,
            (
                Some("s1-2-1".to_owned()),
                "继续 第2季第1集".to_owned(),
                true
            ),
            "hero 用服务端的下一集"
        );

        shell.load_season("s1", "s1-1");

        let state = shell.state.borrow();
        assert_eq!(
            state
                .series
                .as_ref()
                .and_then(|series| series.selected_index),
            Some(1),
            "面板已经切到第 1 季"
        );
        let detail = state.detail.as_ref().expect("详情");
        assert_eq!(
            (
                detail.play_target.clone(),
                detail.play_label.clone(),
                detail.playable
            ),
            before,
            "切季不改变 hero：它按整部剧算"
        );
    }

    /// S2：剧集详情的选集面板接上界面后，Enter 播的是**焦点所在那一集**的 id。
    ///
    /// 这里走一遍真正的数据装配（`local.detail` + `local.series_episodes` →
    /// `apply_detail` → `DetailView.seasons/episodes`），再用键盘 Enter 触发
    /// `play_episode`；`play` 回调直接截获（不起播放器 / 不发网络请求）。
    /// 修复前剧集页没有选集面板，Enter 只会切「我的列表」。
    #[test]
    fn enter_on_an_episode_row_plays_that_episode() {
        use slint::Model as _;

        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));

        // 路由 + 数据（与 `Shell::open_detail` 的落地路径同构）。
        app.open_detail("s1");
        let detail = local.detail("s1").expect("读详情").expect("有详情");
        let series = local
            .series_episodes("s1")
            .expect("读选集")
            .expect("是剧集");
        shell.apply_detail(0, detail, Some(series));

        let view = app.ui().get_detail();
        assert_eq!(view.episodes.row_count(), 2, "默认季（第一季）有 2 集");
        let base = app.ui().get_detail_episode_base();
        assert_eq!(base, 2, "三个季 → 有季选择器，第一集从 2 开始");

        let played = Rc::new(RefCell::new(None::<String>));
        let sink = Rc::clone(&played);
        app.on_play(move |id| *sink.borrow_mut() = Some(id.to_string()));

        // 焦点到第二集，Enter。
        app.ui().set_detail_focus(base + 1);
        assert!(app.handle_key(nova_ui::KeyCommand::Accept));

        assert_eq!(
            played.borrow().as_deref(),
            Some("s1-1-2"),
            "播放的必须是焦点所在的那一集"
        );
        assert!(matches!(
            app.current_route(),
            Some(nova_ui::Route::Player { item_id }) if item_id == "s1-1-2"
        ));
    }

    /// `ProgressSink` 顺序记录器：`report` → `"progress"`，`stop` → `"stop"`。
    struct OrderedSink {
        log: Arc<Mutex<Vec<&'static str>>>,
        stop_error: Option<nova_playback::ReportError>,
        /// 只接受这个条目的进度；其它条目一律 `Rejected`（模拟补发队列里的永久失败项）。
        only_item: Option<String>,
        /// 阻塞信号：`report` 先等它（证明退出播放不阻塞界面线程）。
        gate: Option<Arc<tokio::sync::Semaphore>>,
        /// `report` 要返回的错误（模拟 `Exit` 上报 401 等）。
        report_error: Option<nova_playback::ReportError>,
    }

    impl OrderedSink {
        fn new(
            log: Arc<Mutex<Vec<&'static str>>>,
            stop_error: Option<nova_playback::ReportError>,
            only_item: Option<String>,
            gate: Option<Arc<tokio::sync::Semaphore>>,
        ) -> Self {
            Self {
                log,
                stop_error,
                only_item,
                gate,
                report_error: None,
            }
        }

        fn with_report_error(mut self, error: nova_playback::ReportError) -> Self {
            self.report_error = Some(error);
            self
        }
    }

    fn push_log(log: &Arc<Mutex<Vec<&'static str>>>, entry: &'static str) {
        match log.lock() {
            Ok(mut entries) => entries.push(entry),
            Err(poisoned) => poisoned.into_inner().push(entry),
        }
    }

    #[async_trait::async_trait]
    impl nova_playback::ProgressSink for OrderedSink {
        async fn report(
            &self,
            progress: &nova_core::PlaybackProgress,
        ) -> Result<(), nova_playback::ReportError> {
            if let Some(gate) = &self.gate {
                let _ = gate.acquire().await;
            }
            if let Some(error) = self.report_error {
                return Err(error);
            }
            if let Some(only) = &self.only_item
                && progress.item_id.as_str() != only
            {
                push_log(&self.log, "rejected");
                // 可重试：模拟“旧的永久失败项”仍留在补发队列里。
                return Err(nova_playback::ReportError::Transient);
            }
            push_log(&self.log, "progress");
            Ok(())
        }

        async fn stop(
            &self,
            _progress: &nova_core::PlaybackProgress,
        ) -> Result<(), nova_playback::ReportError> {
            push_log(&self.log, "stop");
            match self.stop_error {
                Some(error) => Err(error),
                None => Ok(()),
            }
        }

        fn last_report_unauthorized(&self, _progress: &nova_core::PlaybackProgress) -> bool {
            matches!(
                self.report_error,
                Some(nova_playback::ReportError::Unauthorized)
            )
        }
    }

    fn multi_thread_runtime() -> tokio::runtime::Runtime {
        // 与生产 `build_runtime` 一致：退出播放后在后台任务里等 `Exit` 完成并回拉
        // 观看状态，current_thread 上等不到另一条任务。
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime")
    }

    /// wiremock 是否收到过任何请求（零请求断言的唯一取值入口）。
    fn mock_received_any(runtime: &tokio::runtime::Runtime, mock: &wiremock::MockServer) -> bool {
        !runtime
            .block_on(async { mock.received_requests().await.unwrap_or_default() })
            .is_empty()
    }

    /// 把本地缓存里的续播点改成 `secs`（模拟旧缓存 / 离线时留下的值）。
    fn seed_local_resume(local: &crate::local::Local, id: &str, secs: u64) {
        let server = ServerId::new("srv-series");
        let mut item = local
            .db
            .item(&server, &ItemId::new(id))
            .expect("读条目")
            .expect("条目存在");
        item.user_data.resume_position = std::time::Duration::from_secs(secs);
        item.user_data.played = false;
        local.db.upsert_items(&server, &[item], 1).expect("写条目");
    }

    fn local_resume(local: &crate::local::Local, id: &str) -> std::time::Duration {
        local
            .db
            .item(&ServerId::new("srv-series"), &ItemId::new(id))
            .expect("读条目")
            .expect("条目存在")
            .user_data
            .resume_position
    }

    fn log_entries(log: &Arc<Mutex<Vec<&'static str>>>) -> Vec<&'static str> {
        match log.lock() {
            Ok(entries) => entries.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn wait_for_log_entry(log: &Arc<Mutex<Vec<&'static str>>>, entry: &'static str) {
        let deadline = std::time::Instant::now() + UI_SETTLE_TIMEOUT;
        while std::time::Instant::now() < deadline {
            if log_entries(log).contains(&entry) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("等待日志 {entry:?} 超时：{:?}", log_entries(log));
    }

    /// 等后台任务把 `PlaybackSettled` 投回主线程（不是“队列里随便有东西”）。
    ///
    /// 故意**不**排空队列：这一步就是要看到那条消息，处理它的是调用方随后的
    /// `channel_drain`。
    fn wait_for_playback_settled(shell: &super::Shell) {
        let deadline = std::time::Instant::now() + UI_SETTLE_TIMEOUT;
        while std::time::Instant::now() < deadline {
            if has_playback_settled(shell) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("等待退出播放的 PlaybackSettled 超时");
    }

    fn has_playback_settled(shell: &super::Shell) -> bool {
        super::lock(&shell.channel.queue)
            .iter()
            .any(|message| matches!(message, super::UiMessage::PlaybackSettled))
    }

    fn wait_for_status_expired(local: &crate::local::Local) {
        let deadline = std::time::Instant::now() + UI_SETTLE_TIMEOUT;
        while std::time::Instant::now() < deadline {
            if matches!(local.status(), Status::Expired { .. }) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("等待会话过期超时：{:?}", local.status());
    }

    /// 搭好「详情页 → 播放某一集 → 播放器会话」的现场（与 `open_detail` /
    /// `invoke_play_episode` 的落地路径同构）。
    fn shell_playing_episode(
        app: &Rc<App>,
        shell: &Rc<super::Shell>,
        detail_id: &str,
        episode_id: &str,
    ) {
        app.open_detail(detail_id);
        let detail = shell
            .local
            .detail(detail_id)
            .expect("读详情")
            .expect("有详情");
        let series = shell
            .local
            .series_episodes(detail_id)
            .expect("读选集")
            .expect("是剧集");
        shell.apply_detail(0, detail, Some(series));
        app.ui().invoke_play_episode(episode_id.into());
        assert!(
            matches!(
                app.current_route(),
                Some(Route::Player { item_id }) if item_id == episode_id
            ),
            "前提：起播的是点到的这一集"
        );
        shell.install_player_for_test();
        let episode = episode_id.to_owned();
        shell.with_player(move |player| {
            player.start_session_at_for_test(
                &episode,
                std::time::Duration::from_secs(600),
                std::time::Duration::from_secs(2700),
            );
        });
    }

    fn replace_player_sink_with(shell: &Rc<super::Shell>, sink: Arc<OrderedSink>) {
        let mut slot = shell.player.borrow_mut();
        slot.as_mut().expect("播放器已安装").use_progress_for_test(
            &shell.local,
            &shell.runtime,
            sink,
        );
    }

    fn replace_player_sink(
        shell: &Rc<super::Shell>,
        log: &Arc<Mutex<Vec<&'static str>>>,
        stop_error: Option<nova_playback::ReportError>,
    ) {
        replace_player_sink_with(
            shell,
            Arc::new(OrderedSink::new(Arc::clone(log), stop_error, None, None)),
        );
    }

    /// 退出播放后：等 `Exit`（report + stop）真正处理完 → 回拉服务端 `item()` →
    /// 写回缓存 → 重建详情。服务端把续播点裁成 0（4 秒试播低于默认 5%）时，
    /// 本地也必须是 0，而不是界面读到的位置。
    #[test]
    fn exit_playback_refetches_the_server_trimmed_progress() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        seed_local_resume(&local, "s1-1-1", 600);
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = multi_thread_runtime();
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));

        shell_playing_episode(&app, &shell, "s1", "s1-1-1");
        assert_eq!(
            app.ui().get_detail().play_label.as_str(),
            "继续 第1季第1集",
            "前提：旧缓存里有一个续播点"
        );

        let log = Arc::new(Mutex::new(Vec::new()));
        replace_player_sink(&shell, &log, None);
        // 服务端裁剪后的条目：4 秒试播低于 5%，续播点是 0。
        let server_item = {
            let mut item = local
                .db
                .item(&ServerId::new("srv-series"), &ItemId::new("s1-1-1"))
                .expect("读条目")
                .expect("条目存在");
            item.user_data.resume_position = std::time::Duration::ZERO;
            item.user_data.played = false;
            item
        };
        let provider = Arc::new(DetailProvider::logging(server_item, Arc::clone(&log)));
        shell.refetch_provider.replace(Some(provider));

        shell.exit_player(std::time::Duration::from_secs(600));
        wait_for_playback_settled(&shell);
        super::drain(&shell.channel.queue);

        assert_eq!(
            log_entries(&log),
            ["progress", "stop", "item"],
            "回拉必须排在 Exit 的 report / stop 之后"
        );
        assert_eq!(
            local_resume(&local, "s1-1-1"),
            std::time::Duration::ZERO,
            "本地以服务端裁剪后的续播点为准"
        );
        assert_eq!(
            shell
                .state
                .borrow()
                .detail
                .as_ref()
                .expect("详情")
                .play_label,
            "播放 第1季第1集",
            "详情按回拉结果重建"
        );
        assert!(app.go_back());
        assert_eq!(app.ui().get_detail().play_label.as_str(), "播放 第1季第1集");
    }

    /// `Exit` 上报失败（`stop` 被拒 / 超时）时不回拉：服务端没存新值，读回来是旧的。
    #[test]
    fn failed_exit_report_does_not_refetch_progress() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        seed_local_resume(&local, "s1-1-1", 600);
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = multi_thread_runtime();
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));

        shell_playing_episode(&app, &shell, "s1", "s1-1-1");
        let log = Arc::new(Mutex::new(Vec::new()));
        replace_player_sink(&shell, &log, Some(nova_playback::ReportError::Rejected));
        let provider = Arc::new(DetailProvider::logging(
            {
                let mut item = local
                    .db
                    .item(&ServerId::new("srv-series"), &ItemId::new("s1-1-1"))
                    .expect("读条目")
                    .expect("条目存在");
                item.user_data.resume_position = std::time::Duration::ZERO;
                item
            },
            Arc::clone(&log),
        ));
        shell.refetch_provider.replace(Some(provider));

        shell.exit_player(std::time::Duration::from_secs(600));
        wait_for_log_entry(&log, "stop");

        assert_eq!(log_entries(&log), ["progress", "stop"], "上报失败时不回拉");
        assert!(!has_playback_settled(&shell), "失败分支不再发第二次重建");
        assert_eq!(
            local_resume(&local, "s1-1-1"),
            std::time::Duration::from_secs(600),
            "本地保持原样"
        );
    }

    /// R1：`NotReported`（一直没拿到会话标识）退出后，player 已经把本次位置写进本地缓存，
    /// 后台任务必须照样投递 `PlaybackSettled`，让详情按缓存重建出续播点。
    ///
    /// 修复前这条分支直接 `return`：退出时那次重建（`finish_playback_refresh`）跑在
    /// 写缓存之前，详情就一直停在「播放」，看不到本次续播点。
    #[test]
    fn not_reported_exit_rebuilds_the_detail_from_the_local_resume_point() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        // 缓存里没有进度：本次 600s 只能来自 player 写的本地续播点。
        seed_local_resume(&local, "s1-1-1", 0);
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = multi_thread_runtime();
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));

        shell_playing_episode(&app, &shell, "s1", "s1-1-1");
        assert_eq!(
            app.ui().get_detail().play_label.as_str(),
            "播放 第1季第1集",
            "前提：缓存里没有续播点"
        );
        // 本会话一直没拿到服务端会话标识：退出时最后补取一次也拿不到（本地令牌不可用）
        // → player 写本地缓存 → `NotReported`。
        shell.with_player(crate::player::Player::mark_awaiting_session_id_for_test);
        let log = Arc::new(Mutex::new(Vec::new()));
        let server_item = local
            .db
            .item(&ServerId::new("srv-series"), &ItemId::new("s1-1-1"))
            .expect("读条目")
            .expect("条目存在");
        shell
            .refetch_provider
            .replace(Some(Arc::new(DetailProvider::logging(
                server_item,
                Arc::clone(&log),
            ))));

        shell.exit_player(std::time::Duration::from_secs(600));
        wait_for_playback_settled(&shell);
        super::drain(&shell.channel.queue);

        assert!(
            !log_entries(&log).contains(&"item"),
            "NotReported 不回拉：服务端那边是旧值: {:?}",
            log_entries(&log)
        );
        assert_eq!(
            local_resume(&local, "s1-1-1"),
            std::time::Duration::from_secs(600),
            "本次位置要留在本地缓存里"
        );
        assert_eq!(
            shell
                .state
                .borrow()
                .detail
                .as_ref()
                .expect("详情")
                .play_label,
            "继续 第1季第1集",
            "PlaybackSettled 后详情要按本地续播点重建"
        );
        // 返回详情页后仍然是同一个结论（不是只在播放页重建了一次）。
        assert!(app.go_back());
        assert_eq!(app.ui().get_detail().play_label.as_str(), "继续 第1季第1集");
    }

    /// 离线退出：没有上报通道，本地不写续播点、也不回拉（本地保持原样）。
    #[test]
    fn offline_exit_leaves_local_progress_untouched() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        seed_local_resume(&local, "s1-1-1", 600);
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = multi_thread_runtime();
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));

        shell_playing_episode(&app, &shell, "s1", "s1-1-1");
        // 注入一个会记日志的 provider：离线时它一次都不该被调用。
        let log = Arc::new(Mutex::new(Vec::new()));
        let server_item = local
            .db
            .item(&ServerId::new("srv-series"), &ItemId::new("s1-1-1"))
            .expect("读条目")
            .expect("条目存在");
        shell
            .refetch_provider
            .replace(Some(Arc::new(DetailProvider::logging(
                server_item,
                Arc::clone(&log),
            ))));
        // 不替换 sink：本地是 MissingToken，`Exit` 上报会得到 `NoToken` → 未送达。
        shell.exit_player(std::time::Duration::from_secs(600));
        // 未送达分支不投递任何消息，没有可等的「已处理」信号：封窗内每轮先排空
        // 消息，再确认后台既没回拉、也没改本地续播点。
        drain_expecting_nothing(
            &shell,
            "离线退出不得回拉 / 不得改本地续播点",
            QUIET_WINDOW,
            || {
                log_entries(&log).contains(&"item")
                    || local_resume(&local, "s1-1-1") != std::time::Duration::from_secs(600)
            },
        );

        assert!(
            !log_entries(&log).contains(&"item"),
            "离线时一条回拉请求都不发：{:?}",
            log_entries(&log)
        );
        assert!(!has_playback_settled(&shell), "未送达分支不再发第二次重建");
        assert_eq!(
            local_resume(&local, "s1-1-1"),
            std::time::Duration::from_secs(600),
            "离线时本地续播点保持原样（等下次联网刷新）"
        );
    }

    /// 退出播放不阻塞界面：`player_exit` 只提交 `Exit` 就返回，不等上报完成。
    #[test]
    fn exit_player_does_not_wait_for_the_exit_report() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = multi_thread_runtime();
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));

        shell_playing_episode(&app, &shell, "s1", "s1-1-1");
        let log = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        replace_player_sink_with(
            &shell,
            Arc::new(OrderedSink::new(
                Arc::clone(&log),
                None,
                None,
                Some(Arc::clone(&gate)),
            )),
        );
        let server_item = local
            .db
            .item(&ServerId::new("srv-series"), &ItemId::new("s1-1-1"))
            .expect("读条目")
            .expect("条目存在");
        shell
            .refetch_provider
            .replace(Some(Arc::new(DetailProvider::logging(
                server_item,
                Arc::clone(&log),
            ))));

        let start = std::time::Instant::now();
        shell.exit_player(std::time::Duration::from_secs(600));
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "退出播放不能等上报（实际 {elapsed:?}）"
        );
        assert!(
            log_entries(&log).is_empty(),
            "上报还卡在信号量上，退出已经返回：{:?}",
            log_entries(&log)
        );

        gate.add_permits(1);
        wait_for_playback_settled(&shell);
        super::drain(&shell.channel.queue);
        assert_eq!(
            log_entries(&log),
            ["progress", "stop", "item"],
            "放行后才继续上报与回拉"
        );
    }

    /// `Exit` 的 report 收到 401：后台任务把会话标成过期（即使没有回拉）。
    #[test]
    fn exit_report_unauthorized_marks_the_session_expired() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = multi_thread_runtime();
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));

        shell_playing_episode(&app, &shell, "s1", "s1-1-1");
        let log = Arc::new(Mutex::new(Vec::new()));
        replace_player_sink_with(
            &shell,
            Arc::new(
                OrderedSink::new(Arc::clone(&log), None, None, None)
                    .with_report_error(nova_playback::ReportError::Unauthorized),
            ),
        );

        shell.exit_player(std::time::Duration::from_secs(600));
        wait_for_status_expired(&local);
    }

    /// `Exit` 结果先交回、`flush` 再跑：flush 卡住时已经 Sent 的会话仍然会回拉。
    #[test]
    fn sent_exit_refetches_without_waiting_for_flush() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = multi_thread_runtime();
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));

        shell_playing_episode(&app, &shell, "s1", "s1-1-1");
        let log = Arc::new(Mutex::new(Vec::new()));
        replace_player_sink(&shell, &log, None);
        let server_item = {
            let mut item = local
                .db
                .item(&ServerId::new("srv-series"), &ItemId::new("s1-1-1"))
                .expect("读条目")
                .expect("条目存在");
            item.user_data.resume_position = std::time::Duration::ZERO;
            item
        };
        shell
            .refetch_provider
            .replace(Some(Arc::new(DetailProvider::logging(
                server_item,
                Arc::clone(&log),
            ))));
        let flush_gate = Arc::new(tokio::sync::Semaphore::new(0));
        let gate = Arc::clone(&flush_gate);
        shell.with_player(move |player| player.set_flush_gate_for_test(gate));

        shell.exit_player(std::time::Duration::from_secs(600));
        // flush 还卡着；Sent 已经交回，后台应当已经回拉。
        wait_for_log_entry(&log, "item");
        flush_gate.add_permits(1);
        wait_for_playback_settled(&shell);
        super::drain(&shell.channel.queue);

        assert_eq!(
            local_resume(&local, "s1-1-1"),
            std::time::Duration::ZERO,
            "回拉结果要写回缓存"
        );
    }

    /// 送达判据只看本会话：补发队列里有一条**与本会话无关**的永久失败项时，
    /// 仍然要回拉（旧判据要求队列清空，会错误地放弃）。
    #[test]
    fn exit_with_unrelated_pending_failure_still_refetches() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        seed_local_resume(&local, "s1-1-1", 600);
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = multi_thread_runtime();
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));

        shell_playing_episode(&app, &shell, "s1", "s1-1-1");
        let log = Arc::new(Mutex::new(Vec::new()));
        // 只接受本会话的条目；旧的永久失败项会被反复 `Rejected`。
        replace_player_sink_with(
            &shell,
            Arc::new(OrderedSink::new(
                Arc::clone(&log),
                None,
                Some("s1-1-1".to_owned()),
                None,
            )),
        );
        let unrelated = nova_core::PlaybackProgress {
            session_seq: 0,
            play_session_id: None,
            item_id: ItemId::new("old-item"),
            source_id: nova_core::SourceId::new("src-old"),
            position: std::time::Duration::from_secs(5),
            duration: None,
            played: false,
            paused: true,
            method: nova_core::PlayMethod::DirectPlay,
        };
        shell.with_player(move |player| player.queue_progress_for_test(unrelated));

        let server_item = {
            let mut item = local
                .db
                .item(&ServerId::new("srv-series"), &ItemId::new("s1-1-1"))
                .expect("读条目")
                .expect("条目存在");
            item.user_data.resume_position = std::time::Duration::ZERO;
            item
        };
        shell
            .refetch_provider
            .replace(Some(Arc::new(DetailProvider::logging(
                server_item,
                Arc::clone(&log),
            ))));

        shell.exit_player(std::time::Duration::from_secs(600));
        wait_for_playback_settled(&shell);
        super::drain(&shell.channel.queue);

        let entries = log_entries(&log);
        assert!(
            entries.contains(&"rejected"),
            "前提：旧条目在补发队列里失败：{entries:?}"
        );
        assert!(
            entries.contains(&"item"),
            "旧失败项不能让本会话放弃回拉：{entries:?}"
        );
        assert_eq!(local_resume(&local, "s1-1-1"), std::time::Duration::ZERO);
    }

    /// 回拉遇到 401：把会话标成过期（与详情 / 刷新路径同一条规则）。
    #[test]
    fn refetch_unauthorized_marks_the_session_expired() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = multi_thread_runtime();
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));

        shell_playing_episode(&app, &shell, "s1", "s1-1-1");
        let log = Arc::new(Mutex::new(Vec::new()));
        replace_player_sink(&shell, &log, None);
        let item = local
            .db
            .item(&ServerId::new("srv-series"), &ItemId::new("s1-1-1"))
            .expect("读条目")
            .expect("条目存在");
        shell
            .refetch_provider
            .replace(Some(Arc::new(DetailProvider::failing(
                item,
                Arc::clone(&log),
                ItemFailure::Unauthorized,
            ))));

        shell.exit_player(std::time::Duration::from_secs(600));
        wait_for_status_expired(&local);
    }

    /// 回拉遇到 403 / NoToken：都不是登录过期，不改会话状态、也不回拉。
    #[test]
    fn refetch_forbidden_and_no_token_do_not_expire_the_session() {
        for failure in [ItemFailure::Forbidden, ItemFailure::NoToken] {
            init_test_backend();
            let dir = tempfile::tempdir().expect("临时目录");
            let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
            seed_local_resume(&local, "s1-1-1", 600);
            let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
            let runtime = multi_thread_runtime();
            let shell = Rc::new(super::Shell::for_test(
                Rc::clone(&app),
                Arc::clone(&local),
                runtime.handle().clone(),
            ));
            super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));

            shell_playing_episode(&app, &shell, "s1", "s1-1-1");
            let log = Arc::new(Mutex::new(Vec::new()));
            replace_player_sink(&shell, &log, None);
            let item = local
                .db
                .item(&ServerId::new("srv-series"), &ItemId::new("s1-1-1"))
                .expect("读条目")
                .expect("条目存在");
            shell
                .refetch_provider
                .replace(Some(Arc::new(DetailProvider::failing(
                    item,
                    Arc::clone(&log),
                    failure,
                ))));

            shell.exit_player(std::time::Duration::from_secs(600));
            wait_for_log_entry(&log, "item");
            // 回拉失败后的判定也在后台任务里（不投递消息）：封窗内边排空边确认
            // 会话没过期、缓存也没被写。
            drain_expecting_nothing(
                &shell,
                "403 / NoToken 不得标过期、不得写缓存",
                QUIET_WINDOW,
                || {
                    matches!(local.status(), Status::Expired { .. })
                        || local_resume(&local, "s1-1-1") != std::time::Duration::from_secs(600)
                },
            );

            assert!(
                !matches!(local.status(), Status::Expired { .. }),
                "{} 不能让会话过期：{:?}",
                match failure {
                    ItemFailure::Forbidden => "403",
                    ItemFailure::NoToken => "NoToken",
                    _ => "?",
                },
                local.status()
            );
            assert_eq!(
                local_resume(&local, "s1-1-1"),
                std::time::Duration::from_secs(600),
                "失败时不写缓存"
            );
        }
    }

    /// `stop` 遇到 401：同样把会话标成过期（与回拉 / 详情路径一致）。
    #[test]
    fn stop_unauthorized_marks_the_session_expired() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = multi_thread_runtime();
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));

        shell_playing_episode(&app, &shell, "s1", "s1-1-1");
        let log = Arc::new(Mutex::new(Vec::new()));
        replace_player_sink(&shell, &log, Some(nova_playback::ReportError::Unauthorized));

        shell.exit_player(std::time::Duration::from_secs(600));
        wait_for_status_expired(&local);
    }

    /// 回拉期间开始了新的播放会话（代次变了）：丢弃这次结果，不写缓存、不打扰新会话。
    #[test]
    fn stale_refetch_after_new_playback_is_discarded() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        seed_local_resume(&local, "s1-1-1", 600);
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = multi_thread_runtime();
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));

        shell_playing_episode(&app, &shell, "s1", "s1-1-1");
        let log = Arc::new(Mutex::new(Vec::new()));
        replace_player_sink(&shell, &log, None);
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let mut server_item = local
            .db
            .item(&ServerId::new("srv-series"), &ItemId::new("s1-1-1"))
            .expect("读条目")
            .expect("条目存在");
        server_item.user_data.resume_position = std::time::Duration::ZERO;
        shell
            .refetch_provider
            .replace(Some(Arc::new(DetailProvider::gated(
                server_item,
                Arc::clone(&log),
                Arc::clone(&gate),
            ))));

        shell.exit_player(std::time::Duration::from_secs(600));
        wait_for_log_entry(&log, "item");
        // 回拉还没返回：用户已经开始播下一条（走真实的 `play_item` 路径，代次 +1）。
        shell.play("s1-1-2");
        gate.add_permits(1);
        wait_for_log_entry(&log, "item-gated");
        // 丢弃旧回拉结果的判定也在后台任务里：封窗内边排空消息边确认旧结果没写缓存。
        drain_expecting_nothing(
            &shell,
            "新会话开始后旧回拉结果必须丢弃",
            QUIET_WINDOW,
            || local_resume(&local, "s1-1-1") != std::time::Duration::from_secs(600),
        );

        assert_eq!(
            local_resume(&local, "s1-1-1"),
            std::time::Duration::from_secs(600),
            "新会话开始后旧回拉结果必须丢弃"
        );
        assert!(
            super::lock(&shell.channel.queue).is_empty(),
            "丢弃的结果不能再重建界面"
        );
    }

    /// 多季剧集：在第 2 季（非默认季）播放后退出，返回时仍停在第 2 季，
    /// hero 文案也对应第 2 季——重建不能把选中季重置成默认季。
    #[test]
    fn exiting_playback_keeps_the_selected_season() {
        use slint::Model as _;

        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = multi_thread_runtime();
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));

        app.open_detail("s1");
        let detail = local.detail("s1").expect("读详情").expect("有详情");
        let series = local
            .series_episodes("s1")
            .expect("读选集")
            .expect("是剧集");
        shell.apply_detail(0, detail, Some(series));

        // 切到第 2 季（缓存路径 + 落地，与季选择器同一条链路）。
        shell.load_season("s1", "s1-2");
        let previous = local
            .series_episodes_selected("s1", Some("s1-2"))
            .expect("读选集")
            .expect("是剧集");
        shell.apply_series(0, "s1".to_owned(), "s1-2".to_owned(), Some(previous));
        assert_eq!(
            shell
                .state
                .borrow()
                .detail
                .as_ref()
                .expect("详情")
                .selected_season,
            1,
            "前提：选中第 2 季"
        );

        app.ui().invoke_play_episode("s1-2-1".into());
        shell.install_player_for_test();
        shell.with_player(move |player| {
            player.start_session_at_for_test(
                "s1-2-1",
                std::time::Duration::from_secs(600),
                std::time::Duration::from_secs(2700),
            );
        });
        shell.exit_player(std::time::Duration::from_secs(600));

        let detail = shell.state.borrow().detail.clone().expect("详情");
        assert_eq!(
            detail.selected_season, 1,
            "退出播放后仍停在第 2 季（不能重置成默认季）"
        );
        assert_eq!(
            detail
                .episodes
                .iter()
                .map(|episode| episode.item_id.as_str())
                .collect::<Vec<_>>(),
            ["s1-2-1", "s1-2-2"],
            "集列表仍是第 2 季"
        );
        // hero 按**整部剧**算（S4b）：停在第 2 季也不改变它的文案，这里没有
        // NextUp 结论（离线缓存路径）→ 本地规则落在默认季第 1 集。
        assert_eq!(detail.play_label, "播放 第1季第1集");
        assert!(app.go_back());
        assert_eq!(app.ui().get_detail().play_label.as_str(), "播放 第1季第1集");
        assert_eq!(app.ui().get_detail().episodes.row_count(), 2);
    }

    /// 复现 QA R-S4-1 / R-S4-2：播单集时 `Shell::play` 的详情刷新晚到，会把
    /// `state.detail/series` 换成单集（没有季）。退出后必须仍停在第 2 季、焦点仍在
    /// 那一集；Enter 播的是那一集，不是 hero 的下一集目标。
    #[test]
    fn exiting_episode_playback_restores_season_and_episode_focus() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = multi_thread_runtime();
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));

        app.open_detail("s1");
        let detail = local.detail("s1").expect("读详情").expect("有详情");
        let series = local
            .series_episodes("s1")
            .expect("读选集")
            .expect("是剧集");
        shell.apply_detail(0, detail, Some(series));
        shell.load_season("s1", "s1-2");
        let previous = local
            .series_episodes_selected("s1", Some("s1-2"))
            .expect("读选集")
            .expect("是剧集");
        shell.apply_series(0, "s1".to_owned(), "s1-2".to_owned(), Some(previous));

        let base = app.ui().get_detail_episode_base() as usize;
        assert_eq!(base, 2, "多季 → 季选择器占 1");
        // 焦点放在**第 2 集**：Enter 必须播它，而不是 hero 的下一集目标。
        let focus = base + 1;
        app.ui().set_detail_focus(focus as i32);

        // 与真实链路同序：nova-ui 压 `Player{集}`，再回调 `Shell::play`。
        app.ui().invoke_play_episode("s1-2-2".into());
        shell.play("s1-2-2");
        // `Shell::play` 那次「顺手刷新」晚到：单集的详情结果（bug 的触发点）。
        let generation = *shell.detail_generation.borrow();
        let episode_detail = local
            .detail("s1-2-2")
            .expect("读单集详情")
            .expect("有单集详情");
        shell.apply_detail(generation, episode_detail, None);

        shell.install_player_for_test();
        shell.with_player(move |player| {
            player.start_session_at_for_test(
                "s1-2-2",
                std::time::Duration::from_secs(600),
                std::time::Duration::from_secs(2700),
            );
        });
        shell.exit_player(std::time::Duration::from_secs(600));

        let detail = shell.state.borrow().detail.clone().expect("详情还在");
        assert_eq!(detail.item_id, "s1", "详情仍是剧集，不是单集");
        assert_eq!(detail.selected_season, 1, "仍停在第 2 季");
        assert_eq!(
            detail
                .episodes
                .iter()
                .map(|episode| episode.item_id.as_str())
                .collect::<Vec<_>>(),
            ["s1-2-1", "s1-2-2"],
            "集列表仍是第 2 季"
        );
        assert!(app.go_back());
        assert_eq!(app.ui().get_detail_focus(), focus as i32, "焦点回到那一集");

        let played = Rc::new(RefCell::new(None::<String>));
        let sink = Rc::clone(&played);
        app.on_play(move |id| *sink.borrow_mut() = Some(id.to_string()));
        assert!(app.handle_key(nova_ui::KeyCommand::Accept));
        assert_eq!(
            played.borrow().as_deref(),
            Some("s1-2-2"),
            "Enter 必须重播那一集，不能播 hero 的 play_target"
        );
    }

    /// 防误播兜底（行号越界）：现场还在但焦点行对不上时，不能落在 hero「播放」上。
    /// 多季剧集回退到季选择器（第 1 行）；「我的列表」与「播放」在剧集页共用
    /// 第 0 行，没法单独选中，所以不作为回退。
    #[test]
    fn exit_with_out_of_range_focus_never_lands_on_the_play_button() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = multi_thread_runtime();
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));

        app.open_detail("s1");
        let detail = local.detail("s1").expect("读详情").expect("有详情");
        let series = local
            .series_episodes("s1")
            .expect("读选集")
            .expect("是剧集");
        shell.apply_detail(0, detail, Some(series));
        shell.load_season("s1", "s1-2");
        let previous = local
            .series_episodes_selected("s1", Some("s1-2"))
            .expect("读选集")
            .expect("是剧集");
        shell.apply_series(0, "s1".to_owned(), "s1-2".to_owned(), Some(previous));
        app.ui().set_detail_focus(2);

        app.ui().invoke_play_episode("s1-2-1".into());
        shell.play("s1-2-1");
        // 模拟现场丢失：行号越界。
        if let Some(saved) = shell.playback_return.borrow_mut().as_mut() {
            saved.focus = usize::MAX;
        }
        shell.install_player_for_test();
        shell.with_player(move |player| {
            player.start_session_at_for_test(
                "s1-2-1",
                std::time::Duration::from_secs(600),
                std::time::Duration::from_secs(2700),
            );
        });
        shell.exit_player(std::time::Duration::from_secs(600));

        assert_eq!(
            app.ui().get_detail_focus(),
            1,
            "对不上时回退到季选择器，不能停在 hero「播放」（0）"
        );
    }

    /// 证明 `PlaybackReturn` 确实起作用：播放期间详情/焦点被真的重置（旧版本 bug
    /// 或别的路径），退出仍按进入播放时记下的季与焦点恢复。
    #[test]
    fn exiting_playback_restores_even_if_the_detail_was_reset_during_playback() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = multi_thread_runtime();
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));

        app.open_detail("s1");
        let detail = local.detail("s1").expect("读详情").expect("有详情");
        let series = local
            .series_episodes("s1")
            .expect("读选集")
            .expect("是剧集");
        shell.apply_detail(0, detail, Some(series));
        shell.load_season("s1", "s1-2");
        let previous = local
            .series_episodes_selected("s1", Some("s1-2"))
            .expect("读选集")
            .expect("是剧集");
        shell.apply_series(0, "s1".to_owned(), "s1-2".to_owned(), Some(previous));
        let base = app.ui().get_detail_episode_base() as usize;
        let focus = base + 1;
        app.ui().set_detail_focus(focus as i32);

        app.ui().invoke_play_episode("s1-2-2".into());
        shell.play("s1-2-2");
        // 模拟旧版本 bug：播放期间单集详情覆盖了 state，焦点被归 0。
        let episode_detail = local
            .detail("s1-2-2")
            .expect("读单集详情")
            .expect("有单集详情");
        {
            let mut state = shell.state.borrow_mut();
            state.detail = Some(episode_detail);
            state.series = None;
        }
        app.ui().set_detail_focus(0);

        shell.install_player_for_test();
        shell.with_player(move |player| {
            player.start_session_at_for_test(
                "s1-2-2",
                std::time::Duration::from_secs(600),
                std::time::Duration::from_secs(2700),
            );
        });
        shell.exit_player(std::time::Duration::from_secs(600));

        let detail = shell.state.borrow().detail.clone().expect("详情还在");
        assert_eq!(detail.item_id, "s1");
        assert_eq!(detail.selected_season, 1, "按现场恢复到第 2 季");
        assert_eq!(
            app.ui().get_detail_focus(),
            focus as i32,
            "按现场恢复到原来那一集"
        );
    }

    /// 防误播兜底（真正没有现场）：`playback_return = None` 时，退出只要回到剧集
    /// 详情也必须走兜底，不能停在 hero「播放」上。
    #[test]
    fn exit_without_a_saved_context_never_lands_on_the_play_button() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = multi_thread_runtime();
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));

        app.open_detail("s1");
        let detail = local.detail("s1").expect("读详情").expect("有详情");
        let series = local
            .series_episodes("s1")
            .expect("读选集")
            .expect("是剧集");
        shell.apply_detail(0, detail, Some(series));
        shell.load_season("s1", "s1-2");
        let previous = local
            .series_episodes_selected("s1", Some("s1-2"))
            .expect("读选集")
            .expect("是剧集");
        shell.apply_series(0, "s1".to_owned(), "s1-2".to_owned(), Some(previous));
        app.ui().set_detail_focus(2);

        app.ui().invoke_play_episode("s1-2-1".into());
        shell.play("s1-2-1");
        // 模拟现场彻底丢失（旧版本 / 异常路径）。
        *shell.playback_return.borrow_mut() = None;
        shell.install_player_for_test();
        shell.with_player(move |player| {
            player.start_session_at_for_test(
                "s1-2-1",
                std::time::Duration::from_secs(600),
                std::time::Duration::from_secs(2700),
            );
        });
        shell.exit_player(std::time::Duration::from_secs(600));

        assert_eq!(
            app.ui().get_detail_focus(),
            1,
            "没有现场时回退到季选择器，不能停在 hero「播放」（0）"
        );
    }

    /// 电影：播放页的详情刷新同样不能改详情页的条目 / 焦点。
    /// 这是防回归保险——修复前电影本来就不会丢季/焦点，所以它在旧 HEAD 也通过。
    #[test]
    fn exiting_movie_playback_keeps_the_detail_and_focus() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        let mut movie = item("m1", "电影", "lib-movie");
        movie.runtime = Some(std::time::Duration::from_secs(6000));
        local
            .db
            .upsert_items(&ServerId::new("srv-series"), &[movie], 1)
            .expect("写电影");
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = multi_thread_runtime();
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));

        app.open_detail("m1");
        let detail = local.detail("m1").expect("读详情").expect("有详情");
        shell.apply_detail(0, detail, None);
        app.ui().set_detail_focus(0);

        app.ui().invoke_play_item("m1".into());
        shell.play("m1");
        let generation = *shell.detail_generation.borrow();
        let fresh = local.detail("m1").expect("读详情").expect("有详情");
        shell.apply_detail(generation, fresh, None);

        shell.install_player_for_test();
        shell.with_player(move |player| {
            player.start_session_at_for_test(
                "m1",
                std::time::Duration::from_secs(600),
                std::time::Duration::from_secs(6000),
            );
        });
        shell.exit_player(std::time::Duration::from_secs(600));

        let detail = shell.state.borrow().detail.clone().expect("详情还在");
        assert_eq!(detail.item_id, "m1");
        assert_eq!(app.ui().get_detail_focus(), 0, "电影的焦点不变");
    }

    /// `[Home, Player]`：首页 hero 起播后返回，首页 hero / 「继续观看」也要重建。
    #[test]
    fn exiting_playback_rebuilds_the_home_hero() {
        use slint::Model as _;

        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = multi_thread_runtime();
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));

        let home = local.home(None).expect("首页");
        assert_eq!(
            home.hero.as_ref().and_then(|hero| hero.play_target.clone()),
            Some("s1-1-1".to_owned()),
            "前提：剧集 hero 的播放入口指向第 1 集"
        );
        app.set_home(&home);
        app.show_home();
        app.ui().invoke_play_episode("s1-1-1".into());
        assert!(matches!(
            app.current_route(),
            Some(Route::Player { item_id }) if item_id == "s1-1-1"
        ));

        shell.install_player_for_test();
        shell.with_player(move |player| {
            player.start_session_at_for_test(
                "s1-1-1",
                std::time::Duration::from_secs(600),
                std::time::Duration::from_secs(2700),
            );
        });
        let log = Arc::new(Mutex::new(Vec::new()));
        replace_player_sink(&shell, &log, None);
        // 服务端回拉说这一集看到 10:00（继续观看里应当出现它）。
        let server_item = {
            let mut item = local
                .db
                .item(&ServerId::new("srv-series"), &ItemId::new("s1-1-1"))
                .expect("读条目")
                .expect("条目存在");
            item.user_data.resume_position = std::time::Duration::from_secs(600);
            item.user_data.played = false;
            item
        };
        shell
            .refetch_provider
            .replace(Some(Arc::new(DetailProvider::logging(
                server_item,
                Arc::clone(&log),
            ))));

        shell.exit_player(std::time::Duration::from_secs(600));
        wait_for_playback_settled(&shell);
        super::drain(&shell.channel.queue);

        assert_eq!(
            shell.state.borrow().home.continue_watching.len(),
            1,
            "返回首页时「继续观看」要按服务端回拉结果重建"
        );
        assert!(app.go_back());
        assert_eq!(app.page(), Page::Home);
        assert_eq!(app.ui().get_home().continue_watching.row_count(), 1);
    }

    /// S2：切季落地后详情视图换成新一季的集；焦点**停在季选择器上**（不跟数据
    /// 跳到第一集，避免“以为还在原处、一按 Enter 就误播”）。
    #[test]
    fn applying_a_season_updates_the_panel_and_clamps_the_focus() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));

        app.open_detail("s1");
        let detail = local.detail("s1").expect("读详情").expect("有详情");
        let series = local
            .series_episodes("s1")
            .expect("读选集")
            .expect("是剧集");
        shell.apply_detail(0, detail, Some(series));

        // 焦点先放到第二集（不是第一集），切季后必须回到季选择器。
        app.ui().set_detail_focus(3);

        // 走真实的切季入口：`load_season` 先按缓存换一季（记下“最近请求的季”），
        // 再把（这里直接用缓存重建的）结果交给 `apply_series` 落地。
        shell.load_season("s1", "s1-0");
        let specials = local
            .series_episodes_selected("s1", Some("s1-0"))
            .expect("读选集")
            .expect("是剧集");
        shell.apply_series(0, "s1".to_owned(), "s1-0".to_owned(), Some(specials));

        let detail = {
            let state = shell.state.borrow();
            state.detail.clone().expect("详情还在")
        };
        assert_eq!(detail.selected_season, 2, "特别篇排在最后");
        assert_eq!(
            detail
                .episodes
                .iter()
                .map(|episode| episode.item_id.as_str())
                .collect::<Vec<_>>(),
            ["s1-0-1"],
            "切到特别篇后集列表要换"
        );
        assert_eq!(
            app.ui().get_detail_focus(),
            1,
            "切季后焦点停在季选择器上（多季）"
        );
        assert!(!app.ui().get_detail_season_open(), "季菜单保持收起");
    }

    /// 回归：**集请求失败**时不能把整季已缓存的集删掉。
    ///
    /// 修复前 `fetch_series` 用 `unwrap_or_default()` 把失败折成空 `Vec`，
    /// `spawn_detail` 随后仍以 `complete = true` 调 `cache_children`，于是这一季的集
    /// 全被当成“服务端删了”清理掉。这里直接打 `cache_fetched_series` 这个接缝：
    /// `episodes = None`（失败）必须一条不删。
    #[test]
    fn failed_episode_fetch_keeps_cached_episodes() {
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        let cached = |id: &str| {
            local
                .db
                .item(&ServerId::new("srv-series"), &ItemId::new(id))
                .expect("读条目")
                .is_some()
        };
        assert!(cached("s1-1-1") && cached("s1-1-2"), "前提：集已经在缓存里");

        // 季拉到了，集这一层失败（`None`）：只写季，集一条不能删。
        let fetched = super::FetchedSeries {
            seasons: ChildrenReport {
                items: vec![{
                    let mut season = item("s1-1", "第一季", "s1");
                    season.kind = MediaKind::Season;
                    season.index_number = Some(1);
                    season
                }],
                dropped_virtual: 0,
            },
            season: Some(ItemId::new("s1-1")),
            episodes: None,
        };
        super::cache_fetched_series(
            &local,
            &local.server_snapshot(),
            &ItemId::new("s1"),
            &fetched,
        )
        .expect("写缓存");

        assert!(
            cached("s1-1-1") && cached("s1-1-2"),
            "集请求失败不能删已有集"
        );
        assert!(
            !cached("s1-0") && !cached("s1-2"),
            "季请求成功且完整时，没返回的季按完整列表清理"
        );

        // 对照：修复前的行为等价于“把失败折成空列表再按完整列表写缓存”——那会删掉
        // 整季的集，说明这条断言确实能抓住那个 bug。
        local
            .cache_children(local.server_snapshot(), &ItemId::new("s1-1"), &[], true)
            .expect("按空列表写缓存");
        assert!(
            !cached("s1-1-1") && !cached("s1-1-2"),
            "把失败折成空列表会删掉整季的集（这就是修复前的 bug）"
        );
    }

    /// 有缺失集（`LocationType=Virtual`）被丢弃时，**不能**按完整列表清理缓存。
    ///
    /// NAS / 挂载点掉线会让整季的集都变成 `Virtual`：此时按“服务端删了这些集”
    /// 清理，缓存里的整季集就没了。所以只要丢过一条就只 upsert、不删。
    #[test]
    fn virtual_items_disable_cache_pruning() {
        let complete = |dropped: usize| {
            super::children_complete(
                &ItemId::new("s1-1"),
                &ChildrenReport {
                    items: vec![item("s1-1-1", "第 1 集", "s1-1")],
                    dropped_virtual: dropped,
                },
            )
        };
        assert!(complete(0), "没有缺失集时按完整列表处理");
        assert!(!complete(1), "丢过一条就只能写不能删");

        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        let fetched = super::FetchedSeries {
            seasons: ChildrenReport {
                items: vec![{
                    let mut season = item("s1-1", "第一季", "s1");
                    season.kind = MediaKind::Season;
                    season.index_number = Some(1);
                    season
                }],
                dropped_virtual: 0,
            },
            season: Some(ItemId::new("s1-1")),
            episodes: Some(ChildrenReport {
                // 整季都变 Virtual：items 空、dropped_virtual = 2。
                items: Vec::new(),
                dropped_virtual: 2,
            }),
        };
        super::cache_fetched_series(
            &local,
            &local.server_snapshot(),
            &ItemId::new("s1"),
            &fetched,
        )
        .expect("写缓存");
        assert!(
            local
                .db
                .item(&ServerId::new("srv-series"), &ItemId::new("s1-1-1"))
                .expect("读条目")
                .is_some(),
            "整季变 Virtual 时不能把已缓存的集清掉"
        );
    }

    /// 切季：晚到的旧季结果不能把 `selected` 改回去。
    #[test]
    fn stale_season_result_is_rejected() {
        // 连续点季 1、季 2：只认最后一次请求。
        let latest = Some(("s1".to_owned(), "s1-2".to_owned()));
        assert!(!super::accept_season(latest.as_ref(), "s1", "s1-1"));
        assert!(super::accept_season(latest.as_ref(), "s1", "s1-2"));
        // 没点过季 / 换了剧集：都不接受。
        assert!(!super::accept_season(None, "s1", "s1-2"));
        assert!(!super::accept_season(latest.as_ref(), "s9", "s1-2"));
    }

    /// 走真实的 `Shell`：先点季 1、再点季 2，季 1 的晚到结果被丢弃。
    #[test]
    fn late_season_result_does_not_undo_the_newer_season() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        // 只推路由（`for_test` 没装 `open_detail` 回调），让 `apply_series` 的路由门放过。
        app.open_detail("s1");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));

        shell.load_season("s1", "s1-1");
        shell.load_season("s1", "s1-2");
        assert_eq!(
            shell
                .state
                .borrow()
                .series
                .as_ref()
                .and_then(|s| s.selected.clone()),
            Some("s1-2".to_owned()),
            "前提：缓存路径已经选中最后一季"
        );

        // 季 1 的响应晚到：必须被丢弃，`selected` 仍是季 2。
        let stale = local
            .series_episodes_selected("s1", Some("s1-1"))
            .expect("读缓存")
            .expect("是剧集");
        shell.apply_series(0, "s1".to_owned(), "s1-1".to_owned(), Some(stale));
        let state = shell.state.borrow();
        assert_eq!(
            state.series.as_ref().and_then(|s| s.selected.clone()),
            Some("s1-2".to_owned()),
            "晚到的季 1 结果不能把 selected 改回去"
        );
    }

    /// 拉季 / 集失败的 warn 要节流：间隔内只放行一条（只抑制日志，请求行为不变）。
    #[test]
    fn warn_throttle_limits_repeated_failures() {
        let throttle = super::WarnThrottle {
            interval: std::time::Duration::from_millis(50),
            ..super::WarnThrottle::default()
        };
        assert!(throttle.allow(), "第一条失败要打日志");
        assert!(!throttle.allow(), "紧接着的重复失败要压住");
        // 节流窗口本身就是按真实时间计的：这里只能真的等过间隔，不是等异步任务。
        std::thread::sleep(std::time::Duration::from_millis(60));
        assert!(throttle.allow(), "过了间隔窗口后重新放行");
    }

    /// 离线时不再发服务端搜索：否则它的错误页会把本地命中整页替换掉
    /// （本地搜索是离线时唯一的搜索）。
    #[test]
    fn offline_status_never_starts_a_server_search() {
        let provider = dummy_provider();
        for status in [
            Status::NoServer,
            Status::MissingToken {
                url: "http://127.0.0.1:8096".to_owned(),
                note: None,
            },
            Status::Expired {
                url: "http://127.0.0.1:8096".to_owned(),
            },
            Status::RefreshFailed {
                message: "网络错误".to_owned(),
                kind: crate::status::RefreshFailure::Retryable,
            },
        ] {
            assert!(
                online_provider(&status, Some(Arc::clone(&provider))).is_none(),
                "{status:?} 不该发起服务端搜索"
            );
        }
        let connected = Status::Connected {
            server: "测试".to_owned(),
            base_url: "http://127.0.0.1:8096".to_owned(),
        };
        assert!(
            online_provider(&connected, Some(provider)).is_some(),
            "已连接时才发服务端搜索"
        );
        assert!(
            online_provider(&connected, None).is_none(),
            "没有 provider 时也不发"
        );
    }

    // ---- 后台刷新：不能把用户所在的库页换成别的库 / 默认排序（R2-8）----

    #[test]
    fn refresh_target_is_the_open_library_only_on_the_library_page() {
        let view = LibraryView::new("lib-anime", "动画电影");
        let library = Route::Library {
            id: "lib-anime".to_owned(),
            title: "动画电影".to_owned(),
        };
        assert_eq!(
            refresh_library_target(&Some(library.clone()), Some(&view)),
            Some("lib-anime".to_owned()),
            "停在库页：重建当前打开的库（而不是标签列表第一项）"
        );
        // 不在库页：刷新不应当动库视图（否则会把首页/详情页的额外交互搞乱）。
        let no_view = LibraryView::new("lib-anime", "动画电影");
        assert_eq!(
            refresh_library_target(&Some(Route::Home), Some(&no_view)),
            None
        );
        assert_eq!(
            refresh_library_target(
                &Some(Route::Detail {
                    item_id: "m1".to_owned()
                }),
                Some(&no_view)
            ),
            None
        );
        // 库页但还没有库视图（刚启动）：不动。
        assert_eq!(refresh_library_target(&Some(library), None), None);
    }

    fn server_info() -> ServerInfo {
        ServerInfo {
            id: ServerId::new("srv-a"),
            kind: ServerKind::Emby,
            name: "测试".to_owned(),
            base_url: "http://127.0.0.1:1".to_owned(),
            version: None,
            user_id: None,
            auth: AuthState::Unauthorized,
            metadata_language: Language::undetermined(),
        }
    }

    fn library(id: &str, name: &str) -> Library {
        Library {
            id: ItemId::new(id),
            name: name.to_owned(),
            kind: MediaKind::Movie,
            collection_type: Some("movies".to_owned()),
            item_count: None,
        }
    }

    fn item(id: &str, title: &str, parent: &str) -> MediaItem {
        MediaItem {
            parent_index_number: None,
            id: ItemId::new(id),
            kind: MediaKind::Movie,
            title: title.to_owned(),
            sort_title: title.to_owned(),
            original_title: None,
            year: None,
            overview: None,
            genres: Vec::new(),
            runtime: None,
            parent_id: Some(ItemId::new(parent)),
            index_number: None,
            index_number_end: None,
            child_count: None,
            images: nova_core::ImageSet::default(),
            user_data: UserData::default(),
            provider_ids: ProviderIds::default(),
            date_created: None,
        }
    }

    /// 终态回放：刷新落地后用「当前库 + 当前排序」重建，库与排序都不能变。
    ///
    /// 修复前 `spawn_refresh` 用的是 `tabs().first()`（哨兵「首页」）+ 默认排序，
    /// 这个用例里的目标就会变成 `@home`、排序回到「最近添加」、卡片变成顶层全量。
    #[test]
    fn refresh_rebuilds_the_open_library_with_the_users_sort() {
        let dir = tempfile::tempdir().expect("临时目录");
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        // 先把服务器与条目写进库，再 `Local::open`：`Local` 在打开时只读一次服务器。
        // （与 `refresh::tests` 里“先建库写数据、再开 Local”的做法一致。）
        {
            let db = nova_storage::Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&server_info(), 1).expect("写服务器");
            db.upsert_items(
                &ServerId::new("srv-a"),
                &[
                    item("a2", "B 片", "lib-anime"),
                    item("a1", "A 片", "lib-anime"),
                    item("m1", "电影一", "lib-movie"),
                ],
                1,
            )
            .expect("写条目");
        }
        let local = crate::local::Local::open_with(&env, None).expect("打开状态目录");
        local.set_libraries(vec![
            library("lib-anime", "动画电影"),
            library("lib-movie", "电影"),
        ]);

        // 用户停在「动画电影」页，并且已经把排序切到「标题 A→Z」。
        let sort = views::LibrarySort::TitleAsc;
        let current = local.library("lib-anime", None, sort).expect("构建当前库");
        assert_eq!(current.title, "动画电影");
        assert_eq!(current.sort_label, sort.label());

        let route = Some(Route::Library {
            id: "lib-anime".to_owned(),
            title: "动画电影".to_owned(),
        });
        let target = refresh_library_target(&route, Some(&current)).expect("应当重建当前库");
        let rebuilt = local.library(&target, None, sort).expect("重建库视图");
        assert_eq!(rebuilt.id, "lib-anime", "不能换成别的标签的视图");
        assert_eq!(rebuilt.title, "动画电影");
        assert_eq!(
            rebuilt.sort_label, "排序：标题 A→Z",
            "用户的排序选择必须保留"
        );

        // 反面证据：修复前的目标（标签列表第一项 = 哨兵「首页」+ 默认排序）
        // 会拿到另一个库题的视图与默认排序。
        let old_target = local.tabs()[0].id.clone();
        assert_ne!(old_target, target, "修复前的目标就是标签列表第一项");
        let old_way = local
            .library(&old_target, None, views::LibrarySort::default())
            .expect("修复前的重建");
        assert_ne!(old_way.id, "lib-anime");
        assert_ne!(old_way.title, "动画电影", "修复前页面标题会变成「首页」");
        assert_eq!(old_way.sort_label, views::LibrarySort::default().label());
    }

    // ---- 调试通道 `view` 的序列化（体检第四轮的工具缺口）----

    #[test]
    fn view_player_reports_the_selected_tracks() {
        use nova_ui::TrackItem;

        let audio = vec![
            TrackItem::new(1, "国语 (EAC3)"),
            TrackItem::new(2, "英语 (AAC)").with_selected(true),
        ];
        assert_eq!(
            super::selected_track_probe(&audio),
            serde_json::json!({ "index": 2, "label": "英语 (AAC)" }),
            "音轨探针要给出选中项的引擎编号与标签"
        );

        // 字幕选“关闭”时没有任何选中项，而且空列表也不能编出一个假轨道。
        let subtitles = vec![TrackItem::new(3, "简体中文 (SRT)")];
        assert_eq!(
            super::selected_track_probe(&subtitles),
            serde_json::Value::Null
        );
        assert_eq!(super::selected_track_probe(&[]), serde_json::Value::Null);
    }

    #[test]
    fn view_dialog_reports_only_the_password_length() {
        let probe = super::dialog_probe(
            true,
            "http://127.0.0.1:8096",
            "alice",
            "pässwörd",
            "地址不可达",
        );
        assert_eq!(probe["open"], true);
        assert_eq!(probe["address"], "http://127.0.0.1:8096");
        assert_eq!(probe["user"], "alice");
        assert_eq!(
            probe["password_len"], 8,
            "密码长度按字符数算（不是 UTF-8 字节数）"
        );
        assert_eq!(probe["error"], "地址不可达");
        let text = probe.to_string();
        assert!(!text.contains("pässwörd"), "回包里不能有明文密码：{text}");
        assert!(
            !text.contains("\"password\""),
            "只允许 password_len：{text}"
        );
    }

    #[test]
    fn debug_key_text_accepts_cjk_single_characters() {
        // 调试通道 `{"cmd":"key","key":"沙"}`：CJK 单字符必须原样变成按键文本，
        // 才能作为字符事件送进当前聚焦的输入框（与 `type` 同一条注入路径）。
        assert_eq!(super::key_event_text("沙").as_deref(), Some("沙"));
        assert_eq!(super::key_event_text("A").as_deref(), Some("A"));
        assert_eq!(
            super::key_event_text("Enter"),
            Some(slint::platform::Key::Return.into())
        );
        // 多字符不是单键；未知命名键也不行（`key_event_text` 返回 None）。
        assert_eq!(super::key_event_text("沙丘"), None);
        assert_eq!(super::key_event_text("F13"), None);
    }

    /// 只有“离线 → 在线”才需要作废图片失败记录（重新登录 / 刷新成功）。
    #[test]
    fn only_an_offline_to_online_transition_counts_as_recovery() {
        let offline = Status::RefreshFailed {
            message: "网络错误".to_owned(),
            kind: crate::status::RefreshFailure::Retryable,
        };
        let expired = Status::Expired {
            url: "http://127.0.0.1:8096".to_owned(),
        };
        let connected = Status::Connected {
            server: "测试".to_owned(),
            base_url: "http://127.0.0.1:8096".to_owned(),
        };
        assert!(recovered_session(&offline, &connected));
        assert!(recovered_session(&expired, &connected));
        assert!(recovered_session(&Status::NoServer, &connected));
        assert!(
            !recovered_session(&connected, &offline),
            "在线 → 离线不作废失败记录，否则断网一次就把真坏图（404）也洗掉了"
        );
        assert!(!recovered_session(&connected, &connected), "状态没变不用清");
    }

    /// 状态消息走的是有损队列：多次 `post` 之后只能留下最后一条（否则横幅会停在
    /// 旧状态）。
    #[test]
    fn status_messages_are_coalesced_in_the_queue() {
        use std::collections::VecDeque;
        use std::sync::Mutex;

        use nova_images::DecodedImage;
        use nova_ui::ImageKey;

        use super::{MAX_QUEUED_MESSAGES, UiMessage, enqueue, lock};

        // 队列塞满（模拟刷新落地时几千张海报晚到）：状态仍然要能落到最终队列里。
        let queue: Arc<Mutex<VecDeque<UiMessage>>> = Arc::new(Mutex::new(VecDeque::new()));
        for index in 0..MAX_QUEUED_MESSAGES {
            enqueue(
                &queue,
                UiMessage::Image {
                    key: ImageKey::poster(format!("p{index}")),
                    decoded: DecodedImage {
                        width: 1,
                        height: 1,
                        rgba: vec![0, 0, 0, 255],
                    },
                },
            );
        }
        enqueue(
            &queue,
            UiMessage::Status(Status::RefreshFailed {
                message: "第一次".to_owned(),
                kind: crate::status::RefreshFailure::Retryable,
            }),
        );
        enqueue(
            &queue,
            UiMessage::Status(Status::Expired {
                url: "http://127.0.0.1:8096".to_owned(),
            }),
        );

        let queued = lock(&queue);
        let statuses: Vec<&UiMessage> = queued
            .iter()
            .filter(|message| matches!(message, UiMessage::Status(_)))
            .collect();
        assert_eq!(statuses.len(), 1, "状态只保留最后一条");
        assert!(
            matches!(statuses[0], UiMessage::Status(Status::Expired { .. })),
            "留下的必须是最新状态（旧的晚到会把横幅覆盖回旧值）"
        );
        assert_eq!(queued.len(), MAX_QUEUED_MESSAGES, "仍然受队列上限约束");
    }

    /// 💡1：一批 N 张图只触发 **1 次**视图重建。
    ///
    /// 修复前 `drain` 每弹出 `UiMessage::Image` 就调一次 `apply_image`，而
    /// `apply_image` 会把 home / library / detail / search 全部重贴一遍（
    /// `convert::library_data` 每次重建整库 4546 张卡）——深滚时每张图一次。
    /// 现在 `partition_queue` 把队列里的图全部收成**一个**批次，`drain` 只调用
    /// 一次 `apply_images`，所以“批次数 = 1”就是“视图重建次数 = 1”。
    #[test]
    fn a_batch_of_images_is_applied_once() {
        use std::collections::VecDeque;

        use nova_images::DecodedImage;
        use nova_ui::{DetailView, ImageKey};

        use super::{UiMessage, partition_queue};

        fn decoded() -> DecodedImage {
            DecodedImage {
                width: 1,
                height: 1,
                rgba: vec![0, 0, 0, 255],
            }
        }

        let mut queue = VecDeque::new();
        for index in 0..5 {
            queue.push_back(UiMessage::Image {
                key: ImageKey::poster(format!("p{index}")),
                decoded: decoded(),
            });
        }
        queue.push_back(UiMessage::Detail {
            generation: 1,
            view: Box::new(DetailView::new("x", "X")),
            series: None,
        });

        let (images, others) = partition_queue(queue);
        assert_eq!(images.len(), 5, "5 张图必须收成同一个批次");
        assert_eq!(others.len(), 1, "非图片消息保持原样");
        assert_eq!(images[0].0, ImageKey::poster("p0"));
        assert_eq!(images[4].0, ImageKey::poster("p4"));
    }

    /// `spawn_blocking` 的 join 失败时**保留**原来的 key：一次任务失败不能把内存里
    /// 的 key 抹掉（以前这里写死 `key: None`，刮削随即停用，设置页却还显示「已保存」）。
    #[test]
    fn key_task_join_failure_keeps_the_previous_key() {
        let previous = nova_secrets::SecretString::new("0123456789abcdef0123456789abcdef");
        let outcome = key_task_failed(Some(previous), "保存", "task panicked");
        let key = outcome.key.expect("失败时仍是旧 key");
        assert_eq!(key.expose(), "0123456789abcdef0123456789abcdef");
        assert!(!outcome.key_saved, "join 失败不算保存成功（不清空输入框）");
        assert_eq!(outcome.purged_tmdb_rows, 0);
        let error = outcome.error.expect("要有错误文案");
        assert!(error.contains("保存 key 的后台任务失败"), "{error}");
        assert!(
            !error.contains("0123456789"),
            "错误文案里不能有明文：{error}"
        );

        // 删除路径没有「旧 key」可留：失败时保持「已删除」的意图。
        let outcome = key_task_failed(None, "删除", "task panicked");
        assert!(outcome.key.is_none());
        assert!(!outcome.key_saved);
    }

    /// 设置页「导出崩溃日志」：真实写盘（0600）并把完整路径回填到设置页。
    ///
    /// panic hook 的端到端（子进程真 panic）在 `tests/crash_report.rs`；这里只钉
    /// 上层装配：点按钮 → `crash::export` → 状态行 / 错误行。
    #[cfg(unix)]
    #[tokio::test]
    async fn settings_export_writes_a_private_bundle_and_shows_the_path() {
        use crate::env::{CredentialMode, Env};
        use std::os::unix::fs::PermissionsExt;

        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        // 造一条本地崩溃报告（报告本身的白名单字段由 crash 模块的用例钉住）。
        let crash_dir = crate::crash::crash_dir(dir.path());
        std::fs::create_dir_all(&crash_dir).expect("建崩溃目录");
        std::fs::write(
            crash_dir.join("crash-20260101T000000Z-1-000.txt"),
            "# Nova 崩溃报告（本地生成，不上传；不含 panic 文案）\n\
             format=1\nversion=0.1.0\ntime=2026-01-01T00:00:00Z\n\
             os=linux\narch=x86_64\nthread=other\npayload=string\n\
             location=crates/nova-app/src/lib.rs:1:1\n",
        )
        .expect("写报告");

        let env = Env {
            data_dir: dir.path().to_path_buf(),
            credentials: CredentialMode::Memory,
        };
        let local = Arc::new(crate::local::Local::open_with(&env, None).expect("打开状态目录"));
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            tokio::runtime::Handle::current(),
        ));

        assert!(shell.settings_crash_export.borrow().is_none());
        shell.export_crash_logs();

        let result = shell
            .settings_crash_export
            .borrow()
            .clone()
            .expect("点过之后必须有结果");
        let path = result.expect("有报告时导出应当成功");
        let path = std::path::PathBuf::from(path);
        assert!(path.exists(), "导出的文件要真的在：{path:?}");
        assert_eq!(
            std::fs::metadata(&path)
                .expect("导出文件可读")
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "导出包必须 0600"
        );
        assert_eq!(
            std::fs::metadata(&crash_dir)
                .expect("崩溃目录可读")
                .permissions()
                .mode()
                & 0o777,
            0o700,
            "导出后崩溃目录仍是 0700"
        );
        let status = app.ui().get_settings_crash_status();
        assert!(
            status.contains("nova-crash-") && status.contains("exports"),
            "状态行要给完整路径：{status}"
        );
        assert!(app.ui().get_settings_crash_error().is_empty());
    }

    /// 没有崩溃记录时导出只显示原因：不造空文件、不显示假路径。
    #[cfg(unix)]
    #[tokio::test]
    async fn settings_export_without_reports_shows_the_reason_only() {
        use crate::env::{CredentialMode, Env};

        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let env = Env {
            data_dir: dir.path().to_path_buf(),
            credentials: CredentialMode::Memory,
        };
        let local = Arc::new(crate::local::Local::open_with(&env, None).expect("打开状态目录"));
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            tokio::runtime::Handle::current(),
        ));

        shell.export_crash_logs();
        let reason = app.ui().get_settings_crash_error();
        assert!(
            reason.contains("没有本地崩溃记录"),
            "失败文案要说明没有记录：{reason}"
        );
        assert!(
            app.ui().get_settings_crash_status().is_empty(),
            "失败时不能显示路径"
        );
        assert!(
            !crate::crash::crash_dir(dir.path()).join("exports").exists(),
            "失败时不该留下导出目录"
        );
    }

    /// 内置 key 的构建：保存 / 删除 key 的入口直接拒绝——key 不变、不 purge、不起后台任务。
    ///
    /// 设置页本来就不实例化 key 区（`ui/settings.slint` 的 `if`），但回调仍注册着。
    /// 修复前这两个入口照旧取写序号、起后台任务：保存会把内置 key 换成用户的 key，
    /// 删除会把内置 key 抹掉，两条路都会 purge 掉 TMDB 缓存行。
    #[tokio::test]
    async fn builtin_key_build_rejects_save_and_delete() {
        use crate::env::{CredentialMode, Env};
        use nova_storage::{Database, ScrapeRow, ScrapeSource, ScrapeStatus};

        const BUILTIN: &str = "0123456789abcdef0123456789abcdef";
        const OTHER: &str = "fedcba9876543210fedcba9876543210";
        init_test_backend();

        let dir = tempfile::tempdir().expect("临时目录");
        let server_id = ServerId::new("srv-builtin-ui");
        {
            let db = Database::open(dir.path().join("nova.db")).expect("建库");
            let mut server = server_info();
            server.id = server_id.clone();
            db.upsert_server(&server, 1).expect("写服务器");
            db.upsert_items(&server_id, &[item("m1", "片子", "lib-movies")], 1)
                .expect("写条目");
            let row = ScrapeRow {
                source: ScrapeSource::Tmdb,
                external_id: Some("42".to_owned()),
                status: ScrapeStatus::Ok,
                overview: Some("TMDB 简介".to_owned()),
                overview_lang: Some("zh".to_owned()),
                poster_url: Some("https://img/tmdb.jpg".to_owned()),
                poster_credit: None,
                backdrop_url: None,
                backdrop_credit: None,
                page_url: None,
                episodes: None,
                fetched_at: nova_storage::unix_now(),
                fail_count: 0,
                next_retry_at: None,
            };
            assert!(
                db.upsert_scrape_row(&server_id, &ItemId::new("m1"), &row)
                    .expect("写刮削行"),
                "前提：TMDB 行要真的写进去"
            );
        }
        let env = Env {
            data_dir: dir.path().to_path_buf(),
            credentials: CredentialMode::Memory,
        };
        let local =
            Arc::new(crate::local::Local::open_with(&env, Some(BUILTIN)).expect("打开状态目录"));
        assert_eq!(
            local.settings_view().tmdb_rows,
            1,
            "前提：有一条 TMDB 行可被 purge"
        );
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            tokio::runtime::Handle::current(),
        ));

        let seq = local.key_write_seq();
        shell.save_tmdb_key(OTHER);
        assert_eq!(
            local.key_write_seq(),
            seq,
            "拒绝保存时连写序号都不该动（动了 = 起了后台任务）"
        );
        assert_eq!(
            local.tmdb_key().as_deref(),
            Some(BUILTIN),
            "内置 key 不能被保存覆盖"
        );
        assert_eq!(local.tmdb_key_source().as_str(), "builtin");
        assert_eq!(local.settings_view().tmdb_rows, 1, "被拒绝的保存不该 purge");
        assert!(
            shell.settings_key_error.borrow().is_none(),
            "拒绝不是错误：key 区本来就不可达"
        );

        shell.delete_tmdb_key();
        assert_eq!(local.key_write_seq(), seq, "拒绝删除时连写序号都不该动");
        assert_eq!(
            local.tmdb_key().as_deref(),
            Some(BUILTIN),
            "内置 key 不能被删除"
        );
        assert_eq!(local.settings_view().tmdb_rows, 1, "被拒绝的删除不该 purge");
    }

    /// `view.settings.focus.target` 也要给许可链接槽的 id（`settings.credit.N`）：
    /// 修复前 `5` 起一律 `null`，调试通道看不到焦点停在哪个链接上。
    #[test]
    fn settings_focus_target_names_the_license_links() {
        let settings = nova_ui::SettingsView::new();
        assert_eq!(
            settings_focus_target(0, &settings).as_deref(),
            Some("settings.scrape.toggle")
        );
        assert_eq!(
            settings_focus_target(4, &settings).as_deref(),
            Some("settings.back")
        );
        assert_eq!(
            settings_focus_target(5, &settings).as_deref(),
            Some("settings.crash.export"),
            "返回之后是导出按钮"
        );
        assert_eq!(
            settings_focus_target(6, &settings).as_deref(),
            Some("settings.credit.0")
        );
        assert_eq!(
            settings_focus_target(9, &settings).as_deref(),
            Some("settings.credit.3")
        );
        assert_eq!(settings_focus_target(10, &settings), None, "越界给 null");
        assert_eq!(settings_focus_target(-1, &settings), None, "负下标给 null");
    }

    /// 内置 key：没有 key 区，槽位整体前移，`view.settings.focus.target` 跟着走。
    #[test]
    fn settings_focus_target_follows_a_builtin_key_build() {
        let mut settings = nova_ui::SettingsView::new();
        settings.tmdb_key_source = nova_ui::TmdbKeySource::Builtin;
        settings.tmdb_key_set = true;
        assert_eq!(settings.credits_slot(), 3);
        assert_eq!(
            settings_focus_target(1, &settings).as_deref(),
            Some("settings.back"),
            "内置 key 时槽 1 是返回，不是输入框"
        );
        assert_eq!(
            settings_focus_target(2, &settings).as_deref(),
            Some("settings.crash.export"),
            "槽 2 是导出（内置 key 没有保存槽）"
        );
        assert_eq!(
            settings_focus_target(3, &settings).as_deref(),
            Some("settings.credit.0")
        );
        assert_eq!(
            settings_focus_target(6, &settings).as_deref(),
            Some("settings.credit.3")
        );
        assert_eq!(settings_focus_target(7, &settings), None);
        for index in [1, 2, 3] {
            let target = settings_focus_target(index, &settings);
            assert!(
                !target
                    .as_deref()
                    .is_some_and(|target| target.starts_with("settings.key.")),
                "内置 key 时不该给出 key 区目标：{target:?}"
            );
        }
    }
    // -----------------------------------------------------------------
    // 调试通道新增命令（数据查询 / 服务器 / 刷新 / 取帧 / 计时）
    // -----------------------------------------------------------------

    /// 造一个有服务器 + 条目 + 播放源的临时目录与 Shell（离线、无令牌）。
    ///
    /// runtime 只留下来一个 `Handle`（函数返回时就被丢弃）：用例只同步调
    /// `debug_execute`（不需要后台任务真的跑）时用它。要等后台任务的用例用
    /// [`debug_shell_on`] 自己持住 runtime。
    fn debug_shell(dir: &tempfile::TempDir) -> (Rc<super::Shell>, Arc<crate::local::Local>) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        debug_shell_on(dir, &runtime)
    }

    /// [`debug_shell`] 的显式 runtime 版本：调用方持住 `runtime`，后台任务真的会跑。
    fn debug_shell_on(
        dir: &tempfile::TempDir,
        runtime: &tokio::runtime::Runtime,
    ) -> (Rc<super::Shell>, Arc<crate::local::Local>) {
        init_test_backend();
        {
            let db = nova_storage::Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&server_info(), 1).expect("写服务器");
            db.upsert_items(
                &ServerId::new("srv-a"),
                &[
                    item("m1", "沙丘", "lib-movies"),
                    item("m2", "降临", "lib-movies"),
                ],
                1,
            )
            .expect("写条目");
            db.upsert_sources(
                &ServerId::new("srv-a"),
                &[nova_core::MediaSource {
                    id: nova_core::SourceId::new("src-m1"),
                    item_id: ItemId::new("m1"),
                    name: Some("BluRay".to_owned()),
                    container: Some("mkv".to_owned()),
                    size: None,
                    bitrate: None,
                    runtime: Some(std::time::Duration::from_secs(600)),
                    streams: Vec::new(),
                }],
            )
            .expect("写播放源");
            db.set_resume_order(&ServerId::new("srv-a"), &[ItemId::new("m2")])
                .expect("写续播顺序");
        }
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let local = Arc::new(crate::local::Local::open_with(&env, None).expect("打开本地状态"));
        local.set_libraries(vec![library("lib-movies", "电影")]);
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        app.ui()
            .window()
            .set_size(slint::LogicalSize::new(1280.0, 800.0));
        app.ui().set_window_w(1280.0);
        app.ui().set_window_h(800.0);
        app.set_home(&local.home(None).expect("首页"));
        app.show_home();
        app.ui().show().expect("显示窗口");
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(600));
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        (shell, local)
    }

    /// `view` 回包是好几块拼起来的（`debug_view_json` 逐项 `Map::insert`）：
    /// 拆成子对象时最容易犯的错是**漏了一块**，而调用方（真机脚本 / 文档）只看得
    /// 到少了一个键。这里把每个顶层键与几组探针的子键钉住。
    ///
    /// 附带的好处：拆块之前这个回包是一个巨大的 `json!` 字面量，按嵌套层数递归
    /// 展开会顶到宏的递归上限（`lib.rs` 曾为此写着 `#![recursion_limit = "256"]`）；
    /// 现在默认 128 层就够，这条用例保证拆完的键集不会静默缩水。
    #[test]
    fn the_view_probe_keeps_every_top_level_section() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let (shell, _local) = debug_shell(&dir);
        let view = shell.debug_execute(crate::debug::Command::View);
        let object = view.as_object().expect("view 回包是一个对象");

        for key in [
            "ok",
            "page",
            "route",
            "status",
            "status_headline",
            "status_hint",
            "refreshing",
            "retrying",
            "banner",
            "focus",
            "focus_ui",
            "nav_active",
            "focus_layer",
            "nav_focus",
            "banner_focus",
            "hero_focus",
            "nav_tabs",
            "search_focused",
            "library_geometry",
            "search_geometry",
            "nav_geometry",
            "detail_drop_open",
            "home_geometry",
            "home",
            "library",
            "detail",
            "detail_geometry",
            "search",
            "player",
            "settings",
            "dialog",
        ] {
            assert!(
                object.contains_key(key),
                "`view` 少了顶层键 `{key}`：{view}"
            );
        }

        // 几组探针的子键（拆块时最容易漏掉的“叶子”）。
        let groups = [
            ("banner", &["visible", "text", "action"][..]),
            (
                "library_geometry",
                &[
                    "scroll_y",
                    "viewport_h",
                    "focus_top",
                    "focus_bottom",
                    "zoom_on",
                ][..],
            ),
            (
                "search_geometry",
                &[
                    "scroll_y",
                    "viewport_h",
                    "focus_top",
                    "focus_bottom",
                    "zoom_on",
                ][..],
            ),
            (
                "nav_geometry",
                &[
                    "focus_tab_left",
                    "focus_tab_right",
                    "tabs_viewport_w",
                    "tabs_scroll_x",
                ][..],
            ),
            (
                "home_geometry",
                &[
                    "scroll_y",
                    "row0_zoom_on",
                    "viewport_h",
                    "focus_top",
                    "focus_bottom",
                    "row_scroll_x",
                    "row_viewport_w",
                    "focus_left",
                    "focus_right",
                ][..],
            ),
            (
                "detail_geometry",
                &[
                    "body_y",
                    "body_height",
                    "backdrop_height",
                    "title_top",
                    "title_bottom",
                    "overview_top",
                    "overview_bottom",
                    "buttons_top",
                    "buttons_bottom",
                ][..],
            ),
            (
                "home",
                &[
                    "hero",
                    "hero_item",
                    "hero_overview_len",
                    "recent",
                    "continue",
                    "continue_titles",
                    "recent_titles",
                    "tabs",
                ][..],
            ),
        ];
        for (group, keys) in groups {
            let nested = object[group].as_object().expect("探针是一块对象");
            for key in keys {
                assert!(
                    nested.contains_key(*key),
                    "`view.{group}` 少了子键 `{key}`：{view}"
                );
            }
        }
    }

    /// `view.detail` 里的季菜单探针（`season_open` / `season_cursor`）与顶层的
    /// `detail_drop_open`（「播放版本」下拉）是两个不同的菜单，不能混：
    ///
    /// - `detail.season_open` / `detail.season_cursor` 读 `app.slint` 的
    ///   `detail-season-open` / `detail-season-cursor`（纯 `.slint` 局部状态），
    ///   真机核对“切季后焦点停在季选择器上”“Enter 重新打开菜单”用它；
    /// - `detail_drop_open` 是详情页 hero 里「播放版本：…」下拉的展开态（片源
    ///   多到需要选版本时才有这个入口）。两个下拉可同时存在，互不影响。
    #[test]
    fn the_view_probe_reports_the_detail_season_menu_state() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_cached_series(&dir, "http://127.0.0.1:1");
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        app.open_detail("s1");
        let detail = local.detail("s1").expect("读详情").expect("有详情");
        let series = local
            .series_episodes("s1")
            .expect("读选集")
            .expect("是剧集");
        shell.apply_detail(0, detail, Some(series));

        let view = shell.debug_execute(crate::debug::Command::View);
        assert_eq!(
            view["detail"]["season_open"],
            serde_json::json!(false),
            "进详情页时季菜单是收起的：{view}"
        );
        assert_eq!(
            view["detail"]["season_cursor"],
            serde_json::json!(0),
            "季菜单光标默认在第一季：{view}"
        );

        // 纯 `.slint` 状态：调试通道要读到即时值（不是緩存）。
        app.ui().set_detail_season_open(true);
        app.ui().set_detail_season_cursor(2);
        let view = shell.debug_execute(crate::debug::Command::View);
        assert_eq!(
            view["detail"]["season_open"],
            serde_json::json!(true),
            "展开季菜单要立刻可见：{view}"
        );
        assert_eq!(
            view["detail"]["season_cursor"],
            serde_json::json!(2),
            "季菜单光标位置要立刻可见：{view}"
        );
        // 「播放版本」下拉是另一个菜单：顶层 `detail_drop_open` 仍是它自己的态。
        assert_eq!(
            view["detail_drop_open"],
            serde_json::json!(false),
            "两层菜单不能混用同一个探针：{view}"
        );
    }

    #[test]
    fn debug_data_queries_read_only_the_cache_and_redact_addresses() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        {
            let db = nova_storage::Database::open(dir.path().join("nova.db")).expect("建库");
            // 两台服务器：启动选「最近见到」的那台，`server` 命令用来切到另一台。
            db.upsert_server(&server_info(), 1).expect("写服务器 a");
            let mut other = server_info();
            other.id = ServerId::new("srv-b");
            other.name = "第二台".to_owned();
            other.base_url = "https://link00.okemby.org:8443/emby?api_key=SECRET".to_owned();
            db.upsert_server(&other, 2).expect("写服务器 b");
            db.upsert_items(
                &ServerId::new("srv-b"),
                &[item("b1", "另一台的片子", "lib-b")],
                2,
            )
            .expect("写条目");
            db.upsert_items(
                &ServerId::new("srv-a"),
                &[
                    item("m1", "沙丘", "lib-movies"),
                    item("m2", "降临", "lib-movies"),
                ],
                1,
            )
            .expect("写条目");
            db.set_resume_order(&ServerId::new("srv-a"), &[ItemId::new("m2")])
                .expect("写续播顺序");
        }
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let local = Arc::new(crate::local::Local::open_with(&env, None).expect("打开本地状态"));
        // 没记「上次使用」时用最近一次见到的那台（`created_at` / `last_seen_at` 最大）：
        // srv-b。以前多台会停在 AmbiguousServer，现在不再问用户。
        assert_eq!(
            local.server_id().map(|id| id.as_str().to_owned()),
            Some("srv-b".to_owned()),
            "前提：多台服务器时选最近见到的那台"
        );
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        app.ui()
            .window()
            .set_size(slint::LogicalSize::new(1280.0, 800.0));
        app.ui().set_window_w(1280.0);
        app.ui().set_window_h(800.0);
        app.set_home(&local.home(None).expect("首页"));
        app.ui().show().expect("显示窗口");
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(300));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));

        // servers：地址只给 host，令牌不出现，当前服务器是最近见到的那台。
        let servers = shell.debug_execute(crate::debug::Command::Servers);
        assert_eq!(servers["ok"], serde_json::json!(true), "{servers}");
        assert_eq!(servers["count"], serde_json::json!(2), "{servers}");
        assert_eq!(servers["current"], serde_json::json!("srv-b"), "{servers}");
        let text = servers.to_string();
        assert!(!text.contains("SECRET"), "servers 回包泄漏令牌：{text}");
        assert!(!text.contains("api_key"), "servers 回包带 query：{text}");
        assert!(
            servers["servers"].as_array().is_some_and(|rows| rows
                .iter()
                .any(|row| row["host"] == "link00.okemby.org:8443")),
            "host 只留主机 + 端口：{servers}"
        );

        // server：运行时切到 srv-a。
        let switched = shell.debug_execute(crate::debug::Command::Server {
            id: "srv-a".to_owned(),
        });
        assert_eq!(switched["ok"], serde_json::json!(true), "{switched}");
        // 运行时真的换过去了（provider / 状态 / 媒体库都跟着走），同时记下
        // 「下次启动用这台」。
        assert_eq!(
            local.server_id().map(|id| id.as_str().to_owned()),
            Some("srv-a".to_owned())
        );
        assert_eq!(
            local.db.preferences().expect("读偏好").active_server_id,
            Some("srv-a".to_owned())
        );
        local.set_libraries(vec![library("lib-movies", "电影")]);

        // libraries / items：都只读缓存。
        let libraries = shell.debug_execute(crate::debug::Command::Libraries);
        assert_eq!(libraries["ok"], serde_json::json!(true), "{libraries}");
        assert_eq!(libraries["count"], serde_json::json!(1), "{libraries}");
        assert_eq!(
            libraries["libraries"][0]["id"],
            serde_json::json!("lib-movies"),
            "{libraries}"
        );
        let items = shell.debug_execute(crate::debug::Command::Items {
            parent: "lib-movies".to_owned(),
            limit: Some(1),
            search: None,
        });
        assert_eq!(items["ok"], serde_json::json!(true), "{items}");
        assert_eq!(items["returned"], serde_json::json!(1), "{items}");
        assert_eq!(items["matched"], serde_json::json!(2), "{items}");
        assert_eq!(items["data_source"], serde_json::json!("cache"), "{items}");

        // info：续播顺序（resume_rank）、provider_ids、刮削字段都在。
        let info = shell.debug_execute(crate::debug::Command::Info {
            item: "m2".to_owned(),
            remote: false,
        });
        assert_eq!(info["ok"], serde_json::json!(true), "{info}");
        assert_eq!(info["item"]["id"], serde_json::json!("m2"), "{info}");
        assert_eq!(info["resume_rank"], serde_json::json!(0), "{info}");
        assert_eq!(info["data_source"], serde_json::json!("cache"), "{info}");
        assert!(info["provider_ids"].is_object(), "{info}");
        assert!(info["sources"].is_array(), "{info}");

        // metrics：没有会话时是明确的空态，而不是失败。
        let metrics = shell.debug_execute(crate::debug::Command::Metrics);
        assert_eq!(metrics["ok"], serde_json::json!(true), "{metrics}");
        assert_eq!(metrics["session"], serde_json::json!(false), "{metrics}");
    }

    /// 真正走命令的脱敏测试（复审 🟡）：`info remote:true` 的回包里带着**服务端
    /// 给的字符串**——列表 / 详情的 `Name`、`PlaybackInfo` 的 `MediaSources[].Name`
    /// 都可能是播放地址（带 `api_key` / `X-Plex-Token`，路径里还可能嵌着签名令牌）。
    ///
    /// socket 层对每条回包统一调 `debug::sanitize`（见 `debug::handle`）；这里走
    /// 同一条命令路径取到回包，再过同一层，断言一个标记都不剩。
    #[test]
    fn info_remote_reply_is_redacted_before_it_reaches_the_socket() {
        use nova_provider::{Flavor, Provider, ProviderConfig, RetryPolicy};
        use nova_secrets::{CredentialStore, MemoryStore, SecretString};
        use serde_json::json;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        const TOKEN_IN_PATH: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15";

        init_test_backend();
        // tokio runtime 先建：mock 用 `block_on` 装（用例本身是同步的，界面轮询
        // 要靠主线程不停地排空消息，不能 `block_on` 一整个 async 测试）。
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let mock = runtime.block_on(MockServer::start());
        runtime.block_on(async {
            // 详情：标题与简介里就带着播放地址（服务端把这些字段原样回给我们）。
            Mock::given(method("GET"))
                .and(path("/Users/user-redact/Items/m1"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "Id": "m1",
                    "Name": "沙丘 https://h/videos/1/stream?api_key=SECRET-KEY",
                    "Type": "Movie",
                    "Overview": "PlaybackInfo 见 https://h/v/2?token=SECRET-KEY",
                })))
                .mount(&mock)
                .await;
            // 播放源：路径里嵌着签名令牌，query 里是 Plex 风格的令牌。
            Mock::given(method("GET"))
                .and(path("/Items/m1/PlaybackInfo"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "MediaSources": [{
                        "Id": "src-1",
                        "Name": format!(
                            "https://h/library/parts/{TOKEN_IN_PATH}/file.mkv?X-Plex-Token=SECRET-KEY"
                        ),
                        "Container": "mkv",
                    }],
                    "PlaySessionId": "sess-redact",
                })))
                .mount(&mock)
                .await;
        });

        let dir = tempfile::tempdir().expect("临时目录");
        {
            let db = nova_storage::Database::open(dir.path().join("nova.db")).expect("建库");
            let mut info = server_info();
            info.base_url = mock.uri();
            db.upsert_server(&info, 1).expect("写服务器");
        }
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let mut local = crate::local::Local::open_with(&env, None).expect("打开本地状态");
        let store: Arc<dyn CredentialStore> = {
            let store = MemoryStore::new();
            store
                .set(
                    "emby/srv-a/token",
                    &SecretString::new("SECRET-KEY".to_owned()),
                )
                .expect("写令牌");
            Arc::new(store)
        };
        let provider = Provider::new(
            Flavor::Emby,
            ProviderConfig::new(ServerId::new("srv-a"), mock.uri()).with_user_id("user-redact"),
            Arc::clone(&store),
        )
        .expect("wiremock 地址合法")
        .with_retry_policy(RetryPolicy::none());
        local.credentials = store;
        *local.provider.lock().expect("provider 锁") = Some(Arc::new(provider));
        local.set_status(Status::Connected {
            server: "脱敏测试".to_owned(),
            base_url: mock.uri(),
        });
        let local = Arc::new(local);
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        app.ui()
            .window()
            .set_size(slint::LogicalSize::new(1280.0, 800.0));
        app.set_home(&local.home(None).expect("首页"));
        app.ui().show().expect("显示窗口");
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(300));
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));

        let (tx, rx) = std::sync::mpsc::channel();
        let immediate = shell.debug_execute_replying(
            crate::debug::Command::Info {
                item: "m1".to_owned(),
                remote: true,
            },
            Some(tx),
        );
        assert!(immediate.is_none(), "info remote 是异步回包：{immediate:?}");
        // 界面消息的落地要靠线程本地的 `SHELL`（`apply_message` 从它取回 Shell）。
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));
        let reply = drain_until_value(&shell, "info remote:true 的回包", || rx.try_recv().ok());
        assert_eq!(reply["ok"], serde_json::json!(true), "{reply}");

        // 前提：服务端给的地址确实进了回包（否则下面的断言是空过）。
        let raw = reply.to_string();
        assert!(
            raw.contains("api_key"),
            "前提：回包里带着服务端给的地址：{raw}"
        );
        assert!(
            raw.contains("SECRET-KEY"),
            "前提：回包里真的带着令牌：{raw}"
        );
        assert!(
            raw.contains(TOKEN_IN_PATH),
            "前提：路径里真的嵌着令牌：{raw}"
        );

        // socket 层写回之前唯一的出口。
        let clean = crate::debug::sanitize(reply).to_string();
        let lowered = clean.to_lowercase();
        for marker in [
            "api_key",
            "x-plex-token",
            "secret-key",
            "token=",
            TOKEN_IN_PATH,
        ] {
            assert!(
                !lowered.contains(&marker.to_lowercase()),
                "info remote:true 的回包泄漏了 `{marker}`：{clean}"
            );
        }
    }

    /// `metrics` 回包里的引擎字段同样要过脱敏（复审 🟡）。
    ///
    /// 引擎指标里的编码 / 硬解名来自 mpv 属性，表面上"不会"带地址；但这里是调试
    /// 通道，任何回包都必须过同一层。用例用假引擎指标塞一条带 `api_key` 的地址，
    /// 断言 socket 层的出口把标记抹掉了。
    #[test]
    fn metrics_reply_is_redacted_before_it_reaches_the_socket() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let (shell, _local) = debug_shell(&dir);
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));
        shell.install_player_for_test();
        shell
            .host
            .borrow_mut()
            .set_engine_metrics_for_test(nova_playback_mpv::EngineMetrics {
                requested_hwdec: Some("https://h/videos/1?api_key=SECRET-KEY".to_owned()),
                active_hwdec: Some(
                    "https://h/library/parts/9f86d081884c7d659a2feaa0c55ad015/x".into(),
                ),
                ..Default::default()
            });

        let reply = shell.debug_execute(crate::debug::Command::Metrics);
        assert_eq!(reply["ok"], serde_json::json!(true), "{reply}");
        let raw = reply.to_string();
        assert!(raw.contains("api_key"), "前提：指标里确实带着地址：{raw}");

        let clean = crate::debug::sanitize(reply).to_string();
        let lowered = clean.to_lowercase();
        for marker in ["api_key", "secret-key", "9f86d081884c7d659a2feaa0c55ad015"] {
            assert!(
                !lowered.contains(marker),
                "metrics 回包泄漏了 `{marker}`：{clean}"
            );
        }
    }

    /// `metrics` 回包必须带 `net` 对象（修复前没有，这条在修复前是红的）。
    ///
    /// 拿不到值时每个字段都是 `null`，`throughput_ok` 也是 `null`——不拿 0 冒充，
    /// 脚本才能区分“没读到”和“真的是 0 字节”。
    #[test]
    fn metrics_reply_carries_a_net_object_even_without_values() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let (shell, _local) = debug_shell(&dir);
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));
        shell.install_player_for_test();

        let reply = shell.debug_execute(crate::debug::Command::Metrics);
        let net = reply.get("net").expect("回包里必须有 net");
        for key in [
            "speed_bps",
            "peak_speed_bps",
            "speed_mbps",
            "fw_bytes",
            "file_size",
            "stream_pos",
            "bitrate_bps",
            "throughput_ok",
        ] {
            assert!(net.get(key).is_some(), "net 缺少 {key}：{reply}");
            assert!(
                net[key].is_null(),
                "没有引擎指标时 {key} 必须是 null：{reply}"
            );
        }

        shell
            .host
            .borrow_mut()
            .set_engine_metrics_for_test(nova_playback_mpv::EngineMetrics {
                cache_speed_bps: Some(775_000),
                // 起播第一秒的小样本之后速度爬到 2.4 MB/s：两个值都要原样给出。
                peak_cache_speed_bps: Some(2_400_000),
                stream_pos: Some(3_145_728),
                file_size: Some(12_000_000),
                ..Default::default()
            });
        let reply = shell.debug_execute(crate::debug::Command::Metrics);
        assert_eq!(reply["net"]["speed_bps"], serde_json::json!(775_000));
        assert_eq!(
            reply["net"]["peak_speed_bps"],
            serde_json::json!(2_400_000),
            "峰值速度必须单独给出（低判定的口径见 capture）"
        );
        assert_eq!(reply["net"]["stream_pos"], serde_json::json!(3_145_728));
        assert_eq!(reply["net"]["file_size"], serde_json::json!(12_000_000));
        // 会话里没有资源码率 → 不做判定。
        assert!(reply["net"]["throughput_ok"].is_null(), "{reply}");
    }

    /// 回归（必红于修复前）：等帧超时改走离屏渲染时，窗口已隐藏就给一句明确的错误。
    ///
    /// 修复前这里会把 `take_snapshot is not supported by this FemtoVG backend` 原文丢给
    /// 调用方（`metrics` 的 `metrics_error` / `capture` 的 `error`），或者（窗口还隐藏着但
    /// 软件后端能画时）静默地拿到一帧“窗口看不见”的像素。现在窗口隐藏就直接回
    /// “等不到帧回调…；离屏渲染也失败：窗口已隐藏”，不用等命令超时。
    #[test]
    fn frame_timeout_on_a_hidden_window_reports_a_clear_error() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let (shell, _local) = debug_shell(&dir);
        shell.app.ui().hide().expect("隐藏窗口");
        // 宽限期已经过完：不回读、直接走超时分支。
        let mut wait = crate::player::gl::ShotWait::expired();
        let error = match shell.take_frame(&mut wait) {
            Some(Ok(_)) => panic!("窗口已隐藏时不该回一帧看不见的像素"),
            Some(Err(error)) => error,
            None => panic!("宽限期已过：必须回包，不能继续等"),
        };
        assert!(error.contains("等不到帧回调"), "{error}");
        assert!(error.contains("无法回读"), "{error}");
        assert!(error.contains("窗口已隐藏"), "{error}");
        assert!(!error.contains("not supported"), "不回后端原文：{error}");
    }

    /// 复审 🟡（刷新并发）：`debug_refresh_pending` 只能被刷新**自己的**完成回包清掉。
    ///
    /// 修复前 `UiMessage::DebugReply` 的处理把标志无条件清零：一条 `metrics` /
    /// `info remote` 的回包就能让第二条 `refresh` 在第一次还没写完时开跑。
    #[test]
    fn an_unrelated_debug_reply_does_not_clear_the_refresh_pending_flag() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let (shell, _local) = debug_shell(&dir);
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));
        *shell.debug_refresh_pending.borrow_mut() = true;

        let (tx, rx) = std::sync::mpsc::channel();
        super::enqueue(
            &shell.channel.queue,
            super::UiMessage::DebugReply(
                Box::new(serde_json::json!({ "ok": true, "cmd": "metrics" })),
                tx,
            ),
        );
        super::channel_drain(&shell.channel);
        assert_eq!(
            rx.try_recv().expect("回包要送到"),
            serde_json::json!({ "ok": true, "cmd": "metrics" })
        );
        assert!(
            *shell.debug_refresh_pending.borrow(),
            "别的命令的回包不能清掉刷新的 pending 标志"
        );

        // 刷新自己的完成信号才清（并且两个标志一起清）。
        shell.refresh_in_flight.set(1);
        super::enqueue(
            &shell.channel.queue,
            super::UiMessage::RefreshFinished {
                debug: true,
                refresh_generation: 0,
            },
        );
        super::channel_drain(&shell.channel);
        assert!(
            !*shell.debug_refresh_pending.borrow(),
            "刷新结束要清 pending"
        );
        assert_eq!(shell.refresh_in_flight.get(), 0, "刷新结束要清 in-flight");
    }

    /// 复审 🟡（刷新并发）：调试通道的 `refresh` 被别的刷新顶掉代次后，它自己的
    /// 完成回包仍然要清 `debug_refresh_pending`。
    ///
    /// 修复前 `if debug {…}` 在代次守卫**之后**：登录 / 切服务器触发的刷新把代次
    /// 推高了，调试命令的完成回包就被整条丢弃，`debug_refresh_pending` 永远是 true——
    /// 之后的每一条 `refresh` 都只能得到「已有刷新在进行」，直到重启。
    #[test]
    fn a_superseded_debug_refresh_still_clears_the_debug_pending_flag() {
        let runtime = multi_thread_runtime();
        let dir = tempfile::tempdir().expect("临时目录");
        let (shell, local) = debug_shell_on(&dir, &runtime);
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));

        // 调试通道的 `refresh` 在飞（代次 0）。
        *shell.debug_refresh_pending.borrow_mut() = true;
        shell.refresh_in_flight.set(1);
        assert_eq!(local.refresh_generation(), 0, "前提：这是第 0 代");

        // 登录 / 切服务器触发的刷新顶掉了代次（它自己也占一个在飞名额）。
        local.begin_refresh();
        shell.refresh_in_flight.set(2);
        super::enqueue(
            &shell.channel.queue,
            super::UiMessage::RefreshFinished {
                debug: true,
                refresh_generation: 0,
            },
        );
        super::channel_drain(&shell.channel);
        assert!(
            !*shell.debug_refresh_pending.borrow(),
            "调试命令自己结束了就必须清 pending（代次被顶掉也一样）"
        );
        // 旧代次不能把新刷新的兄弟标志一起清掉。
        assert_eq!(
            shell.refresh_in_flight.get(),
            1,
            "新刷新的 in-flight 不能被旧的完成回包放行"
        );

        // 新刷新也结束（代次 1）：调试通道现在真的能再发一条。
        super::enqueue(
            &shell.channel.queue,
            super::UiMessage::RefreshFinished {
                debug: false,
                refresh_generation: 1,
            },
        );
        super::channel_drain(&shell.channel);
        assert_eq!(shell.refresh_in_flight.get(), 0, "新刷新结束后放行");

        let (tx, rx) = std::sync::mpsc::channel();
        let immediate = shell.debug_execute_replying(
            crate::debug::Command::Refresh {
                scope: crate::debug::RefreshScope::Home,
                force: false,
            },
            Some(tx),
        );
        assert!(immediate.is_none(), "异步命令：{immediate:?}");
        let reply = drain_until_value(&shell, "这一条 refresh 的回包", || rx.try_recv().ok());
        assert_ne!(
            reply["ok"],
            serde_json::json!(false),
            "代次被顶掉的那次结束后，调试通道不能再报错：{reply}"
        );
        drain_until(&shell, "refresh 结束", || {
            shell.refresh_in_flight.get() == 0
        });
    }

    /// 复审 🟡（刷新并发）：`refresh_in_flight` 是计数，两次刷新重叠时**先结束的那次
    /// 不能放行第三次**。
    ///
    /// 修复前它是 bool：登录 / 切服务器触发的刷新不查闸门就直接起，两次刷新真的会
    /// 重叠；新的那次先结束时把 bool 清掉，第三条刷新立刻就能开跑——而旧的那条还在
    /// 写库 / 清理缓存，两条刷新又会互相覆盖。
    #[test]
    fn a_finished_refresh_does_not_release_a_third_one_while_another_is_running() {
        let runtime = multi_thread_runtime();
        let dir = tempfile::tempdir().expect("临时目录");
        let (shell, local) = debug_shell_on(&dir, &runtime);
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));

        // 两次刷新重叠：旧的一次（代次 1）还在写库，新的一次（代次 2）先结束。
        shell.refresh_in_flight.set(2);
        local.begin_refresh();
        let newest = local.begin_refresh();
        super::enqueue(
            &shell.channel.queue,
            super::UiMessage::RefreshFinished {
                debug: false,
                refresh_generation: newest,
            },
        );
        super::channel_drain(&shell.channel);
        assert_eq!(
            shell.refresh_in_flight.get(),
            1,
            "先结束的那次只减自己那一份，旧刷新还在飞"
        );

        // 第三次仍然被拒绝（旧的刷新还在写库）。
        let (tx, rx) = std::sync::mpsc::channel();
        let immediate = shell.debug_execute_replying(
            crate::debug::Command::Refresh {
                scope: crate::debug::RefreshScope::Home,
                force: false,
            },
            Some(tx),
        );
        assert!(immediate.is_none(), "异步命令：{immediate:?}");
        let refused = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("必须立刻回包");
        assert_eq!(
            refused["ok"],
            serde_json::json!(false),
            "还有一次刷新在飞时不能开第三条：{refused}"
        );

        // 旧的那次也结束（代次已经过期，但它的名额要还）：现在才放行。
        super::enqueue(
            &shell.channel.queue,
            super::UiMessage::RefreshFinished {
                debug: false,
                refresh_generation: 1,
            },
        );
        super::channel_drain(&shell.channel);
        assert_eq!(shell.refresh_in_flight.get(), 0, "两次都结束才归零");

        let (tx, rx) = std::sync::mpsc::channel();
        let immediate = shell.debug_execute_replying(
            crate::debug::Command::Refresh {
                scope: crate::debug::RefreshScope::Home,
                force: false,
            },
            Some(tx),
        );
        assert!(immediate.is_none(), "异步命令：{immediate:?}");
        let reply = drain_until_value(&shell, "这一条 refresh 的回包", || rx.try_recv().ok());
        assert_ne!(
            reply["ok"],
            serde_json::json!(false),
            "两次都结束后调试通道要能再发一条：{reply}"
        );
        drain_until(&shell, "refresh 结束", || {
            shell.refresh_in_flight.get() == 0
        });
    }

    /// 复审 🟡（刷新并发）：自动刷新在跑时，调试通道的 `refresh` 直接拒绝（不排队）。
    #[test]
    fn debug_refresh_is_refused_while_another_refresh_is_running() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let (shell, _local) = debug_shell(&dir);
        shell.refresh_in_flight.set(1);
        let (tx, rx) = std::sync::mpsc::channel();
        let immediate = shell.debug_execute_replying(
            crate::debug::Command::Refresh {
                scope: crate::debug::RefreshScope::Home,
                force: false,
            },
            Some(tx),
        );
        assert!(immediate.is_none(), "异步命令：{immediate:?}");
        let reply = rx
            .recv_timeout(std::time::Duration::from_millis(500))
            .expect("必须立刻回包（不能排到一次整库同步之后）");
        assert_eq!(reply["ok"], serde_json::json!(false), "{reply}");
        assert!(
            reply["error"]
                .as_str()
                .is_some_and(|error| error.contains("刷新")),
            "{reply}"
        );
    }

    /// 一个挂着 wiremock provider 的 Shell：起点是「刷新失败」，横幅上有「重试」。
    ///
    /// 「重试」走真实的 [`super::Shell::retry_refresh`]（= 横幅按钮的回调体，与
    /// `refresh_forced` 同一条路径），不是造一条 `Refreshed` 消息假装刷新过。
    fn retry_shell(
        dir: &tempfile::TempDir,
        mock_uri: &str,
        runtime: &tokio::runtime::Runtime,
    ) -> (Rc<super::Shell>, Arc<crate::local::Local>) {
        use nova_provider::{Flavor, Provider, ProviderConfig, RetryPolicy};
        use nova_secrets::{CredentialStore, MemoryStore, SecretString};

        init_test_backend();
        {
            let db = nova_storage::Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&server_info(), 1).expect("写服务器");
        }
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let mut local = crate::local::Local::open_with(&env, None).expect("打开本地状态");
        // provider 与 `Local` 共用同一份凭证存储（令牌在内存里，不碰真的密钥环）。
        let store: Arc<dyn CredentialStore> = {
            let store = MemoryStore::new();
            store
                .set(
                    "emby/srv-a/token",
                    &SecretString::new("token-retry".to_owned()),
                )
                .expect("写令牌");
            Arc::new(store)
        };
        let provider = Provider::new(
            Flavor::Emby,
            ProviderConfig::new(ServerId::new("srv-a"), mock_uri).with_user_id("user-retry"),
            Arc::clone(&store),
        )
        .expect("wiremock 地址合法")
        // 数请求次数时不能让重试把一次失败变成两次。
        .with_retry_policy(RetryPolicy::none());
        local.credentials = store;
        *local.provider.lock().expect("provider 锁") = Some(Arc::new(provider));
        let failed = Status::RefreshFailed {
            message: "网络错误：连接超时".to_owned(),
            kind: crate::status::RefreshFailure::Retryable,
        };
        local.set_status(failed.clone());
        let local = Arc::new(local);

        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        app.ui()
            .window()
            .set_size(slint::LogicalSize::new(1280.0, 800.0));
        app.set_home(&local.home(None).expect("首页"));
        app.set_banner(failed.banner_data());
        app.ui().show().expect("显示窗口");
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(300));
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        // 界面消息的落地要靠线程本地的 `SHELL`（`apply_message` 从它取回 Shell）。
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));
        (shell, local)
    }

    /// wiremock 上挂一条 `/Users/{user}/Views`：`status` 决定这次刷新成功还是失败。
    ///
    /// 空库列表就够了：重试走的是整库刷新（`Scope::Full`），但没有任何库要翻页，
    /// 「继续观看」那一端点的 404 在 `sync_resume_order` 里吞掉，成功路径仍然成立。
    fn mount_views(runtime: &tokio::runtime::Runtime, server: &wiremock::MockServer, status: u16) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};
        let template = if status == 200 {
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "Items": [],
                "TotalRecordCount": 0,
            }))
        } else {
            ResponseTemplate::new(status)
        };
        runtime.block_on(async {
            Mock::given(method("GET"))
                .and(path("/Users/user-retry/Views"))
                .respond_with(template)
                .mount(server)
                .await;
        });
    }

    /// 「重试」进行中的横幅文案（点下去之后立刻可读，不等任何后台任务）。
    fn retry_banner_text(shell: &Rc<super::Shell>) -> String {
        let view = shell.debug_execute(crate::debug::Command::View);
        view["banner"]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    /// 第一条 `/Views` 挂 500 且延迟 500ms，之后的都是 200：制造「旧刷新先发、后失败，
    /// 新刷新后发、先成功」的乱序。
    fn mount_slow_failure_then_success(
        runtime: &tokio::runtime::Runtime,
        server: &wiremock::MockServer,
    ) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};
        runtime.block_on(async {
            Mock::given(method("GET"))
                .and(path("/Users/user-retry/Views"))
                .respond_with(
                    ResponseTemplate::new(500).set_delay(std::time::Duration::from_millis(500)),
                )
                .up_to_n_times(1)
                .with_priority(1)
                .mount(server)
                .await;
            Mock::given(method("GET"))
                .and(path("/Users/user-retry/Views"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "Items": [],
                    "TotalRecordCount": 0,
                })))
                .with_priority(2)
                .mount(server)
                .await;
        });
    }

    /// 复审 🟡（`Status` 旁路）：刷新自己写 `Local` 状态 / 发 `Status` 也必须看代次。
    ///
    /// 场景：启动后的刷新（代次 1）还在飞时用户登录 / 切服务器（这里用重叠的第二次
    /// 刷新模拟），新的刷新（代次 2）先成功，旧刷新后失败。修复前 `failure_status`
    /// 无条件 `Local::set_status`，旧刷新的失败就沿监听器 → `UiMessage::Status` →
    /// `apply_status` 落到界面上：横幅重新点亮成失败，`Local::status()` 也退回
    /// `RefreshFailed`（搜索 / 详情 / 图片全部被当成离线）。
    #[test]
    fn a_superseded_refresh_cannot_write_its_failure_into_the_status() {
        let runtime = multi_thread_runtime();
        let mock = runtime.block_on(wiremock::MockServer::start());
        mount_slow_failure_then_success(&runtime, &mock);
        let dir = tempfile::tempdir().expect("临时目录");
        let (shell, local) = retry_shell(&dir, &mock.uri(), &runtime);
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));

        // 起点拨回在线（`retry_shell` 的起点是「刷新失败 + 重试」）。
        let connected = Status::Connected {
            server: "测试".to_owned(),
            base_url: mock.uri(),
        };
        local.set_status(connected.clone());
        shell.apply_status(connected);
        // 状态监听器：与 `run_window` 同一条广播路径（横幅就是靠它更新的）。
        let channel = Arc::clone(&shell.channel);
        local.set_status_listener(Arc::new(move |status: &Status| {
            channel.post(super::UiMessage::Status(status.clone()));
        }));

        // 旧刷新（代次 1）先发出去，它的 `/Views` 要 500ms 后才失败。
        let old_generation = local.begin_refresh();
        let status = local.status();
        let old_local = Arc::clone(&local);
        let old = shell
            .runtime
            .spawn(async move { crate::refresh::refresh(old_local, status, old_generation).await });
        // 等旧刷新的请求真的到了服务端（之后才发新的：保证 500 被它吃掉）。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let received = runtime.block_on(async {
                mock.received_requests()
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|request| request.url.path() == "/Users/user-retry/Views")
                    .count()
            });
            if received >= 1 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "旧刷新的库列表请求一直没发出去"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // 新的刷新（代次 2）此刻发起，立刻成功。
        let new_generation = local.begin_refresh();
        let status = local.status();
        let new_local = Arc::clone(&local);
        let new = shell
            .runtime
            .spawn(async move { crate::refresh::refresh(new_local, status, new_generation).await });
        let new_report = runtime.block_on(new).expect("新刷新任务");
        assert!(
            new_report.status.is_connected(),
            "前提：新刷新先成功：{:?}",
            new_report.status
        );

        // 旧刷新后失败：它的结论已经过期，一个字都不能写。
        let old_report = runtime.block_on(old).expect("旧刷新任务");
        assert!(
            matches!(old_report.status, Status::RefreshFailed { .. }),
            "前提：旧刷新确实失败了：{:?}",
            old_report.status
        );
        super::channel_drain(&shell.channel);

        assert!(
            local.status().is_connected(),
            "旧刷新的失败不能写回 Local：{:?}",
            local.status()
        );
        let view = shell.debug_execute(crate::debug::Command::View);
        assert_eq!(
            view["banner"]["visible"],
            serde_json::json!(false),
            "旧刷新的失败不能让横幅重新出现：{view}"
        );
        assert!(
            shell.state.borrow().status.is_connected(),
            "界面状态也必须是已连接：{:?}",
            shell.state.borrow().status
        );
    }

    /// 复审 R9-B 💡：点「重试」后横幅立刻变成「正在重新连接…」，动作按钮消失
    /// （再点 / 键盘 Enter 都没有触发点），刷新成功后横幅收起。
    ///
    /// 修复前：点「重试」后横幅一动不到，一直显示失败文案 +「重试」，直到 10–17 秒
    /// 后整库刷新结束才变 Connected。
    #[test]
    fn retrying_shows_reconnecting_and_hides_the_banner_when_it_succeeds() {
        let runtime = multi_thread_runtime();
        let mock = runtime.block_on(wiremock::MockServer::start());
        mount_views(&runtime, &mock, 200);
        let dir = tempfile::tempdir().expect("临时目录");
        let (shell, local) = retry_shell(&dir, &mock.uri(), &runtime);

        // 前提：起点横幅是失败文案 +「重试」。
        let before = shell.debug_execute(crate::debug::Command::View);
        assert_eq!(
            before["banner"]["visible"],
            serde_json::json!(true),
            "{before}"
        );
        assert_eq!(
            before["banner"]["action"],
            serde_json::json!("重试"),
            "{before}"
        );
        assert_eq!(before["refreshing"], serde_json::json!(false), "{before}");

        shell.retry_refresh();

        // 点下去立刻可见：文案换了、按钮没了、状态还是失败但标记为“重试在飞”。
        let during = shell.debug_execute(crate::debug::Command::View);
        assert_eq!(during["retrying"], serde_json::json!(true), "{during}");
        assert_eq!(during["refreshing"], serde_json::json!(true), "{during}");
        assert!(
            during["banner"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("正在重新连接")),
            "重试期间横幅要说明正在重连：{during}"
        );
        assert_eq!(
            during["banner"]["action"],
            serde_json::json!(""),
            "重试期间不能再点一次：{during}"
        );

        // 刷新成功 → 横幅收起、两个标志都回 false。
        drain_until(&shell, "这次重试结束", || {
            shell.refresh_in_flight.get() == 0
        });
        let after = shell.debug_execute(crate::debug::Command::View);
        assert_eq!(after["refreshing"], serde_json::json!(false), "{after}");
        assert_eq!(after["retrying"], serde_json::json!(false), "{after}");
        assert_eq!(
            after["banner"]["visible"],
            serde_json::json!(false),
            "成功之后横幅要收起：{after}"
        );
        assert!(
            local.status().is_connected(),
            "成功之后状态是已连接：{:?}",
            local.status()
        );
        let views = runtime.block_on(async { mock.received_requests().await.unwrap_or_default() });
        assert_eq!(
            views
                .iter()
                .filter(|request| request.url.path() == "/Users/user-retry/Views")
                .count(),
            1,
            "一次重试只发一次库列表请求"
        );
    }

    /// 刷新失败 → 横幅恢复失败文案和「重试」按钮（用户不用再猜该做什么）。
    #[test]
    fn a_failed_retry_restores_the_failure_banner_and_the_retry_button() {
        let runtime = multi_thread_runtime();
        let mock = runtime.block_on(wiremock::MockServer::start());
        mount_views(&runtime, &mock, 500);
        let dir = tempfile::tempdir().expect("临时目录");
        let (shell, _local) = retry_shell(&dir, &mock.uri(), &runtime);

        shell.retry_refresh();
        assert!(retry_banner_text(&shell).contains("正在重新连接"));

        drain_until(&shell, "这次重试结束", || {
            shell.refresh_in_flight.get() == 0
        });
        let after = shell.debug_execute(crate::debug::Command::View);
        assert_eq!(after["refreshing"], serde_json::json!(false), "{after}");
        assert_eq!(after["retrying"], serde_json::json!(false), "{after}");
        assert_eq!(
            after["banner"]["visible"],
            serde_json::json!(true),
            "{after}"
        );
        assert_eq!(
            after["banner"]["action"],
            serde_json::json!("重试"),
            "失败之后要能再点一次：{after}"
        );
        assert!(
            after["banner"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("服务端返回 HTTP 500")),
            "失败原因要回来（横幅以原因开头，不叠重复标题）：{after}"
        );
        assert!(
            !after["banner"]["text"]
                .as_str()
                .unwrap_or_default()
                .contains("无法刷新服务器数据"),
            "横幅不再重复「无法刷新服务器数据」这一层标题：{after}"
        );
    }

    /// 重试进行中再点一次（或键盘 Enter 落到同一个回调上）不会发起第二次刷新：
    /// wiremock 只收到一次库列表请求。修复前没有这个守卫，每次点击都再发一轮。
    #[test]
    fn retrying_twice_only_refreshes_once() {
        let runtime = multi_thread_runtime();
        let mock = runtime.block_on(wiremock::MockServer::start());
        mount_views(&runtime, &mock, 200);
        let dir = tempfile::tempdir().expect("临时目录");
        let (shell, local) = retry_shell(&dir, &mock.uri(), &runtime);

        shell.retry_refresh();
        // 第一次重试还在飞：第二次（以及键盘 Enter 的同一条回调）必须无效。
        shell.retry_refresh();
        shell.retry_refresh();

        drain_until(&shell, "这次重试结束", || {
            shell.refresh_in_flight.get() == 0
        });
        let views = runtime.block_on(async { mock.received_requests().await.unwrap_or_default() });
        assert_eq!(
            views
                .iter()
                .filter(|request| request.url.path() == "/Users/user-retry/Views")
                .count(),
            1,
            "重试进行中再点不会发第二次请求"
        );
        assert_eq!(local.refresh_generation(), 1, "只应该发起一次刷新");
    }

    /// 复审 🟡：「重试」的标记在登录成功时必须立刻清掉。
    ///
    /// 修复前 `apply_add_server` 既不清 `retrying` 也不重写横幅：用户看着「正在
    /// 重新连接…」等一个**已经作废的刷新**的完成信号（那条刷新可能永远不发，
    /// 也可能很久才回来），而新会话其实已经连上了。
    #[test]
    fn login_success_clears_the_retrying_flag_immediately() {
        let runtime = multi_thread_runtime();
        let dir = tempfile::tempdir().expect("临时目录");
        let (shell, _local) = debug_shell_on(&dir, &runtime);
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));

        // 前提：横幅是「正在重新连接…」（点过重试，那次刷新还没结束）。
        shell.retrying.set(true);
        shell.show_banner();
        assert!(
            retry_banner_text(&shell).contains("正在重新连接"),
            "前提：横幅在重连态"
        );

        shell.apply_add_server(Ok(crate::connect::ConnectedServer {
            info: server_info(),
        }));
        assert!(!shell.retrying.get(), "登录成功要立刻清掉 retrying");
        assert!(
            !retry_banner_text(&shell).contains("正在重新连接"),
            "登录成功后横幅不能再停在重连态：{}",
            retry_banner_text(&shell)
        );
        drain_until(&shell, "登录后的后台刷新结束", || {
            shell.refresh_in_flight.get() == 0
        });
    }

    /// 复审 🟡：收到 `Connected` 时也清掉 `retrying`（兜底）。
    ///
    /// 后台任务 panic 导致 `RefreshFinished` 永远不到时，`retrying` 再没人清，
    /// 横幅就永远停在「正在重新连接…」且没有动作按钮——用户既不能重试也没提示。
    #[test]
    fn a_connected_status_clears_the_retrying_flag_as_a_fallback() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let (shell, _local) = debug_shell(&dir);
        shell.retrying.set(true);
        shell.show_banner();
        assert!(retry_banner_text(&shell).contains("正在重新连接"));

        shell.apply_status(Status::Connected {
            server: "测试服务器".to_owned(),
            base_url: "http://127.0.0.1:8096".to_owned(),
        });
        assert!(!shell.retrying.get(), "收到 Connected 要清掉 retrying");
        let view = shell.debug_execute(crate::debug::Command::View);
        assert_eq!(view["retrying"], serde_json::json!(false), "{view}");
        assert_eq!(
            view["banner"]["visible"],
            serde_json::json!(false),
            "已连接时横幅要收起：{view}"
        );
        // 收起后探针里不能还留着上一句（「正在重新连接…」）：否则“横幅已消失”与
        // “横幅显示着上一句”在调试通道里分不清。
        assert_eq!(
            view["banner"]["text"],
            serde_json::json!(""),
            "横幅隐藏时文案清空：{view}"
        );
        assert_eq!(
            view["banner"]["action"],
            serde_json::json!(""),
            "横幅隐藏时动作标签同样清空：{view}"
        );
    }

    /// 代次守卫：旧那次刷新的结果晚到，不能把已经成功（横幅已收起）的界面刷回
    /// 失败态。
    ///
    /// 服务器代次管不了这种情况（同一台服务器上两次刷新重叠）；修复前
    /// `apply_refresh` 只比服务器代次，于是旧结果里带着的 `RefreshFailed` 会把横幅
    /// 重新点亮成失败 +「重试」，用户看到「刚成功又失败了」。
    #[test]
    fn a_stale_refresh_result_cannot_bring_the_failure_banner_back() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let (shell, local) = debug_shell(&dir);
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));
        shell.apply_status(Status::Connected {
            server: "测试".to_owned(),
            base_url: "http://127.0.0.1:8096".to_owned(),
        });
        assert_eq!(
            shell.debug_execute(crate::debug::Command::View)["banner"]["visible"],
            serde_json::json!(false),
            "前提：已连接时没有横幅"
        );

        // 已经有更新的一次刷新（代次 2）；下面这条是旧那次（代次 1）的失败结果。
        local.begin_refresh();
        local.begin_refresh();
        super::enqueue(
            &shell.channel.queue,
            super::UiMessage::Refreshed(Box::new(super::Refreshed {
                status: Status::RefreshFailed {
                    message: "网络错误：连接超时".to_owned(),
                    kind: crate::status::RefreshFailure::Retryable,
                },
                home: super::HomeView::default(),
                library: None,
                server_generation: local.server_generation(),
                debug_elapsed_ms: None,
                refresh_generation: 1,
            })),
        );
        super::channel_drain(&shell.channel);

        let after = shell.debug_execute(crate::debug::Command::View);
        assert_eq!(
            after["banner"]["visible"],
            serde_json::json!(false),
            "旧结果不能把横幅刷回失败态：{after}"
        );
        assert!(
            shell.state.borrow().status.is_connected(),
            "状态仍然是已连接：{:?}",
            shell.state.borrow().status
        );
    }

    /// 证书失败（`ProviderError::Tls`）重试无用：横幅只有文案，没有「重试」按钮。
    #[test]
    fn a_tls_failure_has_no_retry_button() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let (shell, _local) = debug_shell(&dir);
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));

        shell.apply_status(Status::RefreshFailed {
            message: "TLS 证书校验失败：证书不受信任（自签名或证书链不完整）".to_owned(),
            kind: crate::status::RefreshFailure::Tls,
        });
        let tls = shell.debug_execute(crate::debug::Command::View);
        assert_eq!(tls["banner"]["visible"], serde_json::json!(true), "{tls}");
        assert_eq!(
            tls["banner"]["action"],
            serde_json::json!("换地址"),
            "证书失败不给「重试」，给「换地址」：{tls}"
        );
        assert!(
            tls["banner"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("信任") && text.contains("证书")),
            "证书失败要说该做什么：{tls}"
        );

        // 对照：普通网络失败仍然有「重试」。
        shell.apply_status(Status::RefreshFailed {
            message: "网络错误：连接超时".to_owned(),
            kind: crate::status::RefreshFailure::Retryable,
        });
        let network = shell.debug_execute(crate::debug::Command::View);
        assert_eq!(
            network["banner"]["action"],
            serde_json::json!("重试"),
            "{network}"
        );
    }

    /// 💡 证书失败的横幅上「换地址」真的能点：它打开应用内的添加服务器对话框
    ///（与「重新登录」同一个 `open_add_server`），用户不用回终端换配置。
    ///
    /// 修复前证书失败的横幅没有动作按钮（`action-label` 为空，按钮不实例化），
    /// `banner.action` 目标根本不存在，用户只能看着一句“换一个受信任的地址”。
    #[test]
    fn the_tls_banner_action_opens_the_add_server_dialog() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let (shell, _local) = debug_shell(&dir);
        super::SHELL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shell)));
        super::install_callbacks(&shell);

        shell.apply_status(Status::RefreshFailed {
            message: "TLS 证书校验失败：证书不受信任（自签名或证书链不完整）".to_owned(),
            kind: crate::status::RefreshFailure::Tls,
        });
        // 目标登记要跑两轮（同 `interaction_sweep` 的 `scan`）。
        for _ in 0..2 {
            shell.app.refresh_targets();
            i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(40));
        }
        let target = shell
            .app
            .click_target("banner.action")
            .expect("「换地址」按钮要登记成可点目标");
        assert_eq!(target.label, "换地址");
        assert!(
            shell.app.ui().get_add_server_open(),
            "点「换地址」要打开添加服务器对话框"
        );
    }

    /// 复审 🟡：等帧期间 quit，对正在等的请求立刻回「界面已关闭」。
    #[test]
    fn quit_answers_a_pending_capture_immediately() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let (shell, _local) = debug_shell(&dir);
        shell.install_player_for_test();
        let (tx, rx) = std::sync::mpsc::channel();
        let immediate = shell.debug_execute_replying(
            crate::debug::Command::Capture {
                seconds: 3.0,
                path: None,
                max_first_frame: None,
            },
            Some(tx),
        );
        assert!(immediate.is_none(), "capture 要等帧：{immediate:?}");
        assert!(shell.pending_frame.borrow().is_some(), "请求已挂起");

        let quit = shell.debug_execute(crate::debug::Command::Quit);
        assert_eq!(quit["quit"], serde_json::json!(true), "{quit}");
        let reply = rx
            .recv_timeout(std::time::Duration::from_millis(500))
            .expect("quit 必须立刻回掉等帧的请求，不能等到命令超时");
        assert_eq!(reply["ok"], serde_json::json!(false), "{reply}");
        assert_eq!(reply["error"], serde_json::json!("界面已关闭"), "{reply}");
        assert!(shell.pending_frame.borrow().is_none(), "请求要出队");
    }

    /// `offline` 只在内存里换状态，关掉后恢复原状态；`log` 在没有 reload 订阅器时
    /// 明确报错（不能假装成功）。
    #[test]
    fn debug_offline_and_log_toggles_report_their_real_state() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let (shell, local) = debug_shell(&dir);
        let before = local.status();
        let enabled = shell.debug_execute(crate::debug::Command::Offline { enable: true });
        assert_eq!(enabled["ok"], serde_json::json!(true), "{enabled}");
        assert_eq!(enabled["offline"], serde_json::json!(true), "{enabled}");
        assert!(
            !local.status().is_connected(),
            "强制离线后所有联网路径都按离线处理"
        );
        let disabled = shell.debug_execute(crate::debug::Command::Offline { enable: false });
        assert_eq!(disabled["offline"], serde_json::json!(false), "{disabled}");
        assert_eq!(local.status(), before, "关掉后状态要放回去");

        let log = shell.debug_execute(crate::debug::Command::Log {
            level: "debug".to_owned(),
            target: None,
        });
        // 测试进程没有 `logging::init()`（那是二进制入口装的）：必须报错而不是静默。
        assert_eq!(log["ok"], serde_json::json!(false), "{log}");
        assert!(
            log["error"]
                .as_str()
                .is_some_and(|error| error.contains("reload")),
            "{log}"
        );
    }

    /// `play` 把剧集解析成一集再起播（旧 `--play` 的"剧集 id 进错卡"回归）。
    #[test]
    fn debug_play_resolves_a_series_to_an_episode() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        {
            let db = nova_storage::Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&server_info(), 1).expect("写服务器");
            let mut series = item("series-1", "剧集", "lib-tv");
            series.kind = MediaKind::Series;
            let mut season = item("season-1", "第 1 季", "series-1");
            season.kind = MediaKind::Season;
            season.index_number = Some(1);
            let mut episode = item("ep-1", "第 1 集", "season-1");
            episode.kind = MediaKind::Episode;
            episode.index_number = Some(1);
            episode.parent_index_number = Some(1);
            db.upsert_items(&ServerId::new("srv-a"), &[series, season, episode], 1)
                .expect("写剧集");
            db.upsert_sources(
                &ServerId::new("srv-a"),
                &[nova_core::MediaSource {
                    id: nova_core::SourceId::new("src-ep1"),
                    item_id: ItemId::new("ep-1"),
                    name: None,
                    container: None,
                    size: None,
                    bitrate: None,
                    runtime: Some(std::time::Duration::from_secs(600)),
                    streams: Vec::new(),
                }],
            )
            .expect("写播放源");
        }
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let local = Arc::new(crate::local::Local::open_with(&env, None).expect("打开本地状态"));
        assert_eq!(
            crate::debug_data::resolve_play_target(&local, "series-1")
                .expect("剧集要解析成一集")
                .0,
            "ep-1"
        );
        // 季不能直接播：明确报错，不猜。
        assert!(crate::debug_data::resolve_play_target(&local, "season-1").is_err());

        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        app.ui()
            .window()
            .set_size(slint::LogicalSize::new(1280.0, 800.0));
        app.ui().set_window_w(1280.0);
        app.ui().set_window_h(800.0);
        app.set_home(&local.home(None).expect("首页"));
        app.ui().show().expect("显示窗口");
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(300));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let shell = Rc::new(super::Shell::for_test(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
        ));
        let reply = shell.debug_execute(crate::debug::Command::Play {
            item: "series-1".to_owned(),
            source: Some("src-ep1".to_owned()),
            resume: Some(std::time::Duration::from_millis(1500)),
        });
        assert_eq!(reply["ok"], serde_json::json!(true), "{reply}");
        assert_eq!(reply["item"], serde_json::json!("ep-1"), "{reply}");
        assert_eq!(reply["resume_ms"], serde_json::json!(1500), "{reply}");
        assert_eq!(shell.app.page(), Page::Player, "起播要切到播放页");
        let view = shell.debug_execute(crate::debug::Command::View);
        assert_eq!(
            view["route"],
            serde_json::json!(format!(
                "{:?}",
                Some(Route::Player {
                    item_id: "ep-1".to_owned()
                })
            )),
            "路由里必须是那一集，不是剧集：{view}"
        );
    }

    /// `timings`：切库后能看到耗时；没有发生过的项是 null。
    #[test]
    fn debug_timings_records_the_last_library_switch() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let (shell, _local) = debug_shell(&dir);
        let empty = shell.debug_execute(crate::debug::Command::Timings);
        assert_eq!(
            empty["library_switch_ms"],
            serde_json::Value::Null,
            "{empty}"
        );
        let _ = shell.debug_execute(crate::debug::Command::Tab {
            library: "lib-movies".to_owned(),
        });
        let timings = shell.debug_execute(crate::debug::Command::Timings);
        assert_eq!(timings["ok"], serde_json::json!(true), "{timings}");
        assert!(
            timings["library_switch_ms"].as_u64().is_some(),
            "切库耗时要记下来：{timings}"
        );
    }
}
