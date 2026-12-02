// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 崩溃日志（`nova_app::crash`）的端到端回归：真实子进程 panic + 本地导出。
//!
//! 为什么用子进程：panic hook 是**进程级**的，装进测试进程会改掉 libtest 自己的
//! hook（还会让故意 panic 的用例留下报告文件）。所以子进程模式用环境变量
//! `NOVA_CRASH_TEST_CHILD=panic` 标记：同一个测试二进制、只跑本文件的 panic 用例，
//! 在子进程里装 hook 然后带着哨兵 payload panic。
//!
//! 钉住的四件事：
//! 1. panic 之后 `<数据目录>/crash/` 里真的落了一份报告（权限 `0600`，目录 `0700`）；
//! 2. 报告只含**白名单**字段（版本 / 时间 / 平台 / 线程名 / 源码位置 / payload 类型），
//!    **不含** panic payload、URL、凭证、媒体路径；
//! 3. 导出把现存报告拼成一个私有文件，每次新文件（不覆盖），不跟随符号链接；
//! 4. 没有报告时导出明确失败，不产生空文件。

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// 子进程模式标记（值 = 要做什么；目前只有 `panic`）。
const CHILD_ENV: &str = "NOVA_CRASH_TEST_CHILD";
/// 子进程 panic 用例的完整测试名（`--exact` 匹配）。
const CHILD_TEST: &str = "panic_writes_a_private_report_without_the_payload";
/// 塞进 panic payload 的哨兵：报告文件里**一个都不能出现**。
const SENTINELS: &[&str] = &[
    "payload-sentinel",
    "https://example.invalid/secret",
    "token=abc123",
    "/media/private/movie.mkv",
];

/// 子进程里真的 panic（父进程断言它写了什么、没写什么）。
fn child_panic() -> ! {
    nova_app::crash::install_from_env().expect("子进程：崩溃 hook 必须装上");
    panic!(
        "payload-sentinel https://example.invalid/secret?token=abc123 \
         /media/private/movie.mkv"
    );
}

/// 用同一个测试二进制起一个 panic 子进程（数据目录 = `dir`）。
fn run_panicking_child(dir: &Path) -> std::process::Output {
    let exe = std::env::current_exe().expect("测试二进制路径");
    Command::new(exe)
        .args(["--exact", CHILD_TEST, "--nocapture"])
        .env(CHILD_ENV, "panic")
        .env("NOVA_DATA_DIR", dir)
        .env("NOVA_CREDENTIALS", "memory")
        .env_remove("RUST_BACKTRACE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("启动 panic 子进程")
}

fn crash_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("crash")
}

/// 崩溃目录里的报告文件（按名字升序，过滤掉导出子目录）。
fn report_files(data_dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(crash_dir(data_dir))
        .expect("崩溃目录存在")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
                && path.file_name().is_some_and(|name| {
                    name.to_string_lossy().starts_with("crash-")
                        && name.to_string_lossy().ends_with(".txt")
                })
        })
        .collect();
    files.sort();
    files
}

