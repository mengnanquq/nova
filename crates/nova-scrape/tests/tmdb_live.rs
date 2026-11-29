// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! TMDB 真机连通性测试（`#[ignore]`，CI 里用 GitHub secret 提供 key）。
//!
//! 运行方式：
//!
//! ```text
//! NOVA_TMDB_LIVE_KEY=… cargo test -p nova-scrape --test tmdb_live -- --ignored
//! ```
//!
//! 没设置 `NOVA_TMDB_LIVE_KEY` 时直接返回（测试算通过），本地默认就是这种情况。
//!
//! `NOVA_TMDB_LIVE_KEY` 的两种格式都行：v4 读取令牌（`eyJ` 开头）走
//! `Authorization: Bearer`，v3 `api_key`（32 位十六进制）走查询串，通道由
//! `Scraper::new` 按格式自动选。
//!
//! 请求数上限 3：有效 key 一次 `/movie/{id}` + 一次 `/configuration`，假 key 一次
//! `/movie/{id}`。错误类型本身不带地址；本文件打印/断言前还会再脱敏一次，避免将来
//! 错误信息里混进 URL。

use nova_core::ProviderIds;
use nova_scrape::{ScrapeConfig, ScrapeError, ScrapeSource, ScrapeTarget, Scraper};

/// 从环境变量取 key；空白视同没给。
fn key_from_env() -> Option<String> {
    std::env::var("NOVA_TMDB_LIVE_KEY")
        .ok()
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
}

/// 把 key 从任何要输出的文本里抹掉（错误里若带 URL，key 就在 URL 里）。
fn redact(text: &str, key: &str) -> String {
    if key.is_empty() {
        return text.to_string();
    }
    text.replace(key, "<redacted>")
}

#[tokio::test]
#[ignore = "需要 NOVA_TMDB_LIVE_KEY（CI 由 secret 提供）"]
async fn tmdb_live_lookup_by_id_and_invalid_key_mapping() {
    let Some(key) = key_from_env() else {
        eprintln!("NOVA_TMDB_LIVE_KEY 未设置，跳过 TMDB live 测试");
        return;
    };

    let scraper = Scraper::new(ScrapeConfig::with_tmdb_key(key.clone()));
    let scraper = match scraper {
        Ok(scraper) => scraper,
        Err(error) => panic!("HTTP 客户端构造失败：{}", redact(&format!("{error}"), &key)),
    };

    // 1) 有效 key：按 TMDB id 查一部公开电影（Helvetica, 2007）。
    let target = ScrapeTarget::movie(ProviderIds {
        tmdb: Some("1394".to_string()),
        ..ProviderIds::default()
    });
    let result = match scraper.scrape(&target).await {
        Ok(result) => result,
        Err(error) => panic!("TMDB 按 id 查询失败：{}", redact(&format!("{error}"), &key)),
    };

    assert_eq!(result.source, ScrapeSource::Tmdb);
    assert_eq!(result.external_id, "1394");
    assert!(result.overview.is_some(), "TMDB 应返回简介");
    assert!(
        result.poster.is_some() || result.backdrop.is_some(),
        "TMDB 应返回至少一张图"
    );
    assert!(result.page_url.is_some(), "TMDB 应返回条目页地址");
    eprintln!(
        "TMDB live：overview={} 字，poster={}，backdrop={}",
        result
            .overview
            .as_ref()
            .map_or(0, |(text, _)| text.chars().count()),
        result.poster.is_some(),
        result.backdrop.is_some()
    );

    // 2) 假 key：验证 `status_code 7` → KeyInvalid。假 key 不打印。
    //    形状要是合法的 v3 key（32 位十六进制），否则 `Scraper::new` 在发请求之前
    //    就报 KeyInvalid（那条路径由 tests/scrape.rs 的
    //    `tmdb_malformed_key_is_key_invalid_without_requests` 覆盖）。
    let fake_key = "ffffffffffffffffffffffffffffffff";
    let invalid = match Scraper::new(ScrapeConfig::with_tmdb_key(fake_key)) {
        Ok(scraper) => scraper,
        Err(error) => panic!(
            "HTTP 客户端构造失败：{}",
            redact(&format!("{error}"), fake_key)
        ),
    };
    match invalid.scrape(&target).await {
        Err(ScrapeError::KeyInvalid { .. }) => {}
        Ok(_) => panic!("无效 key 不应查出结果"),
        Err(error) => panic!(
            "无效 key 应映射为 KeyInvalid，实际：{}",
            redact(&format!("{error}"), fake_key)
        ),
    }
}
