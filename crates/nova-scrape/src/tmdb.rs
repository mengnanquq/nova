// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! TMDB（可选来源）：调用方传入 key 才参与。
//!
//! - 有 TMDB id：`/movie/{id}` / `/tv/{id}`，`language=zh-CN`，简介为空回退 `en-US`；
//! - 没有 TMDB id：`/find/{imdb}?external_source=imdb_id`；
//! - 图片：`/configuration` 的 `images.secure_base_url` + `poster_path` / `backdrop_path`，
//!   尺寸优先 w500 / w1280，没有就挑宽度最接近的；configuration 在进程内缓存一次；
//! - 错误码：`status_code 7` → [`ScrapeError::KeyInvalid`]，`34` → [`ScrapeError::NotFound`]。
//!
//! key 的通道按格式自动选：v4 读取令牌（`eyJ` 开头的 JWT）走
//! `Authorization: Bearer`，v3 `api_key`（32 位十六进制）留在查询串；两种都不像时
//! [`TmdbKey::parse`] 直接返回 `KeyInvalid`（一个请求都不发）。
//!
//! 本 crate 不读密钥环，key 由调用方（应用层）传入；错误与日志里不含 key（v3 在
//! 查询串、v4 在请求头，两者都不进错误文案）。

use serde::Deserialize;
use serde_json::Value;
use tokio::sync::OnceCell;

use nova_core::{Language, MediaKind};

use crate::error::{ScrapeError, Source};
use crate::http::{HttpClient, endpoint};
use crate::model::{ImageRef, ScrapeResult, ScrapeSource, ScrapeTarget};

/// 海报尺寸期望宽度。
const POSTER_WIDTH: u32 = 500;
/// 背景图尺寸期望宽度。
const BACKDROP_WIDTH: u32 = 1280;

/// `status_code`：API key 无效。
const STATUS_KEY_INVALID: i64 = 7;
/// `status_code`：找不到条目。
const STATUS_NOT_FOUND: i64 = 34;

/// `/configuration` 里我们关心的部分。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImageConfig {
    secure_base_url: String,
    poster_sizes: Vec<String>,
    backdrop_sizes: Vec<String>,
}

impl ImageConfig {
    fn poster_url(&self, path: &str) -> Option<String> {
        let size = pick_size(&self.poster_sizes, POSTER_WIDTH)?;
        Some(join_image_url(&self.secure_base_url, &size, path))
    }

    fn backdrop_url(&self, path: &str) -> Option<String> {
        let size = pick_size(&self.backdrop_sizes, BACKDROP_WIDTH)?;
        Some(join_image_url(&self.secure_base_url, &size, path))
    }
}

#[derive(Debug, Deserialize)]
struct RawConfiguration {
    images: RawImages,
}

#[derive(Debug, Deserialize)]
struct RawImages {
    secure_base_url: String,
    #[serde(default)]
    poster_sizes: Vec<String>,
    #[serde(default)]
    backdrop_sizes: Vec<String>,
}

/// `/movie/{id}`、`/tv/{id}` 与 `/find` 结果共有的字段。
#[derive(Debug, Clone, Deserialize)]
struct RawDetails {
    id: i64,
    #[serde(default)]
    overview: Option<String>,
    #[serde(default)]
    poster_path: Option<String>,
    #[serde(default)]
    backdrop_path: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawFind {
    #[serde(default)]
    movie_results: Vec<RawDetails>,
    #[serde(default)]
    tv_results: Vec<RawDetails>,
}

/// TMDB 的 key 通道。
///
/// 两种 key 不能混用通道：v4 读取令牌是 JWT，放查询串会被当成无效 key；v3 `api_key`
/// 放 `Authorization` 头也不认。形状足够区分（JWT 一定是 `eyJ` 开头的 base64url 段），
/// 所以调用方不必告诉本 crate 是哪种。
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum TmdbKey {
    /// v4 读取令牌（JWT），走 `Authorization: Bearer`。
    Bearer(String),
    /// v3 `api_key`，走查询串。
    Query(String),
}

impl TmdbKey {
    /// 按形状选通道；两种都不像就报 `KeyInvalid`（调用方不应发出任何请求）。
    pub(crate) fn parse(raw: &str) -> Result<Self, ScrapeError> {
        let key = raw.trim();
        // JWT：`eyJ` 开头，由 base64url 字符与 `.` 组成（不容空白）。
        let is_bearer = key.starts_with("eyJ")
            && key.len() > 3
            && key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
        if is_bearer {
            return Ok(Self::Bearer(key.to_string()));
        }
        // v3 api_key：32 位十六进制。
        if key.len() == 32 && key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Ok(Self::Query(key.to_string()));
        }
        Err(ScrapeError::KeyInvalid {
            origin: Source::Tmdb,
        })
    }

    /// `Authorization` 头的值（只有 v4 通道有）。
    fn authorization(&self) -> Option<String> {
        match self {
            Self::Bearer(token) => Some(format!("Bearer {token}")),
            Self::Query(_) => None,
        }
    }

