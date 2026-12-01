// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 长跑（soak）判定的**纯逻辑**：不碰 GPU、不碰 mpv、不碰时钟。
//!
//! 为什么单独抽出来：
//!
//! - 2 小时长跑只在显式 opt-in 时跑（`tests/soak.rs`，feature `soak` + `#[ignore]`），
//!   但"卡住就算失败"这条判定必须有**平时就跑**的回归测试（`tests/soak_judge.rs`），
//!   否则判定本身写错了也没人知道。
//! - 判定要是可复现的纯函数，"卡在 EOF / 位置不推进 / 帧不推进 / 提前失败"这些场景
//!   才能用几行样本钉住，不必真的等两小时。
//!
//! 阈值全部有出处（写在常量注释里），不凭感觉设。

use std::time::Duration;

/// 首帧等待上限，与 `tests/live.rs` 的 `open_and_probe` 用同一个预算（20s）。
pub const FIRST_FRAME_LIMIT: Duration = Duration::from_secs(20);

/// "位置 / 渲染帧不再推进"的容忍窗口。
///
/// 12s 是引擎自己的网络看门狗（`nova_playback_mpv::NETWORK_TIMEOUT_SECS`），到点必须
/// 报 `Network` 错误；30s = 2.5 倍看门狗窗口。本地文件 + 硬解正常播放时 1 秒内总有新帧，
/// 30s 不出帧只能是真卡住（`keep-open` 停在 EOF 也是这个形态）。
pub const STALL_LIMIT: Duration = Duration::from_secs(30);

/// 位置推进速率的下界（相对墙钟的百分比）。150s 实测 149.97s / 150.14s = 0.999。
pub const RATE_MIN_PCT: u128 = 95;

/// 位置推进速率的上界。上限存在的意义是抓"被加速 / 虚拟时钟 / 没真播却在数帧"。
pub const RATE_MAX_PCT: u128 = 105;

/// 一次长跑的时间预算。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// 必须连续播满的墙钟时长（正式验收 7200s）。
    pub min_elapsed: Duration,
    /// 位置 / 渲染帧的停滞容忍窗口（默认 [`STALL_LIMIT`]）。
    pub stall_limit: Duration,
}

impl Limits {
    /// 正式验收的预算：至少 `seconds` 秒真实墙钟。
    #[must_use]
    pub fn soak(seconds: u64) -> Self {
        Self {
            min_elapsed: Duration::from_secs(seconds),
            stall_limit: STALL_LIMIT,
        }
    }
}

/// 心跳：每次采样交给判定的一份读数。
///
/// `elapsed` 是**墙钟**（`Instant::now() - 开始播放`），`position` 是引擎权威的
/// `time-pos`，`rendered_frames` 是 soak 自己 `render()` 返回 `true` 的累计帧数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Heartbeat {
    /// 自开始播放起的墙钟时长。
    pub elapsed: Duration,
    /// 引擎报告的播放位置。
    pub position: Duration,
    /// 真正渲染进纹理的帧数（`render()` 返回 `true` 的次数）。
    pub rendered_frames: u64,
}

/// 长跑失败原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fail {
    /// 20 秒内没有任何一帧被渲染出来。
    NoFirstFrame {
        /// 判定时的墙钟时长。
        elapsed: Duration,
    },
    /// 引擎报了错（`EngineEvent::Error`）。
    EngineError(String),
    /// 在预算用满之前就到了片尾（`EngineEvent::Ended`）。
    EarlyEof {
        /// 判定时的墙钟时长。
        elapsed: Duration,
        /// 判定时的播放位置（`keep-open` 会停在这里）。
        position: Duration,
    },
    /// `time-pos` 超过容忍窗口没有增长。
    PositionStalled {
        /// 判定时的墙钟时长。
        elapsed: Duration,
        /// 冻结在哪个位置。
        position: Duration,
        /// 已经多久没有增长。
        stalled_for: Duration,
    },
    /// 渲染帧数超过容忍窗口没有增长（有进程在跑，但没有画面）。
    FramesStalled {
        /// 判定时的墙钟时长。
        elapsed: Duration,
        /// 冻结在多少帧。
        frames: u64,
        /// 已经多久没有增长。
        stalled_for: Duration,
    },
    /// 跑不满预算（提前退出 / 被外部时限杀掉之前就停了）。
    TooShort {
        /// 实际跑到的墙钟时长。
        elapsed: Duration,
        /// 要求的墙钟时长。
        required: Duration,
    },
    /// 位置推进速度偏离 1x。
    RateOutOfRange {
        /// 实际墙钟时长。
        elapsed: Duration,
        /// 实际播放位置。
        position: Duration,
        /// `true` = 太慢，`false` = 太快。
        too_slow: bool,
    },
}

