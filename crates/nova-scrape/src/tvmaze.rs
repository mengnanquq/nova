// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! TVmaze：剧集与单集剧照（免 key）。
//!
//! 只按外部 id 查：`/lookup/shows?imdb=` / `?thetvdb=`。TVmaze 对这两个查询会回
//! 301/302 跳转到 `/shows/{id}`，只由本 crate 的跳转策略在白名单内跟随（同一 origin
//! 或 `*.tvmaze.com`，最多 3 跳，见 `http.rs`）。
//!
//! 结果里的署名就是 show 的 `url`（tvmaze.com 页面）；文本/图片许可为 CC BY-SA，
//! 调用方展示时必须链接回该页。

use serde::Deserialize;

use crate::error::{ScrapeError, Source};
use crate::html::strip_html;
use crate::http::{HttpClient, endpoint, with_query};
use crate::model::{EpisodeInfo, ImageRef, ScrapeResult, ScrapeSource, ScrapeTarget};

/// TVmaze 的图片集合（`image.medium` / `image.original`）。
#[derive(Debug, Deserialize)]
struct RawImage {
    #[serde(default)]
    medium: Option<String>,
    #[serde(default)]
    original: Option<String>,
}

impl RawImage {
    /// 优先原图，没有就退到 medium。
    fn best(&self) -> Option<&str> {
        self.original.as_deref().or(self.medium.as_deref())
    }
}

/// `/lookup/shows`、`/shows/{id}`、`/shows/{id}/episodes` 共用的 show 字段。
#[derive(Debug, Deserialize)]
struct RawShow {
    id: i64,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    image: Option<RawImage>,
}

/// 单集。
#[derive(Debug, Deserialize)]
struct RawEpisode {
    #[serde(default)]
    season: Option<i64>,
    #[serde(default)]
    number: Option<i64>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    image: Option<RawImage>,
}

/// `/shows/{id}/images` 的元素。
#[derive(Debug, Deserialize)]
struct RawShowImage {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    main: Option<bool>,
    #[serde(default)]
    resolutions: Option<RawResolutions>,
}

#[derive(Debug, Deserialize)]
struct RawResolutions {
    #[serde(default)]
    original: Option<RawSize>,
    #[serde(default)]
    medium: Option<RawSize>,
}

#[derive(Debug, Deserialize)]
struct RawSize {
    #[serde(default)]
    url: Option<String>,
}

impl RawResolutions {
    fn best(&self) -> Option<&str> {
        self.original
            .as_ref()
            .and_then(|size| size.url.as_deref())
            .or_else(|| self.medium.as_ref().and_then(|size| size.url.as_deref()))
    }
}

/// 解析后的 show。
#[derive(Debug, Clone)]
pub(crate) struct ShowData {
    pub id: i64,
    pub page_url: Option<String>,
    pub summary: Option<String>,
    pub poster: Option<String>,
}

impl ShowData {
    fn from_raw(raw: RawShow) -> Self {
        Self {
            id: raw.id,
            page_url: raw.url,
            summary: raw.summary,
            poster: raw
                .image
                .as_ref()
                .and_then(RawImage::best)
                .map(str::to_string),
        }
    }
}

/// 按 imdb / tvdb 查 show；两个都没有或都没查到返回 `Ok(None)`。
pub(crate) async fn lookup(
    http: &HttpClient,
    base: &str,
    target: &ScrapeTarget,
) -> Result<Option<ShowData>, ScrapeError> {
    if let Some(imdb) = target.imdb() {
        let mut url = endpoint(Source::Tvmaze, base, "/lookup/shows")?;
        with_query(&mut url, &[("imdb", imdb)]);
        match fetch_show(http, url).await? {
            Some(show) => return Ok(Some(show)),
            None => tracing::debug!("TVmaze 没有这个 imdb id"),
        }
    }
    if let Some(tvdb) = target.tvdb() {
        let mut url = endpoint(Source::Tvmaze, base, "/lookup/shows")?;
        with_query(&mut url, &[("thetvdb", tvdb)]);
        return fetch_show(http, url).await;
    }
    Ok(None)
}

/// 按 TVmaze show id 直接取。
pub(crate) async fn show_by_id(
    http: &HttpClient,
    base: &str,
    show_id: u32,
) -> Result<Option<ShowData>, ScrapeError> {
    let url = endpoint(Source::Tvmaze, base, &format!("/shows/{show_id}"))?;
    fetch_show(http, url).await
}

async fn fetch_show(http: &HttpClient, url: url::Url) -> Result<Option<ShowData>, ScrapeError> {
    match http.get_json(Source::Tvmaze, url).await {
        Ok(value) => serde_json::from_value::<RawShow>(value)
            .map(|raw| Some(ShowData::from_raw(raw)))
            .map_err(|error| {
                ScrapeError::decode(Source::Tvmaze, format!("show 字段不符：{error}"))
            }),
        Err(ScrapeError::NotFound { .. }) => Ok(None),
        Err(error) => Err(error),
    }
}

