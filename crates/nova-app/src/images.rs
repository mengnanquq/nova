// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 图片装载：缓存键 → provider 下载 → 解码 → 推给界面。
//!
//! # 数据流
//!
//! ```text
//! ImageKey（界面要的图）
//!      │ 查 SQLite 里的 MediaItem（是否存在海报/背景图、版本 tag）
//!      ▼
//! ImageSpec（带 tag 的合成 URL）──> ImageCache::get_or_fetch ──> DecodedImage
//!                                        │
//!                                   Fetcher 适配器
//!                                        │
//!                                   provider.image(ImageRequest)
//! ```
//!
//! # 为什么用"合成 URL"当缓存键
//!
//! `nova-images` 只认"一个地址 → 字节"，而带认证头的下载只有 provider 知道怎么做。
//! 因此这里构造一个仅在本进程内使用的 `nova-image://image/<条目>/<种类>?w=<宽度>&tag=<tag>`
//! 作为缓存键与下载请求的描述；[`ProviderFetcher`] 再把它还原成
//! [`nova_provider::ImageRequest`]。合成 URL 里没有令牌，可以安全进日志与 SQLite 索引。
//!
//! **版本 tag** 同时出现在合成 URL 的查询串与 [`ImageRequest::with_tag`] 里：
//! 前者让缓存键随服务端换图而变化，后者让 provider 拼出的真实地址也带 tag。
//!
//! # 并发与失败
//!
//! - 同时最多 [`MAX_CONCURRENT_DOWNLOADS`] 张图在下载（`tokio::sync::Semaphore`）；
//! - 每个 `ImageKey` 只发起一次；**永久**失败（404、解码错、provider 拒绝、空体）记进 `failed`
//!   集合，之后不再重试，避免“坏图 → 重试 → 依然坏”的死循环，界面保留首字母占位；
//!   海报兜底例外：刮削海报（`nova-scrape://`）永久失败先降到服务端 `Thumb`、
//!   再降到 `Backdrop`，`poster-thumb` 永久失败降到 `poster-backdrop`（同一界面键，
//!   见 [`ImageSpec::fallback`]），全都坏才算真失败；降级过的键记在
//!   [`RequestState::levels`] 里，之后不再回头重试已经坏掉的上级；
//!   临时失败（没有会话 / 网络 / 超时 / 5xx / 429）不是坏图，但也不立刻重发：
//!   同一个键按 [`RETRY_BACKOFF`]（30s → 2min → 10min 封顶）退避，窗口内进出视口
//!   只发一次请求（见 [`is_retryable`] 与 `RequestState::note_retry`）；会话恢复
//!   在线时 [`ImageService::clear_failures`] 会把永久失败记录与退避排期一起清掉
//!   （重新登录后海报要能回来）；
//! - **按可见窗口请求**：界面把"当前视口内（± 缓冲行）的卡片"作为一批上报
//!   （[`ImageScope`]），滚动时补发新进入视口的键；还没开始下载就滚出视口的
//!   请求会被丢弃（[`RequestState::cancel_if_unwanted`]），所以快速滚动不会在
//!   队列里堆几千张图；已装载的图不会重复请求；
//! - **兜底图会复核图源**：`begin_window` 去重时除了 `ImageKey`，还比对 spec 的
//!   缓存键（合成 URL + tag）与海报层级——刷新后条目有了 `Primary`、`Thumb`
//!   换了 tag、重新刮削换了海报地址，已经在屏上的兜底图 / 刮削海报会重新请求
//!   （`RequestState::marks`）；服务端真海报不查库，滚动时不会有额外开销；
//! - **离开页面就释放可见窗口**（[`ImageService::release_scope`]）：`visible` 里的
//!   集合与"已请求"标记一起解除，这些键不再被 `ImageStore::trim` 当成保护对象，
//!   重新进入页面时按磁盘缓存重新装载（命中成本很低）；
//! - [`MAX_PREFETCH`] 只约束"首屏预热"这类一次性预取，不再限制整页图片；预取
//!   走**独立的** [`MAX_CONCURRENT_PREFETCH`] 名额池，永远不会占住可见窗口的
//!   下载名额（以前两者共用 4 个名额，用户打开大库时首屏海报排在 120 个预取后面）。

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use nova_core::{ItemId, MediaItem};
use nova_images::{
    DecodedImage, FetchError, FetchFuture, Fetcher, ImageCache, ImageError, ImageRequest,
    RejectKind, cache_key,
};
use nova_provider::{
    ImageKind as ProviderImageKind, ImageRequest as ProviderImageRequest, MediaProvider,
    ProviderError,
};
use nova_ui::{ImageKey, ImageKind};
use tokio::runtime::Handle;
use tokio::sync::Semaphore;
use url::Url;

use crate::local::Local;

/// 图片缓存默认预算：512 MiB。
pub const IMAGE_CACHE_BUDGET: u64 = 512 * 1024 * 1024;

/// 同时下载的图片数量上限。
pub const MAX_CONCURRENT_DOWNLOADS: usize = 4;

/// 一次性预取（首屏预热）最多请求的图片数量。
///
/// 可见窗口之外的图由视口上报补发（见 [`ImageScope`]），这里只是让"刷新 / 切库
/// 落地之前"先有一批图在路上；上限防止一次刷新把整库 4546 张海报都排进队列。
pub const MAX_PREFETCH: usize = 120;

/// 预取专用的并发名额。
///
/// 与可见窗口的 [`MAX_CONCURRENT_DOWNLOADS`] **分开计**：预取再慢也只占 1 个下载位，
/// 用户随后打开大库时首屏海报用可见窗口的 4 个名额，不会被 119 个排队中的预取
/// 堵在队头（体检 R6：预取与可见窗口共用一个 `Semaphore(4)` 时的队头阻塞）。
pub const MAX_CONCURRENT_PREFETCH: usize = 1;

/// 可重试失败（5xx / 429 / 网络 / 超时）的按键退避阶梯：30s → 2 分钟 → 封顶 10 分钟。
///
/// 这些失败不是“这张图坏了”，所以不能像永久失败那样记进 `failed`；但也不该一进
/// 视口就重发：快速来回滚动会让同一个键一秒内进出视口好几次，服务端 5xx / 429 /
/// 526（Cloudflare）时反复重发只会把限流越撞越久。只存内存，重启或会话恢复在线
/// （[`ImageService::clear_failures`]）时清掉。
const RETRY_BACKOFF: [Duration; 3] = [
    Duration::from_secs(30),
    Duration::from_secs(120),
    Duration::from_secs(600),
];

/// 界面图片表（已解码的 `slint::Image`）的字节预算。
///
/// 依据：一张 300 宽的 2:3 海报解码后是 300×450×4 ≈ 0.51 MiB（真实库实测
/// 每进入一个新窗口 RSS 约 +0.5 MiB/张）；海外电影 4546 张全留在内存里 ≈ 2.3 GiB。
/// 64 MiB ≈ 125 张海报，是"一屏网格（42 张）+ 首页两三行（~30 张）+ 详情背景
/// 图（1280 宽 ≈ 3.5 MiB）"的 2–3 倍余量：滚回去一两屏直接复用，再远重读磁盘
/// 缓存。在屏上的键由 `ImageStore::trim` 的 `protect` 保护，不会当场变骨骸。
pub const IMAGE_STORE_BUDGET: u64 = 64 * 1024 * 1024;

/// 卡片海报宽度。
pub const POSTER_WIDTH: u32 = 300;

/// hero / 详情背景图宽度。
pub const BACKDROP_WIDTH: u32 = 1280;

/// 集缩略图宽度（16:9 剧照，选集面板用）。
///
/// 横版集卡缩略图的逻辑宽度是 307px（`docs/ui-netflix-1to1.md` 集数卡），640 约等于
/// 2× 屏所需；解码体积（640×360）仍远小于 [`BACKDROP_WIDTH`]。
pub const THUMB_WIDTH: u32 = 640;

const URL_SCHEME: &str = "nova-image";
const URL_HOST: &str = "image";

/// 刮削图片的合成 scheme。
///
/// 与服务端图片**必须**分成两个 scheme：`parse_synthetic_url` 只认 `nova-image`，
/// 所以第三方地址永远走不到 `ProviderFetcher`（也就带不上服务器令牌），
/// 缓存键（`sha256(url ‖ 0x00 ‖ tag)`）也天然不同。
const SCRAPE_SCHEME: &str = "nova-scrape";

/// 一张图片的下载来源。
///
/// 分流在 [`RoutingFetcher`] 里做：服务端图片经 [`ProviderFetcher`]（带会话令牌），
/// 第三方图片经 [`RemoteImageFetcher`]（独立客户端、只有 UA）。类型上分开是为了
/// 让“第三方请求带上服务器令牌”这件事根本写不出来。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageOrigin {
    /// 服务端图片（`nova-image://`）。
    Server(ProviderImageKind),
    /// 第三方图片（`nova-scrape://`，地址里带着真实 URL）。
    Remote,
}

/// 海报槽位（`ImageKind::Poster`）的取图层级，从优到劣。
///
/// 界面键始终是同一个海报键（`Poster` 或 `ScrapedPoster`）：层级只决定「去哪要
/// 这张图」。启动时按条目现有的图**静态选定**一级（见 [`ImageSpec::poster`] /
/// `scrape::image_spec`），装载时**永久失败**才降到下一级
/// （见 [`ImageSpec::fallback`] 与 [`ImageService::fill`]）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PosterSource {
    /// 条目自己的 `Primary`（真竖版海报）。
    Primary,
    /// 第三方刮削海报（`nova-scrape://`）：只有**服务端没有 `Primary`** 的条目
    /// 才会走到这一级（见 `scrape::Overlay::poster_kind`）。
    Scraped,
    /// 服务端 `Thumb` 端点（该条目的 16:9 图）。
    Thumb,
    /// 服务端 `Backdrop`（可能是父条目的）。
    Backdrop,
}

impl PosterSource {
    /// 调试通道 `poster_source` 的取值。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Scraped => "scraped",
            Self::Thumb => "thumb",
            Self::Backdrop => "backdrop",
        }
    }
}

/// 海报槽位**实际会显示**哪一级图源：`primary` / `scraped` / `thumb` /
/// `backdrop` / `none`（调试通道 `items` / `info` 的 `poster_source` 的静态部分）。
///
/// 与真正的取图顺序同口径（[`ImageSpec::poster`] 与 `scrape::image_spec`）：
/// 服务端 `Primary` → 刮削海报（`scraped`，只有没 `Primary` 的条目才会用到）→
/// 服务端 `Thumb` → 服务端 `Backdrop` → 首字母（`none`）。这里报的是**启动时
/// 静态选定**的第一级；下载永久失败后运行期还会降级，实际层级用
/// [`ImageService::poster_source`] 查（会读 [`RequestState::levels`]）。
///
/// `scraped` = 刮削缓存里有没有这张海报（`scrape::Overlay::poster_url` 有值）。
/// 刻意不在这里查库：调用方（调试通道）已经批量读过一遍 `Overlay`。
pub fn visible_poster_source(item: &MediaItem, scraped: bool) -> &'static str {
    let images = &item.images;
    let present = |url: &Option<String>| url.as_deref().is_some_and(|url| !url.trim().is_empty());
    if present(&images.poster) {
        "primary"
    } else if scraped {
        "scraped"
    } else if present(&images.thumb) {
        "thumb"
    } else if present(&images.backdrop) {
        "backdrop"
    } else {
        "none"
    }
}

/// 一张待装载的图片。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageSpec {
    /// 界面侧图片键。
    pub key: ImageKey,
    /// 合成缓存地址（不含令牌）。
    pub url: String,
    /// 服务端条目 id（背景图可能属于父条目）。
    pub item_id: String,
    /// 下载来源。
    pub origin: ImageOrigin,
    /// 目标宽度。
    pub width: u32,
    /// 服务端版本 tag（第三方图片没有）。
    pub tag: Option<String>,
    /// 海报槽位用的是哪一级图源；非海报键为 `None`。
    pub poster: Option<PosterSource>,
    /// 同一界面键的下一级兜底图源。
    ///
    /// 链是静态的、有限的，所以不会来回循环：`poster-thumb` 后面是
    /// `poster-backdrop`；刮削海报（`nova-scrape://`）后面接整条服务端链
    /// （`Thumb` → `Backdrop`，见 [`ImageSpec::with_server_poster_fallbacks`]）。
    ///
    /// 放在 spec 里而不是回头再查库：降级发生在下载任务里（`fill`），那里没有
    /// `Local`。
    fallback: Option<Box<ImageSpec>>,
}

impl ImageSpec {
    /// 构造合成请求；`Logo` 在阶段 3 不装载，返回 `None`。
    pub fn new(
        item_id: impl Into<String>,
        kind: ImageKind,
        width: u32,
        tag: Option<String>,
    ) -> Option<Self> {
        let item_id = item_id.into();
        let key = ImageKey::new(item_id.clone(), kind);
        Self::with_key(key, item_id, kind, width, tag)
    }

    fn with_key(
        key: ImageKey,
        item_id: String,
        kind: ImageKind,
        width: u32,
        tag: Option<String>,
    ) -> Option<Self> {
        Self::with_source(
            key,
            item_id,
            kind_segment(kind)?,
            provider_kind(kind)?,
            width,
            tag,
        )
    }

    /// 按「合成 URL 段 + provider 端点」构造服务端图片请求。
    ///
    /// 段与端点分开传，因为海报兜底要的段（`poster-thumb` / `poster-backdrop`）
    /// 不等于界面键的种类：槽位要的还是「一张海报」（界面键不换，卡片只管把
    /// 送到这个键上的图画出来），图源却换成了服务端的 `Thumb` / `Backdrop` 端点。
    fn with_source(
        key: ImageKey,
        item_id: String,
        segment: &str,
        provider_kind: ProviderImageKind,
        width: u32,
        tag: Option<String>,
    ) -> Option<Self> {
        let tag = tag.filter(|tag| !tag.is_empty());
        let url = synthetic_url(&item_id, segment, width, tag.as_deref())?;
        Some(Self {
            key,
            url,
            item_id,
            origin: ImageOrigin::Server(provider_kind),
            width,
            tag,
            poster: None,
            fallback: None,
        })
    }

    /// 同一界面键的下一级兜底图源；`None` 表示这一级已经是最后一级。
    pub fn fallback(&self) -> Option<&Self> {
        self.fallback.as_deref()
    }

    /// 从指定的海报层级开始的同一请求（该层不在本次链上时原样返回）。
    ///
    /// 用来把“这个键已经降到哪一级”的记忆（[`RequestState::poster_level`]）
    /// 应用到新构造的 spec 上：降级后不再回头重试已经永久失败的上级。
    pub fn start_at(&self, level: PosterSource) -> Self {
        if self.poster == Some(level) {
            return self.clone();
        }
        match self.fallback() {
            Some(fallback) if fallback.poster == Some(level) => fallback.clone(),
            _ => self.clone(),
        }
    }

    /// 刮削图片请求：`real_url` 是第三方给的真实地址。
    ///
    /// 缓存键由 `nova-scrape://` 合成 URL 决定（里面带着真实地址），与服务端图片
    /// 不撞；真实地址不会进日志（日志只打 [`nova_images::endpoint_of`] 的结果）。
    ///
    /// 合成 URL **不含条目 id**：键只由「真实地址 + 图片种类 + 宽度」决定，清理时
    /// 不必回溯条目 / 集 id 就能用同一个函数算出全部键（见 `scrape::purge`）。
    ///
    /// 刮削海报这一级本身没有兜底：调用方要用 [`Self::with_server_poster_fallbacks`]
    /// 接上服务端链（第三方图挂了不能停在首字母）。
    pub fn from_scrape(key: &ImageKey, real_url: &str, width: u32) -> Option<Self> {
        let kind = key.kind;
        if !matches!(
            kind,
            ImageKind::ScrapedPoster | ImageKind::ScrapedBackdrop | ImageKind::ScrapedThumb
        ) {
            return None;
        }
        let url = synthetic_scrape_url(kind, real_url, width)?;
        Some(Self {
            key: key.clone(),
            url,
            item_id: key.item_id.clone(),
            origin: ImageOrigin::Remote,
            width,
            tag: None,
            poster: (kind == ImageKind::ScrapedPoster).then_some(PosterSource::Scraped),
            fallback: None,
        })
    }

    /// 给刮削海报接上**服务端**兜底层级：`Thumb` → `Backdrop`。
    ///
    /// 第三方图永久失败（404 / 解码错 / provider 拒绝 / 空体）时不能停在首字母：同一界面键换请求
    /// 服务端 `Thumb`，还坏再换 `Backdrop`。降级后的请求是 `nova-image://` 合成
    /// 地址（[`ImageOrigin::Server`]），由 [`ProviderFetcher`] 带会话令牌发出——
    /// **不**复用刮削图片那个无令牌的独立客户端。
    pub fn with_server_poster_fallbacks(mut self, item: &MediaItem) -> Self {
        self.fallback = Self::server_poster_fallback(&self.key, item).map(Box::new);
        self
    }

    /// 刮削海报之后的服务端兜底链（`Thumb` → `Backdrop`；两级都没有时 `None`）。
    ///
    /// 两处用到：接在刮削请求后面（[`Self::with_server_poster_fallbacks`]），
    /// 以及刮削地址已经不在了时直接当第一级（`scrape::image_spec`）。
    pub fn server_poster_fallback(key: &ImageKey, item: &MediaItem) -> Option<Self> {
        Self::poster_thumb_chain(key, item)
            .or_else(|| Self::poster_source(key, item, PosterSource::Backdrop))
    }

    /// 从条目与界面图片键构造；条目没有这张图时返回 `None`（不发注定 404 的请求）。
    pub fn from_key(key: &ImageKey, item: &MediaItem) -> Option<Self> {
        let (url, tag, width) = match key.kind {
            // 海报有自己的取图顺序（Primary → Thumb → Backdrop），单独展开。
            ImageKind::Poster => return Self::poster(key, item),
            ImageKind::Backdrop => (
                item.images.backdrop.as_deref()?,
                item.images.backdrop_tag.clone(),
                BACKDROP_WIDTH,
            ),
            // 集缩略图取**这一集自己的 Primary**：服务端上集的 Primary 就是一张
            // 16:9 剧照，按 [`THUMB_WIDTH`] 请求即为缩略图。`ImageSet` 没有存
            // 「父条目缩略图」之类的字段，所以没有 Primary 时直接返回 `None`
            // （界面不显示缩略图），不去借父剧集的图。
            //
            // 也不用 `ImageSet::thumb`：那是服务端的 `Thumb` 图，本层没存它的
            // 版本 tag，拿 `poster_tag` 去拼缓存键会在换图后命中旧图。
            ImageKind::Thumb => (
                item.images.poster.as_deref()?,
                item.images.poster_tag.clone(),
                THUMB_WIDTH,
            ),
            // 刮削图片不走服务端：它们的地址在 `scrape_cache` 里（见
            // `scrape::image_spec`），这里返回 `None` 避免被误当服务端图。
            ImageKind::Logo
            | ImageKind::ScrapedPoster
            | ImageKind::ScrapedBackdrop
            | ImageKind::ScrapedThumb => return None,
        };
        // 背景图经常指向父条目（单集自己的 backdrop 是父剧集的），所以从服务端
        // 图片地址里解析真实条目 id，而不是直接用 key 里的 item_id。
        let item_id = item_id_from_image_url(url).unwrap_or_else(|| key.item_id.clone());
        Self::with_key(key.clone(), item_id, key.kind, width, tag)
    }

    /// 海报槽位的取图顺序：服务端 `Primary` → 服务端 `Thumb` → 服务端 `Backdrop`。
    ///
    /// 缓存里有一批条目没有 `Primary`（动画电影里 31 条只有 `Thumb`、单集里 110 条
    /// 只有父条目的 `Backdrop`），以前这里直接返回 `None`，卡片上就只剩首字母。
    /// 两种兜底图都是 16:9，界面照样按 `image-fit: cover` 居中裁进竖版槽（见
    /// `poster_card.slint`），所以不缩小黑边。
    ///
    /// **从哪一级开始是启动时静态选定的**；装载时永久失败才降到下一级（见
    /// [`ImageSpec::fallback`] 与 [`ImageService::fill`]）：`Thumb` 后面还有
    /// `Backdrop`；`Primary` 失败不降级（有 `Primary` 时兜底层根本不参与取图）。
    fn poster(key: &ImageKey, item: &MediaItem) -> Option<Self> {
        Self::poster_source(key, item, PosterSource::Primary)
            .or_else(|| Self::poster_thumb_chain(key, item))
            .or_else(|| Self::poster_source(key, item, PosterSource::Backdrop))
    }

