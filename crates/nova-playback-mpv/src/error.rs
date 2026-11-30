// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! mpv 错误码 / 日志 → [`PlaybackError`] 的分类（纯函数，可单测）。
//!
//! 界面永远不显示 mpv 的原始错误（`reqwest`/`mpv` 的文法对用户毫无意义），
//! 而且原始文本里可能有播放直链的令牌：所以这里只输出分类，细节留给 `tracing`。

use nova_playback::PlaybackError;

/// `MPV_ERROR_*` 里本引擎用作判据的几个常量（与 client.h 一致）。
mod codes {
    pub(super) const UNKNOWN_FORMAT: i32 = -17;
    pub(super) const UNSUPPORTED: i32 = -18;
    pub(super) const NOT_IMPLEMENTED: i32 = -19;
    pub(super) const LOADING_FAILED: i32 = -13;
    pub(super) const NOTHING_TO_PLAY: i32 = -16;
    pub(super) const VO_INIT_FAILED: i32 = -15;
}

/// 把 mpv 的 `MPV_END_FILE` 错误码分类。
///
/// `log_tail` 的行格式是 `[level] prefix: text`（见 `worker::log_tail_line` 的写入处）：
/// prefix 用来区分一行来自哪个 mpv 模块，**只有流 / 网络后端的状态码才算数**。
///
/// | 条件 | 结果 |
/// |---|---|
/// | `NOT_IMPLEMENTED` / `UNSUPPORTED` / `UNKNOWN_FORMAT` / `NOTHING_TO_PLAY` | `Unsupported` |
/// | `LOADING_FAILED` + 流后端日志里有 401/403 | `Auth` |
/// | `LOADING_FAILED` + 流后端日志里有 429 或 5xx | `Network`（`is_retryable`） |
/// | `LOADING_FAILED` + 流后端日志里有其他 4xx | `NotFound` |
/// | `LOADING_FAILED` + URL 是 http(s) | `Network` |
/// | 日志里有解码失败字样 | `Decode` |
/// | 其余（含 VO 初始化失败） | `Engine("…")`，**不含 URL** |
pub(crate) fn classify(code: i32, is_network_url: bool, log_tail: &[String]) -> PlaybackError {
    // 网络故障优先于 `Unsupported`：服务器接了连接却不回数据时，ffmpeg 的 http 层在
    // `--network-timeout` 到点后放弃，mpv 记的是 `unrecognized file format`
    // （`MPV_END_FILE_REASON_ERROR` + `MPV_ERROR_UNKNOWN_FORMAT`）——那不是“片源解不了”。
    // 实测（mpv 0.42 + `--curl-enabled=no`）：`--network-timeout=15` 下
    // `[ffmpeg] http: Will reconnect at 0 in 0 second(s), error=Connection timed out.`
    // 之后 15 秒整报 end-file，错误码 -17。
    if code == codes::UNKNOWN_FORMAT && is_network_url && mentions_network_failure(log_tail) {
        return PlaybackError::Network;
    }
    if code == codes::NOT_IMPLEMENTED
        || code == codes::UNSUPPORTED
        || code == codes::UNKNOWN_FORMAT
        || code == codes::NOTHING_TO_PLAY
    {
        return PlaybackError::Unsupported;
    }
    if code == codes::LOADING_FAILED {
        match http_status(log_tail) {
            // 429 是服务端限流 / 过载：过一会儿再试就好了，绝不提示重新登录。
            Some(429) => return PlaybackError::Network,
            Some(401 | 403) => return PlaybackError::Auth,
            // 5xx 是服务端自己出错（526 = Cloudflare 的 SSL 握手失败，Jellyfin
            // 挂在反代后面时很常见）：可重试的网络类，同样不是登录问题。
            Some(500..=599) => return PlaybackError::Network,
            Some(400..=499) => return PlaybackError::NotFound,
            _ => {}
        }
        if is_network_url {
            return PlaybackError::Network;
        }
    }
    if mentions_decode(log_tail) {
        return PlaybackError::Decode;
    }
    if code == codes::VO_INIT_FAILED {
        // VO 初始化失败是"我们这边的渲染链坏了"，不是片源问题；重试/换版本都没用。
        return PlaybackError::engine("mpv VO 初始化失败：渲染上下文不可用");
    }
    PlaybackError::engine(format!(
        "mpv 播放失败（code {code}: {}）",
        safe_reason(code)
    ))
}

