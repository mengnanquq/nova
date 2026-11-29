// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! wiremock 离线集成测试：不访问任何真实站点。
//!
//! 每个用例把 `BaseUrls::all(server.uri())` 注入进去，来源之间靠路径前缀区分
//! （Wikipedia 与 Wikidata 都是 `/w/api.php`）。限流调到很高，避免用例互相等几秒；
//! 唯一的例外是 429 退避用例，它故意用一个很小的 `retry_after_cap`。

use std::time::{Duration, Instant};

use nova_core::{MediaKind, ProviderIds};
use nova_scrape::{
    BaseUrls, RateLimits, ScrapeConfig, ScrapeError, ScrapeSource, ScrapeTarget, Scraper,
    USER_AGENT,
};
use serde_json::json;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn ids(imdb: Option<&str>, tvdb: Option<&str>, tmdb: Option<&str>) -> ProviderIds {
    ProviderIds {
        imdb: imdb.map(str::to_string),
        tvdb: tvdb.map(str::to_string),
        tmdb: tmdb.map(str::to_string),
    }
}

fn config(server: &MockServer) -> ScrapeConfig {
    ScrapeConfig {
        bases: BaseUrls::all(&server.uri()),
        rate_limits: RateLimits::new(1_000, 1_000, 1_000),
        retry_after_cap: Duration::from_millis(300),
        ..ScrapeConfig::default()
    }
}

fn scraper(server: &MockServer) -> Scraper {
    Scraper::new(config(server)).expect("HTTP 客户端应能构造")
}

fn show_json() -> serde_json::Value {
    json!({
        "id": 18,
        "name": "Supernatural",
        "url": "https://www.tvmaze.com/shows/18/supernatural",
        "summary": "<p>Supernatural is an <b>American</b> dark fantasy drama.</p>",
        "image": {
            "medium": "https://static.tvmaze.com/medium.jpg",
            "original": "https://static.tvmaze.com/original.jpg"
        }
    })
}

fn episodes_json() -> serde_json::Value {
    json!([
        {
            "season": 1,
            "number": 1,
            "summary": "<p>Pilot &amp; the beginning</p>",
            "image": {
                "medium": "https://static.tvmaze.com/ep-medium.jpg",
                "original": "https://static.tvmaze.com/ep-original.jpg"
            }
        },
        {"season": 2, "number": 3, "summary": null, "image": null},
        {"season": null, "number": 5, "summary": "<p>no season</p>", "image": null}
    ])
}

/// 中文维基站：简介、自由图片、图片元数据。
async fn mount_zh_wikipedia(server: &MockServer, extract: &str, pageimage: bool, artist: bool) {
    Mock::given(method("GET"))
        .and(path("/zh/w/api.php"))
        .and(query_param("prop", "extracts"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "query": {"pages": {"1": {"pageid": 1, "title": "某电影", "extract": extract}}}
        })))
        .mount(server)
        .await;

    let pageimages = if pageimage {
        json!({
            "query": {"pages": {"1": {
                "pageid": 1,
                "title": "某电影",
                "pageimage": "Poster.jpg",
                "original": {
                    "source": "https://upload.wikimedia.org/poster.jpg",
                    "width": 1000,
                    "height": 1500
                }
            }}}
        })
    } else {
        json!({
            "query": {"pages": {"1": {"pageid": 1, "title": "某电影"}}}
        })
    };
    Mock::given(method("GET"))
        .and(path("/zh/w/api.php"))
        .and(query_param("prop", "pageimages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(pageimages))
        .mount(server)
        .await;

    let metadata = if artist {
        json!({
            "Artist": {"value": "<a href=\"//commons.wikimedia.org/wiki/User:Jane\">Jane&nbsp;Doe</a>"},
            "LicenseShortName": {"value": "CC BY-SA 4.0"},
            "LicenseUrl": {"value": "https://creativecommons.org/licenses/by-sa/4.0"}
        })
    } else {
        json!({"LicenseShortName": {"value": "CC BY-SA 4.0"}})
    };
    Mock::given(method("GET"))
        .and(path("/zh/w/api.php"))
        .and(query_param("prop", "imageinfo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "query": {"pages": {"2": {
                "title": "File:Poster.jpg",
                "imageinfo": [{
                    "descriptionurl": "https://commons.wikimedia.org/wiki/File:Poster.jpg",
                    "extmetadata": metadata
                }]
            }}}
        })))
        .mount(server)
        .await;
}