    /// `Thumb` 一级 + 它之后的 `Backdrop`（两级都没有图时返回 `None`）。
    ///
    /// 兜底图源是 16:9 的“借来”的图，服务端上这类条目经常有海报却没有 `Thumb`
    /// 端点（或反过来），所以 `Thumb` 一级要留着降到 `Backdrop` 的后路。
    fn poster_thumb_chain(key: &ImageKey, item: &MediaItem) -> Option<Self> {
        let mut spec = Self::poster_source(key, item, PosterSource::Thumb)?;
        spec.fallback = Self::poster_source(key, item, PosterSource::Backdrop).map(Box::new);
        Some(spec)
    }

    /// 海报槽位第 `source` 级的图源；该级没有图时返回 `None`。
    fn poster_source(key: &ImageKey, item: &MediaItem, source: PosterSource) -> Option<Self> {
        let images = &item.images;
        let spec = match source {
            PosterSource::Primary => {
                // 服务端偶尔给空串：按“没有”处理，不去请求一个必然 404 的地址。
                let poster = images.poster.as_deref().filter(|url| !url.is_empty())?;
                let item_id = item_id_from_image_url(poster).unwrap_or_else(|| key.item_id.clone());
                Self::with_source(
                    key.clone(),
                    item_id,
                    "poster",
                    ProviderImageKind::Poster,
                    POSTER_WIDTH,
                    images.poster_tag.clone(),
                )?
            }
            PosterSource::Thumb => {
                let thumb = images.thumb.as_deref().filter(|url| !url.is_empty())?;
                let item_id = item_id_from_image_url(thumb).unwrap_or_else(|| key.item_id.clone());
                Self::with_source(
                    key.clone(),
                    item_id,
                    "poster-thumb",
                    ProviderImageKind::Thumb,
                    THUMB_WIDTH,
                    // 版本 tag 只在这个地址里（`ImageSet` 没给 `Thumb` 单独存一份），
                    // 拿 `poster_tag` 去拼会在换图后命中旧图。
                    tag_of_image_url(thumb),
                )?
            }
            PosterSource::Backdrop => {
                let backdrop = images.backdrop.as_deref().filter(|url| !url.is_empty())?;
                let item_id =
                    item_id_from_image_url(backdrop).unwrap_or_else(|| key.item_id.clone());
                Self::with_source(
                    key.clone(),
                    item_id,
                    "poster-backdrop",
                    ProviderImageKind::Backdrop,
                    THUMB_WIDTH,
                    images.backdrop_tag.clone(),
                )?
            }
            // 刮削海报是第三方图源，不从 `MediaItem` 构造（见
            // [`ImageSpec::from_scrape`]），也不属于服务端兜底层级。
            PosterSource::Scraped => return None,
        };
        Some(Self {
            poster: Some(source),
            ..spec
        })
    }
}

/// 下载适配器：把合成 URL 还原成 provider 请求。
pub struct ProviderFetcher {
    /// 每次请求时求值：窗口模式按 [`Local`] 的**即时**状态取 provider，
    /// 快照 / 测试用固定 provider。
    source: ProviderSource,
}

/// 取当前可用 provider 的来源（离线时返回 `None`）。
type ProviderSource = Arc<dyn Fn() -> Option<Arc<dyn MediaProvider>> + Send + Sync>;

impl ProviderFetcher {
    /// 用一个固定的 provider 构造；离线时传 `None`（只会命中磁盘缓存）。
    pub fn new(provider: Option<Arc<dyn MediaProvider>>) -> Self {
        let provider = Mutex::new(provider);
        Self {
            source: Arc::new(move || lock(&provider).clone()),
        }
    }

    /// 跟着 [`Local`] 的状态走：每次取图都重新问一次，登录 / 刷新后立刻生效。
    ///
    /// 以前 fetcher 是启动时一次性构造的：`NOVA_CREDENTIALS=memory` 启动时没有
    /// 令牌，之后应用内登录成功也不会换上新 provider，海报再也下载不下来。
    pub fn from_local(local: Arc<Local>) -> Self {
        Self {
            source: Arc::new(move || {
                crate::ui::online_provider(&local.status(), local.provider_dyn())
            }),
        }
    }

    fn provider(&self) -> Option<Arc<dyn MediaProvider>> {
        (self.source)()
    }

    async fn download(&self, url: &str) -> Result<Vec<u8>, FetchError> {
        let endpoint = nova_images::endpoint_of(url);
        let Some(provider) = self.provider() else {
            // 离线 / 未登录：磁盘缓存在这之前已经查过了，这次只是跳过。
            tracing::debug!(endpoint, "没有可用的会话：跳过本次图片请求（不记为失败）");
            return Err(FetchError::Unavailable);
        };
        let Some(parsed) = parse_synthetic_url(url) else {
            // 这个请求根本没发出去：不能返回空体（那会被当成“服务端 2xx 空响应”）。
            tracing::warn!(endpoint, "无法解析图片请求，按失败处理");
            return Err(FetchError::Rejected {
                endpoint,
                kind: RejectKind::Unsupported,
            });
        };
        let mut request =
            ProviderImageRequest::new(ItemId::new(parsed.item_id), parsed.provider_kind);
        if let Some(width) = parsed.width {
            request = request.with_width(width);
        }
        if let Some(tag) = parsed.tag {
            request = request.with_tag(tag);
        }
        match provider.image(request).await {
            Ok(bytes) => Ok(bytes),
            Err(error) => Err(fetch_error(error, &endpoint)),
        }
    }
}

/// 把 provider 的失败映射成下载层错误。
///
/// `endpoint` 必须是 [`nova_images::endpoint_of`] 的输出（`scheme://host/path`，
/// 无查询串）：它会进错误与日志，原始地址里的 `api_key` / `tag` 不能跟着走。
///
/// - 401 / 403 / 404 / 5xx / 429 保留**真实状态码**（上层据此判断要不要重试）；
/// - 没有令牌 / 网络 / 超时属于“本次跳过”，用 `Unavailable` / `Transient` 表达；
/// - provider 的 `Decode` / `Server` / `Tls` 等不是 HTTP 状态码能表达的失败，归一为
///   [`FetchError::Rejected`]（静态分类）。以前这些在 `other` 分支里返回空体，
///   下游按 `ImageError::EmptyBody` 处理，与真实的“2xx 空响应”混为一谈。
fn fetch_error(error: ProviderError, endpoint: &str) -> FetchError {
    match error {
        // 本机没有令牌：请求根本没发出去，不是服务端 401。
        ProviderError::NoToken => {
            tracing::debug!(endpoint, "本机没有令牌：跳过本次图片请求（不记为失败）");
            FetchError::Unavailable
        }
        ProviderError::Unauthorized => FetchError::Http {
            status: 401,
            endpoint: endpoint.to_owned(),
        },
        // 403 是“没权限”，不是“令牌过期”：只保留真实状态码，不谎报成 401。
        ProviderError::Forbidden => FetchError::Http {
            status: 403,
            endpoint: endpoint.to_owned(),
        },
        ProviderError::NotFound => FetchError::Http {
            status: 404,
            endpoint: endpoint.to_owned(),
        },
        ProviderError::Http { status } => FetchError::Http {
            status,
            endpoint: endpoint.to_owned(),
        },
        // 网络 / 超时：本次跳过，下次视口（或会话恢复）再试。
        // （以前这里走 `Ok(Vec::new())` → `EmptyBody` → 永久记进 `failed`，
        // 断网一次之后整屏海报就再也不请求了。）
        ProviderError::Network(_) => FetchError::Transient {
            endpoint: endpoint.to_owned(),
        },
        ProviderError::Decode(_) => rejected(endpoint, RejectKind::Decode),
        ProviderError::InvalidResponse(_) => rejected(endpoint, RejectKind::InvalidResponse),
        ProviderError::Server { .. } => rejected(endpoint, RejectKind::Server),
        ProviderError::Tls(_) => rejected(endpoint, RejectKind::Tls),
        ProviderError::Credentials { .. } => rejected(endpoint, RejectKind::Credentials),
        ProviderError::Unsupported(_) => rejected(endpoint, RejectKind::Unsupported),
        // `ProviderError` 是 `#[non_exhaustive]`：新增变体在这里先按“本层不支持”
        // 的永久失败处理（不再静默当成空响应），需要不同语义（如可重试）时在
        // 上面加显式分支。
        _ => rejected(endpoint, RejectKind::Unsupported),
    }
}

/// 构造 [`FetchError::Rejected`] 并记一条 warn。
///
/// 日志与错误**只用静态分类**：provider 的 `Decode` / `Server` 等载荷是服务端
/// 给的文本，可能回显请求地址或令牌，既不进错误也不进日志。`endpoint` 必须是
/// [`nova_images::endpoint_of`] 的输出（`scheme://host/path`，无查询串）。
fn rejected(endpoint: &str, kind: RejectKind) -> FetchError {
    tracing::warn!(endpoint, kind = kind.as_str(), "图片请求无法完成（不重试）");
    FetchError::Rejected {
        endpoint: endpoint.to_owned(),
        kind,
    }
}

impl Fetcher for ProviderFetcher {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(self.download(url))
    }
}

impl std::fmt::Debug for ProviderFetcher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderFetcher")
            .field("online", &self.provider().is_some())
            .finish()
    }
}

/// 图片请求的来源（页面 / 首页行）。
///
/// 可见窗口按来源分别记录：同一来源刷新窗口时替换自己的集合，其它来源不受影响
/// （首页逐行上报，各库行的可见区间互不覆盖）。取消判定看所有来源的**并集**。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ImageScope {
    /// 首页 hero（背景图 + 海报兜底）。
    HomeHero,
    /// 首页横向行；`0` = 继续观看，`1` = 最近添加，`2 + n` = 第 n 个库行。
    HomeRow(usize),
    /// 媒体库网格。
    Library,
    /// 搜索页网格。
    Search,
    /// 详情页（背景图 + 海报）。
    Detail,
}

/// "已请求 / 已失败 / 当前可见"三份状态。
///
/// 逻辑全部与 tokio 无关，单独抽出来是为了能直接对"可见窗口 → 需要请求的键"
/// 做确定性测试（不需要 runtime / 数据库）。
#[derive(Default)]
struct RequestState {
    /// 已发起（在途或已完成）的键。
    started: HashSet<ImageKey>,
    /// 装载失败、不再重试的键。
    failed: HashSet<ImageKey>,
    /// 各来源最后一次上报的可见键。
    visible: HashMap<ImageScope, HashSet<ImageKey>>,
    /// 只被预取排队（尚未开始、也还没被可见窗口要）的键。
    ///
    /// `begin_window` 遇到这里的键会把它**升级**为可见窗口请求：预取只有 1 个名额，
    /// 如果可见键排在 100 个预取后面就会被队头阻塞（预取与可见窗口共用 `started`
    /// 标记，光看"已请求"无法区分优先级）。
    prefetched: HashSet<ImageKey>,
    /// 海报键已经降到哪一级图源（刮削海报永久失败后记 `Thumb` / `Backdrop`，
    /// `poster-thumb` 永久失败后记 `Backdrop`）。
    ///
    /// 这就是“这个键已经试过哪一级”的记录：之后的装载从这一级开始（[`ImageSpec::start_at`]），
    /// 不再回头重试已经永久失败的上级，也就不会上下来回循环。条目图源变了（刷新后
    /// 有了 `Primary`）或会话恢复时清掉。
    levels: HashMap<ImageKey, PosterSource>,
    /// 可重试失败（5xx / 429 / 网络 / 超时）的**按键**退避：键 → 排期。
    ///
    /// 只存内存：重启与 [`ImageService::clear_failures`]（会话恢复在线）时清掉。
    retries: HashMap<ImageKey, Retry>,
    /// 每个键**上一次请求**用的图源指纹（合成 URL + tag 的缓存键，加海报层级）。
    ///
    /// 刷新后条目的图源可能变了（之前没有 `Primary`、现在有了；或 `Thumb` 换了
    /// tag），而兜底图已经在屏幕上：`begin_window` 拿这份记录和“现在的 spec”比。
    /// 不变就不重发，变了才重新请求（见 `RequestState::source_changed`）。
    marks: HashMap<ImageKey, SpecMark>,
}

/// 一个图片请求的图源指纹。
#[derive(Clone, Debug, PartialEq, Eq)]
struct SpecMark {
    /// 合成 URL + 版本 tag 算出的缓存键（换图 / 换层级都会变）。
    cache_key: String,
    /// `Poster` 槽位的图源层级；非海报键为 `None`。
    poster: Option<PosterSource>,
}

impl SpecMark {
    fn of(spec: &ImageSpec) -> Self {
        Self {
            cache_key: cache_key(&spec.url, spec.tag.as_deref()),
            poster: spec.poster,
        }
    }

    /// 是不是兜底图（从别处借来的图，刷新后容易变）。
    ///
    /// 真海报 / 背景图 / 集缩略图的图源不会因为“兜底”而变化，逐帧去查库只会
    /// 白花一次 SQLite 读，所以只复核兜底图。
    fn is_fallback(&self) -> bool {
        matches!(
            self.poster,
            // 刮削海报也算：重新刮削后地址会变（第三方换了图 / 换了来源），
            // 已经在屏上的图要据此复核一次，否则会一直停在降级后的服务端图上。
            Some(PosterSource::Scraped | PosterSource::Thumb | PosterSource::Backdrop)
        )
    }
}

/// 一个键的可重试失败记录。
#[derive(Clone, Copy, Debug)]
struct Retry {
    /// 连续失败了几次（决定下一次等多久）。
    failures: u32,
    /// 这之前不再为这个键发请求。
    at: Instant,
}

/// 第 `failures` 次连续失败之后要等多久（`failures` 从 1 开始数）。
fn retry_delay(failures: u32) -> Duration {
    let index = usize::try_from(failures.saturating_sub(1)).unwrap_or(usize::MAX);
    RETRY_BACKOFF[index.min(RETRY_BACKOFF.len() - 1)]
}

/// 测试用：不复核图源的 `begin_window`（大部分用例只关心去重 / 取消本身）。
///
/// 复核（刷新后兜底图换真海报）由
/// `a_refreshed_primary_replaces_the_fallback_poster` 走真实请求链路验证。
#[cfg(test)]
fn begin_window_plain(
    state: &mut RequestState,
    scope: ImageScope,
    keys: &[ImageKey],
) -> Vec<ImageKey> {
    state.begin_window(scope, keys, &mut |_| None)
}

impl RequestState {
    /// 这个海报键当前从哪一级开始装载（没降过级时为 `None`）。
    fn poster_level(&self, key: &ImageKey) -> Option<PosterSource> {
        self.levels.get(key).copied()
    }

    /// 记下“这个键已经降到这一级”：之后的装载跳过已经永久失败的上级。
    fn note_poster_level(&mut self, key: &ImageKey, level: Option<PosterSource>) {
        match level {
            Some(level) => {
                self.levels.insert(key.clone(), level);
            }
            None => {
                self.levels.remove(key);
            }
        }
    }

    /// 释放某个来源的可见窗口（页面离屏 / 路由切走）。
    ///
    /// 只有**没有别的来源还在要**这些键时才解除"已请求"标记：首页 hero 与卡片可能
    /// 同键，详情页与搜索页也可能同时可见。解除标记后重新进入页面会重新上报，
    /// 按磁盘缓存装载（不重复下载）。返回真正被释放（不再受任何来源保护）的键。
    fn release(&mut self, scope: ImageScope) -> Vec<ImageKey> {
        let Some(keys) = self.visible.remove(&scope) else {
            return Vec::new();
        };
        let released: Vec<ImageKey> = keys
            .into_iter()
            .filter(|key| !self.is_wanted(key))
            .collect();
        for key in &released {
            self.forget_request(key);
        }
        released
    }

    /// 释放所有首页行的可见窗口（hero + 继续观看 / 最近添加 / 各库行）。
    fn release_home_rows(&mut self) -> Vec<ImageKey> {
        let scopes: Vec<ImageScope> = self
            .visible
            .keys()
            .copied()
            .filter(|scope| matches!(scope, ImageScope::HomeHero | ImageScope::HomeRow(_)))
            .collect();
        scopes
            .into_iter()
            .flat_map(|scope| self.release(scope))
            .collect()
    }
}

impl RequestState {
    /// 记录某个来源的可见窗口，返回其中**需要新发请求**的键（去重，保持顺序）。
    ///
    /// 已经在途 / 已装载 / 已失败 / 在退避窗口里的键不会重复请求；同一次上报里的
    /// 重复键只算一次（首页 hero 的背景图与海报是两张不同的图，这里的去重只是防御）。
    /// **只被预取排队的键会升级为可见窗口请求**：预取名额只有 1 个，可见键不能
    /// 排在预取队列后面（返回的 `fresh` 会交给可见窗口的 `load_window`）。
    ///
    /// 已经装载过的兜底图会拿 `current` 复核一次图源（刷新后条目可能有了真海报），
    /// 变了就清掉降级记忆并重新请求；其它键不会去查库（`current` 根本不被调用）。
    fn begin_window(
        &mut self,
        scope: ImageScope,
        keys: &[ImageKey],
        current: &mut dyn FnMut(&ImageKey) -> Option<SpecMark>,
    ) -> Vec<ImageKey> {
        let now = Instant::now();
        let mut wanted = HashSet::with_capacity(keys.len());
        let mut fresh = Vec::new();
        for key in keys {
            if !wanted.insert(key.clone()) {
                continue;
            }
            // 永久失败：这张图坏了。退避中：5xx / 网络错刚试过一次，窗口内不再重发。
            if self.failed.contains(key) || self.backing_off(key, now) {
                continue;
            }
            if self.started.insert(key.clone()) {
                fresh.push(key.clone());
            } else if self.source_changed(key, current) {
                // 兜底图已经在屏上，但条目图源变了（有了 `Primary` / 换了图）：
                // 清掉“已降到哪一级”的记忆，重新从最优图源请求一张。
                self.levels.remove(key);
                fresh.push(key.clone());
            } else if self.prefetched.remove(key) {
                // 之前只是预取排队（`started` 已置位）：升级为可见窗口请求，
                // `started` 不用再插一次，但必须真的 spawn 一个可见任务。
                fresh.push(key.clone());
            }
        }
        self.visible.insert(scope, wanted);
        fresh
    }

    /// 已经装载过的兜底图，图源是不是变了（对比上次请求时的指纹）。
    fn source_changed(
        &self,
        key: &ImageKey,
        current: &mut dyn FnMut(&ImageKey) -> Option<SpecMark>,
    ) -> bool {
        let Some(mark) = self.marks.get(key) else {
            return false;
        };
        if !mark.is_fallback() {
            return false;
        }
        match current(key) {
            Some(now) => now != *mark,
            // 条目现在没有可用的图（或读不到）：不重发，等下次上报 / 刮削落地。
            None => false,
        }
    }

    /// 这个键是否还在某个来源的可见窗口里。
    fn is_wanted(&self, key: &ImageKey) -> bool {
        self.visible.values().any(|keys| keys.contains(key))
    }

    /// 任务被取消（滚出视口、还没开始下载）。
    ///
    /// 只有确实没人再要它时才解除"已请求"标记，否则用户滚回来时这张图会永远
    /// 不再被请求。返回是否真的取消了。
    fn cancel_if_unwanted(&mut self, key: &ImageKey) -> bool {
        if self.is_wanted(key) {
            return false;
        }
        self.forget_request(key);
        true
    }

    /// 解除"已请求"标记（滚出视口 / 页面释放 / 预取作废）。
    ///
    /// 只清本次请求的去重状态；永久失败、降级层级与退避排期要留着，否则滚出
    /// 再滚回会让坏图 / 5xx 立刻重发。用户动作（解除匹配 / 重新自动匹配 /
    /// 恢复匹配）要的是彻底忘掉，见 [`Self::forget`]。
    fn forget_request(&mut self, key: &ImageKey) {
        self.started.remove(key);
        self.prefetched.remove(key);
        // 指纹跟着“已请求”走：重新请求时会重新记一份，留着旧的只会在下次去重时
        // 拿过期图源做比较。
        self.marks.remove(key);
    }

    /// 彻底忘掉这个键（用户动作：解除匹配 / 重新自动匹配 / 恢复匹配）。
    ///
    /// 除了"已请求"标记，还要清掉永久失败、降级层级与退避排期：否则一张图
    /// 永久失败后重新刮削到同一个键也不会被重新请求，降级过的键还会从旧层级
    /// 开始（“已经坏掉的上级”是上一次刮削的结论，重新匹配后不再成立）。
    fn forget(&mut self, key: &ImageKey) {
        self.forget_request(key);
        self.failed.remove(key);
        self.levels.remove(key);
        self.retries.remove(key);
    }

