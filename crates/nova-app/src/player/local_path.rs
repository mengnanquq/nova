// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 外挂字幕的“本机绝对路径”判定。
//!
//! Linux / macOS 用 `Path::is_absolute`；Windows 额外要求**盘符开头**的本地路径
//! （`C:\…` / `C:/…`），拒绝：
//!
//! - UNC 共享（`\\server\share\…`、`//server/share/…`）；
//! - 设备 / 远端命名空间（`\\?\…`、`\\.\…`，含 `\\?\UNC\…`、`\\?\C:\…` 的 verbatim 形式）；
//! - 盘符相对路径（`C:foo`，`is_absolute` 本来就是 `false`，这里也显式拒绝）；
//! - 备用数据流（`C:\a.srt:stream`）与 DOS 设备名组件（`CON` / `NUL` / `COM1` …）。
//!
//! Windows 字符串规则是纯函数，Linux 上也能单测（Windows 目标没有 CI）。

use std::path::Path;

/// 当前平台上“本机绝对路径”的判定。
///
/// Windows 只认盘符绝对路径；其他平台沿用 `Path::is_absolute`。
pub(crate) fn is_local_absolute(path: &Path) -> bool {
    #[cfg(windows)]
    {
        path.to_str().is_some_and(is_windows_local_drive_path)
    }
    #[cfg(not(windows))]
    {
        path.is_absolute()
    }
}

/// Windows：`<盘符>:\…` 或 `<盘符>:/…`，且路径里没有 ADS / 设备名。
///
/// 只做字符串判断，不碰文件系统（调用方随后才做 `is_file`）。不在 Windows 上
/// 也编译：Linux 单测直接喂 `\\server\share\x.srt` 这类字符串。
#[cfg(any(windows, test))]
pub(crate) fn is_windows_local_drive_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
        return false;
    }
    // `C:foo` 不是绝对路径；`C:\` / `C:/` 才是。UNC 与 `\\?\` / `\\.\` 都以两个
    // 分隔符开头，连盘符检查都过不了，因此不会落到后面的文件系统调用。
    if !matches!(bytes[2], b'\\' | b'/') {
        return false;
    }
    // 盘符之后不允许再出现 `:`（NTFS 备用数据流）或 NUL。
    if bytes[2..].contains(&b':') || bytes[2..].contains(&0) {
        return false;
    }
    // Windows 会把保留设备名解析成设备而不是文件；字幕路径里不可能有合法的这种名字。
    !path[3..]
        .split(['\\', '/'])
        .any(is_windows_reserved_component)
}

/// 单个路径组件是否是 Windows 保留设备名（大小写不敏感，忽略扩展名）。
#[cfg(any(windows, test))]
fn is_windows_reserved_component(component: &str) -> bool {
    let stem = component
        .split('.')
        .next()
        .unwrap_or(component)
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    for prefix in ["COM", "LPT"] {
        if let Some(digit) = stem.strip_prefix(prefix) {
            return digit.len() == 1
                && digit
                    .bytes()
                    .next()
                    .is_some_and(|digit| digit.is_ascii_digit() && digit != b'0');
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{is_local_absolute, is_windows_local_drive_path};
    use std::path::Path;

    #[test]
    fn windows_accepts_only_drive_absolute_paths() {
        for path in [
            r"C:\media\a.srt",
            r"C:/media/a.srt",
            r"D:\字幕\a.ass",
            r"C:\a b\c.vtt",
        ] {
            assert!(is_windows_local_drive_path(path), "应当接受：{path}");
        }
        for path in [
            r"C:media\a.srt", // 盘符相对
            r"\media\a.srt",  // 根相对
            r"a.srt",         // 相对
            r"\\server\share\a.srt",
            r"//server/share/a.srt",
            r"\\?\C:\media\a.srt",
            r"\\?\UNC\server\share\a.srt",
            r"\\.\pipe\a.srt",
            r"\\?\GLOBALROOT\Device\a.srt",
            "C:\\media\\a.srt:stream", // ADS
            "C:\\media\\a.srt\0",
            r"C:\media\NUL",
            r"C:\media\con.srt",
            r"C:\media\COM1.srt",
            r"C:\media\LPT9",
        ] {
            assert!(!is_windows_local_drive_path(path), "应当拒绝：{path:?}");
        }
    }

    /// 非 Windows 平台沿用 `Path::is_absolute`。
    #[cfg(not(windows))]
    #[test]
    fn local_absolute_matches_the_host_platform() {
        assert!(is_local_absolute(Path::new("/media/a.srt")));
        assert!(!is_local_absolute(Path::new("media/a.srt")));
    }

    /// Windows 的 `is_local_absolute` 只接盘符路径；UNC / 设备命名空间在这里就被拦。
    #[cfg(windows)]
    #[test]
    fn windows_local_absolute_rejects_unc_and_devices() {
        assert!(is_local_absolute(Path::new(r"C:\media\a.srt")));
        assert!(!is_local_absolute(Path::new(r"\\server\share\a.srt")));
        assert!(!is_local_absolute(Path::new(r"\\?\C:\media\a.srt")));
        assert!(!is_local_absolute(Path::new(r"C:media\a.srt")));
    }
}
