// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! [`MediaProvider`] 的具体实现：一套代码同时服务 Jellyfin 与 Emby。
//!
//! 差异集中在 [`Flavor`]（认证头名字、密码字段名、令牌兜底响应头），
//! 其余流程完全共用，理由见 [`mod@crate::mapping`] 的模块文档。
//!
//! # 令牌的生命周期
//!
//! ```text
//! 密码(SecretString) ──POST AuthenticateByName──> 令牌(SecretString)
//!                                                   │
//!                        ┌──────────────────────────┼─────────────────────────┐
//!                        ▼                          ▼                         ▼
//!               CredentialStore.set          Provider 内缓存            拼 Authorization 头
//!               （键名 jellyfin/<id>/token）  （RwLock<State>）         （只活一次请求）
//! ```
//!
//! 缓存只是为了不必每个请求都读一次钥匙串；明文在内存里始终是 [`SecretString`]，
//! 唯一的例外是拼 `Authorization` 头与 `api_key` 查询串时的那一份 `String`——
//! 它跟着 `reqwest` 的请求结构一起被丢弃。`Debug` 输出里不会有它，见
//! [`Provider`] 的手写 `Debug`。

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

use async_trait::async_trait;
use nova_core::{
    AuthState, ItemId, Language, MediaItem, MediaKind, MediaSource, MediaStream, PlaybackProgress,
    ServerId, ServerInfo, ServerKind, SourceId, StreamKind,
};
use nova_secrets::{CredentialStore, SecretError, SecretString};
use reqwest::header::{ACCEPT, HeaderMap, HeaderValue, RETRY_AFTER};
use reqwest::{RequestBuilder, Response, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;
use url::Url;

use crate::error::ProviderError;
use crate::http::{
    RetryPolicy, build_url, parse_base_url, parse_retry_after, validate_path_segment,
};
use crate::mapping::{
    Flavor, RawAuthenticationResult, RawErrorBody, RawItem, RawItemsResponse, RawPlaybackInfo,
    RawPublicSystemInfo, RawUser, duration_to_ticks, kind_from_public, kind_to_api, map_item,
    map_items, map_library, map_sources, play_method_to_api,
};
use crate::provider::MediaProvider;
use crate::types::{
    ChildrenReport, ImageRequest, ItemQuery, Library, Page, PlaybackSources, StreamTarget,
    SubtitleDownload,
};
use crate::{CLIENT_NAME, CLIENT_VERSION, MAX_EXTERNAL_SUBTITLE_BYTES};

/// 默认的单次请求超时。
///
/// 媒体库首页可能触发服务端全盘扫描，30 秒已经足够宽松；更长的等待应该由界面
/// 显示进度，而不是让一个 HTTP 请求挂在那里。
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// 连接阶段的超时上限。
///
/// 整体 `timeout` 管的是“从发出请求到收完响应”，TCP 握手卡住时要靠它自己兜住；
/// 5 秒足够跨市、跨洋连上家用服务器，再长就只能怪网络了。
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// 连接超时的下限。
///
/// 小于 1 秒的连接超时在真实网络上几乎必定误判（DNS 解析都不止），
/// 所以只有当调用方把整体超时调得比它更小时才会低于这个值（见 [`connect_timeout_for`]）。
pub const MIN_CONNECT_TIMEOUT: Duration = Duration::from_secs(1);

/// 声明自己是哪个设备。
///
/// `id` 应当在**同一台机器上保持稳定**（服务端用它区分播放会话、去重"继续观看"），
/// 但不要用网卡 MAC 之类能跨应用关联的硬件指纹。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    /// 显示名（"客厅的 Mac mini"）。
    pub name: String,
    /// 稳定标识。
    pub id: String,
}

impl DeviceInfo {
    /// 构造设备信息。
    pub fn new(name: impl Into<String>, id: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            id: id.into(),
        }
    }
}

/// 构造 [`Provider`] 需要的信息。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderConfig {
    /// 本机分配的服务器标识，用于拼凭证键名（`jellyfin/<server-id>/token`）。
    pub server_id: ServerId,
    /// 服务器基址，只接受 `http` / `https`。
    pub base_url: String,
    /// 界面上显示的服务器名；`None` 时用主机名。
    pub display_name: Option<String>,
    /// 设备信息。
    pub device: DeviceInfo,
    /// 服务端元数据语言偏好。
    pub metadata_language: Language,
    /// 上次认证得到的服务端用户标识（即 `ServerInfo.user_id`）。
    ///
    /// 多个 `/Users/{user_id}/…` 端点需要它，而它只在 `authenticate()` 的响应里出现；
    /// 新进程只拿得到凭证存储里的令牌，所以调用方应当把上次存下的 `user_id` 传进来。
    /// 留 `None` 也不会直接失败：[`Provider`] 会在第一次需要它时用当前令牌
    /// 惰性解析一次（`GET /Users/Me`）。
    pub user_id: Option<String>,
}

impl ProviderConfig {
    /// 最小配置：设备名固定为 `Nova`，设备标识由 `server_id` 派生。
    pub fn new(server_id: ServerId, base_url: impl Into<String>) -> Self {
        let device_id = format!("nova-{}", server_id.as_str());
        Self {
            server_id,
            base_url: base_url.into(),
            display_name: None,
            device: DeviceInfo::new(CLIENT_NAME, device_id),
            metadata_language: Language::undetermined(),
            user_id: None,
        }
    }

    /// 指定显示名。
    pub fn with_display_name(mut self, name: impl Into<String>) -> Self {
        self.display_name = Some(name.into());
        self
    }

    /// 指定设备信息。
    pub fn with_device(mut self, device: DeviceInfo) -> Self {
        self.device = device;
        self
    }

    /// 指定元数据语言偏好。
    pub fn with_metadata_language(mut self, language: Language) -> Self {
        self.metadata_language = language;
        self
    }

    /// 指定上次认证得到的用户标识。
    ///
    /// 给了就在构造时写进状态，不会再发 `GET /Users/Me`；空串按 `None` 处理。
    pub fn with_user_id(mut self, user_id: impl Into<String>) -> Self {
        self.user_id = Some(user_id.into());
        self
    }
}

/// 内部可变状态：令牌缓存 + 服务器信息快照。
struct State {
    info: ServerInfo,
    token: Option<SecretString>,
}

/// Emby / Jellyfin 的统一实现。
///
/// 用法：
///
/// ```no_run
/// # use std::sync::Arc;
/// use nova_core::ServerId;
/// use nova_provider::{Flavor, MediaProvider, Provider, ProviderConfig};
/// use nova_secrets::MemoryStore;
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let store = Arc::new(MemoryStore::new());
/// let config = ProviderConfig::new(ServerId::new("srv-1"), "http://192.168.1.10:8096");
/// let provider = Provider::new(Flavor::Jellyfin, config, store)?;
/// assert!(provider.server_info().is_plaintext());
/// # Ok(())
/// # }
/// ```
pub struct Provider {
    flavor: Flavor,
    base: Url,
    /// 规范化后的基址字符串（无末尾斜杠），用于对外展示。
    display_base: String,
    plaintext: bool,
    http: reqwest::Client,
    /// 下载服务端外挂字幕的客户端：**不跟随重定向**。
    ///
    /// 不能复用 `http`：reqwest 默认最多跟 10 次重定向，而字幕请求带着服务器
    /// 令牌。一个 302 到别的主机就等于把令牌交给那个主机。
    subtitle_http: reqwest::Client,
    credentials: Arc<dyn CredentialStore>,
    retry: RetryPolicy,
    device: DeviceInfo,
    credential_key: String,
    state: RwLock<State>,
    /// 惰性解析用户标识（`GET /Users/Me`）的串行化锁。
    ///
    /// 值本身只有一份，存在 `state.info.user_id` 里；这把锁只用来保证
    /// “并发的第一次调用只真的发一次请求”，见 [`Provider::user_id`]。
    user_id_resolve: tokio::sync::Mutex<()>,
    /// 每个条目最近一次 `PlaybackInfo` 给出的 `PlaySessionId`。
    ///
    /// 上报进度必须带它，否则服务端把上报当成"无媒体信息的会话"直接忽略（实测）。
    /// 由 [`Provider::playback_info`]（`sources()` / `sources_with_session()` 的共同实现）
    /// 写入；上报路径**不**读它：进度里已经带着起播时按会话快照的标识（见
    /// `PlaybackProgress::play_session_id`），没有标识就不发（见
    /// [`Provider::report_play_session`]）。这里的"最近一次"只留给
    /// [`MediaProvider::latest_play_session_id`](crate::MediaProvider::latest_play_session_id)
    /// 给旧版本落盘的待发项补标识（`sink::Progress::stamp`）。
    play_sessions: std::sync::Mutex<std::collections::HashMap<String, String>>,
}

impl Provider {
    /// 构造 provider。
    ///
    /// 会校验基址并尝试从凭证存储里取回上次登录的令牌（取不到就按未认证处理）。
    /// `config.user_id` 会直接写进状态（见 [`ProviderConfig::with_user_id`]）；
    /// 它为空而令牌有效时不会报错，而是在第一次需要用户标识时惰性解析。
    /// 基址不合规（`file://`、空主机、`javascript:` …）返回
    /// [`ProviderError::Unsupported`]。
    pub fn new(
        flavor: Flavor,
        config: ProviderConfig,
        credentials: Arc<dyn CredentialStore>,
    ) -> Result<Self, ProviderError> {
        let base = parse_base_url(&config.base_url)?;
        let http = build_http_client(DEFAULT_REQUEST_TIMEOUT)?;
        let subtitle_http = build_subtitle_http_client(DEFAULT_REQUEST_TIMEOUT)?;

        let credential_key = format!(
            "{}/{}/token",
            flavor.credential_prefix(),
            config.server_id.as_str()
        );

        // 读不到就按未认证处理：钥匙串锁着不该让整个界面打不开。
        let token = match credentials.get(&credential_key) {
            Ok(token) => token,
            Err(error) => {
                tracing::warn!(error = %error, "读取凭证失败，先按未认证处理");
                None
            }
        };

        let display_name = config
            .display_name
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| base.host_str().unwrap_or("未命名服务器").to_owned());
        let display_base = base.as_str().trim_end_matches('/').to_owned();

        let auth = match token {
            Some(_) => AuthState::Authorized {
                // 令牌能取回来，但用户名要等一次认证或服务端查询才能知道。
                user_name: String::new(),
                credential_key: credential_key.clone(),
            },
            None => AuthState::Unauthorized,
        };

