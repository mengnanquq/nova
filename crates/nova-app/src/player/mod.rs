// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 播放页引擎接入：`nova-playback`（会话 / 进度 / 轨道）+ `nova-playback-mpv`（libmpv）+
//! Slint 的 OpenGL 渲染回调。
//!
//! # 线程模型（本模块的核心约束）
//!
//! ```text
//! Slint 主线程（winit 事件循环）                    tokio 工作线程
//! ─────────────────────────────────                 ─────────────────────────────
//! RenderingSetup  → MpvEngine::new + attach_gl      provider.stream_target()
//! BeforeRendering → engine.render(0, w, h)          provider.report_progress()
//! AfterRendering  →（请求自截时）glReadPixels
//! RenderingTeardown → engine close + drop
//! 8ms Timer       → 事件泵 / 会话 tick / 进度上报 / request_redraw
//! ```
//!
//! - **所有 GL 调用都在 Slint 主线程的 notifier 里**：`mpv_render_context_*` 必须在持有
//!   上下文的线程上调用，所以 `MpvEngine` 只被主线程碰，从不进 tokio。
//! - 网络（取直链、上报进度）在 tokio 上；结果通过 [`Message`] 回到主线程。
//! - mpv 自己的事件循环在独立线程（`nova-playback-mpv` 的 worker），主线程用 8ms 定时器
//!   把事件流泵空，**不阻塞** UI。
//! - 帧 watchdog：`MpvEngine::needs_redraw()` 为真就 `request_redraw()`，
//!   这样 Wayland 锁屏 / 窗口被遮挡导致合成器不发帧回调时画面仍然继续。

pub(crate) mod capture;
pub(crate) mod gl;
mod local_path;
pub(crate) mod metrics;
mod open;
mod server_subtitle;
mod sink;
// 本地字幕文件选取：Linux 走 XDG FileChooser portal（`zbus`）；macOS / Windows
// 走系统原生对话框（`osascript` / PowerShell 的 System.Windows.Forms）。
#[cfg(target_os = "linux")]
mod subtitle_file;
#[cfg(not(target_os = "linux"))]
#[path = "subtitle_file_native.rs"]
mod subtitle_file;
mod view;

use std::cell::RefCell;
use std::path::PathBuf;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use futures::Stream;
use nova_core::{ItemId, PlayMethod, PlaybackProgress, UserPreferences};
use nova_playback::{
    EngineDiagnostics, EngineEvent, OpenRequest, PlaybackEngine, PlaybackError, ProgressTrigger,
    Session, SessionState, SubtitleSelection, SystemClock, TrackPlan, TrackSelector, TrackSet,
    clamp_near_end, resume_position_for_item,
};
use nova_playback_mpv::{EngineOptions, GlFunctions, MpvEngine};
use nova_ui::{App, AppWindow, PlayerView};
use slint::{ComponentHandle, GraphicsAPI, RenderingState};
use tokio::runtime::Handle;

use crate::error::AppError;
use crate::local::Local;

pub(crate) use sink::ExitOutcome;

/// tick 间隔：60 fps 的视频需要 ≤16ms 的驱动；8ms 让 watchdog 与事件泵足够及时。
pub(crate) const TICK_INTERVAL: Duration = Duration::from_millis(8);

/// 界面刷新间隔（进度条 / 时间文本）。重要的状态变化会立即刷新。
const VIEW_INTERVAL: Duration = Duration::from_millis(500);

/// 这么久没有任何 `AfterRendering` 就认定合成器不再给帧回调（锁屏 / 遮挡）。
const PRESENT_STALL: Duration = Duration::from_millis(400);

/// 兜底驱动的最小间隔（`take_snapshot()` 会把整帧读回 CPU，别跑太密）。
const SNAPSHOT_INTERVAL: Duration = Duration::from_millis(16);

/// 退出时**最后**补取一次 `PlaybackInfo` 的上限。
///
/// 整条退出链路受上层 `EXIT_REPORT_TIMEOUT`（5 秒）约束，这里只花 2.5 秒，剩下的
/// 留给 `report` + `stop`：补取再快，超了 5 秒同样拿不到 `Sent`。
const EXIT_SESSION_FETCH_TIMEOUT: Duration = Duration::from_millis(2500);

/// 补取会话标识的退避等待：5s → 15s → 45s，之后每 [`SESSION_ID_RETRY_INTERVAL`] 一次。
const SESSION_ID_RETRY_STEPS: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(45),
];

/// 退避用完之后的长间隔：每 5 分钟补取一次（以前是 60 秒）。
///
/// 请求量级：起播后 65 秒内 3 次，之后每小时 12 次——一场 2 小时的片子约 26 次
/// `PlaybackInfo`（以前每 60 秒一次约 121 次，量级降到 1/5 左右）。标识一直拿不到
/// 时这些请求大概率也拿不到，没必要打得更密。
const SESSION_ID_RETRY_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// 暂停超过这个时长就停止补取（丢掉排期），恢复播放时重新开始退避。
///
/// 暂停时用户没在看、位置也不会变，补到的标识这一刻也用不上；一直每 5 分钟重试
/// 只是白打服务端。10 分钟之后停掉排期，恢复播放再从第一步（5s）重来。
const SESSION_ID_RETRY_PAUSE_LIMIT: Duration = Duration::from_secs(10 * 60);

/// 当位置贴在时长这么近以内时，就当作“已经停在片尾”。
///
/// 拖动 / 跳到 100% 时 `Session::seek` 只把位置 clamp 到时长，状态还是 `Paused`
///（引擎还没报 `Ended`，也可能永远不报：mpv 的 `eof-reached` 本来就已经是 `true`）。
/// 容差只留**一帧**（40ms）：既容得下引擎读数的尾数（体检 R9-C5 真机
/// `position_ms=6002078` vs 时长 6002079），又不会把“片尾前 200ms 暂停”或
/// 短素材在开头暂停误判成播完（那样按播放会从头重播，而不是继续播）。
const END_OF_MEDIA_TOLERANCE: Duration = Duration::from_millis(40);

/// 引擎没记下片尾位置（`eof_position == None`）时，位置至少要到时长的这个比例
/// 才认作“停在片尾”。
///
/// 正常情况下 `engine_at_eof` 用引擎记下的 `time-pos` 做位置守卫，但那个读数可能
/// 缺失（worker 连实时读 `time-pos` 都拿不到）。缺失时**不能**只看 `eof-reached`：
/// mpv 的 `eof-reached` 在用户拖回中段后可能晚好几秒才翻成 `false`，那期间的中途
/// 暂停会被当成片尾、按播放从 0 重播（R6-11 的现象）。也不能只按一帧容差贴着
/// `duration`：服务端给的 `runtime` 常比真实文件长几十毫秒到几秒，位置永远贴不到
/// `duration`，同样会把“停在真实 EOF 的暂停态”当成没播完，按播放毫无反应。
///
/// 取 90%：元数据偏长的量级是**秒**（长片占比远小于 1%），而中途暂停离片尾通常
/// 不止 10%（277s / 2900s ≈ 9.5%）。代价是很短的素材（十几秒的片头）在中段暂停也
/// 会被当成片尾，按播放从头重播——那类素材本来就接近看完，而“按了没反应”更糟。
const ENGINE_EOF_MIN_RATIO: f64 = 0.9;

/// 没有服务器时播放失败的用户可见文案。
///
/// 这段文字直接进播放页的 `error`（桌面界面），所以只说应用内的入口
/// （与 `status.rs` 的横幅同一套措辞），不让用户去终端敲命令。
const NO_SERVER_PLAYBACK: &str =
    "还没有连接服务器：先在应用内连接（Ctrl+N，或首页「连接服务器」）再播放";

/// 起播前刷新的短预算：本地缓存里**已经有播放源**时用它。
///
/// 这段是**同步阻塞起播**的。实测在真实 WAN 上的 Emby，2 秒超时会把首帧推到
/// 2.001s；400ms 足够覆盖局域网，WAN 超时就退回缓存（片子照样能播）。
const STARTUP_REFRESH_BUDGET: Duration = Duration::from_millis(400);

/// 本地缓存里**没有**播放源时的上限（10 秒）。
///
/// 这时不能按短预算就退回缓存：空缓存等于没有可播版本。真机上剧集单集第一次
/// 起播（本地从没存过这一集的 `PlaybackInfo`）就撞在这上面：400ms 一到退回空缓存，
/// 报「这个条目没有可播放的版本」；重试时后台补取已经把缓存填上，所以看起来
/// “重试就好了”。宁可多等一会儿，也要拿到服务器的明确答复（有版本 / 没版本）。
const STARTUP_REFRESH_NO_SOURCE_BUDGET: Duration = Duration::from_secs(10);

/// 本地无源、服务器说这条没有可播放版本时的文案（与 `pick_source` 失败同一句）。
const NO_PLAYABLE_SOURCE_MESSAGE: &str = "这个条目没有可播放的版本：确认服务端上文件还在";

/// 本地无源、起播前向服务器取播放信息**失败**（网络 / 服务端错误）时的文案。
///
/// 与上一条区分开：这里服务端可能只是暂时不可达，重试有意义。
const STARTUP_REFRESH_FAILED_MESSAGE: &str =
    "起播前向服务器取播放信息失败：服务器或网络没有响应，稍后重试";

/// 本地无源、起播前向服务器取播放信息**超时**（[`STARTUP_REFRESH_NO_SOURCE_BUDGET`]）
/// 时的文案。
const STARTUP_REFRESH_TIMEOUT_MESSAGE: &str =
    "起播前向服务器取播放信息超时（10 秒没有回应）：服务器没有响应，稍后重试";

/// 起播前刷新没成功的原因（决定退回缓存还是直接报错）。
#[derive(Clone, Copy, Debug)]
enum RefreshMiss {
    /// 请求失败（网络 / 服务端错误）。
    Failed,
    /// 到了预算上限还没回来。
    Timeout,
}