/// 真正去拿流的那几个 mpv 模块 prefix（本机 mpv 0.42 实测，见下）。
///
/// 实测来源（`--msg-level=all=v`，对一个回 526 的直链）：
///
/// ```text
/// [error] curl: HTTP error 526
/// [error] stream: Failed to open http://…/videos/1/stream.
/// [v] stream_callback: Opening http://…/videos/1/stream
/// ```
///
/// 本地文件打开失败是 `[error] file: Cannot open file …`；HLS / 解复用 / 解码一侧
/// 是 `lavf` / `demux` / `cache` / `ffmpeg`（`ffmpeg/video` 这类子前缀按第一段算）。
///
/// **`ytdl_hook` 不在表里**：它的 `HTTP Error 403: Forbidden` 是 yt-dlp 子进程的输出，
/// 描述的是 yt-dlp 那一路请求，不是 mpv 真正拿流的那次请求，混进来会把 curl 的 526
/// 覆盖成 403 → `Auth`（「登录状态已失效」）。我们本来就不需要 yt-dlp（`ytdl=no`）。
const STREAM_PREFIXES: &[&str] = &[
    "curl",
    "stream",
    "stream_callback",
    "file",
    "lavf",
    "demux",
    "cache",
    "ffmpeg",
];

/// 日志尾部的 HTTP 状态码。
///
/// 只看流后端的行（[`STREAM_PREFIXES`]），且只认紧跟在 `HTTP error ` 后面的数字
/// （mpv 0.42 的 `curl` 就是这么打的：`HTTP error 526`）。不扫整行：同一行里的
/// 大小、端口、字节数之类同样是三位数字，扫全行会把它们当成状态码。
pub(crate) fn http_status(log_tail: &[String]) -> Option<u16> {
    for line in log_tail.iter().rev() {
        let Some((prefix, text)) = split_log_line(line) else {
            continue;
        };
        if !is_stream_prefix(prefix) {
            continue;
        }
        if let Some(status) = status_after_http_error(text) {
            return Some(status);
        }
    }
    None
}

/// 拆出 `log_tail` 的一行：`[level] prefix: text`。
///
/// 解析不出来（比如旧格式、或者手工塞进来的裸字符串）就当没有状态码：宁可少分类，
/// 也不能把无来源的数字当成 HTTP 状态。
fn split_log_line(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix('[')?;
    let (level, rest) = rest.split_once("] ")?;
    if level.is_empty() {
        return None;
    }
    rest.split_once(": ")
}

/// 这个 prefix 是否属于流 / 网络后端（`ffmpeg/video` 这类子前缀按第一段算）。
fn is_stream_prefix(prefix: &str) -> bool {
    let head = prefix.split('/').next().unwrap_or(prefix);
    STREAM_PREFIXES.contains(&head)
}

/// 只取紧跟在 `HTTP error ` 后面的三位状态码，且必须是 4xx / 5xx。
fn status_after_http_error(text: &str) -> Option<u16> {
    const MARKER: &str = "http error ";
    let lower = text.to_ascii_lowercase();
    let start = lower.find(MARKER)? + MARKER.len();
    let digits: String = text
        .get(start..)?
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    if digits.len() != 3 {
        return None;
    }
    let status = digits.parse::<u16>().ok()?;
    (400..600).contains(&status).then_some(status)
}

/// mpv 流后端日志里说明“网络超时 / 连接断了”的字样。
///
/// 实测样本（mpv 0.42、FFmpeg n9.0.2，本地 HTTP 服务挂起不回数据）：
///
/// ```text
/// [ffmpeg] http: Will reconnect at 0 in 0 second(s), error=Connection timed out.
/// [ffmpeg] http: Error reading HTTP response: Connection timed out
/// ```
const NETWORK_FAILURE_MARKERS: &[&str] = &[
    "connection timed out",
    "operation timed out",
    "connection reset",
    "connection refused",
    "error reading http response",
];

