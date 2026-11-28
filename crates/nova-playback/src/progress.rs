// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 进度上报：节奏、去重、失败退避重试、落盘补发。
//!
//! # 节奏
//!
//! - 播放中按 [`UserPreferences::effective_report_interval`]（默认 10 秒，最少 5 秒）上报；
//!   调用方的定时驱动可能快得多（播放器每 8ms 一拍），按 [`ProgressReporter::next_tick_at`]
//!   门控就行：不到时刻的 `submit(Tick, ..)` 一定是 `Skipped`，只会白刷日志；
//! - 暂停 / 切轨 / seek / 退出立即上报（[`ProgressTrigger`]）；
//! - 位置与状态都没变的重复上报会被去重掉——但 [`ProgressTrigger::Exit`] 例外，
//!   规范要求"退出前必须提交一次进度"，宁可多一条请求。
//! - 会话身份是 `(代号 + 条目 + 资源)`：代号（[`PlaybackProgress::session_seq`]）由
//!   player 每次起播递增，所以**同一部片重播也是新会话**——队列里上一会话的待发项
//!   不会把新会话的第一次上报压成 `refresh_pending`。
//!
//! # 失败
//!
//! 上报失败不能阻塞播放：可重试的错误进队列，按 1s → 2s → 4s … 最多 60s 退避；
//! 不可重试的错误（认证失效、404、服务端拒绝）直接丢弃——重试只会继续失败。
//! 退出前用 [`ProgressReporter::flush`] 尽力补发一次，仍失败就把队列写到
//! `<data>/pending-progress.json`（路径由调用方给），下次启动
//! [`ProgressReporter::load_pending`] 读回后补发并删除文件。
//!
//! 为什么不进 `nova-storage` 的偏好表：偏好表是"单键 JSON"，塞一个会随播放频繁变化的队列进去
//! 会跟偏好写入互相覆盖；换张表又要把 schema 迁移甩给别的 crate。一个独立小文件更简单，
//! 也更容易在数据库坏掉时救回来。
//!
//! 时间全部走 [`Clock`]，所以测试可以确定性地验证"第 9 秒不上报、第 10 秒上报"和退避序列。

use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use nova_core::{ItemId, PlaybackProgress, SourceId, UserPreferences};
use serde::{Deserialize, Serialize};

use crate::clock::Clock;

/// 首次失败后的重试间隔。
const RETRY_BASE: Duration = Duration::from_secs(1);
/// 重试间隔上限。
const RETRY_MAX: Duration = Duration::from_secs(60);
/// 落盘文件格式版本。
const PENDING_VERSION: u32 = 1;

/// 上报时机。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgressTrigger {
    /// 定时驱动（通常会话的 500 ms 心跳）。
    Tick,
    /// 暂停。
    Pause,
    /// 切换音轨 / 字幕。
    TrackChange,
    /// seek 之后。
    Seek,
    /// 退出播放页 / 退出进程。
    Exit,
}

/// 上报失败原因。只决定"要不要重试"，不进用户文案。
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ReportError {
    /// 网络或服务端暂时不可用（超时、连接重置、5xx）。
    #[error("网络或服务端暂时不可用")]
    Transient,
    /// 登录状态失效，重试没有意义。
    #[error("登录状态失效")]
    Unauthorized,
    /// 服务端明确拒绝了这条进度（4xx）。
    #[error("服务端拒绝了这条进度")]
    Rejected,
}

impl ReportError {
    /// 是否值得退避重试。
    pub fn is_retryable(self) -> bool {
        matches!(self, Self::Transient)
    }
}

/// 进度接收方。provider 侧实现（把 `nova_provider::MediaProvider::report_progress` 包一层，
/// 把它的错误映射成 [`ReportError`]）。
#[async_trait]
pub trait ProgressSink: Send + Sync {
    /// 上报一条进度。
    async fn report(&self, progress: &PlaybackProgress) -> Result<(), ReportError>;

    /// 结束会话（[`ProgressTrigger::Exit`] 的那一条上报之后调用一次）。
    ///
    /// 服务端（Jellyfin / Emby）只在收到这条时把续播点落盘，它和进度上报是**两个**
    /// 请求。**生产 sink 必须实现它**：默认“什么都不做”会让服务端永远不知道会话
    /// 结束，续播点停在上一次定时上报的位置，所以这里**故意不给默认实现**，
    /// 逼每个 sink 显式表态。
    async fn stop(&self, progress: &PlaybackProgress) -> Result<(), ReportError>;

    /// 最近一次 [`report`](Self::report) 是否因为 **401**（登录失效）失败。
    ///
    /// 上报器会把 401 折成不可重试的“丢弃”，`Exit` 的完成结果里拿不到错误类别；
    /// 生产 sink 在这里把类别留下来，供退出播放的后台任务统一按鉴权约定处理
    /// （401 → `local.mark_expired()`）。默认实现返回 `false`（测试 sink /
    /// 不区分鉴权的实现）。
    fn last_report_unauthorized(&self, _progress: &PlaybackProgress) -> bool {
        false
    }
}

/// 一次上报的结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReportOutcome {
    /// 不需要上报（去重或还没到间隔）。
    Skipped,
    /// 已上报成功。
    Sent,
    /// 失败但可重试，已进队列。
    Queued {
        /// 距离下次重试的时间。
        retry_in: Duration,
    },
    /// 失败且不可重试，已丢弃。
    Dropped,
}

/// 一次 [`ProgressReporter::flush`] 的结果。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlushOutcome {
    /// 成功补发的条数。
    pub sent: usize,
    /// 仍然失败的条数（含被丢弃的不可重试条目）。
    pub failed: usize,
    /// 队列里还剩几条。
    pub queued: usize,
    /// 是否成功落盘（队列为空时表示"文件已清掉"）。
    pub persisted: bool,
}

/// 去重用的快照：位置 + 播放/暂停 + 看完状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Fingerprint {
    position: Duration,
    paused: bool,
    played: bool,
}

impl Fingerprint {
    fn of(progress: &PlaybackProgress) -> Self {
        Self {
            position: progress.position,
            paused: progress.paused,
            played: progress.played,
        }
    }
}

/// 一条待补发的进度。
#[derive(Clone, Debug, Serialize, Deserialize)]
struct PendingEntry {
    progress: PlaybackProgress,
    attempts: u32,
}

/// 落盘文件（带版本号，将来改格式能识别）。
#[derive(Debug, Serialize, Deserialize)]
struct PendingFile {
    version: u32,
    pending: Vec<PendingEntry>,
}

/// 进度上报器。
pub struct ProgressReporter {
    interval: Duration,
    clock: Arc<dyn Clock>,
    pending_path: Option<PathBuf>,
    queue: Vec<PendingEntry>,
    next_retry_at: Option<Instant>,
    last_attempt: Option<Fingerprint>,
    /// 上一次尝试上报的会话（代号 + 条目 + 资源）。
    ///
    /// 队列与去重都是跨条目共用的，换片后 B 的第一条上报不能因为"位置和状态跟
    /// A 的最后一模一样"被去重掉，所以按会话记录。同一部片重播也是一个新会话
    /// （代号变了），上一会话的待发项不会把新会话的第一条上报压成 `refresh_pending`。
    last_target: Option<SessionKey>,
    last_report_at: Option<Instant>,
    /// 上一次提交 [`ProgressTrigger::Tick`] 的时刻（不论最后有没有发出去）。
    ///
    /// [`Self::next_tick_at`] 用它给被去重 / 被丢弃的 `Tick` 兜底：那些情况不更新
    /// `last_report_at`，只看它的话门控会一直开着。
    last_tick_at: Option<Instant>,
    /// 恢复播放的放行还没用掉（[`Self::release_once`]）：下一次 `Tick` 不计上报间隔。
    release_pending: bool,
}