/// 起播前刷新的结果。
enum StartupRefresh {
    /// 拿到服务器最新的条目 + 资源（非空）+ 本会话标识。
    Refreshed(
        nova_core::MediaItem,
        Vec<nova_core::MediaSource>,
        Option<String>,
    ),
    /// 用本地缓存的资源起播（服务器没刷到 / 没有 provider）。`session` 是服务器
    /// 回了条目但没给资源时顺带拿到的标识。
    Cached(
        nova_core::MediaItem,
        Vec<nova_core::MediaSource>,
        Option<String>,
    ),
    /// 本地和服务器都没有可播版本：起播失败，文案已经区分过原因。
    Unavailable(&'static str),
}

/// 后台 → 主线程的播放消息。
pub(crate) enum Message {
    /// 取直链完成（或失败）。
    OpenReady {
        /// 用来丢弃过期的请求（用户已经换了条目）。
        generation: u64,
        /// `OpenRequest` 或失败原因。
        request: Result<Box<OpenRequest>, OpenFailure>,
    },
    /// 「加载外挂字幕…」的文件选择回执（取消 / 失败 / 选中的本地路径）。
    SubtitleFilePicked {
        /// 发起选择时的代数（见 [`Player::subtitle_pick_seq`]）：过期回执整条丢掉。
        generation: u64,
        /// 选择的结局。
        outcome: subtitle_file::PickOutcome,
    },
    /// 服务端外挂字幕取回 / 落盘完成（或失败）。
    SubtitleReady {
        /// 会话代号：用户已经换片 / 退出时丢弃。
        generation: u64,
        /// 选择代号：用户又点了别的字幕时丢弃。
        seq: u64,
        /// 服务端流序号（不是菜单编号）。
        stream_index: u32,
        /// 临时文件或静态失败原因。
        result: Result<server_subtitle::ServerSubtitleFile, String>,
    },
}

/// 取直链失败的原因。
///
/// 保留 [`nova_provider::ProviderError`] 而不是当场转成文案：界面文案会随产品调整，
/// 调用方 / 测试要按**错误码**（`NoToken` / `Unauthorized` / `NotFound` …）判定，
/// 匹配字符串等于把文案钉死在测试里。
#[derive(Debug)]
pub(crate) enum OpenFailure {
    /// provider 返回的错误（没有令牌 / 未授权 / 找不到 / 网络）。
    Provider(nova_provider::ProviderError),
}

impl OpenFailure {
    /// 给界面看的文案。
    fn text(&self) -> String {
        match self {
            Self::Provider(error) => player_error_text(error),
        }
    }
}

/// 后台 → 主线程的投递函数（`Send`：它只把消息塞进跨线程队列并唤醒事件循环）。
pub(crate) type Post = Arc<dyn Fn(Message) + Send + Sync>;

/// 与渲染 notifier 共享的 GL / 引擎状态。
///
/// 只在主线程访问（`Rc<RefCell<_>>`）；notifier 与定时器都用 `try_borrow_mut`。
pub(crate) struct Host {
    /// 不出声（`ao=null`）：测试装配用，真实窗口永远是 `false`。
    silent: bool,
    /// 播放页是否在前台。
    ///
    /// **必须**用它门控 `before_rendering`：mpv 是画进窗口 back buffer 的，
    /// 首页若也照常渲染，整窗会被 mpv 的空白画面盖掉——表现为"没有主页、没有搜索框"。
    player_active: bool,
    engine: Option<MpvEngine>,
    gl: Option<GlFunctions>,
    readback: Option<gl::Readback>,
    /// `RenderingSetup` 失败的原因（界面读一次就清掉）。
    setup_error: Option<String>,
    /// 渲染路径上产生的事件（错误等），交给 tick 统一处理。
    events: Vec<EngineEvent>,
    /// 当前交给 Slint 的视频纹理包装。
    frame_image: Option<slint::Image>,
    texture_serial: u64,
    /// 累计渲染进纹理的帧数。
    frames: u64,
    /// 上一次 `BeforeRendering` 的窗口物理尺寸。
    window: (u32, u32),
    /// 已经渲染过至少一帧（说明纹理可用）。
    drew: bool,
    /// 待执行的 open（UI 线程填，tick 消费）。
    pending_open: Option<OpenRequest>,
    /// 捕获：下一次 `AfterRendering` 做回读。
    capture_requested: bool,
    /// 捕获：回读结果。
    shot: Option<gl::Frame>,
    /// 捕获：回读失败原因。
    shot_error: Option<String>,
    /// 上一次 `AfterRendering` 的时刻（判断合成器还在不在给帧回调）。
    last_present: Option<Instant>,
    /// 测试：实际交给引擎的字幕上抬量（百分比）序列。
    #[cfg(test)]
    subtitle_margins: Vec<i64>,
    /// 测试：模拟引擎报告的 `eof-reached`（测试装配里没有 mpv）。
    #[cfg(test)]
    engine_eof: Option<bool>,
    /// 测试：模拟引擎记下的片尾位置（`MpvEngine::eof_position`）。
    #[cfg(test)]
    engine_eof_position: Option<Duration>,
    /// 测试：用假的引擎指标替换真引擎（脱敏用例要能在指标里塞一条带 `api_key`
    /// 的地址；测试装配里没有 mpv）。
    #[cfg(test)]
    engine_metrics: Option<nova_playback_mpv::EngineMetrics>,
    /// 测试：与引擎 / 上报打交道的动作序列（`"pause"` / `"open:<url>"`）。
    ///
    /// 换片必须**先**停旧引擎、**再**上报进度：顺序错了用户就会听到两路声音，
    /// 或者界面被阻塞式补发卡住。测试 sink（`TracingSink`）往同一个 log 里写
    /// `"report:<secs>"` / `"stop:<secs>"`，才能断言两者之间的先后。
    #[cfg(test)]
    trace: Arc<std::sync::Mutex<Vec<String>>>,
}

impl Host {
    /// 新建（还没有引擎；`RenderingSetup` 里才建）。
    pub(crate) fn new(silent: bool) -> Self {
        Self {
            silent,
            player_active: false,
            engine: None,
            gl: None,
            readback: None,
            setup_error: None,
            events: Vec::new(),
            frame_image: None,
            texture_serial: 0,
            frames: 0,
            window: (0, 0),
            drew: false,
            pending_open: None,
            capture_requested: false,
            shot: None,
            shot_error: None,
            last_present: None,
            #[cfg(test)]
            subtitle_margins: Vec::new(),
            #[cfg(test)]
            engine_eof: None,
            #[cfg(test)]
            engine_eof_position: None,
            #[cfg(test)]
            engine_metrics: None,
            #[cfg(test)]
            trace: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    /// 播放页进场/退场（由界面路由调用）。退出时同时清掉帧纹理，
    /// 否则返回首页后仍会显示最后一帧视频。
    pub(crate) fn set_player_active(&mut self, active: bool) {
        if self.player_active == active {
            return;
        }
        self.player_active = active;
        if !active {
            self.frame_image = None;
            self.drew = false;
        }
    }

    /// `RenderingSetup`：GL 上下文刚建好（current）。
    ///
    /// 在这里建 mpv 引擎并接入 GL。`attach_gl` 会把 DRM render node 交给 mpv——
    /// 这是 `hwdec=vaapi` 零拷贝生效的前提（ADR-0001 坑 1）。
    fn setup(&mut self, api: &GraphicsAPI<'_>) {
        if self.engine.is_some() {
            return;
        }
        let gl = match GlFunctions::from_slint_api(api) {
            Ok(gl) => gl,
            Err(error) => {
                self.setup_error = Some(error.hint().to_owned());
                tracing::warn!(%error, raw = ?error.raw_message(), "无法从 Slint 装载 GL 入口点");
                return;
            }
        };
        if let slint::GraphicsAPI::NativeOpenGL { get_proc_address } = api {
            // 回读入口点单独解析（Slint 不提供 glReadPixels）。
            self.readback = gl::Readback::load(*get_proc_address);
        }
        let options = if self.silent {
            // 不出声（`ao=null`），并把 mpv 的日志开到 info，起播失败时能看清原因。
            EngineOptions::new()
                .audio_output("null")
                .log_level("info")
                // 吞吐测量：不阻塞到目标显示时间（否则每帧固定占一个显示间隔，
                // 兜底驱动路径 18ms/帧的渲染节奏会把 60fps 素材挤掉几帧）。
                .block_for_target_time(false)
        } else {
            EngineOptions::new()
        };
        let mut engine = match MpvEngine::new(options) {
            Ok(engine) => engine,
            Err(error) => {
                self.setup_error = Some(error.hint().to_owned());
                tracing::warn!(%error, raw = ?error.raw_message(), "创建 mpv 引擎失败");
                return;
            }
        };
        if let Err(error) = engine.attach_gl(gl) {
            self.setup_error = Some(error.hint().to_owned());
            tracing::warn!(%error, raw = ?error.raw_message(), "mpv 接入 GL 失败");
            return;
        }
        tracing::info!(hwdec = %engine.diagnostics().requested_hwdec.clone().unwrap_or_default(), "mpv 引擎已接入 GL");
        self.gl = Some(gl);
        self.engine = Some(engine);
    }

    /// `BeforeRendering`：把 mpv 的新帧渲染进它自己的纹理。
    ///
    /// 注意 `render` 会阻塞到目标显示时间（A/V 同步的正确做法），所以每帧最多占一个
    /// 显示间隔；没有新帧时它立刻返回。
    fn before_rendering(&mut self, window: (u32, u32)) {
        self.window = window;
        // 不在播放页就什么都不画：mpv 的渲染目标是窗口 back buffer，
        // 无条件渲染会把首页/详情页整屏覆盖成 mpv 的空白画面。
        if !self.player_active {
            return;
        }
        let Some(engine) = self.engine.as_mut() else {
            return;
        };
        if window.0 == 0 || window.1 == 0 {
            return;
        }
        match engine.render(0, window.0, window.1) {
            Ok(true) => {
                self.frames = self.frames.saturating_add(1);
                self.drew = true;
                tracing::trace!(frames = self.frames, "渲染了一帧");
            }
            Ok(false) => {}
            Err(error) => self.events.push(EngineEvent::Error(error)),
        }
    }

    /// `AfterRendering`：Slint 已经把整帧画进 back buffer。请求自截时在这里回读。
    fn after_rendering(&mut self) {
        self.last_present = Some(Instant::now());
        if !self.capture_requested || self.shot.is_some() {
            return;
        }
        self.capture_requested = false;
        let Some(readback) = self.readback else {
            self.shot_error =
                Some("当前渲染后端不提供 glReadPixels（需要 OpenGL 后端）".to_owned());
            return;
        };
        if self.window.0 == 0 || self.window.1 == 0 {
            self.shot_error = Some("窗口尺寸为 0，无法回读".to_owned());
            return;
        }
        match readback.read(self.window.0, self.window.1) {
            Ok(frame) => {
                tracing::info!(
                    width = frame.width,
                    height = frame.height,
                    mean = frame.stats.mean_luma,
                    variance = frame.stats.variance,
                    "回读窗口 back buffer"
                );
                self.shot = Some(frame);
            }
            Err(error) => self.shot_error = Some(error),
        }
    }

    /// `RenderingTeardown`：上下文仍然 current，先关引擎再放句柄。
    fn teardown(&mut self) {
        self.frame_image = None;
        self.readback = None;
        self.gl = None;
        // `MpvEngine::drop` 会先释放 render context（要求上下文 current），再销毁 core。
        self.engine = None;
    }

    /// 把引擎纹理包成 Slint 的 `Image`（纹理重建过才重做）。
    fn refresh_frame_image(&mut self) -> bool {
        let Some((serial, texture)) = self
            .engine
            .as_ref()
            .map(|engine| (engine.texture_serial(), engine.texture()))
        else {
            return false;
        };
        if serial == self.texture_serial && self.frame_image.is_some() {
            return false;
        }
        let Some((texture, width, height)) = texture else {
            return false;
        };
        match borrowed_texture(texture, width, height) {
            Some(image) => {
                self.frame_image = Some(image);
                self.texture_serial = serial;
                true
            }
            None => false,
        }
    }

    /// 当前帧图（给 `PlayerView` 用）。
    fn frame_image(&self) -> Option<slint::Image> {
        self.frame_image.clone()
    }

    /// 视频尺寸（`texture()` 里有，用于诊断行）。
    fn video_size(&self) -> Option<(u32, u32)> {
        let (_, width, height) = self.engine.as_ref()?.texture()?;
        Some((width, height))
    }

    /// 测试：已下发给引擎的字幕上抬量（百分比）序列。
    #[cfg(test)]
    pub(crate) fn subtitle_margins_for_test(&self) -> Vec<i64> {
        self.subtitle_margins.clone()
    }

    /// 引擎是否已经到达片尾（mpv 的 `eof-reached`，实时状态）。
    ///
    /// `None` = 没有引擎 / 引擎还没报过。界面宿主拿它给 [`Player::at_end_of_media`]
    /// 做不依赖元数据时长的兜底（复审 🟡2）。
    fn eof_reached(&self) -> Option<bool> {
        #[cfg(test)]
        if let Some(reached) = self.engine_eof {
            return Some(reached);
        }
        self.engine.as_ref().map(MpvEngine::eof_reached)
    }

    /// 引擎记下的片尾位置（`eof-reached` 翻成 `true` 那一刻的 `time-pos`）。
    ///
    /// `None` = 没到过片尾 / 已经离开片尾。界面拿它确认“引擎报的 EOF 是不是已经
    /// 被用户拖走了”（`eof-reached=false` 可能要好几秒才到，网络流上尤其明显）。
    fn eof_position(&self) -> Option<Duration> {
        #[cfg(test)]
        if self.engine_eof_position.is_some() {
            return self.engine_eof_position;
        }
        self.engine.as_ref().and_then(MpvEngine::eof_position)
    }

    /// 测试：假装引擎已经（或没有）报到片尾，`position` 是它记下的片尾位置。
    #[cfg(test)]
    fn set_engine_eof_for_test(&mut self, reached: bool, position: Option<Duration>) {
        self.engine_eof = Some(reached);
        self.engine_eof_position = if reached { position } else { None };
    }

    fn diagnostics(&self) -> Option<EngineDiagnostics> {
        self.engine.as_ref().map(MpvEngine::diagnostics)
    }

    /// 运行期量化指标（调试通道 `metrics` / `capture`）。
    fn engine_metrics(&self) -> Option<nova_playback_mpv::EngineMetrics> {
        #[cfg(test)]
        if let Some(metrics) = &self.engine_metrics {
            return Some(metrics.clone());
        }
        self.engine.as_ref().map(MpvEngine::metrics)
    }

    /// 测试：注入假的引擎指标（调试通道脱敏用例用，见 `player/metrics.rs`）。
    #[cfg(test)]
    pub(crate) fn set_engine_metrics_for_test(
        &mut self,
        metrics: nova_playback_mpv::EngineMetrics,
    ) {
        self.engine_metrics = Some(metrics);
    }

    /// 累计渲染进纹理的帧数（帧率 = 帧数 / 首帧以来的墙钟时间）。
    fn rendered_frames(&self) -> u64 {
        self.frames
    }

    /// 新会话开始：渲染帧数归零。
    ///
    /// 以前它是进程级累计值（只在 `Host::new` 里是 0），于是**第二部片**的
    /// `metrics.fps` = 两部的帧数 / 本部的首帧时长，看着像"播放器帧率飙升"；
    /// `capture` 的 `frames` 也会带着上一部片的量。帧率只对**本次会话**有意义。
    fn reset_rendered_frames(&mut self) {
        self.frames = 0;
    }

    /// 测试：把渲染帧数摆成某个值（验证会话开始会归零）。
    #[cfg(test)]
    pub(crate) fn set_rendered_frames_for_test(&mut self, frames: u64) {
        self.frames = frames;
    }

    fn needs_redraw(&self) -> bool {
        self.engine
            .as_ref()
            .map(MpvEngine::needs_redraw)
            .unwrap_or(false)
    }

    /// 泵空引擎事件流（非阻塞：没有事件时立刻返回）。
    fn drain_events(&mut self) -> Vec<EngineEvent> {
        let Some(engine) = self.engine.as_mut() else {
            return std::mem::take(&mut self.events);
        };
        let mut drained = drain_stream(engine.events());
        drained.append(&mut self.events);
        drained
    }

    /// 测试注入：把一条引擎事件排进待处理队列。
    ///
    /// 真实路径上这些事件来自 `drain_stream(engine.events())`；测试里没有 mpv，
    /// 但 `pump_events` 对它们的处理（代次门、会话门）是一致的。
    #[cfg(test)]
    fn push_event(&mut self, event: EngineEvent) {
        self.events.push(event);
    }

    /// 如果引擎已接入并且有排队的 open，就现在发起。
    fn try_open(&mut self, runtime: &Handle) -> Option<Result<(), PlaybackError>> {
        let engine = self.engine.as_mut()?;
        let request = self.pending_open.take()?;
        tracing::info!(?request, "发起播放");
        Some(runtime.block_on(engine.open(request)))
    }

    fn enqueue_open(&mut self, request: OpenRequest) {
        #[cfg(test)]
        self.trace_push(format!("open:{}", request.url));
        self.pending_open = Some(request);
    }

    /// 测试：往共享 trace 里记一笔（与测试 sink 的 `report` / `stop` 同一条时间线）。
    #[cfg(test)]
    fn trace_push(&self, entry: String) {
        self.trace
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(entry);
    }

    fn play(&mut self, runtime: &Handle) {
        #[cfg(test)]
        self.trace_push("play".to_owned());
        if let Some(engine) = self.engine.as_mut()
            && let Err(error) = runtime.block_on(engine.play())
        {
            tracing::warn!(%error, "engine.play 失败");
        }
    }

    fn pause(&mut self, runtime: &Handle) {
        #[cfg(test)]
        self.trace_push("pause".to_owned());
        if let Some(engine) = self.engine.as_mut()
            && let Err(error) = runtime.block_on(engine.pause())
        {
            tracing::warn!(%error, "engine.pause 失败");
        }
    }

    fn seek(&mut self, runtime: &Handle, position: Duration) {
        #[cfg(test)]
        self.trace_push(format!("seek:{}", position.as_secs()));
        if let Some(engine) = self.engine.as_mut()
            && let Err(error) = runtime.block_on(engine.seek(position))
        {
            tracing::warn!(%error, "engine.seek 失败");
        }
    }

    fn set_volume(&mut self, runtime: &Handle, volume: f32) {
        if let Some(engine) = self.engine.as_mut()
            && let Err(error) = runtime.block_on(engine.set_volume(volume))
        {
            tracing::warn!(%error, "engine.set_volume 失败");
        }
    }

    fn set_muted(&mut self, runtime: &Handle, muted: bool) {
        if let Some(engine) = self.engine.as_mut()
            && let Err(error) = runtime.block_on(engine.set_muted(muted))
        {
            tracing::warn!(%error, "engine.set_muted 失败");
        }
    }

    /// 字幕延迟（秒，可为负）：`sub-delay`。
    fn set_subtitle_delay(&mut self, _runtime: &Handle, seconds: f64) {
        if let Some(engine) = self.engine.as_mut()
            && let Err(error) = engine.set_subtitle_delay_seconds(seconds)
        {
            tracing::warn!(%error, "engine.set_subtitle_delay_seconds 失败");
        }
    }

    /// 字幕安全区：把字幕抬到控制层上方。
    ///
    /// 传入的 `lift_percent` 是**屏幕高度的百分比**（0 = 原位）。窗口像素 → 百分比的
    /// 换算在 [`Player::set_subtitle_margin`] 里做（那里才知道窗口高度）；
    /// mpv 那边只有百分比属性（`sub-pos`）真的能抬动 ASS 字幕。
    fn set_subtitle_margin(&mut self, runtime: &Handle, lift_percent: i64) {
        #[cfg(test)]
        self.subtitle_margins.push(lift_percent);
        if let Some(engine) = self.engine.as_mut()
            && let Err(error) = runtime.block_on(engine.set_subtitle_margin(lift_percent))
        {
            tracing::warn!(%error, "engine.set_subtitle_margin 失败");
        }
    }

    fn set_rate(&mut self, runtime: &Handle, rate: f32) {
        if let Some(engine) = self.engine.as_mut()
            && let Err(error) = runtime.block_on(engine.set_rate(rate))
        {
            tracing::warn!(%error, "engine.set_rate 失败");
        }
    }

    fn select_audio(&mut self, runtime: &Handle, index: u32) {
        if let Some(engine) = self.engine.as_mut()
            && let Err(error) = runtime.block_on(engine.select_audio(index))
        {
            tracing::warn!(%error, "engine.select_audio 失败");
        }
    }

    fn select_subtitle(&mut self, runtime: &Handle, selection: SubtitleSelection) {
        #[cfg(test)]
        self.trace_push(match &selection {
            SubtitleSelection::Off => "subtitle:off".to_owned(),
            SubtitleSelection::Track(index) => format!("subtitle:track:{index}"),
            // 只记"外挂"，不记路径（测试断言路径走 `Player::selected_subtitle`）。
            SubtitleSelection::External { .. } => "subtitle:external".to_owned(),
        });
        if let Some(engine) = self.engine.as_mut()
            && let Err(error) = runtime.block_on(engine.select_subtitle(selection))
        {
            tracing::warn!(%error, "engine.select_subtitle 失败");
        }
    }

    /// 请求一次回读（下一次 `AfterRendering` 执行）。
    pub(crate) fn request_capture(&mut self) {
        if self.capture_requested || self.shot.is_some() {
            return;
        }
        self.capture_requested = true;
    }

    pub(crate) fn take_shot(&mut self) -> Option<(gl::Frame, Option<String>)> {
        let error = self.shot_error.take();
        match self.shot.take() {
            Some(frame) => Some((frame, error)),
            None => error.map(|error| {
                (
                    gl::Frame {
                        width: 0,
                        height: 0,
                        rgba: Vec::new(),
                        stats: gl::PixelStats::default(),
                    },
                    Some(error),
                )
            }),
        }
    }

    /// 合成器已经不再给帧回调（Wayland 锁屏 / 窗口被遮挡时的实测行为）。
    ///
    /// `docs`+`spikes/slint-mpv-gl/FINDINGS.md` §5.5：会话锁屏后 winit 收不到
    /// `wl_surface.frame`，`request_redraw()` 变成空操作，Slint 只渲染过一帧。
    fn presenter_stalled(&self) -> bool {
        self.last_present
            .map(|at| at.elapsed() >= PRESENT_STALL)
            .unwrap_or(false)
    }

    /// 是否有回读在路上（请求了还没拿到 / 已拿到但还没被取走）。
    fn capture_waiting(&self) -> bool {
        self.capture_requested || self.shot.is_some()
    }

    /// 合成器帧回调的最近时刻（快照兜底驱动期间要被还原，否则自己把自己骗过去）。
    fn present_marker(&self) -> Option<Instant> {
        self.last_present
    }

    fn restore_present(&mut self, marker: Option<Instant>) {
        self.last_present = marker;
    }

    fn take_setup_error(&mut self) -> Option<String> {
        self.setup_error.take()
    }
}

/// 把 `BorrowedOpenGLTextureBuilder` 的纹理包成 `slint::Image`。
///
/// Slint 的这个构造函数在库内部是 `unsafe`：它要求纹理由**当前 GL 上下文**创建，
/// 并且生命周期覆盖 Slint 使用它的整段时间。两个条件都由本模块保证：
///
/// 1. 纹理来自同一个 `RenderingSetup` 里 `attach_gl` 的上下文；
/// 2. 纹理由 `MpvEngine` 持有，引擎只在 `RenderingTeardown` 里释放（那时 Slint 已经
///    不再合成任何东西了）。
#[allow(unsafe_code)]
fn borrowed_texture(texture: u32, width: u32, height: u32) -> Option<slint::Image> {
    let texture = std::num::NonZeroU32::new(texture)?;
    let size = i_slint_core::graphics::IntSize::new(width, height);
    // SAFETY: 见函数文档——纹理与当前上下文同源，且引擎的存活期覆盖所有使用点。
    Some(unsafe {
        slint::BorrowedOpenGLTextureBuilder::new_gl_2d_rgba_texture(texture, size)
            // 实测结论（同一个 FBO 用两条路径交叉验证）：
            // - 回读路径（`player/gl.rs` 里把行序反转后写 PNG）得到的是**正立**画面；
            // - 交给 Slint 时声明 `BottomLeft` 的快照是**上下颠倒**的（字幕倒着）。
            // 说明 mpv 在 `FLIP_Y = 0` 下写进 FBO 的纹理第 0 行就是画面顶部，
            // 且 `BorrowedOpenGLTextureOrigin` 描述的是"图像数据的原点在哪个角"，
            // 传 `BottomLeft` 会让 Slint 再翻一次。故必须用 `TopLeft`。
            .origin(slint::BorrowedOpenGLTextureOrigin::TopLeft)
            .build()
    })
}

/// 把引擎事件流泵空（`poll_next` + noop waker：不注册、不 await）。
fn drain_stream(stream: &mut (dyn Stream<Item = EngineEvent> + Unpin + Send)) -> Vec<EngineEvent> {
    let waker: &Waker = Waker::noop();
    let mut context = Context::from_waker(waker);
    let mut pinned = Pin::new(stream);
    let mut events = Vec::new();
    while let Poll::Ready(Some(event)) = pinned.as_mut().poll_next(&mut context) {
        events.push(event);
    }
    events
}

/// 安装 Slint 的渲染 notifier（每个窗口一次）。
pub(crate) fn install_notifier(
    window: &slint::Window,
    host: &Rc<RefCell<Host>>,
    ui: slint::Weak<AppWindow>,
) -> Result<(), crate::error::AppError> {
    let host = Rc::clone(host);
    window
        .set_rendering_notifier(move |state, api| {
            let Ok(mut host) = host.try_borrow_mut() else {
                tracing::warn!("渲染回调重入：跳过这一帧");
                return;
            };
            tracing::trace!(?state, "渲染回调");
            match state {
                RenderingState::RenderingSetup => host.setup(api),
                RenderingState::BeforeRendering => {
                    let size = ui
                        .upgrade()
                        .map(|ui| ui.window().size())
                        .unwrap_or_else(|| slint::PhysicalSize::new(0, 0));
                    host.before_rendering((size.width, size.height));
                }
                RenderingState::AfterRendering => host.after_rendering(),
                RenderingState::RenderingTeardown => host.teardown(),
                _ => {}
            }
        })
        .map_err(|error| AppError::Playback(format!("安装渲染回调失败：{error}")))
}

/// 结束会话时的收尾方式（[`Player::end_session`]）。
///
/// 两者的区别只在**要不要把 `Exit` 的完成信号交给调用方**：换片一秒都不能停，
/// 离开播放页则把它交给后台任务等待（界面线程不阻塞）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionEnd {
    /// 换片：引擎先停，进度交给 worker 异步补发。
    Switch,
    /// 离开播放页：提交 `Exit` 并把完成信号交给后台任务。
    Exit,
}

/// 播放页控制器（主线程；持有会话、进度上报与界面视图）。
/// 自动重连次数上限（0.5+1+2+4+8 秒退避，合计约 15 秒）。
const MAX_AUTO_RETRY: u32 = 5;

/// 起播阶段网络进度日志的最小间隔（`Opening` / `Buffering` 时每 2 秒最多一条）。
const NET_LOG_INTERVAL: Duration = Duration::from_secs(2);

pub(crate) struct Player {
    app: Rc<App>,
    local: Arc<Local>,
    runtime: Handle,
    host: Rc<RefCell<Host>>,
    progress: sink::Progress,
    selector: TrackSelector,
    session: Session,
    prefs: UserPreferences,
    /// 自动重连：已尝试次数与下一次尝试的时间点。
    ///
    /// 断线在家庭网络里是常态（Wi-Fi 切换、NAS 重启、笔记本合盖），
    /// 一次抖动就弹错误卡让用户手点重试是很糟的体验。
    auto_retry: u32,
    retry_at: Option<std::time::Instant>,
    /// 本次会话拿到的请求（重试用）。
    request: Option<OpenRequest>,
    /// 当前条目 / 资源。
    target: Option<Target>,
    /// 待播放的条目 / 资源（取直链期间就有）。
    pending: Option<Target>,
    /// 最后一次起播目标的快照（条目 + 版本），取直链之前就记下。
    ///
    /// 重试必须能用它重跑一遍 [`Player::begin`]：取直链失败的路径会把
    /// `request` / `pending` / `target` 全部清空，没有快照时错误卡上的「重试」
    /// 会静默地什么都不做（点了没反应）。
    last_start: Option<StartPoint>,
    /// 引擎枚举出的轨道（`TracksChanged` 之前用服务端资源的兜底）。
    tracks: TrackSet,
    selected_audio: Option<u32>,
    selected_subtitle: SubtitleSelection,
    /// 当前资源里的服务端外挂字幕轨（菜单项与取回时用）。
    ///
    /// 与 `tracks` 分开：它们的 `index` 属于服务端流编号，不是 mpv 的 `sid`。
    server_subtitles: Vec<nova_core::MediaStream>,
    /// 当前选中的服务端外挂轨（服务端流序号）。
    selected_server_subtitle: Option<u32>,
    /// 已经落盘的当前服务端外挂字幕；`Drop` 会删掉临时目录。
    server_subtitle_file: Option<server_subtitle::ServerSubtitleFile>,
    /// 正在取回的请求（`seq` 用来丢弃过期结果）。
    server_subtitle_fetch: Option<ServerSubtitleFetch>,
    /// 字幕选择代号：每次点菜单 / 换片 / 退出都递增。
    server_subtitle_seq: u64,
    /// 起播失败 / 无服务器等界面错误（不是会话状态机给的）。
    error: Option<String>,
    /// 取直链的代数（丢弃过期结果）。
    generation: u64,
    /// 播放会话代号：每次 [`Player::begin`] 递增，随每条 [`PlaybackProgress`] 上报。
    ///
    /// 上报器与 sink 靠它区分"同一部片重播"与"同一个会话"；有它才能保证重播时
    /// 队列里上一会话的待发项不把新会话的第一条上报吞掉，补发旧 `Exit` 时也不会
    /// 给已经 `stop` 的会话再发一次 `Started`。
    session_seq: u64,
    /// **本会话**的服务端会话标识（`PlaybackInfo` 给的 `PlaySessionId`）。
    ///
    /// 在起播前那次 `PlaybackInfo` 成功返回的那一刻记下来（[`Player::refresh_before_play`]），
    /// 由 [`Player::build_progress_at`] 写进每条进度。不能依赖 provider 的
    /// "条目最近一次"映射：同一部片重播（或任何一次再取 `PlaybackInfo`）都会把
    /// 条目上的记录覆盖成别人的标识。
    ///
    /// `None` 表示**不知道**（起播前刷新超时 / 失败，或 `PlaybackInfo` 本来就没给
    /// 标识）。这时绝不拿条目上的旧标识顶替（见 [`Player::awaiting_session_id`]），也不发
    /// 任何实时进度；由后台补取（可重试）的那几次 `PlaybackInfo` 把新标识填进来。
    play_session_id: Option<String>,
    /// 起播前刷新超时 / 失败 / 服务端没给标识后，后台补取 `PlaybackInfo` 的结果。
    ///
    /// 为什么补取而不是拿条目上的“最近一次”顶替：那个标识属于**上一次** `PlaybackInfo`，
    /// 服务端还认不认它没有任何已验证的依据。补取得到的是一次**新的** `PlaybackInfo` 的
    /// 标识，与正常起播路径同源。一次没取到不算完：按退避（[`SessionIdRetry`]）继续取，
    /// 直到拿到标识或会话结束。结果到达之前本会话不上报实时进度
    /// （[`Player::awaiting_session_id`]）；退出时由
    /// [`Player::spawn_exit_session_fetch`] 再补最后一次。
    id_refresh: Option<tokio::sync::oneshot::Receiver<Option<String>>>,
    /// 本会话的服务端会话标识还在路上（`id_refresh` 已发出但结果未到 / 没有结果
    /// / 正在等下一次补取）。
    ///
    /// `true` 时实时进度一律不提交：没有标识的上报服务端会丢掉（实测），带旧标识
    /// 则是碰运气——两者都不做。
    awaiting_session_id: bool,
    /// 播放期间补取会话标识的退避排期（`awaiting_session_id` 时才有意义）。
    ///
    /// 一次没取到不算完：服务端偶尔失败 / 第一次没给标识，后面再取通常就有了。
    /// 会话结束（退出 / 换片）后由 [`Player::clear_session_id_refresh`] 清掉，
    /// 所以结束之后不会再发请求。
    id_retry: SessionIdRetry,
    /// 测试：替换 [`Local::provider_dyn`]。
    ///
    /// 真 provider 的会话标识只能从网络拿到（`PlaybackInfo`），player 级用例用假
    /// provider 才能确定地给出"起播 / 详情刷新 / 重播各一个标识"。
    #[cfg(test)]
    provider: Option<Arc<dyn nova_provider::MediaProvider>>,
    /// 首帧是否已经到过。
    saw_first_frame: bool,
    /// 首帧那一拍的位置（`advance` 的基准；`None` = 还没出画 / 新会话已复位）。
    first_frame_position: Option<Duration>,
    /// 首帧那一拍的墙钟时刻（帧率的分母）。
    first_frame_at: Option<Instant>,
    /// 起播阶段网络进度日志的节流时刻（`Opening` / `Buffering` 时每 2 秒最多一条）。
    last_net_log: Option<Instant>,
    /// 上一次 `session_ticks` 看到的会话状态（用来认“暂停 / 缓冲 → 播放”的边沿）。
    last_session_state: SessionState,
    /// 恢复播放的放行还没用掉（见 [`sink::Progress::release_tick`]）。
    ///
    /// 留到真能上报的那一拍再用：缓冲恢复但本次打开还没出画面时 `build_progress`
    /// 给 `None`，这一拍不能上报 `Progress@0`（见 `Session::reportable_position`）。
    tick_release: bool,
    /// 取直链结果的投递入口（`retry` 重走准备流程时用）。
    post: Option<Post>,
    last_push: Instant,
    /// 状态变化需要立刻推界面。
    dirty: bool,
    /// 待提交给界面的视图（见 [`Player::push_view`]）。
    pending_view: Option<PlayerView>,
    /// 上一次用 `take_snapshot()` 兜底驱动渲染的时刻。
    last_snapshot: Option<Instant>,
    volume: f32,
    muted: bool,
    rate: f32,
    /// 当前字幕上抬量（屏幕高度的百分比，`0` = 原位）：避免重复下发。
    subtitle_margin: i64,
    /// 当前字幕延迟（秒，可为负）：菜单显示用，同时下发给 mpv `sub-delay`。
    subtitle_delay: f64,
    /// 在飞的「选外挂字幕文件」请求（`None` = 没有）。
    subtitle_pick: Option<SubtitlePick>,
    /// 文件选择请求的代数：每次发起 +1，晚到的旧回执靠它丢弃。
    subtitle_pick_seq: u64,
    /// 字幕菜单里的短提示（文件选择失败的原因）。**不落库、不进日志、不含路径**。
    subtitle_notice: Option<String>,
}

/// 在飞的「选外挂字幕文件」请求。
///
/// 两个快照缺一不可：`generation` 挡住被新一次选择取代的旧回执，`session_seq`
/// 挡住「对话框开着的时候换了片 / 退出播放页」之后才到的回执——后者如果放进来，
/// 就会把上一部的字幕路径加到新会话上，还顺手改轨道选择。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SubtitlePick {
    /// 请求代数（[`Player::subtitle_pick_seq`] 的快照）。
    generation: u64,
    /// 发起时的会话代号（[`Player::session_seq`]）。
    session_seq: u64,
}

/// 当前播放目标。
#[derive(Clone, Debug)]
struct Target {
    item_id: ItemId,
    source_id: nova_core::SourceId,
    title: String,
    subtitle: Option<String>,
    duration: Option<Duration>,
    /// 所选资源的码率（bps，来自 `MediaSource::bitrate`）。
    ///
    /// `metrics.net.throughput_ok` 用它和实测下载速度比较；服务端没给码率时是 `None`
    /// （判定也报 `null`，不拿 0 冒充）。
    bitrate: Option<u64>,
}

/// 最后一次起播的参数（重试用）。
///
/// 存 [`Player::begin`] 需要的两样东西（条目与版本，`None` = 自动挑），外加所选资源的
/// 码率：重试会重新取一次直链，那一段时间里 `target` / `pending` 都是 `None`，
/// `metrics.net.bitrate_bps` 只能靠它（复审 🟡4）。
/// 偏好**不存快照**：重试与重播一样传 `None`，由 `begin` 读数据库里的当前值——
/// 运行中改过的偏好（续播阈值、轨道语言）不能因为一次重试就退回启动时间的快照。
#[derive(Clone, Debug)]
struct StartPoint {
    item_id: String,
    source_id: Option<String>,
    /// 上次起播所用资源的码率（bps）；服务端没给过就是 `None`。
    bitrate: Option<u64>,
}

/// 一次在飞的“取回服务端外挂字幕”请求。
///
/// `previous` 用于失败时把界面 / 引擎恢复到用户点之前的状态：请求失败不能把
/// 原本正常的内嵌字幕或旧外挂字幕弄没。
struct ServerSubtitleFetch {
    seq: u64,
    stream_index: u32,
    previous: SubtitleSelection,
    previous_server: Option<u32>,
    /// 后台取回任务。用户改选 / 换片 / 退出时 `abort`，不让旧请求继续占连接。
    ///
    /// 结果本身还有 `seq` / `generation` 两道校验；`abort` 是资源层面的收尾，
    /// 不是正确性的唯一依赖（abort 与“任务刚好完成”竞争时，结果也会被丢弃）。
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl ServerSubtitleFetch {
    fn abort(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

/// 播放期间补取 `PlaySessionId` 的退避计划。
///
/// 起播前刷新没拿到标识时本会话不能上报（[`Player::awaiting_session_id`]），但也不能
/// 一直干等：服务端一次失败 / 第一次 `PlaybackInfo` 没给标识，隔一会儿再取通常就有。
/// 默认 5s → 15s → 45s，之后每 5 分钟一次，直到拿到标识、会话结束，或**暂停超过
/// [`SESSION_ID_RETRY_PAUSE_LIMIT`]**（暂停期间不发请求；恢复播放时重新开始退避）。
#[derive(Clone, Debug)]
struct SessionIdRetry {
    /// 依次的等待（用完后一律按 `interval`）。
    steps: Vec<Duration>,
    /// 退避用完之后的长间隔。
    interval: Duration,
    /// 连续暂停超过这个时长就丢掉排期（恢复播放时重新开始退避）。
    pause_limit: Duration,
    /// 已经失败过几次（决定下一次等多久）。
    failures: u32,
    /// 下一次补取的时刻；`None` 表示现在没有排期（没有请求在飞，也不等）。
    at: Option<Instant>,
    /// 本次暂停的起点；`None` = 现在没暂停。
    paused_since: Option<Instant>,
    /// 这次暂停已经超过上限、排期被丢掉：恢复播放时要重新排第一次补取。
    restart_after_pause: bool,
}

impl Default for SessionIdRetry {
    fn default() -> Self {
        Self {
            steps: SESSION_ID_RETRY_STEPS.to_vec(),
            interval: SESSION_ID_RETRY_INTERVAL,
            pause_limit: SESSION_ID_RETRY_PAUSE_LIMIT,
            failures: 0,
            at: None,
            paused_since: None,
            restart_after_pause: false,
        }
    }
}

impl SessionIdRetry {
    /// 一次补取没给出标识：按退避排下一次。
    fn schedule(&mut self, now: Instant) {
        let wait = self
            .steps
            .get(usize::try_from(self.failures).unwrap_or(usize::MAX))
            .copied()
            .unwrap_or(self.interval);
        self.failures = self.failures.saturating_add(1);
        self.at = Some(now + wait);
        tracing::debug!(
            failures = self.failures,
            wait_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
            "补取会话标识没拿到：按退避稍后再取"
        );
    }

    /// 到点了吗（没有排期 = 否）。
    fn due(&self, now: Instant) -> bool {
        self.at.is_some_and(|at| now >= at)
    }

    /// 会话进入暂停：暂停期间不发补取请求。
    ///
    /// 暂停超过 `pause_limit` 就丢掉排期并清零失败计数——停止补取，[`Self::resume`]
    /// 会告诉调用方恢复播放时重新从第一步开始退避。
    fn pause(&mut self, now: Instant) {
        let since = *self.paused_since.get_or_insert(now);
        if !self.restart_after_pause && now.duration_since(since) >= self.pause_limit {
            self.at = None;
            self.failures = 0;
            self.restart_after_pause = true;
            tracing::debug!(
                paused_ms =
                    u64::try_from(now.duration_since(since).as_millis()).unwrap_or(u64::MAX),
                "暂停超过上限：停止补取会话标识，恢复播放时重新开始退避"
            );
        }
    }

    /// 离开暂停。返回 `true` 表示这次暂停超过了上限（排期已被丢掉，调用方要重新排
    /// 第一次补取）；`false` 表示排期还在，到点就照常补取。
    fn resume(&mut self) -> bool {
        self.paused_since = None;
        std::mem::take(&mut self.restart_after_pause)
    }

    /// 会话结束 / 拿到标识：清空排期（暂停跟踪一并清掉）。
    fn clear(&mut self) {
        self.failures = 0;
        self.at = None;
        self.paused_since = None;
        self.restart_after_pause = false;
    }
}

/// 起播位置的决定方式，同时作为日志里的 `reason`（便于排查“为什么从这个位置开始”）。
///
/// `pub(crate)`：`feat/debug-cmds` 的 `play` 命令要复用 [`Player::begin_from`] 与它
/// （`--resume-at` / 从头起播两种语义），不想为它再复制一份起播流程。
#[derive(Clone, Copy, Debug)]
pub(crate) enum StartResume {
    /// 按现有规则决定：存储里有效的续播点，或者播完之后从 0。
    Auto,
    /// 用调用方给出的位置（重试：当前会话已经播到的位置）。
    At(Duration),
    /// 从头重播（播完再按播放）。
    FromStart,
}

impl Player {
    /// 新建控制器。
    pub(crate) fn new(
        app: Rc<App>,
        local: Arc<Local>,
        runtime: Handle,
        host: Rc<RefCell<Host>>,
    ) -> Self {
        let progress = sink::Progress::start(&local, &runtime);
        let prefs = local.preferences.clone();
        Self {
            auto_retry: 0,
            retry_at: None,
            app,
            local,
            runtime,
            host,
            progress,
            selector: TrackSelector::new(),
            session: Session::new(Arc::new(SystemClock)),
            prefs,
            request: None,
            target: None,
            last_start: None,
            pending: None,
            tracks: TrackSet::default(),
            selected_audio: None,
            selected_subtitle: SubtitleSelection::Off,
            server_subtitles: Vec::new(),
            selected_server_subtitle: None,
            server_subtitle_file: None,
            server_subtitle_fetch: None,
            server_subtitle_seq: 0,
            error: None,
            generation: 0,
            session_seq: 0,
            play_session_id: None,
            id_refresh: None,
            awaiting_session_id: false,
            id_retry: SessionIdRetry::default(),
            #[cfg(test)]
            provider: None,
            saw_first_frame: false,
            first_frame_position: None,
            first_frame_at: None,
            last_net_log: None,
            last_session_state: SessionState::Idle,
            tick_release: false,
            post: None,
            last_push: Instant::now(),
            dirty: true,
            pending_view: None,
            last_snapshot: None,
            volume: 1.0,
            muted: false,
            rate: 1.0,
            subtitle_margin: 0,
            subtitle_delay: 0.0,
            subtitle_pick: None,
            subtitle_pick_seq: 0,
            subtitle_notice: None,
        }
    }

    /// 捕获宿主（`ui` 模块读结果用）。
    /// 开始播放一个条目。
    ///
    /// 只做本地准备（条目 / 版本 / 轨道 / 续播位置），取直链的网络请求在 tokio 上，
    /// 结果通过 `post` 回到主线程。
    ///
    /// `prefs` 是起播路径**已经读好**的偏好（`Shell::play` 与播放页初始位置共用同一份，
    /// 偏好只读一次）；`None` 时自己读数据库（重试等自发起播）。
    ///
    /// 起播位置按现有规则决定（存储里的续播点 / 播完从 0）。调用方有更准的位置
    /// （重试保留当前位置）或明确要从头重播时走 [`Player::begin_from`]。
    pub(crate) fn begin(
        &mut self,
        item_id: &str,
        source_id: Option<String>,
        prefs: Option<UserPreferences>,
        post: &Post,
    ) {
        self.begin_from(item_id, source_id, prefs, StartResume::Auto, post);
    }

    /// [`Player::begin`] 的实现，多一个「起播位置怎么定」的入参。
    ///
    /// `pub(crate)`：调试命令（`feat/debug-cmds` 的 `play --resume-at` / 从头起播）
    /// 直接走这条唯一入口，起播流程不复制第二份。
    pub(crate) fn begin_from(
        &mut self,
        item_id: &str,
        source_id: Option<String>,
        prefs: Option<UserPreferences>,
        start: StartResume,
        post: &Post,
    ) {
        // 新会话：渲染帧数从 0 起算（帧率 / capture 的 `frames` 只对本次会话有意义）。
        self.host.borrow_mut().reset_rendered_frames();
        // 切过服务器就先把进度上报重新绑到**当前** provider 上：上报通道的 provider
        // 在构造时固定，不重绑的话这次起播的 `Started` / `Progress` 会继续发给旧
        // 服务器（复审 🔴2）。
        if self.progress.rebind_if_stale(&self.local, &self.runtime) {
            tracing::info!(
                server = self
                    .local
                    .server_id()
                    .map(|id| id.as_str().to_owned())
                    .unwrap_or_default(),
                "切了服务器，重新绑定播放进度上报"
            );
        }
        // 播完之后再播**同一个条目** = 重播：用户的明确操作，必须从 0 开始。
        //
        // 不能沿用续播点：播完的条目在服务端/本地缓存里的续播点常常还贴在片尾
        // （体检 R8-B1/B2 的真机现象就是“按了播放键，画面还是最后一帧”），续上去
        // 等于什么也没发生。会话代号照常递增：同一部片重播也是**新会话**。
        //
        // “播完”用 [`Player::at_end_of_media`]：不止引擎报过的 `Ended`，也包括
        // 被拖 / 跳到片尾后定格在时长上、引擎不再报 `Ended` 的暂停态（体检 R9-C5）。
        let replay = self.at_end_of_media()
            && self
                .target
                .as_ref()
                .or(self.pending.as_ref())
                .is_some_and(|target| target.item_id.as_str() == item_id);
        // 换片：先把旧会话收尾。只 `session.reset()`（旧实现）会让旧片子的最后一段进度
        // 永远上不了报：Exit 提交、`stop`、补发都不发生，服务端的续播点停在上一次
        // 定时上报的位置，服务端也一直不知道这次会话已经结束。
        if self.session.state() != SessionState::Idle {
            // 换片：引擎**立刻**停（旧片的声音不能等到上报补发完），进度交给
            // 上报 worker 异步补发，绝不在这条路径上 `block_on`。
            self.end_session(SessionEnd::Switch);
        }
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        // 起播目标快照：取直链失败会把 request / pending / target 全清掉，
        // 错误卡上的「重试」只能靠它重跑一遍起播。
        self.last_start = Some(StartPoint {
            item_id: item_id.to_owned(),
            source_id: source_id.clone(),
            // 上一次会话的码率先留着：这次取直链失败、`target` / `pending` 都清空之后，
            // `metrics.net.bitrate_bps` 才有值（同一部片重试，码率不会变）。
            bitrate: self.last_start.as_ref().and_then(|start| start.bitrate),
        });
        // 换片 / 重播：旧会话的 `Exit` 已在上面用**旧代号**交出去了，这里再递增。
        // 代号 `0` 留给"没有代号"的旧数据，所以从 1 开始。
        self.session_seq = self.session_seq.saturating_add(1).max(1);
        // 旧会话的 `Exit` 已经在上面用旧标识交出去了，这里清掉；本会话的标识要等
        // 起播前的 `PlaybackInfo` 回来（`refresh_before_play`）才知道。
        self.play_session_id = None;
        self.id_refresh = None;
        self.awaiting_session_id = false;
        self.id_retry.clear();
        self.error = None;
        self.saw_first_frame = false;
        self.first_frame_position = None;
        self.first_frame_at = None;
        self.last_net_log = None;
        self.last_session_state = SessionState::Idle;
        self.tick_release = false;
        self.request = None;
        self.auto_retry = 0;
        self.retry_at = None;
        self.pending = None;
        self.target = None;
        self.post = Some(Arc::clone(post));
        self.session.reset();
        self.selector.clear();
        self.selected_audio = None;
        self.selected_subtitle = SubtitleSelection::Off;
        self.tracks = TrackSet::default();
        self.reset_server_subtitles();
        self.dirty = true;
        self.subtitle_margin = 0;
        // 文件选择属于**上一会话**：在飞请求与它的提示一并撤掉（晚到的回执由
        // `on_subtitle_file_picked` 按会话代号丢掉）。
        self.subtitle_pick = None;
        self.subtitle_notice = None;

        // 倍速 / 字幕延迟是 mpv 的引擎级属性：上一部片子调过的值如果不复位，
        // 新片子会直接沿用（体检 R3-3 的“会话级状态全部复位”）。
        if self.rate != 1.0 {
            self.rate = 1.0;
            let runtime = self.runtime.clone();
            self.host.borrow_mut().set_rate(&runtime, 1.0);
        }
        if self.subtitle_delay != 0.0 {
            self.subtitle_delay = 0.0;
            let runtime = self.runtime.clone();
            self.host.borrow_mut().set_subtitle_delay(&runtime, 0.0);
        }

        // 界面上的会话级状态先整体复位：即使后面在“取条目 / 取直链”这一步就失败，
        // 错误页也不能显示上一部片子的进度、时长、标题、轨道（体检 R3-3）。
        let mut view = self.app.player_view();
        view.reset_session();
        self.pending_view = Some(view);

        let Some(server) = self.local.server_id() else {
            self.fail(NO_SERVER_PLAYBACK);
            return;
        };
        let id = ItemId::new(item_id);
        let item = match self.local.db.item(&server, &id) {
            Ok(Some(item)) => item,
            Ok(None) => {
                self.fail("本地缓存里没有这个条目：回到详情页刷新一次再试");
                return;
            }
            Err(error) => {
                tracing::warn!(%error, "读取条目失败");
                self.fail("读取本地缓存失败，详见日志");
                return;
            }
        };
        let sources = match self.local.db.sources(&server, &id) {
            Ok(sources) => sources,
            Err(error) => {
                tracing::warn!(%error, "读取播放源失败");
                Vec::new()
            }
        };

        // 起播前向服务端要一次最新状态：**续播点只有服务端的是准的**，
        // 本地缓存里的 `resume_position` 可能是几分钟前（甚至 0）的快照，
        // 用它会导致"上次看到 45 秒，这次又从 0 开始"。
        // 本地有缓存源时超时/失败一律退回缓存；**本地没有**源时必须等服务器的明确答复
        // （预算见 `refresh_before_play`），否则会拿空缓存起播并报“没有可播放的版本”。
        let (item, sources, play_session_id) = match self.refresh_before_play(item, sources) {
            StartupRefresh::Refreshed(item, sources, session)
            | StartupRefresh::Cached(item, sources, session) => (item, sources, session),
            // 本地无源、服务器也没给出可播版本：不再走「用空缓存起播 → pick_source
            // 失败」那条路，直接报已经区分过原因的文案。
            StartupRefresh::Unavailable(message) => {
                self.fail(message);
                return;
            }
        };
        self.play_session_id = play_session_id;
        if self.play_session_id.is_some() {
            self.awaiting_session_id = false;
            self.id_retry.clear();
        } else {
            // 刷新**成功但服务端没给标识**，或者刷新根本没回来：两种情形一样处理——
            // 本会话进入“等新标识”，由心跳按退避补取。player 永远不会把
            // `play_session_id = None` 交给 provider 的上报路径。
            self.awaiting_session_id = true;
            if self.id_refresh.is_none() {
                // 刷新成功但没标识：没有请求在飞，直接排第一次补取。
                self.id_retry.schedule(Instant::now());
            }
        }
        let Some(source) = pick_source(&sources, source_id.as_deref()) else {
            self.fail(NO_PLAYABLE_SOURCE_MESSAGE);
            return;
        };

        // 续播阈值 / 轨道偏好以**数据库里的当前值**为准，而不是启动时的快照：
        // 详情页（`views::detail_view`）每次读 `db.preferences()`，起播若用启动快照，
        // 运行中改过偏好就会出现“详情说从头播、起播却续在那里”。
        // 起播路径（`Shell::play`）已经把偏好读好并传进来，与播放页初始位置同源；
        // 只有自己发起的起播（重试）才读数据库，读失败退回启动快照
        // （离线优先：不因偏好读失败拦住起播）。
        let prefs = match prefs {
            Some(prefs) => {
                self.prefs = prefs.clone();
                prefs
            }
            None => match self.local.db.preferences() {
                Ok(prefs) => {
                    self.prefs = prefs.clone();
                    prefs
                }
                Err(error) => {
                    tracing::warn!(%error, "读取用户偏好失败，沿用启动快照");
                    self.prefs.clone()
                }
            },
        };
        let (resume_at, reason) = match start {
            // 调用方给的当前位置优先：重试时用户已经播到别处，不能退回存储里的续播点。
            // 但它同样要过“离片尾太近就从头开始”的夹取：口径与
            // `resume_position_for_item` 完全一致（同一条规则、同一条阈值），否则
            // “存储的续播点离片尾近 → 从 0”而“当前位置离片尾近 → 续在片尾前三秒、
            // 一进去就结束”。
            StartResume::At(position) => {
                (clamp_near_end(position, item.runtime, &prefs), "current")
            }
            StartResume::FromStart => (Duration::ZERO, "replay-from-start"),
            StartResume::Auto if replay => {
                // 重播不读续播点：起播位置由 `Session::begin` / `OpenRequest` 的
                // 0 决定，服务端那边也会因为新会话的第一个 `Started` 重新开始。
                (Duration::ZERO, "replay-from-start")
            }
            StartResume::Auto => (resume_position_for_item(&item, &prefs), "stored"),
        };
        let duration = source.runtime.or(item.runtime);
        self.tracks = TrackSet::from_source(&source);
        self.server_subtitles = source
            .subtitle_streams()
            .filter(|stream| {
                stream.is_external && stream.url.as_deref().is_some_and(|url| !url.is_empty())
            })
            .cloned()
            .collect();
        let plan = self.selector.reapply(&self.tracks, &prefs);
        self.apply_plan_locally(&plan);
        self.session.begin(resume_at, duration);
        // 起播位置要能在默认日志里查到（“按了播放却从头开始”这类问题先看这条）。
        // 记的是**夹取之后实际起播的位置**：`Session::begin` 还会把位置夹到时长
        //（元数据比续播点短时），夹取之前的值不代表真正下发给引擎的起点。
        // 只记条目与位置，不记直链 / 令牌。
        let resume_at = self.session.position();
        tracing::info!(
            item = %item_id,
            resume_at_ms = resume_at.as_millis(),
            reason,
            "起播位置"
        );

        let title = item.title.clone();
        let subtitle = crate::views::subtitle_for(&item);
        self.pending = Some(Target {
            item_id: item.id.clone(),
            source_id: source.id.clone(),
            title: title.clone(),
            subtitle,
            duration,
            bitrate: source.bitrate,
        });
        if let Some(start) = self.last_start.as_mut()
            && start.item_id == item_id
        {
            start.bitrate = source.bitrate.or(start.bitrate);
        }
        self.target = None;

        // 标题先上界面（起播期间不黑屏、不留空白标题）。
        let mut view = self
            .pending_view
            .take()
            .unwrap_or_else(|| self.app.player_view());
        view.title = title;
        view.duration = duration;
        view.position = resume_at;
        view.buffering = false;
        view.playing = true;
        self.pending_view = Some(view);

        let Some(provider) = self.provider() else {
            self.fail(NO_SERVER_PLAYBACK);
            return;
        };
        let post = Arc::clone(post);
        let item_id = item.id.clone();
        let source_id = source.id.clone();
        self.runtime.spawn(async move {
            let request = match provider.stream_target(&item_id, &source_id).await {
                Ok(target) => Ok(Box::new(open::build_request(
                    target.url(),
                    resume_at,
                    &plan,
                ))),
                Err(error) => {
                    tracing::warn!(%error, "取播放直链失败");
                    Err(OpenFailure::Provider(error))
                }
            };
            post(Message::OpenReady {
                generation,
                request,
            });
        });
    }

    /// 取直链的结果回来了。
    pub(crate) fn on_open_ready(
        &mut self,
        generation: u64,
        request: Result<Box<OpenRequest>, OpenFailure>,
    ) {
        if generation != self.generation {
            return;
        }
        match request {
            Ok(request) => {
                self.target = self.pending.take();
                self.request = Some((*request).clone());
                self.host.borrow_mut().enqueue_open(*request);
                self.dirty = true;
            }
            Err(failure) => {
                self.pending = None;
                let message = failure.text();
                self.fail(&message);
            }
        }
    }

    /// 8ms 心跳。
    pub(crate) fn tick(&mut self) {
        let setup_error = self.host.borrow_mut().take_setup_error();
        if let Some(error) = setup_error {
            self.fail(&error);
        }
        self.ensure_open();
        self.pump_events();
        self.log_net_progress();
        self.reconnect_if_due();
        self.service_session_id_refresh();

        if let Some(error) = self.session.tick() {
            tracing::warn!(%error, "会话判定卡死");
            self.dirty = true;
        }

        // 帧 watchdog：有新帧 / 长时间没渲染就请求一次重绘。
        let needs_redraw = self.host.borrow().needs_redraw();
        if needs_redraw {
            self.request_redraw();
        }
        // 合成器不给帧回调（锁屏 / 遮挡）时改用 `take_snapshot()` 主动驱动一轮完整渲染，
        // `RenderingSetup`/`BeforeRendering`/`AfterRendering` 都会照常跑到。起播阶段
        // mpv 还没有 `has_video`，所以不能等 `needs_redraw()`——必须无条件（限速）驱动。
        if self.host.borrow().presenter_stalled() && (needs_redraw || self.wants_drive()) {
            self.snapshot_draw();
        }
        if self.host.borrow_mut().refresh_frame_image() {
            self.dirty = true;
        }
        self.session_ticks();
        self.push_view(false);
        if self.host.borrow().needs_redraw() {
            self.request_redraw();
        }
    }

    /// 记录首帧、按间隔上报进度。
    /// 起播 / 播放 / 缓冲 / 等待捕获时需要有人不停驱动渲染。
    fn wants_drive(&self) -> bool {
        if matches!(
            self.session.state(),
            SessionState::Opening | SessionState::Playing | SessionState::Buffering
        ) {
            return true;
        }
        self.host.borrow().capture_waiting()
    }

    /// 用 `take_snapshot()` 主动驱动一帧（无合成器帧回调时的兜底）。
    ///
    /// 锁屏 / 窗口被遮挡时合成器不再给帧回调，但渲染器还有图形上下文，离屏渲染照样出图
    /// （Slint 的 femtovg OpenGL 后端把整帧渲到自己的离屏纹理再读回）。窗口**已隐藏**时
    /// 则是另一回事：Wayland 下 hide 会销毁 surface、渲染器被 suspend，驱动也出不了帧，
    /// 只会每次拿一句 `take_snapshot is not supported …`。所以隐藏时直接不驱动。
    fn snapshot_draw(&mut self) {
        if !self.app.ui().window().is_visible() {
            return;
        }
        if let Some(at) = self.last_snapshot
            && at.elapsed() < SNAPSHOT_INTERVAL
        {
            return;
        }
        self.last_snapshot = Some(Instant::now());
        let marker = self.host.borrow().present_marker();
        let result = self.app.ui().window().take_snapshot();
        self.host.borrow_mut().restore_present(marker);
        match result {
            Ok(buffer) => tracing::trace!(
                width = buffer.width(),
                height = buffer.height(),
                "take_snapshot 兜底驱动"
            ),
            Err(error) => tracing::debug!(?error, "take_snapshot 兜底驱动失败"),
        }
    }

    fn session_ticks(&mut self) {
        let state = self.session.state();
        // 暂停 / 缓冲 → 播放：恢复播放的边沿。门控在暂停期间被去重的 Tick 一直往后
        // 顺延，恢复后的第一条定时上报本来最晚要等满一个间隔；这个边沿让下一拍
        // 直接放行（间隔 / 去重的判据仍在 `ProgressReporter` 里，这里不放任何间隔）。
        if self.last_session_state != state {
            if state == SessionState::Playing
                && matches!(
                    self.last_session_state,
                    SessionState::Paused | SessionState::Buffering
                )
            {
                self.tick_release = true;
            }
            self.last_session_state = state;
        }
        if !self.saw_first_frame
            && matches!(
                state,
                SessionState::Playing | SessionState::Paused | SessionState::Buffering
            )
        {
            self.saw_first_frame = true;
            self.first_frame_position = Some(self.session.position());
            self.first_frame_at = Some(Instant::now());
            if let Some(diagnostics) = self.host.borrow().diagnostics() {
                self.session.set_diagnostics(diagnostics);
            }
            self.dirty = true;
        }
        let progress = self.build_progress();
        // 本会话的服务端会话标识还在补取时不上报（见 [`Player::progress_reportable`]）：
        // `tick_release` 也留着，标识到了之后第一拍就交上去。
        if !self.progress_reportable() {
            return;
        }
        if let Some(progress) = progress {
            if std::mem::take(&mut self.tick_release) {
                // 恢复播放：门控与 reporter 各放行一次，这一拍就交上去。
                self.progress.release_tick(progress.session_seq);
                self.progress.submit(ProgressTrigger::Tick, progress);
            } else if self.progress.tick_due(progress.session_seq) {
                // 只有到了上报间隔（或补发退避到期）才提交：这一拍（8ms）提交上去的
                // 进度，reporter 也只会判成 `Skipped`，白刷一条 debug 日志。
                self.progress.submit(ProgressTrigger::Tick, progress);
            }
        }
    }

    fn ensure_open(&mut self) {
        let runtime = self.runtime.clone();
        let result = self.host.borrow_mut().try_open(&runtime);
        match result {
            Some(Ok(())) => {
                self.error = None;
                self.dirty = true;
            }
            Some(Err(error)) => {
                tracing::warn!(%error, raw = ?error.raw_message(), "engine.open 失败");
                self.fail(error.hint());
            }
            None => {}
        }
    }

    fn pump_events(&mut self) {
        let events = self.host.borrow_mut().drain_events();
        // 本次 open 的请求还没下发时，事件流里的一切都属于**上一次**会话：
        // 退出播放页只 `pause` 引擎（不 unload），mpv 里还挂着上一部片子，属性观察、
        // 帧回调、缓冲翻转都照跑，排队等 `try_open` 的这段时间（取直链的网络往返）里
        // 它们仍在往通道里落。把它们写进刚 `begin()` 的新会话，就是把上一部的位置 /
        // 轨道 / 首帧当成新会话的（体检 R5-1：缓冲期读数 = 上一部的续播点）。
        if self.request.is_none() {
            if !events.is_empty() {
                tracing::trace!(events = events.len(), "丢弃属于上一次会话的引擎事件");
            }
            return;
        }
        for event in events {
            match &event {
                EngineEvent::TracksChanged(tracks) => {
                    let tracks = tracks.clone();
                    self.session.handle(event);
                    self.tracks = tracks;
                    self.reapply_tracks();
                    self.dirty = true;
                }
                EngineEvent::FirstFrame => {
                    self.session.handle(event);
                    // 真出画了才算重连成功：清空退避与"重连中"提示。
                    self.auto_retry = 0;
                    self.retry_at = None;
                    self.error = None;
                    self.dirty = true;
                }
                EngineEvent::Error(error) => {
                    tracing::warn!(%error, raw = ?error.raw_message(), "引擎错误");
                    let retryable = error.is_retryable();
                    self.session.handle(event);
                    if retryable {
                        self.schedule_reconnect();
                    }
                    self.dirty = true;
                }
                EngineEvent::Ended => {
                    // 已经停在 `Ended` 时又收到一次播完（引擎重复上报 / 两条信号都到）：
                    // 不再顺手报一次 `Pause`——位置已经被钉在时长，多报一条只会给上报
                    // 队列多塞一条同位置的记录，上报文案也从「播完」变成「暂停」。
                    let already_ended = self.session.state() == SessionState::Ended;
                    self.session.handle(event);
                    if !already_ended {
                        self.report(ProgressTrigger::Pause);
                    }
                    self.dirty = true;
                }
                _ => self.session.handle(event),
            }
        }
    }

    /// `TracksChanged` 之后重放一次选择（引擎 seek / 重连会把轨道重置）。
    fn reapply_tracks(&mut self) {
        let plan = self.selector.reapply(&self.tracks, &self.prefs);
        if plan.audio != self.selected_audio {
            let runtime = self.runtime.clone();
            if let Some(index) = plan.audio {
                self.host.borrow_mut().select_audio(&runtime, index);
            }
            self.selected_audio = plan.audio;
        }
        if plan.subtitle != self.selected_subtitle {
            let runtime = self.runtime.clone();
            self.host
                .borrow_mut()
                .select_subtitle(&runtime, plan.subtitle.clone());
            self.selected_subtitle = plan.subtitle;
        }
    }

    fn apply_plan_locally(&mut self, plan: &TrackPlan) {
        self.selected_audio = plan
            .audio
            .or_else(|| self.tracks.audio().next().map(|stream| stream.index));
        self.selected_subtitle = plan.subtitle.clone();
    }

    // ---- 界面回调 ----

    /// 播放 / 暂停（`playing` 是用户想要的最终状态）。
    pub(crate) fn set_playing(&mut self, playing: bool) {
        // 播完（`Ended`）再按播放：重播，而且是新会话 + 从 0 开始。
        //
        // 界面在播完后本来就会走起播路径（`player_finished` → `play_current`），
        // 这里兼作防御：界面视图晚一拍（节流推送）时，`set_playing(true)` 也不能
        // 落到“引擎停在 EOF、只收到一个 play”的死局。
        if playing && self.at_end_of_media() {
            self.replay();
            return;
        }
        let runtime = self.runtime.clone();
        if playing {
            if self.session.play() {
                self.host.borrow_mut().play(&runtime);
            }
        } else {
            if self.session.pause() {
                self.host.borrow_mut().pause(&runtime);
            }
            self.report(ProgressTrigger::Pause);
        }
        self.dirty = true;
    }

    /// 会话是否已经停在片尾（包括引擎没报 `Ended` 的那种）。
    ///
    /// 两种情形都是“已经看完了”，按播放键必须从头重播：
    ///
    /// - 引擎报过 `Ended`（`SessionState::Ended`）；
    /// - 会话被**定格在时长上**：拖 / 跳到 100%（含 `→` 连按到片尾）时
    ///   `Session::seek` 把位置 clamp 到时长，状态却是 `Paused`；mpv 此时
    ///   `eof-reached` 本来就是 `true`，seek 到时长不会再翻成 `false`，所以
    ///   往往**没有**新的 `Ended` 事件。不在宿主拦下来的话，按播放 / `Enter`
    ///   就是“从片尾恢复”，一秒后又结束（体检 R9-C5 的“按了没从头播”）。
    ///
    /// `Paused` 分支只对**真正到了片尾**的情况判定：`position` 距 `duration`
    /// 不超过一帧（[`END_OF_MEDIA_TOLERANCE`]）。不能放宽到几百毫秒——那会把
    /// “片尾前 200ms 暂停”当播完，按播放变成从头重播；短素材在开头暂停也会
    /// 被误判（`250ms` 容差下 200ms 素材的 `position = 0` 就“播完”了）。
    /// `duration` 未知时返回 `false`（位置推不到头，不能猜）。
    ///
    /// 容差完全依赖元数据精度，所以还有一条**不看元数据**的兜底：引擎自己已经
    /// 到了 EOF（mpv 的 `eof-reached`）。服务端给的 `runtime` 比真实文件长时
    /// （差几十毫秒到几秒都可能），位置永远贴不到 `duration`，而 mpv 又不会再补发
    /// `Ended`——只靠容差就会把“播放停在真实 EOF 的暂停态”当成“没播完”，按播放
    /// 什么都不发生。
    ///
    /// 兜底要求引擎报 EOF **且**位置还在那个片尾附近（[`Player::engine_at_eof`]）：
    /// `eof-reached` 是引擎的实时状态，但用户拖走后它可能晚好几秒才翻成 `false`。
    /// 拖动（`Command::Seek`）时引擎侧的 `eof` / `eof_position` **不清**：mpv 在片尾之后
    /// `eof-reached` 一直是 `true`，seek 到时长不会再发属性通知，清了这条兜底就失效；
    /// 拖回中段由位置守卫拦下来。
    fn at_end_of_media(&self) -> bool {
        match self.session.state() {
            SessionState::Ended => true,
            SessionState::Paused if self.engine_at_eof() => true,
            SessionState::Paused => match self.session.duration() {
                Some(duration) if !duration.is_zero() => {
                    self.session.position() + END_OF_MEDIA_TOLERANCE >= duration
                }
                _ => false,
            },
            _ => false,
        }
    }

    /// 引擎是否报告已经到片尾（`eof-reached`），**并且**当前位置还在那个片尾附近。
    ///
    /// 只看 `eof-reached` 不够：用户从片尾拖回中段后，mpv 的
    /// `eof-reached=false` 可能要好几秒才到（网络流），这期间按播放会被判成“停在片尾”
    /// 从 0 重播、吞掉刚做的 seek。引擎在 `eof-reached` 翻成 `true` 时记下了当时的
    /// `time-pos`（[`MpvEngine::eof_position`]），位置明显往回退了就不再算片尾。
    ///
    /// 引擎没记下片尾位置（`None`，worker 连实时读 `time-pos` 都拿不到时才会发生）
    /// 时退回按**元数据时长**判断：位置必须已经到时长的 [`ENGINE_EOF_MIN_RATIO`]
    /// （90%）；拿不到 `duration` 就是“不知道”，一律返回 `false`。
    ///
    /// 90% 的下限两边都要：只按一帧容差贴 `duration` 时，元数据偏长的片子停在真实
    /// EOF 也永远贴不上（按播放没反应）；只看 `eof-reached` 则会把中途暂停当成片尾
    /// （277s 按空格回 0）。调用方只在会话是 `Paused` 时问这个函数
    ///（[`Player::at_end_of_media`]），所以“暂停”这一条由调用点保证。
    ///
    /// 借用中（同一拍里重入）读不到就当作“不知道”：宁可少判一次“播完”，
    /// 也不能凭陈旧读数把“片尾前暂停”重播成从 0 开始。
    fn engine_at_eof(&self) -> bool {
        let Ok(host) = self.host.try_borrow() else {
            return false;
        };
        if host.eof_reached() != Some(true) {
            return false;
        }
        if let Some(at) = host.eof_position() {
            return self.session.position() + END_OF_MEDIA_TOLERANCE >= at;
        }
        match self.session.duration() {
            Some(duration) if !duration.is_zero() => {
                let ratio = self.session.position().as_secs_f64() / duration.as_secs_f64();
                ratio >= ENGINE_EOF_MIN_RATIO
            }
            _ => false,
        }
    }

    /// seek（只有进度条松手才会到这里）。
    pub(crate) fn seek(&mut self, position: Duration) {
        // 播完后的拖动：会话会从 `Ended` 转回 `Playing`（体检 R8-B3）。
        let resumed_from_end = self.session.state() == SessionState::Ended;
        if self.session.seek(position) {
            let runtime = self.runtime.clone();
            self.host.borrow_mut().seek(&runtime, position);
            if resumed_from_end {
                // 引擎还停在 EOF（`keep-open` 在那里暂停），不补一次 play 的话
                // 进度条动了、画面仍是最后一帧。
                self.host.borrow_mut().play(&runtime);
            }
            self.report(ProgressTrigger::Seek);
        }
        self.dirty = true;
    }

    /// 音量。
    pub(crate) fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
        let runtime = self.runtime.clone();
        self.host.borrow_mut().set_volume(&runtime, self.volume);
        self.dirty = true;
    }

    /// 静音。
    pub(crate) fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        let runtime = self.runtime.clone();
        self.host.borrow_mut().set_muted(&runtime, muted);
        self.dirty = true;
    }

    /// 字幕延迟（秒，可为负）。`viewmodel` 侧记一份，界面菜单显示当前值。
    pub(crate) fn set_subtitle_delay(&mut self, seconds: f64) {
        let seconds = if seconds.is_finite() { seconds } else { 0.0 };
        self.subtitle_delay = seconds;
        let runtime = self.runtime.clone();
        self.host.borrow_mut().set_subtitle_delay(&runtime, seconds);
        self.dirty = true;
    }

    /// 字幕安全区：控制层可见时把字幕往上抬，隐藏时归零（只在数值变化时下发）。
    ///
    /// 界面（`nova-ui`）传来的是**逻辑像素**：控制块顶边到窗口底边的距离 + theme 的
    /// 安全间距（`PlayerOverlay.subtitle-safe-inset`，由控制层真实布局算出），不是
    /// 固定比例的窗口高度——矮窗口（800×600）下控制块占窗口约 42%，固定系数盖不住。
    ///
    /// 引擎要的是百分比（mpv `sub-pos`），换算在 [`subtitle_lift_percent`] 里：
    /// 窗口尺寸必须是**逻辑像素**（与传入的 px 同一坐标系），且要去掉 letterbox 的
    /// 下黑边——`sub-pos` 的百分比是相对**画面**高度，不是窗口高度。
    pub(crate) fn set_subtitle_margin(&mut self, safe_inset_px: i64) {
        let window = self.window_logical_size();
        let video = self.host.borrow().video_size();
        let lift = subtitle_lift_percent(safe_inset_px, window, video);
        if self.subtitle_margin == lift {
            return;
        }
        self.subtitle_margin = lift;
        let runtime = self.runtime.clone();
        self.host.borrow_mut().set_subtitle_margin(&runtime, lift);
    }

    /// 窗口逻辑尺寸；读不到时返回 `(0, 0)`（调用方按“不抬”处理）。
    fn window_logical_size(&self) -> (f64, f64) {
        let window = self.app.ui().window();
        let scale = f64::from(window.scale_factor());
        let size = window.size();
        if scale > 0.0 {
            (
                f64::from(size.width) / scale,
                f64::from(size.height) / scale,
            )
        } else {
            (0.0, 0.0)
        }
    }

    /// 倍速。
    pub(crate) fn set_rate(&mut self, rate: f32) {
        if rate.is_finite() && rate > 0.0 {
            self.rate = rate;
            let runtime = self.runtime.clone();
            self.host.borrow_mut().set_rate(&runtime, rate);
        }
        self.dirty = true;
    }

    /// 选音轨：写回 `TrackSelector` 与用户偏好，再交给引擎（不重启播放）。
    pub(crate) fn select_audio(&mut self, index: u32) {
        self.selector.select_audio(index);
        self.selected_audio = Some(index);
        let runtime = self.runtime.clone();
        self.host.borrow_mut().select_audio(&runtime, index);
        if let Some(stream) = self.tracks.audio_at(index) {
            let language = stream.language.clone();
            self.remember_language(true, &language);
        }
        self.report(ProgressTrigger::TrackChange);
        self.dirty = true;
    }

    /// 选字幕：`None` = 关闭。
    ///
    /// 服务端外挂轨的菜单编号在 [`view::SERVER_SUBTITLE_MENU_BASE`] 之外，先减回来：
    /// 它的序号属于服务端流列表，不是 mpv 的 `sid`，不能直接交给 `Track`。
    pub(crate) fn select_subtitle(&mut self, index: Option<u32>) {
        if let Some(stream_index) = index.and_then(view::server_subtitle_stream_index) {
            self.select_server_subtitle(stream_index);
            return;
        }
        // 选内嵌轨 / 关闭：把在飞的外挂字幕请求作废，旧临时文件也不再需要。
        self.cancel_server_subtitle_fetch();
        let selection = match index {
            Some(index) => SubtitleSelection::Track(index),
            None => SubtitleSelection::Off,
        };
        self.selector.select_subtitle(selection.clone());
        self.selected_subtitle = selection.clone();
        let runtime = self.runtime.clone();
        self.host.borrow_mut().select_subtitle(&runtime, selection);
        if index.is_none() {
            self.remember_subtitle_off();
        } else if let Some(stream) = index.and_then(|index| self.tracks.subtitle_at(index)) {
            let language = stream.language.clone();
            self.remember_language(false, &language);
        }
        self.report(ProgressTrigger::TrackChange);
        self.dirty = true;
    }

    /// 「加载外挂字幕…」：在后台弹系统文件选择对话框（XDG FileChooser portal）。
    ///
    /// 返回 `false` = 现在没有活的播放会话（还没起播 / 已经退出）：这时**不弹**
    /// 对话框——选了也用不上，弹出来只是打扰。
    ///
    /// 不阻塞：`tokio::spawn` 之后立刻返回，回执走 [`Message::SubtitleFilePicked`]。
    pub(crate) fn pick_subtitle_file(&mut self) -> bool {
        if self.request.is_none() {
            return false;
        }
        self.subtitle_pick_seq = self.subtitle_pick_seq.wrapping_add(1);
        let generation = self.subtitle_pick_seq;
        self.subtitle_pick = Some(SubtitlePick {
            generation,
            session_seq: self.session_seq,
        });
        // 新一次尝试：上一轮的失败提示先撤掉（取消也该把它清干净）。
        self.subtitle_notice = None;
        self.dirty = true;
        self.spawn_subtitle_picker(generation);
        true
    }

    /// 起一个后台任务弹对话框；回执用 [`Post`] 送回主线程。
    fn spawn_subtitle_picker(&mut self, generation: u64) {
        // 单测里**不弹真对话框**：会把无头用例挂住，也会在开发机上突然弹窗。
        // 回执由用例显式喂给 [`Player::on_subtitle_file_picked`]。
        //
        // 用 `cfg!(test)` 而不是 `#[cfg(test)]` 分裂整个函数体：后者会让
        // `Message::SubtitleFilePicked` 在测试构建里"从未构造"，`-D warnings` 直接红。
        if cfg!(test) {
            return;
        }
        let Some(post) = self.post.clone() else {
            return;
        };
        let token = subtitle_file::request_token(generation);
        self.runtime.spawn(async move {
            let outcome = subtitle_file::choose_subtitle_file(&token).await;
            post(Message::SubtitleFilePicked {
                generation,
                outcome,
            });
        });
    }

    /// 文件选择的回执（在主线程处理）。
    ///
    /// 三道门：没有在飞请求 / 被新一次选择取代 / 会话已经换掉。任何一道不过都**整条丢掉**
    /// （不动轨道、不动提示），否则对话框开着时换片，上一部的字幕就会落到新会话上。
    pub(crate) fn on_subtitle_file_picked(
        &mut self,
        generation: u64,
        outcome: subtitle_file::PickOutcome,
    ) {
        let Some(pick) = self.subtitle_pick else {
            tracing::debug!(%generation, "丢弃没有在飞请求的外挂字幕回执");
            return;
        };
        if pick.generation != generation {
            tracing::debug!(%generation, "丢弃被新一次选择取代的外挂字幕回执");
            return;
        }
        self.subtitle_pick = None;
        if pick.session_seq != self.session_seq || self.request.is_none() {
            tracing::debug!(%generation, "丢弃上一会话的外挂字幕回执");
            return;
        }
        match outcome {
            // 取消：不动轨道、不写偏好、不弹提示。
            subtitle_file::PickOutcome::Cancelled => {}
            subtitle_file::PickOutcome::Failed(text) => {
                self.subtitle_notice = Some(text.to_owned());
                self.dirty = true;
            }
            subtitle_file::PickOutcome::Picked(path) => self.select_subtitle_external(path),
        }
    }

    /// 外挂字幕：把本地文件作为字幕选择交给引擎（不重启播放）。
    ///
    /// 不写偏好、不落库：外挂文件是**本次会话**的选择，路径只活在
    /// [`Player::selected_subtitle`]（会话级）里，不进日志。
    ///
    /// **只接本地绝对路径**：用户挑的是一个文件，不是地址。带 scheme 的地址会落到引擎
    /// 的下载分支（`nova-playback-mpv/src/subtitles.rs` 的 `http://` 那个），而那条分支会把
    /// 播放请求的 header——**含服务器令牌**——写进对那个地址的请求里。服务器给的
    /// `DeliveryUrl` 走 [`Player::select_server_subtitle`] 的另一条路径；两边都落成本地文件后
    /// 才交给引擎，本地文件入口不能接收服务端地址。
    fn select_subtitle_external(&mut self, path: PathBuf) {
        let Some(path) = path.to_str().map(str::to_owned) else {
            // 非 UTF-8 路径交给引擎也只能失败（引擎接口是 `String`）：
            // 与其“选中了但其实没加载”，不如直接告诉用户文件不可用。
            self.subtitle_notice = Some(subtitle_file::MISSING_FILE.to_owned());
            self.dirty = true;
            return;
        };
        if !local_path::is_local_absolute(std::path::Path::new(&path)) {
            // 防御：`file://` / `http://` / 相对路径 / Windows UNC·设备路径都不该走到这里
            // （对话框校验已经拦了）。走到这条分支说明上游有 bug——宁可给一句"文件不可用"，
            // 也不把地址交给引擎。
            tracing::warn!(target: "nova_app", "外挂字幕：拒绝非本地绝对路径");
            self.subtitle_notice = Some(subtitle_file::MISSING_FILE.to_owned());
            self.dirty = true;
            return;
        }
        // 用户改成加载本地文件：作废在飞 / 已选中的服务端外挂轨，避免两套外部
        // 选择同时存在（服务端临时文件由 `cancel_server_subtitle_fetch` 删掉）。
        self.cancel_server_subtitle_fetch();
        tracing::info!(target: "nova_app", "外挂字幕：加载本地字幕文件");
        let selection = SubtitleSelection::External { path };
        self.selector.select_subtitle(selection.clone());
        self.selected_subtitle = selection.clone();
        let runtime = self.runtime.clone();
        self.host.borrow_mut().select_subtitle(&runtime, selection);
        self.report(ProgressTrigger::TrackChange);
        self.dirty = true;
    }

    /// 新会话 / 退出：服务端外挂字幕的选择、请求与临时文件全部作废。
    fn reset_server_subtitles(&mut self) {
        self.server_subtitle_seq = self.server_subtitle_seq.wrapping_add(1);
        self.server_subtitles.clear();
        self.selected_server_subtitle = None;
        if let Some(mut fetch) = self.server_subtitle_fetch.take() {
            fetch.abort();
        }
        self.server_subtitle_file = None;
    }

    /// 用户改选内嵌轨 / 关闭：作废在飞请求并丢弃已落盘的外挂字幕。
    ///
    /// `server_subtitles` 菜单列表保留：用户可能只是想先关掉再重选。
    fn cancel_server_subtitle_fetch(&mut self) {
        self.server_subtitle_seq = self.server_subtitle_seq.wrapping_add(1);
        self.selected_server_subtitle = None;
        if let Some(mut fetch) = self.server_subtitle_fetch.take() {
            fetch.abort();
        }
        self.server_subtitle_file = None;
    }

    /// 用户点了服务端外挂轨：后台经 provider 取回并落成私有临时文件，再交给引擎。
    ///
    /// 只在这里记录“待选中”；真正 `sub-add` 要等文件落盘。取回失败时恢复到
    /// 点击之前的选择（内嵌字幕或旧外挂字幕都不受影响）。
    fn select_server_subtitle(&mut self, stream_index: u32) {
        let Some(stream) = self
            .server_subtitles
            .iter()
            .find(|stream| stream.index == stream_index)
            .cloned()
        else {
            tracing::warn!(
                stream = stream_index,
                "菜单里的服务端外挂轨已不在当前资源里"
            );
            return;
        };
        let Some(item_id) = self
            .target
            .as_ref()
            .or(self.pending.as_ref())
            .map(|target| target.item_id.clone())
        else {
            tracing::warn!(
                stream = stream_index,
                "没有可用的当前条目，忽略外挂字幕选择"
            );
            return;
        };
        let Some(provider) = self.provider() else {
            tracing::warn!(stream = stream_index, "没有当前服务器，无法取回外挂字幕");
            return;
        };
        let Some(post) = self.post.clone() else {
            tracing::warn!(
                stream = stream_index,
                "没有播放消息通道，无法投递外挂字幕结果"
            );
            return;
        };

        // 用户已经改点服务端轨：还开着的本地文件对话框回执不再算数。
        self.subtitle_pick = None;
        self.subtitle_notice = None;
        let seq = self.server_subtitle_seq.wrapping_add(1);
        self.server_subtitle_seq = seq;
        self.server_subtitle_fetch = Some(ServerSubtitleFetch {
            seq,
            stream_index,
            previous: self.selected_subtitle.clone(),
            previous_server: self.selected_server_subtitle,
            handle: None,
        });
        // 立刻让菜单显示“已选中”：文件落盘后才真正切轨；失败时回滚。
        self.selected_server_subtitle = Some(stream_index);
        self.dirty = true;

        let generation = self.generation;
        let handle = self.runtime.spawn(async move {
            let result = server_subtitle::fetch(provider, item_id, stream).await;
            post(Message::SubtitleReady {
                generation,
                seq,
                stream_index,
                result,
            });
        });
        // 任务可能瞬间完成并投递；即使那样，这条 `seq` 仍然是当前的。
        if let Some(pending) = self
            .server_subtitle_fetch
            .as_mut()
            .filter(|pending| pending.seq == seq)
        {
            pending.handle = Some(handle);
        }
    }

    /// 后台取回完成：校验仍然是当前会话 / 当前选择，再落成 `SubtitleSelection::External`。
    pub(crate) fn on_server_subtitle_ready(
        &mut self,
        generation: u64,
        seq: u64,
        stream_index: u32,
        result: Result<server_subtitle::ServerSubtitleFile, String>,
    ) {
        if generation != self.generation {
            // 旧条目 / 已退出：临时文件随 `result` 一起丢弃。
            return;
        }
        let Some(pending) = self.server_subtitle_fetch.take() else {
            return;
        };
        if pending.seq != seq || pending.stream_index != stream_index {
            // 用户又换了选择：新请求还在飞，这次结果丢弃。
            self.server_subtitle_fetch = Some(pending);
            return;
        }

        match result {
            Ok(file) => {
                let path = file.path().to_string_lossy().into_owned();
                self.server_subtitle_file = Some(file);
                let selection = SubtitleSelection::External { path };
                self.selector.select_subtitle(selection.clone());
                self.selected_subtitle = selection.clone();
                self.selected_server_subtitle = Some(stream_index);
                let runtime = self.runtime.clone();
                self.host
                    .borrow_mut()
                    .select_subtitle(&runtime, selection.clone());
                if let Some(stream) = self
                    .server_subtitles
                    .iter()
                    .find(|stream| stream.index == stream_index)
                {
                    let language = stream.language.clone();
                    self.remember_language(false, &language);
                }
                self.report(ProgressTrigger::TrackChange);
            }
            Err(error) => {
                // 静态原因（provider 保证不含 URL / 令牌）；只记流序号，便于定位。
                tracing::warn!(stream = stream_index, %error, "服务端外挂字幕取回失败");
                self.selected_subtitle = pending.previous;
                self.selected_server_subtitle = pending.previous_server;
                // 旧外挂字幕文件保留：失败不能把用户原本能看的字幕弄没。
            }
        }
        self.dirty = true;
    }

    /// 起播阶段（`Opening` / `Buffering`）把网络进度写一条 `info!`。
    ///
    /// 起播慢到底是“线路吞吐不够”还是“解码 / 渲染慢”，看这条日志就够了：
    /// 速度与已读字节都在里面，**不含 URL / 令牌**。每 [`NET_LOG_INTERVAL`] 最多一条，
    /// 缓冲来回抖动时不会刷屏。
    fn log_net_progress(&mut self) {
        let state = self.session.state();
        if !matches!(state, SessionState::Opening | SessionState::Buffering) {
            self.last_net_log = None;
            return;
        }
        if self
            .last_net_log
            .is_some_and(|at| at.elapsed() < NET_LOG_INTERVAL)
        {
            return;
        }
        let Some(metrics) = self.host.borrow().engine_metrics() else {
            return;
        };
        let speed_bps = metrics.cache_speed_bps.or(metrics.raw_input_rate_bps);
        if speed_bps.is_none() && metrics.stream_pos.is_none() {
            // 还没开始读（或引擎刚复位）：没有可报的值，别写一条全是 null 的日志。
            return;
        }
        self.last_net_log = Some(Instant::now());
        // 与 `metrics.net.bitrate_bps` 同一条取数逻辑（含重试的兜底）。
        let bitrate_bps = self.bitrate_bps();
        tracing::info!(
            target: "nova_app",
            state = ?state,
            speed_bps = speed_bps,
            speed_mbps = speed_bps.map(|bps| bps as f64 * 8.0 / 1_000_000.0),
            stream_pos = metrics.stream_pos,
            file_size = metrics.file_size,
            fw_bytes = metrics.fw_bytes,
            bitrate_bps = bitrate_bps,
            "起播网络进度"
        );
    }

    /// 安排一次自动重连（指数退避，上限 [`MAX_AUTO_RETRY`] 次）。
    fn schedule_reconnect(&mut self) {
        if self.auto_retry >= MAX_AUTO_RETRY {
            // 次数用尽：交给用户决定（错误卡上的"重试"按钮会重置计数）。
            self.error =
                Some("连接中断，已重试多次仍失败。检查服务器是否在运行，或稍后再试。".to_owned());
            return;
        }
        self.auto_retry += 1;
        let backoff_ms = 500u64.saturating_mul(1 << (self.auto_retry - 1).min(4));
        self.retry_at =
            Some(std::time::Instant::now() + std::time::Duration::from_millis(backoff_ms));
        // 重连期间显示"缓冲中"，而不是错误卡：用户不需要为一次网络抖动做决定。
        self.error = None;
        self.dirty = true;
        tracing::info!(
            attempt = self.auto_retry,
            backoff_ms,
            "连接中断，准备自动重连"
        );
    }

    /// 到点就重连。
    fn reconnect_if_due(&mut self) {
        let Some(at) = self.retry_at else {
            return;
        };
        if std::time::Instant::now() < at {
            return;
        }
        self.retry_at = None;
        self.retry();
    }

    /// 重试：`session.retry()` 拿到位置，再按同一请求重新 open。
    pub(crate) fn retry(&mut self) {
        let Some(request) = self.request.clone() else {
            // 还没拿到请求：按最后一次起播目标从头再来一遍准备流程。
            let (Some(post), Some(start)) = (self.post.clone(), self.last_start.clone()) else {
                tracing::warn!(
                    has_post = self.post.is_some(),
                    has_start = self.last_start.is_some(),
                    "重试时既没有播放请求也没有可重跑的起播目标，忽略"
                );
                return;
            };
            // 重开的位置用**当前会话已经播到的位置**：`begin` 默认会读存储里的
            // 续播点（上次退出时服务端记的值），直接重跑就会把本次已经播过的一段
            // 丢掉——用户看到的是“按重试，位置回到很久以前甚至 0”。
            //
            // 本次打开还没真的出过画面（`reportable_position()` == None）时不留位置：
            // 没有可信读数，交给 `begin` 的默认规则。
            //
            // 停在片尾（`at_end_of_media()`）时明确从头重播：不能在这里“不留位置”
            // 等 `begin` 去判——它的重播启发式要求 `target` / `pending` 还指向同一条目，
            // 而重试恰恰常发生在两者都已清空之后（取直链失败的错误卡），那时 `Auto`
            // 会读回存储的续播点（常常还贴在片尾），重试结果就是“一打开就在片尾”。
            let resume = if self.at_end_of_media() {
                StartResume::FromStart
            } else {
                self.session
                    .reportable_position()
                    .map_or(StartResume::Auto, StartResume::At)
            };
            self.begin_from(
                start.item_id.as_str(),
                start.source_id.clone(),
                // 偏好传 `None`（与 `replay` 一致）：读数据库里的当前值，
                // 不用起播那一刻的快照。
                None,
                resume,
                &post,
            );
            return;
        };
        let position = self.session.retry();
        self.error = None;
        self.auto_retry = 0;
        self.retry_at = None;
        self.host
            .borrow_mut()
            .enqueue_open(request.with_resume_at(position));
        self.dirty = true;
    }

    /// 播完之后从头重播（同一部片，新会话）。
    ///
    /// 走 [`Player::begin`]：会话代号递增、旧会话交出 `Exit`（服务端收到 `stop` 与
    /// “已看完”）、重新取一次直链，并且由 `begin` 把起播位置钉在 0。不是“慢不慢”
    /// 的问题——同一部片重播就是**新会话**，`session_seq` / 上报队列 / `Started`
    /// 全按这条规则写的（见 `Player::session_seq` 的注释）。
    ///
    /// 不靠 `Session::play`：状态机能表达“回到开头继续”，但引擎还停在 EOF
    /// （mpv `keep-open`），只发 `play` 不会重新出画。
    fn replay(&mut self) {
        let (Some(post), Some(target)) = (
            self.post.clone(),
            self.target.clone().or_else(|| self.pending.clone()),
        ) else {
            tracing::warn!(
                has_post = self.post.is_some(),
                has_target = self.target.is_some() || self.pending.is_some(),
                "重播时缺少取直链入口或当前目标，忽略"
            );
            return;
        };
        let source = Some(target.source_id.as_str().to_owned());
        // 明确“从头重播”：`begin` 的日志据此记下 `reason=replay-from-start`。
        self.begin_from(
            target.item_id.as_str(),
            source,
            None,
            StartResume::FromStart,
            &post,
        );
    }

    /// 退出播放页：先提交一次进度并尽力补发，再停掉引擎与计时器。
    ///
    /// `_ui_position` 是界面自己的读数，**不再使用**：旧实现拿它当
    /// `session.position()` 为 0 时的兜底，结果是两边都可能被污染（界面读数基于节流
    /// 推送的视图，缓冲期它就是上一部片子的位置或 0）。现在只提交
    /// `Session::reportable_position()`：本次打开还没出过画面就一条也不发。
    ///
    /// 返回值是 `Exit` 的完成信号（后台任务 `await` 它，界面线程不等）：上层据此
    /// 决定要不要回拉服务端续播点（没送达时回拉会拿到旧值）。
    pub(crate) fn exit(
        &mut self,
        _ui_position: Duration,
    ) -> Option<tokio::sync::oneshot::Receiver<ExitOutcome>> {
        let exit = self.end_session(SessionEnd::Exit);
        // 会话级的错误也属于这次播放：退出播放页必须一并收尾。只 `session.reset()`
        // 不够——起播早退（没有服务器 / 条目不在缓存）走的是 `fail()` 设置的
        // `self.error`，不清理就会一直被调试通道读成「当前错误」，进另一个条目的
        // 详情页也还在（体检 R4-2）。
        self.error = None;
        self.auto_retry = 0;
        self.retry_at = None;
        // 轨道与选择同样是会话状态：不清的话 `fill_view` 会从 `self.tracks`
        // 重新填出上一部片子的音轨 / 字幕列表。
        self.selector.clear();
        self.tracks = TrackSet::default();
        self.selected_audio = None;
        self.selected_subtitle = SubtitleSelection::Off;
        self.reset_server_subtitles();
        self.request = None;
        self.target = None;
        self.pending = None;
        // 起播目标也属于这次播放：不清的话，退出播放页后错误卡（或调试通道）
        // 上的「重试」会把已经离开的条目重新拉起来。
        self.last_start = None;
        // 界面视图也复位：标题 / 进度 / 时长 / 轨道 / 错误都随会话结束。
        // 音量与静音是用户偏好，`reset_session` 会保留。
        let mut view = self
            .pending_view
            .take()
            .unwrap_or_else(|| self.app.player_view());
        view.reset_session();
        self.pending_view = Some(view);
        self.dirty = true;
        exit
    }

    /// 结束当前会话：停引擎、提交一次 `Exit` 进度（服务端据此把续播点落盘并收到
    /// `stop`），然后按 [`SessionEnd`] 决定要不要把完成信号交回调用方（后台 await）。
    ///
    /// 退出播放页（[`Player::exit`]）与换片（[`Player::begin`] 里已有会话）都走这里。
    /// 换片以前只 `session.reset()`：旧会话最后一段进度既没提交，服务端也收不到 `stop`。
    fn end_session(
        &mut self,
        how: SessionEnd,
    ) -> Option<tokio::sync::oneshot::Receiver<ExitOutcome>> {
        // **顺序**：先停引擎再提交进度。
        //
        // 以前是「提交 → 有界等待补发 → pause」：换片时界面线程被 `flush()` 的
        // `block_on`（上限 1500ms）卡住，这段时间旧片的声音还在放、画面还在动。
        let runtime = self.runtime.clone();
        self.host.borrow_mut().pause(&runtime);

        let progress = self.build_progress();
        // 会话要结束了：补取任务与排期一律作废。晚到的结果没人接收，不会落到已经
        // 结束的会话上；结束之后也不会再发新请求（见 [`Player::service_session_id_refresh`]）。
        let awaiting = self.awaiting_session_id && self.play_session_id.is_none();
        self.clear_session_id_refresh();
        let exit = match how {
            // 离开播放页：只**提交**这一次 `Exit`（`report` + `stop`），把完成信号交给
            // 调用方在后台 `await`——界面线程不 `block_on`。续播点由服务端按它自己的
            // 阈值裁剪，本地无法复刻，所以回拉之前这里不写本地缓存。
            SessionEnd::Exit => match progress {
                // 一直没拿到会话标识：在退出后台流程里**最后补取一次** `PlaybackInfo`。
                // 取到了就用新标识正常发 `Stopped`；取不到就只把本次位置写进本地缓存。
                Some(progress) if awaiting => {
                    let provider = self.provider();
                    Some(self.spawn_exit_session_fetch(provider, progress))
                }
                _ => progress.and_then(|progress| self.progress.submit_exit(progress)),
            },
            // 换片：界面线程一秒都不能停——用户在等着看新片。`Exit` 交给 worker 就是
            // fire-and-forget（worker 会先 `stop` 再补发积压），不回拉、不等待。
            SessionEnd::Switch => {
                let submitted = !awaiting
                    && progress
                        .map(|progress| self.progress.submit(ProgressTrigger::Exit, progress))
                        .unwrap_or(false);
                tracing::debug!(
                    submitted,
                    awaiting_session_id = awaiting,
                    "结束播放会话：进度已交给上报 worker（换片不等待补发）"
                );
                None
            }
        };
        self.session.reset();
        exit
    }

    /// 进程退出前的收尾（落盘补发文件）。
    pub(crate) fn shutdown(&mut self) {
        if self.progress_reportable()
            && let Some(progress) = self.build_progress()
        {
            self.progress.submit(ProgressTrigger::Exit, progress);
        }
        self.progress.shutdown();
    }

    // ---- 内部 ----

    /// 当前 provider：起播与起播前刷新用它（测试可注入假 provider）。
    fn provider(&self) -> Option<Arc<dyn nova_provider::MediaProvider>> {
        #[cfg(test)]
        if let Some(provider) = &self.provider {
            return Some(Arc::clone(provider));
        }
        self.local.provider_dyn()
    }

    fn fail(&mut self, message: &str) {
        self.error = Some(message.to_owned());
        self.session.fail(PlaybackError::engine(message));
        self.dirty = true;
        // 立刻把错误态排进待提交视图：早退路径（没有服务器 / 条目不在缓存）
        // 不走 `tick`，不能等下一拍才把错误卡显示出来。
        self.push_view(true);
    }

    /// 起播前刷新条目与资源（best effort，短预算）。
    ///
    /// 为什么必须做：进度是**跨进程、跨设备**的状态，服务端才是事实来源。只读本地缓存会出现
    /// "上次播到 45s，这次从 0 开始"，以及"服务端已经标记看完，本地还显示继续观看"。
    ///
    /// 会话标识与资源出自**同一次** `PlaybackInfo`
    /// （`MediaProvider::sources_with_session`），所以中间插不进别的 `PlaybackInfo`——
    /// 旧实现是「先 `sources()`、再查"最近一次"」，播放期间的详情页刷新恰好夹在两次
    /// 调用之间时，本会话就会拿到别人的标识。失败 / 超时才没有标识：拿条目上的旧记录
    /// 顶替会让本会话的 `stop` 带旧标识。
    ///
    /// **预算分两档**（这段是同步阻塞起播的，所以平时必须短）：
    /// - 本地缓存里已经有播放源：[`STARTUP_REFRESH_BUDGET`]（400ms）到点就退回缓存，
    ///   片子照样能播，只是可能少一次续播点刷新；
    /// - 本地**没有**播放源：[`STARTUP_REFRESH_NO_SOURCE_BUDGET`]（10s）。这时超时
    ///   不是“退回缓存就好”，而是**根本播不了**——真机上剧集单集第一次起播（本地从没
    ///   存过这一集的 `PlaybackInfo`）就撞在这上面：400ms 一到退回空缓存，报
    ///   「这个条目没有可播放的版本」，而重试时后台补取已经把缓存填上了。
    fn refresh_before_play(
        &mut self,
        item: nova_core::MediaItem,
        sources: Vec<nova_core::MediaSource>,
    ) -> StartupRefresh {
        let Some(provider) = self.provider() else {
            return StartupRefresh::Cached(item, sources, None);
        };
        let local_playable = !sources.is_empty();
        let budget = if local_playable {
            STARTUP_REFRESH_BUDGET
        } else {
            STARTUP_REFRESH_NO_SOURCE_BUDGET
        };
        let id = item.id.clone();
        let item_id = item.id.clone();
        let refreshed = self.runtime.block_on(async {
            match tokio::time::timeout(budget, async {
                let fresh = provider.item(&id).await?;
                // 同一个响应里带回资源与会话标识：不再「先 `sources()`、再查最近一次」。
                let playback = provider.sources_with_session(&id).await?;
                Ok::<_, nova_provider::ProviderError>((
                    fresh,
                    playback.sources,
                    playback.play_session_id,
                ))
            })
            .await
            {
                Ok(Ok(pair)) => Ok(pair),
                Ok(Err(error)) => {
                    tracing::debug!(%error, "起播前刷新失败");
                    Err(RefreshMiss::Failed)
                }
                Err(_) => {
                    tracing::debug!(budget_ms = budget.as_millis(), "起播前刷新超时");
                    Err(RefreshMiss::Timeout)
                }
            }
        });
        match refreshed {
            Ok((fresh, fresh_sources, session)) if !fresh_sources.is_empty() => {
                self.cache_refreshed(&fresh, &fresh_sources);
                StartupRefresh::Refreshed(fresh, fresh_sources, session)
            }
            Ok((fresh, _fresh_sources, session)) => {
                // 服务器明确回了条目，但里面没有播放源。
                self.cache_refreshed(&fresh, &sources);
                if local_playable {
                    StartupRefresh::Cached(fresh, sources, session)
                } else {
                    // 服务器说没有版本：重试也没用，除非服务端上文件被补回。
                    StartupRefresh::Unavailable(NO_PLAYABLE_SOURCE_MESSAGE)
                }
            }
            // 刷新失败 / 超时：拿不到本会话的标识。**不猜**：条目上的“最近一次”
            // （`stamp` 的兜底）属于上一次 `PlaybackInfo`，服务端认不认它没有任何
            // 已验证的依据。改成在后台补取 `PlaybackInfo`：它给的标识与正常起播
            // 路径同源，拿到之后才恢复上报（`awaiting_session_id`）；在那之前一条
            // 实时进度都不发。一次没取到就按退避继续试（`service_session_id_refresh`），
            // 直到拿到或会话结束；退出时再补最后一次。
            // 直链（`stream_target`）只按已有资源拼地址、不再取 `PlaybackInfo`，所以
            // 这条补取是拿标识的唯一机会。
            Err(_) if local_playable => {
                self.spawn_session_id_refresh(provider, item_id);
                StartupRefresh::Cached(item, sources, None)
            }
            // 本地也没有：没等到服务器的答复就没有任何可播的东西，直接报错。
            // 文案区分“服务器没响应”（可重试）与“服务器说没有版本”（上一条分支）。
            Err(miss) => StartupRefresh::Unavailable(match miss {
                RefreshMiss::Failed => STARTUP_REFRESH_FAILED_MESSAGE,
                RefreshMiss::Timeout => STARTUP_REFRESH_TIMEOUT_MESSAGE,
            }),
        }
    }

    /// 后台补取一次 `PlaybackInfo`（一次请求；失败后由 [`Player::service_session_id_refresh`]
    /// 按退避再调）。
    ///
    /// 结果由 [`Player::adopt_refreshed_session_id`] 在心跳里落地。失败（或服务端
    /// 没给标识）时本会话一直停在“不知道”：不上报，也不拿旧标识顶替。
    fn spawn_session_id_refresh(
        &mut self,
        provider: Arc<dyn nova_provider::MediaProvider>,
        id: ItemId,
    ) {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        self.id_refresh = Some(receiver);
        self.awaiting_session_id = true;
        // 请求在飞：排期先清掉，免得同一时刻发两次。
        self.id_retry.at = None;
        self.runtime.spawn(async move {
            let session = match provider.sources_with_session(&id).await {
                Ok(playback) => playback.play_session_id,
                Err(error) => {
                    tracing::debug!(
                        %error,
                        item = id.as_str(),
                        "后台补取会话标识失败：不猜标识，等下一次补取"
                    );
                    None
                }
            };
            if sender.send(session).is_err() {
                tracing::debug!("后台补取的会话标识无人接收（会话已经结束 / 换掉）");
            }
        });
    }

    /// 心跳里推进会话标识的补取：落地结果，必要时按退避再发一次请求。
    ///
    /// 会话结束（`exit` / 换片）时字段已被 [`Player::clear_session_id_refresh`] 清空，
    /// 这里直接返回：**结束之后不再发请求**。同理，`Ended` / `Failed` / `Idle` 的
    /// 会话也不再补取（这次观看已经结束，退出时会再单独试一次）。
    fn service_session_id_refresh(&mut self) {
        if !self.awaiting_session_id {
            return;
        }
        if self.id_refresh.is_some() {
            self.adopt_refreshed_session_id();
            return;
        }
        if self.play_session_id.is_some() {
            self.awaiting_session_id = false;
            self.id_retry.clear();
            return;
        }
        let state = self.session.state();
        if !matches!(
            state,
            SessionState::Opening
                | SessionState::Playing
                | SessionState::Paused
                | SessionState::Buffering
        ) {
            return;
        }
        let now = Instant::now();
        if state == SessionState::Paused {
            // 暂停期间不发请求：用户没在看、位置也不会变，补到的标识这一刻也用不上。
            self.id_retry.pause(now);
            return;
        }
        if self.id_retry.resume() {
            // 暂停超过上限：排期已经在 `pause` 里丢掉，这里从第一步重新开始退避
            // （恢复后不立刻发请求）。
            self.id_retry.schedule(now);
            tracing::debug!(
                item = self.target.as_ref().map(|target| target.item_id.as_str()),
                "恢复播放：重新开始补取会话标识的退避"
            );
            return;
        }
        if !self.id_retry.due(now) {
            return;
        }
        let Some(provider) = self.provider() else {
            return;
        };
        let Some(item_id) = self.target.as_ref().map(|target| target.item_id.clone()) else {
            return;
        };
        tracing::debug!(
            item = item_id.as_str(),
            failures = self.id_retry.failures,
            "按退避补取会话标识"
        );
        self.spawn_session_id_refresh(provider, item_id);
    }

    /// 心跳里落地后台补取的会话标识，并排下一次补取。
    fn adopt_refreshed_session_id(&mut self) {
        let Some(mut receiver) = self.id_refresh.take() else {
            return;
        };
        match receiver.try_recv() {
            Ok(Some(session)) => {
                self.play_session_id = Some(session);
                self.awaiting_session_id = false;
                self.id_retry.clear();
                tracing::info!(
                    item = self.target.as_ref().map(|target| target.item_id.as_str()),
                    "后台补取的会话标识已经拿到，本会话从这里开始上报进度"
                );
            }
            Ok(None) => {
                // 服务端这次没给标识（或请求失败）：保持“不知道”，按退避再取。
                self.id_retry.schedule(Instant::now());
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                self.id_refresh = Some(receiver);
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                tracing::debug!("后台补取的会话标识任务已结束但没有结果：按退避再取");
                self.id_retry.schedule(Instant::now());
            }
        }
    }

    /// 会话结束：补取任务与退避排期一律作废。
    ///
    /// 晚到的结果没人接收（`id_refresh` 已丢），所以落不到已经结束的会话上；
    /// `awaiting_session_id` 也清掉，否则下一段逻辑还会以为在等标识。
    fn clear_session_id_refresh(&mut self) {
        self.id_refresh = None;
        self.awaiting_session_id = false;
        self.id_retry.clear();
    }

    /// 退出时仍不知道会话标识：在退出后台流程里**最后补取一次** `PlaybackInfo`。
    ///
    /// 取到 → 用新标识正常发 `Stopped`（带本次位置），结果原样交回（`Sent` → 回拉照常）。
    /// 取不到 → [`ExitOutcome::NotReported`]：不上报（不猜标识），把本次位置写进本地
    /// 缓存（只回填续播点），并 warn 一句“本次进度未同步到服务端”。
    fn spawn_exit_session_fetch(
        &self,
        provider: Option<Arc<dyn nova_provider::MediaProvider>>,
        progress: PlaybackProgress,
    ) -> tokio::sync::oneshot::Receiver<ExitOutcome> {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let local = Arc::clone(&self.local);
        let handle = self.progress.clone();
        self.runtime.spawn(async move {
            let item_id = progress.item_id.clone();
            let session = match provider {
                Some(provider) => match tokio::time::timeout(
                    EXIT_SESSION_FETCH_TIMEOUT,
                    provider.sources_with_session(&item_id),
                )
                .await
                {
                    Ok(Ok(playback)) => playback.play_session_id,
                    Ok(Err(error)) => {
                        tracing::debug!(
                            %error,
                            item = item_id.as_str(),
                            "退出时补取会话标识失败：本次进度不猜标识"
                        );
                        None
                    }
                    Err(_) => {
                        tracing::debug!(
                            item = item_id.as_str(),
                            "退出时补取会话标识超时：本次进度不猜标识"
                        );
                        None
                    }
                },
                None => None,
            };
            let Some(session) = session else {
                cache_unsynced_position(&local, &progress);
                let _ = sender.send(ExitOutcome::NotReported);
                return;
            };
            let mut progress = progress;
            progress.play_session_id = Some(session);
            let outcome = match handle.submit_exit(progress.clone()) {
                Some(wait) => match wait.await {
                    Ok(outcome) => outcome,
                    Err(_) => ExitOutcome::NotSent {
                        unauthorized: false,
                    },
                },
                // 没有上报通道（离线 / 进程正在退出）：同样只能把进度留在本地。
                None => ExitOutcome::NotReported,
            };
            if matches!(outcome, ExitOutcome::NotReported) {
                cache_unsynced_position(&local, &progress);
            }
            let _ = sender.send(outcome);
        });
        receiver
    }

    /// 起播前刷新拿到的条目 / 播放源写回缓存。
    ///
    /// **只写缓存，不碰界面模型**（`state.detail/series`、焦点都不动）。从首页 hero、
    /// 继续观看、搜索、调试通道 `open` + `key Enter` 起播的条目以前永远没有播放源，
    /// 离线重播不了；
    /// 错误卡「重试」也靠这里把播放源补上。
    fn cache_refreshed(&self, item: &nova_core::MediaItem, sources: &[nova_core::MediaSource]) {
        // 取样在写的一刻：这一步是起播链路里同步的收尾，没有跨 await 的在飞窗口，
        // 代次守卫只防“写之前恰好切了服务器”。
        let snapshot = self.local.server_snapshot();
        if let Err(error) = self.local.cache_item_and_sources(snapshot, item, sources) {
            tracing::warn!(
                %error,
                item = item.id.as_str(),
                "起播刷新写缓存失败（本次仍用刷新到的数据起播）"
            );
        }
    }

    fn build_progress(&self) -> Option<PlaybackProgress> {
        // **只有本次打开真的出过画面之后的位置才可以上报**（见
        // `Session::reportable_position`）：缓冲期不提交任何东西，服务端已有的续播点
        // 既不会被写成上一部的位置，也不会被清成 0（体检 R5-1 / W5-2 实证）。
        let position = self.session.reportable_position()?;
        self.build_progress_at(position)
    }

    fn build_progress_at(&self, position: Duration) -> Option<PlaybackProgress> {
        let target = self.target.as_ref()?;
        let duration = self.session.duration().or(target.duration);
        let played = duration
            .map(|total| {
                total.saturating_sub(position) <= self.prefs.finished_threshold && !total.is_zero()
            })
            .unwrap_or(false);
        Some(PlaybackProgress {
            session_seq: self.session_seq,
            // 服务端会话标识（`PlaySessionId`）绑在**本会话**上：起播时（
            // `refresh_before_play`）就快照进 `Player`，这里原样带走。不能等到发送时
            // 按条目去查"最近一次"——重播 / 任何一次再取 `PlaybackInfo` 都会覆盖它。
            play_session_id: self.play_session_id.clone(),
            item_id: target.item_id.clone(),
            source_id: target.source_id.clone(),
            position,
            duration,
            played,
            paused: self.session.state() != SessionState::Playing,
            method: PlayMethod::DirectPlay,
        })
    }

    fn report(&mut self, trigger: ProgressTrigger) {
        if !self.progress_reportable() {
            tracing::debug!(
                ?trigger,
                "本会话还没有服务端会话标识：这次进度不上报（等后台补取的标识）"
            );
            return;
        }
        if let Some(progress) = self.build_progress() {
            self.progress.submit(trigger, progress);
        }
    }

    /// 这次会话能不能上报实时进度。
    ///
    /// 只挡“起播前刷新没拿到会话标识、后台补取还没回来”的那一段：没有标识的上报
    /// 服务端会当成“没有媒体信息的会话”丢掉（实测），带一个上一会话的旧标识则是
    /// 碰运气（服务端行为未验证）。两者都不做：等 `id_refresh` 把新标识带回来。
    fn progress_reportable(&self) -> bool {
        !self.awaiting_session_id
    }

    /// 把用户刚选的轨道语言提到偏好列表最前面（下次自动选同一条）。
    fn remember_language(&mut self, audio: bool, language: &nova_core::Language) {
        if language.is_undetermined() {
            return;
        }
        let language = language.clone();
        // 本地快照先改：本次会话立刻按新顺序选轨，不依赖落库成功。
        remember_language_in(&mut self.prefs, audio, &language);
        self.save_preferences(|prefs| remember_language_in(prefs, audio, &language));
    }

    fn remember_subtitle_off(&mut self) {
        self.prefs.subtitle_mode = nova_core::SubtitleMode::Never;
        self.save_preferences(|prefs| prefs.subtitle_mode = nova_core::SubtitleMode::Never);
    }

    /// 在库里改一处偏好，并让本地快照取**落库后的整条值**。
    ///
    /// 只改一个字段就走 [`Database::update_preferences`](nova_storage::Database::update_preferences)：
    /// 以前拿 `self.prefs` 整条覆盖写，
    /// 这个快照可能是几分钟前启动时读的，会把别的线程（设置页的刮削开关）刚写进去的字段
    /// 一起盖回旧值。落库结果同时替换快照，快照里也不再有陈旧的字段。
    ///
    /// 失败只记日志：轨道已经切好了，存偏好失败不该影响播放（本地快照的改动保留）。
    fn save_preferences(&mut self, mutate: impl FnOnce(&mut UserPreferences)) {
        match self.local.db.update_preferences(mutate) {
            Ok(preferences) => self.prefs = preferences,
            Err(error) => tracing::warn!(%error, "写回用户偏好失败"),
        }
    }

    fn request_redraw(&self) {
        self.app.ui().window().request_redraw();
    }

    /// 把引擎状态写进 `PlayerView`。
    ///
    /// **不在这里调 `App::set_player`**：那个调用会同步触发 nova-ui 的播放页回调
    /// （例如字幕安全区），回调又要改播放器状态——如果此时 `Shell::player` 还被
    /// 借用着就会炸 `RefCell`。所以只排队，由 `Shell` 在放下借用之后统一提交。
    fn push_view(&mut self, force: bool) {
        if !force && !self.dirty && self.last_push.elapsed() < VIEW_INTERVAL {
            return;
        }
        self.last_push = Instant::now();
        self.dirty = false;

        let mut view = self
            .pending_view
            .take()
            .unwrap_or_else(|| self.app.player_view());
        self.fill_view(&mut view);
        self.pending_view = Some(view);
    }

    /// 取走待提交的视图（`Shell` 放下借用后调用 `App::set_player`）。
    pub(crate) fn take_pending_view(&mut self) -> Option<PlayerView> {
        self.pending_view.take()
    }

    /// 是否还有**活会话**（起播后到 [`Player::exit`] / 收尾之前）。
    ///
    /// 界面宿主的 `has_player` / `live_player_view` 用它判断“还该不该报告一个会话”：
    /// 退出播放页后播放器对象**留在槽里**（复用引擎与音量 / 静音），但会话已经收尾
    /// （`Session::reset` → `Idle`），这时不能再拿它当一个正在播的会话（复审 🟡1）。
    /// 当前会话资源声明的码率（bps）：`target` → `pending` → 最后一次起播
    /// （[`StartPoint::bitrate`]）。
    ///
    /// 重试会重新取一次直链，这段时间 `target` / `pending` 都可能是 `None`，只看前两者
    /// `metrics.net.bitrate_bps` 会变成 `null`（复审 🟡4）。最后一次起播的码率与本次
    /// 会话同一个资源，重试、跨片之后都还能拿到。
    fn bitrate_bps(&self) -> Option<u64> {
        self.target
            .as_ref()
            .or(self.pending.as_ref())
            .and_then(|target| target.bitrate)
            .or_else(|| self.last_start.as_ref().and_then(|start| start.bitrate))
    }

    pub(crate) fn session_alive(&self) -> bool {
        self.session.state() != SessionState::Idle
    }

    /// 测试：开一个占位会话（不取直链、不建引擎），让界面层的“活会话”判定可测。
    #[cfg(test)]
    pub(crate) fn start_session_for_test(&mut self) {
        self.session
            .begin(Duration::ZERO, Some(Duration::from_secs(60)));
        self.session.handle(EngineEvent::FirstFrame);
    }

    /// 测试：替换进度上报句柄（回拉顺序 / 失败分支要用假 sink 观测 `Exit`）。
    #[cfg(test)]
    pub(crate) fn use_progress_for_test(
        &mut self,
        local: &Arc<Local>,
        runtime: &tokio::runtime::Handle,
        sink: Arc<dyn nova_playback::ProgressSink>,
    ) {
        self.progress = sink::Progress::for_test(local, runtime, sink);
    }

    /// 测试：把 best-effort 的 `flush` 阶段卡住。
    #[cfg(test)]
    pub(crate) fn set_flush_gate_for_test(&mut self, gate: Arc<tokio::sync::Semaphore>) {
        self.progress.set_flush_gate(gate);
    }

    /// 测试：往上报队列里塞一条与本会话无关的失败项。
    #[cfg(test)]
    pub(crate) fn queue_progress_for_test(&mut self, progress: nova_core::PlaybackProgress) {
        self.progress.queue_progress_for_test(progress);
    }

    /// 测试：开一个有**起播目标**与给定位置的占位会话。
    ///
    /// `build_progress()` 需要 `target` 才能产出进度（进度上报用它），所以“退出播放
    /// 上报完再回拉服务端观看状态”的回归测试要能构造出这个状态。
    #[cfg(test)]
    pub(crate) fn start_session_at_for_test(
        &mut self,
        item_id: &str,
        position: Duration,
        duration: Duration,
    ) {
        self.target = Some(Target {
            item_id: ItemId::new(item_id),
            source_id: nova_core::SourceId::new("src-test"),
            title: "测试".to_owned(),
            subtitle: None,
            duration: Some(duration),
            bitrate: None,
        });
        self.session.begin(position, Some(duration));
        self.session.handle(EngineEvent::FirstFrame);
    }

    /// 测试：把本会话摆成“一直没拿到服务端会话标识”（退出时走最后一次补取 →
    /// [`ExitOutcome::NotReported`]）。
    #[cfg(test)]
    pub(crate) fn mark_awaiting_session_id_for_test(&mut self) {
        self.play_session_id = None;
        self.id_refresh = None;
        self.id_retry.clear();
        self.awaiting_session_id = true;
    }

    /// 当前播放状态的一份**即时**视图（不走 `pending_view` 的节流）。
    ///
    /// 调试通道读状态必须用它：`UiState.player` 只有在 `set_player` 被调用时才更新，
    /// 而 `set_player` 受 `VIEW_INTERVAL` 节流，读它会把"正在播放"读成"暂停"——
    /// 我就因为这个误判过"播放器按钮点不动"。
    pub(crate) fn live_view(&mut self) -> PlayerView {
        // 用**尚未提交**的待提交视图做底：它比 `App` 里的上一拍视图新（`begin`
        // 刚复位完会话、还没轮到 `Shell` 提交时，调试通道读到的也必须是新会话）。
        let mut view = match self.pending_view.clone() {
            Some(view) => view,
            None => self.app.player_view(),
        };
        self.fill_view(&mut view);
        view
    }

    fn fill_view(&mut self, view: &mut PlayerView) {
        let state = self.session.state();
        view.position = self.session.position();
        view.duration = self.session.duration();
        // 显式的"播完"标志：时长未知时位置推不到时长，续播点贴片尾时位置又会
        // 在 Opening 首帧里就 >= 时长，两者都不能用 `position >= duration` 判定。
        view.ended = state == SessionState::Ended;
        // 自动重连排期中也算“缓冲中”：这时引擎刚报错、会话处于 `Failed`，否则界面会
        // 在错误被压掉之后露出一个既不在播、也不在缓冲的空状态（复审 🔴2）。
        view.buffering = state == SessionState::Buffering
            || self.session.show_spinner()
            || self.retry_at.is_some();
        view.playing = matches!(
            state,
            SessionState::Opening | SessionState::Playing | SessionState::Buffering
        );
        view.volume = self.volume;
        view.muted = self.muted;
        view.rate = self.rate;
        view.subtitle_delay = self.subtitle_delay as f32;
        if let Some(target) = &self.target {
            view.title = target.title.clone();
            view.subtitle = target.subtitle.clone();
        }

        // 自动重连排期中不显示会话里的错误（`Network` / `Stalled`）：重连马上就到，
        // 错误卡只会闪一下再消失。用户明确的失败（`self.error`，如取直链失败）照常显示。
        let message = self.error.clone().or_else(|| {
            if self.retry_at.is_some() {
                return None;
            }
            self.session.error().map(|error| error.hint().to_owned())
        });

        match message {
            Some(message) => {
                view.error = Some(message);
                view.error_action = Some("重试".to_owned());
                view.buffering = false;
                if !view.controls_visible {
                    let _ = view.set_controls_visible(true);
                }
            }
            None => {
                view.error = None;
                view.error_action = None;
            }
        }

        view.audio_tracks = view::audio_tracks(&self.tracks, self.selected_audio);
        view.subtitle_tracks = view::subtitle_tracks(&self.tracks, &self.selected_subtitle);
        // 服务端外挂轨选中时，引擎里那条“本地外挂”只是它的临时文件载体；菜单用
        // 服务端独立编号那一行打勾，不能再把引擎轨同时标成选中（两个勾、两种来源）。
        // 本地文件入口没有 `selected_server_subtitle`，所以引擎外挂轨照常显示并打勾。
        if self.selected_server_subtitle.is_some() {
            view.subtitle_tracks.retain(|item| {
                self.tracks
                    .subtitle_at(item.index)
                    .is_none_or(|stream| !stream.is_external)
            });
        }
        view.subtitle_tracks.extend(view::server_subtitle_tracks(
            &self.server_subtitles,
            self.selected_server_subtitle,
        ));
        view.subtitle_notice = self.subtitle_notice.clone();

        let diagnostics = self.host.borrow().diagnostics().unwrap_or_default();
        view.hwdec_notice = diagnostics.hwdec_notice();
        let size = self.host.borrow().video_size();
        view.engine_line = Some(view::engine_line(&diagnostics, size));
        if let Some(image) = self.host.borrow().frame_image() {
            // `nova-ui` 的 `player_data` 从 `ImageStore` 取 `frame`，所以帧图走
            // `set_backdrop` 同一个入口（键与背景图一致，退出播放页后会被真背景覆盖）。
            if let Some(target) = &self.target {
                self.app.set_backdrop(target.item_id.as_str(), image);
            }
        }
    }
}

/// 字幕上抬量：窗口逻辑像素 → **画面**高度的百分比（mpv `sub-pos` 的坐标系）。
///
/// `safe_inset_px` 是从窗口底边到控制块顶边的距离 + 安全间距（逻辑像素）；
/// `window_logical` 是窗口逻辑尺寸；`video` 是画面像素尺寸（拿不到时按“画面铺满窗口”）。
///
/// 关键：mpv 的 `sub-pos` 百分比相对**画面**高度，不是窗口高度。letterbox 时画面
/// 比窗口矮、上下各有一条黑边，字幕原位在画面底边（= 窗口底部往上一条黑边），
/// 所以先减掉下方黑边，再除以画面高度。读不到窗口尺寸（ 0 / 非有限值）或没有
/// 需要抬起的距离时返回 0（= 不抬，回到 mpv 原位）：宁可不抬，也不能因为一个
/// 坏读数把字幕推到画面中间。
fn subtitle_lift_percent(
    safe_inset_px: i64,
    window_logical: (f64, f64),
    video: Option<(u32, u32)>,
) -> i64 {
    let (window_w, window_h) = window_logical;
    if safe_inset_px <= 0
        || !window_w.is_finite()
        || !window_h.is_finite()
        || window_w <= 0.0
        || window_h <= 0.0
    {
        return 0;
    }
    // 画面按 `contain` 缩放到窗口内（mpv 默认 `keepaspect`）：宽度受限时上下留黑边，
    // 高度受限时左右留黑边（后者不影响纵向换算）。没有画面尺寸时按无黑边处理。
    let (picture_h, letterbox_bottom) = match video {
        Some((video_w, video_h)) if video_w > 0 && video_h > 0 => {
            let picture_h = (window_w * f64::from(video_h) / f64::from(video_w)).min(window_h);
            (picture_h, (window_h - picture_h) / 2.0)
        }
        _ => (window_h, 0.0),
    };
    let lift_px = safe_inset_px as f64 - letterbox_bottom;
    if lift_px <= 0.0 {
        return 0;
    }
    let percent = (lift_px * 100.0 / picture_h).round();
    percent.clamp(0.0, 90.0) as i64
}

/// 把用户刚选的轨道语言提到偏好列表最前面。
///
/// 抽成自由函数是为了同一段改动能跑两次：一次在本地快照上（立刻生效），
/// 一次在 `update_preferences` 的事务里（落库）。两处必须同口径，否则快照与库会分叉。
fn remember_language_in(prefs: &mut UserPreferences, audio: bool, language: &nova_core::Language) {
    let list = if audio {
        &mut prefs.audio_languages
    } else {
        &mut prefs.subtitle_languages
    };
    list.retain(|existing| !existing.matches(language));
    list.insert(0, language.clone());
    // 选中字幕 = 用户想要字幕：把模式从 Never / 其它档位抬到 Always。
    if !audio {
        prefs.subtitle_mode = nova_core::SubtitleMode::Always;
    }
}

/// 把 provider 的错误翻译成可行动的中文（不含 URL / 令牌）。
fn player_error_text(error: &nova_provider::ProviderError) -> String {
    /// 网络类错误的统一文案（与 `PlaybackError::Network`、`Status` 的横幡同口径）。
    const NETWORK_TEXT: &str = "服务器不可达，检查网络或服务器状态";
    match error {
        // 本机没有令牌：请求根本没发出去，说“未登录”而不是“状态已失效”。
        nova_provider::ProviderError::NoToken => "尚未登录，无法获取播放地址".to_owned(),
        nova_provider::ProviderError::Unauthorized => "登录状态已失效，请重新登录服务器".to_owned(),
        nova_provider::ProviderError::NotFound => {
            "服务器上找不到这个文件，可能已被移动或删除".to_owned()
        }
        nova_provider::ProviderError::Network(_) => NETWORK_TEXT.to_owned(),
        // 5xx / 429 是“服务器暂时不行”（526 = 反代 SSL 握手失败也很常见），与
        // `ProviderError::is_transient()` 同口径：可重试，**不能**提示重新登录——
        // 登录状态没坏，这么写会让用户跑去重登而问题不在那里。
        nova_provider::ProviderError::Http {
            status: 429 | 500..=599,
        } => NETWORK_TEXT.to_owned(),
        _ => "无法从服务器取得播放地址，稍后重试".to_owned(),
    }
}

/// 选一个可播放版本。
fn pick_source(
    sources: &[nova_core::MediaSource],
    wanted: Option<&str>,
) -> Option<nova_core::MediaSource> {
    if let Some(wanted) = wanted {
        if let Some(found) = sources.iter().find(|source| source.id.as_str() == wanted) {
            return Some(found.clone());
        }
    }
    sources.first().cloned()
}

/// 本次进度没能同步到服务端（一直没拿到 `PlaySessionId`）：把**本次位置**写进本地缓存。
///
/// 回填 `user_data`（走 `Database::update_item_watch_state`，`updated_at` 不动，所以「最近
/// 添加」的排序不会被一次播放打乱），让本次运行里的续播点是对的：
///
/// - 没看完：只回填 `resume_position`，`played` / `played_percentage` 原样保留；
/// - **本次已经看到片尾**（`progress.played`，判据与上报同源：剩余时长 ≤
///   `finished_threshold`）：与服务端标记看完同一口径——`played = true`、
///   `played_percentage = 100`、续播点清零。否则服务端那边没收到这次上报，本地却还留着
///   一个接近片尾的续播点，这一集就会永远挂在「继续观看」里（`played` 为真时详情文案
///   也才能落到「播放」而不是「继续」）。
///
/// **已知限制**：下一次与服务端同步时，这个值会被服务端的旧值覆盖——Emby 会丢弃不带
/// `PlaySessionId` 的 `PlaybackStopped`（见 `docs/roadmap.md`）。
fn cache_unsynced_position(local: &Local, progress: &PlaybackProgress) {
    if let Some(server) = local.server_id() {
        match local.db.item(&server, &progress.item_id) {
            Ok(Some(mut item)) => {
                if progress.played {
                    item.user_data.played = true;
                    item.user_data.played_percentage = Some(100.0);
                    item.user_data.resume_position = Duration::ZERO;
                } else {
                    item.user_data.resume_position = progress.position;
                }
                match local.db.update_item_watch_state(&server, &item) {
                    Ok(written) => tracing::debug!(
                        item = progress.item_id.as_str(),
                        written,
                        played = progress.played,
                        resume_ms =
                            u64::try_from(progress.position.as_millis()).unwrap_or(u64::MAX),
                        "本次进度没能同步到服务端，已把续播点写进本地缓存"
                    ),
                    Err(error) => tracing::warn!(
                        %error,
                        item = progress.item_id.as_str(),
                        "本次续播点写本地缓存失败"
                    ),
                }
            }
            Ok(None) => tracing::debug!(
                item = progress.item_id.as_str(),
                "本次进度没能同步到服务端，条目也不在本地缓存里：无处可记续播点"
            ),
            Err(error) => tracing::warn!(
                %error,
                item = progress.item_id.as_str(),
                "读本地条目失败，本次续播点无法记到缓存"
            ),
        }
    }
    tracing::warn!(
        item = progress.item_id.as_str(),
        position_ms = u64::try_from(progress.position.as_millis()).unwrap_or(u64::MAX),
        "本次观看进度未同步到服务端（没拿到 PlaySessionId）：只在本地缓存里记录续播点"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use nova_core::{MediaSource, ProviderIds, SourceId};
    use nova_playback::{ManualClock, ProgressSink, ReportError};

    fn source(id: &str) -> MediaSource {
        MediaSource {
            id: SourceId::new(id),
            item_id: ItemId::new("item"),
            name: None,
            container: None,
            size: None,
            bitrate: None,
            runtime: Some(Duration::from_secs(30)),
            streams: Vec::new(),
        }
    }

    /// 复审 🟡：每次会话开始时渲染帧数归零（否则第二部片的 `metrics.fps`
    /// = 两部片的总帧数 / 本部的首帧时长，`capture.frames` 也会带上上一部片的量）。
    #[test]
    fn a_new_session_resets_the_rendered_frame_counter() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        {
            let db = nova_storage::Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&test_server_info(), 1).expect("写服务器");
        }
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let local = Arc::new(Local::open_with(&env, None).expect("打开本地状态"));
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let host = Rc::new(RefCell::new(Host::new(true)));
        // 上一部片渲染过一万帧。
        host.borrow_mut().set_rendered_frames_for_test(10_000);
        let post: Post = Arc::new(|_| {});
        let mut player = Player::new(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
            Rc::clone(&host),
        );
        host.borrow_mut().set_rendered_frames_for_test(10_000);
        assert_eq!(host.borrow().rendered_frames(), 10_000);
        // 条目不在缓存里 → 起播在碰引擎之前失败，但“新会话开始”的复位在它之前。
        player.begin("999999999", None, None, &post);
        assert_eq!(
            host.borrow().rendered_frames(),
            0,
            "新会话必须从 0 开始数帧"
        );
    }

