// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! `{"cmd":"capture"}` 的判定口径（原 `--play --capture` 的五项验收标准）。
//!
//! 原先这套判定与捕获流程混在 `player/capture.rs` 里（跟着启动参数一起删除了）。
//! 现在只保留**纯函数**部分：取数在 [`super::metrics`]，等秒数 / 回读窗口由调试通道
//! 驱动，判定在 [`judge`] ——判定是唯一需要回归测试的部分，抽出来才能不建窗口、
//! 不碰 mpv 地钉住阈值。
//!
//! 五项标准（`docs/ui-architecture.md` 播放器规范 + ADR-0001）：
//!
//! | 指标 | 阈值 |
//! |---|---|
//! | 首帧耗时 | < 1.5 s（`--max-first-frame` 以前的默认值） |
//! | 媒体位置推进 | ≥ 首帧之后可播时长的 90% |
//! | `hwdec-current` | `vaapi` |
//! | 捕获画面 | 非全黑（均值 > 8、方差 > 100，[`PixelStats::looks_like_video`]） |
//! | 丢帧 | ≤ 5 |
//!
//! **播到素材结尾算通过**（后来修好的判定）：`keep-open=yes` 会把最后一帧停在 EOF，
//! 位置不再推进，这时"推进不足"是必然的，不是缺陷（实测：660s 的请求碰上 400s 的
//! 素材，位置停在 400s，被旧工具误判成"未通过"）。判据是位置距元数据时长 1 秒以内。

use std::time::Duration;

use super::gl::PixelStats;

/// 首帧预算的默认值（局域网口径）。真实 WAN 上的 4K HDR 起播要几秒，所以
/// `capture` 命令允许 `max_first_frame` 覆盖它。
pub(crate) const DEFAULT_MAX_FIRST_FRAME: Duration = Duration::from_millis(1500);

/// 一次捕获的参数。
#[derive(Clone, Copy, Debug)]
pub(crate) struct Policy {
    /// 首帧之后要播放多少秒。
    pub(crate) seconds: f64,
    /// 首帧预算。
    pub(crate) max_first_frame: Duration,
}

impl Policy {
    /// 由命令参数构造；非法秒数回落到 5 秒（与旧 `--seconds` 一致）。
    pub(crate) fn new(seconds: f64) -> Self {
        Self {
            seconds: if seconds.is_finite() && seconds > 0.0 {
                seconds
            } else {
                5.0
            },
            max_first_frame: DEFAULT_MAX_FIRST_FRAME,
        }
    }
}

/// 回读那一拍的全部实测值（判定输入）。
#[derive(Clone, Debug)]
pub(crate) struct Sample {
    /// 当前媒体位置。
    pub(crate) position: Duration,
    /// 元数据时长（`None` = 未知）。
    pub(crate) duration: Option<Duration>,
    /// 首帧耗时（从 open 到第一帧）。
    pub(crate) first_frame: Option<Duration>,
    /// 首帧以来媒体位置的推进量。
    pub(crate) advance: Duration,
    /// 首帧以来的墙钟时间。
    pub(crate) wall: Duration,
    /// 渲染进窗口纹理的帧数。
    pub(crate) frames: u64,
    /// mpv 累计丢帧。
    pub(crate) dropped: u64,
    /// `hwdec-current`（读不到时是 `"no"`）。
    pub(crate) hwdec: String,
    /// 回读到的窗口像素统计。
    pub(crate) stats: PixelStats,
    /// 窗口物理尺寸。
    pub(crate) window: (u32, u32),
    /// 实测下载速度峰值（字节/秒，`metrics.net.peak_speed_bps`）；读不到时 `None`。
    ///
    /// 用峰值而不是单次采样：`cache-speed` 是 1 秒窗口的瞬时值，首秒的小样本会把
    /// 快线判成“吞吐不够”（复审 🟡3）。
    pub(crate) peak_speed_bps: Option<u64>,
    /// 所选资源声明的码率（bps）；服务端没给时 `None`。
    pub(crate) bitrate_bps: Option<u64>,
}

