// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 只读数据查询（调试通道 `servers` / `libraries` / `items` / `info`）。
//!
//! 这几条命令替代已删除的 `nova servers / libraries / items / info`：数据来源是**本地
//! 缓存**（`servers` / `items` / `libraries` 一个请求都不发），`info` 只有在
//! `"remote":true` 时才向服务端读一次详情与资源——**只读**，不写缓存、不报进度。
//!
//! 输出约束（与 `debug::sanitize` 一起保证）：
//! - 地址只给 scheme + host(+port)，**不带 query 与令牌**；
//! - 令牌 / `api_key` / 凭证键名一个都不出现（`servers` 只报"凭证可用：是/否"）；
//! - 服务端资源的 `url`（外挂字幕直链）带令牌，一律不输出，只报"有外挂地址"。

use std::time::Duration;

use nova_core::{AuthState, MediaItem, MediaSource, MediaStream, ProviderIds, StreamKind};
use nova_provider::MediaProvider;
use serde_json::{Value, json};

use crate::images::ImageService;
use crate::local::Local;
use crate::scrape::Overlay;

/// `servers`：已保存的服务器（id / 名称 / 类型 / host / 认证状态 / 是否当前）。
pub(crate) fn servers(local: &Local) -> Result<Value, String> {
    let servers = local.db.servers().map_err(|error| error.to_string())?;
    let current = local.server_id();
    let mut rows = Vec::with_capacity(servers.len());
    for server in &servers {
        let credential_key = match &server.info.auth {
            AuthState::Authorized { credential_key, .. } => Some(credential_key.clone()),
            _ => None,
        };
        // 凭证存储里到底有没有令牌：只报布尔，不回显键名 / 值。
        let token_available = match &credential_key {
            Some(key) => local
                .credentials
                .get(key)
                .ok()
                .flatten()
                .is_some_and(|token| !token.is_empty()),
            None => false,
        };
        let (scheme, host) = split_host(&server.info.base_url);
        rows.push(json!({
            "id": server.info.id.as_str(),
            "name": server.info.name,
            "kind": server.info.kind.display_name(),
            "scheme": scheme,
            "host": host,
            "auth": auth_text(&server.info.auth),
            "user_name": server.info.auth.user_name(),
            "plaintext": server.info.is_plaintext(),
            "token_available": token_available,
            "current": current.as_ref() == Some(&server.info.id),
            "last_seen_at": server.last_seen_at,
        }));
    }
    Ok(json!({
        "ok": true,
        "count": rows.len(),
        "current": current.as_ref().map(|id| id.as_str().to_owned()),
        "servers": rows,
    }))
}

/// `libraries`：缓存里这台服务器的媒体库（服务端顺序）。
pub(crate) fn libraries(local: &Local) -> Result<Value, String> {
    let server = require_server(local)?;
    let libraries = local
        .db
        .libraries(&server.info.id)
        .map_err(|error| error.to_string())?;
    Ok(json!({
        "ok": true,
        "server": server.info.id.as_str(),
        "count": libraries.len(),
        "libraries": libraries.iter().map(|library| json!({
            "id": library.id.as_str(),
            "name": library.name,
            "kind": kind_text(library.kind),
            "collection_type": library.collection_type,
            "item_count": library.item_count,
        })).collect::<Vec<_>>(),
    }))
}

