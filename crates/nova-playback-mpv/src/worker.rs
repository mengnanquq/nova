// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! mpv worker 线程：唯一调用 `mpv_wait_event` 的地方。
//!
//! 职责：
//!
//! - 串行执行控制面命令（open / play / pause / seek / 选轨 …）；
//! - 把 mpv 事件翻译成 [`EngineEvent`] 并投递到事件流；
//! - 观察 `time-pos` / `pause` / `core-idle` / `cache-buffering-state` / `track-list` /
//!   `eof-reached`，据此产生位置、缓冲、轨道、结束事件；
//! - **断言硬解**（ADR-0001 坑 1）：`hwdec-current` 与请求值不一致就 `tracing::warn!`
//!   并把实际值写进诊断，绝不静默降级；
//! - 定时采样 `frame-drop-count` → `DroppedFrames`。
//!
//! 渲染不在这里：`mpv_render_context_*` 必须在持有 GL 上下文的线程上调用
//! （见 [`crate::engine::MpvEngine::render`]）。这里只用 `mpv_handle`。

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nova_playback::{EngineDiagnostics, EngineEvent, PlaybackError, redact_secrets};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, warn};

use crate::events::{BufferSignals, ObservedProperty, event_for, is_buffering};
use crate::ffi::{EndFileReason, Handle, MpvEvent, PropValue, RawTrack, TrackKind, raw};

/// 属性观察的 id（会作为事件的 `reply_userdata` 回来）。
const OBS_TIME_POS: u64 = 1;
const OBS_PAUSE: u64 = 2;
const OBS_CORE_IDLE: u64 = 3;
const OBS_CACHE: u64 = 4;
const OBS_TRACK_LIST: u64 = 5;
const OBS_EOF: u64 = 6;

/// `mpv_wait_event` 的超时：既能让事件及时到达，又能在没事件时轮询命令通道。
const EVENT_WAIT_SECS: f64 = 0.02;
/// 轮询属性（丢帧、视频尺寸、hwdec）的周期。
const POLL_INTERVAL: Duration = Duration::from_millis(250);
/// 日志尾部保留多少行（用来判 4xx / 解码失败）。
const LOG_TAIL_LIMIT: usize = 60;
/// mpv 原文日志（`error` / `warn`）的限流窗口长度。
///
/// 10 秒：够长到能盖住一次解码失败 / 一次网络抖动的爆发（TrueHD 那种每几十毫秒
/// 一条可能要持续好几秒），又短到用户真的在排查时不会等太久就看到下一条。
const MPV_LOG_WINDOW: Duration = Duration::from_secs(10);
/// 网络流**在等数据**却连续这么久没有新字节 / 位置不动，就判死。
///
/// `--network-timeout` 在 mpv 0.42 的默认 libcurl 后端上**不生效**：`stream_curl.c`
/// 只把 `--curl-connect-timeout` 交给 libcurl（`CURLOPT_CONNECTTIMEOUT_MS`），网络读
/// 没有超时（实测：服务端发完响应头后不回 body，`network-timeout=5` 等 2 分钟也不报错）。
/// 所以 Nova 在 worker 里自己判，到点报 [`PlaybackError::Network`]，让上层自动重连接手。
/// `network-timeout` 仍然下发，给没有 libcurl 的 mpv 构建（FFmpeg http）兜底。
///
/// **比界面的 [`nova_playback::STALL_TIMEOUT`]（15 秒）短 3 秒**（12 秒）：两者原来同为
/// 15 秒，先到的那条生效，界面的“卡死”错误卡会先闪一下再被自动重连接手。网络看门狗
/// 必须先触发，界面侧那条 15 秒的兜底才不会先弹出错误卡。
const NETWORK_STALL_LIMIT: Duration = Duration::from_secs(crate::options::NETWORK_TIMEOUT_SECS);
/// 缓存"读满"的判据：`demuxer-cache-state/total-bytes` 到这个比例的
/// `demuxer-max-bytes`（mpv 0.42 默认 150 MiB）就算满。
///
/// 缓存满了以后 mpv **本来就不读流**（实测：快速本地 HTTP，5 MB / 15 MB 素材播 30–60 秒，
/// `stream-pos` 一直不动、`cache-speed` 是 0），这不是网络故障。
const CACHE_FULL_RATIO: f64 = 0.95;

/// 同一个 prefix 在一个窗口内最多写几条原文（`error` / `warn` 共用这个额度）。
///
/// 5 条：一次真错误基本一条就够看；留几条给“错得不一样”的相邻日志，超出的一律
/// 降级为 `debug`（原文不丢）并补一条汇总。不同 prefix 各算各的，字幕 / 网络 / 解码
/// 同时出声时不会互相挤掉。
const MPV_LOG_BURST: u32 = 5;

/// 引擎 → worker 的控制面命令。
#[derive(Debug)]
pub(crate) enum Command {
    Open {
        url: String,
        headers: Vec<(String, String)>,
        start: Duration,
        audio: Option<u32>,
        subtitle: SubtitleChoice,
    },
    Play,
    Pause,
    Seek(Duration),
    SetVolume(f32),
    SetMuted(bool),
    SelectAudio(u32),
    SelectSubtitle(SubtitleChoice),
    /// 字幕延迟（秒，**可负**：正数表示字幕更晚出现）。
    SetSubtitleDelay(f64),
    /// 字幕上抬量（屏幕高度的百分比，0 = 原位）：控制层可见时把字幕抬到它上方。
    ///
    /// 百分比而不是像素：mpv 能用得上的那个属性（`sub-pos`）就是百分比，
    /// 而像素值需要屏幕高度才能换算——那个信息在界面侧，不在引擎里。
    SetSubtitleMargin(i64),
    SetRate(f32),
    Quit,
}

/// 归一化后的字幕选择（外挂字幕在这一步已经落盘成路径）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SubtitleChoice {
    Off,
    Track(u32),
    External(PathBuf),
}

/// 引擎与 worker、渲染线程共享的状态（只有它需要加锁）。
#[derive(Debug)]
pub(crate) struct SharedState {
    /// 当前诊断快照。
    pub diagnostics: EngineDiagnostics,
    /// 请求的硬解模式（原始字符串，用于比对 `hwdec-current`）。
    pub requested_hwdec: String,
    pub paused: bool,
    pub core_idle: bool,
    pub cache_percent: Option<f64>,
    pub eof: bool,
    /// `eof-reached` 翻成 `true` 那一刻的 `time-pos`。
    ///
    /// 界面（`Player::engine_at_eof`）用它过滤**陈旧**的 EOF：用户把进度拖回中段后，
    /// mpv 的 `eof-reached=false` 可能要好几秒才到（网络流），这期间只看 `eof-reached`
    /// 会把“已经拖走”误判成“停在片尾”。
    pub eof_position: Option<Duration>,
    pub has_video: bool,
    pub video_size: Option<(u32, u32)>,
    /// `audio-codec`（如 `aac (LC)`）。
    pub audio_codec: Option<String>,
    pub dropped_frames: u64,
    /// `decoder-frame-drop-count`：解码器侧丢帧（与 `frame-drop-count` 分开统计）。
    pub decoder_dropped_frames: u64,
    /// `demuxer-cache-duration`（秒）：已缓冲的时长，`None` = 读不到。
    pub cache_duration: Option<f64>,
    /// `cache-speed`（字节/秒）。
    pub cache_speed_bps: Option<u64>,
    /// 本次打开（= 本次会话）见过的最大 `cache-speed`。
    ///
    /// `cache-speed` 是 1 秒窗口的瞬时值：起播第一秒读到的是几百 KB，之后才爬到线路
    /// 真实吞吐；只看单次采样会把“线路够快”判成“吞吐不够”（复审 🟡3）。峰值只在
    /// 换片时清零，`metrics.net.throughput_ok` 与 `capture` 都用它判定。
    pub peak_cache_speed_bps: Option<u64>,
    /// `demuxer-cache-state/fw-bytes`。
    pub fw_bytes: Option<u64>,
    /// `demuxer-cache-state/total-bytes`。
    pub total_bytes: Option<u64>,
    /// `demuxer-cache-state/raw-input-rate`（字节/秒）。
    pub raw_input_rate_bps: Option<u64>,
    /// `stream-pos`：已经读到的源字节位置。
    pub stream_pos: Option<u64>,
    /// `file-size`：源总字节数。
    pub file_size: Option<u64>,
    /// 缓存已读满：mpv 手上已经没有要读的字节了（`demuxer-cache-state/eof`，或
    /// 缓存达到 `demuxer-max-bytes` 的 [`CACHE_FULL_RATIO`]）。
    ///
    /// 网络看门狗用它排除“缓存满了、mpv 本来就不读流”：这时的 `stream-pos` 不动
    /// 是正常状态，不是网络故障。
    pub cache_full: bool,
    /// `paused-for-cache`：mpv 为了等缓冲主动暂停。
    pub paused_for_cache: bool,
    pub buffering: bool,
    /// 最近一次 `render()` 的时间（watchdog 用）。
    pub last_render: Instant,
    /// 首帧时间（真的把一帧渲染进我们的纹理的时刻）。
    pub first_frame_at: Option<Instant>,
    /// 本次打开的时刻（首帧耗时的基线）。
    pub opened_at: Instant,
    /// 起播阶段的事件顺序（实测记录，供报告与诊断用）。
    pub trace: Vec<(&'static str, Duration)>,
    /// 硬解降级是否已经警告过（只警告一次，避免刷屏）。
    pub hwdec_warned: bool,
    /// GL 实现名（`glGetString(GL_RENDERER)`），由 `attach_gl` 填入。
    pub renderer: String,
}

impl SharedState {
    pub(crate) fn new(requested_hwdec: String) -> Self {
        let now = Instant::now();
        Self {
            diagnostics: EngineDiagnostics {
                requested_hwdec: Some(requested_hwdec.clone()),
                ..EngineDiagnostics::default()
            },
            requested_hwdec,
            paused: false,
            core_idle: true,
            cache_percent: None,
            eof: false,
            eof_position: None,
            has_video: false,
            video_size: None,
            audio_codec: None,
            dropped_frames: 0,
            decoder_dropped_frames: 0,
            cache_duration: None,
            cache_speed_bps: None,
            peak_cache_speed_bps: None,
            fw_bytes: None,
            total_bytes: None,
            raw_input_rate_bps: None,
            stream_pos: None,
            file_size: None,
            cache_full: false,
            paused_for_cache: false,
            buffering: false,
            last_render: now,
            first_frame_at: None,
            opened_at: now,
            trace: Vec::new(),
            hwdec_warned: false,
            renderer: String::new(),
        }
    }

    /// 把一条属性观察落进共享状态（缓冲判定与 watchdog 都读它）。
    ///
    /// `eof-reached` **不在这里**：它要先过 [`EndedGuard`] 的过滤，通过之后才写
    /// （见 [`apply_eof_observation`]）。
    pub(crate) fn apply_observed(&mut self, observed: &ObservedProperty) {
        match observed {
            ObservedProperty::Pause(paused) => self.paused = *paused,
            ObservedProperty::CoreIdle(idle) => self.core_idle = *idle,
            ObservedProperty::Cache(percent) => self.cache_percent = *percent,
            _ => {}
        }
    }

    /// `eof-reached` 观察：翻成 `true` 时记下当时的 `time-pos` 作为 [`Self::eof_position`]。
    pub(crate) fn observe_eof(&mut self, reached: bool, time_pos: Option<f64>) {
        self.eof = reached;
        self.eof_position = if reached {
            time_pos.and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        } else {
            None
        };
    }

    /// 记一笔起播阶段的时序（相对于本次打开）。
    pub(crate) fn trace(&mut self, label: &'static str) {
        let at = self.opened_at.elapsed();
        self.trace.push((label, at));
    }

    /// 重新开始一次打开（清掉上一次的时序与缓冲状态）。
    pub(crate) fn begin_open(&mut self) {
        self.paused = false;
        self.core_idle = true;
        self.cache_percent = None;
        self.eof = false;
        self.eof_position = None;
        self.has_video = false;
        self.video_size = None;
        self.audio_codec = None;
        self.dropped_frames = 0;
        self.decoder_dropped_frames = 0;
        self.cache_duration = None;
        // 网络 / 缓存指标跨片绝不清零之外的处理：换片时旧读数必须清掉，否则新片刚开
        // 始起播、`metrics` 报的还是上一部的速度与已读字节。
        self.cache_speed_bps = None;
        self.peak_cache_speed_bps = None;
        self.fw_bytes = None;
        self.total_bytes = None;
        self.raw_input_rate_bps = None;
        self.stream_pos = None;
        self.file_size = None;
        self.cache_full = false;
        self.paused_for_cache = false;
        self.buffering = false;
        self.first_frame_at = None;
        self.opened_at = Instant::now();
        self.last_render = self.opened_at;
        self.trace.clear();
        self.hwdec_warned = false;
    }
}

/// 把一次采样并进“本次打开的最大值”（`None` 不覆盖旧值）。
///
/// `cache-speed` 是 1 秒窗口的瞬时值：起播第一秒可能只有几百 KB/s，第二秒才爬到线路
/// 真实吞吐。峰值只升不降，读到 `None`（mpv 暂时读不到）时保留上一个峰值。
pub(crate) fn update_peak(peak: &mut Option<u64>, sample: Option<u64>) {
    if let Some(sample) = sample {
        *peak = Some(peak.map_or(sample, |previous: u64| previous.max(sample)));
    }
}

/// 一次打开的网络看门狗窗口（`open` → `end-file`）。
///
/// 同一窗口只报一条 `Network`：报过之后必须把窗口关掉（`active = false`），否则
/// ① 看门狗会在同一段静默里继续判；② `Session::tick` 的 15 秒卡死兜底与看门狗的结论
/// 会叠在一起（错误卡闪一下、或同一次故障加两次重连）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct NetworkWatch {
    /// `open` 之后、`end-file` 之前。
    active: bool,
    /// 本窗口已经报过 `Network`。
    reported: bool,
}

impl NetworkWatch {
    /// 新的一次打开：开窗、清“已报过”。
    fn begin(&mut self) {
        self.active = true;
        self.reported = false;
    }

    /// `end-file`：这次打开结束，窗口关掉。
    fn end(&mut self) {
        self.active = false;
    }

    /// 现在要不要判（还没报过、且在窗口内）。
    fn should_check(&self) -> bool {
        self.active && !self.reported
    }

    /// 本窗口是否已经报过（用来吞掉 mpv 随后那条重复的 `end-file` 错误）。
    fn reported(&self) -> bool {
        self.reported
    }

    /// 报过了：关窗，避免同一段静默重复上报、也避免后面的兜底再盖一条结论。
    fn report(&mut self) {
        self.reported = true;
        self.active = false;
    }
}

