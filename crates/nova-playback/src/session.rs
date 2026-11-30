// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 会话状态机（纯逻辑，无 I/O）。
//!
//! ```text
//! Idle → Opening → Playing ⇄ Paused
//!                     ↓
//!                  Buffering（回到进入前的 Playing / Paused）
//!                     ↓
//!                  Ended（位置固定为时长） / Failed（保留最后位置，可重试）
//! ```
//!
//! 两条硬规则：
//!
//! - **400 ms 转圈阈值**：[`Session::show_spinner`] 只在 `Opening` 持续满
//!   [`SPINNER_DELAY`] 后为真，避免黑底闪一下转圈。判断用的是注入的 [`Clock`]，
//!   所以测试推进 [`ManualClock`](crate::ManualClock) 就能精确验证边界。
//! - **15 秒卡死**：[`Session::tick`] 在"连续 [`STALL_TIMEOUT`] 没有任何引擎证据"
//!   时返回 [`PlaybackError::Stalled`] 并把状态置为 `Failed`。证据指位置变化、新帧、
//!   缓冲状态变化、丢帧报告，以及**首帧之前**同一次打开里 `stream-pos` 的严格增长
//!   （[`EngineEvent::BytesRead`]）——**本地插值不算**（[`Session::advance_position`] 不刷新计时器），
//!   否则进度条自己的估算会把真正的卡死掩盖掉。首帧之后字节进展也不再算证据：
//!   持续下载不能掩盖解码 / 渲染卡死。
//!
//! 缓冲期间不推进本地位置：缓冲中引擎给出的位置不写回，用户拖动 seek 例外（那是明确意图）。
//!
//! # 播完之后
//!
//! `Ended` 是「停在同一位置的暂停态」：位置固定为时长，但用户的操作仍然是明确的意图
//! —— [`Session::play`] / [`Session::toggle_pause`] 从头重播（位置回到 0），
//! [`Session::seek`] 跳到目标位置并回到 `Playing`（片尾拖动 = 从新位置继续播）。
//! 引擎侧这时仍停在 EOF（mpv `keep-open`），所以只发 `play` 不会重新出画：
//! 重播的调用方要么重开文件（`Player::begin(0, ..)`），要么先 seek 到 0 再 play。
//!
//! # 位置只属于"本次打开"
//!
//! `mpv` 在一个实例里复用（`loadfile replace`），切换文件的那一段时间里进程里还挂着
//! **上一部片子**：它仍会发出 `time-pos`（旧值、0、或 `end-file` 之前的最后位置）。
//! 这些读数如果在 `Opening`（实测最长 18s 的缓冲期）被接受，就会被当成 "本次打开的真实位置"
//! ——退出时按它提交，服务端续播点被写成别的片子的位置或 0（体检 R5-1）。
//!
//! 所以本状态机有一条硬门：**只有 `FirstFrame` 之后（= 本次打开真的出过画面）才接受引擎位置**，
//! 也只有那时候的位置才可以提交给服务端（[`Session::reportable_position`]）。

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::clock::Clock;
use crate::engine::{EngineDiagnostics, EngineEvent};
use crate::error::PlaybackError;
use crate::tracks::TrackSet;

/// `Opening` 持续多久之后才显示转圈。
pub const SPINNER_DELAY: Duration = Duration::from_millis(400);

/// 多久没有任何引擎证据就判定卡死（可重试）。
pub const STALL_TIMEOUT: Duration = Duration::from_secs(15);

/// 会话状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionState {
    /// 没有播放。
    Idle,
    /// 已发起打开、尚未出画。
    Opening,
    /// 播放中。
    Playing,
    /// 已暂停。
    Paused,
    /// 缓冲中（保留最后一帧）。
    Buffering,
    /// 播放到结尾。
    Ended,
    /// 失败（保留最后位置以便重试）。
    Failed,
}

impl SessionState {
    /// 是否处于"应该在动"的状态（卡死判定只覆盖这些）。
    pub fn is_active(self) -> bool {
        matches!(self, Self::Opening | Self::Playing | Self::Buffering)
    }

    /// 是否已经不会再自己前进（需要用户操作）。
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Idle | Self::Ended | Self::Failed)
    }

    /// 本地位置是否应该推进（只有真正播放时）。
    pub fn advances_position(self) -> bool {
        matches!(self, Self::Playing)
    }

    /// 界面是否需要显示转圈（`Opening` 由 400 ms 阈值再过滤）。
    pub fn needs_spinner(self) -> bool {
        matches!(self, Self::Opening | Self::Buffering)
    }
}

/// 一次播放会话的全部本地状态。
///
/// 不持有 `item_id` / `source_id`：打包 [`nova_core::PlaybackProgress`] 是调用方的事。
pub struct Session {
    clock: Arc<dyn Clock>,
    state: SessionState,
    position: Duration,
    duration: Option<Duration>,
    opening_since: Option<Instant>,
    last_activity: Option<Instant>,
    /// 本次打开是否**真的出过画面**（`FirstFrame`）。
    ///
    /// 它是位置可信度的门：之前的一切位置属于上一部片子、或者根本不存在（体检 R5-1）。
    started: bool,
    buffering_returns_to: SessionState,
    tracks: TrackSet,
    diagnostics: EngineDiagnostics,
    error: Option<PlaybackError>,
    dropped_frames: u64,
}

