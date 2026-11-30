// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 合并层 / 触发 / 清理的回归测试（方案 §7 + §12）。

use std::sync::Arc;

use nova_core::{
    AuthState, ImageSet, ItemId, Language, MediaKind, ProviderIds, ServerId, ServerInfo, ServerKind,
};
use nova_storage::{Database, ScrapeSource, ScrapeStatus};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;

const SERVER: &str = "srv-scrape";

fn server_id() -> ServerId {
    ServerId::new(SERVER)
}

/// 临时目录里的真实 `Database`（含一台服务器 + 写进去的条目）。
fn database(dir: &std::path::Path, items: &[MediaItem]) -> Database {
    let db = Database::open(dir.join("nova.db")).expect("建库");
    db.upsert_server(
        &ServerInfo {
            id: server_id(),
            kind: ServerKind::Jellyfin,
            name: "刮削测试".to_owned(),
            base_url: "http://127.0.0.1:8096".to_owned(),
            version: None,
            user_id: None,
            auth: AuthState::Unauthorized,
            metadata_language: Language::undetermined(),
        },
        1,
    )
    .expect("写服务器");
    if !items.is_empty() {
        db.upsert_items(&server_id(), items, 1).expect("写条目");
    }
    db
}

fn item(kind: MediaKind, id: &str) -> MediaItem {
    MediaItem {
        kind,
        id: ItemId::new(id),
        title: format!("条目 {id}"),
        sort_title: String::new(),
        original_title: None,
        year: Some(2005),
        overview: None,
        genres: Vec::new(),
        runtime: None,
        parent_id: None,
        parent_index_number: None,
        index_number: None,
        index_number_end: None,
        child_count: None,
        images: ImageSet::default(),
        user_data: Default::default(),
        provider_ids: ProviderIds::default(),
        date_created: None,
    }
}

fn series_with_imdb() -> MediaItem {
    let mut series = item(MediaKind::Series, "67044");
    series.provider_ids.imdb = Some("tt0460681".to_owned());
    series
}

#[allow(clippy::too_many_arguments)]
fn write_row(
    db: &Database,
    item_id: &str,
    source: ScrapeSource,
    overview: Option<(&str, &str)>,
    poster: Option<&str>,
    backdrop: Option<&str>,
    episodes: Option<serde_json::Value>,
    fetched_at: i64,
) {
    let row = ScrapeRow {
        source,
        external_id: Some("42".to_owned()),
        status: ScrapeStatus::Ok,
        overview: overview.map(|(text, _lang)| text.to_owned()),
        overview_lang: overview.map(|(_text, lang)| lang.to_owned()),
        poster_url: poster.map(str::to_owned),
        poster_credit: None,
        backdrop_url: backdrop.map(str::to_owned),
        backdrop_credit: None,
        page_url: None,
        episodes,
        fetched_at,
        fail_count: 0,
        next_retry_at: None,
    };
    assert!(
        db.upsert_scrape_row(&server_id(), &ItemId::new(item_id), &row)
            .expect("写刮削行"),
        "写刮削行不该被跳过"
    );
}

fn episodes_json(entries: &[(u32, u32, &str, Option<&str>)]) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for (season, episode, overview, still) in entries {
        map.insert(
            format!("{season}:{episode}"),
            serde_json::json!({ "overview": overview, "still": still }),
        );
    }
    serde_json::Value::Object(map)
}

fn settings_with_key() -> ScrapeSettings {
    ScrapeSettings {
        enabled: true,
        tmdb_key: Some("0123456789abcdef0123456789abcdef".to_owned()),
        ..ScrapeSettings::default()
    }
}

fn settings_enabled() -> ScrapeSettings {
    ScrapeSettings::default().with_enabled()
}

/// 打开开关、指向 wiremock，并把限流调高（否则一条用例要等好几秒）。
fn settings_for(uri: &str) -> ScrapeSettings {
    ScrapeSettings {
        enabled: true,
        bases: BaseUrls::all(uri),
        rate_limits: RateLimits::new(1_000, 1_000, 1_000),
        ..ScrapeSettings::default()
    }
}

/// Wikidata → 英文维基的最小可用响应（只有简介，没有图片）。
async fn mount_en_wikipedia(mock: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/wikidata/w/api.php"))
        .and(query_param("list", "search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {"search": [{"title": "Q100"}]}
        })))
        .mount(mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/wikidata/w/api.php"))
        .and(query_param("action", "wbgetentities"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "entities": {"Q100": {"sitelinks": {"enwiki": {"title": "Some Series"}}}}
        })))
        .mount(mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/en/w/api.php"))
        .and(query_param("prop", "extracts"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {"pages": {"1": {
                "pageid": 1,
                "title": "Some Series",
                "extract": "维基简介"
            }}}
        })))
        .mount(mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/en/w/api.php"))
        .and(query_param("prop", "pageimages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {"pages": {"1": {"pageid": 1, "title": "Some Series"}}}
        })))
        .mount(mock)
        .await;
}

// ---------------------------------------------------------------------------
// 1. 只补空缺
// ---------------------------------------------------------------------------

#[test]
fn merge_prefers_server_and_fills_only_gaps() {
    let dir = tempfile::tempdir().expect("临时目录");
    let mut with_server = series_with_imdb();
    with_server.overview = Some("服务端简介".to_owned());
    with_server.images.poster = Some("http://host/Items/67044/Images/Primary".to_owned());
    let mut without = item(MediaKind::Movie, "m-empty");
    without.provider_ids.imdb = Some("tt2271315".to_owned());
    let db = database(dir.path(), &[with_server.clone(), without.clone()]);

    write_row(
        &db,
        "67044",
        ScrapeSource::TvMaze,
        Some(("刮削简介", "en")),
        Some("https://img/tvmaze.jpg"),
        Some("https://img/tvmaze-bd.jpg"),
        None,
        10,
    );
    write_row(
        &db,
        "m-empty",
        ScrapeSource::Wikipedia,
        Some(("维基简介", "zh")),
        Some("https://img/wiki.jpg"),
        None,
        None,
        10,
    );
    let settings = settings_enabled();
    let overlay = Overlay::load(
        &db,
        &server_id(),
        &[ItemId::new("67044"), ItemId::new("m-empty")],
        &settings,
    );

    let mut items = vec![with_server, without];
    overlay.apply(&mut items);
    assert_eq!(
        items[0].overview.as_deref(),
        Some("服务端简介"),
        "服务端简介优先，刮削不覆盖"
    );
    assert_eq!(
        items[1].overview.as_deref(),
        Some("维基简介"),
        "服务端为空时才补"
    );
    assert_eq!(
        overlay.poster_kind(&items[0]),
        nova_ui::ImageKind::Poster,
        "服务端有海报时用服务端的键"
    );
    assert_eq!(
        overlay.poster_kind(&items[1]),
        nova_ui::ImageKind::ScrapedPoster,
        "服务端没海报时用刮削的键"
    );
    assert_eq!(items[0].title, "条目 67044", "标题不动");
}

// ---------------------------------------------------------------------------
// 2. 来源优先级
// ---------------------------------------------------------------------------