/// 与 `nova-app::crash` 的严格文件名同形：`crash-<stamp>-<pid>-<seq>.txt`。
fn is_strict_report_name(name: &str) -> bool {
    let Some(rest) = name
        .strip_prefix("crash-")
        .and_then(|rest| rest.strip_suffix(".txt"))
    else {
        return false;
    };
    let mut parts = rest.split('-');
    let (Some(stamp), Some(pid), Some(seq), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    stamp.len() == 16
        && stamp.as_bytes()[8] == b'T'
        && stamp.as_bytes()[15] == b'Z'
        && stamp
            .bytes()
            .enumerate()
            .all(|(at, byte)| matches!(at, 8 | 15) || byte.is_ascii_digit())
        && !pid.is_empty()
        && pid.len() <= 10
        && pid.bytes().all(|byte| byte.is_ascii_digit())
        && seq.len() == 3
        && seq.bytes().all(|byte| byte.is_ascii_digit())
}

fn mode_of(path: &Path) -> u32 {
    fs::metadata(path).expect("路径可读").permissions().mode() & 0o777
}

/// 一条真实 panic 的报告：落盘、私有权限、payload 不落盘。
#[test]
fn panic_writes_a_private_report_without_the_payload() {
    if std::env::var(CHILD_ENV).as_deref() == Ok("panic") {
        child_panic();
    }

    let dir = tempfile::tempdir().expect("临时数据目录");
    let output = run_panicking_child(dir.path());
    assert!(
        !output.status.success(),
        "子进程应当 panic 后失败退出（status = {:?}）",
        output.status
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("payload-sentinel"),
        "原有的 stderr 输出不能因为装 hook 丢掉：{stderr}"
    );

    assert_eq!(
        mode_of(&crash_dir(dir.path())),
        0o700,
        "崩溃目录必须只有本人可进（0700）"
    );
    let reports = report_files(dir.path());
    assert_eq!(reports.len(), 1, "一次 panic 只写一份报告：{reports:?}");
    let report = &reports[0];
    assert_eq!(mode_of(report), 0o600, "报告文件必须只有本人可读（0600）");

    let text = fs::read_to_string(report).expect("报告是 UTF-8 文本");
    assert!(text.contains("format=1"), "缺格式版本：{text}");
    assert!(
        text.contains(&format!("version={}", env!("CARGO_PKG_VERSION"))),
        "缺应用版本：{text}"
    );
    assert!(text.contains("time="), "缺时间：{text}");
    assert!(
        text.contains(&format!("os={}", std::env::consts::OS)),
        "缺平台：{text}"
    );
    assert!(
        text.contains("location=crates/nova-app/tests/crash_report.rs:"),
        "缺源码位置（编译期常量，不是运行时数据）：{text}"
    );
    assert!(
        text.contains("payload=string"),
        "要记 payload 的类型（不是内容）：{text}"
    );
    // 线程**类别**是固定集合（不是线程名本身）：测试线程名不落盘。
    let thread = text
        .lines()
        .find_map(|line| line.strip_prefix("thread="))
        .unwrap_or_else(|| panic!("缺线程类别：{text}"));
    assert!(
        matches!(thread, "main" | "tokio" | "nova" | "other"),
        "线程只能记固定类别，不能是线程名 / 任意 token：{thread}"
    );
    for sentinel in SENTINELS {
        assert!(
            !text.contains(sentinel),
            "动态 panic payload 不能落盘（命中 {sentinel}）：{text}"
        );
    }
    // 数据目录本身（含用户名）也不该出现在报告里。
    let data_dir = dir.path().to_string_lossy().into_owned();
    assert!(!text.contains(&data_dir), "报告不该带数据目录路径：{text}");
}

/// 超过保留上限时只留最新的 `MAX_REPORTS` 份（按文件名里的时间排序）。
#[test]
fn old_reports_are_pruned_to_the_retention_limit() {
    if std::env::var(CHILD_ENV).as_deref() == Ok("panic") {
        child_panic();
    }

    let dir = tempfile::tempdir().expect("临时数据目录");
    let crash = crash_dir(dir.path());
    fs::create_dir_all(&crash).expect("建崩溃目录");
    let limit = nova_app::crash::MAX_REPORTS;
    // 先塞满 limit + 5 份「旧」报告：名字前缀的日期都比今天早。
    for index in 0..(limit + 5) {
        let path = crash.join(format!("crash-20200101T000000Z-1-{index:03}.txt"));
        fs::write(&path, "format=1\nversion=old\n").expect("写旧报告");
    }
    let output = run_panicking_child(dir.path());
    assert!(!output.status.success(), "子进程应当 panic 后失败退出");

    let reports = report_files(dir.path());
    assert_eq!(
        reports.len(),
        limit,
        "保留上限是 {limit} 份，实际 {} 份",
        reports.len()
    );
    // 26 份里删最旧的 6 份：下标 000..005 消失，006 成为最旧的一份。
    assert!(
        !crash.join("crash-20200101T000000Z-1-005.txt").exists(),
        "最旧的几份应当被删掉"
    );
    assert!(
        crash.join("crash-20200101T000000Z-1-006.txt").exists(),
        "保留区间从第 6 份起"
    );
    let first = reports[0].file_name().expect("文件名").to_string_lossy();
    assert!(first.contains("-006"), "最旧的一份应当是 006：{first}");
}

/// 导出：一个私有文件、两份报告、两次导出不覆盖、不跟随符号链接。
#[test]
fn export_bundles_reports_privately_and_skips_symlinks() {
    if std::env::var(CHILD_ENV).as_deref() == Ok("panic") {
        child_panic();
    }

    let dir = tempfile::tempdir().expect("临时数据目录");
    for _ in 0..2 {
        let output = run_panicking_child(dir.path());
        assert!(!output.status.success());
    }
    // 符号链接伪装成报告：内容绝不能被导出。
    let link = crash_dir(dir.path()).join("crash-20200101T000000Z-9-999.txt");
    symlink(dir.path().join("nowhere.txt"), &link).expect("建符号链接");

    let first = nova_app::crash::export(dir.path()).expect("导出成功");
    assert_eq!(
        first.reports, 2,
        "两份 panic 报告都要进导出包（符号链接不算）"
    );
    assert!(
        first.path.starts_with(crash_dir(dir.path())),
        "导出落在崩溃目录下"
    );
    assert_eq!(mode_of(&first.path), 0o600, "导出包必须 0600");
    let bundle = fs::read_to_string(&first.path).expect("导出包是文本");
    assert!(
        bundle.contains("format=1"),
        "导出包里要有报告正文：{bundle}"
    );
    assert!(
        !bundle.contains("OUTSIDE-SECRET-CONTENT"),
        "符号链接目标不能被读进来：{bundle}"
    );
    for sentinel in SENTINELS {
        assert!(
            !bundle.contains(sentinel),
            "导出包不能凭空出现 payload（命中 {sentinel}）"
        );
    }

    // 再导出一次：新文件，不是覆盖（旧文件还在、内容一致）。
    let second = nova_app::crash::export(dir.path()).expect("第二次导出成功");
    assert_ne!(second.path, first.path, "导出不能覆盖上一份");
    assert!(first.path.exists(), "上一份导出包要留着");
}

/// 本程序的严格报告格式（导出只认这个形状；下面几份「手改 / 非本程序」文件都不该进包）。
const REPORT_HEADER: &str = "# Nova 崩溃报告（本地生成，不上传；不含 panic 文案）";

fn valid_report_body(location: &str) -> String {
    format!(
        "{REPORT_HEADER}\nformat=1\nversion=0.1.0\ntime=2026-01-01T00:00:00Z\n\
         os=linux\narch=x86_64\nthread=other\npayload=string\nlocation={location}\n"
    )
}

/// 导出只按**白名单重建**：手改文件（URL 版 location、夹带额外行）整份丢弃，
/// 合法报告只写回固定字段，不写原文件名、不原样拼正文。
#[test]
fn export_rebuilds_only_whitelisted_fields() {
    let dir = tempfile::tempdir().expect("临时数据目录");
    let crash = crash_dir(dir.path());
    fs::create_dir_all(&crash).expect("建崩溃目录");
    let write = |name: &str, body: &str| fs::write(crash.join(name), body).expect("写报告");

    // location 不是本程序的 `crates/...:line:col`（URL 形状）：整份不导出。
    write(
        "crash-20260101T000000Z-1-000.txt",
        &valid_report_body("https://example.invalid/leak:1:1"),
    );
    // 合法字段之后夹带私货行：整份不导出（不原样拼正文）。
    write(
        "crash-20260101T000000Z-1-001.txt",
        &format!(
            "{}leak=SENTINEL-EXTRA-LINE\n",
            valid_report_body("crates/nova-app/src/lib.rs:1:1")
        ),
    );
    // 真正合法的一份（字段全在白名单里，没有任何敏感值）。
    write(
        "crash-20260101T000000Z-1-002.txt",
        &valid_report_body("crates/nova-app/src/lib.rs:1:1"),
    );

    let outcome = nova_app::crash::export(dir.path()).expect("导出成功");
    assert_eq!(outcome.reports, 1, "只有重建后合法的那一份进包");
    let bundle = fs::read_to_string(&outcome.path).expect("导出包是文本");
    assert!(
        bundle.contains("location=crates/nova-app/src/lib.rs:1:1"),
        "白名单字段要写回去：{bundle}"
    );
    for leaked in ["example.invalid", "SENTINEL-EXTRA-LINE", "crash-20260101"] {
        assert!(
            !bundle.contains(leaked),
            "导出包不能带非白名单内容（命中 {leaked}）：{bundle}"
        );
    }
}

/// 报告来自**别处**的 panic（`main.rs`、`nova-ui` 页面）也照样能导出：`location` 的
/// 白名单是 `crates/…` 前缀，不是本模块；形不成该形状时写 `unknown`，同样可导出。
#[test]
fn export_accepts_reports_from_other_panic_sources() {
    let dir = tempfile::tempdir().expect("临时数据目录");
    let crash = crash_dir(dir.path());
    fs::create_dir_all(&crash).expect("建崩溃目录");
    // 这两种就是 `main.rs` / 其他 crate 里 panic 时写出来的形状。
    for (seq, location) in [
        (0, "crates/nova-app/src/main.rs:12:5"),
        (1, "crates/nova-ui/src/pages/app.rs:88:9"),
        // crate 目录内编译把路径缩成 `src/main.rs` 时，写报告会降级成 unknown。
        (2, "unknown"),
    ] {
        fs::write(
            crash.join(format!("crash-20260101T000000Z-1-{seq:03}.txt")),
            valid_report_body(location),
        )
        .expect("写报告");
    }

    let outcome = nova_app::crash::export(dir.path()).expect("别处 panic 的报告也要能导出");
    assert_eq!(outcome.reports, 3);
    let bundle = fs::read_to_string(&outcome.path).expect("导出包是文本");
    for location in [
        "location=crates/nova-app/src/main.rs:12:5",
        "location=crates/nova-ui/src/pages/app.rs:88:9",
        "location=unknown",
    ] {
        assert!(bundle.contains(location), "缺 {location}：{bundle}");
    }
}

/// 有文件但全都不是本程序的固定格式：说清「格式不匹配」，不谎报「没有记录」。
#[test]
fn export_reports_a_format_mismatch_when_nothing_parses() {
    let dir = tempfile::tempdir().expect("临时数据目录");
    let crash = crash_dir(dir.path());
    fs::create_dir_all(&crash).expect("建崩溃目录");
    fs::write(
        crash.join("crash-20260101T000000Z-1-000.txt"),
        "not a nova report\n",
    )
    .expect("写手改文件");
    let error = nova_app::crash::export(dir.path()).expect_err("没有合法报告时必须失败");
    assert!(error.contains("格式不匹配"), "要说清是格式不匹配：{error}");
    assert!(
        !error.contains("没有本地崩溃记录"),
        "不能谎报没有记录：{error}"
    );
    assert!(!crash.join("exports").exists(), "失败时不该留下导出目录");
}

/// 剪枝只认本程序的严格文件名：别的 `crash-*.txt` / `notes.txt` 一根不动。
#[test]
fn prune_ignores_files_that_are_not_nova_reports() {
    if std::env::var(CHILD_ENV).as_deref() == Ok("panic") {
        child_panic();
    }

    let dir = tempfile::tempdir().expect("临时数据目录");
    let crash = crash_dir(dir.path());
    fs::create_dir_all(&crash).expect("建崩溃目录");
    let limit = nova_app::crash::MAX_REPORTS;
    for index in 0..(limit + 5) {
        fs::write(
            crash.join(format!("crash-20200101T000000Z-1-{index:03}.txt")),
            valid_report_body("crates/nova-app/src/lib.rs:1:1"),
        )
        .expect("写旧报告");
    }
    // 前后缀对得上、但不是本程序的严格文件名：不能被删。
    let foreign = crash.join("crash-20200101T000000Z-evil.txt");
    let notes = crash.join("notes.txt");
    fs::write(&foreign, "FOREIGN").expect("写外来文件");
    fs::write(&notes, "NOTES").expect("写 note");

    let output = run_panicking_child(dir.path());
    assert!(!output.status.success(), "子进程应当 panic 后失败退出");

    let strict = report_files(dir.path())
        .into_iter()
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_strict_report_name)
        })
        .count();
    assert_eq!(
        strict, limit,
        "严格命名的报告保留 {limit} 份，实际 {strict}"
    );
    assert!(foreign.exists(), "非严格文件名的 crash-*.txt 不能被删");
    assert!(notes.exists(), "notes.txt 不能被删");
}