/// `items`：某个父项（媒体库 / 剧集 / 季）的子项，只读本地缓存。
pub(crate) fn items(
    local: &Local,
    images: &ImageService,
    parent: &str,
    limit: Option<u32>,
    search: Option<&str>,
) -> Result<Value, String> {
    let server = require_server(local)?;
    let parent = nova_core::ItemId::new(parent.to_owned());
    // 与已删除的 `nova items --cached` 同一条规则：先按父项查；缓存里的条目可能没有
    // `ParentId`（列表响应不提供，实测 Jellyfin），这时按顶层列出，别把同步过的库
    // 显示成空库。
    let mut entries = local
        .db
        .children(&server.info.id, Some(&parent))
        .map_err(|error| error.to_string())?;
    let mut note = None;
    if entries.is_empty() {
        let top = local
            .db
            .children(&server.info.id, None)
            .map_err(|error| error.to_string())?;
        if !top.is_empty() {
            entries = top;
            note = Some("缓存里的条目没有 ParentId，已按顶层列出".to_owned());
        }
    }
    let mut matched = entries.len();
    if let Some(term) = search.map(str::trim).filter(|term| !term.is_empty()) {
        let needle = term.to_lowercase();
        entries.retain(|item| {
            item.title.to_lowercase().contains(&needle)
                || item.sort_title.to_lowercase().contains(&needle)
        });
        matched = entries.len();
    }
    let limit = limit.unwrap_or(200) as usize;
    entries.truncate(limit);
    let total_cached = local
        .db
        .item_count(&server.info.id)
        .map_err(|error| error.to_string())?;
    // 海报槽位实际会显示哪一级图源：没 `Primary` 的条目走的是刮削海报 / 服务端
    // `Thumb` / `Backdrop` 兜底，光看 `images.poster` 会误报“没有海报”。
    // 刮削缓存一次性批量读（与服务端 `items` 一样零请求）。
    let ids: Vec<nova_core::ItemId> = entries.iter().map(|entry| entry.id.clone()).collect();
    let overlay = Overlay::load(&local.db, &server.info.id, &ids, &local.scrape_settings());
    Ok(json!({
        "ok": true,
        "server": server.info.id.as_str(),
        "parent": parent.as_str(),
        "data_source": "cache",
        "matched": matched,
        "returned": entries.len(),
        "cached_total": total_cached,
        "note": note,
        "items": entries
            .iter()
            .map(|entry| item_brief(entry, poster_source_of(entry, &overlay, images)))
            .collect::<Vec<_>>(),
    }))
}

/// `info`：一条条目的详情（版本 / 音轨 / 字幕轨 / 续播点 / 刮削字段）。
///
/// `remote` 为真时**先**由调用方向服务端取一次（见 [`fetch_remote`]），把结果写进
/// 本函数的 `item` / `sources`；本地模式（`remote:false`）只读缓存。
pub(crate) fn info(
    local: &Local,
    images: &ImageService,
    item: &str,
    origin: &'static str,
) -> Result<Value, String> {
    let server = require_server(local)?;
    let id = nova_core::ItemId::new(item.to_owned());
    let media = local
        .db
        .item(&server.info.id, &id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| {
            format!("本地缓存里没有条目 {item}（先打开一次详情，或用 info remote:true）")
        })?;
    let sources = local
        .db
        .sources(&server.info.id, &id)
        .map_err(|error| error.to_string())?;
    let resume_rank = local
        .db
        .resume_rank(&server.info.id, &id)
        .map_err(|error| error.to_string())?;
    let settings = local.scrape_settings();
    let overlay = Overlay::load_detail(
        &local.db,
        &server.info.id,
        std::slice::from_ref(&id),
        &settings,
    );
    let scraped = overlay.fields_from_scrape(&media);
    let poster_source = poster_source_of(&media, &overlay, images);
    let resume_at = crate::views::preferences_or_default(&local.db);
    let resume = nova_playback::resume_position_for_item(&media, &resume_at);
    Ok(info_json(
        &server.info.id,
        &media,
        &sources,
        InfoExtras {
            origin,
            resume,
            resume_rank,
            scrape_enabled: settings.enabled,
            scraped,
            poster_source,
        },
    ))
}

/// 服务端只读查询：一次详情 + 一次资源（**不写缓存、不上报**）。
pub(crate) async fn fetch_remote(
    provider: &dyn MediaProvider,
    item_id: &str,
) -> Result<(MediaItem, Vec<MediaSource>), String> {
    let id = nova_core::ItemId::new(item_id.to_owned());
    let item = provider
        .item(&id)
        .await
        .map_err(|error| error.to_string())?;
    let sources = provider
        .sources(&id)
        .await
        .map_err(|error| error.to_string())?;
    Ok((item, sources))
}