impl Session {
    /// 新建一个 `Idle` 会话。
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            state: SessionState::Idle,
            position: Duration::ZERO,
            duration: None,
            opening_since: None,
            last_activity: None,
            started: false,
            buffering_returns_to: SessionState::Playing,
            tracks: TrackSet::default(),
            diagnostics: EngineDiagnostics::default(),
            error: None,
            dropped_frames: 0,
        }
    }

    /// 当前状态。
    pub fn state(&self) -> SessionState {
        self.state
    }

    /// 当前位置。
    ///
    /// 缓冲期它等于本次 open 的续播点（不是上一部片子的读数）：[`Session::begin`] 就把它
    /// 设成 `resume_at`，而 `FirstFrame` 之前的引擎位置一律不写回。
    pub fn position(&self) -> Duration {
        self.position
    }

    /// 本次打开是否已经真的出过画面（`FirstFrame`）。
    pub fn started(&self) -> bool {
        self.started
    }

    /// 可以提交给服务端的位置。
    ///
    /// `None` = 本次打开还没有可信的位置（`file-loaded` / 首帧之前，或已经退出到 `Idle`）。
    /// 调用方这时**一条进度都不要发**：缓冲期能拿到的任何值都可能是上一部片子的残留、0，
    /// 或者就是本来就存在的续播点；前两者会把服务端已有的续播点写坏（体检 R5-1 实证：
    /// `Progress@0` 会把 Emby 的续播点清零），后者没有任何信息量。
    pub fn reportable_position(&self) -> Option<Duration> {
        self.started.then_some(self.position)
    }

    /// 总时长（未知时为 `None`）。
    pub fn duration(&self) -> Option<Duration> {
        self.duration
    }

    /// 剩余时长。
    pub fn remaining(&self) -> Option<Duration> {
        self.duration
            .map(|total| total.saturating_sub(self.position))
    }

    /// 当前轨道集（引擎枚举结果）。
    pub fn tracks(&self) -> &TrackSet {
        &self.tracks
    }

    /// 引擎诊断。
    pub fn diagnostics(&self) -> &EngineDiagnostics {
        &self.diagnostics
    }

    /// 最近一次失败原因。
    pub fn error(&self) -> Option<&PlaybackError> {
        self.error.as_ref()
    }

    /// 累计丢帧数。
    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames
    }

    /// 引擎上报诊断（open 之后由调用方填）。
    pub fn set_diagnostics(&mut self, diagnostics: EngineDiagnostics) {
        self.diagnostics = diagnostics;
    }

    /// `Opening` 已经持续了多久。
    pub fn opening_elapsed(&self) -> Option<Duration> {
        let since = self.opening_since?;
        Some(self.clock.now().saturating_duration_since(since))
    }

    /// 是否显示起播转圈（`Opening` 满 400 ms 才为真）。
    pub fn show_spinner(&self) -> bool {
        self.state == SessionState::Opening
            && self
                .opening_elapsed()
                .is_some_and(|elapsed| elapsed >= SPINNER_DELAY)
    }

    /// 发起一次打开（`Idle` / `Ended` / `Failed` / 重连都可以调）。
    ///
    /// 位置会按 `duration` 截断；轨道集清空等待引擎重新枚举。
    pub fn begin(&mut self, resume_at: Duration, duration: Option<Duration>) {
        let now = self.clock.now();
        self.duration = duration;
        self.position = clamp_position(resume_at, duration);
        self.state = SessionState::Opening;
        self.opening_since = Some(now);
        self.last_activity = Some(now);
        // 新的一次打开：引擎里可能还挂着上一部片子，它的位置不算本次会话的。
        self.started = false;
        self.buffering_returns_to = SessionState::Playing;
        self.tracks = TrackSet::default();
        self.error = None;
        self.dropped_frames = 0;
    }

    /// 重试：回到 `Opening`，**不清进度**。返回应当续播的位置。
    pub fn retry(&mut self) -> Duration {
        let position = self.position;
        let duration = self.duration;
        self.begin(position, duration);
        position
    }

    /// 回到 `Idle`（退出播放页 / 开始新会话之前的复位）。
    ///
    /// 位置与时长也要清掉：它们属于**上一部片子**。只清状态会留下
    /// “上一个会话播到哪里”的读数，错误页会把它当成当前条目的进度显示（体检 R3-3）。
    pub fn reset(&mut self) {
        self.state = SessionState::Idle;
        self.position = Duration::ZERO;
        self.duration = None;
        self.opening_since = None;
        self.last_activity = None;
        self.started = false;
        self.buffering_returns_to = SessionState::Playing;
        self.tracks = TrackSet::default();
        self.error = None;
        self.dropped_frames = 0;
    }

    /// 用户请求播放。返回 `true` 表示需要在引擎上执行 `play`。
    ///
    /// `Ended` 下等于从头重播：位置回到 0、状态回到 `Playing`（体检 R8-B1：以前返回
    /// `None`/`false`，播完后按播放键完全没反应）。引擎仍停在 EOF，调用方必须重开
    /// 文件或同时 seek 到 0，只发 `play` 是原地不动。
    ///
    /// 调用约定（`Ended` 分支）：生产路径到不了这里。`Player` 在播完后按播放键 / 确认键
    /// 时先把它拦成 `nova_app` 的 `Player::replay`（走 `begin`：新会话、重取直链、从头开始），
    /// [`Session::play`] 的 `Ended` 分支只是状态机自身的**一致性**保障——直接驱动
    /// `Session` 的调用方（用例如 `returning_to_playback_after_end_starts_a_new_session_from_zero`）
    /// 也不能拿到“状态停在 Ended、位置钉在时长”的死局。不要把它当成起播路径改。
    pub fn play(&mut self) -> bool {
        match self.state {
            SessionState::Paused => {
                self.state = SessionState::Playing;
                self.touch();
                true
            }
            SessionState::Buffering => {
                self.buffering_returns_to = SessionState::Playing;
                true
            }
            SessionState::Ended => {
                self.restart_from_start();
                true
            }
            SessionState::Playing => false,
            _ => false,
        }
    }

    /// 从片尾回到开头继续：位置清 0，状态回到 `Playing`。
    fn restart_from_start(&mut self) {
        self.position = Duration::ZERO;
        self.state = SessionState::Playing;
        self.touch();
    }

    /// 用户请求暂停。返回 `true` 表示需要在引擎上执行 `pause`。
    pub fn pause(&mut self) -> bool {
        match self.state {
            SessionState::Playing => {
                self.state = SessionState::Paused;
                true
            }
            SessionState::Buffering => {
                self.buffering_returns_to = SessionState::Paused;
                true
            }
            _ => false,
        }
    }

    /// 播放 / 暂停切换。`Some(true)` = 该 `play`，`Some(false)` = 该 `pause`，`None` = 不可操作。
    pub fn toggle_pause(&mut self) -> Option<bool> {
        match self.state {
            SessionState::Playing => self.pause().then_some(false),
            SessionState::Paused => self.play().then_some(true),
            SessionState::Buffering => {
                // 缓冲时按一下等于"暂停"，再按一下等于"缓冲完继续"。
                let pause = self.buffering_returns_to != SessionState::Paused;
                self.buffering_returns_to = if pause {
                    SessionState::Paused
                } else {
                    SessionState::Playing
                };
                Some(!pause)
            }
            // 播完再按一下 = 从头重播（与播放器 / 遥控器的播放键同义），不是
            // "暂停在片尾"。
            //
            // 调用约定同 [`Session::play`]：生产路径由 `Player` 先拦成 `replay()`，
            // 这里只负责状态一致性，不是起播路径。
            SessionState::Ended => {
                self.restart_from_start();
                Some(true)
            }
            _ => None,
        }
    }

    /// 用户请求 seek。位置立即生效（乐观），返回 `true` 表示需要引擎 seek。
    ///
    /// 缓冲期间的 seek 也必须生效：用户明确要求跳转，不是"本地推进"。
    ///
    /// `Ended` 同样接受（体检 R8-B3：以前返回 `false`，播完后拖进度条没反应）：跳到
    /// 目标位置并把状态转回 `Playing`——片尾拖动就是"从新位置接着看"，与 Netflix 一致。
    /// 引擎这时候还停在 EOF，调用方要补一次 `play`。
    pub fn seek(&mut self, position: Duration) -> bool {
        if !matches!(
            self.state,
            SessionState::Playing
                | SessionState::Paused
                | SessionState::Buffering
                | SessionState::Ended
        ) {
            return false;
        }
        let resumed_from_end = self.state == SessionState::Ended;
        self.position = clamp_position(position, self.duration);
        if resumed_from_end {
            self.state = SessionState::Playing;
        }
        self.touch();
        true
    }

    /// 本地推进位置（给进度条做平滑插值用）。
    ///
    /// 只在 `Playing` 生效：缓冲与暂停都不推进。**不会**刷新卡死计时器——
    /// 本地插值不是引擎仍然活着的证据。
    ///
    /// 还要求本次打开已经有真实位置基准（`FirstFrame`）：否则插值就是在
    /// "上一次会话的读数"或续播点原值上凭空加时间，退出一提交就漂到服务端（体检 R5-1）。
    pub fn advance_position(&mut self, delta: Duration) {
        if !self.state.advances_position() || !self.started {
            return;
        }
        self.position = clamp_position(self.position.saturating_add(delta), self.duration);
    }

    /// 应用一个引擎事件。
    pub fn handle(&mut self, event: EngineEvent) {
        match event {
            EngineEvent::FirstFrame => {
                // 本次打开真的出过画面了：从这一刻起引擎给的位置才属于本次会话。
                self.started = true;
                // 只在 `Opening` 里因出画而收转圈。已经在 `Buffering`（引擎的 `core-idle`
                // 仍为真 = WAN 上深续播点还在 seek / 预滚）时**不许**提升成 `Playing`：
                // 那会让界面提前收掉转圈，露出一帧静止的预滚画面、位置 2.5–3 秒不动，
                // 看上去像卡死（体检 R8-C1）。状态保持到引擎发 `Buffering(false)` 为止，
                // 由 `buffering_returns_to` 决定回到 `Playing` 还是 `Paused`；引擎假如一直
                // 不发它，就由 [`Session::tick`] 的 15 秒卡死判定兜底。
                if self.state == SessionState::Opening {
                    self.state = SessionState::Playing;
                }
                // 离开 Opening 之后就不再需要转圈计时。
                self.opening_since = None;
                self.touch();
            }
            EngineEvent::FramePresented => self.touch(),
            EngineEvent::BytesRead(_) => {
                // 首帧之前，`stream-pos` 严格上涨说明引擎还在下数据 / 探测容器，
                // 是引擎活着的证据（与首帧后的 `FramePresented` / `PositionChanged`
                // 同理）。首帧之后**不算**：持续下载不能掩盖解码 / 渲染卡死，那时只
                // 认帧与位置。字节进展不是播放位置，这里也不碰 `position` / `started`。
                if !self.started {
                    self.touch();
                }
            }
            EngineEvent::PositionChanged(position) => {
                // 只有"本次打开已经出过画面"且"还在播（或暂停在同一点）"时才接受位置：
                //
                // - `Opening`：还没出画。这段时间 mpv 里可能还是**上一部**片子（`loadfile
                //   replace` 切完之前它的 `time-pos` 照发），也可能刚复位成 0。接受它就会
                //   把上一部的读数写进本次会话，退出时提交到服务端（体检 R5-1）。
                // - `Buffering`：按规范不推进（保留最后一帧的位置）。
                // - `Ended` 固定为时长，`Failed` 要保留失败瞬间的位置供重试。
                //
                // 位置报告本身仍算引擎活着的证据，所以 `touch()` 无条件执行。
                if self.started
                    && matches!(self.state, SessionState::Playing | SessionState::Paused)
                {
                    self.position = clamp_position(position, self.duration);
                }
                self.touch();
            }
            EngineEvent::Buffering(buffering) => {
                if buffering {
                    if matches!(
                        self.state,
                        SessionState::Opening | SessionState::Playing | SessionState::Paused
                    ) {
                        self.buffering_returns_to = if self.state == SessionState::Paused {
                            SessionState::Paused
                        } else {
                            SessionState::Playing
                        };
                        self.state = SessionState::Buffering;
                    }
                } else if self.state == SessionState::Buffering {
                    self.state = self.buffering_returns_to;
                }
                self.touch();
            }
            EngineEvent::TracksChanged(tracks) => self.tracks = tracks,
            EngineEvent::Ended => {
                self.state = SessionState::Ended;
                if let Some(total) = self.duration {
                    self.position = total;
                }
            }
            EngineEvent::Error(error) => self.fail(error),
            EngineEvent::DroppedFrames(count) => {
                self.dropped_frames = count;
                self.touch();
            }
        }
    }

    /// 标记失败（保留位置）。
    pub fn fail(&mut self, error: PlaybackError) {
        self.error = Some(error);
        self.state = SessionState::Failed;
    }

    /// 驱动卡死判定。
    ///
    /// 应由界面 / 播放线程的定时器调用（例如每 500 ms 一次）。返回 `Some(Stalled)`
    /// 表示这一拍刚刚判定卡死并已切到 `Failed`。
    pub fn tick(&mut self) -> Option<PlaybackError> {
        if !self.state.is_active() {
            return None;
        }
        let last = self.last_activity?;
        if self.clock.now().saturating_duration_since(last) >= STALL_TIMEOUT {
            let error = PlaybackError::Stalled;
            self.fail(error.clone());
            return Some(error);
        }
        None
    }

    /// 距离上次引擎证据过了多久（诊断/测试用）。
    pub fn idle_for(&self) -> Option<Duration> {
        let last = self.last_activity?;
        Some(self.clock.now().saturating_duration_since(last))
    }

    fn touch(&mut self) {
        self.last_activity = Some(self.clock.now());
    }
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("state", &self.state)
            .field("position", &self.position)
            .field("started", &self.started)
            .field("duration", &self.duration)
            .field("tracks", &self.tracks.len())
            .field("error", &self.error)
            .finish()
    }
}