/// 一次打开内的 `stream-pos` 进展（首帧前会话活性的证据来源）。
///
/// 基线**在本次打开真正交给引擎时建立**（`open()` 先失效、`start-file` 后重新取第一
/// 个读数），所以上一部片子的读数、缓存里的陈旧值、`None`、同值与回退都不会变成
/// 本会话的字节进展。只有严格上涨才发出 [`EngineEvent::BytesRead`]；最后那个读数只
/// 作为基线，不伪造“已经涨了”。`seek` 会回退字节位置，同样不发。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct StreamProgress {
    /// 已经收到本次打开的 `start-file`（之前读到的 `stream-pos` 可能还是上一部片子的）。
    active: bool,
    /// 本窗口已见的最大字节位置。
    last: Option<u64>,
}

impl StreamProgress {
    /// 本次打开：先失效，等 `start-file` 再重新建立基线。
    fn reset(&mut self) {
        self.active = false;
        self.last = None;
    }

    /// `start-file`：开始采样这一次交给引擎的文件。
    fn begin(&mut self) {
        self.active = true;
        self.last = None;
    }

    /// seek：同一次打开里字节位置会回退 / 重新计，旧基线不能再拿来比。保留
    /// `active`（仍然是同一个文件），只把下一个读数重新当基线，不拿 seek 本身续命。
    fn rebase(&mut self) {
        self.last = None;
    }

    /// 喂一个采样；只有在同一窗口里严格上涨时返回新位置。
    fn observe(&mut self, sample: Option<u64>) -> Option<u64> {
        if !self.active {
            return None;
        }
        let bytes = sample?;
        match self.last {
            Some(previous) if bytes <= previous => None,
            Some(_) => {
                self.last = Some(bytes);
                Some(bytes)
            }
            None => {
                self.last = Some(bytes);
                None
            }
        }
    }
}

/// 网络看门狗的计时输入（纯数据，可直接单测）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StallSignals {
    /// 本次文件已经 `file-loaded`。
    pub loaded: bool,
    /// 本次打开已经真的出过一帧画面。
    pub has_first_frame: bool,
    /// mpv 为了等缓冲主动暂停（`paused-for-cache`）。
    pub paused_for_cache: bool,
    /// 缓存已经读满：mpv 手上没有还要读的字节。
    pub cache_full: bool,
    /// 用户暂停。
    pub paused: bool,
    /// 已经播到片尾。
    pub eof: bool,
}

impl StallSignals {
    /// 现在是否真的在**等数据**（只有这时才给网络看门狗计时）。
    ///
    /// 实测（mpv 0.42，本地 HTTP 服务，`docs/ui-architecture.md`「网络超时与看门狗」）：
    ///
    /// - 播放中途断流：缓存吃完后 `paused-for-cache=true`、`cache-buffering-state=0`；
    /// - 起播阶段断流（响应头发完就挂住）：`paused-for-cache=false`、
    ///   `cache-buffering-state=100`、`core-idle=true` —— 只看 `paused-for-cache` 会**漏**，
    ///   所以起播期（`!loaded` / 还没出首帧）一律算在等数据；
    /// - 正常播放（含整片已缓存）：`paused-for-cache=false`、`cache-buffering-state=100`，
    ///   mpv 不读流是正常的，不计时；
    /// - 缓存已满或用户暂停 / 播完：不计时，缓存满时 `stream-pos` 不动是正常状态。
    pub(crate) fn waiting_for_data(self) -> bool {
        if self.paused || self.eof || self.cache_full {
            return false;
        }
        self.paused_for_cache || !self.loaded || !self.has_first_frame
    }
}

/// 判据：在等数据、且已经连续 [`NETWORK_STALL_LIMIT`] 没有新字节。
pub(crate) fn network_stall_due(signals: StallSignals, stalled_for: Duration) -> bool {
    signals.waiting_for_data() && stalled_for >= NETWORK_STALL_LIMIT
}

/// 缓存是否已经读满（mpv 手上没有还要读的字节）。
///
/// `demuxer_eof` 是 `demuxer-cache-state/eof`（整个源已经读到末尾）；
/// 另一条路是 `total-bytes` 达到 `demuxer-max-bytes` 的 [`CACHE_FULL_RATIO`]。
/// 两个都读不到时返回 `false`：宁可保守地多计时，也不能把真挂死当成“缓存满了”放过。
pub(crate) fn cache_is_full(
    demuxer_eof: bool,
    total_bytes: Option<u64>,
    limit_bytes: Option<f64>,
) -> bool {
    if demuxer_eof {
        return true;
    }
    match (total_bytes, limit_bytes) {
        (Some(total), Some(limit)) if limit.is_finite() && limit > 0.0 => {
            total as f64 >= limit * CACHE_FULL_RATIO
        }
        _ => false,
    }
}

fn lock_shared_state(shared: &Mutex<SharedState>) -> std::sync::MutexGuard<'_, SharedState> {
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 一条 `eof-reached` 观察的落地：先过 [`EndedGuard`]，**通过之后**才写共享状态。
///
/// 顺序不能反（复审 💡5）：写在前面的过期观察即使被守卫吞掉，也已经把 `shared.eof`
/// 写回 `true` 了；这时 `time-pos` 未知 → `eof_position` 是 `None`，界面
/// （`Player::engine_at_eof`）在 `None` 上只能按“位置 ≥ 时长 90%”粗判
///（Worker::handle_eof 会先补读一次实时位置，补读不到才会落到这条），刚被拖走的
/// 位置又会被当成片尾（按播放从 0 重播、吞掉 seek）。
///
/// `loaded = false`（本次文件还没 `file-loaded`）时整条丢弃：换片时旧文件迟到的
/// `eof-reached=true` 观察会把 `eof` 写回 `true`，新会话刚起播就被判成片尾。
///
/// 返回 `true` = 这次片尾要报 `Ended`。
fn apply_eof_observation(
    shared: &Mutex<SharedState>,
    ended: &mut EndedGuard,
    loaded: bool,
    reached: bool,
    time_pos: Option<f64>,
) -> bool {
    if !loaded {
        return false;
    }
    // `eof-reached=false` 一律落地（守卫只负责清自己的标记）：它只会把状态往
    // “没到片尾”方向修，没有害处。
    if !reached {
        ended.on_eof_observed(false);
        lock_shared_state(shared).observe_eof(false, time_pos);
        return false;
    }
    if !ended.on_eof_observed(true) {
        return false;
    }
    lock_shared_state(shared).observe_eof(true, time_pos);
    true
}

/// 一条 `eof-reached` 观察要用哪个位置（秒）。
///
/// `last_time_pos` 是上一拍观察到的 `time-pos`，但换片 / 刚 `file-loaded` 时它是
/// `None`。那时候若直接拿 `None` 去记账，`SharedState::eof_position` 就永久是
/// `None`，宿主 (`Player::engine_at_eof`) 只能退回“位置 ≥ 时长的 90%”这种粗判。
/// 所以缺了就读一次实时位置：只要读得到，精确的位置守卫就还在。
fn eof_observation_position(
    last_time_pos: Option<f64>,
    read_time_pos: impl FnOnce() -> Option<f64>,
) -> Option<f64> {
    last_time_pos.or_else(read_time_pos)
}

/// 轮询的片尾容差（秒）：一帧 @25fps，与宿主 `END_OF_MEDIA_TOLERANCE` 同一个量级。
///
/// 只用在这一拍的**位置守卫**上：轮询读到的 `time-pos` 与 `duration` 是两次独立读取，
/// 真实读数会差几毫秒（真机 R9-C5：`position_ms=6002078` vs 时长 6002079），留一帧
/// 就够；放宽到几百毫秒会把“片尾前 200ms 暂停”误判成播完。
const POLLED_EOF_TOLERANCE: f64 = 0.04;

/// 轮询兜底：`false` 直接落地；`true` 只在**位置守卫**成立时才落地。
///
/// `false` 只会把状态往“没到片尾”方向修：读到它就清掉 `stale_eof` / `reported`
/// （同 [`apply_eof_observation`] 的 `false` 路径）。属性通知丢失时（mpv 漏发那条
/// `eof-reached=false`），`stale_eof` 才不会一辈子为真、把之后真的片尾当成旧观察吞掉。
///
/// `true` 是 `keep-open` 下**唯一还能补报 `Ended`** 的路径：片尾没有 `end-file` 事件，
/// mpv 万一漏发 `eof-reached=true` 的属性通知，只有轮询看得见。但轮询读到的是“此刻”
/// 的实时值，不能配上一拍的 `last_time_pos`，所以这一拍把 `time-pos` 与 `duration`
/// **一起实时读**，只在 `time_pos + 一帧 >= duration` 时才接受：
///
/// - 拖到 100% 时写进 `eof_position` 的是这一拍的位置，不是 seek 之前的旧位置；
/// - 拖回中段后 mpv 的 `eof-reached=true` 可能还要几秒才翻成 `false`，这时位置离
///   `duration` 很远，守卫不成立，不会误报 `Ended`；
/// - 读不到 `time-pos` / `duration`（含 `duration` 未知或 0）时什么都不做：不能拿未知
///   读数当“片尾”，也不能拿它当 `false` 去清标记。
///
/// 返回 `true` = 这次片尾要报 `Ended`。
fn apply_polled_eof(
    shared: &Mutex<SharedState>,
    ended: &mut EndedGuard,
    loaded: bool,
    read: Option<bool>,
    time_pos: Option<f64>,
    duration: Option<f64>,
) -> bool {
    match read {
        // `None`（读不到）什么都不做：不能拿未知读数当 `false` 去清标记。
        Some(false) => {
            apply_eof_observation(shared, ended, loaded, false, None);
            false
        }
        Some(true) if polled_position_is_at_the_end(time_pos, duration) => {
            apply_eof_observation(shared, ended, loaded, true, time_pos)
        }
        _ => false,
    }
}

/// 位置守卫的采样：只有 `eof-reached` 已经是 `Some(true)` 时才去读 `time-pos` /
/// `duration`。
///
/// 这两个值是给轮询兜底的**位置守卫**用的，只在“已经读到片尾”的那一拍才有意义。
/// 轮询是 250ms 一拍，不为别的目的一直每拍多读两个字符串属性（`get_string` 会分配 +
/// `mpv_free`）没有意义：`false` / `None` 分支根本不会用到它们。
fn eof_guard_samples(
    eof_now: Option<bool>,
    read_time_pos: impl FnOnce() -> Option<f64>,
    read_duration: impl FnOnce() -> Option<f64>,
) -> (Option<f64>, Option<f64>) {
    if eof_now == Some(true) {
        (read_time_pos(), read_duration())
    } else {
        (None, None)
    }
}

/// 限流后能不能按原级别写出去。
#[derive(Debug, PartialEq, Eq)]
struct LogAdmission {
    /// 按原级别写出去；`false` = 降为 `debug`（原文仍然完整写出去）。
    emit: bool,
    /// 本窗口内第一次被抑制：调用方补一条“后续降级”的提示。
    first_suppressed: bool,
    /// 上一个窗口被抑制掉的条数（`>0` 时补一条汇总）。
    reported_suppressed: u32,
}

/// 一个 prefix 在一个窗口内的记账。
#[derive(Debug)]
struct LogWindow {
    since: Instant,
    emitted: u32,
    suppressed: u32,
}

/// mpv 原文日志的限流（只看会以 `error!` / `warn!` 出去的 `fatal` / `error` / `warn`）。
///
/// 同一个 prefix 每 [`MPV_LOG_WINDOW`]最多写 [`MPV_LOG_BURST`] 条原文，超出的降级为
/// `debug`；窗口滑动时把上一个窗口抑制掉的条数交回调用方（补一条“已抑制 n 条”）。
/// 纯状态机 + 显式传 `now`，单测不用真等 10 秒。
#[derive(Debug, Default)]
struct LogLimiter {
    windows: HashMap<String, LogWindow>,
}

impl LogLimiter {
    /// 这个 prefix 的这一条能不能按原级别写。
    fn admit(&mut self, prefix: &str, now: Instant) -> LogAdmission {
        let window = self.windows.entry(prefix.to_owned()).or_insert(LogWindow {
            since: now,
            emitted: 0,
            suppressed: 0,
        });
        let mut reported_suppressed = 0;
        if now.duration_since(window.since) >= MPV_LOG_WINDOW {
            reported_suppressed = window.suppressed;
            *window = LogWindow {
                since: now,
                emitted: 0,
                suppressed: 0,
            };
        }
        if window.emitted < MPV_LOG_BURST {
            window.emitted += 1;
            return LogAdmission {
                emit: true,
                first_suppressed: false,
                reported_suppressed,
            };
        }
        let first_suppressed = window.suppressed == 0;
        window.suppressed = window.suppressed.saturating_add(1);
        LogAdmission {
            emit: false,
            first_suppressed,
            reported_suppressed,
        }
    }
}

/// 轮询的片尾判据：这一拍读到的位置已经贴到这一拍读到的时长。
fn polled_position_is_at_the_end(time_pos: Option<f64>, duration: Option<f64>) -> bool {
    match (time_pos, duration) {
        (Some(position), Some(total))
            if position.is_finite() && total.is_finite() && total > 0.0 =>
        {
            position + POLLED_EOF_TOLERANCE >= total
        }
        _ => false,
    }
}

/// `FileLoaded` 里的 eof 处理（顺序就是修复点，所以抽成纯函数，方便单测）。
///
/// `time_pos` 是**刚播种**的位置（`FileLoaded` 之前 `last_time_pos` 是空的）。
/// 返回 `true` = 这次片尾要报 `Ended`。
///
/// 硬性顺序：先用播种好的位置落地这一次 `eof-reached`，再让轮询兜底看同一个读数。
/// 反过来（先轮询）时，极短文件会以 `time_pos = None` 报出 `Ended` 并置位 `reported`，
/// `eof_position` 永久是 `None`，精确的位置守卫永久失效（只剩 `Player::engine_at_eof`
/// 里“位置 ≥ 时长 90%”的粗判）。
///
/// `duration` 是这一刻实时读到的时长，只给轮询的位置守卫用。
fn handle_file_loaded_eof(
    shared: &Mutex<SharedState>,
    ended: &mut EndedGuard,
    loaded: bool,
    time_pos: Option<f64>,
    read: Option<bool>,
    duration: Option<f64>,
) -> bool {
    let report =
        read.is_some_and(|reached| apply_eof_observation(shared, ended, loaded, reached, time_pos));
    apply_polled_eof(shared, ended, loaded, read, time_pos, duration);
    report
}

/// `Command::Seek` 的记账（可单测）：清「已报过片尾」并吞掉队列里的旧观察。
///
/// **不碰** `eof` / `eof_position`：若在这里把两者一起
/// 清掉，“拖到 100%”就会彻底失效：mpv 在片尾之后 `eof-reached` 一直是 `true`，seek 到
/// 时长不改变它、也就不会再发属性通知；元数据时长偏长时 `time-pos` 又会回到**真实**
/// 片尾（小于时长），两条基于 `duration` 的判据就都不成立，按播放没有任何反应。
/// 留着上一拍记下的 `eof_position`，位置守卫才分得清两种拖动：
///
/// - 拖回中段：`position + 40ms >= eof_position` 不成立 → 不算片尾 → 继续播；
/// - 拖到 100%：`position` 约等于 `eof_position` → 算片尾 → 按播放从 0 重播。
fn begin_seek(ended: &mut EndedGuard) {
    // 这里**不**清共享的 `eof` / `eof_position`（理由见上）。
    ended.after_seek();
}

