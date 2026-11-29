// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! Wikidata → Wikipedia：电影（剧集兜底）的简介与自由图片（免 key）。
//!
//! 步骤固定串行：
//!
//! 1. Wikidata 按外部 id 搜实体：IMDb 用 `P345`，TMDB 电影用 `P4947`、剧集用 `P4983`；
//! 2. 取 zhwiki / enwiki 的 sitelinks（`wbgetentities&props=sitelinks&sitefilter=…`，
//!    比拿整份 `Special:EntityData/Q.json` 小得多）；
//! 3. 中文维基 `prop=extracts&exintro&explaintext&variant=zh-cn`，空则回退英文维基；
//! 4. `prop=pageimages&piprop=original|name&pilicense=free`：只要**自由**图片；
//! 5. `prop=imageinfo&iiprop=extmetadata|url`：作者（Artist，剥 HTML）、许可简称、
//!    许可地址、文件描述页。作者或许可缺任一项就**不用**这张图。
//!
//! 只读 GET **不带** `maxlag`：MediaWiki 的 API:Etiquette 把它留给写入与批量任务，
//! 单条只读查询不该因为从库延迟而被拒。限流由 [`HttpClient`] 统一负责（串行且 ≤1 次/秒）。
//!
//! 真收到 `error.code=maxlag` 时不在库里 sleep，直接报 `RateLimited{retry_after: lag}`。

use std::time::Duration;

use serde_json::Value;
use url::Url;

use crate::config::BaseUrls;
use crate::error::{ScrapeError, Source};
use crate::html::strip_html;
use crate::http::{HttpClient, endpoint, with_query};
use nova_core::MediaKind;

use crate::model::{Credit, ImageRef, ScrapeResult, ScrapeSource, ScrapeTarget};

/// IMDb 的 Wikidata 属性。
const PROP_IMDB: &str = "P345";
/// TMDB 电影 id 的 Wikidata 属性。
const PROP_TMDB_MOVIE: &str = "P4947";
/// TMDB 剧集 id 的 Wikidata 属性。
const PROP_TMDB_TV: &str = "P4983";

/// 维基站点（base + 语言标记）。
struct Wiki<'a> {
    base: &'a str,
    lang: &'static str,
}

/// 一个维基页面。
struct WikiPage {
    title: String,
    extract: String,
}