#[test]
fn merge_priority_movie_is_tmdb_then_wikipedia() {
    let dir = tempfile::tempdir().expect("临时目录");
    let movie = item(MediaKind::Movie, "m1");
    let db = database(dir.path(), std::slice::from_ref(&movie));
    write_row(
        &db,
        "m1",
        ScrapeSource::Tmdb,
        Some(("TMDB 简介", "en")),
        Some("https://img/tmdb.jpg"),
        None,
        None,
        10,
    );
    write_row(
        &db,
        "m1",
        ScrapeSource::Wikipedia,
        Some(("维基简介", "en")),
        Some("https://img/wiki.jpg"),
        None,
        None,
        10,
    );
    let id = ItemId::new("m1");

    // 有 key：TMDB 优先。
    let overlay = Overlay::load(
        &db,
        &server_id(),
        std::slice::from_ref(&id),
        &settings_with_key(),
    );
    assert_eq!(
        overlay
            .overview(&id, MediaKind::Movie)
            .map(|(text, _, _)| text),
        Some("TMDB 简介")
    );
    assert_eq!(
        overlay.poster_url(&id, MediaKind::Movie),
        Some("https://img/tmdb.jpg")
    );

    // 没有 key：TMDB 不参与（方案 §12.2）。
    let overlay = Overlay::load(
        &db,
        &server_id(),
        std::slice::from_ref(&id),
        &settings_enabled(),
    );
    assert_eq!(
        overlay
            .overview(&id, MediaKind::Movie)
            .map(|(text, _, _)| text),
        Some("维基简介")
    );
    assert_eq!(
        overlay.poster_url(&id, MediaKind::Movie),
        Some("https://img/wiki.jpg")
    );
}

#[test]
fn merge_priority_series_is_tvmaze_then_tmdb_then_wikipedia() {
    let dir = tempfile::tempdir().expect("临时目录");
    let series = series_with_imdb();
    let db = database(dir.path(), std::slice::from_ref(&series));
    let id = ItemId::new("67044");
    write_row(
        &db,
        "67044",
        ScrapeSource::TvMaze,
        Some(("TVmaze 简介", "en")),
        Some("https://img/tvmaze.jpg"),
        None,
        None,
        10,
    );
    write_row(
        &db,
        "67044",
        ScrapeSource::Tmdb,
        Some(("TMDB 简介", "en")),
        Some("https://img/tmdb.jpg"),
        None,
        None,
        10,
    );
    write_row(
        &db,
        "67044",
        ScrapeSource::Wikipedia,
        Some(("维基简介", "en")),
        Some("https://img/wiki.jpg"),
        None,
        None,
        10,
    );

    let overlay = Overlay::load(
        &db,
        &server_id(),
        std::slice::from_ref(&id),
        &settings_with_key(),
    );
    assert_eq!(
        overlay
            .overview(&id, MediaKind::Series)
            .map(|(text, _, _)| text),
        Some("TVmaze 简介")
    );
    assert_eq!(
        overlay.poster_url(&id, MediaKind::Series),
        Some("https://img/tvmaze.jpg")
    );

    // 删掉 TVmaze 行 → 退到 TMDB；没有 key 时再退到维基。
    db.purge_source(ScrapeSource::TvMaze).expect("清 TVmaze");
    let overlay = Overlay::load(
        &db,
        &server_id(),
        std::slice::from_ref(&id),
        &settings_with_key(),
    );
    assert_eq!(
        overlay
            .overview(&id, MediaKind::Series)
            .map(|(text, _, _)| text),
        Some("TMDB 简介")
    );
    let overlay = Overlay::load(
        &db,
        &server_id(),
        std::slice::from_ref(&id),
        &settings_enabled(),
    );
    assert_eq!(
        overlay
            .overview(&id, MediaKind::Series)
            .map(|(text, _, _)| text),
        Some("维基简介")
    );
}

#[test]
fn overview_prefers_chinese_across_sources() {
    let dir = tempfile::tempdir().expect("临时目录");
    let series = series_with_imdb();
    let db = database(dir.path(), std::slice::from_ref(&series));
    let id = ItemId::new("67044");
    // 优先级更高的 TVmaze 只有英文，TMDB 有中文 → 中文优先（方案 §12.3）。
    write_row(
        &db,
        "67044",
        ScrapeSource::TvMaze,
        Some(("English summary", "en")),
        None,
        None,
        None,
        10,
    );
    write_row(
        &db,
        "67044",
        ScrapeSource::Tmdb,
        Some(("中文简介", "zh-Hans")),
        None,
        None,
        None,
        10,
    );
    let overlay = Overlay::load(
        &db,
        &server_id(),
        std::slice::from_ref(&id),
        &settings_with_key(),
    );
    assert_eq!(
        overlay.overview(&id, MediaKind::Series),
        Some(("中文简介", ScrapeSource::Tmdb, Some("zh-Hans"))),
        "跨来源也要中文优先，来源要跟着正文"
    );

    // 没有中文时按优先级取第一个（有 key 是 TvMaze，没 key 也还是 TvMaze）。
    db.purge_source(ScrapeSource::Tmdb).expect("清 TMDB");
    let overlay = Overlay::load(
        &db,
        &server_id(),
        std::slice::from_ref(&id),
        &settings_with_key(),
    );
    assert_eq!(
        overlay
            .overview(&id, MediaKind::Series)
            .map(|(text, _, _)| text),
        Some("English summary")
    );
}

/// 显示的简介来自 TMDB 时，署名必须也写 TMDB，并带 TMDB notice。
///
/// 回归背景：署名按优先级重新挑第一个有简介的来源，正文却按「中文优先跨来源」，
/// TVmaze(en) + TMDB(zh) 时显示 TMDB 的中文简介、署名却写 TVmaze，且漏掉 notice。
#[test]
fn overview_credit_follows_the_source_that_actually_displayed() {
    let dir = tempfile::tempdir().expect("临时目录");
    let series = series_with_imdb();
    let db = database(dir.path(), std::slice::from_ref(&series));
    write_row(
        &db,
        "67044",
        ScrapeSource::TvMaze,
        Some(("English summary", "en")),
        None,
        None,
        None,
        10,
    );
    write_row(
        &db,
        "67044",
        ScrapeSource::Tmdb,
        Some(("中文简介", "zh")),
        None,
        None,
        None,
        10,
    );
    let id = ItemId::new("67044");
    let overlay = Overlay::load(
        &db,
        &server_id(),
        std::slice::from_ref(&id),
        &settings_with_key(),
    );
    assert_eq!(
        overlay
            .overview(&id, MediaKind::Series)
            .map(|(text, source, _lang)| (text, source)),
        Some(("中文简介", ScrapeSource::Tmdb)),
        "正文来自 TMDB"
    );

    let credits = overlay.credits(&series);
    let texts: Vec<&str> = credits.iter().map(|line| line.text.as_str()).collect();
    assert!(
        texts.contains(&"简介：TMDB"),
        "署名必须跟着实际正文：{texts:?}"
    );
    assert!(
        !texts.contains(&"简介：TVmaze"),
        "不能把 TVmaze 署给 TMDB 的正文：{texts:?}"
    );
    assert!(
        texts.contains(&TMDB_NOTICE),
        "显示了 TMDB 字段就要带 notice：{texts:?}"
    );
    assert!(
        credits.iter().all(|line| line.url.is_empty()),
        "测试行里没有 page_url：不可点击"
    );
}

