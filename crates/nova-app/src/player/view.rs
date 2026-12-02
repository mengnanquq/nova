// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 引擎状态 → [`PlayerView`] 字段的搬运（纯函数，可单测）。
//!
//! 轨道列表**必须来自引擎枚举**（`EngineEvent::TracksChanged`），不是服务端元信息猜的；
//! 服务端说有三条音轨、文件里只有两条的情况是真实存在的。

use nova_core::{MediaStream, StreamKind};
use nova_playback::{EngineDiagnostics, SubtitleSelection, TrackSet};
use nova_ui::TrackItem;

/// 服务端外挂字幕在菜单里的编号偏移。
///
/// 服务端流序号不是 mpv 的 `sid`；菜单回调只有一个 `u32`，所以外挂轨用
/// `偏移 + 服务端 index` 生成一个**仅用于菜单**的编号，播放层收到后再减回去。
/// 取值要能安全转成 Slint 的 `i32`（上层 `as i32`）：10 亿给服务端 index
/// 留了足够空间（`PlaybackInfo` 的流数量本来就有上限）。
pub(crate) const SERVER_SUBTITLE_MENU_BASE: u32 = 1_000_000_000;

/// 服务端流序号 → 菜单编号。溢出 / 超出 `i32` 时不提供这一项。
pub(crate) fn server_subtitle_menu_id(index: u32) -> Option<u32> {
    let id = index.checked_add(SERVER_SUBTITLE_MENU_BASE)?;
    (id <= i32::MAX as u32).then_some(id)
}

/// 菜单编号 → 服务端流序号（`None` = 不是服务端外挂轨）。
pub(crate) fn server_subtitle_stream_index(menu_id: u32) -> Option<u32> {
    menu_id.checked_sub(SERVER_SUBTITLE_MENU_BASE)
}

/// 引擎枚举出的音轨列表。
pub(crate) fn audio_tracks(tracks: &TrackSet, selected: Option<u32>) -> Vec<TrackItem> {
    tracks
        .audio()
        .map(|stream| {
            TrackItem::new(stream.index, audio_label(stream))
                .with_detail(audio_detail(stream))
                .with_selected(selected == Some(stream.index))
        })
        .collect()
}

/// 引擎枚举出的字幕列表（"关闭"由界面上单独一项表示，不在这里）。
///
/// 包含引擎自己报上来的**本地外挂轨**（用户在文件对话框里挑的，或服务端外挂文件
/// `sub-add` 之后的同一条引擎轨）：它们的 `index` 是 mpv `sid`，必须在这里参与打勾。
/// 服务端 `DeliveryUrl` 的原始流序号不是 `sid`，由 [`server_subtitle_tracks`]
/// 用独立菜单编号追加；两者不能互相冒充。
pub(crate) fn subtitle_tracks(tracks: &TrackSet, selected: &SubtitleSelection) -> Vec<TrackItem> {
    let selected_index = selected.track_index();
    let external_index = external_subtitle_index(tracks, selected);
    tracks
        .subtitles()
        .map(|stream| {
            let mut item = TrackItem::new(stream.index, subtitle_label(stream))
                .with_detail(subtitle_detail(stream))
                .with_selected(
                    selected_index == Some(stream.index) || external_index == Some(stream.index),
                );
            if is_bitmap_subtitle(stream) {
                item = item.with_bitmap_subtitle();
            }
            item
        })
        .collect()
}

/// 外挂字幕当前落在哪条**引擎轨道**上。
///
/// 用户选的是 `External { path }`（没有 sid），引擎 `sub-add <path> select` 之后会在
/// 轨道表里多出一条 `is_external` 的字幕轨。菜单上要把它标成当前项，否则加载成功后
/// 仍然显示"关闭"打勾，与实际画面不符。
///
/// 取序号最大的那条：引擎加载前会先 `sub-remove` 掉已有的外挂轨（`worker.rs` 的
/// `remove_external_subtitles`），所以同一时刻只有一条；不取"第一条"是为了万一
/// 服务端也带外挂轨时选中**刚加载的**那一条（mpv 的 `sub-add` 追加在末尾）。
fn external_subtitle_index(tracks: &TrackSet, selected: &SubtitleSelection) -> Option<u32> {
    if !matches!(selected, SubtitleSelection::External { .. }) {
        return None;
    }
    tracks
        .subtitles()
        .filter(|stream| stream.is_external)
        .map(|stream| stream.index)
        .max()
}

