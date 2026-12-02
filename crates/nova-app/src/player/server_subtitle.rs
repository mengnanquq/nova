// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 服务端外挂字幕：经 provider 取回字节，落成私有临时文件。
//!
//! 为什么不在播放引擎里下载：`OpenRequest.headers` 带着服务器令牌，旧实现会把整组
//! header 原样发给 `DeliveryUrl` 的 host（跨源即泄漏）。这里把网络收在 provider
//! （同源校验、认证头、不跟随重定向、有界读取），本模块只做两件事：
//!
//! 1. 调 [`MediaProvider::external_subtitle`]；
//! 2. 写进私有临时目录 / 文件（Unix `0700` / `0600`；Windows 依赖 `%TEMP%` 的用户 ACL，
//!    并拒绝重解析点），把**本地路径**交给 mpv。
//!
//! 文件由 [`ServerSubtitleFile`] 持有，`Drop` 时连同目录一起删除；切换轨道 / 换片 /
//! 退出播放页 / 切服都通过替换或丢弃它来清理。这样取消旧会话不会与新会话串轨。

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nova_core::{ItemId, MediaStream};
use nova_provider::{MediaProvider, SubtitleDownload};
use tokio::io::AsyncWriteExt;

use crate::fs_guard;

/// 一条已落盘的服务端外挂字幕。
///
/// `_dir` 持有临时目录：文件在目录里，目录被 `Drop` 掉文件也会消失。
/// 字段按声明顺序析构，所以 `path` 先于目录释放（只读 `PathBuf`，没有文件句柄）。
pub(crate) struct ServerSubtitleFile {
    path: PathBuf,
    _dir: tempfile::TempDir,
}

impl ServerSubtitleFile {
    /// 交给 `SubtitleSelection::External` 的本地路径。
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

/// 取回并落盘一条服务端外挂字幕。
///
/// 错误文本来自 provider（静态原因）或文件系统；都**不含**字幕 URL / 查询串 / 令牌。
pub(crate) async fn fetch(
    provider: Arc<dyn MediaProvider>,
    item: ItemId,
    stream: MediaStream,
) -> Result<ServerSubtitleFile, String> {
    let download = provider
        .external_subtitle(&item, &stream)
        .await
        .map_err(|error| error.to_string())?;
    write_download(download)
        .await
        .map_err(|error| error.to_string())
}

/// 把 provider 返回的字节写成 `0600` 临时文件。
///
/// 扩展名再过滤一次：provider 已经产出白名单值，但 trait 是公开的，
/// 不能假设所有实现都守约。扩展名里的 `/`、引号或控制字符会让路径逃出临时目录。
pub(crate) async fn write_download(download: SubtitleDownload) -> io::Result<ServerSubtitleFile> {
    // provider 已经按上限读过一次；这里再挡一次：trait 是公开的，不能假设
    // 所有实现都守约（一个返回整个视频的 provider 会直接写满临时盘）。
    if download.bytes.len() > nova_provider::MAX_EXTERNAL_SUBTITLE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "外挂字幕超过大小上限",
        ));
    }
    if download.bytes.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "外挂字幕内容为空",
        ));
    }
    let dir = private_dir()?;
    let extension = safe_extension(&download.extension);
    let suffix = format!(".{extension}");
    let mut builder = tempfile::Builder::new();
    builder.prefix("subtitle-").suffix(&suffix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o600));
    }
    let named = builder.tempfile_in(dir.path())?;
    // 新建的成功不代表是普通文件：Windows 上若临时目录被替换成重解析点，
    // 这里宁可失败（`NamedTempFile` 随即删掉）也不把句柄交给播放器。
    ensure_plain_file(named.as_file())?;
    // `keep` 防止 `NamedTempFile` 在函数返回时把文件删掉；生命周期交给 `ServerSubtitleFile`。
    let (file, path) = named.keep().map_err(|error| error.error)?;
    let mut file = tokio::fs::File::from_std(file);
    file.write_all(&download.bytes).await?;
    file.flush().await?;
    drop(file);
    Ok(ServerSubtitleFile { _dir: dir, path })
}