impl ProgressReporter {
    /// 由用户偏好与时钟构造。
    pub fn new(prefs: &UserPreferences, clock: Arc<dyn Clock>) -> Self {
        Self {
            interval: prefs.effective_report_interval(),
            clock,
            pending_path: None,
            queue: Vec::new(),
            next_retry_at: None,
            last_attempt: None,
            last_target: None,
            last_report_at: None,
            last_tick_at: None,
            release_pending: false,
        }
    }

    /// 会话从暂停 / 缓冲回到播放：让**下一次** `Tick` 不计上报间隔，立刻放行一次。
    ///
    /// 为什么需要：暂停 / 缓冲期间位置不变，`Tick` 会被指纹去重掉，而
    /// [`Self::next_tick_at`] 靠 `last_tick_at` 顺延，恢复播放后的第一条定时上报
    /// 因此最晚要等满一个间隔。进程若在那之前被强杀，服务端续播点就落后一个间隔
    /// （暂停点本身已由 `ProgressTrigger::Pause` 立即上报，所以丢的只是这一段）。
    ///
    /// 一次调用只放行一条：标记在 [`Self::submit`] 处理 `Tick` 时取走，反复暂停 /
    /// 恢复不会刷屏。判据（间隔、去重）仍然只有这一处，调用方不用自己算间隔。
    pub fn release_once(&mut self) {
        self.release_pending = true;
    }