/// 把服务端取回的条目 / 资源拼成与本地模式同形的 `info` 回包。
pub(crate) fn info_remote(
    local: &Local,
    images: &ImageService,
    media: &MediaItem,
    sources: &[MediaSource],
) -> Result<Value, String> {
    let server = require_server(local)?;
    let prefs = crate::views::preferences_or_default(&local.db);
    let resume = nova_playback::resume_position_for_item(media, &prefs);
    let settings = local.scrape_settings();
    let overlay = Overlay::load_detail(
        &local.db,
        &server.info.id,
        std::slice::from_ref(&media.id),
        &settings,
    );
    let scraped = overlay.fields_from_scrape(media);
    let poster_source = poster_source_of(media, &overlay, images);
    let resume_rank = local
        .db
        .resume_rank(&server.info.id, &media.id)
        .map_err(|error| error.to_string())?;
    Ok(info_json(
        &server.info.id,
        media,
        sources,
        InfoExtras {
            origin: "server",
            resume,
            resume_rank,
            scrape_enabled: settings.enabled,
            scraped,
            poster_source,
        },
    ))
}

/// 解析 `play` 命令的起播条目：剧集按界面同一规则选一集，季 / 其他容器报错。
///
/// 这是旧 `--play` 的坑：它直接把传进来的 id 交给播放页，剧集 id 会得到一个没有
/// 资源的"剧集卡"（播放器把它当电影，取直链失败 / 播错片）。现在按**详情页 hero
/// 的播放目标**（`Local::series_hero_play`，含服务端 NextUp 与本地规则）解析。
pub(crate) fn resolve_play_target(
    local: &Local,
    item: &str,
) -> Result<(String, Option<String>), String> {
    let id = nova_core::ItemId::new(item.to_owned());
    let media = local
        .cached_item(&id)
        .ok_or_else(|| format!("本地缓存里没有条目 {item}（先打开一次详情，或 refresh 一次）"))?;
    match media.kind {
        nova_core::MediaKind::Movie | nova_core::MediaKind::Episode => Ok((item.to_owned(), None)),
        nova_core::MediaKind::Series => match local.series_hero_play(item) {
            Some(play) => Ok((
                play.target,
                Some(format!("剧集 {item} 按「{}」选了一集", play.label)),
            )),
            None => Err(format!(
                "剧集 {item} 缓存里没有可播的集（先打开一次详情让选集落地，或 refresh）"
            )),
        },
        nova_core::MediaKind::Season => Err(format!(
            "季 {item} 不能直接播放：用剧集 id（自动选一集）或单集 id"
        )),
    }
}

// ---------------------------------------------------------------------------
// JSON 片段
// ---------------------------------------------------------------------------

/// `info` 里不来自 `MediaItem` 的那几项（来源 / 续播 / 刮削）。
struct InfoExtras {
    /// `cache` 或 `server`。
    origin: &'static str,
    /// 续播点（与起播同一套偏好判定）。
    resume: Duration,
    /// 服务端 Resume 顺序的落库值。
    resume_rank: Option<i64>,
    /// 刮削开关是否生效（关闭时 `Overlay` 是空的，`scraped` 也是空）。
    scrape_enabled: bool,
    /// 实际来自刮削的字段。
    scraped: Vec<&'static str>,
    /// 海报槽位实际会显示的图源（见 [`poster_source_of`]）。
    poster_source: &'static str,
}

fn info_json(
    server: &nova_core::ServerId,
    media: &MediaItem,
    sources: &[MediaSource],
    extras: InfoExtras,
) -> Value {
    let InfoExtras {
        origin,
        resume,
        resume_rank,
        scrape_enabled,
        scraped,
        poster_source,
    } = extras;
    json!({
        "ok": true,
        "server": server.as_str(),
        "data_source": origin,
        "item": item_brief(media, poster_source),
        "played": media.user_data.played,
        "play_count": media.user_data.play_count,
        "favorite": media.user_data.favorite,
        // 续播点使用与起播同一套偏好判定（`resume_position_for_item`），不另算一份。
        "resume_secs": resume.as_secs(),
        "resume_rank": resume_rank,
        "provider_ids": provider_ids(&media.provider_ids),
        "date_created": media.date_created,
        "last_played_date": media.user_data.last_played_date,
        "overview_len": media.overview.as_ref().map(|text| text.chars().count()),
        "scrape": { "enabled": scrape_enabled, "fields": scraped },
        "sources": sources.iter().map(source_json).collect::<Vec<_>>(),
    })
}

