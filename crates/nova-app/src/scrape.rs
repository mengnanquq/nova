// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 客户端刮削的合并层、触发与清理（S3a）。
//!
//! 这一层把 `nova-scrape`（按外部 id 抓取）与 `nova-storage`（`scrape_cache`）
//! 接起来，并回答三个问题：
//!
//! 1. **该不该拉**：[`plan`] 只看本地状态（开关、解除匹配、外部 id、服务端已有
//!    字段、退避时间），不发任何请求；返回 `None` 时调用方一个请求都不该发。
//! 2. **怎么显示**：[`Overlay`] 把缓存行合并进条目——**服务端数据优先，刮削只补
//!    空缺**；关闭功能时是空 overlay（连已缓存的内容也不显示，见方案 §12.1）。
//! 3. **怎么清**：[`purge`] 按来源（或时间）删行，并连同对应的图片文件一起删
//!    （TMDB 条款：缓存不超过 180 天、删 key 时清空）。
//!
//! # 唯一的网络入口
//!
//! 只有 [`scrape_target`] 会构造 [`Scraper`]，而且它第一件事就是检查开关：
//! 关闭时返回 [`ScrapeError::NoMatch`]，**一个请求都不发**（单测用 wiremock 的
//! `received_requests` 断言）。其余函数要么只读本地库，要么只写本地库。
//!
//! # 只补空缺
//!
//! [`Overlay::apply`] 只填服务端为空的简介，不动标题 / 排序 / `updated_at`；
//! 海报与背景图同理：服务端有图就用服务端的键，刮削图只在服务端没有时出现在
//! `CardView` / `DetailView` 的 `poster_kind` / `backdrop_kind` 里。
//!
//! # 来源优先级
//!
//! 表写在 [`priority`] 里（常量 + 单测），不散落在 `if` 里：
//!
//! | 字段 | 电影 | 剧集 |
//! |---|---|---|
//! | 简介 / 海报 / 背景图 | TMDB（有 key）→ Wikipedia | TVmaze → TMDB（有 key）→ Wikipedia |
//! | 集剧照 | — | TVmaze → TMDB |
//!
//! 简介**中文优先跨来源**：先按优先级找第一个中文简介，没有中文再按优先级取
//! 第一个任意语言的。没有 TMDB key 时 TMDB 行完全不参与（连已缓存的也不用）。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use nova_core::{ItemId, MediaItem, MediaKind, ServerId};
use nova_images::ImageCache;
use nova_scrape::{
    BaseUrls, Credit, EpisodeInfo, RateLimits, ScrapeConfig, ScrapeError, ScrapeReport,
    ScrapeResult, ScrapeSource as ScrapeOrigin, ScrapeTarget, Scraper, Source as ScrapeSite,
};
use nova_storage::{Database, ScrapeFailure, ScrapeRow, ScrapeSource, ScrapeStatus};
use serde::{Deserialize, Serialize};

use crate::error::AppError;
use crate::images::{BACKDROP_WIDTH, ImageSpec, POSTER_WIDTH, THUMB_WIDTH, scrape_cache_key};

/// 一轮「后台慢补」最多处理多少条可见条目。
///
/// 慢补只针对**可见**条目（不做整库扫描）：一次拉 4 条，第三方限流与界面重建
/// 的代价都可控。要「一次性补全」应该是用户显式触发的任务（S5+）。
pub const MAX_SLOWFILL_PER_PASS: usize = 4;

/// 慢补同时进行的请求数上限。
pub const SLOWFILL_CONCURRENCY: usize = 2;

/// TMDB 条款允许的最长缓存时间：6 个月（180 天）。
pub const MAX_CACHE_AGE_SECONDS: i64 = 180 * 24 * 60 * 60;

/// 刮削的运行配置。
///
/// `bases` 可注入是为了测试（wiremock 指向本机），生产路径永远是
/// [`BaseUrls::default`]。`tmdb_key` 来自密钥环（`Local::tmdb_key()`，启动读一次、
/// 之后读内存缓存）；`None` 时 TMDB 完全不参与。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScrapeSettings {
    /// 是否启用（`prefs.scrape_enabled`，debug 构建下还可能来自调试开关）。
    pub enabled: bool,
    /// TMDB key；`None` 时 TMDB 完全不参与（一个请求都不发，缓存行也不用）。
    pub tmdb_key: Option<String>,
    /// 各来源地址。
    pub bases: BaseUrls,
    /// 各来源限流。
    pub rate_limits: RateLimits,
}

impl ScrapeSettings {
    /// 关闭状态（默认值）：任何入口都不该发请求。
    pub fn disabled() -> Self {
        Self::default()
    }

    /// 打开开关（其它保持默认）。
    pub fn with_enabled(mut self) -> Self {
        self.enabled = true;
        self
    }

    /// 覆盖来源地址（测试用）。
    pub fn with_bases(mut self, bases: BaseUrls) -> Self {
        self.bases = bases;
        self
    }

    /// 是否有 TMDB key（决定 TMDB 行参不参与显示与请求）。
    pub fn has_tmdb_key(&self) -> bool {
        self.tmdb_key.as_deref().is_some_and(|key| !key.is_empty())
    }
}

/// 一条来源的优先级表（简介 / 海报 / 背景图共用）。
///
/// 电影没有 TVmaze 数据（它只覆盖剧集），剧集没有 TMDB 时 TMDB 自然缺席——
/// 表里都列上，取第一个**有数据**的来源即可。
fn priority(kind: MediaKind) -> &'static [ScrapeSource] {
    match kind {
        MediaKind::Movie => &[ScrapeSource::Tmdb, ScrapeSource::Wikipedia],
        MediaKind::Series | MediaKind::Season | MediaKind::Episode => &[
            ScrapeSource::TvMaze,
            ScrapeSource::Tmdb,
            ScrapeSource::Wikipedia,
        ],
    }
}

/// 集剧照的来源优先级（只有剧集行里有单集映射）。
const STILL_PRIORITY: [ScrapeSource; 2] = [ScrapeSource::TvMaze, ScrapeSource::Tmdb];