/// 整部剧的单集，按 `(季号, 集号)` 索引；缺季号/集号的集跳过（无法对齐）。
pub(crate) async fn episodes(
    http: &HttpClient,
    base: &str,
    show_id: u32,
) -> Result<std::collections::BTreeMap<(u32, u32), EpisodeInfo>, ScrapeError> {
    let url = endpoint(Source::Tvmaze, base, &format!("/shows/{show_id}/episodes"))?;
    let value = http.get_json(Source::Tvmaze, url).await?;
    let raw: Vec<RawEpisode> = serde_json::from_value(value).map_err(|error| {
        ScrapeError::decode(Source::Tvmaze, format!("episodes 字段不符：{error}"))
    })?;

    let mut episodes = std::collections::BTreeMap::new();
    for episode in raw {
        let (Some(season), Some(number)) = (episode.season, episode.number) else {
            continue;
        };
        let (Ok(season), Ok(number)) = (u32::try_from(season), u32::try_from(number)) else {
            continue;
        };
        let overview = episode
            .summary
            .as_deref()
            .map(strip_html)
            .filter(|text| !text.is_empty());
        let still = episode
            .image
            .as_ref()
            .and_then(RawImage::best)
            .map(ImageRef::new);
        episodes.insert((season, number), EpisodeInfo { overview, still });
    }
    Ok(episodes)
}

/// `/shows/{id}/images` 里 `type=background` 的那张（优先 `main`）。
pub(crate) async fn backdrop(
    http: &HttpClient,
    base: &str,
    show_id: u32,
) -> Result<Option<ImageRef>, ScrapeError> {
    let url = endpoint(Source::Tvmaze, base, &format!("/shows/{show_id}/images"))?;
    let value = http.get_json(Source::Tvmaze, url).await?;
    let images: Vec<RawShowImage> = serde_json::from_value(value).map_err(|error| {
        ScrapeError::decode(Source::Tvmaze, format!("images 字段不符：{error}"))
    })?;

    let mut backgrounds = images.iter().filter(|image| {
        image
            .kind
            .as_deref()
            .is_some_and(|kind| kind.eq_ignore_ascii_case("background"))
    });
    let chosen = backgrounds
        .clone()
        .find(|image| image.main.unwrap_or(false))
        .or_else(|| backgrounds.next());

    Ok(chosen
        .and_then(|image| image.resolutions.as_ref())
        .and_then(RawResolutions::best)
        .map(ImageRef::new))
}

/// 把 show + 单集组装成结果。
pub(crate) fn build_result(
    show: &ShowData,
    episodes: std::collections::BTreeMap<(u32, u32), EpisodeInfo>,
    backdrop: Option<ImageRef>,
) -> ScrapeResult {
    let overview = show
        .summary
        .as_deref()
        .map(strip_html)
        .filter(|text| !text.is_empty())
        .map(|text| (text, nova_core::Language::english()));

    ScrapeResult {
        source: ScrapeSource::Tvmaze,
        external_id: show.id.to_string(),
        overview,
        poster: show.poster.as_deref().map(ImageRef::new),
        backdrop,
        page_url: show.page_url.clone(),
        episodes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_show_prefers_original_image() {
        let raw: RawShow = serde_json::from_str(
            r#"{"id":18,"url":"https://www.tvmaze.com/shows/18/supernatural",
                "summary":"<p>Sam &amp; Dean</p>",
                "image":{"medium":"https://x/medium.jpg","original":"https://x/original.jpg"}}"#,
        )
        .expect("样例应能解析");
        let show = ShowData::from_raw(raw);
        assert_eq!(show.poster.as_deref(), Some("https://x/original.jpg"));
        assert_eq!(show.summary.as_deref(), Some("<p>Sam &amp; Dean</p>"));
    }

    #[test]
    fn result_strips_summary_html() {
        let show = ShowData {
            id: 18,
            page_url: Some("https://www.tvmaze.com/shows/18/supernatural".to_string()),
            summary: Some("<p>Sam &amp; Dean <b>Winchester</b></p>".to_string()),
            poster: None,
        };
        let result = build_result(&show, Default::default(), None);
        assert_eq!(result.source, ScrapeSource::Tvmaze);
        assert_eq!(result.external_id, "18");
        assert_eq!(
            result.overview.as_ref().map(|(text, _)| text.as_str()),
            Some("Sam & Dean Winchester")
        );
        assert_eq!(
            result.page_url.as_deref(),
            Some("https://www.tvmaze.com/shows/18/supernatural")
        );
    }
}