        let info = ServerInfo {
            id: config.server_id,
            kind: flavor.server_kind(),
            name: display_name,
            base_url: display_base.clone(),
            version: None,
            user_id: config.user_id.filter(|id| !id.is_empty()),
            auth,
            metadata_language: config.metadata_language,
        };
        let plaintext = info.is_plaintext();

        Ok(Self {
            flavor,
            base,
            display_base,
            plaintext,
            http,
            subtitle_http,
            credentials,
            retry: RetryPolicy::default(),
            device: config.device,
            credential_key,
            state: RwLock::new(State { info, token }),
            user_id_resolve: tokio::sync::Mutex::new(()),
            play_sessions: std::sync::Mutex::new(std::collections::HashMap::new()),
        })
    }

    /// 注入重试策略（默认 3 次尝试、指数退避）。
    pub fn with_retry_policy(mut self, policy: RetryPolicy) -> Self {
        self.retry = policy;
        self
    }

    /// 注入单次请求超时。
    ///
    /// 超时时间参与"超时是否重试"的判定，所以必须在请求前设置好。
    /// 重建 HTTP 客户端失败时保留原来的超时，只记一条告警。
    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        match build_http_client(timeout) {
            Ok(http) => self.http = http,
            Err(error) => tracing::warn!(%error, "重建 HTTP 客户端失败，保留原超时"),
        }
        match build_subtitle_http_client(timeout) {
            Ok(http) => self.subtitle_http = http,
            Err(error) => tracing::warn!(%error, "重建字幕 HTTP 客户端失败，保留原超时"),
        }
        self
    }

    /// 服务端产品差异。
    pub fn flavor(&self) -> Flavor {
        self.flavor
    }
    /// 凭证存储里的键名（`jellyfin/<server-id>/token`），`AuthState::Authorized` 里存的就是它。
    pub fn credential_key(&self) -> &str {
        &self.credential_key
    }

    /// 基址是否使用明文 HTTP。
    pub fn is_plaintext(&self) -> bool {
        self.plaintext
    }

    /// 把公开接口里的服务器名与版本写回状态，返回更新后的快照。
    ///
    /// 失败时保留 `fallback`（本地已有的名字）：公开接口不可用不该让登录失败。
    /// 只在 [`MediaProvider::authenticate`] 里调用，其余端点不会打这个接口。
    async fn refresh_public_info(&self, fallback: ServerInfo) -> ServerInfo {
        match self.public_info().await {
            Ok(public) => {
                let mut state = self.write_state();
                state.info.name = public.name;
                state.info.version = public.version;
                state.info.clone()
            }
            Err(error) => {
                tracing::debug!(error = %error, "取公开服务器信息失败，保留本地信息");
                fallback
            }
        }
    }

    /// 当前用户标识。
    ///
    /// 状态里没有时（例如新进程只从凭证存储里恢复到了令牌），用当前认证头惰性发
    /// 一次 `GET /Users/Me` 把 `Id` 解析出来并**写回状态**；后续调用直接命中状态。
    /// 连令牌都没有（或服务端说令牌无效）时才报 [`ProviderError::NoToken`] /
    /// [`ProviderError::Unauthorized`]。
    ///
    /// 防并发重复请求：慢路径在 [`Provider::user_id_resolve`] 上排队，只有拿到锁的
    /// 那个调用会真的发请求，其余在锁释放后重新读状态就命中了（值的唯一来源是
    /// `state.info.user_id`，不存在两份缓存需要同步）。
    async fn user_id(&self) -> Result<String, ProviderError> {
        if let Some(id) = self.current_user_id()? {
            return Ok(id);
        }

        let _resolving = self.user_id_resolve.lock().await;
        if let Some(id) = self.current_user_id()? {
            return Ok(id);
        }

        let resolved = self.resolve_user_id().await?;
        self.write_state().info.user_id = Some(resolved.clone());
        Ok(resolved)
    }

    /// 读状态里已有的用户标识（已校验）；`None` 表示还不知道。
    fn current_user_id(&self) -> Result<Option<String>, ProviderError> {
        let id = self
            .read_state()
            .info
            .user_id
            .clone()
            .filter(|id| !id.is_empty());
        let Some(id) = id else {
            return Ok(None);
        };
        // 用户标识会被拼进 `/Users/{id}/…`；它来自服务端，同样当不可信输入。
        validate_path_segment(&id)
            .map_err(|_| ProviderError::InvalidResponse(USER_ID_SEGMENT_FIELD))?;
        Ok(Some(id))
    }

    /// `GET /Users/Me` → `Id`。
    async fn resolve_user_id(&self) -> Result<String, ProviderError> {
        let url = self.url(&["Users", "Me"], &[])?;
        let raw: RawUser = self.get_json(url).await?;
        let id = raw
            .id
            .filter(|id| !id.is_empty())
            .ok_or(ProviderError::InvalidResponse("用户信息里没有 id"))?;
        validate_path_segment(&id)
            .map_err(|_| ProviderError::InvalidResponse(USER_ID_SEGMENT_FIELD))?;
        tracing::debug!("已用已存令牌解析出用户标识");
        Ok(id)
    }

    fn token(&self) -> Result<SecretString, ProviderError> {
        self.read_state()
            .token
            .clone()
            .ok_or(ProviderError::NoToken)
    }

    fn read_state(&self) -> RwLockReadGuard<'_, State> {
        self.state.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write_state(&self) -> RwLockWriteGuard<'_, State> {
        self.state.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// `Authorization: MediaBrowser Client="Nova", Device="…", DeviceId="…", Version="…", Token="…"`。
    ///
    /// `token` 为 `None` 时用于登录请求本身（此时还没有令牌）。
    ///
    /// 各字段里的值一律**严格校验**而不是“洗干净再用”：悄悄改写设备名会让
    /// 用户在服务端看到的设备列表与自己填的对不上，而继续用一个被改坏的令牌
    /// 只会得到一堆莫名其妙的 401。
    fn auth_header(&self, token: Option<&SecretString>) -> Result<HeaderValue, ProviderError> {
        let mut value = format!(
            "MediaBrowser Client=\"{}\", Device=\"{}\", DeviceId=\"{}\", Version=\"{}\"",
            checked_header_value(CLIENT_NAME, CLIENT_FIELD)?,
            checked_header_value(&self.device.name, DEVICE_NAME_FIELD)?,
            checked_header_value(&self.device.id, DEVICE_ID_FIELD)?,
            checked_header_value(CLIENT_VERSION, CLIENT_FIELD)?,
        );
        if let Some(token) = token {
            value.push_str(", Token=\"");
            value.push_str(checked_header_value(token.expose(), TOKEN_FIELD)?);
            value.push('"');
        }
        // 只校验、不回显：失败时绝不能把 value 塞进错误信息（里面有令牌）。
        HeaderValue::from_str(&value).map_err(|_| ProviderError::InvalidResponse("认证头无法编码"))
    }

    async fn send<F>(&self, make: F, idempotent: bool) -> Result<Response, ProviderError>
    where
        F: Fn() -> RequestBuilder,
    {
        self.send_accepting(make, idempotent, &[]).await
    }

    /// 与 [`Self::send`] 相同，但 `accept` 里的失败状态码不转成错误，而是原样交回调用方。
    ///
    /// 只给“失败状态本身就是一种答案”的端点用：`PlaybackInfo` 对容器条目回 `400`
    /// / `404`，意思是“这个条目没有媒体源”（见 [`MediaProvider::sources`]）。
    /// `401` 这类语义明确的失败不要放进 `accept`。
    async fn send_accepting<F>(
        &self,
        make: F,
        idempotent: bool,
        accept: &[StatusCode],
    ) -> Result<Response, ProviderError>
    where
        F: Fn() -> RequestBuilder,
    {
        // 只对幂等 GET 重试；POST（上报进度）重发可能把进度写两遍。
        let attempts = if idempotent {
            self.retry.max_attempts()
        } else {
            1
        };
        let mut last_error: Option<ProviderError> = None;
        // 上一轮失败响应给出的 `Retry-After`，只在下一轮重试时用一次。
        let mut retry_after: Option<Duration> = None;

        for attempt in 1..=attempts {
            if attempt > 1 {
                let delay = self
                    .retry
                    .delay_with_retry_after(attempt - 1, retry_after.take());
                tracing::debug!(
                    attempt,
                    delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                    "重试请求"
                );
                tokio::time::sleep(delay).await;
            }

            match make().send().await {
                Ok(response) => {
                    let status = response.status();
                    if status.is_success() || accept.contains(&status) {
                        return Ok(response);
                    }
                    let retryable = is_retryable_status(status);
                    // 头必须在响应被消费之前读出来。
                    let after = if retryable {
                        retry_after_delay(response.headers())
                    } else {
                        None
                    };
                    let error = self.error_from_response(response).await;
                    if retryable && attempt < attempts {
                        retry_after = after;
                        last_error = Some(error);
                        continue;
                    }
                    return Err(error);
                }
                Err(source) => {
                    // 只有超时值得重试：连不上、TLS 握手失败重试也没用。
                    let retryable = source.is_timeout();
                    let error = network_error(source);
                    if retryable && attempt < attempts {
                        last_error = Some(error);
                        continue;
                    }
                    return Err(error);
                }
            }
        }

        Err(last_error.unwrap_or_else(|| ProviderError::Network("请求失败".to_owned())))
    }

    /// 把失败响应翻译成错误。
    ///
    /// - 401 额外把状态标成“需要重新登录”；403 单独报 [`ProviderError::Forbidden`]，
    ///   不动状态（权限不足不等于令牌过期，误标会让用户被无故登出）；
    /// - 5xx 与 429 一律保留状态码，让 [`ProviderError::is_transient`] 能正确回答
    ///   “上层还要不要再试”；服务端给的可读原因**完全不入日志**（它可能回显
    ///   请求地址与令牌），只记状态码与长度。
    async fn error_from_response(&self, response: Response) -> ProviderError {
        let status = response.status();
        if status == StatusCode::UNAUTHORIZED {
            self.mark_expired();
            return ProviderError::Unauthorized;
        }
        if status == StatusCode::FORBIDDEN {
            // 只报「没有权限」：上层据此按普通失败处理，不会写成「登录已过期」。
            return ProviderError::Forbidden;
        }
        if status == StatusCode::NOT_FOUND {
            return ProviderError::NotFound;
        }
        // 3xx 不读响应体：即使它是一段带 `Message` 的 JSON，也不该把服务端文本
        // 带进错误（外挂字幕端点随后会把它翻译成“重定向已拒绝”）。主客户端会自动
        // 跟随重定向，走到这里说明策略已经拒绝或重定向链结束；统一按状态码处理。
        if status.is_redirection() {
            return ProviderError::Http {
                status: status.as_u16(),
            };
        }
        let message = response
            .json::<RawErrorBody>()
            .await
            .ok()
            .and_then(|body| body.message)
            .filter(|message| !message.trim().is_empty());
        match message {
            Some(message) if is_retryable_status(status) => {
                tracing::debug!(
                    status = status.as_u16(),
                    message_len = message.chars().count(),
                    "服务端错误"
                );
                ProviderError::Http {
                    status: status.as_u16(),
                }
            }
            Some(message) => ProviderError::server_message(message),
            None => ProviderError::Http {
                status: status.as_u16(),
            },
        }
    }

    fn mark_expired(&self) {
        let mut state = self.write_state();
        let user_name = state.info.auth.user_name().unwrap_or_default().to_owned();
        state.info.auth = AuthState::Expired { user_name };
    }

    /// 发一次认证请求（不含错误分类，交给调用方决定要不要换字段名重试）。
    async fn post_auth(
        &self,
        url: &Url,
        body: &BTreeMap<&str, &str>,
    ) -> Result<Response, ProviderError> {
        let url = url.clone();
        let body = body.clone();
        let name = self.flavor.auth_header_name();
        let header = self.auth_header(None)?;
        self.send(
            move || {
                self.http
                    .post(url.clone())
                    .header(name, header.clone())
                    .json(&body)
            },
            false,
        )
        .await
    }

    /// 记下条目对应的播放会话标识（见 `play_sessions` 字段的注释）。
    fn remember_play_session(&self, item: &ItemId, session: &str) {
        let mut sessions = self
            .play_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // 防止长时间运行时无界增长：这是"最近用到的会话"，不是审计日志。
        if sessions.len() > 256 {
            sessions.clear();
        }
        sessions.insert(item.as_str().to_owned(), session.to_owned());
    }

    fn play_session_for(&self, item: &str) -> Option<String> {
        self.play_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(item)
            .cloned()
    }

    /// 上报要带的会话标识。
    ///
    /// **只认进度里携带的那一个**：它是**起播时**按会话快照的（见
    /// `Player::play_session_id`），同一部片重播时新会话的 `PlaybackInfo` 不会把它改成
    /// 新会话的标识（旧会话的 `stop` 带新标识，服务端关掉的就是新会话，旧会话一直留着）。
    ///
    /// 没携带时**不猜**"这个条目最近一次"的标识：那是上一次 `PlaybackInfo` 留下的，
    /// 服务端认不认没有任何已验证的依据。player 保证不会把 `play_session_id = None`
    /// 交到上报路径（起播拿不到标识时按退避补取，退出时再补取一次，仍然拿不到就
    /// `ExitOutcome::NotReported`、一条都不发），旧版本落盘的待发项在 sink 侧
    /// （`Progress::stamp`）就已经补过标识了。走到这里只剩"既没带标识、条目上也查不到
    /// 会话"：打一条 warn 并按**不可发**返回错误——不发这条上报，也不当成已送达
    /// （sink 把它归为被拒：不重试、不算送达）。
    fn report_play_session(&self, progress: &PlaybackProgress) -> Result<String, ProviderError> {
        progress.play_session_id.clone().ok_or_else(|| {
            tracing::warn!(
                item = progress.item_id.as_str(),
                session_seq = progress.session_seq,
                "播放进度没有服务端会话标识：这条上报不发"
            );
            ProviderError::Unsupported("播放进度缺少服务端会话标识")
        })
    }

    fn url(&self, segments: &[&str], query: &[(&str, &str)]) -> Result<Url, ProviderError> {
        build_url(&self.base, segments, query)
    }

    async fn get_bytes(&self, url: Url) -> Result<Vec<u8>, ProviderError> {
        // 普通端点没有令牌就不要再发请求了：直接报未认证。
        let header = self.auth_header(Some(&self.token()?))?;
        let name = self.flavor.auth_header_name();
        let response = self
            .send(
                || self.http.get(url.clone()).header(name, header.clone()),
                true,
            )
            .await?;
        response
            .bytes()
            .await
            .map(|bytes| bytes.to_vec())
            .map_err(network_error)
    }

    /// `token` 为 `None` 时只带客户端信息头，用于不需要认证的公开端点。
    async fn get_bytes_with(
        &self,
        url: Url,
        token: Option<&SecretString>,
    ) -> Result<Vec<u8>, ProviderError> {
        let header = self.auth_header(token)?;
        let name = self.flavor.auth_header_name();
        let response = self
            .send(
                || self.http.get(url.clone()).header(name, header.clone()),
                true,
            )
            .await?;
        response
            .bytes()
            .await
            .map(|bytes| bytes.to_vec())
            .map_err(network_error)
    }

    async fn get_json<T: DeserializeOwned>(&self, url: Url) -> Result<T, ProviderError> {
        let bytes = self.get_bytes(url).await?;
        decode_json(&bytes)
    }

    /// 匿名（或仅带已有令牌）的 GET + 解码，用于 `/System/Info/Public` 这类公开端点：
    /// 未登录时也必须能拿到服务器名与版本，否则新用户根本看不到要登录的是哪台服务器。
    async fn get_json_public<T: DeserializeOwned>(&self, url: Url) -> Result<T, ProviderError> {
        let token = self.read_state().token.clone();
        let bytes = self.get_bytes_with(url, token.as_ref()).await?;
        decode_json(&bytes)
    }

    async fn post_json<B>(&self, url: Url, body: &B) -> Result<(), ProviderError>
    where
        B: Serialize + Sync,
    {
        let header = self.auth_header(Some(&self.token()?))?;
        let name = self.flavor.auth_header_name();
        self.send(
            || {
                self.http
                    .post(url.clone())
                    .header(name, header.clone())
                    .json(body)
            },
            false,
        )
        .await?;
        Ok(())
    }

    /// 一次 `PlaybackInfo` 请求：资源 + **这一次**响应自带的会话标识。
    ///
    /// [`sources`](MediaProvider::sources) 与
    /// [`sources_with_session`](MediaProvider::sources_with_session) 共用这一条路径，
    /// 区别只在返回什么：前者丢掉标识（并把它记进条目映射），后者把标识交给 player
    /// 快照进本会话。两者必须取自**同一个**响应，不能拼成两次调用。
    async fn playback_info(&self, id: &ItemId) -> Result<PlaybackSources, ProviderError> {
        let user_id = self.user_id().await?;
        let url = self.url(
            &["Items", id.as_str(), "PlaybackInfo"],
            &[("UserId", user_id.as_str())],
        )?;
        let header = self.auth_header(Some(&self.token()?))?;
        let name = self.flavor.auth_header_name();
        // 真实服务端行为：容器条目（`Folder`、剧集、季）调 `PlaybackInfo` 直接回
        // `400`（部分版本回 `404`），而不是 `200` + 空数组。“没有媒体源”是个正常
        // 结果，当成错误会让界面把一个空库/剧集母页渲染成错误页。
        // 其它 4xx（尤其 401 / 403）仍然报错。
        let response = self
            .send_accepting(
                || self.http.get(url.clone()).header(name, header.clone()),
                true,
                &[StatusCode::BAD_REQUEST, StatusCode::NOT_FOUND],
            )
            .await?;
        if !response.status().is_success() {
            tracing::debug!(
                status = response.status().as_u16(),
                "该条目没有 PlaybackInfo（容器条目）"
            );
            return Ok(PlaybackSources::default());
        }

        let bytes = response.bytes().await.map_err(network_error)?;
        let raw: RawPlaybackInfo = decode_json(&bytes)?;
        // 空串等同于没给：上报一个空 `PlaySessionId` 与服务端预期的“无会话”不是一回事。
        let play_session_id = raw
            .play_session_id
            .as_deref()
            .filter(|session| !session.is_empty())
            .map(str::to_owned);
        if let Some(session) = play_session_id.as_deref() {
            self.remember_play_session(id, session);
        }
        if !raw.media_sources.is_empty() {
            return Ok(PlaybackSources {
                sources: map_sources(&raw.media_sources, id, &self.base),
                play_session_id,
            });
        }

        // 有些服务端（旧版 Emby、以及按文件直读的库）在 PlaybackInfo 里返回空列表，
        // 真正可播的资源挂在条目详情上。补一次详情请求，而不是直接告诉上层"不可播放"。
        let detail = self.item_detail(id).await?;
        Ok(PlaybackSources {
            sources: map_sources(&detail.media_sources, id, &self.base),
            play_session_id,
        })
    }

    /// 取条目详情原始结构（`MediaSources` 也在里面）。
    async fn item_detail(&self, id: &ItemId) -> Result<RawItem, ProviderError> {
        let user_id = self.user_id().await?;
        let url = self.url(&["Users", &user_id, "Items", id.as_str()], &[])?;
        self.get_json(url).await
    }

    /// 左边是参数名、右边是参数值，统一转成 `build_url` 需要的借用切片。
    fn pairs(params: &[(String, String)]) -> Vec<(&str, &str)> {
        params
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect()
    }
}

