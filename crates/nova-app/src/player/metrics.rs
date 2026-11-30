// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 播放会话的量化指标快照（调试通道 `metrics` / `capture`）。
//!
//! 原来这些值只服务 `--play --capture` 的一次性判定（`player/capture.rs`，已随启动
//! 参数删除）。现在它们是一条可随时查询的调试命令，所以拆成"取数"与"判定"两半：
//! 这里只取数（`Player` 是唯一来源：会话位置 / 引擎指标 / 渲染帧数 / 轨道），
//! 判定在 [`super::capture`]。
//!
//! **没有活会话时返回 `None`**：退出播放页后播放器对象还留在槽里复用引擎与音量，
//! 但会话已经收尾（`Session::reset` → `Idle`），这时报一堆上一部片子的指标只会误导。

use serde_json::{Value, json};

use super::{Player, SessionState};

impl Player {
    /// 当前播放会话的量化指标；没有活会话时 `None`。
    ///
    /// 每项都标清来源，免得把"引擎还没枚举到"读成"没有"：
    /// - 首帧耗时 / 帧龄 / 丢帧 / 缓冲 / 编码：mpv（`EngineMetrics`）；
    /// - 位置 / 时长 / 状态：`Session`（界面显示的同一份）；
    /// - 渲染帧数：本进程把 mpv 纹理画进窗口的次数；
    /// - 音轨 / 字幕轨：与播放页菜单同一份 `PlayerView`。
    pub(crate) fn metrics(&mut self) -> Option<Value> {
        if !self.session_alive() {
            return None;
        }
        let view = self.live_view();
        let state = self.session.state();
        let position = self.session.position();
        let duration = self.session.duration();
        let start = self.target.as_ref().or(self.pending.as_ref());
        // 码率走 `Player::bitrate_bps()`：重试期间 `target` / `pending` 都可能为空，
        // 还要靠最后一次起播的码率兜底（复审 🟡4）。
        let bitrate_bps = self.bitrate_bps();
        let (engine, frames) = {
            let host = self.host.borrow();
            (host.engine_metrics(), host.rendered_frames())
        };
        let first_frame_ms = engine
            .as_ref()
            .and_then(|metrics| metrics.first_frame_latency)
            .map(|latency| latency.as_secs_f64() * 1000.0);
        let advance_ms = match (self.first_frame_position, self.first_frame_at) {
            (Some(first), Some(_)) => position.saturating_sub(first).as_millis() as u64,
            _ => 0,
        };
        let fps = match (
            engine.as_ref().and_then(|metrics| metrics.first_frame_age),
            frames,
        ) {
            (Some(age), frames) if age.as_secs_f64() > 0.05 && frames > 0 => {
                Some(frames as f64 / age.as_secs_f64())
            }
            _ => None,
        };
        let (audio_track, subtitle_track) = live_tracks(&view);
        let net = net_metrics(engine.as_ref(), bitrate_bps);
        Some(json!({
            "session": true,
            "item": start.map(|target| target.item_id.as_str().to_owned()),
            "source": start.map(|target| target.source_id.as_str().to_owned()),
            "title": start.map(|target| target.title.clone()),
            "state": format!("{state:?}"),
            "playing": view.playing,
            "paused": state == SessionState::Paused,
            "buffering": view.buffering,
            "ended": view.ended,
            "error": view.error,
            "position_ms": position.as_millis() as u64,
            "duration_ms": duration.map(|total| total.as_millis() as u64),
            // 首帧之后推进了多少：`keep-open` 停在 EOF 时它是最后一个可信信号
            // （判定见 `player/capture.rs`）。
            "advance_ms": advance_ms,
            "first_frame_ms": first_frame_ms,
            "first_frame_at_ms": self.first_frame_at
                .map(|at| at.elapsed().as_millis() as u64),
            "hwdec_requested": engine.as_ref().and_then(|metrics| metrics.requested_hwdec.clone()),
            "hwdec_active": engine.as_ref().and_then(|metrics| metrics.active_hwdec.clone()),
            "video_codec": engine.as_ref().and_then(|metrics| metrics.video_codec.clone()),
            "audio_codec": engine.as_ref().and_then(|metrics| metrics.audio_codec.clone()),
            "width": engine.as_ref().and_then(|metrics| metrics.video_size).map(|(w, _)| w),
            "height": engine.as_ref().and_then(|metrics| metrics.video_size).map(|(_, h)| h),
            "frame_drop_count": engine.as_ref().map(|metrics| metrics.frame_drop_count),
            "decoder_frame_drop_count": engine
                .as_ref()
                .map(|metrics| metrics.decoder_frame_drop_count),
            "paused_for_cache": engine.as_ref().map(|metrics| metrics.paused_for_cache),
            "demuxer_cache_duration_s": engine
                .as_ref()
                .and_then(|metrics| metrics.demuxer_cache_duration),
            "engine_buffering": engine.as_ref().map(|metrics| metrics.buffering),
            "rendered_frames": frames,
            "fps": fps,
            "net": net,
            "audio_track": audio_track,
            "subtitle_track": subtitle_track,
            "volume": view.volume,
            "muted": view.muted,
            "rate": view.rate,
        }))
    }
}

