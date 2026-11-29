// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 结果模型：目标、来源、图片与署名。
//!
//! 字段语义：
//!
//! - 只描述"从外部站点拿到的补全内容"，不含服务端已有的数据；
//! - 图片一律是绝对地址 + 可选署名（作者 / 许可 / 描述页），界面按"有署名才展示"处理；
//! - 单集按 `(季号, 集号)` 建索引，与服务端条目的 `parent_index_number` / `index_number`
//!   直接对齐，不做名称匹配。

use std::collections::BTreeMap;

use nova_core::{Language, MediaKind, ProviderIds};

/// 一个来源的图片署名。
///
/// Wikipedia 的自由图片几乎都要求署名（CC BY / CC BY-SA），所以作者与许可缺一不可；
/// 缺任一项时调用方不应展示该图（抓取层已经丢弃，这里只是把口径落在类型上）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Credit {
    /// 作者（已从 HTML 剥成纯文本）。
    pub author: String,
    /// 许可简称（`CC BY-SA 4.0` 等）。
    pub license: String,
    /// 许可全文地址。
    pub license_url: Option<String>,
    /// 图片描述页（通常是 Wikimedia Commons 的文件页）。
    pub page_url: Option<String>,
}

/// 一张外部图片。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageRef {
    /// 绝对地址。
    pub url: String,
    /// 署名；`None` 表示该来源只要求链接回来源页（TVmaze / TMDB）。
    pub credit: Option<Credit>,
}

impl ImageRef {
    /// 无署名的图片（署名由 [`ScrapeResult::page_url`] 承担）。
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            credit: None,
        }
    }

    /// 带署名的图片。
    pub fn with_credit(url: impl Into<String>, credit: Credit) -> Self {
        Self {
            url: url.into(),
            credit: Some(credit),
        }
    }
}

/// 单集补全信息。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EpisodeInfo {
    /// 简介（纯文本）。
    pub overview: Option<String>,
    /// 剧照。
    pub still: Option<ImageRef>,
}

/// 结果来自哪个来源（用于界面署名，也是缓存的行键）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScrapeSource {
    /// TVmaze（剧集 / 单集）。
    Tvmaze,
    /// Wikidata 定位 + Wikipedia 简介与图片（电影，剧集兜底）。
    Wikipedia,
    /// TMDB（可选，调用方提供 key）。
    Tmdb,
}

impl ScrapeSource {
    /// 日志 / 缓存键用的稳定名字。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tvmaze => "tvmaze",
            Self::Wikipedia => "wikipedia",
            Self::Tmdb => "tmdb",
        }
    }
}

impl std::fmt::Display for ScrapeSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 一次刮削的结果。
///
/// 所有字段都是 `Option` / 空集合：补全层只负责"有就填"，不保证每个来源都给全。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScrapeResult {
    /// 来源。
    pub source: ScrapeSource,
    /// 来源侧的 id（TVmaze show id、Wikidata Q 号、TMDB id）。
    pub external_id: String,
    /// 简介与语言（中文优先，没有才用英文）。
    pub overview: Option<(String, Language)>,
    /// 竖版海报。
    pub poster: Option<ImageRef>,
    /// 横版背景图。
    pub backdrop: Option<ImageRef>,
    /// 来源页面（署名链接：TVmaze show 页 / 维基文章 / TMDB 条目页）。
    pub page_url: Option<String>,
    /// 单集信息，按 `(季号, 集号)` 索引。
    pub episodes: BTreeMap<(u32, u32), EpisodeInfo>,
}

impl ScrapeResult {
    /// 空结果（只填来源与外部 id）。
    pub fn new(source: ScrapeSource, external_id: impl Into<String>) -> Self {
        Self {
            source,
            external_id: external_id.into(),
            overview: None,
            poster: None,
            backdrop: None,
            page_url: None,
            episodes: BTreeMap::new(),
        }
    }
}

/// 刮削目标：条目类型 + 服务端给出的外部 id。
///
/// 匹配**只按外部 id**，不按片名搜索——服务端的片名可能是中文译名、季集名或用户自改名，
/// 按名字搜会误配；而且按 id 请求时发给第三方的只有 id，不含片名。
///
/// 季 / 集条目自身没有可与外部站点对齐的 id（`ProviderIds` 是条目的，集级 id 各家不一致），
/// 所以它们只能通过 `tvmaze_show_id`（所在剧集的 TVmaze id）补全；没有时返回
/// [`ScrapeError::NoMatch`](crate::ScrapeError::NoMatch)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScrapeTarget {
    /// 条目类型。
    pub kind: MediaKind,
    /// 服务端给出的外部 id。
    pub provider_ids: ProviderIds,
    /// 所在剧集的 TVmaze show id（剧集 / 季 / 集都可以直接给）。
    pub tvmaze_show_id: Option<u32>,
}