/// Wikidata：按 imdb 搜到实体并给出 zhwiki / enwiki 标题。
async fn mount_wikidata(server: &MockServer, zh: bool, en: bool) {
    Mock::given(method("GET"))
        .and(path("/wikidata/w/api.php"))
        .and(query_param("list", "search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "query": {"search": [{"title": "Q100"}]}
        })))
        .mount(server)
        .await;

    let mut sitelinks = serde_json::Map::new();
    if zh {
        sitelinks.insert("zhwiki".into(), json!({"title": "某电影"}));
    }
    if en {
        sitelinks.insert("enwiki".into(), json!({"title": "Some Movie"}));
    }
    Mock::given(method("GET"))
        .and(path("/wikidata/w/api.php"))
        .and(query_param("action", "wbgetentities"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "entities": {"Q100": {"sitelinks": sitelinks}}
        })))
        .mount(server)
        .await;
}

async fn received(server: &MockServer) -> Vec<wiremock::Request> {
    server
        .received_requests()
        .await
        .expect("wiremock 应记录请求")
}

// ---------------------------------------------------------------------------
// TVmaze
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tvmaze_series_follows_lookup_redirect_and_maps_episodes() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/tvmaze/lookup/shows"))
        .and(query_param("imdb", "tt0460681"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("Location", format!("{}/tvmaze/shows/18", server.uri())),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/tvmaze/shows/18"))
        .respond_with(ResponseTemplate::new(200).set_body_json(show_json()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/tvmaze/shows/18/episodes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(episodes_json()))
        .mount(&server)
        .await;

    let result = scraper(&server)
        .scrape(&ScrapeTarget::series(ids(Some("tt0460681"), None, None)))
        .await
        .expect("应匹配到 TVmaze");

    assert_eq!(result.source, ScrapeSource::Tvmaze);
    assert_eq!(result.external_id, "18");
    assert_eq!(
        result.poster.as_ref().map(|image| image.url.as_str()),
        Some("https://static.tvmaze.com/original.jpg")
    );
    assert_eq!(
        result.page_url.as_deref(),
        Some("https://www.tvmaze.com/shows/18/supernatural")
    );

    // HTML summary 被剥成纯文本。
    let (overview, language) = result.overview.expect("应有简介");
    assert_eq!(overview, "Supernatural is an American dark fantasy drama.");
    assert_eq!(language.as_str(), "en");

    // 单集按 (季, 集) 对齐：缺季号的集被跳过。
    let keys: Vec<(u32, u32)> = result.episodes.keys().copied().collect();
    assert_eq!(keys, vec![(1, 1), (2, 3)]);
    let pilot = result.episodes.get(&(1, 1)).expect("第 1 季第 1 集");
    assert_eq!(pilot.overview.as_deref(), Some("Pilot & the beginning"));
    assert_eq!(
        pilot.still.as_ref().map(|image| image.url.as_str()),
        Some("https://static.tvmaze.com/ep-original.jpg")
    );
    assert!(result.episodes[&(2, 3)].still.is_none());

    // 固定 UA（Wikimedia 要求可联系；三处共用一个客户端）。
    for request in received(&server).await {
        assert_eq!(
            request
                .headers
                .get("user-agent")
                .and_then(|value| value.to_str().ok()),
            Some(USER_AGENT)
        );
    }
}

// ---------------------------------------------------------------------------
// 跳转策略
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tvmaze_does_not_follow_cross_origin_redirect() {
    let server = MockServer::start().await;
    let elsewhere = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/tvmaze/lookup/shows"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("Location", format!("{}/stolen", elsewhere.uri())),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/stolen"))
        .respond_with(ResponseTemplate::new(200).set_body_json(show_json()))
        .mount(&elsewhere)
        .await;

    let error = scraper(&server)
        .scrape(&ScrapeTarget::series(ids(Some("tt0460681"), None, None)))
        .await
        .expect_err("跨 origin 的 302 不该跟随");
    assert!(
        matches!(error, ScrapeError::Network { .. }),
        "实际 {error:?}"
    );
    assert!(
        received(&elsewhere).await.is_empty(),
        "跳转目标一个请求都不该收到"
    );
}

#[tokio::test]
async fn tvmaze_stops_after_three_same_origin_redirects() {
    let server = MockServer::start().await;
    let uri = server.uri();
    for (from, to) in [(18, 19), (19, 20), (20, 21), (21, 22)] {
        Mock::given(method("GET"))
            .and(path(format!("/tvmaze/shows/{from}")))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", format!("{uri}/tvmaze/shows/{to}")),
            )
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/tvmaze/shows/22"))
        .respond_with(ResponseTemplate::new(200).set_body_json(show_json()))
        .mount(&server)
        .await;

    let error = scraper(&server)
        .scrape(&ScrapeTarget::show(18))
        .await
        .expect_err("第 4 跳应停下");
    assert!(
        matches!(error, ScrapeError::Network { .. }),
        "实际 {error:?}"
    );
    let paths: Vec<String> = received(&server)
        .await
        .iter()
        .map(|request| request.url.path().to_string())
        .collect();
    assert_eq!(
        paths,
        vec![
            "/tvmaze/shows/18",
            "/tvmaze/shows/19",
            "/tvmaze/shows/20",
            "/tvmaze/shows/21",
        ],
        "只该跟随 3 跳"
    );
}

