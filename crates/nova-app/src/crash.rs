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
//! 的动态内容（panic 文案可能拼进了 URL、凭证或媒体路径），只记编译期常量与类型：
//!
//! ```text
//! format=1
//! version=0.1.0
//! time=2026-02-05T12:34:56Z
//! os=linux
//! arch=x86_64
//! thread=main
//! payload=string
//! location=crates/nova-app/src/ui.rs:1234:5
//! ```
//!
//! 线程名会过滤成 `[A-Za-z0-9_-]`（超长 / 含别的字符就记 `other`），源码位置取
//! `crates/` 之后的相对路径（编译期常量，不带构建机目录）。
//!
//! # 文件与权限
//!
//! - 目录 `<数据目录>/crash/`：`0700`；报告 `crash-<UTC>-<pid>-<seq>.txt`：`0600`；
//! - 只保留最新 [`MAX_REPORTS`] 份报告（按文件名里的 UTC 时间排序，旧的先删）；
//! - 创建文件一律 `create_new`（`O_CREAT | O_EXCL`）：**不覆盖**已有文件，也不会
//!   顺着预先摆好的符号链接写出去；崩溃目录本身是符号链接 / 不是目录时直接放弃；
//! - hook 里没有锁、没有 `unsafe`、没有 `unwrap`：写盘失败就静默放弃，绝不因为
//!   "记录崩溃"再崩一次（也不改原有 stderr 输出，旧 hook 照常链式调用）。
//!
//! # 导出
//!
//! [`export`] 把现存报告拼成一个文本文件写到 `<数据目录>/crash/exports/`
//! （同样是 `0700` 目录 + `0600` 文件、`create_new`、只读普通文件、最多
//! [`MAX_BUNDLE_BYTES`]）。设置页的「导出崩溃日志」按钮走这条路径，成功后显示
//! **完整绝对路径**；失败只显示原因，不伪造路径。

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::panic::{self, PanicHookInfo};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// 数据目录下的崩溃目录名。
pub const CRASH_DIR_NAME: &str = "crash";
/// 导出子目录名（`<数据目录>/crash/exports/`）。
pub const EXPORT_DIR_NAME: &str = "exports";
/// 报告文件名前缀 / 后缀（导出只认这个形状）。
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

/// 没有可导出报告时的文案（设置页原样显示）。
pub const NO_REPORTS: &str = "没有本地崩溃记录可导出：nova 没有在本机写过崩溃报告。";

/// 一次导出的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportOutcome {
    /// 导出文件的绝对 / 相对路径（由调用方给的数据目录决定，设置页原样显示）。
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

/// 按进程环境（`NOVA_DATA_DIR` / `XDG_DATA_HOME` / `HOME`）装 hook。
///
/// 数据目录都解析不出来时返回 `None`（调用方打一条 warn），不猜路径、不写 `/tmp`。
/// 已经装过时也返回 `None`（不重复链式调用旧 hook）。
pub fn install_from_env() -> Option<PathBuf> {
    let data_dir = crate::env::resolve_data_dir(
        std::env::var("NOVA_DATA_DIR").ok().as_deref(),
        std::env::var("XDG_DATA_HOME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
    )
    .ok()?;
    install(&data_dir)
}

/// 在 `data_dir` 下落盘崩溃报告；返回崩溃目录。
///
/// 目录建不出来（只读、父路径是符号链接等）时返回 `None` 且**不装 hook**：宁可
/// 没有崩溃日志，也不要每次 panic 都去撞一个写不进去的路径。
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

/// 报告正文（纯函数式拼装：字段全是白名单里的常量 / 类型名）。
fn report_text(info: &PanicHookInfo<'_>, iso_time: &str) -> String {
    let (file, line, column) = match info.location() {
        Some(location) => (
            sanitize_source_file(location.file()),
            location.line(),
            location.column(),
        ),
        None => ("unknown".to_owned(), 0, 0),
    };
    format!(
        "# Nova 崩溃报告（本地生成，不上传；不含 panic 文案）\n\
         format=1\n\
         version={}\n\
         time={iso_time}\n\
         os={}\n\
         arch={}\n\
         thread={}\n\
         payload={}\n\
         location={file}:{line}:{column}\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        sanitize_thread_name(std::thread::current().name()),
        payload_kind(info.payload()),
    )
}

/// payload 的**类型**（永不记录内容）：`string` = `&str` / `String`，其余 `other`。
fn payload_kind(payload: &(dyn std::any::Any + Send)) -> &'static str {
    if payload.is::<&'static str>() || payload.is::<String>() {
        "string"
    } else {
        "other"
    }
}