#[cfg(test)]
thread_local! {
    /// 测试用：`episodes_from_json` 的调用次数（每个测试线程独立，互不干扰）。
    static PARSE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// 测试用：清零当前线程的 JSON 解析次数。
#[cfg(test)]
pub(crate) fn reset_parse_calls() {
    PARSE_CALLS.with(|calls| calls.set(0));
}

/// 测试用：当前线程累计的 JSON 解析次数。
#[cfg(test)]
pub(crate) fn parse_calls() -> usize {
    PARSE_CALLS.with(std::cell::Cell::get)
}

#[cfg(test)]
static SERIALIZE_EVENTS: std::sync::Mutex<Vec<(String, std::thread::ThreadId)>> =
    std::sync::Mutex::new(Vec::new());

/// 测试用：某个标记的 `episodes` JSON 序列化发生在哪些线程。
#[cfg(test)]
pub(crate) fn serialize_threads_for(marker: &str) -> Vec<std::thread::ThreadId> {
    SERIALIZE_EVENTS
        .lock()
        .map(|events| {
            events
                .iter()
                .filter(|(text, _)| text.starts_with(marker))
                .map(|(_, thread)| *thread)
                .collect()
        })
        .unwrap_or_default()
}

/// 合并层：某个服务器上一批条目的刮削结果。
///
/// 关闭刮削时是**空** overlay（不是“有但不用”）：用户关掉功能时期望界面回到
/// 纯服务端数据，而真机验收会往真实库里写 `scrape_cache`，下次正常启动
/// （`prefs.scrape_enabled = false`）不能看到那些内容。
#[derive(Clone, Debug, Default)]
pub struct Overlay {
    rows: HashMap<ItemId, Vec<CachedRow>>,
    dismissed: HashSet<ItemId>,
}

/// 一行刮削结果 + 它已经解析好的单集映射。
///
/// 剧集行的 `episodes` 是整份 327 集的 JSON；以前每次 `still` / `episode_overview`
/// 都重新 `serde_json` 一遍，详情页按集渲染就是 O(n²)。这里在 `load_detail` 时
/// 每个来源只解析一次，后续全部走内存索引。
#[derive(Clone, Debug)]
struct CachedRow {
    row: ScrapeRow,
    episodes: BTreeMap<(u32, u32), EpisodeJson>,
}

impl std::ops::Deref for CachedRow {
    type Target = ScrapeRow;

    fn deref(&self) -> &Self::Target {
        &self.row
    }
}

impl Overlay {
    /// 空合并层（关闭 / 没有任何刮削结果）。
    pub fn empty() -> Self {
        Self::default()
    }

    /// 读一批条目的刮削行（**不读 `episodes` 列**，列表页用）。
    pub fn load(
        db: &Database,
        server: &ServerId,
        ids: &[ItemId],
        settings: &ScrapeSettings,
    ) -> Self {
        Self::load_with(db, server, ids, settings, false)
    }

    /// 读一批条目的完整刮削行（详情页 / 集剧照用）。
    pub fn load_detail(
        db: &Database,
        server: &ServerId,
        ids: &[ItemId],
        settings: &ScrapeSettings,
    ) -> Self {
        Self::load_with(db, server, ids, settings, true)
    }

    fn load_with(
        db: &Database,
        server: &ServerId,
        ids: &[ItemId],
        settings: &ScrapeSettings,
        with_episodes: bool,
    ) -> Self {
        if !settings.enabled || ids.is_empty() {
            return Self::default();
        }
        let read = if with_episodes {
            db.scrape_rows_for(server, ids)
        } else {
            db.scrape_rows_summary_for(server, ids)
        };
        let rows = match read {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error, "读取刮削缓存失败，本次不显示刮削内容");
                return Self::default();
            }
        };
        // 「解除匹配」只有详情页的调试通道要看；列表页多查一次 `scrape_dismissed`
        // 纯属浪费（dismiss 时行已经删了，列表本来就不会显示）。
        let dismissed = if with_episodes {
            match db.dismissed_items(server, ids) {
                Ok(dismissed) => dismissed.into_iter().collect(),
                Err(error) => {
                    tracing::warn!(%error, "读取解除匹配标记失败");
                    HashSet::new()
                }
            }
        } else {
            HashSet::new()
        };
        let mut grouped: HashMap<ItemId, Vec<CachedRow>> = HashMap::new();
        for (item_id, row) in rows {
            // 没有 TMDB key 时 TMDB 行完全不参与（方案 §12.2），哪怕缓存里还有。
            if row.source == ScrapeSource::Tmdb && !settings.has_tmdb_key() {
                continue;
            }
            let episodes = if with_episodes {
                episode_map(&row)
            } else {
                BTreeMap::new()
            };
            grouped
                .entry(item_id)
                .or_default()
                .push(CachedRow { row, episodes });
        }
        Self {
            rows: grouped,
            dismissed,
        }
    }

    /// 某个条目是否有刮削行（界面上「有刮削数据」的判据）。
    pub fn has_rows(&self, item_id: &ItemId) -> bool {
        self.rows.get(item_id).is_some_and(|rows| !rows.is_empty())
    }

    /// 这个条目是否已被「解除匹配」。
    pub fn dismissed(&self, item_id: &ItemId) -> bool {
        self.dismissed.contains(item_id)
    }

    /// 某个条目某个来源的行（已过滤掉不参与显示的来源）。
    fn row(&self, item_id: &ItemId, source: ScrapeSource) -> Option<&CachedRow> {
        self.rows
            .get(item_id)?
            .iter()
            .find(|row| row.source == source)
    }

    /// 按优先级找第一个满足 `pick` 的来源。
    fn first<'a, T>(
        &'a self,
        item_id: &ItemId,
        sources: &'static [ScrapeSource],
        pick: impl Fn(&'a CachedRow) -> Option<T>,
    ) -> Option<(T, &'a CachedRow)> {
        sources
            .iter()
            .filter_map(|source| {
                let row = self.row(item_id, *source)?;
                let value = pick(row)?;
                Some((value, row))
            })
            .next()
    }

    /// 简介：**中文优先跨来源**，没有中文再按优先级取第一个。
    ///
    /// 例：剧集 TVmaze(en) + TMDB(zh) → 用 TMDB 的中文简介（方案 §12.3）。
    ///
    /// 返回值里带上**实际取用的来源**：署名必须和显示的正文出自同一次选择，
    /// 不能在署名时按优先级重新猜一遍（TVmaze 英文 + TMDB 中文时，正文来自 TMDB，
    /// 署名也必须写 TMDB，见 [`Overlay::credits`]）。
    pub fn overview(
        &self,
        item_id: &ItemId,
        kind: MediaKind,
    ) -> Option<(&str, ScrapeSource, Option<&str>)> {
        let sources = priority(kind);
        let chinese = self.first(item_id, sources, |row| {
            let text = row.overview.as_deref()?;
            let lang = row.overview_lang.as_deref();
            is_chinese(lang).then_some((text, lang))
        });
        if let Some(((text, lang), row)) = chinese {
            return Some((text, row.source, lang));
        }
        self.first(item_id, sources, |row| {
            let text = row.overview.as_deref()?;
            Some((text, row.overview_lang.as_deref()))
        })
        .map(|((text, lang), row)| (text, row.source, lang))
    }

    /// 只把服务端为空的简介填上（不动标题 / 排序 / `updated_at`）。
    pub fn apply(&self, items: &mut [MediaItem]) {
        for item in items.iter_mut() {
            if !is_blank(&item.overview) {
                continue;
            }
            if let Some((text, _source, _lang)) = self.overview(&item.id, item.kind) {
                item.overview = Some(text.to_string());
            }
        }
    }

    /// 海报地址（按优先级）。
    pub fn poster_url(&self, item_id: &ItemId, kind: MediaKind) -> Option<&str> {
        self.first(item_id, priority(kind), |row| {
            row.poster_url.as_deref().filter(|url| !url.is_empty())
        })
        .map(|(url, _)| url)
    }

    /// 背景图地址（按优先级）。
    pub fn backdrop_url(&self, item_id: &ItemId, kind: MediaKind) -> Option<&str> {
        self.first(item_id, priority(kind), |row| {
            row.backdrop_url.as_deref().filter(|url| !url.is_empty())
        })
        .map(|(url, _)| url)
    }

    /// 海报 / 背景图该用哪个图片种类：**服务端有图就用服务端的**，否则用刮削的键。
    pub fn poster_kind(&self, item: &MediaItem) -> nova_ui::ImageKind {
        if !is_blank(&item.images.poster) {
            return nova_ui::ImageKind::Poster;
        }
        match self.poster_url(&item.id, item.kind) {
            Some(_) => nova_ui::ImageKind::ScrapedPoster,
            None => nova_ui::ImageKind::Poster,
        }
    }

    /// 背景图种类（口径同 [`Overlay::poster_kind`]）。
    pub fn backdrop_kind(&self, item: &MediaItem) -> nova_ui::ImageKind {
        if !is_blank(&item.images.backdrop) {
            return nova_ui::ImageKind::Backdrop;
        }
        match self.backdrop_url(&item.id, item.kind) {
            Some(_) => nova_ui::ImageKind::ScrapedBackdrop,
            None => nova_ui::ImageKind::Backdrop,
        }
    }

    /// 集剧照地址（只从剧集行的 `episodes` 映射里取，不逐集请求）。
    ///
    /// 返回 `String` 而不是 `&str`：映射是按需从 JSON 解析出来的，借不到行里。
    pub fn still(&self, series_id: &ItemId, season: u32, episode: u32) -> Option<String> {
        for source in STILL_PRIORITY {
            let Some(row) = self.row(series_id, source) else {
                continue;
            };
            let still = row
                .episodes
                .get(&(season, episode))
                .and_then(|entry| entry.still.clone())
                .filter(|url| !url.is_empty());
            if still.is_some() {
                return still;
            }
        }
        None
    }

    /// 某一集的剧照该用哪个图片种类（服务端有 Primary 就用服务端的）。
    ///
    /// `season` 是这一集所在季的季号（由调用方从选集数据里取）：集剧照的映射
    /// 只有 `(季, 集)` 两个数，不依赖集自己的父链。
    pub fn thumb_kind(
        &self,
        series_id: &ItemId,
        season: u32,
        episode: &MediaItem,
    ) -> nova_ui::ImageKind {
        if !is_blank(&episode.images.poster) {
            return nova_ui::ImageKind::Thumb;
        }
        match episode.index_number {
            Some(number) if self.still(series_id, season, number).is_some() => {
                nova_ui::ImageKind::ScrapedThumb
            }
            _ => nova_ui::ImageKind::Thumb,
        }
    }

    /// 某一集的简介（服务端为空时用；剧集行的单集映射里取）。
    pub fn episode_overview(
        &self,
        series_id: &ItemId,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> Option<String> {
        let (season, episode) = (season?, episode?);
        for source in priority(MediaKind::Series) {
            let Some(row) = self.row(series_id, *source) else {
                continue;
            };
            if let Some(text) = row
                .episodes
                .get(&(season, episode))
                .and_then(|entry| entry.overview.clone())
            {
                if !text.trim().is_empty() {
                    return Some(text);
                }
            }
        }
        None
    }

    /// 哪些字段实际来自刮削（`overview` / `poster` / `backdrop` / `episode_stills`）。
    pub fn fields_from_scrape(&self, item: &MediaItem) -> Vec<&'static str> {
        let mut fields = Vec::new();
        if is_blank(&item.overview) && self.overview(&item.id, item.kind).is_some() {
            fields.push("overview");
        }
        if is_blank(&item.images.poster) && self.poster_url(&item.id, item.kind).is_some() {
            fields.push("poster");
        }
        if is_blank(&item.images.backdrop) && self.backdrop_url(&item.id, item.kind).is_some() {
            fields.push("backdrop");
        }
        if self.has_any_still(&item.id) {
            fields.push("episode_stills");
        }
        fields
    }

    /// 实际会展示的集剧照来自哪个来源（没有剧照时为 `None`）。
    fn still_source(&self, series_id: &ItemId) -> Option<ScrapeSource> {
        STILL_PRIORITY.iter().copied().find(|source| {
            self.row(series_id, *source).is_some_and(|row| {
                row.episodes
                    .values()
                    .any(|entry| entry.still.as_deref().is_some_and(|url| !url.is_empty()))
            })
        })
    }

    /// 这个条目的单集映射里是否有任何剧照。
    fn has_any_still(&self, series_id: &ItemId) -> bool {
        self.rows.get(series_id).is_some_and(|rows| {
            rows.iter().any(|row| {
                row.episodes
                    .values()
                    .any(|entry| entry.still.as_deref().is_some_and(|url| !url.is_empty()))
            })
        })
    }

    /// 署名行（S3b 展示；S3a 已产出到 `view.detail.scrape`）。
    ///
    /// 只对**实际展示**的刮削字段署名：服务端有简介 / 海报时那几行不出现。
    ///
    /// 每一行带上**来源页面**（`scrape_cache.page_url`）：TVmaze 的条款点明
    /// 「linking back to TVmaze」即满足署名，维基的正文署名也链回条目页，所以
    /// 有来源页的行在界面上是可点击的（目标 `detail.credit.N`）。TMDB 的 notice
    /// 行是条款原文，不带链接（`url` 为空串）。
    pub fn credits(&self, item: &MediaItem) -> Vec<nova_ui::CreditLink> {
        let mut lines = Vec::new();
        let mut uses_tmdb = false;
        if is_blank(&item.overview) {
            // 与 `apply` / 界面显示走同一次选择：正文来自哪个来源，署名就写哪个。
            if let Some((_text, source, _lang)) = self.overview(&item.id, item.kind) {
                uses_tmdb |= source == ScrapeSource::Tmdb;
                lines.push(nova_ui::CreditLink::new(
                    overview_credit(source),
                    self.page_url(&item.id, source),
                ));
            }
        }
        if is_blank(&item.images.poster) {
            if let Some((_, row)) = self.first(&item.id, priority(item.kind), |row| {
                row.poster_url.as_deref().filter(|url| !url.is_empty())
            }) {
                uses_tmdb |= row.source == ScrapeSource::Tmdb;
                lines.push(nova_ui::CreditLink::new(
                    image_credit(row),
                    row.page_url.clone().unwrap_or_default(),
                ));
            }
        }
        // 集剧照同样是「图片」，一样要署名（TVmaze 需要链接回来源页）。
        if let Some(source) = self.still_source(&item.id) {
            uses_tmdb |= source == ScrapeSource::Tmdb;
            let line = match source {
                ScrapeSource::TvMaze => "图片：TVmaze".to_string(),
                ScrapeSource::Tmdb => "图片：TMDB".to_string(),
                ScrapeSource::Wikipedia => "图片：Wikimedia Commons".to_string(),
            };
            lines.push(nova_ui::CreditLink::new(
                line,
                self.page_url(&item.id, source),
            ));
        }
        if uses_tmdb {
            lines.push(nova_ui::CreditLink::new(TMDB_NOTICE, ""));
        }
        lines.dedup();
        lines
    }

    /// 某个来源这一条目的来源页面（没有就空串 = 不可点击）。
    fn page_url(&self, item_id: &ItemId, source: ScrapeSource) -> String {
        self.row(item_id, source)
            .and_then(|row| row.page_url.clone())
            .unwrap_or_default()
    }

    /// 详情页要显示哪些刮削纠错按钮（S3b）：`(解除匹配, 匹配按钮, 匹配按钮文案)`。
    ///
    /// - 有刮削内容且未解除：`(true, true, "重新自动匹配")`；
    /// - 已解除（且开着刮削）：`(false, true, "恢复匹配")`；
    /// - 两者都不满足（关闭刮削 / 这个条目本来就没有刮削内容）：一个按钮都不出现。
    ///
    /// 「有刮削内容」= 详情页上真的能看到刮削的东西（[`Overlay::fields_from_scrape`]）。
    /// 关闭刮削时 `Overlay::load*` 返回空 overlay（连 `dismissed` 也不读），
    /// 所以开关关着一个按钮都不出现——包括「恢复匹配」。
    ///
    /// 必须在 `Overlay::apply` **之前**调用：`apply` 会把简介填进条目，
    /// 之后再算“哪些字段来自刮削”就看不出来了。
    pub fn buttons(&self, item: &MediaItem) -> (bool, bool, &'static str) {
        if self.dismissed(&item.id) {
            return (false, true, RESTORE_LABEL);
        }
        if !self.fields_from_scrape(item).is_empty() {
            return (true, true, REMATCH_LABEL);
        }
        (false, false, REMATCH_LABEL)
    }

    /// 来源摘要（调试通道 `view.detail.scrape.sources`）。
    pub fn sources(&self, item_id: &ItemId) -> Vec<(ScrapeSource, ScrapeRow)> {
        self.rows
            .get(item_id)
            .map(|rows| {
                rows.iter()
                    .map(|cached| (cached.source, cached.row.clone()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    }
}

/// TMDB 条款要求的 notice（条款原文，只把方括号换成 `application`）。
///
/// 详情页的署名行与设置页「数据来源与许可」区共用这一段；logo 与文件级说明
/// 见 `crates/nova-ui/ui/assets/tmdb-logo.NOTICE`。
pub const TMDB_NOTICE: &str = "This application uses TMDB and the TMDB APIs but is not endorsed, certified, or otherwise approved by TMDB.";

/// 详情页「重新自动匹配」按钮的文案（有刮削内容、未解除匹配）。
pub const REMATCH_LABEL: &str = "重新自动匹配";

/// 详情页「恢复匹配」按钮的文案（解除匹配之后）。
pub const RESTORE_LABEL: &str = "恢复匹配";

fn overview_credit(source: ScrapeSource) -> String {
    match source {
        ScrapeSource::TvMaze => "简介：TVmaze".to_string(),
        ScrapeSource::Wikipedia => "简介：维基百科（CC BY-SA 4.0）".to_string(),
        ScrapeSource::Tmdb => "简介：TMDB".to_string(),
    }
}

fn image_credit(row: &ScrapeRow) -> String {
    match credit_from_json(row.poster_credit.as_ref()) {
        Some(credit) if !credit.author.trim().is_empty() && !credit.license.trim().is_empty() => {
            format!("图片：{} / {}", credit.author, credit.license)
        }
        _ => match row.source {
            ScrapeSource::TvMaze => "图片：TVmaze".to_string(),
            ScrapeSource::Wikipedia => "图片：Wikimedia Commons".to_string(),
            ScrapeSource::Tmdb => "图片：TMDB".to_string(),
        },
    }
}

fn is_blank(value: &Option<String>) -> bool {
    value.as_deref().map(str::trim).is_none_or(str::is_empty)
}

/// 语言标签是否中文（`zh` / `zh-Hans` / `zh-CN` 都算）。
fn is_chinese(lang: Option<&str>) -> bool {
    lang.map(|tag| {
        tag.split(['-', '_'])
            .next()
            .is_some_and(|primary| primary.eq_ignore_ascii_case("zh"))
    })
    .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// 单集映射的 JSON 形状
// ---------------------------------------------------------------------------

/// 单集映射里的一项（存进 `scrape_cache.episodes` 的 JSON）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct EpisodeJson {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    overview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    still: Option<String>,
}

/// `Credit` 的 JSON 形状（存进 `poster_credit` / `backdrop_credit`）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CreditJson {
    author: String,
    license: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    license_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    page_url: Option<String>,
}

fn credit_to_json(credit: Option<&Credit>) -> Option<serde_json::Value> {
    let credit = credit?;
    serde_json::to_value(CreditJson {
        author: credit.author.clone(),
        license: credit.license.clone(),
        license_url: credit.license_url.clone(),
        page_url: credit.page_url.clone(),
    })
    .ok()
}

fn credit_from_json(value: Option<&serde_json::Value>) -> Option<Credit> {
    let parsed: CreditJson = serde_json::from_value(value?.clone()).ok()?;
    Some(Credit {
        author: parsed.author,
        license: parsed.license,
        license_url: parsed.license_url,
        page_url: parsed.page_url,
    })
}

/// 单集映射 → JSON：键是 `"<季>:<集>"`。
fn episodes_to_json(episodes: &BTreeMap<(u32, u32), EpisodeInfo>) -> Option<serde_json::Value> {
    #[cfg(test)]
    {
        // 测试探针：只记录带 `thread-probe` 标记的序列化发生在哪个线程
        // （用来断言 327 集 JSON 的序列化确实在 spawn_blocking 里做）。
        let marker = episodes
            .values()
            .find_map(|info| info.overview.as_deref())
            .unwrap_or("");
        if marker.starts_with("thread-probe") {
            if let Ok(mut events) = SERIALIZE_EVENTS.lock() {
                events.push((marker.to_owned(), std::thread::current().id()));
            }
        }
    }
    if episodes.is_empty() {
        return None;
    }
    let mut map = serde_json::Map::with_capacity(episodes.len());
    for ((season, episode), info) in episodes {
        let still = info
            .still
            .as_ref()
            .map(|image| image.url.clone())
            .filter(|url| !url.is_empty());
        if info.overview.is_none() && still.is_none() {
            continue;
        }
        let entry = EpisodeJson {
            overview: info.overview.clone(),
            still,
        };
        let Ok(value) = serde_json::to_value(entry) else {
            continue;
        };
        map.insert(format!("{season}:{episode}"), value);
    }
    (!map.is_empty()).then_some(serde_json::Value::Object(map))
}

/// JSON → 单集映射（键形状不对的条目直接跳过）。
fn episodes_from_json(value: Option<&serde_json::Value>) -> BTreeMap<(u32, u32), EpisodeJson> {
    #[cfg(test)]
    PARSE_CALLS.with(|calls| calls.set(calls.get() + 1));
    let mut out = BTreeMap::new();
    let Some(object) = value.and_then(serde_json::Value::as_object) else {
        return out;
    };
    for (key, value) in object {
        let Some((season, episode)) = key.split_once(':') else {
            continue;
        };
        let (Ok(season), Ok(episode)) = (season.parse::<u32>(), episode.parse::<u32>()) else {
            continue;
        };
        let Ok(entry) = serde_json::from_value::<EpisodeJson>(value.clone()) else {
            continue;
        };
        out.insert((season, episode), entry);
    }
    out
}

fn episode_map(row: &ScrapeRow) -> BTreeMap<(u32, u32), EpisodeJson> {
    episodes_from_json(row.episodes.as_ref())
}

// ---------------------------------------------------------------------------
// 结果 → 缓存行
// ---------------------------------------------------------------------------

/// `nova-scrape` 的来源 → 存储层的来源。
pub fn storage_source(source: ScrapeOrigin) -> ScrapeSource {
    match source {
        ScrapeOrigin::Tvmaze => ScrapeSource::TvMaze,
        ScrapeOrigin::Wikipedia => ScrapeSource::Wikipedia,
        ScrapeOrigin::Tmdb => ScrapeSource::Tmdb,
    }
}

/// 错误里的站点 → 存储层的来源（失败记账用）。
fn site_to_storage(site: ScrapeSite) -> ScrapeSource {
    match site {
        ScrapeSite::Tvmaze => ScrapeSource::TvMaze,
        ScrapeSite::Wikidata | ScrapeSite::Wikipedia => ScrapeSource::Wikipedia,
        ScrapeSite::Tmdb => ScrapeSource::Tmdb,
    }
}

/// 一次成功的结果 → 要写入的行（`fetched_at = now`，无退避）。
fn row_from_result(result: &ScrapeResult, now: i64) -> ScrapeRow {
    ScrapeRow {
        source: storage_source(result.source),
        external_id: Some(result.external_id.clone()),
        status: ScrapeStatus::Ok,
        overview: result
            .overview
            .as_ref()
            .map(|(text, _lang)| text.clone())
            .filter(|text| !text.trim().is_empty()),
        overview_lang: result
            .overview
            .as_ref()
            .map(|(_, lang)| lang.as_str().to_string()),
        poster_url: result
            .poster
            .as_ref()
            .map(|image| image.url.clone())
            .filter(|url| !url.is_empty()),
        poster_credit: credit_to_json(
            result
                .poster
                .as_ref()
                .and_then(|image| image.credit.as_ref()),
        ),
        backdrop_url: result
            .backdrop
            .as_ref()
            .map(|image| image.url.clone())
            .filter(|url| !url.is_empty()),
        backdrop_credit: credit_to_json(
            result
                .backdrop
                .as_ref()
                .and_then(|image| image.credit.as_ref()),
        ),
        page_url: result.page_url.clone(),
        episodes: episodes_to_json(&result.episodes),
        fetched_at: now,
        fail_count: 0,
        next_retry_at: None,
    }
}

// ---------------------------------------------------------------------------
// 触发
// ---------------------------------------------------------------------------

/// 一次刮削的计划：拉谁、写到哪个条目、失败记到哪个来源。
#[derive(Clone, Debug, PartialEq)]
pub struct ScrapePlan {
    /// 写哪一条目的行（集 / 季都归到所在剧集）。
    pub item_id: ItemId,
    /// 抓取目标。
    pub target: ScrapeTarget,
    /// 主来源（第一条会尝试的来源，失败记账与日志用）。
    pub primary: ScrapeSource,
}

/// 现在该不该为这条刮一次；`None` 时**一个请求都不该发**。
///
/// 判据（全部只看本地状态）：
/// 1. 功能关闭 → `None`；条目已解除匹配 → `None`；
/// 2. 没有可用外部 id → `None`（`nova-scrape` 也保证不发请求）；
/// 3. **所有关心的字段服务端都有** → `None`（`needs_stills` 为真时还要看集剧照）；
/// 4. 已经有一条成功行 → `None`（S3 没有刷新周期；重新拉由「重新自动匹配」触发）；
/// 5. 所有候选来源都在退避中（`next_retry_at` 还没到）→ `None`。
///
/// `needs_stills` 由调用方按「当前可见集里有没有缺剧照的」传进来：剧集的简介 /
/// 海报都在、但集剧照缺时仍然值得拉一次（TVmaze 一次就带回 327 集的剧照）。
pub fn plan(
    db: &Database,
    server: &ServerId,
    item: &MediaItem,
    settings: &ScrapeSettings,
    now: i64,
    needs_stills: bool,
) -> Option<ScrapePlan> {
    if !settings.enabled {
        return None;
    }
    let (write_item, target) = target_for(db, server, item)?;
    if db.is_dismissed(server, &write_item).unwrap_or(true) {
        return None;
    }
    if !target.has_external_id() {
        return None;
    }
    // 季 / 集只能补整部剧的集剧照；不关心剧照时不必发请求。
    let needs_stills = match item.kind {
        MediaKind::Season | MediaKind::Episode => {
            if !needs_stills {
                return None;
            }
            true
        }
        _ => needs_stills,
    };
    let concerned = db.item(server, &write_item).ok().flatten()?;
    let missing = is_blank(&concerned.overview)
        || is_blank(&concerned.images.poster)
        || is_blank(&concerned.images.backdrop)
        || needs_stills;
    if !missing {
        return None;
    }
    let rows = match db.scrape_rows(server, &write_item) {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "读取刮削缓存失败，跳过本次刮削");
            return None;
        }
    };
    if rows.iter().any(|row| row.status == ScrapeStatus::Ok) {
        return None;
    }
    let candidates: Vec<ScrapeSource> = priority(concerned.kind)
        .iter()
        .copied()
        .filter(|source| *source != ScrapeSource::Tmdb || settings.has_tmdb_key())
        .collect();
    let due = candidates.iter().any(
        |source| match rows.iter().find(|row| row.source == *source) {
            None => true,
            Some(row) => row.next_retry_at.is_some_and(|deadline| deadline <= now),
        },
    );
    if !due {
        return None;
    }
    let primary = candidates.first().copied()?;
    Some(ScrapePlan {
        item_id: write_item,
        target,
        primary,
    })
}

