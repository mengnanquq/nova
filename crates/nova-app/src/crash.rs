// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 崩溃日志：panic 时本地落盘 + 用户可导出（零遥测）。
//!
//! # 边界（先说不做什么）
//!
//! 这里只挂 **Rust panic hook**。`SIGSEGV` / `SIGBUS` / `SIGKILL` 这类**原生**崩溃
//! 不经过 Rust 运行时：libmpv / GL 驱动里炸掉、被 OOM killer 或 `kill -9` 杀掉时，
//! hook 根本不会跑，Nova 也就不可能写报告。能拿到原生崩溃现场的是操作系统一侧的
//! core dump（`systemd-coredump` + `coredumpctl`、或内核 `core_pattern`），那是发行版
//! 配置，**不是**本应用能安全接管的：core 文件是整段进程内存，里面可能有令牌和媒体
//! 路径，Nova 不会去读、也不会替用户打开它。详见 `docs/privacy.md` 与
//! `docs/debugging.md`。
//!
//! # 报告里只有白名单字段
//!
//! 报告是**给人看的本地诊断**，不是遥测：不联网、不写数据库、不记录 panic payload
//! 的动态内容（panic 文案可能拼进了 URL、凭证或媒体路径），只记编译期常量与固定类别：
//!
//! ```text
//! # Nova 崩溃报告（本地生成，不上传；不含 panic 文案）
//! format=1
//! version=0.1.0
//! time=2026-02-05T12:34:56Z
//! os=linux
//! arch=x86_64
//! thread=other
//! payload=string
//! location=crates/nova-app/src/ui.rs:1234:5
//! ```
//!
//! `thread` 是**固定类别**（`main` / `tokio` / `nova` / `other`），不是线程名：线程名
//! 可能是测试名或任意 token，不能进报告。`location` 只接受本程序的
//! `crates/…:line:col` 形状；形不成这个形状就写 `unknown`。
//!
//! # 文件与权限
//!
//! - 目录 `<数据目录>/crash/`：Unix 上必须是 `0700`。已存在的目录先收紧并**复查**，
//!   收不到 `0700`（不是属主、文件系统忽略权限位等）就拒绝写入 / 导出，不把宽权限当成功；
//!   Windows 没有 POSIX 权限位，私有性由用户数据目录（`%LOCALAPPDATA%`）的 ACL 继承保证；
//! - 报告 `crash-<UTC>-<pid>-<seq>.txt`：Unix `0600`（Windows 继承目录 ACL），
//!   只保留最新 [`MAX_REPORTS`] 份；
//! - 创建文件一律 `create_new`（`O_CREAT | O_EXCL`）：**不覆盖**已有文件，也不会顺着
//!   预先摆好的符号链接写出去；读取用 `O_NOFOLLOW`（`rustix`，无 `unsafe`）；
//! - hook 里没有锁、没有 `unsafe`、没有 `unwrap`：写盘失败就静默放弃，绝不因为
//!   "记录崩溃"再崩一次（也不改原有 stderr 输出，旧 hook 照常链式调用）。
//!
//! # 导出
//!
//! [`export`] **不原样拼接文件**：它只认本程序的严格文件名与固定字段，逐字段校验后
//! 用白名单**重建**输出（不写原文件名、不带正文其他内容）。手改过 / 不是本程序写的
//! 文件整份丢弃；有候选文件但一份都解析不出来时说「格式不匹配」，不谎报「没有记录」。
//! 输出写到 `<数据目录>/crash/exports/`（Unix 同样 `0700` + `0600`，Windows 靠目录 ACL；
//! `create_new`、最多 [`MAX_BUNDLE_BYTES`]、只留最新 [`MAX_EXPORTS`] 份）。设置页的「导出崩溃日志」
//! 按钮走这条路径，成功后显示**完整绝对路径**；失败只显示原因。

use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::panic::{self, PanicHookInfo};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::fs_guard;

/// 数据目录下的崩溃目录名。
pub const CRASH_DIR_NAME: &str = "crash";
/// 导出子目录名（`<数据目录>/crash/exports/`）。
pub const EXPORT_DIR_NAME: &str = "exports";