    /// 「加载外挂字幕…」的接线：回执带来**本地路径** → 字幕选择变成 `External` 并真的
    /// 下发给引擎；取消 / 失败 / 上一会话 / 没有在飞请求的回执一律不动轨道。
    ///
    /// 这几条是"别伪造选中"的底线：只有引擎真的收到 `External` 才会在
    /// `TracksChanged` 里多出一条外挂字幕轨，界面再按引擎报的轨道打勾。
    #[test]
    fn subtitle_file_receipts_only_apply_to_the_session_that_asked() {
        let (_dir, _local, mut player, _runtime, _posted) = resume_fixture(true);
        // 模拟"正在播"：`request` 只在引擎请求真正下发后才有值（`on_open_ready`），
        // 这里直接摆成那个状态，用例就不依赖取直链的网络路径。
        player.request = Some(OpenRequest::new("http://127.0.0.1:1/stream"));
        player.session_seq = 3;
        let subtitle_path = std::env::temp_dir().join("nova-subtitle-picker-test.srt");
        let other_path = std::env::temp_dir().join("nova-subtitle-picker-other.ass");

        // 1) 没有在飞请求的回执：整条丢掉（不许凭空改轨道）。
        player
            .on_subtitle_file_picked(1, subtitle_file::PickOutcome::Picked(subtitle_path.clone()));
        assert_eq!(
            player.selected_subtitle,
            SubtitleSelection::Off,
            "没有发起过选择，回执不能改任何东西"
        );
        assert!(
            !subtitle_trace(&player)
                .iter()
                .any(|entry| entry == "subtitle:external"),
            "引擎不该收到外挂字幕命令"
        );

        // 2) 选了本地文件：选择 = External(路径)，并真的交给引擎。
        assert!(player.pick_subtitle_file(), "有会话时应该发起选择");
        let generation = player.subtitle_pick.expect("应有在飞请求").generation;
        player.on_subtitle_file_picked(
            generation,
            subtitle_file::PickOutcome::Picked(subtitle_path.clone()),
        );
        let expected = SubtitleSelection::External {
            path: subtitle_path.display().to_string(),
        };
        assert_eq!(
            player.selected_subtitle, expected,
            "选中项就是用户挑的那个本地文件"
        );
        assert!(
            subtitle_trace(&player)
                .iter()
                .any(|entry| entry == "subtitle:external"),
            "必须真的下发给引擎（sub-add）：{:?}",
            subtitle_trace(&player)
        );
        assert!(player.subtitle_pick.is_none(), "回执用掉后不能再挂着");
        assert!(player.subtitle_notice.is_none(), "成功不该有提示");

        // 3) 取消：无副作用（轨道、提示、在飞请求都不变）。
        assert!(player.pick_subtitle_file());
        let generation = player.subtitle_pick.expect("应有在飞请求").generation;
        player.on_subtitle_file_picked(generation, subtitle_file::PickOutcome::Cancelled);
        assert_eq!(player.selected_subtitle, expected, "取消不改轨道");
        assert!(player.subtitle_notice.is_none(), "取消不弹提示");
        assert!(player.subtitle_pick.is_none());

        // 4) 失败：只给短提示（不含路径），轨道不动。
        assert!(player.pick_subtitle_file());
        let generation = player.subtitle_pick.expect("应有在飞请求").generation;
        player.on_subtitle_file_picked(
            generation,
            subtitle_file::PickOutcome::Failed(subtitle_file::NO_PORTAL),
        );
        assert_eq!(player.selected_subtitle, expected, "失败不改轨道");
        assert_eq!(
            player.subtitle_notice.as_deref(),
            Some(subtitle_file::NO_PORTAL),
            "失败要有可读提示（否则就是点了没反应）"
        );

        // 5) 对话框开着的时候换了会话（`begin` 会 +1 会话代号并清掉在飞请求）：
        //    上一会话的回执照样要丢。
        assert!(player.pick_subtitle_file());
        let stale = player.subtitle_pick.expect("应有在飞请求").generation;
        player.session_seq += 1;
        player.subtitle_pick = None;
        player.on_subtitle_file_picked(
            stale,
            subtitle_file::PickOutcome::Picked(other_path.clone()),
        );
        assert_eq!(
            player.selected_subtitle, expected,
            "上一会话的回执不能污染新会话"
        );

        // 6) 被新一次选择取代的旧回执：也丢（只认最新一次）。
        assert!(player.pick_subtitle_file());
        let older = player.subtitle_pick.expect("应有在飞请求").generation;
        assert!(player.pick_subtitle_file());
        let newest = player.subtitle_pick.expect("应有在飞请求").generation;
        player.on_subtitle_file_picked(
            older,
            subtitle_file::PickOutcome::Picked(other_path.clone()),
        );
        assert_eq!(player.selected_subtitle, expected, "旧回执丢掉");
        player.on_subtitle_file_picked(
            newest,
            subtitle_file::PickOutcome::Picked(other_path.clone()),
        );
        assert_eq!(
            player.selected_subtitle,
            SubtitleSelection::External {
                path: other_path.display().to_string()
            },
            "最新一次回执才生效"
        );

        // 7) 没有会话（还没起播 / 已经退出）时不弹对话框。
        player.request = None;
        assert!(!player.pick_subtitle_file(), "没有会话不该弹文件对话框");
        assert!(player.subtitle_pick.is_none());
    }

