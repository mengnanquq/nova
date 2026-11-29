// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 构造配置：来源地址、可选 TMDB key、限流参数。
//!
//! base URL 可注入是**测试要求**（wiremock 指向本机），不是给用户的开关：
//! 生产路径永远用 [`BaseUrls::default`]。

use std::time::Duration;

/// 各来源的 base URL。
///
/// Wikipedia 分语言站（`zh.wikipedia.org` / `en.wikipedia.org`），Wikidata 是单独站点；
/// 三者共用 `action=query` 形状但路径不同，所以分开配。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BaseUrls {
    /// TVmaze API（默认 `https://api.tvmaze.com`）。
    pub tvmaze: String,
    /// Wikidata（默认 `https://www.wikidata.org`）。
    pub wikidata: String,
    /// 中文维基（默认 `https://zh.wikipedia.org`）。
    pub wikipedia_zh: String,
    /// 英文维基（默认 `https://en.wikipedia.org`）。
    pub wikipedia_en: String,
    /// TMDB API（默认 `https://api.themoviedb.org/3`）。
    pub tmdb: String,
    /// TMDB 条目页（署名用，默认 `https://www.themoviedb.org`）。
    pub tmdb_web: String,
}

impl Default for BaseUrls {
    fn default() -> Self {
        Self {
            tvmaze: "https://api.tvmaze.com".to_string(),
            wikidata: "https://www.wikidata.org".to_string(),
            wikipedia_zh: "https://zh.wikipedia.org".to_string(),
            wikipedia_en: "https://en.wikipedia.org".to_string(),
            tmdb: "https://api.themoviedb.org/3".to_string(),
            tmdb_web: "https://www.themoviedb.org".to_string(),
        }
    }
}

impl BaseUrls {
    /// 把所有来源指到同一个根地址下的不同前缀（wiremock 测试用）。
    ///
    /// 前缀刻意各不相同：Wikipedia 与 Wikidata 的查询路径都是 `/w/api.php`，
    /// 不加前缀就分不清 mock 的是谁。
    pub fn all(base: &str) -> Self {
        let base = base.trim_end_matches('/');
        Self {
            tvmaze: format!("{base}/tvmaze"),
            wikidata: format!("{base}/wikidata"),
            wikipedia_zh: format!("{base}/zh"),
            wikipedia_en: format!("{base}/en"),
            tmdb: format!("{base}/tmdb"),
            tmdb_web: format!("{base}/web"),
        }
    }
}

/// 每个来源的限流（次/秒）。
///
/// 默认值按各站点的公开要求取：TVmaze ≤ 2/s，Wikimedia 串行 ≤ 1/s，TMDB ≤ 4/s。
/// 测试可以调高——否则一条用例就要等好几秒。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateLimits {
    /// TVmaze 每秒最多几次。
    pub tvmaze_per_second: u32,
    /// Wikimedia（Wikidata + Wikipedia）每秒最多几次。
    pub wikimedia_per_second: u32,
    /// TMDB 每秒最多几次。
    pub tmdb_per_second: u32,
}

impl Default for RateLimits {
    fn default() -> Self {
        Self {
            tvmaze_per_second: 2,
            wikimedia_per_second: 1,
            tmdb_per_second: 4,
        }
    }
}

impl RateLimits {
    /// 自定义三档限流。
    pub fn new(tvmaze_per_second: u32, wikimedia_per_second: u32, tmdb_per_second: u32) -> Self {
        Self {
            tvmaze_per_second,
            wikimedia_per_second,
            tmdb_per_second,
        }
    }
}

/// 构造 [`Scraper`](crate::Scraper) 的配置。
///
/// TMDB key 由调用方（应用层）从密钥环取出后传入，本 crate 不读任何凭证存储，
/// 也不把它写进日志或错误。`Debug` 实现会把它抹掉。
pub struct ScrapeConfig {
    /// 来源地址（生产用默认值，测试注入 wiremock）。
    pub bases: BaseUrls,
    /// TMDB API key；`None` 表示不参与刮削（免 key 来源照常工作）。
    ///
    /// 两种都支持，按格式自动选通道：
    ///
    /// - v4 读取令牌（`eyJ` 开头的 JWT）→ `Authorization: Bearer`；
    /// - v3 `api_key`（32 位十六进制）→ 查询串的 `api_key`。
    ///
    /// 两种都不像时 [`Scraper::new`](crate::Scraper::new) 返回
    /// [`ScrapeError::KeyInvalid`](crate::ScrapeError::KeyInvalid)，不会发出任何请求。
    pub tmdb_api_key: Option<String>,
    /// 剧集结果是否顺带请求 `/shows/{id}/images` 取背景图。
    ///
    /// 默认 `false`：背景图不是补全的必需项，多一次请求不如让调用方按需调用
    /// [`Scraper::series_backdrop`](crate::Scraper::series_backdrop)。
    pub fetch_series_backdrop: bool,
    /// 限流参数。
    pub rate_limits: RateLimits,
    /// `Retry-After` 的库内等待上限：超过它就不在库里等，直接返回
    /// [`ScrapeError::RateLimited`](crate::ScrapeError::RateLimited)，交给调用方退避。
    pub retry_after_cap: Duration,
}

impl Default for ScrapeConfig {
    fn default() -> Self {
        Self {
            bases: BaseUrls::default(),
            tmdb_api_key: None,
            fetch_series_backdrop: false,
            rate_limits: RateLimits::default(),
            retry_after_cap: DEFAULT_RETRY_AFTER_CAP,
        }
    }
}

impl ScrapeConfig {
    /// 默认地址、默认限流、无 key。
    pub fn new() -> Self {
        Self::default()
    }

    /// 带 TMDB key（其他都用默认）。
    ///
    /// key 的两种格式（v4 读取令牌 / 32 位 v3 `api_key`）都接受，通道由
    /// [`Scraper::new`](crate::Scraper::new) 按格式选；格式不对时报 `KeyInvalid`。
    pub fn with_tmdb_key(key: impl Into<String>) -> Self {
        Self {
            tmdb_api_key: Some(key.into()),
            ..Self::default()
        }
    }

    /// 覆盖来源地址。
    pub fn with_bases(mut self, bases: BaseUrls) -> Self {
        self.bases = bases;
        self
    }
}

impl std::fmt::Debug for ScrapeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScrapeConfig")
            .field("bases", &self.bases)
            .field(
                "tmdb_api_key",
                &self.tmdb_api_key.as_ref().map(|_| "<已设置>"),
            )
            .field("fetch_series_backdrop", &self.fetch_series_backdrop)
            .field("rate_limits", &self.rate_limits)
            .field("retry_after_cap", &self.retry_after_cap)
            .finish()
    }
}

/// `Retry-After` 的库内等待上限：2 秒。
///
/// 界面上等不起一分钟；超过上限的等待**不**在库里做——库里等两秒既不够服务端要的
/// 时间，又白占一次重试，所以直接返回 `RateLimited{retry_after}` 让上层按自己的节奏
/// 退避（服务端给的原始值一点不少地带出去）。
pub const DEFAULT_RETRY_AFTER_CAP: Duration = Duration::from_secs(2);
