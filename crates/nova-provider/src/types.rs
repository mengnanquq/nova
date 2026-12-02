// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! [`MediaProvider`](crate::MediaProvider) 的入参与返回值。
//!
//! 这些类型只描述"向服务端问什么"与"服务端回来了什么形状的一页"，
//! 具体字段全部落到 [`nova_core`] 的统一模型上。

use std::fmt;

use nova_core::{ItemId, MediaItem, MediaKind, ServerKind, SourceId};

/// 单条外挂字幕的字节上限。
///
/// 服务端返回的 `DeliveryUrl` 是普通 HTTP 响应，不能被无限读进内存：
/// 下到一个视频文件、或者服务端被换成一个生成器，都会把播放器拖垮。
/// 10 MiB 足够容纳正常字幕（几百 KiB），又远小于一个视频。
pub const MAX_EXTERNAL_SUBTITLE_BYTES: usize = 10 * 1024 * 1024;

// 共享领域类型定义在 `nova-core`（单一定义）；这里 re-export，保持
// `nova_provider::{Library, Page, SortBy}` 这条公共路径不变。
// `SortBy::as_api()` 仍是固有方法（定义在 core），只 import 旧路径的调用方无需改动。
pub use nova_core::{Library, Page, SortBy};

/// 条目查询条件。
///
/// 所有字段都是可选的：默认是"从服务端根目录开始、不限类型、按服务端默认顺序"。
/// 分页沿用服务端的 `StartIndex` / `Limit` 语义：`limit` 为 `None` 表示不分页。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ItemQuery {
    /// 父条目（媒体库、剧集、季）。`None` 表示不按父条目过滤。
    pub parent: Option<ItemId>,
    /// 只要这些类型；空表示不限类型。
    pub kinds: Vec<MediaKind>,
    /// 搜索关键字。
    pub search: Option<String>,
    /// 排序字段。
    pub sort: Option<SortBy>,
    /// 起始偏移（0 起）。
    pub start: Option<u32>,
    /// 最多返回多少条。
    pub limit: Option<u32>,
}

impl ItemQuery {
    /// 空查询。
    pub fn new() -> Self {
        Self::default()
    }

    /// 只查某个父条目（媒体库 / 剧集 / 季）下的条目。
    pub fn in_parent(parent: ItemId) -> Self {
        Self {
            parent: Some(parent),
            ..Self::default()
        }
    }

    /// 限定条目类型。
    pub fn with_kinds(mut self, kinds: impl IntoIterator<Item = MediaKind>) -> Self {
        self.kinds = kinds.into_iter().collect();
        self
    }

    /// 搜索关键字。
    pub fn with_search(mut self, term: impl Into<String>) -> Self {
        self.search = Some(term.into());
        self
    }

    /// 指定排序。
    pub fn with_sort(mut self, sort: SortBy) -> Self {
        self.sort = Some(sort);
        self
    }

    /// 分页。
    pub fn paged(mut self, start: u32, limit: u32) -> Self {
        self.start = Some(start);
        self.limit = Some(limit);
        self
    }
}

/// 一次直接子项查询（`children()`）的报告。
///
/// 为什么要带 `dropped_virtual`：缺失集（`LocationType == "Virtual"`，服务端没抓到
/// 文件）会被丢弃，但它们**不能被当成“服务端删了这些集”**——NAS / 挂载点掉线时
/// 整季都会变成 `Virtual`。调用方拿这个计数决定能不能按“完整列表”去清理本地缓存。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChildrenReport {
    /// 映射后的子项（缺失集已被丢弃）。
    pub items: Vec<MediaItem>,
    /// 因为 `LocationType == "Virtual"` 被丢弃的条数。
    pub dropped_virtual: usize,
}

/// 服务端公开（无需登录）的自我介绍：`GET /System/Info/Public` 的可信子集。
///
/// 这是**窄**结构体，故意只装描述服务器本身的字段：
///
/// - 没有 `auth` / `user_id`：这两个字段描述的是**当前会话**，公开接口给不出来。
///   让一个 `auth = Unauthorized`、`user_id = None` 的完整
///   [`ServerInfo`](nova_core::ServerInfo) 到处流动，很容易被误当成“完整信息”
///   写进本地记录，把已登录状态覆盖成未认证（踩过这个坑）。
/// - 没有 `base_url` / `metadata_language`：这些是本机配置，不是服务端自述。
///
/// 需要完整 [`ServerInfo`](nova_core::ServerInfo) 时用
/// [`MediaProvider::server_info`](crate::MediaProvider::server_info)（本地快照，含会话字段），
/// 或者只为“把名字 / 版本合并进本地记录”用
/// [`MediaProvider::public_info_as_server_info`](crate::MediaProvider::public_info_as_server_info)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicServerInfo {
    /// 服务器显示名（服务端自称；服务端没给时退回本机已有的显示名）。
    pub name: String,
    /// 服务端版本；个别分支（或 `/System/Info/Public` 缺字段时）为 `None`。
    pub version: Option<String>,
    /// 服务端类型（`ProductName` 判定，Emby 独有字段兜底，最后回退构造时的 flavor）。
    pub kind: ServerKind,
    /// 服务端自报的 `Id`（`/System/Info/Public` 的 `Id`）。
    ///
    /// **不是**本机分配的 [`ServerId`](nova_core::ServerId)：前者属于服务端，
    /// 后者属于本地记录（凭证键、SQLite 主键都按它算），两者不要互相覆盖。
    pub id: Option<String>,
}