#[tokio::test]
async fn wikimedia_does_not_follow_cross_origin_redirect() {
    let server = MockServer::start().await;
    let elsewhere = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/wikidata/w/api.php"))
        .respond_with(ResponseTemplate::new(302).insert_header(
            "Location",
            format!("{}/wikidata/w/api.php?leak=1", elsewhere.uri()),
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/wikidata/w/api.php"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "query": {"search": [{"title": "Q100"}]}
        })))
        .mount(&elsewhere)
        .await;

    let error = scraper(&server)
        .scrape(&ScrapeTarget::movie(ids(Some("tt2271315"), None, None)))
        .await
        .expect_err("跨 origin 的 302 不该跟随");
    assert!(
        matches!(error, ScrapeError::Network { .. }),
        "实际 {error:?}"
    );
    assert!(received(&elsewhere).await.is_empty());
}

#[tokio::test]
async fn tvmaze_lookup_falls_back_to_tvdb_id() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tvmaze/lookup/shows"))
        .and(query_param("thetvdb", "6670"))
        .respond_with(ResponseTemplate::new(200).set_body_json(show_json()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/tvmaze/shows/18/episodes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(episodes_json()))
        .mount(&server)
        .await;

    let result = scraper(&server)
        .scrape(&ScrapeTarget::series(ids(None, Some("6670"), None)))
        .await
        .expect("应匹配到 TVmaze");
    assert_eq!(result.source, ScrapeSource::Tvmaze);
    assert_eq!(result.episodes.len(), 2);
}

#[tokio::test]
async fn tvmaze_episodes_api_only_returns_episode_map() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tvmaze/shows/18/episodes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(episodes_json()))
        .mount(&server)
        .await;

    let episodes = scraper(&server)
        .episodes(&ScrapeTarget::show(18))
        .await
        .expect("应拿到单集");
    assert_eq!(episodes.len(), 2);
    assert_eq!(episodes[&(2, 3)].overview, None);
}

#[tokio::test]
async fn tvmaze_backdrop_uses_background_image() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tvmaze/shows/18/images"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {
                "type": "poster",
                "main": true,
                "resolutions": {"original": {"url": "https://static.tvmaze.com/poster.jpg"}}
            },
            {
                "type": "background",
                "main": false,
                "resolutions": {
                    "original": {"url": "https://static.tvmaze.com/background-original.jpg"},
                    "medium": {"url": "https://static.tvmaze.com/background-medium.jpg"}
                }
            }
        ])))
        .mount(&server)
        .await;

    let backdrop = scraper(&server)
        .series_backdrop(18)
        .await
        .expect("应能取背景图")
        .expect("应找到 background");
    assert_eq!(
        backdrop.url,
        "https://static.tvmaze.com/background-original.jpg"
    );
}

#[tokio::test]
async fn tvmaze_episode_target_without_show_id_returns_no_match_without_requests() {
    let server = MockServer::start().await;
    let target = ScrapeTarget::new(MediaKind::Episode, ids(None, None, Some("123")));

    let error = scraper(&server)
        .scrape(&target)
        .await
        .expect_err("没有 show id 时不该匹配");
    assert!(matches!(error, ScrapeError::NoMatch));
    assert!(received(&server).await.is_empty());
}

// ---------------------------------------------------------------------------
// Wikidata → Wikipedia
// ---------------------------------------------------------------------------

#[tokio::test]
async fn wikipedia_returns_zh_overview_and_free_image_with_credit() {
    let server = MockServer::start().await;
    mount_wikidata(&server, true, true).await;
    mount_zh_wikipedia(&server, "一部关于电影的中文简介。", true, true).await;

    let result = scraper(&server)
        .scrape(&ScrapeTarget::movie(ids(Some("tt2271315"), None, None)))
        .await
        .expect("应匹配到维基百科");

    assert_eq!(result.source, ScrapeSource::Wikipedia);
    assert_eq!(result.external_id, "Q100");
    let (overview, language) = result.overview.expect("应有中文简介");
    assert_eq!(overview, "一部关于电影的中文简介。");
    assert_eq!(language.as_str(), "zh");
    assert!(
        result
            .page_url
            .as_deref()
            .is_some_and(|url| url.starts_with(&format!("{}/zh/wiki/", server.uri())))
    );

    let poster = result.poster.expect("应有自由图片");
    assert_eq!(poster.url, "https://upload.wikimedia.org/poster.jpg");
    let credit = poster.credit.expect("自由图片必须带署名");
    assert_eq!(credit.author, "Jane Doe");
    assert_eq!(credit.license, "CC BY-SA 4.0");
    assert_eq!(
        credit.license_url.as_deref(),
        Some("https://creativecommons.org/licenses/by-sa/4.0")
    );
    assert_eq!(
        credit.page_url.as_deref(),
        Some("https://commons.wikimedia.org/wiki/File:Poster.jpg")
    );
    assert!(
        result.episodes.is_empty(),
        "电影不应带单集（那是 TVmaze 的活）"
    );
}