// ---------------------------------------------------------------------------
// 3. 关闭 / 解除匹配 ⇒ 不显示、不请求
// ---------------------------------------------------------------------------

#[test]
fn disabled_scrape_shows_no_cached_overlay() {
    let dir = tempfile::tempdir().expect("临时目录");
    let series = series_with_imdb();
    let db = database(dir.path(), std::slice::from_ref(&series));
    write_row(
        &db,
        "67044",
        ScrapeSource::TvMaze,
        Some(("刮削简介", "en")),
        Some("https://img/tvmaze.jpg"),
        None,
        None,
        10,
    );
    let settings = ScrapeSettings::disabled();
    let id = ItemId::new("67044");
    let overlay = Overlay::load(&db, &server_id(), std::slice::from_ref(&id), &settings);
    assert!(!overlay.has_rows(&id), "关闭时连已缓存的刮削也不显示");
    let mut items = vec![series];
    overlay.apply(&mut items);
    assert!(items[0].overview.is_none(), "关闭时不补简介");
    assert_eq!(
        overlay.poster_kind(&items[0]),
        nova_ui::ImageKind::Poster,
        "关闭时不换图片键"
    );
}

#[test]
fn dismissed_items_get_no_overlay_and_no_target() {
    let dir = tempfile::tempdir().expect("临时目录");
    let series = series_with_imdb();
    let db = database(dir.path(), std::slice::from_ref(&series));
    let id = ItemId::new("67044");
    write_row(
        &db,
        "67044",
        ScrapeSource::TvMaze,
        Some(("刮削简介", "en")),
        Some("https://img/tvmaze.jpg"),
        None,
        None,
        10,
    );
    db.dismiss(&server_id(), &id, 100).expect("解除匹配");

    let settings = settings_enabled();
    let overlay = Overlay::load_detail(&db, &server_id(), std::slice::from_ref(&id), &settings);
    assert!(overlay.dismissed(&id));
    assert!(!overlay.has_rows(&id), "解除匹配的条目整条不参与");
    assert!(
        plan(&db, &server_id(), &series, &settings, 100, false).is_none(),
        "解除匹配之后不再排请求"
    );
}

// ---------------------------------------------------------------------------
// 4. 触发：零请求 / 退避
// ---------------------------------------------------------------------------

/// 一个带 imdb 的剧集条目（TVmaze 可按 imdb 查）。
fn scrape_series() -> MediaItem {
    let mut series = item(MediaKind::Series, "67044");
    series.provider_ids.imdb = Some("tt0460681".to_owned());
    series
}

#[tokio::test]
async fn disabled_scrape_makes_zero_requests() {
    let mock = MockServer::start().await;
    // 关闭时一个匹配都不该命中；开了之后同一组 mock 必须真的收到请求。
    Mock::given(method("GET"))
        .and(path("/tvmaze/lookup/shows"))
        .and(query_param("imdb", "tt0460681"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": 18,
            "url": "https://www.tvmaze.com/shows/18/supernatural",
            "summary": "<p>英文简介</p>",
            "image": {"medium": "https://img/tvmaze-medium.jpg"}
        })))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/tvmaze/shows/18/episodes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/tvmaze/shows/18/images"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&mock)
        .await;

    let dir = tempfile::tempdir().expect("临时目录");
    let series = scrape_series();
    let db = Arc::new(database(dir.path(), std::slice::from_ref(&series)));
    let bases = BaseUrls::all(&mock.uri());
    let disabled = ScrapeSettings::disabled().with_bases(bases.clone());
    let outcome = scrape_item(&db, &server_id(), &series, &disabled, 100, true).await;
    assert!(outcome.is_none());
    assert!(
        mock.received_requests()
            .await
            .unwrap_or_default()
            .is_empty(),
        "scrape_enabled=false 必须零请求"
    );

    // 同一组 mock、同一个条目，打开开关后必须真的发请求（证明上面的 mock 接得住）。
    let enabled = ScrapeSettings::default().with_enabled().with_bases(bases);
    let outcome = scrape_item(&db, &server_id(), &series, &enabled, 100, true).await;
    assert!(outcome.is_some(), "打开后应当拿到并写入结果");
    assert!(
        !mock
            .received_requests()
            .await
            .unwrap_or_default()
            .is_empty(),
        "打开后应当真的发出请求"
    );
}

#[tokio::test]
async fn no_external_id_makes_zero_requests() {
    let mock = MockServer::start().await;
    let dir = tempfile::tempdir().expect("临时目录");
    // 没有 IMDb / TVDB / TMDB id 的剧集：无从匹配，一个请求都不该发。
    let movie = item(MediaKind::Movie, "m-noid");
    let db = Arc::new(database(dir.path(), std::slice::from_ref(&movie)));
    let settings = ScrapeSettings::default()
        .with_enabled()
        .with_bases(BaseUrls::all(&mock.uri()));
    let outcome = scrape_item(&db, &server_id(), &movie, &settings, 100, false).await;
    assert!(outcome.is_none());
    assert!(
        mock.received_requests()
            .await
            .unwrap_or_default()
            .is_empty(),
        "没有外部 id 时必须零请求"
    );
}

/// TVmaze 没匹配上、Wikipedia 成功时，**两个来源都要落行**。
///
/// 回归背景：以前 `Scraper::scrape` 只回最终结果，TVmaze 的 404 被 Wikipedia 的
/// 成功盖掉，TVmaze 永远没有退避行，每次打开都重新请求一遍。
#[tokio::test]
async fn tvmaze_failure_is_recorded_alongside_wikipedia_success() {
    let mock = MockServer::start().await;
    // TVmaze 没有匹配（wiremock 默认 404），维基正常返回。
    mount_en_wikipedia(&mock).await;

    let dir = tempfile::tempdir().expect("临时目录");
    let series = scrape_series();
    let db = Arc::new(database(dir.path(), std::slice::from_ref(&series)));
    let settings = settings_for(&mock.uri());
    let now = 1_000_000;
    let outcome = scrape_item(&db, &server_id(), &series, &settings, now, false).await;
    assert!(outcome.is_some(), "Wikipedia 成功应当有结果");

    let rows = db
        .scrape_rows(&server_id(), &ItemId::new("67044"))
        .expect("读行");
    let sources: Vec<ScrapeSource> = rows.iter().map(|row| row.source).collect();
    assert!(
        sources.contains(&ScrapeSource::TvMaze),
        "TVmaze 404 也要记行"
    );
    assert!(
        sources.contains(&ScrapeSource::Wikipedia),
        "Wikipedia 成功记行"
    );
    let tvmaze = rows
        .iter()
        .find(|row| row.source == ScrapeSource::TvMaze)
        .expect("TVmaze 行");
    assert_eq!(tvmaze.status, ScrapeStatus::NoMatch);
    assert!(
        tvmaze.next_retry_at.is_some_and(|deadline| deadline > now),
        "TVmaze 要进入退避"
    );

    // 第二次 plan 不再排请求：wiremock 的请求数不能再涨。
    let before = mock.received_requests().await.unwrap_or_default().len();
    assert!(
        plan(&db, &server_id(), &series, &settings, now + 1, false).is_none(),
        "两个来源都有行且 Wikipedia 已成功，不该再排请求"
    );
    assert_eq!(
        mock.received_requests().await.unwrap_or_default().len(),
        before,
        "plan 本身不发请求；也不该再请求 TVmaze"
    );
}