impl fmt::Debug for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 手写而不是 derive：`credentials` 不是 Debug，而令牌缓存干脆不出现。
        // 设备**名**是用户可控字符串（可能是真实姓名或主机名），只打印稳定 ID。
        f.debug_struct("Provider")
            .field("flavor", &self.flavor)
            .field("base_url", &self.display_base)
            .field("plaintext", &self.plaintext)
            .field("device_id", &self.device.id)
            .field("credential_key", &self.credential_key)
            .field("retry", &self.retry)
            .field("server_info", &self.read_state().info)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl MediaProvider for Provider {
    fn kind(&self) -> ServerKind {
        self.flavor.server_kind()
    }

    fn base_url(&self) -> &str {
        &self.display_base
    }

    fn server_info(&self) -> ServerInfo {
        self.read_state().info.clone()
    }

    async fn authenticate(
        &self,
        user: &str,
        password: &SecretString,
    ) -> Result<ServerInfo, ProviderError> {
        let url = self.url(&["Users", "AuthenticateByName"], &[])?;

        let mut body = BTreeMap::new();
        body.insert("Username", user);
        body.insert(self.flavor.password_field(), password.expose());

        // Emby 各版本的密码字段名不统一（4.10 只认 `Pw`，更早的只认 `Password`）。
        // 401 时换字段名重试一次；`send()` 已经把 401 转成 `Unauthorized` 错误，
        // 所以这里按错误类型判断，而不是看状态码。
        let response = match self.post_auth(&url, &body).await {
            Err(ProviderError::Unauthorized) => match self.flavor.legacy_password_field() {
                Some(legacy) => {
                    let mut legacy_body = BTreeMap::new();
                    legacy_body.insert("Username", user);
                    legacy_body.insert(legacy, password.expose());
                    tracing::debug!(field = legacy, "Emby 拒绝 Pw，改用旧字段名重试");
                    self.post_auth(&url, &legacy_body).await?
                }
                None => return Err(ProviderError::Unauthorized),
            },
            other => other?,
        };

        // 旧版 Emby 只在响应头里给令牌，两种来源都要收。
        let header_token = self
            .flavor
            .token_header_name()
            .and_then(|name| response.headers().get(name))
            .and_then(|value| value.to_str().ok())
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());

        let bytes = response.bytes().await.map_err(network_error)?;
        let parsed: RawAuthenticationResult = serde_json::from_slice(&bytes)
            .map_err(|error| ProviderError::Decode(error.to_string()))?;

        let token = parsed
            .access_token
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty())
            .or(header_token)
            .ok_or(ProviderError::InvalidResponse("认证响应里没有令牌"))?;
        let token = SecretString::new(token);

        self.credentials
            .set(&self.credential_key, &token)
            .map_err(credentials_error)?;

        let user_name = parsed
            .user
            .as_ref()
            .and_then(|user| user.name.clone())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| user.to_owned());
        let user_id = parsed
            .user
            .as_ref()
            .and_then(|user| user.id.clone())
            .filter(|id| !id.is_empty());
        // 服务端自称的 id 只做诊断用：它和本机分配的 ServerId 不是一回事。
        if let Some(server_id) = parsed.server_id.as_deref() {
            tracing::debug!(server_id, "认证成功");
        }

        let info = {
            // 拿到锁再写状态：避免一个正在跑的 `/Users/Me` 解析把旧用户标识写回来。
            let _resolving = self.user_id_resolve.lock().await;
            let mut state = self.write_state();
            state.token = Some(token);
            state.info.user_id = user_id;
            state.info.auth = AuthState::Authorized {
                user_name: user_name.clone(),
                credential_key: self.credential_key.clone(),
            };
            state.info.clone()
        };

        // 只记显示名，不记基址：后者是内网地址 / 主机名，日志会被贴进 issue。
        tracing::info!(server = %info.name, user = %user_name, "登录成功");

        // 顺带把只有公开接口才有的字段（服务器名、版本）填上。每个会话只在这里
        // 请求一次，其余端点不会重复打 `/System/Info/Public`。
        // 拿不到不影响登录：令牌已经进存储，会话已经可用。
        Ok(self.refresh_public_info(info).await)
    }

    async fn public_info_as_server_info(&self) -> Result<ServerInfo, ProviderError> {
        let public = self.public_info().await?;
        let mut info = self.read_state().info.clone();
        info.name = public.name;
        info.kind = public.kind;
        info.version = public.version;
        Ok(info)
    }

    async fn public_info(&self) -> Result<crate::types::PublicServerInfo, ProviderError> {
        let url = self.url(&["System", "Info", "Public"], &[])?;
        // 公开端点不带令牌也能读（`get_json_public` 走匿名请求）。
        let raw: RawPublicSystemInfo = self.get_json_public(url).await?;
        Ok(crate::types::PublicServerInfo {
            id: raw.id.clone(),
            name: raw
                .server_name
                .clone()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| "未命名服务器".to_owned()),
            version: raw.version.clone(),
            kind: kind_from_public(
                raw.product_name.as_deref(),
                raw.local_addresses.is_some(),
                self.flavor.server_kind(),
            ),
        })
    }

    async fn libraries(&self) -> Result<Vec<Library>, ProviderError> {
        let user_id = self.user_id().await?;
        let url = self.url(&["Users", &user_id, "Views"], &[])?;
        let response: RawItemsResponse = self.get_json(url).await?;
        Ok(response.items.iter().filter_map(map_library).collect())
    }

    async fn items(&self, query: ItemQuery) -> Result<Page<MediaItem>, ProviderError> {
        let user_id = self.user_id().await?;

        let mut params: Vec<(String, String)> = Vec::new();
        if let Some(parent) = &query.parent {
            params.push(("ParentId".to_owned(), parent.as_str().to_owned()));
        }
        // 总是带 `IncludeItemTypes`：不带的话服务端会把 `Folder`/`CollectionFolder` 之类
        // 也算进 `Limit` 与 `TotalRecordCount`，而映射层会把它们丢掉——用户看到的是
        // "`--limit 3` 只返回 1 条"（实测：真实 Emby 库 9111 条时就是这样）。
        // 调用方没指定类型时按"能渲染的类型"过滤，语义就是"给我能显示的东西"。
        let types: Vec<&str> = if query.kinds.is_empty() {
            DEFAULT_BROWSE_KINDS
                .iter()
                .copied()
                .map(kind_to_api)
                .collect()
        } else {
            query.kinds.iter().copied().map(kind_to_api).collect()
        };
        params.push(("IncludeItemTypes".to_owned(), types.join(",")));
        if let Some(term) = query.search.as_deref().map(str::trim) {
            if !term.is_empty() {
                params.push(("SearchTerm".to_owned(), term.to_owned()));
            }
        }
        if let Some(sort) = query.sort {
            params.push(("SortBy".to_owned(), sort.as_api().to_owned()));
            params.push(("SortOrder".to_owned(), "Ascending".to_owned()));
        }
        params.push(("Recursive".to_owned(), "true".to_owned()));
        // 实测（Jellyfin 12.4）：`Fields=MediaSources` 在**列表**接口上有效，会把
        // `Size` / `Container` / `MediaStreams` 一并带回。
        // 千万不要加 `RunTimeTicks`：它不在 `ItemFields` 枚举里，服务端静默忽略；
        // 列表里的 `MediaSources[].RunTimeTicks` 实测也是 `null`，时长只有详情与
        // `PlaybackInfo` 才有（所以列表里的 `MediaSource::runtime` 通常为 `None`）。
        //
        // `ProductionYear` 必须显式要：实测 Emby 4.x 的**列表**接口不请求它时
        // 整页条目的 `ProductionYear` 都是 `null`（详情接口才会无条件带上），
        // 结果本地缓存几千条里只有点开过详情的几条有年份 →「发行年份从新到旧」
        // 排序退化成标题序。加上它之后同一接口立刻返回年份（已用真实服务器验证）。
        //
        // `Overview` / `ProviderIds` 同理，**列表接口必须显式请求**：两者都是
        // `ItemFields` 枚举的合法成员（Jellyfin OpenAPI `components.schemas.ItemFields`），
        // 但服务端不会默认带上。真机证据（Emby 4.x，7324 部电影 + 2500 部剧集，
        // 走完整的整库刷新而不是只看一页）：
        // - 不加 `Overview`：全库简介非空 **0 条**（电影 / 剧集都是 0），只有点开过
        //   详情的几条有简介；加上之后 7318/7324 部电影、2500/2500 部剧集有简介
        //   （剩下 6 部是服务端本身就没写简介）；
        // - 不加 `ProviderIds`：`provider_ids` 一条都没有；加上之后 7320/7324 部电影
        //   有 TMDB id、2500/2500 部剧集有 TMDB id（列表是这个字段的唯一大面积来源，
        //   详情接口只负责补单条）。
        //
        // 注意别把 `RunTimeTicks` 加进来：它**不**在 `ItemFields` 枚举里，服务端静默
        // 忽略（这也是为什么列表里的时长一直是 `None`）。加字段前先确认它在枚举里。
        //
        // `DateCreated` 是「最近添加」的排序键的唯一来源：列表接口不请求时
        // `DateCreated` 是 `null`（实测，与 `ProductionYear` 同理），整库缓存里
        // 就一条入库时间都没有，那一行只能退化成标题序。
        params.push((
            "Fields".to_owned(),
            "MediaSources,ChildCount,ProductionYear,Overview,ProviderIds,DateCreated".to_owned(),
        ));
        if let Some(start) = query.start {
            params.push(("StartIndex".to_owned(), start.to_string()));
        }
        if let Some(limit) = query.limit {
            params.push(("Limit".to_owned(), limit.to_string()));
        }

        let url = self.url(&["Users", &user_id, "Items"], &Self::pairs(&params))?;
        let response: RawItemsResponse = self.get_json(url).await?;

        let mut items = map_items(&response.items, &self.base, None);
        // 列表响应不带 `ParentId`（Jellyfin 12 与 Emby 4.10 都实测如此），不回填的话
        // 缓存无法按媒体库检索。但 `items()` 是递归查询，深层的季/集父项各不相同，
        // 统一写同一个父是错的。所以只给**库的直接子项类型**（电影/剧集）回填：
        // 季与集的父由服务端给出，缺失时就保持 `None`。
        if let Some(parent) = &query.parent {
            for item in &mut items {
                if item.parent_id.is_none()
                    && matches!(item.kind, MediaKind::Movie | MediaKind::Series)
                {
                    item.parent_id = Some(parent.clone());
                }
            }
        }
        let total = response
            .total_record_count
            .unwrap_or_else(|| u32::try_from(items.len()).unwrap_or(u32::MAX));
        Ok(Page {
            items,
            total,
            start: query.start.unwrap_or(0),
            limit: query.limit.unwrap_or(0),
        })
    }

    async fn resume_items(&self) -> Result<Vec<MediaItem>, ProviderError> {
        let user_id = self.user_id().await?;
        // 类型与首页「继续观看」这一行的**实际内容**一致：那一行按"有续播点"过滤，
        // 而缓存里能同时满足 `runtime_ms > 0` 的只有电影与集（剧集 / 季是容器，
        // 没有时长也没有续播点，永远进不了那一行）。多要类型只会多拿回一批映射层
        // 会丢掉的条目。
        let types = [MediaKind::Movie, MediaKind::Episode]
            .into_iter()
            .map(kind_to_api)
            .collect::<Vec<_>>()
            .join(",");
        let mut items: Vec<MediaItem> = Vec::new();
        let mut start: u32 = 0;
        loop {
            // `Recursive=true` 不能省：真机（Emby 4.15）实测不带它 / 不带
            // `IncludeItemTypes` 时 `/Items/Resume` 返回**空列表**，即使服务端明明有
            // 35 条续播（带上之后立刻返回，且顺序与逐条详情的 `LastPlayedDate` 完全
            // 一致）。
            //
            // `SortBy=DatePlayed&SortOrder=Descending` 是 Resume 的默认顺序，显式写
            // 出来防止不同版本默认值漂移；实测与不写时逐条一致。
            //
            // 只要顺序，所以把响应体压到最小：`EnableUserData=false`（不要
            // `UserData`，续播点这里用不到）、`EnableImages=false`（不要
            // `ImageTags` / 图片地址）、`Fields=` 置空（不请求
            // `MediaSources` / `Overview` 这类大字段）。这三个参数是 Emby / Jellyfin
            // 列表端点共有的查询参数（`Fields` 为空串时等价于"不要额外字段"）。
            let params = vec![
                ("Recursive".to_owned(), "true".to_owned()),
                ("IncludeItemTypes".to_owned(), types.clone()),
                ("SortBy".to_owned(), "DatePlayed".to_owned()),
                ("SortOrder".to_owned(), "Descending".to_owned()),
                ("StartIndex".to_owned(), start.to_string()),
                ("Limit".to_owned(), RESUME_PAGE.to_string()),
                ("Fields".to_owned(), String::new()),
                ("EnableUserData".to_owned(), "false".to_owned()),
                ("EnableImages".to_owned(), "false".to_owned()),
            ];
            let url = self.url(
                &["Users", &user_id, "Items", "Resume"],
                &Self::pairs(&params),
            )?;
            let response: RawItemsResponse = self.get_json(url).await?;
            // 用**原始**条目数推进游标：`map_items` 会丢掉不认识的类型，按映射后的
            // 数量翻页会漏条目。
            let returned = u32::try_from(response.items.len()).unwrap_or(u32::MAX);
            let total = response
                .total_record_count
                .unwrap_or_else(|| start.saturating_add(returned));
            items.extend(map_items(&response.items, &self.base, None));
            start = start.saturating_add(returned);
            if returned == 0 || start >= total {
                break;
            }
            if start >= RESUME_TOTAL_LIMIT {
                // 上限只是防止异常服务端把翻页拖成死循环 / 把内存吃满；首页那一行
                // 远比这短，正常服务器不会走到这里。
                tracing::warn!(
                    total,
                    taken = items.len(),
                    limit = RESUME_TOTAL_LIMIT,
                    "服务端「继续观看」超过上限，只取前一部分"
                );
                break;
            }
        }
        Ok(items)
    }

    async fn item(&self, id: &ItemId) -> Result<MediaItem, ProviderError> {
        let raw = self.item_detail(id).await?;
        map_item(&raw, &self.base)
    }

    async fn children(&self, id: &ItemId) -> Result<Vec<MediaItem>, ProviderError> {
        Ok(self.children_report(id).await?.items)
    }

    async fn children_report(&self, id: &ItemId) -> Result<ChildrenReport, ProviderError> {
        let user_id = self.user_id().await?;
        let url = self.url(
            &["Users", &user_id, "Items"],
            &[
                ("ParentId", id.as_str()),
                ("Recursive", "false"),
                ("SortBy", "ParentIndexNumber,IndexNumber"),
                ("SortOrder", "Ascending"),
                // 季 / 集的年份同样要显式要（理由见 `items()` 里 `Fields` 的注释）。
                //
                // `Overview` 是选集面板的集简介：不请求时 `children()` 回来的集
                // `Overview` 恒为 `null`（实测 Emby），面板上只能显示集标题。
                // `ProviderIds` 与 `items()` 同理：列表类端点不请求就不给
                // （理由与枚举依据见 `items()` 里 `Fields` 的注释）。
                // `DateCreated` 同列表：入库时间要显式要（季 / 集的「最近添加」用它）。
                (
                    "Fields",
                    "ChildCount,ProductionYear,Overview,ProviderIds,DateCreated",
                ),
            ],
        )?;
        let response: RawItemsResponse = self.get_json(url).await?;
        // 字段可用性探针：`children(季)` 到底给不给时长 / 百分比 / 位置类型，
        // 决定了选集面板能不能画进度、能不能过滤缺失集。只报计数，不报 URL。
        log_child_fields(id, &response.items);
        // 缺失集（`LocationType == "Virtual"`）不显示也不写缓存：它只能播出一张
        // 错误卡（服务端没抓到文件）。按 `raw` 过滤后再映射，避免把整页弄空。
        //
        // 丢了多少条要报给调用方：整季都变 `Virtual`（NAS 掉线）时，调用方不能把这
        // 次结果当成“完整列表”去删本地缓存，否则那些集全从缓存里消失。
        let total = response.items.len();
        let raws: Vec<RawItem> = response
            .items
            .into_iter()
            .filter(|raw| !raw.is_virtual())
            .collect();
        let dropped_virtual = total.saturating_sub(raws.len());
        if dropped_virtual > 0 {
            tracing::debug!(
                parent = id.as_str(),
                dropped = dropped_virtual,
                total,
                "丢弃缺失集（LocationType=Virtual）"
            );
        }
        // `ParentId=id&Recursive=false`：这些都是 `id` 的直接子项，父项就是 `id`。
        Ok(ChildrenReport {
            items: map_items(&raws, &self.base, Some(id)),
            dropped_virtual,
        })
    }

    /// 整部剧的下一集（`GET /Shows/NextUp`）：按整部剧算，不是按某一季。
    ///
    /// 参数只留两家都认的四个（外加 `Limit=1`）：`EnableResumable` /
    /// `EnableRewatching` / `NextUpDateCutoff` 是 Jellyfin 独有的，Emby 不认；
    /// Jellyfin 的默认值 `EnableResumable=true` / `EnableRewatching=false` 正好是
    /// 我们要的（有续播点的那一集优先），所以**两边都不传**，行为保持一致。
    ///
    /// `UserId` 两家都传：Emby 缺它是错误（Jellyfin 能从令牌推出，但显式传更稳）。
    /// 空列表 = 服务端认为没有下一集（整部看完）。
    async fn next_up(&self, series: &ItemId) -> Result<Option<MediaItem>, ProviderError> {
        let user_id = self.user_id().await?;
        let url = self.url(
            &["Shows", "NextUp"],
            &[
                ("SeriesId", series.as_str()),
                ("UserId", &user_id),
                ("Fields", "Overview"),
                ("EnableUserData", "true"),
                ("Limit", "1"),
            ],
        )?;
        let response: RawItemsResponse = self.get_json(url).await?;
        let Some(raw) = response.items.first() else {
            return Ok(None);
        };
        let mut item = map_item(raw, &self.base)?;
        // NextUp 的集可能只给 `SeasonId` 不给 `ParentId`：归属校验（集的季是不是
        // 这部剧）与「按季 id 查季号」都要 `parent_id` 指向季。
        if item.parent_id.is_none() {
            item.parent_id = raw
                .season_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .map(ItemId::new);
        }
        tracing::debug!(
            series = series.as_str(),
            episode = item.id.as_str(),
            season = item.parent_index_number,
            index = item.index_number,
            resumable = !item.user_data.resume_position.is_zero(),
            "服务端给出的下一集"
        );
        Ok(Some(item))
    }

    async fn sources(&self, id: &ItemId) -> Result<Vec<MediaSource>, ProviderError> {
        Ok(self.playback_info(id).await?.sources)
    }

    async fn sources_with_session(&self, id: &ItemId) -> Result<PlaybackSources, ProviderError> {
        // 原子版本：标识与资源出自同一次 `PlaybackInfo`。
        self.playback_info(id).await
    }

    /// 上报前快照用：这个条目**最近一次** `PlaybackInfo` 给出的会话标识。
    fn latest_play_session_id(&self, item: &ItemId) -> Option<String> {
        self.play_session_for(item.as_str())
    }

    async fn stream_target(
        &self,
        item: &ItemId,
        source: &SourceId,
    ) -> Result<StreamTarget, ProviderError> {
        // 播放器只收一条裸地址，令牌只能走查询串——这是整个 crate 里唯一这么做的地方。
        let token = self.token()?;
        let url = self.url(
            &["Videos", item.as_str(), "stream"],
            &[
                ("Static", "true"),
                ("MediaSourceId", source.as_str()),
                ("api_key", token.expose()),
            ],
        )?;
        Ok(StreamTarget::new(
            url.into(),
            item.clone(),
            source.clone(),
            self.plaintext,
        ))
    }

    /// 取服务端外挂字幕：同源校验 + 认证头 + 有界读取，不经 libmpv。
    ///
    /// 这里的地址来自 `PlaybackInfo` 的 `DeliveryUrl`，属于**不可信输入**。
    /// 三条硬约束都在真正发请求之前判定：
    ///
    /// 1. 只允许 `http` / `https`，且不带 `user:pass@`；
    /// 2. 必须与 `Provider::base` 同源（scheme + host + 有效端口）；
    /// 3. 不跟随重定向（客户端层面关掉，3xx 直接拒绝）。
    ///
    /// 令牌只放认证头；错误一律用静态文案，不回显地址。
    async fn external_subtitle(
        &self,
        _item: &ItemId,
        stream: &MediaStream,
    ) -> Result<SubtitleDownload, ProviderError> {
        if stream.kind != StreamKind::Subtitle || !stream.is_external {
            return Err(ProviderError::Unsupported("不是服务端外挂字幕轨"));
        }
        let raw = stream
            .url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .ok_or(ProviderError::Unsupported("外挂字幕缺少地址"))?;
        let url =
            Url::parse(raw).map_err(|_| ProviderError::Unsupported("外挂字幕地址无法解析"))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(ProviderError::Unsupported(
                "外挂字幕地址必须是 http 或 https",
            ));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(ProviderError::Unsupported("外挂字幕地址不能带用户信息"));
        }
        if !same_origin(&url, &self.base) {
            return Err(ProviderError::Unsupported("外挂字幕地址与当前服务器不同源"));
        }

        let token = self.token()?;
        let header = self.auth_header(Some(&token))?;
        let name = self.flavor.auth_header_name();
        let response = match self
            .send(
                || {
                    self.subtitle_http
                        .get(url.clone())
                        .header(name, header.clone())
                        .header(ACCEPT, "text/plain, text/vtt, */*")
                },
                true,
            )
            .await
        {
            Ok(response) => response,
            // 不跟随重定向：3xx 一律拒绝，绝不让认证头跟着 Location 走。
            Err(ProviderError::Http { status }) if (300..400).contains(&status) => {
                return Err(ProviderError::Unsupported("外挂字幕地址发生重定向，已拒绝"));
            }
            // 服务端可读错误可能回显地址 / 令牌（`server_message` 只抹查询串）。
            // 字幕请求一律换成静态原因，宁可少一点诊断信息。
            Err(ProviderError::Server { .. }) => {
                return Err(ProviderError::Unsupported("服务端拒绝了外挂字幕请求"));
            }
            Err(error) => return Err(error),
        };

        if response
            .content_length()
            .is_some_and(|length| length > MAX_EXTERNAL_SUBTITLE_BYTES as u64)
        {
            return Err(ProviderError::Unsupported("外挂字幕超过大小上限"));
        }
        let mut bytes = Vec::new();
        let mut response = response;
        while let Some(chunk) = response.chunk().await.map_err(network_error)? {
            if bytes.len().saturating_add(chunk.len()) > MAX_EXTERNAL_SUBTITLE_BYTES {
                return Err(ProviderError::Unsupported("外挂字幕超过大小上限"));
            }
            bytes.extend_from_slice(&chunk);
        }
        if bytes.is_empty() {
            return Err(ProviderError::Unsupported("外挂字幕内容为空"));
        }
        Ok(SubtitleDownload {
            bytes,
            extension: subtitle_extension(stream, &url),
        })
    }

    async fn report_started(&self, progress: &PlaybackProgress) -> Result<(), ProviderError> {
        let play_session_id = self.report_play_session(progress)?;
        let position_ticks = duration_to_ticks(progress.position);
        let body = ProgressReport {
            play_session_id,
            item_id: progress.item_id.as_str().to_owned(),
            media_source_id: progress.source_id.as_str().to_owned(),
            position_ticks,
            is_paused: false,
            is_muted: false,
            can_seek: true,
            play_method: play_method_to_api(progress.method),
        };
        let url = self.url(&["Sessions", "Playing"], &[])?;
        self.post_json(url, &body).await
    }

    async fn report_stopped(&self, progress: &PlaybackProgress) -> Result<(), ProviderError> {
        let play_session_id = self.report_play_session(progress)?;
        let body = ProgressReport {
            play_session_id,
            item_id: progress.item_id.as_str().to_owned(),
            media_source_id: progress.source_id.as_str().to_owned(),
            position_ticks: duration_to_ticks(progress.position),
            is_paused: true,
            is_muted: false,
            can_seek: false,
            play_method: play_method_to_api(progress.method),
        };
        let url = self.url(&["Sessions", "Playing", "Stopped"], &[])?;
        self.post_json(url, &body).await
    }

    async fn report_progress(&self, progress: &PlaybackProgress) -> Result<(), ProviderError> {
        let play_session_id = self.report_play_session(progress)?;
        let body = ProgressReport {
            play_session_id,
            item_id: progress.item_id.as_str().to_owned(),
            media_source_id: progress.source_id.as_str().to_owned(),
            position_ticks: duration_to_ticks(progress.position),
            is_paused: progress.paused,
            is_muted: false,
            can_seek: true,
            play_method: play_method_to_api(progress.method),
        };
        let url = self.url(&["Sessions", "Playing", "Progress"], &[])?;
        // 这里**不再**兼职发 Stopped：结束会话由 `report_stopped` 独占，
        // 否则"看完"和"退出"两条路径会各发一次，语义也混（旧实现只在 played 时发，
        // 结果正常退出永远不落盘，续播点恒为 0）。
        self.post_json(url, &body).await
    }

    async fn image(&self, request: ImageRequest) -> Result<Vec<u8>, ProviderError> {
        let mut params: Vec<(String, String)> = vec![("quality".to_owned(), "90".to_owned())];
        if let Some(width) = request.width {
            params.push(("maxWidth".to_owned(), width.to_string()));
        }
        if let Some(tag) = request.tag.as_deref().filter(|tag| !tag.is_empty()) {
            params.push(("tag".to_owned(), tag.to_owned()));
        }
        let url = self.url(
            &[
                "Items",
                request.item.as_str(),
                "Images",
                request.kind.as_api(),
            ],
            &Self::pairs(&params),
        )?;
        self.get_bytes(url).await
    }

    async fn logout(&self) -> Result<(), ProviderError> {
        self.credentials
            .delete(&self.credential_key)
            .map_err(credentials_error)?;
        // 与惰性解析争同一把锁：否则一个在飞的 `/Users/Me` 会在登出后
        // 把用户标识写回状态（令牌没了，标识却还在）。
        let _resolving = self.user_id_resolve.lock().await;
        let mut state = self.write_state();
        state.token = None;
        state.info.user_id = None;
        state.info.auth = AuthState::Unauthorized;
        Ok(())
    }
}