#[tokio::test]
async fn wikipedia_falls_back_to_english_overview() {
    let server = MockServer::start().await;
    mount_wikidata(&server, true, true).await;
    // 中文页面存在，但简介为空。
    mount_zh_wikipedia(&server, "", true, true).await;
    Mock::given(method("GET"))
        .and(path("/en/w/api.php"))
        .and(query_param("prop", "extracts"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "query": {"pages": {"3": {
                "pageid": 3,
                "title": "Some Movie",
                "extract": "An English overview."
            }}}
        })))
        .mount(&server)
        .await;

    let result = scraper(&server)
        .scrape(&ScrapeTarget::movie(ids(Some("tt2271315"), None, None)))
        .await
        .expect("应回退英文简介");

    let (overview, language) = result.overview.expect("应有英文简介");
    assert_eq!(overview, "An English overview.");
    assert_eq!(language.as_str(), "en");
    // 文本署名跟着实际使用的文章走。
    assert!(
        result
            .page_url
            .as_deref()
            .is_some_and(|url| url.starts_with(&format!("{}/en/wiki/Some_Movie", server.uri())))
    );
}

#[tokio::test]
async fn wikipedia_drops_non_free_page_image() {
    let server = MockServer::start().await;
    mount_wikidata(&server, true, false).await;
    // 没有 pageimage：`pilicense=free` 下常见于合理使用的海报。
    mount_zh_wikipedia(&server, "有简介，但没有自由图片。", false, true).await;

    let result = scraper(&server)
        .scrape(&ScrapeTarget::movie(ids(Some("tt2271315"), None, None)))
        .await
        .expect("简介应该还在");
    assert!(result.poster.is_none());
    assert!(result.overview.is_some());
}

#[tokio::test]
async fn wikipedia_drops_image_without_author() {
    let server = MockServer::start().await;
    mount_wikidata(&server, true, false).await;
    mount_zh_wikipedia(&server, "有简介。", true, false).await;

    let result = scraper(&server)
        .scrape(&ScrapeTarget::movie(ids(Some("tt2271315"), None, None)))
        .await
        .expect("简介应该还在");
    assert!(
        result.poster.is_none(),
        "缺作者的图片一律不用，哪怕它有自由许可"
    );
}

#[tokio::test]
async fn wikipedia_without_overview_and_image_is_not_found() {
    let server = MockServer::start().await;
    mount_wikidata(&server, true, false).await;
    // 中文条目存在，但简介为空、也没有自由图片。
    mount_zh_wikipedia(&server, "", false, true).await;

    // 以前会返回一个 overview / poster 都为空的 Some。
    let error = scraper(&server)
        .scrape(&ScrapeTarget::movie(ids(Some("tt2271315"), None, None)))
        .await
        .expect_err("简介和图片都没有就该 NotFound");
    assert!(
        matches!(error, ScrapeError::NotFound { .. }),
        "实际 {error:?}"
    );
}

#[tokio::test]
async fn wikimedia_read_requests_do_not_send_maxlag() {
    let server = MockServer::start().await;
    mount_wikidata(&server, true, true).await;
    mount_zh_wikipedia(&server, "简介", true, true).await;

    scraper(&server)
        .scrape(&ScrapeTarget::movie(ids(Some("tt2271315"), None, None)))
        .await
        .expect("应匹配到维基百科");

    // 只读 GET 不带 `maxlag`（MediaWiki 的 API:Etiquette 把它留给写入/批量任务）。
    for request in received(&server).await {
        assert!(
            !request.url.query_pairs().any(|(key, _)| key == "maxlag"),
            "只读请求不该带 maxlag：{}",
            request.url
        );
    }
}

#[tokio::test]
async fn wikimedia_maxlag_is_reported_immediately_with_server_lag() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/wikidata/w/api.php"))
        .and(query_param("list", "search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "error": {"code": "maxlag", "lag": 0.05, "info": "Waiting for wdqs"}
        })))
        .mount(&server)
        .await;

    let started = Instant::now();
    let error = scraper(&server)
        .scrape(&ScrapeTarget::movie(ids(Some("tt2271315"), None, None)))
        .await
        .expect_err("maxlag 应报限流");
    let elapsed = started.elapsed();

    match error {
        ScrapeError::RateLimited { retry_after, .. } => {
            assert_eq!(retry_after, Some(Duration::from_secs_f64(0.05)));
        }
        other => panic!("期望 RateLimited，实际 {other:?}"),
    }
    // 不在库里 sleep，也不重试：一次请求就交出去。
    assert_eq!(received(&server).await.len(), 1, "maxlag 不该在库内重试");
    assert!(
        elapsed < Duration::from_millis(50),
        "不应等 lag，elapsed = {elapsed:?}"
    );
}

