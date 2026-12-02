// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 命令行参数。纯解析，不碰 I/O，可直接单测。
//!
//! 启动参数只剩三件事：开窗口（默认）、`--debug-socket <path>`、`-h/--help` / `-V/--version`。
//! 其余能力都在**调试通道**里（见 `docs/debugging.md`）：改窗口尺寸 `resize`、搜索
//! `search`、自截 `screenshot`、切页面 `route` / `open` / `tab`、起播 `open` +
//! `key Enter`。`<path>` 在 Unix（含 macOS）是 Unix socket；Windows 暂不提供调试
//! 通道（`std` 没有经过访问控制验证的命名管道实现），传入 `--debug-socket` 会显式
//! 失败且窗口照常运行（见 `debug.rs`）。

use std::path::PathBuf;

use crate::error::AppError;

/// 帮助文本。
pub const USAGE: &str = "\
nova-desktop — Nova 桌面应用

用法：
  nova-desktop                          打开窗口
  nova-desktop --debug-socket <path>    打开窗口，并在 Unix（Linux/macOS）上开本地调试通道

选项：
  --debug-socket <path>                 本地调试通道（行分隔 JSON，Unix socket；Windows
                                        暂不支持，显式失败但不影响窗口；命令表见
                                        docs/debugging.md）
  -h, --help                            显示本帮助
  -V, --version                         显示版本

窗口尺寸、页面跳转、搜索、自截、起播都由调试通道驱动（`resize` / `route` / `search` /
`screenshot` / `open` + `key Enter`），没有对应的启动参数。

数据目录（`nova.db` 与 `<data>/images` 图片缓存都在里面；`NOVA_DATA_DIR` 优先）：
  Linux/BSD  `$XDG_DATA_HOME/nova` > `$HOME/.local/share/nova`
  macOS      `$XDG_DATA_HOME/nova` > `$HOME/Library/Application Support/nova`
  Windows    `%LOCALAPPDATA%\\nova` > `%USERPROFILE%\\AppData\\Local\\nova` > `%APPDATA%\\nova`

环境变量：
  NOVA_DATA_DIR     覆盖数据目录
  NOVA_CREDENTIALS  令牌存哪里：auto（默认）/ keyring / memory
  NOVA_LOG          日志级别：trace / debug / info / warn（默认）/ off，可带 target 过滤
";

/// 启动模式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    /// 打开真实窗口。
    #[default]
    Window,
    /// 打印帮助后退出。
    Help,
    /// 打印版本后退出。
    Version,
}

/// 解析后的命令行。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cli {
    /// 启动模式。
    pub mode: Mode,
    /// `--debug-socket <path>`：本地调试通道（行分隔 JSON，见 `debug.rs`）。
    pub debug_socket: Option<PathBuf>,
}

impl Cli {
    /// 解析参数；未知参数、缺值都返回 [`AppError::Usage`]。
    pub fn parse(argv: &[String]) -> Result<Self, AppError> {
        let mut cli = Self::default();
        let mut index = 0;
        while index < argv.len() {
            match argv[index].as_str() {
                "-h" | "--help" => {
                    cli.mode = Mode::Help;
                    return Ok(cli);
                }
                "-V" | "--version" => {
                    cli.mode = Mode::Version;
                    return Ok(cli);
                }
                "--debug-socket" => {
                    cli.debug_socket =
                        Some(PathBuf::from(next_value(argv, index, "--debug-socket")?));
                    index += 1;
                }
                other if other.starts_with('-') => {
                    return Err(AppError::Usage(format!("未知选项 `{other}`")));
                }
                other => {
                    return Err(AppError::Usage(format!("不接受位置参数 `{other}`")));
                }
            }
            index += 1;
        }
        Ok(cli)
    }
}

fn next_value<'a>(argv: &'a [String], index: usize, flag: &str) -> Result<&'a str, AppError> {
    argv.get(index + 1)
        .map(String::as_str)
        .ok_or_else(|| AppError::Usage(format!("{flag} 缺少取值")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn defaults_to_window_without_a_debug_socket() {
        let cli = Cli::parse(&[]).expect("空参数应当合法");
        assert_eq!(cli.mode, Mode::Window);
        assert!(cli.debug_socket.is_none());
    }

    #[test]
    fn parses_the_debug_socket() {
        let cli = Cli::parse(&argv(&["--debug-socket", "/tmp/nova.sock"])).expect("参数应当合法");
        assert_eq!(cli.mode, Mode::Window);
        assert_eq!(cli.debug_socket, Some(PathBuf::from("/tmp/nova.sock")));
    }

    #[test]
    fn help_and_version_short_circuit() {
        let cli = Cli::parse(&argv(&["--help", "--wat"])).expect("帮助优先");
        assert_eq!(cli.mode, Mode::Help);
        let cli = Cli::parse(&argv(&["-V"])).expect("版本优先");
        assert_eq!(cli.mode, Mode::Version);
        let cli = Cli::parse(&argv(&["-h"])).expect("短选项");
        assert_eq!(cli.mode, Mode::Help);
    }

    #[test]
    fn rejects_every_other_argument() {
        // 移除了的启动参数也必须报错：静默忽略等于骗人。
        for removed in [
            "--print-view",
            "--snapshot",
            "--play",
            "--capture",
            "--screenshot",
            "--screenshot-delay",
            "--window-size",
            "--route",
            "--item",
            "--source",
            "--seconds",
            "--server",
            "--search",
            "--refresh",
            "--no-refresh",
            "--max-first-frame",
        ] {
            assert!(
                matches!(
                    Cli::parse(&argv(&[removed, "value"])),
                    Err(AppError::Usage(_))
                ),
                "{removed} 应当被拒绝"
            );
        }
        assert!(matches!(
            Cli::parse(&argv(&["stray"])),
            Err(AppError::Usage(_))
        ));
        assert!(matches!(
            Cli::parse(&argv(&["--debug-socket"])),
            Err(AppError::Usage(_))
        ));
    }
}