/// 事件投递端：把 `EngineEvent` 塞进事件流（tokio 的 unbounded channel 自己负责唤醒）。
#[derive(Clone)]
pub(crate) struct EventSink {
    tx: UnboundedSender<EngineEvent>,
}

impl EventSink {
    pub(crate) fn new(tx: UnboundedSender<EngineEvent>) -> Self {
        Self { tx }
    }

    pub(crate) fn emit(&self, event: EngineEvent) {
        // 接收端被丢弃（引擎已关闭）只说明没人关心事件了，不是错误。
        let _ = self.tx.send(event);
    }
}

/// 设置属性观察（`mpv_initialize` 之后、任何文件加载之前调用）。
pub(crate) fn observe_properties(handle: &Handle) -> Result<(), String> {
    handle.observe(OBS_TIME_POS, "time-pos", raw::mpv_format_MPV_FORMAT_DOUBLE)?;
    handle.observe(OBS_PAUSE, "pause", raw::mpv_format_MPV_FORMAT_FLAG)?;
    handle.observe(OBS_CORE_IDLE, "core-idle", raw::mpv_format_MPV_FORMAT_FLAG)?;
    handle.observe(
        OBS_CACHE,
        "cache-buffering-state",
        raw::mpv_format_MPV_FORMAT_DOUBLE,
    )?;
    handle.observe(
        OBS_TRACK_LIST,
        "track-list",
        raw::mpv_format_MPV_FORMAT_NODE,
    )?;
    handle.observe(OBS_EOF, "eof-reached", raw::mpv_format_MPV_FORMAT_FLAG)?;
    Ok(())
}

/// worker 线程的入口：一直跑到收到 [`Command::Quit`] 或命令通道断开。
pub(crate) struct Worker {
    handle: Arc<Handle>,
    events: EventSink,
    shared: Arc<Mutex<SharedState>>,
    /// 当前文件的媒体描述（用于错误分类：是不是网络地址）。
    is_network_url: bool,
    log_tail: VecDeque<String>,
    /// mpv 原文日志的限流（同 prefix 每 10 秒最多几条 `warn`，见 [`LogLimiter`]）。
    log_limiter: LogLimiter,
    desired: Desired,
    last_tracks: Option<Vec<RawTrack>>,
    last_buffering: bool,
    last_dropped: u64,
    last_reported_dropped: u64,
    last_poll: Instant,
    loaded: bool,
    /// 最近一次观察到的 `time-pos`（秒）：`eof-reached=true` 时用它记下片尾位置。
    last_time_pos: Option<f64>,
    ended: EndedGuard,
    volume: f32,
    muted: bool,
    rate: f32,
    subtitle_delay: f64,
    /// 字幕上抬量（屏幕高度的百分比，`0` = 原位）。
    subtitle_margin: i64,
    /// 网络流最近一次有数据 / 有进度的时刻（网络卡死判定，见
    /// [`NETWORK_STALL_LIMIT`]）。
    last_network_activity: Instant,
    /// 最近一次采样的 `stream-pos`（用来判断有没有新字节进来）。
    last_stream_pos: Option<i64>,
    /// 本次打开内的字节进展（`start-file` 之后基线，严格上涨才汇报给会话）。
    stream_progress: StreamProgress,
    /// 网络看门狗的窗口（`open` → `end-file`，同一窗口只报一次）。
    network_watch: NetworkWatch,
}

/// 「这次片尾要不要报 `Ended`」的判定（纯状态机，可直接单测）。
///
/// mpv 在**同一次**片尾上会送来两条观察：`end-file(eof)` 事件与 `eof-reached=true`
/// 属性（实测 mpv 0.42 + `keep-open=yes` 只送后者，`keep-open=no` 时才有 `end-file`），
/// 先到的那条报一次 `Ended`，另一条必须被吞掉，否则界面会收到两次播完。
///
/// 播完之后用户往回拖动（[`Command::Seek`]）时标记**必须清零**：只靠
/// `eof-reached=false` 来清会让第二次播到片尾不再产生 `Ended`，界面永远停在“播放中”
/// （体检 R8-B3）。
///
/// 但清标记还不够：worker 主循环**先处理命令再处理事件**，而 seek 之前 mpv 已经产生的
/// `eof-reached=true` 还在事件队列里排着。清零之后才轮到它，就会被当成一次新片尾，
/// 立刻误报第二次 `Ended`（界面把位置钉到时长、显示“已看完”，引擎其实还在播）。
/// 所以 seek 时还要记下“旧观察要吞掉”（[`EndedGuard::after_seek`]），直到出现明确证据
/// 说明 seek 已经生效 / 这是一次新的片尾（`playback-restart` 时 `eof-reached` 已经
/// 翻成 `false`、`eof-reached=false`、`end-file`）。
///
/// `playback-restart` **本身**不是证据：`keep-open` 下它与 `eof-reached` 的先后由 mpv
/// 决定，restart 之后仍可能排着一条 seek 之前产生的 `eof-reached=true`。所以 restart
/// 只在这一刻的 `eof-reached` 已经是 `false`（见 `EndedGuard::on_playback_restart` 的参数）
/// 时才清“旧观察”。
#[derive(Debug, Default)]
struct EndedGuard {
    /// 当前这次片尾已经报过（或正在报）：同一次片尾只报一次。
    reported: bool,
    /// 刚在片尾之后发过 seek：队列里 seek **之前**产生的 `eof-reached=true` 一律丢弃。
    stale_eof: bool,
}

impl EndedGuard {
    /// `Command::Seek` 之后：下次自然播到片尾要重新报一次 `Ended`，同时吞掉旧观察。
    fn after_seek(&mut self) {
        // 只有“片尾之后”的拖动才有旧观察要防：普通拖动时 `reported` 本来就是 false，
        // 无需额外拦任何东西（不要无故拉长 `stale_eof` 的寿命）。
        //
        // **累积**（复审 🔴）：片尾后连着拖两次时，第二次的 `reported` 已经是 false，
        // 直接赋值会把第一次设下的“旧观察要吞掉”清掉——队列里更早的
        // `eof-reached=true` 于是又被当成新片尾，误报第二次 `Ended`（界面把位置钉到
        // 时长、显示“已看完”，引擎其实还在播）。
        self.stale_eof |= self.reported;
        self.reported = false;
    }

    /// `eof-reached` 属性观察：`true` 时返回「是否要报 `Ended`」。
    fn on_eof_observed(&mut self, reached: bool) -> bool {
        if !reached {
            // 这个文件又能继续播了：seek 已生效，新旧标记都清。
            self.reported = false;
            self.stale_eof = false;
            return false;
        }
        if self.stale_eof || self.reported {
            return false;
        }
        self.reported = true;
        true
    }

    /// mpv 报 `end-file(eof)`：这是**新**的一次播完（`keep-open=no` 或外部 stop 才有）。
    fn on_end_file_eof(&mut self) -> bool {
        self.stale_eof = false;
        if self.reported {
            return false;
        }
        self.reported = true;
        true
    }

    /// mpv 的 `playback-restart`：`eof_now` 是这一刻读到的 `eof-reached` 属性值。
    ///
    /// 只有它已经是 `false`（seek 真的离开了片尾）才能把“旧观察要吞掉”撤掉。属性还停在
    /// `true` / 读不到（`None`）时**不清**：restart 之后仍可能排着一条 seek 之前产生的
    /// `eof-reached=true`，清了它就会被当成新片尾、误报第二次 `Ended`（界面把位置钉到
    /// 时长、显示“已看完”，引擎其实还在播）。
    ///
    /// 真到片尾之前 mpv 一定会送来一次 `eof-reached=false`（或新文件的 `end-file`），
    /// 那两条路径会清掉标记，不会漏报。
    fn on_playback_restart(&mut self, eof_now: Option<bool>) {
        if eof_now == Some(false) {
            self.stale_eof = false;
        }
    }
}

/// 用户意图（重开 / 重新枚举轨道之后要重放一遍，否则刚切的轨会悄悄变回去）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Desired {
    audio: Option<u32>,
    subtitle: SubtitleChoice,
}

impl Desired {
    fn new(audio: Option<u32>, subtitle: SubtitleChoice) -> Self {
        Self { audio, subtitle }
    }
}

impl Worker {
    pub(crate) fn new(
        handle: Arc<Handle>,
        events: EventSink,
        shared: Arc<Mutex<SharedState>>,
        volume: f32,
    ) -> Self {
        Self {
            handle,
            events,
            shared,
            is_network_url: false,
            log_tail: VecDeque::new(),
            log_limiter: LogLimiter::default(),
            desired: Desired::new(None, SubtitleChoice::Off),
            last_tracks: None,
            last_buffering: false,
            last_dropped: 0,
            last_reported_dropped: 0,
            last_poll: Instant::now(),
            loaded: false,
            last_time_pos: None,
            ended: EndedGuard::default(),
            volume,
            muted: false,
            rate: 1.0,
            subtitle_delay: 0.0,
            subtitle_margin: 0,
            last_network_activity: Instant::now(),
            last_stream_pos: None,
            stream_progress: StreamProgress::default(),
            network_watch: NetworkWatch::default(),
        }
    }

    /// 主循环。
    pub(crate) fn run(mut self, commands: Receiver<Command>) {
        loop {
            // 先把命令处理完（用户操作的延迟优先于事件投递）。
            loop {
                match commands.try_recv() {
                    Ok(Command::Quit) => return,
                    Ok(command) => self.apply(command),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
                }
            }
            if let Some(event) = self.handle.wait_event(EVENT_WAIT_SECS) {
                self.on_event(event);
            }
            if self.last_poll.elapsed() >= POLL_INTERVAL {
                self.poll_properties();
                self.check_network_stall();
                self.last_poll = Instant::now();
            }
        }
    }

    fn apply(&mut self, command: Command) {
        match command {
            Command::Quit => {}
            Command::Open {
                url,
                headers,
                start,
                audio,
                subtitle,
            } => self.open(&url, &headers, start, audio, subtitle),
            Command::Play => self.set_flag("pause", false),
            Command::Pause => self.set_flag("pause", true),
            Command::Seek(position) => {
                // 播完（`Ended`）后往回拖：“已报过片尾”必须立刻清零，否则第二次播到
                // 片尾不会再报 `Ended`，界面会一直停在“播放中”（体检 R8-B3）；
                // 同时把 seek 之前产生、还没处理到的 `eof-reached=true` 标成旧观察
                // （主循环先处理命令再处理事件，见 [`EndedGuard`]）。
                // 共享的 `eof` / `eof_position` **不清**（复审 🟡1，见 [`begin_seek`]）。
                begin_seek(&mut self.ended);
                // 拖进度会重新发 Range 请求：从现在重新计时，别把 seek 前的静默算进去。
                self.last_network_activity = Instant::now();
                self.stream_progress.rebase();
                let seconds = position.as_secs_f64();
                self.command(&["seek", &format!("{seconds:.3}"), "absolute"]);
            }
            Command::SetVolume(volume) => {
                self.volume = volume.clamp(0.0, 1.0);
                self.set_property("volume", &format!("{:.3}", self.volume * 100.0));
            }
            Command::SetMuted(muted) => {
                self.muted = muted;
                self.set_flag("mute", muted);
            }
            Command::SelectAudio(index) => {
                self.desired.audio = Some(index);
                self.apply_audio();
            }
            Command::SelectSubtitle(choice) => {
                self.desired.subtitle = choice;
                self.apply_subtitle();
            }
            Command::SetSubtitleDelay(seconds) => {
                self.subtitle_delay = if seconds.is_finite() { seconds } else { 0.0 };
                self.apply_subtitle_delay();
            }
            Command::SetSubtitleMargin(y) => {
                self.subtitle_margin = y.clamp(0, SUBTITLE_LIFT_MAX_PERCENT);
                self.apply_subtitle_margin();
            }
            Command::SetRate(rate) => {
                self.rate = if rate.is_finite() { rate } else { 1.0 };
                self.set_property("speed", &format!("{:.3}", self.rate));
            }
        }
    }

    fn open(
        &mut self,
        url: &str,
        headers: &[(String, String)],
        start: Duration,
        audio: Option<u32>,
        subtitle: SubtitleChoice,
    ) {
        self.is_network_url = url.starts_with("http://") || url.starts_with("https://");
        self.last_network_activity = Instant::now();
        self.last_stream_pos = None;
        self.stream_progress.reset();
        self.network_watch.begin();
        self.log_tail.clear();
        self.loaded = false;
        self.last_time_pos = None;
        self.ended = EndedGuard::default();
        self.last_tracks = None;
        self.last_dropped = 0;
        self.last_reported_dropped = 0;
        self.desired = Desired::new(audio, subtitle);
        {
            let mut shared = self.lock_shared();
            shared.begin_open();
            shared.trace("open");
        }
        // 认证头走 http-header-fields：URL 里不带 api_key，令牌就不会出现在日志/错误里。
        if !headers.is_empty() {
            self.set_property("http-header-fields", &join_http_headers(headers));
        }
        // 续播位置用 `start`（file-local option，每次 load 之前设一次）。
        if start > Duration::ZERO {
            self.set_property("start", &format!("{:.3}", start.as_secs_f64()));
        } else {
            self.set_property("start", "none");
        }
        if let Err(message) = self.handle.command(&["loadfile", url, "replace"]) {
            warn!(
                target: "nova_playback_mpv",
                "loadfile 失败: {}",
                redact_secrets(&message)
            );
            self.events
                .emit(EngineEvent::Error(PlaybackError::engine(message)));
        }
        // `pause` 是 mpv 的 **core 级**属性：`loadfile` 不会把它复位。上一次会话退出时
        // `Player::exit` 设了 `pause=yes`（离开播放页就该停声），这里如果不清，新文件会
        // 以暂停状态加载——表现为第二次起播位置冻结在续播点、不出帧、15 秒后报卡死
        // （体检 R4-1；实测 `loadfile` 前后 `pause` 都是 yes、`core-idle` 是 yes）。
        // 打开即"开始播放"：紧跟 `loadfile` 下发（排在同一个命令队列里，新文件加载完
        // 之前就生效，同时避免把上一部片子意外解暂停而闪一下声音）。
        self.set_flag("pause", false);
    }