/// 图片种类。取值为服务端 `Images/{Type}` 路径段。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageKind {
    /// 竖版海报。
    Poster,
    /// 横版背景图。
    Backdrop,
    /// 标题 logo。
    Logo,
    /// 缩略图 / 截图。
    Thumb,
}

/// 经 provider 取回的外挂字幕字节。
///
/// 刻意**不含**原始地址：调用方只需要字节与一个安全的文件扩展名，
/// 地址（可能带查询串）不进模型、日志或临时文件名。
pub struct SubtitleDownload {
    /// 字幕文件内容。
    pub bytes: Vec<u8>,
    /// 落盘用的扩展名（只含 ASCII 字母数字，如 `srt` / `ass` / `sup`）。
    pub extension: String,
}

impl fmt::Debug for SubtitleDownload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 不打印正文：几十万字节既没有诊断价值，也可能带字幕内容。
        f.debug_struct("SubtitleDownload")
            .field("bytes", &self.bytes.len())
            .field("extension", &self.extension)
            .finish()
    }
}

impl ImageKind {
    /// 服务端路径里的类型名。
    pub fn as_api(self) -> &'static str {
        match self {
            Self::Poster => "Primary",
            Self::Backdrop => "Backdrop",
            Self::Logo => "Logo",
            Self::Thumb => "Thumb",
        }
    }
}

/// 一次图片请求。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageRequest {
    /// 条目。
    pub item: ItemId,
    /// 图片种类。
    pub kind: ImageKind,
    /// 期望宽度（服务端按此缩放，保持宽高比）。
    pub width: Option<u32>,
    /// 图片版本标记（`ImageTags` 里的值），用于让缓存随服务端图片更新而失效。
    pub tag: Option<String>,
}

impl ImageRequest {
    /// 构造请求。
    pub fn new(item: ItemId, kind: ImageKind) -> Self {
        Self {
            item,
            kind,
            width: None,
            tag: None,
        }
    }

    /// 指定宽度。
    pub fn with_width(mut self, width: u32) -> Self {
        self.width = Some(width);
        self
    }

    /// 指定版本标记。
    pub fn with_tag(mut self, tag: impl Into<String>) -> Self {
        self.tag = Some(tag.into());
        self
    }
}

/// 一次 `PlaybackInfo` 的结果：资源列表 + **这一次**响应自带的会话标识。
///
/// 两个字段必须来自**同一个**响应：分开取（先 [`sources`](crate::MediaProvider::sources)
/// 再 [`latest_play_session_id`](crate::MediaProvider::latest_play_session_id)）不是原子的，
/// 中间插进来的详情页刷新会把条目上的"最近一次"换成别人的 `PlaySessionId`。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlaybackSources {
    /// 可播放资源（同一部片的多个版本各算一个）。
    pub sources: Vec<nova_core::MediaSource>,
    /// 这一次 `PlaybackInfo` 给出的 `PlaySessionId`（`None` = 服务端没给 / 没取到）。
    ///
    /// 上报进度时要原样带回，见 [`nova_core::PlaybackProgress::play_session_id`]。
    pub play_session_id: Option<String>,
}

/// 一个可播放的直链。
///
/// **地址查询串里带着访问令牌**（播放器只接受一条裸地址，无法附加认证头），
/// 所以这个类型的 `Debug` 与 `Display` 都会把查询串替换成 `?<redacted>`。
/// 取真实地址必须显式调用 [`StreamTarget::url`]。
#[derive(Clone, PartialEq, Eq)]
pub struct StreamTarget {
    url: String,
    item_id: ItemId,
    source_id: SourceId,
    plaintext: bool,
}

impl StreamTarget {
    /// 由适配层构造。
    pub(crate) fn new(url: String, item_id: ItemId, source_id: SourceId, plaintext: bool) -> Self {
        Self {
            url,
            item_id,
            source_id,
            plaintext,
        }
    }