    /// 外挂字幕只接**本地绝对路径**：地址（`http://` / `file://`）一律拒绝，绝不交给引擎。
    ///
    /// 理由：引擎的 `SubtitleCache::resolve` 对带 scheme 的地址会走下载分支，而那条分支
    /// 会把播放请求的 header（含服务器令牌）写进对**那个地址**的请求里。用户挑的是本地
    /// 文件，这条路没有理由、也没有权限把令牌发到任意主机上。
    #[test]
    fn external_subtitles_only_take_local_absolute_paths() {
        let (_dir, _local, mut player, _runtime, _posted) = resume_fixture(true);
        player.request = Some(OpenRequest::new("http://127.0.0.1:1/stream"));

        for address in [
            PathBuf::from("http://evil.example/字幕.srt"),
            PathBuf::from("https://evil.example/字幕.srt"),
            PathBuf::from("file:///tmp/字幕.srt"),
            PathBuf::from("relative/字幕.srt"),
        ] {
            player.subtitle_notice = None;
            let before = subtitle_trace(&player).len();
            player.select_subtitle_external(address.clone());
            assert_eq!(
                player.selected_subtitle,
                SubtitleSelection::Off,
                "{address:?} 不该被选中"
            );
            assert_eq!(
                player.subtitle_notice.as_deref(),
                Some(subtitle_file::MISSING_FILE),
                "{address:?} 要给「文件不可用」，不能静默"
            );
            assert_eq!(
                subtitle_trace(&player).len(),
                before,
                "{address:?} 绝不能下发引擎（那条路会把令牌发给这个地址）"
            );
        }
    }

    /// `Host` 测试 trace 里的字幕相关条目。
    fn subtitle_trace(player: &Player) -> Vec<String> {
        let trace = Arc::clone(&player.host.borrow().trace);
        let trace = trace
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        trace
            .iter()
            .filter(|entry| entry.starts_with("subtitle:"))
            .cloned()
            .collect()
    }

    /// 切服务器之后起播：进度上报必须重新绑到新服务器（复审 🔴2）。
    ///
    /// 这个用例只验证**绑定**这一步（`ProviderSink` 固定 provider，不重绑的话
    /// 上报会一直发往旧服务器）；实际 HTTP 落点见
    /// `player::sink::tests::rebinding_after_a_server_switch_reports_to_the_new_server`。
    #[test]
    fn begin_after_a_server_switch_rebinds_progress() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        {
            let db = nova_storage::Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&test_server_info(), 1).expect("写服务器");
            let mut other = test_server_info();
            other.id = nova_core::ServerId::new("srv-player-other");
            other.name = "第二台".to_owned();
            other.base_url = "http://127.0.0.1:2".to_owned();
            db.upsert_server(&other, 2).expect("写第二台");
        }
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let local = Arc::new(Local::open_with(&env, None).expect("打开本地状态"));
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let host = Rc::new(RefCell::new(Host::new(true)));
        let post: Post = Arc::new(|_| {});
        let mut player = Player::new(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
            host,
        );
        let bound = player.progress.server_generation();
        assert_eq!(bound, local.server_generation(), "新建时应绑当前会话");

