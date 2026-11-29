// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 独立的 HTTP 客户端：每来源限流、超时、幂等 GET 重试、429 分流。
//!
//! 为什么不用 provider 的客户端：
//!
//! - provider 的客户端带着媒体服务器的鉴权头（令牌），第三方站点**绝不能**看到；
//! - 两边的重试语义不同：provider 失败会影响界面状态（登录过期），这里只是"补一张图"。
//!
//! 所以这里自建 `reqwest::Client`（rustls + 平台根证书，不提供跳过校验的开关），
//! 每个请求只带固定 UA。地址与查询串不进错误（TMDB v3 key 在查询串、v4 令牌在请求头）。
//!
//! 跳转策略按来源分开（每来源一个 `reqwest::Client`）：
//!
//! - TMDB：`Policy::none()`——key 在查询串或 `Authorization` 头里，**不能**跟着跳转发出去；
//! - TVmaze：`/lookup/shows` 靠 301/302 跳到 `/shows/{id}`，只许留在同一 origin 或
//!   `*.tvmaze.com`，最多 [`MAX_REDIRECTS`] 跳；
//! - Wikimedia（Wikidata + Wikipedia）：只许同一 origin。
//!
//! 不符合策略的 3xx 不跟随（响应原样返回），由重试/错误逻辑当成 HTTP 失败。

use std::time::{Duration, SystemTime};

use reqwest::header::{AUTHORIZATION, RETRY_AFTER};
use serde_json::Value;
use tokio::sync::{Semaphore, SemaphorePermit};
use url::Url;

use crate::config::RateLimits;
use crate::error::{ScrapeError, Source};
use crate::rate::RateLimiter;

/// 单次请求超时。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// 幂等 GET 的最大重试次数（不含首次）。
const MAX_RETRIES: u32 = 2;

/// 传输层失败后的指数退避起始值。
const BACKOFF_BASE: Duration = Duration::from_millis(200);

/// 退避上限。
const BACKOFF_CAP: Duration = Duration::from_secs(2);

/// 固定 User-Agent：Wikimedia 要求客户端能被联系到。
pub const USER_AGENT: &str = concat!(
    "Nova/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/mengnanquq/nova)"
);

/// 跳转最多跟几跳。
///
/// `reqwest` 的 `previous()` 第一项是初始地址（不是跳转），所以 `len() > MAX_REDIRECTS`
/// 时停下 = 已经跟了 3 跳。
const MAX_REDIRECTS: usize = 3;

/// 构造带固定 UA、超时与指定跳转策略的客户端。
fn build_client(
    source: Source,
    redirect: reqwest::redirect::Policy,
) -> Result<reqwest::Client, ScrapeError> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(REQUEST_TIMEOUT)
        .redirect(redirect)
        .build()
        .map_err(|error| ScrapeError::network(source, format!("创建 HTTP 客户端失败：{error}")))
}

/// TMDB：一个跳转都不跟。
///
/// key 要么在查询串（v3 `api_key`）要么在 `Authorization` 头（v4 Bearer），两种都会
/// 跟着 `Location` 发出去，所以宁可把 3xx 当成失败。
fn tmdb_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::none()
}

/// TVmaze：只跟随同一 origin 或 `*.tvmaze.com`，最多 [`MAX_REDIRECTS`] 跳。
fn tvmaze_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let Some(start) = attempt.previous().first() else {
            return attempt.stop();
        };
        if attempt.previous().len() > MAX_REDIRECTS {
            return attempt.stop();
        }
        let next = attempt.url();
        if same_origin(start, next) || is_tvmaze_host(next) {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

/// Wikimedia：只跟随同一 origin（scheme + host + 端口都一样）。
fn same_origin_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let Some(start) = attempt.previous().first() else {
            return attempt.stop();
        };
        if attempt.previous().len() > MAX_REDIRECTS || !same_origin(start, attempt.url()) {
            return attempt.stop();
        }
        attempt.follow()
    })
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

/// `tvmaze.com` 或其子域，且走 https。
fn is_tvmaze_host(url: &Url) -> bool {
    url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|host| host == "tvmaze.com" || host.ends_with(".tvmaze.com"))
}

/// 一次发送的结果：`reqwest::Error` 要留着判断能不能重试，不能提前压成文案。
enum Sent {
    /// 响应头与完整的响应体（体在闸门内读完）。
    Response {
        status: reqwest::StatusCode,
        retry_after: Option<String>,
        body: Result<String, reqwest::Error>,
    },
    Transport(reqwest::Error),
}

/// 一个来源的节流装置（客户端与限流器一一对应：跳转策略按来源不同）。
struct Paced {
    client: reqwest::Client,
    limiter: RateLimiter,
    /// Wikimedia 要求串行：同一时刻只有一个请求在飞。
    serial: Option<Semaphore>,
}