    /// 记下这次请求用的图源指纹（去重时拿它和“现在的 spec”比）。
    fn remember_spec(&mut self, key: &ImageKey, spec: &ImageSpec) {
        self.marks.insert(key.clone(), SpecMark::of(spec));
    }

    /// 这个键是否还在可重试失败的退避窗口里。
    fn backing_off(&self, key: &ImageKey, now: Instant) -> bool {
        self.retries.get(key).is_some_and(|retry| now < retry.at)
    }

    /// 记一次可重试失败：解除"已请求"标记，排下一次重试。
    ///
    /// 解除标记与排期在同一把锁里做（一次上报要么看到"已请求"，要么看到
    /// "在退避"），不会出现两者都看不到的缝让同一张图连发两次。
    fn note_retry(&mut self, key: &ImageKey, now: Instant) {
        let failures = self
            .retries
            .get(key)
            .map_or(0, |retry| retry.failures)
            .saturating_add(1);
        let wait = retry_delay(failures);
        self.started.remove(key);
        self.prefetched.remove(key);
        self.retries.insert(
            key.clone(),
            Retry {
                failures,
                at: now + wait,
            },
        );
        tracing::debug!(
            ?key,
            failures,
            wait_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
            "图片临时失败：按键退避，窗口内不再重发"
        );
    }
}

/// 一次装载的来源：可见窗口（可取消、走 `permits`）或预取（走独立名额、按代次作废）。
#[derive(Clone, Copy)]
enum SpawnMode {
    Window,
    Prefetch { epoch: u64 },
}

/// 图片装载服务：持有缓存、下载器、并发闸门与请求状态。
pub struct ImageService {
    cache: Arc<ImageCache>,
    fetcher: Arc<dyn Fetcher>,
    /// 可见窗口的下载名额。
    permits: Arc<Semaphore>,
    /// 预取专用名额（与 `permits` 分开，见 [`MAX_CONCURRENT_PREFETCH`]）。
    prefetch_permits: Arc<Semaphore>,
    /// 预取代次：离开首页时 +1，排队中、还没开始的预取发现代次变了就丢弃。
    prefetch_epoch: AtomicU64,
    requests: Mutex<RequestState>,
}

impl ImageService {
    /// 用磁盘缓存与下载器构造。
    pub fn new(cache: Arc<ImageCache>, fetcher: Arc<dyn Fetcher>) -> Self {
        Self {
            cache,
            fetcher,
            permits: Arc::new(Semaphore::new(MAX_CONCURRENT_DOWNLOADS)),
            prefetch_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_PREFETCH)),
            prefetch_epoch: AtomicU64::new(0),
            requests: Mutex::new(RequestState::default()),
        }
    }

    fn state(&self) -> MutexGuard<'_, RequestState> {
        lock(&self.requests)
    }

    /// 磁盘缓存。
    pub fn cache(&self) -> &Arc<ImageCache> {
        &self.cache
    }

    /// 某条目海报槽位**实际**在用哪一级图源（`primary` / `scraped` / `thumb` /
    /// `backdrop` / `none`）。
    ///
    /// 先按 [`visible_poster_source`] 算出静态选定的第一级，再查
    /// [`RequestState::levels`]：运行中永久失败降过级之后，这里报的是降级后的
    /// 那一级（调试通道 `items` / `info` 的 `poster_source`）。
    pub fn poster_source(&self, item: &MediaItem, scraped: bool) -> &'static str {
        let base = visible_poster_source(item, scraped);
        let key = if base == "scraped" {
            ImageKey::scraped_poster(item.id.as_str())
        } else {
            ImageKey::poster(item.id.as_str())
        };
        self.state()
            .poster_level(&key)
            .map_or(base, PosterSource::as_str)
    }

    /// 装载一张图。失败会被记录且不再重试。
    pub async fn load(&self, spec: &ImageSpec) -> Option<(ImageKey, DecodedImage)> {
        if self.state().failed.contains(&spec.key) {
            return None;
        }
        let spec = self.effective(spec);
        let permit = self.permits.acquire().await.ok()?;
        self.fill(&spec, permit).await
    }

    /// 这次装载实际从哪一级图源开始。
    ///
    /// 降级过的键（[`RequestState::levels`]）直接从已降到的那一级开始：已经永久
    /// 失败的上级不用再试一次（“每一级只请求一次”）。
    fn effective<'a>(&self, spec: &'a ImageSpec) -> Cow<'a, ImageSpec> {
        match self.state().poster_level(&spec.key) {
            Some(level) if spec.poster != Some(level) => Cow::Owned(spec.start_at(level)),
            _ => Cow::Borrowed(spec),
        }
    }

    /// 可见窗口里的装载：**拿到并发名额后**再确认一次仍然在视口内。
    ///
    /// 排队期间用户可能已经滑走（滚动的一致性保证），这时丢弃请求并解除标记，
    /// 以免快速滚动时把已经没人看的图一张张下载完。
    async fn load_window(&self, spec: &ImageSpec) -> Option<(ImageKey, DecodedImage)> {
        if self.state().failed.contains(&spec.key) {
            return None;
        }
        let spec = self.effective(spec);
        let permit = self.permits.acquire().await.ok()?;
        if self.state().cancel_if_unwanted(&spec.key) {
            return None;
        }
        self.fill(&spec, permit).await
    }

    /// 预取装载：先拿**预取专用**名额，拿到后再确认页面还在（代次没变）。
    ///
    /// 与 [`Self::load_window`] 的区别是名额池不同：即使 [`MAX_PREFETCH`] 个预取
    /// 全在排队，可见窗口的请求仍然能用满 [`MAX_CONCURRENT_DOWNLOADS`] 个名额。
    async fn load_prefetch(
        &self,
        spec: &ImageSpec,
        epoch: u64,
    ) -> Option<(ImageKey, DecodedImage)> {
        if self.state().failed.contains(&spec.key) {
            return None;
        }
        let permit = self.prefetch_permits.acquire().await.ok()?;
        if self.prefetch_epoch.load(Ordering::SeqCst) != epoch {
            // 排队期间已经离开首页：这张图不再需要，解除标记让下次进首页重新上报。
            self.state().forget_request(&spec.key);
            return None;
        }
        if !self.state().prefetched.contains(&spec.key) {
            // 排队期间已经被可见窗口升级（`begin_window` 已经把 `prefetched` 拿掉，
            // `started` 仍置位）：可见任务会负责这张图，预取直接退出。
            return None;
        }
        let loaded = self.effective(spec);
        let loaded = self.fill(&loaded, permit).await;
        // 预取结束（成功或失败）后都不再是"排队中的预取"了。
        self.state().prefetched.remove(&spec.key);
        loaded
    }

    /// 已持名额时的真实装载（单张图不会在 `load` 与 `fill` 之间被重复请求）。
    ///
    /// 永久失败时如果 spec 带下一级兜底（`poster-thumb` → `poster-backdrop`），
    /// 就换图源再试一次；两级都永久失败才算这个键坏了。降级只在**永久**失败时
    /// 发生：5xx / 网络错不是“这张图坏了”，交给同一个键的退避重试（见
    /// [`RETRY_BACKOFF`]），换图源只会多一次注定也失败的请求。
    async fn fill(
        &self,
        spec: &ImageSpec,
        permit: tokio::sync::SemaphorePermit<'_>,
    ) -> Option<(ImageKey, DecodedImage)> {
        let mut current = Cow::Borrowed(spec);
        loop {
            let request = ImageRequest::new(&current.url).with_max_width(current.width);
            let request = match current.tag.as_deref() {
                Some(tag) => request.with_tag(Some(tag)),
                None => request,
            };
            let outcome = self
                .cache
                .get_or_fetch(&request, self.fetcher.as_ref())
                .await;
            match outcome {
                Ok(image) => {
                    drop(permit);
                    // 这次拿到了：之前的退避阶梯从头算。
                    self.state().retries.remove(&spec.key);
                    return Some((spec.key.clone(), image));
                }
                // 临时失败（没有会话 / 网络 / 超时 / 5xx）：只是这次没联网，不是“这张图
                // 坏了”。解除已请求标记，下次进入视口（或会话恢复在线）还会重新尝试。
                Err(error) if is_retryable(&error) => {
                    drop(permit);
                    tracing::debug!(
                        endpoint = nova_images::endpoint_of(&spec.url),
                        %error,
                        "图片本次跳过：按键退避后重试"
                    );
                    self.state().note_retry(&spec.key, Instant::now());
                    return None;
                }
                // 这一级永久失败（4xx / 解码错 / provider 拒绝 / 空体）：兜底图源还有下一级就换一级
                // 再试，不要把整张卡片判死。
                Err(error) => {
                    let next = current.fallback().cloned();
                    let Some(next) = next else {
                        drop(permit);
                        tracing::warn!(
                            endpoint = nova_images::endpoint_of(&spec.url),
                            %error,
                            "图片装载失败（不重试）"
                        );
                        self.state().failed.insert(spec.key.clone());
                        return None;
                    };
                    tracing::debug!(
                        endpoint = nova_images::endpoint_of(&current.url),
                        source = ?current.poster,
                        %error,
                        "兜底图源永久失败，降到下一级"
                    );
                    self.state().note_poster_level(&spec.key, next.poster);
                    current = Cow::Owned(next);
                }
            }
        }
    }

    /// 清空永久失败记录，让之前失败的图重新可请求。
    ///
    /// 只在会话恢复在线时调用（`ui::Shell::apply_status`）：`failed` 的本意是
    /// “这张图坏了、不重试”，但它记不出“当时没有网络 / 没有权限”。不清理的话，
    /// 断网一次或重新登录之后，那些海报永远停在首字母占位。
    pub fn clear_failures(&self) {
        let mut state = self.state();
        let failed: Vec<ImageKey> = state.failed.drain().collect();
        // 兜底层级也一起清：那时记下的是“上级已经坏了”，会话恢复后要重新从
        // `Primary` / `Thumb` 开始试（也许之前只是权限不对）。
        state.levels.clear();
        // 退避排期同理：之前的 5xx 多半是会话 / 网络的问题，恢复在线后立刻重试
        // 才是用户预期的“海报回来了”。
        state.retries.clear();
        for key in &failed {
            // 连“已请求”标记一起解除：否则重新上报可见窗口时 `begin_window` 看到
            // `started` 已有标记，不会真的重发下载。
            state.started.remove(key);
            state.prefetched.remove(key);
        }
        if !failed.is_empty() {
            tracing::debug!(keys = failed.len(), "会话恢复在线，清空图片失败记录");
        }
    }

    /// 上报某个来源当前的可见窗口：新进入视口的键排进后台队列，成功时调用 `deliver`。
    ///
    /// 滚出视口且**尚未开始下载**的键会被丢弃（见 [`RequestState::cancel_if_unwanted`]），
    /// 因此在途任务数始终受并发闸门约束，快速滚动不会堆积几千个排队任务。
    ///
    /// 必须从已有 tokio runtime 的上下文调用（窗口模式在 UI 线程调用也安全，
    /// 只是 `spawn` 发生在后台 runtime 上）。
    pub fn request_window<F>(
        self: &Arc<Self>,
        local: &Arc<Local>,
        scope: ImageScope,
        keys: &[ImageKey],
        runtime: &Handle,
        deliver: F,
    ) where
        F: Fn(ImageKey, DecodedImage) + Send + Sync + 'static,
    {
        let fresh = {
            let mut state = self.state();
            // 担负“这个兜底图还是不是现在的图源”的复核：只在有兜底图需要复核时才
            // 真去查库（`source_changed` 先看指纹层级），普通海报不走这条路。
            let mut current =
                |key: &ImageKey| local.image_spec(key).map(|spec| SpecMark::of(&spec));
            state.begin_window(scope, keys, &mut current)
        };
        self.spawn(fresh, local, runtime, deliver, SpawnMode::Window);
    }

    /// 一次性预取（首屏预热）：不参与可见窗口，按 [`MAX_PREFETCH`] 截断。
    ///
    /// 预取不做"滚出视口就取消"：调用点发生在视图落地之前，这时还没有可见窗口
    /// 可以解释这批键。上限保证代价可控，剩余的图由视口上报补发。
    pub fn request_prefetch<F>(
        self: &Arc<Self>,
        local: &Arc<Local>,
        keys: Vec<ImageKey>,
        runtime: &Handle,
        deliver: F,
    ) where
        F: Fn(ImageKey, DecodedImage) + Send + Sync + 'static,
    {
        let mut seen = HashSet::new();
        let mut fresh = Vec::new();
        {
            let now = Instant::now();
            let mut state = self.state();
            for key in keys {
                if !seen.insert(key.clone())
                    || state.failed.contains(&key)
                    || state.backing_off(&key, now)
                {
                    continue;
                }
                if state.started.insert(key.clone()) {
                    state.prefetched.insert(key.clone());
                    fresh.push(key);
                }
                if fresh.len() >= MAX_PREFETCH {
                    break;
                }
            }
        }
        let epoch = self.prefetch_epoch.load(Ordering::SeqCst);
        self.spawn(
            fresh,
            local,
            runtime,
            deliver,
            SpawnMode::Prefetch { epoch },
        );
    }

    /// 作废所有还没开始的预取（离开首页时调用）。
    ///
    /// 已经在下载的那一张会正常完成（没法中途取消网络请求）；排队中的会在拿到
    /// 名额后发现代次变了，直接丢弃并解除"已请求"标记。
    pub fn cancel_prefetch(&self) {
        self.prefetch_epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// 释放一个来源的可见窗口（页面离屏 / 路由切走）。
    ///
    /// 释放后这些键不再出现在 [`Self::visible_keys`] 里，`ImageStore::trim` 不会再
    /// 把它们当保护对象；`cancel_if_unwanted` 也会丢弃还没开始的在途请求。
    pub fn release_scope(&self, scope: ImageScope) {
        let released = self.state().release(scope);
        if !released.is_empty() {
            tracing::debug!(?scope, keys = released.len(), "释放页面可见图片窗口");
        }
    }

    /// 释放所有首页行（hero + 继续观看 / 最近添加 / 各库行）的可见窗口。
    pub fn release_home_rows(&self) {
        let released = self.state().release_home_rows();
        if !released.is_empty() {
            tracing::debug!(keys = released.len(), "释放首页可见图片窗口");
        }
    }

    fn spawn<F>(
        self: &Arc<Self>,
        keys: Vec<ImageKey>,
        local: &Arc<Local>,
        runtime: &Handle,
        deliver: F,
        mode: SpawnMode,
    ) where
        F: Fn(ImageKey, DecodedImage) + Send + Sync + 'static,
    {
        let deliver: Arc<dyn Fn(ImageKey, DecodedImage) + Send + Sync> = Arc::new(deliver);
        for key in keys {
            let service = Arc::clone(self);
            let local = Arc::clone(local);
            let deliver = Arc::clone(&deliver);
            runtime.spawn(async move {
                match mode {
                    SpawnMode::Window => {
                        if service.state().cancel_if_unwanted(&key) {
                            return;
                        }
                        let Some(spec) = local.image_spec(&key) else {
                            // 条目暂时没有这张图（例如刚刷新还没写进缓存）：解除标记，
                            // 下次视图重建时可以再试一次。
                            service.state().forget_request(&key);
                            return;
                        };
                        // 记下这次的图源，供之后的去重复核（见 `begin_window`）。
                        service.state().remember_spec(&key, &spec);
                        if let Some((key, decoded)) = service.load_window(&spec).await {
                            deliver(key, decoded);
                        }
                    }
                    SpawnMode::Prefetch { epoch } => {
                        let Some(spec) = local.image_spec(&key) else {
                            service.state().forget_request(&key);
                            return;
                        };
                        service.state().remember_spec(&key, &spec);
                        if let Some((key, decoded)) = service.load_prefetch(&spec, epoch).await {
                            deliver(key, decoded);
                        }
                    }
                }
            });
        }
    }

    /// 是否已经为这个键发过请求。
    pub fn was_requested(&self, key: &ImageKey) -> bool {
        let state = self.state();
        state.started.contains(key) || state.failed.contains(key)
    }

    /// 当前所有来源可见窗口的并集（界面图片表做淘汰时用它保护在屏上的图）。
    pub fn visible_keys(&self) -> HashSet<ImageKey> {
        let state = self.state();
        state
            .visible
            .values()
            .flat_map(|keys| keys.iter().cloned())
            .collect()
    }

    /// 某个来源**当前**的可见窗口（不排序；来源没有上报过时为空）。
    ///
    /// 会话恢复要重排预取时用它：详情页只能重排「海报 / 背景图 + 屏幕上的那几集」，
    /// 不能拿整季的剧照（`DetailView::image_keys()`）去顶 `MAX_PREFETCH`。
    pub fn visible_scope(&self, scope: ImageScope) -> Vec<ImageKey> {
        let state = self.state();
        state
            .visible
            .get(&scope)
            .map(|keys| keys.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// 彻底忘掉这些键（解除匹配 / 重新自动匹配 / 恢复匹配时调用）。
    ///
    /// 除了“已请求”标记，还清掉永久失败、降级层级与退避排期，让重新刮削 / 换回
    /// 服务端图之后的同一个键能被重新请求，并从最优图源重新开始。
    pub fn forget(&self, keys: &[ImageKey]) {
        let mut state = self.state();
        for key in keys {
            state.forget(key);
        }
    }

    /// 测试用：上报一次可见窗口，**不 spawn 下载任务**，返回这次需要新发的键。
    ///
    /// 真正的 `request_window` 会去下载，键一旦失败就进 `failed`（`forget_request`
    /// 只清 `started`），断言“能重新装载”时会被失败态干扰。这里只走同一份
    /// [`RequestState::begin_window`]，用它模拟“界面已经为这些图发过请求”。
    /// 测试用：把所有退避窗口拨到现在（等价于“等够了”）。
    ///
    /// 退避的阶梯值另由 [`retry_delay`] 的单测盯住；这里只验证“窗口内不重发、
    /// 窗口过后重发一次”的语义，不引入真实等待。
    #[cfg(test)]
    pub(crate) fn expire_retries_for_test(&self) {
        let now = Instant::now();
        let mut state = self.state();
        for retry in state.retries.values_mut() {
            retry.at = now;
        }
    }

    #[cfg(test)]
    pub(crate) fn begin_window_for_test(
        &self,
        scope: ImageScope,
        keys: &[ImageKey],
    ) -> Vec<ImageKey> {
        begin_window_plain(&mut self.state(), scope, keys)
    }
}

impl std::fmt::Debug for ImageService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ImageService")
            .field("permits", &MAX_CONCURRENT_DOWNLOADS)
            .field("prefetch_permits", &MAX_CONCURRENT_PREFETCH)
            .field("started", &self.state().started.len())
            .field("failed", &self.state().failed.len())
            .finish_non_exhaustive()
    }
}

/// 解码结果 → `slint::Image`。**必须在 UI 线程调用**（纹理上传属于界面线程）。
pub fn image_from_decoded(decoded: &DecodedImage) -> Option<slint::Image> {
    use i_slint_core::graphics::{Rgba8Pixel, SharedPixelBuffer};

    if decoded.width == 0 || decoded.height == 0 {
        return None;
    }
    let expected = (decoded.width as usize)
        .checked_mul(decoded.height as usize)?
        .checked_mul(4)?;
    if decoded.rgba.len() != expected {
        tracing::warn!(
            width = decoded.width,
            height = decoded.height,
            bytes = decoded.rgba.len(),
            "解码结果长度与尺寸不一致，丢弃"
        );
        return None;
    }
    let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        &decoded.rgba,
        decoded.width,
        decoded.height,
    );
    Some(slint::Image::from_rgba8(buffer))
}

/// 缓存键（测试与诊断用）。
pub fn key_for(url: &str, tag: Option<&str>) -> String {
    cache_key(url, tag)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn provider_kind(kind: ImageKind) -> Option<ProviderImageKind> {
    match kind {
        ImageKind::Poster => Some(ProviderImageKind::Poster),
        ImageKind::Backdrop => Some(ProviderImageKind::Backdrop),
        // 集缩略图要的是条目自己的 Primary（集的 Primary 就是 16:9 剧照），
        // 只是换个宽度，所以 HTTP 端点仍是 `Images/Primary`；缓存隔离靠合成
        // URL 的 `thumb` 段与 `w=640`（见 [`synthetic_url`]）。
        ImageKind::Thumb => Some(ProviderImageKind::Poster),
        // 刮削图不是服务端图片，没有 provider 端点。
        ImageKind::Logo
        | ImageKind::ScrapedPoster
        | ImageKind::ScrapedBackdrop
        | ImageKind::ScrapedThumb => None,
    }
}

fn kind_segment(kind: ImageKind) -> Option<&'static str> {
    match kind {
        ImageKind::Poster => Some("poster"),
        ImageKind::Backdrop => Some("backdrop"),
        ImageKind::Thumb => Some("thumb"),
        // 刮削图片用 `nova-scrape://`（见 [`synthetic_scrape_url`]），不走这个分段表。
        ImageKind::Logo
        | ImageKind::ScrapedPoster
        | ImageKind::ScrapedBackdrop
        | ImageKind::ScrapedThumb => None,
    }
}

