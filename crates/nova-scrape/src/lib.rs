// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 客户端元数据补全：TVmaze / Wikidata→Wikipedia / TMDB。
//!
//! 这一层只做三件事：按**外部 id** 请求、映射成 [`ScrapeResult`]、把失败分类。
//! 它不碰数据库、不碰界面、不依赖 `nova-app`，也不读任何凭证存储——TMDB key 由调用方
//! 传入（见 [`ScrapeConfig::tmdb_api_key`]）。
//!
//! ## 边界
//!
//! - **只按 id 匹配**，不按片名搜索：不会误配，且发给第三方的只有外部 id
//!   （不含片名、服务器地址、令牌）。没有可用 id 时返回 [`ScrapeError::NoMatch`]，
//!   且**一个请求都不发**。
//! - 免 key 来源是主线：剧集走 TVmaze，电影走 Wikidata→Wikipedia；TMDB 是可选项，
//!   没有 key 就完全不参与。
//! - 每个来源一个限流器（TVmaze ≤2/s、Wikimedia 串行 ≤1/s、TMDB ≤4/s），429 读
//!   `Retry-After`：不超过上限的等一下就重试，超过上限的立刻返回 `RateLimited`
//!   交给上层退避；超时 15 秒；只对幂等 GET 最多重试 2 次。
//!
//! ## 用法
//!
//! ```no_run
//! # async fn run() -> Result<(), nova_scrape::ScrapeError> {
//! use nova_core::ProviderIds;
//! use nova_scrape::{ScrapeConfig, ScrapeTarget, Scraper};
//!
//! let scraper = Scraper::new(ScrapeConfig::default())?;
//! let target = ScrapeTarget::series(ProviderIds {
//!     imdb: Some("tt0460681".to_string()),
//!     ..ProviderIds::default()
//! });
//! if let Ok(result) = scraper.scrape(&target).await {
//!     println!("{:?}", result.overview);
//! }
//! # Ok(())
//! # }
//! ```

#![warn(missing_docs)]

mod config;
mod error;
mod html;
mod http;
mod model;
mod rate;
mod tmdb;
mod tvmaze;
mod wikimedia;

use std::collections::BTreeMap;

use nova_core::MediaKind;
use tokio::sync::OnceCell;

pub use crate::config::{BaseUrls, ScrapeConfig};
pub use crate::error::{ScrapeError, Source};
use crate::http::HttpClient;
pub use crate::model::{EpisodeInfo, ImageRef, ScrapeResult, ScrapeTarget};
use crate::tmdb::{ImageConfig, TmdbClient, TmdbKey};

pub use crate::config::{DEFAULT_RETRY_AFTER_CAP, RateLimits};
pub use crate::http::USER_AGENT;
pub use crate::model::{Credit, ScrapeSource};
pub use crate::rate::RateLimiter;
pub use nova_core::Language as Lang;

/// 补全客户端。
pub struct Scraper {
    http: HttpClient,
    bases: BaseUrls,
    tmdb_key: Option<TmdbKey>,
    fetch_series_backdrop: bool,
    images: OnceCell<ImageConfig>,
}

impl Scraper {
    /// 按配置构造。
    ///
    /// 失败只有两种：HTTP 客户端建不起来（证书库 / TLS 后端），或者
    /// TMDB key 的格式既不像 v4 读取令牌也不像 32 位 v3 `api_key`（那就在
    /// [`ScrapeError::KeyInvalid`] 里返回，**一个请求都不发**）。
    pub fn new(config: ScrapeConfig) -> Result<Self, ScrapeError> {
        let tmdb_key = match config.tmdb_api_key.as_deref() {
            Some(raw) => Some(TmdbKey::parse(raw)?),
            None => None,
        };
        let http = HttpClient::new(config.rate_limits, config.retry_after_cap)?;
        Ok(Self {
            http,
            bases: config.bases,
            tmdb_key,
            fetch_series_backdrop: config.fetch_series_backdrop,
            images: OnceCell::new(),
        })
    }

    /// 按目标刮一次。
    ///
    /// 分发规则：
    ///
    /// - 电影：有 key 且给了 TMDB id 或 IMDb id 时先问 TMDB（有 TMDB id 就直接查
    ///   `/movie/{id}`，只有 IMDb id 时用 `/find` 兜底）；TMDB 报 `NotFound` 就回退
    ///   Wikidata→Wikipedia。没有 key 直接走维基。
    /// - 剧集：先问 TVmaze（免 key，且只有它有单集剧照），找不到再走 TMDB（可用时），
    ///   最后 Wikidata→Wikipedia；
    /// - 季 / 集：只能靠所在剧集的 TVmaze id（`tvmaze_show_id`），不走 TMDB / 维基；
    /// - 没有可用外部 id：返回 [`ScrapeError::NoMatch`]，不发任何请求。
    pub async fn scrape(&self, target: &ScrapeTarget) -> Result<ScrapeResult, ScrapeError> {
        if !target.has_external_id() {
            return Err(ScrapeError::NoMatch);
        }
        match target.kind {
            MediaKind::Movie => self.scrape_movie(target).await,
            MediaKind::Series => self.scrape_series(target).await,
            MediaKind::Season | MediaKind::Episode => self.scrape_episode_scope(target).await,
        }
    }