/// 崩溃目录里只有符号链接（所有报告都是伪装的）：明确失败。
#[test]
fn export_with_only_symlinks_fails() {
    let dir = tempfile::tempdir().expect("临时数据目录");
    let crash = crash_dir(dir.path());
    fs::create_dir_all(&crash).expect("建崩溃目录");
    let secret = dir.path().join("outside-secret.txt");
    fs::write(&secret, "OUTSIDE-SECRET-CONTENT").expect("写外部文件");
    symlink(&secret, crash.join("crash-20200101T000000Z-9-999.txt")).expect("建符号链接");
    let error = nova_app::crash::export(dir.path()).expect_err("不能把符号链接当报告");
    assert!(
        error.contains("没有"),
        "失败文案要说清没有可导出的报告：{error}"
    );
    let exports = crash.join("exports");
    assert!(
        !exports.exists()
            || fs::read_dir(&exports).is_ok_and(|mut entries| entries.next().is_none()),
        "失败时不该留下导出包"
    );
}

/// 没有报告：明确失败，不留空文件。
#[test]
fn export_without_reports_fails_and_writes_nothing() {
    let dir = tempfile::tempdir().expect("临时数据目录");
    let error = nova_app::crash::export(dir.path()).expect_err("没有报告时必须失败");
    assert!(
        error.contains("没有") && error.contains("崩溃"),
        "失败文案要说清没有崩溃记录：{error}"
    );
    assert!(
        !crash_dir(dir.path()).join("exports").exists(),
        "失败时不该留下导出目录 / 空文件"
    );
}

/// 崩溃目录被换成符号链接：不写、不导出（不能顺着链接写到别处）。
#[test]
fn a_symlinked_crash_directory_is_refused() {
    let dir = tempfile::tempdir().expect("临时数据目录");
    let outside = dir.path().join("outside");
    fs::create_dir_all(&outside).expect("建外部目录");
    symlink(&outside, crash_dir(dir.path())).expect("把崩溃目录做成符号链接");

    let error = nova_app::crash::export(dir.path()).expect_err("不能顺着符号链接导出");
    assert!(
        error.contains("符号链接") || error.contains("不是普通目录"),
        "失败文案要说明目录被换掉了：{error}"
    );
    assert!(
        fs::read_dir(&outside)
            .expect("外部目录可读")
            .next()
            .is_none(),
        "拒绝导出时外部目录里不能多出文件"
    );
}
