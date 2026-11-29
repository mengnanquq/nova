// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 端到端命令行测试：只剩 `--help` / `--version` / 未知参数报错。
//!
//! 启动参数只决定"开不开调试通道"，界面能力都在调试通道里（见 `docs/debugging.md`），
//! 所以这里不联网、也不建窗口以外的任何模式。

use std::path::Path;
use std::process::{Command, Output};

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_nova-desktop")
}

fn run(data_dir: &Path, args: &[&str]) -> Output {
    Command::new(binary())
        .args(args)
        .env("NOVA_DATA_DIR", data_dir)
        .env("NOVA_CREDENTIALS", "memory")
        .env("NOVA_LOG", "off")
        .output()
        .expect("应当能启动 nova-desktop")
}

#[test]
fn help_lists_only_the_three_startup_options() {
    let dir = tempfile::tempdir().expect("临时目录");
    // `--help` 不该碰数据目录：它在打开 Local 之前就返回。
    let output = run(&dir.path().join("never-created"), &["--help"]);
    assert!(output.status.success(), "`--help` 应当成功退出");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("用法："), "{stdout}");
    assert!(stdout.contains("--debug-socket <path>"), "{stdout}");
    assert!(stdout.contains("-h, --help"), "{stdout}");
    assert!(stdout.contains("-V, --version"), "{stdout}");
    // 环境变量与数据目录的说明保留（它们不是 CLI 参数，但要用）。
    assert!(stdout.contains("NOVA_DATA_DIR"), "{stdout}");
    assert!(stdout.contains("NOVA_CREDENTIALS"), "{stdout}");
    assert!(stdout.contains("NOVA_LOG"), "{stdout}");
    // 移除了的启动参数一个都不该再出现在帮助里。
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
        assert!(!stdout.contains(removed), "帮助里仍有 {removed}：{stdout}");
    }
    assert!(
        !stdout.contains("与 nova（CLI）共用"),
        "帮助里不该再提 CLI：{stdout}"
    );
    assert!(
        !dir.path().join("never-created").exists(),
        "--help 不该建目录"
    );
}

#[test]
fn version_prints_the_package_version() {
    let dir = tempfile::tempdir().expect("临时目录");
    let output = run(dir.path(), &["--version"]);
    assert!(output.status.success(), "`--version` 应当成功退出");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.trim(),
        format!("nova-desktop {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn unknown_arguments_fail_with_usage_and_a_nonzero_exit_code() {
    let dir = tempfile::tempdir().expect("临时目录");
    for args in [
        // 移除了的启动参数：报错，不能静默忽略。
        vec!["--print-view"],
        vec!["--snapshot", "/tmp/x.png"],
        vec!["--play", "42"],
        vec!["--window-size", "1920x1080"],
        // 从没存在过的选项与位置参数。
        vec!["--wat"],
        vec!["stray"],
        // 缺值。
        vec!["--debug-socket"],
    ] {
        let output = run(dir.path(), &args);
        assert!(!output.status.success(), "{args:?} 应当以非 0 退出码失败");
        let stderr = String::from_utf8_lossy(&output.stderr);
        // 出错时必须打印 USAGE，用户才知道合法的参数有哪些。
        assert!(stderr.contains("用法："), "{args:?} 没打印 USAGE：{stderr}");
        assert!(
            stderr.contains("--debug-socket <path>"),
            "{args:?} 的 USAGE 不完整：{stderr}"
        );
        assert!(stderr.contains("错误："), "{args:?} 没报错：{stderr}");
    }
    // 参数错误不建数据目录（解析在打开 Local 之前）。
    assert!(std::fs::read_dir(dir.path()).expect("读目录").count() == 0);
}
