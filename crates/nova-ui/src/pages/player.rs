// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 播放页绑定层：视图模型 → Slint 属性。
//!
//! 所有判断都在 [`crate::viewmodel::PlayerView`] 里，这里只搬运字段。
//! [`TICK_INTERVAL`] 必须与 `player_overlay.slint` 里 `Timer.interval` 一致；它只是
//! **触发节奏**，真正喂给视图模型的增量由 [`PlayerTickClock`] 按墙钟算。

use std::time::{Duration, Instant};

use crate::AppWindow;
use crate::pages::{assets::ImageStore, convert};
use crate::viewmodel::PlayerView;

/// 自动隐藏计时的**期望**心跳间隔（与 `player_overlay.slint` 的 `Timer.interval` 一致）。
///
/// Slint 的重复 `Timer` 不补发漏掉的触发（`now() + interval` 排下一拍），事件循环一慢
/// 触发就变稀；所以这个常量只当「第一拍的增量」和「触发节奏」，**不能**当成每一拍真正
/// 过去的时间（见 [`PlayerTickClock`]）。
pub const TICK_INTERVAL: Duration = Duration::from_millis(250);

/// 单拍增量的上限：事件循环挂起 / 窗口被挂起之后再回来时，一次 `tick` 最多算 1s。
///
/// 不设上限的话，一次长阻塞（比如 30s）会在下一拍把 `idle` 直接推过 `AUTO_HIDE_DELAY`，
/// 用户看到的是「刚回来控制层就没了」。上限是兜底，不是主路径：正常离开 / 重进播放页
/// 会显式 [`PlayerTickClock::reset`]。
pub const MAX_TICK_DELTA: Duration = Duration::from_secs(1);

/// 播放页 `Timer` 的墙钟节拍：把「触发时刻」换算成真正喂给视图模型的增量。
///
/// 视图模型（`PlayerView::tick(delta)`）的语义不变：它只认「过去了多少时间」。以前这里
/// 直接把常量 [`TICK_INTERVAL`]（250ms）喂进去，于是 `AUTO_HIDE_DELAY`（3s）变成了
/// 「触发 12 次」——事件循环慢的时候要 5~8s 才隐藏，`VOLUME_HINT_DURATION` 同样被拉长。
///
/// 时钟是**注入**的（`advance(now)`），单测给假 `Instant` 就能复现慢循环。
#[derive(Debug, Default)]
pub(crate) struct PlayerTickClock {
    last: Option<Instant>,
}

impl PlayerTickClock {
    /// 推进一拍，返回这一拍的真实增量。
    ///
    /// * 首拍（或 `reset` 之后）：回退到 [`TICK_INTERVAL`]，没有「上一次」可比；
    /// * 之后：`now - last`，上限 [`MAX_TICK_DELTA`]。
    pub(crate) fn advance(&mut self, now: Instant) -> Duration {
        let delta = match self.last {
            // `saturating_duration_since`：时钟不会被往回拨，但也不该 panic。
            Some(last) => now.saturating_duration_since(last).min(MAX_TICK_DELTA),
            None => TICK_INTERVAL,
        };
        self.last = Some(now);
        delta
    }

    /// 清掉「上一次」，下次 `advance` 从 [`TICK_INTERVAL`] 重新开始。
    ///
    /// 离开播放页（`Timer` 停了）时调用：否则那个已经过期的 `last` 会让重新进来的
    /// 第一拍吃掉整段空闲时间。
    pub(crate) fn reset(&mut self) {
        self.last = None;
    }
}

/// 把播放页视图模型写进 Slint。
pub fn apply(ui: &AppWindow, view: &PlayerView, images: &ImageStore) {
    apply_for(ui, view, images, "");
}

/// 把播放页视图模型写进 Slint，并带上当前条目标识（供上层回传与取背景图）。
pub fn apply_for(ui: &AppWindow, view: &PlayerView, images: &ImageStore, item_id: &str) {
    let mut data = convert::player_data(view, images, item_id);
    data.item_id = item_id.into();
    ui.set_player(data);
}

/// 拖动进度条：只更新气泡文本，不动播放位置（松手才 seek）。
pub fn apply_scrub(ui: &AppWindow, view: &PlayerView, ratio: f32) {
    ui.set_player_scrub_text(view.scrub_text(ratio).into());
}

/// 结束拖动：清空气泡文本。
pub fn clear_scrub(ui: &AppWindow) {
    ui.set_player_scrub_text("".into());
}

#[cfg(test)]
mod tests {
    use super::{MAX_TICK_DELTA, PlayerTickClock, TICK_INTERVAL};
    use crate::viewmodel::{AUTO_HIDE_DELAY, PlayerView};
    use std::time::{Duration, Instant};

    /// 正在播放、控制层可见的视图模型：自动隐藏的唯一前提（`can_auto_hide`）。
    fn playing() -> PlayerView {
        PlayerView::new("沙丘：第二部").with_playing(true)
    }

