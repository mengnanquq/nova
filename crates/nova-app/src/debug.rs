// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 本地调试通道（`--debug-socket <path>`）。
//!
//! 目的：让"驱动界面"可脚本化，而不是只能靠人手点。行分隔 JSON，一问一答：
//!
//! ```text
//! $ socat - UNIX-CONNECT:/tmp/nova.sock
//! {"cmd":"route","value":"detail","item":"196390"}
//! {"ok":true,"route":"detail"}
//! {"cmd":"screenshot","path":"/tmp/x.png"}
//! {"ok":true,"path":"/tmp/x.png"}
//! ```
//!
//! 设计取舍：
//! - **只用标准库**，不引入 IPC 依赖：Unix（含 macOS）是 Unix socket，权限收紧到
//!   `0600`；Windows **不开放**调试通道——`std` 没有命名管道服务端，安全 API 又
//!   无法设置“仅当前用户”的 DACL，而回环 TCP + 令牌文件会把令牌写到调用方路径、
//!   端口也对本机所有用户可见。`--debug-socket` 在 Windows 上显式失败（只打一条
//!   `warn`），窗口与其余功能照常运行。
//! - 命令在 **UI 线程**执行（`invoke_from_event_loop`），所以能安全碰 Slint 与播放器状态；
//!   调试线程用 oneshot 等结果，天然串行，不会两个命令同时改状态。
//! - 不监听网络：Unix socket 只在本机文件系统上；**没有加密**——它只该在开发机上开启。
//! - 交互是通过 Slint 自己的 `Window::dispatch_event` 注入的（`PointerMoved` /
//!   `PointerPressed` / `PointerReleased` / `PointerScrolled` / `KeyPressed`），
//!   不需要操作系统级工具，也不会干扰用户桌面。目标清单由界面在 `ui/*.slint` 里
//!   登记（`Target` / `TargetBus`）。
//! - `targets` / `sweep` / `dead` 与按 id 的 `click` / `hover` / `scroll` 需要"界面把
//!   目标重新登记一遍"：命令先排队等一拍事件循环（`TargetBus.gen` 推进后 Slint 才会
//!   重新求值），见 `ui.rs` 的调试定时器。

#[cfg(unix)]
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};

/// 一条调试命令。
///
/// 没有 `Eq`：`click` 的坐标是 `f32`（Slint 的逻辑像素）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Command {
    /// 当前视图摘要。
    View,
    /// 切路由：`home` / `library` / `detail`（需要 `item`）/ `player`（需要 `item`）。
    Route {
        value: String,
        item: Option<String>,
    },
    /// 打开条目详情。
    Open {
        item: String,
    },
    /// 切换媒体库标签。空串按文档口径映射到首页哨兵（`local::HOME_TAB_ID`）。
    Tab {
        library: String,
    },
    /// 搜索：默认只用本地缓存过滤首页；`page` 为真时进搜索页并填好查询词。
    Search {
        /// 查询词。
        term: String,
        /// 是否进独立搜索页（`true`）还是沿用旧的"过滤首页"（`false`）。
        page: bool,
    },
    /// 打开 / 关闭客户端刮削（**只写内存，不写 prefs / 密钥环**）。
    ///
    /// 仅 debug 构建支持：真机验收要在真实数据目录上验证刮削，又不能改用户的偏好
    /// （界面上的开关入口已存在，写库；这条命令保留作**只写内存**的调试路径）。
    /// 发布构建里直接返回错误。
    Scrape {
        /// 是否启用。
        enable: bool,
    },
    /// 自截窗口到 PNG（回读自己的 back buffer）。
    /// 调整窗口逻辑尺寸（等价于用户拖拽窗口边框；Wayland 下由窗口系统下发 configure）。
    Resize {
        /// 宽。
        width: u32,
        /// 高。
        height: u32,
    },
    Screenshot {
        path: PathBuf,
    },
    /// 当前页面的可交互目标清单。
    Targets,
    /// 点一个目标：`target` 按名字，或者 `x`/`y` 按窗口坐标。
    Click {
        target: Option<String>,
        x: Option<f32>,
        y: Option<f32>,
    },
    /// 只发 `PointerMoved`（验证悬停才出现的东西：音量滑杆、卡片放大、行箭头）。
    Hover {
        target: Option<String>,
        x: Option<f32>,
        y: Option<f32>,
    },
    /// 滚轮：把指针移到目标（或坐标）再发 `PointerScrolled`
    /// （`dx` / `dy` 是逻辑像素，语义同 winit：正 `dy` = 向上滚，负 `dy` = 向下滚）。
    Scroll {
        target: Option<String>,
        x: Option<f32>,
        y: Option<f32>,
        /// 横向滚动量。
        dx: f32,
        /// 纵向滚动量。
        dy: f32,
    },
    /// 一个按键（命名键或单字符）。
    Key {
        key: String,
        ctrl: bool,
        shift: bool,
    },
    /// 逐字符输入文本。
    Type {
        text: String,
        /// 可选：先点一下这个目标（输入框）再打字；缺省直接送给当前焦点。
        target: Option<String>,
    },
    /// 在 UI 线程上不阻塞地等一段时间（动画 / 异步加载结算）。
    Wait {
        ms: u64,
    },
    /// 交互扫描：对当前页每个目标"悬停 → 点击"，记录状态摘要是否变化。
    Sweep,
    /// 只返回"点击后状态没有任何变化"的目标（`sweep` 的过滤版）。
    Dead,
    /// 直接起播一个条目（不需要先 open 再按 Enter）。
    ///
    /// 剧集按详情页 hero 的规则解析成"下一集"（见 `debug_data::resolve_play_target`）；
    /// 季 / 文件夹报错，不做猜测。
    Play {
        /// 条目 id（电影 / 单集；剧集会选一集）。
        item: String,
        /// 指定版本（播放源 id）；缺省用当前详情页选中的版本 / 第一个。
        source: Option<String>,
        /// 指定起播位置（毫秒）；缺省按续播点 / 重播规则。
        resume: Option<Duration>,
    },
    /// 当前播放会话的量化指标（没有会话时返回明确的空态）。
    Metrics,
    /// 播 `seconds` 秒后回读窗口并判定"通过 / 不通过"（原 `--play --capture`）。
    Capture {
        /// 首帧之后播放多少秒。
        seconds: f64,
        /// 可选：把窗口像素存成 PNG。
        path: Option<PathBuf>,
        /// 可选：首帧预算（秒），缺省 1.5s（局域网口径）。
        max_first_frame: Option<f64>,
    },
    /// 已保存的服务器（id / 名称 / 类型 / host / 认证状态 / 当前是哪台）。
    Servers,
    /// 运行时切换服务器（换会话、重建首页并刷新，同时记下“上次使用”）。
    Server {
        /// 服务器 id（见 `servers`）。
        id: String,
    },
    /// 缓存里的媒体库列表。
    Libraries,
    /// 缓存里某个父项的条目。
    Items {
        /// 父项 id（媒体库 / 剧集 / 季）。
        parent: String,
        /// 最多返回多少条（缺省 200）。
        limit: Option<u32>,
        /// 可选：按标题过滤（本地缓存）。
        search: Option<String>,
    },
    /// 一条条目的详情；`remote` 为真时向服务端只读一次。
    Info {
        /// 条目 id。
        item: String,
        /// 是否向服务端读一次（**只读**，不写缓存、不上报进度）。
        remote: bool,
    },
    /// 手动触发一次刷新。
    Refresh {
        /// `home`（只刷媒体库列表 + 继续观看顺序）或 `full`（整库分页同步）。
        scope: RefreshScope,
        /// 即使当前状态不是“已连接”也真的发一次请求（横幅「重试」的等价物）。
        force: bool,
    },
    /// 只在内存里开关"不联网"（响应用户主动动作之前的状态）。
    Offline {
        /// 是否强制离线。
        enable: bool,
    },
    /// 运行时调整日志过滤（tracing reload）。
    Log {
        /// 级别：trace / debug / info / warn / error / off。
        level: String,
        /// 可选：只对某个 target 设级别（如 `nova_playback_mpv`）。
        target: Option<String>,
    },
    /// 最近一次切库 / 开详情 / 搜索 / 刷新的耗时。
    Timings,
    /// 退出进程。
    Quit,
}