#[tokio::test]
async fn wikimedia_ratelimited_code_is_rate_limited() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/wikidata/w/api.php"))
        .and(query_param("list", "search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "error": {"code": "ratelimited", "info": "Too many requests"}
        })))
        .mount(&server)
        .await;

    let error = scraper(&server)
        .scrape(&ScrapeTarget::movie(ids(Some("tt2271315"), None, None)))
        .await
        .expect_err("ratelimited 应报限流");
    assert!(matches!(error, ScrapeError::RateLimited { .. }));
    assert_eq!(received(&server).await.len(), 1);
}

#[tokio::test]
async fn wikimedia_other_api_errors_are_not_swallowed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/wikidata/w/api.php"))
        .and(query_param("list", "search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "error": {"code": "badvalue", "info": "Unrecognized value for parameter"}
        })))
        .mount(&server)
        .await;

    // 以前会被当成「搜索没有结果」→ 整条链变成 NotFound。
    let error = scraper(&server)
        .scrape(&ScrapeTarget::movie(ids(Some("tt2271315"), None, None)))
        .await
        .expect_err("MediaWiki 错误不该当成没找到");
    match error {
        ScrapeError::Decode { origin, message } => {
            assert_eq!(origin.as_str(), "Wikidata");
            assert!(message.contains("badvalue"), "message = {message}");
        }
        other => panic!("期望 Decode，实际 {other:?}"),
    }
    assert_eq!(received(&server).await.len(), 1);
}

#[tokio::test]
async fn wikidata_uses_tmdb_property_for_movies_without_imdb() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/wikidata/w/api.php"))
        .and(query_param("list", "search"))
        .and(query_param("srsearch", "haswbstatement:P4947=603"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "query": {"search": [{"title": "Q603"}]}
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/wikidata/w/api.php"))
        .and(query_param("action", "wbgetentities"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "entities": {"Q603": {"sitelinks": {"enwiki": {"title": "The Matrix"}}}}
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/en/w/api.php"))
        .and(query_param("prop", "extracts"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "query": {"pages": {"1": {"pageid": 1, "title": "The Matrix", "extract": "A hacker learns the truth."}}}
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/en/w/api.php"))
        .and(query_param("prop", "pageimages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "query": {"pages": {"1": {"pageid": 1, "title": "The Matrix"}}}
        })))
        .mount(&server)
        .await;

    let result = scraper(&server)
        .scrape(&ScrapeTarget::movie(ids(None, None, Some("603"))))
        .await
        .expect("应通过 TMDB 属性定位到实体");
    assert_eq!(result.external_id, "Q603");
    assert_eq!(
        result.overview.expect("应有简介").0,
        "A hacker learns the truth."
    );
}

// ---------------------------------------------------------------------------
// 429 / Retry-After
// ---------------------------------------------------------------------------

#[tokio::test]
async fn retry_after_beyond_cap_is_returned_immediately() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/tvmaze/shows/18"))
        .respond_with(ResponseTemplate::new(200).set_body_json(show_json()))
        .with_priority(2)
        .mount(&server)
        .await;
    // 优先级更高、只生效一次：只该被请求一次。
    Mock::given(method("GET"))
        .and(path("/tvmaze/shows/18"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "30"))
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/tvmaze/shows/18/episodes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(episodes_json()))
        .mount(&server)
        .await;

    let started = Instant::now();
    let error = scraper(&server)
        .scrape(&ScrapeTarget::show(18))
        .await
        .expect_err("Retry-After 超过库内上限时不该在库里等");
    let elapsed = started.elapsed();

    // `retry_after_cap` = 300ms，30 秒远超过它：原值原样交给调用方。
    match error {
        ScrapeError::RateLimited { retry_after, .. } => {
            assert_eq!(retry_after, Some(Duration::from_secs(30)));
        }
        other => panic!("期望 RateLimited，实际 {other:?}"),
    }
    assert!(
        elapsed < Duration::from_secs(1),
        "不应在库里等 Retry-After，elapsed = {elapsed:?}"
    );
    assert_eq!(received(&server).await.len(), 1, "只该发出一次请求");
}

#[tokio::test]
async fn retry_after_within_cap_is_retried_in_library() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/tvmaze/shows/18"))
        .respond_with(ResponseTemplate::new(200).set_body_json(show_json()))
        .with_priority(2)
        .mount(&server)
        .await;
    // `Retry-After: 0` 在上限（300ms）以内：库内等 0 秒再重试。
    Mock::given(method("GET"))
        .and(path("/tvmaze/shows/18"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/tvmaze/shows/18/episodes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(episodes_json()))
        .mount(&server)
        .await;

    let result = scraper(&server)
        .scrape(&ScrapeTarget::show(18))
        .await
        .expect("上限内重试后应成功");
    assert_eq!(result.source, ScrapeSource::Tvmaze);
    assert_eq!(received(&server).await.len(), 3, "首次 + 重试 + 单集");
}

/// `config` 的 `retry_after_cap` 是 300ms，这里要一个能盖住 `Retry-After: 1` 的上限。
fn config_with_cap(server: &MockServer, cap: Duration) -> ScrapeConfig {
    ScrapeConfig {
        retry_after_cap: cap,
        ..config(server)
    }
}

/// 退避时不得持有来源的串行闸门：否则一次 429 会把同来源其它条目的请求全堵住。
#[tokio::test]
async fn backoff_does_not_hold_the_serial_gate() {
    let server = MockServer::start().await;

    // A 的搜索：第一次 429（Retry-After: 1，在上限 2s 内），重试后空结果。
    Mock::given(method("GET"))
        .and(path("/wikidata/w/api.php"))
        .and(query_param("srsearch", "haswbstatement:P345=tt0000001"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "1"))
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/wikidata/w/api.php"))
        .and(query_param("srsearch", "haswbstatement:P345=tt0000001"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"query": {"search": []}})))
        .with_priority(2)
        .mount(&server)
        .await;
    // B 的搜索：直接成功（空结果）。
    Mock::given(method("GET"))
        .and(path("/wikidata/w/api.php"))
        .and(query_param("srsearch", "haswbstatement:P345=tt0000002"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"query": {"search": []}})))
        .mount(&server)
        .await;

    let scraper = Scraper::new(config_with_cap(&server, Duration::from_secs(2)))
        .expect("HTTP 客户端应能构造");
    let a = ScrapeTarget::movie(ids(Some("tt0000001"), None, None));
    let b = ScrapeTarget::movie(ids(Some("tt0000002"), None, None));

    let started = Instant::now();
    let (first, second) = tokio::join!(scraper.scrape(&a), async {
        // 让 A 先拿到闸门并撞上 429。
        tokio::time::sleep(Duration::from_millis(50)).await;
        scraper.scrape(&b).await
    });
    let elapsed = started.elapsed();

    assert!(matches!(first, Err(ScrapeError::NotFound { .. })));
    assert!(matches!(second, Err(ScrapeError::NotFound { .. })));
    // 串行执行：总耗时约 1s（A 的退避）而不是 2s（A 等完才轮到 B）。
    assert!(
        elapsed < Duration::from_millis(1_800),
        "退避时闸门应已释放，elapsed = {elapsed:?}"
    );

    let searches: Vec<String> = received(&server)
        .await
        .iter()
        .filter_map(|request| {
            request
                .url
                .query_pairs()
                .find(|(key, _)| key == "srsearch")
                .map(|(_, value)| value.into_owned())
        })
        .collect();
    assert_eq!(
        searches,
        vec![
            "haswbstatement:P345=tt0000001".to_string(),
            "haswbstatement:P345=tt0000002".to_string(),
            "haswbstatement:P345=tt0000001".to_string(),
        ],
        "B 的请求应插在 A 的退避期间，而不是等 A 重试完"
    );
}