/// 条目 → `(写行用的条目 id, 抓取目标)`。
///
/// 季 / 集没有可与外部站点对齐的 id，一律上溯到剧集；电影 / 剧集用自己。
fn target_for(
    db: &Database,
    server: &ServerId,
    item: &MediaItem,
) -> Option<(ItemId, ScrapeTarget)> {
    match item.kind {
        MediaKind::Movie => {
            let target = ScrapeTarget::movie(item.provider_ids.clone());
            Some((item.id.clone(), target))
        }
        MediaKind::Series => {
            let mut target = ScrapeTarget::series(item.provider_ids.clone());
            // 之前刮到过的 TVmaze show id 直接用：省一次 `/lookup/shows`。
            if let Some(show_id) = tvmaze_show_id(db, server, &item.id) {
                target = target.with_tvmaze_show_id(show_id);
            }
            Some((item.id.clone(), target))
        }
        MediaKind::Season | MediaKind::Episode => {
            let series = series_of(db, server, item)?;
            let mut target = ScrapeTarget::series(series.provider_ids.clone());
            if let Some(show_id) = tvmaze_show_id(db, server, &series.id) {
                target = target.with_tvmaze_show_id(show_id);
            }
            // 剧集没有外部 id、但缓存里有 TVmaze show id 时照样能拉。
            if !target.has_external_id() {
                return None;
            }
            Some((series.id, target))
        }
    }
}