    fn on_event(&mut self, event: MpvEvent) {
        match event {
            MpvEvent::StartFile => {
                self.trace_shared("start-file");
                // 从这里起，`stream-pos` 属于这一次交给引擎的文件；基线重新取。
                self.stream_progress.begin();
            }
            MpvEvent::FileLoaded => {
                self.loaded = true;
                self.last_network_activity = Instant::now();
                self.trace_shared("file-loaded");
                self.apply_desired_state();
                // 极短文件的事件顺序可能颠倒：`eof-reached=true` 排在本事件之前被
                // `loaded` 过滤当成上一部片子的残留丢掉，mpv 之后不会再补发。
                // 实时读一次作为初值，做法同 [`MpvEvent::PlaybackRestart`]。
                // 同时补一次 `time-pos` 作为片尾位置的初值：此刻 `last_time_pos`
                // 刚在 `open` 里清空，不补的话 `eof_position` 会是 `None`，
                // `engine_at_eof` 就退化成只看 `eof-reached`。
                //
                // **顺序**：播种 `time-pos` → `handle_eof` → `poll_properties`。
                // `poll_properties` 也会读 `eof-reached`（轮询兜底只处理 `false`），
                // 但极短文件在这里就能读到 `true`；它必须排在播种之后，否则那一次
                // `Ended` 带的是 `last_time_pos = None`，`eof_position` 永久是 `None`、
                // 位置守卫永久失效。
                if let Some(seconds) = self
                    .handle
                    .get_string("time-pos")
                    .and_then(|text| text.parse::<f64>().ok())
                    .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
                {
                    self.last_time_pos = Some(seconds);
                }
                let eof_now = self.read_eof();
                let duration = self.read_duration();
                if handle_file_loaded_eof(
                    &self.shared,
                    &mut self.ended,
                    self.loaded,
                    self.last_time_pos,
                    eof_now,
                    duration,
                ) {
                    self.events.emit(EngineEvent::Ended);
                }
                self.poll_properties();
            }
            MpvEvent::VideoReconfig => self.trace_shared("video-reconfig"),
            MpvEvent::PlaybackRestart => {
                self.last_network_activity = Instant::now();
                // 不算“seek 已生效”的证据：`eof-reached` 此刻已经翻成 `false` 才算
                // （详见 [`EndedGuard::on_playback_restart`]）。
                self.ended.on_playback_restart(self.read_eof());
                self.trace_shared("playback-restart");
                self.poll_properties();
            }
            MpvEvent::Idle => {}
            MpvEvent::EndFile { reason, error } => self.on_end_file(reason, error),
            MpvEvent::PropertyChange { id, value } => self.on_property(id, value),
            MpvEvent::Log(line) => {
                let text = log_tail_line(&line);
                if self.log_tail.len() >= LOG_TAIL_LIMIT {
                    self.log_tail.pop_front();
                }
                self.log_tail.push_back(text);
                // 原始日志同样脱敏，级别按 mpv 自己的级别映射（见 [`log_mpv_line`]）。
                log_mpv_line(&mut self.log_limiter, &line);
            }
            MpvEvent::Other(id) => debug!(target: "nova_playback_mpv", "忽略 mpv 事件 {id}"),
        }
    }

    fn on_end_file(&mut self, reason: EndFileReason, error: i32) {
        // 这次打开到此为止：下一次 `open` 会重新开窗，看门狗与 `Session::tick` 的兜底
        // 都不会在 end-file 之后误触发。字节进展窗口也一起关掉。
        self.network_watch.end();
        self.stream_progress.reset();
        match reason {
            EndFileReason::Eof => {
                if self.ended.on_end_file_eof() {
                    self.events.emit(EngineEvent::Ended);
                }
            }
            EndFileReason::Error => {
                // 网络看门狗已经报过 Network：mpv 随后自己也会因为同一个卡死报一条
                // `end-file` 错误。再报一条会让上层把自动重连次数加两次。
                if self.network_watch.reported() {
                    debug!(
                        target: "nova_playback_mpv",
                        code = error,
                        "网络卡死已报过，忽略 mpv 的重复 end-file 错误"
                    );
                    return;
                }
                let log_tail: Vec<String> = self.log_tail.iter().cloned().collect();
                let error = crate::error::classify(error, self.is_network_url, &log_tail);
                warn!(
                    target: "nova_playback_mpv",
                    "播放失败，分类={:?}，mpv 日志尾部={:?}",
                    error,
                    log_tail.iter().rev().take(3).collect::<Vec<_>>()
                );
                self.events.emit(EngineEvent::Error(error));
            }
            // 用户自己换片 / 关闭：不产生 Ended，也不报错。
            EndFileReason::Stop | EndFileReason::Other => {}
        }
    }

    fn on_property(&mut self, id: u64, value: PropValue) {
        // 先把 mpv 的原始属性归一化成 `ObservedProperty`，再统一走 `events::event_for`
        // 映射：这样"喂一个构造好的事件体，断言发出的 EngineEvent"可以在没有 mpv 的
        // 单元测试里覆盖全部映射（见 events 模块的测试）。
        let observed = match (id, value) {
            (OBS_TIME_POS, PropValue::Double(seconds)) => ObservedProperty::TimePos(seconds),
            (OBS_PAUSE, PropValue::Flag(paused)) => ObservedProperty::Pause(paused),
            (OBS_CORE_IDLE, PropValue::Flag(idle)) => ObservedProperty::CoreIdle(idle),
            (OBS_CACHE, PropValue::Double(percent)) => ObservedProperty::Cache(Some(percent)),
            (OBS_CACHE, PropValue::Int(percent)) => ObservedProperty::Cache(Some(percent as f64)),
            (OBS_CACHE, _) => ObservedProperty::Cache(None),
            (OBS_EOF, PropValue::Flag(reached)) => ObservedProperty::Eof(reached),
            (OBS_TRACK_LIST, PropValue::Tracks(tracks)) => {
                self.publish_tracks(tracks);
                return;
            }
            _ => return,
        };
        // 片尾单独走：片尾的“报不报”全部交给 [`EndedGuard`]（它既吞掉同一次片尾的重复
        // 观察，也吞掉 seek 之前产生、seek 之后才被处理到的旧观察），**通过之后**才写
        // 共享状态（复审 💡5，见 [`apply_eof_observation`]）。
        if let ObservedProperty::Eof(reached) = &observed {
            if self.handle_eof(*reached) {
                self.events.emit(EngineEvent::Ended);
            }
            return;
        }
        // 其余观察先落到共享状态（缓冲判定与 watchdog 都读它）。
        self.lock_shared().apply_observed(&observed);
        if matches!(
            observed,
            ObservedProperty::Pause(_) | ObservedProperty::CoreIdle(_) | ObservedProperty::Cache(_)
        ) {
            self.refresh_buffering();
        }
        // `time-pos` 只在本次文件 **file-loaded 之后**才算数。
        //
        // `loadfile replace` 从下发到新文件真正加载完成之间（WAN 上实测能到几秒），
        // mpv 里还是**上一部片子**：它的 `time-pos` 依旧会被观察者送进来，新文件刚接上时
        // 也可能先报一个 0。这些值一旦被当成"当前会话的位置"，退出时就会被提交到服务端
        // （体检 R5-1：从未播放的条目被写入上一部的读数、已有续播点被清成 0）。
        //
        // 实测（mpv 0.42，IPC 观察同一组属性）：`loadfile replace` 之后依次是
        // `end-file` → `time-pos=None` → `start-file` → `file-loaded` → `time-pos=<新起点>`；
        // 也就是说 `file-loaded` 之前还会有一拍旧文件的读数，滤掉它才是"本次打开的事件"。
        if let ObservedProperty::TimePos(seconds) = &observed {
            if !self.loaded {
                return;
            }
            // 最新位置：`eof-reached` 翻成 `true` 时要用它记下片尾位置。
            self.last_time_pos = Some(*seconds);
            // 位置在推进 = 网络/解码还在动（播缓存里的数据也算）。
            self.last_network_activity = Instant::now();
        }
        if let Some(event) = event_for(observed) {
            self.events.emit(event);
        }
    }

    /// 定时采样：视频尺寸、硬解、解码器、丢帧、轨道兜底枚举。
    fn poll_properties(&mut self) {
        let width = self.handle.get_i64("video-params/w");
        let height = self.handle.get_i64("video-params/h");
        let size = match (width, height) {
            (Some(w), Some(h)) if w > 0 && h > 0 => Some((w as u32, h as u32)),
            _ => None,
        };
        let active_hwdec = self.handle.get_string("hwdec-current");
        let video_codec = self.handle.get_string("video-codec");
        let audio_codec = self.handle.get_string("audio-codec");
        let dropped = self.handle.get_i64("frame-drop-count").unwrap_or(0).max(0) as u64;
        let decoder_dropped = self
            .handle
            .get_i64("decoder-frame-drop-count")
            .unwrap_or(0)
            .max(0) as u64;
        // 缓冲：`demuxer-cache-duration` 是秒（double）；`paused-for-cache` 是 flag，
        // 用字符串转换读（mpv 把 flag 转成 `yes` / `no`）。
        let cache_duration = self
            .handle
            .get_f64("demuxer-cache-duration")
            .filter(|seconds| seconds.is_finite() && *seconds >= 0.0);
        let paused_for_cache = self
            .handle
            .get_string("paused-for-cache")
            .is_some_and(|value| value == "yes");
        // 网络与缓存指标（调试通道 `metrics.net`）。`cache-speed` 手册写明客户端 API 是
        // INT64 字节/秒；`demuxer-cache-state` 是 NODE_MAP，mpv 0.42 不支持
        // `属性/子键` 的读法（实测都回 `error accessing property`），所以每拍只整份读
        // **一次**（`get_string` 拿到 mpv 的 JSON 形式，见 `Handle::node_map`）。
        // 缺哪个字段就报 `None`，不要用 0 冒充“读到了”。
        let non_negative = |value: Option<i64>| value.filter(|v| *v >= 0).map(|v| v as u64);
        let cache_speed_bps = non_negative(self.handle.get_i64("cache-speed"));
        let cache_state = self.handle.node_map("demuxer-cache-state");
        let fw_bytes = non_negative(cache_state.as_ref().and_then(|map| map.int("fw-bytes")));
        let total_bytes = non_negative(cache_state.as_ref().and_then(|map| map.int("total-bytes")));
        let raw_input_rate_bps = non_negative(
            cache_state
                .as_ref()
                .and_then(|map| map.int("raw-input-rate")),
        );
        let stream_pos = non_negative(self.handle.get_i64("stream-pos"));
        let file_size = non_negative(self.handle.get_i64("file-size"));
        // 缓存读满：`demuxer-cache-state/eof`（已经读到源末尾）或缓存达到
        // `demuxer-max-bytes` 的上限。两个都读不到时不当成满（看门狗宁可多一次
        // 保守计时，也不能把真挂死当成“缓存满了”放过）。
        let cache_eof = cache_state
            .as_ref()
            .and_then(|map| map.flag("eof"))
            .unwrap_or(false);
        let cache_limit = self
            .handle
            .get_i64("demuxer-max-bytes")
            .filter(|bytes| *bytes > 0)
            .map(|bytes| bytes as f64);
        let cache_full = cache_is_full(cache_eof, total_bytes, cache_limit);

        {
            let mut shared = self.lock_shared();
            if size.is_some() {
                shared.video_size = size;
                shared.has_video = true;
            }
            shared.diagnostics.active_hwdec = active_hwdec.clone();
            shared.diagnostics.video_decoder = video_codec;
            shared.audio_codec = audio_codec;
            shared.cache_duration = cache_duration;
            shared.cache_speed_bps = cache_speed_bps;
            update_peak(
                &mut shared.peak_cache_speed_bps,
                cache_speed_bps.or(raw_input_rate_bps),
            );
            shared.fw_bytes = fw_bytes;
            shared.total_bytes = total_bytes;
            shared.raw_input_rate_bps = raw_input_rate_bps;
            shared.stream_pos = stream_pos;
            shared.file_size = file_size;
            shared.cache_full = cache_full;
            shared.paused_for_cache = paused_for_cache;
            // 渲染后端串由 `attach_gl` 填入；没有 GL 时只报"自有 FBO"这一层。
            let renderer = shared.renderer.clone();
            shared.diagnostics.render_backend = Some(if renderer.is_empty() {
                "libmpv OpenGL render API（自有 FBO）".to_string()
            } else {
                format!("libmpv OpenGL render API（{renderer}）")
            });
            shared.diagnostics.hw_decode_active = active_hwdec
                .as_deref()
                .is_some_and(|mode| mode != "no" && !mode.is_empty());
            shared.dropped_frames = dropped;
            shared.decoder_dropped_frames = decoder_dropped;
        }
        if let Some(bytes) = self.stream_progress.observe(stream_pos) {
            self.events.emit(EngineEvent::BytesRead(bytes));
        }
        self.note_network_activity(stream_pos);
        self.last_dropped = dropped;
        if dropped != self.last_reported_dropped {
            self.last_reported_dropped = dropped;
            if let Some(event) = event_for(ObservedProperty::DroppedFrames(dropped)) {
                self.events.emit(event);
            }
        }

        // ADR-0001 坑 1：硬解静默退化必须被看见。
        self.assert_hwdec(active_hwdec.as_deref());

        // 轨道枚举的兜底：有些容器直到 VIDEO_RECONFIG 之后 `track-list` 才有内容。
        if self.loaded && self.last_tracks.is_none() {
            if let Some(tracks) = self.handle.track_list() {
                self.publish_tracks(tracks);
            }
        }

        // `eof-reached` 的轮询兜底（见 [`apply_polled_eof`]）：`false` 清标记，
        // `true` 只在同一拍实时读到的 `time-pos` 贴着 `duration` 时才补报 `Ended`。
        // `poll_properties` 除了 250ms 定时一拍，还会被 `FileLoaded` 和
        // `PlaybackRestart` 调用。
        let eof_now = self.read_eof();
        // 只在已经读到片尾那一拍才采样位置与时长（位置守卫专用）。
        let (time_pos, duration) =
            eof_guard_samples(eof_now, || self.read_time_pos(), || self.read_duration());
        if apply_polled_eof(
            &self.shared,
            &mut self.ended,
            self.loaded,
            eof_now,
            time_pos,
            duration,
        ) {
            self.events.emit(EngineEvent::Ended);
        }
    }

    /// 记一笔“网络还在动”：`stream-pos` 换了值就算。
    ///
    /// **不**把“读不到 `stream-pos`”当成活动（否则起播期它一直读不到，看门狗永远
    /// 不会响）；那种情况由 [`Self::check_network_stall`] 的“还没出首帧”分支处理。
    fn note_network_activity(&mut self, stream_pos: Option<u64>) {
        let current = stream_pos.map(|pos| pos as i64);
        let moved = current.is_some() && current != self.last_stream_pos;
        if current.is_some() {
            self.last_stream_pos = current;
        }
        // 本地文件没有“网络”，不在这里记账（由界面侧的卡死判定兜底）。
        if moved || !self.is_network_url {
            self.last_network_activity = Instant::now();
        }
    }