#[tokio::test]
async fn repeated_rate_limit_is_reported() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tvmaze/shows/18"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
        .mount(&server)
        .await;

    let error = scraper(&server)
        .scrape(&ScrapeTarget::show(18))
        .await
        .expect_err("持续 429 应报错");
    assert!(matches!(error, ScrapeError::RateLimited { .. }));
    assert_eq!(received(&server).await.len(), 3, "首次 + 2 次重试");
}

// ---------------------------------------------------------------------------
// TMDB
// ---------------------------------------------------------------------------

async fn mount_tmdb_configuration(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/tmdb/configuration"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "images": {
                "secure_base_url": "https://image.tmdb.org/t/p/",
                "poster_sizes": ["w92", "w342", "w500", "original"],
                "backdrop_sizes": ["w780", "w1280", "original"]
            }
        })))
        .mount(server)
        .await;
}

/// v3 `api_key` 的形状：32 位十六进制（`TmdbKey::parse` 只认这种或 `eyJ` 令牌）。
const TMDB_V3_KEY: &str = "0123456789abcdef0123456789abcdef";
/// v4 读取令牌的形状：`eyJ` 开头的 JWT。
const TMDB_V4_TOKEN: &str = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJub3ZhIn0.c2ln";

fn tmdb_config(server: &MockServer) -> ScrapeConfig {
    ScrapeConfig {
        tmdb_api_key: Some(TMDB_V3_KEY.to_string()),
        ..config(server)
    }
}