fn clamp_position(position: Duration, duration: Option<Duration>) -> Duration {
    match duration {
        Some(total) => position.min(total),
        None => position,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::{ManualClock, SystemClock};
    use crate::tracks::TrackSet;
    use nova_core::{ItemId, PlaybackProgress, SourceId};

    fn session() -> (Session, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new());
        (Session::new(clock.clone()), clock)
    }

    fn playing(duration_secs: u64) -> (Session, Arc<ManualClock>) {
        let (mut session, clock) = session();
        session.begin(Duration::ZERO, Some(Duration::from_secs(duration_secs)));
        session.handle(EngineEvent::FirstFrame);
        (session, clock)
    }

    #[test]
    fn full_state_machine_path() {
        let (mut session, clock) = session();
        assert_eq!(session.state(), SessionState::Idle);
        assert!(!session.show_spinner());

        session.begin(Duration::ZERO, Some(Duration::from_secs(120)));
        assert_eq!(session.state(), SessionState::Opening);

        session.handle(EngineEvent::FirstFrame);
        assert_eq!(session.state(), SessionState::Playing);

        assert!(session.pause());
        assert_eq!(session.state(), SessionState::Paused);
        assert!(session.play());
        assert_eq!(session.state(), SessionState::Playing);

        session.handle(EngineEvent::Buffering(true));
        assert_eq!(session.state(), SessionState::Buffering);
        session.handle(EngineEvent::Buffering(false));
        assert_eq!(session.state(), SessionState::Playing);

        clock.advance(Duration::from_secs(30));
        session.handle(EngineEvent::PositionChanged(Duration::from_secs(30)));
        assert_eq!(session.position(), Duration::from_secs(30));

        session.handle(EngineEvent::Ended);
        assert_eq!(session.state(), SessionState::Ended);
        assert_eq!(session.position(), Duration::from_secs(120));
        assert!(session.state().is_terminal());

        session.reset();
        assert_eq!(session.state(), SessionState::Idle);
    }

    /// 退出播放页 / 切到新条目时 `reset()` 必须把位置与时长一起清掉。
    ///
    /// 体检 R3-3：`reset()` 只清状态与轨道，保留了上一部片子的 position / duration，
    /// 于是下一次起播在“本地缓存里没有这个条目”这种**不碰引擎**的早退路径上，
    /// 错误页显示的是上一部片子的进度（`8:37 / 1:31:23`）。
    #[test]
    fn reset_returns_to_idle_without_the_previous_position_or_duration() {
        let (mut session, _clock) = playing(600);
        session.handle(EngineEvent::PositionChanged(Duration::from_secs(90)));
        assert_eq!(session.position(), Duration::from_secs(90));

        session.reset();

        assert_eq!(session.state(), SessionState::Idle);
        assert_eq!(
            session.position(),
            Duration::ZERO,
            "Idle 会话不该保留上一部片子的播放位置"
        );
        assert_eq!(
            session.duration(),
            None,
            "Idle 会话不该保留上一部片子的总时长"
        );
    }

    #[test]
    fn spinner_appears_only_after_400ms() {
        let (mut session, clock) = session();
        session.begin(Duration::ZERO, None);
        clock.advance(Duration::from_millis(399));
        assert!(!session.show_spinner(), "400ms 之前不许显示转圈");
        clock.advance(Duration::from_millis(1));
        assert!(session.show_spinner(), "满 400ms 才显示");
        // 出画之后永远不显示转圈。
        session.handle(EngineEvent::FirstFrame);
        assert!(!session.show_spinner());
        assert_eq!(session.opening_elapsed(), None);
    }

    #[test]
    fn spinner_not_shown_when_opening_is_fast() {
        let (mut session, clock) = session();
        session.begin(Duration::ZERO, None);
        clock.advance(Duration::from_millis(120));
        session.handle(EngineEvent::FirstFrame);
        assert!(!session.show_spinner());
        assert_eq!(session.state(), SessionState::Playing);
    }

    #[test]
    fn buffering_does_not_advance_local_position() {
        let (mut session, _clock) = playing(600);
        session.handle(EngineEvent::PositionChanged(Duration::from_secs(10)));
        assert_eq!(session.position(), Duration::from_secs(10));

        session.handle(EngineEvent::Buffering(true));
        assert_eq!(session.state(), SessionState::Buffering);

        session.advance_position(Duration::from_secs(5));
        assert_eq!(session.position(), Duration::from_secs(10), "缓冲期不推进");

        session.handle(EngineEvent::PositionChanged(Duration::from_secs(12)));
        assert_eq!(
            session.position(),
            Duration::from_secs(10),
            "缓冲期引擎给的位置也不写回"
        );

        session.handle(EngineEvent::Buffering(false));
        assert_eq!(session.state(), SessionState::Playing);
        session.advance_position(Duration::from_secs(5));
        assert_eq!(session.position(), Duration::from_secs(15));
    }

    /// 体检 R8-C1：起播缓冲期（`Opening` 已经报过 `Buffering(true)`）先到 `FirstFrame`，
    /// 之后的几秒里引擎仍在预滚（WAN 上深续播点要先 seek 再填缓存，`core-idle` 仍为真）。
    ///
    /// `FirstFrame` 只允许从 `Opening` 提升成 `Playing`；`Buffering` 下只置 `started`，
    /// 状态必须保持到引擎自己发 `Buffering(false)`。否则转圈提前消失，露出一帧静止的
    /// 预滚画面、位置 2.5–3 秒不动，看起来像卡死。
    #[test]
    fn first_frame_during_buffering_keeps_the_spinner_until_the_engine_is_ready() {
        let (mut session, _clock) = session();
        session.begin(Duration::from_secs(555), Some(Duration::from_secs(7000)));
        session.handle(EngineEvent::Buffering(true));
        assert_eq!(session.state(), SessionState::Buffering);

        session.handle(EngineEvent::FirstFrame);
        assert!(session.started(), "首帧之后位置才可信");
        assert_eq!(
            session.state(),
            SessionState::Buffering,
            "引擎还在预滚（core-idle）时不许把转圈收掉"
        );
        assert!(session.state().needs_spinner());

        // 预滚期间引擎给的位置不算推进：界面停在续播点上继续转圈。
        session.handle(EngineEvent::PositionChanged(Duration::from_secs(600)));
        assert_eq!(session.position(), Duration::from_secs(555));
        assert_eq!(
            session.reportable_position(),
            Some(Duration::from_secs(555)),
            "出画之后才可上报，但位置是本次打开的位置，不是预滚的目标"
        );

        // 引擎真的开始推进了：收转圈，位置恢复接受读数。
        session.handle(EngineEvent::Buffering(false));
        assert_eq!(session.state(), SessionState::Playing);
        assert!(!session.state().needs_spinner());
        session.handle(EngineEvent::PositionChanged(Duration::from_secs(600)));
        assert_eq!(session.position(), Duration::from_secs(600));
    }

    #[test]
    fn buffering_returns_to_paused_when_paused_first() {
        let (mut session, _clock) = playing(600);
        assert!(session.pause());
        session.handle(EngineEvent::Buffering(true));
        assert_eq!(session.state(), SessionState::Buffering);
        session.handle(EngineEvent::Buffering(false));
        assert_eq!(session.state(), SessionState::Paused);
    }

    #[test]
    fn paused_position_never_advances() {
        let (mut session, _clock) = playing(600);
        assert!(session.pause());
        session.advance_position(Duration::from_secs(5));
        assert_eq!(session.position(), Duration::ZERO);
    }

    #[test]
    fn stall_after_15s_without_engine_evidence() {
        let (mut session, clock) = playing(600);
        clock.advance(Duration::from_secs(14));
        assert_eq!(session.tick(), None);
        assert_eq!(session.state(), SessionState::Playing);

        clock.advance(Duration::from_secs(1));
        assert_eq!(session.tick(), Some(PlaybackError::Stalled));
        assert!(PlaybackError::Stalled.is_retryable());
        assert_eq!(session.state(), SessionState::Failed);
        assert_eq!(session.error(), Some(&PlaybackError::Stalled));

        // 已经 Failed 之后不再重复报。
        clock.advance(Duration::from_secs(60));
        assert_eq!(session.tick(), None);
    }

    #[test]
    fn local_interpolation_does_not_reset_the_stall_timer() {
        let (mut session, clock) = playing(600);
        for _ in 0..20 {
            clock.advance(Duration::from_secs(1));
            session.advance_position(Duration::from_secs(1));
            session.tick();
        }
        assert_eq!(
            session.state(),
            SessionState::Failed,
            "进度条自己走不能掩盖卡死"
        );
        assert_eq!(session.position(), Duration::from_secs(15));
    }

    #[test]
    fn engine_evidence_resets_the_stall_timer() {
        let (mut session, clock) = playing(600);
        clock.advance(Duration::from_secs(14));
        session.handle(EngineEvent::FramePresented);
        clock.advance(Duration::from_secs(14));
        assert_eq!(session.tick(), None);
        clock.advance(Duration::from_secs(1));
        assert_eq!(session.tick(), Some(PlaybackError::Stalled));

        // 位置变化同样是证据。
        let (mut session, clock) = playing(600);
        clock.advance(Duration::from_secs(14));
        session.handle(EngineEvent::PositionChanged(Duration::from_secs(14)));
        clock.advance(Duration::from_secs(14));
        assert_eq!(session.tick(), None);
    }

    /// 首帧迟迟不到、但同一次打开里字节在稳步增长：这是引擎还在下数据的证据，
    /// 不能报 15 秒 `Stalled`。字节进展不是播放位置，首帧前仍然不能写续播点。
    #[test]
    fn byte_progress_before_the_first_frame_keeps_the_session_alive() {
        let (mut session, clock) = session();
        session.begin(Duration::from_secs(555), Some(Duration::from_secs(1400)));
        for bytes in [64 * 1024, 128 * 1024, 192 * 1024] {
            clock.advance(Duration::from_secs(10));
            session.handle(EngineEvent::BytesRead(bytes));
            assert_eq!(
                session.tick(),
                None,
                "首帧前的有效字节进展算引擎证据：{bytes}"
            );
            assert_eq!(session.state(), SessionState::Opening);
        }
        assert!(!session.started(), "字节进展不能伪造首帧");
        assert_eq!(
            session.reportable_position(),
            None,
            "首帧之前一条进度都不能提交"
        );
        assert_eq!(session.position(), Duration::from_secs(555));

        // 字节真的停了：仍然要有界地报卡死，不能无限续命。
        clock.advance(STALL_TIMEOUT);
        assert_eq!(session.tick(), Some(PlaybackError::Stalled));
    }

    /// 首帧之后不再拿字节进展当会话证据：持续下载不能掩盖解码 / 渲染卡死。
    #[test]
    fn bytes_after_the_first_frame_never_reset_the_stall_timer() {
        let (mut session, clock) = playing(600);
        clock.advance(Duration::from_secs(14));
        session.handle(EngineEvent::BytesRead(1_000_000_000));
        clock.advance(Duration::from_secs(14));
        assert_eq!(
            session.tick(),
            Some(PlaybackError::Stalled),
            "首帧后位置 / 帧不动时，下载再多也是卡死"
        );
    }

    /// 新的一次打开（重连 / 换片）不能被上一次的字节进展续命：`begin` 重新起算，
    /// 没有新证据就照常 15 秒报卡死。
    #[test]
    fn byte_progress_from_the_previous_open_does_not_keep_the_new_session_alive() {
        let (mut session, clock) = session();
        session.begin(Duration::ZERO, None);
        clock.advance(Duration::from_secs(10));
        session.handle(EngineEvent::BytesRead(8 * 1024 * 1024));
        assert_eq!(session.tick(), None);

        session.begin(Duration::ZERO, None);
        clock.advance(STALL_TIMEOUT);
        assert_eq!(session.tick(), Some(PlaybackError::Stalled));
    }

    #[test]
    fn paused_and_idle_sessions_never_stall() {
        let (mut session, clock) = playing(600);
        assert!(session.pause());
        clock.advance(Duration::from_secs(120));
        assert_eq!(session.tick(), None);
        assert_eq!(session.state(), SessionState::Paused);

        let clock = Arc::new(ManualClock::new());
        let mut idle = Session::new(clock.clone());
        clock.advance(Duration::from_secs(120));
        assert_eq!(idle.tick(), None);
        assert_eq!(idle.state(), SessionState::Idle);
    }

    #[test]
    fn opening_also_stalls() {
        let (mut session, clock) = session();
        session.begin(Duration::ZERO, None);
        clock.advance(STALL_TIMEOUT);
        assert_eq!(session.tick(), Some(PlaybackError::Stalled));
        assert_eq!(session.state(), SessionState::Failed);
    }

    #[test]
    fn ended_locks_position_to_duration() {
        let (mut session, _clock) = playing(7200);
        session.handle(EngineEvent::PositionChanged(Duration::from_secs(7100)));
        session.handle(EngineEvent::Ended);
        assert_eq!(session.position(), Duration::from_secs(7200));
        assert_eq!(session.remaining(), Some(Duration::ZERO));
        // Ended 之后位置固定为时长，迟到的位置报告不会把它改小。
        session.handle(EngineEvent::PositionChanged(Duration::from_secs(7100)));
        assert_eq!(session.position(), Duration::from_secs(7200));
        assert_eq!(session.state(), SessionState::Ended);
    }

    /// 体检 R8-B1：播完后按播放（`play`）必须从头重播，不能“返回 false 什么都不发生”。
    #[test]
    fn play_after_end_restarts_from_the_beginning() {
        let (mut session, _clock) = playing(600);
        session.handle(EngineEvent::PositionChanged(Duration::from_secs(120)));
        session.handle(EngineEvent::Ended);
        assert_eq!(session.state(), SessionState::Ended);
        assert_eq!(session.position(), Duration::from_secs(600));

        assert!(session.play(), "Ended 下的 play 必须要求引擎动作");
        assert_eq!(session.state(), SessionState::Playing);
        assert_eq!(session.position(), Duration::ZERO);
        // 回到开头之后位置继续接受引擎读数（不是卡在 0）。
        session.handle(EngineEvent::PositionChanged(Duration::from_secs(3)));
        assert_eq!(session.position(), Duration::from_secs(3));
    }

    /// 体检 R8-B1：播放 / 暂停键（`toggle_pause`）在 `Ended` 下同样是重播。
    #[test]
    fn toggle_after_end_restarts_from_the_beginning() {
        let (mut session, _clock) = playing(600);
        session.handle(EngineEvent::Ended);

        assert_eq!(
            session.toggle_pause(),
            Some(true),
            "播完按一下是从头重播，不是“暂停在片尾”"
        );
        assert_eq!(session.state(), SessionState::Playing);
        assert_eq!(session.position(), Duration::ZERO);
    }

    /// 体检 R8-B3：播完后拖进度条要落到目标位置并回到 `Playing`。
    #[test]
    fn seek_after_end_resumes_playing_at_the_target() {
        let (mut session, _clock) = playing(600);
        session.handle(EngineEvent::Ended);

        assert!(session.seek(Duration::from_secs(300)), "Ended 也接受 seek");
        assert_eq!(session.position(), Duration::from_secs(300));
        assert_eq!(session.state(), SessionState::Playing);

        // 拖过片尾仍然 clamp 到时长，但状态保持 Playing（真正到片尾由引擎再报 Ended）。
        assert!(session.seek(Duration::from_secs(900)));
        assert_eq!(session.position(), Duration::from_secs(600));
    }

    #[test]
    fn failed_keeps_position_for_retry() {
        let (mut session, _clock) = playing(600);
        session.handle(EngineEvent::PositionChanged(Duration::from_secs(42)));
        session.handle(EngineEvent::Error(PlaybackError::Network));
        assert_eq!(session.state(), SessionState::Failed);
        assert_eq!(session.error(), Some(&PlaybackError::Network));
        assert_eq!(session.position(), Duration::from_secs(42));

        let resume = session.retry();
        assert_eq!(resume, Duration::from_secs(42));
        assert_eq!(session.state(), SessionState::Opening);
        assert_eq!(session.position(), Duration::from_secs(42));
        assert_eq!(session.error(), None);
        assert!(!session.show_spinner());
    }

    #[test]
    fn seek_clamps_and_requires_playable_state() {
        let (mut session, _clock) = session();
        assert!(!session.seek(Duration::from_secs(10)), "Idle 不接受 seek");

        session.begin(Duration::ZERO, Some(Duration::from_secs(600)));
        assert!(
            !session.seek(Duration::from_secs(10)),
            "Opening 期间不接受 seek"
        );

        session.handle(EngineEvent::FirstFrame);
        assert!(session.seek(Duration::from_secs(5000)));
        assert_eq!(
            session.position(),
            Duration::from_secs(600),
            "seek 会被时长截断"
        );

        assert!(session.seek(Duration::from_secs(90)));
        assert_eq!(session.position(), Duration::from_secs(90));
    }

    #[test]
    fn toggle_pause_round_trip() {
        let (mut session, _clock) = playing(600);
        assert_eq!(session.toggle_pause(), Some(false));
        assert_eq!(session.state(), SessionState::Paused);
        assert_eq!(session.toggle_pause(), Some(true));
        assert_eq!(session.state(), SessionState::Playing);

        let mut idle = Session::new(Arc::new(ManualClock::new()));
        assert_eq!(idle.toggle_pause(), None);
    }

    #[test]
    fn begin_clamps_resume_and_resets_tracks() {
        let (mut session, _clock) = playing(600);
        session.handle(EngineEvent::TracksChanged(TrackSet::default()));
        session.handle(EngineEvent::DroppedFrames(12));
        assert_eq!(session.dropped_frames(), 12);

        session.begin(Duration::from_secs(900), Some(Duration::from_secs(600)));
        assert_eq!(session.position(), Duration::from_secs(600));
        assert_eq!(session.dropped_frames(), 0);
        assert_eq!(session.state(), SessionState::Opening);
    }

    #[test]
    fn system_clock_session_builds_progress_without_sleep() {
        let mut session = Session::new(Arc::new(SystemClock::new()));
        session.begin(Duration::from_secs(60), Some(Duration::from_secs(600)));
        session.handle(EngineEvent::FirstFrame);
        let progress = PlaybackProgress {
            session_seq: 0,
            play_session_id: None,
            item_id: ItemId::new("i"),
            source_id: SourceId::new("s"),
            position: session.position(),
            duration: session.duration(),
            played: false,
            paused: false,
            method: nova_core::PlayMethod::DirectPlay,
        };
        assert_eq!(progress.position, Duration::from_secs(60));
        assert_eq!(session.state(), SessionState::Playing);
    }

    /// 体检 R5-1：缓冲期（首帧之前）引擎给的位置属于**上一次打开的文件**。
    ///
    /// 服务端实证：从未真正播过的 47156 被写成 5286.033s（= 上一会话的读数），6489 的
    /// 续播点 555.488s 被清成 0。这里复现同一条时序：A 播到 X → 退出 → B 以续播点 Y
    /// 打开 → 引擎在首帧前发 A 的 X 与 0 → 位置必须还是 Y，且**不可提交**。
    #[test]
    fn positions_before_the_first_frame_of_this_open_are_ignored() {
        let (mut session, _clock) = session();
        let total = Some(Duration::from_secs(7000));

        // 会话 A：真的播过，位置推到 5286s。
        session.begin(Duration::ZERO, total);
        session.handle(EngineEvent::FirstFrame);
        session.handle(EngineEvent::PositionChanged(Duration::from_secs(5286)));
        assert_eq!(session.position(), Duration::from_secs(5286));
        assert_eq!(
            session.reportable_position(),
            Some(Duration::from_secs(5286))
        );

        // 会话 B：续播点 555.488s，还在缓冲（实测起播要 12–18s）。
        session.begin(Duration::from_millis(555_488), total);
        // 引擎在 `file-loaded` / 首帧之前发来上一部的读数与 0。
        session.handle(EngineEvent::PositionChanged(Duration::from_secs(5286)));
        session.handle(EngineEvent::PositionChanged(Duration::ZERO));

        assert_eq!(
            session.position(),
            Duration::from_millis(555_488),
            "缓冲期不接受任何引擎位置（上一部的读数 / 0 都不行）"
        );
        assert_eq!(
            session.reportable_position(),
            None,
            "缓冲期不能提交位置：提交就会把服务端的续播点写坏"
        );

        // 真的出画之后，位置才可信。
        session.handle(EngineEvent::FirstFrame);
        session.handle(EngineEvent::PositionChanged(Duration::from_secs(556)));
        assert_eq!(session.position(), Duration::from_secs(556));
        assert_eq!(
            session.reportable_position(),
            Some(Duration::from_secs(556))
        );
    }

    /// `Buffering(false)` 从 `Opening` 回来时状态是 `Playing`，但本次打开**还没出过画面**。
    /// 这种 `Playing` 也不能接受位置 / 不能做本地插值（同一个 R5-1 门）。
    #[test]
    fn playing_without_a_first_frame_still_rejects_positions() {
        let (mut session, _clock) = session();
        session.begin(Duration::from_secs(300), Some(Duration::from_secs(7000)));
        session.handle(EngineEvent::Buffering(true));
        session.handle(EngineEvent::Buffering(false));
        assert_eq!(session.state(), SessionState::Playing);
        assert!(!session.started());

        session.handle(EngineEvent::PositionChanged(Duration::from_secs(5226)));
        session.advance_position(Duration::from_secs(3));
        assert_eq!(
            session.position(),
            Duration::from_secs(300),
            "还没出画就不该有任何位置变化"
        );
        assert_eq!(session.reportable_position(), None);

        session.handle(EngineEvent::FirstFrame);
        session.advance_position(Duration::from_secs(3));
        assert_eq!(session.position(), Duration::from_secs(303));
    }

    /// 退出（`reset`）与重试（`retry`）都把"已出画"门复位：下一次打开要重新等首帧。
    #[test]
    fn reset_and_retry_forget_the_started_gate() {
        let (mut session, _clock) = playing(600);
        assert!(session.started());

        let resume = session.retry();
        assert_eq!(resume, Duration::ZERO);
        assert!(!session.started(), "重试 = 新的一次打开，要重新等首帧");
        assert_eq!(session.reportable_position(), None);

        session.handle(EngineEvent::FirstFrame);
        assert_eq!(session.reportable_position(), Some(Duration::ZERO));
        session.reset();
        assert!(!session.started());
        assert_eq!(session.reportable_position(), None, "Idle 不提交任何位置");
    }
}