    /// 只取整部剧的单集信息（按 `(季号, 集号)` 索引）。
    pub async fn episodes(
        &self,
        target: &ScrapeTarget,
    ) -> Result<BTreeMap<(u32, u32), EpisodeInfo>, ScrapeError> {
        if !target.has_external_id() {
            return Err(ScrapeError::NoMatch);
        }
        // 直接给了 show id 就不必先取 show（省一次请求）。
        let id = match target.tvmaze_show_id {
            Some(id) => id,
            None => match self.tvmaze_show(target).await? {
                Some(show) => show_id(show.id)?,
                None => {
                    return Err(ScrapeError::NotFound {
                        origin: Source::Tvmaze,
                    });
                }
            },
        };
        tvmaze::episodes(&self.http, &self.bases.tvmaze, id).await
    }

    /// 取剧集的背景图（`/shows/{id}/images` 里 `type=background` 的那张）。
    ///
    /// 单独提供而不并进 [`Scraper::scrape`]，是因为背景图不是补全必需项，多一次请求
    /// 该由调用方决定（也可以打开 [`ScrapeConfig::fetch_series_backdrop`]）。
    pub async fn series_backdrop(&self, show_id: u32) -> Result<Option<ImageRef>, ScrapeError> {
        tvmaze::backdrop(&self.http, &self.bases.tvmaze, show_id).await
    }

    async fn scrape_movie(&self, target: &ScrapeTarget) -> Result<ScrapeResult, ScrapeError> {
        if let Some(result) = self.try_tmdb(target).await? {
            return Ok(result);
        }
        self.wikimedia_or_not_found(target).await
    }

    async fn scrape_series(&self, target: &ScrapeTarget) -> Result<ScrapeResult, ScrapeError> {
        if let Some(show) = self.tvmaze_show(target).await? {
            let id = show_id(show.id)?;
            let episodes = tvmaze::episodes(&self.http, &self.bases.tvmaze, id).await?;
            let backdrop = if self.fetch_series_backdrop {
                tvmaze::backdrop(&self.http, &self.bases.tvmaze, id).await?
            } else {
                None
            };
            return Ok(tvmaze::build_result(&show, episodes, backdrop));
        }

        if let Some(result) = self.try_tmdb(target).await? {
            return Ok(result);
        }
        self.wikimedia_or_not_found(target).await
    }

    /// 季 / 集：只能通过所在剧集的 TVmaze id 补全。
    async fn scrape_episode_scope(
        &self,
        target: &ScrapeTarget,
    ) -> Result<ScrapeResult, ScrapeError> {
        let Some(show) = self.tvmaze_show(target).await? else {
            return Err(ScrapeError::NotFound {
                origin: Source::Tvmaze,
            });
        };
        let id = show_id(show.id)?;
        let episodes = tvmaze::episodes(&self.http, &self.bases.tvmaze, id).await?;
        let backdrop = if self.fetch_series_backdrop {
            tvmaze::backdrop(&self.http, &self.bases.tvmaze, id).await?
        } else {
            None
        };
        Ok(tvmaze::build_result(&show, episodes, backdrop))
    }

    /// TVmaze：给了 show id 就直接取，否则按 imdb / tvdb 查。
    async fn tvmaze_show(
        &self,
        target: &ScrapeTarget,
    ) -> Result<Option<tvmaze::ShowData>, ScrapeError> {
        match target.tvmaze_show_id {
            Some(id) => tvmaze::show_by_id(&self.http, &self.bases.tvmaze, id).await,
            None => tvmaze::lookup(&self.http, &self.bases.tvmaze, target).await,
        }
    }

    /// TMDB：没有 key 或没有可用 id 时返回 `Ok(None)`；`NotFound` 也返回 `Ok(None)`，
    /// 让调用方继续回退到免 key 来源。
    async fn try_tmdb(&self, target: &ScrapeTarget) -> Result<Option<ScrapeResult>, ScrapeError> {
        let (Some(key), true) = (
            self.tmdb_key.as_ref(),
            target.tmdb().is_some() || target.imdb().is_some(),
        ) else {
            return Ok(None);
        };

        let client = TmdbClient::new(
            &self.http,
            &self.bases.tmdb,
            &self.bases.tmdb_web,
            key,
            &self.images,
        );
        match client.lookup(target).await {
            Ok(result) => Ok(Some(result)),
            Err(ScrapeError::NotFound { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn wikimedia_or_not_found(
        &self,
        target: &ScrapeTarget,
    ) -> Result<ScrapeResult, ScrapeError> {
        match wikimedia::lookup(&self.http, &self.bases, target).await? {
            Some(result) => Ok(result),
            None => Err(ScrapeError::NotFound {
                origin: Source::Wikipedia,
            }),
        }
    }
}

fn show_id(id: i64) -> Result<u32, ScrapeError> {
    u32::try_from(id).map_err(|_| ScrapeError::decode(Source::Tvmaze, "show id 超出范围"))
}