/// 条目简要：`poster_source` 是实际会显示的海报图源。
///
/// `has_poster` 保留字段名，语义是“**最终有图可显示**”（`poster_source != "none"`），
/// 不再是“服务端 `images.poster` 非空”：没有 `Primary` 的条目靠刮削海报 / `Thumb` /
/// `Backdrop` 兜底层级照样能在卡片上出图，以前那种口径对它们一路误报 `false`。
fn item_brief(item: &MediaItem, poster_source: &'static str) -> Value {
    json!({
        "id": item.id.as_str(),
        "title": item.title,
        "sort_title": item.sort_title,
        "kind": kind_text(item.kind),
        "year": item.year,
        "runtime_secs": item.runtime.map(|runtime| runtime.as_secs()),
        "parent_id": item.parent_id.as_ref().map(|id| id.as_str().to_owned()),
        "index_number": item.index_number,
        "parent_index_number": item.parent_index_number,
        "child_count": item.child_count,
        "genres": item.genres,
        // 实际会显示的海报图源：`primary` / `scraped` / `thumb` / `backdrop` / `none`。
        // 取图顺序与图片服务同口径（见 `images::visible_poster_source`）。
        "poster_source": poster_source,
        "has_poster": poster_source != "none",
        "poster_tag": item.images.poster_tag,
        "has_backdrop": item.images.backdrop.is_some(),
    })
}

/// 条目海报槽位实际在用的图源（静态取图链 + 运行期降级后的实际层级）。
///
/// 降级记忆在图片服务的 [`RequestState::levels`]（`crate::images`）里，所以要
/// 把 `ImageService` 传进来；只看 `Overlay` 会永远报第一次请求的那一级。
fn poster_source_of(item: &MediaItem, overlay: &Overlay, images: &ImageService) -> &'static str {
    images.poster_source(item, overlay.poster_url(&item.id, item.kind).is_some())
}

fn provider_ids(ids: &ProviderIds) -> Value {
    json!({ "tmdb": ids.tmdb, "imdb": ids.imdb, "tvdb": ids.tvdb })
}

fn source_json(source: &MediaSource) -> Value {
    json!({
        "id": source.id.as_str(),
        "name": source.name,
        "container": source.container,
        "size": source.size,
        "bitrate": source.bitrate,
        "runtime_secs": source.runtime.map(|runtime| runtime.as_secs()),
        "video": source.video_stream().and_then(|stream| stream.video.as_ref()).map(|video| json!({
            "codec": source.video_stream().map(|stream| stream.codec.clone()).unwrap_or_default(),
            "width": video.width,
            "height": video.height,
            "bit_depth": video.bit_depth,
            "hdr": video.hdr.as_ref().map(|hdr| format!("{hdr:?}")),
        })),
        "streams": source.streams.iter().map(stream_json).collect::<Vec<_>>(),
    })
}

fn stream_json(stream: &MediaStream) -> Value {
    json!({
        "index": stream.index,
        "type": match stream.kind {
            StreamKind::Video => "video",
            StreamKind::Audio => "audio",
            StreamKind::Subtitle => "subtitle",
        },
        "codec": stream.codec,
        "language": stream.language.to_string(),
        "title": stream.title,
        "default": stream.is_default,
        "forced": stream.is_forced,
        "external": stream.is_external,
        // 外挂轨的直链带令牌：只报有没有，不给地址。
        "has_url": stream.url.is_some(),
        "channels": stream.audio.as_ref().and_then(|audio| audio.channels),
        "profile": stream.audio.as_ref().and_then(|audio| audio.profile.clone()),
        "format": stream.subtitle.as_ref().and_then(|subtitle| subtitle.format.clone()),
        "hearing_impaired": stream.subtitle.as_ref().is_some_and(|subtitle| subtitle.hearing_impaired),
    })
}