/// 两个来源都失败时 TVmaze 进入退避：第二次 `scrape_item` 一个请求都不发。
///
/// 修复前只有 Wikipedia 一行，TVmaze 没有退避行 → `plan` 认为它到期 → 每次都重来。
#[tokio::test]
async fn tvmaze_backoff_stops_repeated_requests_after_total_failure() {
    let mock = MockServer::start().await;
    // 所有来源都 404（没有 mount 时 wiremock 就是 404）。
    let dir = tempfile::tempdir().expect("临时目录");
    let series = scrape_series();
    let db = Arc::new(database(dir.path(), std::slice::from_ref(&series)));
    let settings = settings_for(&mock.uri());
    let now = 1_000_000;
    assert!(
        scrape_item(&db, &server_id(), &series, &settings, now, false)
            .await
            .is_none()
    );
    let after_first = mock.received_requests().await.unwrap_or_default().len();
    assert!(after_first > 0, "第一次应当真的发过请求");
    let rows = db
        .scrape_rows(&server_id(), &ItemId::new("67044"))
        .expect("读行");
    assert!(
        rows.iter()
            .any(|row| row.source == ScrapeSource::TvMaze && row.next_retry_at.is_some()),
        "TVmaze 失败要有退避时间"
    );

    assert!(
        scrape_item(&db, &server_id(), &series, &settings, now + 1, false)
            .await
            .is_none()
    );
    assert_eq!(
        mock.received_requests().await.unwrap_or_default().len(),
        after_first,
        "退避期间不能再请求 TVmaze"
    );
}

/// 429 带 `Retry-After` 时，`next_retry_at` 取 max(退避表, retry_after)。
#[tokio::test]
async fn rate_limited_retry_after_extends_the_backoff() {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/wikidata/w/api.php"))
        .and(query_param("list", "search"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "100000"))
        .mount(&mock)
        .await;
    let dir = tempfile::tempdir().expect("临时目录");
    let series = scrape_series();
    let db = Arc::new(database(dir.path(), std::slice::from_ref(&series)));
    let settings = settings_for(&mock.uri());
    let now = 1_000_000;
    let _ = scrape_item(&db, &server_id(), &series, &settings, now, false).await;

    let rows = db
        .scrape_rows(&server_id(), &ItemId::new("67044"))
        .expect("读行");
    let wikipedia = rows
        .iter()
        .find(|row| row.source == ScrapeSource::Wikipedia)
        .expect("Wikipedia 错误行");
    assert_eq!(
        wikipedia.next_retry_at,
        Some(now + 100_000),
        "Retry-After 比退避表更长时要采用它"
    );
}

#[tokio::test]
async fn absurd_retry_after_is_capped_at_thirty_days() {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/wikidata/w/api.php"))
        .and(query_param("list", "search"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "1000000000000"))
        .mount(&mock)
        .await;
    let dir = tempfile::tempdir().expect("临时目录");
    let series = scrape_series();
    let db = Arc::new(database(dir.path(), std::slice::from_ref(&series)));
    let settings = settings_for(&mock.uri());
    let now = 1_000_000;
    let _ = scrape_item(&db, &server_id(), &series, &settings, now, false).await;

    let rows = db
        .scrape_rows(&server_id(), &ItemId::new("67044"))
        .expect("读行");
    let wikipedia = rows
        .iter()
        .find(|row| row.source == ScrapeSource::Wikipedia)
        .expect("Wikipedia 错误行");
    assert_eq!(
        wikipedia.next_retry_at,
        Some(now + 30 * 24 * 60 * 60),
        "离谱的 Retry-After 不能让条目永远不再重试"
    );
}

#[tokio::test]
async fn failure_records_backoff_and_retries_later() {
    let mock = MockServer::start().await;
    // Wikidata 一律 404：电影（只有 imdb，没有 key）会回退到维基并失败。
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&mock)
        .await;
    let dir = tempfile::tempdir().expect("临时目录");
    let mut movie = item(MediaKind::Movie, "m1");
    movie.provider_ids.imdb = Some("tt2271315".to_owned());
    let db = Arc::new(database(dir.path(), std::slice::from_ref(&movie)));
    let settings = ScrapeSettings::default()
        .with_enabled()
        .with_bases(BaseUrls::all(&mock.uri()));
    let now = 1_000_000;
    let outcome = scrape_item(&db, &server_id(), &movie, &settings, now, false).await;
    assert!(outcome.is_none(), "404 不该产生结果");

    let rows = db
        .scrape_rows(&server_id(), &ItemId::new("m1"))
        .expect("读行");
    assert_eq!(rows.len(), 1, "失败也要记账一行");
    assert_eq!(rows[0].status, ScrapeStatus::NoMatch, "404 记 no_match");
    assert_eq!(rows[0].fetched_at, 0, "失败行不写 fetched_at");
    let deadline = rows[0].next_retry_at.expect("有下次重试时间");
    assert!(deadline > now, "要到未来才重试");

    let id = ItemId::new("m1");
    assert!(
        !db.due_for_scrape(&server_id(), &id, ScrapeSource::Wikipedia, now)
            .expect("查到期"),
        "退避期间不到期"
    );
    assert!(
        db.due_for_scrape(&server_id(), &id, ScrapeSource::Wikipedia, deadline)
            .expect("查到期"),
        "到点后重新到期"
    );
    assert!(
        plan(&db, &server_id(), &movie, &settings, now, false).is_none(),
        "退避期间不排请求"
    );
}

#[test]
fn stale_result_is_dropped() {
    use nova_ui::Route;

    let detail_a = Route::Detail {
        item_id: "a".to_owned(),
    };
    assert!(crate::ui::accept_detail(3, 3, Some(&detail_a), "a"));
    assert!(
        !crate::ui::accept_detail(3, 2, Some(&detail_a), "a"),
        "代次不匹配的结果要丢弃"
    );
    assert!(
        !crate::ui::accept_detail(3, 3, Some(&detail_a), "b"),
        "与当前路由不一致的结果要丢弃"
    );
    assert!(
        !crate::ui::accept_detail(3, 3, None, "a"),
        "已经离开详情页时丢弃"
    );
}

// ---------------------------------------------------------------------------
// 5. 单集剧照只来自剧集行
// ---------------------------------------------------------------------------