/// 一次捕获的结论。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Outcome {
    /// 首帧耗时（秒；`-1` = 未知）。
    pub(crate) first_frame_s: f64,
    /// 渲染进纹理的帧数。
    pub(crate) frames: u64,
    /// mpv 报告的累计丢帧。
    pub(crate) dropped: u64,
    /// `hwdec-current`。
    pub(crate) hwdec: String,
    /// 媒体位置推进（秒）。
    pub(crate) advance_s: f64,
    /// 首帧之后实际经过的墙钟时间（秒）。
    pub(crate) wall_s: f64,
    /// 捕获画面平均亮度。
    pub(crate) mean_luma: f64,
    /// 捕获画面亮度方差。
    pub(crate) variance: f64,
    /// 窗口尺寸（物理像素）。
    pub(crate) window: (u32, u32),
    /// 是否播到了素材结尾（"推进不足"在这种情况下不算失败）。
    pub(crate) reached_end: bool,
    /// `throughput_ok`：下载速度**峰值** ≥ 码率；两侧任一未知时是 `None`。
    pub(crate) throughput_ok: Option<bool>,
    /// 未达标的指标（空 = 通过）。
    pub(crate) failures: Vec<String>,
}

impl Outcome {
    /// 是否通过全部验收。
    pub(crate) fn passed(&self) -> bool {
        self.failures.is_empty()
    }

    /// 调试通道的结构化结果（不包含 `path` / 指标本体：调用方把它们并进去）。
    pub(crate) fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "passed": self.passed(),
            "failures": self.failures,
            "first_frame_s": self.first_frame_s,
            "advance_s": self.advance_s,
            "wall_s": self.wall_s,
            "reached_end": self.reached_end,
            "throughput_ok": self.throughput_ok,
            "frames": self.frames,
            "dropped": self.dropped,
            "hwdec": self.hwdec,
            "mean_luma": self.mean_luma,
            "variance": self.variance,
            "window": [self.window.0, self.window.1],
        })
    }
}

/// 按旧工具的阈值判定一次捕获。
pub(crate) fn judge(policy: &Policy, sample: &Sample) -> Outcome {
    let mut failures = Vec::new();
    let first_frame_s = sample
        .first_frame
        .map(|value| value.as_secs_f64())
        .unwrap_or(-1.0);
    let budget = policy.max_first_frame.as_secs_f64();
    if !(0.0..budget).contains(&first_frame_s) {
        failures.push(format!(
            "首帧耗时 {first_frame_s:.3}s ≥ {budget:.2}s 或未知"
        ));
    }
    let advance_s = sample.advance.as_secs_f64();
    // 起播那段本来就不可能推进：WAN 上 4K HDR 首帧要几秒。所以按"首帧之后还剩多少
    // 时间"来要求，再留 10% 给缓冲抖动。
    let playable_s = (policy.seconds - first_frame_s.max(0.0)).max(0.0);
    let required = playable_s * 0.9;
    // 播到结尾就算通过：`keep-open=yes` 会把最后一帧停在 EOF，位置不再推进。
    let reached_end = sample
        .duration
        .is_some_and(|total| !total.is_zero() && sample.position + Duration::from_secs(1) >= total);
    if !reached_end && advance_s < required {
        failures.push(format!(
            "位置只推进了 {advance_s:.2}s（要求 ≥ {required:.2}s）"
        ));
    }
    if !sample.hwdec.eq_ignore_ascii_case("vaapi") {
        failures.push(format!("hwdec-current={}（要求 vaapi）", sample.hwdec));
    }
    if !sample.stats.looks_like_video() {
        failures.push(format!(
            "捕获画面全黑或接近全黑（均值 {:.1}，方差 {:.0}）",
            sample.stats.mean_luma, sample.stats.variance
        ));
    }
    if sample.dropped > 5 {
        failures.push(format!("丢帧 {} 帧（要求 ≤ 5）", sample.dropped));
    }
    // 已经判定失败时，把“线路吞吐不够”补进失败原因：同一份 `failures` 里写一条
    // “下载 X Mbps < 码率 Y Mbps”，免得把“线路慢”当成“解码 / 渲染有问题”。
    //
    // **它本身不是通过条件**：`capture` 只播几秒，缓存够的时候慢线路也能通过；
    // 吞吐是否足够单独看 `throughput_ok`。所以只在已有失败项时追加原因。
    if !failures.is_empty()
        && let Some(reason) = throughput_failure(sample)
    {
        failures.push(reason);
    }
    Outcome {
        first_frame_s,
        frames: sample.frames,
        dropped: sample.dropped,
        hwdec: sample.hwdec.clone(),
        advance_s,
        wall_s: sample.wall.as_secs_f64(),
        mean_luma: sample.stats.mean_luma,
        variance: sample.stats.variance,
        window: sample.window,
        reached_end,
        throughput_ok: match (sample.peak_speed_bps, sample.bitrate_bps) {
            (Some(speed), Some(bitrate)) if bitrate > 0 => Some(speed.saturating_mul(8) >= bitrate),
            _ => None,
        },
        failures,
    }
}