/// 单集 → 季 → 剧集；季直接取父条目。
fn series_of(db: &Database, server: &ServerId, item: &MediaItem) -> Option<MediaItem> {
    let parent_id = item.parent_id.as_ref()?;
    let parent = db.item(server, parent_id).ok().flatten()?;
    if parent.kind == MediaKind::Series {
        return Some(parent);
    }
    let grandparent_id = parent.parent_id.as_ref()?;
    let grandparent = db.item(server, grandparent_id).ok().flatten()?;
    (grandparent.kind == MediaKind::Series).then_some(grandparent)
}

/// 缓存里的 TVmaze show id（来自之前的成功行）。
fn tvmaze_show_id(db: &Database, server: &ServerId, series_id: &ItemId) -> Option<u32> {
    db.scrape_rows(server, series_id)
        .ok()?
        .iter()
        .find(|row| row.source == ScrapeSource::TvMaze && row.status == ScrapeStatus::Ok)
        .and_then(|row| row.external_id.as_deref())
        .and_then(|id| id.parse::<u32>().ok())
}

/// 按目标跑一次刮削：**本模块唯一的网络入口**。
///
/// 功能关闭或没有可用外部 id 时返回 [`ScrapeError::NoMatch`] 且不发任何请求。
pub async fn scrape_target(
    settings: &ScrapeSettings,
    target: &ScrapeTarget,
) -> Result<ScrapeReport, ScrapeError> {
    if !settings.enabled || !target.has_external_id() {
        return Err(ScrapeError::NoMatch);
    }
    let config = ScrapeConfig {
        bases: settings.bases.clone(),
        tmdb_api_key: settings.tmdb_key.clone(),
        // 剧集背景图是补全项：多一次 `/shows/{id}/images`，换一张 hero 大图值得。
        fetch_series_backdrop: true,
        rate_limits: settings.rate_limits,
        ..ScrapeConfig::default()
    };
    let scraper = Scraper::new(config)?;
    Ok(scraper.scrape_with_attempts(target).await)
}