#[tokio::test]
async fn episode_stills_come_from_the_series_row() {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tvmaze/lookup/shows"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": 18,
            "url": "https://www.tvmaze.com/shows/18/supernatural",
            "summary": "<p>英文简介</p>",
            "image": {"medium": "https://img/tvmaze-medium.jpg"}
        })))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/tvmaze/shows/18/episodes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"season": 1, "number": 1, "summary": "<p>第一集</p>",
             "image": {"medium": "https://img/e1.jpg"}},
            {"season": 1, "number": 2, "summary": "<p>第二集</p>",
             "image": {"medium": "https://img/e2.jpg"}},
            {"season": 1, "number": 3, "summary": null, "image": null}
        ])))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/tvmaze/shows/18/images"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"type": "background", "main": true,
             "resolutions": {"original": {"url": "https://img/bd.jpg"}}}
        ])))
        .mount(&mock)
        .await;

    let dir = tempfile::tempdir().expect("临时目录");
    let series = scrape_series();
    let db = Arc::new(database(dir.path(), std::slice::from_ref(&series)));
    let settings = ScrapeSettings::default()
        .with_enabled()
        .with_bases(BaseUrls::all(&mock.uri()));
    let outcome = scrape_item(&db, &server_id(), &series, &settings, 100, true).await;
    let outcome = outcome.expect("一次剧集请求应当带回剧照");

    // 一次 lookup + 一次 episodes + 一次 images：**没有逐集请求**。
    assert_eq!(
        mock.received_requests().await.unwrap_or_default().len(),
        3,
        "单集剧照只能随剧集一次带回"
    );

    let id = ItemId::new("67044");
    let overlay = Overlay::load_detail(&db, &server_id(), std::slice::from_ref(&id), &settings);
    assert_eq!(
        overlay.still(&id, 1, 1).as_deref(),
        Some("https://img/e1.jpg")
    );
    assert_eq!(overlay.still(&id, 1, 3), None, "没有剧照的集不编一个");
    assert_eq!(
        overlay.episode_overview(&id, Some(1), Some(1)).as_deref(),
        Some("第一集")
    );
    assert_eq!(outcome.item_id, id);
    assert_eq!(
        mock.received_requests().await.unwrap_or_default().len(),
        3,
        "读回 overlay 不该再发请求"
    );

    // 集图片键 → 刮削请求（走 `nova-scrape://`，不经服务端）：缓存里没有这条集
    // 条目时（集 → 季 → 剧集走不通）返回 None，不会凭空拼出一个请求。
    assert!(
        image_spec(
            &db,
            &server_id(),
            &nova_ui::ImageKey::scraped_thumb("e-missing"),
            &settings,
        )
        .is_none(),
        "解析不到所属剧集时不构造请求"
    );
}

/// 刮削海报的请求要接上**服务端**兜底链（`Thumb` → `Backdrop`）。
///
/// 修复前 `image_spec` 只给第三方请求、没有下一级：第三方图 404 之后卡片就停在
/// 首字母，服务端的 `Thumb` / `Backdrop` 明明有图也不会去要。
#[test]
fn a_scraped_poster_spec_carries_the_server_fallbacks() {
    let dir = tempfile::tempdir().expect("临时目录");
    let mut series = series_with_imdb();
    series.images.thumb =
        Some("http://127.0.0.1:8096/Items/67044/Images/Thumb?tag=ttag".to_owned());
    series.images.backdrop =
        Some("http://127.0.0.1:8096/Items/parent/Images/Backdrop?tag=btag".to_owned());
    let db = database(dir.path(), std::slice::from_ref(&series));
    write_row(
        &db,
        "67044",
        ScrapeSource::Tmdb,
        None,
        Some("https://img/poster.jpg"),
        None,
        None,
        10,
    );

    let spec = image_spec(
        &db,
        &server_id(),
        &nova_ui::ImageKey::scraped_poster("67044"),
        &settings_with_key(),
    )
    .expect("刮削海报请求");
    assert!(
        spec.url.starts_with("nova-scrape://"),
        "第一级是第三方图：{spec:?}"
    );

    let thumb = spec.fallback().expect("刮削图挂了要降到服务端 Thumb");
    assert_eq!(thumb.key, spec.key, "界面键不换（还是同一张海报槽位）");
    assert!(
        thumb.url.starts_with("nova-image://") && thumb.url.contains("/poster-thumb?"),
        "降级后换成服务端合成地址（走带令牌的 ProviderFetcher）：{thumb:?}"
    );

    let backdrop = thumb.fallback().expect("Thumb 也挂了要降到 Backdrop");
    assert!(backdrop.url.contains("/poster-backdrop?"), "{backdrop:?}");
    assert!(backdrop.fallback().is_none(), "链到 Backdrop 为止");
}

/// 刮削行已经不在了（解除匹配 / 重新刮削中）：同一个刮削海报键直接从服务端
/// `Thumb` 开始，不给出“没有请求”（卡片停在首字母）。
#[test]
fn a_scraped_poster_key_without_a_row_starts_at_the_server_thumb() {
    let dir = tempfile::tempdir().expect("临时目录");
    let mut series = series_with_imdb();
    series.images.thumb =
        Some("http://127.0.0.1:8096/Items/67044/Images/Thumb?tag=ttag".to_owned());
    let db = database(dir.path(), std::slice::from_ref(&series));

    let spec = image_spec(
        &db,
        &server_id(),
        &nova_ui::ImageKey::scraped_poster("67044"),
        &settings_with_key(),
    )
    .expect("应当退回服务端兜底");
    assert!(spec.url.contains("/poster-thumb?"), "{spec:?}");
    assert!(spec.fallback().is_none(), "没有 Backdrop 就没有下一级");
}

/// Overlay 的 `episodes` JSON 每个来源只解析一次，不随集数增长成 O(n²)。
///
/// 回归背景：`still` / `episode_overview` 每次调用都 `serde_json::from_value`，
/// 详情页渲染 327 集就是 327 次解析同一份 JSON。
#[test]
fn overlay_parses_the_episode_json_once() {
    let dir = tempfile::tempdir().expect("临时目录");
    let series = series_with_imdb();
    let db = database(dir.path(), std::slice::from_ref(&series));
    let mut map = serde_json::Map::new();
    for episode in 1..=327 {
        map.insert(
            format!("1:{episode}"),
            serde_json::json!({
                "overview": format!("第 {episode} 集"),
                "still": format!("https://img/e{episode}.jpg"),
            }),
        );
    }
    write_row(
        &db,
        "67044",
        ScrapeSource::TvMaze,
        None,
        None,
        None,
        Some(serde_json::Value::Object(map)),
        10,
    );
    let id = ItemId::new("67044");
    let settings = settings_enabled();
    reset_parse_calls();
    let overlay = Overlay::load_detail(&db, &server_id(), std::slice::from_ref(&id), &settings);
    assert_eq!(parse_calls(), 1, "读一次 overlay 只解析一次 JSON");

    for episode in 1..=327 {
        assert_eq!(
            overlay.still(&id, 1, episode).as_deref(),
            Some(format!("https://img/e{episode}.jpg").as_str())
        );
        assert_eq!(
            overlay
                .episode_overview(&id, Some(1), Some(episode))
                .as_deref(),
            Some(format!("第 {episode} 集").as_str())
        );
    }
    assert_eq!(
        parse_calls(),
        1,
        "逐集查询不能再解析 JSON（修复前是 1 + 327 次）"
    );
}

