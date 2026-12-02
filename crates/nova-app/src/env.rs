// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 运行环境：数据目录与凭证后端。
//!
//! 数据目录规则（`NOVA_DATA_DIR` 永远优先）：
//!
//! ```text
//! Linux/BSD：$XDG_DATA_HOME/nova > $HOME/.local/share/nova
//! macOS：     $XDG_DATA_HOME/nova > $HOME/Library/Application Support/nova
//! Windows：   %LOCALAPPDATA%\nova > %USERPROFILE%\AppData\Local\nova > %APPDATA%\nova
//! ```
//!
//! `nova.db`、服务器记录与凭证键名都在这个目录里。平台规则被写进
//! [`DataDirEnv`]，所以非宿主平台的路径也能在 Linux 上单测（见本文件底部）。
//!
//! 令牌仍然只经由 `nova-secrets` 进出：SQLite 里只有凭证键名，真正的令牌在系统
//! 密钥环里。密钥环不可用时退化为进程内 [`MemoryStore`]，并明确告知
//! "为什么需要重新登录"，而不是静默失败。

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use nova_secrets::{CredentialStore, KeyringStore, MemoryStore};

use crate::error::AppError;

/// 凭证存储后端选择（`NOVA_CREDENTIALS`）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CredentialMode {
    /// 优先系统密钥环，不可用时退化为进程内存储。
    #[default]
    Auto,
    /// 显式要求系统密钥环（不可用时同样退化，但说明里会注明）。
    Keyring,
    /// 只用进程内存储（CI、容器、无 Secret Service 的机器）。
    Memory,
}

impl CredentialMode {
    /// 从 `NOVA_CREDENTIALS` 的取值解析；未知取值回落到 [`Self::Auto`]。
    pub fn from_env_value(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            None | Some("") | Some("auto") => Self::Auto,
            Some("keyring") => Self::Keyring,
            Some("memory") => Self::Memory,
            Some(other) => {
                tracing::warn!(value = other, "NOVA_CREDENTIALS 取值无法识别，按 auto 处理");
                Self::Auto
            }
        }
    }
}

/// 一次启动的运行环境。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Env {
    /// 状态目录（`nova.db` 与 `images/` 都在里面）。
    pub data_dir: PathBuf,
    /// 凭证后端选择。
    pub credentials: CredentialMode,
}

impl Env {
    /// 从进程环境解析数据目录与 `NOVA_CREDENTIALS`。
    pub fn from_process() -> Result<Self, AppError> {
        let data_dir = data_dir_from_process()?;
        Ok(Self {
            data_dir,
            credentials: CredentialMode::from_env_value(
                std::env::var("NOVA_CREDENTIALS").ok().as_deref(),
            ),
        })
    }
}

/// 数据目录的解析规则。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Platform {
    /// Linux / BSD 等 XDG 平台。
    #[default]
    Unix,
    /// macOS。
    MacOs,
    /// Windows。
    Windows,
}

impl Platform {
    /// 当前编译目标。
    #[must_use]
    pub const fn current() -> Self {
        if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Unix
        }
    }
}

/// 一次目录解析的输入。
///
/// 平台是**显式字段**而不是 `cfg!`：这样 macOS / Windows 的路径规则可以在
/// Linux CI 上单测，不依赖宿主的 `HOME` / `LOCALAPPDATA`。
#[derive(Clone, Copy, Debug, Default)]
pub struct DataDirEnv<'a> {
    /// 按哪个平台的规则解析。
    pub platform: Platform,
    /// `NOVA_DATA_DIR`。
    pub override_dir: Option<&'a str>,
    /// `XDG_DATA_HOME`（Linux / macOS 可选）。
    pub xdg_data_home: Option<&'a str>,
    /// `HOME`（Linux / macOS）。
    pub home: Option<&'a str>,
    /// `LOCALAPPDATA`（Windows）。
    pub local_appdata: Option<&'a str>,
    /// `USERPROFILE`（Windows 的兜底之一）。
    pub user_profile: Option<&'a str>,
    /// `APPDATA`（Windows roaming，最后兜底）。
    pub appdata: Option<&'a str>,
}