    /// 网络卡死判定。
    ///
    /// 为什么不靠 mpv 自己报：默认 libcurl 后端的读没有超时（见 [`NETWORK_STALL_LIMIT`]），
    /// 服务端接了连接却不回 body 时 mpv 会一直等下去；界面侧 15 秒卡死判定只会报
    /// “没有画面、点重试”，不会走自动重连。这里报 [`PlaybackError::Network`]，
    /// 让 `Player::schedule_reconnect` 接手（与 mpv 自己报网络错误同一条路径）。
    ///
    /// 判据只用「**真的在等数据** + `stream-pos` 连续 [`NETWORK_STALL_LIMIT`] 不推进」，
    /// 不是“位置不动”：缓存读满后 mpv 本来就不读流，`stream-pos` 与 `time-pos` 都可能
    /// 一直不动（快线路、暂停后继续消耗缓存、HLS 分段、外挂字幕的慢请求），那些都不是
    /// 网络故障。`stream-pos` 读不到时不算活动，起播期由 `!loaded` / 还没出首帧判。
    ///
    /// 等数据的状态（[`StallSignals::waiting_for_data`]）一旦不成立就**重新计时**，
    /// 下次真的进入等数据状态时重新给满一个窗口，而不是拿一段旧静默直接判死。
    fn check_network_stall(&mut self) {
        if !self.is_network_url || !self.network_watch.should_check() {
            return;
        }
        let signals = {
            let shared = self.lock_shared();
            StallSignals {
                loaded: self.loaded,
                has_first_frame: shared.first_frame_at.is_some(),
                paused_for_cache: shared.paused_for_cache,
                cache_full: shared.cache_full,
                paused: shared.paused,
                eof: shared.eof,
            }
        };
        if !signals.waiting_for_data() {
            self.last_network_activity = Instant::now();
            return;
        }
        if !network_stall_due(signals, self.last_network_activity.elapsed()) {
            return;
        }
        self.network_watch.report();
        warn!(
            target: "nova_playback_mpv",
            timeout_secs = NETWORK_STALL_LIMIT.as_secs(),
            stream_pos = self.last_stream_pos,
            loaded = self.loaded,
            paused_for_cache = signals.paused_for_cache,
            has_first_frame = signals.has_first_frame,
            "网络读超时：在等数据却一直没有新字节 / 进度，按网络错误处理（交给上层自动重连）"
        );
        // 先发 `Buffering(true)`：这样即使上层不重连，会话也停在“缓冲中 + 卡死兜底”
        // 这条路上，而不是“播放中但位置不动”。
        self.events.emit(EngineEvent::Buffering(true));
        self.events.emit(EngineEvent::Error(PlaybackError::Network));
        // 别再让 mpv 卡在读上：暂停读流，等上层 `loadfile replace` 重开。
        // 不主动 `pause` 也能工作；这里保留是为了让卡住的连接尽快断掉，重连时那段
        // 数据不会被“播放中”的状态误算成位置推进。
        self.set_flag("pause", true);
    }

    fn assert_hwdec(&mut self, active: Option<&str>) {
        let (requested, already_warned) = {
            let shared = self.lock_shared();
            (shared.requested_hwdec.clone(), shared.hwdec_warned)
        };
        if already_warned || requested == "no" {
            return;
        }
        // `None` = mpv 还没写入 hwdec-current（通常在首帧前后才可用）。
        // 这时**不能**判定降级，等下一次属性变化再看；否则每台机器都会先闪一条假警报。
        let Some(active) = active else {
            return;
        };
        if nova_playback::hwdec_is_acceptable(&requested, active) {
            return;
        }
        self.lock_shared().hwdec_warned = true;
        warn!(
            target: "nova_playback_mpv",
            "硬件解码未生效：请求 {requested}，实际 {active}（界面必须提示用户，不允许静默降级）",
        );
    }

    fn publish_tracks(&mut self, tracks: Vec<RawTrack>) {
        // mpv 在加载前会发一条空 track-list：那不是"轨道集变了"，别用它把界面清空。
        if tracks.is_empty() {
            return;
        }
        if self.last_tracks.as_ref() == Some(&tracks) {
            return;
        }
        let has_video = tracks.iter().any(|track| track.kind == TrackKind::Video);
        let size = tracks
            .iter()
            .find(|track| track.kind == TrackKind::Video)
            .and_then(|track| match (track.width, track.height) {
                (Some(w), Some(h)) if w > 0 && h > 0 => Some((w, h)),
                _ => None,
            });
        {
            let mut shared = self.lock_shared();
            shared.has_video = has_video;
            if size.is_some() {
                shared.video_size = size;
            }
        }
        self.last_tracks = Some(tracks.clone());
        if let Some(event) = event_for(ObservedProperty::Tracks(tracks)) {
            self.events.emit(event);
        }
        self.refresh_buffering();
    }

    fn refresh_buffering(&mut self) {
        let (signals, previous) = {
            let shared = self.lock_shared();
            (
                BufferSignals {
                    paused: shared.paused,
                    core_idle: shared.core_idle,
                    cache_percent: shared.cache_percent,
                    eof: shared.eof,
                },
                shared.buffering,
            )
        };
        let buffering = is_buffering(signals);
        if buffering == previous {
            return;
        }
        self.lock_shared().buffering = buffering;
        if self.last_buffering != buffering {
            self.last_buffering = buffering;
            if let Some(event) = event_for(ObservedProperty::Buffering(buffering)) {
                self.events.emit(event);
            }
        }
    }

    fn apply_desired_state(&mut self) {
        self.apply_audio();
        self.apply_subtitle();
        self.apply_subtitle_delay();
        self.apply_subtitle_margin();
        self.set_property("volume", &format!("{:.3}", self.volume * 100.0));
        self.set_flag("mute", self.muted);
        self.set_property("speed", &format!("{:.3}", self.rate));
    }

    fn apply_audio(&mut self) {
        if let Some(index) = self.desired.audio {
            self.set_property("aid", &index.to_string());
        }
    }

    fn apply_subtitle(&mut self) {
        match self.desired.subtitle.clone() {
            SubtitleChoice::Off => self.set_property("sid", "no"),
            // 内嵌 / 服务端字幕直接换 sid，不重启播放。
            SubtitleChoice::Track(index) => self.set_property("sid", &index.to_string()),
            SubtitleChoice::External(path) => {
                self.remove_external_subtitles();
                let path = path.to_string_lossy().into_owned();
                if let Err(message) = self.handle.command(&["sub-add", &path, "select"]) {
                    warn!(
                        target: "nova_playback_mpv",
                        "加载外挂字幕失败: {}",
                        redact_secrets(&message)
                    );
                }
                if let Some(tracks) = self.handle.track_list() {
                    self.publish_tracks(tracks);
                }
            }
        }
    }

    /// 删掉已有的外挂字幕，避免反复切字幕时越积越多。
    fn remove_external_subtitles(&mut self) {
        if let Some(tracks) = self.handle.track_list() {
            let external: Vec<u32> = tracks
                .iter()
                .filter(|track| track.kind == TrackKind::Subtitle && track.is_external)
                .map(|track| track.id)
                .collect();
            for id in external {
                self.command(&["sub-remove", &id.to_string()]);
            }
        }
    }

    fn apply_subtitle_delay(&mut self) {
        // sub-delay 单位是秒（浮点，可负）；正数 = 字幕更晚出现。
        self.set_property("sub-delay", &format!("{:.3}", self.subtitle_delay));
    }

    /// 字幕安全区：把字幕往上抬到控制层上方，避开传输行。
    ///
    /// 用的属性是 **`sub-pos`**（屏幕高度百分比，100 = 原位），不是 `sub-margin-y`：
    /// 真实渲染实测（mpv 0.42，1280x720 黑底 + 同一行字幕，量字幕像素行的位置）：
    ///
    /// | 选项 | ASS 字幕 | 纯文本（SRT） |
    /// |---|---|---|
    /// | 基线（底部 32px） | 32px | 38px |
    /// | `sub-margin-y=280` | **32px（不动）** | 286px |
    /// | `sub-margin-y-offset=280` | **32px（不动）** | **38px（不动）** |
    /// | `sub-ass-force-margins=yes` + `sub-margin-y` | **32px（不动）** | — |
    /// | `sub-pos=70` | 240px | 240px |
    /// | `sub-pos=85` | 136px | 136px |
    ///
    /// 手册对上了：`--sub-margin-y` 是"**unstyled text subtitles**（无样式文本字幕）"的
    /// 边距，ASS 由脚本自己摆位置；`--sub-margin-y-offset` 也只在文本路径生效；
    /// `--sub-ass-force-margins` 只管"黑边里"那一种情况。ASS 里唯一生效的是 `sub-pos`
    /// （实测只动底部对齐的事件：顶部 / 中间的对齐事件位置不变，不会把特效字幕弄乱）。
    ///
    /// `sub-pos` 对纯文本字幕同样生效（实测 SRT `sub-pos=85` 与 ASS 完全一致），
    /// 所以不需要再另外下发 `sub-margin-y`。
    fn apply_subtitle_margin(&mut self) {
        let pos = subtitle_pos(self.subtitle_margin).to_string();
        self.set_property(SUBTITLE_POS_PROPERTY, &pos);
    }

    fn set_flag(&mut self, name: &str, value: bool) {
        self.set_property(name, if value { "yes" } else { "no" });
    }

    fn set_property(&mut self, name: &str, value: &str) {
        if let Err(message) = self.handle.set_property_string(name, value) {
            debug!(
                target: "nova_playback_mpv",
                "设置 {name} 失败: {}",
                redact_secrets(&message)
            );
        }
    }

    fn command(&mut self, args: &[&str]) {
        if let Err(message) = self.handle.command(args) {
            debug!(
                target: "nova_playback_mpv",
                "命令 {} 失败: {}",
                args.first().copied().unwrap_or(""),
                redact_secrets(&message)
            );
        }
    }

    fn trace_shared(&self, label: &'static str) {
        self.lock_shared().trace(label);
    }

    /// 实时读一次 mpv 的 `eof-reached`。三态：读不到或读到未知值都按 `None` 处理。
    ///
    /// 走 `get_string`（会分配 + `mpv_free`）而不是 `get_i64`：ffi 里没有 flag 读取接口，
    /// 而 `eof-reached` 是 flag 属性，**实测**（mpv 0.42）用 `MPV_FORMAT_INT64` 读它返回
    /// `None`（`mpv_get_property` 不做 flag → int64 的转换），所以这里保持字符串形式。
    fn read_eof(&self) -> Option<bool> {
        match self.handle.get_string("eof-reached").as_deref() {
            Some("yes") => Some(true),
            Some("no") => Some(false),
            _ => None,
        }
    }

    /// 实时位置（秒）。轮询的片尾守卫用它，不读上一拍的 `last_time_pos`。
    fn read_time_pos(&self) -> Option<f64> {
        self.handle
            .get_string("time-pos")
            .and_then(|text| text.parse::<f64>().ok())
            .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
    }

    /// 实时时长（秒）。`duration` 未知时返回 `None`（片尾守卫随之失效，只保留属性路径）。
    fn read_duration(&self) -> Option<f64> {
        self.handle
            .get_string("duration")
            .and_then(|text| text.parse::<f64>().ok())
            .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
    }

    /// 把一次 `eof-reached` 落进共享状态与 [`EndedGuard`]；返回“要不要报 `Ended`”。
    fn handle_eof(&mut self, reached: bool) -> bool {
        // 上一拍没读到 `time-pos` 时实时补一次（见 [`eof_observation_position`]）：
        // 缺了它 `eof_position` 是 `None`，宿主的位置守卫就失效。
        let position = eof_observation_position(self.last_time_pos, || self.read_time_pos());
        let report = apply_eof_observation(
            &self.shared,
            &mut self.ended,
            self.loaded,
            reached,
            position,
        );
        if !report && reached {
            if self.loaded {
                debug!(
                    target: "nova_playback_mpv",
                    "忽略重复 / 过期的 eof-reached=true：不再报一次 Ended"
                );
            } else {
                debug!(
                    target: "nova_playback_mpv",
                    "丢弃 file-loaded 之前的 eof-reached 观察：上一部片子的残留"
                );
            }
        }
        report
    }

    fn lock_shared(&self) -> std::sync::MutexGuard<'_, SharedState> {
        lock_shared_state(&self.shared)
    }
}

/// 可以用 `sub-pos` 把字幕抬起来的上限（**画面**高度的百分比）。
///
/// 再高就会把字幕推到画面上半部，所以夹住。这个上限不能太小：控制块贴底、
/// 矮窗口（800×600）下它占了画面高度约 42%，固定 40% 会盖住标题行；
/// 60% 仍然让字幕留在画面下半部（40% 以下再也盖不到人物脸部的主体）。
const SUBTITLE_LIFT_MAX_PERCENT: i64 = 60;
/// 字幕位置对应的 mpv 属性（画面高度百分比，100 = 原位）。
const SUBTITLE_POS_PROPERTY: &str = "sub-pos";
/// mpv 的 `sub-pos` 原位值。
const SUBTITLE_POS_HOME: i64 = 100;

/// 字幕上抬量（**画面**高度的百分比，0 = 原位）→ mpv `sub-pos`。
///
/// 注意 `sub-pos` 越小字幕越高：0 = 画面顶部。
pub(crate) fn subtitle_pos(lift_percent: i64) -> i64 {
    SUBTITLE_POS_HOME - lift_percent.clamp(0, SUBTITLE_LIFT_MAX_PERCENT)
}

/// `http-header-fields` 的拼装。
/// **实测**（mpv 0.42）：逗号是列表分隔符，值里的逗号必须写成 `\,`，多个头之间用
/// **不含空格**的逗号分隔。否则 mpv 会把后续的头折成上一个头的续行（服务器收到
/// `X-A: a\r\n X-B: c` 这种一整个值），而 Jellyfin 的 Authorization 头恰好含逗号，
/// 写错就整个请求变 401。
pub(crate) fn join_http_headers(headers: &[(String, String)]) -> String {
    headers
        .iter()
        .map(|(name, value)| format!("{name}: {}", value.replace(',', "\\,")))
        .collect::<Vec<_>>()
        .join(",")
}

/// mpv 日志级别 → 我们写日志的级别。
///
/// mpv 送来的 `level` 是它自己的字符串（`fatal` / `error` / `warn` / `info` / `v` /
/// `debug` / `trace`）。以前一律写 `debug!`，而默认日志过滤是 `warn`，于是真正
/// 出现解码 / 网络错误时 mpv 的原文全被丢掉。现在：
///
/// - `fatal` → `error!`（mpv 要放弃这个文件了）；
/// - `error` / `warn` → `warn!`（默认过滤下就能看到，但不会把普通播放刷成 error）；
/// - `info` → `debug!`；
/// - 其余（`v` / `debug` / `trace` / 未知）→ `trace!`，不把逐帧日志灌进默认级别。
///
/// 默认 `EngineOptions::log_level` 是 `warn`，所以正常情况下只有前三类会到达这里；
/// 调低它（排查用）才会看到后面两类。
fn log_level_for(level: &str) -> tracing::Level {
    match level.trim().to_ascii_lowercase().as_str() {
        "fatal" => tracing::Level::ERROR,
        "error" | "warn" | "warning" => tracing::Level::WARN,
        "info" => tracing::Level::DEBUG,
        _ => tracing::Level::TRACE,
    }
}

/// 组装 `log_tail` 的一行：`[level] prefix: text`（并脱敏：里面可能有直链 / 令牌）。
///
/// prefix 标明这一行来自哪个 mpv 模块（`curl` / `stream` / `ffmpeg` / `ytdl_hook` …）：
/// 错误分类（`error::http_status`）靠它区分“真正拿流的那次请求”与别的模块，只写
/// `[level] text` 时两者分不开，ytdl_hook 的 403 就会盖掉 curl 的 526（体检 err-526）。
fn log_tail_line(line: &crate::ffi::LogLine) -> String {
    redact_secrets(&format!("[{}] {}: {}", line.level, line.prefix, line.text))
}