fn kind_from_segment(segment: &str) -> Option<(ImageKind, ProviderImageKind)> {
    match segment {
        "poster" => Some((ImageKind::Poster, ProviderImageKind::Poster)),
        "backdrop" => Some((ImageKind::Backdrop, ProviderImageKind::Backdrop)),
        "thumb" => Some((ImageKind::Thumb, ProviderImageKind::Poster)),
        // 海报兜底：界面键仍是海报，端点换成服务端的 `Thumb` / `Backdrop`。
        // 单独分段而不复用 `thumb` 是因为后者的端点是 `Images/Primary`（集剧照）。
        "poster-thumb" => Some((ImageKind::Poster, ProviderImageKind::Thumb)),
        "poster-backdrop" => Some((ImageKind::Poster, ProviderImageKind::Backdrop)),
        _ => None,
    }
}

/// 这次失败是否只是“暂时的”（可以重试），而不是“这张图坏了”。
///
/// 判据落在错误本身而不是下载器实现上：`ProviderFetcher` 与 `HttpFetcher` 都
/// 可能产生网络 / 5xx，把判据放在这里就不必让每个下载器各写一遍。
fn is_retryable(error: &ImageError) -> bool {
    match error {
        ImageError::Fetch(FetchError::Unavailable | FetchError::Transient { .. }) => true,
        ImageError::Fetch(FetchError::Transport { .. }) => true,
        ImageError::Fetch(FetchError::Http { status, .. }) => *status >= 500 || *status == 429,
        // 下载器明确拒绝（响应无法解析 / 凭证故障 / TLS 校验失败）：重试同一个请求
        // 不会变好，按永久失败处理——有下一级图源就换源。
        ImageError::Fetch(FetchError::Rejected { .. }) => false,
        _ => false,
    }
}

/// 构造仅在本进程内使用的合成 URL。
fn synthetic_url(item_id: &str, segment: &str, width: u32, tag: Option<&str>) -> Option<String> {
    let mut url = Url::parse(&format!("{URL_SCHEME}://{URL_HOST}/item")).ok()?;
    {
        let mut segments = url.path_segments_mut().ok()?;
        segments.push(item_id).push(segment);
    }
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("w", &width.to_string());
        if let Some(tag) = tag.filter(|tag| !tag.is_empty()) {
            query.append_pair("tag", tag);
        }
    }
    Some(url.into())
}

struct ParsedImage {
    item_id: String,
    provider_kind: ProviderImageKind,
    width: Option<u32>,
    tag: Option<String>,
}

fn parse_synthetic_url(url: &str) -> Option<ParsedImage> {
    let url = Url::parse(url).ok()?;
    if url.scheme() != URL_SCHEME {
        return None;
    }
    let segments: Vec<&str> = url.path_segments()?.collect();
    if segments.len() != 3 || segments[0] != "item" {
        return None;
    }
    let (_, provider_kind) = kind_from_segment(segments[2])?;
    let mut width = None;
    let mut tag = None;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "w" => width = value.parse().ok(),
            "tag" => tag = Some(value.into_owned()),
            _ => {}
        }
    }
    Some(ParsedImage {
        item_id: segments[1].to_owned(),
        provider_kind,
        width,
        tag,
    })
}

/// 构造刮削图片的合成 URL：`nova-scrape://image/<段>?u=<真实地址>&w=<宽度>`。
///
/// 真实地址放在查询串里（`query_pairs_mut` 会做百分号编码）：第三方地址经常带
/// 自己的查询串，直接拼进路径会把它截断。缓存键由整个合成 URL 决定，所以服务端图
/// 与刮削图不会互相顶替。
///
/// 路径里**不拼条目 id**：键只由内容（真实地址）、图片种类与宽度决定。这样
/// `scrape::purge` 能拿同一个函数从缓存行还原出全部缓存键，不用遍历条目 / 集
/// 反查 id；同一个真实地址被多个条目引用时也只落一份文件。
fn synthetic_scrape_url(kind: ImageKind, real_url: &str, width: u32) -> Option<String> {
    let segment = scrape_kind_segment(kind)?;
    let mut url = Url::parse(&format!("{SCRAPE_SCHEME}://{URL_HOST}/image")).ok()?;
    {
        let mut segments = url.path_segments_mut().ok()?;
        segments.push(segment);
    }
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("u", real_url);
        query.append_pair("w", &width.to_string());
    }
    Some(url.into())
}

/// 刮削图片的缓存键：与图片服务构造请求用的是同一个函数（见 [`ImageSpec::from_scrape`]）。
///
/// 清理（`scrape::purge`）必须走这里，不能拿真实地址直接 `cache_key`——那算出来是
/// 另一把钥匙，行删了文件还在。
pub(crate) fn scrape_cache_key(kind: ImageKind, real_url: &str, width: u32) -> Option<String> {
    synthetic_scrape_url(kind, real_url, width).map(|url| nova_images::cache_key(&url, None))
}

/// 刮削图片种类 → URL 分段。
fn scrape_kind_segment(kind: ImageKind) -> Option<&'static str> {
    match kind {
        ImageKind::ScrapedPoster => Some("scraped-poster"),
        ImageKind::ScrapedBackdrop => Some("scraped-backdrop"),
        ImageKind::ScrapedThumb => Some("scraped-thumb"),
        ImageKind::Poster | ImageKind::Backdrop | ImageKind::Thumb | ImageKind::Logo => None,
    }
}

/// 刮削图片合成 URL 的还原结果。
#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedScrape {
    /// 第三方给的真实地址。
    url: String,
}

/// 还原 [`synthetic_scrape_url`]；不是刮削 scheme 时返回 `None`。
fn parse_scrape_url(url: &str) -> Option<ParsedScrape> {
    let parsed = Url::parse(url).ok()?;
    if parsed.scheme() != SCRAPE_SCHEME {
        return None;
    }
    let segments: Vec<&str> = parsed.path_segments()?.collect();
    if segments.len() != 2 || segments[0] != "image" {
        return None;
    }
    let mut real_url = None;
    for (key, value) in parsed.query_pairs() {
        if key == "u" {
            real_url = Some(value.into_owned());
        }
    }
    // 只接受 https：`u=` 是第三方图片地址，http / data / file 等 scheme 一律拒绝
    // （远程下载器不该被一个合成 URL 带去访问非 TLS 资源）。
    let real = Url::parse(&real_url?).ok()?;
    (real.scheme() == "https").then_some(ParsedScrape { url: real.into() })
}

/// 是否刮削图片的合成地址（分流用）。
fn is_scrape_url(url: &str) -> bool {
    url.starts_with(SCRAPE_SCHEME)
}

/// 第三方图片下载器：**独立** `reqwest::Client`，只有 User-Agent，没有任何服务器头。
///
/// 复用 [`nova_images::HttpFetcher`] 的限大小 / 超时 / 错误口径，只多一步
/// “合成 URL → 真实地址”。
pub struct RemoteImageFetcher {
    client: Option<nova_images::HttpFetcher>,
}

impl RemoteImageFetcher {
    /// 建一个独立客户端（UA 取 `nova_scrape::USER_AGENT`，与刮削请求一致）。
    ///
    /// 客户端建不起来（证书库 / TLS 后端）时记一条 warn 并保持为 `None`：
    /// 之后每次请求都按临时失败处理，界面继续显示服务端数据。
    pub fn new() -> Self {
        let built = reqwest::Client::builder()
            .user_agent(nova_scrape::USER_AGENT)
            .timeout(nova_images::DEFAULT_TIMEOUT)
            .build();
        match built {
            Ok(client) => Self {
                client: Some(nova_images::HttpFetcher::new(client)),
            },
            Err(error) => {
                tracing::warn!(%error, "无法创建第三方图片客户端，本次跳过刮削图片");
                Self { client: None }
            }
        }
    }

    async fn download(&self, url: &str) -> Result<Vec<u8>, FetchError> {
        let endpoint = nova_images::endpoint_of(url);
        let Some(parsed) = parse_scrape_url(url) else {
            // 请求没发出去：不能返回空体（那会被当成“第三方 2xx 空响应”）。
            tracing::warn!(endpoint, "无法解析刮削图片请求，按失败处理");
            return Err(FetchError::Rejected {
                endpoint,
                kind: RejectKind::Unsupported,
            });
        };
        let real_endpoint = nova_images::endpoint_of(&parsed.url);
        let Some(client) = &self.client else {
            return Err(FetchError::Transient {
                endpoint: real_endpoint,
            });
        };
        client.fetch(&parsed.url).await
    }
}

impl Default for RemoteImageFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl Fetcher for RemoteImageFetcher {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(self.download(url))
    }
}

impl std::fmt::Debug for RemoteImageFetcher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RemoteImageFetcher")
            .field("available", &self.client.is_some())
            .finish()
    }
}

/// 按图片 scheme 分派的下载器：服务端走 provider，第三方走独立客户端。
pub struct RoutingFetcher {
    server: ProviderFetcher,
    remote: RemoteImageFetcher,
}

impl RoutingFetcher {
    /// 跟着 [`Local`] 的会话状态走（服务端图片）并自带第三方客户端。
    pub fn from_local(local: Arc<Local>) -> Self {
        Self {
            server: ProviderFetcher::from_local(local),
            remote: RemoteImageFetcher::new(),
        }
    }

    /// 测试 / 快照用固定 provider（第三方图片照旧走独立客户端）。
    pub fn new(provider: Option<Arc<dyn MediaProvider>>) -> Self {
        Self {
            server: ProviderFetcher::new(provider),
            remote: RemoteImageFetcher::new(),
        }
    }
}

impl Fetcher for RoutingFetcher {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            if is_scrape_url(url) {
                self.remote.fetch(url).await
            } else {
                self.server.fetch(url).await
            }
        })
    }
}

impl std::fmt::Debug for RoutingFetcher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RoutingFetcher")
            .field("server", &self.server)
            .field("remote", &self.remote)
            .finish()
    }
}

/// 从服务端图片地址（`.../Items/<id>/Images/<kind>...`）里取条目 id。
fn item_id_from_image_url(url: &str) -> Option<String> {
    let url = Url::parse(url).ok()?;
    let segments: Vec<&str> = url.path_segments()?.collect();
    let index = segments.iter().position(|segment| *segment == "Items")?;
    let id = segments.get(index + 1)?;
    if id.is_empty() {
        None
    } else {
        Some((*id).to_owned())
    }
}