/// 没有可导出报告时的文案（崩溃目录不存在 / 里没有任何本程序的报告）。
pub const NO_REPORTS: &str = "没有本地崩溃记录可导出：nova 没有在本机写过崩溃报告。";
/// 有候选文件、但全都不是本程序的固定格式（手改 / 别的程序写的）。
const NO_VALID_REPORTS: &str = "本地崩溃日志格式不匹配（文件可能被手工修改），未导出任何内容。";
/// 读目录 / 读报告被拒绝。
const PERMISSION_DENIED: &str = "没有权限读取崩溃日志目录，未导出任何内容。";
/// 目录收不到 `0700`（只有 Unix 会做这项检查）。
#[cfg(unix)]
const DIR_NOT_PRIVATE: &str = "崩溃日志目录无法确保仅本人可访问（0700），已拒绝继续。";
/// 其它 I/O 失败（不带路径：报告与文案都不带本机路径）。
const IO_FAILED: &str = "读写崩溃日志失败（I/O 错误），未导出任何内容。";

/// 报告首行（解析时逐字比对；不是这个格式的一律不认）。
const REPORT_HEADER: &str = "# Nova 崩溃报告（本地生成，不上传；不含 panic 文案）";
/// 报告文件名前缀 / 后缀。
const REPORT_PREFIX: &str = "crash-";
const REPORT_SUFFIX: &str = ".txt";
/// 导出包文件名前缀 / 后缀。
const EXPORT_PREFIX: &str = "nova-crash-";
const EXPORT_SUFFIX: &str = ".txt";

/// 本地最多保留多少份 panic 报告（旧的先删）。
pub const MAX_REPORTS: usize = 20;
/// 导出目录最多保留多少份导出包（旧的先删）。
pub const MAX_EXPORTS: usize = 10;
/// 单份报告读入导出包时的上限（报告本身只有几百字节；这是防手改 / 异常文件的栅栏）。
const MAX_REPORT_BYTES: usize = 64 * 1024;
/// 单次导出包的字节上限。
pub const MAX_BUNDLE_BYTES: usize = 1024 * 1024;
/// 同名冲突时最多试几个序号（时间戳到秒 + pid，实际不会撞）。
const MAX_NAME_ATTEMPTS: u32 = 8;
/// `location` 里源文件路径的长度上限。
const MAX_SOURCE_FILE: usize = 120;

/// 一次导出的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportOutcome {
    /// 导出文件的路径（由调用方给的数据目录决定，设置页原样显示）。
    pub path: PathBuf,
    /// 实际写进导出包的报告份数。
    pub reports: usize,
}

/// 安装 hook 时的崩溃目录（`OnceLock`：进程内只装一次）。
static CRASH_DIR: OnceLock<PathBuf> = OnceLock::new();

/// panic hook 的签名（`std::panic::set_hook` 收的那种）。
type PanicHook = Box<dyn Fn(&PanicHookInfo<'_>) + Send + Sync + 'static>;

/// 安装前的旧 hook（默认 hook 或测试框架的 hook），落盘后照常调用。
static PREVIOUS_HOOK: OnceLock<PanicHook> = OnceLock::new();
/// hook 重入栅栏：正在写报告时再进 hook（理论上不会）就直接返回，不用锁。
static IN_HOOK: AtomicBool = AtomicBool::new(false);

/// `<数据目录>/crash`。
#[must_use]
pub fn crash_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(CRASH_DIR_NAME)
}

/// 按进程环境（`NOVA_DATA_DIR` / 平台数据目录变量）装 hook。
///
/// 数据目录都解析不出来时返回 `None`（调用方打一条 warn），不猜路径、不写 `/tmp`。
/// 已经装过时也返回 `None`（不重复链式调用旧 hook）。
pub fn install_from_env() -> Option<PathBuf> {
    let data_dir = crate::env::data_dir_from_process().ok()?;
    install(&data_dir)
}

/// 在 `data_dir` 下落盘崩溃报告；返回崩溃目录。
///
/// 目录建不出来 / Unix 上收不到 `0700`（只读、属主不同、父路径是符号链接等）时返回 `None`
/// 且**不装 hook**：宁可没有崩溃日志，也不要每次 panic 都去撞一个不安全的路径。
pub fn install(data_dir: &Path) -> Option<PathBuf> {
    let dir = crash_dir(data_dir);
    if create_private_dir(&dir).is_err() {
        return None;
    }
    // 先占位：第二个调用者直接退出（`set` 失败 = 已经装过）。
    CRASH_DIR.set(dir.clone()).ok()?;
    let previous = panic::take_hook();
    if PREVIOUS_HOOK.set(previous).is_err() {
        return None;
    }
    panic::set_hook(Box::new(hook));
    Some(dir)
}