/// 从进程环境解析数据目录（`nova.db` / `images/` 的父目录）。
///
/// 候选变量要先全部读成 `String` 才能借给 [`DataDirEnv`]，所以这里不返回
/// 带借用的中间结构。
pub fn data_dir_from_process() -> Result<PathBuf, AppError> {
    fn var(name: &str) -> Option<String> {
        std::env::var(name).ok()
    }
    let override_dir = var("NOVA_DATA_DIR");
    let xdg_data_home = var("XDG_DATA_HOME");
    let home = var("HOME");
    let local_appdata = var("LOCALAPPDATA");
    let user_profile = var("USERPROFILE");
    let appdata = var("APPDATA");
    resolve_data_dir(&DataDirEnv {
        platform: Platform::current(),
        override_dir: override_dir.as_deref(),
        xdg_data_home: xdg_data_home.as_deref(),
        home: home.as_deref(),
        local_appdata: local_appdata.as_deref(),
        user_profile: user_profile.as_deref(),
        appdata: appdata.as_deref(),
    })
}

/// 按 [`DataDirEnv::platform`] 的规则解析数据目录；空白值视同未设置。
///
/// 平台优先顺序见模块文档。`NOVA_DATA_DIR` 在所有平台都是最高优先级，
/// 供测试与便携安装显式覆盖。
pub fn resolve_data_dir(env: &DataDirEnv<'_>) -> Result<PathBuf, AppError> {
    fn present(value: Option<&str>) -> Option<&str> {
        value.map(str::trim).filter(|value| !value.is_empty())
    }

    if let Some(dir) = present(env.override_dir) {
        return Ok(PathBuf::from(dir));
    }
    match env.platform {
        Platform::Unix => {
            if let Some(dir) = present(env.xdg_data_home) {
                return Ok(PathBuf::from(dir).join("nova"));
            }
            if let Some(home) = present(env.home) {
                return Ok(PathBuf::from(home).join(".local/share/nova"));
            }
        }
        Platform::MacOs => {
            // 用户显式设了 XDG 就按 XDG（macOS 上常见于从 Linux 迁过来的配置）。
            if let Some(dir) = present(env.xdg_data_home) {
                return Ok(PathBuf::from(dir).join("nova"));
            }
            if let Some(home) = present(env.home) {
                return Ok(PathBuf::from(home).join("Library/Application Support/nova"));
            }
        }
        Platform::Windows => {
            if let Some(dir) = present(env.local_appdata) {
                return Ok(PathBuf::from(dir).join("nova"));
            }
            if let Some(profile) = present(env.user_profile) {
                return Ok(PathBuf::from(profile).join("AppData/Local/nova"));
            }
            // Roaming 不是理想位置（会跟着域漫游），只在 Local 完全拿不到时兜底。
            if let Some(dir) = present(env.appdata) {
                return Ok(PathBuf::from(dir).join("nova"));
            }
        }
    }
    Err(AppError::Config(
        "无法确定状态目录：请设置 NOVA_DATA_DIR（Windows 另需 LOCALAPPDATA / USERPROFILE / APPDATA，\
         macOS 与 Linux 另需 HOME 或 XDG_DATA_HOME）"
            .to_owned(),
    ))
}

/// 打开后的凭证后端。
pub struct Credentials {
    /// 实际使用的存储。
    pub store: Arc<dyn CredentialStore>,
    /// 令牌是否会持久化（`false` 表示进程退出即丢）。
    pub persistent: bool,
    /// 退化为进程内存储时的说明文本。
    ///
    /// 这段文字会显示在**桌面界面**（过期 / 缺令牌横幅的 `note`、添加服务器对话框的
    /// 说明行），所以只说应用内的入口，不让用户去终端敲命令。
    pub note: Option<String>,
}