/// 一次成功落地的结果。
#[derive(Clone, Debug)]
pub struct ScrapeOutcome {
    /// 写到哪个条目（集 / 季归到所在剧集）。
    pub item_id: ItemId,
    /// 来源侧结果（调试与日志用，不落库）。
    pub result: ScrapeResult,
}

/// 去刮一次，并把结果（或失败退避）写进缓存。
///
/// 返回 `Some` 表示真的拿到了结果且**写进了库**；`None` 表示不该拉、拉失败、
/// 或者条目在请求期间被「解除匹配」了（晚到的结果被 SQL 层丢弃，界面不该重建）。
pub async fn scrape_item(
    db: &Arc<Database>,
    server: &ServerId,
    item: &MediaItem,
    settings: &ScrapeSettings,
    now: i64,
    needs_stills: bool,
) -> Option<ScrapeOutcome> {
    // 计划只读 SQLite：放到阻塞线程池，别卡住 tokio 工作线程。
    let scrape_plan = {
        let db = Arc::clone(db);
        let server = server.clone();
        let item = item.clone();
        let settings = settings.clone();
        tokio::task::spawn_blocking(move || plan(&db, &server, &item, &settings, now, needs_stills))
            .await
            .ok()??
    };
    let report = scrape_target(settings, &scrape_plan.target).await;

    // 结果落库同样在阻塞线程：327 集 JSON 的序列化 + SQLite 写都是同步 CPU / IO。
    let db = Arc::clone(db);
    let server = server.clone();
    tokio::task::spawn_blocking(move || commit_report(&db, &server, &scrape_plan, report, now))
        .await
        .ok()?
}