/// 网络与缓存指标（`metrics.net`）。
///
/// 来源都是 mpv 属性（见 `docs/debugging.md`「net：网络与缓存」）：
///
/// - `speed_bps`：`cache-speed`（**字节/秒**，mpv 的 1 秒窗口 I/O 速率）；
/// - `peak_speed_bps`：本次打开见过的最大 `cache-speed`（起播第一秒的瞬时值常常远
///   低于线路真实吞吐，`throughput_ok` 用峰值判）；
/// - `speed_mbps`：当前速度换算成**兆比特/秒**（×8 / 1e6），与 `bitrate_bps` 同一单位，
///   方便直接和码率比；
/// - `fw_bytes` / `total_bytes`：`demuxer-cache-state` 的两个字节数（后者是 mpv
///   文档里的 “other field”，读不到就是 `null`）；
/// - `stream_pos` / `file_size`：已读字节位置与源总大小；
/// - `bitrate_bps`：所选资源声明的码率（bps，来自 `sources` 缓存，不是 mpv 读的）；
/// - `throughput_ok`：`speed >= bitrate`；任一侧拿不到就是 `null`（不猜）。
fn net_metrics(
    engine: Option<&nova_playback_mpv::EngineMetrics>,
    bitrate_bps: Option<u64>,
) -> Value {
    let speed_bps = engine.and_then(|metrics| {
        // `cache-speed` 与 `raw-input-rate` 手册说相同，但实测偶尔只有一份可读。
        metrics.cache_speed_bps.or(metrics.raw_input_rate_bps)
    });
    let speed_mbps = speed_bps.map(|bps| bps as f64 * 8.0 / 1_000_000.0);
    // 判定与 `capture` 用同一个口径：**峰值**速度（`cache-speed` 是 1 秒窗口的瞬时值，
    // 起播第一秒的小样本会把快线误判成吞吐不够）。读不到峰值时退回当前速度。
    let peak_speed_bps = engine
        .and_then(|metrics| metrics.peak_cache_speed_bps)
        .or(speed_bps);
    let throughput_ok = match (peak_speed_bps, bitrate_bps) {
        (Some(speed), Some(bitrate)) if bitrate > 0 => Some(speed.saturating_mul(8) >= bitrate),
        _ => None,
    };
    json!({
        "speed_bps": speed_bps,
        "peak_speed_bps": peak_speed_bps,
        "speed_mbps": speed_mbps,
        "fw_bytes": engine.and_then(|metrics| metrics.fw_bytes),
        "total_bytes": engine.and_then(|metrics| metrics.total_bytes),
        "file_size": engine.and_then(|metrics| metrics.file_size),
        "stream_pos": engine.and_then(|metrics| metrics.stream_pos),
        "raw_input_rate_bps": engine.and_then(|metrics| metrics.raw_input_rate_bps),
        "bitrate_bps": bitrate_bps,
        "throughput_ok": throughput_ok,
    })
}

/// 取当前选中的音轨 / 字幕轨（与 `view.player` 同一口径）。
fn live_tracks(view: &nova_ui::PlayerView) -> (Value, Value) {
    let selected = |tracks: &[nova_ui::TrackItem]| match tracks.iter().find(|track| track.selected)
    {
        Some(track) => json!({
            "index": track.index,
            "label": track.label,
            "detail": track.detail,
        }),
        None => Value::Null,
    };
    (
        selected(&view.audio_tracks),
        selected(&view.subtitle_tracks),
    )
}