/// 上报进度 / 停止会话的请求体。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
struct ProgressReport {
    /// 上报必须带它（[`Provider::report_play_session`] 保证非空）：服务端会丢弃不带
    /// 标识的上报，发一个空串更糟（有些版本会 400）。
    play_session_id: String,
    item_id: String,
    media_source_id: String,
    position_ticks: i64,
    is_paused: bool,
    is_muted: bool,
    can_seek: bool,
    play_method: &'static str,
}

/// 「继续观看」每页向服务端要多少条（与服务端默认页大小一致）。
const RESUME_PAGE: u32 = 200;

/// 一次刷新最多取多少条「继续观看」。
///
/// 首页那一行**不截断**地显示 Refresh 拿到的全部条目，所以这里取一个远大于真实
/// 续播规模（真机 35 条）的上限，只用来挡住异常服务端（`TotalRecordCount` 谎报成
/// 几十万）把翻页拖成死循环。超过时打 warn 并只取前面部分。
const RESUME_TOTAL_LIMIT: u32 = 2000;

/// 调用方没指定类型时的默认过滤：这几种是界面真正能渲染的。
///
/// 不包含 `Folder`/`CollectionFolder`/`BoxSet`——它们会被映射层丢弃，带进来只会
/// 让 `Limit` 与 `TotalRecordCount` 虚高。
const DEFAULT_BROWSE_KINDS: [MediaKind; 4] = [
    MediaKind::Movie,
    MediaKind::Series,
    MediaKind::Season,
    MediaKind::Episode,
];