/// 线程名白名单：短、只含 `[A-Za-z0-9_-]`，否则统一记 `other`。
fn sanitize_thread_name(name: Option<&str>) -> String {
    const MAX_THREAD_NAME: usize = 64;
    let Some(name) = name.filter(|name| !name.is_empty() && name.len() <= MAX_THREAD_NAME) else {
        return "other".to_owned();
    };
    if name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        name.to_owned()
    } else {
        "other".to_owned()
    }
}

/// 源码位置只留 `crates/…` 之后的相对路径（编译期常量；兜底取文件名）。
///
/// 不这么做的话，`--remap-path-prefix` 之外的构建可能把构建机的绝对路径写进报告，
/// 与「报告不带本机路径」的承诺冲突。
fn sanitize_source_file(file: &str) -> String {
    const MAX_SOURCE_FILE: usize = 120;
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
    prune(dir, REPORT_PREFIX, REPORT_SUFFIX, MAX_REPORTS);
}

/// 把现存报告导出成一个文本包（设置页按钮用）。
///
/// 限制与落盘一致：私有目录 / 文件、`create_new`、只读普通文件（符号链接一律跳过）、
/// 单包 [`MAX_BUNDLE_BYTES`]；导出目录只留最新 [`MAX_EXPORTS`] 份。
pub fn export(data_dir: &Path) -> Result<ExportOutcome, String> {
    let dir = crash_dir(data_dir);
    match fs::symlink_metadata(&dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err("崩溃日志目录不是普通目录（符号链接），拒绝导出。".to_owned());
        }
        Ok(meta) if !meta.is_dir() => {
            return Err("崩溃日志目录不是普通目录，拒绝导出。".to_owned());
        }
        // 已存在：顺手收紧到 0700（手工建 / 旧版本留下的宽权限不继续用）。
        Ok(_) => create_private_dir(&dir)?,
        // 没有崩溃目录 = 没发生过 panic（hook 装好时就会建目录）。
        Err(_) => return Err(NO_REPORTS.to_owned()),
    }
    let mut reports = report_files(&dir);
    if reports.is_empty() {
        return Err(NO_REPORTS.to_owned());
    }
    if reports.len() > MAX_REPORTS {
        reports = reports.split_off(reports.len() - MAX_REPORTS);
    }

    let exports = dir.join(EXPORT_DIR_NAME);
    create_private_dir(&exports)?;

    let (iso_time, stamp) = utc_now();
    let mut bundle = String::new();
    bundle.push_str("# Nova 崩溃日志导出（本地生成，未上传）\n");
    bundle.push_str(&format!(
        "# version={}\n# time={iso_time}\n# 每条报告只含白名单字段：版本、时间、平台、线程名、源码位置、payload 类型。\n\n",
        env!("CARGO_PKG_VERSION"),
    ));
    let mut included = 0usize;
    for path in &reports {
        let Some(name) = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
        else {
            continue;
        };
        let Some(text) = read_capped(path, MAX_REPORT_BYTES) else {
            continue;
        };
        let section = format!("===== {name} =====\n{text}\n");
        if bundle.len() + section.len() > MAX_BUNDLE_BYTES {
            break;
        }
        bundle.push_str(&section);
        included += 1;
    }
    if included == 0 {
        return Err(NO_REPORTS.to_owned());
    }

    let pid = std::process::id();
    for seq in 0..MAX_NAME_ATTEMPTS {
        let path = exports.join(format!(
            "{EXPORT_PREFIX}{stamp}-{pid}-{seq:03}{EXPORT_SUFFIX}"
        ));
        match create_private_file(&path) {
            Ok(mut file) => {
                if file.write_all(bundle.as_bytes()).is_err() || file.flush().is_err() {
                    let _ = fs::remove_file(&path);
                    return Err("写导出文件失败（磁盘满或没有写权限）。".to_owned());
                }
                prune(&exports, EXPORT_PREFIX, EXPORT_SUFFIX, MAX_EXPORTS);
                return Ok(ExportOutcome {
                    path,
                    reports: included,
                });
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(_) => {
                return Err("无法创建导出文件（同名文件已存在或没有写权限）。".to_owned());
            }
        }
    }
    Err("无法创建导出文件（同名文件太多，请稍后重试）。".to_owned())
}