impl ScrapeTarget {
    /// 用条目类型与外部 id 构造。
    pub fn new(kind: MediaKind, provider_ids: ProviderIds) -> Self {
        Self {
            kind,
            provider_ids,
            tvmaze_show_id: None,
        }
    }

    /// 电影。
    pub fn movie(provider_ids: ProviderIds) -> Self {
        Self::new(MediaKind::Movie, provider_ids)
    }

    /// 剧集。
    pub fn series(provider_ids: ProviderIds) -> Self {
        Self::new(MediaKind::Series, provider_ids)
    }

    /// 直接按 TVmaze show id 指定剧集。
    pub fn show(tvmaze_show_id: u32) -> Self {
        Self {
            kind: MediaKind::Series,
            provider_ids: ProviderIds::default(),
            tvmaze_show_id: Some(tvmaze_show_id),
        }
    }

    /// 附带 TVmaze show id（季 / 集补全时需要）。
    pub fn with_tvmaze_show_id(mut self, show_id: u32) -> Self {
        self.tvmaze_show_id = Some(show_id);
        self
    }

    /// 是否有可用于匹配的 id（为 `false` 时不应发出任何请求）。
    pub fn has_external_id(&self) -> bool {
        match self.kind {
            MediaKind::Movie => self.imdb().is_some() || self.tmdb().is_some(),
            MediaKind::Series => {
                self.tvmaze_show_id.is_some()
                    || self.imdb().is_some()
                    || self.tvdb().is_some()
                    || self.tmdb().is_some()
            }
            MediaKind::Season | MediaKind::Episode => self.tvmaze_show_id.is_some(),
        }
    }

    /// 可信的 IMDb id（`tt` + 7–10 位数字：其余形状拼进 URL 没有意义）。
    pub fn imdb(&self) -> Option<&str> {
        let value = self.provider_ids.imdb.as_deref()?;
        let digits = value.strip_prefix("tt")?;
        ((7..=10).contains(&digits.len()) && digits.bytes().all(|byte| byte.is_ascii_digit()))
            .then_some(value)
    }

    /// 可信的 TVDB id（只接受 1–10 位纯数字）。
    pub fn tvdb(&self) -> Option<&str> {
        numeric(self.provider_ids.tvdb.as_deref()?)
    }

    /// 可信的 TMDB id（只接受 1–10 位纯数字：URL 里出现别的东西没有意义）。
    pub fn tmdb(&self) -> Option<&str> {
        numeric(self.provider_ids.tmdb.as_deref()?)
    }
}

fn numeric(value: &str) -> Option<&str> {
    ((1..=10).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(imdb: Option<&str>, tvdb: Option<&str>, tmdb: Option<&str>) -> ProviderIds {
        ProviderIds {
            imdb: imdb.map(str::to_string),
            tvdb: tvdb.map(str::to_string),
            tmdb: tmdb.map(str::to_string),
        }
    }

    #[test]
    fn unusable_ids_do_not_count_as_external_ids() {
        let movie = ScrapeTarget::movie(ids(Some("not-an-imdb"), None, Some("42x")));
        assert!(!movie.has_external_id());
        assert!(movie.imdb().is_none());
        assert!(movie.tmdb().is_none());

        let movie = ScrapeTarget::movie(ids(Some("tt0460681"), None, None));
        assert!(movie.has_external_id());
        assert_eq!(movie.imdb(), Some("tt0460681"));
    }

    #[test]
    fn id_lengths_are_bounded() {
        // IMDb：tt + 7–10 位数字。
        for (value, ok) in [
            ("tt0000001", true),
            ("tt0460681", true),
            ("tt1234567890", true),
            ("tt123456", false),
            ("tt12345678901", false),
        ] {
            let target = ScrapeTarget::movie(ids(Some(value), None, None));
            assert_eq!(target.imdb().is_some(), ok, "{value}");
        }

        // 纯数字 id 不超过 10 位。
        for (value, ok) in [
            ("1", true),
            ("1234567890", true),
            ("12345678901", false),
            ("", false),
            ("12a", false),
        ] {
            let target = ScrapeTarget::movie(ids(None, Some(value), Some(value)));
            assert_eq!(target.tvdb().is_some(), ok, "tvdb {value:?}");
            assert_eq!(target.tmdb().is_some(), ok, "tmdb {value:?}");
        }
    }

    #[test]
    fn episodes_need_a_show_id() {
        let episode = ScrapeTarget::new(MediaKind::Episode, ids(None, None, Some("123")));
        assert!(!episode.has_external_id());

        let episode = episode.with_tvmaze_show_id(18);
        assert!(episode.has_external_id());
    }
}