    /// CI 那次 macOS 的真实现场：`Timer` 名义上 250ms 一拍，但事件循环每拍要
    /// 700ms（`capture` 回读 + 布局求值把主线程占住），Slint 不补发漏掉的触发。
    ///
    /// 旧实现每拍喂常量 250ms：`AUTO_HIDE_DELAY`（3s）要点 12 拍才到，
    /// 也就是**墙钟 8.4s** 才隐藏。这里同时锁住两件事：真实增量喂进去之后
    /// 累计墙钟 3s 出头就隐藏，以及旧口径确实要 12 拍（先红后绿的对照）。
    #[test]
    fn slow_700ms_tick_loop_hides_controls_after_three_seconds_of_wall_clock() {
        let mut clock = PlayerTickClock::default();
        let mut view = playing();
        let start = Instant::now();
        // 先把「首拍 = TICK_INTERVAL」那一下走掉，后面每拍都是 700ms 的真实增量。
        clock.advance(start);
        let mut elapsed = Duration::ZERO;
        let mut ticks = 0u32;
        loop {
            elapsed += Duration::from_millis(700);
            let delta = clock.advance(start + elapsed);
            view.tick(delta);
            ticks += 1;
            if !view.controls_visible {
                break;
            }
            assert!(ticks < 40, "控制层一直没隐藏：{ticks} 拍");
        }
        // 700 * 5 = 3500ms：第一次跨过 3s 的那一拍就隐藏（不留 8.4s 那么夸张）。
        assert_eq!(ticks, 5);
        assert!(elapsed >= AUTO_HIDE_DELAY, "{elapsed:?}");
        assert!(
            elapsed <= AUTO_HIDE_DELAY + Duration::from_millis(700),
            "{elapsed:?}"
        );

        // 旧口径（每拍都喂 TICK_INTERVAL）在同一条时间线上要 12 拍 / 8.4s 墙钟：
        // 这就是「间歇性失败」的由来，改回去这条断言会立刻红。
        let mut legacy = playing();
        let mut legacy_ticks = 0u32;
        while legacy.controls_visible {
            legacy.tick(TICK_INTERVAL);
            legacy_ticks += 1;
            assert!(legacy_ticks < 40);
        }
        assert_eq!(legacy_ticks, 12);
        assert_eq!(
            Duration::from_millis(700) * legacy_ticks,
            Duration::from_millis(8400)
        );
    }

    /// 首拍没有「上一次」可比：回退到 Timer 名义间隔，不能凭空算一大段。
    #[test]
    fn first_tick_falls_back_to_the_timer_interval() {
        let mut clock = PlayerTickClock::default();
        let start = Instant::now();
        assert_eq!(clock.advance(start), TICK_INTERVAL);
        assert_eq!(
            clock.advance(start + Duration::from_millis(120)),
            Duration::from_millis(120)
        );
    }

    /// 事件循环挂起很久（合盖 / 主线程被占住）：单拍增量封顶 1s，
    /// 恢复后的第一拍不会把 `idle` 一次推过 3s。
    #[test]
    fn oversized_gap_is_clamped_to_one_second() {
        let mut clock = PlayerTickClock::default();
        let start = Instant::now();
        clock.advance(start);
        assert_eq!(
            clock.advance(start + Duration::from_secs(300)),
            MAX_TICK_DELTA
        );
        let mut view = playing();
        view.tick(MAX_TICK_DELTA);
        assert!(view.controls_visible, "一拍 1s 不该让控制层立刻消失");
    }

    /// 离开播放页（`Timer` 停过）再回来：`reset` 清掉过期的 `last`，第一拍只算
    /// 一个心跳；就算忘了 `reset`，上限也兜住「重新进来就瞬间隐藏」。
    #[test]
    fn reentering_the_player_page_does_not_hide_instantly() {
        let mut clock = PlayerTickClock::default();
        let mut view = playing();
        let start = Instant::now();
        view.tick(clock.advance(start));
        assert!(view.controls_visible);

        // 离开：`App::player_exit`（Esc / 换页）会调它。
        clock.reset();
        // 回来：名义上刚过 250ms，真实时间却很可能是几分钟之后。
        let back = start + Duration::from_secs(900);
        let delta = clock.advance(back);
        assert_eq!(delta, TICK_INTERVAL, "reset 之后首拍必须回退到心跳间隔");
        view.tick(delta);
        assert!(view.controls_visible, "重新进入播放页不该瞬间隐藏控制层");

        // 兜底：没有 `reset` 时上限也保证不会一拍吃掉整段空闲。
        let stale = clock.advance(back + Duration::from_secs(900));
        assert_eq!(stale, MAX_TICK_DELTA);
        view.tick(stale);
        assert!(view.controls_visible, "超长间隔最多算 1s，控制层仍可见");
    }

    /// 音量提示同样按真实墙钟走（旧实现被拉长到 12 拍 ≈ 8.4s 才消失）。
    #[test]
    fn volume_hint_uses_the_same_wall_clock_delta() {
        let mut clock = PlayerTickClock::default();
        let mut view = playing();
        let start = Instant::now();
        // 先走掉首拍（回退到 TICK_INTERVAL），后面每拍才是 700ms 的真实增量。
        clock.advance(start);
        view.note_volume_change();
        let mut elapsed = Duration::ZERO;
        while view.volume_hint_visible() {
            elapsed += Duration::from_millis(700);
            view.tick(clock.advance(start + elapsed));
            assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
        }
        assert!(elapsed >= crate::viewmodel::VOLUME_HINT_DURATION);
        assert!(elapsed <= crate::viewmodel::VOLUME_HINT_DURATION + Duration::from_millis(700));
    }
}