/// 崩溃目录里符合报告命名的普通文件（名字升序 = 时间升序）。
fn report_files(dir: &Path) -> Vec<PathBuf> {
    matching_files(dir, REPORT_PREFIX, REPORT_SUFFIX)
}

/// 只保留最新的 `keep` 份（按文件名升序删前面的）；删不掉的留在原地，不报错。
fn prune(dir: &Path, prefix: &str, suffix: &str, keep: usize) {
    let files = matching_files(dir, prefix, suffix);
    let remove = files.len().saturating_sub(keep);
    for path in files.into_iter().take(remove) {
        let _ = fs::remove_file(path);
    }
}

/// 按前缀 / 后缀列出普通文件（名字升序）。
fn matching_files(dir: &Path, prefix: &str, suffix: &str) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                return false;
            };
            name.starts_with(prefix)
                && name.ends_with(suffix)
                && fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
        })
        .collect();
    files.sort();
    files
}

/// 读最多 `limit` 字节并当 UTF-8 文本返回；读不到 / 不是文本就跳过。
fn read_capped(path: &Path, limit: usize) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut text = String::new();
    file.take(limit as u64).read_to_string(&mut text).ok()?;
    Some(text)
}

/// 建私有目录（`0700`）：已经是符号链接 / 不是目录时明确失败。
fn create_private_dir(dir: &Path) -> Result<(), String> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err("崩溃日志目录是符号链接，拒绝写入。".to_owned())
        }
        Ok(meta) if !meta.is_dir() => Err("崩溃日志路径不是目录，拒绝写入。".to_owned()),
        Ok(_) => {
            tighten_dir(dir);
            Ok(())
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let created = make_private_dir(dir);
            created.map_err(|_| "无法创建崩溃日志目录。".to_owned())?;
            tighten_dir(dir);
            Ok(())
        }
        Err(_) => Err("无法检查崩溃日志目录。".to_owned()),
    }
}

#[cfg(unix)]
fn make_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(dir)
}

#[cfg(not(unix))]
fn make_private_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)
}

/// 已存在的目录也收紧到 `0700`（上一版留下的宽权限不该继续用）。
#[cfg(unix)]
fn tighten_dir(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn tighten_dir(_dir: &Path) {}

/// `create_new` + `0600`：不覆盖、不跟随符号链接（`O_CREAT | O_EXCL`）。
fn create_private_file(path: &Path) -> std::io::Result<File> {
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
    }

    #[test]
    fn thread_names_are_whitelisted() {
        assert_eq!(sanitize_thread_name(Some("main")), "main");
        assert_eq!(
            sanitize_thread_name(Some("tokio-runtime-worker")),
            "tokio-runtime-worker"
        );
        assert_eq!(sanitize_thread_name(None), "other");
        assert_eq!(sanitize_thread_name(Some("")), "other");
        assert_eq!(sanitize_thread_name(Some("有中文")), "other");
        assert_eq!(sanitize_thread_name(Some(&"x".repeat(80))), "other");
    }

    #[test]
    fn source_files_drop_build_machine_prefixes() {
        assert_eq!(
            sanitize_source_file("/home/someone/nova/crates/nova-app/src/ui.rs"),
            "crates/nova-app/src/ui.rs"
        );
        assert_eq!(sanitize_source_file("src/main.rs"), "main.rs");
        assert_eq!(sanitize_source_file(""), "unknown");
    }

    #[test]
    fn payload_kind_is_a_type_name_not_the_payload() {
        assert_eq!(payload_kind(&"secret-payload"), "string");
        assert_eq!(payload_kind(&"secret-payload".to_owned()), "string");
        assert_eq!(payload_kind(&42u8), "other");
    }
}