/// 查一个目标；没有对应实体 / 没有维基条目时返回 `Ok(None)`。
pub(crate) async fn lookup(
    http: &HttpClient,
    bases: &BaseUrls,
    target: &ScrapeTarget,
) -> Result<Option<ScrapeResult>, ScrapeError> {
    let Some(entity) = find_entity(http, bases, target).await? else {
        return Ok(None);
    };

    let sitelinks = fetch_sitelinks(http, bases, &entity).await?;
    let zh_title = sitelinks.zh;
    let en_title = sitelinks.en;

    if zh_title.is_none() && en_title.is_none() {
        return Ok(None);
    }

    let zh = Wiki {
        base: &bases.wikipedia_zh,
        lang: "zh",
    };
    let en = Wiki {
        base: &bases.wikipedia_en,
        lang: "en",
    };

    // 先中文：有页面就记下标题，简介为空再退英文。
    let zh_page = match &zh_title {
        Some(title) => fetch_page(http, &zh, title).await?,
        None => None,
    };
    let mut chosen: Option<(Wiki<'_>, WikiPage)> =
        zh_page.filter(|page| !page.extract.is_empty()).map(|page| {
            (
                Wiki {
                    base: zh.base,
                    lang: zh.lang,
                },
                page,
            )
        });

    if chosen.is_none() {
        if let Some(title) = &en_title {
            if let Some(page) = fetch_page(http, &en, title).await? {
                if !page.extract.is_empty() {
                    chosen = Some((
                        Wiki {
                            base: en.base,
                            lang: en.lang,
                        },
                        page,
                    ));
                }
            }
        }
    }

    // 图片跟文章走：中文有页面就在中文站找（中文站没自由图时不跨站再猜）。
    let image_wiki = if zh_title.is_some() { &zh } else { &en };
    let image_title = if zh_title.is_some() {
        zh_title.as_deref()
    } else {
        en_title.as_deref()
    };

    let result = match (&chosen, image_title) {
        (None, None) => return Ok(None),
        _ => {
            let mut result = ScrapeResult::new(ScrapeSource::Wikipedia, entity.clone());
            if let Some((wiki, page)) = &chosen {
                let language = nova_core::Language::new(wiki.lang);
                result.overview = Some((page.extract.clone(), language));
                result.page_url = article_url(Source::Wikipedia, wiki.base, &page.title).ok();
            }
            if let Some(title) = image_title {
                result.poster = fetch_free_image(http, image_wiki, title).await?;
                if result.page_url.is_none() {
                    result.page_url = article_url(Source::Wikipedia, image_wiki.base, title).ok();
                }
            }
            result
        }
    };
    // 简介与图片都空的「结果」等于没有结果：返回 None 让上层按 NotFound 处理，
    // 而不是拿一个只有 URL 的空 Some 去写缓存。
    if result.overview.is_none() && result.poster.is_none() {
        return Ok(None);
    }
    Ok(Some(result))
}

/// 按外部 id 找 Wikidata 实体（Q 号）。
async fn find_entity(
    http: &HttpClient,
    bases: &BaseUrls,
    target: &ScrapeTarget,
) -> Result<Option<String>, ScrapeError> {
    let search = if let Some(imdb) = target.imdb() {
        format!("haswbstatement:{PROP_IMDB}={imdb}")
    } else if let Some(tmdb) = target.tmdb() {
        let property = if target.kind == MediaKind::Movie {
            PROP_TMDB_MOVIE
        } else {
            PROP_TMDB_TV
        };
        format!("haswbstatement:{property}={tmdb}")
    } else {
        return Ok(None);
    };

    let mut url = endpoint(Source::Wikidata, &bases.wikidata, "/w/api.php")?;
    with_query(
        &mut url,
        &[
            ("action", "query"),
            ("list", "search"),
            ("srsearch", &search),
            ("srlimit", "1"),
            ("format", "json"),
        ],
    );
    let value = api_json(http, Source::Wikidata, url).await?;

    let title = value
        .get("query")
        .and_then(|query| query.get("search"))
        .and_then(Value::as_array)
        .and_then(|results| results.first())
        .and_then(|result| result.get("title"))
        .and_then(Value::as_str);

    Ok(title
        .filter(|title| {
            title.len() > 1
                && title.starts_with('Q')
                && title[1..].bytes().all(|byte| byte.is_ascii_digit())
        })
        .map(str::to_string))
}

/// 两个维基站的条目标题。
#[derive(Debug, Default)]
struct Sitelinks {
    zh: Option<String>,
    en: Option<String>,
}

async fn fetch_sitelinks(
    http: &HttpClient,
    bases: &BaseUrls,
    entity: &str,
) -> Result<Sitelinks, ScrapeError> {
    let mut url = endpoint(Source::Wikidata, &bases.wikidata, "/w/api.php")?;
    with_query(
        &mut url,
        &[
            ("action", "wbgetentities"),
            ("ids", entity),
            ("props", "sitelinks"),
            ("sitefilter", "zhwiki|enwiki"),
            ("format", "json"),
        ],
    );
    let value = api_json(http, Source::Wikidata, url).await?;
    let Some(sitelinks) = value
        .get("entities")
        .and_then(|entities| entities.get(entity))
        .and_then(|item| item.get("sitelinks"))
    else {
        return Ok(Sitelinks::default());
    };

    Ok(Sitelinks {
        zh: sitelink_title(sitelinks, "zhwiki"),
        en: sitelink_title(sitelinks, "enwiki"),
    })
}

fn sitelink_title(sitelinks: &Value, site: &str) -> Option<String> {
    sitelinks
        .get(site)
        .and_then(|link| link.get("title"))
        .and_then(Value::as_str)
        .filter(|title| !title.is_empty())
        .map(str::to_string)
}

/// 取页面简介（`explaintext`，已经是纯文本）。
async fn fetch_page(
    http: &HttpClient,
    wiki: &Wiki<'_>,
    title: &str,
) -> Result<Option<WikiPage>, ScrapeError> {
    let mut url = endpoint(Source::Wikipedia, wiki.base, "/w/api.php")?;
    let mut params = vec![
        ("action", "query"),
        ("prop", "extracts"),
        ("exintro", "1"),
        ("explaintext", "1"),
        ("redirects", "1"),
        ("titles", title),
        ("format", "json"),
    ];
    // `variant` 只对中文维基有意义；别的站点给了也用不上。
    if wiki.lang == "zh" {
        params.push(("variant", "zh-cn"));
    }
    with_query(&mut url, &params);
    let value = api_json(http, Source::Wikipedia, url).await?;
    let Some(page) = first_page(&value) else {
        return Ok(None);
    };
    if page.get("missing").is_some() {
        return Ok(None);
    }
    let Some(page_title) = page.get("title").and_then(Value::as_str) else {
        return Ok(None);
    };
    let extract = page
        .get("extract")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    Ok(Some(WikiPage {
        title: page_title.to_string(),
        extract,
    }))
}

/// 自由图片（`pilicense=free`）：拿文件页 + 原图地址，再补署名。
async fn fetch_free_image(
    http: &HttpClient,
    wiki: &Wiki<'_>,
    article_title: &str,
) -> Result<Option<ImageRef>, ScrapeError> {
    let mut url = endpoint(Source::Wikipedia, wiki.base, "/w/api.php")?;
    with_query(
        &mut url,
        &[
            ("action", "query"),
            ("prop", "pageimages"),
            ("piprop", "original|name"),
            ("pilicense", "free"),
            ("redirects", "1"),
            ("titles", article_title),
            ("format", "json"),
        ],
    );
    let value = api_json(http, Source::Wikipedia, url).await?;

    let Some(page) = first_page(&value) else {
        return Ok(None);
    };
    let file = page.get("pageimage").and_then(Value::as_str);
    let original = page
        .get("original")
        .and_then(|original| original.get("source"))
        .and_then(Value::as_str);
    let (Some(file), Some(image_url)) = (file, original) else {
        // 没有自由图片（常见：合理使用的海报）。
        return Ok(None);
    };

    let credit = fetch_credit(http, wiki, file).await?;
    match credit {
        Some(credit) => Ok(Some(ImageRef::with_credit(image_url, credit))),
        None => {
            tracing::debug!(file, "维基图片缺少作者或许可，丢弃");
            Ok(None)
        }
    }
}

/// 取图片署名；作者或许可缺失返回 `Ok(None)`（这张图就不用）。
async fn fetch_credit(
    http: &HttpClient,
    wiki: &Wiki<'_>,
    file: &str,
) -> Result<Option<Credit>, ScrapeError> {
    let mut url = endpoint(Source::Wikipedia, wiki.base, "/w/api.php")?;
    with_query(
        &mut url,
        &[
            ("action", "query"),
            ("prop", "imageinfo"),
            ("iiprop", "extmetadata|url"),
            ("titles", &format!("File:{file}")),
            ("format", "json"),
        ],
    );

    let value = match api_json(http, Source::Wikipedia, url).await {
        Ok(value) => value,
        // 元数据拿不到时按“没有图片”处理：缺署名的自由图片不允许展示。
        Err(ScrapeError::NotFound { .. } | ScrapeError::Decode { .. }) => {
            tracing::debug!(file, "维基图片元数据缺失");
            return Ok(None);
        }
        Err(error) => return Err(error),
    };

    let Some(info) = first_page(&value)
        .and_then(|page| page.get("imageinfo"))
        .and_then(Value::as_array)
        .and_then(|infos| infos.first())
    else {
        return Ok(None);
    };

    let metadata = info.get("extmetadata");
    let author = metadata
        .and_then(|metadata| metadata.get("Artist"))
        .and_then(|artist| artist.get("value"))
        .and_then(Value::as_str)
        .map(strip_html)
        .filter(|author| !author.is_empty());
    let license = metadata
        .and_then(|metadata| metadata.get("LicenseShortName"))
        .and_then(|license| license.get("value"))
        .and_then(Value::as_str)
        .map(strip_html)
        .filter(|license| !license.is_empty());
    let license_url = metadata
        .and_then(|metadata| metadata.get("LicenseUrl"))
        .and_then(|url| url.get("value"))
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
        .map(str::to_string);
    let page_url = info
        .get("descriptionurl")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
        .map(str::to_string);

    let (Some(author), Some(license)) = (author, license) else {
        return Ok(None);
    };
    Ok(Some(Credit {
        author,
        license,
        license_url,
        page_url,
    }))
}

/// 取一个 MediaWiki API 的 JSON，并把 API 层错误分类。
///
/// 只读 GET 不带 `maxlag`（见模块文档），所以正常情况下这里不会看到 `maxlag`。万一
/// 服务端仍以 `error.code=maxlag` 拒绝（HTTP 200 里的错误对象），**不在库里 sleep**：
/// 立即返回 `RateLimited{retry_after: 服务端给的 lag}`，退避交给调用方——库内睡几秒
/// 既不够服务端要的时间，又卡住同来源其它请求。
///
/// 其它 `error.code` 一律**不再吞掉**（以前当成“没结果”，等于把错误静默降级成
/// NotFound，上层会把它当成“这个条目没有简介”）：
///
/// - `ratelimited` → [`ScrapeError::RateLimited`]；
/// - 其余 → [`ScrapeError::Decode`]（错误码 + `info` 摘要，不含请求地址）。
async fn api_json(http: &HttpClient, source: Source, url: Url) -> Result<Value, ScrapeError> {
    let value = http.get_json(source, url).await?;
    let Some(error) = value.get("error") else {
        return Ok(value);
    };
    let code = error
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("unknown");

    match code {
        "maxlag" => Err(ScrapeError::RateLimited {
            origin: source,
            // 服务端报的 lag 原值（秒），不做截断。
            retry_after: error
                .get("lag")
                .and_then(Value::as_f64)
                .filter(|lag| lag.is_finite() && *lag > 0.0)
                .map(Duration::from_secs_f64),
        }),
        "ratelimited" => Err(ScrapeError::RateLimited {
            origin: source,
            retry_after: None,
        }),
        other => {
            let info = error
                .get("info")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let info: String = info.chars().take(120).collect();
            Err(ScrapeError::decode(
                source,
                format!("MediaWiki 返回错误 {other}：{info}"),
            ))
        }
    }
}

/// 维基条目 URL（`{base}/wiki/{title}`，标题里的空格变下划线）。
pub(crate) fn article_url(source: Source, base: &str, title: &str) -> Result<String, ScrapeError> {
    let mut url = Url::parse(base.trim_end_matches('/'))
        .map_err(|error| ScrapeError::decode(source, format!("条目地址拼接失败：{error}")))?;
    url.path_segments_mut()
        .map_err(|()| ScrapeError::decode(source, "条目地址不能作为基址"))?
        .extend(["wiki", &title.replace(' ', "_")]);
    Ok(url.into())
}

fn first_page(value: &Value) -> Option<&Value> {
    value
        .get("query")?
        .get("pages")?
        .as_object()?
        .values()
        .next()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn article_url_encodes_title() {
        let url = article_url(
            Source::Wikipedia,
            "https://zh.wikipedia.org",
            "邪恶力量 (电视剧)",
        )
        .expect("地址应能拼接");
        assert!(url.starts_with("https://zh.wikipedia.org/wiki/"));
        assert!(!url.contains(' '));
        assert!(url.contains("%E9%82%AA"));

        let url = article_url(
            Source::Wikipedia,
            "https://en.wikipedia.org/",
            "Supernatural (TV series)",
        )
        .expect("地址应能拼接");
        assert_eq!(
            url,
            "https://en.wikipedia.org/wiki/Supernatural_(TV_series)"
        );
    }

    #[test]
    fn sitelink_titles_are_read() {
        let value: Value = serde_json::from_str(
            r#"{"zhwiki":{"title":"邪恶力量"},"enwiki":{"title":"Supernatural (TV series)"}}"#,
        )
        .expect("样例应能解析");
        assert_eq!(
            sitelink_title(&value, "zhwiki").as_deref(),
            Some("邪恶力量")
        );
        assert_eq!(
            sitelink_title(&value, "enwiki").as_deref(),
            Some("Supernatural (TV series)")
        );
        assert_eq!(sitelink_title(&value, "jawiki"), None);
    }

    #[test]
    fn first_page_ignores_page_id() {
        let value: Value =
            serde_json::from_str(r#"{"query":{"pages":{"123":{"title":"T","extract":"E"}}}}"#)
                .expect("样例应能解析");
        assert_eq!(
            first_page(&value)
                .and_then(|page| page.get("extract"))
                .and_then(Value::as_str),
            Some("E")
        );
    }
}