/// `refresh` 的范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefreshScope {
    /// 只刷媒体库列表与「继续观看」顺序：改首页时最快看到服务端变化。
    Home,
    /// 整库分页同步 + 清理（与界面后台刷新同一条路径）。
    Full,
}

impl Command {
    /// 是否需要先让界面把目标重新登记一遍（推进 `TargetBus.gen` 并等一拍）。
    ///
    /// 按 id 操作的命令（`click` / `hover` / `scroll` 给了 `target`）也要：
    /// 清单里的坐标来自上一次登记，页面刚换过 / 刚滚过时是**旧位置**，
    /// 直接派发会落到空处（甚至报 `unknown target`，实测媒体库滚一屏后就能重现）。
    /// 按 `x`/`y` 给坐标的不需要，省掉这 100ms。
    pub(crate) const fn needs_settle(&self) -> bool {
        match self {
            Self::Targets | Self::Sweep | Self::Dead => true,
            Self::Click { target, .. }
            | Self::Hover { target, .. }
            | Self::Scroll { target, .. }
            | Self::Type { target, .. } => target.is_some(),
            _ => false,
        }
    }

    /// 调试线程等回包的时长（`capture` / `refresh` / `info remote` 是异步回包）。
    ///
    /// 默认 10s 与界面动作一致；长的异步命令按自己的最坏耗时放宽，否则脚本会拿到
    /// "命令执行超时"而后台其实还在跑。
    pub(crate) fn reply_timeout(&self) -> Duration {
        match self {
            Self::Capture { seconds, .. } => Duration::from_secs_f64(seconds.max(0.0) + 30.0),
            Self::Refresh {
                scope: RefreshScope::Full,
                ..
            } => Duration::from_secs(600),
            Self::Refresh { .. } => Duration::from_secs(120),
            Self::Info { remote: true, .. } => Duration::from_secs(60),
            _ => Duration::from_secs(10),
        }
    }

    /// 命令名（测试与错误回包用）。
    #[cfg(test)]
    pub(crate) const fn name(&self) -> &'static str {
        match self {
            Self::View => "view",
            Self::Route { .. } => "route",
            Self::Open { .. } => "open",
            Self::Tab { .. } => "tab",
            Self::Search { .. } => "search",
            Self::Scrape { .. } => "scrape",
            Self::Resize { .. } => "resize",
            Self::Screenshot { .. } => "screenshot",
            Self::Targets => "targets",
            Self::Click { .. } => "click",
            Self::Hover { .. } => "hover",
            Self::Scroll { .. } => "scroll",
            Self::Key { .. } => "key",
            Self::Type { .. } => "type",
            Self::Wait { .. } => "wait",
            Self::Sweep => "sweep",
            Self::Dead => "dead",
            Self::Play { .. } => "play",
            Self::Metrics => "metrics",
            Self::Capture { .. } => "capture",
            Self::Servers => "servers",
            Self::Server { .. } => "server",
            Self::Libraries => "libraries",
            Self::Items { .. } => "items",
            Self::Info { .. } => "info",
            Self::Refresh { .. } => "refresh",
            Self::Offline { .. } => "offline",
            Self::Log { .. } => "log",
            Self::Timings => "timings",
            Self::Quit => "quit",
        }
    }

    /// 所有命令变体（安全测试遍历用）。
    #[cfg(test)]
    pub(crate) fn all_for_security_test() -> Vec<Self> {
        vec![
            Self::View,
            Self::Route {
                value: "detail".to_owned(),
                item: Some("42".to_owned()),
            },
            Self::Open {
                item: "42".to_owned(),
            },
            Self::Tab {
                library: "lib".to_owned(),
            },
            Self::Search {
                term: "沙丘".to_owned(),
                page: true,
            },
            Self::Scrape { enable: true },
            Self::Resize {
                width: 800,
                height: 600,
            },
            Self::Screenshot {
                path: PathBuf::from("/tmp/x.png"),
            },
            Self::Targets,
            Self::Click {
                target: Some("library.sort".to_owned()),
                x: None,
                y: None,
            },
            Self::Hover {
                target: None,
                x: Some(1.0),
                y: Some(2.0),
            },
            Self::Scroll {
                target: None,
                x: Some(1.0),
                y: Some(2.0),
                dx: 0.0,
                dy: -360.0,
            },
            Self::Key {
                key: "Enter".to_owned(),
                ctrl: false,
                shift: false,
            },
            Self::Type {
                text: "沙丘".to_owned(),
                target: None,
            },
            Self::Wait { ms: 100 },
            Self::Sweep,
            Self::Dead,
            Self::Play {
                item: "42".to_owned(),
                source: Some("src".to_owned()),
                resume: Some(Duration::from_millis(1000)),
            },
            Self::Metrics,
            Self::Capture {
                seconds: 5.0,
                path: Some(PathBuf::from("/tmp/c.png")),
                max_first_frame: None,
            },
            Self::Servers,
            Self::Server {
                id: "srv".to_owned(),
            },
            Self::Libraries,
            Self::Items {
                parent: "lib".to_owned(),
                limit: Some(10),
                search: Some("沙".to_owned()),
            },
            Self::Info {
                item: "42".to_owned(),
                remote: true,
            },
            Self::Refresh {
                scope: RefreshScope::Full,
                force: false,
            },
            Self::Offline { enable: true },
            Self::Log {
                level: "debug".to_owned(),
                target: Some("nova_playback_mpv".to_owned()),
            },
            Self::Timings,
            Self::Quit,
        ]
    }

    /// 命令自身要求的等待时间（`wait` 用；其余命令不需要等）。
    pub(crate) const fn wait_ms(&self) -> u64 {
        match self {
            Self::Wait { ms } => *ms,
            _ => 0,
        }
    }
}

