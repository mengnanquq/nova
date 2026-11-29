// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 媒体实体：电影、剧集、季、集。
//!
//! 四种实体共享一个结构而不是四个结构：服务端 API（Emby / Jellyfin）本身就用同一种
//! 条目返回它们，界面的列表与详情页也按同一套字段渲染。用 `kind` 区分语义。

use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::ids::ItemId;

/// 条目类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    /// 电影。
    Movie,
    /// 剧集（剧集本身不可播放）。
    Series,
    /// 季（不可播放）。
    Season,
    /// 集（可播放）。
    Episode,
}

impl MediaKind {
    /// 是否可以直接播放（电影与单集）。
    pub fn is_playable(self) -> bool {
        matches!(self, Self::Movie | Self::Episode)
    }

    /// 是否是一个容器（下面还有子条目需要再请求一层）。
    pub fn is_container(self) -> bool {
        matches!(self, Self::Series | Self::Season)
    }
}

/// 图片地址集合。存绝对 URL（由适配层基于服务器地址拼接并校验），界面层只负责加载。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageSet {
    /// 竖版海报。
    pub poster: Option<String>,
    /// 横版背景图。
    pub backdrop: Option<String>,
    /// 标题 logo（透明 PNG）。
    pub logo: Option<String>,
    /// 缩略图 / 截图。
    pub thumb: Option<String>,
    /// 海报的版本标记（服务端 `ImageTags.Primary`）。
    ///
    /// 图片 URL 在服务端换图后通常不变，所以缓存键必须带上它，否则会一直命中旧图。
    #[serde(default)]
    pub poster_tag: Option<String>,
    /// 背景图的版本标记。
    #[serde(default)]
    pub backdrop_tag: Option<String>,
}

impl ImageSet {
    /// 首选展示图：优先背景图，退化为海报。
    pub fn hero(&self) -> Option<&str> {
        self.backdrop
            .as_deref()
            .or(self.poster.as_deref())
            .or(self.thumb.as_deref())
    }
}

/// 跨服共享的用户观看状态。
///
/// 没有 `Eq`：`played_percentage` 是 `f32`（服务端给的百分比，`0.0..=100.0`）。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UserData {
    /// 是否已看完。
    pub played: bool,
    /// 上次观看位置（用于"继续观看"）。
    pub resume_position: Duration,
    /// 播放次数。
    pub play_count: u32,
    /// 是否收藏。
    pub favorite: bool,
    /// 服务端给的**已观看百分比**（`0.0..=100.0`）。
    ///
    /// 列表 / `children(季)` 响应里的集常常没有 `RunTimeTicks`（实测 Emby），
    /// 只靠 `resume_position / runtime` 算不出进度；服务端自己算好的这个百分比
    /// 是选集面板上「看到几成」的唯一来源。缺字段时保持 `None`。
    #[serde(default)]
    pub played_percentage: Option<f32>,
    /// 服务端记录的**最近播放时间**（`LastPlayedDate`，unix 秒）。
    ///
    /// 只有单条详情端点稳定给这个字段；列表 / Resume 响应里它是 `null`（实测
    /// Emby 4.15），所以「继续观看」的**顺序不按它排**，而是按服务端 Resume 的顺序
    /// 编号（见 `nova-storage` 的 `resume_rank`）。这里保留它只是为了不丢掉详情已经
    /// 拿到的播放时间：它随整个 `MediaItem` 存在 `items.payload` 里，**没有**单独
    /// 的列（没有生产代码按列读它）。没有这个字段（没播过 / 旧 payload）时为 `None`。
    #[serde(default)]
    pub last_played_date: Option<i64>,
}

/// 服务端给出的**外部 id**（`ProviderIds`：TMDB / IMDb / TVDB）。
///
/// 这是服务端自己的元数据，不是 Nova 的去向判断：它标明「这一条在外部站点上是哪部片」，
/// 用来匹配 / 显示，不参与可见性。
///
/// 三个字段都是 `Option`：服务端只给它在元数据里抓到的那些（只配了 IMDb 抓取器就没有
/// `Tmdb`），整体缺失时保持 [`ProviderIds::default`]——所以旧 payload（没有
/// `provider_ids` 这个键）能照常反序列化，不需要迁移数据库。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderIds {
    /// TMDB id。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmdb: Option<String>,
    /// IMDb id（`tt` 开头）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imdb: Option<String>,
    /// TVDB id（剧集 / 集常用）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tvdb: Option<String>,
}