    /// 查询串里的值（只有 v3 通道有）。
    fn query_value(&self) -> Option<&str> {
        match self {
            Self::Bearer(_) => None,
            Self::Query(key) => Some(key),
        }
    }
}

impl std::fmt::Debug for TmdbKey {
    /// 不把 key 打进调试输出。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TmdbKey(<已设置>)")
    }
}

/// 一次 TMDB 查询用的客户端（借用 `Scraper` 的组成部分）。
pub(crate) struct TmdbClient<'a> {
    http: &'a HttpClient,
    base: &'a str,
    web: &'a str,
    key: &'a TmdbKey,
    images: &'a OnceCell<ImageConfig>,
}

impl<'a> TmdbClient<'a> {
    pub(crate) fn new(
        http: &'a HttpClient,
        base: &'a str,
        web: &'a str,
        key: &'a TmdbKey,
        images: &'a OnceCell<ImageConfig>,
    ) -> Self {
        Self {
            http,
            base,
            web,
            key,
            images,
        }
    }

    /// 按 tmdb id 或 imdb id 查一部电影 / 一部剧。
    pub(crate) async fn lookup(&self, target: &ScrapeTarget) -> Result<ScrapeResult, ScrapeError> {
        let kind = match target.kind {
            MediaKind::Movie => MediaKind::Movie,
            MediaKind::Series | MediaKind::Season | MediaKind::Episode => MediaKind::Series,
        };

        let details = if let Some(tmdb) = target.tmdb() {
            self.details(kind, tmdb, "zh-CN").await?
        } else if let Some(imdb) = target.imdb() {
            self.find(imdb, kind).await?
        } else {
            return Err(ScrapeError::NoMatch);
        };

        let overview = self.overview(kind, &details, "zh-CN").await?;
        let images = self.image_config().await?;

        let mut result = ScrapeResult::new(ScrapeSource::Tmdb, details.id.to_string());
        result.overview = overview;
        result.poster = details
            .poster_path
            .as_deref()
            .and_then(|path| images.poster_url(path))
            .map(ImageRef::new);
        result.backdrop = details
            .backdrop_path
            .as_deref()
            .and_then(|path| images.backdrop_url(path))
            .map(ImageRef::new);
        result.page_url = Some(match kind {
            MediaKind::Movie => format!(
                "{}/{}/{}",
                self.web.trim_end_matches('/'),
                "movie",
                details.id
            ),
            _ => format!("{}/{}/{}", self.web.trim_end_matches('/'), "tv", details.id),
        });
        Ok(result)
    }

    async fn details(
        &self,
        kind: MediaKind,
        id: &str,
        language: &str,
    ) -> Result<RawDetails, ScrapeError> {
        let path = match kind {
            MediaKind::Movie => format!("/movie/{id}"),
            _ => format!("/tv/{id}"),
        };
        self.get::<RawDetails>(&path, &[("language", language)])
            .await
    }

    async fn find(&self, imdb: &str, kind: MediaKind) -> Result<RawDetails, ScrapeError> {
        let found: RawFind = self
            .get(
                &format!("/find/{imdb}"),
                &[("external_source", "imdb_id"), ("language", "zh-CN")],
            )
            .await?;
        let results = match kind {
            MediaKind::Movie => found.movie_results,
            _ => found.tv_results,
        };
        results.into_iter().next().ok_or(ScrapeError::NotFound {
            origin: Source::Tmdb,
        })
    }

    /// 中文简介为空时回退英文（记录最终用的是哪种语言）。
    async fn overview(
        &self,
        kind: MediaKind,
        details: &RawDetails,
        language: &str,
    ) -> Result<Option<(String, Language)>, ScrapeError> {
        if let Some(text) = non_empty(details.overview.as_deref()) {
            return Ok(Some((text.to_string(), language_tag(language))));
        }

        let fallback = self.details(kind, &details.id.to_string(), "en-US").await?;
        Ok(non_empty(fallback.overview.as_deref())
            .map(|text| (text.to_string(), Language::english())))
    }

    async fn image_config(&self) -> Result<&ImageConfig, ScrapeError> {
        self.images
            .get_or_try_init(|| async {
                let raw: RawConfiguration = self.get("/configuration", &[]).await?;
                Ok::<ImageConfig, ScrapeError>(ImageConfig {
                    secure_base_url: raw.images.secure_base_url,
                    poster_sizes: raw.images.poster_sizes,
                    backdrop_sizes: raw.images.backdrop_sizes,
                })
            })
            .await
    }