#[tokio::test]
async fn tmdb_movie_uses_zh_overview_and_image_sizes() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tmdb/movie/603"))
        .and(query_param("api_key", TMDB_V3_KEY))
        .and(query_param("language", "zh-CN"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": 603,
            "overview": "中文简介",
            "poster_path": "/poster.jpg",
            "backdrop_path": "/backdrop.jpg"
        })))
        .mount(&server)
        .await;
    mount_tmdb_configuration(&server).await;

    let result = Scraper::new(tmdb_config(&server))
        .expect("应能构造")
        .scrape(&ScrapeTarget::movie(ids(None, None, Some("603"))))
        .await
        .expect("应匹配到 TMDB");

    assert_eq!(result.source, ScrapeSource::Tmdb);
    assert_eq!(result.external_id, "603");
    assert_eq!(result.overview.expect("中文简介").0, "中文简介");
    assert_eq!(
        result.poster.as_ref().map(|image| image.url.as_str()),
        Some("https://image.tmdb.org/t/p/w500/poster.jpg")
    );
    assert_eq!(
        result.backdrop.as_ref().map(|image| image.url.as_str()),
        Some("https://image.tmdb.org/t/p/w1280/backdrop.jpg")
    );
    assert_eq!(
        result.page_url,
        Some(format!("{}/web/movie/603", server.uri()))
    );
    // v3 key 只走查询串，不该出现在 Authorization 头里。
    for request in received(&server).await {
        assert!(
            request.headers.get("authorization").is_none(),
            "v3 key 不该带 Authorization 头"
        );
    }
}

#[tokio::test]
async fn tmdb_v4_token_is_sent_as_bearer_header() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tmdb/movie/603"))
        .and(header("authorization", format!("Bearer {TMDB_V4_TOKEN}")))
        .and(query_param("language", "zh-CN"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": 603,
            "overview": "中文简介",
            "poster_path": null,
            "backdrop_path": null
        })))
        .mount(&server)
        .await;
    mount_tmdb_configuration(&server).await;

    let result = Scraper::new(ScrapeConfig {
        tmdb_api_key: Some(TMDB_V4_TOKEN.to_string()),
        ..config(&server)
    })
    .expect("应能构造")
    .scrape(&ScrapeTarget::movie(ids(None, None, Some("603"))))
    .await
    .expect("应匹配到 TMDB");
    assert_eq!(result.source, ScrapeSource::Tmdb);

    // v4 令牌只在请求头里：查询串里一个 key 参数都不该有。
    for request in received(&server).await {
        assert!(
            !request.url.query_pairs().any(|(key, _)| key == "api_key"),
            "v4 令牌不该进查询串：{}",
            request.url
        );
        assert_eq!(
            request
                .headers
                .get("authorization")
                .and_then(|value| value.to_str().ok()),
            Some(format!("Bearer {TMDB_V4_TOKEN}").as_str()),
            "每个 TMDB 请求都该带 Authorization"
        );
    }
}

#[tokio::test]
async fn tmdb_malformed_key_is_key_invalid_without_requests() {
    let server = MockServer::start().await;

    let error = match Scraper::new(ScrapeConfig {
        tmdb_api_key: Some("test-key".to_string()),
        ..config(&server)
    }) {
        Ok(_) => panic!("格式不对的 key 不该构造出 Scraper"),
        Err(error) => error,
    };
    assert!(
        matches!(error, ScrapeError::KeyInvalid { .. }),
        "实际 {error:?}"
    );
    assert!(
        received(&server).await.is_empty(),
        "key 格式不对时一个请求都不发"
    );
}

#[tokio::test]
async fn tmdb_empty_zh_overview_falls_back_to_english() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tmdb/movie/603"))
        .and(query_param("language", "zh-CN"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": 603,
            "overview": "  ",
            "poster_path": null,
            "backdrop_path": null
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/tmdb/movie/603"))
        .and(query_param("language", "en-US"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": 603,
            "overview": "English overview",
            "poster_path": null,
            "backdrop_path": null
        })))
        .mount(&server)
        .await;
    mount_tmdb_configuration(&server).await;

    let result = Scraper::new(tmdb_config(&server))
        .expect("应能构造")
        .scrape(&ScrapeTarget::movie(ids(None, None, Some("603"))))
        .await
        .expect("应回退英文简介");

    let (overview, language) = result.overview.expect("应有英文简介");
    assert_eq!(overview, "English overview");
    assert_eq!(language.as_str(), "en");
}

#[tokio::test]
async fn tmdb_find_by_imdb_id_works_without_tmdb_id() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tmdb/find/tt0133093"))
        .and(query_param("external_source", "imdb_id"))
        .and(query_param("language", "zh-CN"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "movie_results": [{
                "id": 603,
                "overview": "",
                "poster_path": "/poster.jpg",
                "backdrop_path": null
            }],
            "tv_results": []
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/tmdb/movie/603"))
        .and(query_param("language", "en-US"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": 603,
            "overview": "English overview",
            "poster_path": null,
            "backdrop_path": null
        })))
        .mount(&server)
        .await;
    mount_tmdb_configuration(&server).await;

    let result = Scraper::new(tmdb_config(&server))
        .expect("应能构造")
        .scrape(&ScrapeTarget::movie(ids(Some("tt0133093"), None, None)))
        .await
        .expect("应通过 /find 匹配");
    assert_eq!(result.source, ScrapeSource::Tmdb);
    assert_eq!(result.external_id, "603");
}