impl ProviderIds {
    /// 三个 id 一个都没有。
    pub fn is_empty(&self) -> bool {
        self.tmdb.is_none() && self.imdb.is_none() && self.tvdb.is_none()
    }
}

/// 统一的媒体条目。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MediaItem {
    /// 条目标识（服务器作用域内唯一）。
    pub id: ItemId,
    /// 条目类型。
    pub kind: MediaKind,
    /// 显示标题。
    pub title: String,
    /// 排序标题（缺失时用 `title`）。
    pub sort_title: String,
    /// 原始语言标题。
    pub original_title: Option<String>,
    /// 发行年份。
    pub year: Option<u16>,
    /// 简介。
    pub overview: Option<String>,
    /// 类型标签（动作 / 剧情 …）。
    pub genres: Vec<String>,
    /// 时长。剧集条目上通常为 0，需从可播放资源读取。
    pub runtime: Option<Duration>,
    /// 父条目：集的父是季，季的父是剧集，电影的父为空。
    pub parent_id: Option<ItemId>,
    /// 所属季号（集的 `ParentIndexNumber`）：季 / 电影 / 剧集为 `None`。
    ///
    /// 与 `index_number`（集号）配套，用来拼「第X季第Y集」文案。选集面板每季单独
    /// 查询时用不到它（季号来自被查询的季），只有 `GET /Shows/NextUp` 这类跨季返回
    /// 单集的端点要用：服务端没给 `ParentIndexNumber` 时由调用方按 `parent_id`（季）
    /// 去缓存里补。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_index_number: Option<u32>,
    /// 季号 / 集号。
    pub index_number: Option<u32>,
    /// 集号区间结束（多集合并成一个文件时使用）。
    pub index_number_end: Option<u32>,
    /// 子条目数量（剧集有季数，季有集数）。
    pub child_count: Option<u32>,
    /// 图片。
    pub images: ImageSet,
    /// 用户观看状态。
    pub user_data: UserData,
    /// 服务端给出的外部 id（TMDB / IMDb / TVDB）。
    ///
    /// `#[serde(default)]`：旧 payload 里没有这个键，反序列化必须照常成功
    /// （`items` 表把整个结构塞进 `payload` 列，加字段不迁移数据库）。
    #[serde(default)]
    pub provider_ids: ProviderIds,
    /// 服务端记录的**入库时间**（`DateCreated`，unix 秒）。
    ///
    /// 首页「最近添加」与媒体库的「最近添加」排序都按它倒序：用本地写库时间排
    /// 会在整库同步后全落在同一秒，退化成标题序；点开一次详情又会把那条顶到最前。
    /// 解析不出 / 服务端没给（旧 payload、`Fields` 没请求、格式不认识）时为
    /// `None`，排序里排在有时间的条目之后。
    ///
    /// `#[serde(default)]`：旧 payload 里没有这个键，反序列化必须照常成功。
    #[serde(default)]
    pub date_created: Option<i64>,
}

impl MediaItem {
    /// 该条目自身能否直接播放。
    pub fn is_playable(&self) -> bool {
        self.kind.is_playable()
    }

    /// 观看进度比例 `0.0..=1.0`；没有任何进度信息时返回 `None`。
    ///
    /// 优先用服务端的 `played_percentage`：`children(季)` 回来的集一般**没有**
    /// `RunTimeTicks`（实测 Emby），退回 `resume_position / runtime` 会恒为 `None`，
    /// 选集面板上的进度条就永远不亮。只有服务端没给百分比（旧版 Jellyfin /
    /// 本地写入的行）时才退回按时长算。
    pub fn progress_fraction(&self) -> Option<f32> {
        if let Some(percent) = self.user_data.played_percentage {
            if percent.is_finite() {
                return Some((percent / 100.0).clamp(0.0, 1.0));
            }
        }
        let total = self.runtime?.as_secs_f32();
        if total <= 0.0 {
            return None;
        }
        Some((self.user_data.resume_position.as_secs_f32() / total).clamp(0.0, 1.0))
    }