/// 空状态（没有播放会话时代替 [`Player::metrics`]）。
///
/// 明确的空态而不是省略字段：脚本读 `metrics.session == false` 就能区分"没在播"
/// 与"命令失败"。
pub(crate) fn empty_metrics() -> Value {
    json!({
        "session": false,
        "note": "没有播放会话：先用 {\"cmd\":\"play\",\"item\":\"<id>\"} 起播",
    })
}

#[cfg(test)]
mod tests {
    use super::net_metrics;

    fn engine(speed: Option<u64>, raw: Option<u64>) -> nova_playback_mpv::EngineMetrics {
        nova_playback_mpv::EngineMetrics {
            cache_speed_bps: speed,
            peak_cache_speed_bps: speed,
            raw_input_rate_bps: raw,
            fw_bytes: Some(1_048_576),
            total_bytes: Some(2_097_152),
            stream_pos: Some(3_145_728),
            file_size: Some(12_000_000),
            ..Default::default()
        }
    }

    /// 速度与码率都拿得到时给出判定；`speed_bps` 是字节/秒，`speed_mbps` 换算成兆比特。
    #[test]
    fn throughput_is_judged_from_speed_and_bitrate() {
        let net = net_metrics(Some(&engine(Some(775_000), None)), Some(11_300_000));
        assert_eq!(net["speed_bps"], serde_json::json!(775_000));
        let mbps = net["speed_mbps"].as_f64().expect("speed_mbps 是数字");
        assert!((mbps - 6.2).abs() < 0.01, "{mbps}");
        assert_eq!(net["throughput_ok"], serde_json::json!(false));
        assert_eq!(net["bitrate_bps"], serde_json::json!(11_300_000));
        assert_eq!(net["fw_bytes"], serde_json::json!(1_048_576));
        assert_eq!(net["stream_pos"], serde_json::json!(3_145_728));
        assert_eq!(net["file_size"], serde_json::json!(12_000_000));

        let fast = net_metrics(Some(&engine(Some(2_000_000), None)), Some(11_300_000));
        assert_eq!(fast["throughput_ok"], serde_json::json!(true));
    }

    /// 判定看**峰值**速度：首秒小样本之后速度爬升，`throughput_ok` 必须是 ok（复审 🟡3）。
    #[test]
    fn throughput_uses_the_peak_not_a_single_sample() {
        let mut metrics = engine(Some(120_000), None);
        assert_eq!(metrics.peak_cache_speed_bps, Some(120_000));
        metrics.peak_cache_speed_bps = Some(2_400_000);
        let net = net_metrics(Some(&metrics), Some(11_300_000));
        assert_eq!(net["speed_bps"], serde_json::json!(120_000));
        assert_eq!(net["peak_speed_bps"], serde_json::json!(2_400_000));
        assert_eq!(
            net["throughput_ok"],
            serde_json::json!(true),
            "2.4 MB/s ≈ 19.2 Mbps ≥ 11.3 Mbps：只看单次采样会误判成不够"
        );

        // 峰值读不到（旧引擎 / 刚 open）时退回当前速度，不因为少一个字段就放弃判定。
        let mut metrics = engine(Some(2_000_000), None);
        metrics.peak_cache_speed_bps = None;
        let net = net_metrics(Some(&metrics), Some(11_300_000));
        assert_eq!(net["peak_speed_bps"], serde_json::json!(2_000_000));
        assert_eq!(net["throughput_ok"], serde_json::json!(true));
    }

    /// 拿不到值一律 `null`：没有引擎指标、没有码率、或者码率是 0（脏数据）。
    #[test]
    fn unknown_values_are_null_not_zero() {
        let net = net_metrics(None, None);
        assert!(net["speed_bps"].is_null(), "{net}");
        assert!(net["speed_mbps"].is_null(), "{net}");
        assert!(net["stream_pos"].is_null(), "{net}");
        assert!(net["throughput_ok"].is_null(), "{net}");

        let net = net_metrics(Some(&engine(None, Some(500_000))), None);
        // `cache-speed` 读不到时退回 `raw-input-rate`（手册说两者相同）。
        assert_eq!(net["speed_bps"], serde_json::json!(500_000));
        assert!(net["throughput_ok"].is_null(), "没有码率就不能判");

        let net = net_metrics(Some(&engine(Some(500_000), None)), Some(0));
        assert!(net["throughput_ok"].is_null(), "码率 0 不能判成够");
    }
}
