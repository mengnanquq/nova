// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 播放错误分类与用户可读文案。
//!
//! 目标：界面上永远不出现 `reqwest` / `mpv` 的原始错误。用户要看到"服务器不可达，检查网络或
//! 服务器状态"这种能立刻行动的话；原始细节只留在日志里，而且**不能带 URL 与令牌**
//! （播放直链的查询串里就有 `api_key`）。

use std::fmt;

/// 播放失败的分类。
///
/// 分类决定三件事：界面文案（[`hint`](PlaybackError::hint)）、是否值得重试
/// （[`is_retryable`](PlaybackError::is_retryable)）、以及是否要换一条资源而不是重试。
#[derive(Clone, PartialEq, Eq)]
pub enum PlaybackError {
    /// 容器或编码引擎解不了（需要服务端转码，或换一个版本）。
    Unsupported,
    /// 网络不可达 / 连接被重置 / 读取超时。
    Network,
    /// 认证失败或令牌过期。
    Auth,
    /// 服务端返回 404：文件被移动或删除。
    NotFound,
    /// 解码器中途失败（文件损坏、码流异常）。
    Decode,
    /// 连续 15 秒没有任何进度或新帧，判定卡死。
    Stalled,
    /// 引擎内部错误。原始文本只用于日志，**不要**直接展示给用户。
    Engine(String),
}

impl PlaybackError {
    /// 构造引擎内部错误。
    pub fn engine(message: impl Into<String>) -> Self {
        Self::Engine(message.into())
    }

    /// 给用户看的可行动文案（中文，不含 URL / 令牌 / 引擎原始输出）。
    pub fn hint(&self) -> &'static str {
        match self {
            Self::Unsupported => {
                "这个文件的容器或编码当前引擎解不了，换一个版本，或让服务器转码后再试"
            }
            Self::Network => "服务器不可达，检查网络或服务器状态",
            Self::Auth => "登录状态已失效，请重新登录服务器",
            Self::NotFound => "服务器上找不到这个文件，可能已被移动或删除",
            Self::Decode => "文件损坏或编码不兼容，解码失败了",
            Self::Stalled => "连续 15 秒没有收到画面，网络或服务器可能卡住了，点重试可继续",
            Self::Engine(_) => "播放引擎内部出错，重试通常能恢复；若反复出现请查看日志",
        }
    }

    /// 直接重试是否有意义。
    ///
    /// `Unsupported` / `NotFound` / `Auth` 重试多少次都一样失败；`Decode` 是确定性的数据问题。
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Network | Self::Stalled | Self::Engine(_))
    }

    /// 是否需要用户先处理账号或地址（界面应引导到设置页而不是重试）。
    pub fn needs_user_action(&self) -> bool {
        matches!(self, Self::Auth | Self::NotFound)
    }

    /// 引擎原始文本（已脱敏）。仅用于日志，**不要**塞进界面文案。
    pub fn raw_message(&self) -> Option<String> {
        match self {
            Self::Engine(message) => Some(redact_secrets(message)),
            _ => None,
        }
    }
}

impl fmt::Display for PlaybackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.hint())
    }
}

impl fmt::Debug for PlaybackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Engine(message) => f
                .debug_tuple("Engine")
                .field(&redact_secrets(message))
                .finish(),
            Self::Unsupported => f.write_str("Unsupported"),
            Self::Network => f.write_str("Network"),
            Self::Auth => f.write_str("Auth"),
            Self::NotFound => f.write_str("NotFound"),
            Self::Decode => f.write_str("Decode"),
            Self::Stalled => f.write_str("Stalled"),
        }
    }
}

impl std::error::Error for PlaybackError {}

/// 把自由文本里的地址与令牌替换成 `<已脱敏>`。
///
/// 规则刻意保守：宁可多抹掉一些诊断信息，也不要漏出播放直链里的一次性令牌。三件事：
///
/// 1. 任何含 `api_key`、`apikey`、`token`、`password`、`secret`、`authorization`
///    的“词”整体替换（`?api_key=x`、`X-Emby-Token=…` 都在这一类）；
/// 2. 整词是个地址就替换，**带不带 scheme 都算**：不带 `://` 的
///    `192.168.1.9:8096/videos/1/stream` 在 mpv / ffmpeg 日志里很常见（有意回避
///    `://` 那种写法也一样不能漏）；
/// 3. 键和值被空格分开时（`X-Emby-Token: abc`、`Authorization: Bearer abc`）
///    值一起换掉：只换键名等于什么都没做。
pub fn redact_secrets(text: &str) -> String {
    let mut words: Vec<String> = Vec::new();
    // 上一个词是“键”（`token:` / `api_key=` / `X-Emby-Token:`），值在下一个词里。
    let mut redact_next = false;
    for word in text.split_whitespace() {
        if redact_next {
            words.push(REDACTED.to_owned());
            // `Authorization: Bearer <令牌>`：令牌在再下一个词。
            redact_next = is_auth_scheme(word);
            continue;
        }
        if redact_word_is_sensitive(word) {
            // 键自己带上了分隔符（`token=` / `X-Emby-Token:`）时值在下一个词里。
            redact_next = ends_with_key_separator(word);
            words.push(REDACTED.to_owned());
            continue;
        }
        words.push(word.to_owned());
    }
    words.join(" ")
}

/// 脱敏后的占位文字（测试也用它断言）。
const REDACTED: &str = "<已脱敏>";

/// 这个“词”是否含秘密（键名、令牌、或整个地址）。
fn redact_word_is_sensitive(word: &str) -> bool {
    let lower = word.to_ascii_lowercase();
    lower.contains("://")
        || lower.contains("api_key")
        || lower.contains("apikey")
        || lower.contains("token")
        || lower.contains("password")
        || lower.contains("secret")
        || lower.contains("authorization")
        || looks_like_address(&lower)
}