/// 327 集 JSON 的序列化要在 `spawn_blocking` 里做，不能占着 async 工作线程。
///
/// 探针：`episodes_to_json` 记录带 `thread-probe` 标记的序列化线程；current_thread
/// runtime 的测试线程与 blocking 线程池不是同一个线程。
#[tokio::test]
async fn episode_json_serialization_runs_on_a_blocking_thread() {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tvmaze/lookup/shows"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": 18,
            "url": "https://www.tvmaze.com/shows/18/supernatural",
            "summary": "<p>英文简介</p>",
            "image": {"medium": "https://img/tvmaze-medium.jpg"}
        })))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/tvmaze/shows/18/episodes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"season": 1, "number": 1, "summary": "<p>thread-probe</p>", "image": null}
        ])))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/tvmaze/shows/18/images"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&mock)
        .await;

    let dir = tempfile::tempdir().expect("临时目录");
    let series = scrape_series();
    let db = Arc::new(database(dir.path(), std::slice::from_ref(&series)));
    let settings = ScrapeSettings::default()
        .with_enabled()
        .with_bases(BaseUrls::all(&mock.uri()));
    assert!(
        scrape_item(&db, &server_id(), &series, &settings, 100, true)
            .await
            .is_some()
    );

    let threads = serialize_threads_for("thread-probe");
    assert_eq!(threads.len(), 1, "只应序列化一次");
    assert_ne!(
        threads[0],
        std::thread::current().id(),
        "序列化不能发生在 async 工作线程上（要进 spawn_blocking）"
    );
}

// ---------------------------------------------------------------------------
// 6. 清理
// ---------------------------------------------------------------------------

#[test]
fn purge_runs_at_startup_and_keeps_fresh_rows() {
    let dir = tempfile::tempdir().expect("临时目录");
    let movie = item(MediaKind::Movie, "m1");
    let db = database(dir.path(), std::slice::from_ref(&movie));
    let now = 2_000_000_000;
    write_row(
        &db,
        "m1",
        ScrapeSource::Tmdb,
        Some(("旧简介", "en")),
        Some("https://img/old.jpg"),
        None,
        None,
        now - MAX_CACHE_AGE_SECONDS - 10,
    );
    let cache = ImageCache::new(
        dir.path().join("images"),
        std::sync::Arc::new(db_open(dir.path())),
        1,
    )
    .expect("图片缓存");
    // 旧图的缓存文件与索引都在。
    let stale_key = scrape_cache_key(
        nova_ui::ImageKind::ScrapedPoster,
        "https://img/old.jpg",
        POSTER_WIDTH,
    )
    .expect("合成缓存键");
    let stale_path = cache.path_for(&stale_key);
    std::fs::create_dir_all(stale_path.parent().expect("分桶目录")).expect("建目录");
    std::fs::write(&stale_path, b"old bytes").expect("写缓存文件");
    db.record_image(
        &stale_key,
        &format!("{}/{}.img", &stale_key[..2], stale_key),
        9,
    )
    .expect("记图片");

    let deleted = purge(
        &db,
        &cache,
        ScrapeSource::Tmdb,
        Some(now - MAX_CACHE_AGE_SECONDS),
    )
    .expect("清理过期行");
    assert_eq!(deleted, 1, "只删过期的 TMDB 行");
    assert!(!stale_path.exists(), "过期行的图片文件要一起删");
    assert!(
        db.cached_image(&stale_key).expect("查索引").is_none(),
        "图片索引也删掉"
    );
    assert!(
        db.scrape_rows(&server_id(), &ItemId::new("m1"))
            .expect("读行")
            .is_empty(),
        "行已删"
    );

    // 新鲜的行留着。
    write_row(
        &db,
        "m1",
        ScrapeSource::Tmdb,
        Some(("新简介", "en")),
        None,
        None,
        None,
        now - 10,
    );
    let deleted = purge(
        &db,
        &cache,
        ScrapeSource::Tmdb,
        Some(now - MAX_CACHE_AGE_SECONDS),
    )
    .expect("再清一次");
    assert_eq!(deleted, 0);
    assert_eq!(
        db.scrape_rows(&server_id(), &ItemId::new("m1"))
            .expect("读行")
            .len(),
        1,
        "新鲜的 TMDB 行不删"
    );

    // 删 key 时（`before = None`）清空全部 TMDB 行。
    assert_eq!(
        purge(&db, &cache, ScrapeSource::Tmdb, None).expect("清空 TMDB"),
        1
    );
}

/// 清理必须真的删掉**图片服务写进去的**文件与索引。
///
/// 回归背景：`purge` 以前拿行里的真实地址算 `cache_key`，而图片服务用的是
/// `nova-scrape://…` 合成 URL 的键，于是行删了、文件还在（上面的用例按真实地址
/// 种缓存，等于自己骗自己）。这里走 `ImageService::load` 的真实写入路径：下载 →
/// 解码 → 落盘 → 记索引，再用同一个图片服务函数断言三个键都被删干净。
#[tokio::test]
async fn purge_removes_images_written_by_the_image_service() {
    use nova_images::{FetchFuture, Fetcher};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeFetcher {
        calls: AtomicUsize,
    }
    impl Fetcher for FakeFetcher {
        fn fetch<'a>(&'a self, _url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(PNG_1X1.to_vec())
            })
        }
    }

    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x38,
        0x61, 0xa3, 0xf1, 0x1f, 0x00, 0x05, 0x28, 0x02, 0x2c, 0x27, 0xfa, 0x01, 0xdb, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    let dir = tempfile::tempdir().expect("临时目录");
    let series = series_with_imdb();
    let mut season = item(MediaKind::Season, "s1");
    season.parent_id = Some(series.id.clone());
    season.index_number = Some(1);
    let mut episode = item(MediaKind::Episode, "e1");
    episode.parent_id = Some(season.id.clone());
    episode.index_number = Some(1);
    let db = database(dir.path(), &[series, season, episode]);
    let now = 2_000_000_000;
    write_row(
        &db,
        "67044",
        ScrapeSource::Tmdb,
        None,
        Some("https://img/poster.jpg"),
        Some("https://img/backdrop.jpg"),
        Some(episodes_json(&[(1, 1, "", Some("https://img/still.jpg"))])),
        now - MAX_CACHE_AGE_SECONDS - 10,
    );

    let cache = std::sync::Arc::new(
        ImageCache::new(
            dir.path().join("images"),
            std::sync::Arc::new(db_open(dir.path())),
            64 * 1024 * 1024,
        )
        .expect("图片缓存"),
    );
    let fetcher = Arc::new(FakeFetcher {
        calls: AtomicUsize::new(0),
    });
    let service = crate::images::ImageService::new(
        Arc::clone(&cache),
        Arc::clone(&fetcher) as Arc<dyn Fetcher>,
    );
    let settings = settings_with_key();
    let specs = [
        image_spec(
            &db,
            &server_id(),
            &nova_ui::ImageKey::scraped_poster("67044"),
            &settings,
        )
        .expect("海报请求"),
        image_spec(
            &db,
            &server_id(),
            &nova_ui::ImageKey::scraped_backdrop("67044"),
            &settings,
        )
        .expect("背景图请求"),
        image_spec(
            &db,
            &server_id(),
            &nova_ui::ImageKey::scraped_thumb("e1"),
            &settings,
        )
        .expect("集剧照请求"),
    ];
    for spec in &specs {
        assert!(
            service.load(spec).await.is_some(),
            "图片服务应当把 {:?} 写进缓存",
            spec.key
        );
    }
    assert_eq!(fetcher.calls.load(Ordering::SeqCst), 3, "三张图各下载一次");

    // 图片服务实际用的键与 purge 用同一个函数算出来。
    let expected = [
        scrape_cache_key(
            nova_ui::ImageKind::ScrapedPoster,
            "https://img/poster.jpg",
            POSTER_WIDTH,
        )
        .expect("海报键"),
        scrape_cache_key(
            nova_ui::ImageKind::ScrapedBackdrop,
            "https://img/backdrop.jpg",
            BACKDROP_WIDTH,
        )
        .expect("背景键"),
        scrape_cache_key(
            nova_ui::ImageKind::ScrapedThumb,
            "https://img/still.jpg",
            THUMB_WIDTH,
        )
        .expect("剧照键"),
    ];
    for key in &expected {
        assert!(cache.path_for(key).exists(), "落盘前文件在：{key}");
        assert!(
            db.cached_image(key).expect("查索引").is_some(),
            "落盘前索引在：{key}"
        );
    }

    let deleted = purge(
        &db,
        &cache,
        ScrapeSource::Tmdb,
        Some(now - MAX_CACHE_AGE_SECONDS),
    )
    .expect("清理过期行");
    assert_eq!(deleted, 1);
    for key in &expected {
        assert!(!cache.path_for(key).exists(), "文件要删掉：{key}");
        assert!(
            db.cached_image(key).expect("查索引").is_none(),
            "索引也要删掉：{key}"
        );
    }
}