/// 构造 HTTP 客户端。
///
/// 这里**没有**也不会有 `danger_accept_invalid_certs`：证书校验交给 rustls 与平台根证书。
/// 连接阶段单独设超时：没有它的话，一个不回 SYN-ACK 的地址会一直卡到整体超时
/// （默认 30 秒），而“连不上”本来应该很快就有结果。
fn build_http_client(timeout: Duration) -> Result<reqwest::Client, ProviderError> {
    reqwest::Client::builder()
        .user_agent(format!("{CLIENT_NAME}/{CLIENT_VERSION}"))
        .connect_timeout(connect_timeout_for(timeout))
        .timeout(timeout)
        .build()
        .map_err(|error| ProviderError::Network(format!("无法初始化 HTTP 客户端：{error}")))
}

/// 外挂字幕专用客户端：同样的 UA / 超时，但**关闭重定向跟随**。
///
/// reqwest 的默认策略是最多跟 10 次；字幕请求带服务器令牌，跟到别的源就是泄漏。
fn build_subtitle_http_client(timeout: Duration) -> Result<reqwest::Client, ProviderError> {
    reqwest::Client::builder()
        .user_agent(format!("{CLIENT_NAME}/{CLIENT_VERSION}"))
        .connect_timeout(connect_timeout_for(timeout))
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| ProviderError::Network(format!("无法初始化字幕 HTTP 客户端：{error}")))
}

