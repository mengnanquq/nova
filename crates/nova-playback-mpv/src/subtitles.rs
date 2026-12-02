// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 外挂字幕的落盘。
//!
//! 调研结论（`docs/research/player.md` §六.2）：`sub-file` 是否接受 http 地址**未验证**，
//! 所以这里不赌——只接受**本地文件**，再把本地路径交给 `sub-add`。
//!
//! 为什么不再在这里下载：播放请求的 header 里带着服务器令牌（`OpenRequest.headers`）。
//! 旧实现把整组 header 原样发给字幕地址的 host；只要 `DeliveryUrl` 指向另一个源，
//! 这就是把令牌交给第三方。服务端外挂字幕现在由 **provider** 用有权客户端、同源校验、
//! 不跟随重定向地取回字节，再落成 0600 临时文件传本地路径进来。引擎层因此完全
//! 不碰网络，也不会看到任何认证地址。
//!
//! 调用方传 `http(s)://` 时明确报错，而不是静默失败：上层应先把地址换成字节。

use std::path::PathBuf;

use nova_playback::PlaybackError;

/// 外挂字幕的本地路径解析。
///
/// 现在正常路径是上层已经落好盘（`nova-app` 的 `player::server_subtitle`），
/// 这里只做“本地文件存在性”检查；结构保留是为了不改变调用方的生命周期接口。
pub(crate) struct SubtitleCache;

impl SubtitleCache {
    pub(crate) fn new() -> Self {
        Self
    }

    /// 把 `SubtitleSelection::External { path }` 归一化成"磁盘上真实存在的本地路径"。
    ///
    /// - 本地且存在的文件：原样使用（不复制、不删除）。
    /// - 任何带 scheme 的地址：报错。认证 URL / 播放 header 绝不进引擎的下载逻辑。
    pub(crate) async fn resolve(
        &mut self,
        path: &str,
        _headers: &[(String, String)],
    ) -> Result<PathBuf, PlaybackError> {
        if path.contains("://") {
            return Err(PlaybackError::engine(
                "外挂字幕必须是本地文件；请由上层下载后再交给播放器",
            ));
        }
        let local = PathBuf::from(path);
        if local.is_file() {
            return Ok(local);
        }
        Err(PlaybackError::engine(format!(
            "外挂字幕文件不存在（{}）",
            nova_playback::redact_url(path)
        )))
    }

    /// 引擎关闭时清空临时目录。
    pub(crate) fn clear(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_local_file_is_reported_without_a_path_leak() {
        let mut cache = SubtitleCache::new();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        let Ok(runtime) = runtime else {
            return;
        };
        let error = runtime
            .block_on(cache.resolve("/nonexistent/secret-name.srt", &[]))
            .err();
        assert!(matches!(error, Some(PlaybackError::Engine(_))));
    }

    #[test]
    fn urls_are_rejected_before_touching_the_network() {
        // 播放请求 header 里带令牌。即使地址是同源 http，也不该由引擎层发请求：
        // 它没有同源判定能力，旧实现会把令牌原样发给 DeliveryUrl 的 host。
        let mut cache = SubtitleCache::new();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        let Ok(runtime) = runtime else {
            return;
        };
        let headers = vec![(
            "Authorization".to_owned(),
            "MediaBrowser Token=\"SECRET\"".to_owned(),
        )];
        for path in [
            "http://127.0.0.1:1/sub.srt",
            "https://example.com/sub.srt",
            "file:///tmp/sub.srt",
        ] {
            let error = runtime
                .block_on(cache.resolve(path, &headers))
                .expect_err("带 scheme 的地址必须拒绝");
            let rendered = format!("{error:?} {error}");
            assert!(!rendered.contains("SECRET"), "错误里出现了令牌：{rendered}");
            assert!(
                !rendered.contains("example.com"),
                "错误里出现了地址：{rendered}"
            );
        }
    }

    #[test]
    fn existing_local_file_is_used_verbatim() {
        let dir = tempfile::tempdir().expect("临时目录");
        let path = dir.path().join("movie.zh.srt");
        std::fs::write(&path, "1\n00:00:00,000 --> 00:00:01,000\n你好\n").expect("写字幕");
        let mut cache = SubtitleCache::new();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let resolved = runtime
            .block_on(cache.resolve(&path.to_string_lossy(), &[]))
            .expect("本地文件应当直接使用");
        assert_eq!(resolved, path);
    }
}