/// 发布构建里不开放的命令（`offline` / `scrape`）在**解析阶段**就拒绝。
///
/// 这些命令会伪造产品状态（强制离线、强制开刮削），只能在调试构建里用。放在这里
/// 拒绝而不是等到 UI 线程执行：`Command::parse` 是 socket 线程唯一的入口，脚本拿到
/// 的是"这条命令不存在"，而不是"发了但没生效"。
fn debug_only(command: &str) -> Result<(), String> {
    if cfg!(debug_assertions) {
        Ok(())
    } else {
        Err(format!(
            "{command} 只在调试构建里开放（发布构建里的命令表不含它）"
        ))
    }
}

/// Windows 没有端点，`parse` 只在测试里调用；保留它是为了让命令表在跨平台测试里
/// 仍能编译与校验，发布构建里则由 `allow(dead_code)` 明确标注没有入口。
#[cfg_attr(not(unix), allow(dead_code))]
impl Command {
    fn parse(line: &str) -> Result<Self, String> {
        let value: serde_json::Value =
            serde_json::from_str(line).map_err(|error| format!("不是合法 JSON：{error}"))?;
        let cmd = value
            .get("cmd")
            .and_then(|cmd| cmd.as_str())
            .ok_or_else(|| "缺少 cmd 字段".to_owned())?;
        let text = |key: &str| {
            value
                .get(key)
                .and_then(|value| value.as_str())
                .map(str::to_owned)
        };
        let number = |key: &str| value.get(key).and_then(|value| value.as_f64());
        match cmd {
            "view" => Ok(Self::View),
            "route" => Ok(Self::Route {
                value: text("value").ok_or_else(|| "route 需要 value".to_owned())?,
                item: text("item"),
            }),
            "open" => Ok(Self::Open {
                item: text("item").ok_or_else(|| "open 需要 item".to_owned())?,
            }),
            "tab" => {
                // 文档口径：空串 = 首页（R6-12）。首页在 `Local::tabs` 里用
                // `@home` 哨兵（不是空串——空串在离线分支里表示合成的「全部」库），
                // 所以在这里归一化，命令层与文档保持一致。
                let library = text("library").unwrap_or_default();
                let library = if library.is_empty() {
                    crate::local::HOME_TAB_ID.to_owned()
                } else {
                    library
                };
                Ok(Self::Tab { library })
            }
            "search" => Ok(Self::Search {
                term: text("term").unwrap_or_default(),
                // 可选参数：缺省保持旧行为（只过滤首页），`"page":true` 进搜索页。
                page: value
                    .get("page")
                    .and_then(|page| page.as_bool())
                    .unwrap_or(false),
            }),
            "resize" => {
                let width = number("width").ok_or_else(|| "resize 需要 width".to_owned())?;
                let height = number("height").ok_or_else(|| "resize 需要 height".to_owned())?;
                Ok(Self::Resize {
                    width: width.max(320.0) as u32,
                    height: height.max(240.0) as u32,
                })
            }
            "scrape" => {
                // 发布构建里命令表不含它：在**解析阶段**就拒绝，别等执行到 UI 线程
                // 才回一句"release 不支持"（脚本那时已经以为自己发了合法命令）。
                debug_only("scrape")?;
                Ok(Self::Scrape {
                    enable: value
                        .get("enable")
                        .and_then(|enable| enable.as_bool())
                        .ok_or_else(|| "scrape 需要 enable（true / false）".to_owned())?,
                })
            }
            "screenshot" => Ok(Self::Screenshot {
                path: PathBuf::from(text("path").ok_or_else(|| "screenshot 需要 path".to_owned())?),
            }),
            "targets" => Ok(Self::Targets),
            "click" | "hover" => {
                let target = text("target");
                // 坐标按 f32 用（Slint 的逻辑像素），先在这里收窄，后续不再转换。
                let (x, y) = match (number("x"), number("y")) {
                    (Some(x), Some(y)) => (Some(x as f32), Some(y as f32)),
                    _ => (None, None),
                };
                if target.is_none() && x.is_none() {
                    return Err(format!("{cmd} 需要 target，或同时给 x 与 y"));
                }
                if cmd == "click" {
                    Ok(Self::Click { target, x, y })
                } else {
                    Ok(Self::Hover { target, x, y })
                }
            }
            "scroll" => {
                let target = text("target");
                let (x, y) = match (number("x"), number("y")) {
                    (Some(x), Some(y)) => (Some(x as f32), Some(y as f32)),
                    _ => (None, None),
                };
                if target.is_none() && x.is_none() {
                    return Err("scroll 需要 target，或同时给 x 与 y".to_owned());
                }
                // 滚动量：`dy` 必备（只写 `{"cmd":"scroll",...}` 是最常见的误用），`dx` 缺省 0。
                let dy = number("dy").ok_or_else(|| "scroll 需要 dy".to_owned())? as f32;
                let dx = number("dx").unwrap_or(0.0) as f32;
                if dy == 0.0 && dx == 0.0 {
                    return Err("scroll 的 dx 与 dy 不能同时为 0".to_owned());
                }
                Ok(Self::Scroll {
                    target,
                    x,
                    y,
                    dx,
                    dy,
                })
            }
            "key" => Ok(Self::Key {
                key: text("key").ok_or_else(|| "key 需要 key".to_owned())?,
                // 修饰键：`"ctrl":true` / `"shift":true`。只有全局快捷键需要它们
                // （Ctrl+F 聚焦搜索、Ctrl+N 打开添加服务器）。
                ctrl: value
                    .get("ctrl")
                    .and_then(|flag| flag.as_bool())
                    .unwrap_or(false),
                shift: value
                    .get("shift")
                    .and_then(|flag| flag.as_bool())
                    .unwrap_or(false),
            }),
            "type" => Ok(Self::Type {
                text: text("text").ok_or_else(|| "type 需要 text".to_owned())?,
                // 可选：显式给 `target` 时才预点击它（输入框不在当前焦点上时用）。
                // 缺省不做任何预点击——无输入目标的页面点哪里都是落空（体检 R5 工具缺口）。
                target: text("target"),
            }),
            "wait" => {
                let ms = number("ms").ok_or_else(|| "wait 需要 ms".to_owned())?;
                if ms < 0.0 {
                    return Err("wait 的 ms 不能为负".to_owned());
                }
                // 调试线程等回信的超时是 10s，等太久会先超时；上限取 9s。
                Ok(Self::Wait {
                    ms: ms.min(9_000.0) as u64,
                })
            }
            "play" => Ok(Self::Play {
                item: text("item").ok_or_else(|| "play 需要 item".to_owned())?,
                source: text("source").filter(|source| !source.is_empty()),
                resume: match number("resume") {
                    Some(ms) if ms >= 0.0 && ms.is_finite() => {
                        Some(Duration::from_millis(ms as u64))
                    }
                    Some(_) => return Err("play 的 resume 必须是非负毫秒数".to_owned()),
                    None => None,
                },
            }),
            "metrics" => Ok(Self::Metrics),
            "capture" => {
                let seconds = number("seconds").unwrap_or(5.0);
                if !seconds.is_finite() || seconds <= 0.0 {
                    return Err("capture 的 seconds 必须是正数（单位：秒）".to_owned());
                }
                // 上限与调试线程的等回包上限配套：太长的请求不如分几次查 `metrics`。
                if seconds > 300.0 {
                    return Err("capture 的 seconds 上限是 300".to_owned());
                }
                let max_first_frame = number("max_first_frame");
                if let Some(budget) = max_first_frame
                    && (!budget.is_finite() || budget <= 0.0)
                {
                    return Err("capture 的 max_first_frame 必须是正数（单位：秒）".to_owned());
                }
                Ok(Self::Capture {
                    seconds,
                    path: text("path").map(PathBuf::from),
                    max_first_frame,
                })
            }
            "servers" => Ok(Self::Servers),
            "server" => Ok(Self::Server {
                id: text("id").ok_or_else(|| "server 需要 id".to_owned())?,
            }),
            "libraries" => Ok(Self::Libraries),
            "items" => Ok(Self::Items {
                parent: text("parent").ok_or_else(|| "items 需要 parent".to_owned())?,
                limit: number("limit").map(|limit| limit.max(0.0) as u32),
                search: text("search"),
            }),
            "info" => Ok(Self::Info {
                item: text("item").ok_or_else(|| "info 需要 item".to_owned())?,
                remote: value
                    .get("remote")
                    .and_then(|remote| remote.as_bool())
                    .unwrap_or(false),
            }),
            "refresh" => {
                let scope = match text("scope").as_deref() {
                    None | Some("full") => RefreshScope::Full,
                    Some("home") => RefreshScope::Home,
                    Some(other) => {
                        return Err(format!(
                            "refresh 的 scope 只能是 home / full，收到 `{other}`"
                        ));
                    }
                };
                let force = value
                    .get("force")
                    .and_then(|force| force.as_bool())
                    .unwrap_or(false);
                Ok(Self::Refresh { scope, force })
            }
            "offline" => {
                debug_only("offline")?;
                Ok(Self::Offline {
                    enable: value
                        .get("enable")
                        .and_then(|enable| enable.as_bool())
                        .ok_or_else(|| "offline 需要 enable（true / false）".to_owned())?,
                })
            }
            "log" => {
                let level = text("level").ok_or_else(|| "log 需要 level".to_owned())?;
                if !matches!(
                    level.as_str(),
                    "trace" | "debug" | "info" | "warn" | "error" | "off"
                ) {
                    return Err(format!(
                        "log 的 level 只能是 trace / debug / info / warn / error / off，收到 `{level}`"
                    ));
                }
                Ok(Self::Log {
                    level,
                    target: text("target").filter(|target| !target.is_empty()),
                })
            }
            "timings" => Ok(Self::Timings),
            "sweep" => Ok(Self::Sweep),
            "dead" => Ok(Self::Dead),
            "quit" => Ok(Self::Quit),
            other => Err(format!("未知命令 `{other}`")),
        }
    }
}