/// 两个地址是否同源：scheme + host + 有效端口。
///
/// 端口比较用 `port_or_known_default`，否则 `https://host` 与 `https://host:443`
/// 会被误判成不同源（服务端可能在 `DeliveryUrl` 里写默认端口）。
fn same_origin(candidate: &Url, base: &Url) -> bool {
    candidate.scheme() == base.scheme()
        && candidate.host_str() == base.host_str()
        && candidate.port_or_known_default() == base.port_or_known_default()
}

/// 从字幕元信息 / 地址推出一个安全的文件扩展名。
///
/// 不用服务端给的原始字符串做文件名：只输出固定表里的值，或经过
/// `[a-z0-9]` 白名单筛选的最长 5 字符后缀，避免路径分隔符、引号、控制字符。
fn subtitle_extension(stream: &MediaStream, url: &Url) -> String {
    let format = stream
        .subtitle
        .as_ref()
        .and_then(|details| details.format.as_deref())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let mapped = match format.as_str() {
        "srt" | "subrip" => Some("srt"),
        "ass" | "ssa" => Some("ass"),
        "vtt" | "webvtt" => Some("vtt"),
        "pgs" | "pgssub" => Some("sup"),
        "dvdsub" | "vobsub" => Some("sub"),
        "ttml" | "dfxp" | "mov_text" => Some("ttml"),
        _ => None,
    };
    if let Some(extension) = mapped {
        return extension.to_owned();
    }
    url.path()
        .rsplit_once('.')
        .map(|(_, extension)| extension.trim().to_ascii_lowercase())
        .filter(|extension| {
            !extension.is_empty()
                && extension.len() <= 5
                && extension.chars().all(|c| c.is_ascii_alphanumeric())
        })
        .unwrap_or_else(|| "srt".to_owned())
}

/// 连接超时：默认 [`CONNECT_TIMEOUT`]，但不超过整体超时。
///
/// 整体超时本身已经小于 [`MIN_CONNECT_TIMEOUT`] 时（只会出现在测试里）跟着整体超时走，
/// 否则连接超时反而会晚于整体超时，写这个值就没有意义了。
fn connect_timeout_for(timeout: Duration) -> Duration {
    if timeout < MIN_CONNECT_TIMEOUT {
        timeout
    } else {
        CONNECT_TIMEOUT.min(timeout)
    }
}

/// 证书错误链的搜索深度上限。真实链长 3 层（reqwest → hyper-util → io ×2），
/// 上限只是防止异常包裹把查找变成无界递归。
const MAX_TLS_CHAIN_DEPTH: usize = 8;