impl Paced {
    fn new(client: reqwest::Client, per_second: u32, serial: bool) -> Self {
        Self {
            client,
            limiter: RateLimiter::per_second(per_second),
            serial: serial.then(|| Semaphore::new(1)),
        }
    }
}

/// crate 内部用的 HTTP 客户端。
pub(crate) struct HttpClient {
    tvmaze: Paced,
    wikimedia: Paced,
    tmdb: Paced,
    retry_after_cap: Duration,
}

impl HttpClient {
    /// 按配置构造（限流器与来源一一对应）。
    pub(crate) fn new(limits: RateLimits, retry_after_cap: Duration) -> Result<Self, ScrapeError> {
        Ok(Self {
            tvmaze: Paced::new(
                build_client(Source::Tvmaze, tvmaze_redirect_policy())?,
                limits.tvmaze_per_second,
                false,
            ),
            wikimedia: Paced::new(
                build_client(Source::Wikidata, same_origin_redirect_policy())?,
                limits.wikimedia_per_second,
                true,
            ),
            tmdb: Paced::new(
                build_client(Source::Tmdb, tmdb_redirect_policy())?,
                limits.tmdb_per_second,
                false,
            ),
            retry_after_cap,
        })
    }

    fn paced(&self, source: Source) -> &Paced {
        match source {
            Source::Tvmaze => &self.tvmaze,
            Source::Wikidata | Source::Wikipedia => &self.wikimedia,
            Source::Tmdb => &self.tmdb,
        }
    }

    /// GET 一个 JSON 响应（不带额外头）。
    pub(crate) async fn get_json(&self, source: Source, url: Url) -> Result<Value, ScrapeError> {
        self.get_json_with(source, url, None).await
    }

    /// GET 一个 JSON 响应，可选带一个 `Authorization` 头（TMDB v4 令牌走 Bearer）。
    ///
    /// 只用于幂等 GET：传输错误与 5xx 最多重试 [`MAX_RETRIES`] 次。
    ///
    /// 429 的处理按 `retry_after_cap` 分成两种：
    ///
    /// - `Retry-After` **不超过**上限：库内等这么久再重试（最多 [`MAX_RETRIES`] 次）；
    /// - `Retry-After` **超过**上限：**立刻**返回 [`ScrapeError::RateLimited`]（带服务端
    ///   给的原始 `retry_after`），退避交给调用方——库内等两秒既不够服务端要的时间，
    ///   又白占一次重试；
    /// - 没有 `Retry-After`：按指数退避。
    ///
    /// 等待期间不持有本来源的串行闸门与限流槽位：一次退避不该卡住同来源的其它请求。
    /// 请求头只在为 `Some` 时加上；跳转策略已经保证不会跟着 `Location` 发给别的 host。
    pub(crate) async fn get_json_with(
        &self,
        source: Source,
        url: Url,
        authorization: Option<String>,
    ) -> Result<Value, ScrapeError> {
        let paced = self.paced(source);
        let mut attempt: u32 = 0;
        loop {
            // 串行闸门与限流槽位覆盖“发这一次请求并读完响应体”，出了这个块就释放——
            // 体也在块内读完，Wikimedia 的串行才是真串行（不会在读体时并行开第二条连接）；
            // 退避的 sleep 必须在释放之后，否则一次 429 会把同来源的请求全堵住。
            let sent = {
                let _serial: Option<SemaphorePermit<'_>> = match &paced.serial {
                    Some(semaphore) => Some(
                        semaphore
                            .acquire()
                            .await
                            .map_err(|_| ScrapeError::network(source, "并发闸门已关闭"))?,
                    ),
                    None => None,
                };
                paced.limiter.acquire().await;
                let mut request = paced.client.get(url.clone());
                if let Some(value) = authorization.as_deref() {
                    request = request.header(AUTHORIZATION, value);
                }
                match request.send().await {
                    Ok(response) => {
                        let status = response.status();
                        let retry_after = response
                            .headers()
                            .get(RETRY_AFTER)
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_owned);
                        let body = response.text().await;
                        Sent::Response {
                            status,
                            retry_after,
                            body,
                        }
                    }
                    Err(error) => Sent::Transport(error),
                }
            };

            let (status, retry_after_header, body) = match sent {
                Sent::Response {
                    status,
                    retry_after,
                    body,
                } => (status, retry_after, body),
                Sent::Transport(error) => {
                    if is_retryable_transport(&error) && attempt < MAX_RETRIES {
                        attempt += 1;
                        sleep(backoff(attempt)).await;
                        continue;
                    }
                    return Err(ScrapeError::network(source, describe_transport(&error)));
                }
            };

            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                let retry_after = retry_after_header
                    .as_deref()
                    .and_then(|value| parse_retry_after(value, SystemTime::now()));