/// 日志尾部是否有流后端报的网络故障（只看 [`STREAM_PREFIXES`] 里的模块）。
fn mentions_network_failure(log_tail: &[String]) -> bool {
    log_tail.iter().any(|line| {
        let Some((prefix, text)) = split_log_line(line) else {
            return false;
        };
        if !is_stream_prefix(prefix) {
            return false;
        }
        let lower = text.to_ascii_lowercase();
        NETWORK_FAILURE_MARKERS
            .iter()
            .any(|marker| lower.contains(marker))
    })
}

fn mentions_decode(log_tail: &[String]) -> bool {
    log_tail.iter().any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.contains("error while decoding")
            || lower.contains("failed to decode")
            || lower.contains("could not decode")
            || lower.contains("decoder error")
            || lower.contains("invalid nal")
    })
}

fn safe_reason(code: i32) -> String {
    crate::ffi::error_string(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn unsupported_codes_map_to_unsupported() {
        for code in [-17, -18, -19, -16] {
            assert_eq!(classify(code, false, &[]), PlaybackError::Unsupported);
            assert_eq!(classify(code, true, &[]), PlaybackError::Unsupported);
        }
    }

    #[test]
    fn loading_failed_is_classified_by_log_and_scheme() {
        // 4xx 日志 → NotFound / Auth（流后端的 prefix + `HTTP error`）
        assert_eq!(
            classify(-13, true, &lines(&["[error] curl: HTTP error 404"])),
            PlaybackError::NotFound
        );
        assert_eq!(
            classify(-13, true, &lines(&["[error] curl: HTTP error 401"])),
            PlaybackError::Auth
        );
        assert_eq!(
            classify(-13, true, &lines(&["[error] curl: HTTP error 403"])),
            PlaybackError::Auth
        );
        // 没有状态码但是网络地址 → Network
        assert_eq!(
            classify(
                -13,
                true,
                &lines(&["[error] stream: Failed to open /videos/1/stream"])
            ),
            PlaybackError::Network
        );
        // 本地文件加载失败不是网络问题
        assert!(matches!(
            classify(-13, false, &lines(&["[error] file: Cannot open file"])),
            PlaybackError::Engine(_)
        ));
    }

    /// 真实 mpv 0.42 的日志尾部（526 直链，`--msg-level=all=v`）：curl 报 526，
    /// 随后内置的 ytdl_hook 会把 yt-dlp 子进程的 `HTTP Error 403: Forbidden`
    /// 原样打进日志。
    ///
    /// 修复前的实现扫**所有**含 http 的行、取最后一个 4xx/5xx：403 把 526 盖掉，
    /// 分类变成 `Auth`，界面上就是「登录状态已失效，请重新登录服务器」。
    #[test]
    fn ytdl_forbidden_does_not_mask_the_curl_status() {
        let log = lines(&[
            "[v] stream_callback: Opening http://192.168.1.9:8096/videos/1/stream?api_key=SECRET",
            "[error] curl: HTTP error 526",
            "[error] stream: Failed to open http://192.168.1.9:8096/videos/1/stream",
            "[v] cplayer: Running hook: ytdl_hook/on_load_fail",
            "[error] ytdl_hook: ERROR: [generic] stream: Unable to download webpage: HTTP Error 403: Forbidden (caused by <HTTPError 403: Forbidden>)",
            "[error] ytdl_hook: youtube-dl failed: unexpected error occurred",
        ]);
        assert_eq!(http_status(&log), Some(526), "只能认流后端的 526");
        assert_eq!(
            classify(-13, true, &log),
            PlaybackError::Network,
            "5xx 可重试，绝不提示重新登录"
        );
    }

    /// 5xx（含 Cloudflare 的 526）与 429 都是「服务器暂时不行」：`Network`，可重试。
    #[test]
    fn server_side_and_rate_limit_errors_are_retryable_network_errors() {
        for status in [500, 502, 503, 526, 599, 429] {
            let log = lines(&[&format!("[error] curl: HTTP error {status}")]);
            let error = classify(-13, true, &log);
            assert_eq!(error, PlaybackError::Network, "{status} 应为 Network");
            assert!(error.is_retryable(), "{status} 必须可重试");
        }
        // 其他 4xx 的分类保持现行不变。
        assert_eq!(
            classify(-13, true, &lines(&["[error] curl: HTTP error 400"])),
            PlaybackError::NotFound
        );
    }

    /// 只有 ytdl_hook 的行、没有任何流后端行时，不能被判成 `Auth`。
    #[test]
    fn ytdl_only_lines_never_become_auth() {
        let log = lines(&[
            "[error] ytdl_hook: ERROR: [generic] stream: HTTP Error 403: Forbidden",
            "[error] ytdl_hook: youtube-dl failed: unexpected error occurred",
        ]);
        assert_eq!(http_status(&log), None, "ytdl_hook 不是流后端");
        assert_eq!(classify(-13, true, &log), PlaybackError::Network);
        assert!(matches!(
            classify(-13, false, &log),
            PlaybackError::Engine(_)
        ));
    }

    /// 服务端接了连接却不回数据：mpv 记的是 `unrecognized file format`（-17），
    /// 但流后端日志里是超时——必须分类成可重试的 `Network`，不能是 `Unsupported`
    /// （"让服务器转码"对网络超时毫无意义，而且不会自动重连）。
    ///
    /// 这两行是实测原文（mpv 0.42 + FFmpeg n9.0.2，`--curl-enabled=no`、
    /// `--network-timeout=15`、本地服务发完响应头就挂住）。
    #[test]
    fn stalled_stream_timeout_is_a_network_error_not_unsupported() {
        let log = lines(&[
            "[v] ffmpeg: Opening http://127.0.0.1:18095/x.mp4",
            "[v] ffmpeg: Mime-type: 'video/mp4'",
            "[warn] ffmpeg: http: Will reconnect at 0 in 0 second(s), error=Connection timed out.",
            "[warn] ffmpeg: http: Error reading HTTP response: Connection timed out",
        ]);
        assert_eq!(classify(-17, true, &log), PlaybackError::Network);
        assert!(classify(-17, true, &log).is_retryable());
        // 同一条日志对本地文件没有意义（本地文件不会“网络超时”）。
        assert_eq!(classify(-17, false, &log), PlaybackError::Unsupported);
        // 没有任何网络痕迹时仍然是 Unsupported（真的是格式不认）。
        assert_eq!(
            classify(-17, true, &lines(&["[info] demux: probing took 12 ms"])),
            PlaybackError::Unsupported
        );
    }

    #[test]
    fn decode_failures_are_not_network_errors() {
        let log = lines(&["[ffmpeg] Error while decoding stream #0:0: Invalid data"]);
        assert_eq!(classify(0, true, &log), PlaybackError::Decode);
        assert_eq!(classify(-20, false, &log), PlaybackError::Decode);
    }

    #[test]
    fn engine_message_never_contains_a_url() {
        let error = classify(
            -20,
            true,
            &lines(&["http://192.168.1.9:8096/v?api_key=SECRET"]),
        );
        let text = format!("{error:?} {} {:?}", error, error.raw_message());
        assert!(!text.contains("192.168"), "{text}");
        assert!(!text.contains("SECRET"), "{text}");
        assert!(!text.contains("api_key"), "{text}");
    }

    /// 状态码必须来自流后端的行，且只取 `HTTP error ` 后面那个数字。
    #[test]
    fn http_status_only_reads_stream_lines_and_the_number_after_the_marker() {
        assert_eq!(
            http_status(&lines(&[
                "[error] curl: HTTP error 500 boom",
                "[error] curl: HTTP error 404 Not Found",
            ])),
            Some(404)
        );
        // 同一行里别的三位数字（大小 / 端口 / 字节数）不是状态码。
        assert_eq!(
            http_status(&lines(&["[warn] curl: HTTP error 403 size=526"])),
            Some(403)
        );
        assert_eq!(
            http_status(&lines(&["[v] curl: read 526 bytes, no error"])),
            None
        );
        // 非流后端 / 不带 prefix 的行一律不算。
        assert_eq!(
            http_status(&lines(&["[error] cplayer: HTTP error 403"])),
            None
        );
        assert_eq!(
            http_status(&lines(&["[ffmpeg] HTTP error 403 Forbidden"])),
            None
        );
        assert_eq!(http_status(&lines(&["nothing here"])), None);
        assert_eq!(
            http_status(&lines(&["[error] curl: HTTP error 200 OK"])),
            None
        );
        // `ffmpeg/video` 这类子前缀算 ffmpeg。
        assert_eq!(
            http_status(&lines(&["[error] ffmpeg/demuxer: HTTP error 403"])),
            Some(403)
        );
    }
}
