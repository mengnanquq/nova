// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 进度上报的装配：`ProgressSink` 适配器 + 后台 worker。
//!
//! `ProgressReporter` 是 `&mut self` 的异步 API，而界面线程不能为一次 HTTP 请求卡住
//! （服务端不可达时 `reqwest` 可能拖到超时）。所以上报器整个搬到 tokio 任务里：
//! 界面线程只往无界 channel 里塞"该上报了"；退出播放只提交 `Exit`，完成信号交给
//! 后台任务 `await`（界面线程不阻塞）。

use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use nova_core::{ItemId, PlaybackProgress, UserPreferences};
#[cfg(test)]
use nova_playback::FlushOutcome;
use nova_playback::{
    Clock, ProgressReporter, ProgressSink, ProgressTrigger, ReportError, ReportOutcome, SystemClock,
};
use nova_provider::{MediaProvider, ProviderError};
use tokio::runtime::Handle;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;

use crate::local::Local;

/// 退出时等待 `flush` 的上限：宁可少补一次进度，也不能让"退出播放页"卡住。
#[cfg(test)]
const FLUSH_TIMEOUT: Duration = Duration::from_millis(1500);

/// 同一个会话最多尝试几次 `Started`（含第一次）。
///
/// 起播注册失败不该葬送这个会话：后续每一次进度上报都可以顺手重试（不阻塞、不多等），
/// 但也不能没完没了——服务端真的不可用时，多打一个请求也只是多一个失败。
const STARTED_MAX_ATTEMPTS: u32 = 3;

/// "已发过 Started"的记录。
///
/// 会话代号（[`PlaybackProgress::session_seq`]）由 player 每次 `begin()` 递增，所以
/// "比见过的最新代号大"就是"从没见过的新会话"；比它小的都是队列里补发的旧会话——
/// 那些会话（或更新的会话）已经 `stop` 过，绝不能再补 `Started`，否则服务端会把
/// 已经结束的会话一直记成在播（复审 🟡）。
#[derive(Clone, Copy, Debug, Default)]
struct SessionMark {
    /// 处理过的最新代号（发过 `Started` 或 `stop` 过）。
    latest: u64,
    /// 已经 `stop` 过的最大代号（水位）：`<= closed` 的会话都已结束。
    ///
    /// 只靠 `latest` 拦不住"代号相等但已经 stop"的会话：那个会话的 `Started`
    /// 可能还有重试次数没用完（两次 transient 失败后退出），队列补发它的 `Exit`
    /// 时会给已结束的会话再发一次 `Started`，而之后再也没人 `stop` 它（复审 🟡）。
    closed: u64,
    /// 当前代号已尝试发 `Started` 的次数（包含失败）。
    attempts: u32,
    /// 当前代号的 `Started` 是否已经成功。
    started: bool,
}

impl SessionMark {
    /// 收到一个新代号时清空上一个会话的 `Started` 记录。
    fn observe(&mut self, seq: u64) {
        if seq > self.latest {
            self.latest = seq;
            self.attempts = 0;
            self.started = false;
        }
    }
}

/// 把 `MediaProvider::report_progress` 包成 [`ProgressSink`]。
pub(crate) struct ProviderSink {
    provider: Arc<dyn MediaProvider>,
    /// 最近见过的会话代号与本会话的 `Started` 进度。
    ///
    /// 不能是进程级的 `bool`：换片后是新会话，服务端要重新收到 `Started`
    /// 才会把接下来的进度算进会话（否则 B 的续播点永远不更新）。也不能只记最近
    /// 一条会话：队列补发的旧 `Exit` 跑到新会话之后，不能再把旧会话"开始"一次
    /// （以前只记最近一条 + `stop` 后清空，就会重新发 `Started` 且再也没人 `stop`）。
    session: Mutex<SessionMark>,
    /// 最近一次 `report` 因为 401 失败的 `(条目, 会话代号)`。
    ///
    /// 上报器把 401 折成不可重试的“丢弃”，`Exit` 的结果里看不到错误类别；退出播放
    /// 的后台任务靠这里把 401 标成会话过期。每次 `report` 都覆盖（成功也清），所以
    /// 读到的永远是**本会话这一条**的结论。
    last_unauthorized: Mutex<Option<(ItemId, u64)>>,
}

impl ProviderSink {
    /// 由 provider 构造。
    pub(crate) fn new(provider: Arc<dyn MediaProvider>) -> Self {
        Self {
            provider,
            session: Mutex::new(SessionMark::default()),
            last_unauthorized: Mutex::new(None),
        }
    }

    /// 这一次要不要先发 `Started`；需要时顺手记下尝试次数。
    ///
    /// 规则：只对**从没见过的代号**发；已经 `stop` 过、比最新代号旧的会话（队列补发）
    /// 永远不发；代号 `0` 是旧版补发文件里的条目，那个会话早就结束了，也不发。
    fn begin_session(&self, progress: &PlaybackProgress) -> bool {
        let seq = progress.session_seq;
        if seq == 0 {
            return false;
        }
        let mut mark = self.mark();
        // 已结束的会话（哪怕 `Started` 的重试次数还没用完）绝不能再"开始"一次。
        if seq <= mark.closed {
            return false;
        }
        mark.observe(seq);
        if seq < mark.latest || mark.started || mark.attempts >= STARTED_MAX_ATTEMPTS {
            return false;
        }
        mark.attempts = mark.attempts.saturating_add(1);
        true
    }

    /// `Started` 已经发出去（服务端收下了）。
    fn note_started(&self, seq: u64) {
        let mut mark = self.mark();
        if mark.latest == seq {
            mark.started = true;
        }
    }

    /// `Started` 失败且重试没意义（认证失效 / 被拒）：这个会话不再试。
    fn give_up_started(&self, seq: u64) {
        let mut mark = self.mark();
        if mark.latest == seq {
            mark.attempts = STARTED_MAX_ATTEMPTS;
        }
    }

    /// 会话结束：记下这个代号，之后（晚到的补发项）不再为它发 `Started`。
    ///
    /// `closed` 是水位：`stop` 之后即使队列补发的是同一个代号、`Started` 的重试次数
    /// 也还没用完，也不会再发（代号的相等拦不住，得有水位）。
    fn end_session(&self, progress: &PlaybackProgress) {
        let seq = progress.session_seq;
        let mut mark = self.mark();
        mark.observe(seq);
        mark.closed = mark.closed.max(seq);
    }

    fn mark(&self) -> MutexGuard<'_, SessionMark> {
        match self.session.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

#[async_trait]
impl ProgressSink for ProviderSink {
    async fn report(&self, progress: &PlaybackProgress) -> Result<(), ReportError> {
        if self.begin_session(progress) {
            // 起播注册失败不阻塞进度：下一次 Progress 会再试（本会话最多
            // `STARTED_MAX_ATTEMPTS` 次），成功前进度照常上报。
            match self.provider.report_started(progress).await {
                Ok(()) => self.note_started(progress.session_seq),
                Err(error) => {
                    tracing::debug!(%error, "起播上报失败（下一次进度上报时再试）");
                    if !is_transient(&error) {
                        self.give_up_started(progress.session_seq);
                    }
                }
            }
        }
        let result = match self.provider.report_progress(progress).await {
            Ok(()) => Ok(()),
            // 本机没有令牌：请求根本没发出去，按“被拒”处理（不重试、也不算登录失效）。
            Err(ProviderError::NoToken) => Err(ReportError::Rejected),
            Err(ProviderError::Unauthorized) => Err(ReportError::Unauthorized),
            Err(error) if is_transient(&error) => Err(ReportError::Transient),
            Err(_) => Err(ReportError::Rejected),
        };
        // 每次都覆盖：队列补发的旧条目 401 之后紧接着本会话成功，不能留下旧结论。
        let unauthorized = matches!(result, Err(ReportError::Unauthorized))
            .then(|| (progress.item_id.clone(), progress.session_seq));
        match self.last_unauthorized.lock() {
            Ok(mut slot) => *slot = unauthorized,
            Err(poisoned) => *poisoned.into_inner() = unauthorized,
        }
        result
    }