                // 服务端要的等待超过上限：不在库里等（等不够，还会白占一次重试），
                // 直接把原值交出去，由上层按自己的节奏退避。
                if retry_after.is_some_and(|wait| wait > self.retry_after_cap) {
                    tracing::debug!(
                        source = source.as_str(),
                        "Retry-After 超过库内上限，交给调用方退避"
                    );
                    return Err(ScrapeError::RateLimited {
                        origin: source,
                        retry_after,
                    });
                }

                if attempt < MAX_RETRIES {
                    attempt += 1;
                    let wait = match retry_after {
                        // 已经确认不超过上限。
                        Some(wait) => wait,
                        None => {
                            backoff(attempt).min(self.retry_after_cap.max(Duration::from_millis(1)))
                        }
                    };
                    tracing::debug!(
                        source = source.as_str(),
                        wait_ms = wait.as_millis(),
                        "被限流，按 Retry-After 退避"
                    );
                    sleep(wait).await;
                    continue;
                }
                return Err(ScrapeError::RateLimited {
                    origin: source,
                    retry_after,
                });
            }

            if !status.is_success() {
                // 错误体只用来识别 TMDB 的 status_code，不保留、不进错误文案。
                let body = body.unwrap_or_default();

                if source == Source::Tmdb {
                    if let Some(code) = tmdb_body_status(&body) {
                        if let Some(error) = crate::tmdb::status_error(source, code) {
                            return Err(error);
                        }
                    }
                }

                if status == reqwest::StatusCode::NOT_FOUND {
                    return Err(ScrapeError::NotFound { origin: source });
                }
                if status == reqwest::StatusCode::UNAUTHORIZED
                    || status == reqwest::StatusCode::FORBIDDEN
                {
                    return Err(ScrapeError::KeyInvalid { origin: source });
                }
                if status.is_server_error() && attempt < MAX_RETRIES {
                    attempt += 1;
                    sleep(backoff(attempt)).await;
                    continue;
                }
                return Err(ScrapeError::network(source, format!("HTTP {status}")));
            }

            let body =
                body.map_err(|error| ScrapeError::network(source, describe_transport(&error)))?;
            return serde_json::from_str(&body)
                .map_err(|error| ScrapeError::decode(source, format!("JSON 解析失败：{error}")));
        }
    }
}

fn is_retryable_transport(error: &reqwest::Error) -> bool {
    error.is_timeout() || error.is_connect() || error.is_request() || error.is_body()
}

/// 不含地址的失败描述：`reqwest::Error` 的 Display 会带 URL，这里只留类别。
fn describe_transport(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        "请求超时".to_string()
    } else if error.is_connect() {
        "无法建立连接".to_string()
    } else if error.is_body() || error.is_decode() {
        "响应体读取失败".to_string()
    } else {
        "请求失败".to_string()
    }
}

fn backoff(attempt: u32) -> Duration {
    BACKOFF_BASE
        .saturating_mul(1u32 << attempt.min(6))
        .min(BACKOFF_CAP)
}

async fn sleep(duration: Duration) {
    tokio::time::sleep(duration).await;
}

/// 解析 `Retry-After`（RFC 9110 §10.2.3）：秒数或 IMF-fixdate。
///
/// 写在这里而不是复用 provider 的实现：那是 `pub(crate)`，改可见性会把一个本 crate
/// 不需要的 API 暴露出去。认不出的格式返回 `None`，调用方退回指数退避。
pub(crate) fn parse_retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(seconds) = trimmed.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let at = parse_http_date(trimmed)?;
    Some(at.duration_since(now).unwrap_or(Duration::ZERO))
}

/// 解析 IMF-fixdate：`Sun, 06 Nov 1994 08:49:37 GMT`。
fn parse_http_date(value: &str) -> Option<SystemTime> {
    let mut parts = value.split_whitespace();
    let weekday = parts.next()?;
    let weekday_ok = weekday.len() == 4
        && weekday.ends_with(',')
        && weekday.as_bytes()[..3].iter().all(u8::is_ascii_alphabetic);
    if !weekday_ok {
        return None;
    }
    let day: u32 = parts.next()?.parse().ok()?;
    let month = month_from_name(parts.next()?)?;
    let year: i64 = parts.next()?.parse().ok()?;

    let mut clock = parts.next()?.split(':');
    let hour: u32 = clock.next()?.parse().ok()?;
    let minute: u32 = clock.next()?.parse().ok()?;
    let second: u32 = clock.next()?.parse().ok()?;
    if clock.next().is_some() || parts.next()? != "GMT" {
        return None;
    }
    if !(1..=31).contains(&day) || hour >= 24 || minute >= 60 || second >= 60 {
        return None;
    }

    let days = days_from_civil(year, month, day);
    let seconds = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3_600 + i64::from(minute) * 60 + i64::from(second))?;
    Some(SystemTime::UNIX_EPOCH + Duration::from_secs(u64::try_from(seconds).ok()?))
}