/// 地址只留 scheme + host(+port)：**query / 路径 / 令牌一律不输出**。
pub(crate) fn split_host(base_url: &str) -> (Option<String>, String) {
    match url::Url::parse(base_url) {
        Ok(parsed) => {
            let host = match (parsed.host_str(), parsed.port()) {
                (Some(host), Some(port)) => format!("{host}:{port}"),
                (Some(host), None) => host.to_owned(),
                (None, _) => String::new(),
            };
            (Some(parsed.scheme().to_owned()), host)
        }
        // 解析不了也不能原样回显（里面可能带 query / 令牌）。
        Err(_) => (None, "<无法解析的地址>".to_owned()),
    }
}

fn auth_text(auth: &AuthState) -> &'static str {
    match auth {
        AuthState::Authorized { .. } => "authorized",
        AuthState::Expired { .. } => "expired",
        AuthState::Unauthorized => "unauthorized",
    }
}

fn kind_text(kind: nova_core::MediaKind) -> &'static str {
    match kind {
        nova_core::MediaKind::Movie => "movie",
        nova_core::MediaKind::Series => "series",
        nova_core::MediaKind::Season => "season",
        nova_core::MediaKind::Episode => "episode",
    }
}

fn require_server(local: &Local) -> Result<nova_storage::StoredServer, String> {
    local.server().ok_or_else(|| {
        "没有选中的服务器（多台时先用 {\"cmd\":\"server\",\"id\":\"<id>\"} 选一台）".to_owned()
    })
}

#[cfg(test)]
mod tests {
    use nova_core::{ImageSet, MediaKind};

    use super::*;

    #[test]
    fn host_never_keeps_the_query_or_path() {
        let (scheme, host) = split_host("https://link00.okemby.org:8443/?api_key=SECRET&X=1");
        assert_eq!(scheme.as_deref(), Some("https"));
        assert_eq!(host, "link00.okemby.org:8443");
        let (_, host) = split_host("http://192.168.1.9:8096/emby");
        assert_eq!(host, "192.168.1.9:8096");
        // 解析不了的地址不能原样回显。
        let (scheme, host) = split_host("not a url?token=SECRET");
        assert!(scheme.is_none());
        assert!(!host.contains("SECRET"));
    }

    #[test]
    fn provider_ids_and_streams_never_carry_urls() {
        let stream = MediaStream {
            index: 2,
            kind: StreamKind::Subtitle,
            codec: "srt".to_owned(),
            language: nova_core::Language::new("zh"),
            title: Some("简体".to_owned()),
            is_default: false,
            is_forced: false,
            is_external: true,
            url: Some("https://h/sub.srt?api_key=SECRET".to_owned()),
            video: None,
            audio: None,
            subtitle: Some(nova_core::SubtitleDetails {
                format: Some("srt".to_owned()),
                hearing_impaired: false,
            }),
        };
        let value = stream_json(&stream).to_string();
        assert!(value.contains("\"has_url\":true"), "{value}");
        assert!(!value.contains("SECRET"), "{value}");
        assert!(!value.contains("api_key"), "{value}");
    }

    const SERVER: &str = "srv-debug";

    fn server_id() -> nova_core::ServerId {
        nova_core::ServerId::new(SERVER)
    }

    fn database(dir: &std::path::Path, items: &[MediaItem]) -> nova_storage::Database {
        let db = nova_storage::Database::open(dir.join("nova.db")).expect("建库");
        db.upsert_server(
            &nova_core::ServerInfo {
                id: server_id(),
                kind: nova_core::ServerKind::Jellyfin,
                name: "调试探针".to_owned(),
                base_url: "http://127.0.0.1:8096".to_owned(),
                version: None,
                user_id: None,
                auth: nova_core::AuthState::Unauthorized,
                metadata_language: nova_core::Language::undetermined(),
            },
            1,
        )
        .expect("写服务器");
        db.upsert_items(&server_id(), items, 1).expect("写条目");
        db
    }