#[tokio::test]
async fn tmdb_does_not_follow_redirects_with_the_key() {
    let server = MockServer::start().await;
    let elsewhere = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/tmdb/movie/603"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("Location", format!("{}/tmdb/movie/603", elsewhere.uri())),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/tmdb/movie/603"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 603})))
        .mount(&elsewhere)
        .await;

    let error = Scraper::new(tmdb_config(&server))
        .expect("应能构造")
        .scrape(&ScrapeTarget::movie(ids(None, None, Some("603"))))
        .await
        .expect_err("TMDB 跳转不该跟随（key 不能跟着跑）");
    assert!(
        matches!(error, ScrapeError::Network { .. }),
        "实际 {error:?}"
    );
    assert!(
        received(&elsewhere).await.is_empty(),
        "跳转目标一个请求都不该收到"
    );
}

#[tokio::test]
async fn tmdb_invalid_key_maps_to_key_invalid() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tmdb/movie/603"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "status_code": 7,
            "status_message": "Invalid API key"
        })))
        .mount(&server)
        .await;

    let error = Scraper::new(tmdb_config(&server))
        .expect("应能构造")
        .scrape(&ScrapeTarget::movie(ids(None, None, Some("603"))))
        .await
        .expect_err("key 无效应报错");
    match error {
        ScrapeError::KeyInvalid { origin } => assert_eq!(origin.as_str(), "TMDB"),
        other => panic!("期望 KeyInvalid，实际 {other:?}"),
    }
}

#[tokio::test]
async fn tmdb_status_code_34_falls_back_to_free_sources() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tmdb/movie/603"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "status_code": 34,
            "status_message": "The resource you requested could not be found."
        })))
        .mount(&server)
        .await;
    // 免 key 来源也没找到 → 最终还是 NotFound，但 TMDB 的 34 被当成“没有”，不再报错。
    Mock::given(method("GET"))
        .and(path("/wikidata/w/api.php"))
        .and(query_param("list", "search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "query": {"search": []}
        })))
        .mount(&server)
        .await;

    let error = Scraper::new(tmdb_config(&server))
        .expect("应能构造")
        .scrape(&ScrapeTarget::movie(ids(None, None, Some("603"))))
        .await
        .expect_err("两边都没有就该 NotFound");
    assert!(matches!(error, ScrapeError::NotFound { .. }));
    // TMDB + Wikidata 搜索：确实回退到了免 key 来源。
    assert_eq!(received(&server).await.len(), 2);
}

#[tokio::test]
async fn tmdb_configuration_is_fetched_once_per_process() {
    let server = MockServer::start().await;
    for id in [603u32, 604] {
        Mock::given(method("GET"))
            .and(path(format!("/tmdb/movie/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": id,
                "overview": "简介",
                "poster_path": "/poster.jpg",
                "backdrop_path": null
            })))
            .mount(&server)
            .await;
    }
    mount_tmdb_configuration(&server).await;

    let scraper = Scraper::new(tmdb_config(&server)).expect("应能构造");
    for id in ["603", "604"] {
        scraper
            .scrape(&ScrapeTarget::movie(ids(None, None, Some(id))))
            .await
            .expect("应匹配到 TMDB");
    }

    let config_requests = received(&server)
        .await
        .into_iter()
        .filter(|request| request.url.path() == "/tmdb/configuration")
        .count();
    assert_eq!(config_requests, 1, "configuration 应在进程内缓存");
}

// ---------------------------------------------------------------------------
// 无可用 id
// ---------------------------------------------------------------------------

#[tokio::test]
async fn empty_provider_ids_mean_no_match_and_no_requests() {
    let server = MockServer::start().await;

    for target in [
        ScrapeTarget::movie(ProviderIds::default()),
        ScrapeTarget::series(ProviderIds::default()),
        ScrapeTarget::new(MediaKind::Episode, ProviderIds::default()),
    ] {
        let error = scraper(&server)
            .scrape(&target)
            .await
            .expect_err("没有 id 不该匹配");
        assert!(matches!(error, ScrapeError::NoMatch));
    }

    assert!(
        received(&server).await.is_empty(),
        "没有可用 id 时一个请求都不发"
    );
}

#[tokio::test]
async fn malformed_ids_are_not_used_in_urls() {
    let server = MockServer::start().await;
    // 形状不对的 id 被当成“没给”，所以仍然是 NoMatch。
    let target = ScrapeTarget::movie(ids(Some("../../etc/passwd"), None, Some("1/../2")));
    let error = scraper(&server)
        .scrape(&target)
        .await
        .expect_err("非法 id 不该匹配");
    assert!(matches!(error, ScrapeError::NoMatch));
    assert!(received(&server).await.is_empty());
}
