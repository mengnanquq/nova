// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 按来源的请求限流。
//!
//! 一个 [`RateLimiter`] 是一个"预约下一个发送时刻"的队列：每次 `acquire` 拿到一个槽位，
//! 槽位之间至少隔 `interval`。用 tokio 的 `Instant` 而不是 `SystemTime`——后者会被
//! 系统对时往回拨，导致刚发的请求又被当成"很久以前"。

use std::time::Duration;

use tokio::sync::Mutex;
use tokio::time::Instant;

/// 每个来源一个的限流器。
#[derive(Debug)]
pub struct RateLimiter {
    interval: Duration,
    next: Mutex<Instant>,
}

impl RateLimiter {
    /// 每秒最多 `per_second` 次（下限按 1 次/秒处理）。
    pub fn per_second(per_second: u32) -> Self {
        let per_second = per_second.max(1);
        Self::with_interval(Duration::from_millis(1_000 / u64::from(per_second)))
    }

    /// 两次请求之间的最小间隔。
    pub fn with_interval(interval: Duration) -> Self {
        Self {
            interval,
            next: Mutex::new(Instant::now()),
        }
    }

    /// 槽位间隔。
    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// 等到下一个可用槽位再返回。
    ///
    /// 锁在等待期间一直持有：后到的请求排在后面，按顺序得到各自的槽位，
    /// 不会出现"等的人越多、并发越猛"的惊群。
    pub async fn acquire(&self) {
        let mut next = self.next.lock().await;
        let now = Instant::now();
        let wait = next.saturating_duration_since(now);
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        *next = Instant::now() + self.interval;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn first_slot_is_immediate_and_later_ones_are_spaced() {
        let limiter = RateLimiter::with_interval(Duration::from_millis(120));

        let start = Instant::now();
        limiter.acquire().await;
        assert!(start.elapsed() < Duration::from_millis(50));

        limiter.acquire().await;
        assert!(start.elapsed() >= Duration::from_millis(100));
    }

    #[tokio::test]
    async fn concurrent_acquires_get_distinct_slots() {
        let limiter = RateLimiter::with_interval(Duration::from_millis(60));
        let start = Instant::now();

        tokio::join!(limiter.acquire(), limiter.acquire(), limiter.acquire());

        // join! 按顺序拿锁，第三个槽位至少排到 2×interval。
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(100),
            "elapsed = {elapsed:?}"
        );
    }

    #[test]
    fn zero_rate_falls_back_to_one_per_second() {
        assert_eq!(
            RateLimiter::per_second(0).interval(),
            Duration::from_secs(1)
        );
        assert_eq!(
            RateLimiter::per_second(4).interval(),
            Duration::from_millis(250)
        );
    }
}
