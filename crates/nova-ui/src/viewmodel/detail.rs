// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 详情页视图模型与多版本播放源。

use crate::viewmodel::image::{ImageKey, ImageKind};
use crate::viewmodel::settings::CreditLink;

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
    /// 刮削内容的署名行（每条一行，已包含 TMDB 的 notice 行）。
    ///
    /// 由 `nova-app` 按 `scrape::Overlay::credits` 填：只给**实际展示**的刮削字段
    /// 署名（服务端有简介 / 海报时那几行不出现）。界面逐行渲染成小字次要文字；
    /// `url` 非空的行可点击（目标 id `detail.credit.N`，点击会拉起浏览器）。
    pub credit_lines: Vec<CreditLink>,
    /// 「解除匹配」是否存在：有刮削内容且没有解除过（`has_scrape_data && !dismissed`）。
    pub show_unmatch: bool,
    /// 「重新自动匹配 / 恢复匹配」是否存在：有刮削内容或已解除匹配。
    pub show_rematch: bool,
    /// 匹配按钮的文案：「重新自动匹配」或「恢复匹配」。
    pub rematch_label: String,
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
            credit_lines: Vec::new(),
            show_unmatch: false,
            show_rematch: false,
            rematch_label: "重新自动匹配".to_string(),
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

    /// 详情页需要的**全部**图片键：海报 + 背景图 + 当前季每一集的缩略图。
    ///
    /// 只给「一次拿全」的场景用（快照 / “解除匹配后忘掉旧图”）；页面上的实际请求走
    /// 可见窗口（[`Self::window_image_keys`]），一季 200 集时不会一次请求 200 张剧照。
    /// **会话恢复重排预取也不用它**：那会给 200 集的季排上 `MAX_PREFETCH` 张屏幕外的
    /// 剧照，改用 `static_image_keys` + 当前可见窗口（见 `nova-app` 的
    /// `Shell::current_image_keys`）。
    pub fn image_keys(&self) -> Vec<ImageKey> {
        let mut keys = self.static_image_keys();
        keys.extend(self.episodes.iter().map(|episode| episode.thumb.clone()));
        keys
    }

    /// 详情页常驻的图片键：海报 + 背景图（不随集窗口变化）。
    pub fn static_image_keys(&self) -> Vec<ImageKey> {
        vec![self.poster_key(), self.backdrop_key()]
    }

    /// 选集面板可见窗口 `[first, first + count)` 内的剧照键。
    ///
    /// `first` / `count` 由 `.slint` 侧的可见行几何算出（与媒体库网格同一套
    /// 口径），越界区间会被夹住。
    pub fn episode_window_keys(&self, first: usize, count: usize) -> Vec<ImageKey> {
        let start = first.min(self.episodes.len());
        let end = start.saturating_add(count).min(self.episodes.len());
        self.episodes[start..end]
            .iter()
            .map(|episode| episode.thumb.clone())
            .collect()
    }

    /// 详情页当前要请求的图片键：常驻的海报 / 背景图 + 可见窗口内的剧照。
    ///
    /// 整页一次请求这个集合（`ImageScope::Detail`）：海报与背景图必须在集合里，
    /// 否则 `begin_window` 换窗口时它们会被当成“没人要”的键放掉。
    pub fn window_image_keys(&self, first: usize, count: usize) -> Vec<ImageKey> {
        let mut keys = self.static_image_keys();
        keys.extend(self.episode_window_keys(first, count));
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

    /// hero 按钮行里**已有的**按钮槽位（播放入口与版本行）。
    ///
    /// 现有模型：可播时 `0` = 「▶ 播放」、`1..` = 版本行；不可播时 `0` 是「我的列表」。
    /// 刮削纠错按钮排在它后面（见 [`DetailView::hero_slot_count`]）。
    fn base_hero_slots(&self) -> usize {
        if self.playable {
            1 + self.sources.len()
        } else {
            1
        }
    }

    /// 刮削纠错按钮的个数（`0..=2`）：`未解除 + 有内容` 时两个，解除后只有一个。
    pub fn scrape_button_count(&self) -> usize {
        usize::from(self.show_unmatch) + usize::from(self.show_rematch)
    }

    /// hero 按钮行的槽位数。
    ///
    /// **焦点槽下标只在这里算**（`.slint` 侧只比较 `data.unmatch-index` 之类的值，
    /// 不自己数按钮）：界面上的按钮少一个，Rust 与 Slint 的下标就不会各算一份。
    pub fn hero_slot_count(&self) -> usize {
        self.base_hero_slots() + self.scrape_button_count()
    }

    /// 「解除匹配」的焦点槽下标；按钮不存在时为 `None`。
    pub fn unmatch_index(&self) -> Option<usize> {
        self.show_unmatch.then(|| self.base_hero_slots())
    }

    /// 「重新自动匹配 / 恢复匹配」的焦点槽下标；按钮不存在时为 `None`。
    pub fn rematch_index(&self) -> Option<usize> {
        self.show_rematch
            .then(|| self.base_hero_slots() + usize::from(self.show_unmatch))
    }

    /// 季选择器的焦点槽下标（= hero 按钮行之后的第一个槽）。
    pub fn season_index(&self) -> usize {
        self.hero_slot_count()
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
