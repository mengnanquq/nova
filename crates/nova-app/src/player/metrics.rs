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
            "audio_track": audio_track,
            "subtitle_track": subtitle_track,
            "volume": view.volume,
            "muted": view.muted,
            "rate": view.rate,
        }))
    }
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