fn month_from_name(name: &str) -> Option<u32> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let index = MONTHS.iter().position(|m| name.eq_ignore_ascii_case(m))?;
    Some(u32::try_from(index).ok()? + 1)
}

/// 公历年月日 → 距 1970-01-01 的天数（Howard Hinnant 的 `days_from_civil`）。
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_from_march = i64::from((month + 9) % 12);
    let day_of_year = (153 * month_from_march + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// 从 TMDB 的错误体里取 `status_code`（业务码，不是 HTTP 状态）。
fn tmdb_body_status(body: &str) -> Option<i64> {
    serde_json::from_str::<Value>(body)
        .ok()?
        .get("status_code")?
        .as_i64()
}

/// 拼 `base + path`（base 末尾的 `/` 与 path 开头的 `/` 都容忍）。
pub(crate) fn endpoint(source: Source, base: &str, path: &str) -> Result<Url, ScrapeError> {
    let joined = format!(
        "{}{}",
        base.trim_end_matches('/'),
        if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        }
    );
    Url::parse(&joined)
        .map_err(|error| ScrapeError::decode(source, format!("地址拼接失败：{error}")))
}

/// 追加查询参数（自动百分号编码）。
pub(crate) fn with_query(url: &mut Url, params: &[(&str, &str)]) {
    let mut query = url.query_pairs_mut();
    for (key, value) in params {
        query.append_pair(key, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn epoch() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(784_111_777) // 1994-11-06T08:49:37Z
    }

    #[test]
    fn retry_after_seconds() {
        assert_eq!(
            parse_retry_after("120", epoch()),
            Some(Duration::from_secs(120))
        );
        assert_eq!(parse_retry_after(" 0 ", epoch()), Some(Duration::ZERO));
    }

    #[test]
    fn retry_after_http_date() {
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:50:37 GMT", epoch()),
            Some(Duration::from_secs(60))
        );
        // 过去的日期 = 现在就可以重试。
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:00:00 GMT", epoch()),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn retry_after_invalid_shapes_are_ignored() {
        assert_eq!(parse_retry_after("", epoch()), None);
        assert_eq!(parse_retry_after("soon", epoch()), None);
        assert_eq!(parse_retry_after("-1", epoch()), None);
        assert_eq!(
            parse_retry_after("Sunday, 06-Nov-94 08:49:37 GMT", epoch()),
            None
        );
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:49:37 UTC", epoch()),
            None
        );
    }

    #[test]
    fn backoff_grows_then_caps() {
        assert_eq!(backoff(0), Duration::from_millis(200));
        assert_eq!(backoff(1), Duration::from_millis(400));
        assert_eq!(backoff(10), BACKOFF_CAP);
    }

    #[test]
    fn endpoint_joins_without_double_slashes() {
        let url = endpoint(
            Source::Tvmaze,
            "https://api.tvmaze.com/",
            "/shows/1/episodes",
        )
        .expect("地址应能拼接");
        assert_eq!(url.as_str(), "https://api.tvmaze.com/shows/1/episodes");

        let url = endpoint(Source::Wikipedia, "https://zh.wikipedia.org", "w/api.php")
            .expect("地址应能拼接");
        assert_eq!(url.as_str(), "https://zh.wikipedia.org/w/api.php");
    }

    #[test]
    fn query_params_are_percent_encoded() {
        let mut url = endpoint(Source::Wikipedia, "https://zh.wikipedia.org", "/w/api.php")
            .expect("地址应能拼接");
        with_query(
            &mut url,
            &[("titles", "邪恶力量 (电视剧)"), ("format", "json")],
        );
        assert!(url.as_str().contains("format=json"));
        assert!(url.as_str().contains("%E9%82%AA%E6%81%B6"));
        assert!(!url.as_str().contains(' '));
    }

    #[test]
    fn tmdb_error_body_status_codes() {
        assert_eq!(
            tmdb_body_status(r#"{"status_code":7,"status_message":"x"}"#),
            Some(7)
        );
        assert_eq!(tmdb_body_status(r#"{"status_code":34}"#), Some(34));
        assert_eq!(tmdb_body_status("not json"), None);
        assert_eq!(tmdb_body_status("{}"), None);
    }
}