/// 按环境选择凭证后端。
///
/// `KeyringStore::new("nova")` + 一次真实读写探测；探测失败就退化为进程内存储，
/// 并把原因放进 [`Credentials::note`]。
pub fn open_credentials(mode: CredentialMode) -> Credentials {
    match mode {
        CredentialMode::Memory => Credentials {
            store: shared_memory_store(),
            persistent: false,
            note: Some(
                "已按 NOVA_CREDENTIALS=memory 使用进程内存储：令牌只在本次运行内有效，\
                 重启后需要重新填写（Ctrl+N，或首页「连接服务器」）"
                    .to_owned(),
            ),
        },
        CredentialMode::Auto | CredentialMode::Keyring => {
            let store = KeyringStore::new("nova");
            if store.is_available() {
                Credentials {
                    store: Arc::new(store),
                    persistent: true,
                    note: None,
                }
            } else {
                let reason = if mode == CredentialMode::Keyring {
                    "显式指定了 NOVA_CREDENTIALS=keyring，但系统密钥环不可用"
                } else {
                    "系统密钥环不可用（没有 Secret Service / Keychain，或未解锁）"
                };
                Credentials {
                    store: shared_memory_store(),
                    persistent: false,
                    note: Some(format!(
                        "{reason} → 已退化为进程内存储：令牌只在本次运行内有效，\
                         重启后需要重新填写（Ctrl+N，或首页「连接服务器」）"
                    )),
                }
            }
        }
    }
}