    /// 一条没有任何图片的电影。
    fn bare_item(id: &str) -> MediaItem {
        MediaItem {
            id: nova_core::ItemId::new(id),
            kind: MediaKind::Movie,
            title: format!("条目 {id}"),
            sort_title: String::new(),
            original_title: None,
            year: Some(2021),
            overview: None,
            genres: Vec::new(),
            runtime: None,
            parent_id: None,
            parent_index_number: None,
            index_number: None,
            index_number_end: None,
            child_count: None,
            images: ImageSet::default(),
            user_data: nova_core::UserData::default(),
            provider_ids: Default::default(),
            date_created: None,
        }
    }

    /// 写一条只带海报地址的刮削行。
    fn write_poster_row(db: &nova_storage::Database, item: &str) {
        let row = nova_storage::ScrapeRow {
            source: nova_storage::ScrapeSource::Tmdb,
            external_id: Some("42".to_owned()),
            status: nova_storage::ScrapeStatus::Ok,
            overview: None,
            overview_lang: None,
            poster_url: Some("https://img.invalid/poster.jpg".to_owned()),
            poster_credit: None,
            backdrop_url: None,
            backdrop_credit: None,
            page_url: None,
            episodes: None,
            fetched_at: 10,
            fail_count: 0,
            next_retry_at: None,
        };
        assert!(
            db.upsert_scrape_row(&server_id(), &nova_core::ItemId::new(item), &row)
                .expect("写刮削行")
        );
    }

    /// 调试通道测试用的图片服务：只关心 `RequestState`，
    /// 下载器只用来跑真实的降级链路。
    fn image_service(
        dir: &std::path::Path,
        fetcher: std::sync::Arc<dyn nova_images::Fetcher>,
    ) -> crate::images::ImageService {
        let cache_db =
            std::sync::Arc::new(nova_storage::Database::open_in_memory().expect("内存库"));
        let cache = std::sync::Arc::new(
            nova_images::ImageCache::new(
                dir.join("images"),
                cache_db,
                crate::images::IMAGE_CACHE_BUDGET,
            )
            .expect("缓存目录"),
        );
        crate::images::ImageService::new(cache, fetcher)
    }

