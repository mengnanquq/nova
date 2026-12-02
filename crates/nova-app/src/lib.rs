// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! Nova 桌面应用（二进制名 `nova-desktop`）：四层装配。
//!
//! ```text
//! ┌────────────────────────────────────────────────────────────────────┐
//! │ nova-app                                                           │
//! │  Local（SQLite + 凭证 + provider + 图片缓存）                       │
//! │    ├─ nova-storage   nova.db（本机唯一的数据来源）                  │
//! │    ├─ nova-secrets   KeyringStore / MemoryStore                    │
//! │    ├─ nova-provider  libraries / items / item / sources / image    │
//! │    ├─ nova-images    ImageCache（<data>/images，512 MiB 预算）      │
//! │    └─ views          nova-core 模型 → nova-ui 视图模型              │
//! │  ui ──> nova-ui（Slint 标记 + 视图模型）                            │
//! └────────────────────────────────────────────────────────────────────┘
//! ```
//!
//! # 启动与数据流
//!
//! 1. `Local::open` 打开（必要时创建）数据目录、`nova.db`、`<data>/images`，
//!    读一次偏好并尽力从凭证存储里恢复会话；
//! 2. **先渲染本地缓存**：`views` 只读 SQLite，立刻得到首页/媒体库/详情；
//! 3. 后台刷新（tokio）：`provider.libraries()` → 每库按 [`refresh::ITEMS_PER_PAGE`]
//!    分页拉全（翻到服务端 `total` 为止）→ `db.upsert_items` → 清理服务端已删除的
//!    条目 → 重建视图 → 推给界面；
//! 4. 图片另走 `ImageCache::get_or_fetch`（同时最多 4 张），解码完成后按
//!    `ImageKey` 推入界面，永久失败的图不重试（临时失败在会话恢复后重试）。
//!
//! # 线程模型
//!
//! Slint 的窗口/组件只能在主线程创建与修改；数据库与网络在 tokio runtime 上。
//! 窗口模式下后台任务把结果打包成 `ui::UiMessage`，通过 `slint::invoke_from_event_loop`
//! 交回主线程（闭包只捕获 `Send` 的队列与弱窗口句柄，主线程再用 thread-local
//! 找到 `Rc<Shell>`）。详见 `ui` 的模块文档。
//!
//! # 降级
//!
//! 没有服务器、令牌缺失、令牌过期、刷新失败都不会 panic，也不会清空缓存：
//! `nova-ui` 没有专门的横幅属性，所以状态被渲染成首页 hero 位上的"状态卡"
//! （详情见 [`status`]）；缓存里的继续观看/最近添加照常可浏览。
//!
//! # 驱动方式
//!
//! 只有真实窗口一种模式；驱动界面（切页、搜索、自截、改尺寸、起播）全靠
//! `--debug-socket` 的调试通道，命令表见 `docs/debugging.md`。

#![deny(unsafe_code)]
#![warn(missing_docs)]

pub mod args;
pub mod connect;
// 崩溃日志（panic hook + 本地导出）：不联网、不含 panic 文案，见模块文档。
pub mod crash;
mod debug;
mod debug_data;
pub mod env;
pub mod error;
mod fs_guard;
pub mod images;
pub mod local;
pub mod logging;
pub mod player;
pub mod refresh;
pub mod scrape;
pub mod settings;
pub mod status;
pub mod tmdb_key;
pub mod ui;
pub mod views;

use std::sync::Arc;

pub use args::{Cli, Mode};
pub use error::AppError;
pub use local::Local;
pub use status::Status;

/// 按命令行参数启动。
pub fn run(argv: Vec<String>) -> Result<(), AppError> {
    let cli = Cli::parse(&argv)?;
    match cli.mode {
        Mode::Help => {
            print!("{}", args::USAGE);
            Ok(())
        }
        Mode::Version => {
            println!("nova-desktop {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Mode::Window => {
            let environment = env::Env::from_process()?;
            // 崩溃日志只落本地（`<数据目录>/crash/`，0600）：装不上就说一声，不猜路径。
            // 放在解析参数之后：`--help` / 参数错误不建目录。只能抓 Rust panic，
            // 原生 SIGSEGV / SIGKILL 见 `crash` 模块文档。
            if crash::install(&environment.data_dir).is_none() {
                tracing::warn!("崩溃日志目录不可用，本次运行不写崩溃报告");
            }
            let local = Arc::new(Local::open(&environment)?);
            let runtime = build_runtime()?;
            ui::run_window(local, runtime.handle().clone(), cli.debug_socket)
        }
    }
}

/// 网络 / 数据库 / 图片解码用的 tokio runtime（多线程）。
pub fn build_runtime() -> Result<tokio::runtime::Runtime, AppError> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("nova-net")
        .build()
        .map_err(AppError::Runtime)
}