/// 把一次抓取过程写进缓存（成功行 + 每个失败来源的退避行）。
///
/// 在 `spawn_blocking` 里跑：SQLite 读写与 `episodes` JSON 序列化都不该占着
/// async 工作线程。
fn commit_report(
    db: &Database,
    server: &ServerId,
    plan: &ScrapePlan,
    report: Result<ScrapeReport, ScrapeError>,
    now: i64,
) -> Option<ScrapeOutcome> {
    let report = match report {
        Ok(report) => report,
        Err(error) => {
            // 连客户端都没建起来（例如 TMDB key 格式不对）：只记主来源的退避。
            record_failure(db, server, &plan.item_id, plan.primary, &error, now);
            return None;
        }
    };

    // 每个真正访问过的站点都记一笔：TVmaze 404、Wikipedia 成功时两行都要落库，
    // 否则 TVmaze 永远没有退避行、每次打开都重新请求。
    let mut success = None;
    for attempt in report.attempts {
        match attempt.outcome {
            Ok(result) => {
                if success.is_none() {
                    success = Some(result);
                }
            }
            Err(error) => record_failure(
                db,
                server,
                &plan.item_id,
                site_to_storage(attempt.source),
                &error,
                now,
            ),
        }
    }
    let result = success?;
    let row = row_from_result(&result, now);
    match db.upsert_scrape_row(server, &plan.item_id, &row) {
        Ok(true) => {
            tracing::debug!(
                item = plan.item_id.as_str(),
                source = source_name(row.source),
                overview = row.overview.is_some(),
                poster = row.poster_url.is_some(),
                episodes = row.episodes.is_some(),
                "刮削结果已写入缓存"
            );
            Some(ScrapeOutcome {
                item_id: plan.item_id.clone(),
                result,
            })
        }
        Ok(false) => {
            // 期间被解除匹配：不重建界面、不重试。
            tracing::debug!(item = plan.item_id.as_str(), "刮削结果被跳过（已解除匹配）");
            None
        }
        Err(error) => {
            tracing::warn!(%error, "写刮削结果失败");
            None
        }
    }
}