    /// 设置补发文件路径（通常是 `<data>/pending-progress.json`）。
    pub fn with_pending_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.pending_path = Some(path.into());
        self
    }

    /// 当前上报间隔（已按偏好的下限夹过）。
    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// 队列里待补发的条数。
    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    /// 是否有待补发的进度。
    pub fn has_pending(&self) -> bool {
        !self.queue.is_empty()
    }

    /// 下一次重试的时刻；`None` 表示队列为空。
    pub fn next_retry_at(&self) -> Option<Instant> {
        self.next_retry_at
    }

    /// 补发文件路径。
    pub fn pending_path(&self) -> Option<&std::path::Path> {
        self.pending_path.as_deref()
    }

    /// 下一次定时上报（[`ProgressTrigger::Tick`]）最早可以在什么时候提交。
    ///
    /// 调用方的心跳可能远快于上报间隔（播放器每 8ms 一拍）：早于这个时刻的
    /// `submit(Tick, ..)` 一定被判成 [`ReportOutcome::Skipped`]，只会白刷日志。
    ///
    /// - 刚被 [`Self::release_once`] 放行（恢复播放）：立刻可发，这一条就是用来把
    ///   暂停期间顺延掉的间隔补回来的；
    /// - 队列里有发不出去的上报时按退避时刻：补发是搭 `Tick` 的车走的，门控不能把它往后推；
    /// - 否则取"上一次成功上报"与"上一次提交 `Tick`"里更晚的那个再加一个间隔。
    ///   两者都要看：成功时刻比提交时刻晚（请求有耗时），而被去重 / 被丢弃的那一次
    ///   不会更新 `last_report_at`，只能靠 `last_tick_at` 顺延，否则位置不变的暂停态
    ///   会让每一拍都来问一次。
    ///
    /// 新会话（换片 / 重播）不在这里判断：新会话的第一条进度必须立刻放行，
    /// 这件事由调用方的门控按 [`PlaybackProgress::session_seq`] 处理。
    pub fn next_tick_at(&self) -> Instant {
        // 恢复播放的放行（[`Self::release_once`]）：这一拍立刻值得提交。
        if self.release_pending {
            return self.clock.now();
        }
        if let Some(retry) = self.next_retry_at {
            return retry;
        }
        match (self.last_report_at, self.last_tick_at) {
            // 上报成功比提交晚（请求有耗时），两个都看：成功就按成功算，被去重 / 被
            // 丢弃的那一次只更新了提交时刻。
            (Some(report), Some(tick)) => report.max(tick) + self.interval,
            (Some(at), None) | (None, Some(at)) => at + self.interval,
            // 还什么都没提交过：立刻可发。
            (None, None) => self.clock.now(),
        }
    }

    /// 这一次要不要真的上报。
    ///
    /// 去重规则：位置与状态都没变就不重复上报（`Exit` 除外），且只在**同一个会话**
    /// 内比较——换片或重播后新会话的第一条上报一定放行。定时驱动还要额外满足上报间隔。
    pub fn should_report(&self, trigger: ProgressTrigger, progress: &PlaybackProgress) -> bool {
        self.should_report_released(trigger, progress, false)
    }

    /// 同上；`released` = 这一拍是恢复播放放行的（[`Self::release_once`]），
    /// 不看上报间隔。去重照旧：位置与状态都没变的那一拍仍然跳过。
    fn should_report_released(
        &self,
        trigger: ProgressTrigger,
        progress: &PlaybackProgress,
        released: bool,
    ) -> bool {
        if trigger == ProgressTrigger::Exit {
            return true;
        }
        if !self.same_session(progress) {
            return true;
        }
        if self.last_attempt == Some(Fingerprint::of(progress)) {
            return false;
        }
        if trigger == ProgressTrigger::Tick && !released {
            return match self.last_report_at {
                Some(at) => self.clock.now().saturating_duration_since(at) >= self.interval,
                None => true,
            };
        }
        true
    }

    /// 按触发时机上报一次（含队列补发）。
    ///
    /// 队列里还有**同一会话**发不出去的进度时（退避未到期，或刚补发又失败），不会为
    /// 同一条进度额外打请求，只把队列里的位置更新成最新的；退出（[`ProgressTrigger::Exit`]）
    /// 例外：它总是尽力再发一次。队列是跨条目共用的，别的条目（换片后的新片）不受
    /// 这个压制影响——否则 A 的 `Exit` 一直失败会把 B 的进度静默吞掉整整一个退避周期。
    /// "同一会话"包含会话代号（[`PlaybackProgress::session_seq`]）：同一部片重播时
    /// 上一会话的待发项不会被当成"这一次"更新掉，新会话的第一条上报照常进 sink。
    pub async fn submit(
        &mut self,
        sink: &dyn ProgressSink,
        trigger: ProgressTrigger,
        progress: &PlaybackProgress,
    ) -> ReportOutcome {
        // 恢复播放的放行只作用于这一拍：不论最后发没发出去都在这里取走，
        // 免得反复暂停 / 恢复时刷屏（`last_tick_at` 已经顺延了门控）。
        let released = if trigger == ProgressTrigger::Tick {
            // 门控（[`Self::next_tick_at`]）靠它顺延：被去重 / 被丢弃时 `last_report_at`
            // 不动，只看成功时刻会让调用方每一拍都来问一次。
            self.last_tick_at = Some(self.clock.now());
            std::mem::take(&mut self.release_pending)
        } else {
            false
        };

        // 定时驱动时顺带补发，这样调用方不需要额外的定时任务。
        let drained = if trigger == ProgressTrigger::Exit {
            if self.queue.is_empty() {
                None
            } else {
                Some(self.drain(sink).await)
            }
        } else if self.retry_due() {
            Some(self.drain(sink).await)
        } else {
            None
        };

        let same_pending = self
            .queue
            .iter()
            .any(|entry| same_session(&entry.progress, progress));
        if same_pending && trigger != ProgressTrigger::Exit {
            self.refresh_pending(progress);
            return match drained {
                Some(outcome) if outcome.failed > 0 => ReportOutcome::Queued {
                    retry_in: self.retry_in(),
                },
                _ => ReportOutcome::Skipped,
            };
        }

        if !self.should_report_released(trigger, progress, released) {
            return ReportOutcome::Skipped;
        }
        self.mark_attempt(progress);
        match sink.report(progress).await {
            Ok(()) => {
                self.record_success(progress);
                ReportOutcome::Sent
            }
            Err(error) if error.is_retryable() => {
                let retry_in = self.enqueue(progress);
                ReportOutcome::Queued { retry_in }
            }
            Err(_) => ReportOutcome::Dropped,
        }
    }

    /// 尽力补发队列里的全部进度（忽略退避；用于退出前）。
    ///
    /// 还失败就把队列落盘。队列清空时删除补发文件。
    pub async fn flush(&mut self, sink: &dyn ProgressSink) -> FlushOutcome {
        self.drain(sink).await
    }

    /// 从补发文件读回上次没发出去的进度。
    ///
    /// 文件在读取成功后立即删除（数据已在内存里）；真的补发失败会重新落盘。
    /// 返回读到的条数。
    pub fn load_pending(&mut self) -> io::Result<usize> {
        let Some(path) = self.pending_path.clone() else {
            return Ok(0);
        };
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error),
        };
        let file: PendingFile = serde_json::from_slice(&bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let loaded = file.pending.len();
        for mut entry in file.pending {
            // 能落盘的都是**上一个进程**的会话：那个会话早已结束（`Exit` / `stop` 都发不出去
            // 才会留下来），代号在这里已经失效。清零既让没有代号字段的旧格式文件照常读回，
            // 也保证补发时 sink 不会再发 `Started`——再发一次服务端会把已结束的会话记成在播，
            // 而之后再也没人 `stop` 它。
            entry.progress.session_seq = 0;
            // 但服务端会话标识（`play_session_id`）**不**清：它绑的是"这条进度属于哪个
            // 会话"。上个进程的会话已经死了，带着它补发最多是服务端忽略这一条；清掉反而
            // 让 provider 退回"按条目查最近一次"，可能把旧位置记到一个还活着的新会话上。
            // 同一会话只留一条：内存里已有的更新，优先保留。
            if !self
                .queue
                .iter()
                .any(|existing| same_session(&existing.progress, &entry.progress))
            {
                self.queue.push(entry);
            }
        }
        if let Err(error) = fs::remove_file(&path)
            && error.kind() != io::ErrorKind::NotFound
        {
            return Err(error);
        }
        if !self.queue.is_empty() && self.next_retry_at.is_none() {
            self.next_retry_at = Some(self.clock.now());
        }
        Ok(loaded)
    }

    /// 把队列落盘；队列为空时删除文件。
    pub fn persist(&self) -> io::Result<()> {
        let Some(path) = &self.pending_path else {
            return Ok(());
        };
        if self.queue.is_empty() {
            return match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            };
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let payload = PendingFile {
            version: PENDING_VERSION,
            pending: self.queue.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&payload)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        // 先写临时文件再改名：中途被杀掉也不会留下半个 JSON。
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, bytes)?;
        fs::rename(&tmp, path)?;
        Ok(())
    }

    fn retry_due(&self) -> bool {
        match self.next_retry_at {
            Some(at) => self.clock.now() >= at,
            None => false,
        }
    }

    fn retry_in(&self) -> Duration {
        match self.next_retry_at {
            Some(at) => at.saturating_duration_since(self.clock.now()),
            None => Duration::ZERO,
        }
    }

    /// 队列里已有同一会话的进度时，把它更新成最新位置（不发请求）。
    fn refresh_pending(&mut self, progress: &PlaybackProgress) {
        if let Some(entry) = self
            .queue
            .iter_mut()
            .find(|entry| same_session(&entry.progress, progress))
        {
            entry.progress = progress.clone();
        }
    }

    /// 记下"刚为这个会话打过一次请求"（含失败）：去重与"是否换片"都看它。
    fn mark_attempt(&mut self, progress: &PlaybackProgress) {
        self.last_attempt = Some(Fingerprint::of(progress));
        if !self.same_session(progress) {
            self.last_target = Some(SessionKey::of(progress));
        }
    }

    /// 当前进度是不是 `last_target` 那个会话的。
    fn same_session(&self, progress: &PlaybackProgress) -> bool {
        match &self.last_target {
            Some(key) => {
                key.seq == progress.session_seq
                    && key.item == progress.item_id
                    && key.source == progress.source_id
            }
            None => false,
        }
    }

    fn record_success(&mut self, progress: &PlaybackProgress) {
        self.mark_attempt(progress);
        self.last_report_at = Some(self.clock.now());
        // 已经报上去的位置比队列里的旧位置更新，旧的没必要再发。
        self.queue
            .retain(|entry| !same_session(&entry.progress, progress));
        if self.queue.is_empty() {
            self.next_retry_at = None;
        }
    }

    fn enqueue(&mut self, progress: &PlaybackProgress) -> Duration {
        // 同一个 `(条目, 资源)` 只留最新会话的一条：服务端只关心最终续播点，旧会话的
        // 进度已经没有意义。离线时反复重播同一部片，队列不能每个会话攒一条。
        self.queue.retain(|entry| {
            !same_item(&entry.progress, progress)
                || entry.progress.session_seq >= progress.session_seq
        });
        let attempts = if let Some(entry) = self
            .queue
            .iter_mut()
            .find(|entry| same_session(&entry.progress, progress))
        {
            entry.progress = progress.clone();
            entry.attempts = entry.attempts.saturating_add(1);
            entry.attempts
        } else if let Some(entry) = self
            .queue
            .iter()
            .find(|entry| same_item(&entry.progress, progress))
        {
            // 只剩这个条目**更新**的会话（上面的保留规则）：这条旧会话的进度
            // 不必再排队，退避按那条算。
            entry.attempts
        } else {
            self.queue.push(PendingEntry {
                progress: progress.clone(),
                attempts: 1,
            });
            1
        };
        let retry_in = backoff(attempts);
        self.next_retry_at = Some(self.clock.now() + retry_in);
        retry_in
    }

    async fn drain(&mut self, sink: &dyn ProgressSink) -> FlushOutcome {
        let entries = std::mem::take(&mut self.queue);
        let mut sent = 0usize;
        let mut failed = 0usize;
        let mut max_attempts = 0u32;
        for mut entry in entries {
            match sink.report(&entry.progress).await {
                Ok(()) => {
                    sent += 1;
                    self.record_success(&entry.progress);
                }
                Err(error) if error.is_retryable() => {
                    failed += 1;
                    entry.attempts = entry.attempts.saturating_add(1);
                    max_attempts = max_attempts.max(entry.attempts);
                    self.queue.push(entry);
                }
                // 不可重试：重试多少次都一样，直接丢。
                Err(_) => failed += 1,
            }
        }

        if self.queue.is_empty() {
            self.next_retry_at = None;
        } else {
            self.next_retry_at = Some(self.clock.now() + backoff(max_attempts));
        }
        let persisted = match self.persist() {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(error = %error, "播放进度补发文件写入失败");
                false
            }
        };
        FlushOutcome {
            sent,
            failed,
            queued: self.queue.len(),
            persisted,
        }
    }
}