/// 真正的 hook：写一份报告，再把控制权交回旧 hook（stderr 输出照旧）。
///
/// 这里**不能** panic、不能等锁：`format!` 之外不做可能失败的操作，所有 I/O 结果
/// 都丢掉；旧 hook 失败同理（它自己的行为与装 hook 前一致）。
fn hook(info: &PanicHookInfo<'_>) {
    if IN_HOOK.swap(true, Ordering::SeqCst) {
        return;
    }
    if let Some(dir) = CRASH_DIR.get() {
        write_report(dir, info);
    }
    IN_HOOK.store(false, Ordering::SeqCst);
    if let Some(previous) = PREVIOUS_HOOK.get() {
        previous(info);
    }
}

/// 报告正文（纯函数式拼装：字段全是白名单里的常量 / 固定类别）。
fn report_text(info: &PanicHookInfo<'_>, iso_time: &str) -> String {
    let (file, line, column) = match info.location() {
        Some(location) => (
            sanitize_source_file(location.file()),
            location.line(),
            location.column(),
        ),
        None => ("unknown".to_owned(), 0, 0),
    };
    let location = if file == "unknown" {
        "unknown".to_owned()
    } else {
        format!("{file}:{line}:{column}")
    };
    let location = if valid_location(&location) {
        location
    } else {
        "unknown".to_owned()
    };
    format!(
        "{REPORT_HEADER}\n\
         format=1\n\
         version={}\n\
         time={iso_time}\n\
         os={}\n\
         arch={}\n\
         thread={}\n\
         payload={}\n\
         location={location}\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        thread_category(std::thread::current().name()),
        payload_kind(info.payload()),
    )
}

/// 线程**类别**（固定值，永不记录线程名本身）。
///
/// tokio worker / Nova 自己的线程都记成大类：线程名可能带测试名甚至用户数据。
fn thread_category(name: Option<&str>) -> &'static str {
    let Some(name) = name.filter(|name| !name.is_empty()) else {
        return "other";
    };
    if name == "main" {
        "main"
    } else if name.starts_with("tokio") {
        "tokio"
    } else if name.starts_with("nova-") {
        "nova"
    } else {
        "other"
    }
}

/// payload 的**类型**（永不记录内容）：`string` = `&str` / `String`，其余 `other`。
fn payload_kind(payload: &(dyn std::any::Any + Send)) -> &'static str {
    if payload.is::<&'static str>() || payload.is::<String>() {
        "string"
    } else {
        "other"
    }
}

/// 源码位置只留 `crates/…` 之后的相对路径（编译期常量；兜底取文件名）。
///
/// 不这么做的话，`--remap-path-prefix` 之外的构建可能把构建机的绝对路径写进报告，
/// 与「报告不带本机路径」的承诺冲突。
fn sanitize_source_file(file: &str) -> String {
    let normalized = file.replace('\\', "/");
    let relative = normalized.find("crates/").map_or_else(
        || normalized.rsplit('/').next().unwrap_or("unknown"),
        |at| &normalized[at..],
    );
    let cleaned: String = relative
        .chars()
        .filter(|ch| ch.is_ascii_graphic())
        .take(MAX_SOURCE_FILE)
        .collect();
    if cleaned.is_empty() {
        "unknown".to_owned()
    } else {
        cleaned
    }
}

/// `location` 的合法形状：`unknown` 或 `crates/…:line:col`（字符集受限、不许 `..`）。
fn valid_location(value: &str) -> bool {
    if value == "unknown" {
        return true;
    }
    let mut parts = value.rsplitn(3, ':');
    let (Some(column), Some(line), Some(file)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let numeric = |raw: &str| {
        !raw.is_empty() && raw.len() <= 7 && raw.bytes().all(|byte| byte.is_ascii_digit())
    };
    numeric(column)
        && numeric(line)
        && file.len() <= MAX_SOURCE_FILE
        && file.starts_with("crates/")
        && !file.contains("..")
        && file
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'_' | b'.' | b'-'))
}

/// 应用版本：发布版本号形状的短 token。
fn valid_version(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'-'))
}

/// `time`：秒级 UTC（`YYYY-MM-DDTHH:MM:SSZ`），逐位校验。
fn valid_time(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 20 {
        return false;
    }
    let digits = |range: std::ops::Range<usize>| bytes[range].iter().all(u8::is_ascii_digit);
    let two = |at: usize| (bytes[at] - b'0') * 10 + (bytes[at + 1] - b'0');
    digits(0..4)
        && bytes[4] == b'-'
        && digits(5..7)
        && bytes[7] == b'-'
        && digits(8..10)
        && bytes[10] == b'T'
        && digits(11..13)
        && bytes[13] == b':'
        && digits(14..16)
        && bytes[16] == b':'
        && digits(17..19)
        && bytes[19] == b'Z'
        && (1..=12).contains(&two(5))
        && (1..=31).contains(&two(8))
        && two(11) <= 23
        && two(14) <= 59
        && two(17) <= 59
}