    async fn get<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        params: &[(&str, &str)],
    ) -> Result<T, ScrapeError> {
        let mut url = endpoint(Source::Tmdb, self.base, path)?;
        {
            let mut query = url.query_pairs_mut();
            if let Some(key) = self.key.query_value() {
                query.append_pair("api_key", key);
            }
            for (key, value) in params {
                query.append_pair(key, value);
            }
        }
        let value: Value = self
            .http
            .get_json_with(Source::Tmdb, url, self.key.authorization())
            .await?;
        if let Some(status) = value.get("status_code").and_then(Value::as_i64) {
            if let Some(error) = status_error(Source::Tmdb, status) {
                return Err(error);
            }
        }
        serde_json::from_value(value)
            .map_err(|error| ScrapeError::decode(Source::Tmdb, format!("响应字段不符：{error}")))
    }
}

/// TMDB 业务错误码 → 本 crate 的错误分类。
pub(crate) fn status_error(source: Source, status: i64) -> Option<ScrapeError> {
    match status {
        STATUS_KEY_INVALID => Some(ScrapeError::KeyInvalid { origin: source }),
        STATUS_NOT_FOUND => Some(ScrapeError::NotFound { origin: source }),
        _ => None,
    }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|text| !text.is_empty())
}

fn language_tag(language: &str) -> Language {
    match language.split('-').next() {
        Some(primary) if !primary.is_empty() => Language::new(primary.to_ascii_lowercase()),
        _ => Language::undetermined(),
    }
}

fn join_image_url(base: &str, size: &str, path: &str) -> String {
    format!(
        "{}/{}/{}",
        base.trim_end_matches('/'),
        size,
        path.trim_start_matches('/')
    )
}

/// 从 configuration 的尺寸表里挑最接近期望宽度的那个。
///
/// 顺序：精确命中 → 不小于期望宽度的最小固定尺寸 → 最大的固定尺寸 → `original`。
/// `original` 不当成“无限宽”参与比大小，否则它永远“最接近”任何目标。
fn pick_size(sizes: &[String], target: u32) -> Option<String> {
    fn width(size: &str) -> Option<u32> {
        size.strip_prefix('w')?.parse::<u32>().ok()
    }

    if let Some(exact) = sizes
        .iter()
        .find(|size| size.eq_ignore_ascii_case(&format!("w{target}")))
    {
        return Some(exact.clone());
    }

    let fixed: Vec<(&String, u32)> = sizes
        .iter()
        .filter_map(|size| width(size).map(|width| (size, width)))
        .collect();

    if let Some((size, _)) = fixed
        .iter()
        .filter(|(_, width)| *width >= target)
        .min_by_key(|(_, width)| *width)
    {
        return Some((*size).clone());
    }
    if let Some((size, _)) = fixed.iter().max_by_key(|(_, width)| *width) {
        return Some((*size).clone());
    }
    sizes
        .iter()
        .find(|size| size.eq_ignore_ascii_case("original"))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_size_prefers_requested_width() {
        let sizes = vec![
            "w92".to_string(),
            "w154".to_string(),
            "w342".to_string(),
            "w500".to_string(),
            "w780".to_string(),
            "original".to_string(),
        ];
        assert_eq!(pick_size(&sizes, POSTER_WIDTH).as_deref(), Some("w500"));
        // 没有 w1280 时退到最大的固定尺寸，而不是 original。
        assert_eq!(pick_size(&sizes, BACKDROP_WIDTH).as_deref(), Some("w780"));
        assert_eq!(
            pick_size(&["original".to_string()], BACKDROP_WIDTH).as_deref(),
            Some("original")
        );
    }

    #[test]
    fn pick_size_chooses_smallest_sufficient_when_exact_is_missing() {
        let sizes = vec!["w300".to_string(), "w600".to_string()];
        assert_eq!(pick_size(&sizes, POSTER_WIDTH).as_deref(), Some("w600"));

        // 都小于期望宽度时取最大的固定尺寸。
        let sizes = vec!["w92".to_string(), "w300".to_string()];
        assert_eq!(pick_size(&sizes, POSTER_WIDTH).as_deref(), Some("w300"));

        assert_eq!(pick_size(&[], POSTER_WIDTH), None);
        assert_eq!(pick_size(&["tall".to_string()], POSTER_WIDTH), None);
    }

    #[test]
    fn image_url_joins_without_double_slashes() {
        assert_eq!(
            join_image_url("https://image.tmdb.org/t/p/", "w500", "/abc.jpg"),
            "https://image.tmdb.org/t/p/w500/abc.jpg"
        );
    }

    #[test]
    fn status_codes_map_to_key_invalid_and_not_found() {
        assert!(matches!(
            status_error(Source::Tmdb, STATUS_KEY_INVALID),
            Some(ScrapeError::KeyInvalid { .. })
        ));
        assert!(matches!(
            status_error(Source::Tmdb, STATUS_NOT_FOUND),
            Some(ScrapeError::NotFound { .. })
        ));
        assert!(status_error(Source::Tmdb, 99).is_none());
    }

    #[test]
    fn language_tag_drops_region() {
        assert_eq!(language_tag("zh-CN").as_str(), "zh");
        assert_eq!(language_tag("en-US").as_str(), "en");
        assert!(language_tag("").is_undetermined());
    }
}