/// 服务端图片地址里的版本 tag（查询串里的 `tag`）。
///
/// `ImageSet` 只给海报与背景图单独存了 tag；`Thumb` 端点的 tag 只在这个地址里
/// （见 `mapping::image_url`），海报兜底要用它拼缓存键（`sha256(url ‖ 0x00 ‖ tag)`）：
/// 不拿它，服务端换图后会永远命中旧文件。
fn tag_of_image_url(url: &str) -> Option<String> {
    let url = Url::parse(url).ok()?;
    url.query_pairs()
        .find(|(key, _)| key == "tag")
        .map(|(_, value)| value.into_owned())
        .filter(|tag| !tag.is_empty())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use nova_core::{
        AuthState, ImageSet, ItemId, Language, MediaItem, MediaKind, ProviderIds, ServerId,
        ServerInfo, ServerKind,
    };
    use nova_images::ImageCache;
    use nova_storage::Database;

    use super::*;

    /// 1×1 PNG：假下载器返回它，用来走通"下载 → 解码 → 落盘"。
    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x38,
        0x61, 0xa3, 0xf1, 0x1f, 0x00, 0x05, 0x28, 0x02, 0x2c, 0x27, 0xfa, 0x01, 0xdb, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    struct FakeFetcher {
        calls: AtomicUsize,
        fail: bool,
    }

    impl FakeFetcher {
        fn new(fail: bool) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                fail,
            }
        }
    }

    impl Fetcher for FakeFetcher {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if self.fail {
                    return Err(FetchError::Http {
                        status: 404,
                        endpoint: nova_images::endpoint_of(url),
                    });
                }
                Ok(PNG_1X1.to_vec())
            })
        }
    }

    /// 永远返回空字节的下载器：模拟“服务端 2xx，但响应体是空的”。
    struct EmptyFetcher;

    impl Fetcher for EmptyFetcher {
        fn fetch<'a>(&'a self, _url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move { Ok(Vec::new()) })
        }
    }

    /// 收集本线程 `tracing` 事件的最小 Subscriber（所有字段拼成文本）。
    ///
    /// 只为断言“provider 拒绝的日志里只有静态分类”而存在：`Decode` / `Server`
    /// 的载荷是服务端文本，可能回显请求地址或令牌。
    struct CaptureSubscriber(Arc<Mutex<Vec<String>>>);

    #[derive(Default)]
    struct FieldCollector(String);

    impl tracing::field::Visit for FieldCollector {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.0.push_str(field.name());
            self.0.push('=');
            self.0.push_str(value);
            self.0.push(';');
        }

        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.push_str(field.name());
            self.0.push('=');
            self.0.push_str(&format!("{value:?}"));
            self.0.push(';');
        }
    }

    impl tracing::Subscriber for CaptureSubscriber {
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let mut collector = FieldCollector::default();
            event.record(&mut collector);
            if let Ok(mut log) = self.0.lock() {
                log.push(collector.0);
            }
        }

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    /// 按合成 URL 的末段（`poster-thumb` / `poster-backdrop` …）决定成败的下载器。
    ///
    /// 记录每一次请求的段，用来断言“每一级只请求一次”。
    struct SegmentFetcher {
        failing: Vec<&'static str>,
        status: u16,
        /// 非 `None` 时失败段返回 [`FetchError::Rejected`]（provider 拒绝的静态分类），
        /// 而不是 HTTP 状态码。
        reject: Option<RejectKind>,
        calls: Mutex<Vec<String>>,
        /// 每次请求的完整合成 URL（断言“刮削图 / 服务端图走的是哪条客户端路径”用）。
        urls: Mutex<Vec<String>>,
    }

    impl SegmentFetcher {
        fn new(failing: &[&'static str]) -> Self {
            Self::with_status(404, failing)
        }

        /// 失败段返回指定状态码（退避测试用 5xx）。
        fn with_status(status: u16, failing: &[&'static str]) -> Self {
            Self {
                failing: failing.to_vec(),
                status,
                reject: None,
                calls: Mutex::new(Vec::new()),
                urls: Mutex::new(Vec::new()),
            }
        }

        /// 失败段返回 [`FetchError::Rejected`]（provider 的 Decode / Server 等）。
        fn rejecting(failing: &[&'static str], kind: RejectKind) -> Self {
            Self {
                reject: Some(kind),
                ..Self::new(failing)
            }
        }

        fn calls(&self) -> Vec<String> {
            lock(&self.calls).clone()
        }

        fn urls(&self) -> Vec<String> {
            lock(&self.urls).clone()
        }
    }

    impl Fetcher for SegmentFetcher {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move {
                let segment = Url::parse(url)
                    .ok()
                    .and_then(|url| {
                        url.path_segments()
                            .and_then(|mut segments| segments.nth(2).map(str::to_owned))
                    })
                    .unwrap_or_default();
                lock(&self.calls).push(segment.clone());
                lock(&self.urls).push(url.to_owned());
                if self.failing.contains(&segment.as_str()) {
                    if let Some(kind) = self.reject {
                        return Err(FetchError::Rejected {
                            endpoint: nova_images::endpoint_of(url),
                            kind,
                        });
                    }
                    return Err(FetchError::Http {
                        status: self.status,
                        endpoint: nova_images::endpoint_of(url),
                    });
                }
                Ok(PNG_1X1.to_vec())
            })
        }
    }

    /// 一个只带磁盘缓存的图片服务（不经过 `Local` / provider）。
    fn service_with(dir: &std::path::Path, fetcher: Arc<dyn Fetcher>) -> ImageService {
        let db = Arc::new(Database::open_in_memory().expect("内存库"));
        let cache = Arc::new(
            ImageCache::new(dir.join("images"), db, IMAGE_CACHE_BUDGET).expect("缓存目录"),
        );
        ImageService::new(cache, fetcher)
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("测试 runtime")
    }

    /// 只有 `Thumb` / `Backdrop` 的条目：`Thumb` 端点返回 404 时，同一个海报键要
    /// 降到 `poster-backdrop`，而不是把整张卡判死（修复前这里直接进 `failed`，
    /// 卡片永远停在首字母）。
    #[test]
    fn a_broken_fallback_thumb_falls_back_to_the_backdrop() {
        runtime().block_on(async {
            let dir = tempfile::tempdir().expect("临时目录");
            let fetcher = Arc::new(SegmentFetcher::new(&["poster-thumb"]));
            let service = service_with(dir.path(), fetcher.clone());
            let mut item = item_with_images(
                None,
                Some("http://host/Items/parent/Images/Backdrop?tag=btag"),
            );
            item.images.thumb = Some("http://host/Items/item-1/Images/Thumb?tag=ttag".to_owned());
            let spec = ImageSpec::from_key(&ImageKey::poster("item-1"), &item).expect("兜底海报");
            assert!(
                spec.url.contains("/poster-thumb?"),
                "只有 Thumb / Backdrop 的条目先试 Thumb：{spec:?}"
            );

            let loaded = service
                .load(&spec)
                .await
                .expect("Thumb 永久失败后应当降到 Backdrop");
            assert_eq!(loaded.0, ImageKey::poster("item-1"), "界面键仍是海报槽位");
            assert_eq!(
                fetcher.calls(),
                vec!["poster-thumb".to_owned(), "poster-backdrop".to_owned()],
                "先试 Thumb，404 后降到 Backdrop，每级只请求一次"
            );

            // 降级成功后不再重发：再要一次命中 Backdrop 的磁盘缓存。
            assert!(service.load(&spec).await.is_some());
            assert_eq!(fetcher.calls().len(), 2, "成功之后不应再请求任何一级");
        });
    }

    /// 两级都 404：卡片回到首字母，两级各只请求一次。
    #[test]
    fn a_broken_thumb_and_backdrop_leave_only_the_initials() {
        runtime().block_on(async {
            let dir = tempfile::tempdir().expect("临时目录");
            let fetcher = Arc::new(SegmentFetcher::new(&["poster-thumb", "poster-backdrop"]));
            let service = service_with(dir.path(), fetcher.clone());
            let mut item = item_with_images(
                None,
                Some("http://host/Items/parent/Images/Backdrop?tag=btag"),
            );
            item.images.thumb = Some("http://host/Items/item-1/Images/Thumb?tag=ttag".to_owned());
            let spec = ImageSpec::from_key(&ImageKey::poster("item-1"), &item).expect("兜底海报");

            assert!(service.load(&spec).await.is_none(), "两级都坏：显示首字母");
            assert_eq!(
                fetcher.calls(),
                vec!["poster-thumb".to_owned(), "poster-backdrop".to_owned()],
                "两级各试一次"
            );
            assert!(service.load(&spec).await.is_none());
            assert_eq!(
                fetcher.calls().len(),
                2,
                "两级都失败后不再重试（每一级只请求一次）"
            );
        });
    }

    /// 只有这种条目才会走刮削海报：服务端没有 `Primary`，但有 `Thumb` 与 `Backdrop`。
    fn scraped_fallback_item() -> MediaItem {
        let mut item = item_with_images(
            None,
            Some("http://host/Items/parent/Images/Backdrop?tag=btag"),
        );
        item.images.thumb = Some("http://host/Items/item-1/Images/Thumb?tag=ttag".to_owned());
        item
    }

    /// 刮削海报的待装载请求（第三方地址）。
    fn scraped_poster_spec(item: &MediaItem) -> ImageSpec {
        ImageSpec::from_scrape(
            &ImageKey::scraped_poster("item-1"),
            "https://img.invalid/poster.jpg",
            POSTER_WIDTH,
        )
        .expect("刮削海报请求")
        .with_server_poster_fallbacks(item)
    }

    /// 刮削海报 404：同一界面键降到服务端 `Thumb`，不能停在首字母。
    #[test]
    fn a_broken_scraped_poster_falls_back_to_the_server_thumb() {
        runtime().block_on(async {
            let dir = tempfile::tempdir().expect("临时目录");
            // 刮削图的合成 URL 没有第三段（末段是 `scraped-poster`），所以""就是
            // 刮削请求的段名，`poster-thumb` / `poster-backdrop` 是服务端兜图层。
            let fetcher = Arc::new(SegmentFetcher::new(&[""]));
            let service = service_with(dir.path(), fetcher.clone());
            let spec = scraped_poster_spec(&scraped_fallback_item());

            let loaded = service
                .load(&spec)
                .await
                .expect("刮削图永久失败后应当降到服务端 Thumb");
            assert_eq!(loaded.0, ImageKey::scraped_poster("item-1"), "界面键不换");
            assert_eq!(
                fetcher.calls(),
                vec!["".to_owned(), "poster-thumb".to_owned()],
                "刮削 404 后降到 Thumb：每一级只请求一次"
            );
            // 降级后的请求必须走服务端的合成地址（`RoutingFetcher` 据此交给带令牌的
            // `ProviderFetcher`），不能拿刮削那个无令牌的客户端去请求服务端图。
            let urls = fetcher.urls();
            assert!(
                urls[0].starts_with("nova-scrape://") && urls[1].starts_with("nova-image://"),
                "刮削图走独立客户端，降级后的服务端图必须换 provider：{urls:?}"
            );

            // 降级成功后不再重发（服务端 Thumb 的磁盘缓存直接命中）。
            assert!(service.load(&spec).await.is_some());
            assert_eq!(fetcher.calls().len(), 2, "成功之后不应再请求任何一级");
        });
    }

    /// 重新自动匹配 / 恢复匹配时界面会 `forget` 这个键：降级记忆、永久失败与
    /// 退避排期都要一起清掉，重新从刮削海报那一级开始请求。
    ///
    /// 修复前 `forget` 只清 `started` / `marks`：`levels` 留着 `Thumb`，再装载时
    /// 直接从降级后的那一级开始，用户点了「重新自动匹配」也看不到新刮削的海报。
    #[test]
    fn forget_restarts_a_downgraded_scraped_poster_from_the_scraped_level() {
        runtime().block_on(async {
            let dir = tempfile::tempdir().expect("临时目录");
            let fetcher = Arc::new(SegmentFetcher::new(&[""]));
            let service = service_with(dir.path(), fetcher.clone());
            let spec = scraped_poster_spec(&scraped_fallback_item());
            let key = spec.key.clone();

            assert!(service.load(&spec).await.is_some());
            assert_eq!(
                fetcher.calls(),
                vec!["".to_owned(), "poster-thumb".to_owned()],
                "前提：刮削海报 404 后降到 Thumb"
            );

            // 模拟「重新自动匹配」：界面把已装载的键从图片表里淘汰，再上报同一键。
            service.forget(std::slice::from_ref(&key));
            let loaded = service.load(&spec).await.expect("forget 后要能重新装载");
            assert_eq!(loaded.0, key);
            assert_eq!(
                fetcher.calls(),
                vec!["".to_owned(), "poster-thumb".to_owned(), "".to_owned()],
                "forget 后必须回到刮削海报那一级重新请求，而不是接着用降级后的 Thumb"
            );
        });
    }

    /// `forget` 也要清掉永久失败与退避排期，否则同一键在用户动作之后仍然不会重发。
    #[test]
    fn forget_clears_permanent_failure_and_retry_backoff() {
        runtime().block_on(async {
            let dir = tempfile::tempdir().expect("临时目录");
            let fetcher = Arc::new(FakeFetcher::new(true));
            let service = service_with(dir.path(), fetcher.clone());
            let spec =
                ImageSpec::new("item-1", ImageKind::Poster, POSTER_WIDTH, None).expect("请求");

            assert!(service.load(&spec).await.is_none());
            assert!(service.was_requested(&spec.key), "404 属于永久失败");
            service.forget(std::slice::from_ref(&spec.key));
            assert!(!service.was_requested(&spec.key), "forget 要清掉永久失败");
            assert!(service.load(&spec).await.is_none());
            assert_eq!(
                fetcher.calls.load(Ordering::SeqCst),
                2,
                "清掉 failed 之后要真的重新请求一次"
            );

            // 退避排期同理：清掉之后不在窗口内，下一次上报立刻就能发。
            let key = ImageKey::poster("item-2");
            let now = Instant::now();
            service.state().note_retry(&key, now);
            assert!(service.state().backing_off(&key, now), "前提：刚排了退避");
            service.forget(std::slice::from_ref(&key));
            assert!(
                !service.state().backing_off(&key, Instant::now()),
                "forget 要清掉退避排期"
            );
        });
    }

    /// 刮削海报与 `Thumb` 都 404：降到服务端 `Backdrop`。
    #[test]
    fn a_broken_scraped_poster_and_thumb_fall_back_to_the_backdrop() {
        runtime().block_on(async {
            let dir = tempfile::tempdir().expect("临时目录");
            let fetcher = Arc::new(SegmentFetcher::new(&["", "poster-thumb"]));
            let service = service_with(dir.path(), fetcher.clone());
            let spec = scraped_poster_spec(&scraped_fallback_item());

            let loaded = service
                .load(&spec)
                .await
                .expect("三级链里 Backdrop 还在：应当出图");
            assert_eq!(loaded.0, ImageKey::scraped_poster("item-1"));
            assert_eq!(
                fetcher.calls(),
                vec![
                    "".to_owned(),
                    "poster-thumb".to_owned(),
                    "poster-backdrop".to_owned()
                ],
                "刮削 → Thumb → Backdrop，每级各一次"
            );
        });
    }

    /// 三级全坏：卡片回到首字母，且每一级只请求一次。
    #[test]
    fn a_dead_scraped_poster_leaves_only_the_initials() {
        runtime().block_on(async {
            let dir = tempfile::tempdir().expect("临时目录");
            let fetcher = Arc::new(SegmentFetcher::new(&[
                "",
                "poster-thumb",
                "poster-backdrop",
            ]));
            let service = service_with(dir.path(), fetcher.clone());
            let spec = scraped_poster_spec(&scraped_fallback_item());

            assert!(service.load(&spec).await.is_none(), "三级都坏：显示首字母");
            assert_eq!(fetcher.calls().len(), 3, "三级各试一次");
            assert!(service.load(&spec).await.is_none());
            assert_eq!(
                fetcher.calls().len(),
                3,
                "三级都失败后不再重试（每一级只请求一次）"
            );
        });
    }

    /// 调试通道的 `poster_source` 与真正的取图顺序同口径（兜底层级也算“有图”）。
    #[test]
    fn the_visible_poster_source_follows_the_fallback_chain() {
        let mut item = item_with_images(Some("http://host/Items/item-1/Images/Primary"), None);
        assert_eq!(visible_poster_source(&item, true), "primary");
        assert_eq!(visible_poster_source(&item, false), "primary");

        item.images.poster = None;
        assert_eq!(visible_poster_source(&item, true), "scraped");
        item.images.thumb = Some("http://host/Items/item-1/Images/Thumb".to_owned());
        assert_eq!(visible_poster_source(&item, false), "thumb");

        item.images.thumb = None;
        item.images.backdrop = Some("http://host/Items/parent/Images/Backdrop".to_owned());
        assert_eq!(visible_poster_source(&item, false), "backdrop");

        item.images.backdrop = None;
        assert_eq!(visible_poster_source(&item, false), "none");
        // 空串 / 空白按“没有”算（服务端偶尔给空串）。
        item.images.poster = Some("   ".to_owned());
        assert_eq!(visible_poster_source(&item, true), "scraped");
    }

    /// 刮削海报之后的每一级都必须是 `nova-image://` + `ImageOrigin::Server`：
    /// `RoutingFetcher` 只有这一点才能把它交给 `ProviderFetcher`（带会话令牌），
    /// 刮削那个独立客户端（只有 UA）绝不能被用来请求服务端图。
    #[test]
    fn the_scraped_fallback_chain_stays_on_the_provider_route() {
        let spec = scraped_poster_spec(&scraped_fallback_item());
        assert_eq!(spec.origin, ImageOrigin::Remote);
        assert!(is_scrape_url(&spec.url));
        assert_eq!(spec.poster, Some(PosterSource::Scraped));

        let thumb = spec.fallback().expect("刮削图挂了要降到服务端 Thumb");
        assert_eq!(thumb.key, spec.key, "界面键不换（同一张海报槽位）");
        assert_eq!(thumb.origin, ImageOrigin::Server(ProviderImageKind::Thumb));
        assert_eq!(thumb.poster, Some(PosterSource::Thumb));
        assert_eq!(thumb.width, THUMB_WIDTH);
        assert!(!is_scrape_url(&thumb.url), "服务端图不能走刮削地址");
        assert!(
            parse_synthetic_url(&thumb.url).is_some(),
            "只有服务端分支能解析（= 只有它会带令牌）：{thumb:?}"
        );

        let backdrop = thumb.fallback().expect("Thumb 也挂了要降到 Backdrop");
        assert_eq!(backdrop.key, spec.key);
        assert_eq!(
            backdrop.origin,
            ImageOrigin::Server(ProviderImageKind::Backdrop)
        );
        assert_eq!(backdrop.poster, Some(PosterSource::Backdrop));
        assert!(!is_scrape_url(&backdrop.url));
        assert!(backdrop.fallback().is_none(), "链到 Backdrop 为止");
    }

    /// 退避阶梯：30s → 2min → 10min 封顶（不是无限等待，也不会一次失败就封顶）。
    #[test]
    fn retry_delay_climbs_from_thirty_seconds_to_a_ten_minute_cap() {
        assert_eq!(retry_delay(1), Duration::from_secs(30));
        assert_eq!(retry_delay(2), Duration::from_secs(120));
        assert_eq!(retry_delay(3), Duration::from_secs(600));
        assert_eq!(retry_delay(99), Duration::from_secs(600), "之后一律封顶");
    }

    /// 等到下载器收到 `want` 次请求（轮询，不用固定 sleep）。
    async fn wait_for_calls(fetcher: &SegmentFetcher, want: usize) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while fetcher.calls().len() < want {
            assert!(
                std::time::Instant::now() < deadline,
                "5 秒内没等到 {want} 次请求：{:?}",
                fetcher.calls()
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// 5xx（这里 526）属于可重试失败，但不能每次滚动都重发：同一个键在退避窗口内
    /// 反复进入视口只发 1 次请求，窗口过后再发 1 次。
    ///
    /// 修复前没有退避：临时失败只清已请求标记，下一次上报立刻又发，
    /// 快速滚动时服务端会被同一个 5xx 键连撞好几下（Cloudflare 的 526 越撞越久）。
    #[test]
    fn a_526_is_requested_once_per_backoff_window() {
        let runtime = runtime();
        runtime.block_on(async {
            let dir = tempfile::tempdir().expect("临时目录");
            let local = local_with_items(dir.path(), &["m1".to_owned()]);
            let fetcher = Arc::new(SegmentFetcher::with_status(526, &["poster"]));
            let service = Arc::new(ImageService::new(
                Arc::clone(&local.image_cache),
                fetcher.clone() as Arc<dyn Fetcher>,
            ));
            let handle = runtime.handle().clone();
            let key = ImageKey::poster("m1");
            let window = std::slice::from_ref(&key);

            service.request_window(&local, ImageScope::Library, window, &handle, |_, _| {});
            wait_for_calls(&fetcher, 1).await;
            assert!(
                !service.was_requested(&key),
                "526 是可重试失败，不能记成永久 failed"
            );

            // 反复进入视口（快速滚动）：退避窗口内一张都不重发。
            for _ in 0..5 {
                service.request_window(&local, ImageScope::Library, window, &handle, |_, _| {});
            }
            let resent = tokio::time::timeout(std::time::Duration::from_millis(200), async {
                loop {
                    if fetcher.calls().len() > 1 {
                        return;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await;
            assert!(
                resent.is_err(),
                "退避窗口内不应重发，实际请求了 {:?}",
                fetcher.calls()
            );

            // 窗口过后（这里直接把排期拨到点）：只再发一次。
            service.expire_retries_for_test();
            service.request_window(&local, ImageScope::Library, window, &handle, |_, _| {});
            wait_for_calls(&fetcher, 2).await;
            assert_eq!(fetcher.calls(), vec!["poster".to_owned(); 2]);
        });
    }

    fn item_with_images(poster: Option<&str>, backdrop: Option<&str>) -> MediaItem {
        MediaItem {
            parent_index_number: None,
            id: ItemId::new("item-1"),
            kind: MediaKind::Episode,
            title: "Pilot".to_owned(),
            sort_title: "Pilot".to_owned(),
            original_title: None,
            year: None,
            overview: None,
            genres: Vec::new(),
            runtime: None,
            parent_id: None,
            index_number: None,
            index_number_end: None,
            child_count: None,
            images: ImageSet {
                poster: poster.map(str::to_owned),
                backdrop: backdrop.map(str::to_owned),
                logo: None,
                thumb: None,
                poster_tag: Some("ptag".to_owned()),
                backdrop_tag: Some("btag".to_owned()),
            },
            user_data: nova_core::UserData::default(),
            provider_ids: ProviderIds::default(),
            date_created: None,
        }
    }

    #[test]
    fn synthetic_url_roundtrips_item_kind_width_and_tag() {
        let spec = ImageSpec::new(
            "abc",
            ImageKind::Poster,
            POSTER_WIDTH,
            Some("t1".to_owned()),
        )
        .expect("海报请求");
        assert!(spec.url.starts_with("nova-image://image/item/abc/poster"));
        let parsed = parse_synthetic_url(&spec.url).expect("应可解析");
        assert_eq!(parsed.item_id, "abc");
        assert_eq!(parsed.provider_kind, ProviderImageKind::Poster);
        assert_eq!(parsed.width, Some(POSTER_WIDTH));
        assert_eq!(parsed.tag.as_deref(), Some("t1"));
    }

    #[test]
    fn unknown_scheme_is_rejected() {
        assert!(parse_synthetic_url("https://host/Items/1/Images/Primary").is_none());
    }

    #[test]
    fn spec_uses_parent_item_for_backdrop_and_carries_tags() {
        let item = item_with_images(
            Some("http://host/Items/own/Images/Primary?tag=ptag"),
            Some("http://host/Items/parent/Images/Backdrop?tag=btag"),
        );
        let poster = ImageSpec::from_key(&ImageKey::poster("item-1"), &item).expect("海报");
        assert_eq!(poster.item_id, "own");
        assert_eq!(poster.tag.as_deref(), Some("ptag"));
        assert_eq!(poster.width, POSTER_WIDTH);

        let backdrop = ImageSpec::from_key(&ImageKey::backdrop("item-1"), &item).expect("背景图");
        assert_eq!(
            backdrop.key,
            ImageKey::backdrop("item-1"),
            "界面键必须是原始条目"
        );
        assert_eq!(backdrop.item_id, "parent");
        assert_eq!(backdrop.tag.as_deref(), Some("btag"));
        assert_eq!(backdrop.width, BACKDROP_WIDTH);
    }

    #[test]
    fn missing_images_are_not_requested() {
        let item = item_with_images(None, None);
        assert!(ImageSpec::from_key(&ImageKey::poster("item-1"), &item).is_none());
        assert!(ImageSpec::from_key(&ImageKey::backdrop("item-1"), &item).is_none());
    }

    /// 集缩略图：图源是**这一集自己的 Primary**（集的 Primary 就是 16:9 剧照），
    /// 按 [`THUMB_WIDTH`] 请求，tag 跟海报同一个。
    #[test]
    fn thumb_spec_uses_the_own_primary_at_thumb_width() {
        let item = item_with_images(
            Some("http://host/Items/own/Images/Primary?tag=ptag"),
            Some("http://host/Items/parent/Images/Backdrop?tag=btag"),
        );
        let thumb = ImageSpec::from_key(&ImageKey::thumb("item-1"), &item).expect("集缩略图");
        assert_eq!(thumb.key, ImageKey::thumb("item-1"), "界面键必须是集自身");
        assert_eq!(thumb.item_id, "own");
        assert_eq!(thumb.tag.as_deref(), Some("ptag"));
        assert_eq!(thumb.width, THUMB_WIDTH);
        // 合成 URL 里的宽度就是 provider 真正要裁剪到的宽度。
        let parsed = parse_synthetic_url(&thumb.url).expect("应可解析");
        assert_eq!(parsed.item_id, "own");
        assert_eq!(
            parsed.provider_kind,
            ProviderImageKind::Poster,
            "端点仍是 Images/Primary，只是宽度更小"
        );
        assert_eq!(parsed.width, Some(THUMB_WIDTH));
        assert_eq!(parsed.tag.as_deref(), Some("ptag"));
    }

    /// 没有 Primary 就不发请求（界面不显示缩略图）：不借父条目的图，也不拿
    /// `poster_tag` 去猜服务端 `Thumb` 图的版本。
    #[test]
    fn thumb_without_a_primary_is_not_requested() {
        let mut item = item_with_images(
            None,
            Some("http://host/Items/parent/Images/Backdrop?tag=btag"),
        );
        item.images.thumb = Some("http://host/Items/own/Images/Thumb?tag=ttag".to_owned());
        assert!(ImageSpec::from_key(&ImageKey::thumb("item-1"), &item).is_none());
    }

    /// 没有 Primary 的竖版卡：用服务端 `Thumb`（该条目自己的 16:9 图）兜底。
    ///
    /// 界面键仍是海报键（槽位要的是"一张海报"），缓存键里的版本 tag 必须取自
    /// `Thumb` 地址本身——拿 `poster_tag` 去拼会在换图后命中旧图。
    #[test]
    fn poster_without_a_primary_falls_back_to_the_server_thumb() {
        let mut item = item_with_images(
            None,
            Some("http://host/Items/parent/Images/Backdrop?tag=btag"),
        );
        item.images.thumb = Some("http://host/Items/item-1/Images/Thumb?tag=ttag".to_owned());

        let spec = ImageSpec::from_key(&ImageKey::poster("item-1"), &item).expect("兜底海报");
        assert_eq!(spec.key, ImageKey::poster("item-1"), "界面键仍是海报槽位");
        assert_eq!(spec.item_id, "item-1", "Thumb 属于条目自己");
        assert_eq!(spec.width, THUMB_WIDTH, "16:9 兜底图按缩略图宽度请求");
        assert_eq!(
            spec.tag.as_deref(),
            Some("ttag"),
            "版本 tag 取自 Thumb 地址，不是 poster_tag"
        );
        let parsed = parse_synthetic_url(&spec.url).expect("应可解析");
        assert_eq!(
            parsed.provider_kind,
            ProviderImageKind::Thumb,
            "请求端点是 Images/Thumb：没有 Primary 时去要 Primary 必然 404"
        );
        assert_eq!(parsed.width, Some(THUMB_WIDTH));
        assert_eq!(parsed.tag.as_deref(), Some("ttag"));
    }

    /// 没有 Primary、也没有 Thumb：用服务端 `Backdrop` 兜底（可能是父条目的）。
    #[test]
    fn poster_without_a_primary_or_thumb_falls_back_to_the_backdrop() {
        let item = item_with_images(
            None,
            Some("http://host/Items/parent/Images/Backdrop?tag=btag"),
        );

        let spec = ImageSpec::from_key(&ImageKey::poster("item-1"), &item).expect("兜底海报");
        assert_eq!(spec.key, ImageKey::poster("item-1"));
        assert_eq!(spec.item_id, "parent", "背景图可能属于父条目");
        assert_eq!(spec.width, THUMB_WIDTH);
        assert_eq!(spec.tag.as_deref(), Some("btag"));
        let parsed = parse_synthetic_url(&spec.url).expect("应可解析");
        assert_eq!(parsed.provider_kind, ProviderImageKind::Backdrop);
        assert_eq!(parsed.tag.as_deref(), Some("btag"));
    }

    /// 有 Primary 时兜底不生效（Thumb / Backdrop 都不能顶替真海报）。
    #[test]
    fn poster_with_a_primary_is_not_replaced_by_a_fallback() {
        let mut item = item_with_images(
            Some("http://host/Items/item-1/Images/Primary?tag=ptag"),
            Some("http://host/Items/parent/Images/Backdrop?tag=btag"),
        );
        item.images.thumb = Some("http://host/Items/item-1/Images/Thumb?tag=ttag".to_owned());

        let spec = ImageSpec::from_key(&ImageKey::poster("item-1"), &item).expect("海报");
        assert_eq!(spec.item_id, "item-1");
        assert_eq!(spec.width, POSTER_WIDTH);
        assert_eq!(spec.tag.as_deref(), Some("ptag"));
        let parsed = parse_synthetic_url(&spec.url).expect("应可解析");
        assert_eq!(parsed.provider_kind, ProviderImageKind::Poster);
    }

    /// 三种图都没有（或只有空串）：不发请求，界面留首字母占位。
    #[test]
    fn poster_without_any_image_is_not_requested() {
        let item = item_with_images(None, None);
        assert!(ImageSpec::from_key(&ImageKey::poster("item-1"), &item).is_none());

        // 服务端偶尔给空串：按"没有"处理，不去请求一个必然 404 的海报。
        let mut blank = item_with_images(Some(""), Some(""));
        blank.images.thumb = Some(String::new());
        assert!(ImageSpec::from_key(&ImageKey::poster("item-1"), &blank).is_none());
    }

    /// 合成 URL 的 `thumb` 段能往返：解析回来必须还是 `ImageKind::Thumb`。
    #[test]
    fn thumb_segment_roundtrips() {
        assert_eq!(
            kind_from_segment("thumb"),
            Some((ImageKind::Thumb, ProviderImageKind::Poster))
        );
        let spec = ImageSpec::new("abc", ImageKind::Thumb, THUMB_WIDTH, Some("t1".to_owned()))
            .expect("集缩略图请求");
        assert!(spec.url.starts_with("nova-image://image/item/abc/thumb"));
        let parsed = parse_synthetic_url(&spec.url).expect("应可解析");
        assert_eq!(parsed.item_id, "abc");
        assert_eq!(parsed.provider_kind, ProviderImageKind::Poster);
        assert_eq!(parsed.width, Some(THUMB_WIDTH));
        assert_eq!(parsed.tag.as_deref(), Some("t1"));
    }

    /// 同一张 Primary 按海报宽度 / 缩略图宽度各取一次：合成 URL、缓存键、磁盘文件名
    /// 都必须分开（否则选集面板会拿 300 宽的海报顶缩略图，或反过来）。
    #[test]
    fn thumb_and_poster_cache_separately() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("测试 runtime");
        runtime.block_on(async {
            let dir = tempfile::tempdir().expect("临时目录");
            let db = Arc::new(Database::open_in_memory().expect("内存库"));
            let cache = Arc::new(
                ImageCache::new(
                    dir.path().join("images"),
                    Arc::clone(&db),
                    IMAGE_CACHE_BUDGET,
                )
                .expect("缓存目录"),
            );
            let fetcher = Arc::new(FakeFetcher::new(false));
            let service = ImageService::new(Arc::clone(&cache), fetcher.clone());
            let item =
                item_with_images(Some("http://host/Items/own/Images/Primary?tag=ptag"), None);
            let poster = ImageSpec::from_key(&ImageKey::poster("item-1"), &item).expect("海报");
            let thumb = ImageSpec::from_key(&ImageKey::thumb("item-1"), &item).expect("集缩略图");

            assert_ne!(poster.url, thumb.url, "宽度不同 → 合成 URL 必须不同");
            let poster_key = cache_key(&poster.url, poster.tag.as_deref());
            let thumb_key = cache_key(&thumb.url, thumb.tag.as_deref());
            assert_ne!(poster_key, thumb_key, "缓存键不能撞");
            assert_ne!(
                cache.path_for(&poster_key),
                cache.path_for(&thumb_key),
                "磁盘文件名不能撞"
            );

            service.load(&poster).await.expect("装载海报");
            service.load(&thumb).await.expect("装载缩略图");
            assert_eq!(fetcher.calls.load(Ordering::SeqCst), 2, "两张图各下一次");
            assert!(cache.path_for(&poster_key).is_file(), "海报落盘");
            assert!(cache.path_for(&thumb_key).is_file(), "缩略图单独落盘");

            // 再要一次缩略图：命中它自己那份磁盘缓存，不会被海报顶替，也不重下。
            let again = service.load(&thumb).await.expect("应能命中缓存");
            assert_eq!(again.0, ImageKey::thumb("item-1"));
            assert_eq!(fetcher.calls.load(Ordering::SeqCst), 2);
        });
    }

    #[test]
    fn successful_load_writes_a_cache_file() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("测试 runtime");
        runtime.block_on(async {
            let dir = tempfile::tempdir().expect("临时目录");
            let db = Arc::new(Database::open_in_memory().expect("内存库"));
            let cache = Arc::new(
                ImageCache::new(
                    dir.path().join("images"),
                    Arc::clone(&db),
                    IMAGE_CACHE_BUDGET,
                )
                .expect("缓存目录"),
            );
            let fetcher = Arc::new(FakeFetcher::new(false));
            let service = ImageService::new(Arc::clone(&cache), fetcher.clone());
            let spec = ImageSpec::new("abc", ImageKind::Poster, POSTER_WIDTH, Some("t".to_owned()))
                .expect("请求");

            let loaded = service.load(&spec).await.expect("应能装载");
            assert_eq!(loaded.0, ImageKey::poster("abc"));
            assert_eq!((loaded.1.width, loaded.1.height), (1, 1));

            let key = cache_key(&spec.url, spec.tag.as_deref());
            assert!(cache.path_for(&key).is_file(), "缓存文件应当落盘");
            assert!(cache.cached_bytes().expect("索引") > 0);
            // 第二次直接命中磁盘缓存，不再下载。
            let again = service.load(&spec).await.expect("应能命中缓存");
            assert_eq!(again.0, ImageKey::poster("abc"));
            assert_eq!(fetcher.calls.load(Ordering::SeqCst), 1);
        });
    }

    /// 本地没有令牌时，图片请求根本没发出去（provider 直接报未认证）。
    ///
    /// 以前这一行被当成服务端 401：图片进 `failed` 集合，之后**永远不再重试**，
    /// 用户重新登录、换了令牌也看不到海报。没有令牌属于「本次跳过」，不是失败。
    #[test]
    fn a_missing_token_skips_the_image_instead_of_failing_it() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("测试 runtime");
        runtime.block_on(async {
            let dir = tempfile::tempdir().expect("临时目录");
            let server_id = "srv-image-offline";
            {
                let db = Database::open(dir.path().join("nova.db")).expect("建库");
                db.upsert_server(&offline_server_info(server_id), 1)
                    .expect("写服务器");
                let mut item =
                    item_with_images(Some("http://host/Items/m1/Images/Primary?tag=t"), None);
                item.id = ItemId::new("m1");
                item.kind = MediaKind::Movie;
                db.upsert_items(&ServerId::new(server_id), &[item], 1)
                    .expect("写条目");
            }
            let env = crate::env::Env {
                data_dir: dir.path().to_path_buf(),
                credentials: crate::env::CredentialMode::Memory,
            };
            let local = Arc::new(Local::open_with(&env, None).expect("打开状态目录"));
            assert!(
                matches!(local.status(), crate::status::Status::MissingToken { .. }),
                "没有令牌应当是 MissingToken：{:?}",
                local.status()
            );
            assert!(
                local.provider_dyn().is_some(),
                "provider 的构造不要求有令牌；门控在下载这一层"
            );
            let service = ImageService::new(
                Arc::clone(&local.image_cache),
                Arc::new(ProviderFetcher::new(local.provider_dyn())),
            );
            let key = ImageKey::poster("m1");
            let spec = local.image_spec(&key).expect("条目有海报");

            assert!(service.load(&spec).await.is_none());
            assert!(
                !service.was_requested(&key),
                "没有令牌不是下载失败：不能记成 failed，否则登录后也不会重试"
            );
            assert!(service.load(&spec).await.is_none());
        });
    }

    /// 应用内登录成功之后，图片下载器必须能拿到新会话。
    ///
    /// 以前 fetcher 是启动时一次性构造的（`NOVA_CREDENTIALS=memory` 启动时没有令牌
    /// 就永远是 `None`）；现在每次都问 `Local` 的即时状态。
    #[test]
    fn the_image_fetcher_follows_the_session_status() {
        use nova_provider::{Flavor, Provider, ProviderConfig};
        use nova_secrets::{CredentialStore, MemoryStore, SecretString};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("测试 runtime");
        runtime.block_on(async {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/Items/m1/Images/Primary"))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(PNG_1X1.to_vec()))
                .expect(1)
                .mount(&server)
                .await;

            let dir = tempfile::tempdir().expect("临时目录");
            let server_id = "srv-image-login";
            {
                let db = Database::open(dir.path().join("nova.db")).expect("建库");
                let mut info = offline_server_info(server_id);
                info.base_url = server.uri();
                db.upsert_server(&info, 1).expect("写服务器");
                let mut item =
                    item_with_images(Some("http://host/Items/m1/Images/Primary?tag=t"), None);
                item.id = ItemId::new("m1");
                item.kind = MediaKind::Movie;
                db.upsert_items(&ServerId::new(server_id), &[item], 1)
                    .expect("写条目");
            }
            let env = crate::env::Env {
                data_dir: dir.path().to_path_buf(),
                credentials: crate::env::CredentialMode::Memory,
            };
            let local = Arc::new(Local::open_with(&env, None).expect("打开状态目录"));
            let key = ImageKey::poster("m1");
            let spec = local.image_spec(&key).expect("条目有海报");
            let service = ImageService::new(
                Arc::clone(&local.image_cache),
                Arc::new(ProviderFetcher::from_local(Arc::clone(&local))),
            );

            assert!(service.load(&spec).await.is_none(), "离线时不应下载");

            // 应用内登录：新 provider 与 Connected 状态一起落地。
            let store: Arc<dyn CredentialStore> = Arc::new(MemoryStore::new());
            store
                .set(
                    &format!("jellyfin/{server_id}/token"),
                    &SecretString::new("token-image"),
                )
                .expect("写令牌");
            let provider = Provider::new(
                Flavor::Jellyfin,
                ProviderConfig::new(ServerId::new(server_id), server.uri()),
                Arc::clone(&store),
            )
            .expect("wiremock 地址合法");
            let mut info = offline_server_info(server_id);
            info.base_url = server.uri();
            info.auth = AuthState::Authorized {
                user_name: "tester".to_owned(),
                credential_key: format!("jellyfin/{server_id}/token"),
            };
            local.adopt_server(provider, &info).expect("接管新会话");
            assert!(local.status().is_connected());

            let loaded = service.load(&spec).await.expect("登录后应当能下载海报");
            assert_eq!(loaded.0, key);
            assert_eq!((loaded.1.width, loaded.1.height), (1, 1));
        });
    }

    fn offline_server_info(id: &str) -> ServerInfo {
        ServerInfo {
            id: ServerId::new(id),
            kind: ServerKind::Jellyfin,
            name: "离线测试".to_owned(),
            base_url: "http://127.0.0.1:8096".to_owned(),
            version: None,
            user_id: None,
            auth: AuthState::Unauthorized,
            metadata_language: Language::undetermined(),
        }
    }

    #[test]
    fn failures_are_not_retried() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("测试 runtime");
        runtime.block_on(async {
            let dir = tempfile::tempdir().expect("临时目录");
            let db = Arc::new(Database::open_in_memory().expect("内存库"));
            let cache = Arc::new(
                ImageCache::new(dir.path().join("images"), db, IMAGE_CACHE_BUDGET).expect("缓存"),
            );
            let fetcher = Arc::new(FakeFetcher::new(true));
            let service = ImageService::new(cache, fetcher.clone());
            let spec = ImageSpec::new("abc", ImageKind::Poster, POSTER_WIDTH, None).expect("请求");

            assert!(service.load(&spec).await.is_none());
            assert!(service.load(&spec).await.is_none());
            assert_eq!(fetcher.calls.load(Ordering::SeqCst), 1, "失败后不应重试");
            assert!(service.was_requested(&spec.key));
        });
    }

    /// 可切换成功 / 失败的下载器（会话恢复前后对比用）。
    struct SwitchableFetcher {
        calls: AtomicUsize,
        fail: std::sync::atomic::AtomicBool,
    }

    impl SwitchableFetcher {
        fn new(fail: bool) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                fail: std::sync::atomic::AtomicBool::new(fail),
            }
        }

        fn set_failing(&self, failing: bool) {
            self.fail.store(failing, Ordering::SeqCst);
        }
    }

    impl Fetcher for SwitchableFetcher {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if self.fail.load(Ordering::SeqCst) {
                    return Err(FetchError::Http {
                        status: 404,
                        endpoint: nova_images::endpoint_of(url),
                    });
                }
                Ok(PNG_1X1.to_vec())
            })
        }
    }

    /// 会话恢复在线（重新登录 / 刷新成功）后，之前失败的图要能重新请求。
    ///
    /// 修复前 `failed` 永远不清理：断网一次、重新登录也不会把那屏海报拿回来。
    #[test]
    fn clear_failures_lets_a_recovered_session_reload_the_same_key() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("测试 runtime");
        runtime.block_on(async {
            let dir = tempfile::tempdir().expect("临时目录");
            let db = Arc::new(Database::open_in_memory().expect("内存库"));
            let cache = Arc::new(
                ImageCache::new(dir.path().join("images"), db, IMAGE_CACHE_BUDGET).expect("缓存"),
            );
            let fetcher = Arc::new(SwitchableFetcher::new(true));
            let service =
                ImageService::new(Arc::clone(&cache), Arc::clone(&fetcher) as Arc<dyn Fetcher>);
            let spec = ImageSpec::new("abc", ImageKind::Poster, POSTER_WIDTH, None).expect("请求");

            assert!(service.load(&spec).await.is_none());
            assert!(service.was_requested(&spec.key), "404 属于永久失败");

            // 会话恢复在线（`ui::Shell::apply_status` 在这里调 `clear_failures`）。
            fetcher.set_failing(false);
            service.clear_failures();

            let loaded = service
                .load(&spec)
                .await
                .expect("恢复在线后同一个键要能重新请求");
            assert_eq!(loaded.0, spec.key);
            assert_eq!(
                fetcher.calls.load(Ordering::SeqCst),
                2,
                "恢复后要真的再发一次下载"
            );
        });
    }

    /// 网络错误 / 超时 / 5xx 只是“这次没拿到”，不能记成“这张图坏了”
    /// （以前它们返回空体 → `EmptyBody` → 永久 `failed`，断网一次海报就再也
    /// 不会重试）。
    #[test]
    fn a_network_error_does_not_blacklist_the_image() {
        use nova_provider::{Flavor, Provider, ProviderConfig, RetryPolicy};
        use nova_secrets::{CredentialStore, MemoryStore, SecretString};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("测试 runtime");
        runtime.block_on(async {
            let dir = tempfile::tempdir().expect("临时目录");
            let db = Arc::new(Database::open_in_memory().expect("内存库"));
            let cache = Arc::new(
                ImageCache::new(dir.path().join("images"), db, IMAGE_CACHE_BUDGET).expect("缓存"),
            );
            // 端口 1 上没有监听者：连接会被立即拒绝（确定性的网络错误，不依赖外网）。
            let store: Arc<dyn CredentialStore> = Arc::new(MemoryStore::new());
            store
                .set("jellyfin/srv-dead/token", &SecretString::new("token-dead"))
                .expect("写令牌");
            let provider = Provider::new(
                Flavor::Jellyfin,
                ProviderConfig::new(ServerId::new("srv-dead"), "http://127.0.0.1:1"),
                Arc::clone(&store),
            )
            .expect("地址合法")
            .with_retry_policy(RetryPolicy::none());
            let provider: Arc<dyn MediaProvider> = Arc::new(provider);
            let service = ImageService::new(cache, Arc::new(ProviderFetcher::new(Some(provider))));
            let spec = ImageSpec::new("abc", ImageKind::Poster, POSTER_WIDTH, None).expect("请求");

            assert!(service.load(&spec).await.is_none());
            assert!(
                !service.was_requested(&spec.key),
                "网络错误只是本次跳过：记成 failed 的话恢复后也不会重试"
            );
        });
    }

    /// 403 不能被谎报成 401（401 会让上层把会话标成过期）。
    #[test]
    fn a_forbidden_image_keeps_its_real_status_code() {
        use nova_provider::{Flavor, Provider, ProviderConfig};
        use nova_secrets::{CredentialStore, MemoryStore, SecretString};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("测试 runtime");
        runtime.block_on(async {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/Items/abc/Images/Primary"))
                .respond_with(ResponseTemplate::new(403))
                .expect(1)
                .mount(&server)
                .await;
            let store: Arc<dyn CredentialStore> = Arc::new(MemoryStore::new());
            store
                .set("jellyfin/srv-403/token", &SecretString::new("token-403"))
                .expect("写令牌");
            let provider = Provider::new(
                Flavor::Jellyfin,
                ProviderConfig::new(ServerId::new("srv-403"), server.uri()),
                Arc::clone(&store),
            )
            .expect("wiremock 地址合法");
            let provider: Arc<dyn MediaProvider> = Arc::new(provider);
            let fetcher = ProviderFetcher::new(Some(provider));
            let spec = ImageSpec::new("abc", ImageKind::Poster, POSTER_WIDTH, None).expect("请求");

            match fetcher.fetch(&spec.url).await {
                Err(FetchError::Http { status, .. }) => {
                    assert_eq!(status, 403, "403 要保留真实状态码（不是 401）");
                }
                other => panic!("应当是一次 403：{other:?}"),
            }
            server.verify().await;
        });
    }

    /// 只实现 `image()` 的假 provider：其余方法测试用不到。
    struct DecodeFailingProvider;

    #[async_trait::async_trait]
    impl MediaProvider for DecodeFailingProvider {
        fn kind(&self) -> nova_core::ServerKind {
            nova_core::ServerKind::Jellyfin
        }

        fn base_url(&self) -> &str {
            "http://127.0.0.1:1"
        }

        fn server_info(&self) -> nova_core::ServerInfo {
            unreachable!("测试只关心图片下载")
        }

        async fn public_info_as_server_info(&self) -> Result<nova_core::ServerInfo, ProviderError> {
            unreachable!("测试只关心图片下载")
        }

        async fn public_info(&self) -> Result<nova_provider::PublicServerInfo, ProviderError> {
            unreachable!("测试只关心图片下载")
        }

        async fn authenticate(
            &self,
            _user: &str,
            _password: &nova_secrets::SecretString,
        ) -> Result<nova_core::ServerInfo, ProviderError> {
            unreachable!("测试只关心图片下载")
        }

        async fn libraries(&self) -> Result<Vec<nova_provider::Library>, ProviderError> {
            unreachable!("测试只关心图片下载")
        }

        async fn items(
            &self,
            _query: nova_provider::ItemQuery,
        ) -> Result<nova_provider::Page<MediaItem>, ProviderError> {
            unreachable!("测试只关心图片下载")
        }

        async fn item(&self, _id: &ItemId) -> Result<MediaItem, ProviderError> {
            unreachable!("测试只关心图片下载")
        }

        async fn children(&self, _id: &ItemId) -> Result<Vec<MediaItem>, ProviderError> {
            unreachable!("测试只关心图片下载")
        }

        async fn sources(
            &self,
            _id: &ItemId,
        ) -> Result<Vec<nova_core::MediaSource>, ProviderError> {
            unreachable!("测试只关心图片下载")
        }

        async fn stream_target(
            &self,
            _item: &ItemId,
            _source: &nova_core::SourceId,
        ) -> Result<nova_provider::StreamTarget, ProviderError> {
            unreachable!("测试只关心图片下载")
        }

        async fn report_started(
            &self,
            _progress: &nova_core::PlaybackProgress,
        ) -> Result<(), ProviderError> {
            unreachable!("测试只关心图片下载")
        }

        async fn report_stopped(
            &self,
            _progress: &nova_core::PlaybackProgress,
        ) -> Result<(), ProviderError> {
            unreachable!("测试只关心图片下载")
        }

        async fn report_progress(
            &self,
            _progress: &nova_core::PlaybackProgress,
        ) -> Result<(), ProviderError> {
            unreachable!("测试只关心图片下载")
        }

        async fn image(&self, _request: ProviderImageRequest) -> Result<Vec<u8>, ProviderError> {
            Err(ProviderError::Decode("SECRET-BODY".to_owned()))
        }

        async fn logout(&self) -> Result<(), ProviderError> {
            unreachable!("测试只关心图片下载")
        }
    }

    /// `ProviderFetcher` 必须真的把 provider 的 `Decode` 交给上层：
    /// 修复前它的 `other` 分支返回 `Ok(Vec::new())`，于是下载层拿到的是“空体”，
    /// 与真实的 2xx 空响应无法区分。
    #[test]
    fn a_provider_decode_failure_reaches_the_fetcher_as_a_rejection() {
        runtime().block_on(async {
            let provider: Arc<dyn MediaProvider> = Arc::new(DecodeFailingProvider);
            let fetcher = ProviderFetcher::new(Some(provider));
            let spec = ImageSpec::new("abc", ImageKind::Poster, POSTER_WIDTH, Some("t".to_owned()))
                .expect("请求");

            match fetcher.fetch(&spec.url).await {
                Err(FetchError::Rejected { endpoint, kind }) => {
                    assert_eq!(kind, RejectKind::Decode, "分类要保留");
                    assert!(
                        !endpoint.contains('?') && !endpoint.contains("SECRET"),
                        "只带脱敏地址：{endpoint}"
                    );
                }
                other => panic!("provider 拒绝不能变成空体：{other:?}"),
            }
        });
    }

    /// provider 的 `Decode` / `Server` / `Tls` 等不是 HTTP 状态码能表达的失败。
    ///
    /// 以前它们（以及“解析不了合成 URL”）在 `other` 分支返回 `Ok(Vec::new())`，
    /// 缓存层于是报 `ImageError::EmptyBody`——与“服务端回了 2xx 但体为空”混成
    /// 同一类。这里的断言就是回归线：这些失败必须是 `Rejected` + 对应的静态分类，
    /// 且错误信息不带服务端文本。
    #[test]
    fn provider_rejections_are_not_reported_as_empty_bodies() {
        let endpoint = "http://host/Items/m1/Images/Primary";
        let cases = [
            (
                ProviderError::Decode("SECRET-BODY".to_owned()),
                RejectKind::Decode,
            ),
            (
                ProviderError::InvalidResponse("缺关键字段"),
                RejectKind::InvalidResponse,
            ),
            (
                ProviderError::server_message("SECRET-BODY 权限不足"),
                RejectKind::Server,
            ),
            (
                ProviderError::Tls("证书不受信任（自签名或证书链不完整）"),
                RejectKind::Tls,
            ),
            (
                ProviderError::Credentials {
                    message: "SECRET-BODY 钥匙环未解锁".to_owned(),
                },
                RejectKind::Credentials,
            ),
            (
                ProviderError::Unsupported("服务器地址必须是 http 或 https"),
                RejectKind::Unsupported,
            ),
        ];

        for (error, want) in cases {
            let rendered = error.to_string();
            let mapped = fetch_error(error, endpoint);
            match &mapped {
                FetchError::Rejected {
                    endpoint: got,
                    kind,
                } => {
                    assert_eq!(*kind, want, "分类要保留：{rendered}");
                    assert_eq!(got, endpoint, "只带脱敏地址");
                }
                other => panic!("provider 拒绝不能变成空体 / 其它错误（{want}）：{other:?}"),
            }
            let message = mapped.to_string();
            assert!(
                !message.contains("SECRET-BODY"),
                "错误信息不能带服务端文本：{message}"
            );
            assert!(!message.contains("?"), "错误信息不能带查询串：{message}");
        }
    }

    /// 断言正文（由 [`provider_rejections_log_only_the_static_kind`] 在独立子进程里拉起）。
    ///
    /// 捕获日志的用例必须独占进程，理由见那个入口用例。
    ///
    /// 401 / 403 / 404 / 5xx / 429 / 网络 / 没有令牌的语义在重构后保持不变：
    /// provider 拒绝的 warn 日志**只**允许出现脱敏 endpoint 与静态分类。
    ///
    /// `Server` / `Decode` 的载荷是服务端文本（可能回显请求地址与 `api_key`）：
    /// 它既不进 `FetchError`，也不进日志。回归线盯住日志本身，别只盯错误。
    #[test]
    #[ignore = "由 provider_rejections_log_only_the_static_kind 在独立子进程里拉起"]
    fn provider_rejections_log_only_the_static_kind_in_child() {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let guard = tracing::subscriber::set_default(CaptureSubscriber(Arc::clone(&captured)));
        let endpoint = "https://media.example.com/Items/m1/Images/Primary";

        let leaky = "GET https://media.example.com/Items/m1?api_key=SECRET-TOKEN 失败";
        let kind = fetch_error(ProviderError::server_message(leaky), endpoint);
        let decode = fetch_error(ProviderError::Decode(leaky.to_owned()), endpoint);
        drop(guard);

        let logs = match captured.lock() {
            Ok(log) => log.join("\n"),
            Err(poisoned) => poisoned.into_inner().join("\n"),
        };
        assert!(
            logs.contains("服务端报错") && logs.contains("响应无法解析"),
            "静态分类要进日志：{logs}"
        );
        assert!(logs.contains(endpoint), "脱敏 endpoint 要进日志：{logs}");
        assert!(
            !logs.contains("SECRET-TOKEN") && !logs.contains("api_key") && !logs.contains('?'),
            "服务端文本 / 查询串不能进日志：{logs}"
        );
        // 错误本身同样只有静态文案。
        for mapped in [kind, decode] {
            let rendered = mapped.to_string();
            assert!(
                !rendered.contains("SECRET-TOKEN") && !rendered.contains('?'),
                "错误文本不能带动态内容：{rendered}"
            );
        }
    }

    /// 入口用例：只负责把 [`provider_rejections_log_only_the_static_kind_in_child`]
    /// 拉进**独立子进程**跑，断言本身一条都不放宽（子进程里必须 `1 passed`）。
    ///
    /// 为什么要这样：`tracing` 的 callsite `Interest` 缓存是**进程级**的——
    /// `tracing-core` 里任何一次 scoped subscriber 的新建都会
    /// （`callsite::register_dispatch` → `Callsites::rebuild_interest`）把**所有**
    /// callsite 的 interest 重算一遍。这个二进制几百个用例并行跑、各自装卸
    /// subscriber，实测（6 路全量并发压测）出过：本用例的 `warn!` callsite 被缓存成
    /// `never`，事件在宏里就被短路——`CaptureSubscriber::enabled` 一次都没被调用，
    /// 而 `LevelFilter::current()` 仍是 `TRACE`，同一时刻新注册的 callsite 照常收事件。
    /// 于是断言报"静态分类没进日志"，看着像生产代码把日志写丢了：单独跑必过，
    /// 全量并行才偶发——典型的并行污染。
    ///
    /// 哪一次重算把它算成 `never` 没有逐次定位到（要挂进 `tracing-core` 内部），但
    /// 修法不依赖这一点：**子进程里只有这一个用例在跑**，没人能重算它的 callsite
    /// interest。断言强度不变，仍然要求两条 warn 真的被捕获、日志与错误文本里没有动态内容。
    #[test]
    fn provider_rejections_log_only_the_static_kind() {
        // 过滤名写错会变成"0 个用例、退出码 0"的假绿，所以下面同时盯 `1 passed`。
        const CHILD: &str = "images::tests::provider_rejections_log_only_the_static_kind_in_child";
        debug_assert!(
            module_path!().ends_with("::images::tests"),
            "子进程里的过滤名要和 libtest 打印的用例名一致：{CHILD}"
        );

        let exe = std::env::current_exe().expect("测试二进制路径");
        let output = std::process::Command::new(exe)
            .args(["--exact", CHILD, "--ignored", "--test-threads=1"])
            .env("RUST_BACKTRACE", "1")
            .output()
            .expect("拉起子进程");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(
            stdout.contains("1 passed") && !stdout.contains("0 passed"),
            "子进程必须真的跑了一条用例（过滤名对不上就是假绿）：\n{stdout}\n{stderr}"
        );
        assert!(
            output.status.success(),
            "捕获日志的断言在独占总线的子进程里也必须过：\n{stdout}\n{stderr}"
        );
    }

    /// 状态码原样保留、临时失败才可重试、provider 拒绝是永久失败。
    #[test]
    fn provider_failures_keep_their_status_and_retry_semantics() {
        let endpoint = "http://host/Items/m1/Images/Primary";
        let status = |status: u16| -> FetchError {
            match fetch_error(ProviderError::from_status(status), endpoint) {
                FetchError::Http { status: got, .. } => {
                    assert_eq!(got, status, "状态码要原样保留");
                    FetchError::Http {
                        status: got,
                        endpoint: endpoint.to_owned(),
                    }
                }
                other => panic!("HTTP {status} 应当保留状态码：{other:?}"),
            }
        };

        assert!(matches!(
            fetch_error(ProviderError::NoToken, endpoint),
            FetchError::Unavailable
        ));
        for code in [400, 401, 403, 404, 429, 500, 503] {
            let mapped = status(code);
            let retryable = is_retryable(&ImageError::Fetch(mapped));
            assert_eq!(
                retryable,
                code >= 500 || code == 429,
                "{code} 的可重试判定要保持原样"
            );
        }
        assert!(!is_retryable(&ImageError::Fetch(fetch_error(
            ProviderError::Unauthorized,
            endpoint
        ))));
        assert!(!is_retryable(&ImageError::Fetch(fetch_error(
            ProviderError::Forbidden,
            endpoint
        ))));
        assert!(matches!(
            fetch_error(ProviderError::Network("timeout".to_owned()), endpoint),
            FetchError::Transient { .. }
        ));
        assert!(is_retryable(&ImageError::Fetch(fetch_error(
            ProviderError::Network("timeout".to_owned()),
            endpoint
        ))));
        // 永久失败（不重试、换下一级图源），与 4xx 同一条退化路径。
        for error in [
            ProviderError::Decode("bad".to_owned()),
            ProviderError::InvalidResponse("缺字段"),
            ProviderError::server_message("坏了"),
            ProviderError::Tls("证书"),
            ProviderError::Credentials {
                message: "钥匙环".to_owned(),
            },
            ProviderError::Unsupported("地址"),
        ] {
            assert!(!is_retryable(&ImageError::Fetch(fetch_error(
                error, endpoint
            ))));
        }
    }

    /// 真正的 2xx 空响应仍走 `EmptyBody`，provider 拒绝走 `Rejected`：
    /// 两者在缓存层的错误上必须能分开（以前都走 `EmptyBody`）。
    #[test]
    fn a_rejected_fetch_is_not_an_empty_body() {
        runtime().block_on(async {
            let dir = tempfile::tempdir().expect("临时目录");
            let db = Arc::new(Database::open_in_memory().expect("内存库"));
            let cache = ImageCache::new(
                dir.path().join("images"),
                Arc::clone(&db),
                IMAGE_CACHE_BUDGET,
            )
            .expect("缓存目录");
            let request = ImageRequest::new("nova-image://image/item/m1/poster?w=300&tag=t");

            let rejecting = SegmentFetcher::rejecting(&["poster"], RejectKind::Decode);
            let error = cache
                .get_or_fetch(&request, &rejecting)
                .await
                .expect_err("provider 拒绝应当是错误");
            match error {
                ImageError::Fetch(FetchError::Rejected {
                    endpoint,
                    kind: RejectKind::Decode,
                }) => {
                    assert_eq!(endpoint, "nova-image://image/item/m1/poster", "去掉查询串");
                }
                other => panic!("provider 拒绝不能报成空体：{other:?}"),
            }

            // 对照：真实的 2xx 空响应还是 `EmptyBody`。
            let error = cache
                .get_or_fetch(
                    &ImageRequest::new("nova-image://image/item/m2/poster?w=300"),
                    &EmptyFetcher,
                )
                .await
                .expect_err("空响应应当是错误");
            assert!(
                matches!(error, ImageError::EmptyBody { .. }),
                "2xx 空响应仍走 EmptyBody：{error:?}"
            );
        });
    }

    /// provider 拒绝仍然按“永久失败 → 换下一级图源”处理：不重试同一个键，
    /// 但也不能把整张卡判死（与 4xx / 空体同一条退化路径）。
    #[test]
    fn a_rejected_fallback_thumb_still_falls_back_to_the_backdrop() {
        runtime().block_on(async {
            let dir = tempfile::tempdir().expect("临时目录");
            let fetcher = Arc::new(SegmentFetcher::rejecting(
                &["poster-thumb"],
                RejectKind::Server,
            ));
            let service = service_with(dir.path(), fetcher.clone());
            let mut item = item_with_images(
                None,
                Some("http://host/Items/parent/Images/Backdrop?tag=btag"),
            );
            item.images.thumb = Some("http://host/Items/item-1/Images/Thumb?tag=ttag".to_owned());
            let spec = ImageSpec::from_key(&ImageKey::poster("item-1"), &item).expect("兜底海报");

            let loaded = service
                .load(&spec)
                .await
                .expect("provider 拒绝 Thumb 后应当降到 Backdrop");
            assert_eq!(loaded.0, ImageKey::poster("item-1"));
            assert_eq!(
                fetcher.calls(),
                vec!["poster-thumb".to_owned(), "poster-backdrop".to_owned()],
                "先试 Thumb（被拒），再降 Backdrop，每级只请求一次"
            );
        });
    }

    fn keys(prefix: &str, count: usize) -> Vec<ImageKey> {
        (0..count)
            .map(|index| ImageKey::poster(format!("{prefix}{index:02}")))
            .collect()
    }

    /// 可见窗口 → 需要请求的键：同一次上报里的重复只发一次，已请求过的不重发。
    #[test]
    fn window_requests_each_key_once_and_only_new_ones() {
        let mut state = RequestState::default();
        let window = [
            ImageKey::poster("a"),
            ImageKey::poster("b"),
            ImageKey::poster("a"),
        ];
        assert_eq!(
            begin_window_plain(&mut state, ImageScope::Library, &window),
            vec![ImageKey::poster("a"), ImageKey::poster("b")],
            "重复键只请求一次"
        );
        // 同一个窗口再报一次（滚动但窗口未变）：不再发请求。
        assert!(begin_window_plain(&mut state, ImageScope::Library, &window).is_empty());
        // 滚到新窗口：只发新进入视口的键。
        let next = [ImageKey::poster("b"), ImageKey::poster("c")];
        assert_eq!(
            begin_window_plain(&mut state, ImageScope::Library, &next),
            vec![ImageKey::poster("c")]
        );
        assert!(state.started.contains(&ImageKey::poster("a")), "a 已请求过");
        assert!(!state.is_wanted(&ImageKey::poster("a")), "a 已滚出视口");
    }

    /// 滚出视口且尚未开始下载 → 取消并解除标记（滚回来时可以重新请求）。
    #[test]
    fn scrolling_out_cancels_unstarted_requests() {
        let mut state = RequestState::default();
        let first = keys("p", 10);
        let requested = begin_window_plain(&mut state, ImageScope::Library, &first);
        assert_eq!(requested.len(), 10);

        // 快速滚动：新窗口只剩 p07..p09。
        let second = keys("p", 10)[7..].to_vec();
        assert!(begin_window_plain(&mut state, ImageScope::Library, &second).is_empty());

        let mut cancelled = Vec::new();
        for (index, key) in first.iter().enumerate() {
            if state.cancel_if_unwanted(key) {
                cancelled.push(index);
            }
        }
        assert_eq!(
            cancelled,
            (0..7).collect::<Vec<_>>(),
            "只取消滚出视口的前 7 张"
        );
        // 取消后标记已解除：再滚回来会重新请求。
        let again = begin_window_plain(&mut state, ImageScope::Library, &first);
        assert_eq!(again.len(), 7, "取消过的前 7 张重新进入视口时要重新请求");
    }

    /// 只要还有一个来源需要这张图，就不能取消（首页 hero 与卡片可能同键）。
    #[test]
    fn a_key_wanted_by_any_scope_is_not_cancelled() {
        let mut state = RequestState::default();
        let poster = ImageKey::poster("hero");
        begin_window_plain(
            &mut state,
            ImageScope::HomeHero,
            std::slice::from_ref(&poster),
        );
        begin_window_plain(
            &mut state,
            ImageScope::Detail,
            std::slice::from_ref(&poster),
        );
        // 详情页离开：首页 hero 仍然需要它。
        begin_window_plain(&mut state, ImageScope::Detail, &[]);
        assert!(!state.cancel_if_unwanted(&poster), "还有来源需要它");
        begin_window_plain(&mut state, ImageScope::HomeHero, &[]);
        assert!(state.cancel_if_unwanted(&poster), "最后一个来源也不要了");
    }

    /// 失败过的键不再进队列（哪怕它又滚回视口）。
    #[test]
    fn failed_keys_never_enter_the_queue_again() {
        let mut state = RequestState::default();
        let key = ImageKey::poster("bad");
        state.failed.insert(key.clone());
        assert!(begin_window_plain(&mut state, ImageScope::Library, &[key]).is_empty());
    }

    /// 失败记录按 `ImageKey`（条目 + kind）分开：同一集的海报失败了，缩略图照样请求，
    /// 尽管两者在服务端是同一个 `Images/Primary` 端点。
    #[test]
    fn a_failed_poster_does_not_block_the_thumb_of_the_same_item() {
        let mut state = RequestState::default();
        state.failed.insert(ImageKey::poster("ep"));
        let thumb = ImageKey::thumb("ep");
        assert_eq!(
            begin_window_plain(
                &mut state,
                ImageScope::Library,
                std::slice::from_ref(&thumb)
            ),
            vec![thumb]
        );
    }

    /// 可见窗口里的键一个都不能少：旧行为是整页 `take(120)`，第 121 张永远轮不到。
    #[test]
    fn a_visible_window_is_never_truncated_to_the_old_120_cap() {
        let mut state = RequestState::default();
        let window = keys("w", 300);
        let requested = begin_window_plain(&mut state, ImageScope::Library, &window);
        assert_eq!(requested.len(), 300, "可见窗口里的 300 张都要请求");
        assert_eq!(requested.last(), window.last());
    }

    /// 页面离屏：释放可见窗口后这些键不再受保护，没开始的请求也能取消。
    ///
    /// 修复前 `home.slint` 在离屏时一次都不上报、Rust 侧 `request_home_images`
    /// 又在非首页直接 `return`，所以 `ImageScope::HomeRow(n)` 的 `visible` 集合
    /// 永远停在离开时的值：`is_wanted` 恒为真、排队中的请求不会取消、这些键
    /// 在 `ImageStore::trim` 里永远被当成 protect，白占预算。
    #[test]
    fn releasing_a_page_clears_its_window_and_unprotects_keys() {
        let mut state = RequestState::default();
        let hero = ImageKey::backdrop("hero");
        let row = keys("p", 4);
        let library = keys("lib", 2);
        begin_window_plain(
            &mut state,
            ImageScope::HomeHero,
            std::slice::from_ref(&hero),
        );
        begin_window_plain(&mut state, ImageScope::HomeRow(0), &row);
        begin_window_plain(&mut state, ImageScope::HomeRow(1), &keys("q", 2));
        begin_window_plain(&mut state, ImageScope::Library, &library);
        assert!(state.is_wanted(&row[0]));

        state.release_home_rows();
        assert!(!state.is_wanted(&hero), "hero 窗口必须清空");
        assert!(!state.is_wanted(&row[0]), "HomeRow 窗口必须清空");
        assert!(
            state.cancel_if_unwanted(&row[0]),
            "释放后排队中的请求必须能取消"
        );
        assert!(
            state.is_wanted(&library[0]),
            "别的页面（Library）的窗口不受影响"
        );

        state.release(ImageScope::Library);
        assert!(!state.is_wanted(&library[0]));
        assert!(state.cancel_if_unwanted(&library[0]));

        // 重新进入页面：释放过的键会重新排进请求（磁盘缓存命中，不重复下载）。
        let again = begin_window_plain(&mut state, ImageScope::HomeRow(0), &row);
        assert_eq!(again.len(), row.len(), "释放后重新进入页面要重新上报");
    }

    /// 同一个键被两个来源要时，释放其中一个不能把它从另一个窗口里拿掉。
    #[test]
    fn releasing_one_scope_keeps_keys_wanted_by_another() {
        let mut state = RequestState::default();
        let poster = ImageKey::poster("shared");
        begin_window_plain(
            &mut state,
            ImageScope::Detail,
            std::slice::from_ref(&poster),
        );
        begin_window_plain(
            &mut state,
            ImageScope::HomeHero,
            std::slice::from_ref(&poster),
        );
        state.release(ImageScope::Detail);
        assert!(state.is_wanted(&poster), "首页 hero 还要这张图");
        assert!(!state.cancel_if_unwanted(&poster));
        state.release_home_rows();
        assert!(!state.is_wanted(&poster));
        assert!(state.cancel_if_unwanted(&poster));
    }

    /// 只被预取排队的键进入视口时，必须升级为可见窗口请求。
    ///
    /// 预取只有 1 个名额；如果 `begin_window` 看到 `started` 已有标记就跳过，
    /// 可见窗里的图会排在 119 个预取后面（队头阻塞以另一种形式回来）。
    #[test]
    fn a_prefetched_key_is_promoted_to_a_visible_request() {
        let mut state = RequestState::default();
        let key = ImageKey::poster("queued");
        // 模拟 `request_prefetch`：已经置位 `started`，但只是预取排队。
        state.started.insert(key.clone());
        state.prefetched.insert(key.clone());

        let fresh = begin_window_plain(&mut state, ImageScope::Library, std::slice::from_ref(&key));
        assert_eq!(
            fresh,
            vec![key.clone()],
            "预取排队的键进入视口时必须 spawn 一个可见任务"
        );
        assert!(!state.prefetched.contains(&key), "升级后不再算排队中的预取");
        assert!(state.started.contains(&key), "仍然只算已请求一次");

        // 已由可见窗口请求过的键再上报，不重复 spawn。
        assert!(
            begin_window_plain(&mut state, ImageScope::Library, std::slice::from_ref(&key))
                .is_empty()
        );
    }

    fn poster_item(id: &str) -> MediaItem {
        let mut item = item_with_images(
            Some(&format!("http://host/Items/{id}/Images/Primary")),
            None,
        );
        item.id = ItemId::new(id);
        item
    }

    /// 一个带服务器 + 条目的真实 `Local`（图片键能解析成 `ImageSpec`）。
    fn local_with_items(dir: &std::path::Path, ids: &[String]) -> Arc<Local> {
        {
            let db = Database::open(dir.join("nova.db")).expect("建库");
            db.upsert_server(
                &ServerInfo {
                    id: ServerId::new("srv-img"),
                    kind: ServerKind::Jellyfin,
                    name: "图片测试".to_owned(),
                    base_url: "http://127.0.0.1:8096".to_owned(),
                    version: None,
                    user_id: None,
                    auth: AuthState::Unauthorized,
                    metadata_language: Language::undetermined(),
                },
                1,
            )
            .expect("写服务器");
            let items: Vec<MediaItem> = ids.iter().map(|id| poster_item(id)).collect();
            db.upsert_items(&ServerId::new("srv-img"), &items, 1)
                .expect("写条目");
        }
        let env = crate::env::Env {
            data_dir: dir.to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        Arc::new(Local::open_with(&env, None).expect("打开状态目录"))
    }

    /// 测试库里的唯一服务器。
    fn test_server_info() -> ServerInfo {
        ServerInfo {
            id: ServerId::new("srv-img"),
            kind: ServerKind::Jellyfin,
            name: "图片测试".to_owned(),
            base_url: "http://127.0.0.1:8096".to_owned(),
            version: None,
            user_id: None,
            auth: AuthState::Unauthorized,
            metadata_language: Language::undetermined(),
        }
    }

    /// 电影 `m1`：带 `poster` 时是真海报，否则只有父条目的背景图。
    fn movie_item(poster: Option<&str>) -> MediaItem {
        let mut item = item_with_images(
            poster,
            Some("http://host/Items/parent/Images/Backdrop?tag=btag"),
        );
        item.id = ItemId::new("m1");
        item.kind = MediaKind::Movie;
        item
    }

    /// 一个真实 `Local`，条目 `m1` 起初**只有背景图**（没有 `Primary` / `Thumb`）。
    fn local_with_backdrop_only(dir: &std::path::Path) -> Arc<Local> {
        {
            let db = Database::open(dir.join("nova.db")).expect("建库");
            db.upsert_server(&test_server_info(), 1).expect("写服务器");
            db.upsert_items(&ServerId::new("srv-img"), &[movie_item(None)], 1)
                .expect("写条目");
        }
        let env = crate::env::Env {
            data_dir: dir.to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        Arc::new(Local::open_with(&env, None).expect("打开状态目录"))
    }

    /// 刷新后条目有了 `Primary`：已经显示在屏上的兜底海报要换成真海报。
    ///
    /// 修复前 `begin_window` 只比 `ImageKey`：兜底图占着这个键，刷新落地后也不会
    /// 重新请求，卡片会一直显示那张裁出来的 16:9 兜底图。
    #[test]
    fn a_refreshed_primary_replaces_the_fallback_poster() {
        let runtime = runtime();
        runtime.block_on(async {
            let dir = tempfile::tempdir().expect("临时目录");
            let local = local_with_backdrop_only(dir.path());
            let fetcher = Arc::new(SegmentFetcher::new(&[]));
            let service = Arc::new(ImageService::new(
                Arc::clone(&local.image_cache),
                fetcher.clone() as Arc<dyn Fetcher>,
            ));
            let handle = runtime.handle().clone();
            let key = ImageKey::poster("m1");
            let window = std::slice::from_ref(&key);

            service.request_window(&local, ImageScope::Library, window, &handle, |_, _| {});
            wait_for_calls(&fetcher, 1).await;
            assert_eq!(
                fetcher.calls(),
                vec!["poster-backdrop".to_owned()],
                "没有 Primary 时先显示兜底图"
            );

            // 刷新落地：同一个键，条目的图源变成了真的 `Primary`。
            local
                .db
                .upsert_items(
                    &ServerId::new("srv-img"),
                    &[movie_item(Some("http://host/Items/m1/Images/Primary"))],
                    2,
                )
                .expect("写条目");

            // 再进入视口（滚动回来 / 重贴视图）：要请求 Primary，而不是继续用兜底图。
            service.request_window(&local, ImageScope::Library, window, &handle, |_, _| {});
            wait_for_calls(&fetcher, 2).await;
            assert_eq!(
                fetcher.calls(),
                vec!["poster-backdrop".to_owned(), "poster".to_owned()],
                "刷新后要重新请求 Primary"
            );
        });
    }

    /// 阻塞式假下载器：`p` 开头的条目（预取键）会一直等 `gate` 放行，可见键立即返回。
    struct GatedFetcher {
        gate: tokio::sync::Semaphore,
        prefetch_calls: AtomicUsize,
        visible_calls: AtomicUsize,
    }

    impl GatedFetcher {
        fn new() -> Self {
            Self {
                gate: tokio::sync::Semaphore::new(0),
                prefetch_calls: AtomicUsize::new(0),
                visible_calls: AtomicUsize::new(0),
            }
        }

        fn is_prefetch(url: &str) -> bool {
            parse_synthetic_url(url)
                .map(|parsed| parsed.item_id.starts_with('p'))
                .unwrap_or(false)
        }
    }

    impl Fetcher for GatedFetcher {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            let prefetch = Self::is_prefetch(url);
            Box::pin(async move {
                if prefetch {
                    self.prefetch_calls.fetch_add(1, Ordering::SeqCst);
                    let _permit = self.gate.acquire().await;
                } else {
                    self.visible_calls.fetch_add(1, Ordering::SeqCst);
                }
                Ok(PNG_1X1.to_vec())
            })
        }
    }

    #[test]
    fn visible_window_is_not_blocked_by_queued_prefetch() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("测试 runtime");
        runtime.block_on(async {
            let dir = tempfile::tempdir().expect("临时目录");
            let mut ids: Vec<String> = (0..MAX_PREFETCH).map(|i| format!("p{i:03}")).collect();
            ids.push("visible".to_owned());
            let local = local_with_items(dir.path(), &ids);
            let db = Arc::new(Database::open_in_memory().expect("内存库"));
            let cache = Arc::new(
                ImageCache::new(dir.path().join("images"), db, IMAGE_CACHE_BUDGET)
                    .expect("缓存目录"),
            );
            let fetcher = Arc::new(GatedFetcher::new());
            let service = Arc::new(ImageService::new(
                Arc::clone(&cache),
                fetcher.clone() as Arc<dyn Fetcher>,
            ));
            let handle = runtime.handle().clone();
            let (sender, mut received) = tokio::sync::mpsc::unbounded_channel::<ImageKey>();

            let prefetch_keys: Vec<ImageKey> = ids[..MAX_PREFETCH]
                .iter()
                .map(|id| ImageKey::poster(id.clone()))
                .collect();
            let prefetch_sender = sender.clone();
            service.request_prefetch(&local, prefetch_keys, &handle, move |key, _| {
                let _ = prefetch_sender.send(key);
            });
            // 等预取真正开始：第 1 张被 gate 拦住，其余在预取名额上排队。
            // 轮询而非固定 sleep：负载高时 150ms 内预取可能还没被调度到。
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while fetcher.prefetch_calls.load(Ordering::SeqCst) == 0 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "10 秒内预取一张都没发起：request_prefetch 没有把任务交给 runtime"
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }

            let visible = ImageKey::poster("visible");
            let visible_sender = sender.clone();
            service.request_window(
                &local,
                ImageScope::Library,
                std::slice::from_ref(&visible),
                &handle,
                move |key, _| {
                    let _ = visible_sender.send(key);
                },
            );
            let delivered = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                loop {
                    if let Some(key) = received.recv().await
                        && key == visible
                    {
                        break;
                    }
                }
            })
            .await;
            assert!(
                delivered.is_ok(),
                "可见窗口的请求被排队中的预取阻塞了：修复前预取与可见窗口共用 \
                 Semaphore(4)，120 个预取占满名额后首屏海报要排在它们后面"
            );
            assert_eq!(fetcher.visible_calls.load(Ordering::SeqCst), 1);
        });
    }

    /// 按 id 前缀计数的下载器（切季测试用）。
    struct SeasonFetcher {
        old_calls: AtomicUsize,
        new_calls: AtomicUsize,
    }

    impl SeasonFetcher {
        fn new() -> Self {
            Self {
                old_calls: AtomicUsize::new(0),
                new_calls: AtomicUsize::new(0),
            }
        }
    }

    impl Fetcher for SeasonFetcher {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move {
                if url.contains("/s1e") {
                    self.old_calls.fetch_add(1, Ordering::SeqCst);
                } else {
                    self.new_calls.fetch_add(1, Ordering::SeqCst);
                }
                Ok(PNG_1X1.to_vec())
            })
        }
    }

    /// 切季：旧季**还没开始**的剧照请求在新窗口上报后不再发出（拿到名额前被丢弃）。
    ///
    /// 修复前整季 200 张剧照一次进队列：切季后这 200 个任务照样排队、照样下载，
    /// 新的季要排在它们后面。现在旧季的键不在任何可见窗口里，
    /// `cancel_if_unwanted` 会在下载前把它们丢掉。
    ///
    /// **只验证 `ImageService` 这一层**（手工喂两个窗口）：它在修复前也能通过——
    /// `begin_window` / `cancel_if_unwanted` 的取消语义一直是对的，缺的是「上层只报
    /// 可见窗口」。真正的回归证据在 `nova-app` 的 `ui::tests` 里：
    /// `opening_a_200_episode_season_requests_only_the_visible_thumbnails`（修复前
    /// `ImageScope::Detail` 里是整季 200 张）与
    /// `leaving_detail_does_not_repopulate_the_released_scope`（离屏后要报空集），
    /// 那两条走的是真实 `Shell` 的上报链路。
    #[test]
    fn switching_seasons_drops_queued_thumbnails_of_the_old_season() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("测试 runtime");
        runtime.block_on(async {
            let dir = tempfile::tempdir().expect("临时目录");
            let mut ids: Vec<String> = (0..200).map(|index| format!("s1e{index:03}")).collect();
            ids.extend((0..12).map(|index| format!("s2e{index:03}")));
            let local = local_with_items(dir.path(), &ids);
            let db = Arc::new(Database::open_in_memory().expect("内存库"));
            let cache = Arc::new(
                ImageCache::new(dir.path().join("images"), db, IMAGE_CACHE_BUDGET)
                    .expect("缓存目录"),
            );
            let fetcher = Arc::new(SeasonFetcher::new());
            let service = Arc::new(ImageService::new(
                Arc::clone(&cache),
                fetcher.clone() as Arc<dyn Fetcher>,
            ));
            let handle = runtime.handle().clone();
            let old: Vec<ImageKey> = ids[..200]
                .iter()
                .map(|id| ImageKey::thumb(id.clone()))
                .collect();
            let new: Vec<ImageKey> = ids[200..]
                .iter()
                .map(|id| ImageKey::thumb(id.clone()))
                .collect();

            // 两次上报都在同一个 tick 内完成（current_thread runtime 只在 await 点轮转），
            // 所以旧季的任务一张都还没来得及开始下载。
            service.request_window(&local, ImageScope::Detail, &old, &handle, |_, _| {});
            service.request_window(&local, ImageScope::Detail, &new, &handle, |_, _| {});

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while fetcher.new_calls.load(Ordering::SeqCst) < new.len() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "新一季的剧照应当照常下载（已下载 {} 张）",
                    fetcher.new_calls.load(Ordering::SeqCst)
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert_eq!(
                fetcher.old_calls.load(Ordering::SeqCst),
                0,
                "旧季已经没人要的剧照一张都不该再下载"
            );
            for key in &old {
                assert!(
                    !service.was_requested(key),
                    "{key:?} 的「已请求」必须被解除，否则切回这一季时不会重新请求"
                );
            }
        });
    }

    #[test]
    fn leaving_home_discards_queued_prefetch() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("测试 runtime");
        runtime.block_on(async {
            let dir = tempfile::tempdir().expect("临时目录");
            let ids: Vec<String> = (0..MAX_PREFETCH).map(|i| format!("p{i:03}")).collect();
            let local = local_with_items(dir.path(), &ids);
            let db = Arc::new(Database::open_in_memory().expect("内存库"));
            let cache = Arc::new(
                ImageCache::new(dir.path().join("images"), db, IMAGE_CACHE_BUDGET)
                    .expect("缓存目录"),
            );
            let fetcher = Arc::new(GatedFetcher::new());
            let service = Arc::new(ImageService::new(
                Arc::clone(&cache),
                fetcher.clone() as Arc<dyn Fetcher>,
            ));
            let handle = runtime.handle().clone();
            let keys: Vec<ImageKey> = ids.iter().map(|id| ImageKey::poster(id.clone())).collect();
            service.request_prefetch(&local, keys.clone(), &handle, |_, _| {});
            // 等第一张预取真正发起（被 gate 拦住，其余在预取名额上排队）：
            // 固定 sleep 150ms 在负载高的 CI 上会等到“还没开始”，断言于是偶发红灯。
            let started = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while fetcher.prefetch_calls.load(Ordering::SeqCst) == 0 {
                assert!(
                    std::time::Instant::now() < started,
                    "10 秒内预取一张都没发起：request_prefetch 没有把任务交给 runtime"
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert_eq!(
                fetcher.prefetch_calls.load(Ordering::SeqCst),
                1,
                "预取名额只有 1 个：第一张没放手前不能有第二张开始"
            );

            // 离开首页：排队中的预取必须作废。
            service.cancel_prefetch();
            fetcher.gate.add_permits(MAX_PREFETCH * 2);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let requested = keys.iter().filter(|key| service.was_requested(key)).count();
                if requested == 1 {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "排队中的预取没有被丢弃：仍有 {requested} 个键处于已请求状态"
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert_eq!(
                fetcher.prefetch_calls.load(Ordering::SeqCst),
                1,
                "离开首页后，尚未开始的预取不能再发下载"
            );
        });
    }

    // -----------------------------------------------------------------------
    // 刮削图片：合成 URL / 缓存键 / 下载分流
    // -----------------------------------------------------------------------

    #[test]
    fn scraped_and_server_images_have_distinct_keys() {
        let server = ImageSpec::new("42", ImageKind::Poster, POSTER_WIDTH, Some("v1".into()))
            .expect("服务端海报");
        let scraped = ImageSpec::from_scrape(
            &ImageKey::scraped_poster("42"),
            "https://image.tmdb.org/t/p/w500/a.jpg",
            POSTER_WIDTH,
        )
        .expect("刮削海报");

        assert_ne!(server.url, scraped.url, "两种图源的合成 URL 必须不同");
        assert_ne!(
            key_for(&server.url, None),
            key_for(&scraped.url, None),
            "缓存键不同（否则同键会命中旧图）"
        );
        // 磁盘文件名由缓存键派生，前缀即分桶名。
        assert_ne!(
            &key_for(&server.url, None)[..2],
            &key_for(&scraped.url, None)[..2],
            "磁盘分桶/文件名也不同"
        );
        assert_eq!(
            server.origin,
            ImageOrigin::Server(ProviderImageKind::Poster)
        );
        assert_eq!(scraped.origin, ImageOrigin::Remote);
        // 服务端键解析器永远不认刮削图，provider 分支根本进不去。
        assert!(parse_synthetic_url(&scraped.url).is_none());
        assert!(is_scrape_url(&scraped.url));
        assert!(!is_scrape_url(&server.url));
        // 刮削键不吃服务端图片种类：`from_scrape` 只接受三种 scraped kind。
        assert!(
            ImageSpec::from_scrape(&ImageKey::poster("42"), "https://img/a.jpg", POSTER_WIDTH)
                .is_none()
        );
    }

    #[test]
    fn scrape_url_roundtrips_the_real_url_with_its_own_query() {
        let real = "https://image.tmdb.org/t/p/w500/a.jpg?token=abc&size=2";
        let url = synthetic_scrape_url(ImageKind::ScrapedBackdrop, real, BACKDROP_WIDTH)
            .expect("合成刮削 URL");
        let parsed = parse_scrape_url(&url).expect("还原");
        assert_eq!(parsed.url, real, "真实地址里的查询串要原样还原");
        assert!(
            url.contains("w=1280"),
            "宽度要进合成 URL（缓存键的一部分）：{url}"
        );
        assert!(
            !url.contains("token=abc"),
            "真实地址的查询串要被百分号编码进 u=，不能裸露在同一个查询串里"
        );
        assert!(parse_scrape_url("nova-image://image/42/poster?w=300").is_none());
        assert!(parse_scrape_url(&url).is_some(), "https 的真实地址要能还原");
    }

    #[test]
    fn scrape_url_rejects_non_https_real_urls() {
        for real in [
            "http://host/a.jpg",
            "data:image/png;base64,AAAA",
            "file:///etc/passwd",
            "javascript:alert(1)",
        ] {
            let url = synthetic_scrape_url(ImageKind::ScrapedPoster, real, POSTER_WIDTH)
                .expect("合成 URL 本身能拼出来");
            assert!(
                parse_scrape_url(&url).is_none(),
                "u= 只接受 https，必须拒绝 {real}"
            );
        }
        let ok = synthetic_scrape_url(ImageKind::ScrapedPoster, "https://host/a.jpg", POSTER_WIDTH)
            .expect("https");
        assert_eq!(
            parse_scrape_url(&ok).expect("还原").url,
            "https://host/a.jpg"
        );
    }

    #[tokio::test]
    async fn scrape_urls_never_reach_the_provider_fetcher() {
        // 没有会话的 `ProviderFetcher` 一律返回 `Unavailable`（连请求都不发）。
        let routing = RoutingFetcher::new(None);
        let server_url = synthetic_url("42", "poster", POSTER_WIDTH, None).expect("服务端");
        assert!(
            matches!(
                routing.fetch(&server_url).await,
                Err(FetchError::Unavailable)
            ),
            "服务端图片没会话时是 Unavailable"
        );

        // 刮削图片走独立客户端：这里连不上（127.0.0.1:1），但错误绝不是
        // `Unavailable`——证明它没有走到 `ProviderFetcher`。
        let scraped_url = synthetic_scrape_url(
            ImageKind::ScrapedPoster,
            "https://127.0.0.1:1/never.jpg",
            POSTER_WIDTH,
        )
        .expect("刮削 URL");
        assert!(
            !matches!(
                routing.fetch(&scraped_url).await,
                Err(FetchError::Unavailable)
            ),
            "第三方请求不能经过 provider（否则会带上服务器令牌）"
        );

        // 反过来：刮削海报降级到服务端 `Thumb` 之后，请求必须改走
        // `ProviderFetcher`（带会话令牌），不能拿刚那个无令牌的刮削客户端去请
        // 服务端图。没会话时 `ProviderFetcher` 连请求都不发（`Unavailable`）。
        let mut item = item_with_images(None, None);
        item.images.thumb = Some("http://host/Items/42/Images/Thumb?tag=ttag".to_owned());
        let chain = ImageSpec::from_scrape(
            &ImageKey::scraped_poster("42"),
            "https://127.0.0.1:1/never.jpg",
            POSTER_WIDTH,
        )
        .expect("刮削海报")
        .with_server_poster_fallbacks(&item);
        let thumb = chain.fallback().expect("服务端 Thumb 兜底");
        assert!(
            matches!(
                routing.fetch(&thumb.url).await,
                Err(FetchError::Unavailable)
            ),
            "降级后的服务端图必须走 `ProviderFetcher`：{}",
            thumb.url
        );
    }
}
