// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 免 key 来源的真机连通性抽查（`#[ignore]`，默认不跑）。
//!
//! 运行方式：
//!
//! ```text
//! cargo test -p nova-scrape --test live -- --ignored --nocapture
//! ```
//!
//! 请求预算：TVmaze 3 次（lookup + 302 跟随 + episodes），Wikimedia ≤6 次。
//! 只打印结论（有没有简介 / 海报 / 单集剧照），不落任何响应体。

use nova_core::ProviderIds;
use nova_scrape::{ScrapeConfig, ScrapeError, ScrapeSource, ScrapeTarget, Scraper};

fn imdb(id: &str) -> ProviderIds {
    ProviderIds {
        imdb: Some(id.to_string()),
        ..ProviderIds::default()
    }
}

/// 邪恶力量：确认 TVmaze 能给海报与单集剧照。
#[tokio::test]
#[ignore = "真机抽查：需要外网访问 TVmaze"]
async fn tvmaze_live_supernatural_has_poster_and_stills() {
    let scraper = Scraper::new(ScrapeConfig::new()).expect("HTTP 客户端应能构造");
    let target = ScrapeTarget::series(imdb("tt0460681"));

    let result = match scraper.scrape(&target).await {
        Ok(result) => result,
        Err(error) => panic!("TVmaze 按 imdb 查邪恶力量失败：{error}"),
    };

    assert_eq!(result.source, ScrapeSource::Tvmaze);
    assert!(result.poster.is_some(), "应有海报");
    assert!(!result.episodes.is_empty(), "应有单集");
    let stills = result
        .episodes
        .values()
        .filter(|episode| episode.still.is_some())
        .count();
    assert!(stills > 0, "应有单集剧照");

    eprintln!(
        "TVmaze live：show={}，单集 {}/{} 有剧照，海报={}，简介={} 字",
        result.external_id,
        stills,
        result.episodes.len(),
        result.poster.is_some(),
        result
            .overview
            .as_ref()
            .map_or(0, |(text, _)| text.chars().count())
    );
}

/// 本地缺图电影：确认 Wikidata→Wikipedia 有没有简介、有没有自由图片。
///
/// 这是抽查而不是回归：没有简介或没有自由图片都可能正确（合理使用的海报会被丢弃）。
#[tokio::test]
#[ignore = "真机抽查：需要外网访问 Wikidata / Wikipedia"]
async fn wikimedia_live_missing_poster_movie() {
    let scraper = Scraper::new(ScrapeConfig::new()).expect("HTTP 客户端应能构造");
    let target = ScrapeTarget::movie(imdb("tt2271315"));

    match scraper.scrape(&target).await {
        Ok(result) => {
            assert_eq!(result.source, ScrapeSource::Wikipedia);
            eprintln!(
                "Wikipedia live：entity={}，简介={}，语言={:?}，海报={}，带署名={}，文章页={}",
                result.external_id,
                result
                    .overview
                    .as_ref()
                    .map_or(0, |(text, _)| text.chars().count()),
                result
                    .overview
                    .as_ref()
                    .map(|(_, language)| language.as_str()),
                result.poster.is_some(),
                result
                    .poster
                    .as_ref()
                    .is_some_and(|image| image.credit.is_some()),
                result.page_url.is_some()
            );
        }
        // 上游限流（例如 Wikidata 的查询服务延迟超过 `maxlag=5`）不代表代码有问题：
        // 这次抽查判不了，如实打印出来，不把 `#[ignore]` 的抽查变成定时炸弹。
        Err(ScrapeError::RateLimited { .. }) => {
            eprintln!("Wikipedia live：上游限流（maxlag），本次抽查无法判定");
        }
        Err(error) => panic!("Wikidata→Wikipedia 查 tt2271315 失败：{error}"),
    }
}