/// 创建仅当前用户可访问的临时目录（Unix `0700`；Windows 用 `%TEMP%` 的用户私有目录）。
fn private_dir() -> io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("nova-server-subs-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let dir = builder.tempdir()?;
    ensure_plain_dir(dir.path())?;
    Ok(dir)
}

/// 临时目录必须是普通目录且不是重解析点（Windows；其他平台后者恒为 false）。
fn ensure_plain_dir(dir: &Path) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.is_dir() || fs_guard::is_reparse_point(&meta) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "字幕临时目录不是普通目录",
        ));
    }
    Ok(())
}

/// 临时文件必须是普通文件且不是重解析点。
fn ensure_plain_file(file: &std::fs::File) -> io::Result<()> {
    let meta = file.metadata()?;
    if !meta.is_file() || fs_guard::is_reparse_point(&meta) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "字幕临时文件不是普通文件",
        ));
    }
    Ok(())
}

/// 扩展名白名单：只允许 ASCII 字母数字，最长 5 字符，否则退回 `srt`。
fn safe_extension(extension: &str) -> String {
    let extension = extension.trim().to_ascii_lowercase();
    if !extension.is_empty()
        && extension.len() <= 5
        && extension.chars().all(|c| c.is_ascii_alphanumeric())
    {
        extension
    } else {
        "srt".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn writes_a_private_file_and_removes_it_on_drop() {
        let bytes = "1\n00:00:00,000 --> 00:00:01,000\n你好\n".as_bytes();
        let file = write_download(SubtitleDownload {
            bytes: bytes.to_vec(),
            extension: "srt".to_owned(),
        })
        .await
        .expect("应当能落盘");
        let path = file.path().to_path_buf();
        let dir = path.parent().expect("临时文件有父目录").to_path_buf();
        assert!(path.is_file());
        assert_eq!(std::fs::read(&path).expect("读回字幕"), bytes);
        assert_eq!(
            path.extension().and_then(|value| value.to_str()),
            Some("srt")
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = std::fs::metadata(&path)
                .expect("文件元数据")
                .permissions()
                .mode()
                & 0o777;
            let dir_mode = std::fs::metadata(&dir)
                .expect("目录元数据")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600, "字幕文件必须只有本人可读");
            assert_eq!(dir_mode, 0o700, "临时目录必须只有本人可访问");
        }

        drop(file);
        assert!(!path.exists(), "Drop 必须删掉字幕文件");
        assert!(!dir.exists(), "Drop 必须删掉临时目录");
    }

    #[tokio::test]
    async fn oversized_or_empty_downloads_are_refused_before_writing() {
        let Err(oversized) = write_download(SubtitleDownload {
            bytes: vec![b'x'; nova_provider::MAX_EXTERNAL_SUBTITLE_BYTES + 1],
            extension: "srt".to_owned(),
        })
        .await
        else {
            panic!("超过上限必须拒绝");
        };
        assert!(oversized.to_string().contains("大小上限"), "{oversized}");

        let Err(empty) = write_download(SubtitleDownload {
            bytes: Vec::new(),
            extension: "srt".to_owned(),
        })
        .await
        else {
            panic!("空字幕必须拒绝");
        };
        assert!(empty.to_string().contains("内容为空"), "{empty}");
    }

    #[test]
    fn extension_cannot_escape_the_temp_directory() {
        for (input, expected) in [
            ("srt", "srt"),
            ("ASS", "ass"),
            ("../../evil", "srt"),
            ("a/b", "srt"),
            ("", "srt"),
            ("toolong", "srt"),
            ("a b", "srt"),
        ] {
            assert_eq!(safe_extension(input), expected, "输入：{input:?}");
        }
    }
}