        // 切到另一台：代次变了，起播前必须重绑。
        local
            .switch_server(&nova_core::ServerId::new("srv-player-other"))
            .expect("切服务器");
        assert_ne!(local.server_generation(), bound);
        // 条目不在缓存里 → 在碰引擎之前失败早退，但重绑发生在它之前。
        player.begin("999999999", None, None, &post);
        assert_eq!(
            player.progress.server_generation(),
            local.server_generation(),
            "起播时进度上报要重新绑到当前服务器"
        );
    }

    /// 体检 R3-3：错误会话不能继承上一部片子的进度 / 时长 / 标题 / 倍速 / 字幕延迟。
    ///
    /// 用真实 `Player` + 无头 Slint 后端 + 一个没有任何条目的本地缓存：
    /// “本地缓存里没有这个条目”在**调用引擎之前**就早退，所以这条路径根本不需要 mpv。
    /// 上一会话的界面与状态直接按真实播放后的样子摆好（播放位置 / 时长 / 倍速 /
    /// 字幕延迟），再开始新会话，断言界面拿到的即时视图没有继承任何一项。
    #[test]
    fn failed_session_does_not_inherit_the_previous_sessions_progress() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        {
            let db = nova_storage::Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&test_server_info(), 1).expect("写服务器");
        }
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let local = Arc::new(Local::open_with(&env, None).expect("打开本地状态"));
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        // 多线程 runtime：这个 `Local` 有服务器（也就有 provider），换片时
        // `end_session()` 会 `block_on` 等上报 worker 补发；current_thread runtime
        // 上那个 worker（以及超时定时器）永远轮不到，用例会挂死。
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let host = Rc::new(RefCell::new(Host::new(true)));
        let post: Post = Arc::new(|_| {});
        let mut player = Player::new(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
            host,
        );

        // 上一部（6489）：界面停在 8:37 / 1:31:23，倍速与字幕延迟也都留着。
        let previous = PlayerView::new("上一部")
            .with_duration(Duration::from_secs(5483))
            .with_position(Duration::from_secs(517))
            .with_buffered(Duration::from_secs(900))
            .with_playing(true)
            .with_rate(1.25)
            .with_audio_tracks(vec![nova_ui::TrackItem::new(1, "国语")]);
        app.set_player(&previous);
        player
            .session
            .begin(Duration::from_secs(517), Some(Duration::from_secs(5483)));
        player.rate = 1.25;
        player.subtitle_delay = 0.5;

        // 新会话：条目不在本地缓存 → 不碰引擎的失败早退。
        player.begin("999999999", None, None, &post);

        let view = player.live_view();
        assert!(view.error.is_some(), "应停在错误态：{:?}", view.error);
        assert_eq!(
            view.position,
            Duration::ZERO,
            "错误页不该显示上一部片子的进度"
        );
        assert_eq!(view.duration, None, "错误页不该显示上一部片子的时长");
        assert_eq!(view.buffered, None);
        assert_eq!(view.title, "", "错误页不该显示上一部片子的标题");
        assert!(view.audio_tracks.is_empty(), "音轨列表也不属于新会话");
        assert!(!view.playing);
        assert_eq!(view.rate, 1.0, "倍速随会话复位");
        assert_eq!(view.subtitle_delay, 0.0, "字幕延迟随会话复位");
    }

    /// 重试 / 跨片之后 `metrics.net.bitrate_bps` 仍然有值（复审 🟡4）。
    ///
    /// 修复前码率只从 `target.or(pending)` 取：重试会重新取一次直链，这一段时间两者
    /// 都可能为空，`bitrate_bps` 变成 `null`，`throughput_ok` 也就没法判。现在用
    /// 最后一次起播的码率兜底（同一资源、同一会话）。
    #[test]
    fn metrics_keep_the_bitrate_on_the_retry_path() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let local = Arc::new(Local::open_with(&env, None).expect("打开本地状态"));
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let host = Rc::new(RefCell::new(Host::new(true)));
        let mut player = Player::new(app, local, runtime.handle().clone(), host);

        // 重试路径的真实形态：已经起播过一次，`target` / `pending` 都空了，只剩
        // 最后一次起播目标（重试靠它重跑准备流程）。
        player.last_start = Some(StartPoint {
            item_id: "item-1".to_owned(),
            source_id: None,
            bitrate: Some(8_000_000),
        });
        player
            .session
            .begin(Duration::ZERO, Some(Duration::from_secs(600)));
        player.request = Some(nova_playback::OpenRequest::new("http://127.0.0.1:1/x.mkv"));

        let metrics = player.metrics().expect("有活会话就该有指标");
        assert_eq!(
            metrics["net"]["bitrate_bps"],
            serde_json::json!(8_000_000),
            "重试路径上码率不能是 null：{metrics}"
        );

        // `target` 还在时以它为准（新片的码率不能被上一次起播的目标盖住）。
        player.target = Some(Target {
            item_id: nova_core::ItemId::new("item-1"),
            source_id: nova_core::SourceId::new("src-1"),
            title: "片名".to_owned(),
            subtitle: None,
            duration: Some(Duration::from_secs(600)),
            bitrate: Some(5_000_000),
        });
        let metrics = player.metrics().expect("有活会话就该有指标");
        assert_eq!(metrics["net"]["bitrate_bps"], serde_json::json!(5_000_000));

        // 两边都没有码率时如实报 null（不猜）。
        player.target = None;
        player.last_start = Some(StartPoint {
            item_id: "item-1".to_owned(),
            source_id: None,
            bitrate: None,
        });
        let metrics = player.metrics().expect("有活会话就该有指标");
        assert!(
            metrics["net"]["bitrate_bps"].is_null(),
            "不知道码率就报 null：{metrics}"
        );
    }

    /// 断流 → 自动重连排期期间，界面**不能**弹错误卡（复审 🔴2）。
    ///
    /// 修复前 `Session::tick` 的 15 秒 `Stalled` 与引擎的 `Network` 同值：先到的那个生效，
    /// 错误卡会闪一下再被自动重连覆盖。现在排期期间不显示会话错误、状态按“缓冲中”画；
    /// 12 秒与 15 秒只是数值上的余量，两个计时器起点不同，不承诺网络永远先到。
    #[test]
    fn a_scheduled_reconnect_hides_the_error_card_and_keeps_buffering() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let local = Arc::new(Local::open_with(&env, None).expect("打开本地状态"));
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let host = Rc::new(RefCell::new(Host::new(true)));
        let post: Post = Arc::new(|_| {});
        let mut player = Player::new(
            Rc::new(App::new_with(AppWindow::new().expect("窗口"))),
            Arc::clone(&local),
            runtime.handle().clone(),
            Rc::clone(&host),
        );
        let _ = app;
        let _ = post;

        // 本次打开已经在播：直链请求已下发，事件才会被接收（`pump_events` 的门）。
        player.request = Some(nova_playback::OpenRequest::new("http://127.0.0.1:1/x.mkv"));
        player
            .session
            .begin(Duration::from_secs(42), Some(Duration::from_secs(600)));
        player
            .session
            .handle(nova_playback::EngineEvent::FirstFrame);
        // 断流：引擎报 Network（可重试）→ 会话 Failed + 排一次自动重连。
        host.borrow_mut()
            .push_event(nova_playback::EngineEvent::Error(
                nova_playback::PlaybackError::Network,
            ));
        player.pump_events();
        assert!(player.retry_at.is_some(), "可重试错误必须排自动重连");

        let view = player.live_view();
        assert!(
            view.error.is_none(),
            "重连排期期间不能弹错误卡（修复前会闪一下）：{:?}",
            view.error
        );
        assert!(view.error_action.is_none(), "{:?}", view.error_action);
        assert!(view.buffering, "重连期间应显示“缓冲中”");
        assert!(!view.playing, "重连期间不是“播放中”");

        // 排期到点 → 重新 open（会话回到 Opening）：错误仍然不显示，转圈/缓冲继续。
        player.retry_at = Some(std::time::Instant::now());
        player.reconnect_if_due();
        assert!(player.retry_at.is_none());
        let view = player.live_view();
        assert!(view.error.is_none(), "{:?}", view.error);
        assert_eq!(player.session.state(), SessionState::Opening);
        // `Opening` 的转圈有 400ms 阈值（起播太快时不闪），所以这里不要求缓冲标志；
        // 引擎一报缓冲就必须显示。
        player
            .session
            .handle(nova_playback::EngineEvent::Buffering(true));
        assert!(player.live_view().buffering, "引擎报缓冲时必须显示“缓冲中”");

        // 用户明确的失败（`self.error`，例如取直链失败）不受排期影响，照常显示。
        player.retry_at = Some(std::time::Instant::now() + Duration::from_secs(5));
        player.error = Some("取播放地址失败".to_owned());
        let view = player.live_view();
        assert_eq!(view.error.as_deref(), Some("取播放地址失败"));
        assert_eq!(view.error_action.as_deref(), Some("重试"));
    }

    /// 心跳刚好到超时边界时，必须先处理已排队的字节进展，再判断是否卡死。
    /// 首帧迟迟不到但字节在涨时不能报 `Stalled`；字节停了仍然有界地报。
    #[test]
    fn byte_progress_before_the_first_frame_keeps_the_opening_session_alive() {
        let (mut player, _dir) = silent_player();
        let manual = Arc::new(ManualClock::new());
        let clock: Arc<dyn nova_playback::Clock> = manual.clone();
        player.session = Session::new(clock);
        // 本次 open 已经下发（真实路径：`on_open_ready` → `enqueue_open`）。
        player.request = Some(OpenRequest::new("http://127.0.0.1:1/Videos/b/stream"));
        player
            .session
            .begin(Duration::from_secs(555), Some(Duration::from_secs(1400)));

        for bytes in [64 * 1024, 128 * 1024, 192 * 1024] {
            manual.advance(nova_playback::STALL_TIMEOUT);
            player
                .host
                .borrow_mut()
                .push_event(EngineEvent::BytesRead(bytes));
            player.tick();
            assert_eq!(player.session.state(), SessionState::Opening);
        }
        assert!(!player.session.started());
        assert_eq!(player.session.reportable_position(), None);
        assert_eq!(player.session.position(), Duration::from_secs(555));

        // 字节真的停了：15 秒后仍然要报，不能被上一段进展无限续命。
        manual.advance(nova_playback::STALL_TIMEOUT);
        assert_eq!(
            player.session.tick(),
            Some(nova_playback::PlaybackError::Stalled)
        );
    }

    type ResumeFixture = (
        tempfile::TempDir,
        Arc<Local>,
        Player,
        tokio::runtime::Runtime,
        Arc<std::sync::Mutex<Vec<Message>>>,
    );

    /// 起播前的本地准备：一个 `Played = true`、带 45:47 续播点的条目，
    /// `Local` 已打开（启动快照是默认偏好），返回可直接调用 `begin()` 的播放器。
    ///
    /// `with_token` 为 `false` 时**不写令牌**：起播会在 `stream_target` 拿到
    /// [`nova_provider::ProviderError::NoToken`]，`OpenReady` 带着错误回来。
    /// 无令牌的用例用另一个服务器标识，避免蹭到进程内共享凭证存储里别的用例写的令牌。
    fn resume_fixture(with_token: bool) -> ResumeFixture {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let server = nova_core::ServerInfo {
            id: nova_core::ServerId::new(if with_token {
                "srv-player-resume"
            } else {
                "srv-player-resume-nocreds"
            }),
            kind: nova_core::ServerKind::Jellyfin,
            name: "续播测试".to_owned(),
            base_url: "http://127.0.0.1:1".to_owned(),
            version: None,
            user_id: None,
            auth: nova_core::AuthState::Unauthorized,
            metadata_language: nova_core::Language::undetermined(),
        };
        // provider 在**构造时**从凭证存储读一次令牌；进程内存储是整个进程共享的，
        // 所以这里写进去的令牌能被接下来 `Local::open` 构造的 provider 看到。
        if with_token {
            crate::env::open_credentials(crate::env::CredentialMode::Memory)
                .store
                .set(
                    &format!("jellyfin/{}/token", server.id.as_str()),
                    &nova_secrets::SecretString::new("test-token"),
                )
                .expect("写测试令牌");
        }
        {
            let db = nova_storage::Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&server, 1).expect("写服务器");
            let item = nova_core::MediaItem {
                parent_index_number: None,
                id: ItemId::new("item-1"),
                kind: nova_core::MediaKind::Movie,
                title: "6489".to_owned(),
                sort_title: String::new(),
                original_title: None,
                year: None,
                overview: None,
                genres: Vec::new(),
                runtime: Some(Duration::from_secs(5483)),
                parent_id: None,
                index_number: None,
                index_number_end: None,
                child_count: None,
                images: nova_core::ImageSet::default(),
                // 真实形态：服务端标记看完过，但仍保留 45:47 的续播点。
                user_data: nova_core::UserData {
                    played: true,
                    resume_position: Duration::from_secs(2747),
                    ..nova_core::UserData::default()
                },
                provider_ids: ProviderIds::default(),
                date_created: None,
            };
            db.upsert_items(&server.id, &[item.clone(), second_item()], 2)
                .expect("写条目");
            let mut source_1 = source("src-1");
            source_1.item_id = ItemId::new("item-1");
            source_1.runtime = Some(Duration::from_secs(5483));
            let mut second_source = source("src-2");
            second_source.item_id = ItemId::new("item-2");
            second_source.runtime = Some(Duration::from_secs(5483));
            db.upsert_sources(&server.id, &[source_1, second_source])
                .expect("写播放入口");
        }
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let local = Arc::new(Local::open_with(&env, None).expect("打开本地状态"));
        assert!(
            local.provider_dyn().is_some(),
            "有服务器就该有 provider（令牌只影响直链，不该影响续播位置）"
        );
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        // 多线程 runtime：`begin()` 里用 `Handle::block_on` 做起播前刷新，
        // 而 `Handle::block_on` 驱动不了 current_thread runtime 的 IO / 定时器，
        // 那样 400ms 超时永远不会到点（测试会挂住，真机上是多线程 runtime）。
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let host = Rc::new(RefCell::new(Host::new(true)));
        let player = Player::new(app, Arc::clone(&local), runtime.handle().clone(), host);
        let posted: Arc<std::sync::Mutex<Vec<Message>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        (dir, local, player, runtime, posted)
    }

    /// 同一份本地数据里的第二个条目：`Played = true`，续播点在 30:00。
    ///
    /// 用来验“播完 A 之后起播 B”不能被当成重播 A（否则试播位置会被钉成 0）。
    fn second_item() -> nova_core::MediaItem {
        nova_core::MediaItem {
            parent_index_number: None,
            id: ItemId::new("item-2"),
            kind: nova_core::MediaKind::Movie,
            title: "第二部".to_owned(),
            sort_title: String::new(),
            original_title: None,
            year: None,
            overview: None,
            genres: Vec::new(),
            runtime: Some(Duration::from_secs(5483)),
            parent_id: None,
            index_number: None,
            index_number_end: None,
            child_count: None,
            images: nova_core::ImageSet::default(),
            user_data: nova_core::UserData {
                played: true,
                resume_position: Duration::from_secs(1800),
                ..nova_core::UserData::default()
            },
            provider_ids: ProviderIds::default(),
            date_created: None,
        }
    }

    fn post_to(posted: &Arc<std::sync::Mutex<Vec<Message>>>) -> Post {
        let sink = Arc::clone(posted);
        Arc::new(move |message| match sink.lock() {
            Ok(mut queue) => queue.push(message),
            Err(poisoned) => poisoned.into_inner().push(message),
        })
    }

    /// 轮询等待 `begin()` 投递 `OpenReady`（上限 2s）。
    ///
    /// 固定 sleep 50ms 在慢 CI 上不稳定：机器一忙，tokio 任务还没跑完就断言，
    /// 测试会偶发红灯。轮询有结果就立刻返回，超时才失败。
    ///
    /// 引擎返回 `Err` 时**立刻**失败并把错误打出来：以前只认 `Ok`，取直链失败会被
    /// 2 秒超时掩盖成“没等到 OpenReady”，真正的失败原因反而看不到。
    ///
    /// 错误用 `{:?}` 打印：带上错误**类型**（`Provider(NoToken)` / `Provider(Unauthorized)`
    /// …），而不是界面文案——文案会随产品调整，不能钉在断言里。
    fn wait_for_resume_at(posted: &Arc<std::sync::Mutex<Vec<Message>>>) -> Duration {
        match wait_for_open(posted) {
            Ok(request) => request.resume_at,
            Err(failure) => panic!("引擎返回错误（begin() 失败）：{failure:?}"),
        }
    }

    /// 轮询等待 `begin()` 投递 `OpenReady`（上限 10s），把结果原样交出去。
    ///
    /// 取走队列里的第一条消息（`OpenFailure` 不可 `Clone`：它保留 provider 的错误，
    /// 而 `ProviderError` 不是 `Copy`）。
    fn wait_for_open(
        posted: &Arc<std::sync::Mutex<Vec<Message>>>,
    ) -> Result<Box<OpenRequest>, OpenFailure> {
        // 上限要宽松：CI 机器满载时起播前的缓存刷新 + 任务调度可能占掉好几秒。
        // 以前是 2s，慢机器上会把“还没轮到”误报成“begin() 没投递”。
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            {
                let mut queue = match posted.lock() {
                    Ok(queue) => queue,
                    Err(poisoned) => poisoned.into_inner(),
                };
                if !queue.is_empty() {
                    let message = queue.remove(0);
                    return match message {
                        Message::OpenReady { request, .. } => request,
                        Message::SubtitleFilePicked { .. } | Message::SubtitleReady { .. } => {
                            continue;
                        }
                    };
                }
            }
            assert!(
                Instant::now() < deadline,
                "10 秒内没有等到 OpenReady：begin() 没有把请求交给引擎"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// 体检 R7-D2：`played` 且有中段续播点时，`begin()` 交给引擎的
    /// `OpenRequest.resume_at` 不能是 0。
    ///
    /// 走真实 `begin()` 路径（本地缓存 → 起播前刷新 → `stream_target` → 投递
    /// `OpenReady`）。令牌只为了让 `stream_target` 拼出直链（它不发请求）；
    /// `base_url` 指向 `127.0.0.1:1`，起播前刷新会立刻失败并回退到缓存——这正是
    /// “起播不被网络卡住”的设计。
    #[test]
    fn begin_resumes_a_played_item_with_a_mid_resume_point() {
        let (_dir, _local, mut player, _runtime, posted) = resume_fixture(true);
        let post = post_to(&posted);
        player.begin("item-1", None, None, &post);
        let resume_at = wait_for_resume_at(&posted);
        assert_eq!(
            resume_at,
            Duration::from_secs(2747),
            "played 不代表从头播：交给引擎的 OpenRequest 必须续在 45:47"
        );
        assert_eq!(
            player.session.position(),
            Duration::from_secs(2747),
            "会话也不能把续播位置夹成 0（版本时长会参与 clamp）"
        );
    }

    /// 播完 A 之后起播 B：B 必须用它**自己的**续播点，不能被当成“重播 A”而钉在 0。
    ///
    /// 回归保险：[`Player::begin`] 里的 `replay` 判定看的是“会话是 `Ended` 且目标
    /// 条目相同”。只拿“会话是 Ended”当事会当场把 B 从头开。
    #[test]
    fn ended_session_starting_another_item_resumes_at_its_own_point() {
        let (_dir, _local, mut player, _runtime, posted) = resume_fixture(true);
        let post = post_to(&posted);

        // 先把 item-1 放到 `Ended`：`target` / `pending` 都指向 item-1。
        player.begin("item-1", None, None, &post);
        let request = match wait_for_open(&posted) {
            Ok(request) => request,
            Err(failure) => panic!("第一次起播就该拿到直链：{failure:?}"),
        };
        player.on_open_ready(player.generation, Ok(request));
        player.session.handle(EngineEvent::Ended);
        assert_eq!(
            player.session.state(),
            SessionState::Ended,
            "用例前提：会话停在片尾"
        );

        // 换一部片：同一会话状态、不同条目 → 照旧从它的续播点（30:00）起播。
        player.begin("item-2", None, None, &post);
        assert_eq!(
            wait_for_resume_at(&posted),
            Duration::from_secs(1800),
            "播完 A 后起播 B 不是重播：B 必须从自己的续播点开始"
        );
    }

    /// 回归（复审 🟡3）：重播取直链失败后，错误卡上的「重试」必须重跑同一条目。
    ///
    /// 旧实现只在 `request` 有值时才重开引擎；取直链失败的路径把
    /// `request` / `pending` / `target` 全清空，`retry` 于是静默 return——用户
    /// 看到的就是“点了没反应”（`Failed` 下 toggle 也什么都发不出去）。
    /// 现在靠 [`StartPoint`] 快照重跑 `begin`。
    #[test]
    fn retry_after_a_failed_replay_starts_the_same_item_again() {
        // 无令牌：`stream_target` 必失败，验证的就是“取直链失败”这条路径。
        let (_dir, _local, mut player, _runtime, posted) = resume_fixture(false);
        let post = post_to(&posted);

        player.begin("item-1", None, None, &post);
        let failure = match wait_for_open(&posted) {
            Ok(_) => panic!("没有令牌时不该拿到直链"),
            Err(failure) => failure,
        };
        player.on_open_ready(player.generation, Err(failure));
        assert!(player.error.is_some(), "应停在错误卡：{:?}", player.error);
        assert!(
            player.request.is_none() && player.pending.is_none() && player.target.is_none(),
            "用例前提：取直链失败后三个字段都空（旧实现就是在这里静默 return 的）"
        );

        player.retry();

        // "重试"必须真的又走了一遍起播：队列里出现第二个 `OpenReady`（依旧失败）。
        assert!(
            wait_for_open(&posted).is_err(),
            "没有令牌时重试也不该成功，但它必须把新的 OpenReady 投递回来"
        );
        assert_eq!(
            player
                .pending
                .as_ref()
                .map(|target| target.item_id.as_str()),
            Some("item-1"),
            "重试必须重新起播同一条目"
        );
    }

    /// 复审 🟡3：会话停在片尾时重试，必须**从 0 开始**，不能续在存储的续播点。
    ///
    /// 修复前这条路径交给 `begin` 的“播完就重播”启发式去判（`at_end_of_media()`
    /// **且** `target` / `pending` 还指向同一条目）。`target` / `pending` 一空（取直链
    /// 失败后错误卡就是这种形状），启发式失效，`Auto` 就读回存储里的 45:47——重试
    /// 的结果是“一打开就在片尾”。现在 `retry` 自己就把起播方式钉成
    /// [`StartResume::FromStart`]。
    #[test]
    fn retrying_at_the_end_starts_over_instead_of_the_stored_resume_point() {
        let (_dir, _local, mut player, _runtime, posted) = resume_fixture(true);
        let post = post_to(&posted);

        player.begin("item-1", None, None, &post);
        let first = wait_for_open(&posted).expect("首次起播请求");
        assert_eq!(
            first.resume_at,
            Duration::from_secs(2747),
            "用例前提：首次起播续在 45:47"
        );
        player.session.handle(EngineEvent::FirstFrame);
        // 会话跑到片尾（引擎报 `Ended`）。
        player.session.handle(EngineEvent::Ended);
        assert_eq!(player.session.state(), SessionState::Ended);
        assert!(player.at_end_of_media(), "用例前提：已经播完");
        // 引擎侧的请求与目标都没了（错误卡/重连后重试的形态），
        // `begin` 的“播完就重播”启发式因此靠不住。
        player.request = None;
        player.pending = None;
        player.target = None;

        player.retry();

        let reopened = wait_for_open(&posted).expect("重试请求");
        assert_eq!(
            reopened.resume_at,
            Duration::ZERO,
            "停在片尾的重试必须从头起播，不能续在存储的 45:47"
        );
    }

    /// 复审 💡：`StartResume::At`（重试保留当前位置）也要过“离片尾太近就从头开始”。
    ///
    /// 修复前只有存储的续播点过这道阈值（`resume_position_for_item`），当前位置直接
    /// 下发给引擎：在片尾前 30 秒断线、点重试就续在那里，一进去又结束。现在两边用
    /// 同一个 `clamp_near_end`（剩的时长 ≤ `finished_threshold` → 0）。
    #[test]
    fn retrying_near_the_end_starts_over_like_a_stored_resume_point() {
        let (_dir, _local, mut player, _runtime, posted) = resume_fixture(true);
        let post = post_to(&posted);

        player.begin("item-1", None, None, &post);
        wait_for_open(&posted).expect("首次起播请求");
        player.target = player.pending.take();
        player.session.handle(EngineEvent::FirstFrame);
        let duration = player.session.duration().expect("用例前提：时长已知");
        // 片尾前 30 秒：剩的时长小于默认 `finished_threshold`（90s）。
        let near_end = duration - Duration::from_secs(30);
        assert!(player.session.seek(near_end));
        assert!(!player.at_end_of_media(), "用例前提：还没到片尾");
        assert!(
            player.session.reportable_position().is_some(),
            "用例前提：有可信的当前读数"
        );
        player.request = None;

        player.retry();

        let reopened = wait_for_open(&posted).expect("重试请求");
        assert_eq!(
            reopened.resume_at,
            Duration::ZERO,
            "离片尾不到 finished_threshold 的重试要从头起播"
        );
        assert_eq!(
            player.session.position(),
            Duration::ZERO,
            "会话（也是界面上显示的起播点）要在 0"
        );
    }

    /// 回归（R6-11）：`request` 已经没了时重试，必须从**当前会话的位置**重开，
    /// 不能退回存储里的续播点。
    ///
    /// 修复前这个分支直接重跑 `begin`，续播位置由 `resume_position_for_item` 从
    /// 服务端 / 缓存重新算：用户已经播到 4:37，重试却从存储的 45:47 起播。
    #[test]
    fn retry_without_a_request_resumes_from_the_current_position() {
        let (_dir, _local, mut player, _runtime, posted) = resume_fixture(true);
        let post = post_to(&posted);

        player.begin("item-1", None, None, &post);
        let first = wait_for_open(&posted).expect("首次起播请求");
        assert_eq!(
            first.resume_at,
            Duration::from_secs(2747),
            "用例前提：首次起播续在 45:47"
        );
        player.target = player.pending.take();
        player.session.handle(EngineEvent::FirstFrame);
        let played_to = Duration::from_secs(277);
        assert!(player.session.seek(played_to));
        // 引擎侧的请求没了：旧实现就是在这里退回去重跑起播的。
        player.request = None;

        player.retry();

        let reopened = wait_for_open(&posted).expect("重试请求");
        assert_eq!(reopened.resume_at, played_to, "重试必须保留当前位置");
        assert_eq!(player.session.position(), played_to);
    }

    /// 取直链失败时 `wait_for_resume_at` 必须**立刻**把引擎错误抛出来。
    ///
    /// 以前它只认 `OpenReady` 里的 `Ok`，`Err` 会被 2 秒超时掩盖成
    /// “没等到 OpenReady”（测试还得多等 2 秒），真正的失败原因（这里是没有令牌）
    /// 在断言里完全看不到。
    #[test]
    fn engine_error_fails_the_wait_immediately() {
        let (_dir, _local, mut player, _runtime, posted) = resume_fixture(false);
        let post = post_to(&posted);
        player.begin("item-1", None, None, &post);

        // 不能等完 2 秒超时：错误必须立刻回来。
        let deadline = Instant::now() + Duration::from_secs(1);
        let failure = loop {
            {
                // 锁必须在 sleep 之前放掉：拿着锁轮询会把后台线程（它要 push 消息）
                // 饿死，永远等不到结果。
                let mut queue = match posted.lock() {
                    Ok(queue) => queue,
                    Err(poisoned) => poisoned.into_inner(),
                };
                if !queue.is_empty() {
                    let message = queue.remove(0);
                    break match message {
                        Message::OpenReady { request, .. } => {
                            request.expect_err("没有令牌时取直链必须失败")
                        }
                        Message::SubtitleFilePicked { .. } | Message::SubtitleReady { .. } => {
                            continue;
                        }
                    };
                }
            }
            assert!(
                Instant::now() < deadline,
                "取直链失败也必须立刻回到界面上，不能等 2 秒超时"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        // 按错误**类型**判定（本机没有令牌），不匹配界面文案。
        assert!(
            matches!(
                failure,
                OpenFailure::Provider(nova_provider::ProviderError::NoToken)
            ),
            "失败原因必须保留 provider 的错误码：{failure:?}"
        );
    }

    /// 起播与详情页必须读同一个偏好来源：详情每次读 `db.preferences()`，
    /// 起播以前用的是 `Local::open` 时的启动快照。运行中把 `resume_min_position`
    /// 调高后，旧实现会出现“详情写播放、起播却续在 45:47”。
    #[test]
    fn begin_reads_preferences_from_the_database_not_the_startup_snapshot() {
        let (_dir, local, mut player, _runtime, posted) = resume_fixture(true);
        // 启动快照是默认 30s；改成“续播点至少 3000s 才算”后，2747s 不该再续播。
        let mut prefs = local.preferences.clone();
        prefs.resume_min_position = Duration::from_secs(3000);
        local.db.set_preferences(&prefs).expect("写偏好");

        // 详情页读 DB：同一份偏好下文案必须是「播放」。
        let detail = local.detail("item-1").expect("读详情").expect("条目存在");
        assert_eq!(detail.play_label, "播放");

        let post = post_to(&posted);
        player.begin("item-1", None, None, &post);
        let resume_at = wait_for_resume_at(&posted);
        assert_eq!(
            resume_at,
            Duration::ZERO,
            "起播必须按数据库里的当前偏好判定（2747s < 3000s 不续播）"
        );
    }

    /// 体检 R4-2：退出播放页必须把会话级错误一起收尾。
    ///
    /// 以前 `exit()` 只 `session.reset()`，`self.error`（起播早退 / 引擎错误）与轨道
    /// 选择都留在播放器里；调试通道在另一个条目的详情页仍能读到上一会话的
    /// `view.player.error`，回放菜单也会带着上一部的轨道。
    #[test]
    fn exit_clears_the_previous_sessions_error_and_session_state() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        // 不建服务器：这条用例只验证 `exit()` 的会话收尾，不需要 provider
        // （有 provider 时 `Progress::flush()` 会走阻塞补发，那是生产路径，不是这里要测的）。
        let local = Arc::new(Local::open_with(&env, None).expect("打开本地状态"));
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let host = Rc::new(RefCell::new(Host::new(true)));
        let mut player = Player::new(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
            host,
        );

        // 上一会话：界面停在 8:37 / 1:31:23，引擎早退错误 + 看门狗错误都在，
        // 音轨 / 字幕选择也留着。
        app.set_player(
            &PlayerView::new("上一部")
                .with_duration(Duration::from_secs(5483))
                .with_position(Duration::from_secs(517))
                .with_playing(true)
                .with_error("连续 15 秒没有收到画面…", "重试")
                .with_audio_tracks(vec![nova_ui::TrackItem::new(1, "国语").with_selected(true)]),
        );
        player.error = Some("连续 15 秒没有收到画面…".to_owned());
        player
            .session
            .begin(Duration::from_secs(517), Some(Duration::from_secs(5483)));
        player.session.fail(PlaybackError::Stalled);
        player.tracks = TrackSet::new(vec![nova_core::MediaStream::audio(
            1,
            "eac3",
            nova_core::AudioDetails {
                channels: Some(2),
                sample_rate: Some(48_000),
                bitrate: None,
                profile: None,
            },
            nova_core::Language::new("chi"),
        )]);
        player.selected_audio = Some(1);

        player.exit(Duration::from_secs(517));

        let view = player.live_view();
        assert!(
            view.error.is_none(),
            "退出播放页后不能再报上一会话的错误：{:?}",
            view.error
        );
        assert_eq!(view.title, "", "标题属于上一会话");
        assert_eq!(view.position, Duration::ZERO);
        assert_eq!(view.duration, None);
        assert!(!view.playing);
        assert!(view.audio_tracks.is_empty(), "轨道列表属于上一会话");
        assert!(view.subtitle_tracks.is_empty());
    }

    /// 健康会话切换到新片子：在首帧到来之前，视图也不能闪现上一部片子的标题 /
    /// 进度 / 时长 / 音轨 / 倍速（体检 R3-3 的同类残留）。
    #[test]
    fn a_new_session_starts_from_the_new_item_not_the_previous_one() {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let server = test_server_info();
        let server_id = server.id.clone();
        {
            let db = nova_storage::Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&server, 1).expect("写服务器");
            let item = nova_core::MediaItem {
                parent_index_number: None,
                id: ItemId::new("b"),
                kind: nova_core::MediaKind::Movie,
                title: "新片 B".to_owned(),
                sort_title: "新片 B".to_owned(),
                original_title: None,
                year: Some(2025),
                overview: None,
                genres: Vec::new(),
                runtime: Some(Duration::from_secs(6917)),
                parent_id: None,
                index_number: None,
                index_number_end: None,
                child_count: None,
                images: nova_core::ImageSet::default(),
                user_data: nova_core::UserData::default(),
                provider_ids: ProviderIds::default(),
                date_created: None,
            };
            db.upsert_items(&server_id, &[item], 2).expect("写条目");
            let source = nova_core::MediaSource {
                id: nova_core::SourceId::new("src-b"),
                item_id: ItemId::new("b"),
                name: None,
                container: None,
                size: None,
                bitrate: None,
                runtime: Some(Duration::from_secs(6917)),
                streams: Vec::new(),
            };
            db.upsert_sources(&server_id, &[source]).expect("写播放源");
        }
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let local = Arc::new(Local::open_with(&env, None).expect("打开本地状态"));
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let host = Rc::new(RefCell::new(Host::new(true)));
        let post: Post = Arc::new(|_| {});
        let mut player = Player::new(
            Rc::clone(&app),
            Arc::clone(&local),
            runtime.handle().clone(),
            host,
        );

        // 上一部 A 的界面残留（真实播放后 `Shell` 最后一次 `set_player` 的形状）。
        let previous = PlayerView::new("上一部 A")
            .with_duration(Duration::from_secs(5483))
            .with_position(Duration::from_secs(517))
            .with_playing(true)
            .with_rate(1.25)
            .with_audio_tracks(vec![nova_ui::TrackItem::new(1, "上一部的音轨")]);
        app.set_player(&previous);
        player.rate = 1.25;

        // 直接播放 B：首帧（引擎事件）还没到，先看界面看到了什么。
        player.begin("b", None, None, &post);
        let view = player.live_view();
        assert_eq!(view.title, "新片 B", "不能闪现上一部的标题");
        assert_eq!(
            view.duration,
            Some(Duration::from_secs(6917)),
            "时长必须是 B 的"
        );
        assert_eq!(
            view.position,
            Duration::ZERO,
            "B 没有续播点，不是 A 的 8:37"
        );
        assert_eq!(view.rate, 1.0, "倍速随会话复位");
        assert!(view.audio_tracks.is_empty(), "A 的音轨不能漏到 B");
        assert!(
            view.error.is_none(),
            "起播途中不该是错误态：{:?}",
            view.error
        );
        assert!(view.playing, "起播期间视为播放中（不是上一部的暂停态）");
    }

    /// 复审 🟡1/🟡2：`PlayerView::ended` 必须由 `SessionState::Ended` 直传，
    /// 不能靠 `position >= duration` 推。
    ///
    /// 两种旧实现判错的场景：续播点贴在片尾、还在 `Opening` 时位置已 >= 时长
    /// （旧逻辑误判成播完）；时长未知时 `Ended` 推不动位置（旧逻辑永远判 false）。
    #[test]
    fn ended_state_is_carried_to_the_player_view_without_guessing_from_position() {
        let (_dir, _local, mut player, _runtime) = switch_fixture();

        // 续播点贴着片尾、首帧还没到：位置 >= 时长，但不是播完。
        player
            .session
            .begin(Duration::from_secs(5400), Some(Duration::from_secs(5400)));
        let opening = player.live_view();
        assert!(
            !opening.ended,
            "Opening 中不能因为位置满了就标成播完：{opening:?}"
        );
        assert!(opening.playing, "Opening 算播放中");

        // 时长未知 + Ended：位置推不到时长，只能靠显式标志。
        player.session.begin(Duration::ZERO, None);
        player.session.handle(EngineEvent::Ended);
        let ended = player.live_view();
        assert!(ended.ended, "Ended 必须传到视图：{ended:?}");
        assert!(ended.duration.is_none(), "用例前提：时长未知");
        assert!(!ended.playing, "播完后不再算播放中");
    }

    /// 复审 💡：已经停在 `Ended` 时又收到一次 `Ended`，不能再补报一条 `Pause`。
    ///
    /// 重复的播完（引擎两条信号都到 / 重连后重发）会把位置再钉一次时长，并给上报
    /// 队列多塞一条“暂停”——上报层的指纹去重只是巧合地接下它，语义仍然是错的。
    #[test]
    fn duplicate_ended_does_not_report_again() {
        let (_dir, local, mut player, runtime) = switch_fixture();
        let recorder = Arc::new(RecordingSink::default());
        player.progress = sink::Progress::for_test(
            &local,
            runtime.handle(),
            Arc::clone(&recorder) as Arc<dyn ProgressSink>,
        );

        let post: Post = Arc::new(|_| {});
        player.begin("a", None, None, &post);
        assume_session_id(&mut player);
        player.target = player.pending.take();
        player.request = Some(OpenRequest::new("http://127.0.0.1:1/Videos/a/stream"));
        player.session.handle(EngineEvent::FirstFrame);
        player.session.advance_position(Duration::from_secs(600));

        player.host.borrow_mut().push_event(EngineEvent::Ended);
        player.pump_events();
        assert_eq!(player.session.state(), SessionState::Ended);
        assert_eq!(
            player.progress.submit_count(),
            1,
            "第一次播完要上报一条进度"
        );

        // 已经停在 Ended 时再来一次：位置不会变、状态不会变，也不该再上报。
        player.host.borrow_mut().push_event(EngineEvent::Ended);
        player.pump_events();
        assert_eq!(player.session.state(), SessionState::Ended);
        assert_eq!(
            player.progress.submit_count(),
            1,
            "重复的 Ended 不能再补报一条进度"
        );
    }

    /// 体检 R9-D2：`Tick` 进度由调用方按上报间隔门控，不能每 8ms 一拍都进一次 `submit`。
    ///
    /// 旧实现每拍都 `submit(Tick, ..)`，reporter 再把它们判成 `Skipped` 并打一条
    /// debug 日志：`NOVA_LOG=debug` 下一个 10 秒的会话就能刷出上千行（实测峰值
    /// 128 行/秒、单个会话 27609 行），把真有用的日志淹掉。
    #[test]
    fn tick_progress_is_gated_to_the_report_interval() {
        let (_dir, local, mut player, runtime) = switch_fixture();
        let recorder = Arc::new(RecordingSink::default());
        let clock = Arc::new(ManualClock::new());
        player.progress = sink::Progress::for_test_with_clock(
            &local,
            runtime.handle(),
            Arc::clone(&recorder) as Arc<dyn ProgressSink>,
            clock.clone(),
        );

        // 起播并出首帧：`build_progress` 只有本次打开真的出过画面后才给进度。
        let post: Post = Arc::new(|_| {});
        player.begin("a", None, None, &post);
        assume_session_id(&mut player);
        player.target = player.pending.take();
        player.request = Some(OpenRequest::new("http://127.0.0.1:1/Videos/a/stream"));
        player.session.handle(EngineEvent::FirstFrame);

        // 10 秒假时钟、每 8ms 一拍（1250 拍）：上报间隔是默认的 10 秒。
        let step = Duration::from_millis(8);
        for _ in 0..1250 {
            clock.advance(step);
            player.session.advance_position(step);
            player.session_ticks();
        }
        // 等 worker 把排队的提交处理完（`flush` 也在同一个队列里，处理完它意味着
        // 前面的提交都已经到达 reporter）。
        player.progress.flush();

        let submits = player.progress.submit_count();
        // 首拍 + 10 秒那一拍：最多 2 次。上限收紧到 2，才抓得到同一间隔里的重复提交。
        assert!(
            submits <= 2,
            "10 秒内 Tick 提交次数必须有上限（实际 {submits} 次；修复前是 1250 次）"
        );
        let reports = recorder.reports().len();
        assert!(
            reports <= 3,
            "10 秒内实际上报次数必须有上限（实际 {reports} 次）"
        );
        assert!(reports >= 1, "进度仍然要真的上报，不能因为门控就不报了");
    }

    /// 暂停期间的 `Tick` 全被指纹去重，门控（`Progress::tick_due` / `next_tick_at`）
    /// 因此一直往后顺延；恢复播放的边沿必须放行一拍。
    ///
    /// 修前：暂停 30 秒再恢复，第一条定时上报要等满一个间隔（默认 10 秒）；进程在那
    /// 之前被强杀，服务端的续播点就落后一个间隔。
    #[test]
    fn resuming_playback_reports_a_tick_right_away() {
        let (_dir, local, mut player, runtime) = switch_fixture();
        let recorder = Arc::new(RecordingSink::default());
        let clock = Arc::new(ManualClock::new());
        player.progress = sink::Progress::for_test_with_clock(
            &local,
            runtime.handle(),
            Arc::clone(&recorder) as Arc<dyn ProgressSink>,
            clock.clone(),
        );

        let post: Post = Arc::new(|_| {});
        player.begin("a", None, None, &post);
        assume_session_id(&mut player);
        player.target = player.pending.take();
        player.request = Some(OpenRequest::new("http://127.0.0.1:1/Videos/a/stream"));
        player.session.handle(EngineEvent::FirstFrame);

        let step = Duration::from_millis(8);
        // 播 1 秒：首拍就把第一条进度报上去。
        for _ in 0..125 {
            clock.advance(step);
            player.session.advance_position(step);
            player.session_ticks();
        }
        player.progress.flush();
        let playing = recorder.reports().len();
        assert!(playing >= 1, "用例前提：播放中要有进度上报");

        // 暂停 30 秒：位置不动，每拍 `Tick` 都被去重，门控顺延满一个间隔。
        player.set_playing(false);
        assert_eq!(player.session.state(), SessionState::Paused);
        for _ in 0..3750 {
            clock.advance(step);
            player.session_ticks();
        }
        player.progress.flush();
        let paused = recorder.reports().len();

        // 恢复播放：下一拍就要上报，不等满一个间隔。
        player.set_playing(true);
        assert_eq!(player.session.state(), SessionState::Playing);
        clock.advance(step);
        player.session.advance_position(step);
        player.session_ticks();
        player.progress.flush();

        let reports = recorder.reports();
        assert_eq!(
            reports.len(),
            paused + 1,
            "恢复播放后必须立刻多一条 Tick 上报（修前暂停 30 秒后这里一条也发不出去）"
        );
        let (_, position) = reports.last().expect("恢复后的上报");
        assert!(
            *position >= Duration::from_secs(1),
            "上报的必须是恢复后的位置（{position:?}）"
        );
    }

    /// 缓冲恢复但本次打开还没出过首帧：这一拍一条都不许提交（`Progress@0` 会把服务端
    /// 已有的续播点写坏，见 `Session::reportable_position`）。
    #[test]
    fn resuming_from_buffering_without_a_first_frame_reports_nothing() {
        let (_dir, local, mut player, runtime) = switch_fixture();
        let recorder = Arc::new(RecordingSink::default());
        let clock = Arc::new(ManualClock::new());
        player.progress = sink::Progress::for_test_with_clock(
            &local,
            runtime.handle(),
            Arc::clone(&recorder) as Arc<dyn ProgressSink>,
            clock.clone(),
        );

        let post: Post = Arc::new(|_| {});
        player.begin("a", None, None, &post);
        assume_session_id(&mut player);
        player.target = player.pending.take();
        player.request = Some(OpenRequest::new("http://127.0.0.1:1/Videos/a/stream"));

        // 起播缓冲：`Opening → Buffering → Playing`，但一直没有首帧。
        let step = Duration::from_millis(8);
        player.session.handle(EngineEvent::Buffering(true));
        clock.advance(step);
        player.session_ticks();
        player.session.handle(EngineEvent::Buffering(false));
        assert_eq!(player.session.state(), SessionState::Playing);
        assert!(
            player.session.reportable_position().is_none(),
            "用例前提：还没出画"
        );
        for _ in 0..3 {
            clock.advance(step);
            player.session_ticks();
        }
        player.progress.flush();
        assert_eq!(
            player.progress.submit_count(),
            0,
            "没有可信位置，一条都不能提交"
        );
        assert!(recorder.reports().is_empty(), "缓冲恢复不能上报 Progress@0");

        // 首帧到了之后才允许上报（位置从这一刻起才属于本次会话）。
        player.session.handle(EngineEvent::FirstFrame);
        clock.advance(step);
        player.session_ticks();
        player.progress.flush();
        assert_eq!(recorder.reports().len(), 1, "出画之后这一拍就要上报");
    }

    /// 记录上报调用的假 sink（换片收尾必须能被观测到）。
    ///
    /// `stop` 只应发生在 `Exit` 那一条上报之后：它是服务端落盘续播点的唯一入口。
    #[derive(Default)]
    struct RecordingSink {
        reports: std::sync::Mutex<Vec<PlaybackProgress>>,
        stops: std::sync::Mutex<Vec<PlaybackProgress>>,
    }

    impl RecordingSink {
        fn reports(&self) -> Vec<(String, Duration)> {
            freeze(&self.reports)
        }

        fn stops(&self) -> Vec<(String, Duration)> {
            freeze(&self.stops)
        }

        /// `stop` 收到的（条目, 会话代号）：用来看旧会话的 `Exit` 有没有用旧代号。
        fn exit_seqs(&self) -> Vec<(String, u64)> {
            let calls = self
                .stops
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            calls
                .iter()
                .map(|progress| (progress.item_id.as_str().to_owned(), progress.session_seq))
                .collect()
        }

        /// `report` 收到的服务端会话标识（按发送顺序）。
        fn report_sessions(&self) -> Vec<Option<String>> {
            session_ids(&self.reports)
        }

        /// `stop` 收到的服务端会话标识（按发送顺序）。
        fn stop_sessions(&self) -> Vec<Option<String>> {
            session_ids(&self.stops)
        }
    }

    fn session_ids(calls: &std::sync::Mutex<Vec<PlaybackProgress>>) -> Vec<Option<String>> {
        let calls = calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        calls
            .iter()
            .map(|progress| progress.play_session_id.clone())
            .collect()
    }

    fn freeze(calls: &std::sync::Mutex<Vec<PlaybackProgress>>) -> Vec<(String, Duration)> {
        let calls = calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        calls
            .iter()
            .map(|progress| (progress.item_id.as_str().to_owned(), progress.position))
            .collect()
    }

    #[async_trait::async_trait]
    impl nova_playback::ProgressSink for RecordingSink {
        async fn report(&self, progress: &PlaybackProgress) -> Result<(), ReportError> {
            self.reports
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(progress.clone());
            Ok(())
        }

        async fn stop(&self, progress: &PlaybackProgress) -> Result<(), ReportError> {
            self.stops
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(progress.clone());
            Ok(())
        }
    }

    /// 把上报调用记进**共享 trace** 的 sink：与 `Host` 的 `pause` / `open` 写同一条
    /// 时间线，才能断言「先停引擎、再上报」的顺序。
    struct TracingSink {
        trace: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl nova_playback::ProgressSink for TracingSink {
        async fn report(&self, progress: &PlaybackProgress) -> Result<(), ReportError> {
            traced(&self.trace).push(format!("report:{}", progress.position.as_secs()));
            Ok(())
        }

        async fn stop(&self, progress: &PlaybackProgress) -> Result<(), ReportError> {
            traced(&self.trace).push(format!("stop:{}", progress.position.as_secs()));
            Ok(())
        }
    }

    fn traced(
        trace: &Arc<std::sync::Mutex<Vec<String>>>,
    ) -> std::sync::MutexGuard<'_, Vec<String>> {
        trace
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// trace 的一份拷贝（持锁时间只在函数内，断言消息里再取一次也不会死锁）。
    fn traced_text(trace: &Arc<std::sync::Mutex<Vec<String>>>) -> Vec<String> {
        traced(trace).clone()
    }

    /// 本地缓存里有两个条目（`a` / `b`），但本机没有令牌：起播会走到取直链那一步
    /// 并立刻失败（`base_url` 指向 `127.0.0.1:1`），不需要 mpv。会话状态由用例自己推进。
    fn switch_fixture() -> (
        tempfile::TempDir,
        Arc<Local>,
        Player,
        tokio::runtime::Runtime,
    ) {
        fixture_with_server(test_server_info())
    }

    /// 会话状态为 `Authorized` 的同一套夹具：用来断言播放失败**不改登录状态**。
    fn authorized_fixture() -> (
        tempfile::TempDir,
        Arc<Local>,
        Player,
        tokio::runtime::Runtime,
    ) {
        let mut server = test_server_info();
        server.auth = nova_core::AuthState::Authorized {
            user_name: "tester".to_owned(),
            credential_key: format!("jellyfin/{}/token", server.id.as_str()),
        };
        fixture_with_server(server)
    }

    fn fixture_with_server(
        server: nova_core::ServerInfo,
    ) -> (
        tempfile::TempDir,
        Arc<Local>,
        Player,
        tokio::runtime::Runtime,
    ) {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        {
            let db = nova_storage::Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&server, 1).expect("写服务器");
            let items: Vec<nova_core::MediaItem> = ["a", "b"]
                .iter()
                .map(|id| nova_core::MediaItem {
                    parent_index_number: None,
                    id: ItemId::new(*id),
                    kind: nova_core::MediaKind::Movie,
                    title: format!("片子 {id}"),
                    sort_title: String::new(),
                    original_title: None,
                    year: None,
                    overview: None,
                    genres: Vec::new(),
                    runtime: Some(Duration::from_secs(5400)),
                    parent_id: None,
                    index_number: None,
                    index_number_end: None,
                    child_count: None,
                    images: nova_core::ImageSet::default(),
                    user_data: nova_core::UserData::default(),
                    provider_ids: ProviderIds::default(),
                    date_created: None,
                })
                .collect();
            db.upsert_items(&server.id, &items, 2).expect("写条目");
            let sources: Vec<nova_core::MediaSource> = ["a", "b"]
                .iter()
                .map(|id| {
                    let mut source = source(&format!("src-{id}"));
                    source.item_id = ItemId::new(*id);
                    source.runtime = Some(Duration::from_secs(5400));
                    source
                })
                .collect();
            db.upsert_sources(&server.id, &sources).expect("写播放源");
        }
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let local = Arc::new(Local::open_with(&env, None).expect("打开本地状态"));
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        // 多线程 runtime：`end_session()` 要 `block_on` 等上报 worker 补发完，
        // current_thread runtime 上那个 worker 永远轮不到（同 `resume_fixture`）。
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let host = Rc::new(RefCell::new(Host::new(true)));
        let player = Player::new(app, Arc::clone(&local), runtime.handle().clone(), host);
        (dir, local, player, runtime)
    }

    fn local_without_sources(local: &Arc<Local>, id: &str) {
        let server = local.server_id().expect("服务器");
        local
            .db
            .delete_items(&server, &[ItemId::new(id)])
            .expect("删条目");
        local
            .db
            .upsert_items(&server, &[session_item(&ItemId::new(id))], 1)
            .expect("重写条目");
        assert!(
            local
                .db
                .sources(&server, &ItemId::new(id))
                .expect("读播放源")
                .is_empty(),
            "前提：这条条目没有缓存的播放源"
        );
    }

    /// 起播前刷新拿到的 `item` + `sources` 要写进缓存：从首页 hero / 继续观看 /
    /// 搜索直接起播的条目以前永远没有播放源，离线重播不了。
    #[test]
    fn startup_refresh_caches_item_and_sources() {
        let (_dir, local, mut player, _runtime) = switch_fixture();
        local_without_sources(&local, "a");
        let provider = Arc::new(SessionProvider::new(&["sess-cache"]));
        player.provider = Some(Arc::clone(&provider) as Arc<dyn nova_provider::MediaProvider>);
        let post: Post = Arc::new(|_| {});

        player.begin("a", None, None, &post);

        let server = local.server_id().expect("服务器");
        assert!(
            !local
                .db
                .sources(&server, &ItemId::new("a"))
                .expect("读播放源")
                .is_empty(),
            "起播前刷新拿到的播放源必须写回缓存"
        );
    }

    /// 剧集单集第一次起播（真机 29013 S1E2）：本地缓存里没有这一集的播放源，而
    /// 服务器的 `PlaybackInfo` 比 400ms 短预算慢。
    ///
    /// 修复前 400ms 一到就退回本地空缓存 → `pick_source` 失败 → 报
    /// 「这个条目没有可播放的版本」；重试时后台补取已经把缓存填上，所以看起来
    /// “重试就好了”。现在本地无源时等到服务器的明确答复（上限 10s）。
    #[test]
    fn first_play_without_cached_sources_waits_for_a_slow_playback_info() {
        let (_dir, local, mut player, _runtime) = switch_fixture();
        local_without_sources(&local, "a");
        let provider =
            Arc::new(SessionProvider::new(&["sess-slow"]).delayed(Duration::from_millis(1000)));
        player.provider = Some(Arc::clone(&provider) as Arc<dyn nova_provider::MediaProvider>);
        let post: Post = Arc::new(|_| {});

        let started = Instant::now();
        player.begin("a", None, None, &post);
        let elapsed = started.elapsed();

        assert!(
            elapsed >= Duration::from_millis(900),
            "本地无源时必须等到慢的 PlaybackInfo（实际 {elapsed:?}）：短预算会退到空缓存"
        );
        assert_eq!(
            player.error, None,
            "拿到版本就不该报「没有可播放的版本」：{:?}",
            player.error
        );
        assert_eq!(
            player.play_session_id.as_deref(),
            Some("sess-slow"),
            "本会话的标识必须来自这次 PlaybackInfo"
        );
        assert!(
            player.pending.is_some(),
            "拿到版本后要真的进入起播（已经建好 pending 目标）"
        );
        let server = local.server_id().expect("服务器");
        assert!(
            !local
                .db
                .sources(&server, &ItemId::new("a"))
                .expect("读播放源")
                .is_empty(),
            "这次 PlaybackInfo 拿到的播放源要写回缓存"
        );
    }

    /// 本地无源且服务器**明确说没有版本**：不报“服务器没响应”，直接报没有版本
    /// （两条文案要能区分开，否则用户不知道该不该重试）。
    #[test]
    fn no_local_sources_with_an_empty_playback_info_reports_no_version() {
        let (_dir, local, mut player, _runtime) = switch_fixture();
        local_without_sources(&local, "a");
        player.provider = Some(Arc::new(SessionProvider::new(&[]).empty_sources())
            as Arc<dyn nova_provider::MediaProvider>);
        let post: Post = Arc::new(|_| {});

        player.begin("a", None, None, &post);

        assert_eq!(
            player.error.as_deref(),
            Some(NO_PLAYABLE_SOURCE_MESSAGE),
            "服务器回空版本列表：报“没有版本”，不是“服务器没响应”"
        );
        assert!(player.pending.is_none(), "没有版本不能进入起播");
    }

    /// 错误卡「重试」：第一次起播拿不到播放源，刷新成功后要能把缓存补上并继续。
    #[test]
    fn retry_after_no_source_self_heals_by_caching_sources() {
        let (_dir, local, mut player, _runtime) = switch_fixture();
        local_without_sources(&local, "a");
        player.provider =
            Some(Arc::new(SessionProvider::new(&[]).failing())
                as Arc<dyn nova_provider::MediaProvider>);
        let post: Post = Arc::new(|_| {});
        player.begin("a", None, None, &post);
        let server = local.server_id().expect("服务器");
        assert!(
            local
                .db
                .sources(&server, &ItemId::new("a"))
                .expect("读播放源")
                .is_empty(),
            "前提：第一次起播没有拿到播放源"
        );

        player.provider = Some(Arc::new(SessionProvider::new(&["sess-retry"]))
            as Arc<dyn nova_provider::MediaProvider>);
        player.retry();

        assert!(
            !local
                .db
                .sources(&server, &ItemId::new("a"))
                .expect("读播放源")
                .is_empty(),
            "重试成功后播放源要进缓存（错误卡能自愈）"
        );
    }

    /// 换片必须先结束旧会话：`Exit` 进度交给上报队列，服务端收到 `stop`。
    ///
    /// 以前 `begin` 开头只有 `session.reset()`：旧片最后一段进度（上一次定时上报之后的
    /// 十几秒）既没提交，`stop` 也从不发出去，服务端的续播点停在上一次 Tick 的位置。
    #[test]
    fn beginning_another_item_ends_the_previous_session() {
        let (_dir, local, mut player, runtime) = switch_fixture();
        let recorder = Arc::new(RecordingSink::default());
        player.progress = sink::Progress::for_test(
            &local,
            runtime.handle(),
            Arc::clone(&recorder) as Arc<dyn ProgressSink>,
        );

        let post: Post = Arc::new(|_| {});
        player.begin("a", None, None, &post);
        assume_session_id(&mut player);
        // A 真的播起来了：首帧到了，看到了 10:00。
        player.target = player.pending.take();
        player.session.handle(EngineEvent::FirstFrame);
        player.session.advance_position(Duration::from_secs(600));
        assert_eq!(player.session.position(), Duration::from_secs(600));

        player.begin("b", None, None, &post);

        // 换片路径不再阻塞等补发（那是界面线程上的 `block_on`），`Exit` 只交给
        // worker：上报与 `stop` 是异步发生的，所以这里轮询等它做完。
        assert!(
            wait_until(|| recorder.stops().len() == 1),
            "Exit 必须被 worker 处理掉（否则服务端收不到 stop）: {:?}",
            recorder.stops()
        );
        assert_eq!(
            recorder.reports(),
            vec![("a".to_owned(), Duration::from_secs(600))],
            "换片前必须把 A 的进度（10:00，不是 0 也不是上次 Tick）作为 Exit 交出去"
        );
        assert_eq!(
            recorder.stops(),
            vec![("a".to_owned(), Duration::from_secs(600))],
            "服务端只在收到 stop 时落盘续播点"
        );
        assert!(
            player.target.is_none(),
            "B 还没有直链，不能把 A 的目标留在会话里"
        );
        assert_eq!(
            player.session.position(),
            Duration::ZERO,
            "B 从头开始（不是 A 的 10:00）"
        );
    }

    /// 复审 🟡：会话身份必须带上代号。`begin()` 每次（含同一部片重播）都要递增，
    /// 旧会话的 `Exit` 则用**旧代号**交出去——否则上报器与 sink 分不清"重播"与
    /// "同一个会话"：新会话的第一条上报会被上一会话的待发项吞掉，补发旧 `Exit`
    /// 时又会被当成新会话重新发一次 `Started`。
    #[test]
    fn replaying_the_same_item_bumps_the_session_seq() {
        let (_dir, local, mut player, runtime) = switch_fixture();
        let recorder = Arc::new(RecordingSink::default());
        player.progress = sink::Progress::for_test(
            &local,
            runtime.handle(),
            Arc::clone(&recorder) as Arc<dyn ProgressSink>,
        );

        let post: Post = Arc::new(|_| {});
        player.begin("a", None, None, &post);
        assume_session_id(&mut player);
        player.target = player.pending.take();
        player.session.handle(EngineEvent::FirstFrame);
        player.session.advance_position(Duration::from_secs(600));
        let first = player
            .build_progress()
            .expect("A 出画后可以上报")
            .session_seq;
        assert!(first > 0, "代号 0 留给旧数据，真会话从 1 开始");

        // 重播同一部片：旧会话的 `Exit` 带旧代号交给 worker，新会话拿新代号。
        player.begin("a", None, None, &post);
        assert!(
            wait_until(|| recorder.stops().len() == 1),
            "worker 应在期限内交出旧会话的 Exit"
        );
        assert_eq!(
            recorder.exit_seqs(),
            vec![("a".to_owned(), first)],
            "旧会话的 Exit 必须用旧代号"
        );

        player.target = player.pending.take();
        player.session.handle(EngineEvent::FirstFrame);
        let second = player
            .build_progress()
            .expect("重播出画后可以上报")
            .session_seq;
        assert!(
            second > first,
            "同一部片重播也是新会话（代号 {second} 应大于 {first}）"
        );
    }

    /// 能给出**服务端会话标识**的假 provider。
    ///
    /// 真 provider 的标识只能从网络（`PlaybackInfo`）拿，player 级用例用假 provider 才能
    /// 确定地安排"起播 / 详情刷新 / 重播各一次 `PlaybackInfo`、各一个标识"。
    ///
    /// 只实现用例真的走得到的方法；其余一律 `unreachable!`（测试代码，不是生产代码）。
    struct SessionProvider {
        /// 每次 `sources()`（`PlaybackInfo`）依次给出的会话标识，用完就不再记新标识。
        sessions: std::sync::Mutex<std::collections::VecDeque<String>>,
        /// 已经发出去的标识（按调用顺序），用来确认刷新真的发生过。
        served: std::sync::Mutex<Vec<String>>,
        /// 当前"条目最近一次"的标识：真 provider 的 `play_sessions` 也是这样被覆盖的。
        latest: std::sync::Mutex<Option<String>>,
        /// 起播那次 `PlaybackInfo` 之后、player 用上标识之前，再插一次别人的
        /// `PlaybackInfo`（模拟重播 / 另一次刷新）：
        /// 条目上的“最近一次”于是变成**别人的**标识（旧实现「先 `sources()`、再查最近一次」
        /// 就会拿到它）。
        interleaved: bool,
        /// `item()` 永不返回：模拟起播前刷新撞上短预算上限。
        stalling: bool,
        /// `item()` 先等这么久再返回：模拟 WAN 上比 400ms 慢、但仍在 10s 内的
        /// `PlaybackInfo`。
        item_delay: Option<Duration>,
        /// `PlaybackInfo` 回一条空版本列表：服务器明确说“这个条目没有可播放版本”。
        empty_sources: bool,
        /// `item()` 立刻返回 `Err`：模拟起播前刷新**立即报错**（`Ok(Err(..))` 分支）。
        failing: bool,
        /// 接下来几次 `PlaybackInfo`（`sources_with_session`）直接失败（模拟补取第一次没取到）。
        sources_failures: std::sync::Mutex<usize>,
        /// 每次 `PlaybackInfo` 都先等一个许可（用例用它把补取卡到退出之后）。
        sources_gate: Option<Arc<tokio::sync::Semaphore>>,
        /// 一共发过几次 `PlaybackInfo`（看补取真的重试了几次）。
        sources_calls: std::sync::Mutex<usize>,
        /// 取直链时直接回这个 HTTP 状态（`None` = 原来的 `NoToken`）。
        stream_status: Option<u16>,
    }

    impl SessionProvider {
        fn new(sessions: &[&str]) -> Self {
            Self {
                sessions: std::sync::Mutex::new(
                    sessions
                        .iter()
                        .map(|session| (*session).to_owned())
                        .collect(),
                ),
                served: std::sync::Mutex::new(Vec::new()),
                latest: std::sync::Mutex::new(None),
                interleaved: false,
                stalling: false,
                item_delay: None,
                empty_sources: false,
                failing: false,
                sources_failures: std::sync::Mutex::new(0),
                sources_gate: None,
                sources_calls: std::sync::Mutex::new(0),
                stream_status: None,
            }
        }

        /// 取直链时回 `ProviderError::Http { status }`（服务端 / 反代拒绝）。
        fn stream_status(mut self, status: u16) -> Self {
            self.stream_status = Some(status);
            self
        }

        /// 用例：在起播那次 `PlaybackInfo` 之后插一次别人的 `PlaybackInfo`。
        fn interleaved(mut self) -> Self {
            self.interleaved = true;
            self
        }

        /// 用例：起播前刷新卡住（走到短预算的超时分支）。
        fn stalling(mut self) -> Self {
            self.stalling = true;
            self
        }

        /// 用例：`item()` 先等 `delay` 再返回（比短预算慢、但仍在长上限内）。
        fn delayed(mut self, delay: Duration) -> Self {
            self.item_delay = Some(delay);
            self
        }

        /// 用例：`PlaybackInfo` 回空版本列表（服务器说没有可播放版本）。
        fn empty_sources(mut self) -> Self {
            self.empty_sources = true;
            self
        }

        /// 用例：起播前刷新立即报错（立即失败分支，不该等那 400ms 上限）。
        fn failing(mut self) -> Self {
            self.failing = true;
            self
        }

        /// 用例：条目上已经有**上一个会话**的标识（超时分支只会查到它）。
        fn with_latest(self, session: &str) -> Self {
            match self.latest.lock() {
                Ok(mut latest) => *latest = Some(session.to_owned()),
                Err(poisoned) => *poisoned.into_inner() = Some(session.to_owned()),
            }
            self
        }

        /// 用例：接下来 `times` 次 `PlaybackInfo` 直接失败（补取第一次没取到）。
        fn fail_sources(self, times: usize) -> Self {
            match self.sources_failures.lock() {
                Ok(mut left) => *left = times,
                Err(poisoned) => *poisoned.into_inner() = times,
            }
            self
        }

        /// 用例：每次 `PlaybackInfo` 先等一个许可（把补取卡到想要的时刻）。
        fn gated(self, gate: Arc<tokio::sync::Semaphore>) -> Self {
            let mut me = self;
            me.sources_gate = Some(gate);
            me
        }

        /// 发过几次 `PlaybackInfo`。
        fn sources_calls(&self) -> usize {
            match self.sources_calls.lock() {
                Ok(guard) => *guard,
                Err(poisoned) => *poisoned.into_inner(),
            }
        }

        /// 取下一个标识，并把它记成条目上的"最近一次"（真 provider 的行为）。
        fn take_session(&self) -> Option<String> {
            let next = match self.sessions.lock() {
                Ok(mut queue) => queue.pop_front(),
                Err(poisoned) => poisoned.into_inner().pop_front(),
            };
            if let Some(session) = &next {
                match self.served.lock() {
                    Ok(mut served) => served.push(session.clone()),
                    Err(poisoned) => poisoned.into_inner().push(session.clone()),
                }
                match self.latest.lock() {
                    Ok(mut latest) => *latest = Some(session.clone()),
                    Err(poisoned) => *poisoned.into_inner() = Some(session.clone()),
                }
            }
            next
        }

        fn sources_for(&self, id: &ItemId) -> Vec<nova_core::MediaSource> {
            let mut source = source("src-1");
            source.item_id = id.clone();
            source.runtime = Some(Duration::from_secs(5400));
            vec![source]
        }

        fn served(&self) -> Vec<String> {
            match self.served.lock() {
                Ok(guard) => guard.clone(),
                Err(poisoned) => poisoned.into_inner().clone(),
            }
        }
    }

    fn session_item(id: &ItemId) -> nova_core::MediaItem {
        nova_core::MediaItem {
            parent_index_number: None,
            id: id.clone(),
            kind: nova_core::MediaKind::Movie,
            title: format!("片子 {}", id.as_str()),
            sort_title: String::new(),
            original_title: None,
            year: None,
            overview: None,
            genres: Vec::new(),
            runtime: Some(Duration::from_secs(5400)),
            parent_id: None,
            index_number: None,
            index_number_end: None,
            child_count: None,
            images: nova_core::ImageSet::default(),
            user_data: nova_core::UserData::default(),
            provider_ids: ProviderIds::default(),
            date_created: None,
        }
    }

    #[async_trait::async_trait]
    impl nova_provider::MediaProvider for SessionProvider {
        fn kind(&self) -> nova_core::ServerKind {
            nova_core::ServerKind::Jellyfin
        }

        fn base_url(&self) -> &str {
            "http://127.0.0.1:1"
        }

        fn server_info(&self) -> nova_core::ServerInfo {
            unreachable!("用例只走起播前刷新")
        }

        async fn public_info_as_server_info(
            &self,
        ) -> Result<nova_core::ServerInfo, nova_provider::ProviderError> {
            unreachable!("用例只走起播前刷新")
        }

        async fn public_info(
            &self,
        ) -> Result<nova_provider::PublicServerInfo, nova_provider::ProviderError> {
            unreachable!("用例只走起播前刷新")
        }

        async fn authenticate(
            &self,
            _user: &str,
            _password: &nova_secrets::SecretString,
        ) -> Result<nova_core::ServerInfo, nova_provider::ProviderError> {
            unreachable!("用例只走起播前刷新")
        }

        async fn libraries(
            &self,
        ) -> Result<Vec<nova_provider::Library>, nova_provider::ProviderError> {
            unreachable!("用例只走起播前刷新")
        }

        async fn items(
            &self,
            _query: nova_provider::ItemQuery,
        ) -> Result<nova_provider::Page<nova_core::MediaItem>, nova_provider::ProviderError>
        {
            unreachable!("用例只走起播前刷新")
        }

        async fn item(
            &self,
            id: &ItemId,
        ) -> Result<nova_core::MediaItem, nova_provider::ProviderError> {
            if self.stalling {
                // 起播前刷新有短预算上限：挂住就能稳定走到超时分支。
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            if let Some(delay) = self.item_delay {
                // WAN 上比 400ms 慢的 `PlaybackInfo`：本地无源时必须等到它回来。
                tokio::time::sleep(delay).await;
            }
            if self.failing {
                // 立即失败分支：调用方应该马上退回缓存，而不是也等满 400ms。
                return Err(nova_provider::ProviderError::NotFound);
            }
            Ok(session_item(id))
        }

        async fn children(
            &self,
            _id: &ItemId,
        ) -> Result<Vec<nova_core::MediaItem>, nova_provider::ProviderError> {
            unreachable!("用例只走起播前刷新")
        }

        async fn sources(
            &self,
            id: &ItemId,
        ) -> Result<Vec<nova_core::MediaSource>, nova_provider::ProviderError> {
            // 真实服务端行为：每取一次 `PlaybackInfo` 就给一个新标识，并把它记成条目上
            // 的"最近一次"（旧会话的标识就此被覆盖，正是审查指出的那个问题）。
            self.take_session();
            if self.interleaved {
                // 另一次 `PlaybackInfo` 紧跟着完成：调用方接下来去查“最近一次”时，
                // 条目上的记录已经是别人的标识了。
                self.take_session();
            }
            Ok(self.sources_for(id))
        }

        async fn sources_with_session(
            &self,
            id: &ItemId,
        ) -> Result<nova_provider::PlaybackSources, nova_provider::ProviderError> {
            match self.sources_calls.lock() {
                Ok(mut calls) => *calls += 1,
                Err(poisoned) => *poisoned.into_inner() += 1,
            }
            if let Some(gate) = &self.sources_gate {
                let _ = gate.acquire().await;
            }
            let failed = match self.sources_failures.lock() {
                Ok(mut left) => {
                    let failed = *left > 0;
                    *left = left.saturating_sub(1);
                    failed
                }
                Err(poisoned) => {
                    let mut left = poisoned.into_inner();
                    let failed = *left > 0;
                    *left = left.saturating_sub(1);
                    failed
                }
            };
            if failed {
                return Err(nova_provider::ProviderError::Network("补取失败".to_owned()));
            }
            // 真实现的原子版本：资源与标识出自同一次 `PlaybackInfo`。
            let play_session_id = self.take_session();
            if self.interleaved {
                // 响应回来了，但 player 用上标识之前又插了一次 `PlaybackInfo`
                // （重播 / 另一次 PlaybackInfo）：条目上的“最近一次”变成别人的标识。
                self.take_session();
            }
            let sources = if self.empty_sources {
                Vec::new()
            } else {
                self.sources_for(id)
            };
            Ok(nova_provider::PlaybackSources {
                sources,
                play_session_id,
            })
        }

        fn latest_play_session_id(&self, _item: &ItemId) -> Option<String> {
            match self.latest.lock() {
                Ok(guard) => guard.clone(),
                Err(poisoned) => poisoned.into_inner().clone(),
            }
        }

        async fn stream_target(
            &self,
            _item: &ItemId,
            _source: &SourceId,
        ) -> Result<nova_provider::StreamTarget, nova_provider::ProviderError> {
            // 用例不看直链；失败只会让 `OpenReady` 带错误回来（`post` 是空的）。
            match self.stream_status {
                Some(status) => Err(nova_provider::ProviderError::Http { status }),
                None => Err(nova_provider::ProviderError::NoToken),
            }
        }

        async fn report_started(
            &self,
            _progress: &PlaybackProgress,
        ) -> Result<(), nova_provider::ProviderError> {
            unreachable!("上报走注入的假 sink，不经过 provider")
        }

        async fn report_stopped(
            &self,
            _progress: &PlaybackProgress,
        ) -> Result<(), nova_provider::ProviderError> {
            unreachable!("上报走注入的假 sink，不经过 provider")
        }

        async fn report_progress(
            &self,
            _progress: &PlaybackProgress,
        ) -> Result<(), nova_provider::ProviderError> {
            unreachable!("上报走注入的假 sink，不经过 provider")
        }

        async fn image(
            &self,
            _request: nova_provider::ImageRequest,
        ) -> Result<Vec<u8>, nova_provider::ProviderError> {
            unreachable!("用例只看会话标识")
        }

        async fn logout(&self) -> Result<(), nova_provider::ProviderError> {
            Ok(())
        }
    }

    /// 审查 🟡1：会话标识要跟着**会话**走，而不是跟着条目（provider 的"最近一次"）。
    ///
    /// 以前 `build_progress_at` 不写标识，靠 `sink::Progress::stamp` 在入队那一刻去查
    /// 条目上的"最近一次"。但同一部片重播 / 另一次 `PlaybackInfo` 会把映射覆盖成
    /// **第三个**标识：
    /// 之后入队的 `Exit` 带的就是详情刷新那个标识，服务端关错会话。
    ///
    /// 现在 player 在起播拿到 `PlaybackInfo` 的那一刻就把标识记进本会话，每条进度
    /// 原样带走；`stamp` 只在进度没带标识时兜底。
    #[test]
    fn play_session_id_stays_bound_to_its_own_session() {
        let (_dir, local, mut player, runtime) = switch_fixture();
        // 三次 `PlaybackInfo`：起播（旧会话）、播放中详情刷新、重播（新会话）。
        let provider = Arc::new(SessionProvider::new(&[
            "sess-old",
            "sess-detail",
            "sess-new",
        ]));
        player.provider = Some(Arc::clone(&provider) as Arc<dyn nova_provider::MediaProvider>);
        let recorder = Arc::new(RecordingSink::default());
        player.progress = sink::Progress::for_test(
            &local,
            runtime.handle(),
            Arc::clone(&recorder) as Arc<dyn ProgressSink>,
        );

        let post: Post = Arc::new(|_| {});
        player.begin("a", None, None, &post);
        player.target = player.pending.take();
        player.session.handle(EngineEvent::FirstFrame);
        player.session.advance_position(Duration::from_secs(600));

        assert_eq!(
            provider.served(),
            ["sess-old"],
            "用例前提：起播前刷新取过一次 PlaybackInfo"
        );
        let first = player.build_progress().expect("出画后可以上报");
        assert_eq!(
            first.play_session_id.as_deref(),
            Some("sess-old"),
            "起播时拿到的标识必须记进本会话，写进每条进度"
        );
        player.report(ProgressTrigger::Seek);

        // 播放中另一次 `PlaybackInfo`：条目上的"最近一次"被覆盖，但本会话的进度不能跟着变。
        let item = ItemId::new("a");
        runtime
            .block_on(nova_provider::MediaProvider::sources(
                provider.as_ref(),
                &item,
            ))
            .expect("详情刷新");
        assert_eq!(
            nova_provider::MediaProvider::latest_play_session_id(provider.as_ref(), &item)
                .as_deref(),
            Some("sess-detail"),
            "用例前提：详情刷新会覆盖条目上的标识"
        );
        player.session.advance_position(Duration::from_secs(10));
        let after_refresh = player.build_progress().expect("出画后可以上报");
        assert_eq!(
            after_refresh.play_session_id.as_deref(),
            Some("sess-old"),
            "详情刷新不能改掉本会话的标识（否则 Exit 关错会话）"
        );
        player.report(ProgressTrigger::Seek);

        // 同一部片重播：旧会话的 `Exit` 用**旧**标识交给 worker，新会话取到新标识。
        player.begin("a", None, None, &post);
        assert!(
            wait_until(|| recorder.stop_sessions().len() == 1),
            "worker 应在期限内交出旧会话的 Exit: {:?}",
            recorder.stop_sessions()
        );
        assert_eq!(
            recorder.stop_sessions(),
            [Some("sess-old".to_owned())],
            "旧会话的 stop 必须带旧会话的标识（不是详情刷新的那个，也不是新会话的）"
        );

        player.target = player.pending.take();
        player.session.handle(EngineEvent::FirstFrame);
        let second = player.build_progress().expect("重播出画后可以上报");
        assert_eq!(
            second.play_session_id.as_deref(),
            Some("sess-new"),
            "重播是新会话：首报要带新会话的标识"
        );
        player.report(ProgressTrigger::Seek);

        assert!(
            wait_until(|| recorder.report_sessions().len() == 4),
            "旧会话的两条 + Exit + 新会话首报都应交给 worker: {:?}",
            recorder.report_sessions()
        );
        assert_eq!(
            recorder.report_sessions(),
            [
                Some("sess-old".to_owned()),
                Some("sess-old".to_owned()),
                Some("sess-old".to_owned()),
                Some("sess-new".to_owned()),
            ],
            "每条进度都带自己会话的标识：详情刷新（sess-detail）不能污染任何一条"
        );
    }

    /// 起播那次 `PlaybackInfo` 是**原子**的：资源与会话标识来自同一个响应。
    ///
    /// 以前 player 先 `sources()`、再 `latest_play_session_id()`：两次调用之间如果插进
    /// 一次别人的 `PlaybackInfo`（重播等），本会话就会拿到**别人的**标识，退出时关错会话。
    /// 现在 `sources_with_session()` 把标识随资源一起带回，player 直接用这个值。
    #[test]
    fn startup_snapshot_uses_the_same_playback_info_response() {
        let (_dir, _local, mut player, runtime) = switch_fixture();
        // 起播那次 `PlaybackInfo` 给 `sess-own`；紧接着又插了一次（`sess-detail`）。
        let provider = Arc::new(SessionProvider::new(&["sess-own", "sess-detail"]).interleaved());
        player.provider = Some(Arc::clone(&provider) as Arc<dyn nova_provider::MediaProvider>);

        let post: Post = Arc::new(|_| {});
        player.begin("a", None, None, &post);

        assert_eq!(
            nova_provider::MediaProvider::latest_play_session_id(
                provider.as_ref(),
                &ItemId::new("a")
            )
            .as_deref(),
            Some("sess-detail"),
            "用例前提：插进来的那次 PlaybackInfo 把条目上的记录覆盖了"
        );
        assert_eq!(
            player.play_session_id.as_deref(),
            Some("sess-own"),
            "本会话的标识必须取自起播那次响应，不能回头查“最近一次”"
        );

        // 老做法（`sources()` + `latest_play_session_id()`）会拿到插进来的那个：
        // 同一个前提在另一份假 provider 上重放一遍，锁住“为什么不能再分两步查”。
        let legacy = SessionProvider::new(&["sess-own", "sess-detail"]).interleaved();
        runtime
            .block_on(nova_provider::MediaProvider::sources(
                &legacy,
                &ItemId::new("a"),
            ))
            .expect("取资源");
        assert_eq!(
            nova_provider::MediaProvider::latest_play_session_id(&legacy, &ItemId::new("a"))
                .as_deref(),
            Some("sess-detail"),
            "分两步查时拿到的就是别人的标识——正是这次要修的"
        );
    }

    /// 起播前刷新超时（400ms 上限）→ 本会话的会话标识**不知道**：不拿条目上的旧标识
    /// 顶替，也不上报实时进度；后台补取一次 `PlaybackInfo`，拿到新标识之后才上报。
    ///
    /// 修复前的行为是入队时 `stamp` 退回条目上的“最近一次”（上一次 `PlaybackInfo` 的
    /// 旧标识），靠“服务端大概会把它当无效会话丢掉”这个未验证的预期。那条降级路径
    /// 现在没了：本用例断言旧标识一条都发不出去。
    #[test]
    fn startup_refresh_timeout_waits_for_a_fresh_playback_info_before_reporting() {
        let (_dir, local, mut player, runtime) = switch_fixture();
        // `item()` 挂住：起播前刷新必然撞上 400ms 上限；条目上留着旧会话的标识，
        // 后台补取的那次 `PlaybackInfo` 给 `sess-fresh`。
        let provider = Arc::new(
            SessionProvider::new(&["sess-fresh"])
                .with_latest("sess-stale")
                .stalling(),
        );
        player.provider = Some(Arc::clone(&provider) as Arc<dyn nova_provider::MediaProvider>);
        let recorder = Arc::new(RecordingSink::default());
        player.progress = sink::Progress::for_test_with_provider(
            &local,
            runtime.handle(),
            Arc::clone(&recorder) as Arc<dyn ProgressSink>,
            Arc::clone(&provider) as Arc<dyn nova_provider::MediaProvider>,
        );

        let post: Post = Arc::new(|_| {});
        // 必须有耗时断言：`begin` 里那 400ms 超时是**同步阻塞**的，而失败分支
        // （`item()` 立刻返回 `Err`）会几乎当场返回。只断言“标识是 None”区分不了两者：
        // 前者是“超时退回缓存”，后者是“刷新失败退回缓存”。
        // 阈值放宽到 350ms–2s：CI 上机器再忙，400ms 的上限也不会提前到点；
        // 而立即报错分支只要几百微秒。
        let started = Instant::now();
        player.begin("a", None, None, &post);
        let refresh = started.elapsed();
        assert!(
            (Duration::from_millis(350)..Duration::from_secs(2)).contains(&refresh),
            "起播前刷新必须在 400ms 上限上超时（实际耗时 {refresh:?}）：\
             过短说明走的是立即报错分支，过长说明上限没生效"
        );
        assert!(
            player.play_session_id.is_none(),
            "起播前刷新超时：本会话的标识必须是 None，不能拿旧标识顶替"
        );
        assert!(
            player.awaiting_session_id,
            "标识还没拿到：本会话处于“等后台补取”的状态"
        );

        player.target = player.pending.take();
        player.session.handle(EngineEvent::FirstFrame);
        player.session.advance_position(Duration::from_secs(600));
        let progress = player.build_progress().expect("出画后可以上报");
        assert!(
            progress.play_session_id.is_none(),
            "player 不能自己编标识出来"
        );
        // 等待期间一条实时进度都不发（拿旧标识发是碰运气，不带标识发服务端会丢）。
        player.report(ProgressTrigger::Seek);
        player.session_ticks();
        assert!(
            recorder.reports().is_empty(),
            "标识还不知道时不能上报（尤其是不能带条目上的旧标识）: {:?}",
            recorder.report_sessions()
        );

        // 后台补取的结果在心跳里落地：之后的上报带**新**标识。
        assert!(
            wait_until(|| {
                player.adopt_refreshed_session_id();
                player.play_session_id.is_some()
            }),
            "后台补取的会话标识必须在期限内落地"
        );
        assert_eq!(player.play_session_id.as_deref(), Some("sess-fresh"));
        assert_eq!(
            provider.served(),
            ["sess-fresh"],
            "后台必须真的再取了一次 `PlaybackInfo`"
        );
        assert!(!player.awaiting_session_id);
        player.report(ProgressTrigger::Seek);
        assert!(
            wait_until(|| recorder.report_sessions().len() == 1),
            "拿到新标识之后应当照常上报: {:?}",
            recorder.report_sessions()
        );
        assert_eq!(
            recorder.report_sessions(),
            [Some("sess-fresh".to_owned())],
            "上报带的是补取到的新标识，而不是条目上的旧标识（sess-stale）"
        );
    }

    /// 后台补取也失败 / 服务端没给标识：本会话一直不上报，**绝不**回头用旧标识。
    #[test]
    fn a_session_without_a_session_id_never_reports() {
        let (_dir, local, mut player, runtime) = switch_fixture();
        let provider = Arc::new(
            SessionProvider::new(&[])
                .with_latest("sess-stale")
                .stalling(),
        );
        player.provider = Some(Arc::clone(&provider) as Arc<dyn nova_provider::MediaProvider>);
        let recorder = Arc::new(RecordingSink::default());
        player.progress = sink::Progress::for_test_with_provider(
            &local,
            runtime.handle(),
            Arc::clone(&recorder) as Arc<dyn ProgressSink>,
            Arc::clone(&provider) as Arc<dyn nova_provider::MediaProvider>,
        );

        let post: Post = Arc::new(|_| {});
        player.begin("a", None, None, &post);
        player.target = player.pending.take();
        player.session.handle(EngineEvent::FirstFrame);
        player.session.advance_position(Duration::from_secs(600));

        // 后台补取回来了，但没给标识（`sessions` 为空 → `None`）。
        assert!(
            wait_until(|| {
                player.adopt_refreshed_session_id();
                player.id_refresh.is_none()
            }),
            "后台补取的结果必须回来（哪怕是没有标识）"
        );
        assert!(player.play_session_id.is_none());
        assert!(
            player.awaiting_session_id,
            "不知道标识的会话一直处于“不上报”状态"
        );

        player.report(ProgressTrigger::Seek);
        player.session_ticks();
        assert!(
            recorder.reports().is_empty(),
            "一个没有标识的会话不能上报任何进度（旧标识也不能用）: {:?}",
            recorder.report_sessions()
        );
    }

    /// 起播前刷新超时 → 本会话进入“等会话标识”，并注入可观测的上报 sink。
    ///
    /// `steps` 替换补取的退避（用例要毫秒级的排期，不能真等 5 秒）。
    fn awaiting_session_fixture(
        provider: Arc<SessionProvider>,
        steps: Vec<Duration>,
    ) -> (
        tempfile::TempDir,
        Arc<Local>,
        Player,
        tokio::runtime::Runtime,
        Arc<RecordingSink>,
    ) {
        let (dir, local, mut player, runtime) = switch_fixture();
        player.provider = Some(Arc::clone(&provider) as Arc<dyn nova_provider::MediaProvider>);
        let recorder = Arc::new(RecordingSink::default());
        player.progress = sink::Progress::for_test_with_provider(
            &local,
            runtime.handle(),
            Arc::clone(&recorder) as Arc<dyn ProgressSink>,
            Arc::clone(&provider) as Arc<dyn nova_provider::MediaProvider>,
        );
        player.id_retry.interval = steps.last().copied().unwrap_or(Duration::from_millis(20));
        player.id_retry.steps = steps;
        let post: Post = Arc::new(|_| {});
        player.begin("a", None, None, &post);
        player.target = player.pending.take();
        player.session.handle(EngineEvent::FirstFrame);
        player.session.advance_position(Duration::from_secs(600));
        (dir, local, player, runtime, recorder)
    }

    /// 审查：补取会话标识不能只试一次。第一次失败 → 按退避再取 → 拿到**新**标识后
    /// 后续进度带它上报（旧实现一次失败就整场不上报，这次观看的进度全丢）。
    #[test]
    fn session_id_refresh_retries_with_backoff_until_it_succeeds() {
        let provider = Arc::new(
            SessionProvider::new(&["sess-late"])
                .with_latest("sess-stale")
                .stalling()
                .fail_sources(1),
        );
        let (_dir, _local, mut player, _runtime, recorder) =
            awaiting_session_fixture(Arc::clone(&provider), vec![Duration::from_millis(10)]);

        assert!(player.awaiting_session_id, "起播前刷新超时：本会话在等标识");
        // 第一次后台补取失败 → 排下一次（不能就此放弃）。
        assert!(
            wait_until(|| {
                player.service_session_id_refresh();
                player.id_refresh.is_none() && player.id_retry.at.is_some()
            }),
            "第一次补取失败后必须排下一次补取"
        );
        assert!(player.play_session_id.is_none());
        player.report(ProgressTrigger::Seek);
        assert!(
            recorder.reports().is_empty(),
            "还没有标识：一条都不能发: {:?}",
            recorder.report_sessions()
        );

        // 退避到点：第二次补取拿到标识。
        assert!(
            wait_until(|| {
                player.service_session_id_refresh();
                player.play_session_id.is_some()
            }),
            "退避到点后必须再取一次并拿到标识"
        );
        assert_eq!(player.play_session_id.as_deref(), Some("sess-late"));
        assert_eq!(provider.sources_calls(), 2, "失败一次 + 成功一次");
        assert!(!player.awaiting_session_id, "拿到标识就不再等");
        assert!(player.id_retry.at.is_none(), "拿到标识后不再排期");

        player.report(ProgressTrigger::Seek);
        assert!(
            wait_until(|| recorder.report_sessions().len() == 1),
            "拿到标识之后应当照常上报: {:?}",
            recorder.report_sessions()
        );
        assert_eq!(
            recorder.report_sessions(),
            [Some("sess-late".to_owned())],
            "补取到的标识属于本会话（不是条目上的旧标识 sess-stale）"
        );
    }

    /// 审查：服务端本来就不给 `PlaySessionId`（`PlaybackInfo` **成功**但字段为空）时，
    /// 也要进入“等标识”并走补取：player 永远不会把 `play_session_id = None` 交给 provider。
    ///
    /// 修前这条路径直接把 `None` 写进本会话，于是「每条实时进度都带 None」地提交上去
    /// （`Progress::reportable` 只在退出路径拦），回拉时服务端的旧值再把本地盖掉。
    #[test]
    fn playback_info_without_a_session_id_never_reports_a_none_progress() {
        let provider = Arc::new(SessionProvider::new(&[]).with_latest("sess-stale"));
        let (_dir, _local, mut player, _runtime, recorder) =
            awaiting_session_fixture(Arc::clone(&provider), vec![Duration::from_millis(10)]);

        // 这次刷新是成功的（不是超时分支）：资源回来了，只是没给标识。
        assert!(player.play_session_id.is_none());
        assert!(
            player.awaiting_session_id,
            "服务端没给标识时也必须进入等待，不能把 None 交给 provider"
        );
        assert!(player.id_retry.at.is_some(), "要排一次补取");

        player.report(ProgressTrigger::Seek);
        player.session_ticks();
        assert!(
            recorder.reports().is_empty(),
            "没有标识的进度一条都不能提交: {:?}",
            recorder.report_sessions()
        );

        // 补取也只给 None：仍然一条都不发，并继续按退避排期。
        assert!(
            wait_until(|| {
                player.service_session_id_refresh();
                provider.sources_calls() >= 2
            }),
            "服务端不给标识也要真的再取一次"
        );
        assert!(player.id_retry.at.is_some(), "没拿到标识就继续排期");
        player.report(ProgressTrigger::Seek);
        player.session_ticks();
        assert!(
            recorder.reports().is_empty(),
            "补取也没给标识时仍然一条都不发: {:?}",
            recorder.report_sessions()
        );
    }

    /// R4：暂停期间一条补取请求都不发；暂停超过上限后丢掉排期（停止补取），
    /// 恢复播放时从第一步（`steps[0]`）重新开始退避——不立刻打服务端。
    ///
    /// 修复前每 60 秒无限重试，不管用户是暂停、锁屏还是去睡觉。
    #[test]
    fn paused_playback_stops_refetching_and_resuming_restarts_the_backoff() {
        let provider = Arc::new(
            SessionProvider::new(&["sess-late"])
                .stalling()
                .fail_sources(1),
        );
        let (_dir, _local, mut player, _runtime, recorder) =
            awaiting_session_fixture(Arc::clone(&provider), vec![Duration::from_millis(20)]);
        // 用例不能真等 10 分钟：把暂停上限缩到 60ms。
        player.id_retry.pause_limit = Duration::from_millis(60);
        assert!(player.awaiting_session_id, "前提：本会话在等标识");
        // 起播超时时已经有一次补取在飞：先让它失败、落下排期，再暂停。
        assert!(
            wait_until(|| {
                player.service_session_id_refresh();
                player.id_refresh.is_none() && player.id_retry.at.is_some()
            }),
            "第一次补取失败后要排下一次"
        );
        assert_eq!(provider.sources_calls(), 1, "前提：已经取过一次并失败");
        assert!(player.session.pause(), "前提：进入暂停");

        // 暂停期间：排期早就到点了，但一拍请求都不能发。
        let paused = Instant::now();
        while paused.elapsed() < Duration::from_millis(120) {
            player.service_session_id_refresh();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(provider.sources_calls(), 1, "暂停期间一条补取请求都不发");
        assert!(
            player.id_retry.at.is_none(),
            "暂停超过上限要丢掉排期（停止补取）"
        );
        assert!(player.awaiting_session_id, "标识仍不知道：本会话继续不上报");
        player.report(ProgressTrigger::Seek);
        assert!(
            recorder.reports().is_empty(),
            "暂停期间也不发没有标识的进度: {:?}",
            recorder.report_sessions()
        );

        // 恢复播放：重新从第一步开始退避，恢复那一刻不能立刻发请求。
        assert!(player.session.play(), "前提：恢复播放");
        player.service_session_id_refresh();
        assert!(player.id_retry.at.is_some(), "恢复播放要重新排第一次补取");
        assert_eq!(
            provider.sources_calls(),
            1,
            "重新开始退避：恢复后不立刻补取"
        );
        assert!(
            wait_until(|| {
                player.service_session_id_refresh();
                provider.sources_calls() >= 2
            }),
            "恢复播放后到点要重新补取"
        );
        assert_eq!(player.play_session_id.as_deref(), Some("sess-late"));
        assert!(!player.awaiting_session_id, "拿到标识就恢复上报");
    }

    /// 审查：退出之后才回来的补取结果不能落到已经结束的会话上（代次 / 清字段守卫）。
    #[test]
    fn session_id_result_arriving_after_exit_is_dropped() {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let provider = Arc::new(
            SessionProvider::new(&["sess-late"])
                .stalling()
                .gated(Arc::clone(&gate)),
        );
        let (_dir, local, mut player, runtime) = switch_fixture();
        player.provider = Some(Arc::clone(&provider) as Arc<dyn nova_provider::MediaProvider>);
        let recorder = Arc::new(RecordingSink::default());
        player.progress = sink::Progress::for_test_with_provider(
            &local,
            runtime.handle(),
            Arc::clone(&recorder) as Arc<dyn ProgressSink>,
            Arc::clone(&provider) as Arc<dyn nova_provider::MediaProvider>,
        );

        let post: Post = Arc::new(|_| {});
        player.begin("a", None, None, &post);
        assert!(player.awaiting_session_id);
        assert!(
            player.id_refresh.is_some(),
            "补取请求已经在飞（卡在闸门上）"
        );

        // 还没出画：没有可上报的位置，退出不提交任何东西。
        assert!(player.exit(Duration::ZERO).is_none());
        assert!(
            !player.awaiting_session_id && player.id_refresh.is_none(),
            "退出必须清掉补取状态"
        );

        // 现在让那次补取回来：它带回的**是**一个新标识，但不能写进已经结束的会话。
        gate.add_permits(1);
        assert!(
            wait_until(|| provider.served() == ["sess-late".to_owned()]),
            "用例前提：晚到的那次补取真的取到了标识"
        );
        player.session_ticks();
        player.service_session_id_refresh();
        assert!(
            player.play_session_id.is_none(),
            "退出之后才回来的标识不能落到已经结束的会话上"
        );
        assert_eq!(provider.sources_calls(), 1, "会话结束后不再发请求");
        assert!(
            recorder.reports().is_empty() && recorder.stops().is_empty(),
            "没有出画的会话退出时什么都不发"
        );
    }

    /// 审查：退出时仍不知道标识 → 退出后台流程里**最后再取一次**。
    /// 取到了就用新标识正常发 `Stopped`（带本次位置），结果 `Sent`。
    #[test]
    fn exit_fetches_one_more_session_id_and_reports_stopped_with_it() {
        // 第一次补取失败（起播前刷新超时后的那一次），退出的那一次才拿到标识。
        let provider = Arc::new(
            SessionProvider::new(&["sess-exit"])
                .stalling()
                .fail_sources(1),
        );
        let (_dir, _local, mut player, runtime, recorder) =
            awaiting_session_fixture(Arc::clone(&provider), vec![Duration::from_secs(60)]);
        assert!(
            wait_until(|| {
                player.service_session_id_refresh();
                player.id_refresh.is_none() && player.id_retry.at.is_some()
            }),
            "第一次补取失败后要排下一次（本用例不再触发它）"
        );
        assert!(player.play_session_id.is_none());

        let exit = player
            .exit(Duration::ZERO)
            .expect("退出后台流程要交回完成信号");
        let outcome = runtime.block_on(exit).expect("Exit 结果");
        assert!(
            matches!(outcome, ExitOutcome::Sent),
            "取到标识后要照常上报（结果 Sent）: {outcome:?}"
        );
        assert_eq!(provider.sources_calls(), 2, "失败一次 + 退出时补取一次");
        assert_eq!(
            recorder.stop_sessions(),
            [Some("sess-exit".to_owned())],
            "Stopped 必须带退出时补到的新标识"
        );
        assert_eq!(
            recorder.stops(),
            [("a".to_owned(), Duration::from_secs(600))],
            "Stopped 带本次位置"
        );
    }

    /// 审查：退出时也补不到标识 → `NotReported`：不上报（不猜标识），
    /// 但本次位置要留在本地缓存里（续播点），不能整段丢掉。
    #[test]
    fn exit_without_a_session_id_keeps_this_watch_in_the_local_cache() {
        let provider = Arc::new(SessionProvider::new(&[]).stalling().fail_sources(1));
        let (_dir, local, mut player, runtime, recorder) =
            awaiting_session_fixture(Arc::clone(&provider), vec![Duration::from_secs(60)]);
        assert!(
            wait_until(|| {
                player.service_session_id_refresh();
                player.id_refresh.is_none() && player.id_retry.at.is_some()
            }),
            "第一次补取失败后要排下一次"
        );

        let exit = player
            .exit(Duration::ZERO)
            .expect("退出后台流程要交回完成信号");
        let outcome = runtime.block_on(exit).expect("Exit 结果");
        assert!(
            matches!(outcome, ExitOutcome::NotReported),
            "补不到标识只能不报: {outcome:?}"
        );
        assert!(
            recorder.reports().is_empty(),
            "不带标识的进度一条都不能发: {:?}",
            recorder.report_sessions()
        );
        assert!(recorder.stops().is_empty(), "也不发 Stopped（不猜标识）");

        let server = local.server_id().expect("服务器");
        let item = local
            .db
            .item(&server, &ItemId::new("a"))
            .expect("读条目")
            .expect("条目在缓存里");
        assert_eq!(
            item.user_data.resume_position,
            Duration::from_secs(600),
            "本次位置必须写进本地缓存（本次运行里的续播点）"
        );
        assert!(!item.user_data.played, "只回填续播点，不把这次观看标成已看");
    }

    /// `NotReported` 写本地缓存那条走的是**回拉写入用的同一个函数**
    /// （`Database::update_item_watch_state`），所以它同时被置顶
    /// （`resume_rank = MAX + 1`）：「继续观看」的第一条就是这次退出的条目，不用等下一次
    /// 整库同步。v7 引入 `resume_rank` 之后这个行为自动成立（player 侧不用改），
    /// 这条测试只是把它钉住。
    #[test]
    fn exit_without_a_session_id_puts_this_watch_first_in_continue_watching() {
        let provider = Arc::new(SessionProvider::new(&[]).stalling().fail_sources(1));
        let (_dir, local, mut player, runtime, _recorder) =
            awaiting_session_fixture(Arc::clone(&provider), vec![Duration::from_secs(60)]);
        let server = local.server_id().expect("服务器");
        let order = |local: &Local| -> Vec<String> {
            local
                .db
                .continue_watching(&server, 30)
                .expect("继续观看")
                .into_iter()
                .map(|entry| entry.id.into_inner())
                .collect()
        };

        // 前提：另一条已经在「继续观看」里，而且本地记账时间比 a 新（旧版的
        // `updated_at DESC` 会把它排前面）。
        let mut other = local
            .db
            .item(&server, &ItemId::new("b"))
            .expect("读条目")
            .expect("条目在缓存里");
        other.user_data.resume_position = Duration::from_secs(300);
        local
            .db
            .upsert_items(&server, &[other], 3)
            .expect("写另一条的续播点");
        assert_eq!(
            order(&local),
            vec!["b".to_owned()],
            "前提：这一条已经在继续观看里"
        );

        let exit = player
            .exit(Duration::ZERO)
            .expect("退出后台流程要交回完成信号");
        let outcome = runtime.block_on(exit).expect("Exit 结果");
        assert!(
            matches!(outcome, ExitOutcome::NotReported),
            "补不到标识只能不报: {outcome:?}"
        );

        assert_eq!(
            order(&local),
            vec!["a".to_owned(), "b".to_owned()],
            "本次退出的条目要排到「继续观看」第一条（靠 resume_rank，不靠本地记账时间）"
        );
    }

    /// R2：本次已经看到片尾（剩余时长 ≤ `finished_threshold`）、又没同步到服务端时，
    /// 本地也要标成已看：`played = true`、`played_percentage = 100`、续播点清零
    /// （与服务端「看完」同口径）。
    ///
    /// 修复前只写了续播点，`played` 原样保留：这一集于是永远挂在「继续观看」里，
    /// 详情也一直写「继续」——而服务端根本没收到这次上报。
    #[test]
    fn exit_without_a_session_id_marks_a_finished_watch_as_played() {
        let provider = Arc::new(SessionProvider::new(&[]).stalling().fail_sources(1));
        let (_dir, local, mut player, runtime, recorder) =
            awaiting_session_fixture(Arc::clone(&provider), vec![Duration::from_secs(60)]);
        // fixture 已经把位置推到 600s / 5400s；再推到最后，让 `played` 为真
        // （剩余 0s ≤ finished_threshold）。
        player.session.advance_position(Duration::from_secs(4800));
        let progress = player.build_progress().expect("出画后可以上报");
        assert!(progress.played, "前提：本次已经看到片尾");

        let exit = player
            .exit(Duration::ZERO)
            .expect("退出后台流程要交回完成信号");
        let outcome = runtime.block_on(exit).expect("Exit 结果");
        assert!(
            matches!(outcome, ExitOutcome::NotReported),
            "补不到标识只能不报: {outcome:?}"
        );
        assert!(
            recorder.reports().is_empty() && recorder.stops().is_empty(),
            "不带标识的进度一条都不能发"
        );

        let server = local.server_id().expect("服务器");
        let item = local
            .db
            .item(&server, &ItemId::new("a"))
            .expect("读条目")
            .expect("条目在缓存里");
        assert!(item.user_data.played, "看到片尾就必须标成已看");
        assert_eq!(
            item.user_data.played_percentage,
            Some(100.0),
            "看完的百分比是 100"
        );
        assert_eq!(
            item.user_data.resume_position,
            Duration::ZERO,
            "看完要清掉续播点（与服务端一致，下次从头播）"
        );
    }

    /// R3：`submit_exit` 的兜底路径（本会话没有服务端会话标识 → `ExitWithoutReport`）
    /// 必须回报 `NotReported`。修复前回报 `Sent`，上层据此回拉服务端旧值，把本地
    /// 续播点（或者根本不存在的进度）盖成旧值。
    #[test]
    fn submit_exit_without_a_session_id_returns_not_reported() {
        let (_dir, local, mut player, runtime) = switch_fixture();
        let recorder = Arc::new(RecordingSink::default());
        player.progress = sink::Progress::for_test(
            &local,
            runtime.handle(),
            Arc::clone(&recorder) as Arc<dyn ProgressSink>,
        );
        let progress = PlaybackProgress {
            session_seq: 1,
            play_session_id: None,
            item_id: ItemId::new("a"),
            source_id: nova_core::SourceId::new("src-a"),
            position: Duration::from_secs(600),
            duration: Some(Duration::from_secs(5400)),
            played: false,
            paused: false,
            method: PlayMethod::DirectPlay,
        };
        let wait = player.progress.submit_exit(progress).expect("有上报通道");
        let outcome = runtime.block_on(wait).expect("Exit 结果");
        assert!(
            matches!(outcome, ExitOutcome::NotReported),
            "没有标识的兜底退出什么都没发，结果必须是 NotReported: {outcome:?}"
        );
        assert!(
            recorder.reports().is_empty() && recorder.stops().is_empty(),
            "兜底路径不猜标识：一条都不发"
        );
    }

    /// 起播前刷新的**立即失败**分支（`item()` 直接返回 `Err`）：同样退回缓存，
    /// 但不许等那 400ms 上限。
    ///
    /// 与 `startup_refresh_timeout_*` 的耗时断言配对：那边 ≥350ms 证明走的是超时分支，
    /// 这条 <300ms 证明走的是立即失败分支。两条合起来才能区分分支（注掉 `stalling()` 后
    /// 前者会以 ~80µs 失败，就是这个区别）。
    #[test]
    fn startup_refresh_failure_falls_back_without_waiting_for_the_timeout() {
        let (_dir, _local, mut player, _runtime) = switch_fixture();
        // `item()` 立刻报错：走 `Ok(Err(..))` 分支，不碰 400ms 超时。
        let provider = Arc::new(SessionProvider::new(&[]).failing());
        player.provider = Some(Arc::clone(&provider) as Arc<dyn nova_provider::MediaProvider>);

        let post: Post = Arc::new(|_| {});
        let started = Instant::now();
        player.begin("a", None, None, &post);
        let refresh = started.elapsed();
        assert!(
            refresh < Duration::from_millis(300),
            "起播前刷新立即报错：必须马上退回缓存，不能等满 400ms 上限（实际耗时 {refresh:?}）"
        );
        assert!(
            player.play_session_id.is_none(),
            "刷新失败：本会话的标识必须是 None，不能拿旧标识顶替"
        );
        assert!(
            provider.served().is_empty(),
            "用例前提：`item()` 先失败，`PlaybackInfo` 根本没发出去"
        );
    }

    /// 体检 R8-B1 / R8-B2：播完（`Ended`）后按播放键 / `Enter` → 重播，且从 0 开始。
    ///
    /// 以前 `Session::play` 在 `Ended` 返回 `false`，界面 toggle 完引擎一个命令都收不到；
    /// 就算走 `begin` 重开，也会沿用“播完条目仍保留的续播点”，画面直接停在片尾。
    #[test]
    fn returning_to_playback_after_end_starts_a_new_session_from_zero() {
        let (_dir, _local, mut player, _runtime, posted) = resume_fixture(true);
        let post = post_to(&posted);

        player.begin("item-1", None, None, &post);
        let first = wait_for_open(&posted).expect("首次起播请求");
        assert_eq!(
            first.resume_at,
            Duration::from_secs(2747),
            "用例前提：首次起播续在 45:47"
        );
        player.target = player.pending.take();
        let first_seq = player.session_seq;
        player.session.handle(EngineEvent::FirstFrame);
        player.session.handle(EngineEvent::Ended);
        assert_eq!(player.session.state(), SessionState::Ended);
        assert_eq!(player.session.position(), Duration::from_secs(5483));

        // 控制层的播放键 / Enter 最终都是“想要播放”这一个动作。
        player.set_playing(true);

        let replay = wait_for_open(&posted).expect("重播请求");
        assert_eq!(
            replay.resume_at,
            Duration::ZERO,
            "播完重播必须从 0 开始（不能续在片尾）"
        );
        assert_eq!(player.session.state(), SessionState::Opening);
        assert_eq!(player.session.position(), Duration::ZERO);
        assert!(
            player.session_seq > first_seq,
            "播完重播是新会话（代号递增，{} 应大于 {first_seq}）",
            player.session_seq
        );
    }

    /// 体检 R9-C5：会话**停在片尾却没有报 `Ended`** 时，按播放 / `Enter` 也必须重播。
    ///
    /// 真机路径：控制层隐藏 / 拖到 100% 时 `Session::seek` 把位置 clamp 到时长，
    /// 状态还是 `Paused`（mpv 的 `eof-reached` 本来就是 `true`，不会再报一次
    /// `Ended`）。修复前这里只是 `Session::play()`：从片尾恢复，一秒后又结束——
    /// 用户看到的是“按了没从头播”。
    #[test]
    fn playing_when_paused_at_the_end_starts_a_new_session_from_zero() {
        let (_dir, _local, mut player, _runtime, posted) = resume_fixture(true);
        let post = post_to(&posted);

        player.begin("item-1", None, None, &post);
        let first = wait_for_open(&posted).expect("首次起播请求");
        player.target = player.pending.take();
        let first_seq = player.session_seq;
        player.session.handle(EngineEvent::FirstFrame);
        player.session.pause();
        // 拖 / 跳到 100%：位置钉在时长，状态仍是暂停（没有 `Ended` 事件）。
        let duration = player.session.duration().expect("用例前提：时长已知");
        assert!(player.session.seek(duration));
        assert_eq!(player.session.position(), duration);
        assert_eq!(player.session.state(), SessionState::Paused);
        assert!(!first.resume_at.is_zero(), "用例前提：首次起播是续播");

        player.set_playing(true);

        let replay = wait_for_open(&posted).expect("停在片尾按播放必须重新起播");
        assert_eq!(replay.resume_at, Duration::ZERO, "必须从 0 开始");
        assert_eq!(player.session.state(), SessionState::Opening);
        assert_eq!(player.session.position(), Duration::ZERO);
        assert!(
            player.session_seq > first_seq,
            "重播是新会话（代号递增，{} 应大于 {first_seq}）",
            player.session_seq
        );
    }

    /// 片尾前 200ms 暂停后按播放：继续播最后那一点，不能从头重播。
    ///
    /// 修复前 `at_end_of_media` 把“距时长 250ms 内”都算播完，于是用户在离片尾
    /// 不到 250ms 的地方暂停一下、再按播放，会莫名其妙回到开头。
    #[test]
    fn pausing_before_the_end_continues_instead_of_replaying() {
        let (_dir, _local, mut player, _runtime, posted) = resume_fixture(true);
        let post = post_to(&posted);

        player.begin("item-1", None, None, &post);
        wait_for_open(&posted).expect("首次起播请求");
        player.target = player.pending.take();
        player.session.handle(EngineEvent::FirstFrame);
        player.session.pause();
        let duration = player.session.duration().expect("用例前提：时长已知");
        let near_end = duration - Duration::from_millis(200);
        assert!(player.session.seek(near_end));
        assert_eq!(player.session.state(), SessionState::Paused);
        let seq = player.session_seq;

        player.set_playing(true);

        assert_eq!(
            player.session.state(),
            SessionState::Playing,
            "片尾前 200ms 暂停后按播放应当继续播，而不是重播"
        );
        assert_eq!(player.session.position(), near_end, "继续播不重置位置");
        assert_eq!(player.session_seq, seq, "继续播不是新会话");
        let trace = Arc::clone(&player.host.borrow().trace);
        let trace = trace
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            trace.iter().any(|entry| entry == "play"),
            "应当给引擎发 play：{trace:?}"
        );
        assert!(
            !trace.iter().any(|entry| entry.starts_with("open:")),
            "不能重新起播：{trace:?}"
        );
    }

    /// 短素材在开头暂停不算播完：容差不能宽到把“还没开始”当“已经结束”。
    ///
    /// 修复前 250ms 容差下，200ms 的素材在 `position = 0` 暂停就满足
    /// `0 + 250ms >= 200ms`，按播放会直接从头重播。
    #[test]
    fn pausing_at_the_start_of_a_short_clip_is_not_the_end() {
        let (_dir, _local, mut player, _runtime, _posted) = resume_fixture(true);

        player
            .session
            .begin(Duration::ZERO, Some(Duration::from_millis(200)));
        player.session.handle(EngineEvent::FirstFrame);
        assert!(player.session.pause());

        assert!(
            !player.at_end_of_media(),
            "200ms 的素材在 0ms 暂停不能算播完"
        );
    }

    /// 体检 R9-C5 真机读数：位置 6002078ms、时长 6002079ms，差 1ms 仍算停在片尾。
    #[test]
    fn paused_within_one_frame_of_the_end_counts_as_finished() {
        let (_dir, _local, mut player, _runtime, _posted) = resume_fixture(true);

        player
            .session
            .begin(Duration::ZERO, Some(Duration::from_millis(6_002_079)));
        player.session.handle(EngineEvent::FirstFrame);
        assert!(player.session.seek(Duration::from_millis(6_002_078)));
        assert!(player.session.pause());

        assert!(
            player.at_end_of_media(),
            "距片尾一帧以内仍按“停在片尾”处理（R9-C5）"
        );
    }

    /// 复审 🟡2：元数据里的时长比真实文件长时，引擎自己报的 EOF 也算“播完”。
    ///
    /// 真机形态：服务端 `runtime` 比文件长 2 秒，播放停在真实 EOF（`keep-open` 下
    /// 状态是 `Paused`，引擎已经报过 `eof-reached` 但**不会再补发** `Ended`）。位置距
    /// 元数据时长还差 2s，40ms 容差永远命中不了——修复前按播放只是 `Session::play()`，
    /// 从片尾恢复一秒又结束，用户看到的是“按了没反应”。
    #[test]
    fn engine_eof_overrides_a_longer_metadata_duration() {
        let (_dir, _local, mut player, _runtime, posted) = resume_fixture(true);
        let post = post_to(&posted);

        player.begin("item-1", None, None, &post);
        wait_for_open(&posted).expect("首次起播请求");
        player.target = player.pending.take();
        let first_seq = player.session_seq;
        player.session.handle(EngineEvent::FirstFrame);
        let duration = player.session.duration().expect("用例前提：时长已知");
        // 播放到真实 EOF：元数据说还差 2 秒。
        let real_end = duration - Duration::from_secs(2);
        assert!(player.session.seek(real_end));
        assert!(player.session.pause());
        assert_eq!(player.session.state(), SessionState::Paused);
        assert!(
            !player.at_end_of_media(),
            "用例前提：只按元数据时长看还差 2s，容差命中不了"
        );
        // 引擎已经到 EOF（mpv 的 `eof-reached=true`），记下的片尾位置就是当前位置。
        player
            .host
            .borrow_mut()
            .set_engine_eof_for_test(true, Some(real_end));

        player.set_playing(true);

        let replay = wait_for_open(&posted).expect("引擎已到 EOF，按播放必须从头重播");
        assert_eq!(replay.resume_at, Duration::ZERO, "必须从 0 开始");
        assert_eq!(player.session.state(), SessionState::Opening);
        assert!(
            player.session_seq > first_seq,
            "重播是新会话（代号递增，{} 应大于 {first_seq}）",
            player.session_seq
        );
    }

    /// 复审 🟡1：引擎没记下片尾位置（`eof_position == None`）**且**元数据时长偏长时，
    /// 停在真实 EOF 的暂停态必须仍认作播完。
    ///
    /// `eof_position` 在极端情况下会是 `None`（worker 连实时读 `time-pos` 都拿不到），
    /// 这时只靠元数据时长的一帧容差永远命中不了：`runtime` 比真实文件长几十毫秒到几秒，
    /// 位置贴不到 `duration`，mpv 又不再补发 `Ended`——按播放就“按了没反应”。
    /// 兜底因此改成“位置至少到时长的 [`ENGINE_EOF_MIN_RATIO`]”。
    #[test]
    fn unlocated_engine_eof_at_the_real_end_still_replays() {
        let (_dir, _local, mut player, _runtime, posted) = resume_fixture(true);
        let post = post_to(&posted);

        player.begin("item-1", None, None, &post);
        wait_for_open(&posted).expect("首次起播请求");
        player.target = player.pending.take();
        let first_seq = player.session_seq;
        player.session.handle(EngineEvent::FirstFrame);
        let duration = player.session.duration().expect("用例前提：时长已知");
        // 播放到真实 EOF：元数据说还差 2 秒。
        let real_end = duration - Duration::from_secs(2);
        assert!(player.session.seek(real_end));
        assert!(player.session.pause());
        // 引擎报了 EOF，但没记下片尾位置（`eof_position == None`）。
        player.host.borrow_mut().set_engine_eof_for_test(true, None);
        assert!(
            player.at_end_of_media(),
            "元数据偏长时停在真实 EOF 也要算播完（否则按播放毫无反应）"
        );

        player.set_playing(true);

        let replay = wait_for_open(&posted).expect("停在真实 EOF，按播放必须从头重播");
        assert_eq!(replay.resume_at, Duration::ZERO, "必须从 0 开始");
        assert!(
            player.session_seq > first_seq,
            "重播是新会话（代号递增，{} 应大于 {first_seq}）",
            player.session_seq
        );
    }

    /// 会话在 277s 暂停、引擎残留 `eof-reached=true` 却没记下片尾位置时，按播放只
    /// 继续播，不能重开新会话从 0 开始（R6-11 的回归证据）。
    ///
    /// 修复前 `engine_at_eof` 在 `eof_position() == None` 时直接返回 `true`，于是任何
    /// “引擎侧残留 EOF、但会话只是中途暂停”的情形都被当成播完：按 Space 走到
    /// `replay()` → 新会话 + 位置 0，用户看到的是“按暂停，位置回 0 继续播”。
    #[test]
    fn paused_midway_with_an_unlocated_engine_eof_keeps_its_position() {
        let (_dir, _local, mut player, _runtime, posted) = resume_fixture(true);
        let post = post_to(&posted);

        player.begin("item-1", None, None, &post);
        wait_for_open(&posted).expect("首次起播请求");
        player.target = player.pending.take();
        player.session.handle(EngineEvent::FirstFrame);
        // 播到 4:37（277s）后暂停。
        let paused_at = Duration::from_secs(277);
        assert!(player.session.seek(paused_at));
        assert!(player.session.pause());
        // 引擎侧残留 `eof-reached=true`，但没有记下片尾位置（`eof_position == None`）。
        player.host.borrow_mut().set_engine_eof_for_test(true, None);
        assert!(
            !player.at_end_of_media(),
            "位置在 4:37（约 5%）、离片尾很远，不能因为读不到 eof_position 就当播完"
        );
        let seq = player.session_seq;

        player.set_playing(true);

        assert_eq!(player.session.state(), SessionState::Playing);
        assert_eq!(player.session.position(), paused_at, "继续播不重置位置");
        assert_eq!(player.session_seq, seq, "继续播不是新会话");
        let queued = posted
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(queued.len(), 0, "不能发出新的 open 请求");
        let trace = Arc::clone(&player.host.borrow().trace);
        let trace = trace
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            trace.iter().any(|entry| entry == "play"),
            "应当给引擎发 play：{trace:?}"
        );
        assert!(
            !trace.iter().any(|entry| entry.starts_with("open:")),
            "不能重新起播：{trace:?}"
        );
    }

    /// 复审 🟡：片尾 → 拖回中段，`eof-reached=false` 还没到时按播放，必须从中段继续。
    ///
    /// 修复前引擎兜底只看 `eof-reached`（`shared.eof` 只在观察到属性变化时才更新），
    /// 于是“刚拖回中段”被当成“停在片尾”，按播放从 0 重播、吞掉刚做的 seek。
    #[test]
    fn pressing_play_after_seeking_out_of_the_end_continues_from_the_seek() {
        let (_dir, _local, mut player, _runtime, posted) = resume_fixture(true);
        let post = post_to(&posted);

        player.begin("item-1", None, None, &post);
        wait_for_open(&posted).expect("首次起播请求");
        player.target = player.pending.take();
        player.session.handle(EngineEvent::FirstFrame);
        let duration = player.session.duration().expect("用例前提：时长已知");
        // 播到真实 EOF（元数据说还差 1 秒）并暂停：引擎报 EOF，记下片尾位置。
        let real_end = duration - Duration::from_secs(1);
        assert!(player.session.seek(real_end));
        assert!(player.session.pause());
        player
            .host
            .borrow_mut()
            .set_engine_eof_for_test(true, Some(real_end));

        // 用户拖回中段：mpv 还没送 `eof-reached=false`，引擎侧仍报 EOF。
        let middle = duration / 2;
        let seq = player.session_seq;
        player.seek(middle);
        assert_eq!(player.session.position(), middle);
        assert_eq!(player.session.state(), SessionState::Paused);

        player.set_playing(true);

        assert_eq!(
            player.session.state(),
            SessionState::Playing,
            "拖回中段后按播放必须继续播，不能从头重播"
        );
        assert_eq!(player.session.position(), middle, "继续播不能重置位置");
        assert_eq!(player.session_seq, seq, "继续播不是新会话");
        let trace = Arc::clone(&player.host.borrow().trace);
        let trace = trace
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            !trace.iter().any(|entry| entry.starts_with("open:")),
            "不能重新起播：{trace:?}"
        );
        assert!(
            trace.iter().any(|entry| entry == "play"),
            "应当给引擎发 play：{trace:?}"
        );
    }

    /// 复审 🟡1：元数据时长比真实文件长 2s，播到真实片尾后再拖到 100%（= 时长），
    /// 按播放必须从头重播。
    ///
    /// 这个形态里两条基于 `duration` 的判据都不成立：mpv 到片尾后 `eof-reached`
    /// 一直是 `true`（seek 到时长不会让它翻转、不会再发属性通知），seek 后 `time-pos`
    /// 又回到**真实**片尾（离元数据时长还差 2s）。所以 worker 不能在 seek 时清掉
    /// 共享的 `eof` / `eof_position`：第三条兜底靠“位置仍在记下的片尾附近”继续生效。
    #[test]
    fn seeking_to_the_metadata_duration_after_the_real_end_replays_from_the_start() {
        let (_dir, _local, mut player, _runtime, posted) = resume_fixture(true);
        let post = post_to(&posted);

        player.begin("item-1", None, None, &post);
        wait_for_open(&posted).expect("首次起播请求");
        player.target = player.pending.take();
        let first_seq = player.session_seq;
        player.session.handle(EngineEvent::FirstFrame);
        let duration = player.session.duration().expect("用例前提：时长已知");
        // 播到真实 EOF（元数据说还差 2 秒）并暂停：引擎报 EOF，记下片尾位置。
        let real_end = duration - Duration::from_secs(2);
        assert!(player.session.seek(real_end));
        assert!(player.session.pause());
        player
            .host
            .borrow_mut()
            .set_engine_eof_for_test(true, Some(real_end));

        // 拖到 100%：会话把位置 clamp 到时长，mpv 侧 `time-pos` 回到真实片尾。
        player.seek(duration);
        player
            .session
            .handle(EngineEvent::PositionChanged(real_end));
        assert_eq!(player.session.state(), SessionState::Paused);
        assert!(
            player.session.position() + END_OF_MEDIA_TOLERANCE < duration,
            "用例前提：位置停在真实片尾，离元数据时长还差 2s，容差命中不了"
        );

        player.set_playing(true);

        let replay = wait_for_open(&posted)
            .expect("引擎仍报 EOF 且位置就在记下的片尾上，按播放必须从头重播");
        assert_eq!(replay.resume_at, Duration::ZERO, "必须从 0 开始");
        assert!(
            player.session_seq > first_seq,
            "重播是新会话（代号递增，{} 应大于 {first_seq}）",
            player.session_seq
        );
    }

    /// 体检 R8-B3：播完后拖进度条 → 会话落到目标位置、回到 `Playing`，
    /// 引擎收到 `seek` + `play`，并按规则上报 `Seek`。
    #[test]
    fn seeking_after_end_resumes_playing_and_reports_seek() {
        let (_dir, local, mut player, runtime, _posted) = resume_fixture(true);
        let recorder = Arc::new(RecordingSink::default());
        player.progress = sink::Progress::for_test(
            &local,
            runtime.handle(),
            Arc::clone(&recorder) as Arc<dyn ProgressSink>,
        );
        let post: Post = Arc::new(|_| {});
        player.begin("item-1", None, None, &post);
        assume_session_id(&mut player);
        player.target = player.pending.take();
        player.session.handle(EngineEvent::FirstFrame);
        player.session.handle(EngineEvent::Ended);
        assert_eq!(player.session.state(), SessionState::Ended);

        player.seek(Duration::from_secs(2741));

        assert_eq!(
            player.session.position(),
            Duration::from_secs(2741),
            "拖到哪就落在哪"
        );
        assert_eq!(
            player.session.state(),
            SessionState::Playing,
            "片尾拖动 = 从新位置继续看（与 Netflix 一致）"
        );
        let trace = Arc::clone(&player.host.borrow().trace);
        assert!(
            traced_text(&trace).iter().any(|entry| entry == "seek:2741"),
            "引擎必须收到 seek：{:?}",
            traced_text(&trace)
        );
        assert!(
            traced_text(&trace).iter().any(|entry| entry == "play"),
            "EOF 上还要补一次 play（否则画面停在最后一帧）：{:?}",
            traced_text(&trace)
        );
        assert!(
            wait_until(|| recorder
                .reports()
                .contains(&("item-1".to_owned(), Duration::from_secs(2741)))),
            "seek 必须上报（否则服务端续播点停在片尾）: {:?}",
            recorder.reports()
        );
    }

    /// 等 worker 线程把命令处理完（最多 10 秒：只在失败时等满，成功路径几十毫秒内返回）。
    ///
    /// 换片路径不再阻塞等补发，界面线程只管把 `Exit` 排进 channel；上报与 `stop`
    /// 是 worker 异步做的，测试只能轮询。
    /// 用例不断言会话标识时给一个占位：`switch_fixture` 没有令牌，起播前刷新必然
    /// 失败，player 会等后台补取的那次 `PlaybackInfo`（`Player::awaiting_session_id`），
    /// 这期间实时进度一条都不报。这些用例验的是上报节奏 / 顺序，不是标识的来源，
    /// 所以直接当“标识已经知道”处理（生产路径里标识只来自 `PlaybackInfo`）。
    fn assume_session_id(player: &mut Player) {
        player.play_session_id = Some("sess-test".to_owned());
        player.awaiting_session_id = false;
        player.id_refresh = None;
    }

    fn wait_until(mut done: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        done()
    }

    /// 换片不能在界面线程上等补发（回归：旧实现先 `flush()`——`block_on` + 1500ms
    /// 上限——再 `pause`，等的那段时间旧片的声音与画面一直在继续）。
    ///
    /// 断言：换片一次阻塞式 `flush()` 都不调；引擎在**上报之前**就停了；旧会话的
    /// `Exit` / `stop` 仍然照常交给 worker（不阻塞不等于不上报）。
    #[test]
    fn switching_items_stops_the_old_engine_before_reporting_progress() {
        let (_dir, local, mut player, runtime) = switch_fixture();
        let trace = player.host.borrow().trace.clone();
        player.progress = sink::Progress::for_test(
            &local,
            runtime.handle(),
            Arc::new(TracingSink {
                trace: Arc::clone(&trace),
            }) as Arc<dyn ProgressSink>,
        );

        let post: Post = Arc::new(|_| {});
        player.begin("a", None, None, &post);
        assume_session_id(&mut player);
        player.target = player.pending.take();
        player.session.handle(EngineEvent::FirstFrame);
        player.session.advance_position(Duration::from_secs(600));
        traced(&trace).clear();

        player.begin("b", None, None, &post);

        assert_eq!(
            player.progress.flush_count(),
            0,
            "换片路径不能调 `Progress::flush()`：那是界面线程上的 block_on"
        );
        assert!(
            wait_until(|| traced_text(&trace).iter().any(|entry| entry == "stop:600")),
            "Exit 仍必须交给 worker（否则服务端永远收不到 stop）：{:?}",
            traced_text(&trace)
        );
        let log = traced_text(&trace);
        let at = |needle: &str| log.iter().position(|entry| entry == needle);
        let pause = at("pause").expect("换片必须停掉旧引擎");
        let report = at("report:600").expect("旧会话的 Exit 进度必须上报");
        let stop = at("stop:600").expect("服务端要收到 stop");
        assert!(
            pause < report && pause < stop,
            "必须先停旧引擎、再上报进度（旧实现先 block_on 等补发）：{log:?}"
        );
    }

    /// 复审 💡5：换片时**旧引擎先停**，新引擎的 `OpenRequest` 才下去。
    ///
    /// 顺序错了就是两路声音（旧片还在放，新片已经开），或者旧引擎把新会话的
    /// 位置报上来。
    #[test]
    fn switching_items_stops_the_old_engine_before_opening_the_new_one() {
        let (_dir, _local, mut player, _runtime) = switch_fixture();
        let trace = player.host.borrow().trace.clone();
        let post: Post = Arc::new(|_| {});

        // A 已经打开并出画。
        player.begin("a", None, None, &post);
        let generation = player.generation;
        player.on_open_ready(
            generation,
            Ok(Box::new(OpenRequest::new("http://a.example/stream"))),
        );
        player.session.handle(EngineEvent::FirstFrame);
        traced(&trace).clear();

        // 换片：B 的直链还没回来，引擎必须已经被停掉。
        player.begin("b", None, None, &post);
        assert_eq!(
            traced_text(&trace).first().map(String::as_str),
            Some("pause"),
            "换片的第一件事是停旧引擎（不能先等上报补发）：{:?}",
            traced_text(&trace)
        );

        // B 的直链回来：新请求交给引擎，且仍然排在 pause 之后。
        let generation = player.generation;
        player.on_open_ready(
            generation,
            Ok(Box::new(OpenRequest::new("http://b.example/stream"))),
        );
        let log = traced_text(&trace);
        assert_eq!(
            log.last().map(String::as_str),
            Some("open:http://b.example/stream"),
            "新引擎收到的必须是 B 的 OpenRequest：{log:?}"
        );
        assert!(
            log.iter().position(|entry| entry == "pause")
                < log
                    .iter()
                    .position(|entry| entry == "open:http://b.example/stream"),
            "旧引擎先停，新引擎再 open：{log:?}"
        );
        let host = player.host.borrow();
        assert_eq!(
            host.pending_open.as_ref().map(|open| open.url.as_str()),
            Some("http://b.example/stream"),
            "排进引擎的必须是 B 的请求"
        );
        drop(host);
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

    fn test_server_info() -> nova_core::ServerInfo {
        nova_core::ServerInfo {
            id: nova_core::ServerId::new("srv-player-test"),
            kind: nova_core::ServerKind::Jellyfin,
            name: "播放测试".to_owned(),
            base_url: "http://127.0.0.1:1".to_owned(),
            version: None,
            user_id: None,
            auth: nova_core::AuthState::Unauthorized,
            metadata_language: nova_core::Language::undetermined(),
        }
    }

    #[test]
    fn explicit_source_wins_and_falls_back_to_first() {
        let sources = vec![source("a"), source("b")];
        assert_eq!(
            pick_source(&sources, Some("b")).map(|s| s.id.as_str().to_owned()),
            Some("b".to_owned())
        );
        assert_eq!(
            pick_source(&sources, Some("missing")).map(|s| s.id.as_str().to_owned()),
            Some("a".to_owned())
        );
        assert_eq!(
            pick_source(&sources, None).map(|s| s.id.as_str().to_owned()),
            Some("a".to_owned())
        );
        assert!(pick_source(&[], None).is_none());
    }

    /// 播放页的失败文案是**桌面界面**里的文字：不能把用户推回终端敲 `nova login`，
    /// 只能指向应用内的入口（Ctrl+N / 首页「连接服务器」），与 `status.rs` 的横幅一致。
    #[test]
    fn playback_failure_copy_never_sends_the_user_to_the_terminal() {
        assert!(
            !NO_SERVER_PLAYBACK.contains("nova login"),
            "{NO_SERVER_PLAYBACK}"
        );
        assert!(!NO_SERVER_PLAYBACK.contains("终端"), "{NO_SERVER_PLAYBACK}");
        assert!(
            NO_SERVER_PLAYBACK.contains("Ctrl+N"),
            "{NO_SERVER_PLAYBACK}"
        );
        assert!(
            NO_SERVER_PLAYBACK.contains("连接服务器"),
            "{NO_SERVER_PLAYBACK}"
        );
    }

    /// 5xx / 429 在播放页不能说「登录状态已失效」：登录没坏，是服务端暂时不行。
    /// 与 `ProviderError::is_transient()` 同口径（可重试）。
    #[test]
    fn server_side_errors_never_ask_the_user_to_log_in_again() {
        for status in [500u16, 502, 503, 526, 599, 429] {
            let text = player_error_text(&nova_provider::ProviderError::Http { status });
            assert!(
                text.contains("服务器不可达"),
                "{status} 应归为网络类：{text}"
            );
            assert!(!text.contains("登录"), "{status} 不能提示重新登录：{text}");
            assert!(text.contains("网络"), "{status} 文案要可行动：{text}");
        }
        // 401 仍是登录问题（与 provider 只把 401 当会话过期同口径）。
        let unauthorized = player_error_text(&nova_provider::ProviderError::Unauthorized);
        assert!(unauthorized.contains("重新登录"), "{unauthorized}");
        // 其他 4xx 保持“稍后重试”，也不说登录。
        let bad_request = player_error_text(&nova_provider::ProviderError::Http { status: 400 });
        assert!(!bad_request.contains("登录"), "{bad_request}");
    }

    /// 起播取直链时服务端 / 反代回 526（Cloudflare 的 SSL 握手失败，Jellyfin 挂在
    /// 反代后面时很常见）：播放页必须是网络类文案，且服务器的登录状态**仍是**
    /// `Authorized`——526 不是认证问题，标成“会话过期”会让用户白跑一趟重登。
    #[test]
    fn a_526_from_the_stream_keeps_the_session_authorized() {
        let (_dir, local, mut player, _runtime) = authorized_fixture();
        let provider = Arc::new(SessionProvider::new(&["sess-1"]).stream_status(526));
        player.provider = Some(Arc::clone(&provider) as Arc<dyn nova_provider::MediaProvider>);
        let posted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let post = post_to(&posted);

        player.begin("a", None, None, &post);
        let failure = match wait_for_open(&posted) {
            Ok(_) => panic!("526 不该拿到直链"),
            Err(failure) => failure,
        };
        assert!(
            matches!(
                failure,
                OpenFailure::Provider(nova_provider::ProviderError::Http { status: 526 })
            ),
            "错误码要原样保留给上层分类：{failure:?}"
        );
        player.on_open_ready(player.generation, Err(failure));

        let error = player.error.clone().expect("应停在错误卡");
        assert!(error.contains("服务器不可达"), "526 归网络类：{error}");
        assert!(!error.contains("登录"), "5xx 绝不提示重新登录：{error}");
        assert!(
            local.server().expect("服务器").info.auth.is_authorized(),
            "526 不是认证失败，登录状态必须一直是 Authorized"
        );
        assert!(
            !matches!(local.status(), crate::status::Status::Expired { .. }),
            "526 不能把连接状态改成过期：{:?}",
            local.status()
        );
    }

    #[test]
    fn drain_stream_returns_ready_events_only() {
        // 空流：立刻返回，不 await。
        let mut stream = futures::stream::iter(Vec::<EngineEvent>::new());
        assert!(drain_stream(&mut stream).is_empty());
    }

    /// 体检 R5-1：缓冲期（首帧之前）引擎发来的一切都属于**上一次**会话。
    ///
    /// 时序完全照真机：会话 A 真的播到 `OLD` → 退出 → 会话 B 以续播点 `Y` 打开 →
    /// 引擎在 `file-loaded` / 首帧之前发 A 的位置与 0 → 退出。断言：
    ///
    /// - `pump_events` 在本次 open 下发之前丢弃所有事件；
    /// - 下发之后、首帧之前的位置也不进会话（`Opening` 门）；
    /// - 界面显示的是本次 open 的续播点 `Y`（R5-2）；
    /// - `build_progress()`（`exit` / Tick / Pause / 切轨的唯一入口）返回 `None`：
    ///   一条进度都不发，服务端已有的续播点不可能被写成 `OLD` 或 0。
    #[test]
    fn buffering_session_never_reports_the_previous_sessions_position() {
        let (mut player, _dir) = silent_player();
        let total = Some(Duration::from_secs(7000));
        let old = Duration::from_secs(5286);
        let resume = Duration::from_millis(555_488);

        // 会话 A：真的出过画，位置推到 5286s。
        player.session.begin(Duration::ZERO, total);
        player.session.handle(EngineEvent::FirstFrame);
        player.session.handle(EngineEvent::PositionChanged(old));
        assert_eq!(
            player.session.reportable_position(),
            Some(old),
            "正常播放的会话应该可以提交"
        );

        // 退出播放页（真实路径：`exit()` 提交后 `session.reset()`）。
        player.exit(old);

        // 会话 B：续播点 555.488s，请求还没下发（取直链的网络往返中）——
        // 这段窗口里 mpv 里还是上一部片子，事件照发。
        player.session.begin(resume, total);
        player.request = None;
        player.target = Some(Target {
            item_id: ItemId::new("b"),
            source_id: nova_core::SourceId::new("src-b"),
            title: "新片 B".to_owned(),
            subtitle: None,
            duration: total,
            bitrate: None,
        });
        player
            .host
            .borrow_mut()
            .push_event(EngineEvent::PositionChanged(old));
        player
            .host
            .borrow_mut()
            .push_event(EngineEvent::PositionChanged(Duration::ZERO));
        player.pump_events();
        assert_eq!(
            player.session.position(),
            resume,
            "open 请求下发之前的事件必须整条丢掉（它们属于上一部）"
        );

        // 本次 open 的请求下发了（真实路径：`on_open_ready` → `enqueue_open`），
        // 但 mpv 还在加载新文件：旧的 `time-pos` 与 0 仍会从通道里冒出来。
        player.request = Some(OpenRequest::new("http://127.0.0.1:1/Videos/b/stream"));
        player
            .host
            .borrow_mut()
            .push_event(EngineEvent::PositionChanged(old));
        player
            .host
            .borrow_mut()
            .push_event(EngineEvent::PositionChanged(Duration::ZERO));
        player.pump_events();

        assert_eq!(
            player.live_view().position,
            resume,
            "缓冲期界面显示本次 open 的续播点（R5-2），不是上一部的 {old:?}"
        );
        assert_eq!(
            player.build_progress(),
            None,
            "缓冲期 Tick / 退出都不得提交位置"
        );
        assert_eq!(player.session.reportable_position(), None);

        // 真的出画之后，位置才可信，且必须是本次会话的值。
        player.session.handle(EngineEvent::FirstFrame);
        player
            .host
            .borrow_mut()
            .push_event(EngineEvent::PositionChanged(Duration::from_millis(556_500)));
        player.pump_events();
        let progress = player.build_progress().expect("出画后应该可以上报");
        assert_eq!(progress.position, Duration::from_millis(556_500));
        assert_ne!(progress.position, old);
        assert_ne!(progress.position, Duration::ZERO);
    }

    /// 字幕安全区的单位换算：界面给的是控制块到窗口底边的逻辑像素，mpv 要的是
    /// **画面**高度的百分比（letterbox 时要先减掉下黑边）。
    #[test]
    fn subtitle_lift_is_converted_from_pixels_to_picture_percentage() {
        let video_16_9 = Some((1920, 1080));
        let video_21_9 = Some((2560, 1080));
        // 1600×900 窗口、16:9 片源：无纵向黑边，266px / 900 = 29.6% → 30%。
        assert_eq!(subtitle_lift_percent(266, (1600.0, 900.0), video_16_9), 30);
        // 800×600、16:9：画面高 450px、下黑边 75px，抬 (266-75)/450 = 42.4% → 42%。
        assert_eq!(subtitle_lift_percent(266, (800.0, 600.0), video_16_9), 42);
        // 控制块变矮（安全区 250px）：抬 (250-75)/450 = 38.9% → 39%。
        assert_eq!(subtitle_lift_percent(250, (800.0, 600.0), video_16_9), 39);
        // 21:9 片源在 1600×900 里 letterbox：画面高 675、下黑边 112.5，
        // (266-112.5)/675 = 22.7% → 23%。
        assert_eq!(subtitle_lift_percent(266, (1600.0, 900.0), video_21_9), 23);
        // 拿不到画面尺寸时按无黑边（画面铺满窗口）。
        assert_eq!(subtitle_lift_percent(266, (800.0, 600.0), None), 44);
        // 控制层隐藏时界面给 0 → 不抬（mpv 回原位）。
        assert_eq!(subtitle_lift_percent(0, (1600.0, 900.0), video_16_9), 0);
        // 读不到窗口尺寸 / 坏值：不抬也比乱抬好。
        assert_eq!(subtitle_lift_percent(266, (0.0, 0.0), video_16_9), 0);
        assert_eq!(subtitle_lift_percent(266, (f64::NAN, 900.0), video_16_9), 0);
        assert_eq!(subtitle_lift_percent(-10, (1600.0, 900.0), video_16_9), 0);
        // 安全区完全落在下黑边里：无需抬起。
        assert_eq!(
            subtitle_lift_percent(75, (800.0, 600.0), Some((1920, 1080))),
            0
        );
        // 极端值夹到 90%（再高字幕就跑到画面中间了）。
        assert_eq!(
            subtitle_lift_percent(1_000_000, (1600.0, 900.0), video_16_9),
            90
        );
    }

    /// 控制层显隐 → 下发给引擎的字幕位置（百分比）：隐藏归零、可见抬起。
    ///
    /// 走真实的 `Player::set_subtitle_margin`（`nova-ui` 的 `player-subtitle-margin`
    /// 回调落到这里），并用测试后端上的窗口尺寸换算。
    #[test]
    fn control_visibility_toggles_the_engine_subtitle_lift() {
        let (mut player, _dir) = silent_player();
        player
            .app
            .ui()
            .window()
            .set_size(slint::PhysicalSize::new(1600, 900));

        // 控制层可见（`nova-ui` 推 266px 安全区），然后隐藏。
        player.set_subtitle_margin(266);
        player.set_subtitle_margin(0);
        // 重复的同一值不重复下发。
        player.set_subtitle_margin(0);

        assert_eq!(
            player.host.borrow().subtitle_margins,
            vec![30, 0],
            "可见 → 画面高度 30%（266/900），隐藏 → 0（回原位），重复值不重复下发"
        );
    }

    // 真实断流→产品自动重连→恢复后继续出帧（`#[ignore]`，需要 libmpv/EGL/ffmpeg）。
    // 无窗口 EGL 辅助（`nova-playback-mpv/tests/support/headless_gl.rs`）只用 libEGL
    // 的 surfaceless 平台，所以这两个真机模块只在 Linux 上编译；Windows / macOS 的
    // 引擎链路需要各自的 GL 上下文与原生 runner，不能靠这个辅助。
    #[cfg(target_os = "linux")]
    #[path = "reconnect_live.rs"]
    mod reconnect_live;

    // 服务端外挂字幕 → 私有临时文件 → 真实 mpv 选中（`#[ignore]`）。
    #[cfg(target_os = "linux")]
    #[path = "server_subtitle_live.rs"]
    mod server_subtitle_live;

    /// 服务端外挂字幕：成功 / 过期结果 / 失败回滚 / 用户取消，四种路径都要管住
    /// 临时文件的生命周期（不能泄漏，也不能把用户原本能看的字幕弄没）。
    fn write_test_subtitle(
        runtime: &tokio::runtime::Runtime,
        bytes: &[u8],
    ) -> server_subtitle::ServerSubtitleFile {
        runtime
            .block_on(server_subtitle::write_download(
                nova_provider::SubtitleDownload {
                    bytes: bytes.to_vec(),
                    extension: "srt".to_owned(),
                },
            ))
            .expect("写测试字幕")
    }

    fn external_stream(index: u32) -> nova_core::MediaStream {
        let mut stream =
            nova_core::MediaStream::subtitle(index, "subrip", nova_core::Language::new("zh-Hans"));
        stream.is_external = true;
        stream.url = Some(format!("/Videos/1/Subtitles/{index}/Stream.srt"));
        stream.subtitle = Some(nova_core::SubtitleDetails {
            format: Some("subrip".to_owned()),
            hearing_impaired: false,
        });
        stream
    }

    fn pending_server_subtitle(
        seq: u64,
        stream_index: u32,
        previous: SubtitleSelection,
        previous_server: Option<u32>,
    ) -> ServerSubtitleFetch {
        ServerSubtitleFetch {
            seq,
            stream_index,
            previous,
            previous_server,
            handle: None,
        }
    }

    #[test]
    fn server_subtitle_success_selects_external_file_and_reset_removes_it() {
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let (mut player, _dir) = silent_player();
        let file = write_test_subtitle(
            &runtime,
            "1\n00:00:00,000 --> 00:00:01,000\n你好\n".as_bytes(),
        );
        let path = file.path().to_path_buf();
        player.server_subtitles = vec![external_stream(4)];
        player.server_subtitle_seq = 7;
        player.server_subtitle_fetch =
            Some(pending_server_subtitle(7, 4, SubtitleSelection::Off, None));

        player.on_server_subtitle_ready(player.generation, 7, 4, Ok(file));

        assert_eq!(player.selected_server_subtitle, Some(4));
        assert_eq!(
            player.selected_subtitle.external_path(),
            Some(path.to_string_lossy().as_ref())
        );
        assert!(path.is_file());
        assert!(player.server_subtitle_fetch.is_none());

        // 换片 / 退出播放页走同一条清理路径。
        player.reset_server_subtitles();
        assert!(!path.exists(), "退出会话必须删掉临时字幕");
        assert!(player.server_subtitles.is_empty());
        assert_eq!(player.selected_server_subtitle, None);
    }

    #[test]
    fn server_external_selection_hides_the_engine_carrier_track() {
        let (mut player, _dir) = silent_player();
        let mut carrier = external_stream(9);
        carrier.url = None;
        player.tracks = TrackSet::new(vec![external_stream(3), carrier]);
        player.server_subtitles = vec![external_stream(4)];
        player.selected_subtitle = SubtitleSelection::External {
            path: "/tmp/carrier.srt".to_owned(),
        };
        player.selected_server_subtitle = Some(4);

        let mut view = player.app.player_view();
        player.fill_view(&mut view);
        assert!(
            !view.subtitle_tracks.iter().any(|item| item.index == 9),
            "服务端轨选中时不能把引擎里的临时文件载体再列一条：{:?}",
            view.subtitle_tracks
        );
        let menu_id = view::server_subtitle_menu_id(4).expect("菜单编号");
        assert!(
            view.subtitle_tracks
                .iter()
                .any(|item| item.index == menu_id && item.selected),
            "服务端外挂行必须打勾：{:?}",
            view.subtitle_tracks
        );

        // 本地文件入口没有 `selected_server_subtitle`：引擎外挂轨照常显示并打勾。
        player.selected_server_subtitle = None;
        player.fill_view(&mut view);
        assert!(
            view.subtitle_tracks
                .iter()
                .any(|item| item.index == 9 && item.selected),
            "本地外挂按引擎 sid 打勾：{:?}",
            view.subtitle_tracks
        );
    }

    #[test]
    fn stale_server_subtitle_result_is_dropped_without_replacing_the_newer_request() {
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let (mut player, _dir) = silent_player();
        let stale = write_test_subtitle(&runtime, b"stale");
        let stale_path = stale.path().to_path_buf();
        player.server_subtitle_seq = 9;
        player.server_subtitle_fetch =
            Some(pending_server_subtitle(9, 4, SubtitleSelection::Off, None));

        // 旧请求（seq 8）晚到：不能覆盖仍在飞的 seq 9。
        player.on_server_subtitle_ready(player.generation, 8, 4, Ok(stale));

        assert!(!stale_path.exists(), "过期结果的文件必须立刻删掉");
        assert!(
            player.server_subtitle_fetch.is_some(),
            "新请求还在飞，不能被旧结果清掉"
        );
        assert_eq!(player.selected_server_subtitle, None);
        assert_eq!(player.selected_subtitle, SubtitleSelection::Off);

        player.reset_server_subtitles();
    }

    #[test]
    fn failed_server_subtitle_keeps_the_previous_external_file_and_selection() {
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let (mut player, _dir) = silent_player();
        let old = write_test_subtitle(&runtime, b"old");
        let old_path = old.path().to_path_buf();
        let old_selection = SubtitleSelection::External {
            path: old_path.to_string_lossy().into_owned(),
        };
        player.server_subtitles = vec![external_stream(4), external_stream(5)];
        player.selected_subtitle = old_selection.clone();
        player.selected_server_subtitle = Some(4);
        player.server_subtitle_file = Some(old);
        player.server_subtitle_seq = 3;
        player.server_subtitle_fetch = Some(pending_server_subtitle(
            3,
            5,
            old_selection.clone(),
            Some(4),
        ));

        player.on_server_subtitle_ready(
            player.generation,
            3,
            5,
            Err("服务端外挂字幕超过大小上限".to_owned()),
        );

        assert!(old_path.is_file(), "失败不能删掉原本能看的字幕文件");
        assert_eq!(player.selected_subtitle, old_selection);
        assert_eq!(player.selected_server_subtitle, Some(4));
        player.reset_server_subtitles();
        assert!(!old_path.exists());
    }

    #[test]
    fn selecting_embedded_or_off_cancels_and_removes_the_server_subtitle_file() {
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let (mut player, _dir) = silent_player();
        let old = write_test_subtitle(&runtime, b"old");
        let old_path = old.path().to_path_buf();
        player.selected_subtitle = SubtitleSelection::External {
            path: old_path.to_string_lossy().into_owned(),
        };
        player.selected_server_subtitle = Some(4);
        player.server_subtitle_file = Some(old);
        player.server_subtitle_seq = 11;
        player.server_subtitle_fetch =
            Some(pending_server_subtitle(11, 4, SubtitleSelection::Off, None));

        player.select_subtitle(None);

        assert_eq!(player.selected_subtitle, SubtitleSelection::Off);
        assert_eq!(player.selected_server_subtitle, None);
        assert!(player.server_subtitle_fetch.is_none());
        assert_eq!(player.server_subtitle_seq, 12, "取消要递增代号");
        assert!(!old_path.exists(), "关闭字幕后临时文件必须立刻删掉");
    }

    #[test]
    fn reset_aborts_the_pending_server_subtitle_fetch() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let completed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&completed);
        let handle = runtime.spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            flag.store(true, Ordering::SeqCst);
        });
        let (mut player, _dir) = silent_player();
        player.server_subtitle_fetch = Some(ServerSubtitleFetch {
            seq: 1,
            stream_index: 4,
            previous: SubtitleSelection::Off,
            previous_server: None,
            handle: Some(handle),
        });

        player.reset_server_subtitles();
        runtime.block_on(async {
            tokio::time::sleep(Duration::from_millis(300)).await;
        });
        assert!(
            !completed.load(Ordering::SeqCst),
            "清理会话必须 abort 在飞取回任务"
        );
    }

    /// 一个不上报进度的播放器（没有 provider），配一个空数据库。
    fn silent_player() -> (Player, tempfile::TempDir) {
        init_test_backend();
        let dir = tempfile::tempdir().expect("临时目录");
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let local = Arc::new(Local::open_with(&env, None).expect("打开本地状态"));
        let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let host = Rc::new(RefCell::new(Host::new(true)));
        let player = Player::new(app, local, runtime.handle().clone(), host);
        (player, dir)
    }
}