/// 进程内存储：整个进程共享一份。
///
/// 一个进程里只有一次会话，共享一份是为了让"打开窗口 → 后台刷新 → 打开详情"
/// 看到同一个令牌状态。
fn shared_memory_store() -> Arc<MemoryStore> {
    static STORE: OnceLock<Arc<MemoryStore>> = OnceLock::new();
    Arc::clone(STORE.get_or_init(|| Arc::new(MemoryStore::new())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unix_env<'a>(
        override_dir: Option<&'a str>,
        xdg: Option<&'a str>,
        home: Option<&'a str>,
    ) -> DataDirEnv<'a> {
        DataDirEnv {
            platform: Platform::Unix,
            override_dir,
            xdg_data_home: xdg,
            home,
            ..DataDirEnv::default()
        }
    }

    #[test]
    fn data_dir_follows_xdg_rules_like_the_cli() {
        assert_eq!(
            resolve_data_dir(&unix_env(Some("/tmp/x"), Some("/xdg"), Some("/home/u")))
                .expect("NOVA_DATA_DIR 优先"),
            PathBuf::from("/tmp/x")
        );
        assert_eq!(
            resolve_data_dir(&unix_env(None, Some("/xdg"), Some("/home/u"))).expect("XDG 次之"),
            PathBuf::from("/xdg/nova")
        );
        assert_eq!(
            resolve_data_dir(&unix_env(None, None, Some("/home/u"))).expect("HOME 兜底"),
            PathBuf::from("/home/u/.local/share/nova")
        );
        assert_eq!(
            resolve_data_dir(&unix_env(Some("  "), Some(""), Some("/home/u")))
                .expect("空串等于没设置"),
            PathBuf::from("/home/u/.local/share/nova")
        );
        assert!(resolve_data_dir(&unix_env(None, None, None)).is_err());
    }

    /// macOS 用 `~/Library/Application Support`，不再落到 XDG 的隐藏目录。
    #[test]
    fn macos_uses_application_support() {
        let env = DataDirEnv {
            platform: Platform::MacOs,
            home: Some("/Users/u"),
            ..DataDirEnv::default()
        };
        assert_eq!(
            resolve_data_dir(&env).expect("macOS HOME 兜底"),
            PathBuf::from("/Users/u/Library/Application Support/nova")
        );
        // 显式 XDG 仍优先（从 Linux 迁过来的配置）。
        let env = DataDirEnv {
            platform: Platform::MacOs,
            xdg_data_home: Some("/Users/u/.local/share"),
            home: Some("/Users/u"),
            ..DataDirEnv::default()
        };
        assert_eq!(
            resolve_data_dir(&env).expect("XDG 优先于 HOME"),
            PathBuf::from("/Users/u/.local/share/nova")
        );
    }

    /// Windows 按 `LOCALAPPDATA` > `USERPROFILE\AppData\Local` > `APPDATA`，
    /// 不把 `HOME` 当候选（Git Bash / MSYS 会设置它，但那不是 Windows 的惯例）。
    #[test]
    fn windows_uses_local_appdata() {
        let env = DataDirEnv {
            platform: Platform::Windows,
            home: Some("C:\\Users\\u"),
            local_appdata: Some("C:\\Users\\u\\AppData\\Local"),
            appdata: Some("C:\\Users\\u\\AppData\\Roaming"),
            ..DataDirEnv::default()
        };
        assert_eq!(
            resolve_data_dir(&env).expect("LOCALAPPDATA 优先"),
            PathBuf::from("C:\\Users\\u\\AppData\\Local").join("nova")
        );

        let env = DataDirEnv {
            platform: Platform::Windows,
            home: Some("C:\\Users\\u"),
            user_profile: Some("C:\\Users\\u"),
            appdata: Some("C:\\Users\\u\\AppData\\Roaming"),
            ..DataDirEnv::default()
        };
        assert_eq!(
            resolve_data_dir(&env).expect("USERPROFILE 兜底"),
            PathBuf::from("C:\\Users\\u").join("AppData/Local/nova")
        );

        // Local / USERPROFILE 都没有时才用 Roaming。
        let env = DataDirEnv {
            platform: Platform::Windows,
            appdata: Some("C:\\Users\\u\\AppData\\Roaming"),
            ..DataDirEnv::default()
        };
        assert_eq!(
            resolve_data_dir(&env).expect("APPDATA 最后兜底"),
            PathBuf::from("C:\\Users\\u\\AppData\\Roaming").join("nova")
        );

        // HOME 不是 Windows 的候选：只剩它时必须报错，而不是建到 POSIX 路径上。
        let env = DataDirEnv {
            platform: Platform::Windows,
            home: Some("C:\\Users\\u"),
            ..DataDirEnv::default()
        };
        assert!(resolve_data_dir(&env).is_err());
    }

    #[test]
    fn credential_mode_parses_known_values() {
        assert_eq!(CredentialMode::from_env_value(None), CredentialMode::Auto);
        assert_eq!(
            CredentialMode::from_env_value(Some("memory")),
            CredentialMode::Memory
        );
        assert_eq!(
            CredentialMode::from_env_value(Some("keyring")),
            CredentialMode::Keyring
        );
        assert_eq!(
            CredentialMode::from_env_value(Some("nonsense")),
            CredentialMode::Auto
        );
    }

    #[test]
    fn memory_mode_is_explicitly_non_persistent() {
        let credentials = open_credentials(CredentialMode::Memory);
        assert!(!credentials.persistent);
        assert!(
            credentials
                .note
                .as_deref()
                .is_some_and(|note| note.contains("NOVA_CREDENTIALS=memory"))
        );
    }

    /// 凭证退化的说明文本会进**桌面界面**（横幅 note / 添加服务器对话框），
    /// 所以不能把用户推回终端敲 `nova login`，只能指向应用内入口。
    ///
    /// 最后一层断言是“从 note 到横幅文案”的整条链：GUI 上真正看到的那句话里
    /// 不能出现终端命令（这是上一轮体检剩下的那批终端口径文案）。
    #[test]
    fn credential_notes_never_send_the_user_to_the_terminal() {
        let memory = open_credentials(CredentialMode::Memory)
            .note
            .expect("memory 模式一定有说明文本");
        // 密钥环可用的机器上 `Auto` / `Keyring` 没有 note，那就没有文案要检查。
        let notes = [
            Some(memory.clone()),
            open_credentials(CredentialMode::Auto).note,
            open_credentials(CredentialMode::Keyring).note,
        ];
        for note in notes.into_iter().flatten() {
            assert!(!note.contains("nova login"), "{note}");
            assert!(!note.contains("终端"), "{note}");
            assert!(note.contains("Ctrl+N"), "{note}");
        }

        let banner = crate::status::Status::MissingToken {
            url: "http://host:8096".to_owned(),
            note: Some(memory),
        }
        .banner_data()
        .expect("缺令牌时应有横幅");
        assert!(
            !banner.text.contains("nova login") && !banner.text.contains("终端"),
            "横幅是桌面界面，不能把用户推回终端：{}",
            banner.text
        );
    }
}
