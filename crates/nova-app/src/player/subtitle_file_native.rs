// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 本地字幕文件选取（macOS / Windows）：系统原生文件对话框。
//!
//! Linux 走 XDG FileChooser portal（`subtitle_file.rs`）；macOS / Windows 没有那条
//! 会话总线，改用系统自带的对话框：
//!
//! - macOS：`/usr/bin/osascript` 的 `choose file`（标准 Cocoa 打开面板）；
//! - Windows：Windows PowerShell 5.1 的 `System.Windows.Forms.OpenFileDialog`。
//!
//! 两条都是**操作系统自带的 GUI**，不是自建文件浏览器，也不引入新的 crate / `unsafe`。
//! 对话框在 `spawn_blocking` 的后台线程上等用户，UI 线程不阻塞；回执仍走
//! [`Message::SubtitleFilePicked`]。
//!
//! 硬约束与 Linux 路径一致：
//!
//! 1. 只接受**本地绝对路径 + 字幕后缀白名单**（[`SUBTITLE_EXTENSIONS`]），
//!    最终仍由 `Player::select_subtitle_external` 再检查一次；
//! 2. 日志里只有静态失败类别，不写用户选中的路径 / 文件名；
//! 3. 取消（对话框返回空）不产生任何副作用；失败只给一句短文案。
//!
//! [`Message::SubtitleFilePicked`]: super::Message::SubtitleFilePicked

use std::path::{Path, PathBuf};

use super::local_path;

/// 界面上的失败文案（短句，能塞进字幕菜单一行）。
pub(crate) const NO_PORTAL: &str = "无法打开文件选择对话框";
/// 返回的不是本地字幕文件（非绝对路径 / 后缀不在白名单）。
#[cfg(any(target_os = "macos", windows, test))]
pub(crate) const NOT_SUBTITLE: &str = "选中的文件不是字幕文件";
/// 选中的路径不在磁盘上（文件被删 / 无权限）。
pub(crate) const MISSING_FILE: &str = "字幕文件不存在或无法读取";

/// 常见文本字幕后缀（小写比较）。图形字幕只收 `.sup`（PGS）。
///
/// 与 Linux 门户过滤器同一份白名单：`.txt` / 任意后缀都可能被点中，
/// 而引擎（mpv）会静默失败——用户只看到"选了没反应"。
#[cfg(any(target_os = "macos", windows, test))]
pub(crate) const SUBTITLE_EXTENSIONS: &[&str] = &[
    "srt", "ass", "ssa", "vtt", "sub", "smi", "sami", "ttml", "dfxp", "sup",
];

/// 一次选择的结局（与 Linux 门户实现同一个形状）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PickOutcome {
    /// 用户选了本地字幕文件。
    Picked(PathBuf),
    /// 用户取消了对话框（无副作用：不动轨道、不记偏好）。
    Cancelled,
    /// 失败：`&'static str` 是给界面的短文案（不含路径）。
    Failed(&'static str),
}

/// 原生对话框子进程的三种结局。
///
/// 单独用枚举而不是 `Result<Option<String>, ()>`：`Err(())` 会让 clippy 的
/// `result_unit_err` 报警，而“失败 / 取消 / 选中”本来就该是三个明确状态。
#[cfg(any(target_os = "macos", windows))]
enum DialogOutcome {
    /// 选中了某个路径（还要过白名单 / 存在性校验）。
    Picked(String),
    /// 用户取消了对话框。
    Cancelled,
    /// 对话框进程起不来 / 非零退出。
    Failed,
}

/// 每次选择的令牌（与 Linux 侧同名；原生对话框不用请求路径，只保留接口一致）。
pub(crate) fn request_token(generation: u64) -> String {
    format!("nova_subtitle_{generation}")
}

/// 弹一次系统文件选择对话框；失败 / 取消都返回可读结局，**不 panic**。
///
/// 必须在一个 tokio runtime 里 await（返回值回主线程由调用方的 `post` 负责）。
pub(crate) async fn choose_subtitle_file(_token: &str) -> PickOutcome {
    choose_native().await
}

#[cfg(target_os = "macos")]
async fn choose_native() -> PickOutcome {
    picker::macos().await
}

#[cfg(windows)]
async fn choose_native() -> PickOutcome {
    picker::windows().await
}

#[cfg(not(any(target_os = "macos", windows)))]
async fn choose_native() -> PickOutcome {
    // 其它 unix（BSD 等）既没有 portal 实现也没有接原生对话框：明确失败，不假装成功。
    PickOutcome::Failed(NO_PORTAL)
}