impl std::fmt::Debug for ProgressReporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProgressReporter")
            .field("interval", &self.interval)
            .field("queued", &self.queue.len())
            .field("pending_path", &self.pending_path)
            .finish()
    }
}

fn backoff(attempts: u32) -> Duration {
    let shift = attempts.saturating_sub(1).min(6);
    RETRY_BASE.saturating_mul(1u32 << shift).min(RETRY_MAX)
}

/// 会话身份：代号 + 条目 + 资源。
///
/// 只用 `(item, source)` 分不清"同一部片重播"：上一会话留在队列里的待发项会被当成
/// "这一次"的进度更新掉，新会话的第一次上报因而被压成 `refresh_pending`（复审 🟡）。
/// 代号由 player 每次 `begin()` 递增，所以重播也是两个会话。
#[derive(Clone, Debug, PartialEq, Eq)]
struct SessionKey {
    seq: u64,
    item: ItemId,
    source: SourceId,
}

impl SessionKey {
    fn of(progress: &PlaybackProgress) -> Self {
        Self {
            seq: progress.session_seq,
            item: progress.item_id.clone(),
            source: progress.source_id.clone(),
        }
    }
}

/// 两条进度是不是同一个会话的（代号 + 条目 + 资源）。
fn same_session(left: &PlaybackProgress, right: &PlaybackProgress) -> bool {
    same_item(left, right) && left.session_seq == right.session_seq
}