/// 一条待执行的命令 + 回信通道（在 UI 线程上执行）。
pub(crate) type Job = (Command, mpsc::Sender<serde_json::Value>);

/// 在后台线程上监听 `path`。
///
/// 每条连接读一行、执行、回一行 JSON，然后关闭（用 `socat`/`nc -U` 一条命令一条连接最省心）。
#[cfg(unix)]
pub(crate) fn serve(path: PathBuf, jobs: mpsc::Sender<Job>) -> Result<(), String> {
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "调试通道绑定失败");
            return Err("调试通道绑定失败".to_owned());
        }
    };
    // 只给当前用户：调试通道能读窗口、读缓存、能起播，不能让别人连上来。
    // `bind` 之后立刻收紧（新建文件受 umask 影响，可能是 0644）。
    if let Err(error) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)) {
        tracing::warn!(%error, path = %path.display(), "调试通道权限收紧失败（仍是 umask 默认）");
    }
    tracing::info!(path = %path.display(), "调试通道已就绪（行分隔 JSON）");
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let jobs = jobs.clone();
            // 一条连接可能在同一个线程里连续发多条命令，逐条处理。
            std::thread::spawn(move || handle(stream, jobs));
        }
    });
    Ok(())
}

/// Windows：**不开放**调试通道。
///
/// 本项目禁止新增 `unsafe`，而 `std` 没有命名管道服务端；Tokio 的安全
/// `ServerOptions` 又不能设置“仅当前用户”的 DACL。回环 TCP + 令牌文件会把
/// 鉴权令牌写到调用方指定路径（令牌落盘），并且端口对所有本机用户可见，
/// 不满足本地 IPC 的访问控制要求，所以这里显式失败：不监听端口、不写文件、
/// 不创建令牌。窗口与其余功能照常运行，调用方只看到一条 `warn`。
#[cfg(not(unix))]
pub(crate) fn serve(path: PathBuf, _jobs: mpsc::Sender<Job>) -> Result<(), String> {
    tracing::warn!(
        path = %path.display(),
        "Windows 暂不提供调试通道（未验证本地命名管道的当前用户 ACL）；--debug-socket 被忽略"
    );
    Err("Windows 上不提供调试通道：未验证本地命名管道的当前用户访问控制".to_owned())
}

/// 一问一答循环（只有 Unix socket 会走到这里）。
#[cfg(unix)]
fn handle_stream(reader: impl BufRead, mut writer: impl Write, jobs: mpsc::Sender<Job>) {
    for line in reader.lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let reply = match Command::parse(&line) {
            Ok(command) => run(command, &jobs),
            Err(error) => serde_json::json!({ "ok": false, "error": error }),
        };
        // 所有回包统一脱敏（包括解析错误）。
        let reply = sanitize(reply);
        if writeln!(writer, "{reply}").is_err() {
            break;
        }
        let _ = writer.flush();
        if reply.get("quit").and_then(|quit| quit.as_bool()) == Some(true) {
            break;
        }
    }
}