/// 把一条 mpv 日志按它自己的级别写出去（文本先脱敏：里面可能有直链 / 令牌）。
///
/// `error` / `warn` 两级要过 [`LogLimiter`]：同一次解码失败（TrueHD / DTS 的
/// `Invalid non-blank`、`Could not find codec parameters`）或一次网络抖动，mpv 会每几十
/// 毫秒送一条同 prefix 的 error，默认 `warn` 过滤下整屏都是同一句话。
/// 被抑制的那些仍然以 `debug` 写出完整**原文**：定位解码问题时，把
/// `EngineOptions::log_level` 调低就能看到，不需要提前把 `error` 调回 `debug`
///（那样默认过滤下真的错误也看不见了）。
///
/// 用 `if` 而不是动态级别的事件：`tracing` 的 callsite 元数据要求级别是常量。
fn log_mpv_line(limiter: &mut LogLimiter, line: &crate::ffi::LogLine) {
    let (prefix, mpv_level, text) = (&line.prefix, &line.level, redact_secrets(&line.text));
    let level = log_level_for(mpv_level);
    let noisy = matches!(level, tracing::Level::ERROR | tracing::Level::WARN);
    if noisy {
        let admission = limiter.admit(prefix, Instant::now());
        if admission.reported_suppressed > 0 {
            warn!(
                target: "nova_playback_mpv",
                "{prefix}: 上一个 {window} 秒窗口已抑制 {count} 条同类日志（原文降到 debug）",
                window = MPV_LOG_WINDOW.as_secs(),
                count = admission.reported_suppressed
            );
        }
        if admission.first_suppressed {
            warn!(
                target: "nova_playback_mpv",
                "{prefix}: 同类日志超过 {burst} 条 / {window} 秒，后续降级为 debug（原文不丢，调低 log_level 可看）",
                burst = MPV_LOG_BURST,
                window = MPV_LOG_WINDOW.as_secs()
            );
        }
        if !admission.emit {
            debug!(
                target: "nova_playback_mpv",
                "{} {} {}",
                prefix,
                mpv_level,
                text
            );
            return;
        }
    }
    if level == tracing::Level::ERROR {
        tracing::error!(
            target: "nova_playback_mpv",
            "{} {} {}",
            prefix,
            mpv_level,
            text
        );
    } else if level == tracing::Level::WARN {
        warn!(
            target: "nova_playback_mpv",
            "{} {} {}",
            prefix,
            mpv_level,
            text
        );
    } else if level == tracing::Level::DEBUG {
        debug!(
            target: "nova_playback_mpv",
            "{} {} {}",
            prefix,
            mpv_level,
            text
        );
    } else {
        tracing::trace!(
            target: "nova_playback_mpv",
            "{} {} {}",
            prefix,
            mpv_level,
            text
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 控制层显隐 → 下发给 mpv 的字幕位置属性。
    ///
    /// 隐藏时必须回到原位（`sub-pos=100`），可见时必须真的抬高，且只能是 `sub-pos`——
    /// 真实渲染实测 `sub-margin-y` / `sub-margin-y-offset` / `sub-ass-force-margins`
    /// 对 ASS 字幕**完全无效**（本机 6489 就是 ASS，字幕因此一直被控制层盖住）。
    #[test]
    fn subtitle_lift_maps_to_sub_pos_and_returns_home() {
        assert_eq!(SUBTITLE_POS_PROPERTY, "sub-pos");
        // 控制层隐藏：回原位。
        assert_eq!(subtitle_pos(0), 100);
        // 控制层可见：画面高度的百分比（`nova-app` 已把像素换算成画面百分比）。
        assert_eq!(subtitle_pos(35), 65);
        // 矮窗口（800×600 + 16:9 letterbox）需要 42%，不能被 40% 截掉，
        // 否则字幕又差 2% × 450 ≈ 9px，正好压在标题行上（实测间距只剩
        // “安全间距 − 9px”）。
        assert_eq!(subtitle_pos(42), 58);
        // 异常值不越界：负数当 0，过大夹到上限。
        assert_eq!(subtitle_pos(-5), 100);
        assert_eq!(
            subtitle_pos(999),
            SUBTITLE_POS_HOME - SUBTITLE_LIFT_MAX_PERCENT
        );
        assert!(subtitle_pos(999) > 0, "不能把字幕推到画面上边缘以外");
    }

    /// 回归（复审 🟡1）：播完 → 拖回中段（`Command::Seek`）→ 再到片尾，必须**再报一次**
    /// `Ended`。
    ///
    /// 旧实现只在观察到 `eof-reached=false` 时才清「已报过」，完全依赖 mpv 的内部时序；
    /// 拖动后 mpv 不保证送这个翻转，于是第二次播到片尾不再产生 `Ended`，界面卡在
    /// “播放中”（体检 R8-B3）。现在 seek 分支**无条件**清标记。
    #[test]
    fn seek_after_end_makes_the_next_end_report_again() {
        let mut ended = EndedGuard::default();
        // 第一次自然播完：`eof-reached=true`（keep-open 下 mpv 只送这条）报一次。
        assert!(ended.on_eof_observed(true), "第一次到片尾必须报 Ended");
        // 同一次片尾的重复观察：不能重复报。
        assert!(!ended.on_eof_observed(true), "同一次片尾只报一次");

        // 播完后往回拖：清标记（不依赖 `eof-reached=false`）。
        ended.after_seek();
        // mpv 的 seek 生效（`playback-restart`），此刻 `eof-reached` 已经是 false。
        ended.on_playback_restart(Some(false));
        assert!(
            ended.on_eof_observed(true),
            "拖回中段后第二次到片尾必须再报 Ended"
        );
        assert!(!ended.on_eof_observed(true), "第二次片尾也只报一次");
    }

    /// 回归（复审 🔴）：片尾 → **旧** `eof-reached=true` 在 seek 之后才被处理 → 不许误报。
    ///
    /// worker 主循环先处理命令再处理事件：用户往回拖时，seek 之前产生的
    /// `eof-reached=true` 还在 mpv 的事件队列里，`after_seek` 把“已报过”清零之后才轮到
    /// 它，修复前会立刻报第二次 `Ended`——界面把状态钉成 `Ended`、位置钉到时长，
    /// 引擎其实还在播，这时按 `Enter` 会从 0 重播，位置就丢了。
    #[test]
    fn stale_eof_after_seek_does_not_report_again() {
        let mut ended = EndedGuard::default();
        assert!(ended.on_eof_observed(true), "第一次到片尾报 Ended");

        // 用户往回拖：命令先于旧事件被处理。
        ended.after_seek();
        assert!(
            !ended.on_eof_observed(true),
            "seek 之前产生的 eof-reached=true 不能再报一次 Ended"
        );

        // seek 生效：旧观察的“丢弃”结束，第二次播到片尾要正常报。
        ended.on_playback_restart(Some(false));
        assert!(ended.on_eof_observed(true), "第二次到片尾必须报 Ended");
    }

    /// 回归（复审 🔴）：片尾后**连着**拖两次，中间那次 seek 不能把“丢旧观察”清掉。
    ///
    /// `after_seek` 以前是 `stale_eof = self.reported`：第一次拖完 `reported` 已清零，
    /// 紧接着的第二次拖就会把 `stale_eof` 覆盖成 `false`。队列里更早的
    /// `eof-reached=true` 于是被当成新片尾，误报第二次 `Ended`（对话：片尾后立刻拖动）。
    #[test]
    fn two_seeks_after_end_still_swallow_the_stale_eof() {
        let mut ended = EndedGuard::default();
        assert!(ended.on_eof_observed(true), "第一次到片尾报 Ended");

        // 片尾后连着拖两次（第二次时 `reported` 已经是 false）。
        ended.after_seek();
        ended.after_seek();

        assert!(
            !ended.on_eof_observed(true),
            "两次 seek 之后，seek 之前产生的 eof-reached=true 仍不能再报 Ended"
        );

        // 两次 seek 都生效之后，真的播到片尾仍然要报。
        ended.on_playback_restart(Some(false));
        assert!(ended.on_eof_observed(true), "之后真的到片尾必须报 Ended");
        assert!(!ended.on_eof_observed(true), "同一次片尾只报一次");
    }

    /// `eof-reached=false` 这条补充路径保留：不看 seek / `playback-restart` 也能重新上报。
    #[test]
    fn eof_not_reached_still_clears_the_reported_flag() {
        let mut ended = EndedGuard::default();
        assert!(ended.on_eof_observed(true));
        // 同一文件又能播了（mpv 主动送 `eof-reached=false`）：下一次片尾要报。
        assert!(!ended.on_eof_observed(false));
        assert!(ended.on_eof_observed(true));
        // `eof-reached=true` 不清标记：它就是“已经播完”本身。
        assert!(!ended.on_eof_observed(true));
    }

    /// 普通播放中的拖动不冒“旧观察”风险（那时 `reported` 是 false）：拖完直接播到片尾
    /// 仍然要报 `Ended`，不能因为 seek 而少报一次。
    #[test]
    fn seek_before_any_end_does_not_swallow_the_first_end() {
        let mut ended = EndedGuard::default();
        ended.after_seek();
        assert!(
            ended.on_eof_observed(true),
            "拖动后第一次到片尾也要报 Ended"
        );
    }

    /// `end-file(eof)`（`keep-open=no`、或外部 stop 的路径）：这是新的一次播完，
    /// 不受 seek 旧观察标记影响；同一次片尾的 `eof-reached=true` 依然只报一次。
    #[test]
    fn end_file_reports_once_and_clears_the_stale_flag() {
        let mut ended = EndedGuard::default();
        // 上一次片尾（`keep-open=yes` 下由 `eof-reached` 报），然后用户往回拖。
        assert!(ended.on_eof_observed(true));
        ended.after_seek();
        // 新的 `end-file(eof)`（例如用户把 `keep-open` 设成 `no`）：旧观察标记不能
        // 把它吞掉。
        assert!(ended.on_end_file_eof(), "新的 end-file(eof) 必须报 Ended");
        assert!(
            !ended.on_eof_observed(true),
            "同一次片尾的 eof-reached 不重复"
        );
        assert!(!ended.on_end_file_eof(), "同一次 end-file 不重复");
    }

    /// 回归：**旧的** `eof-reached=true` 排在 `playback-restart` **之后**时，restart 不能
    /// 把“旧观察要吞掉”清掉。
    ///
    /// 以前 `on_playback_restart` 无条件 `stale_eof = false`：`keep-open` 下 restart 与
    /// `eof-reached=false` 的先后由 mpv 决定，那一瞬间 `eof-reached` 还停在 `true`，队列里
    /// 旧的 `true` 于是被当成一次新片尾，误报第二次 `Ended`。现在只有 restart 时
    /// `eof-reached` 已经是 `false` 才清；否则等后续的 `eof-reached=false`（或 `end-file`）。
    #[test]
    fn restart_while_eof_is_still_reached_keeps_swallowing_the_stale_eof() {
        let mut ended = EndedGuard::default();
        assert!(ended.on_eof_observed(true), "第一次到片尾报 Ended");

        // 播完往回拖，mpv 报 `playback-restart`，但 `eof-reached` 这一瞬还是 true
        // （读不到属性也一样按“还不知道”处理）。
        ended.after_seek();
        ended.on_playback_restart(Some(true));

        // 排队的旧观察：不能报。
        assert!(
            !ended.on_eof_observed(true),
            "restart 之后到的旧 eof-reached=true 不能变成第二次 Ended"
        );
        // 播放继续，mpv 把属性翻成 false：标记这才清掉。
        assert!(!ended.on_eof_observed(false));
        // 真的再播到片尾：要报第二次 Ended（不能因为吞旧观察而漏报）。
        assert!(ended.on_eof_observed(true), "第二次真的到片尾必须报 Ended");
        assert!(!ended.on_eof_observed(true), "同一次片尾只报一次");

        // 读不到属性（`None`）时同样保守：先在 restart 之后到的旧观察仍然吞掉。
        let mut unknown = EndedGuard::default();
        assert!(unknown.on_eof_observed(true));
        unknown.after_seek();
        unknown.on_playback_restart(None);
        assert!(!unknown.on_eof_observed(true), "不知道就别当成新片尾");
        assert!(!unknown.on_eof_observed(false));
        assert!(unknown.on_eof_observed(true), "之后真的到片尾必须报 Ended");
    }

    /// restart 时 `eof-reached` **已经**是 `false`（seek 真的离开了片尾）：立即清，
    /// 不必再等一条 `eof-reached=false`，否则第二次播到片尾会漏报。
    #[test]
    fn restart_after_eof_is_cleared_drops_the_stale_flag_right_away() {
        let mut ended = EndedGuard::default();
        assert!(ended.on_eof_observed(true));
        ended.after_seek();
        assert!(
            !ended.on_eof_observed(true),
            "seek 之前产生的观察仍然要吞掉"
        );
        ended.on_playback_restart(Some(false));
        assert!(
            ended.on_eof_observed(true),
            "restart 时 eof-reached 已是 false：下一次片尾要报"
        );
    }

    /// 复审 🟡1：`Command::Seek` **不清**共享的 `eof` / `eof_position`。
    ///
    /// 拖到 100%（= 元数据时长）时 mpv 的 `eof-reached` 一直是 `true`，seek 到时长不会
    /// 让它翻转、也就不会再有属性通知；元数据时长偏长时 `time-pos` 又回到**真实**片尾
    /// （小于时长）。清了这份记账，位置守卫没有可比的位置，按播放就什么都不发生。
    /// 拖回中段不需要清：位置守卫（`Player::engine_at_eof`）看位置不再贴着记下的片尾
    /// 就不算片尾。
    #[test]
    fn seek_keeps_the_shared_eof_so_the_position_guard_still_works() {
        let shared = Mutex::new(SharedState::new("auto".to_string()));
        let mut ended = EndedGuard::default();
        assert!(
            apply_eof_observation(&shared, &mut ended, true, true, Some(120.0)),
            "file-loaded 之后的 eof 观察要落地"
        );
        assert!(lock_shared_state(&shared).eof);
        assert_eq!(
            lock_shared_state(&shared).eof_position,
            Some(Duration::from_secs(120))
        );

        // `Command::Seek` 分支做的同一件事。
        begin_seek(&mut ended);

        let shared = lock_shared_state(&shared);
        assert!(
            shared.eof,
            "seek 不清 eof：mpv 到片尾后一直是 true，seek 到时长不会再发通知"
        );
        assert_eq!(
            shared.eof_position,
            Some(Duration::from_secs(120)),
            "片尾位置要留着：位置守卫靠它区分“拖回中段”与“拖到 100%”"
        );
        assert!(!ended.reported, "“已报过片尾”仍要清零");
    }

    /// `log_tail` 的行必须带 mpv 的 prefix：错误分类靠它区分“真正拿流的请求”
    /// （`curl`）与别的模块（`ytdl_hook` 的 403 不能盖掉 curl 的 526）。
    /// 同一步里保留脱敏（直链 / 令牌不进缓冲区）。
    #[test]
    fn log_tail_lines_carry_their_prefix_and_stay_redacted() {
        let line = crate::ffi::LogLine {
            prefix: "curl".to_owned(),
            level: "error".to_owned(),
            text: "HTTP error 526".to_owned(),
        };
        assert_eq!(log_tail_line(&line), "[error] curl: HTTP error 526");

        let leaky = crate::ffi::LogLine {
            prefix: "stream".to_owned(),
            level: "error".to_owned(),
            text: "Failed to open http://192.168.1.9:8096/videos/1/stream?api_key=SECRET"
                .to_owned(),
        };
        let text = log_tail_line(&leaky);
        assert!(text.starts_with("[error] stream: Failed to open"), "{text}");
        assert!(!text.contains("SECRET"), "{text}");
        assert!(!text.contains("192.168"), "{text}");
    }

    /// 复审 🟡4：同一个 prefix 的 mpv `error` / `warn` 原文要限流。
    ///
    /// 一次 TrueHD 解码失败 / 一次网络抖动会每几十毫秒送一条同 prefix 的 error，
    /// 默认 `warn` 过滤下整屏都是同一句话。修复前每条都按 `warn!` 写出（不抹删），
    /// 这里用注入的 `now` 验证：额度内照写，超出降级（调用方写 `debug`，原文不丢），
    /// 窗口滑动时报告上一个窗口抑制了多少条，不同 prefix 互不影响。
    #[test]
    fn mpv_log_limiter_caps_one_prefix_per_window_and_reports_the_suppressed_count() {
        let mut limiter = LogLimiter::default();
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);

        // 额度内的前 N 条照写，且没有抑制可报。
        for index in 0..MPV_LOG_BURST {
            let admission = limiter.admit("ffmpeg/audio", at(u64::from(index)));
            assert!(admission.emit, "第 {index} 条仍在额度内");
            assert!(!admission.first_suppressed);
            assert_eq!(admission.reported_suppressed, 0);
        }

        // 超出：降为 debug，第一次被抑制时提示一次，之后不重复。
        let over = limiter.admit("ffmpeg/audio", at(10));
        assert!(!over.emit, "超出额度要降级为 debug");
        assert!(over.first_suppressed, "第一次抑制要提示一次");
        let again = limiter.admit("ffmpeg/audio", at(20));
        assert!(!again.emit);
        assert!(!again.first_suppressed, "同窗口内不重复提示");

        // 别的 prefix 不受影响（字幕 / 网络同时出声时不能互相挤掉）。
        assert!(
            limiter.admit("cplayer", at(21)).emit,
            "另一个 prefix 有自己的额度"
        );

        // 窗口滑动：配额恢复，并报告上一个窗口抑制了多少条。
        let next = limiter.admit(
            "ffmpeg/audio",
            start + MPV_LOG_WINDOW + Duration::from_millis(1),
        );
        assert!(next.emit, "新窗口的额度要恢复");
        assert_eq!(next.reported_suppressed, 2, "要报告上一个窗口被抑制的条数");
        // 汇总只报一次（同一个新窗口内不再重复报旧窗口）。
        let following = limiter.admit(
            "ffmpeg/audio",
            start + MPV_LOG_WINDOW + Duration::from_millis(2),
        );
        assert_eq!(following.reported_suppressed, 0);
    }

    /// 复审 🟡1：`last_time_pos == None` 时，片尾观察要用**实时读**到的位置。
    ///
    /// 换片 / 刚 `file-loaded` 时上一拍的位置是空的。修复前直接把 `None` 交给
    /// `apply_eof_observation`，`shared.eof_position` 永久是 `None`，宿主只剩
    /// “位置 ≥ 时长 90%”的粗判（或更早的“只看 eof-reached”，那就把中途暂停当成
    /// 片尾）。这里用 fake 闭包验证：缺了才读、读到了就用、读不到才留 `None`。
    #[test]
    fn eof_observation_reads_time_pos_live_when_last_is_missing() {
        let calls = std::cell::Cell::new(0_u32);
        let read = || {
            calls.set(calls.get() + 1);
            Some(41.5)
        };
        assert_eq!(eof_observation_position(None, read), Some(41.5));
        assert_eq!(calls.get(), 1, "位置缺失时必须实时读一次");

        // 上一拍有读数就不再多读（250ms 一拍，不必每次都分配一次属性读取）。
        let calls = std::cell::Cell::new(0_u32);
        let read = || {
            calls.set(calls.get() + 1);
            Some(99.0)
        };
        assert_eq!(eof_observation_position(Some(41.5), read), Some(41.5));
        assert_eq!(calls.get(), 0, "有上一拍读数时不应实时读");

        // 实时也读不到（极少见）：保持 `None`，不拿未知读数编一个位置。
        assert_eq!(eof_observation_position(None, || None), None);

        // 读到的位置真的落进共享状态（宿主的位置守卫就靠它）。
        let shared = Mutex::new(SharedState::new("auto".to_string()));
        let mut ended = EndedGuard::default();
        let position = eof_observation_position(None, || Some(120.0));
        assert!(apply_eof_observation(
            &shared, &mut ended, true, true, position
        ));
        assert_eq!(
            lock_shared_state(&shared).eof_position,
            Some(Duration::from_secs(120)),
            "补读到的位置要写进 eof_position"
        );
    }

    /// 复审 💡5：过期的 `eof-reached=true`（seek 之前产生、seek 之后才被处理到）
    /// **不写**共享状态。
    ///
    /// 写在过滤之前的旧观察即使被 [`EndedGuard`] 吞掉，也已经把 `shared.eof` 写回
    /// `true`；这时 `time-pos` 未知 → `eof_position` 是 `None`，界面
    /// （`Player::engine_at_eof`）在 `None` 上退回“只看 `eof-reached`”，刚拖走的位置
    /// 又被当成片尾。
    #[test]
    fn stale_eof_observation_does_not_rewrite_the_shared_state() {
        let shared = Mutex::new(SharedState::new("auto".to_string()));
        let mut ended = EndedGuard::default();
        // 播到片尾并报过 `Ended`（这一拍的 `time-pos` 未知 → 片尾位置是 `None`）。
        assert!(apply_eof_observation(&shared, &mut ended, true, true, None));
        assert!(lock_shared_state(&shared).eof);
        assert_eq!(lock_shared_state(&shared).eof_position, None);

        // 用户拖回中段：旧观察标记设上，`eof-reached=false` 还没到。
        begin_seek(&mut ended);

        // 队列里排着的旧 `eof-reached=true`：既不再报 `Ended`，也不写共享状态。
        assert!(
            !apply_eof_observation(&shared, &mut ended, true, true, Some(60.0)),
            "过期的 eof=true 不能再报一次 Ended"
        );
        assert_eq!(
            lock_shared_state(&shared).eof_position,
            None,
            "过期观察不能写共享状态：片尾位置会被写成错的读数"
        );
    }

    /// 复审 🟡3：换片时旧文件迟到的 `eof-reached=true` 观察（新文件还没 `file-loaded`）
    /// 不能把新会话的共享状态写成“已到片尾”。
    #[test]
    fn late_eof_observation_from_the_previous_file_does_not_mark_the_new_one() {
        let shared = Mutex::new(SharedState::new("auto".to_string()));
        let mut ended = EndedGuard::default();
        assert!(apply_eof_observation(
            &shared,
            &mut ended,
            true,
            true,
            Some(120.0)
        ));

        // 换片：`open` 清掉旧状态（守卫也一并重置），`file-loaded` 还没到。
        lock_shared_state(&shared).begin_open();
        ended = EndedGuard::default();
        assert!(!lock_shared_state(&shared).eof);
        assert!(
            !apply_eof_observation(&shared, &mut ended, false, true, Some(120.0)),
            "file-loaded 之前的 eof 观察属于上一部片子，要丢弃"
        );
        assert!(
            !lock_shared_state(&shared).eof,
            "新会话不能被旧文件的 eof 观察判成片尾"
        );
        assert_eq!(lock_shared_state(&shared).eof_position, None);

        // 新文件自己播到片尾：照常认，并记下它自己的片尾位置。
        assert!(apply_eof_observation(
            &shared,
            &mut ended,
            true,
            true,
            Some(60.0)
        ));
        assert!(lock_shared_state(&shared).eof);
        assert_eq!(
            lock_shared_state(&shared).eof_position,
            Some(Duration::from_secs(60))
        );
    }

    /// 回归：`eof-reached` 的**属性通知**可能丢（mpv 漏发 `eof-reached=false`）。
    ///
    /// `stale_eof` 以前只会在“观察到 `eof-reached=false`”或“新的 `end-file`”时清掉，
    /// 而 `poll_properties` 不采样 `eof-reached`：一旦那条通知丢失，`stale_eof` 一辈子为真，
    /// 之后真的播到片尾时 `Ended` 被当成旧观察吞掉，界面永远停在“播放中”。
    /// 现在轮询每拍实时读一次（[`apply_polled_eof`]），**读到 `false`** 就清标记。
    #[test]
    fn polled_eof_false_clears_the_stale_flag_so_the_next_end_reports() {
        let shared = Mutex::new(SharedState::new("auto".to_string()));
        let mut ended = EndedGuard::default();
        // 播到片尾并报过 Ended（`keep-open` 下由 `eof-reached=true` 报）。
        assert!(apply_eof_observation(
            &shared,
            &mut ended,
            true,
            true,
            Some(120.0)
        ));

        // 用户拖回中段：旧观察要吞掉，而 `eof-reached=false` 这条通知丢了。
        begin_seek(&mut ended);
        assert!(ended.stale_eof, "用例前提：seek 之后旧观察要吞掉");

        // 轮询读到 `false`（seek 真的生效了）：标记必须清掉，取消“已到片尾”。
        apply_polled_eof(&shared, &mut ended, true, Some(false), None, None);
        assert!(
            !ended.stale_eof,
            "轮询读到 eof-reached=false 必须清掉 stale_eof"
        );
        assert!(!lock_shared_state(&shared).eof);

        // 之后真的播到片尾（属性观察那条路）：必须报 Ended，且仍然只报一次。
        assert!(
            apply_eof_observation(&shared, &mut ended, true, true, Some(300.0)),
            "stale 清掉之后，真的播到片尾必须报 Ended"
        );
        assert!(
            !apply_eof_observation(&shared, &mut ended, true, true, Some(300.0)),
            "EndedGuard 去重：同一次片尾只报一次"
        );
    }

    /// 回归（backlog）：`keep-open` 下片尾**只有** `eof-reached` 属性、没有 `end-file`，
    /// 那条属性通知万一漏发（理论上可能，没法在真机上稳定复现），轮询必须能补报这一次
    /// `Ended`——但只在同一拍的位置守卫成立时（`time_pos + 一帧 >= duration`）。
    ///
    /// 修复前轮询只处理 `false`，`true` 一律丢掉：属性通知丢失后界面永远停在“播放中”。
    #[test]
    fn polled_eof_true_at_the_end_reports_the_missed_end() {
        let shared = Mutex::new(SharedState::new("auto".to_string()));
        let mut ended = EndedGuard::default();
        // 真实读数（真机 R9-C5）：位置比时长少 1ms。
        assert!(
            apply_polled_eof(
                &shared,
                &mut ended,
                true,
                Some(true),
                Some(120.0),
                Some(120.001)
            ),
            "位置贴着时长时轮询读到 true 必须补报 Ended（属性通知可能已经丢了）"
        );
        assert_eq!(
            lock_shared_state(&shared).eof_position,
            Some(Duration::from_secs(120)),
            "片尾位置写这一拍实时读到的位置"
        );
        assert!(lock_shared_state(&shared).eof);

        // 停在片尾继续轮询：EndedGuard 去重，共享状态不动。
        assert!(!apply_polled_eof(
            &shared,
            &mut ended,
            true,
            Some(true),
            Some(120.0),
            Some(120.001)
        ));
        assert_eq!(
            lock_shared_state(&shared).eof_position,
            Some(Duration::from_secs(120))
        );
    }

    /// 拖回中段后 mpv 的 `eof-reached=true` 可能还要好几秒才翻成 `false`：这时轮询读到
    /// `true` 也不能报 `Ended`（位置离 `duration` 很远），并且不能改写片尾位置。
    #[test]
    fn polled_eof_true_away_from_the_end_does_not_report() {
        let shared = Mutex::new(SharedState::new("auto".to_string()));
        let mut ended = EndedGuard::default();
        assert!(!apply_polled_eof(
            &shared,
            &mut ended,
            true,
            Some(true),
            Some(60.0),
            Some(120.0)
        ));
        assert!(!ended.reported, "拖回中段不能算片尾");
        assert!(
            !lock_shared_state(&shared).eof,
            "守備不成立时不能写“已到片尾”"
        );
        assert_eq!(lock_shared_state(&shared).eof_position, None);

        // 片尾之后往回拖（`stale_eof` 已置位）：即使位置又贴回片尾，旧观察也要吞掉。
        assert!(apply_eof_observation(
            &shared,
            &mut ended,
            true,
            true,
            Some(120.0)
        ));
        begin_seek(&mut ended);
        assert!(!apply_polled_eof(
            &shared,
            &mut ended,
            true,
            Some(true),
            Some(120.0),
            Some(120.0)
        ));
        assert!(ended.stale_eof, "轮询读到 true 不能清掉 stale_eof");
        assert_eq!(
            lock_shared_state(&shared).eof_position,
            Some(Duration::from_secs(120)),
            "过期的 true 不能改写片尾位置"
        );
    }

    /// 暂停在片尾前 1 秒：位置守卫不成立，不能报 `Ended`。
    #[test]
    fn polled_eof_true_paused_one_second_before_the_end_does_not_report() {
        let shared = Mutex::new(SharedState::new("auto".to_string()));
        let mut ended = EndedGuard::default();
        assert!(!apply_polled_eof(
            &shared,
            &mut ended,
            true,
            Some(true),
            Some(119.0),
            Some(120.0)
        ));
        assert!(!ended.reported, "片尾前 1 秒的暂停不能被当成播完");
        assert_eq!(lock_shared_state(&shared).eof_position, None);
    }

    /// 位置守卫的采样只在 `eof-reached == Some(true)` 时读 `time-pos` / `duration`。
    ///
    /// 轮询是 250ms 一拍：没到片尾（`false` / 读不到）时这两次 `get_string` 全是白花
    /// （分配 + `mpv_free`），而 `poll_properties` 还有别的活要干。修复前每拍都读。
    #[test]
    fn eof_guard_reads_the_position_only_when_mpv_reports_the_end() {
        use std::cell::Cell;

        for eof_now in [None, Some(false)] {
            let reads = Cell::new(0_u32);
            let (time_pos, duration) = eof_guard_samples(
                eof_now,
                || {
                    reads.set(reads.get() + 1);
                    Some(120.0)
                },
                || {
                    reads.set(reads.get() + 1);
                    Some(121.0)
                },
            );
            assert_eq!((time_pos, duration), (None, None));
            assert_eq!(
                reads.get(),
                0,
                "eof_now={eof_now:?} 时不能读 time-pos / duration"
            );
        }

        let reads = Cell::new(0_u32);
        let (time_pos, duration) = eof_guard_samples(
            Some(true),
            || {
                reads.set(reads.get() + 1);
                Some(120.0)
            },
            || {
                reads.set(reads.get() + 1);
                Some(121.0)
            },
        );
        assert_eq!((time_pos, duration), (Some(120.0), Some(121.0)));
        assert_eq!(reads.get(), 2, "读到片尾时两个值都要读（位置守卫要用）");
    }

    /// 读不到这一拍的 `time-pos` / `duration` 时，轮询的 `true` 一律不落地：
    /// 没有位置守卫就没有“位置正确优先”这个前提。
    #[test]
    fn polled_eof_true_without_a_position_reading_does_nothing() {
        let shared = Mutex::new(SharedState::new("auto".to_string()));
        let mut ended = EndedGuard::default();
        assert!(!apply_polled_eof(
            &shared,
            &mut ended,
            true,
            Some(true),
            None,
            Some(120.0)
        ));
        assert!(!apply_polled_eof(
            &shared,
            &mut ended,
            true,
            Some(true),
            Some(120.0),
            None
        ));
        assert!(!apply_polled_eof(
            &shared,
            &mut ended,
            true,
            Some(true),
            Some(120.0),
            Some(0.0)
        ));
        assert!(!ended.reported);
        assert_eq!(lock_shared_state(&shared).eof_position, None);
    }

    /// 回归（复审 🔴）：`FileLoaded` 的顺序是“播种 `time-pos` → `handle_eof` →
    /// `poll_properties`”。极短文件在这里第一次读到 `eof-reached=true` 时，`time-pos`
    /// 已经播种好，`eof_position` 必须是 `Some`——否则位置守卫（`Player::engine_at_eof`）
    /// 永久失效：`reported` 已置位，后面再也补不上。
    #[test]
    fn file_loaded_order_keeps_the_eof_position() {
        let shared = Mutex::new(SharedState::new("auto".to_string()));
        let mut ended = EndedGuard::default();
        // `FileLoaded` 的顺序：播种 `time-pos`（0.2s 片源刚播完）→ eof 处理 → 轮询。
        // 这一步现在就能读到 `eof-reached=true`（极短文件的事件顺序会颠倒）。
        assert!(
            handle_file_loaded_eof(&shared, &mut ended, true, Some(0.2), Some(true), Some(0.2)),
            "FileLoaded 播种之后读到 true 必须报 Ended"
        );
        assert_eq!(
            lock_shared_state(&shared).eof_position,
            Some(Duration::from_millis(200)),
            "极短文件的 eof_position 不能是 None（位置守卫靠它）"
        );
        // 紧跟的一次 `poll_properties` 读到同一个 `true`：去重，不动共享状态。
        apply_polled_eof(&shared, &mut ended, true, Some(true), Some(0.2), Some(0.2));
        assert_eq!(
            lock_shared_state(&shared).eof_position,
            Some(Duration::from_millis(200))
        );
        assert!(lock_shared_state(&shared).eof);
        assert!(ended.reported);
        // `file-loaded` 之前（`loaded=false`）什么都不落地。
        let mut fresh = EndedGuard::default();
        assert!(!handle_file_loaded_eof(
            &shared,
            &mut fresh,
            false,
            Some(0.2),
            Some(true),
            Some(0.2)
        ));
        assert!(!fresh.reported);
    }

    /// 轮询读不到 `eof-reached`（三态里的 `None`）时**不清**标记：不能拿一份未知读数
    /// 当成 `false`，那会在 `eof-reached` 真的还停在 `true` 时把队列里的旧观察放过去。
    #[test]
    fn polled_eof_read_failure_keeps_the_stale_flag() {
        let shared = Mutex::new(SharedState::new("auto".to_string()));
        let mut ended = EndedGuard::default();
        assert!(apply_eof_observation(
            &shared,
            &mut ended,
            true,
            true,
            Some(60.0)
        ));
        begin_seek(&mut ended);

        apply_polled_eof(&shared, &mut ended, true, None, None, None);
        assert!(
            ended.stale_eof,
            "读不到 eof-reached 不能当成 false 去清标记"
        );
        assert!(
            !apply_eof_observation(&shared, &mut ended, true, true, Some(60.0)),
            "读不到之后的旧观察仍然要吞掉"
        );
        assert_eq!(
            lock_shared_state(&shared).eof_position,
            Some(Duration::from_secs(60)),
            "轮询没读到东西时不能改写共享状态"
        );
    }

    #[test]
    fn headers_escape_commas_and_avoid_spaces() {
        let joined = join_http_headers(&[
            (
                "Authorization".to_string(),
                "MediaBrowser Client=\"Nova\", Device=\"pc\", Token=\"abc\"".to_string(),
            ),
            ("X-Other".to_string(), "1".to_string()),
        ]);
        assert_eq!(
            joined,
            "Authorization: MediaBrowser Client=\"Nova\"\\, Device=\"pc\"\\, Token=\"abc\",X-Other: 1"
        );
        // 值里的逗号必须转义，否则 mpv 会把后面的头折成续行。
        assert_eq!(joined.matches("\\,").count(), 2, "{joined}");
        assert_eq!(join_http_headers(&[]), "");
    }

    /// 字节进展窗口：首个读数只建基线，严格上涨才上报；同值 / `None` / 回退不算。
    #[test]
    fn stream_progress_reports_only_strict_growth_within_one_open() {
        let mut progress = StreamProgress::default();
        assert_eq!(progress.observe(Some(1_000)), None, "start-file 之前不采样");

        progress.begin();
        assert_eq!(progress.observe(Some(1_000)), None, "首个读数只当基线");
        assert_eq!(progress.observe(Some(1_000)), None, "同值不是进展");
        assert_eq!(progress.observe(None), None, "读不到不是进展");
        assert_eq!(progress.observe(Some(2_000)), Some(2_000), "上涨才上报");
        assert_eq!(progress.observe(Some(1_500)), None, "回退（seek）不算");
        assert_eq!(progress.observe(Some(2_000)), None, "回到旧值也不算");
        assert_eq!(progress.observe(Some(2_500)), Some(2_500));
    }

    /// 新的一次打开必须重新建基线：上一部片子的高位不能把本片的低位进展吞掉，
    /// 旧窗口也不能在 `open` 之后继续算。
    #[test]
    fn a_new_open_starts_from_a_fresh_byte_baseline() {
        let mut progress = StreamProgress::default();
        progress.begin();
        assert_eq!(progress.observe(Some(8_000_000)), None);
        assert_eq!(progress.observe(Some(9_000_000)), Some(9_000_000));

        progress.reset();
        assert_eq!(
            progress.observe(Some(9_500_000)),
            None,
            "open 之后、start-file 之前读到的只能是上一部的陈旧值"
        );

        progress.begin();
        assert_eq!(
            progress.observe(Some(64 * 1024)),
            None,
            "新片自己重新建基线"
        );
        assert_eq!(
            progress.observe(Some(128 * 1024)),
            Some(128 * 1024),
            "新片低位上涨也是真进展，不能被上一部的高位压住"
        );

        progress.rebase();
        assert_eq!(progress.observe(Some(40_000)), None, "seek 后重新取基线");
        assert_eq!(progress.observe(Some(44_000)), Some(44_000));
    }

    /// 网络看门狗的计时判据（复审 🔴1）。
    ///
    /// 修复前只有「`stream-pos` 不动 + `time-pos` 不动」，缓存读满 / 暂停后消耗缓存 /
    /// HLS 分段 / 外挂字幕慢请求都会被误判成 Network。现在只在**真的在等数据**时计时。
    fn playing() -> StallSignals {
        StallSignals {
            loaded: true,
            has_first_frame: true,
            paused_for_cache: false,
            cache_full: false,
            paused: false,
            eof: false,
        }
    }

    #[test]
    fn cache_full_never_times_out() {
        // 快线路上缓存读满：mpv 本来就不读流，`stream-pos` 不动不是网络故障。
        let signals = StallSignals {
            cache_full: true,
            ..playing()
        };
        assert!(!signals.waiting_for_data());
        assert!(!network_stall_due(signals, Duration::from_secs(60)));
        // 读满 + 还没出首帧（罕见，但同样不能判死）。
        let signals = StallSignals {
            cache_full: true,
            has_first_frame: false,
            ..playing()
        };
        assert!(!network_stall_due(signals, Duration::from_secs(60)));
    }

    #[test]
    fn paused_for_cache_times_out_after_the_window() {
        let signals = StallSignals {
            paused_for_cache: true,
            ..playing()
        };
        assert!(signals.waiting_for_data());
        assert!(!network_stall_due(
            signals,
            NETWORK_STALL_LIMIT - Duration::from_millis(1)
        ));
        assert!(network_stall_due(signals, NETWORK_STALL_LIMIT));
    }

    /// 播放中（缓存里有数据、没在等）不计时：暂停后继续消耗缓存就是这种状态。
    #[test]
    fn playing_from_cache_is_not_a_network_stall() {
        let signals = playing();
        assert!(!signals.waiting_for_data());
        assert!(!network_stall_due(signals, Duration::from_secs(120)));
    }

    /// 起播阶段（还没 `file-loaded` / 还没出首帧）在等数据：服务端发完响应头就挂住时
    /// `paused-for-cache=false`、`cache-buffering-state=100`，只能靠这个分支抓。
    #[test]
    fn startup_stall_counts_as_waiting_for_data() {
        let not_loaded = StallSignals {
            loaded: false,
            has_first_frame: false,
            ..playing()
        };
        assert!(not_loaded.waiting_for_data());
        assert!(!network_stall_due(not_loaded, Duration::from_secs(10)));
        assert!(network_stall_due(not_loaded, Duration::from_secs(15)));

        // `file-loaded` 已到但没有画面（头部读完、解码不出帧）：同样在等。
        let loaded_no_frame = StallSignals {
            has_first_frame: false,
            ..playing()
        };
        assert!(loaded_no_frame.waiting_for_data());
        assert!(network_stall_due(loaded_no_frame, Duration::from_secs(15)));
    }

    /// 用户暂停 / 播完时 mpv 不读流是明确的意图，永远不计时。
    #[test]
    fn user_pause_and_eof_never_time_out() {
        for signals in [
            StallSignals {
                paused: true,
                ..playing()
            },
            StallSignals {
                eof: true,
                ..playing()
            },
        ] {
            assert!(!signals.waiting_for_data());
            assert!(!network_stall_due(signals, Duration::from_secs(600)));
        }
    }

    /// 网络看门狗报过之后必须关窗（复审 💡5）。
    ///
    /// 修复前“已报过”与“文件还活着”是两个各管各的 `bool`：报告之后 `file_active`
    /// 仍是 `true`，后面 `Session::tick` 的 15 秒兜底还会就同一次故障再判一次。
    #[test]
    fn a_reported_network_stall_closes_the_watch_window() {
        let mut watch = NetworkWatch::default();
        assert!(!watch.should_check(), "open 之前不判");
        watch.begin();
        assert!(watch.should_check(), "open 之后开窗");
        assert!(!watch.reported());

        watch.report();
        assert!(
            watch.reported(),
            "报告后要记住，吞掉 mpv 重复的 end-file 错误"
        );
        assert!(
            !watch.active,
            "报告即结束本次窗口：否则后续 Session::tick 兜底会再判一次"
        );
        assert!(!watch.should_check(), "同一窗口报过之后不再判");

        // 下一次 open 重新开窗。
        watch.begin();
        assert!(watch.should_check());
        assert!(!watch.reported(), "新窗口要清掉“已报过”");

        // end-file 之后、下一次 open 之前不判。
        watch.end();
        assert!(!watch.should_check());
    }

    /// 峰值速度只升不降、读不到时保留旧值、换片清零（复审 🟡3）。
    ///
    /// `cache-speed` 是 1 秒窗口的瞬时值：起播第一秒的小样本之后才爬到线路真实吞吐，
    /// 所以判定必须用峰值。修复前 `throughput_ok` 只看单次采样。
    #[test]
    fn peak_speed_keeps_the_maximum_across_samples() {
        let mut peak = None;
        update_peak(&mut peak, Some(120_000));
        assert_eq!(peak, Some(120_000), "第一次采样就是峰值");
        update_peak(&mut peak, Some(2_400_000));
        assert_eq!(peak, Some(2_400_000), "之后爬升要更新峰值");
        update_peak(&mut peak, None);
        assert_eq!(peak, Some(2_400_000), "读不到时不能把峰值清掉");
        update_peak(&mut peak, Some(900_000));
        assert_eq!(peak, Some(2_400_000), "峰值只升不降");

        let mut shared = SharedState::new("no".to_owned());
        update_peak(&mut shared.peak_cache_speed_bps, Some(2_400_000));
        shared.begin_open();
        assert_eq!(
            shared.peak_cache_speed_bps, None,
            "换片 / 新会话必须从 0 重新统计峰值"
        );
    }

    /// 缓存满的判据：源读到末尾，或缓存字节达到上限的 95%。
    #[test]
    fn cache_full_is_detected_from_demuxer_eof_or_the_limit() {
        assert!(cache_is_full(true, None, None), "读到源末尾就是满");
        assert!(!cache_is_full(false, None, None), "读不到不当成满");
        // 150 MiB 上限的 95% = 149.0 MiB。
        assert!(cache_is_full(
            false,
            Some(150 * 1024 * 1024),
            Some(150.0 * 1024.0 * 1024.0)
        ));
        assert!(!cache_is_full(
            false,
            Some(100 * 1024 * 1024),
            Some(150.0 * 1024.0 * 1024.0)
        ));
        assert!(!cache_is_full(false, Some(1 << 30), Some(0.0)));
        assert!(!cache_is_full(false, Some(1 << 30), Some(f64::NAN)));
    }

    /// mpv 日志级别映射：真实的解码 / 网络错误在默认日志（`warn` 过滤）里就要能看见。
    ///
    /// 修复前所有 mpv 日志一律 `debug!`，默认过滤下 mpv 的报错原文全被丢掉，
    /// 只剩 `end-file` 时的分类结论。
    #[test]
    fn mpv_log_levels_map_to_the_matching_tracing_level() {
        assert_eq!(log_level_for("fatal"), tracing::Level::ERROR);
        assert_eq!(log_level_for("error"), tracing::Level::WARN);
        assert_eq!(log_level_for("warn"), tracing::Level::WARN);
        // mpv 的字符串偶尔带空格 / 大小写不同。
        assert_eq!(log_level_for(" WARN "), tracing::Level::WARN);
        assert_eq!(log_level_for("info"), tracing::Level::DEBUG);
        for low in ["v", "debug", "trace", "unknown"] {
            assert_eq!(log_level_for(low), tracing::Level::TRACE, "{low}");
        }
        // 默认过滤是 `warn`：error 这条不能再降级，否则解码报错又看不见了。
        assert!(log_level_for("error") <= tracing::Level::WARN);
        assert!(log_level_for("fatal") <= tracing::Level::WARN);
    }
}
