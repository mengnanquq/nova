// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 错误类型与来源标识。
//!
//! 错误里**不放请求地址**：TMDB 的 key、Wikimedia 的查询串都在地址里，而错误会进日志、
//! 进界面提示。这里只保留来源、HTTP 状态码与解码原因，够定位问题，也不会把密钥带出去。
//!
//! 分类刻意只有五类网络错误 + [`ScrapeError::NoMatch`]：调用方（缓存层 / 界面）只需要
//! 知道"该退避"、"该提示 key 无效"、"该显示没有匹配"三种反应，再细分没有消费者。

use std::time::Duration;

/// 请求发往的来源。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    /// TVmaze（剧集与单集，免 key）。
    Tvmaze,
    /// Wikidata（按外部 id 找实体，免 key）。
    Wikidata,
    /// Wikipedia（简介与自由图片，免 key）。
    Wikipedia,
    /// TMDB（可选，需要调用方传入 key）。
    Tmdb,
}

impl Source {
    /// 日志 / 错误文案里用的名字。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tvmaze => "TVmaze",
            Self::Wikidata => "Wikidata",
            Self::Wikipedia => "Wikipedia",
            Self::Tmdb => "TMDB",
        }
    }
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 刮削失败的原因。
///
/// 只有 [`ScrapeError::NoMatch`] 表示"这条本来就不该刮"（没有可用外部 id），其余都表示
/// 请求出了问题。调用方据此决定是否退避、是否提示用户、以及是否保留上一次的结果。
#[derive(Clone, Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ScrapeError {
    /// 传输层失败：连不上、超时、响应被截断、5xx 重试仍失败。
    #[error("{origin} 请求失败：{message}")]
    Network {
        /// 请求发往的来源。
        origin: Source,
        /// 不含地址的失败描述。
        message: String,
    },

    /// 被来源限流（HTTP 429，或等价的服务端拒绝）。
    #[error("{origin} 限流，稍后重试")]
    RateLimited {
        /// 请求发往的来源。
        origin: Source,
        /// 服务端 `Retry-After` 给出的等待时长（没给时为 `None`）。
        retry_after: Option<Duration>,
    },

    /// 来源上没有这个外部 id 对应的条目（HTTP 404 或空结果）。
    #[error("{origin} 上没有匹配的条目")]
    NotFound {
        /// 请求发往的来源。
        origin: Source,
    },

    /// API key 无效或缺失（TMDB 的 `status_code 7` / HTTP 401）。
    #[error("{origin} 拒绝了 API key")]
    KeyInvalid {
        /// 请求发往的来源。
        origin: Source,
    },

    /// 响应不是预期的 JSON 形状（字段缺失、类型不符、地址拼不出来）。
    #[error("{origin} 的响应无法解析：{message}")]
    Decode {
        /// 请求发往的来源。
        origin: Source,
        /// 不含响应体的解析失败描述。
        message: String,
    },

    /// 没有可用于匹配的外部 id——这条不刮，且**一个请求都不发**。
    #[error("没有可用于匹配的外部 id")]
    NoMatch,
}

impl ScrapeError {
    /// 便于调用方在失败时判断来源（`NoMatch` 返回 `None`）。
    pub fn origin(&self) -> Option<Source> {
        match self {
            Self::Network { origin, .. }
            | Self::RateLimited { origin, .. }
            | Self::NotFound { origin }
            | Self::KeyInvalid { origin }
            | Self::Decode { origin, .. } => Some(*origin),
            Self::NoMatch => None,
        }
    }

    pub(crate) fn network(origin: Source, message: impl Into<String>) -> Self {
        Self::Network {
            origin,
            message: message.into(),
        }
    }

    pub(crate) fn decode(origin: Source, message: impl Into<String>) -> Self {
        Self::Decode {
            origin,
            message: message.into(),
        }
    }
}