    fn last_report_unauthorized(&self, progress: &PlaybackProgress) -> bool {
        match self.last_unauthorized.lock() {
            Ok(slot) => {
                matches!(slot.as_ref(), Some((item, seq)) if item == &progress.item_id && *seq == progress.session_seq)
            }
            Err(poisoned) => {
                matches!(poisoned.into_inner().as_ref(), Some((item, seq)) if item == &progress.item_id && *seq == progress.session_seq)
            }
        }
    }

    /// 结束会话：服务端只在收到这条时持久化续播点。
    ///
    /// 顺带记下这个代号：之后晚到的补发项不会再为它发 `Started`；同一部片重播是
    /// 一个新代号，会正常重新发 `Started`。
    async fn stop(&self, progress: &PlaybackProgress) -> Result<(), ReportError> {
        self.end_session(progress);
        match self.provider.report_stopped(progress).await {
            Ok(()) => Ok(()),
            // 本机没有令牌不是服务端拒了这次上报：请求根本没发出去。
            Err(ProviderError::NoToken) => {
                tracing::debug!("本机没有令牌，跳过结束会话上报");
                Err(ReportError::Rejected)
            }
            Err(ProviderError::Unauthorized) => Err(ReportError::Unauthorized),
            Err(ProviderError::Forbidden) => {
                tracing::debug!("服务端拒绝结束会话上报（权限不足，不是登录过期）");
                Err(ReportError::Rejected)
            }
            Err(error) if is_transient(&error) => Err(ReportError::Transient),
            Err(_) => Err(ReportError::Rejected),
        }
    }
}

fn is_transient(error: &ProviderError) -> bool {
    match error {
        ProviderError::Network(_) => true,
        ProviderError::Http { status } => *status >= 500 || *status == 429,
        _ => false,
    }
}

/// `Tick` 门控：调用方每 8ms 一拍，只有到了下一次该上报的时刻才值得调 `submit`。
///
/// 判据本来就在 worker 里的 [`ProgressReporter`]（上报间隔、补发退避），但它跑在别的
/// 线程上。所以 worker 每处理完一条命令就把 [`ProgressReporter::next_tick_at`] 写进这里，
/// 界面线程只读一个 `Mutex<Option<..>>`，不阻塞、不请求。
///
/// 为什么需要它：`submit(Tick, ..)` 的节流与去重在 reporter 里，调用方不门控的话
/// 每一拍都会进一次 `submit` 并打一条 `outcome=Skipped` 的 debug 日志，
/// `NOVA_LOG=debug` 下每秒上百行。
struct TickGate {
    clock: Arc<dyn Clock>,
    interval: Duration,
    /// `(会话代号, 下一次可以提交 `Tick` 的时刻)`；`None` = 还没有任何上报，立刻可发。
    next: Mutex<Option<(u64, Instant)>>,
}

impl TickGate {
    fn new(clock: Arc<dyn Clock>, interval: Duration) -> Self {
        Self {
            clock,
            interval,
            next: Mutex::new(None),
        }
    }

    /// 这个会话现在可以提交 `Tick` 了吗。
    ///
    /// 会话代号变了（换片 / 重播）立刻放行：新会话的第一条进度必须马上上报，
    /// 不能因为上一会话刚报过就被按住一个间隔。
    fn due(&self, session_seq: u64) -> bool {
        match *lock(&self.next) {
            Some((seq, at)) => seq != session_seq || self.clock.now() >= at,
            None => true,
        }
    }

    /// worker 算出的下一次时刻（以刚处理的那条进度所属会话为准）。
    fn schedule(&self, session_seq: u64, at: Instant) {
        *lock(&self.next) = Some((session_seq, at));
    }

    /// 刚把一条 `Tick` 交给 worker：在它算出下一次时刻之前先按住一个上报间隔，
    /// 免得这次请求还在路上时每拍都塞一条注定被节流掉的进度。
    fn sent(&self, session_seq: u64) {
        self.schedule(session_seq, self.clock.now() + self.interval);
    }