#[cfg(unix)]
fn handle(stream: UnixStream, jobs: mpsc::Sender<Job>) {
    let writer = match stream.try_clone() {
        Ok(writer) => writer,
        Err(error) => {
            tracing::debug!(%error, "调试连接复制失败");
            return;
        }
    };
    handle_stream(BufReader::new(stream), writer, jobs);
}

/// 回包脱敏：**任何命令的输出都要过这一层**（`handle` 写回前统一调用）。
///
/// 两条规则，宁可把一段文案整句删掉也不让令牌漏出去：
/// 1. URL 只留 scheme + host + path，query / fragment / userinfo 换成 `<已脱敏>`
///    （播放直链的令牌就在 query 里）；
/// 2. 文本里仍然出现令牌标记（`api_key=` / `X-Emby-Token` / `AccessToken` /
///    `token=` / `Bearer`）时，整串换成 `<已脱敏>`——预期之外的错误文案也不能泄漏。
///
/// 对象键名与结构不动：脚本靠字段名读结果；只改字符串值。
#[cfg(any(unix, test))]
pub(crate) fn sanitize(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(text) => serde_json::Value::String(scrub_text(&text)),
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(sanitize).collect())
        }
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.into_iter()
                .map(|(key, value)| (key, sanitize(value)))
                .collect(),
        ),
        other => other,
    }
}

/// 令牌标记：出现任意一个就把整串替换掉。
///
/// 覆盖到实际会出现在回包里的几种写法：Emby / Jellyfin 的 `api_key=` 与
/// `X-Emby-Token`、Jellyfin 的 `AccessToken`（表单里也写 `access_token`）、
/// 播放直链与 Plex 风格的 `X-Plex-Token`、签名直链的 `signature=`、以及在错误文案
/// 里偶尔出现的 `…password=…`。宁可把一整句删掉，也不让令牌漏出去。
#[cfg(any(unix, test))]
const SECRET_MARKERS: [&str; 9] = [
    "api_key=",
    "x-emby-token",
    "accesstoken",
    "access_token",
    "x-plex-token",
    "token=",
    "signature=",
    "password=",
    "bearer ",
];

#[cfg(any(unix, test))]
fn scrub_text(text: &str) -> String {
    let scrubbed = scrub_urls(text);
    let lowered = scrubbed.to_lowercase();
    if SECRET_MARKERS.iter().any(|marker| lowered.contains(marker)) {
        return "<已脱敏>".to_owned();
    }
    scrubbed
}

/// 把文本里每个 URL 的 query / fragment / userinfo 换成 `<已脱敏>`。
#[cfg(any(unix, test))]
fn scrub_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let Some(start) = find_url_start(rest) else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let end = tail
            .char_indices()
            .find(|(_, ch)| ch.is_whitespace() || matches!(ch, '"' | '\'' | ')' | ']' | '}'))
            .map(|(index, _)| index)
            .unwrap_or(tail.len());
        out.push_str(&scrub_one_url(&tail[..end]));
        rest = &tail[end..];
    }
    out
}

#[cfg(any(unix, test))]
fn find_url_start(text: &str) -> Option<usize> {
    [text.find("https://"), text.find("http://")]
        .into_iter()
        .flatten()
        .min()
}

#[cfg(any(unix, test))]
fn scrub_one_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    // userinfo（`user:pass@`）也不能留：只在 `@` 之前没有 `/` 时才算 userinfo。
    let rest = match rest.split_once('@') {
        Some((userinfo, after)) if !userinfo.contains('/') => after,
        _ => rest,
    };
    let path_end = rest.find(['?', '#']);
    let path = &rest[..path_end.unwrap_or(rest.len())];
    let path = scrub_path(path);
    if path_end.is_some() {
        format!("{scheme}://{path}?<已脱敏>")
    } else {
        format!("{scheme}://{path}")
    }
}

/// 令牌不只在 query 里：签名直链 / Plex 风格会把令牌**放进路径段**
/// （`/library/parts/1234/<base64>/file.mkv`、`/d/<hex>/stream`）。路径里长度
/// ≥ [`TOKEN_SEGMENT_MIN_LEN`] 的十六进制段或 base64 段一律当作令牌抹掉。
#[cfg(any(unix, test))]
fn scrub_path(path: &str) -> String {
    if !path.contains('/') {
        return path.to_owned();
    }
    let mut out = String::with_capacity(path.len());
    for (index, segment) in path.split('/').enumerate() {
        if index > 0 {
            out.push('/');
        }
        if looks_like_a_token(segment) {
            out.push_str("<已脱敏>");
        } else {
            out.push_str(segment);
        }
    }
    out
}

/// 路径段多长以上才可能是令牌（普通文件名 / id 都比它短）。
#[cfg(any(unix, test))]
const TOKEN_SEGMENT_MIN_LEN: usize = 24;

/// 这个路径段像不像一个令牌。
///
/// 两条判据（都要求长度 ≥ [`TOKEN_SEGMENT_MIN_LEN`]）：
/// 1. 全是十六进制字符（签名直链常见）；
/// 2. 全是 base64 字符**且含数字**（纯字母的普通单词 / 标题不抹，只有大小写数字
///    混排的长串才按令牌处理）。
#[cfg(any(unix, test))]
fn looks_like_a_token(segment: &str) -> bool {
    if segment.len() < TOKEN_SEGMENT_MIN_LEN {
        return false;
    }
    if segment.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return true;
    }
    let base64 = segment
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '/' | '=' | '-' | '_'));
    base64 && segment.chars().any(|ch| ch.is_ascii_digit())
}