    /// 是否应出现在"继续观看"里：未看完、有进度、且不是刚开头。
    pub fn is_in_progress(&self, min_seconds: u64) -> bool {
        !self.user_data.played
            && self.user_data.resume_position.as_secs() >= min_seconds
            && self
                .progress_fraction()
                .is_some_and(|fraction| fraction < 0.95)
    }

    /// 排序标题：服务端没给就用显示标题。
    pub fn sort_key(&self) -> &str {
        if self.sort_title.is_empty() {
            &self.title
        } else {
            &self.sort_title
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(
        kind: MediaKind,
        runtime: Option<Duration>,
        resume: Duration,
        played: bool,
    ) -> MediaItem {
        MediaItem {
            parent_index_number: None,
            id: ItemId::new("1"),
            kind,
            title: "T".into(),
            sort_title: String::new(),
            original_title: None,
            year: None,
            overview: None,
            genres: Vec::new(),
            runtime,
            parent_id: None,
            index_number: None,
            index_number_end: None,
            child_count: None,
            images: ImageSet::default(),
            user_data: UserData {
                played,
                resume_position: resume,
                ..UserData::default()
            },
            provider_ids: ProviderIds::default(),
            date_created: None,
        }
    }

    /// 旧 payload（没有 `provider_ids` 这个键）必须照常反序列化。
    ///
    /// `items.payload` 存的是整个 [`MediaItem`]，所以像「给条目加字段」这种改动
    /// **一层迁移都不做**：老行由 `#[serde(default)]` 兑底成 [`ProviderIds::default`]，
    /// 刷新后自然写上新值。
    #[test]
    fn deserializes_legacy_payload_without_provider_ids() {
        let legacy = r#"{
            "id": "6489",
            "kind": "movie",
            "title": "哆啦A梦：大雄与翼之勇者",
            "sort_title": "哆啦A梦：大雄与翼之勇者",
            "original_title": null,
            "year": 2001,
            "overview": null,
            "genres": [],
            "runtime": null,
            "parent_id": null,
            "index_number": null,
            "index_number_end": null,
            "child_count": null,
            "images": {
                "poster": null,
                "backdrop": null,
                "logo": null,
                "thumb": null
            },
            "user_data": {
                "played": false,
                "resume_position": { "secs": 0, "nanos": 0 },
                "play_count": 0,
                "favorite": false
            }
        }"#;
        let item: MediaItem = serde_json::from_str(legacy).expect("旧 payload 必须能解析");
        assert_eq!(item.title, "哆啦A梦：大雄与翼之勇者");
        assert!(item.provider_ids.is_empty(), "缺字段时默认为空");
        assert!(item.provider_ids.tmdb.is_none());
        // 同一份旧 payload 也没有 `date_created` / `last_played_date`：
        // 「最近添加」和「继续观看」把它们当作“服务端没给”。
        assert_eq!(item.date_created, None);
        assert_eq!(item.user_data.last_played_date, None);

        // 新 payload 带 id：往返不丢，且空的 id 不占体积（skip_serializing_if）。
        let mut item = item;
        item.provider_ids = ProviderIds {
            tmdb: Some("162".to_owned()),
            imdb: Some("tt0297993".to_owned()),
            tvdb: None,
        };
        let json = serde_json::to_string(&item).expect("应当能序列化");
        assert!(json.contains("\"provider_ids\""), "{json}");
        assert!(!json.contains("tvdb"), "空的 id 不写进 payload：{json}");
        let back: MediaItem = serde_json::from_str(&json).expect("应当能解析");
        assert_eq!(back, item);
    }

    #[test]
    fn only_movie_and_episode_are_playable() {
        assert!(MediaKind::Movie.is_playable());
        assert!(MediaKind::Episode.is_playable());
        assert!(!MediaKind::Series.is_playable());
        assert!(MediaKind::Series.is_container());
    }

    #[test]
    fn progress_fraction_clamps_and_handles_unknown_runtime() {
        let halfway = item(
            MediaKind::Movie,
            Some(Duration::from_secs(100)),
            Duration::from_secs(50),
            false,
        );
        assert_eq!(halfway.progress_fraction(), Some(0.5));

        let no_runtime = item(MediaKind::Movie, None, Duration::from_secs(50), false);
        assert_eq!(no_runtime.progress_fraction(), None);

        let zero_runtime = item(
            MediaKind::Movie,
            Some(Duration::ZERO),
            Duration::from_secs(50),
            false,
        );
        assert_eq!(zero_runtime.progress_fraction(), None);

        let overdue = item(
            MediaKind::Movie,
            Some(Duration::from_secs(100)),
            Duration::from_secs(500),
            false,
        );
        assert_eq!(overdue.progress_fraction(), Some(1.0));
    }

    #[test]
    fn in_progress_requires_unfinished_and_meaningful_position() {
        let runtime = Some(Duration::from_secs(3600));
        let fresh = item(MediaKind::Movie, runtime, Duration::from_secs(0), false);
        assert!(!fresh.is_in_progress(30));

        let ten_seconds = item(MediaKind::Movie, runtime, Duration::from_secs(10), false);
        assert!(!ten_seconds.is_in_progress(30));

        let resumed = item(MediaKind::Movie, runtime, Duration::from_secs(600), false);
        assert!(resumed.is_in_progress(30));

        let finished = item(MediaKind::Movie, runtime, Duration::from_secs(3500), false);
        assert!(!finished.is_in_progress(30));

        let watched = item(MediaKind::Movie, runtime, Duration::from_secs(600), true);
        assert!(!watched.is_in_progress(30));
    }

    /// 服务端的 `PlayedPercentage` 优先于「续播点 / 时长」：集的列表响应常常
    /// 没有 `RunTimeTicks`，靠时长算不出来。
    #[test]
    fn played_percentage_wins_over_resume_over_runtime() {
        let mut entry = item(
            MediaKind::Episode,
            Some(Duration::from_secs(100)),
            Duration::from_secs(10),
            false,
        );
        // 没有百分比：退回续播点 / 时长。
        assert_eq!(entry.progress_fraction(), Some(0.1));
        // 有百分比：以它为准（服务端知道真实时长，本地时长可能是错的）。
        entry.user_data.played_percentage = Some(42.0);
        assert_eq!(entry.progress_fraction(), Some(0.42));
        // 时长未知也能给出进度（这正是选集面板需要的）。
        entry.runtime = None;
        assert_eq!(entry.progress_fraction(), Some(0.42));
        // 越界值仍然夹到 0..=1。
        entry.user_data.played_percentage = Some(150.0);
        assert_eq!(entry.progress_fraction(), Some(1.0));
        entry.user_data.played_percentage = Some(-5.0);
        assert_eq!(entry.progress_fraction(), Some(0.0));
        // 非有限值按“没给”处理，退回时长（这里时长为空 → None）。
        entry.user_data.played_percentage = Some(f32::NAN);
        assert_eq!(entry.progress_fraction(), None);
    }

    #[test]
    fn sort_key_falls_back_to_title() {
        let mut entry = item(MediaKind::Movie, None, Duration::ZERO, false);
        entry.title = "Blade Runner".into();
        assert_eq!(entry.sort_key(), "Blade Runner");
        entry.sort_title = "Blade Runner 2049".into();
        assert_eq!(entry.sort_key(), "Blade Runner 2049");
    }

    #[test]
    fn serde_roundtrip() {
        let entry = item(
            MediaKind::Episode,
            Some(Duration::from_secs(1440)),
            Duration::ZERO,
            false,
        );
        let json = serde_json::to_string(&entry).unwrap();
        let back: MediaItem = serde_json::from_str(&json).unwrap();
        assert_eq!(back, entry);
    }
}