impl Fail {
    /// 稳定的机器可读代号（写进 `status.json` / `metrics.csv`，也方便 `grep`）。
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoFirstFrame { .. } => "no_first_frame",
            Self::EngineError(_) => "engine_error",
            Self::EarlyEof { .. } => "early_eof",
            Self::PositionStalled { .. } => "position_stalled",
            Self::FramesStalled { .. } => "frames_stalled",
            Self::TooShort { .. } => "too_short",
            Self::RateOutOfRange { too_slow, .. } => {
                if *too_slow {
                    "rate_too_slow"
                } else {
                    "rate_too_fast"
                }
            }
        }
    }
}

/// 长跑状态的累积器：谁喂心跳谁就用它判定。
#[derive(Debug, Clone)]
pub struct SoakTracker {
    limits: Limits,
    first_frame_at: Option<Duration>,
    last_position: Duration,
    position_at: Duration,
    last_frames: u64,
    frames_at: Duration,
    errors: Vec<String>,
    ends: usize,
    max_position: Duration,
    max_frames: u64,
}

impl SoakTracker {
    /// 按预算建一个空的累积器。
    #[must_use]
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            first_frame_at: None,
            last_position: Duration::ZERO,
            position_at: Duration::ZERO,
            last_frames: 0,
            frames_at: Duration::ZERO,
            errors: Vec::new(),
            ends: 0,
            max_position: Duration::ZERO,
            max_frames: 0,
        }
    }

    /// 记一条引擎错误。
    pub fn note_error(&mut self, error: String) {
        self.errors.push(error);
    }

    /// 记一次 `Ended`。
    pub fn note_end(&mut self) {
        self.ends += 1;
    }

    /// 见过的最大播放位置。
    #[must_use]
    pub fn max_position(&self) -> Duration {
        self.max_position
    }

    /// 首帧出现的墙钟时刻。
    #[must_use]
    pub fn first_frame_at(&self) -> Option<Duration> {
        self.first_frame_at
    }

    /// 已记下的引擎错误条数。
    #[must_use]
    pub fn error_count(&self) -> usize {
        self.errors.len()
    }

    /// 已记下的 `Ended` 次数。
    #[must_use]
    pub fn end_count(&self) -> usize {
        self.ends
    }

    /// 预算。
    #[must_use]
    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// 喂一次心跳；命中致命条件就返回原因（调用方应立刻停止并判失败）。
    pub fn sample(&mut self, heartbeat: Heartbeat) -> Option<Fail> {
        if heartbeat.position > self.last_position {
            self.last_position = heartbeat.position;
            self.position_at = heartbeat.elapsed;
        }
        if heartbeat.rendered_frames > self.last_frames {
            self.last_frames = heartbeat.rendered_frames;
            self.frames_at = heartbeat.elapsed;
        }
        self.max_position = self.max_position.max(heartbeat.position);
        self.max_frames = self.max_frames.max(heartbeat.rendered_frames);
        if self.first_frame_at.is_none() && heartbeat.rendered_frames > 0 {
            self.first_frame_at = Some(heartbeat.elapsed);
        }

        if let Some(error) = self.errors.first() {
            return Some(Fail::EngineError(error.clone()));
        }
        if self.ends > 0 {
            return Some(Fail::EarlyEof {
                elapsed: heartbeat.elapsed,
                position: heartbeat.position,
            });
        }
        let Some(_first) = self.first_frame_at else {
            return (heartbeat.elapsed >= FIRST_FRAME_LIMIT).then_some(Fail::NoFirstFrame {
                elapsed: heartbeat.elapsed,
            });
        };

        let position_stalled = heartbeat.elapsed.saturating_sub(self.position_at);
        if position_stalled >= self.limits.stall_limit {
            return Some(Fail::PositionStalled {
                elapsed: heartbeat.elapsed,
                position: self.last_position,
                stalled_for: position_stalled,
            });
        }
        let frames_stalled = heartbeat.elapsed.saturating_sub(self.frames_at);
        if frames_stalled >= self.limits.stall_limit {
            return Some(Fail::FramesStalled {
                elapsed: heartbeat.elapsed,
                frames: self.last_frames,
                stalled_for: frames_stalled,
            });
        }
        None
    }

    /// 收尾判定：预算跑满 + 速率在 1x 区间内。
    #[must_use]
    pub fn finish(&self, heartbeat: Heartbeat) -> Vec<Fail> {
        let mut fails = Vec::new();
        if let Some(error) = self.errors.first() {
            fails.push(Fail::EngineError(error.clone()));
        }
        if self.ends > 0 {
            fails.push(Fail::EarlyEof {
                elapsed: heartbeat.elapsed,
                position: heartbeat.position,
            });
        }
        if self.first_frame_at.is_none() {
            fails.push(Fail::NoFirstFrame {
                elapsed: heartbeat.elapsed,
            });
        }
        if heartbeat.elapsed < self.limits.min_elapsed {
            fails.push(Fail::TooShort {
                elapsed: heartbeat.elapsed,
                required: self.limits.min_elapsed,
            });
        }
        let elapsed_ms = heartbeat.elapsed.as_millis();
        if elapsed_ms > 0 {
            let scaled = heartbeat.position.as_millis() * 100;
            if scaled < elapsed_ms * RATE_MIN_PCT {
                fails.push(Fail::RateOutOfRange {
                    elapsed: heartbeat.elapsed,
                    position: heartbeat.position,
                    too_slow: true,
                });
            } else if scaled > elapsed_ms * RATE_MAX_PCT {
                fails.push(Fail::RateOutOfRange {
                    elapsed: heartbeat.elapsed,
                    position: heartbeat.position,
                    too_slow: false,
                });
            }
        }
        fails
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hb(secs: u64, position_ms: u64, frames: u64) -> Heartbeat {
        Heartbeat {
            elapsed: Duration::from_secs(secs),
            position: Duration::from_millis(position_ms),
            rendered_frames: frames,
        }
    }

    /// 一小时的 1x 播放（每秒一次采样，30fps）不该报任何问题。
    #[test]
    fn healthy_one_hour_reports_nothing() {
        let mut tracker = SoakTracker::new(Limits::soak(3600));
        for second in 0..=3600u64 {
            let bean = hb(second, second * 1000, second * 30);
            assert_eq!(tracker.sample(bean), None, "第 {second} 秒被误判");
        }
        assert_eq!(tracker.finish(hb(3600, 3_600_000, 108_000)), Vec::new());
    }

    /// `keep-open` 停在 EOF：位置冻结，必须在容忍窗口后判定失败，而不是"看起来在跑"。
    #[test]
    fn frozen_position_is_a_stall() {
        let mut tracker = SoakTracker::new(Limits::soak(7200));
        for second in 0..60u64 {
            assert_eq!(tracker.sample(hb(second, second * 1000, second * 30)), None);
        }
        // 第 60 秒起位置钉死在 60s（素材只有 60s），帧还在长（keep-open 也还会送帧吗？不会，
        // 但即便帧在长也不能算通过）。
        let mut hit = None;
        for second in 60..=200u64 {
            if let Some(fail) = tracker.sample(hb(second, 60_000, 60 * 30)) {
                hit = Some(fail);
                break;
            }
        }
        let fail = hit.expect("位置冻结 140 秒都没有判定失败");
        assert!(
            matches!(fail, Fail::PositionStalled { stalled_for, .. } if stalled_for >= STALL_LIMIT),
            "判定原因不对: {fail:?}"
        );
        assert_eq!(fail.code(), "position_stalled");
    }

    /// 有进程在跑但没有新帧（渲染链断了）：必须判定失败。
    #[test]
    fn frozen_frames_are_a_stall() {
        let mut tracker = SoakTracker::new(Limits::soak(7200));
        let mut hit = None;
        for second in 0..=120u64 {
            // 位置靠音频时钟推进，但一帧都没渲染：`FramesStalled`。
            if let Some(fail) = tracker.sample(hb(second, second * 1000, 42)) {
                hit = Some(fail);
                break;
            }
        }
        let fail = hit.expect("帧数冻结 120 秒都没有判定失败");
        assert!(
            matches!(fail, Fail::FramesStalled { stalled_for, .. } if stalled_for >= STALL_LIMIT),
            "判定原因不对: {fail:?}"
        );
        assert_eq!(fail.code(), "frames_stalled");
    }

    /// 片尾提前到达（素材比预算短）：立刻失败，不能等到两小时。
    #[test]
    fn early_end_of_file_fails_immediately() {
        let mut tracker = SoakTracker::new(Limits::soak(7200));
        assert_eq!(tracker.sample(hb(0, 0, 0)), None);
        assert_eq!(tracker.sample(hb(1, 1000, 30)), None);
        tracker.note_end();
        let fail = tracker
            .sample(hb(2, 2000, 60))
            .expect("Ended 之后没有判定失败");
        assert_eq!(fail.code(), "early_eof");
        assert!(
            tracker
                .finish(hb(2, 2000, 60))
                .iter()
                .any(|f| f.code() == "early_eof")
        );
    }

    /// 引擎错误就是失败，不管位置还在不在推进。
    #[test]
    fn engine_error_fails() {
        let mut tracker = SoakTracker::new(Limits::soak(7200));
        assert_eq!(tracker.sample(hb(0, 0, 0)), None);
        tracker.note_error("Network: 连接断了".to_string());
        assert_eq!(
            tracker.sample(hb(1, 1000, 30)).map(|f| f.code()),
            Some("engine_error")
        );
        assert_eq!(tracker.error_count(), 1);
    }

    /// 20 秒没有首帧就是失败（与 live.rs 的首帧预算一致）。
    #[test]
    fn no_first_frame_within_budget_fails() {
        let mut tracker = SoakTracker::new(Limits::soak(7200));
        assert_eq!(tracker.sample(hb(19, 0, 0)), None);
        let fail = tracker
            .sample(hb(20, 0, 0))
            .expect("20 秒没首帧却没有判定失败");
        assert_eq!(fail.code(), "no_first_frame");
    }

    /// 跑不满预算（被提前杀掉 / 自己提前退出）是失败，哪怕这段时间播得完美。
    #[test]
    fn too_short_run_fails() {
        let mut tracker = SoakTracker::new(Limits::soak(7200));
        for second in 0..=600u64 {
            assert_eq!(tracker.sample(hb(second, second * 1000, second * 30)), None);
        }
        let fails = tracker.finish(hb(600, 600_000, 18_000));
        assert_eq!(fails.len(), 1, "只该报太短: {fails:?}");
        assert_eq!(fails[0].code(), "too_short");
    }

    /// 位置推进速度不是 1x（被加速 / 虚拟时钟）也要失败：这正是"不许假长跑"的闸门。
    #[test]
    fn rate_outside_one_x_fails() {
        let mut fast = SoakTracker::new(Limits::soak(3600));
        for second in 0..=3600u64 {
            assert_eq!(fast.sample(hb(second, second * 2000, second * 30)), None);
        }
        let fails = fast.finish(hb(3600, 7_200_000, 108_000));
        assert_eq!(
            fails.iter().map(Fail::code).collect::<Vec<_>>(),
            ["rate_too_fast"]
        );

        let mut slow = SoakTracker::new(Limits::soak(3600));
        for second in 0..=3600u64 {
            assert_eq!(slow.sample(hb(second, second * 500, second * 30)), None);
        }
        let fails = slow.finish(hb(3600, 1_800_000, 108_000));
        assert_eq!(
            fails.iter().map(Fail::code).collect::<Vec<_>>(),
            ["rate_too_slow"]
        );
    }
}