/// 把命令交给 UI 线程执行，并等结果。
#[cfg(unix)]
fn run(command: Command, jobs: &mpsc::Sender<Job>) -> serde_json::Value {
    let (tx, rx) = mpsc::channel();
    if jobs.send((command.clone(), tx)).is_err() {
        return serde_json::json!({ "ok": false, "error": "界面已关闭" });
    }
    let timeout = command.reply_timeout();
    match rx.recv_timeout(timeout) {
        Ok(reply) => reply,
        Err(_) => serde_json::json!({
            "ok": false,
            "error": "命令执行超时",
            "timeout_s": timeout.as_secs(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_documented_commands() {
        assert_eq!(Command::parse(r#"{"cmd":"view"}"#), Ok(Command::View));
        assert_eq!(
            Command::parse(r#"{"cmd":"open","item":"42"}"#),
            Ok(Command::Open {
                item: "42".to_owned()
            })
        );
        assert_eq!(
            Command::parse(r#"{"cmd":"route","value":"detail","item":"42"}"#),
            Ok(Command::Route {
                value: "detail".to_owned(),
                item: Some("42".to_owned())
            })
        );
        assert_eq!(
            Command::parse(r#"{"cmd":"tab","library":"abc"}"#),
            Ok(Command::Tab {
                library: "abc".to_owned()
            })
        );
        // 文档口径：空串（或缺省）是首页，归一化成 `@home` 哨兵（R6-12）。
        assert_eq!(
            Command::parse(r#"{"cmd":"tab","library":""}"#),
            Ok(Command::Tab {
                library: crate::local::HOME_TAB_ID.to_owned()
            })
        );
        assert_eq!(
            Command::parse(r#"{"cmd":"tab"}"#),
            Ok(Command::Tab {
                library: crate::local::HOME_TAB_ID.to_owned()
            })
        );
        assert_eq!(
            Command::parse(r#"{"cmd":"tab","library":"@home"}"#),
            Ok(Command::Tab {
                library: "@home".to_owned()
            })
        );
        assert_eq!(
            Command::parse(r#"{"cmd":"search","term":"沙丘"}"#),
            Ok(Command::Search {
                term: "沙丘".to_owned(),
                page: false
            })
        );
        assert_eq!(
            Command::parse(r#"{"cmd":"search","term":"沙丘","page":true}"#),
            Ok(Command::Search {
                term: "沙丘".to_owned(),
                page: true
            })
        );
        assert_eq!(
            Command::parse(r#"{"cmd":"screenshot","path":"/tmp/a.png"}"#),
            Ok(Command::Screenshot {
                path: std::path::PathBuf::from("/tmp/a.png")
            })
        );
        assert_eq!(
            Command::parse(r#"{"cmd":"scrape","enable":true}"#),
            Ok(Command::Scrape { enable: true })
        );
        assert_eq!(
            Command::parse(r#"{"cmd":"scrape","enable":false}"#),
            Ok(Command::Scrape { enable: false })
        );
        assert_eq!(Command::parse(r#"{"cmd":"quit"}"#), Ok(Command::Quit));
        assert_eq!(Command::parse(r#"{"cmd":"targets"}"#), Ok(Command::Targets));
        assert_eq!(
            Command::parse(r#"{"cmd":"click","target":"library.sort"}"#),
            Ok(Command::Click {
                target: Some("library.sort".to_owned()),
                x: None,
                y: None
            })
        );
        assert_eq!(
            Command::parse(r#"{"cmd":"click","x":123,"y":45}"#),
            Ok(Command::Click {
                target: None,
                x: Some(123.0),
                y: Some(45.0)
            })
        );
        assert_eq!(
            Command::parse(r#"{"cmd":"hover","target":"home.row.continue.card.0"}"#),
            Ok(Command::Hover {
                target: Some("home.row.continue.card.0".to_owned()),
                x: None,
                y: None
            })
        );
        assert_eq!(
            Command::parse(r#"{"cmd":"scroll","x":400,"y":300,"dy":-360}"#),
            Ok(Command::Scroll {
                target: None,
                x: Some(400.0),
                y: Some(300.0),
                dx: 0.0,
                dy: -360.0
            })
        );
        // 按目标滚动：`dx` / `dy` 都可给；`dx` 缺省 0。
        assert_eq!(
            Command::parse(r#"{"cmd":"scroll","target":"library.grid","dy":360,"dx":12}"#),
            Ok(Command::Scroll {
                target: Some("library.grid".to_owned()),
                x: None,
                y: None,
                dx: 12.0,
                dy: 360.0
            })
        );
        assert_eq!(
            Command::parse(r#"{"cmd":"key","key":"Enter"}"#),
            Ok(Command::Key {
                key: "Enter".to_owned(),
                ctrl: false,
                shift: false,
            })
        );
        assert_eq!(
            Command::parse(r#"{"cmd":"key","key":"n","ctrl":true}"#),
            Ok(Command::Key {
                key: "n".to_owned(),
                ctrl: true,
                shift: false,
            })
        );
        assert_eq!(
            Command::parse(r#"{"cmd":"type","text":"沙丘"}"#),
            Ok(Command::Type {
                text: "沙丘".to_owned(),
                target: None,
            })
        );
        // 显式 `target`：先点这个输入框再打字。
        assert_eq!(
            Command::parse(r#"{"cmd":"type","text":"沙丘","target":"search.input"}"#),
            Ok(Command::Type {
                text: "沙丘".to_owned(),
                target: Some("search.input".to_owned()),
            })
        );
        assert_eq!(
            Command::parse(r#"{"cmd":"wait","ms":400}"#),
            Ok(Command::Wait { ms: 400 })
        );
        assert_eq!(Command::parse(r#"{"cmd":"sweep"}"#), Ok(Command::Sweep));
        assert_eq!(Command::parse(r#"{"cmd":"dead"}"#), Ok(Command::Dead));
    }

    #[test]
    fn settle_and_wait_flags_match_the_command() {
        assert!(Command::Targets.needs_settle());
        assert!(Command::Sweep.needs_settle());
        assert!(Command::Dead.needs_settle());
        // 按 id 操作也要等一拍：清单位置可能已经过期。
        assert!(
            Command::Type {
                text: "沙丘".to_owned(),
                target: Some("search.input".to_owned())
            }
            .needs_settle(),
            "type 带了 target 也要先等目标坐标刷新"
        );
        assert!(
            !Command::Type {
                text: "沙丘".to_owned(),
                target: None
            }
            .needs_settle(),
            "type 不带 target 是直接送给当前焦点，不需要坐标"
        );
        assert!(
            Command::Hover {
                target: Some("library.card.0".to_owned()),
                x: None,
                y: None
            }
            .needs_settle()
        );
        assert!(
            Command::Click {
                target: Some("library.sort".to_owned()),
                x: None,
                y: None
            }
            .needs_settle()
        );
        assert!(
            Command::Scroll {
                target: Some("library.grid".to_owned()),
                x: None,
                y: None,
                dx: 0.0,
                dy: -360.0
            }
            .needs_settle()
        );
        // 纯坐标的不需要（省 100ms）。
        assert!(
            !Command::Click {
                target: None,
                x: Some(1.0),
                y: Some(2.0)
            }
            .needs_settle()
        );
        assert!(!Command::View.needs_settle());
        assert_eq!(Command::Wait { ms: 400 }.wait_ms(), 400);
        assert_eq!(Command::View.wait_ms(), 0);
        // 上限 9s：调试线程等回信只有 10s。
        assert_eq!(Command::Wait { ms: 60_000 }.wait_ms(), 60_000);
        assert_eq!(
            Command::parse(r#"{"cmd":"wait","ms":60000}"#),
            Ok(Command::Wait { ms: 9_000 })
        );
    }

    #[test]
    fn rejects_bad_input_with_a_usable_message() {
        assert!(Command::parse("not json").unwrap_err().contains("JSON"));
        assert!(
            Command::parse(r#"{"cmd":"open"}"#)
                .unwrap_err()
                .contains("item")
        );
        assert!(
            Command::parse(r#"{"cmd":"nope"}"#)
                .unwrap_err()
                .contains("未知命令")
        );
        assert!(
            Command::parse(r#"{"cmd":"click"}"#)
                .unwrap_err()
                .contains("target")
        );
        assert!(
            Command::parse(r#"{"cmd":"click","x":1}"#)
                .unwrap_err()
                .contains("x")
        );
        // `scroll`：位置和滚动量缺一不可（只给位置等于什么都没滚）。
        assert!(
            Command::parse(r#"{"cmd":"scroll","x":1,"y":2}"#)
                .unwrap_err()
                .contains("dy")
        );
        assert!(
            Command::parse(r#"{"cmd":"scroll","dy":100}"#)
                .unwrap_err()
                .contains("target")
        );
        assert!(
            Command::parse(r#"{"cmd":"scroll","x":1,"y":2,"dy":0}"#)
                .unwrap_err()
                .contains("0")
        );
        assert!(
            Command::parse(r#"{"cmd":"key"}"#)
                .unwrap_err()
                .contains("key")
        );
        assert!(
            Command::parse(r#"{"cmd":"wait","ms":-1}"#)
                .unwrap_err()
                .contains("负")
        );
        assert!(
            Command::parse(r#"{"cmd":"scrape"}"#)
                .unwrap_err()
                .contains("enable")
        );
    }

    #[test]
    fn parses_the_new_debug_commands() {
        assert_eq!(
            Command::parse(r#"{"cmd":"play","item":"42"}"#),
            Ok(Command::Play {
                item: "42".to_owned(),
                source: None,
                resume: None,
            })
        );
        assert_eq!(
            Command::parse(r#"{"cmd":"play","item":"42","source":"src","resume":1500}"#),
            Ok(Command::Play {
                item: "42".to_owned(),
                source: Some("src".to_owned()),
                resume: Some(Duration::from_millis(1500)),
            })
        );
        assert!(Command::parse(r#"{"cmd":"play"}"#).is_err());
        assert!(Command::parse(r#"{"cmd":"play","item":"1","resume":-1}"#).is_err());
        assert_eq!(Command::parse(r#"{"cmd":"metrics"}"#), Ok(Command::Metrics));
        assert_eq!(
            Command::parse(r#"{"cmd":"capture","seconds":3.5,"path":"/tmp/c.png"}"#),
            Ok(Command::Capture {
                seconds: 3.5,
                path: Some(PathBuf::from("/tmp/c.png")),
                max_first_frame: None,
            })
        );
        assert_eq!(
            Command::parse(r#"{"cmd":"capture"}"#),
            Ok(Command::Capture {
                seconds: 5.0,
                path: None,
                max_first_frame: None,
            })
        );
        assert!(Command::parse(r#"{"cmd":"capture","seconds":0}"#).is_err());
        assert!(Command::parse(r#"{"cmd":"capture","seconds":301}"#).is_err());
        assert_eq!(Command::parse(r#"{"cmd":"servers"}"#), Ok(Command::Servers));
        assert_eq!(
            Command::parse(r#"{"cmd":"server","id":"srv"}"#),
            Ok(Command::Server {
                id: "srv".to_owned()
            })
        );
        assert!(Command::parse(r#"{"cmd":"server"}"#).is_err());
        assert_eq!(
            Command::parse(r#"{"cmd":"libraries"}"#),
            Ok(Command::Libraries)
        );
        assert_eq!(
            Command::parse(r#"{"cmd":"items","parent":"lib","limit":20,"search":"沙"}"#),
            Ok(Command::Items {
                parent: "lib".to_owned(),
                limit: Some(20),
                search: Some("沙".to_owned()),
            })
        );
        assert!(Command::parse(r#"{"cmd":"items"}"#).is_err());
        assert_eq!(
            Command::parse(r#"{"cmd":"info","item":"42","remote":true}"#),
            Ok(Command::Info {
                item: "42".to_owned(),
                remote: true,
            })
        );
        assert_eq!(
            Command::parse(r#"{"cmd":"info","item":"42"}"#),
            Ok(Command::Info {
                item: "42".to_owned(),
                remote: false,
            })
        );
        assert_eq!(
            Command::parse(r#"{"cmd":"refresh","scope":"home"}"#),
            Ok(Command::Refresh {
                scope: RefreshScope::Home,
                force: false,
            })
        );
        assert_eq!(
            Command::parse(r#"{"cmd":"refresh"}"#),
            Ok(Command::Refresh {
                scope: RefreshScope::Full,
                force: false,
            })
        );
        assert_eq!(
            Command::parse(r#"{"cmd":"refresh","scope":"full","force":true}"#),
            Ok(Command::Refresh {
                scope: RefreshScope::Full,
                force: true,
            })
        );
        assert!(Command::parse(r#"{"cmd":"refresh","scope":"all"}"#).is_err());
        assert_eq!(
            Command::parse(r#"{"cmd":"offline","enable":true}"#),
            Ok(Command::Offline { enable: true })
        );
        assert!(Command::parse(r#"{"cmd":"offline"}"#).is_err());
        assert_eq!(
            Command::parse(r#"{"cmd":"log","level":"debug","target":"nova_playback_mpv"}"#),
            Ok(Command::Log {
                level: "debug".to_owned(),
                target: Some("nova_playback_mpv".to_owned()),
            })
        );
        assert!(Command::parse(r#"{"cmd":"log","level":"loud"}"#).is_err());
        assert_eq!(Command::parse(r#"{"cmd":"timings"}"#), Ok(Command::Timings));
    }

    /// 安全回归：**每一条命令**的回包都经过脱敏，输出里不出现令牌标记。
    ///
    /// 现实里的泄漏路径是"某个字段顺手带上了服务端地址 / 直链"——所以这里给每条
    /// 命令喂一份最坏情况的回包（URL 带 `api_key`、头里带 `X-Emby-Token`、
    /// 错误文案里带 `token=`），断言整份输出里一个标记都不剩。
    #[test]
    fn every_command_reply_is_redacted() {
        const MARKERS: [&str; 4] = ["api_key=", "X-Emby-Token", "AccessToken", "token="];
        for command in Command::all_for_security_test() {
            let reply = serde_json::json!({
                "ok": true,
                "command": command.name(),
                "host": "https://link00.okemby.org:8443/emby",
                "url": "https://h/videos/1/stream?api_key=SECRET&X-Emby-Token=SECRET",
                "playlist": "http://u:pass@h:8096/v/2?token=SECRET",
                "error": "请求失败：AccessToken=SECRET；X-Emby-Token: SECRET",
                "nested": { "headers": ["Authorization: Bearer SECRET"] },
            });
            let clean = sanitize(reply).to_string();
            for marker in MARKERS {
                assert!(
                    !clean.to_lowercase().contains(&marker.to_lowercase()),
                    "{} 的回包泄漏了 `{marker}`：{clean}",
                    command.name()
                );
            }
            assert!(
                !clean.contains("SECRET"),
                "{} 泄漏了令牌：{clean}",
                command.name()
            );
            // 结构不能动：脚本靠字段名读结果。
            let parsed: serde_json::Value = serde_json::from_str(&clean).expect("仍是 JSON");
            assert_eq!(parsed["command"], serde_json::json!(command.name()));
        }
    }

    #[test]
    fn sanitize_keeps_plain_urls_and_redacts_queries() {
        assert_eq!(scrub_text("http://h:8096/emby"), "http://h:8096/emby");
        assert_eq!(
            scrub_text("http://h:8096/v/1?api_key=x"),
            "http://h:8096/v/1?<已脱敏>",
            "URL 的 query 换掉，令牌不再出现"
        );
        assert_eq!(
            scrub_text("请求失败：X-Emby-Token 无效"),
            "<已脱敏>",
            "非 URL 文本里出现令牌标记时整句删除"
        );
        assert_eq!(
            scrub_text("https://h:8443/v/1?static=true"),
            "https://h:8443/v/1?<已脱敏>"
        );
        assert_eq!(
            scrub_text("见 https://h/v?token=a 与 http://h:8096/emby"),
            "见 https://h/v?<已脱敏> 与 http://h:8096/emby"
        );
    }

    /// 复审 🟡：令牌标记补上 Plex / OAuth / 签名直链的写法，`password` 也不能漏。
    #[test]
    fn sanitize_covers_plex_signature_and_password_markers() {
        // 非 URL 文本（错误文案 / 表单内容）：整句删掉。
        for text in [
            "请求失败：X-Plex-Token 无效",
            "form: username=u&password=abc",
            "Access-Token: access_token",
        ] {
            assert_eq!(scrub_text(text), "<已脱敏>", "{text}");
        }
        // URL：query 换成占位符（比整句删掉更便于排查）。
        for url in [
            "https://h/v?signature=abc",
            "https://h/v?access_token=abc",
            "https://h/v?AccessToken=abc",
            "https://h/v?api_key=abc",
        ] {
            assert_eq!(scrub_text(url), "https://h/v?<已脱敏>", "{url}");
        }
    }

    /// 复审 🟡：令牌也可能嵌在 URL **路径**里（签名直链 / Plex 风格），
    /// 长度 ≥ 24 的十六进制段或「含数字的 base64 段」一律当作令牌抹掉；
    /// 普通的长库名与带扩展名的文件名要留着。
    #[test]
    fn long_token_like_path_segments_are_redacted() {
        assert_eq!(
            scrub_text("https://h/library/parts/9f86d081884c7d659a2feaa0c55ad015/file.mkv"),
            "https://h/library/parts/<已脱敏>/file.mkv",
            "十六进制签名段"
        );
        assert_eq!(
            scrub_text("https://h/d/AbCdEf0123456789AbCdEf0123456789/stream"),
            "https://h/d/<已脱敏>/stream",
            "含数字的 base64 段"
        );
        // 不抹：普通的长库名（纯字母）、正常文件名、短 id。
        for url in [
            "https://h/library/SomeVeryLongLibraryName/file.mkv",
            "https://h/library/Documentaries2024/file.mkv",
            "https://h/videos/1/stream",
            "https://h/library/parts/abc/file.mkv",
        ] {
            assert_eq!(scrub_text(url), url, "{url}");
        }
        // query 仍然整体抹掉，和路径处理互不影响。
        assert_eq!(
            scrub_text(
                "https://h/library/parts/9f86d081884c7d659a2feaa0c55ad015/f.mkv?static=true"
            ),
            "https://h/library/parts/<已脱敏>/f.mkv?<已脱敏>"
        );
    }

    /// 复审 🟡：发布构建里 `offline` / `scrape` 在**解析阶段**就被拒（命令表里没有）
    /// ——不是等执行到 UI 线程才回「release 不支持」。
    ///
    /// 只在 release 下跑：`cargo test --release -p nova-app debug::`
    #[cfg(not(debug_assertions))]
    #[test]
    fn release_build_rejects_debug_only_commands_at_parse_time() {
        for line in [
            r#"{"cmd":"offline","enable":true}"#,
            r#"{"cmd":"scrape","enable":true}"#,
        ] {
            let error = Command::parse(line).expect_err("{line} 在发布构建里必须被拒绝");
            assert!(error.contains("只在调试构建里开放"), "{error}");
        }
    }

    /// 调试构建里这两条命令照常能解析（否则上面那条 release 用例会"空过"）。
    #[cfg(debug_assertions)]
    #[test]
    fn debug_build_accepts_debug_only_commands() {
        assert_eq!(
            Command::parse(r#"{"cmd":"offline","enable":true}"#),
            Ok(Command::Offline { enable: true })
        );
        assert_eq!(
            Command::parse(r#"{"cmd":"scrape","enable":true}"#),
            Ok(Command::Scrape { enable: true })
        );
    }

    /// 复审 🟡：调试 socket 只给当前用户（新建文件受 umask 影响，可能是 0644）。
    #[cfg(unix)]
    #[test]
    fn the_debug_socket_is_private_to_the_user() {
        let dir = tempfile::tempdir().expect("临时目录");
        let path = dir.path().join("nova.sock");
        let (jobs, _inbox) = std::sync::mpsc::channel();
        serve(path.clone(), jobs).expect("Unix socket 应当可用");
        let mode = std::fs::metadata(&path)
            .expect("socket 已创建")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "调试通道不能被同机的其他用户连上");
        let _ = std::fs::remove_file(&path);
    }

    /// Windows：没有经过访问控制验证的本地 IPC 就不开放，且不能留下任何文件。
    #[cfg(windows)]
    #[test]
    fn windows_debug_endpoint_is_explicitly_unsupported() {
        let dir = tempfile::tempdir().expect("临时目录");
        let path = dir.path().join("nova-debug.txt");
        let (jobs, _inbox) = std::sync::mpsc::channel();
        let result = serve(path.clone(), jobs);
        assert!(result.is_err(), "Windows 必须显式失败，不能假装通道可用");
        assert!(!path.exists(), "失败时不能写端口/令牌文件");
    }
}