/// `ImageCache::new` 需要一个 `Arc<Database>`（索引在这里），与上面那个 `db` 共用文件。
fn db_open(dir: &std::path::Path) -> Database {
    Database::open(dir.join("nova.db")).expect("再开一次库")
}

// ---------------------------------------------------------------------------
// 7. 调试开关
// ---------------------------------------------------------------------------

#[test]
fn debug_override_does_not_write_prefs() {
    let dir = tempfile::tempdir().expect("临时目录");
    let env = crate::env::Env {
        data_dir: dir.path().to_path_buf(),
        credentials: crate::env::CredentialMode::Memory,
    };
    let local = crate::local::Local::open_with(&env, None).expect("打开状态目录");
    assert!(!local.scrape_enabled(), "默认关");

    #[cfg(debug_assertions)]
    {
        assert!(local.set_scrape_override(true), "第一次切换算变化");
        assert!(local.scrape_enabled(), "调试开关生效");
        assert!(
            !local.db.preferences().expect("读偏好").scrape_enabled,
            "调试开关不写 prefs"
        );
        assert!(!local.set_scrape_override(true), "重复设置不算变化");
        assert!(local.set_scrape_override(false));
        assert!(!local.scrape_enabled());
    }
}

// ---------------------------------------------------------------------------
// 8. 调试通道 JSON
// ---------------------------------------------------------------------------

#[test]
fn debug_json_reports_sources_fields_and_credits() {
    let dir = tempfile::tempdir().expect("临时目录");
    let series = series_with_imdb();
    let db = database(dir.path(), std::slice::from_ref(&series));
    write_row(
        &db,
        "67044",
        ScrapeSource::TvMaze,
        Some(("英文简介", "en")),
        Some("https://img/tvmaze.jpg"),
        None,
        Some(episodes_json(&[(
            1,
            1,
            "第一集",
            Some("https://img/e1.jpg"),
        )])),
        10,
    );
    let settings = settings_enabled();
    let detail = nova_ui::DetailView::new("67044", "邪恶力量");
    let json = debug_json(&db, &server_id(), &settings, false, &detail);
    assert_eq!(json["enabled"], serde_json::json!(true));
    assert_eq!(json["dismissed"], serde_json::json!(false));
    assert_eq!(json["sources"][0]["source"], serde_json::json!("tvmaze"));
    assert_eq!(json["sources"][0]["status"], serde_json::json!("ok"));
    assert_eq!(
        json["fields_from_scrape"],
        serde_json::json!(["overview", "poster", "episode_stills"])
    );
    assert!(
        json["credits"].as_array().is_some_and(|lines| lines
            .iter()
            .any(|line| line[0] == serde_json::json!("简介：TVmaze"))),
        "署名行要说明简介来自 TVmaze（`[text, url]`）"
    );
    assert_eq!(
        json["buttons"],
        serde_json::json!([]),
        "默认（没有刮削字段）的详情视图没有纠错按钮"
    );
}

/// `view.detail.scrape.buttons` 如实列出**界面上此刻有的**按钮（S3b）。
///
/// 它取的是详情视图里的两个布尔值（与界面同一条判断），不是另算一份：
/// 有内容 + 未解除 → 两个；解除后 → 只剩 `rematch`；两者都不成立 → 空。
#[test]
fn debug_json_lists_the_scrape_buttons_that_exist() {
    let dir = tempfile::tempdir().expect("临时目录");
    let series = series_with_imdb();
    let db = database(dir.path(), std::slice::from_ref(&series));
    let settings = settings_enabled();

    let mut detail = nova_ui::DetailView::new("67044", "邪恶力量");
    detail.show_unmatch = true;
    detail.show_rematch = true;
    let json = debug_json(&db, &server_id(), &settings, false, &detail);
    assert_eq!(
        json["buttons"],
        serde_json::json!(["unmatch", "rematch"]),
        "有刮削内容时两个按钮都在"
    );

    let mut dismissed = detail.clone();
    dismissed.show_unmatch = false;
    dismissed.rematch_label = RESTORE_LABEL.to_string();
    let json = debug_json(&db, &server_id(), &settings, false, &dismissed);
    assert_eq!(
        json["buttons"],
        serde_json::json!(["rematch"]),
        "解除匹配后只剩「恢复匹配」（同一个 id）"
    );

    let plain = nova_ui::DetailView::new("67044", "邪恶力量");
    let json = debug_json(&db, &server_id(), &settings, false, &plain);
    assert_eq!(json["buttons"], serde_json::json!([]), "没有按钮时是空数组");
}