/// `os`：`std::env::consts::OS` 的已知取值。
fn valid_os(value: &str) -> bool {
    matches!(
        value,
        "linux"
            | "macos"
            | "windows"
            | "freebsd"
            | "netbsd"
            | "openbsd"
            | "dragonfly"
            | "android"
            | "ios"
            | "solaris"
            | "illumos"
            | "haiku"
            | "fuchsia"
    )
}

/// `arch`：`std::env::consts::ARCH` 的字符集（小写字母 / 数字 / `_`）。
fn valid_arch(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 16
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

/// 线程类别 → 固定字符串（解析磁盘文件时用）。
fn thread_category_value(value: &str) -> Option<&'static str> {
    match value {
        "main" => Some("main"),
        "tokio" => Some("tokio"),
        "nova" => Some("nova"),
        "other" => Some("other"),
        _ => None,
    }
}

/// payload 类型 → 固定字符串。
fn payload_value(value: &str) -> Option<&'static str> {
    match value {
        "string" => Some("string"),
        "other" => Some("other"),
        _ => None,
    }
}

/// 一份**校验过**的报告（导出只写这些字段，正文概不原样照抄）。
#[derive(Debug, PartialEq, Eq)]
struct Report {
    version: String,
    time: String,
    os: String,
    arch: String,
    thread: &'static str,
    payload: &'static str,
    location: String,
}

/// 严格解析本程序的报告：首行逐字相同、字段顺序固定、值都在白名单形状里，
/// 不允许任何多余行（夹带内容整份丢弃）。
fn parse_report(text: &str) -> Option<Report> {
    let mut lines = text.lines();
    if lines.next()? != REPORT_HEADER {
        return None;
    }
    if field(lines.next()?, "format")? != "1" {
        return None;
    }
    let version = field(lines.next()?, "version")?;
    if !valid_version(version) {
        return None;
    }
    let time = field(lines.next()?, "time")?;
    if !valid_time(time) {
        return None;
    }
    let os = field(lines.next()?, "os")?;
    if !valid_os(os) {
        return None;
    }
    let arch = field(lines.next()?, "arch")?;
    if !valid_arch(arch) {
        return None;
    }
    let thread = thread_category_value(field(lines.next()?, "thread")?)?;
    let payload = payload_value(field(lines.next()?, "payload")?)?;
    let location = field(lines.next()?, "location")?;
    if !valid_location(location) {
        return None;
    }
    if lines.next().is_some() {
        return None;
    }
    Some(Report {
        version: version.to_owned(),
        time: time.to_owned(),
        os: os.to_owned(),
        arch: arch.to_owned(),
        thread,
        payload,
        location: location.to_owned(),
    })
}

/// `key=value` 行（键必须完全一致）。
fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.strip_prefix(key)?.strip_prefix('=')
}

/// 用白名单字段重建一条报告（不写原文件名 / 不写正文）。
fn render_report(report: &Report) -> String {
    format!(
        "===== report =====\n\
         format=1\n\
         version={}\n\
         time={}\n\
         os={}\n\
         arch={}\n\
         thread={}\n\
         payload={}\n\
         location={}\n\n",
        report.version,
        report.time,
        report.os,
        report.arch,
        report.thread,
        report.payload,
        report.location,
    )
}