/// 网络错误的统一翻译。
///
/// `reqwest::Error` 的 `Display` 里带着完整请求地址（含查询串），
/// 所以先用 `without_url` 把它摘掉再取文本；分类信息单独给一份固定文案。
///
/// 证书失败单独成 [`ProviderError::Tls`]：它虽然也是“连不上”，但可行动作相反
/// （重试、换网络都没用，只能把服务器证书导入系统信任）。判定走类型而不是文本，
/// 见 [`tls_certificate_problem`]。
fn network_error(source: reqwest::Error) -> ProviderError {
    let timed_out = source.is_timeout();
    let connect = source.is_connect();
    let decode = source.is_decode();
    let certificate = if timed_out {
        None
    } else {
        tls_certificate_problem(&source, 0)
    };
    tracing::debug!(error = %source.without_url(), "HTTP 请求失败");
    if let Some(reason) = certificate {
        return ProviderError::Tls(reason);
    }
    let message = if timed_out {
        "请求超时"
    } else if connect {
        "无法连接服务器"
    } else if decode {
        "响应体解码失败"
    } else {
        "请求失败"
    };
    ProviderError::Network(message.to_owned())
}

/// 沿错误链找 TLS 证书校验失败，返回给用户看的固定原因。
///
/// 错误链的实际形状（reqwest 0.13 + hyper-rustls 0.27 + rustls 0.23）：
///
/// ```text
/// reqwest::Error(Kind::Request)
///   └─ hyper_util::client::legacy::Error(Connect)
///        └─ io::Error{Other, 内层继续包一层}
///             └─ io::Error{InvalidData, rustls::Error::InvalidCertificate(..)}
/// ```
///
/// 关键点：`io::Error` 的 `source()` 返回的是**被包裹错误的** source（`io::error.rs`
/// 里 `Custom(c) => c.error.source()`），而 `rustls::Error` 自己没有 source，
/// 所以 `rustls::Error` 不会作为链上的一环出现，只能靠 [`std::io::Error::get_ref`]
/// 取出来。两边的包裹都由上游完成，不能假设层数，所以两种走法都试、并设深度上限。
fn tls_certificate_problem(
    error: &(dyn std::error::Error + 'static),
    depth: usize,
) -> Option<&'static str> {
    if depth > MAX_TLS_CHAIN_DEPTH {
        return None;
    }
    if let Some(tls) = error.downcast_ref::<rustls::Error>() {
        let rustls::Error::InvalidCertificate(reason) = tls else {
            return None;
        };
        let reason = match reason {
            rustls::CertificateError::Expired | rustls::CertificateError::ExpiredContext { .. } => {
                "证书已过期"
            }
            rustls::CertificateError::NotValidForName
            | rustls::CertificateError::NotValidForNameContext { .. } => "证书与服务器地址不匹配",
            _ => "证书不受信任（自签名或证书链不完整）",
        };
        return Some(reason);
    }
    if let Some(io) = error.downcast_ref::<std::io::Error>() {
        if let Some(inner) = io.get_ref() {
            if let Some(reason) = tls_certificate_problem(inner, depth + 1) {
                return Some(reason);
            }
        }
    }
    error
        .source()
        .and_then(|next| tls_certificate_problem(next, depth + 1))
}

/// JSON 解码错误的统一翻译。
fn decode_json<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, ProviderError> {
    serde_json::from_slice(bytes).map_err(|error| ProviderError::Decode(error.to_string()))
}

fn credentials_error(error: SecretError) -> ProviderError {
    ProviderError::Credentials {
        message: error.to_string(),
    }
}

/// 认证头里的值只允许可见 ASCII（含空格），且不能含引号或反斜杠。
///
/// 引号会提前闭合 `Key="Value"`，反斜杠是各实现用来转义引号的符号，
/// 两者都能让服务端把后面的内容读成另一个字段。控制字符与换行更直接：
/// 它们会切开请求头。非 ASCII 字符虽然在引号里，但 HTTP 头只允许 ASCII，
/// 放进去只会得到 `HeaderValue` 编码失败的错误，不如早点指出是哪个字段。
///
/// 返回的错误只带字段名（静态字符串），不会回显字段值——设备名、令牌都可能是敏感内容。
fn checked_header_value<'a>(value: &'a str, field: &'static str) -> Result<&'a str, ProviderError> {
    let legal = value
        .chars()
        .all(|ch| ch == ' ' || (ch.is_ascii_graphic() && !matches!(ch, '"' | '\\')));
    if legal {
        Ok(value)
    } else {
        Err(ProviderError::Unsupported(field))
    }
}

/// 子项响应里“选集面板要用”的几个字段的可用性计数。
///
/// 目的只是取证：`children(季)` 到底带不带 `RunTimeTicks` / `PlayedPercentage` /
/// `LocationType`，决定了进度条与缺失集过滤能不能成立。只打计数与字段名，
/// **不打 URL / 令牌**（日志会进真机取证）。
fn log_child_fields(parent: &ItemId, raws: &[RawItem]) {
    if !tracing::enabled!(tracing::Level::DEBUG) {
        return;
    }
    let total = raws.len();
    let runtime = raws
        .iter()
        .filter(|raw| raw.run_time_ticks.is_some())
        .count();
    let percentage = raws
        .iter()
        .filter(|raw| {
            raw.user_data
                .as_ref()
                .is_some_and(|user| user.played_percentage.is_some())
        })
        .count();
    let overview = raws.iter().filter(|raw| raw.overview.is_some()).count();
    let location_type = raws
        .iter()
        .filter(|raw| raw.location_type.is_some())
        .count();
    let virtual_items = raws.iter().filter(|raw| raw.is_virtual()).count();
    tracing::debug!(
        parent = parent.as_str(),
        total,
        runtime,
        percentage,
        overview,
        location_type,
        virtual_items,
        "子项字段可用性"
    );
}

const CLIENT_FIELD: &str = "客户端名包含不允许的字符（只允许 ASCII 可见字符，不能含引号或反斜杠）";
const DEVICE_NAME_FIELD: &str =
    "设备名包含不允许的字符（只允许 ASCII 可见字符，不能含引号或反斜杠）";
const DEVICE_ID_FIELD: &str =
    "设备 ID 包含不允许的字符（只允许 ASCII 可见字符，不能含引号或反斜杠）";
const TOKEN_FIELD: &str = "认证令牌包含不允许的字符（只允许 ASCII 可见字符，不能含引号或反斜杠）";
const USER_ID_SEGMENT_FIELD: &str = "服务端返回的用户标识不能用于请求路径";

/// 响应状态是否值得在**本层**重试（仅对幂等 GET 生效）。
///
/// 429 与服务端暂时不可用同义：服务端明确说了“现在别来”，等一会儿再来是对的；
/// 其余 4xx 是“你的请求有问题”，重试只会重复错误。
fn is_retryable_status(status: StatusCode) -> bool {
    status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS
}

/// 读 `Retry-After`，解析不了就当没有。
fn retry_after_delay(headers: &HeaderMap) -> Option<Duration> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?;
    let delay = parse_retry_after(raw, std::time::SystemTime::now());
    if delay.is_none() {
        tracing::debug!("Retry-After 无法解析，退回指数退避");
    }
    delay
}

#[cfg(test)]
mod tests {
    use super::*;
    use nova_secrets::MemoryStore;

    fn config() -> ProviderConfig {
        ProviderConfig::new(ServerId::new("srv-1"), "http://127.0.0.1:8096")
    }

    fn provider() -> Provider {
        Provider::new(Flavor::Jellyfin, config(), Arc::new(MemoryStore::new()))
            .expect("合法地址应当能构造")
    }

    #[test]
    fn rejects_unsupported_base_urls() {
        for bad in ["file:///etc/passwd", "javascript:alert(1)", "https://", ""] {
            let mut config = config();
            config.base_url = bad.to_owned();
            let error = Provider::new(Flavor::Jellyfin, config, Arc::new(MemoryStore::new()))
                .expect_err(&format!("{bad:?} 应当构造失败"));
            assert!(
                matches!(error, ProviderError::Unsupported(_)),
                "{bad:?} → {error:?}"
            );
        }
    }

    #[test]
    fn credential_key_follows_flavor_and_server_id() {
        let jellyfin = provider();
        assert_eq!(jellyfin.credential_key(), "jellyfin/srv-1/token");
        let emby =
            Provider::new(Flavor::Emby, config(), Arc::new(MemoryStore::new())).expect("应当构造");
        assert_eq!(emby.credential_key(), "emby/srv-1/token");
    }

    #[test]
    fn base_url_is_normalized_and_plaintext_is_flagged() {
        let provider = provider();
        assert_eq!(provider.base_url(), "http://127.0.0.1:8096");
        assert!(provider.is_plaintext());
        let info = provider.server_info();
        assert!(info.is_plaintext());
        assert_eq!(info.kind, ServerKind::Jellyfin);
        assert_eq!(info.name, "127.0.0.1", "没有显示名时用主机名");
        assert_eq!(info.auth, AuthState::Unauthorized);

        let secure = Provider::new(
            Flavor::Jellyfin,
            ProviderConfig::new(ServerId::new("s"), "https://media.example.com/emby/"),
            Arc::new(MemoryStore::new()),
        )
        .expect("应当构造");
        assert!(!secure.is_plaintext());
        assert_eq!(secure.base_url(), "https://media.example.com/emby");
    }

    #[test]
    fn existing_token_in_store_marks_state_authorized() {
        let store = Arc::new(MemoryStore::new());
        store
            .set("jellyfin/srv-1/token", &SecretString::new("stored-token"))
            .expect("内存存储不会失败");
        let provider = Provider::new(
            Flavor::Jellyfin,
            config(),
            Arc::clone(&store) as Arc<dyn CredentialStore>,
        )
        .expect("应当构造");
        let info = provider.server_info();
        assert!(info.auth.is_authorized());
        assert_eq!(
            info.auth,
            AuthState::Authorized {
                user_name: String::new(),
                credential_key: "jellyfin/srv-1/token".to_owned(),
            }
        );
    }