/// 服务端外挂字幕列表（与引擎内嵌轨分开展示）。
///
/// 选中状态按**服务端流序号**判定：`selected` 是播放器记的 `selected_server_subtitle`，
/// 不是 `SubtitleSelection`（外挂字幕在引擎侧没有 `sid`）。
pub(crate) fn server_subtitle_tracks(
    streams: &[MediaStream],
    selected: Option<u32>,
) -> Vec<TrackItem> {
    streams
        .iter()
        .filter(|stream| {
            stream.is_external && stream.url.as_deref().is_some_and(|url| !url.is_empty())
        })
        .filter_map(|stream| {
            let menu_id = server_subtitle_menu_id(stream.index)?;
            let detail = subtitle_detail(stream);
            let detail = if detail.is_empty() {
                "服务端外挂".to_owned()
            } else {
                format!("服务端外挂 · {detail}")
            };
            let mut item = TrackItem::new(menu_id, format!("{} · 外挂", subtitle_label(stream)))
                .with_detail(detail)
                .with_selected(selected == Some(stream.index));
            if is_bitmap_subtitle(stream) {
                item = item.with_bitmap_subtitle();
            }
            Some(item)
        })
        .collect()
}

/// 诊断行：`直连 · hwdec=vaapi · 1920x1080`。
pub(crate) fn engine_line(
    diagnostics: &EngineDiagnostics,
    video_size: Option<(u32, u32)>,
) -> String {
    let hwdec = diagnostics.active_hwdec.as_deref().unwrap_or("未知");
    match video_size {
        Some((width, height)) => format!("直连 · hwdec={hwdec} · {width}x{height}"),
        None => format!("直连 · hwdec={hwdec}"),
    }
}

fn audio_label(stream: &MediaStream) -> String {
    let language = language_label(stream);
    let codec = stream.codec.to_uppercase();
    match &stream.title {
        Some(title) if !title.trim().is_empty() => format!("{title} ({codec})"),
        _ => format!("{language} ({codec})"),
    }
}

fn audio_detail(stream: &MediaStream) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(audio) = &stream.audio {
        if let Some(channels) = audio.channels {
            parts.push(format!("{channels} 声道"));
        }
        if let Some(rate) = audio.sample_rate {
            parts.push(format!("{:.1} kHz", f64::from(rate) / 1000.0));
        }
        if let Some(profile) = &audio.profile
            && !profile.trim().is_empty()
        {
            parts.push(profile.clone());
        }
    }
    if stream.is_default {
        parts.push("默认".to_owned());
    }
    parts.join(" · ")
}

fn subtitle_label(stream: &MediaStream) -> String {
    let language = language_label(stream);
    let format = stream
        .subtitle
        .as_ref()
        .and_then(|subtitle| subtitle.format.clone())
        .unwrap_or_else(|| stream.codec.clone())
        .to_uppercase();
    match &stream.title {
        Some(title) if !title.trim().is_empty() => format!("{title} ({format})"),
        _ => format!("{language} ({format})"),
    }
}

fn subtitle_detail(stream: &MediaStream) -> String {
    let mut parts: Vec<String> = Vec::new();
    if stream.is_external {
        parts.push("外挂文件".to_owned());
    }
    if stream.is_forced {
        parts.push("强制".to_owned());
    }
    if is_bitmap_subtitle(stream) {
        parts.push("引擎渲染，样式不可改".to_owned());
    }
    if stream
        .subtitle
        .as_ref()
        .is_some_and(|subtitle| subtitle.hearing_impaired)
    {
        parts.push("听障字幕".to_owned());
    }
    parts.join(" · ")
}

fn language_label(stream: &MediaStream) -> String {
    if stream.language.is_undetermined() {
        "未标注语言".to_owned()
    } else {
        stream.language.as_str().to_owned()
    }
}