/// 对话框 stdout → 结局。
///
/// 空输出 = 用户取消；非绝对路径 / 后缀不在白名单 → [`NOT_SUBTITLE`]；
/// 文件不存在 → [`MISSING_FILE`]。文本只在内存里用，不写日志。
#[cfg(any(target_os = "macos", windows, test))]
fn outcome_from_path(path: Option<&str>) -> PickOutcome {
    let Some(path) = path.map(str::trim).filter(|path| !path.is_empty()) else {
        return PickOutcome::Cancelled;
    };
    let path = PathBuf::from(path);
    if !local_path::is_local_absolute(&path) {
        tracing::warn!(target: "nova_app", "外挂字幕：原生对话框返回的不是本机绝对路径");
        return PickOutcome::Failed(NOT_SUBTITLE);
    }
    if !is_subtitle_path(&path) {
        tracing::warn!(target: "nova_app", "外挂字幕：选中的文件后缀不在字幕白名单里");
        return PickOutcome::Failed(NOT_SUBTITLE);
    }
    if !path.is_file() {
        tracing::warn!(target: "nova_app", "外挂字幕：选中的文件不存在");
        return PickOutcome::Failed(MISSING_FILE);
    }
    PickOutcome::Picked(path)
}

/// 对话框输出里第一条非空行（路径本身不打印）。
#[cfg(any(target_os = "macos", windows, test))]
fn dialog_path(stdout: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(stdout).ok()?;
    text.lines()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.trim().to_owned())
}

/// 后缀是否属于[白名单](SUBTITLE_EXTENSIONS)（大小写不敏感）。
#[cfg(any(target_os = "macos", windows, test))]
fn is_subtitle_path(path: &Path) -> bool {
    let Some(extension) = path.extension().and_then(|ext| ext.to_str()) else {
        return false;
    };
    let extension = extension.to_ascii_lowercase();
    SUBTITLE_EXTENSIONS.contains(&extension.as_str())
}

#[cfg(target_os = "macos")]
mod picker {
    use super::{DialogOutcome, NO_PORTAL, PickOutcome, dialog_path, outcome_from_path};
    use std::process::Command;

    /// 标准“打开文件”面板；用户取消时 AppleScript 抛 `-128`，这里吞掉并返回空串
    /// （等价于“没有选文件”，由调用方映射成 [`PickOutcome::Cancelled`]）。
    ///
    /// 脚本是**常量**：文件名 / 路径不参与脚本拼接，避免注入。
    const SCRIPT: &str = r#"try
    set pickedFile to choose file with prompt "选择字幕文件"
    return POSIX path of pickedFile
on error number -128
    return ""
end try"#;

    pub(super) async fn macos() -> PickOutcome {
        let picked = tokio::task::spawn_blocking(|| {
            let output = Command::new("/usr/bin/osascript")
                .arg("-e")
                .arg(SCRIPT)
                .output();
            run_dialog(output)
        })
        .await;
        match picked {
            Ok(DialogOutcome::Picked(path)) => outcome_from_path(Some(&path)),
            Ok(DialogOutcome::Cancelled) => PickOutcome::Cancelled,
            Ok(DialogOutcome::Failed) | Err(_) => PickOutcome::Failed(NO_PORTAL),
        }
    }

    /// `osascript` 不能启动 / 非零退出 → [`DialogOutcome::Failed`]；
    /// 正常退出但没打印路径 → [`DialogOutcome::Cancelled`]。
    fn run_dialog(output: std::io::Result<std::process::Output>) -> DialogOutcome {
        let Ok(output) = output else {
            return DialogOutcome::Failed;
        };
        if !output.status.success() {
            return DialogOutcome::Failed;
        }
        match dialog_path(&output.stdout) {
            Some(path) => DialogOutcome::Picked(path),
            None => DialogOutcome::Cancelled,
        }
    }
}

#[cfg(windows)]
mod picker {
    use super::{
        DialogOutcome, NO_PORTAL, PickOutcome, SUBTITLE_EXTENSIONS, dialog_path, outcome_from_path,
    };
    use std::process::Command;

    /// PowerShell 的输出编码固定为 UTF-8；否则中文路径在 5.1 的 OEM 代码页里会乱码。
    const UTF8_PREAMBLE: &str = "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8";

    fn script() -> String {
        let patterns = SUBTITLE_EXTENSIONS
            .iter()
            .map(|extension| format!("*.{extension}"))
            .collect::<Vec<_>>()
            .join(";");
        format!(
            "{UTF8_PREAMBLE}\n\
             Add-Type -AssemblyName System.Windows.Forms | Out-Null\n\
             $dialog = New-Object System.Windows.Forms.OpenFileDialog\n\
             $dialog.Title = '选择字幕文件'\n\
             $dialog.Filter = '字幕文件|{patterns}'\n\
             $dialog.CheckFileExists = $true\n\
             $dialog.Multiselect = $false\n\
             if ($dialog.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {{\n\
                 [Console]::Out.WriteLine($dialog.FileName)\n\
             }}"
        )
    }