    #[test]
    fn debug_never_prints_the_token() {
        let store = Arc::new(MemoryStore::new());
        store
            .set(
                "jellyfin/srv-1/token",
                &SecretString::new("SUPER-SECRET-TOKEN-VALUE"),
            )
            .expect("内存存储不会失败");
        let provider = Provider::new(
            Flavor::Jellyfin,
            config(),
            Arc::clone(&store) as Arc<dyn CredentialStore>,
        )
        .expect("应当构造");
        let debug = format!("{provider:?}");
        assert!(
            !debug.contains("SUPER-SECRET-TOKEN-VALUE"),
            "Debug 泄漏令牌：{debug}"
        );
        assert!(debug.contains("jellyfin/srv-1/token"));
        assert!(debug.contains("flavor: Jellyfin"));
    }

    #[test]
    fn auth_header_matches_the_media_browser_format() {
        let provider = provider();
        let header = provider
            .auth_header(Some(&SecretString::new("tok123")))
            .expect("应当能构造头部");
        let text = header.to_str().expect("应当是可读文本");
        assert_eq!(
            text,
            format!(
                "MediaBrowser Client=\"Nova\", Device=\"Nova\", DeviceId=\"nova-srv-1\", Version=\"{CLIENT_VERSION}\", Token=\"tok123\""
            )
        );

        let anonymous = provider.auth_header(None).expect("应当能构造头部");
        let text = anonymous.to_str().expect("应当是可读文本");
        assert!(!text.contains("Token="), "登录请求不该带 Token：{text}");
    }

    #[test]
    fn auth_header_rejects_header_breaking_values() {
        // 严格要求而不是静默清洗：设备名被“洗干净”了而没人知道，反而是更坏的结果。
        for (name, id) in [
            ("客厅\"的 Mac", "dev-1"),
            ("客厅的 Mac\\mini", "dev-1"),
            ("带换行的名字\r\nX-Evil: 1", "dev-1"),
            ("客㕔的 Mac", "dev-1"),
            ("正常名字", "dev\"1"),
            ("正常名字", "dev\n1"),
        ] {
            let mut config = config();
            config.device = DeviceInfo::new(name, id);
            let provider = Provider::new(Flavor::Jellyfin, config, Arc::new(MemoryStore::new()))
                .expect("构造不该失败，校验发生在拼头部时");
            let error = provider
                .auth_header(None)
                .expect_err(&format!("设备名/ID {name:?}/{id:?} 必须被拒绝"));
            assert!(
                matches!(error, ProviderError::Unsupported(_)),
                "{name:?}/{id:?} → {error:?}"
            );
            let text = error.to_string();
            assert!(
                text.contains("设备名") || text.contains("设备 ID"),
                "错误文案应当指明字段：{text}"
            );
        }

        // 合法的名字（含空格、逗号）原样进头部，不被改写。
        let mut config = config();
        config.device = DeviceInfo::new("Living Room, Mac mini", "dev-1");
        let provider = Provider::new(Flavor::Jellyfin, config, Arc::new(MemoryStore::new()))
            .expect("应当构造");
        let header = provider.auth_header(None).expect("应当能构造头部");
        let text = header.to_str().expect("应当是可读文本");
        assert!(
            text.contains("Device=\"Living Room, Mac mini\""),
            "引号内的逗号是合法字面量：{text}"
        );
        assert_eq!(text.matches('"').count(), 8, "不能多造引号：{text}");
    }

    #[test]
    fn auth_header_rejects_header_breaking_tokens() {
        let provider = provider();
        let error = provider
            .auth_header(Some(&SecretString::new("tok\"en")))
            .expect_err("令牌里的引号必须被拒绝");
        assert!(matches!(error, ProviderError::Unsupported(_)));
        let text = error.to_string();
        assert!(text.contains("令牌"), "错误文案应当指明字段：{text}");
        assert!(!text.contains("tok"), "错误文案不能回显令牌：{text}");
    }

    #[tokio::test]
    async fn user_id_rejects_traversal_segments_and_control_chars() {
        let provider = provider();
        for bad in ["..", ".", "a\rb", "a\0b"] {
            provider.write_state().info.user_id = Some(bad.to_owned());
            let error = provider
                .user_id()
                .await
                .expect_err(&format!("用户标识 {bad:?} 必须被拒绝"));
            assert!(
                matches!(error, ProviderError::InvalidResponse(_)),
                "{bad:?} → {error:?}"
            );
        }
        provider.write_state().info.user_id = Some("normal-id".to_owned());
        assert_eq!(
            provider.user_id().await.expect("合法标识应当能用"),
            "normal-id"
        );
    }

    #[test]
    fn debug_prints_the_device_id_but_not_its_name() {
        let mut config = config();
        // 设备名是用户可控字符串，可能带主机名、真实姓名之类的内容。
        config.device = DeviceInfo::new("SECRET-DEVICE-NAME-alice-mbp", "nova-dev-1");
        let provider = Provider::new(Flavor::Jellyfin, config, Arc::new(MemoryStore::new()))
            .expect("应当构造");
        let debug = format!("{provider:?}");
        assert!(
            !debug.contains("SECRET-DEVICE-NAME"),
            "Debug 不该打印设备名：{debug}"
        );
        assert!(debug.contains("nova-dev-1"), "应当保留设备 ID：{debug}");
    }

    #[tokio::test]
    async fn missing_token_is_reported_separately_from_a_server_401() {
        // 本机没有任何令牌：请求根本不会发出去。
        let provider = provider();
        let error = provider
            .item(&ItemId::new("missing-token-item"))
            .await
            .expect_err("没有令牌必须报错");
        assert!(
            matches!(error, ProviderError::NoToken),
            "没有令牌不能用 `Unauthorized`（那会被上层当成服务端 401）：{error:?}"
        );
    }

    #[tokio::test]
    async fn unauthenticated_calls_fail_fast() {
        let provider = provider();
        // 没有令牌时惰性解析也不该发请求：直接就是“本机没有令牌”。
        let error = provider
            .user_id()
            .await
            .expect_err("没有 user_id 必须报没有令牌");
        assert!(matches!(error, ProviderError::NoToken));
        let error = provider.token().expect_err("没有令牌必须报没有令牌");
        assert!(matches!(error, ProviderError::NoToken));
    }

    #[test]
    fn connect_timeout_is_bounded_by_the_request_timeout() {
        // 默认：5 秒，远小于 30 秒的整体超时。
        assert_eq!(
            connect_timeout_for(DEFAULT_REQUEST_TIMEOUT),
            CONNECT_TIMEOUT
        );
        assert_eq!(CONNECT_TIMEOUT, Duration::from_secs(5));
        // 整体超时更短时不能超过它（否则连接超时永远轮不到生效）。
        assert_eq!(
            connect_timeout_for(Duration::from_secs(2)),
            Duration::from_secs(2)
        );
        // 至少 1 秒；整体超时本身小于 1 秒（只会出现在测试里）时跟着它走。
        assert_eq!(
            connect_timeout_for(Duration::from_secs(1)),
            MIN_CONNECT_TIMEOUT
        );
        assert_eq!(
            connect_timeout_for(Duration::from_millis(200)),
            Duration::from_millis(200)
        );
        for timeout in [
            Duration::from_millis(1),
            Duration::from_millis(200),
            Duration::from_secs(1),
            Duration::from_secs(3),
            Duration::from_secs(30),
            Duration::from_secs(600),
        ] {
            let connect = connect_timeout_for(timeout);
            assert!(
                connect <= timeout,
                "连接超时 {connect:?} 不能超过整体超时 {timeout:?}"
            );
            assert!(
                connect >= MIN_CONNECT_TIMEOUT || connect == timeout,
                "连接超时 {connect:?} 既没有下限也没有跟着整体超时"
            );
        }
    }

    #[test]
    fn build_http_client_accepts_both_timeout_extremes() {
        // 构造本身不该因为超时值而失败（参数校验都在 connect_timeout_for 里）。
        assert!(build_http_client(DEFAULT_REQUEST_TIMEOUT).is_ok());
        assert!(build_http_client(Duration::from_millis(50)).is_ok());
    }

    #[test]
    fn pairs_flattens_owned_params() {
        let params = vec![
            ("A".to_owned(), "1".to_owned()),
            ("B".to_owned(), "2".to_owned()),
        ];
        assert_eq!(Provider::pairs(&params), vec![("A", "1"), ("B", "2")]);
    }

    /// 证书失败的识别只看类型：构造与真实错误链同形的两层 `io::Error` 包裹。
    ///
    /// 真实链（`reqwest::Error::source()` 逐层取）是
    /// `hyper-util Error → io::Error{Other} → io::Error{InvalidData} → rustls::Error`，
    /// 而 `io::Error::source()` 会跳过被包裹的错误本身（返回内层错误的 source），
    /// 所以 `rustls::Error` 只能从 `get_ref()` 拿到——这两层包裹都要能穿过。
    fn wrap_like_upstream(tls: rustls::Error) -> std::io::Error {
        // 内层：tokio-rustls 给握手错误包的一层；外层：hyper-rustls 再包一层。
        let inner = std::io::Error::new(std::io::ErrorKind::InvalidData, tls);
        std::io::Error::other(inner)
    }

    #[test]
    fn self_signed_certificate_is_recognized_by_type() {
        use rustls::CertificateError;

        let unknown_issuer = wrap_like_upstream(rustls::Error::InvalidCertificate(
            CertificateError::UnknownIssuer,
        ));
        assert_eq!(
            tls_certificate_problem(&unknown_issuer, 0),
            Some("证书不受信任（自签名或证书链不完整）"),
            "自签名证书必须归成 证书不受信任"
        );

        let hostname = wrap_like_upstream(rustls::Error::InvalidCertificate(
            CertificateError::NotValidForName,
        ));
        assert_eq!(
            tls_certificate_problem(&hostname, 0),
            Some("证书与服务器地址不匹配")
        );

        let expired =
            wrap_like_upstream(rustls::Error::InvalidCertificate(CertificateError::Expired));
        assert_eq!(tls_certificate_problem(&expired, 0), Some("证书已过期"));
    }

    #[test]
    fn other_failures_are_not_reported_as_certificate_problems() {
        // 端口没开：`io::Error` 里没有 rustls，不能被误判成证书错。
        let refused = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
        assert_eq!(tls_certificate_problem(&refused, 0), None);
        assert_eq!(
            tls_certificate_problem(&std::io::Error::other(refused), 0),
            None
        );

        // 走 TLS 但错的不是证书（协议/解密）：也不是“证书校验失败”。
        let protocol = wrap_like_upstream(rustls::Error::DecryptError);
        assert_eq!(tls_certificate_problem(&protocol, 0), None);
    }
}