/// 失败记账：404 / 无匹配 → 30 天后重试，其余按 1h → 6h → 24h → 7d 退避。
///
/// `source` 由调用方按**实际尝试的站点**传入（不是最终错误的 origin）：
/// TVmaze 404 之后 Wikipedia 才成功时，退避要记在 TVmaze 上。
fn record_failure(
    db: &Database,
    server: &ServerId,
    item_id: &ItemId,
    source: ScrapeSource,
    error: &ScrapeError,
    now: i64,
) {
    let (source, kind) = match error {
        ScrapeError::NotFound { .. } | ScrapeError::NoMatch => (
            error.origin().map(site_to_storage).unwrap_or(source),
            ScrapeFailure::NoMatch,
        ),
        other => (
            other.origin().map(site_to_storage).unwrap_or(source),
            ScrapeFailure::Error,
        ),
    };
    // 429 的 `Retry-After` 比退避表更权威：取两者中更晚的那个。
    let retry_after = match error {
        ScrapeError::RateLimited { retry_after, .. } => retry_after.map(|wait| wait.as_secs()),
        _ => None,
    };
    tracing::debug!(
        item = item_id.as_str(),
        source = ?source,
        retry_after = ?retry_after,
        error = %error,
        "刮削失败，记退避"
    );
    if let Err(failure) =
        db.record_scrape_failure_with_retry(server, item_id, source, kind, now, retry_after)
    {
        tracing::warn!(%failure, "写刮削失败退避时出错");
    }
}

/// 来源的稳定名字（日志与调试通道用；与 `scrape_cache.source` 的取值一致）。
pub fn source_name(source: ScrapeSource) -> &'static str {
    match source {
        ScrapeSource::TvMaze => "tvmaze",
        ScrapeSource::Wikipedia => "wikipedia",
        ScrapeSource::Tmdb => "tmdb",
    }
}

// ---------------------------------------------------------------------------
// 清理（TMDB 条款）
// ---------------------------------------------------------------------------

/// 按来源清缓存：先删对应的图片文件，再删行。返回删掉的行数。
///
/// `before` 为 `Some(ts)` 时只清 `0 < fetched_at < ts` 的行（每天一次的过期清理），
/// `None` 时清这个来源的全部行（用户删掉 TMDB key 时调用）。
///
/// 删图片文件是「服务的折旧不是缓存」：TMDB 条款管的是**信息**，留下的图片文件
/// 也是从它那儿拿到的内容，行删了文件还在等于没删。
pub fn purge(
    db: &Database,
    cache: &ImageCache,
    source: ScrapeSource,
    before: Option<i64>,
) -> Result<usize, AppError> {
    let rows = match before {
        Some(before) => db.scrape_rows_by_source_older_than(source, before)?,
        None => db.scrape_rows_by_source(source)?,
    };
    for (server, item, row) in &rows {
        for key in row_image_keys(row) {
            // `ImageCache::remove` 先删文件、再删索引：删文件失败时索引还在，
            // 不会留下「磁盘上有孤儿文件、索引里查不到」的状态；这里只记日志。
            // 随后刮削行照样删除（条款优先），这份文件之后由图片缓存的 LRU 淘汰回收。
            if let Err(error) = cache.remove(&key) {
                tracing::warn!(
                    %error,
                    server = server.as_str(),
                    item = item.as_str(),
                    "删除刮削图片缓存失败（保留索引，交给 LRU 淘汰）"
                );
            }
        }
    }
    let deleted = match before {
        Some(before) => db.purge_older_than(source, before)?,
        None => db.purge_source(source)?,
    };
    if deleted > 0 {
        tracing::debug!(
            source = ?source,
            rows = deleted,
            "已清理刮削缓存"
        );
    }
    Ok(deleted)
}

/// 一行引用到的全部图片缓存键（海报 / 背景图 / 每集剧照）。
///
/// 键必须由图片服务同一个函数（[`scrape_cache_key`]）合成：真实地址直接
/// `cache_key` 算的是另一把钥匙，文件永远不会被删到。图片按「种类 × 宽度」
/// 落盘，这里逐字段用对应的 `Scraped*` kind 与宽度，正好覆盖图片服务会写出的
/// 三种键，不需要知道条目 / 集 id。
fn row_image_keys(row: &ScrapeRow) -> Vec<String> {
    let mut keys = Vec::new();
    let mut push = |kind, url: Option<&str>, width| {
        if let Some(url) = url.filter(|url| !url.is_empty()) {
            if let Some(key) = scrape_cache_key(kind, url, width) {
                keys.push(key);
            }
        }
    };
    push(
        nova_ui::ImageKind::ScrapedPoster,
        row.poster_url.as_deref(),
        POSTER_WIDTH,
    );
    push(
        nova_ui::ImageKind::ScrapedBackdrop,
        row.backdrop_url.as_deref(),
        BACKDROP_WIDTH,
    );
    for entry in episode_map(row).values() {
        push(
            nova_ui::ImageKind::ScrapedThumb,
            entry.still.as_deref(),
            THUMB_WIDTH,
        );
    }
    keys
}