/// 写一份报告（失败静默），然后按 [`MAX_REPORTS`] 修剪。
fn write_report(dir: &Path, info: &PanicHookInfo<'_>) {
    if create_private_dir(dir).is_err() {
        return;
    }
    let (iso_time, stamp) = utc_now();
    let body = report_text(info, &iso_time);
    let pid = std::process::id();
    for seq in 0..MAX_NAME_ATTEMPTS {
        let path = dir.join(format!(
            "{REPORT_PREFIX}{stamp}-{pid}-{seq:03}{REPORT_SUFFIX}"
        ));
        match create_private_file(&path) {
            Ok(mut file) => {
                let _ = file.write_all(body.as_bytes());
                let _ = file.flush();
                break;
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(_) => return,
        }
    }
    if let Ok(files) = report_files(dir) {
        remove_oldest(&files, MAX_REPORTS);
    }
}

/// 把现存报告**重建**成一个文本包（设置页按钮用）。
///
/// 只认本程序的严格文件名与固定字段；手改 / 别的程序写的文件整份丢弃。输出同样是
/// 私有目录 / 文件、`create_new`、只留最新 [`MAX_EXPORTS`] 份。
pub fn export(data_dir: &Path) -> Result<ExportOutcome, String> {
    let dir = crash_dir(data_dir);
    match fs::symlink_metadata(&dir) {
        Ok(meta) if meta.file_type().is_symlink() || fs_guard::is_reparse_point(&meta) => {
            return Err("崩溃日志目录不是普通目录（符号链接 / 重解析点），拒绝导出。".to_owned());
        }
        Ok(meta) if !meta.is_dir() => {
            return Err("崩溃日志目录不是普通目录，拒绝导出。".to_owned());
        }
        // 已存在：Unix 上必须收紧到 0700 并复查，收不到就拒绝继续。
        Ok(_) => create_private_dir(&dir)?,
        Err(error) => return Err(export_error(error.kind())),
    }
    let reports = report_files(&dir).map_err(|error| export_error(error.kind()))?;
    if reports.is_empty() {
        return Err(NO_REPORTS.to_owned());
    }

    // 先逐份严格解析并按白名单重建；手改内容在这里被丢掉（包括原文件名与多余行）。
    let mut sections = Vec::new();
    let newest = reports.len().saturating_sub(MAX_REPORTS);
    for path in reports.iter().skip(newest) {
        let text = match read_capped(path, MAX_REPORT_BYTES) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(export_error(error.kind())),
        };
        if let Some(report) = parse_report(&text) {
            sections.push(render_report(&report));
        }
    }
    if sections.is_empty() {
        return Err(NO_VALID_REPORTS.to_owned());
    }

    let exports = dir.join(EXPORT_DIR_NAME);
    create_private_dir(&exports)?;

    let (iso_time, stamp) = utc_now();
    // 头部预留一点余量，保证头部 + 正文不越过上限。
    let mut body = String::new();
    let mut included = 0usize;
    for section in sections {
        if body.len() + section.len() > MAX_BUNDLE_BYTES.saturating_sub(256) {
            break;
        }
        body.push_str(&section);
        included += 1;
    }
    let bundle = format!(
        "# Nova 崩溃日志导出（本地生成，未上传；字段按白名单重建）\n\
         # format=1\n\
         # version={}\n\
         # time={iso_time}\n\
         # reports={included}\n\n{body}",
        env!("CARGO_PKG_VERSION"),
    );

    let pid = std::process::id();
    for seq in 0..MAX_NAME_ATTEMPTS {
        let path = exports.join(format!(
            "{EXPORT_PREFIX}{stamp}-{pid}-{seq:03}{EXPORT_SUFFIX}"
        ));
        match create_private_file(&path) {
            Ok(mut file) => {
                if file.write_all(bundle.as_bytes()).is_err() || file.flush().is_err() {
                    let _ = fs::remove_file(&path);
                    return Err(IO_FAILED.to_owned());
                }
                remove_oldest(&export_files(&exports), MAX_EXPORTS);
                return Ok(ExportOutcome {
                    path,
                    reports: included,
                });
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(export_error(error.kind())),
        }
    }
    Err("无法创建导出文件（同名文件太多，请稍后重试）。".to_owned())
}

/// I/O 错误 → 用户可读文案（**不含路径**）。区分 "没记录" 与 "没权限"。
fn export_error(kind: ErrorKind) -> String {
    match kind {
        ErrorKind::NotFound => NO_REPORTS.to_owned(),
        ErrorKind::PermissionDenied => PERMISSION_DENIED.to_owned(),
        _ => IO_FAILED.to_owned(),
    }
}

/// 严格报告文件名：`crash-<UTC 16 位>-<pid>-<3 位序号>.txt`。
fn is_report_name(name: &str) -> bool {
    name.strip_prefix(REPORT_PREFIX)
        .and_then(|rest| rest.strip_suffix(REPORT_SUFFIX))
        .is_some_and(valid_name_suffix)
}

/// 严格导出包文件名：`nova-crash-<UTC 16 位>-<pid>-<3 位序号>.txt`。
fn is_export_name(name: &str) -> bool {
    name.strip_prefix(EXPORT_PREFIX)
        .and_then(|rest| rest.strip_suffix(EXPORT_SUFFIX))
        .is_some_and(valid_name_suffix)
}

/// `<UTC>-<pid>-<3 位序号>`（时间戳里有 `T` / `Z`，不含 `-`）。
fn valid_name_suffix(rest: &str) -> bool {
    let mut parts = rest.split('-');
    let (Some(stamp), Some(pid), Some(seq), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    is_stamp(stamp)
        && !pid.is_empty()
        && pid.len() <= 10
        && pid.bytes().all(|byte| byte.is_ascii_digit())
        && seq.len() == 3
        && seq.bytes().all(|byte| byte.is_ascii_digit())
}

/// `YYYYMMDDTHHMMSSZ`（逐位校验）。
fn is_stamp(stamp: &str) -> bool {
    let bytes = stamp.as_bytes();
    bytes.len() == 16
        && bytes[8] == b'T'
        && bytes[15] == b'Z'
        && bytes
            .iter()
            .enumerate()
            .all(|(at, byte)| matches!(at, 8 | 15) || byte.is_ascii_digit())
}

/// 崩溃目录里的严格报告文件（名字升序 = 时间升序，只认普通文件）。
fn report_files(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if is_report_name(name) && is_regular_file(&path) {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// 导出目录里的严格导出包（修剪用，尽力而为）。
fn export_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if is_export_name(name) && is_regular_file(&path) {
            files.push(path);
        }
    }
    files.sort();
    files
}

/// 只认普通文件：符号链接 / 目录 / 设备文件一律不读、不导出。
fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.file_type().is_file() && !fs_guard::is_reparse_point(&meta))
}