    /// 真实播放地址。
    ///
    /// 这是本 crate 里唯一会返回含令牌字符串的方法：**不要**把它写进日志、
    /// 错误信息或崩溃报告。需要记录时用 `{:?}` 打印整个结构体（查询串会被抹掉）。
    pub fn url(&self) -> &str {
        &self.url
    }

    /// 条目。
    pub fn item_id(&self) -> &ItemId {
        &self.item_id
    }

    /// 资源。
    pub fn source_id(&self) -> &SourceId {
        &self.source_id
    }

    /// 服务器地址是否为明文 HTTP（局域网自建场景），界面应据此提示用户。
    pub fn is_plaintext(&self) -> bool {
        self.plaintext
    }
}

impl fmt::Debug for StreamTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamTarget")
            .field("item_id", &self.item_id)
            .field("source_id", &self.source_id)
            .field("plaintext", &self.plaintext)
            .field("url", &format_args!("{}", redact_query(&self.url)))
            .finish()
    }
}

impl fmt::Display for StreamTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&redact_query(&self.url))
    }
}

/// 把地址的查询串（以及片段）替换成 `<redacted>`。
///
/// 播放直链里的 `api_key` 就在查询串里；片段里也不允许出现任何东西。
pub(crate) fn redact_query(url: &str) -> String {
    let head = url.split(['?', '#']).next().unwrap_or(url);
    if head.len() == url.len() {
        head.to_owned()
    } else {
        format!("{head}?<redacted>")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(url: &str) -> StreamTarget {
        StreamTarget::new(
            url.to_owned(),
            ItemId::new("item-1"),
            SourceId::new("src-1"),
            true,
        )
    }

    #[test]
    fn stream_target_debug_and_display_redact_the_query() {
        let target =
            target("http://nas.local:8096/Videos/i/stream?Static=true&api_key=SECRET-TOKEN");
        let debug = format!("{target:?}");
        assert!(!debug.contains("SECRET-TOKEN"), "Debug 泄漏令牌：{debug}");
        assert!(!debug.contains("api_key"), "Debug 泄漏查询串：{debug}");
        assert!(debug.contains("http://nas.local:8096/Videos/i/stream?<redacted>"));
        assert!(debug.contains("item-1"));
        assert!(debug.contains("plaintext: true"));

        let display = target.to_string();
        assert!(!display.contains("SECRET-TOKEN"));
        assert_eq!(display, "http://nas.local:8096/Videos/i/stream?<redacted>");

        // 真实地址仍然可取到。
        assert!(target.url().contains("SECRET-TOKEN"));
        assert_eq!(target.item_id().as_str(), "item-1");
        assert_eq!(target.source_id().as_str(), "src-1");
        assert!(target.is_plaintext());
    }

    #[test]
    fn redaction_handles_missing_query_and_fragment() {
        assert_eq!(redact_query("http://a/b"), "http://a/b");
        assert_eq!(redact_query("http://a/b?x=1"), "http://a/b?<redacted>");
        assert_eq!(redact_query("http://a/b#frag"), "http://a/b?<redacted>");
        assert_eq!(redact_query("http://a/b?x=1#frag"), "http://a/b?<redacted>");
    }

    #[test]
    fn item_query_builders() {
        let query = ItemQuery::in_parent(ItemId::new("lib"))
            .with_kinds([MediaKind::Movie])
            .with_search("blade")
            .with_sort(SortBy::PremiereDate)
            .paged(40, 20);
        assert_eq!(query.parent, Some(ItemId::new("lib")));
        assert_eq!(query.kinds, vec![MediaKind::Movie]);
        assert_eq!(query.search.as_deref(), Some("blade"));
        assert_eq!(query.sort, Some(SortBy::PremiereDate));
        assert_eq!(query.start, Some(40));
        assert_eq!(query.limit, Some(20));
        assert_eq!(ItemQuery::new(), ItemQuery::default());
    }

    #[test]
    fn api_names() {
        assert_eq!(ImageKind::Poster.as_api(), "Primary");
        assert_eq!(ImageKind::Backdrop.as_api(), "Backdrop");
        assert_eq!(ImageKind::Thumb.as_api(), "Thumb");
    }

    #[test]
    fn image_request_builders() {
        let request = ImageRequest::new(ItemId::new("i"), ImageKind::Poster)
            .with_width(600)
            .with_tag("abc");
        assert_eq!(request.width, Some(600));
        assert_eq!(request.tag.as_deref(), Some("abc"));
        assert_eq!(request.kind, ImageKind::Poster);
    }
}