/// 图形字幕：样式由引擎烧进画面，界面不能承诺可改字体。
fn is_bitmap_subtitle(stream: &MediaStream) -> bool {
    if stream.kind != StreamKind::Subtitle {
        return false;
    }
    let codec = stream.codec.to_ascii_lowercase();
    matches!(
        codec.as_str(),
        "hdmv_pgs_subtitle" | "pgs" | "dvd_subtitle" | "dvdsub" | "dvb_subtitle" | "xsub"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use nova_core::{AudioDetails, Language, SubtitleDetails};

    fn audio(index: u32, language: &str, channels: u16) -> MediaStream {
        let mut stream = MediaStream::audio(
            index,
            "eac3",
            AudioDetails {
                channels: Some(channels),
                sample_rate: Some(48_000),
                bitrate: None,
                profile: None,
            },
            Language::new(language),
        );
        stream.title = Some("国语".to_owned());
        stream
    }

    fn subtitle(index: u32, codec: &str) -> MediaStream {
        let mut stream = MediaStream::subtitle(index, codec, Language::new("zh-Hans"));
        stream.subtitle = Some(SubtitleDetails {
            format: Some(codec.to_owned()),
            hearing_impaired: false,
        });
        stream
    }

    #[test]
    fn audio_tracks_mark_the_selected_one() {
        let set = TrackSet::new(vec![audio(1, "eng", 6), audio(2, "zh", 2)]);
        let items = audio_tracks(&set, Some(2));
        assert_eq!(items.len(), 2);
        assert!(!items[0].selected);
        assert!(items[1].selected);
        assert!(items[1].label.contains("国语"), "{}", items[1].label);
        assert!(items[1].detail.as_deref().unwrap_or("").contains("2 声道"));
    }

    #[test]
    fn bitmap_subtitles_are_flagged() {
        let set = TrackSet::new(vec![
            subtitle(3, "subrip"),
            subtitle(4, "hdmv_pgs_subtitle"),
        ]);
        let items = subtitle_tracks(&set, &SubtitleSelection::Track(4));
        assert!(!items[0].is_bitmap_subtitle);
        assert!(items[1].is_bitmap_subtitle);
        assert!(items[1].selected);
        assert!(!items[0].selected);
        assert!(
            items[1]
                .detail
                .as_deref()
                .unwrap_or("")
                .contains("引擎渲染"),
            "{:?}",
            items[1].detail
        );
    }

    /// 外挂字幕：选择是 `External { path }`（没有 sid），但引擎 `sub-add ... select`
    /// 之后报上来的那条外挂字幕轨要标成当前项——否则加载成功后菜单还显示“关闭”打勾。
    #[test]
    fn external_subtitle_marks_the_engine_external_track() {
        let embedded = subtitle(3, "subrip");
        let mut external = subtitle(4, "ass");
        external.is_external = true;
        let set = TrackSet::new(vec![embedded, external]);

        let selection = SubtitleSelection::External {
            path: "/tmp/a.ass".to_owned(),
        };
        let items = subtitle_tracks(&set, &selection);
        assert!(!items[0].selected, "内嵌轨不该被标成选中：{items:?}");
        assert!(items[1].selected, "外挂轨才是当前项：{items:?}");
        assert!(
            items[1]
                .detail
                .as_deref()
                .unwrap_or("")
                .contains("外挂文件"),
            "外挂轨要标出来源：{:?}",
            items[1].detail
        );

        // 选内嵌轨时，外挂轨不再自动打勾。
        let items = subtitle_tracks(&set, &SubtitleSelection::Track(3));
        assert!(items[0].selected);
        assert!(!items[1].selected);

        // 关字幕：谁都不打勾（外挂选择只影响 External 那一种情形）。
        let items = subtitle_tracks(&set, &SubtitleSelection::Off);
        assert!(items.iter().all(|item| !item.selected));
    }

    #[test]
    fn subtitle_off_selects_nothing() {
        let set = TrackSet::new(vec![subtitle(3, "subrip")]);
        let items = subtitle_tracks(&set, &SubtitleSelection::Off);
        assert!(items.iter().all(|item| !item.selected));
    }

    /// 字幕菜单里「一条轨都没有」只能是引擎真的没枚举到字幕轨（画面上的字烧录在
    /// 视频里，即硬字幕）；不能是我们把没语言 / 没标题 / 图形字幕滤掉了。
    #[test]
    fn subtitle_list_shows_every_engine_track_and_only_what_the_engine_reports() {
        // 无语言、无标题、无 SubtitleDetails 的 PGS 图形字幕。
        let untagged =
            MediaStream::subtitle(7, "hdmv_pgs_subtitle", nova_core::Language::undetermined());
        let set = TrackSet::new(vec![untagged]);
        let items = subtitle_tracks(&set, &SubtitleSelection::Off);
        assert_eq!(items.len(), 1, "无元数据的字幕轨也必须列出：{items:?}");
        assert_eq!(items[0].index, 7);
        assert!(items[0].label.contains("未标注语言"), "{}", items[0].label);
        assert!(items[0].is_bitmap_subtitle, "PGS 要标注为图形字幕");

        // 硬字幕：引擎只有视频 + 音轨，字幕列表就是空（界面上只剩「关闭」）。
        let hard_subbed = TrackSet::new(vec![audio(1, "eng", 2)]);
        assert!(subtitle_tracks(&hard_subbed, &SubtitleSelection::Off).is_empty());
    }

    #[test]
    fn server_subtitles_use_a_separate_menu_id_namespace() {
        let mut external = subtitle(4, "subrip");
        external.is_external = true;
        external.url = Some("/Videos/1/Subtitles/4/Stream.srt".to_owned());
        let mut no_url = subtitle(5, "ass");
        no_url.is_external = true;

        let items = server_subtitle_tracks(&[external.clone(), no_url], Some(4));
        assert_eq!(items.len(), 1, "没有地址的外挂轨不能列进菜单");
        let menu_id = server_subtitle_menu_id(4).expect("4 号应当能生成菜单编号");
        assert_eq!(items[0].index, menu_id);
        assert_eq!(server_subtitle_stream_index(menu_id), Some(4));
        assert_eq!(server_subtitle_stream_index(4), None);
        assert!(items[0].selected, "外挂轨按服务端流序号标记选中");
        assert!(items[0].label.contains("外挂"), "{}", items[0].label);
        assert!(
            items[0]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("服务端外挂"))
        );
        assert!(!server_subtitle_tracks(&[external], Some(9))[0].selected);
    }

    /// 本地外挂（引擎 `sub-add` 后的那条轨）与服务端外挂（`DeliveryUrl` 菜单项）
    /// 是两套编号 / 两套打勾依据，不能互相冒充。
    #[test]
    fn local_and_server_external_tracks_do_not_impersonate_each_other() {
        let mut local = subtitle(9, "subrip");
        local.is_external = true;
        let set = TrackSet::new(vec![subtitle(3, "subrip"), local]);

        let items = subtitle_tracks(
            &set,
            &SubtitleSelection::External {
                path: "/tmp/local.srt".to_owned(),
            },
        );
        assert_eq!(items.len(), 2, "引擎本地外挂轨必须留在列表里：{items:?}");
        assert!(items[1].selected, "本地外挂按引擎 sid 打勾：{items:?}");
        assert!(
            items[1]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("外挂文件")),
            "本地外挂标来源：{:?}",
            items[1].detail
        );
        assert!(
            !items[1]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("服务端外挂")),
            "本地外挂不能冒充服务端外挂：{:?}",
            items[1].detail
        );

        let mut server = subtitle(9, "subrip");
        server.is_external = true;
        server.url = Some("/Videos/1/Subtitles/9/Stream.srt".to_owned());
        let server_items = server_subtitle_tracks(&[server], None);
        assert_eq!(server_items.len(), 1);
        assert!(
            server_items[0]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("服务端外挂")),
            "{:?}",
            server_items[0].detail
        );
        assert!(!server_items[0].selected, "没选服务端轨就不打勾");
        assert_eq!(
            server_items[0].index,
            server_subtitle_menu_id(9).expect("菜单编号"),
            "服务端轨必须落在独立编号空间"
        );
    }

    #[test]
    fn engine_line_reports_hwdec_and_size() {
        let diagnostics = EngineDiagnostics {
            requested_hwdec: Some("vaapi".into()),
            active_hwdec: Some("vaapi".into()),
            hw_decode_active: true,
            ..EngineDiagnostics::default()
        };
        assert_eq!(
            engine_line(&diagnostics, Some((1920, 1080))),
            "直连 · hwdec=vaapi · 1920x1080"
        );
        assert_eq!(engine_line(&diagnostics, None), "直连 · hwdec=vaapi");
        assert_eq!(
            engine_line(&EngineDiagnostics::default(), None),
            "直连 · hwdec=未知"
        );
    }
}
