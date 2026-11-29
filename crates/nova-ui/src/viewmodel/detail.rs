// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 详情页视图模型与多版本播放源。

use crate::viewmodel::image::{ImageKey, ImageKind};

/// 一个可播放版本（同一部片子的不同分辨率/编码/音轨）。
#[derive(Clone, Debug, PartialEq)]
pub struct SourceOption {
    /// 版本标识（回调时回传）。
    pub source_id: String,
    /// 主标题，例如 `"4K HDR · 简体中文"`。
    pub title: String,
    /// 细节，例如 `"HEVC · 22.4 Mbps"`。
    pub subtitle: Option<String>,
    /// 是否当前选中。
    pub selected: bool,
}

impl SourceOption {
    /// 构造一个未选中的版本。
    pub fn new(source_id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            source_id: source_id.into(),
            title: title.into(),
            subtitle: None,
            selected: false,
        }
    }

    /// 设置细节。
    pub fn with_subtitle(mut self, subtitle: impl Into<String>) -> Self {
        self.subtitle = Some(subtitle.into());
        self
    }

    /// 设置选中态。
    pub fn with_selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }
}

/// 把季号变成选集面板里的季标签：`≥1` → 「第 N 季」，`0` → 「特别篇」。
///
/// 服务端没给季号（老库 / 部分 Jellyfin 版本）时退回它自己的标题，不编号——
/// 猜一个季号会把它排到错误的位置（排序在 `nova-app` 侧按季号做）。`nova-app` 的
/// `apply_series_to_detail` 与界面共用这一份实现，不各写一份。
pub fn season_label(index_number: Option<u32>, title: &str) -> String {
    match index_number {
        Some(0) => "特别篇".to_string(),
        Some(number) => format!("第 {number} 季"),
        None if title.trim().is_empty() => "其他".to_string(),
        None => title.to_string(),
    }
}

/// 选集面板里的一季。
#[derive(Clone, Debug, PartialEq)]
pub struct SeasonRow {
    /// 季的条目 id（切季回调时回传）。
    pub id: String,
    /// 显示文案：「第 N 季」/「特别篇」（季号为 0）。
    pub label: String,
    /// 集数（服务端 `ChildCount` 或缓存里的实际集数）。
    pub episode_count: usize,
}

/// 选集面板里的一集。
#[derive(Clone, Debug, PartialEq)]
pub struct EpisodeRow {
    /// 集的条目 id（起播 / 归属校验都用它）。
    pub item_id: String,
    /// 集号文案（服务端集号；缺失时是列表里的序号）。
    pub number_label: String,
    /// 标题。
    pub title: String,
    /// 时长文案（`"45 分钟"` / `"1 小时 2 分"`），没有时长时为 `None`。
    pub duration_label: Option<String>,
    /// 简介。
    pub overview: Option<String>,
    /// 进度 0.0..=1.0；`None` 表示没有进度（界面据此决定是否画进度条）。
    /// 数值一律取自 `MediaItem::progress_fraction()`，这里不重算。
    pub progress: Option<f32>,
    /// 16:9 缩略图（集自身的 Primary 图）。
    pub thumb: ImageKey,
}

/// 详情页。
#[derive(Clone, Debug, PartialEq)]
pub struct DetailView {
    /// 条目标识。
    pub item_id: String,
    /// 标题。
    pub title: String,
    /// 原始语言标题。
    pub original_title: Option<String>,
    /// 元信息行：`"2021 · 2 小时 18 分 · 动作 / 科幻"`。
    pub meta_line: String,
    /// 简介。
    pub overview: Option<String>,
    /// 播放按钮文案：电影 / 单集是 `"播放"` / `"从 12:34 继续"`；剧集是
    /// `"播放 第1季第2集"` / `"继续 第1季第2集"`（**整部剧**的下一集，规则见
    /// `views::hero_play`：服务端 NextUp 优先，跨季也对）。
    pub play_label: String,
    /// 是否有播放入口。电影 / 单集恒为 `true`（片源挂在单集上并不影响电影：离线时
    /// 也可能暂时没有片源，但联网后能播）；剧集只有算出**整部剧的下一集**时才是
    /// `true`——入口起播的是下一集（`play_target`），不是剧集本体（R9-A2：点剧集
    /// 本体会落到「这个条目没有可播放的版本」错误卡）。
    ///
    /// 由生产方（nova-app 的 `detail_from_item` / `apply_series_to_detail`）填；
    /// false 时界面上没有播放按钮，键盘 Enter 也不会复活它（见 `activate_detail`：
    /// 剧集页的 Enter 按焦点分派到「我的列表」/ 季选择器 / 某一集）。
    pub playable: bool,
    /// 播放按钮的起播条目：电影 / 单集是自身 id；剧集是下一集的 id。
    /// `None` 表示没有可用的起播条目（剧集没有集 / 加载失败）。
    pub play_target: Option<String>,
    /// 是否已在「我的列表」（本地持久化，不同步服务端）。
    pub in_my_list: bool,
    /// 可播放版本。
    pub sources: Vec<SourceOption>,
    /// 类型标签（详情页单独展示为胶囊）。
    pub genres: Vec<String>,
    /// 角标。
    pub badge: Option<String>,
    /// 选集面板的季列表（特别篇排在最后）。
    pub seasons: Vec<SeasonRow>,
    /// 当前选中季在 [`DetailView::seasons`] 里的下标（没有季时为 0）。
    pub selected_season: usize,
    /// 选中季的集。`episodes` 为空时界面不实例化选集面板。
    pub episodes: Vec<EpisodeRow>,
    /// 海报取自哪里（服务端 / 刮削）。
    pub poster_kind: ImageKind,
    /// 背景图取自哪里（服务端 / 刮削）。
    pub backdrop_kind: ImageKind,
}

impl Default for DetailView {
    fn default() -> Self {
        Self {
            item_id: String::new(),
            title: String::new(),
            original_title: None,
            meta_line: String::new(),
            overview: None,
            play_label: "播放".to_string(),
            // 默认按「能播」处理：这个结构大多由测试 / 演示直接构造，缺省值
            // 保持旧行为；nova-app 的装配函数会按条目类型覆写。
            playable: true,
            play_target: None,
            in_my_list: false,
            sources: Vec::new(),
            genres: Vec::new(),
            badge: None,
            seasons: Vec::new(),
            selected_season: 0,
            episodes: Vec::new(),
            poster_kind: ImageKind::Poster,
            backdrop_kind: ImageKind::Backdrop,
        }
    }
}

impl DetailView {
    /// 构造只有 id 与标题的详情页。
    pub fn new(item_id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            item_id: item_id.into(),
            title: title.into(),
            ..Self::default()
        }
    }

    /// 详情页需要的图片键。
    pub fn image_keys(&self) -> Vec<ImageKey> {
        let mut keys = vec![self.poster_key(), self.backdrop_key()];
        keys.extend(self.episodes.iter().map(|episode| episode.thumb.clone()));
        keys
    }

    /// 海报键。
    pub fn poster_key(&self) -> ImageKey {
        ImageKey::new(self.item_id.clone(), self.poster_kind)
    }

    /// 背景图键。
    pub fn backdrop_key(&self) -> ImageKey {
        ImageKey::new(self.item_id.clone(), self.backdrop_kind)
    }

    /// 按索引取版本。
    pub fn source_at(&self, index: usize) -> Option<&SourceOption> {
        self.sources.get(index)
    }

    /// 按索引取集。
    pub fn episode_at(&self, index: usize) -> Option<&EpisodeRow> {
        self.episodes.get(index)
    }
}