/// 只保留最新的 `keep` 份（升序删前面的）；删不掉的留在原地，不报错。
fn remove_oldest(files: &[PathBuf], keep: usize) {
    let remove = files.len().saturating_sub(keep);
    for path in files.iter().take(remove) {
        let _ = fs::remove_file(path);
    }
}

/// 读最多 `limit` 字节并当 UTF-8 文本返回；读不到 / 不是文本就返回错误。
fn read_capped(path: &Path, limit: usize) -> io::Result<String> {
    let file = open_no_follow(path)?;
    let mut text = String::new();
    file.take(limit as u64).read_to_string(&mut text)?;
    Ok(text)
}

/// 只读打开且**不跟随符号链接**（`O_NOFOLLOW`；`rustix` 是安全 crate，这里不写 `unsafe`）。
#[cfg(unix)]
fn open_no_follow(path: &Path) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags, open};
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| io::Error::from_raw_os_error(error.raw_os_error()))?;
    Ok(File::from(fd))
}

/// Windows 没有 `O_NOFOLLOW`：用 `FILE_FLAG_OPEN_REPARSE_POINT` 打开重解析点本身
/// （绝不跟随），再对句柄 metadata 复查属性，失败就关掉。
///
/// 打开前先看一次 `symlink_metadata` 只是 fail-fast；真正的保证在“打开时不跟随 +
/// 句柄复查”这一步。个人数据目录里（`%LOCALAPPDATA%\nova\crash`）这里不提供 ACL
/// 之外的隔离。
#[cfg(not(unix))]
fn open_no_follow(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() || fs_guard::is_reparse_point(&meta) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "不是普通文件"));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || fs_guard::is_reparse_point(&meta) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "不是普通文件"));
    }
    Ok(file)
}

/// 建私有目录：Unix 上**确认**是 `0700`（已有目录先收紧再复查，收不到就拒绝继续）；
/// Windows 依赖用户数据目录的 ACL 继承（见 [`tighten_dir`]）。
fn create_private_dir(dir: &Path) -> Result<(), String> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_symlink() || fs_guard::is_reparse_point(&meta) => {
            Err("崩溃日志目录是符号链接 / 重解析点，拒绝写入。".to_owned())
        }
        Ok(meta) if !meta.is_dir() => Err("崩溃日志路径不是目录，拒绝写入。".to_owned()),
        Ok(_) => tighten_dir(dir),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            make_private_dir(dir).map_err(|_| IO_FAILED.to_owned())?;
            tighten_dir(dir)
        }
        Err(_) => Err(IO_FAILED.to_owned()),
    }
}

#[cfg(unix)]
fn make_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(dir)
}

#[cfg(not(unix))]
fn make_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)
}

/// 收紧到 `0700` 并复查；`set_permissions` 静默无效（某些文件系统 / ACL）也会在这里露出来。
#[cfg(unix)]
fn tighten_dir(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        .map_err(|_| DIR_NOT_PRIVATE.to_owned())?;
    let mode = fs::metadata(dir)
        .map_err(|_| DIR_NOT_PRIVATE.to_owned())?
        .permissions()
        .mode()
        & 0o777;
    if mode != 0o700 {
        return Err(DIR_NOT_PRIVATE.to_owned());
    }
    Ok(())
}