    pub(super) async fn windows() -> PickOutcome {
        let picked = tokio::task::spawn_blocking(|| {
            use std::os::windows::process::CommandExt;

            // CREATE_NO_WINDOW：不要为脚本弹一个控制台窗口（对话框本身是 .NET 的）。
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let output = Command::new("powershell.exe")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-STA",
                    "-WindowStyle",
                    "Hidden",
                    "-Command",
                ])
                .arg(script())
                .creation_flags(CREATE_NO_WINDOW)
                .output();
            run_dialog(output)
        })
        .await;
        match picked {
            Ok(DialogOutcome::Picked(path)) => outcome_from_path(Some(&path)),
            Ok(DialogOutcome::Cancelled) => PickOutcome::Cancelled,
            Ok(DialogOutcome::Failed) | Err(_) => PickOutcome::Failed(NO_PORTAL),
        }
    }

    /// PowerShell 不能启动 / 非零退出 → [`DialogOutcome::Failed`]；
    /// 正常退出但没打印路径 → [`DialogOutcome::Cancelled`]。
    fn run_dialog(output: std::io::Result<std::process::Output>) -> DialogOutcome {
        let Ok(output) = output else {
            return DialogOutcome::Failed;
        };
        if !output.status.success() {
            return DialogOutcome::Failed;
        }
        match dialog_path(&output.stdout) {
            Some(path) => DialogOutcome::Picked(path),
            None => DialogOutcome::Cancelled,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn subtitle_file(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, "1\n00:00:01,000 --> 00:00:02,000\nhi\n").expect("写字幕");
        path
    }

    #[test]
    fn empty_dialog_output_is_a_cancel() {
        assert_eq!(outcome_from_path(None), PickOutcome::Cancelled);
        assert_eq!(outcome_from_path(Some("  ")), PickOutcome::Cancelled);
    }

    #[test]
    fn picked_paths_are_validated_like_the_portal_path() {
        let dir = tempfile::tempdir().expect("临时目录");
        let srt = subtitle_file(dir.path(), "字幕.SRT");
        assert_eq!(
            outcome_from_path(Some(srt.to_str().expect("UTF-8 路径"))),
            PickOutcome::Picked(srt.clone())
        );

        let text = subtitle_file(dir.path(), "notes.txt");
        assert_eq!(
            outcome_from_path(Some(text.to_str().expect("UTF-8 路径"))),
            PickOutcome::Failed(NOT_SUBTITLE)
        );
        assert_eq!(
            outcome_from_path(Some("relative/sub.srt")),
            PickOutcome::Failed(NOT_SUBTITLE)
        );
        let missing = dir.path().join("gone.srt");
        assert_eq!(
            outcome_from_path(Some(missing.to_str().expect("UTF-8 路径"))),
            PickOutcome::Failed(MISSING_FILE)
        );
    }

    #[test]
    fn dialog_output_uses_the_first_non_empty_utf8_line() {
        assert_eq!(
            dialog_path("C:/media/字幕.srt\r\n".as_bytes()).as_deref(),
            Some("C:/media/字幕.srt")
        );
        assert_eq!(
            dialog_path(b"\n  /tmp/a.ass  \n"),
            Some("/tmp/a.ass".to_owned())
        );
        assert_eq!(dialog_path(b""), None);
        // 非 UTF-8 输出整条丢弃：不猜路径。
        assert_eq!(dialog_path(&[0xff, 0xfe, b'a']), None);
    }

    /// Windows：UNC / 设备命名空间在 `is_file` 之前就被拒；盘符路径才进入存在性检查。
    #[cfg(windows)]
    #[test]
    fn windows_unc_and_device_paths_are_rejected_before_filesystem_access() {
        for path in [
            r"\\server\share\missing.srt",
            r"//server/share/missing.srt",
            r"\\?\C:\media\missing.srt",
            r"\\.\pipe\missing.srt",
        ] {
            assert_eq!(
                outcome_from_path(Some(path)),
                PickOutcome::Failed(NOT_SUBTITLE),
                "{path}"
            );
        }
        assert_eq!(
            outcome_from_path(Some(r"C:\media\missing.srt")),
            PickOutcome::Failed(MISSING_FILE),
            "本机盘符路径才做 is_file"
        );
    }

    #[test]
    fn extension_whitelist_matches_the_portal() {
        for name in ["a.srt", "a.ASS", "a.vtt", "a.sup"] {
            assert!(is_subtitle_path(Path::new(name)), "{name} 应该收");
        }
        for name in ["a.mp4", "a.txt", "a", "a.srt.bak"] {
            assert!(!is_subtitle_path(Path::new(name)), "{name} 不该收");
        }
    }
}