/// `Overlay::buttons` 的三种状态（S3b）：有内容 / 已解除 / 都没有。
///
/// 修复前没有这个函数（S3a 只产出 `credits`），详情页上也就没有这两个按钮。
#[test]
fn overlay_buttons_follow_content_and_dismissed_state() {
    let dir = tempfile::tempdir().expect("临时目录");
    let series = series_with_imdb();
    let db = database(dir.path(), std::slice::from_ref(&series));
    let id = ItemId::new("67044");
    let settings = settings_enabled();

    // 没有任何刮削行：一个按钮都没有（关闭刮削时也是这个分支：overlay 是空的）。
    let overlay = Overlay::load_detail(&db, &server_id(), std::slice::from_ref(&id), &settings);
    assert_eq!(overlay.buttons(&series), (false, false, REMATCH_LABEL));

    write_row(
        &db,
        "67044",
        ScrapeSource::TvMaze,
        Some(("刮削简介", "en")),
        Some("https://img/tvmaze.jpg"),
        None,
        None,
        10,
    );
    let overlay = Overlay::load_detail(&db, &server_id(), std::slice::from_ref(&id), &settings);
    assert_eq!(
        overlay.buttons(&series),
        (true, true, REMATCH_LABEL),
        "有刮削内容且未解除：解除 + 重新自动匹配"
    );

    db.dismiss(&server_id(), &id, 11).expect("解除匹配");
    let overlay = Overlay::load_detail(&db, &server_id(), std::slice::from_ref(&id), &settings);
    assert_eq!(
        overlay.buttons(&series),
        (false, true, RESTORE_LABEL),
        "解除之后只剩「恢复匹配」"
    );

    // 关闭刮削：连「恢复匹配」都不显示（overlay 为空、不读 dismissed）。
    let overlay = Overlay::load_detail(
        &db,
        &server_id(),
        std::slice::from_ref(&id),
        &ScrapeSettings::disabled(),
    );
    assert_eq!(
        overlay.buttons(&series),
        (false, false, REMATCH_LABEL),
        "关闭刮削时一个按钮都不出现"
    );
}

/// 列表页的 overlay 不读 `scrape_dismissed`；详情页的 overlay 才需要这个标记。
#[test]
fn list_overlay_does_not_read_dismissed_flags() {
    let dir = tempfile::tempdir().expect("临时目录");
    let series = series_with_imdb();
    let db = database(dir.path(), std::slice::from_ref(&series));
    let id = ItemId::new("67044");
    write_row(
        &db,
        "67044",
        ScrapeSource::TvMaze,
        Some(("刮削简介", "en")),
        None,
        None,
        None,
        10,
    );
    db.dismiss(&server_id(), &id, 100).expect("解除匹配");
    let settings = settings_enabled();
    let summary = Overlay::load(&db, &server_id(), std::slice::from_ref(&id), &settings);
    assert!(
        !summary.dismissed(&id),
        "列表页不再查 scrape_dismissed（dismiss 已经把行删掉）"
    );
    assert!(!summary.has_rows(&id));
    let detail = Overlay::load_detail(&db, &server_id(), std::slice::from_ref(&id), &settings);
    assert!(detail.dismissed(&id), "详情页调试通道仍要看这个标记");
}

/// 关闭刮削时 `view.detail.scrape.dismissed` 也要如实反映本地标记。
#[test]
fn debug_json_reports_dismissed_even_when_disabled() {
    let dir = tempfile::tempdir().expect("临时目录");
    let series = series_with_imdb();
    let db = database(dir.path(), std::slice::from_ref(&series));
    let id = ItemId::new("67044");
    db.dismiss(&server_id(), &id, 100).expect("解除匹配");
    let detail = nova_ui::DetailView::new("67044", "邪恶力量");
    let json = debug_json(
        &db,
        &server_id(),
        &ScrapeSettings::disabled(),
        false,
        &detail,
    );
    assert_eq!(
        json["dismissed"],
        serde_json::json!(true),
        "关闭刮削只影响显示，不影响解除匹配这个本地状态"
    );
}

// ---------------------------------------------------------------------------
// 9. 单集编号解析
// ---------------------------------------------------------------------------

#[test]
fn episode_numbers_walk_up_to_the_series() {
    let dir = tempfile::tempdir().expect("临时目录");
    let series = scrape_series();
    let mut season = item(MediaKind::Season, "s1");
    season.parent_id = Some(series.id.clone());
    season.index_number = Some(1);
    let mut episode = item(MediaKind::Episode, "e1");
    episode.parent_id = Some(season.id.clone());
    episode.index_number = Some(5);
    let db = database(dir.path(), &[series, season, episode]);
    let numbers = episode_numbers(&db, &server_id(), &ItemId::new("e1")).expect("解析集号");
    assert_eq!(numbers.series_id, ItemId::new("67044"));
    assert_eq!(numbers.season, 1);
    assert_eq!(numbers.episode, 5);
    assert!(
        episode_numbers(&db, &server_id(), &ItemId::new("missing")).is_none(),
        "条目不存在时返回 None"
    );
}

/// 内置 key 生效时，TMDB 请求带的是**内置** key（用户 key 一个字节都不发）。
///
/// `KeySource::resolve` 的优先级在这里落到网络层：同一组输入（内置 + 用户 key）
/// 经 wiremock 检查实际发出的请求。
#[tokio::test]
async fn builtin_key_is_the_one_sent_to_tmdb() {
    /// 内置 key（测试假值，形状与 v3 `api_key` 一致）。
    const BUILTIN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    /// 用户自填的 key（测试假值）：内置 key 存在时不该出现在任何请求里。
    const USER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tmdb/movie/603"))
        .and(query_param("api_key", BUILTIN))
        .and(query_param("language", "zh-CN"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": 603,
            "overview": "内置 key 的简介",
            "poster_path": null,
            "backdrop_path": null
        })))
        .mount(&mock)
        .await;
    // TMDB 客户端每次都会读一次 `/configuration`（图片尺寸），没有图也照读。
    Mock::given(method("GET"))
        .and(path("/tmdb/configuration"))
        .and(query_param("api_key", BUILTIN))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "images": {
                "secure_base_url": "https://image.tmdb.org/t/p/",
                "poster_sizes": ["w500"],
                "backdrop_sizes": ["w1280"]
            }
        })))
        .mount(&mock)
        .await;

    let resolved = crate::tmdb_key::KeySource::resolve(
        Some(BUILTIN),
        Some(nova_secrets::SecretString::new(USER)),
    );
    let settings = ScrapeSettings {
        enabled: true,
        tmdb_key: resolved.key.map(|key| key.expose().to_owned()),
        bases: BaseUrls::all(&mock.uri()),
        rate_limits: RateLimits::new(1_000, 1_000, 1_000),
    };
    let mut movie = item(MediaKind::Movie, "m-builtin");
    movie.provider_ids.tmdb = Some("603".to_owned());
    let report = scrape_target(&settings, &ScrapeTarget::movie(movie.provider_ids.clone()))
        .await
        .expect("有钱应当能构造并抓取");
    assert!(
        report.success().is_some(),
        "TMDB 命中失败：{:?}",
        report.attempts
    );
    let success = report.success().expect("TMDB 命中");
    assert_eq!(success.external_id, "603");

    let requests = mock.received_requests().await.unwrap_or_default();
    assert!(!requests.is_empty(), "必须真的发出请求");
    for request in &requests {
        assert!(
            !request.url.as_str().contains(USER),
            "用户 key 不该出现在请求里：{}",
            request.url
        );
        let api_keys: Vec<String> = request
            .url
            .query_pairs()
            .filter(|(key, _)| key == "api_key")
            .map(|(_, value)| value.into_owned())
            .collect();
        assert_eq!(
            api_keys,
            [BUILTIN],
            "TMDB 请求带的是内置 key：{}",
            request.url
        );
    }
}