/// Windows 没有 POSIX 权限位：私有性由 `%LOCALAPPDATA%` 的用户 ACL 继承保证。
///
/// 这里**不**假装设过 `0700`；建目录前已经拒绝符号链接 / 非目录，
/// 如果用户把 `NOVA_DATA_DIR` 指到共享目录，那是用户自己的选择（文档已写明）。
#[cfg(not(unix))]
fn tighten_dir(_dir: &Path) -> Result<(), String> {
    Ok(())
}

/// `create_new` + `0600`：不覆盖、不跟随符号链接（`O_CREAT | O_EXCL`）；
/// Windows 上没有 `0600`，新文件继承私有目录的 ACL，且同样不覆盖已有文件。
fn create_private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// 当前 UTC 时间：`(RFC3339 秒级, 文件名戳)`。
fn utc_now() -> (String, String) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    utc_from_unix(secs)
}

/// 把 Unix 秒转成 `(YYYY-MM-DDTHH:MM:SSZ, YYYYMMDDTHHMMSSZ)`（纯函数，直接单测）。
fn utc_from_unix(secs: u64) -> (String, String) {
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let (hour, minute, second) = (rem / 3_600, (rem % 3_600) / 60, rem % 60);
    let (year, month, day) = civil_from_days(days);
    (
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"),
        format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z"),
    )
}