// ---------------------------------------------------------------------------
// 图片键解析
// ---------------------------------------------------------------------------

/// 刮削图片键 → 具体请求（`Local::image_spec` 用）。
///
/// 服务端图片键走 [`ImageSpec::from_key`]，刮削键走 [`ImageSpec::from_scrape`]：
/// 第三方地址不经过 `ProviderFetcher`，也就不可能带上服务器令牌。
///
/// 刮削海报接上服务端兜底链（`Thumb` → `Backdrop`，见
/// [`ImageSpec::with_server_poster_fallbacks`]）：第三方图挂了不能停在首字母。
/// 刮削行已经不在了（地址取不到）时直接从服务端 `Thumb` 开始。
pub fn image_spec(
    db: &Database,
    server: &ServerId,
    key: &nova_ui::ImageKey,
    settings: &ScrapeSettings,
) -> Option<ImageSpec> {
    match key.kind {
        nova_ui::ImageKind::ScrapedPoster => {
            let id = ItemId::new(key.item_id.clone());
            let item = db.item(server, &id).ok().flatten()?;
            let overlay = Overlay::load(db, server, std::slice::from_ref(&id), settings);
            match overlay.poster_url(&id, item.kind) {
                Some(url) => ImageSpec::from_scrape(key, url, POSTER_WIDTH)
                    .map(|spec| spec.with_server_poster_fallbacks(&item)),
                // 刮削行已经不在了（解除匹配 / 重新刮削中）：直接从服务端
                // `Thumb` 开始，别让卡片停在首字母。
                None => ImageSpec::server_poster_fallback(key, &item),
            }
        }
        nova_ui::ImageKind::ScrapedBackdrop => {
            let id = ItemId::new(key.item_id.clone());
            let item = db.item(server, &id).ok().flatten()?;
            let overlay = Overlay::load(db, server, std::slice::from_ref(&id), settings);
            let url = overlay.backdrop_url(&id, item.kind)?;
            ImageSpec::from_scrape(key, url, BACKDROP_WIDTH)
        }
        nova_ui::ImageKind::ScrapedThumb => {
            let episode_id = ItemId::new(key.item_id.clone());
            let numbers = episode_numbers(db, server, &episode_id)?;
            let overlay = Overlay::load_detail(
                db,
                server,
                std::slice::from_ref(&numbers.series_id),
                settings,
            );
            let url = overlay.still(&numbers.series_id, numbers.season, numbers.episode)?;
            ImageSpec::from_scrape(key, &url, THUMB_WIDTH)
        }
        nova_ui::ImageKind::Poster
        | nova_ui::ImageKind::Backdrop
        | nova_ui::ImageKind::Logo
        | nova_ui::ImageKind::Thumb => {
            let item = db
                .item(server, &ItemId::new(key.item_id.clone()))
                .ok()
                .flatten()?;
            ImageSpec::from_key(key, &item)
        }
    }
}

/// 一集在缓存里的位置：所属剧集 + 季号 + 集号。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EpisodeNumbers {
    /// 所属剧集。
    pub series_id: ItemId,
    /// 季号。
    pub season: u32,
    /// 集号。
    pub episode: u32,
}

/// 集 → （剧集, 季号, 集号）。任何一层缺失都返回 `None`。
pub fn episode_numbers(
    db: &Database,
    server: &ServerId,
    episode_id: &ItemId,
) -> Option<EpisodeNumbers> {
    let item = db.item(server, episode_id).ok().flatten()?;
    let episode = item.index_number?;
    let season = series_of(db, server, &item)?;
    // `series_of` 只回剧集；季号还得从季条目上取。
    let season_id = item.parent_id.as_ref()?;
    let season_item = db.item(server, season_id).ok().flatten()?;
    let season_number = season_item.index_number?;
    Some(EpisodeNumbers {
        series_id: season.id,
        season: season_number,
        episode,
    })
}

// ---------------------------------------------------------------------------
// 调试通道
// ---------------------------------------------------------------------------

/// `view.detail.scrape` 的 JSON。
///
/// `buttons` 如实列出**当前存在**的按钮 id：「解除匹配」/「重新自动匹配」都在时是
/// `["unmatch", "rematch"]`；解除后只剩 `["rematch"]`（文案变成「恢复匹配」，
/// 目标 id 不变）；关闭刮削或没有刮削内容时是 `[]`。
pub fn debug_json(
    db: &Database,
    server: &ServerId,
    settings: &ScrapeSettings,
    override_on: bool,
    detail: &nova_ui::DetailView,
) -> serde_json::Value {
    let id = ItemId::new(detail.item_id.clone());
    // 详情页要看集剧照，所以读完整行（`episodes` 只在这一条上解码一次）。
    let overlay = Overlay::load_detail(db, server, std::slice::from_ref(&id), settings);
    let item = db.item(server, &id).ok().flatten();
    let fields = item
        .as_ref()
        .map(|item| overlay.fields_from_scrape(item))
        .unwrap_or_default();
    // 署名行按 `[text, url]` 给：界面上带 url 的行可点击（`detail.credit.N`），
    // 调试通道如实反映同一份数据（`url` 为空串 = 纯文字行）。
    let credits = item
        .as_ref()
        .map(|item| {
            overlay
                .credits(item)
                .into_iter()
                .map(|line| [line.text, line.url])
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let sources = overlay
        .sources(&id)
        .into_iter()
        .map(|(source, row)| {
            serde_json::json!({
                "source": source_name(source),
                "status": match row.status {
                    ScrapeStatus::Ok => "ok",
                    ScrapeStatus::NoMatch => "no_match",
                    ScrapeStatus::Error => "error",
                },
                "fetched_at": row.fetched_at,
                "fail_count": row.fail_count,
                "next_retry_at": row.next_retry_at,
            })
        })
        .collect::<Vec<_>>();
    // 直接问库：关闭刮削时 `Overlay::load_detail` 是空的（不显示任何刮削内容），
    // 但「有没有被解除匹配」是本地状态，调试通道要如实反映。
    let dismissed = db.is_dismissed(server, &id).unwrap_or(false);
    // 按钮如实反映**界面上此刻有的两个纠错按钮**（与 `DetailView` 同一条判断，
    // 不另算一份）：刮削关着时 `detail` 里两个都是 false。
    let mut buttons = Vec::new();
    if detail.show_unmatch {
        buttons.push("unmatch");
    }
    if detail.show_rematch {
        buttons.push("rematch");
    }
    serde_json::json!({
        "enabled": settings.enabled,
        "override": override_on,
        "dismissed": dismissed,
        "sources": sources,
        "fields_from_scrape": fields,
        "credits": credits,
        "buttons": buttons,
    })
}

#[cfg(test)]
mod tests;