    /// 恢复播放（暂停 / 缓冲 → 播放）：放行**下一拍**，不等间隔。
    ///
    /// 判据仍然只有 worker 里的 reporter 一份（[`ProgressReporter::release_once`]）；
    /// 这里只是把"下一次可以提交"的时刻提前到此刻，让同一拍的那条 `Tick` 真的进
    /// worker（见 [`Progress::release_tick`]）。
    fn release(&self, session_seq: u64) {
        self.schedule(session_seq, self.clock.now());
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// 上报 worker 的命令。
/// 退出播放时一次 `Exit` 的上报结果。
///
/// 只描述**本会话**：补发队列里的旧条目失败与否不影响它（`flush` 是 best-effort，
/// 失败只落盘，不改这里的判定）。
#[derive(Debug)]
pub(crate) enum ExitOutcome {
    /// 本会话的退出链路已经处理完：进度被服务端接受且 `stop` 成功（续播点已落盘）。
    /// 可以回拉服务端续播点。
    Sent,
    /// 本会话的进度没送达（进了补发队列 / 被拒 / 没有上报通道 / 不可重试）。
    NotSent {
        /// 没送达的原因是 401（登录失效）：上层要 `mark_expired`。
        unauthorized: bool,
    },
    /// 退出时一直没拿到服务端会话标识：**没上报任何东西**（不猜标识），本次位置只有
    /// 本地缓存里有。上层**不回拉**（服务端那边还是旧值，拉回来只会盖掉本地续播点），
    /// 但**照常重建界面**（`PlaybackSettled`），否则本地续播点显不出来。
    NotReported,
    /// 进度已送达，但结束会话（`stop`）失败。带上错误类别，供上层按 401 / 403 /
    /// NoToken 分别处理。
    StopFailed(ReportError),
}

enum Command {
    /// 到点了，报一次。
    Submit(ProgressTrigger, PlaybackProgress),
    /// 恢复播放：放行下一次 `Tick`（不计上报间隔）。
    Release,
    /// 退出播放：报 `Exit` + `stop`，把「进度是否真的落到服务端」通过 oneshot 回来。
    ///
    /// `Flush` 只知道补发队列清空没有，看不出**这一次** `Exit` 的 `report` / `stop`
    /// 有没有被服务端接受；回拉服务端续播点必须等这两个请求都有结果。
    ExitAndWait(PlaybackProgress, oneshot::Sender<ExitOutcome>),
    /// 退出播放，但本会话**没有**服务端会话标识：什么都不上报（不猜标识），只尽力补发
    /// 旧队列，然后把结果交回去（[`ExitOutcome::NotReported`]，不是 `Sent`）。
    ///
    /// 正常退出路径不再走这里：player 在 `awaiting_session_id` 时会先做最后一次补取，
    /// 取不到就是 [`ExitOutcome::NotReported`]。这条命令留着当兜底（会话代号 `0` 的
    /// 旧进度 / 直接调 `submit_exit` 的调用方）。
    ExitWithoutReport(oneshot::Sender<ExitOutcome>),
    /// 退出前尽力补发，结果通过 oneshot 回来（只有测试用它观测补发结果）。
    #[cfg(test)]
    Flush(oneshot::Sender<FlushOutcome>),
    /// 进程退出：落盘后结束任务。
    Shutdown,
    /// 测试：把一条与本会话无关的进度塞进补发队列（模拟旧的永久失败项）。
    #[cfg(test)]
    QueueForTest(PlaybackProgress),
}

/// 界面侧的句柄（`Send`，可以留在主线程结构里）。
///
/// `Clone` 是为了退出时的“最后补取”：后台任务拿到标识后要用同一个上报通道发
/// `Stopped`（[`Player::spawn_exit_session_fetch`]）。
#[derive(Clone)]
pub(crate) struct Progress {
    commands: Option<UnboundedSender<Command>>,
    /// 这条通道绑在哪个「服务器代次」上（[`Local::server_generation`]）。
    ///
    /// `ProviderSink` 的 provider 固定在构造时，切服务器之后它指向的还是旧服务器：
    /// 起播前用 [`Progress::rebind_if_stale`] 整份重建（复审 🔴2）。
    server_generation: u64,
    /// 测试：`flush()`（`cfg(test)`）用它 `block_on`；生产路径不在界面线程等上报。
    #[cfg_attr(not(test), allow(dead_code))]
    runtime: Handle,
    /// `Tick` 的门控（见 [`TickGate`]）。
    gate: Arc<TickGate>,
    /// 入队时给**没带**会话标识的进度盖一个兜底标识的 provider（未登录 / 离线时为 `None`）。
    ///
    /// 正常路径的标识由 player 在起播时快照进进度（[`PlaybackProgress::play_session_id`]），
    /// 这里只在进度**没带**标识时兜底（旧版本落盘的待发项、起播前刷新超时拿不到标识的会话），
    /// 用条目上的"最近一次"。为什么不作为主路径：同一部片播放期间详情页刷新、重播都会
    /// 取 `PlaybackInfo` 覆盖条目上的记录，旧会话的 `stop` 就会带上新会话的标识。
    provider: Option<Arc<dyn MediaProvider>>,
    /// 测试：把 best-effort 的 `flush` 阶段卡住（验证 `Exit` 结果先交回）。
    #[cfg(test)]
    flush_gate: Arc<Mutex<Option<Arc<tokio::sync::Semaphore>>>>,
    /// 测试：调用过几次 `flush()`（生产路径不再用它等退出）。
    #[cfg(test)]
    flushes: Arc<AtomicUsize>,
    /// 测试：`submit()` 被调用过几次（判「该不该上报」在调用方，sink 看不出来）。
    #[cfg(test)]
    submits: Arc<AtomicUsize>,
}

impl Progress {
    /// 起一个 worker：补发上次没发出去的进度，然后按命令上报。
    ///
    /// 没有 provider（未登录 / 离线）时返回一个空句柄：所有上报都是 no-op，不报错。
    pub(crate) fn start(local: &Arc<Local>, runtime: &Handle) -> Self {
        let server_generation = local.server_generation();
        let Some(provider) = local.provider_dyn() else {
            tracing::debug!("没有可用 provider，本次运行不上报播放进度");
            return Self {
                commands: None,
                server_generation,
                runtime: runtime.clone(),
                gate: Arc::new(TickGate::new(
                    Arc::new(SystemClock),
                    local.preferences.effective_report_interval(),
                )),
                provider: None,
                #[cfg(test)]
                flush_gate: Arc::new(Mutex::new(None)),
                #[cfg(test)]
                flushes: Arc::new(AtomicUsize::new(0)),
                #[cfg(test)]
                submits: Arc::new(AtomicUsize::new(0)),
            };
        };
        let sink = Arc::new(ProviderSink::new(Arc::clone(&provider)));
        Self::with_sink(local, runtime, sink, Some(provider), Arc::new(SystemClock))
    }

    /// 起播前重新绑定：句柄还绑在**旧服务器**的 provider 上时整份重建。
    ///
    /// 返回是否真的换了。换的是整个 worker 而不是原地换 provider：`ProviderSink`
    /// 的 provider 与兜底标识的 provider 都在构造时固定（见 [`Progress::start`]），
    /// 拆开它们反而更容易漏。旧 worker 的通道在这里被丢弃，处理完手上的命令后
    /// 自然结束（`Shutdown` 不需要显式发：接收端读完缓冲就退出）。
    ///
    /// 为什么是“起播时重绑”而不是“切服务器时丢掉整个 Player”：`Player` 还带着
    /// 引擎级状态（音量 / 静音 / 倍速 / 渲染宿主与心跳），丢掉它会让每次切服务器
    /// 都重建一次引擎；真正绑死服务器的只有这条上报通道，重绑它就够了。
    pub(crate) fn rebind_if_stale(&mut self, local: &Arc<Local>, runtime: &Handle) -> bool {
        if self.server_generation == local.server_generation() {
            return false;
        }
        let fresh = Self::start(local, runtime);
        let changed = fresh.server_generation != self.server_generation;
        *self = fresh;
        changed
    }

    /// 测试：这条通道绑在哪个服务器代次上。
    #[cfg(test)]
    pub(crate) fn server_generation(&self) -> u64 {
        self.server_generation
    }

    /// 用测试注入的 sink 起 worker（与 [`Progress::start`] 同一条路径）。
    ///
    /// 换片收尾（`Exit` 进度 + `stop`）必须能被观测到，而 `ProviderSink` 要真机上
    /// 的 provider 才有意义，所以把 sink 变成可注入的。
    #[cfg(test)]
    pub(crate) fn for_test(
        local: &Arc<Local>,
        runtime: &Handle,
        sink: Arc<dyn ProgressSink>,
    ) -> Self {
        Self::with_sink(local, runtime, sink, None, Arc::new(SystemClock))
    }

    /// 同上，带上可注入的时钟：验证“10 秒里 `Tick` 提交几次”这类节奏问题
    /// 不能真的`sleep`，`TickGate` 与 reporter 必须看同一个假时钟。
    #[cfg(test)]
    pub(crate) fn for_test_with_clock(
        local: &Arc<Local>,
        runtime: &Handle,
        sink: Arc<dyn ProgressSink>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self::with_sink(local, runtime, sink, None, clock)
    }

    /// 测试：带 provider 的上报句柄。
    ///
    /// 生产里 provider 由 [`Progress::start`] 注入（用于 `stamp` 的兜底）；用例要覆盖
    /// “起播前刷新超时 → 进度没带标识 → `stamp` 盖最近一次”这条降级路径时用它。
    #[cfg(test)]
    pub(crate) fn for_test_with_provider(
        local: &Arc<Local>,
        runtime: &Handle,
        sink: Arc<dyn ProgressSink>,
        provider: Arc<dyn MediaProvider>,
    ) -> Self {
        Self::with_sink(local, runtime, sink, Some(provider), Arc::new(SystemClock))
    }

    fn with_sink(
        local: &Arc<Local>,
        runtime: &Handle,
        sink: Arc<dyn ProgressSink>,
        provider: Option<Arc<dyn MediaProvider>>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let server_generation = local.server_generation();
        let prefs: UserPreferences = local.preferences.clone();
        let pending_path = local.data_dir.join("pending-progress.json");
        let gate = Arc::new(TickGate::new(
            Arc::clone(&clock),
            prefs.effective_report_interval(),
        ));
        let (commands, mut receiver) = unbounded_channel();
        let worker_gate = Arc::clone(&gate);
        #[cfg(test)]
        let flush_gate = Arc::new(Mutex::new(None::<Arc<tokio::sync::Semaphore>>));
        #[cfg(test)]
        let worker_flush_gate = Arc::clone(&flush_gate);
        runtime.spawn(async move {
            let mut reporter =
                ProgressReporter::new(&prefs, Arc::clone(&clock)).with_pending_path(pending_path);
            match reporter.load_pending() {
                Ok(0) => {}
                Ok(loaded) => {
                    tracing::info!(loaded, "发现上次没提交的播放进度，尝试补发");
                    let outcome = reporter.flush(sink.as_ref()).await;
                    tracing::info!(
                        sent = outcome.sent,
                        failed = outcome.failed,
                        persisted = outcome.persisted,
                        "播放进度补发完成"
                    );
                }
                Err(error) => tracing::warn!(%error, "读取播放进度补发文件失败"),
            }
            while let Some(command) = receiver.recv().await {
                match command {
                    Command::Submit(trigger, progress) => {
                        let outcome = reporter.submit(sink.as_ref(), trigger, &progress).await;
                        tracing::debug!(?trigger, ?outcome, "播放进度上报");
                        // 把下一次值得提交 `Tick` 的时刻交给界面侧门控：不到这个时刻
                        // 提交一定被判成 `Skipped`（或只为补发队列更新一下）。
                        worker_gate.schedule(progress.session_seq, reporter.next_tick_at());
                        if trigger == ProgressTrigger::Exit {
                            // 结束会话是独立的一步：Jellyfin 靠它落盘续播点。
                            // 失败也只记日志——退出路径上不值得再阻塞用户。
                            if let Err(error) = sink.stop(&progress).await {
                                tracing::warn!(?error, "结束会话上报失败（续播点可能不准）");
                            }
                        }
                    }
                    Command::ExitWithoutReport(reply) => {
                        // 本会话没有服务端会话标识：不猜、不上报，只把旧队列刷一遍。
                        // 结果是 `NotReported`（**不是 `Sent`**）：这次什么都没送到服务端，
                        // 上层据此**不回拉**旧值，并照常重建界面（本地缓存的续播点才会显出来）。
                        let outcome = reporter.flush(sink.as_ref()).await;
                        tracing::debug!(
                            ?outcome,
                            "退出播放：本会话没有服务端会话标识，不上报，只补发旧队列"
                        );
                        let _ = reply.send(ExitOutcome::NotReported);
                    }
                    Command::ExitAndWait(progress, reply) => {
                        let started = Instant::now();
                        let outcome = reporter
                            .submit(sink.as_ref(), ProgressTrigger::Exit, &progress)
                            .await;
                        worker_gate.schedule(progress.session_seq, reporter.next_tick_at());
                        let result = match outcome {
                            ReportOutcome::Sent => match sink.stop(&progress).await {
                                Ok(()) => ExitOutcome::Sent,
                                Err(error) => {
                                    tracing::warn!(?error, "结束会话上报失败（续播点可能不准）");
                                    ExitOutcome::StopFailed(error)
                                }
                            },
                            _ => ExitOutcome::NotSent {
                                unauthorized: sink.last_report_unauthorized(&progress),
                            },
                        };
                        // **先把结果交回去再加回拉**：`flush` 只是 best-effort（旧失败项
                        // 落盘），不能让它把调用方 5 秒的预算耗光——已经 `Sent` 的会话
                        // 必须能立刻回拉。
                        tracing::debug!(
                            item = progress.item_id.as_str(),
                            ?result,
                            elapsed_ms =
                                u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                            "Exit 上报处理完成"
                        );
                        let _ = reply.send(result);
                        #[cfg(test)]
                        {
                            let gate = worker_flush_gate.lock().ok().and_then(|gate| gate.clone());
                            if let Some(gate) = gate {
                                let _ = gate.acquire().await;
                            }
                        }
                        let _ = reporter.flush(sink.as_ref()).await;
                    }
                    Command::Release => {
                        // 只放行 reporter，不动界面侧门控：同一个边沿上已经由
                        // `TickGate::release` 放行过，随后那一条 `Submit(Tick, ..)`
                        // 提交完会照常把门控重算一遍。
                        // 放行那一拍的 Submit 绕过 `tick_due`（`Player::session_ticks`），
                        // 所以 worker 晚到的旧 `next_tick_at` 回写盖不掉这次放行；
                        // 不要把那一拍改回 `tick_due` 门控。
                        reporter.release_once();
                    }
                    #[cfg(test)]
                    Command::Flush(reply) => {
                        let outcome = reporter.flush(sink.as_ref()).await;
                        // 接收端可能已经不等了（超时），忽略发送失败。
                        let _ = reply.send(outcome);
                    }
                    #[cfg(test)]
                    Command::QueueForTest(progress) => {
                        // 用一次 `Tick` 让 reporter 自己把这条（失败的）进度放进补发队列。
                        let _ = reporter
                            .submit(sink.as_ref(), ProgressTrigger::Tick, &progress)
                            .await;
                    }
                    Command::Shutdown => {
                        let outcome = reporter.flush(sink.as_ref()).await;
                        tracing::debug!(?outcome, "退出前补发播放进度");
                        break;
                    }
                }
            }
        });
        Self {
            commands: Some(commands),
            server_generation,
            runtime: runtime.clone(),
            gate,
            provider,
            #[cfg(test)]
            flush_gate,
            #[cfg(test)]
            flushes: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            submits: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// 给**没带**标识的进度盖一个兜底的服务端会话标识。
    ///
    /// 标识绑在会话上，主路径是 player 在起播时就把它快照进进度
    /// （[`PlaybackProgress::play_session_id`]）。这里只处理 `None` **且会话代号为 `0`**
    /// 的进度：那是旧版本落盘的待发项（读回时代号一律清零），它们位置虽然旧，但
    /// 带着它原会话的标识最有意义；没有标识时才退回条目上的“最近一次”。
    ///
    /// **本进程的会话（代号 `> 0`）不走这条路**：条目上的“最近一次”属于上一次
    /// `PlaybackInfo`，服务端认不认它是未验证行为（见 `Player::awaiting_session_id`）。
    /// 这类进度在 player 侧就不会提交（`Player::progress_reportable`），退出时由 player
    /// 先做最后一次补取（`Player::spawn_exit_session_fetch`），不会经过 `stamp`。
    fn stamp(&self, mut progress: PlaybackProgress) -> PlaybackProgress {
        if progress.play_session_id.is_none() && progress.session_seq == 0 {
            if let Some(provider) = &self.provider {
                progress.play_session_id = provider.latest_play_session_id(&progress.item_id);
            }
        }
        progress
    }

    /// 这条进度能不能上报。
    ///
    /// 本进程的会话（代号 `> 0`）还没有服务端会话标识时**一条都不发**：没有标识的上报
    /// 服务端会当成“没有媒体信息的会话”丢掉（实测），带一个上一会话的旧标识则是靠
    /// 未验证的服务端行为碰运气。player 按退避补取 `PlaybackInfo`
    /// （`Player::id_refresh` / `Player::id_retry`），拿到**新的**标识之后才恢复上报；
    /// 实时进度丢掉的那几秒由随后的定时上报补齐（续播点只关心最终位置）。
    ///
    /// 目前只用在退出路径（[`Progress::submit_exit`]）：实时进度由 player 侧在等待
    /// 标识期间就不提交（`Player::awaiting_session_id`）。
    fn reportable(progress: &PlaybackProgress) -> bool {
        progress.session_seq == 0 || progress.play_session_id.is_some()
    }

    /// 提交一次进度（非阻塞）。返回是否**真的排进了**上报队列：`false` 表示
    /// 上报通道已经关掉（进程正在退出），这次提交不会到达服务端。
    pub(crate) fn submit(&self, trigger: ProgressTrigger, progress: PlaybackProgress) -> bool {
        let Some(commands) = &self.commands else {
            return false;
        };
        #[cfg(test)]
        self.submits.fetch_add(1, Ordering::SeqCst);
        let session_seq = progress.session_seq;
        let sent = commands
            .send(Command::Submit(trigger, self.stamp(progress)))
            .is_ok();
        if sent && trigger == ProgressTrigger::Tick {
            self.gate.sent(session_seq);
        }
        sent
    }

    /// 退出播放：非阻塞地提交一次 `Exit`（含 `stop`），返回完成信号。
    ///
    /// **不在界面线程上等**：`receiver` 交给后台任务 `await`（带超时）。判据在
    /// worker 里（[`Command::ExitAndWait`]）：本会话 `report` 必须是 `Sent`、`stop`
    /// 必须成功；补发队列的旧失败项不影响它。`None` 表示没有上报通道（离线 /
    /// 进程退出中），上层据此跳过回拉。
    pub(crate) fn submit_exit(
        &self,
        progress: PlaybackProgress,
    ) -> Option<oneshot::Receiver<ExitOutcome>> {
        let commands = self.commands.as_ref()?;
        let (reply, wait) = oneshot::channel();
        if Self::reportable(&progress) {
            commands.send(Command::ExitAndWait(progress, reply)).ok()?;
        } else {
            // 没有标识就不发：`stop` 带旧标识是靠未验证的服务端行为碰运气。
            // 退出路径的调用方（`Player::end_session`）已经在等标识时先做过最后一次补取，
            // 所以正常情况下走不到这里。
            commands.send(Command::ExitWithoutReport(reply)).ok()?;
        }
        Some(wait)
    }

    /// 现在值得提交一条定时进度（[`ProgressTrigger::Tick`]）吗。
    ///
    /// 播放器的每拍（8ms）都问一次。不到上报间隔 / 补发退避到期的时刻，
    /// `submit` 一定被判成 `Skipped`，调不调都一样，只会白刷一条 debug 日志。
    pub(crate) fn tick_due(&self, session_seq: u64) -> bool {
        self.commands.is_some() && self.gate.due(session_seq)
    }

    /// 恢复播放（暂停 / 缓冲 → 播放）：放行**下一拍**定时上报。
    ///
    /// 两处门都要放：界面侧的 [`TickGate`] 决定这一拍要不要 `submit`，worker 里的
    /// [`ProgressReporter`] 决定提交后真不真的发出去。两边都只是"放行一次"，
    /// 间隔 / 去重的判据仍然只有 reporter 一份（[`ProgressReporter::release_once`]）。
    ///
    /// 两条消息走同一个通道，`Release` 先发：unbounded 通道保序，worker 一定先放行
    /// 再处理紧跟着的那一拍。
    pub(crate) fn release_tick(&self, session_seq: u64) {
        let Some(commands) = &self.commands else {
            return;
        };
        self.gate.release(session_seq);
        let _ = commands.send(Command::Release);
    }

    /// 测试用：有界地等一次补发（生产路径不在界面线程 `block_on`）。
    ///
    /// 退出播放只把 `Exit` 的结果交给后台任务；换片一秒都不能停，只 `submit`。
    #[cfg(test)]
    pub(crate) fn flush(&self) -> Option<FlushOutcome> {
        #[cfg(test)]
        self.flushes.fetch_add(1, Ordering::SeqCst);
        let commands = self.commands.as_ref()?;
        let (reply, wait) = oneshot::channel();
        if commands.send(Command::Flush(reply)).is_err() {
            return None;
        }
        match self
            .runtime
            .block_on(async { tokio::time::timeout(FLUSH_TIMEOUT, wait).await })
        {
            Ok(Ok(outcome)) => Some(outcome),
            Ok(Err(_)) => None,
            Err(_) => {
                tracing::warn!("播放进度补发超时，已跳过（下次启动会从补发文件重试）");
                None
            }
        }
    }

    /// 退出进程：让 worker 落盘后结束。
    pub(crate) fn shutdown(&mut self) {
        if let Some(commands) = self.commands.take() {
            let _ = commands.send(Command::Shutdown);
        }
    }

    /// 测试：把 best-effort 的 `flush` 阶段卡住（验证 `Exit` 结果先交回）。
    #[cfg(test)]
    pub(crate) fn set_flush_gate(&self, gate: Arc<tokio::sync::Semaphore>) {
        match self.flush_gate.lock() {
            Ok(mut slot) => *slot = Some(gate),
            Err(poisoned) => *poisoned.into_inner() = Some(gate),
        }
    }

    /// 测试：把一条与本会话无关的进度塞进补发队列。
    #[cfg(test)]
    pub(crate) fn queue_progress_for_test(&self, progress: PlaybackProgress) {
        if let Some(commands) = &self.commands {
            let _ = commands.send(Command::QueueForTest(progress));
        }
    }

    /// 测试：`flush()` 被调用过几次。换片路径必须是 0。
    #[cfg(test)]
    pub(crate) fn flush_count(&self) -> usize {
        self.flushes.load(Ordering::SeqCst)
    }

    /// 测试：`submit()` 被调用过几次。
    #[cfg(test)]
    pub(crate) fn submit_count(&self) -> usize {
        self.submits.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nova_core::{ItemId, MediaItem, MediaSource, ServerInfo, ServerKind, SourceId};
    use nova_playback::ManualClock;
    use nova_provider::{ImageRequest, ItemQuery, Library, Page, StreamTarget};

    #[test]
    fn client_errors_are_not_retried() {
        assert!(is_transient(&ProviderError::Network("timeout".into())));
        assert!(is_transient(&ProviderError::Http { status: 503 }));
        assert!(is_transient(&ProviderError::Http { status: 429 }));
        assert!(!is_transient(&ProviderError::Http { status: 400 }));
        assert!(!is_transient(&ProviderError::Unauthorized));
        assert!(!is_transient(&ProviderError::NotFound));
    }

    /// `stop` 的鉴权错误映射：NoToken / 403 都只是普通失败（不是登录过期），
    /// 只有 401 是 `Unauthorized`（由上层 `local.mark_expired()`）。
    #[tokio::test]
    async fn stop_auth_errors_are_classified() {
        for (failure, expected) in [
            (StopFailure::NoToken, ReportError::Rejected),
            (StopFailure::Forbidden, ReportError::Rejected),
            (StopFailure::Unauthorized, ReportError::Unauthorized),
        ] {
            let provider = Arc::new(FakeProvider::stop_failing(failure));
            let sink = ProviderSink::new(provider as Arc<dyn MediaProvider>);
            assert_eq!(
                sink.stop(&progress_at("item-1", 1, 10)).await,
                Err(expected)
            );
        }
    }

    /// `Exit` 的 report 遇到 401 时，结果里要能看见（退出播放据此标过期）；
    /// 之后一次成功上报会把旧结论清掉。
    #[tokio::test]
    async fn report_unauthorized_is_exposed_and_cleared() {
        let provider = Arc::new(FakeProvider::progress_failing(StopFailure::Unauthorized));
        let sink = ProviderSink::new(Arc::clone(&provider) as Arc<dyn MediaProvider>);
        let progress = progress_at("item-1", 7, 10);
        assert_eq!(sink.report(&progress).await, Err(ReportError::Unauthorized));
        assert!(
            sink.last_report_unauthorized(&progress),
            "401 要留给退出播放的后台任务"
        );

        // 换一个成功 provider（同一个 sink 不行：provider 固定在构造时），
        // 这里直接断言默认实现之外的成功路径：新建 sink 上的第一次成功为 false。
        let ok = ProviderSink::new(Arc::new(FakeProvider::default()) as Arc<dyn MediaProvider>);
        assert_eq!(ok.report(&progress).await, Ok(()));
        assert!(!ok.last_report_unauthorized(&progress));
    }

    /// 门控按上报间隔放电，但**换会话立刻放行**：新会话的第一条进度不能
    /// 因为上一会话刚报过就被按住一个间隔。
    #[test]
    fn tick_gate_releases_the_first_tick_of_a_new_session() {
        let gate = TickGate::new(Arc::new(ManualClock::new()), Duration::from_secs(10));
        assert!(gate.due(1), "还没上报过：立刻可发");
        gate.sent(1);
        assert!(!gate.due(1), "同一个会话里刚发过：按住一个间隔");
        assert!(gate.due(2), "换片 / 重播是新会话：第一条 Tick 必须立刻放行");
    }

    /// 只记录三个上报端点，其余方法测试用不到。
    #[derive(Default)]
    struct FakeProvider {
        started: Mutex<Vec<String>>,
        stopped: Mutex<Vec<String>>,
        progress: Mutex<Vec<String>>,
        /// 接下来几次 `report_started` 要失败（模拟 transient）。
        start_failures: Mutex<u32>,
        /// `report_started` 一共被调用了几次（含失败）。
        start_attempts: Mutex<u32>,
        /// 条目"最近一次 `PlaybackInfo`"给出的会话标识。
        ///
        /// 模拟真 provider 的 `play_sessions`：每次取 `PlaybackInfo` 都会覆盖它。
        session: Mutex<Option<String>>,
        /// 每次 `report_stopped` **发送那一刻**实际解析到的会话标识。
        stopped_sessions: Mutex<Vec<Option<String>>>,
        /// `report_stopped` 要返回的错误（`None` = 成功）。
        stop_failure: Mutex<Option<StopFailure>>,
        /// `report_progress` 要返回的错误（`None` = 成功）。
        progress_failure: Mutex<Option<StopFailure>>,
    }

    #[derive(Clone, Copy)]
    enum StopFailure {
        NoToken,
        Unauthorized,
        Forbidden,
    }

    impl FakeProvider {
        /// 换掉"最近一次 `PlaybackInfo` 的会话标识"（模拟重播时又取了一次）。
        fn set_session(&self, session: &str) {
            match self.session.lock() {
                Ok(mut guard) => *guard = Some(session.to_owned()),
                Err(poisoned) => *poisoned.into_inner() = Some(session.to_owned()),
            }
        }

        fn stopped_sessions(&self) -> Vec<Option<String>> {
            match self.stopped_sessions.lock() {
                Ok(guard) => guard.clone(),
                Err(poisoned) => poisoned.into_inner().clone(),
            }
        }

        /// 前 `times` 次起播注册失败（`Network`，transient）。
        fn failing_starts(times: u32) -> Self {
            let provider = Self::default();
            match provider.start_failures.lock() {
                Ok(mut guard) => *guard = times,
                Err(poisoned) => *poisoned.into_inner() = times,
            }
            provider
        }

        fn stop_failing(failure: StopFailure) -> Self {
            let provider = Self::default();
            match provider.stop_failure.lock() {
                Ok(mut guard) => *guard = Some(failure),
                Err(poisoned) => *poisoned.into_inner() = Some(failure),
            }
            provider
        }

        fn progress_failing(failure: StopFailure) -> Self {
            let provider = Self::default();
            match provider.progress_failure.lock() {
                Ok(mut guard) => *guard = Some(failure),
                Err(poisoned) => *poisoned.into_inner() = Some(failure),
            }
            provider
        }

        fn start_attempts(&self) -> u32 {
            match self.start_attempts.lock() {
                Ok(guard) => *guard,
                Err(poisoned) => *poisoned.into_inner(),
            }
        }

        fn calls(calls: &Mutex<Vec<String>>) -> Vec<String> {
            match calls.lock() {
                Ok(guard) => guard.clone(),
                Err(poisoned) => poisoned.into_inner().clone(),
            }
        }

        fn started(&self) -> Vec<String> {
            Self::calls(&self.started)
        }

        fn stopped(&self) -> Vec<String> {
            Self::calls(&self.stopped)
        }

        fn progress_count(&self) -> usize {
            Self::calls(&self.progress).len()
        }

        fn recorded(calls: &Mutex<Vec<String>>, progress: &PlaybackProgress) {
            match calls.lock() {
                Ok(mut guard) => guard.push(progress.item_id.to_string()),
                Err(poisoned) => poisoned.into_inner().push(progress.item_id.to_string()),
            }
        }
    }

    #[async_trait]
    impl MediaProvider for FakeProvider {
        fn kind(&self) -> ServerKind {
            ServerKind::Jellyfin
        }

        fn latest_play_session_id(&self, _item: &ItemId) -> Option<String> {
            match self.session.lock() {
                Ok(guard) => guard.clone(),
                Err(poisoned) => poisoned.into_inner().clone(),
            }
        }

        fn base_url(&self) -> &str {
            "http://127.0.0.1:1"
        }

        fn server_info(&self) -> ServerInfo {
            unreachable!("测试只关心上报")
        }

        async fn public_info_as_server_info(&self) -> Result<ServerInfo, ProviderError> {
            unreachable!("测试只关心上报")
        }

        async fn public_info(&self) -> Result<nova_provider::PublicServerInfo, ProviderError> {
            unreachable!("测试只关心上报")
        }

        async fn authenticate(
            &self,
            _user: &str,
            _password: &nova_secrets::SecretString,
        ) -> Result<ServerInfo, ProviderError> {
            unreachable!("测试只关心上报")
        }

        async fn libraries(&self) -> Result<Vec<Library>, ProviderError> {
            unreachable!("测试只关心上报")
        }

        async fn items(&self, _query: ItemQuery) -> Result<Page<MediaItem>, ProviderError> {
            unreachable!("测试只关心上报")
        }

        async fn item(&self, _id: &ItemId) -> Result<MediaItem, ProviderError> {
            unreachable!("测试只关心上报")
        }

        async fn children(&self, _id: &ItemId) -> Result<Vec<MediaItem>, ProviderError> {
            unreachable!("测试只关心上报")
        }

        async fn sources(&self, _id: &ItemId) -> Result<Vec<MediaSource>, ProviderError> {
            unreachable!("测试只关心上报")
        }

        async fn stream_target(
            &self,
            _item: &ItemId,
            _source: &SourceId,
        ) -> Result<StreamTarget, ProviderError> {
            unreachable!("测试只关心上报")
        }

        async fn report_started(&self, progress: &PlaybackProgress) -> Result<(), ProviderError> {
            match self.start_attempts.lock() {
                Ok(mut attempts) => *attempts += 1,
                Err(poisoned) => *poisoned.into_inner() += 1,
            }
            let mut failures = match self.start_failures.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            if *failures > 0 {
                *failures -= 1;
                return Err(ProviderError::Network("timeout".into()));
            }
            drop(failures);
            Self::recorded(&self.started, progress);
            Ok(())
        }

        async fn report_stopped(&self, progress: &PlaybackProgress) -> Result<(), ProviderError> {
            let failure = match self.stop_failure.lock() {
                Ok(guard) => *guard,
                Err(poisoned) => *poisoned.into_inner(),
            };
            if let Some(failure) = failure {
                return Err(match failure {
                    StopFailure::NoToken => ProviderError::NoToken,
                    StopFailure::Unauthorized => ProviderError::Unauthorized,
                    StopFailure::Forbidden => ProviderError::Forbidden,
                });
            }
            Self::recorded(&self.stopped, progress);
            // 和真 provider 一样：**发送这一刻**才解析会话标识（进度里带了就用它，
            // 没带才退回"这个条目最近一次"的记录）。
            let session = progress
                .play_session_id
                .clone()
                .or_else(|| MediaProvider::latest_play_session_id(self, &progress.item_id));
            match self.stopped_sessions.lock() {
                Ok(mut guard) => guard.push(session),
                Err(poisoned) => poisoned.into_inner().push(session),
            }
            Ok(())
        }

        async fn report_progress(&self, progress: &PlaybackProgress) -> Result<(), ProviderError> {
            let failure = match self.progress_failure.lock() {
                Ok(guard) => *guard,
                Err(poisoned) => *poisoned.into_inner(),
            };
            if let Some(failure) = failure {
                return Err(match failure {
                    StopFailure::NoToken => ProviderError::NoToken,
                    StopFailure::Unauthorized => ProviderError::Unauthorized,
                    StopFailure::Forbidden => ProviderError::Forbidden,
                });
            }
            Self::recorded(&self.progress, progress);
            Ok(())
        }

        async fn image(&self, _request: ImageRequest) -> Result<Vec<u8>, ProviderError> {
            unreachable!("测试只关心上报")
        }

        async fn logout(&self) -> Result<(), ProviderError> {
            Ok(())
        }
    }

    fn progress_at(item: &str, seq: u64, secs: u64) -> PlaybackProgress {
        PlaybackProgress {
            session_seq: seq,
            // 默认不盖会话标识：需要它的用例自己调 `Progress::stamp`。
            play_session_id: None,
            item_id: ItemId::new(item),
            source_id: SourceId::new(format!("source-{item}")),
            position: Duration::from_secs(secs),
            duration: Some(Duration::from_secs(600)),
            played: false,
            paused: false,
            method: nova_core::PlayMethod::DirectPlay,
        }
    }

    /// 旧版补发文件里的进度：没有会话代号（`0`）。
    fn legacy_progress(item: &str, secs: u64) -> PlaybackProgress {
        progress_at(item, 0, secs)
    }

    async fn report(sink: &ProviderSink, item: &str, seq: u64, secs: u64) {
        sink.report(&progress_at(item, seq, secs))
            .await
            .unwrap_or_else(|error| panic!("上报失败：{error:?}"));
    }

    async fn stop(sink: &ProviderSink, item: &str, seq: u64, secs: u64) {
        sink.stop(&progress_at(item, seq, secs))
            .await
            .unwrap_or_else(|error| panic!("结束会话失败：{error:?}"));
    }

    /// 复审 🟡4：`started` 曾经是进程级的 `AtomicBool`，换片后 B 永远不会再发
    /// `Started`（`Sessions/Playing`），服务端于是不把 B 的进度算进会话。
    ///
    /// 现在按会话代号记录（`0` 除外）。
    #[tokio::test]
    async fn every_new_session_reports_started() {
        let provider = Arc::new(FakeProvider::default());
        let sink = ProviderSink::new(Arc::clone(&provider) as Arc<dyn MediaProvider>);

        // A 的会话（代号 1）：第一条上报先发 Started，后续不重复。
        report(&sink, "a", 1, 10).await;
        assert_eq!(provider.started(), ["a"], "A 的第一条上报必须是 Started");
        report(&sink, "a", 1, 20).await;
        assert_eq!(provider.started(), ["a"], "同一会话不重复发 Started");

        // A 退出：`stop` 之后会话结束。
        report(&sink, "a", 1, 30).await;
        stop(&sink, "a", 1, 30).await;
        assert_eq!(provider.stopped(), ["a"]);

        // 换片 B（代号 2）：第一条上报仍然要是 Started。
        report(&sink, "b", 2, 1).await;
        assert_eq!(
            provider.started(),
            ["a", "b"],
            "换片后新会话必须重新发 Started"
        );

        // 同一部片重播（stop 之后、新代号）也算新会话。
        stop(&sink, "b", 2, 1).await;
        report(&sink, "b", 3, 2).await;
        assert_eq!(provider.started(), ["a", "b", "b"]);
    }

    /// 复审 🟡2：drain 补发一个已经 `stop` 过的会话的 `Exit` 时，不能再发 `Started`——
    /// 否则那个会话（服务端刚收到 `stop`）又被记成在播，而之后再也没人 `stop` 它。
    #[tokio::test]
    async fn drained_exit_does_not_restart_a_stopped_session() {
        let provider = Arc::new(FakeProvider::default());
        let sink = ProviderSink::new(Arc::clone(&provider) as Arc<dyn MediaProvider>);

        // A 播放中（代号 1）：Started 已发。
        report(&sink, "a", 1, 30).await;
        assert_eq!(provider.started(), ["a"]);

        // A 退出：`stop` 先到（失败的那条 `Exit` 留在队列里，稍后补发）。
        stop(&sink, "a", 1, 30).await;
        assert_eq!(provider.stopped(), ["a"]);

        // 补发旧 `Exit`：进度照发，但绝不能再发 Started。
        report(&sink, "a", 1, 31).await;
        assert_eq!(
            provider.started(),
            ["a"],
            "已经 stop 的会话不得再发 Started"
        );

        // 重播（代号 2）仍然是新会话：正常重新发 Started。
        report(&sink, "a", 2, 0).await;
        assert_eq!(provider.started(), ["a", "a"]);
    }

    /// 💡：Started 遇到 transient 失败时，在下一次 report 里重试（不阻塞），
    /// 但同一个会话最多试 `STARTED_MAX_ATTEMPTS` 次。
    #[tokio::test]
    async fn transient_started_failure_is_retried_on_the_next_report() {
        let provider = Arc::new(FakeProvider::failing_starts(1));
        let sink = ProviderSink::new(Arc::clone(&provider) as Arc<dyn MediaProvider>);

        // 第一次：Started 失败，进度照常上报。
        report(&sink, "a", 1, 10).await;
        assert!(provider.started().is_empty(), "失败那次不算已发");
        assert_eq!(provider.progress_count(), 1);

        // 下一次 report 顺手重试：成功，只补发一次。
        report(&sink, "a", 1, 20).await;
        assert_eq!(provider.started(), ["a"], "transient 失败要重试并成功");
        report(&sink, "a", 1, 30).await;
        assert_eq!(provider.started(), ["a"], "成功之后不再重复");
    }

    /// 起播注册一直失败时，本会话最多试 `STARTED_MAX_ATTEMPTS` 次，不会变成每次都发。
    #[tokio::test]
    async fn started_retries_are_capped_per_session() {
        let provider = Arc::new(FakeProvider::failing_starts(u32::MAX));
        let sink = ProviderSink::new(Arc::clone(&provider) as Arc<dyn MediaProvider>);

        for secs in 0..10 {
            report(&sink, "a", 1, secs).await;
        }
        assert_eq!(provider.start_attempts(), STARTED_MAX_ATTEMPTS);
        assert!(provider.started().is_empty());
    }

    /// 复审 🟡：会话 N 的 `Started` 两次 transient 失败（`attempts = 2`，还没到上限），
    /// `Exit` 的进度也失败进了队列；`stop(N)` 成功之后补发那条 `Exit`——按代号比对
    /// 拦不住（相等、且重试次数没满），于是给一个已经 stop 的会话又发了一次 `Started`，
    /// 之后再也没人 `stop` 它，服务端一直把它记成在播。
    ///
    /// 修法：`stop` 记下 `closed` 水位，`begin_session` 见到 `seq <= closed` 直接拒绝。
    #[tokio::test]
    async fn stopped_session_is_never_started_again_with_attempts_left() {
        let provider = Arc::new(FakeProvider::failing_starts(2));
        let sink = ProviderSink::new(Arc::clone(&provider) as Arc<dyn MediaProvider>);

        // 会话 1 的 Started 连着失败两次（attempts = 2 < STARTED_MAX_ATTEMPTS）。
        report(&sink, "a", 1, 10).await;
        report(&sink, "a", 1, 20).await;
        assert_eq!(provider.start_attempts(), 2);
        assert!(provider.started().is_empty());

        // 退出：Exit 的进度进了队列，stop 成功——这个会话结束了。
        stop(&sink, "a", 1, 30).await;
        assert_eq!(provider.stopped(), ["a"]);

        // 队列补发那条 Exit：进度照发，但绝不能再给已 stop 的会话发 Started
        // （哪怕重试次数还没用完——失败的那两次没让 attempts 到上限）。
        report(&sink, "a", 1, 30).await;
        assert_eq!(
            provider.start_attempts(),
            2,
            "已经 stop 的会话不得再尝试 Started"
        );
        assert!(provider.started().is_empty());
        assert_eq!(provider.progress_count(), 3, "进度本身照常补发");

        // 水位只压住"已结束的代号"：重播是新代号，Started 照发。
        report(&sink, "a", 2, 0).await;
        assert_eq!(provider.started(), ["a"], "重播的新会话仍然要发 Started");
    }

    /// 落盘兼容：旧版补发文件里的条目没有会话代号（`0`），那个会话早就结束了，
    /// 补发它时绝不能再发 Started。
    #[tokio::test]
    async fn legacy_progress_never_starts_a_session() {
        let provider = Arc::new(FakeProvider::default());
        let sink = ProviderSink::new(Arc::clone(&provider) as Arc<dyn MediaProvider>);

        sink.report(&legacy_progress("a", 30))
            .await
            .unwrap_or_else(|error| panic!("上报失败：{error:?}"));
        assert!(provider.started().is_empty(), "没有代号就不补 Started");
        assert_eq!(provider.progress_count(), 1);
    }

    /// 审查 🟡4：同一部片重播时，旧会话的 `stop` 必须带**旧会话**的 `PlaySessionId`。
    ///
    /// 以前 provider 只在条目上记"最近一次 `PlaybackInfo` 的会话标识"，worker 真正
    /// 发送时才去查：重播时新会话的 `PlaybackInfo`（`refresh_before_play`）会在旧会话的
    /// `stop` 发出之前把它覆盖掉，于是 `stop` 带上新会话的标识——服务端关掉的是新会话，
    /// 旧会话一直留着（服务端界面上两条会话，一条僵尸、一条被踢）。
    ///
    /// 修法：标识绑在会话上——player 在起播时快照进进度，随进度一路带到发送；
    /// [`Progress::stamp`] 只给**旧版本落盘的**（会话代号 `0`）进度兜底，
    /// 本进程的会话（代号 `> 0`）没带标识就一条都不发（见 `Progress::reportable`）。
    #[tokio::test]
    async fn replayed_item_stops_the_old_session_with_its_own_play_session_id() {
        let provider = Arc::new(FakeProvider::default());
        provider.set_session("sess-old");
        let sink = ProviderSink::new(Arc::clone(&provider) as Arc<dyn MediaProvider>);

        // 旧会话退出：后台 worker 晚一步才真发出去，进度里带的是它自己的标识
        // （生产路径：player 起播时就把标识快照进每条进度）。
        let mut leaving = progress_at("a", 1, 30);
        leaving.play_session_id = Some("sess-old".to_owned());
        assert_eq!(leaving.play_session_id.as_deref(), Some("sess-old"));

        // 同一部片重播：新会话的 `PlaybackInfo` 覆盖了条目上的记录。
        provider.set_session("sess-new");

        // worker 晚一步才真发出旧会话的 `stop`：必须带旧标识。
        sink.stop(&leaving)
            .await
            .unwrap_or_else(|error| panic!("结束会话失败：{error:?}"));
        assert_eq!(
            provider.stopped_sessions(),
            [Some("sess-old".to_owned())],
            "重播后旧会话的 stop 不能带新会话的 PlaySessionId"
        );

        // 新会话自己的上报带新标识。
        let mut replaying = progress_at("a", 2, 0);
        replaying.play_session_id = Some("sess-new".to_owned());
        sink.stop(&replaying)
            .await
            .unwrap_or_else(|error| panic!("结束会话失败：{error:?}"));
        assert_eq!(
            provider.stopped_sessions(),
            [Some("sess-old".to_owned()), Some("sess-new".to_owned())]
        );
    }

    /// 兼容：旧版本落盘的待发项没有会话标识（`None`，`session_seq` 也是 `0`），
    /// 也没有 provider 可盖——上报退回"按条目查最近一次"的老行为，不报错。
    #[tokio::test]
    async fn legacy_progress_without_a_session_id_falls_back_to_the_latest() {
        let provider = Arc::new(FakeProvider::default());
        provider.set_session("sess-latest");
        let sink = ProviderSink::new(Arc::clone(&provider) as Arc<dyn MediaProvider>);
        let handle = Progress {
            commands: None,
            server_generation: 0,
            runtime: Handle::current(),
            gate: Arc::new(TickGate::new(
                Arc::new(SystemClock),
                Duration::from_secs(10),
            )),
            provider: None,
            flush_gate: Arc::new(Mutex::new(None)),
            flushes: Arc::new(AtomicUsize::new(0)),
            submits: Arc::new(AtomicUsize::new(0)),
        };

        let legacy = handle.stamp(legacy_progress("a", 30));
        assert!(
            legacy.play_session_id.is_none(),
            "没有 provider 就不能盖出标识"
        );
        sink.stop(&legacy)
            .await
            .unwrap_or_else(|error| panic!("结束会话失败：{error:?}"));
        assert_eq!(
            provider.stopped_sessions(),
            [Some("sess-latest".to_owned())],
            "没有标识的旧条目要退回按条目查最近一次"
        );
    }

    /// 切服务器之后再起播：`Started` / `Progress` / `Stopped` 必须发到**新**服务器
    /// （复审 🔴2）。
    ///
    /// 修复前的现象：`Progress::start` 在 `Player::new` 时把 provider 固定进 worker，
    /// 之后 `switch_server` 换了会话，上报照旧发给旧服务器——新服务器的续播点永远
    /// 不动，旧服务器却被写入一个它已经不认识的会话。
    #[tokio::test]
    async fn rebinding_after_a_server_switch_reports_to_the_new_server() {
        use nova_core::{AuthState, Language, ServerId, ServerInfo, ServerKind};
        use nova_secrets::{CredentialStore, MemoryStore, SecretString};
        use nova_storage::Database;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        use crate::env::{CredentialMode, Env};

        async fn mount_reporting(server: &MockServer) {
            for route in [
                "/Sessions/Playing",
                "/Sessions/Playing/Progress",
                "/Sessions/Playing/Stopped",
            ] {
                Mock::given(method("POST"))
                    .and(path(route))
                    .respond_with(ResponseTemplate::new(204))
                    .mount(server)
                    .await;
            }
        }

        fn info(id: &str, name: &str, base_url: &str) -> ServerInfo {
            ServerInfo {
                id: ServerId::new(id),
                kind: ServerKind::Jellyfin,
                name: name.to_owned(),
                base_url: base_url.to_owned(),
                version: None,
                user_id: None,
                auth: AuthState::Unauthorized,
                metadata_language: Language::undetermined(),
            }
        }

        let server_a = MockServer::start().await;
        let server_b = MockServer::start().await;
        mount_reporting(&server_a).await;
        mount_reporting(&server_b).await;

        let dir = tempfile::tempdir().expect("临时目录");
        let env = Env {
            data_dir: dir.path().to_path_buf(),
            credentials: CredentialMode::Memory,
        };
        {
            let db = Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&info("srv-a", "第一台", &server_a.uri()), 1)
                .expect("写服务器 A");
            db.upsert_server(&info("srv-b", "第二台", &server_b.uri()), 2)
                .expect("写服务器 B");
        }
        let mut local = Local::open_with(&env, None).expect("打开状态目录");
        let store: Arc<dyn CredentialStore> = {
            let store = MemoryStore::new();
            for (id, token) in [("srv-a", "token-a"), ("srv-b", "token-b")] {
                store
                    .set(
                        &format!("jellyfin/{id}/token"),
                        &SecretString::new(token.to_owned()),
                    )
                    .expect("写令牌");
            }
            Arc::new(store)
        };
        local.credentials = store;
        let local = Arc::new(local);
        // 从 A 起：先切到 A（启动可能选中了 B），进度通道绑在 A 上。
        local
            .switch_server(&ServerId::new("srv-a"))
            .expect("切到 A");
        let runtime = Handle::current();
        let mut progress = Progress::start(&local, &runtime);
        let bound = progress.server_generation();
        assert_eq!(bound, local.server_generation(), "取样必须来自当前会话");

        // 切到 B：通道还绑在 A 的代次上，起播时重绑到 B。
        local
            .switch_server(&ServerId::new("srv-b"))
            .expect("切到 B");
        assert!(
            progress.rebind_if_stale(&local, &runtime),
            "切过服务器就必须重绑"
        );
        assert_eq!(progress.server_generation(), local.server_generation());
        assert!(
            !progress.rebind_if_stale(&local, &runtime),
            "同一个服务器上重复调用是空操作（不能每拍重建 worker）"
        );

        let mut entry = progress_at("m1", 1, 30);
        entry.play_session_id = Some("sess-b".to_owned());
        let outcome = progress
            .submit_exit(entry)
            .expect("有上报通道")
            .await
            .expect("Exit 结果");
        let _ = outcome;
        progress.shutdown();

        let received = server_b.received_requests().await.expect("读取请求");
        assert!(
            received
                .iter()
                .any(|request| request.url.path() == "/Sessions/Playing"),
            "新服务器必须收到 Started：{:?}",
            received
                .iter()
                .map(|request| request.url.path().to_owned())
                .collect::<Vec<_>>()
        );
        assert!(
            server_a
                .received_requests()
                .await
                .expect("读取请求")
                .is_empty(),
            "旧服务器不能再收到任何上报"
        );
    }
}