/// 1970-01-01 起的天数 → `(年, 月, 日)`（Howard Hinnant 的 civil_from_days）。
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_seconds_format_as_utc() {
        assert_eq!(
            utc_from_unix(0),
            (
                "1970-01-01T00:00:00Z".to_owned(),
                "19700101T000000Z".to_owned()
            )
        );
        // 2024-02-29T12:34:56Z（闰日）。
        assert_eq!(
            utc_from_unix(1_709_210_096),
            (
                "2024-02-29T12:34:56Z".to_owned(),
                "20240229T123456Z".to_owned()
            )
        );
    }

    /// 线程名只映射到固定类别：任意 token / 测试名 / 用户名都只能得到 `other`。
    #[test]
    fn thread_names_map_to_fixed_categories() {
        assert_eq!(thread_category(Some("main")), "main");
        assert_eq!(thread_category(Some("tokio-runtime-worker")), "tokio");
        assert_eq!(thread_category(Some("nova-net")), "nova");
        assert_eq!(thread_category(Some("nova-mpv")), "nova");
        assert_eq!(thread_category(Some("workers")), "other");
        assert_eq!(thread_category(Some("/home/someone")), "other");
        assert_eq!(thread_category(Some("有中文")), "other");
        assert_eq!(thread_category(Some(&"x".repeat(80))), "other");
        assert_eq!(thread_category(None), "other");
        assert_eq!(thread_category(Some("")), "other");
    }

    /// 文件名校验只认本程序的严格形状（前后缀对得上不算）。
    #[test]
    fn file_names_must_match_the_exact_shape() {
        assert!(is_report_name("crash-20260101T000000Z-1234-000.txt"));
        assert!(is_export_name("nova-crash-20260101T000000Z-1234-000.txt"));
        for bad in [
            "crash-20260101T000000Z-evil.txt",
            "crash-20260101T000000Z-1234-0000.txt",
            "crash-20260101T00000Z-1234-000.txt",
            "crash-20260101T000000Z-1234-000.log",
            "crash-20260101T000000Z-12345678901-000.txt",
            "crash-20260101T000000Z-1234-00.txt",
            "nova-crash-20260101T000000Z-1234-000.txt",
        ] {
            assert!(!is_report_name(bad), "{bad} 不该被认成报告");
        }
        assert!(!is_export_name("crash-20260101T000000Z-1234-000.txt"));
    }

    /// 本程序写出来的报告形状（解析 / 重建的基准）。
    fn sample_report() -> String {
        format!(
            "{REPORT_HEADER}\nformat=1\nversion={}\ntime=2026-01-01T00:00:00Z\n\
             os=linux\narch=x86_64\nthread=other\npayload=string\n\
             location=crates/nova-app/src/crash.rs:0:0\n",
            env!("CARGO_PKG_VERSION"),
        )
    }

    /// 解析只接受本程序的固定格式：多一行、URL 版 location、任意线程名都不认。
    #[test]
    fn parse_report_is_strict() {
        let valid = sample_report();
        let report = parse_report(&valid).expect("本程序自己写的报告必须能解析");
        assert_eq!(report.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(report.location, "crates/nova-app/src/crash.rs:0:0");
        // 重建只写白名单字段（不照抄原文）。
        let rebuilt = render_report(&report);
        assert!(rebuilt.starts_with("===== report =====\nformat=1\n"));
        assert!(rebuilt.contains("thread=other"));
        assert!(!rebuilt.contains(REPORT_HEADER));

        // 首行不同 / 多余行 / URL 当 location / 任意线程名 / 错时间：整份丢弃。
        let cases = [
            valid.replacen(REPORT_HEADER, "not a report", 1),
            format!("{valid}leak=SENTINEL\n"),
            valid.replace(
                "location=crates/nova-app/src/crash.rs:0:0",
                "location=https://example.invalid/leak:1:1",
            ),
            valid.replace("thread=other", "thread=alice-laptop"),
            valid.replace("time=2026-01-01T00:00:00Z", "time=2026-01-01 00:00:00Z"),
            valid.replace("format=1", "format=2"),
        ];
        for case in cases {
            assert_eq!(parse_report(&case), None, "不该接受这份内容：{case}");
        }
    }

    /// 「没记录」与「没权限」文案不同：UI 不能把权限问题说成没有记录。
    #[test]
    fn export_errors_tell_not_found_from_permission() {
        assert_eq!(export_error(ErrorKind::NotFound), NO_REPORTS);
        assert_eq!(export_error(ErrorKind::PermissionDenied), PERMISSION_DENIED);
        let other = export_error(ErrorKind::InvalidData);
        assert!(!other.contains("没有本地崩溃记录"), "{other}");
        assert!(!other.contains("权限"), "{other}");
        assert!(!NO_VALID_REPORTS.contains("没有本地崩溃记录"));
    }

    /// 已有的宽权限目录也要收紧（上一版 / 手工建出来的 0755 不能继续用）。
    #[cfg(unix)]
    #[test]
    fn private_dir_tightens_existing_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("临时目录");
        let crash = crash_dir(dir.path());
        fs::create_dir_all(&crash).expect("建目录");
        fs::set_permissions(&crash, fs::Permissions::from_mode(0o755)).expect("放宽权限");
        create_private_dir(&crash).expect("收紧权限");
        assert_eq!(
            fs::metadata(&crash).expect("目录可读").permissions().mode() & 0o777,
            0o700
        );
        // 不存在的路径：建不出来 / 复查失败必须报错，不能假装成功。
        let missing_parent = dir.path().join("nope").join("crash");
        assert!(
            create_private_dir(&missing_parent).is_ok(),
            "递归建目录应当成功"
        );
        assert_eq!(
            fs::metadata(&missing_parent)
                .expect("目录可读")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }

    /// 符号链接目录不能当崩溃目录（Unix 对应 Windows 的“重解析点必须 fail closed”）。
    #[cfg(unix)]
    #[test]
    fn private_dir_rejects_symlinked_directory() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("临时目录");
        let target = dir.path().join("real-crash");
        fs::create_dir(&target).expect("建目标目录");
        let link = dir.path().join("crash-link");
        symlink(&target, &link).expect("建符号链接");
        assert!(
            create_private_dir(&link).is_err(),
            "符号链接目录必须被拒绝，不能顺着链接建/收紧"
        );
    }

    /// 报告读取只认普通文件：指向普通文件的符号链接也不能被导出。
    #[cfg(unix)]
    #[test]
    fn regular_file_check_rejects_symlinked_file() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("临时目录");
        let real = dir.path().join("crash-20260101T000000Z-1-000.txt");
        fs::write(&real, "format=1\n").expect("写文件");
        let link = dir.path().join("crash-link.txt");
        symlink(&real, &link).expect("建符号链接");
        assert!(is_regular_file(&real));
        assert!(!is_regular_file(&link), "符号链接不能被当成普通文件");
    }

    #[test]
    fn payload_kind_is_a_type_name_not_the_payload() {
        assert_eq!(payload_kind(&"secret-payload"), "string");
        assert_eq!(payload_kind(&"secret-payload".to_owned()), "string");
        assert_eq!(payload_kind(&42u8), "other");
    }

    #[test]
    fn source_files_drop_build_machine_prefixes() {
        assert_eq!(
            sanitize_source_file("/home/someone/nova/crates/nova-app/src/ui.rs"),
            "crates/nova-app/src/ui.rs"
        );
        assert_eq!(sanitize_source_file("src/main.rs"), "main.rs");
        assert_eq!(sanitize_source_file(""), "unknown");
        // 兜底文件名不构成 `crates/…:line:col`：写报告时降级成 unknown。
        assert!(!valid_location(&format!(
            "{}:1:1",
            sanitize_source_file("src/main.rs")
        )));
    }
}