    fn poster_source_for(
        db: &nova_storage::Database,
        images: &crate::images::ImageService,
        item: &MediaItem,
        scrape_enabled: bool,
    ) -> &'static str {
        let settings = crate::scrape::ScrapeSettings {
            enabled: scrape_enabled,
            // TMDB 行没有 key 就完全不参与（方案 §12.2）：这里给一个假 key，
            // 只关心“有刮削海报时 `poster_source` 会不会报出来”。
            tmdb_key: Some("0123456789abcdef0123456789abcdef".to_owned()),
            ..crate::scrape::ScrapeSettings::default()
        };
        let overlay = Overlay::load(db, &server_id(), std::slice::from_ref(&item.id), &settings);
        poster_source_of(item, &overlay, images)
    }

    /// `poster_source` 报**实际会显示**的那一级，而不是“有没有服务端 `Primary`”：
    /// 以前 `has_poster` 只看 `images.poster`，`Thumb` / `Backdrop` / 刮削海报兜底
    /// 生效时一路误报 `false`。
    #[test]
    fn poster_source_reports_the_fallback_level() {
        let dir = tempfile::tempdir().expect("临时目录");
        let mut primary = bare_item("primary");
        primary.images.poster = Some("http://127.0.0.1:8096/Items/primary/Images/Primary".into());
        let mut thumb = bare_item("thumb");
        thumb.images.thumb = Some("http://127.0.0.1:8096/Items/thumb/Images/Thumb".into());
        let mut backdrop = bare_item("backdrop");
        backdrop.images.backdrop =
            Some("http://127.0.0.1:8096/Items/parent/Images/Backdrop".into());
        let scraped = bare_item("scraped");
        let bare = bare_item("bare");
        let db = database(
            dir.path(),
            &[
                primary.clone(),
                thumb.clone(),
                backdrop.clone(),
                scraped.clone(),
                bare.clone(),
            ],
        );
        write_poster_row(&db, "scraped");
        let images = image_service(
            dir.path(),
            std::sync::Arc::new(crate::images::ProviderFetcher::new(None)),
        );

        for (item, enabled, want) in [
            (&primary, true, "primary"),
            // 没有 `Primary` 时刮削海报排在服务端兜底前面。
            (&scraped, true, "scraped"),
            // 关掉刮削这一级就不存在。
            (&scraped, false, "none"),
            (&thumb, true, "thumb"),
            (&backdrop, true, "backdrop"),
            (&bare, true, "none"),
        ] {
            let reported = poster_source_for(&db, &images, item, enabled);
            assert_eq!(reported, want, "条目 {}", item.id);
            // `has_poster` 的语义是“**最终有图可显示**”：靠 `Thumb` / `Backdrop` /
            // 刮削海报兜底的条目也有图，以前那种“服务端 `images.poster` 非空”的
            // 口径对它们一路误报 `false`。
            let brief = item_brief(item, reported);
            assert_eq!(brief["poster_source"], want, "条目 {}", item.id);
            assert_eq!(brief["has_poster"], want != "none", "条目 {}", item.id);
        }
    }

    /// 运行期降级后 `poster_source` 要报**实际在用**的那一级（`RequestState::levels`），
    /// 而不是启动时静态选定的第一次请求那一级。
    ///
    /// 修复前总是报 `scraped`：刮削海报 404 已经降到服务端 `Thumb`，调试通道却
    /// 看不到这个降级，排障时会以为还在用第三方图。
    #[test]
    fn poster_source_reports_the_runtime_fallback_level() {
        const PNG_1X1: &[u8] = &[
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9c, 0x63, 0x38, 0x61, 0xa3, 0xf1, 0x1f, 0x00, 0x05, 0x28, 0x02, 0x2c, 0x27, 0xfa,
            0x01, 0xdb, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ];

        /// 刮削图（第三方）404，服务端兜底层正常返回。
        struct ScrapeFails;

        impl nova_images::Fetcher for ScrapeFails {
            fn fetch<'a>(&'a self, url: &'a str) -> nova_images::FetchFuture<'a> {
                Box::pin(async move {
                    if url.starts_with("nova-scrape://") {
                        return Err(nova_images::FetchError::Http {
                            status: 404,
                            endpoint: nova_images::endpoint_of(url),
                        });
                    }
                    Ok(PNG_1X1.to_vec())
                })
            }
        }

        let dir = tempfile::tempdir().expect("临时目录");
        let mut scraped = bare_item("scraped");
        scraped.images.thumb = Some("http://127.0.0.1:8096/Items/scraped/Images/Thumb".to_owned());
        let db = database(dir.path(), &[scraped.clone()]);
        write_poster_row(&db, "scraped");
        let images = image_service(dir.path(), std::sync::Arc::new(ScrapeFails));

        let spec = crate::images::ImageSpec::from_scrape(
            &nova_ui::ImageKey::scraped_poster("scraped"),
            "https://img.invalid/poster.jpg",
            crate::images::POSTER_WIDTH,
        )
        .expect("刮削海报请求")
        .with_server_poster_fallbacks(&scraped);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("测试 runtime");
        let loaded = runtime
            .block_on(images.load(&spec))
            .expect("刮削海报 404 后应当降到服务端 Thumb");
        assert_eq!(loaded.0, spec.key);

        let settings = crate::scrape::ScrapeSettings {
            enabled: true,
            tmdb_key: Some("0123456789abcdef0123456789abcdef".to_owned()),
            ..crate::scrape::ScrapeSettings::default()
        };
        let overlay = Overlay::load(
            &db,
            &server_id(),
            std::slice::from_ref(&scraped.id),
            &settings,
        );
        let reported = poster_source_of(&scraped, &overlay, &images);
        assert_eq!(reported, "thumb", "降级后要报实际在用的 Thumb");
    }
}