/// 线路吞吐不足的失败文案；拿不到速度 / 码率或吞吐够用时是 `None`。
///
/// 判据与 `metrics.net.throughput_ok` 完全一致（`peak_speed * 8 >= bitrate`），两份口径
/// 不能各算各的：调试通道看到 `throughput_ok: false`，`capture` 就必须说明原因。
pub(crate) fn throughput_failure(sample: &Sample) -> Option<String> {
    let speed = sample.peak_speed_bps?;
    let bitrate = sample.bitrate_bps.filter(|bps| *bps > 0)?;
    if speed.saturating_mul(8) >= bitrate {
        return None;
    }
    Some(format!(
        "下载 {:.1}Mbps < 码率 {:.1}Mbps（线路吞吐不够，不是解码 / 渲染问题）",
        speed as f64 * 8.0 / 1_000_000.0,
        bitrate as f64 / 1_000_000.0
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video_stats() -> PixelStats {
        PixelStats {
            mean_luma: 100.0,
            variance: 900.0,
        }
    }

    fn sample() -> Sample {
        Sample {
            position: Duration::from_secs(15),
            duration: Some(Duration::from_secs(60)),
            first_frame: Some(Duration::from_millis(700)),
            advance: Duration::from_secs(5),
            wall: Duration::from_secs(5),
            frames: 300,
            dropped: 0,
            hwdec: "vaapi".to_owned(),
            stats: video_stats(),
            window: (1280, 800),
            peak_speed_bps: None,
            bitrate_bps: None,
        }
    }

    #[test]
    fn happy_path_passes() {
        let outcome = judge(&Policy::new(5.0), &sample());
        assert!(outcome.passed(), "{:?}", outcome.failures);
        assert!((outcome.advance_s - 5.0).abs() < 1e-6);
    }

    #[test]
    fn every_metric_can_fail() {
        let mut sample = sample();
        sample.position = Duration::from_millis(11_000);
        sample.advance = Duration::from_secs(0);
        sample.frames = 30;
        sample.dropped = 40;
        sample.hwdec = "no".to_owned();
        sample.first_frame = Some(Duration::from_secs(2));
        sample.duration = None;
        sample.stats = PixelStats::default();
        let outcome = judge(&Policy::new(5.0), &sample);
        assert!(!outcome.passed());
        let text = outcome.failures.join("；");
        for expected in ["首帧", "位置", "hwdec", "全黑", "丢帧"] {
            assert!(text.contains(expected), "缺少 {expected}：{text}");
        }
        assert_eq!(outcome.first_frame_s, 2.0);
    }

    /// 位置停在片尾（`keep-open`）不能再判失败——这是旧工具误判过的场景。
    #[test]
    fn stopping_at_the_end_of_media_passes_the_advance_check() {
        let mut sample = sample();
        // 请求 660s，素材只有 400s：位置停在 400s，推进远远不够。
        sample.duration = Some(Duration::from_secs(400));
        sample.position = Duration::from_secs(400);
        sample.advance = Duration::from_secs(120);
        sample.wall = Duration::from_secs(120);
        let outcome = judge(&Policy::new(660.0), &sample);
        assert!(outcome.reached_end);
        assert!(outcome.passed(), "{:?}", outcome.failures);
    }

    /// 真机 12796 片头（黑底 AMPLEX logo 卡）的回读：均值 5.3、方差 877。
    ///
    /// 旧判据（均值 > 8 且方差 > 100）把这一帧判成“捕获画面全黑”，而同一瞬间
    /// `screenshot` 拿到的就是这一帧（同一条回读）——失败项实际不可信。
    /// 暗但有结构的画面必须算有画面。
    #[test]
    fn a_dark_but_structured_frame_is_not_reported_as_black() {
        let mut sample = sample();
        sample.stats = PixelStats {
            mean_luma: 5.309674542499431,
            variance: 876.569197149554,
        };
        let outcome = judge(&Policy::new(5.0), &sample);
        let text = outcome.failures.join("；");
        assert!(
            !text.contains("全黑"),
            "暗画面（片头黑底 logo）不能报全黑：{text}"
        );
        assert!(outcome.passed(), "其余指标都达标，应整体通过：{text}");
    }

    /// 线路吞吐不够时要说明原因：同一份 `failures` 里写出“下载 X Mbps < 码率 Y Mbps”。
    ///
    /// 这条是用户报「6489 起播慢」的调查结论之一：不写出来就只能看到“首帧超预算”，
    /// 分不清是线路慢还是解码 / 渲染问题。
    #[test]
    fn slow_line_is_named_in_the_failure_reason() {
        let mut sample = sample();
        // 6.2 Mbps 的实测下载速度 vs 11.3 Mbps 的码率。
        sample.peak_speed_bps = Some(775_000);
        sample.bitrate_bps = Some(11_300_000);
        // 首帧超预算（> 1.5s）已经判失败：这时才把线路吞吐写成原因。
        sample.first_frame = Some(Duration::from_secs(3));
        let outcome = judge(&Policy::new(5.0), &sample);
        assert!(!outcome.passed());
        assert_eq!(outcome.throughput_ok, Some(false));
        let text = outcome.failures.join("；");
        assert!(text.contains("下载 6.2Mbps"), "{text}");
        assert!(text.contains("码率 11.3Mbps"), "{text}");

        // 其余都达标时，吞吐不足只体现在 `throughput_ok`，不改变通过判定。
        sample.first_frame = Some(Duration::from_millis(700));
        let outcome = judge(&Policy::new(5.0), &sample);
        assert!(outcome.passed(), "{:?}", outcome.failures);
        assert_eq!(outcome.throughput_ok, Some(false));
    }

    /// 吞吐够用时不写这条失败；速度 / 码率任一侧未知时也不写（不猜）。
    #[test]
    fn throughput_failure_is_silent_when_ok_or_unknown() {
        let mut sample = sample();
        sample.peak_speed_bps = Some(2_000_000);
        sample.bitrate_bps = Some(11_300_000);
        assert!(throughput_failure(&sample).is_none(), "16 Mbps ≥ 11.3 Mbps");
        let outcome = judge(&Policy::new(5.0), &sample);
        assert_eq!(outcome.throughput_ok, Some(true));
        assert!(outcome.passed(), "{:?}", outcome.failures);

        // 只有一侧：`throughput_ok` 是 null，不写失败原因。
        sample.peak_speed_bps = None;
        assert_eq!(throughput_failure(&sample), None);
        assert_eq!(judge(&Policy::new(5.0), &sample).throughput_ok, None);
        sample.peak_speed_bps = Some(1);
        sample.bitrate_bps = None;
        assert_eq!(throughput_failure(&sample), None);
        assert_eq!(judge(&Policy::new(5.0), &sample).throughput_ok, None);
        // 码率 0 是脏数据：不拿它当“线路一定够”。
        sample.bitrate_bps = Some(0);
        assert_eq!(throughput_failure(&sample), None);
        assert_eq!(judge(&Policy::new(5.0), &sample).throughput_ok, None);
    }

    /// 判定用**峰值**速度：起播第一秒的小样本之后速度爬升，判定必须是 ok（复审 🟡3）。
    ///
    /// `capture` 播 5 秒就判定，`cache-speed` 的 1 秒窗口恰好最容易读到起播小样本；
    /// 修复前这里拿小样本比码率，快线也会报“线路吞吐不够”。
    #[test]
    fn throughput_is_judged_from_the_peak_speed() {
        let mut sample = sample();
        sample.first_frame = Some(Duration::from_millis(700));
        sample.bitrate_bps = Some(11_300_000);
        // 起播第一秒：0.775 MB/s ≈ 6.2 Mbps，低于 11.3 Mbps 的码率。
        sample.peak_speed_bps = Some(775_000);
        assert_eq!(judge(&Policy::new(5.0), &sample).throughput_ok, Some(false));
        assert!(throughput_failure(&sample).is_some());

        // 同一个会话的峰值爬到 2.4 MB/s ≈ 19.2 Mbps：判定 ok，不再写吞吐失败。
        sample.peak_speed_bps = Some(2_400_000);
        let outcome = judge(&Policy::new(5.0), &sample);
        assert_eq!(outcome.throughput_ok, Some(true));
        assert!(throughput_failure(&sample).is_none());
        assert!(outcome.passed(), "{:?}", outcome.failures);
    }

    #[test]
    fn seconds_must_be_positive() {
        assert_eq!(Policy::new(-1.0).seconds, 5.0, "非法秒数回落到 5 秒");
        assert_eq!(Policy::new(2.5).seconds, 2.5);
        assert_eq!(Policy::new(f64::NAN).seconds, 5.0);
    }
}