/// 两条进度是不是同一部片的（条目 + 资源），不看会话代号。
///
/// 待发队列按它只保留最新会话的一条：服务端只关心最终续播点，旧会话的进度
/// 已经没有意义，留着只是把队列越攒越长。
fn same_item(left: &PlaybackProgress, right: &PlaybackProgress) -> bool {
    left.item_id == right.item_id && left.source_id == right.source_id
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ManualClock;
    use nova_core::{ItemId, PlayMethod, SourceId};
    use std::sync::Mutex;

    struct RecordingSink {
        reports: Mutex<Vec<PlaybackProgress>>,
        failures: Mutex<Vec<ReportError>>,
        always_fail: Mutex<Option<ReportError>>,
        /// 只让这个条目的上报失败（其余照常成功）。
        fails_for: Mutex<Option<String>>,
    }

    impl RecordingSink {
        fn new() -> Self {
            Self {
                reports: Mutex::new(Vec::new()),
                failures: Mutex::new(Vec::new()),
                always_fail: Mutex::new(None),
                fails_for: Mutex::new(None),
            }
        }

        fn always_failing(error: ReportError) -> Self {
            let sink = Self::new();
            *lock(&sink.always_fail) = Some(error);
            sink
        }

        /// 只有 `item` 的上报一直失败：用来验"一个条目卡住队列，别的条目照常上报"。
        fn always_failing_for(item: &str, error: ReportError) -> Self {
            let sink = Self::always_failing(error);
            *lock(&sink.fails_for) = Some(item.to_owned());
            sink
        }

        fn reported(&self) -> Vec<PlaybackProgress> {
            lock(&self.reports).clone()
        }

        fn count(&self) -> usize {
            lock(&self.reports).len()
        }
    }

    #[async_trait]
    impl ProgressSink for RecordingSink {
        async fn report(&self, progress: &PlaybackProgress) -> Result<(), ReportError> {
            let always = *lock(&self.always_fail);
            let only_for = lock(&self.fails_for).clone();
            let failing = always.filter(|_| match only_for.as_deref() {
                Some(item) => item == progress.item_id.as_str(),
                None => true,
            });
            if let Some(error) = failing {
                return Err(error);
            }
            let mut failures = lock(&self.failures);
            // 队列里的失败按顺序消耗一次，空队列表示"这次能成"。
            if !failures.is_empty() {
                return Err(failures.remove(0));
            }
            drop(failures);
            lock(&self.reports).push(progress.clone());
            Ok(())
        }

        /// 这个用例集的 sink 只关心进度上报；会话结束单独在 nova-app 的
        /// `RecordingSink` 里覆盖。
        async fn stop(&self, _progress: &PlaybackProgress) -> Result<(), ReportError> {
            Ok(())
        }
    }

    fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        match mutex.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn progress(secs: u64, paused: bool) -> PlaybackProgress {
        PlaybackProgress {
            session_seq: 0,
            play_session_id: None,
            item_id: ItemId::new("item-1"),
            source_id: SourceId::new("source-1"),
            position: Duration::from_secs(secs),
            duration: Some(Duration::from_secs(600)),
            played: false,
            paused,
            method: PlayMethod::DirectPlay,
        }
    }

    /// 另一个条目（另一个会话）的进度。
    fn other_progress(item: &str, secs: u64, paused: bool) -> PlaybackProgress {
        PlaybackProgress {
            item_id: ItemId::new(item),
            source_id: SourceId::new(format!("source-{item}")),
            ..progress(secs, paused)
        }
    }

    /// 同一个条目（`item-1`）、指定会话代号的进度（模拟重播）。
    fn session_progress(seq: u64, secs: u64) -> PlaybackProgress {
        PlaybackProgress {
            session_seq: seq,
            ..progress(secs, false)
        }
    }

    fn reporter() -> (ProgressReporter, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new());
        let reporter = ProgressReporter::new(&UserPreferences::default(), clock.clone());
        (reporter, clock)
    }

    /// 调用方门控用的时刻：先按间隔，补发退避更早时以退避为准。
    #[tokio::test]
    async fn next_tick_at_follows_interval_and_retry_backoff() {
        let (mut reporter, clock) = reporter();
        let sink = RecordingSink::new();

        // 还没报过：立刻可发。
        assert_eq!(reporter.next_tick_at(), clock.now());

        let outcome = reporter
            .submit(&sink, ProgressTrigger::Tick, &progress(0, false))
            .await;
        assert_eq!(outcome, ReportOutcome::Sent);
        assert_eq!(
            reporter.next_tick_at(),
            clock.now() + Duration::from_secs(10)
        );

        // 上报失败进队列：退避（1s）比间隔更早，门控要跟着退避走。
        let failing = RecordingSink::always_failing(ReportError::Transient);
        clock.advance(Duration::from_secs(10));
        let outcome = reporter
            .submit(&failing, ProgressTrigger::Tick, &progress(10, false))
            .await;
        assert_eq!(
            outcome,
            ReportOutcome::Queued {
                retry_in: Duration::from_secs(1)
            }
        );
        assert_eq!(
            reporter.next_tick_at(),
            clock.now() + Duration::from_secs(1)
        );
    }

    #[tokio::test]
    async fn periodic_report_follows_interval() {
        let (mut reporter, clock) = reporter();
        let sink = RecordingSink::new();
        assert_eq!(reporter.interval(), Duration::from_secs(10));

        let outcome = reporter
            .submit(&sink, ProgressTrigger::Tick, &progress(0, false))
            .await;
        assert_eq!(outcome, ReportOutcome::Sent);
        assert_eq!(sink.count(), 1);

        // 位置变了但还没到间隔：不上报。
        clock.advance(Duration::from_secs(9));
        let outcome = reporter
            .submit(&sink, ProgressTrigger::Tick, &progress(9, false))
            .await;
        assert_eq!(outcome, ReportOutcome::Skipped);
        assert_eq!(sink.count(), 1);

        // 满 10 秒：上报。
        clock.advance(Duration::from_secs(1));
        let outcome = reporter
            .submit(&sink, ProgressTrigger::Tick, &progress(10, false))
            .await;
        assert_eq!(outcome, ReportOutcome::Sent);
        assert_eq!(sink.count(), 2);
        assert_eq!(sink.reported()[1].position, Duration::from_secs(10));
    }

    #[tokio::test]
    async fn pause_seek_and_track_change_report_immediately() {
        let (mut reporter, _clock) = reporter();
        let sink = RecordingSink::new();

        reporter
            .submit(&sink, ProgressTrigger::Tick, &progress(0, false))
            .await;
        assert_eq!(
            reporter
                .submit(&sink, ProgressTrigger::Pause, &progress(0, true))
                .await,
            ReportOutcome::Sent
        );
        assert_eq!(
            reporter
                .submit(&sink, ProgressTrigger::Seek, &progress(300, true))
                .await,
            ReportOutcome::Sent
        );
        assert_eq!(
            reporter
                .submit(&sink, ProgressTrigger::TrackChange, &progress(301, false))
                .await,
            ReportOutcome::Sent
        );
        assert_eq!(sink.count(), 4);
    }

    #[tokio::test]
    async fn duplicate_reports_are_deduplicated() {
        let (mut reporter, clock) = reporter();
        let sink = RecordingSink::new();
        let same = progress(120, false);

        assert_eq!(
            reporter.submit(&sink, ProgressTrigger::Tick, &same).await,
            ReportOutcome::Sent
        );
        clock.advance(Duration::from_secs(30));
        assert_eq!(
            reporter.submit(&sink, ProgressTrigger::Tick, &same).await,
            ReportOutcome::Skipped
        );
        assert_eq!(
            reporter.submit(&sink, ProgressTrigger::Seek, &same).await,
            ReportOutcome::Skipped
        );
        assert_eq!(sink.count(), 1);

        // 只变暂停状态也算变化。
        assert_eq!(
            reporter
                .submit(&sink, ProgressTrigger::Pause, &progress(120, true))
                .await,
            ReportOutcome::Sent
        );
        assert_eq!(sink.count(), 2);
    }

    /// 暂停期间被去重的 `Tick` 把门控一直往后顺延；`release_once` 让恢复的边沿放行一拍，
    /// 恢复后的第一条定时上报不用等满一个间隔。
    #[tokio::test]
    async fn resume_releases_the_next_tick_once() {
        let (mut reporter, clock) = reporter();
        let sink = RecordingSink::new();

        assert_eq!(
            reporter
                .submit(&sink, ProgressTrigger::Tick, &progress(0, false))
                .await,
            ReportOutcome::Sent
        );
        // 播到 9 秒暂停：`Pause` 立即上报。
        clock.advance(Duration::from_secs(9));
        assert_eq!(
            reporter
                .submit(&sink, ProgressTrigger::Pause, &progress(9, true))
                .await,
            ReportOutcome::Sent
        );

        // 暂停 30 秒，每 10 秒一拍 `Tick`：位置没变，全被去重，门控一直顺延。
        for _ in 0..3 {
            clock.advance(Duration::from_secs(10));
            assert_eq!(
                reporter
                    .submit(&sink, ProgressTrigger::Tick, &progress(9, true))
                    .await,
                ReportOutcome::Skipped
            );
        }
        assert_eq!(
            reporter.next_tick_at(),
            clock.now() + Duration::from_secs(10),
            "用例前提：恢复前门控被暂停期间的 Tick 顺延满一个间隔"
        );

        // 暂停中拖进度：`Seek` 立即上报，上报间隔也重新计时（刚报过，还不到 10s）。
        assert_eq!(
            reporter
                .submit(&sink, ProgressTrigger::Seek, &progress(300, true))
                .await,
            ReportOutcome::Sent
        );
        let before = sink.count();

        // 恢复播放的边沿：下一拍就提交，不等满间隔（门控被顺延、间隔又刚报过，
        // 不放行的话两处都会挡住）。
        reporter.release_once();
        assert_eq!(reporter.next_tick_at(), clock.now(), "恢复后立刻可发");
        assert_eq!(
            reporter
                .submit(&sink, ProgressTrigger::Tick, &progress(300, false))
                .await,
            ReportOutcome::Sent,
            "恢复后的第一条定时上报不能等满一个间隔"
        );
        assert_eq!(sink.count(), before + 1);

        // 只放行一次：紧接着的下一拍又回到常规间隔。
        assert_eq!(
            reporter
                .submit(&sink, ProgressTrigger::Tick, &progress(301, false))
                .await,
            ReportOutcome::Skipped
        );
        assert_eq!(
            reporter.next_tick_at(),
            clock.now() + Duration::from_secs(10)
        );
        assert_eq!(sink.count(), before + 1);
    }

    /// 放行被去重吃掉之后不会顺延：恢复那一拍位置没变（被去重），放行就此作废，
    /// 之后的 `Tick` 回到常规间隔，不会在某个不该发的时候被放出去。
    #[tokio::test]
    async fn release_consumed_by_dedupe_does_not_carry_over() {
        let (mut reporter, clock) = reporter();
        let sink = RecordingSink::new();

        assert_eq!(
            reporter
                .submit(&sink, ProgressTrigger::Pause, &progress(9, true))
                .await,
            ReportOutcome::Sent
        );
        let before = sink.count();

        // 恢复边沿放行，但那一拍的进度与上一条完全相同 → 去重，放行被取走。
        reporter.release_once();
        assert_eq!(
            reporter
                .submit(&sink, ProgressTrigger::Tick, &progress(9, true))
                .await,
            ReportOutcome::Skipped
        );

        // 位置变了、但还不到间隔：不能再借那次放行发出去。
        clock.advance(Duration::from_secs(1));
        assert_eq!(
            reporter
                .submit(&sink, ProgressTrigger::Tick, &progress(10, false))
                .await,
            ReportOutcome::Skipped,
            "被去重吃掉的放行不能顺延到下一拍"
        );
        assert_eq!(sink.count(), before);
    }

    /// 反复暂停 / 恢复：每次恢复最多放行一条，不能变成“每拍一条”。
    #[tokio::test]
    async fn repeated_pause_and_resume_release_once_per_resume() {
        let (mut reporter, clock) = reporter();
        let sink = RecordingSink::new();
        assert_eq!(
            reporter
                .submit(&sink, ProgressTrigger::Tick, &progress(0, false))
                .await,
            ReportOutcome::Sent
        );

        for round in 0..5u64 {
            let paused_at = round * 10 + 9;
            clock.advance(Duration::from_secs(9));
            assert_eq!(
                reporter
                    .submit(&sink, ProgressTrigger::Pause, &progress(paused_at, true))
                    .await,
                ReportOutcome::Sent
            );
            // 暂停 3 秒后的一拍 `Tick`：位置没变，被去重。
            clock.advance(Duration::from_secs(3));
            assert_eq!(
                reporter
                    .submit(&sink, ProgressTrigger::Tick, &progress(paused_at, true))
                    .await,
                ReportOutcome::Skipped
            );

            // 恢复：放行一条；紧接着的那一拍不再放行。
            reporter.release_once();
            assert_eq!(
                reporter
                    .submit(&sink, ProgressTrigger::Tick, &progress(paused_at, false))
                    .await,
                ReportOutcome::Sent,
                "第 {} 次恢复必须立刻上报一条",
                round + 1
            );
            assert_eq!(
                reporter
                    .submit(
                        &sink,
                        ProgressTrigger::Tick,
                        &progress(paused_at + 1, false)
                    )
                    .await,
                ReportOutcome::Skipped,
                "一次恢复只能放行一条"
            );
        }

        // 首报 1 条 + 每轮（暂停 1 条 + 恢复 1 条）= 11 条，没有额外刷屏。
        assert_eq!(sink.count(), 1 + 5 * 2);
    }

    #[tokio::test]
    async fn exit_always_reports() {
        let (mut reporter, _clock) = reporter();
        let sink = RecordingSink::new();
        let same = progress(42, false);
        reporter.submit(&sink, ProgressTrigger::Exit, &same).await;
        reporter.submit(&sink, ProgressTrigger::Exit, &same).await;
        assert_eq!(sink.count(), 2, "退出必须提交进度，不去重");
    }

    #[tokio::test]
    async fn failure_enqueues_and_retries_with_exponential_backoff() {
        let (mut reporter, clock) = reporter();
        let sink = RecordingSink::always_failing(ReportError::Transient);

        let outcome = reporter
            .submit(&sink, ProgressTrigger::Tick, &progress(10, false))
            .await;
        assert_eq!(
            outcome,
            ReportOutcome::Queued {
                retry_in: Duration::from_secs(1)
            }
        );
        assert_eq!(reporter.queued(), 1);

        // 退避未到期：即便位置变了也不会重试（间隔内）。
        clock.advance(Duration::from_millis(500));
        assert_eq!(
            reporter
                .submit(&sink, ProgressTrigger::Tick, &progress(20, false))
                .await,
            ReportOutcome::Skipped
        );
        assert_eq!(reporter.queued(), 1);

        // 退避到期：重试一次（同一条进度又被拒），间隔翻倍成 2s。
        clock.advance(Duration::from_millis(500));
        let outcome = reporter
            .submit(&sink, ProgressTrigger::Tick, &progress(30, false))
            .await;
        assert_eq!(
            outcome,
            ReportOutcome::Queued {
                retry_in: Duration::from_secs(2)
            }
        );
        assert_eq!(reporter.queued(), 1, "同一目标只保留最新一条");

        // 再来一轮：4s。
        clock.advance(Duration::from_secs(2));
        let outcome = reporter
            .submit(&sink, ProgressTrigger::Tick, &progress(40, false))
            .await;
        assert_eq!(
            outcome,
            ReportOutcome::Queued {
                retry_in: Duration::from_secs(4)
            }
        );
    }

    #[tokio::test]
    async fn retry_after_backoff_succeeds() {
        let (mut reporter, clock) = reporter();
        let sink = RecordingSink::new();
        lock(&sink.failures).push(ReportError::Transient);

        let progress_10 = progress(10, false);
        assert_eq!(
            reporter
                .submit(&sink, ProgressTrigger::Tick, &progress_10)
                .await,
            ReportOutcome::Queued {
                retry_in: Duration::from_secs(1)
            }
        );

        clock.advance(Duration::from_secs(1));
        // 定时驱动：先补发队列（成功），当前进度因去重/间隔不再重复上报。
        reporter
            .submit(&sink, ProgressTrigger::Tick, &progress(20, false))
            .await;
        assert_eq!(reporter.queued(), 0);
        assert!(reporter.next_retry_at().is_none());
        assert_eq!(sink.count(), 1);
        assert_eq!(sink.reported()[0].position, Duration::from_secs(10));
    }

    #[tokio::test]
    async fn non_retryable_failure_is_dropped() {
        let (mut reporter, _clock) = reporter();
        let sink = RecordingSink::always_failing(ReportError::Unauthorized);
        assert_eq!(
            reporter
                .submit(&sink, ProgressTrigger::Tick, &progress(10, false))
                .await,
            ReportOutcome::Dropped
        );
        assert_eq!(reporter.queued(), 0);
        assert!(!ReportError::Unauthorized.is_retryable());
        assert!(ReportError::Transient.is_retryable());
    }

    /// 复审 🟡3：队列是跨条目共用的。条目 A 的 `Exit` 一直 transient 失败时，
    /// 换片后 B 的进度不能被静默吞掉直到退避结束（最长 60s）。
    ///
    /// 压制只针对**同一个会话**（代号 + 条目 + 资源）：A 自己照旧被压住，B 照常上报。
    #[tokio::test]
    async fn failing_entry_does_not_swallow_another_items_progress() {
        let (mut reporter, clock) = reporter();
        let sink = RecordingSink::always_failing_for("item-1", ReportError::Transient);

        // A：定时上报失败进队列（退避 1s）。
        assert_eq!(
            reporter
                .submit(&sink, ProgressTrigger::Tick, &progress(600, false))
                .await,
            ReportOutcome::Queued {
                retry_in: Duration::from_secs(1)
            }
        );
        // A 退出：补发又失败，队列里还是只剩 A 这条。
        assert!(matches!(
            reporter
                .submit(&sink, ProgressTrigger::Exit, &progress(610, true))
                .await,
            ReportOutcome::Queued { .. }
        ));
        assert_eq!(reporter.queued(), 1);

        // 退避还没到期，B 的 Tick 仍然要发出去（旧实现会在这里 Skipped）。
        let b = other_progress("item-2", 20, false);
        assert_eq!(
            reporter.submit(&sink, ProgressTrigger::Tick, &b).await,
            ReportOutcome::Sent
        );
        assert_eq!(
            sink.reported()
                .last()
                .map(|progress| progress.item_id.as_str().to_owned()),
            Some("item-2".to_owned()),
            "B 的 Tick 必须真的报到服务端"
        );
        assert_eq!(reporter.queued(), 1, "A 的待发项不能被 B 的努力掉");

        // 同一条目（A）的行为不变：退避未到期时仍然不发请求。
        let before = sink.count();
        assert_eq!(
            reporter
                .submit(&sink, ProgressTrigger::Tick, &progress(620, false))
                .await,
            ReportOutcome::Skipped
        );
        assert_eq!(sink.count(), before, "A 在退避期内不该再打请求");

        // 退避到期：A 的补发照旧进行（仍然失败 -> 继续留在队列里）。
        clock.advance(Duration::from_secs(60));
        assert!(matches!(
            reporter
                .submit(&sink, ProgressTrigger::Tick, &progress(630, false))
                .await,
            ReportOutcome::Queued { .. }
        ));
        assert_eq!(reporter.queued(), 1);
    }

    /// 去重只看同一个会话：换片后 B 的第一条上报哪怕位置/状态与 A 的最后一模一样，
    /// 也必须发出去。
    #[tokio::test]
    async fn new_session_is_not_deduplicated_against_the_previous_one() {
        let (mut reporter, _clock) = reporter();
        let sink = RecordingSink::new();
        assert_eq!(
            reporter
                .submit(&sink, ProgressTrigger::Tick, &progress(0, false))
                .await,
            ReportOutcome::Sent
        );
        assert_eq!(
            reporter
                .submit(
                    &sink,
                    ProgressTrigger::Tick,
                    &other_progress("item-2", 0, false)
                )
                .await,
            ReportOutcome::Sent,
            "新会话不得被上个会话的去重状态吞掉"
        );
        assert_eq!(sink.count(), 2);
        assert_eq!(sink.reported()[1].item_id.as_str(), "item-2");
    }

    /// 复审 🟡1：会话身份只看 `(item, source)` 时，同一部片重播会被上一会话的待发项
    /// 压成 `refresh_pending`：新会话的第一条上报不进 sink（Started 要等到 drain，
    /// 最长 60s），旧待发项的位置反而被改写成新会话刚开始的位置。
    #[tokio::test]
    async fn replaying_the_same_item_is_not_suppressed_by_a_stale_pending_entry() {
        let (mut reporter, _clock) = reporter();
        let failing = RecordingSink::always_failing_for("item-1", ReportError::Transient);

        // 上一个会话（代号 1）：上报失败，待发项留在队列里，位置停在 600s。
        let first = session_progress(1, 600);
        assert!(matches!(
            reporter
                .submit(&failing, ProgressTrigger::Tick, &first)
                .await,
            ReportOutcome::Queued { .. }
        ));
        assert_eq!(reporter.queued(), 1);

        // 重播同一部片：新会话（代号 2）从 0 开始，队列里还留着代号 1 的待发项。
        let sink = RecordingSink::new();
        let replay = session_progress(2, 0);
        assert_eq!(
            reporter.submit(&sink, ProgressTrigger::Tick, &replay).await,
            ReportOutcome::Sent,
            "新会话的第一条上报不能被上一会话的待发项吞掉"
        );
        assert_eq!(sink.reported(), vec![replay], "新会话必须真的进 sink");

        // 旧待发项的位置不能被改写成新会话刚开始的位置：补发时仍然报 600s。
        let outcome = reporter.flush(&sink).await;
        assert_eq!(outcome.sent, 1);
        let drained = &sink.reported()[1];
        assert_eq!(drained.position, Duration::from_secs(600));
        assert_eq!(drained.session_seq, 1, "补发的是上一个会话的进度");
    }

    /// 💡：待发队列原本没有上限，而离线时反复重播同一部片会给每个会话攒一条待发项。
    /// 服务端只关心最终续播点，旧会话的进度已经没有意义，所以同一个（条目, 资源）
    /// 只留最新会话的一条。
    #[tokio::test]
    async fn queue_keeps_only_the_newest_session_per_item() {
        let (mut reporter, _clock) = reporter();
        let offline = RecordingSink::always_failing_for("item-1", ReportError::Transient);

        // 离线状态下同一部片重播两次：三个会话都上报失败。
        for (seq, secs) in [(1, 30), (2, 60), (3, 5)] {
            assert!(matches!(
                reporter
                    .submit(
                        &offline,
                        ProgressTrigger::Tick,
                        &session_progress(seq, secs)
                    )
                    .await,
                ReportOutcome::Queued { .. }
            ));
        }
        assert_eq!(
            reporter.queued(),
            1,
            "同一个条目的旧会话待发项应被新会话取代，不能越攒越多"
        );

        // 恢复后只补发最新会话的那一条。
        let sink = RecordingSink::new();
        assert_eq!(reporter.flush(&sink).await.sent, 1);
        let sent = &sink.reported()[0];
        assert_eq!(sent.session_seq, 3, "补发的是最新会话");
        assert_eq!(sent.position, Duration::from_secs(5));
        assert_eq!(reporter.queued(), 0);
    }

    /// 另一个条目（`item-2`）的待发项不受上面那条规则影响（不同条目各留一条）。
    #[tokio::test]
    async fn old_sessions_of_another_item_stay_queued() {
        let (mut reporter, _clock) = reporter();
        let offline = RecordingSink::always_failing(ReportError::Transient);

        assert!(matches!(
            reporter
                .submit(&offline, ProgressTrigger::Tick, &session_progress(1, 30))
                .await,
            ReportOutcome::Queued { .. }
        ));
        assert!(matches!(
            reporter
                .submit(
                    &offline,
                    ProgressTrigger::Tick,
                    &other_progress("item-2", 10, false)
                )
                .await,
            ReportOutcome::Queued { .. }
        ));
        assert_eq!(reporter.queued(), 2, "不同条目各留自己的一条");
    }

    /// 落盘兼容：加会话代号之前写下的待发文件没有 `session_seq`，仍然要能读回并补发；
    /// 这种条目没有代号（0），sink 不会为它补发 `Started`（见 `sink` 的用例）。
    #[tokio::test]
    async fn legacy_pending_file_without_session_seq_still_loads() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let path = dir.path().join("pending-progress.json");
        let legacy = r#"{
  "version": 1,
  "pending": [
    {
      "progress": {
        "item_id": "item-legacy",
        "source_id": "source-legacy",
        "position": { "secs": 42, "nanos": 0 },
        "duration": null,
        "played": false,
        "paused": true,
        "method": "direct_play"
      },
      "attempts": 2
    }
  ]
}"#;
        std::fs::write(&path, legacy).unwrap_or_else(|e| panic!("写入旧格式补发文件: {e}"));

        let clock = Arc::new(ManualClock::new());
        let mut reporter =
            ProgressReporter::new(&UserPreferences::default(), clock).with_pending_path(&path);
        assert_eq!(
            reporter.load_pending().unwrap_or(0),
            1,
            "旧格式文件必须能读回"
        );
        assert_eq!(reporter.queued(), 1);

        let sink = RecordingSink::new();
        let outcome = reporter.flush(&sink).await;
        assert_eq!(outcome.sent, 1);
        let sent = &sink.reported()[0];
        assert_eq!(sent.item_id.as_str(), "item-legacy");
        assert_eq!(sent.position, Duration::from_secs(42));
        assert_eq!(sent.session_seq, 0, "旧条目没有会话代号");
    }

    /// 落盘的新格式条目也带着**上个进程**的代号。读回时清零：那个会话已经结束，
    /// 补发时不能再让 sink 发 `Started`（否则服务端一直把它记成在播）。
    #[tokio::test]
    async fn loaded_entries_lose_their_expired_session_seq() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let path = dir.path().join("pending-progress.json");
        let persisted = r#"{
  "version": 1,
  "pending": [
    {
      "progress": {
        "session_seq": 7,
        "item_id": "item-1",
        "source_id": "source-1",
        "position": { "secs": 9, "nanos": 0 },
        "duration": { "secs": 600, "nanos": 0 },
        "played": false,
        "paused": true,
        "method": "direct_play"
      },
      "attempts": 1
    }
  ]
}"#;
        std::fs::write(&path, persisted).unwrap_or_else(|e| panic!("写入补发文件: {e}"));

        let clock = Arc::new(ManualClock::new());
        let mut reporter =
            ProgressReporter::new(&UserPreferences::default(), clock).with_pending_path(&path);
        assert_eq!(reporter.load_pending().unwrap_or(0), 1);

        let sink = RecordingSink::new();
        assert_eq!(reporter.flush(&sink).await.sent, 1);
        assert_eq!(
            sink.reported()[0].session_seq,
            0,
            "上个进程的代号已失效，补发时清零（sink 因此不会再发 Started）"
        );
    }

    /// 落盘的待发项读回时：服务端会话标识（`play_session_id`）必须**保留**，代号清零。
    ///
    /// 标识绑的是"这条进度属于哪个会话"：上个进程的会话已经死了，带着它补发最多被服务端
    /// 忽略；清掉反而让 provider 退回"按条目查最近一次"，可能把旧位置记到一个还活着的
    /// 新会话上。代号则必须清零（否则补发时 sink 会给已结束的会话重发 `Started`）。
    #[tokio::test]
    async fn persisted_entries_keep_the_play_session_id_but_lose_the_seq() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let path = dir.path().join("pending-progress.json");
        let clock = Arc::new(ManualClock::new());
        let mut reporter =
            ProgressReporter::new(&UserPreferences::default(), clock).with_pending_path(&path);

        let mut entry = session_progress(7, 30);
        entry.play_session_id = Some("sess-7".to_owned());
        let failing = RecordingSink::always_failing(ReportError::Transient);
        assert!(matches!(
            reporter
                .submit(&failing, ProgressTrigger::Tick, &entry)
                .await,
            ReportOutcome::Queued { .. }
        ));
        let outcome = reporter.flush(&failing).await;
        assert_eq!(outcome.sent, 0);
        assert!(outcome.persisted);
        assert!(path.exists(), "仍然失败时必须落盘");

        // 下次启动读回：标识还在，代号清零。
        let clock = Arc::new(ManualClock::new());
        let mut next =
            ProgressReporter::new(&UserPreferences::default(), clock).with_pending_path(&path);
        assert_eq!(next.load_pending().unwrap_or(0), 1);
        let sink = RecordingSink::new();
        assert_eq!(next.flush(&sink).await.sent, 1);
        let sent = &sink.reported()[0];
        assert_eq!(
            sent.play_session_id.as_deref(),
            Some("sess-7"),
            "读回必须保留会话标识：清掉就会把旧位置记到一个还活着的新会话上"
        );
        assert_eq!(
            sent.session_seq, 0,
            "上个进程的代号已失效，补发时清零（sink 因此不会再发 Started）"
        );
    }

    #[tokio::test]
    async fn flush_reports_pending_and_persists_failures() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let path = dir.path().join("pending-progress.json");
        let clock = Arc::new(ManualClock::new());
        let mut reporter =
            ProgressReporter::new(&UserPreferences::default(), clock).with_pending_path(&path);

        let failing = RecordingSink::always_failing(ReportError::Transient);
        reporter
            .submit(&failing, ProgressTrigger::Tick, &progress(30, false))
            .await;
        let outcome = reporter.flush(&failing).await;
        assert_eq!(outcome.sent, 0);
        assert_eq!(outcome.queued, 1);
        assert!(outcome.persisted);
        assert!(path.exists(), "仍然失败时必须落盘");

        // 下次启动：读回并补发成功，文件被删掉。
        let clock = Arc::new(ManualClock::new());
        let mut next =
            ProgressReporter::new(&UserPreferences::default(), clock).with_pending_path(&path);
        assert_eq!(next.load_pending().unwrap_or(0), 1);
        assert_eq!(next.queued(), 1);
        assert!(!path.exists(), "读回后立刻删除，避免重复补发");

        let sink = RecordingSink::new();
        let outcome = next.flush(&sink).await;
        assert_eq!(outcome.sent, 1);
        assert_eq!(outcome.queued, 0);
        assert!(!path.exists(), "补发完成后不应再留文件");
        assert_eq!(sink.reported()[0].position, Duration::from_secs(30));
        assert_eq!(sink.reported()[0].item_id.as_str(), "item-1");
    }

    #[tokio::test]
    async fn load_pending_is_noop_without_file_or_path() {
        let clock = Arc::new(ManualClock::new());
        let mut reporter = ProgressReporter::new(&UserPreferences::default(), clock.clone());
        assert_eq!(reporter.load_pending().unwrap_or(99), 0);
        assert!(reporter.pending_path().is_none());

        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let mut missing = ProgressReporter::new(&UserPreferences::default(), clock)
            .with_pending_path(dir.path().join("nope.json"));
        assert_eq!(missing.load_pending().unwrap_or(99), 0);
        assert_eq!(missing.queued(), 0);
    }

    #[tokio::test]
    async fn persist_writes_and_removes_file() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let path = dir.path().join("nested/pending-progress.json");
        let clock = Arc::new(ManualClock::new());
        let mut reporter =
            ProgressReporter::new(&UserPreferences::default(), clock).with_pending_path(&path);

        let failing = RecordingSink::always_failing(ReportError::Transient);
        reporter
            .submit(&failing, ProgressTrigger::Tick, &progress(1, false))
            .await;
        reporter
            .persist()
            .unwrap_or_else(|e| panic!("persist: {e}"));
        assert!(path.exists());
        let raw = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(raw.contains("version"), "{raw}");
        assert!(raw.contains("item-1"), "{raw}");

        let sink = RecordingSink::new();
        let outcome = reporter.flush(&sink).await;
        assert_eq!(outcome.sent, 1);
        assert!(outcome.persisted);
        assert!(!path.exists(), "队列清空后删除文件");
    }

    #[test]
    fn backoff_is_capped() {
        assert_eq!(backoff(1), Duration::from_secs(1));
        assert_eq!(backoff(2), Duration::from_secs(2));
        assert_eq!(backoff(3), Duration::from_secs(4));
        assert_eq!(backoff(7), Duration::from_secs(60));
        assert_eq!(backoff(100), Duration::from_secs(60));
    }

    #[test]
    fn interval_comes_from_preferences_with_floor() {
        let clock = Arc::new(ManualClock::new());
        let prefs = UserPreferences {
            progress_report_interval: Duration::from_secs(2),
            ..UserPreferences::default()
        };
        let reporter = ProgressReporter::new(&prefs, clock);
        assert_eq!(reporter.interval(), Duration::from_secs(5));
    }
}