/// 这个“词”看起来像地址（`host:port` + 路径 / 查询串，**不需要** `://`）。
///
/// 只认“主机名 + 冒号 + 端口 + `/` 或 `?`”这种形状：端口后面直接接路径 / 查询串，
/// 或者没有路径但主机名带点 / 是 `localhost`。时间戳（`12:34:56`）与
/// `key: value` 这种普通冒号都匹配不上。
fn looks_like_address(word: &str) -> bool {
    let Some((host, rest)) = word.split_once(':') else {
        return false;
    };
    if host.is_empty()
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '[' | ']'))
    {
        return false;
    }
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return false;
    }
    let tail = &rest[digits.len()..];
    let with_path = tail.starts_with('/') || tail.starts_with('?') || tail.starts_with('#');
    let bare_host_port = tail.is_empty()
        && (host.contains('.') || host.eq_ignore_ascii_case("localhost") || host == "[::1]");
    with_path || bare_host_port
}

/// 键名后面直接跟了分隔符：值在下一个词里。
fn ends_with_key_separator(word: &str) -> bool {
    let trimmed = word.trim_end_matches(['"', '\'', ',', ';']);
    trimmed.ends_with(':') || trimmed.ends_with('=')
}

/// `Authorization` 头的认证方案：令牌跟在它后面（`Bearer <令牌>`）。
fn is_auth_scheme(word: &str) -> bool {
    matches!(
        word.trim_matches([':', ',', ';', '"', '\''])
            .to_ascii_lowercase()
            .as_str(),
        "bearer" | "basic" | "digest" | "negotiate"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hints_are_actionable_chinese_and_hide_secrets() {
        let errors = [
            PlaybackError::Unsupported,
            PlaybackError::Network,
            PlaybackError::Auth,
            PlaybackError::NotFound,
            PlaybackError::Decode,
            PlaybackError::Stalled,
            PlaybackError::engine(
                "mpv: failed to open http://192.168.1.9:8096/video?api_key=SECRET",
            ),
        ];
        for error in errors {
            let hint = error.hint();
            assert!(!hint.is_empty());
            assert!(
                hint.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
                "文案应为中文：{hint}"
            );
            for forbidden in ["http", "://", "api_key", "SECRET", "192.168"] {
                assert!(
                    !hint.contains(forbidden),
                    "提示里不许出现 {forbidden}：{hint}"
                );
            }
        }
    }

    #[test]
    fn engine_message_is_redacted_everywhere_but_raw_access() {
        let error =
            PlaybackError::engine("open https://host/x?api_key=abc123 timeout after token=zzz");
        let debug = format!("{error:?}");
        let display = format!("{error}");
        for text in [&debug, &display] {
            assert!(!text.contains("abc123"), "{text}");
            assert!(!text.contains("host"), "{text}");
            assert!(!text.contains("token="), "{text}");
        }
        let raw = error.raw_message().unwrap_or_default();
        assert!(!raw.contains("abc123"));
        assert!(raw.contains("timeout"), "非敏感的上下文应保留：{raw}");
        assert_eq!(PlaybackError::Network.raw_message(), None);
    }

    /// 脱敏要盖住**不带 scheme** 的地址片段：mpv / ffmpeg 的日志里常见
    /// `192.168.1.9:8096/videos/1/stream?api_key=…` 这种写法，没有 `://` 就整词
    /// 不换的话令牌会原样落到日志里。同理，`X-Emby-Token: <值>` 这种“键值被空格
    /// 分开”的写法只换掉键名、值仍然会漏出去。
    #[test]
    fn redact_covers_schemeless_addresses_and_key_value_pairs() {
        let cases = [
            ("open 192.168.1.9:8096/videos/1/stream?api_key=zq81", "zq81"),
            ("GET /videos/1/stream?api_key=qq7x HTTP/1.1", "qq7x"),
            ("GET /videos/1/stream?ApiKey=vv42 HTTP/1.1", "vv42"),
            ("media/x?api_key=mm93", "mm93"),
            ("X-Emby-Token: tt17", "tt17"),
            ("Authorization: Bearer bb28", "bb28"),
            ("header token=nn55", "nn55"),
            ("password=pp66", "pp66"),
        ];
        for (text, value) in cases {
            let redacted = redact_secrets(text);
            assert!(!redacted.contains(value), "{value} 泄漏了：{redacted}");
        }
        assert!(
            !redact_secrets("open 192.168.1.9:8096/videos/1/stream").contains("192.168"),
            "不带 scheme 的主机地址也要抹掉"
        );
        // 非敏感的上下文要留着：诊断全靠它们。
        let kept = redact_secrets("decoder failed after 30s: timeout, retrying");
        assert!(kept.contains("decoder"), "{kept}");
        assert!(kept.contains("30s"), "{kept}");
        assert!(kept.contains("timeout"), "{kept}");
        // 时间戳不能被当成 `host:port`。
        assert!(redact_secrets("12:34:56 done").contains("12:34:56"));
    }

    #[test]
    fn retry_classification() {
        assert!(PlaybackError::Network.is_retryable());
        assert!(PlaybackError::Stalled.is_retryable());
        assert!(PlaybackError::engine("x").is_retryable());
        assert!(!PlaybackError::Unsupported.is_retryable());
        assert!(!PlaybackError::Auth.is_retryable());
        assert!(!PlaybackError::NotFound.is_retryable());
        assert!(!PlaybackError::Decode.is_retryable());

        assert!(PlaybackError::Auth.needs_user_action());
        assert!(PlaybackError::NotFound.needs_user_action());
        assert!(!PlaybackError::Stalled.needs_user_action());
    }
}
