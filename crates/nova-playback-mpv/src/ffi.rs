// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! **本 crate 唯一允许 `unsafe` 的模块。**
//!
//! 里面装三样东西：
//!
//! 1. [`Handle`]：`mpv_handle` 的薄封装（option / property / command / 事件）。
//! 2. [`RenderContext`]：`mpv_render_context`（OpenGL render API）的封装与生命周期。
//! 3. GL 函数指针的装载（[`load_gl_functions`]）与 mpv 要的 `get_proc_address` 回调
//!    （[`mpv_get_proc_address`]）。**不链接** `libGL`/`libEGL`：所有入口点都从宿主给的
//!    loader（Slint 的 `GraphicsAPI::NativeOpenGL::get_proc_address`）解析，离开 loader
//!    作用域之后的兜底入口点按平台取：Linux `eglGetProcAddress`、Windows
//!    `wglGetProcAddress`、macOS `dlsym`（见表 `docs/playback-platforms.md`）。
//!
//! 为什么不直接用 safe 封装 `libmpv2 = "7.0.1"`：它的 `RenderParamApiType` 只有 `OpenGl`、
//! `RenderParam` 里没有 `OPENGL_INIT_PARAMS`，且 `render()` 把目标参数硬编码成 FBO+FlipY，
//! 无法把 `DRM_DISPLAY_V2` 交给 mpv（VAAPI 零拷贝必需）。
//!
//! # 生命周期契约（ADR-0001「复用前必须加固」逐条落地）
//!
//! - [`RenderContext`] 用显式 `impl Drop`：**先**注销 update 回调、**再**释放 context、
//!   最后才让 `Arc<FrameSignal>` 落地；不依赖字段声明顺序。
//! - [`Handle`] 的 `Drop` 只做 `mpv_terminate_destroy`，调用方（`engine`）保证 render
//!   context 已经在此之前释放（render.h 要求）。
//! - 所有来自 libmpv 的指针在用之前判空；`mpv_event_*`/`mpv_node` 的数据只在事件有效期内
//!   读取并立刻拷贝成 Rust 拥有所有权的类型。
//! - 尺寸 → 字节数的乘法一律 `checked_mul`（见 `gl` 模块），这里对 `c_int` 转换做上界检查。

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub(crate) use libmpv2_sys as raw;

/// 把 libmpv 的错误码转成可读字符串（纯诊断用，绝不进界面文案）。
pub(crate) fn error_string(code: c_int) -> String {
    // SAFETY: mpv_error_string() 对任意 c_int 都返回指向静态 C 字符串的非空指针，
    // 不需要也不允许释放。
    let p = unsafe { raw::mpv_error_string(code) };
    if p.is_null() {
        return format!("error {code}");
    }
    // SAFETY: 见上，指针非空且以 NUL 结尾；静态数据，无生命周期问题。
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

/// libmpv 的约定：返回负数为错误码。
fn check(rc: c_int, what: &str) -> Result<(), String> {
    if rc < 0 {
        Err(format!("{what} 失败: {} (error {rc})", error_string(rc)))
    } else {
        Ok(())
    }
}

/// 一条 libmpv 日志（已拷贝成 Rust 字符串）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LogLine {
    pub prefix: String,
    pub level: String,
    pub text: String,
}

/// `MPV_EVENT_*` 里本引擎关心的子集，字段已全部拷贝出 libmpv 的所有权范围。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum MpvEvent {
    StartFile,
    FileLoaded,
    VideoReconfig,
    PlaybackRestart,
    Idle,
    EndFile {
        reason: EndFileReason,
        /// `MPV_END_FILE_REASON_ERROR` 时是 `MPV_ERROR_*` 码，其余为 0。
        error: c_int,
    },
    PropertyChange {
        id: u64,
        value: PropValue,
    },
    Log(LogLine),
    Other(u32),
}

/// `mpv_end_file_reason`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EndFileReason {
    /// 正常播放到结尾。
    Eof,
    /// 被 `loadfile` / `stop` 打断（换片、关闭）。
    Stop,
    /// 播放中途出错。
    Error,
    /// 其他（重定向、quit 等）。
    Other,
}

/// 被观察属性的值（已转换成本 crate 自己的类型）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PropValue {
    /// 属性当前不可用（mpv 给 `MPV_FORMAT_NONE`）。
    Unavailable,
    Flag(bool),
    Double(f64),
    Int(i64),
    String(String),
    /// `track-list` 之类的 NODE：这里只解析成轨道列表。
    Tracks(Vec<RawTrack>),
}

/// 轨道类型（mpv 的 `track-list[i].type`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrackKind {
    Video,
    Audio,
    Subtitle,
    Other,
}

/// `track-list` 里的一条轨道（已拷贝成 Rust 类型，不含任何指针）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RawTrack {
    pub id: u32,
    pub kind: TrackKind,
    pub codec: String,
    pub lang: Option<String>,
    pub title: Option<String>,
    pub is_default: bool,
    pub is_forced: bool,
    pub is_external: bool,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub channels: Option<u16>,
    pub sample_rate: Option<u32>,
    pub frame_rate: Option<f32>,
}

/// 一个 `MPV_FORMAT_NODE_MAP` 属性（`demuxer-cache-state` 这类）的只读快照。
///
/// 数据是**安全的自有值**：已经解析成 `serde_json::Value`，不持有任何 mpv 指针。
/// 只提供标量子项的读取；嵌套的 map / 数组（`ts-per-stream`、`seekable-ranges`）留在
/// `Value` 里，本 crate 不消费。
pub(crate) struct NodeMap(serde_json::Value);

impl NodeMap {
    /// 整数子项（`MPV_FORMAT_INT64`）。也接受 `MPV_FORMAT_DOUBLE`：mpv 的 JSON 输出对
    /// 浮点值写 `1.560000` 这样的字面量，`as_i64` 拿不到，这里按 `f64` 取值再截断。
    ///
    /// 没有这个键 / 不是数字 → `None`（调用方用 `None` 表示“读不到”，不要用 0 冒充）。
    pub(crate) fn int(&self, key: &str) -> Option<i64> {
        match self.0.get(key)? {
            serde_json::Value::Number(number) => number
                .as_i64()
                .or_else(|| number.as_f64().filter(|v| v.is_finite()).map(|v| v as i64)),
            _ => None,
        }
    }

    /// 布尔子项（`MPV_FORMAT_FLAG`，mpv 的 JSON 输出是 `true` / `false`）。
    pub(crate) fn flag(&self, key: &str) -> Option<bool> {
        self.0.get(key)?.as_bool()
    }
}

/// 把 mpv 给 NODE_MAP 生成的 JSON 文本解析成 [`NodeMap`]（见 `Handle::node_map`）。
///
/// 解析失败 → `None`：宁可报“读不到”，也不要拿半份数据去驱动缓存/网络看门狗。
fn parse_node_map(text: &str) -> Option<NodeMap> {
    serde_json::from_str(text).ok().map(NodeMap)
}

/// `mpv_set_option_string` 的失败原因。
///
/// 为什么不是 `String`：调用方要按 **libmpv 的错误码**分支——`nova-playback-mpv`
/// 对 `MPV_ERROR_OPTION_NOT_FOUND` 有一条窄例外（这份构建没编 lua 时，
/// `load-scripts` / `ytdl` 本来就不存在）。错误码与文案从同一个格式化结果里拿
/// 就分不开码了，所以把 `rc` 一起带出来。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OptionError {
    /// 参数在进 libmpv 之前就被拒（含 NUL 字节），没有错误码。
    Invalid(String),
    /// libmpv 返回的负数错误码与可读文案。
    Mpv { rc: c_int, message: String },
}

impl OptionError {
    /// libmpv 的原始错误码；`Invalid` 时是 `None`（压根没走到 libmpv）。
    pub(crate) fn rc(&self) -> Option<c_int> {
        match self {
            Self::Invalid(_) => None,
            Self::Mpv { rc, .. } => Some(*rc),
        }
    }
}

impl std::fmt::Display for OptionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) => f.write_str(message),
            Self::Mpv { message, .. } => f.write_str(message),
        }
    }
}

/// 一个 mpv core 的句柄（`mpv_handle`）。
///
/// libmpv 的 client API 是线程安全的（client.h「Threading」）：除 `mpv_wait_event` 之外的
/// 调用可以来自任意线程。本 crate 只让 worker 线程调 `wait_event`，GL 线程只用它创建/释放
/// render context，因此这个 `Send + Sync` 是有依据的。
pub(crate) struct Handle {
    ctx: *mut raw::mpv_handle,
}

// SAFETY: 见类型文档。mpv_handle 由 libmpv 内部加锁，本 crate 保证同一时刻只有一个线程
// 在 wait_event（worker 线程），其他调用（property/command/render context 创建）都只是
// 一次性的 FFI 调用。
unsafe impl Send for Handle {}
// SAFETY: 同上。
unsafe impl Sync for Handle {}

impl Handle {
    pub(crate) fn create() -> Result<Self, String> {
        // SAFETY: 无入参，只分配一个新的 mpv core；返回 NULL 表示失败（OOM）。
        let ctx = unsafe { raw::mpv_create() };
        if ctx.is_null() {
            return Err("mpv_create() 返回 NULL".to_string());
        }
        Ok(Self { ctx })
    }

    /// 设置 option。必须在 [`Handle::initialize`] 之前调用（之后同名项变成属性）。
    ///
    /// 失败时返回的 [`OptionError`] 带着 libmpv 的原始错误码。
    pub(crate) fn set_option(&self, name: &str, value: &str) -> Result<(), OptionError> {
        let cname =
            CString::new(name).map_err(|e| OptionError::Invalid(format!("option 名非法: {e}")))?;
        let cvalue =
            CString::new(value).map_err(|e| OptionError::Invalid(format!("option 值非法: {e}")))?;
        // SAFETY: 两个指针都指向本次调用期间存活的 NUL 结尾字符串；初始化前设置的是 option，
        // libmpv 会复制其内容，不保留指针。
        let rc = unsafe { raw::mpv_set_option_string(self.ctx, cname.as_ptr(), cvalue.as_ptr()) };
        check(rc, &format!("mpv_set_option_string({name})"))
            .map_err(|message| OptionError::Mpv { rc, message })
    }

    pub(crate) fn initialize(&self) -> Result<(), String> {
        // SAFETY: self.ctx 来自 mpv_create()，且只在 Drop 里 destroy，此处必然有效。
        check(unsafe { raw::mpv_initialize(self.ctx) }, "mpv_initialize")
    }

    /// 让 libmpv 把日志以 `MPV_EVENT_LOG_MESSAGE` 发过来（libmpv 默认不发）。
    pub(crate) fn request_log_messages(&self, min_level: &str) -> Result<(), String> {
        let level = CString::new(min_level).map_err(|e| format!("日志级别非法: {e}"))?;
        // SAFETY: level 是本次调用期间存活的 NUL 结尾字符串；libmpv 复制其内容。
        check(
            unsafe { raw::mpv_request_log_messages(self.ctx, level.as_ptr()) },
            "mpv_request_log_messages",
        )
    }

    /// 执行一条命令（参数用 `&str`，内部转成 NUL 结尾数组）。
    pub(crate) fn command(&self, args: &[&str]) -> Result<(), String> {
        let owned: Vec<CString> = args
            .iter()
            .map(|a| CString::new(*a).map_err(|e| format!("命令参数非法: {e}")))
            .collect::<Result<_, _>>()?;
        let mut ptrs: Vec<*const c_char> = owned.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(ptr::null()); // libmpv 要求 NULL 结尾的 char* 数组
        // SAFETY: ptrs 以 NULL 结尾，其余元素指向 owned 里的 NUL 结尾字符串；
        // owned 活到调用结束，libmpv 不会保留这些指针。
        check(
            unsafe { raw::mpv_command(self.ctx, ptrs.as_mut_ptr()) },
            "mpv_command",
        )
    }

    /// 设属性（字符串形式；mpv 自己按属性的类型解析）。
    pub(crate) fn set_property_string(&self, name: &str, value: &str) -> Result<(), String> {
        let name = CString::new(name).map_err(|e| format!("属性名非法: {e}"))?;
        let value = CString::new(value).map_err(|e| format!("属性值非法: {e}"))?;
        // SAFETY: 两个 NUL 结尾字符串在调用期间有效；libmpv 复制属性值。
        check(
            unsafe { raw::mpv_set_property_string(self.ctx, name.as_ptr(), value.as_ptr()) },
            &format!(
                "mpv_set_property_string({name_str})",
                name_str = name.to_string_lossy()
            ),
        )
    }

    /// 读字符串属性；属性不存在或无法转换时返回 `None`。
    pub(crate) fn get_string(&self, name: &str) -> Option<String> {
        let name = CString::new(name).ok()?;
        // SAFETY: name 是存活的 NUL 结尾字符串；返回 NULL 表示属性不存在/不可转换。
        let p = unsafe { raw::mpv_get_property_string(self.ctx, name.as_ptr()) };
        if p.is_null() {
            return None;
        }
        // SAFETY: 非空时 libmpv 返回堆分配的 NUL 结尾字符串，所有权交给调用方。
        let text = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
        // SAFETY: 该内存由 mpv_get_property_string 分配，必须用 mpv_free 释放一次，
        // 释放后不再使用 p。
        unsafe { raw::mpv_free(p as *mut c_void) };
        Some(text)
    }

    fn get_num(&self, name: &str, format: raw::mpv_format, out: *mut c_void) -> Option<()> {
        let name = CString::new(name).ok()?;
        // SAFETY: `out` 指向调用方栈上的 i64/f64，与 `format` 匹配；name 是存活的 C 字符串。
        let rc = unsafe { raw::mpv_get_property(self.ctx, name.as_ptr(), format, out) };
        (rc >= 0).then_some(())
    }

    pub(crate) fn get_i64(&self, name: &str) -> Option<i64> {
        let mut out: i64 = 0;
        self.get_num(
            name,
            raw::mpv_format_MPV_FORMAT_INT64,
            &mut out as *mut i64 as *mut c_void,
        )?;
        Some(out)
    }

    /// 读浮点属性（`demuxer-cache-duration` 这类秒数）；读不到返回 `None`。
    pub(crate) fn get_f64(&self, name: &str) -> Option<f64> {
        let mut out: f64 = 0.0;
        self.get_num(
            name,
            raw::mpv_format_MPV_FORMAT_DOUBLE,
            &mut out as *mut f64 as *mut c_void,
        )?;
        Some(out)
    }

    /// 读一个 `MPV_FORMAT_NODE_MAP` 属性（`demuxer-cache-state` 这类）的只读快照：
    /// 一次 `get_string` + 一次 JSON 解析，拿到的全是安全的自有数据。
    ///
    /// 为什么不用 `属性/子键`：mpv 0.42 **不支持**这种写法（实测
    /// `get_property demuxer-cache-state/fw-bytes`、`.../total-bytes`、`.../eof` 都回
    /// `error accessing property`，Lua 的 `mp.get_property()` 同一条路径）。
    ///
    /// 为什么也不用 `MPV_FORMAT_NODE`：那需要 `mpv_get_property(MPV_FORMAT_NODE)` +
    /// 裸指针遍历 + `mpv_free_node_contents`，本 crate 只在 `track_list` 那里开了这一处
    /// 读取/释放边界，不为一个诊断字段再加一处（项目硬约束：不新增 unsafe）。
    ///
    /// client.h「mpv_get_property」明确：`MPV_FORMAT_STRING` 对这类属性 “invokes a
    /// string formatter”。mpv 0.42 实测（本地 HTTP 流，见 `docs/debugging.md`
    /// 「net：网络与缓存」）输出的就是这个 JSON：
    ///
    /// ```text
    /// {"cache-end":19.960000,"reader-pts":1.600000,"cache-duration":18.360000,
    ///  "eof":true,"underrun":false,"idle":true,"total-bytes":2755040,
    ///  "fw-bytes":2538704,"raw-input-rate":2262052,"ts-per-stream":[…],
    ///  "bof-cached":true,"eof-cached":true,"seekable-ranges":[…]}
    /// ```
    ///
    /// 属性不可用 / JSON 解析失败 → `None`；解析出来不是 map（比如数组）时，子项查找
    /// 一律也是 `None`——“读不到”就是 `None`，不拿 0 冒充。
    pub(crate) fn node_map(&self, name: &str) -> Option<NodeMap> {
        parse_node_map(&self.get_string(name)?)
    }

    /// 观察一个属性；`id` 会作为事件的 `reply_userdata` 回来。
    pub(crate) fn observe(
        &self,
        id: u64,
        name: &str,
        format: raw::mpv_format,
    ) -> Result<(), String> {
        let name = CString::new(name).map_err(|e| format!("属性名非法: {e}"))?;
        // SAFETY: name 是存活的 NUL 结尾字符串；libmpv 复制属性名。
        check(
            unsafe { raw::mpv_observe_property(self.ctx, id, name.as_ptr(), format) },
            &format!(
                "mpv_observe_property({name_str})",
                name_str = name.to_string_lossy()
            ),
        )
    }

    /// 读整个 `track-list`（`MPV_FORMAT_NODE`），解析成 Rust 类型后立刻释放 node 内容。
    pub(crate) fn track_list(&self) -> Option<Vec<RawTrack>> {
        let name = CString::new("track-list").ok()?;
        // mpv_node 是 POD：全零等于 MPV_FORMAT_NONE（=0），是合法的初值。
        let mut node: raw::mpv_node = raw::mpv_node {
            u: raw::mpv_node__bindgen_ty_1 { int64: 0 },
            format: raw::mpv_format_MPV_FORMAT_NONE,
        };
        // SAFETY: node 在调用期间有效且可写；MPV_FORMAT_NODE 要求 data 指向 mpv_node。
        let rc = unsafe {
            raw::mpv_get_property(
                self.ctx,
                name.as_ptr(),
                raw::mpv_format_MPV_FORMAT_NODE,
                &mut node as *mut raw::mpv_node as *mut c_void,
            )
        };
        if rc < 0 {
            return None;
        }
        // SAFETY: 上面拿到的 node 由 mpv 分配内部存储，只在 mpv_free_node_contents 之前有效；
        // parse_track_list 只读它并在返回前把每个字段拷贝成 String/u32。
        let tracks = unsafe { parse_track_list(&node) };
        // SAFETY: node 由 mpv_get_property(MPV_FORMAT_NODE) 填充，必须且只能释放一次；
        // 之后不再触碰 node。
        unsafe { raw::mpv_free_node_contents(&mut node) };
        Some(tracks)
    }

    /// 取一个事件；`timeout` 秒内没有事件时返回 `None`。
    pub(crate) fn wait_event(&self, timeout: f64) -> Option<MpvEvent> {
        // SAFETY: self.ctx 有效；返回值由 libmpv 拥有，只在下次 mpv_wait_event 前有效，
        // 所以这里立刻把需要的字段拷贝出来，不保存指针。
        let ev = unsafe { raw::mpv_wait_event(self.ctx, timeout) };
        if ev.is_null() {
            return None;
        }
        // SAFETY: 非空指针指向 libmpv 拥有的 mpv_event，在本函数内保持有效。
        let ev = unsafe { &*ev };
        let id = ev.event_id;
        if id == raw::mpv_event_id_MPV_EVENT_NONE {
            return None;
        }
        Some(match id {
            raw::mpv_event_id_MPV_EVENT_START_FILE => MpvEvent::StartFile,
            raw::mpv_event_id_MPV_EVENT_FILE_LOADED => MpvEvent::FileLoaded,
            raw::mpv_event_id_MPV_EVENT_VIDEO_RECONFIG => MpvEvent::VideoReconfig,
            raw::mpv_event_id_MPV_EVENT_PLAYBACK_RESTART => MpvEvent::PlaybackRestart,
            raw::mpv_event_id_MPV_EVENT_IDLE => MpvEvent::Idle,
            raw::mpv_event_id_MPV_EVENT_LOG_MESSAGE => {
                if ev.data.is_null() {
                    return Some(MpvEvent::Other(id));
                }
                // SAFETY: LOG_MESSAGE 的 data 指向 mpv_event_log_message；三个字符串字段都由
                // libmpv 拥有，只在本次事件有效期内可读，所以立刻拷成 String。
                let m = unsafe { &*(ev.data as *const raw::mpv_event_log_message) };
                MpvEvent::Log(LogLine {
                    prefix: cstr_lossy(m.prefix),
                    level: cstr_lossy(m.level),
                    text: cstr_lossy(m.text),
                })
            }
            raw::mpv_event_id_MPV_EVENT_END_FILE => {
                if ev.data.is_null() {
                    // 协议上 data 必然指向 mpv_event_end_file，但解引用空指针是 UB；
                    // 宁可当成"未知结束"，也不在这里崩溃。
                    return Some(MpvEvent::EndFile {
                        reason: EndFileReason::Other,
                        error: 0,
                    });
                }
                // SAFETY: END_FILE 的 data 按 client.h 约定指向 mpv_event_end_file；
                // 只读两个标量字段，指针不越出本次事件的有效期。
                let ef = unsafe { &*(ev.data as *const raw::mpv_event_end_file) };
                let reason = if ef.reason == raw::mpv_end_file_reason_MPV_END_FILE_REASON_EOF {
                    EndFileReason::Eof
                } else if ef.reason == raw::mpv_end_file_reason_MPV_END_FILE_REASON_STOP {
                    EndFileReason::Stop
                } else if ef.reason == raw::mpv_end_file_reason_MPV_END_FILE_REASON_ERROR {
                    EndFileReason::Error
                } else {
                    EndFileReason::Other
                };
                MpvEvent::EndFile {
                    reason,
                    error: ef.error,
                }
            }
            raw::mpv_event_id_MPV_EVENT_PROPERTY_CHANGE => {
                if ev.data.is_null() {
                    return Some(MpvEvent::Other(id));
                }
                // SAFETY: PROPERTY_CHANGE 的 data 指向 mpv_event_property，仅本函数内有效。
                let prop = unsafe { &*(ev.data as *const raw::mpv_event_property) };
                // SAFETY: prop.data 的布局由 prop.format 决定（见 client.h），
                // convert_property 逐种情况判空后读取。
                let value = unsafe { convert_property(prop) };
                MpvEvent::PropertyChange {
                    id: ev.reply_userdata,
                    value,
                }
            }
            other => MpvEvent::Other(other),
        })
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        if self.ctx.is_null() {
            return;
        }
        // SAFETY: ctx 由 mpv_create() 创建且尚未销毁。调用方（engine::shutdown）保证
        // render context 已经在**调用本函数之前**释放（render.h 的硬要求）。
        // mpv_terminate_destroy 会阻塞到 core 线程退出并销毁对象。
        unsafe { raw::mpv_terminate_destroy(self.ctx) };
        self.ctx = ptr::null_mut();
    }
}

/// 把可能为 NULL 的 C 字符串转成 `String`（诊断用，丢字符不致命）。
fn cstr_lossy(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: 调用方保证非空指针指向 NUL 结尾的字符串。
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

/// 观察到的属性值 → [`PropValue`]。
///
/// # Safety
/// 调用方保证 `prop.data` 与 `prop.format` 匹配（client.h「Property expansion」）。
unsafe fn convert_property(prop: &raw::mpv_event_property) -> PropValue {
    if prop.data.is_null() || prop.format == raw::mpv_format_MPV_FORMAT_NONE {
        return PropValue::Unavailable;
    }
    if prop.format == raw::mpv_format_MPV_FORMAT_FLAG {
        // SAFETY: MPV_FORMAT_FLAG 的 data 指向 int（非 0 为真）。
        let flag = unsafe { *(prop.data as *const c_int) };
        return PropValue::Flag(flag != 0);
    }
    if prop.format == raw::mpv_format_MPV_FORMAT_DOUBLE {
        // SAFETY: MPV_FORMAT_DOUBLE 的 data 指向 f64。
        return PropValue::Double(unsafe { *(prop.data as *const f64) });
    }
    if prop.format == raw::mpv_format_MPV_FORMAT_INT64 {
        // SAFETY: MPV_FORMAT_INT64 的 data 指向 i64。
        return PropValue::Int(unsafe { *(prop.data as *const i64) });
    }
    if prop.format == raw::mpv_format_MPV_FORMAT_STRING {
        // SAFETY: MPV_FORMAT_STRING 的 data 指向 char*（client.h 明确：
        // `char *value = *(char **)(event_property->data)`）。
        let s = unsafe { *(prop.data as *const *const c_char) };
        return PropValue::String(cstr_lossy(s));
    }
    if prop.format == raw::mpv_format_MPV_FORMAT_NODE {
        // SAFETY: MPV_FORMAT_NODE 的 data 指向 mpv_node，只在本次事件内有效。
        return PropValue::Tracks(unsafe { parse_track_list(prop.data as *const raw::mpv_node) });
    }
    PropValue::Unavailable
}

/// 把 `MPV_FORMAT_NODE` 的 `track-list` 拷贝成 `Vec<RawTrack>`。
///
/// # Safety
/// `node` 必须指向一个有效的 `mpv_node`（由 mpv 拥有，调用期间有效）。
unsafe fn parse_track_list(node: *const raw::mpv_node) -> Vec<RawTrack> {
    if node.is_null() {
        return Vec::new();
    }
    // SAFETY: 调用方保证 node 非空且有效；只读 format 字段。
    let root = unsafe { &*node };
    if root.format != raw::mpv_format_MPV_FORMAT_NODE_ARRAY {
        return Vec::new();
    }
    // SAFETY: root 是有效的 mpv_node（调用方保证），只读 format 与 u.list。
    let Some((values, num)) = (unsafe { node_list(root) }) else {
        return Vec::new();
    };
    let mut tracks = Vec::with_capacity(num);
    for index in 0..num {
        // SAFETY: node_list 返回的 values 区间长度为 num，index < num，所以指针有效。
        let item = unsafe { values.add(index) };
        // SAFETY: item 是数组内的合法元素。
        // SAFETY: item 指向数组内合法元素；node_map 只读 map 的键值指针。
        let Some((keys, values, count)) = (unsafe { node_map(&*item) }) else {
            continue;
        };
        let mut track = RawTrack {
            id: 0,
            kind: TrackKind::Other,
            codec: String::new(),
            lang: None,
            title: None,
            is_default: false,
            is_forced: false,
            is_external: false,
            width: None,
            height: None,
            channels: None,
            sample_rate: None,
            frame_rate: None,
        };
        for field in 0..count {
            let Some((key, value)) = (unsafe { map_entry(keys, values, count, field) }) else {
                continue;
            };
            match key.as_str() {
                "id" => {
                    if let Some(v) = unsafe { node_i64(value) } {
                        track.id = u32::try_from(v).unwrap_or(0);
                    }
                }
                "type" => {
                    track.kind = match unsafe { node_string(value) }.as_deref() {
                        Some("video") => TrackKind::Video,
                        Some("audio") => TrackKind::Audio,
                        Some("sub") => TrackKind::Subtitle,
                        _ => TrackKind::Other,
                    };
                }
                "codec" => track.codec = unsafe { node_string(value) }.unwrap_or_default(),
                "lang" => track.lang = unsafe { node_string(value) },
                "title" => track.title = unsafe { node_string(value) },
                "default" => track.is_default = unsafe { node_flag(value) }.unwrap_or(false),
                "forced" => track.is_forced = unsafe { node_flag(value) }.unwrap_or(false),
                "external" => track.is_external = unsafe { node_flag(value) }.unwrap_or(false),
                "demux-w" => {
                    track.width = unsafe { node_i64(value) }.and_then(|v| u32::try_from(v).ok());
                }
                "demux-h" => {
                    track.height = unsafe { node_i64(value) }.and_then(|v| u32::try_from(v).ok());
                }
                "demux-channel-count" => {
                    track.channels = unsafe { node_i64(value) }.and_then(|v| u16::try_from(v).ok());
                }
                "demux-samplerate" => {
                    track.sample_rate =
                        unsafe { node_i64(value) }.and_then(|v| u32::try_from(v).ok());
                }
                "demux-fps" => {
                    track.frame_rate = unsafe { node_double(value) }.map(|v| v as f32);
                }
                _ => {}
            }
        }
        if track.kind != TrackKind::Other {
            tracks.push(track);
        }
    }
    tracks
}

/// 读 NODE_ARRAY / NODE_MAP 的 `mpv_node_list`，返回（values 指针, 元素数）。
///
/// # Safety
/// `node` 必须指向有效的 `mpv_node`，且它的 `format` 是 NODE_ARRAY / NODE_MAP。
unsafe fn node_list(node: &raw::mpv_node) -> Option<(*const raw::mpv_node, usize)> {
    // SAFETY: 由调用方保证 format 是 NODE_ARRAY / NODE_MAP，此时 u.list 有效。
    let list = unsafe { node.u.list };
    if list.is_null() {
        return None;
    }
    // SAFETY: list 非空且由 mpv 拥有，只在当前事件/属性读取期间有效。
    let list = unsafe { &*list };
    if list.num < 0 || list.values.is_null() {
        return None;
    }
    Some((list.values, list.num as usize))
}

/// 把一个 `mpv_node` 的 NODE_MAP 列表解出来：返回（keys, values, 元素数）。
///
/// # Safety
/// `node` 必须指向有效的 `mpv_node`。
unsafe fn node_map(node: &raw::mpv_node) -> Option<(*mut *mut c_char, *mut raw::mpv_node, usize)> {
    if node.format != raw::mpv_format_MPV_FORMAT_NODE_MAP {
        return None;
    }
    // SAFETY: format 是 NODE_MAP，u.list 有效（可能为 NULL 表示空 map）。
    let list = unsafe { node.u.list };
    if list.is_null() {
        return None;
    }
    // SAFETY: 同上。
    let list = unsafe { &*list };
    if list.num < 0 || list.keys.is_null() || list.values.is_null() {
        return None;
    }
    Some((list.keys, list.values, list.num as usize))
}

/// 取 NODE_MAP 的第 `index` 个键值对（键已转成 `String`，值仍是 mpv 拥有的借用）。
///
/// # Safety
/// `keys`/`values`/`count` 必须来自同一个 `node_map` 调用，且 `index < count`；
/// 三者的有效期与本次事件相同。
unsafe fn map_entry<'a>(
    keys: *mut *mut c_char,
    values: *mut raw::mpv_node,
    count: usize,
    index: usize,
) -> Option<(String, &'a raw::mpv_node)> {
    if index >= count {
        return None;
    }
    // SAFETY: keys[0..count] 有效（mpv_node_list 的约定）。
    let key = unsafe { *keys.add(index) };
    if key.is_null() {
        return None;
    }
    // SAFETY: values[0..count] 与 keys 同源同长、index < count，所以指针有效；
    // 生命周期与 keys 相同（同一次节点读取）。
    let value = unsafe { &*values.add(index) };
    Some((cstr_lossy(key), value))
}

/// # Safety
/// `node` 必须指向有效的 `mpv_node`。
unsafe fn node_string(node: &raw::mpv_node) -> Option<String> {
    if node.format != raw::mpv_format_MPV_FORMAT_STRING {
        return None;
    }
    // SAFETY: format 是 STRING，u.string 有效（可能为 NULL）。
    let p = unsafe { node.u.string };
    if p.is_null() {
        return None;
    }
    // SAFETY: 非空且 NUL 结尾，由 mpv 拥有，当前作用域内有效。
    Some(unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
}

/// # Safety
/// `node` 必须指向有效的 `mpv_node`。
unsafe fn node_i64(node: &raw::mpv_node) -> Option<i64> {
    if node.format == raw::mpv_format_MPV_FORMAT_INT64 {
        // SAFETY: format 是 INT64，u.int64 有效。
        return Some(unsafe { node.u.int64 });
    }
    if node.format == raw::mpv_format_MPV_FORMAT_DOUBLE {
        // SAFETY: format 是 DOUBLE，u.double_ 有效。
        return Some(unsafe { node.u.double_ } as i64);
    }
    None
}

/// # Safety
/// `node` 必须指向有效的 `mpv_node`。
unsafe fn node_double(node: &raw::mpv_node) -> Option<f64> {
    if node.format == raw::mpv_format_MPV_FORMAT_DOUBLE {
        // SAFETY: format 是 DOUBLE，u.double_ 有效。
        return Some(unsafe { node.u.double_ });
    }
    None
}

/// # Safety
/// `node` 必须指向有效的 `mpv_node`。
unsafe fn node_flag(node: &raw::mpv_node) -> Option<bool> {
    if node.format == raw::mpv_format_MPV_FORMAT_FLAG {
        // SAFETY: format 是 FLAG，u.flag 有效。
        return Some(unsafe { node.u.flag } != 0);
    }
    None
}

/// render context 的唤醒信号。不触碰任何 mpv API：update callback 运行在 mpv 的内部线程上，
/// 能做的只有置位一个原子量。
#[derive(Default)]
pub(crate) struct FrameSignal {
    ready: AtomicBool,
}

impl FrameSignal {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 有没有未消费的"有新帧"通知（不消费）。
    pub(crate) fn pending(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    fn raise(&self) {
        self.ready.store(true, Ordering::Release);
    }
}

/// libmpv 的渲染更新回调：只在 mpv 的内部线程上跑，不调用 mpv API、不 panic。
unsafe extern "C" fn update_callback(data: *mut c_void) {
    if data.is_null() {
        // 协议上不该出现；空指针时静默丢弃一次唤醒，最多让下一帧晚一次刷新。
        return;
    }
    // SAFETY: data 是 RenderContext 持有的 Arc<FrameSignal> 的裸指针，从
    // set_update_callback() 到 clear（Drop 里）期间一直存活。
    let signal = unsafe { &*(data as *const FrameSignal) };
    // 跨 FFI 边界不允许 panic：这里只有原子操作，没有可能 panic 的路径。
    signal.raise();
}

/// VAAPI 零拷贝要交给 mpv 的 DRM render node 句柄。
///
/// 只有 unix 有这种 fd。Windows 没有对应概念（硬解走 d3d11va，mpv 的 d3d11va interop 从
/// 上下文里的 D3D 设备拿句柄，不需要我们传原生资源），所以那里用 `Infallible` 让
/// `Option::None` 成为唯一可能值——编译期就没有第二条路径，不靠运行时判断。
#[cfg(unix)]
pub(crate) type RenderNodeFd = std::os::fd::OwnedFd;
#[cfg(not(unix))]
pub(crate) type RenderNodeFd = std::convert::Infallible;

/// OpenGL 渲染（`MPV_RENDER_API_TYPE_OPENGL`）上下文。
pub(crate) struct RenderContext {
    ctx: *mut raw::mpv_render_context,
    /// 用 `Option` 持有：Drop 里显式 `take()`，让"注销回调 → 释放 context → Arc 落地"
    /// 的顺序在代码里看得见，而不是依赖字段声明顺序。
    signal: Option<Arc<FrameSignal>>,
    /// 传给 mpv 的 DRM render node fd（VAAPI interop 用）。context 释放后再关。
    render_fd: Option<RenderNodeFd>,
}

// SAFETY: render context 必须只在持有 GL 上下文的那个线程上使用；engine 侧只在 `render()`
// （UI 的 GL 线程）与 `shutdown()`（同一线程）里调用它。`PlaybackEngine: Send` 要求
// MpvEngine 可移动，这里声明 Send 表示"可以搬到别的线程去，但搬过去之后仍然只用那个线程"。
unsafe impl Send for RenderContext {}

impl RenderContext {
    /// 创建 GL 渲染上下文。必须在第一个 VO 被创建之前调用（render.h），
    /// 且调用时 GL 上下文必须 current。
    pub(crate) fn create(handle: &Handle, render_fd: Option<RenderNodeFd>) -> Result<Self, String> {
        let signal = Arc::new(FrameSignal::new());
        let mut init = opengl_init_params();
        let mut ctx: *mut raw::mpv_render_context = ptr::null_mut();
        // MPV_RENDER_API_TYPE_OPENGL 是静态的 NUL 结尾字节串 b"opengl\0"。
        let api_type = raw::MPV_RENDER_API_TYPE_OPENGL.as_ptr() as *mut c_void;
        // VAAPI 零拷贝（hwdec=vaapi，不是 -copy）在 libmpv 模式下**必须**把 GPU 侧的原生
        // 句柄交给 mpv：mpv 的 hwdec_vaapi 通过 ra_get_native_resource("drm_params_v2") 找
        // VA display，而 libmpv_gpu.c 只在收到 MPV_RENDER_PARAM_DRM_DISPLAY_V2 时才注册它。
        // 不给 → "Could not create a VA display." + 静默退回软解（ADR-0001 坑 1）。
        #[cfg(unix)]
        let mut drm = raw::mpv_opengl_drm_params_v2 {
            fd: -1,
            crtc_id: -1,
            connector_id: -1,
            atomic_request_ptr: ptr::null_mut(),
            render_fd: -1,
        };
        let mut params: Vec<raw::mpv_render_param> = vec![
            raw::mpv_render_param {
                type_: raw::mpv_render_param_type_MPV_RENDER_PARAM_API_TYPE,
                data: api_type,
            },
            raw::mpv_render_param {
                type_: raw::mpv_render_param_type_MPV_RENDER_PARAM_OPENGL_INIT_PARAMS,
                data: (&mut init as *mut raw::mpv_opengl_init_params).cast(),
            },
        ];
        #[cfg(unix)]
        if let Some(fd) = &render_fd {
            use std::os::fd::AsRawFd;
            drm.render_fd = fd.as_raw_fd();
            params.push(raw::mpv_render_param {
                type_: raw::mpv_render_param_type_MPV_RENDER_PARAM_DRM_DISPLAY_V2,
                data: (&mut drm as *mut raw::mpv_opengl_drm_params_v2).cast(),
            });
        }
        // 参数数组必须以 MPV_RENDER_PARAM_INVALID (=0) 结尾。
        params.push(raw::mpv_render_param {
            type_: 0,
            data: ptr::null_mut(),
        });
        // SAFETY: params 以 INVALID 结尾，只在调用期间被读；api_type 指向 'static 数据；
        // init / drm 指向本栈帧上的结构，mpv 在 create 期间只读它们；ctx 是输出参数，
        // 返回码检查通过后才使用其中的指针。
        let rc = unsafe {
            raw::mpv_render_context_create(&mut ctx, handle_ctx(handle), params.as_mut_ptr())
        };
        check(rc, "mpv_render_context_create(MPV_RENDER_API_TYPE_OPENGL)")?;
        if ctx.is_null() {
            return Err("mpv_render_context_create 成功但 context 为 NULL".to_string());
        }
        // SAFETY: ctx 已创建成功；回调指针是 'static fn；回调上下文是 Arc 的裸指针，
        // 只要 RenderContext 活着（直到 Drop 里清回调）就有效。
        unsafe {
            raw::mpv_render_context_set_update_callback(
                ctx,
                Some(update_callback),
                Arc::as_ptr(&signal) as *mut c_void,
            );
        }
        Ok(Self {
            ctx,
            signal: Some(signal),
            render_fd,
        })
    }

    pub(crate) fn signal(&self) -> Option<&Arc<FrameSignal>> {
        self.signal.as_ref()
    }

    /// 是否有新帧/需要重绘；返回值是 `mpv_render_update_flag` 位集。
    pub(crate) fn update(&self) -> u64 {
        // SAFETY: self.ctx 由 create() 成功返回，直到 Drop 前一直有效。
        unsafe { raw::mpv_render_context_update(self.ctx) }
    }

    pub(crate) fn has_new_frame(flags: u64) -> bool {
        flags & u64::from(raw::mpv_render_update_flag_MPV_RENDER_UPDATE_FRAME) != 0
    }

    /// 把当前帧渲染进 `fbo`（我们自己的 `GL_RGBA8` 纹理）。
    pub(crate) fn render_into(
        &self,
        fbo: u32,
        width: u32,
        height: u32,
        block_for_target_time: bool,
    ) -> Result<(), String> {
        // 尺寸来自视频属性（外部输入）：先守住 c_int 上界，再交给 mpv。
        if width == 0 || height == 0 {
            return Err(format!("渲染目标尺寸非法: {width}x{height}"));
        }
        if width > c_int::MAX as u32 || height > c_int::MAX as u32 || fbo > c_int::MAX as u32 {
            return Err(format!("渲染目标超出 c_int: fbo={fbo} {width}x{height}"));
        }
        let mut target = raw::mpv_opengl_fbo {
            fbo: fbo as c_int,
            w: width as c_int,
            h: height as c_int,
            // GL_RGBA8：告诉 mpv 目标纹理的内部格式（影响 dithering 决定）。
            internal_format: crate::gl::GL_RGBA8,
        };
        // 0 = 不翻转。mpv 的 FLIP_Y 只对"渲染到默认帧缓冲"有意义；我们渲染进自己的 FBO，
        // 纹理按 Slint 的 `BorrowedOpenGLTextureOrigin::TopLeft` 采样（见 `nova-app`
        // 的 `borrowed_texture`：`FLIP_Y = 0` 时纹理第 0 行就是画面顶部）。
        let mut flip: c_int = 0;
        let mut block: c_int = if block_for_target_time { 1 } else { 0 };
        let mut params = [
            raw::mpv_render_param {
                type_: raw::mpv_render_param_type_MPV_RENDER_PARAM_OPENGL_FBO,
                data: (&mut target as *mut raw::mpv_opengl_fbo).cast(),
            },
            raw::mpv_render_param {
                type_: raw::mpv_render_param_type_MPV_RENDER_PARAM_FLIP_Y,
                data: (&mut flip as *mut c_int).cast(),
            },
            raw::mpv_render_param {
                type_: raw::mpv_render_param_type_MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME,
                data: (&mut block as *mut c_int).cast(),
            },
            raw::mpv_render_param {
                type_: 0,
                data: ptr::null_mut(),
            },
        ];
        // SAFETY: 参数类型与 render.h / render_gl.h 一致：
        // OPENGL_FBO -> mpv_opengl_fbo*，FLIP_Y -> int*，BLOCK_FOR_TARGET_TIME -> int*。
        // 它们都指向本函数栈上、调用期间有效且可写的内存；fbo 指向的 GL 对象由调用方
        // （engine::render 里的 VideoTarget）保证存在。
        check(
            unsafe { raw::mpv_render_context_render(self.ctx, params.as_mut_ptr()) },
            "mpv_render_context_render",
        )
    }
}

impl Drop for RenderContext {
    fn drop(&mut self) {
        if self.ctx.is_null() {
            return;
        }
        // 顺序：注销回调 → 释放 context → Arc 落地 → 关 fd。显式写出来，不靠字段顺序。
        let signal = self.signal.take();
        // SAFETY: 先清 update callback，libmpv 保证 mpv_render_context_free 返回后不会再调用
        // update_callback，因此 signal 里的 Arc 不会在回调中被访问；然后释放 render context。
        // 必须发生在 mpv_terminate_destroy 之前（render.h 硬要求，见 Handle::drop）。
        unsafe {
            raw::mpv_render_context_set_update_callback(self.ctx, None, ptr::null_mut());
            raw::mpv_render_context_free(self.ctx);
        }
        self.ctx = ptr::null_mut();
        drop(signal);
        // mpv 只把 fd 的整数值 memdup 到自己的结构体里，不持有所有权；context 释放后再关。
        drop(self.render_fd.take());
    }
}

/// 取 `mpv_handle` 的裸指针（`RenderContext::create` 用）。
fn handle_ctx(handle: &Handle) -> *mut raw::mpv_handle {
    handle.ctx
}

/// 交给 mpv 的 `MPV_RENDER_PARAM_OPENGL_INIT_PARAMS`（各平台的符号来源不同）。
///
/// - **Linux**：我们自己的回调（[`mpv_get_proc_address`]），符号来自缓存 + 宿主 loader 里
///   取到的 `eglGetProcAddress`。
/// - **Windows**：同一个回调，符号来自缓存（[`warm_core_symbols`] 灌好的 GL 1.x 核心）+
///   宿主 loader 里取到的 `wglGetProcAddress`。
/// - **macOS**：直接把 `dlsym` 交出去（见下面的注释），不经过我们的缓存。
fn opengl_init_params() -> raw::mpv_opengl_init_params {
    /// `mpv_opengl_init_params.get_proc_address` 的字段类型（先写出来才能让 `libc::dlsym`
    /// 与我们的回调落到同一个签名上）。
    type GetProcAddress = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;
    // macOS：`dlsym` 的签名 `void *(void *handle, const char *name)` 与 mpv 的
    // `mpv_opengl_get_proc_address` 字段**逐字一致**，所以可以把 `libc::dlsym` 本身当作
    // 回调交给 mpv（`ctx` 传 `RTLD_DEFAULT`），不需要我们这层 C 回调，也不需要 transmute
    // 之类的 unsafe（类型本来就对得上）。
    //
    // 为什么 `dlsym(RTLD_DEFAULT, …)` 在 macOS 上够用：Apple 的 OpenGL.framework 导出全部
    // GL 符号（含 3.2 core profile 用到的那些），而 glutin 在 macOS 上就是链接
    // `-framework OpenGL` 并用框架/符号查找实现的（`glutin::api::cgl::display` 的
    // `get_proc_address` 走 CFBundle 符号查找），所以进程启动时框架已在全局作用域里。
    // （CGL 后端按 4.1 core → 3.2 core → legacy 挑 pixel format，见
    // `glutin-0.32.3/src/api/cgl/config.rs:106`；具体拿到哪个未在真机验证。）
    #[cfg(target_os = "macos")]
    let (get_proc_address, get_proc_address_ctx): (Option<GetProcAddress>, *mut c_void) =
        (Some(libc::dlsym), libc::RTLD_DEFAULT);
    // 其它平台：mpv 会把这个回调保存下来，之后在 mpv_render_* 调用期间随时用它取函数指针。
    #[cfg(not(target_os = "macos"))]
    let (get_proc_address, get_proc_address_ctx): (Option<GetProcAddress>, *mut c_void) =
        (Some(mpv_get_proc_address), ptr::null_mut());
    raw::mpv_opengl_init_params {
        get_proc_address,
        get_proc_address_ctx,
    }
}

// ---------------------------------------------------------------------------
// GL 函数指针：装载 + 给 mpv 的 get_proc_address
// ---------------------------------------------------------------------------

/// 只读地看一眼 GL 返回的静态字符串（`glGetString` 之类）。
///
/// GL 规范保证这些字符串是 NUL 结尾、与上下文同寿命的静态数据；这里只做一次拷贝。
pub(crate) fn gl_string(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    // SAFETY: GL 规范保证非空返回值是 NUL 结尾的静态字符串，与上下文同寿命；
    // 本函数只读取并拷贝，不保留引用。
    unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned()
}

/// 解析结果的缓存：符号名 → 函数指针（以 usize 存，避免把裸指针放进静态变量）。
fn proc_cache() -> &'static Mutex<HashMap<Vec<u8>, usize>> {
    static CACHE: OnceLock<Mutex<HashMap<Vec<u8>, usize>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 宿主 loader 里取到的平台"取符号"入口点：Linux 是 `eglGetProcAddress`，Windows 是
/// `wglGetProcAddress`（都不直接链接）。
static PROC_RESOLVER: AtomicUsize = AtomicUsize::new(0);
/// 靠平台入口点兜底解析的次数（正常路径全部命中缓存）。
static RESOLVER_FALLBACKS: AtomicUsize = AtomicUsize::new(0);
/// 符号表代号：每次装载（= 每次 `RenderingSetup`）加一，见 [`begin_proc_epoch`]。
static PROC_EPOCH: AtomicU64 = AtomicU64::new(0);

/// `wglGetProcAddress` 的非 NULL 失败返回值：1、2、3、-1（`usize::MAX`）。
///
/// MS 的 `wglGetProcAddress` 文档只说"失败返回 NULL"，但 WGL 的 ICD 转发层实际用这几个
/// 值表示"这个名字在当前 pixel format 下没有入口点"。本文件没有 Windows 真机，这里是
/// **不依赖驱动行为**的防守：凡不是 NULL 的返回值，先过滤哨兵、再要求落在可执行的地址
/// 范围内，才允许进缓存 / 交给调用方。
const WGL_FAILURE_SENTINELS: [usize; 4] = [1, 2, 3, usize::MAX];

/// 零页（`0..0x1000`）在任何受支持平台上都不可执行：函数指针不可能落在这里。
const FIRST_CALLABLE_ADDRESS: usize = 0x1000;

/// 这个指针能不能当函数地址用（纯函数，单测覆盖）。
fn is_callable_proc(ptr: *const c_void) -> bool {
    let addr = ptr as usize;
    if WGL_FAILURE_SENTINELS.contains(&addr) {
        return false;
    }
    addr >= FIRST_CALLABLE_ADDRESS
}

/// 把"刚解析到的指针"收进缓存，返回调用方应当使用的值：不可调用时返回 NULL 且**不入缓存**。
///
/// 所有进入缓存的写入都必须走这里——缓存是进程级的，一旦把 1/2/3/-1 当成入口点存下来，
/// 之后任何一次命中都会拿去调用。
fn remember_proc(name: &CStr, ptr: *const c_void) -> *const c_void {
    if !is_callable_proc(ptr) {
        return ptr::null();
    }
    proc_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(name.to_bytes().to_vec(), ptr as usize);
    ptr
}

/// 开始新的一代符号表：清掉进程级缓存与旧 resolver，返回新代号（从 1 开始）。
///
/// **为什么必须清，不能"命中就复用"**：`wglGetProcAddress` 的返回值只在**当前 pixel
/// format** 的上下文里保证可用（glutin 每建一个窗口/上下文都会 `SetPixelFormat`，见
/// `glutin-0.32.3/src/api/wgl/config.rs:295`、`mod.rs:119`；它自己从不缓存取符号结果，
/// 每次都现取，见 `api/wgl/display.rs:183`），`eglGetProcAddress` 同样依赖上下文。窗口
/// 重建 / 渲染器重建时 Slint 会再走一遍 `RenderingSetup`，此时旧缓存和旧 resolver 都属于
/// 上一个上下文，留着只会让新上下文拿到可能不可用的地址。
pub(crate) fn begin_proc_epoch() -> u64 {
    proc_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    PROC_RESOLVER.store(0, Ordering::Release);
    PROC_EPOCH.fetch_add(1, Ordering::AcqRel) + 1
}

/// 平台"取符号"入口点的候选名（按顺序取第一个能解析到的）。
///
/// Windows 上先要 `wglGetProcAddress`（桌面 GL 的主路），拿不到再要 `eglGetProcAddress`：
/// 宿主若走 ANGLE/EGL 就只会有后者，而两者的调用约定在 Windows 上都是 `WINAPI`，同一个
/// `ProcResolverFn` 能同时用。**不能反过来**：ANGLE 的 `eglGetProcAddress` 给的是 GLES
/// 入口表，拿它给 WGL 上下文解符号会解出错的东西。
#[cfg(windows)]
const PROC_RESOLVER_SYMBOLS: &[&CStr] = &[c"wglGetProcAddress", c"eglGetProcAddress"];
#[cfg(not(windows))]
const PROC_RESOLVER_SYMBOLS: &[&CStr] = &[c"eglGetProcAddress"];

/// 记录宿主 loader 能给出的平台入口点，供 mpv 之后（离开 loader 作用域）取符号。
///
/// 不是可调用地址的指针（NULL / 哨兵 / 零页）直接忽略：留着只会让 [`resolve`] 拿 1/2/3/-1
/// 当入口点去调用。
pub(crate) fn install_proc_resolver(ptr: *const c_void) {
    if !is_callable_proc(ptr) {
        return;
    }
    PROC_RESOLVER.store(ptr as usize, Ordering::Release);
}

/// 解析一个 GL 符号：缓存 → 平台入口点。返回 NULL 表示解析失败。
pub(crate) fn resolve(name: &CStr) -> *const c_void {
    let key = name.to_bytes();
    if let Some(&ptr) = proc_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(key)
    {
        return ptr as *const c_void;
    }
    let resolver = PROC_RESOLVER.load(Ordering::Acquire);
    if resolver == 0 {
        return ptr::null();
    }
    RESOLVER_FALLBACKS.fetch_add(1, Ordering::Relaxed);
    // SAFETY: resolver 是宿主 loader 交给我们的平台入口点：`eglGetProcAddress`（EGL 1.5
    // 签名 `void*(*)(const char*)`，EGLAPIENTRY = 平台默认调用约定）或 `wglGetProcAddress`
    // （`PROC WINAPI (*)(LPCSTR)`）。`ProcResolverFn` 按平台声明的调用约定与它们一致；
    // name 是有效的 NUL 结尾字符串；返回指针属于已加载的驱动库，与上下文同寿命。
    let resolved = unsafe { call_proc_resolver(resolver, name.as_ptr()) };
    // 原生 WGL/EGL 的返回值自己挡：1/2/3/-1 是"失败"，不是入口点（见
    // [`WGL_FAILURE_SENTINELS`]）。上游 glutin 只判 `is_null()`
    // （`glutin-0.32.3/src/api/wgl/display.rs:183`），过滤这一层必须由我们做。
    remember_proc(name, resolved)
}

/// 平台"取符号"入口点的调用约定。
///
/// Windows 的 `wglGetProcAddress` 是 `WINAPI`：x86_64 / aarch64 上与 `extern "C"` 相同，
/// 32 位 x86 上是 `stdcall`（本 crate 不支持 32 位 Windows：`GlFunctions` 里的 GL 入口点
/// 按 `extern "C"` 声明，而 GL 在 32 位 Windows 上是 `stdcall`）。
#[cfg(windows)]
type ProcResolverFn = unsafe extern "system" fn(*const c_char) -> *mut c_void;
#[cfg(not(windows))]
type ProcResolverFn = unsafe extern "C" fn(*const c_char) -> *mut c_void;

/// # Safety
/// `resolver` 必须来自 `eglGetProcAddress` / `wglGetProcAddress` 的地址，`name` 必须非空且
/// NUL 结尾。
unsafe fn call_proc_resolver(resolver: usize, name: *const c_char) -> *const c_void {
    // SAFETY: 见函数文档；签名的正确性由调用方（install_proc_resolver 的宿主）保证。
    let f: ProcResolverFn = unsafe { std::mem::transmute::<usize, ProcResolverFn>(resolver) };
    // SAFETY: 同上。
    unsafe { f(name) as *const c_void }
}

/// Windows：把 GL 1.x 核心入口点全部灌进符号缓存（[`crate::gl_symbols`] 里有为什么）。
///
/// `wglGetProcAddress` 拿不到 GL 1.0/1.1 的标准函数，而离开 `RenderingSetup` 之后 mpv
/// 仍会成批来要符号——那时宿主 loader 已经不可用，只能靠这份提前灌好的缓存。
#[cfg(windows)]
fn warm_core_symbols(loader: &dyn Fn(&CStr) -> *const c_void) -> (usize, usize) {
    crate::gl_symbols::warm_all(&|name: &CStr| loader(name), |name, ptr| {
        // 只统计真正进缓存的（哨兵会被 remember_proc 挡掉）。
        !remember_proc(name, ptr).is_null()
    })
}

/// 交给 mpv 的 `get_proc_address`（`mpv_opengl_init_params` 的字段类型）。
///
/// macOS 不用这个回调（那里直接交 `dlsym`，见 [`opengl_init_params`]），所以不编译它，
/// 免得在 macOS 上成为死代码。
///
/// # Safety
/// 由 libmpv 调用：`name` 必须是有效的 NUL 结尾字符串（或 NULL）。
#[cfg(not(target_os = "macos"))]
unsafe extern "C" fn mpv_get_proc_address(_ctx: *mut c_void, name: *const c_char) -> *mut c_void {
    if name.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: 见函数文档，name 非空且以 NUL 结尾。
    let name = unsafe { CStr::from_ptr(name) };
    resolve(name) as *mut c_void
}

/// 从宿主 loader 里解析一个符号（`GlFunctions` 装载用）。
///
/// # Safety
/// `f` 必须与符号名对应的 GL/EGL 签名一致；本模块是唯一的 `unsafe` 集中区，具体签名由
/// `crate::gl::GlFunctions` 的字段类型声明。
unsafe fn load_required(
    loader: &dyn Fn(&CStr) -> *const c_void,
    name: &CStr,
) -> Result<usize, String> {
    // 宿主 loader 给的地址同样要过滤：glutin 的 WGL loader 只判 `is_null()`，会把
    // 1/2/3/-1 原样返回（见 `WGL_FAILURE_SENTINELS` 的说明）。不可调用就当没解析到。
    let primary = remember_proc(name, loader(name));
    if !primary.is_null() {
        return Ok(primary as usize);
    }
    // loader 拿不到时退回平台的取符号入口点（宿主可能只实现了一半）。
    let fallback = resolve(name);
    if fallback.is_null() {
        return Err(format!(
            "GL 入口点 {} 解析失败（宿主 loader 与平台取符号入口点都拿不到）",
            name.to_string_lossy()
        ));
    }
    Ok(fallback as usize)
}

/// 装载 [`crate::gl::GlFunctions`] 需要的全部入口点，并装好给 mpv 的兜底解析器。
pub(crate) fn load_gl_functions(
    loader: &dyn Fn(&CStr) -> *const c_void,
) -> Result<crate::gl::GlFunctions, String> {
    // 换一代：上一个 GL 上下文 / pixel format 的缓存与 resolver 一律作废（见
    // `begin_proc_epoch` 的文档）。冷启动时这只是清一个空表。
    let epoch = begin_proc_epoch();
    tracing::debug!(target: "nova_playback_mpv", "GL 符号表第 {epoch} 代");
    // 先记下平台的"取符号"入口点：mpv 在 `mpv_render_context_create` 之后还会来要符号，
    // 而那时宿主的 loader 已经出作用域了。
    for name in PROC_RESOLVER_SYMBOLS {
        let ptr = loader(name);
        if is_callable_proc(ptr) {
            install_proc_resolver(ptr);
            break;
        }
    }
    // Windows：`wglGetProcAddress` 拿不到 GL 1.x 的核心函数，趁 loader 还在先把它们灌进
    // 缓存（见 crate::gl_symbols 的模块文档）。Linux/macOS 不需要：那里的平台入口点能拿到
    // 核心函数，多做这一步只是多花几百次符号查找。
    #[cfg(windows)]
    {
        let (resolved, total) = warm_core_symbols(loader);
        if resolved != total {
            tracing::debug!(
                target: "nova_playback_mpv",
                "WGL 核心入口点预热：{resolved}/{total}（拿不到的名字只能等 mpv 真用到时再试）"
            );
        }
    }
    let mut raw = RawGlTable::default();
    macro_rules! load {
        ($field:ident, $name:literal) => {
            raw.$field = unsafe { load_required(loader, $name)? };
        };
    }
    load!(gen_textures, c"glGenTextures");
    load!(delete_textures, c"glDeleteTextures");
    load!(bind_texture, c"glBindTexture");
    load!(tex_image_2d, c"glTexImage2D");
    load!(tex_parameter_i32, c"glTexParameteri");
    load!(gen_framebuffers, c"glGenFramebuffers");
    load!(delete_framebuffers, c"glDeleteFramebuffers");
    load!(bind_framebuffer, c"glBindFramebuffer");
    load!(framebuffer_texture_2d, c"glFramebufferTexture2D");
    load!(check_framebuffer_status, c"glCheckFramebufferStatus");
    load!(get_integer_v, c"glGetIntegerv");
    load!(get_float_v, c"glGetFloatv");
    load!(is_enabled, c"glIsEnabled");
    load!(enable, c"glEnable");
    load!(disable, c"glDisable");
    load!(viewport, c"glViewport");
    load!(scissor, c"glScissor");
    load!(blend_func_separate, c"glBlendFuncSeparate");
    load!(blend_equation_separate, c"glBlendEquationSeparate");
    load!(clear_color, c"glClearColor");
    load!(active_texture, c"glActiveTexture");
    load!(get_string, c"glGetString");
    // SAFETY: 每个字段的签名都由 crate::gl::GlFunctions 的字段类型与 GL 规范一一对应，
    // load_required 只返回宿主 loader / 平台入口点给出的该符号的真实地址。
    Ok(unsafe { build_gl_functions(raw) })
}

/// 用调用方给的 `eglGetProcAddress` 装载 GL 入口点（集成测试 / 非 Slint 宿主用）。
///
/// # Safety
/// `get_proc_address` 必须是当前进程里有效的 `eglGetProcAddress`，且调用时 GL 上下文
/// 必须 current。签名一致性由调用方保证（`GlFunctions` 的字段类型即签名声明）。
pub(crate) fn load_gl_functions_from_egl(
    get_proc_address: unsafe extern "C" fn(*const c_char) -> *mut c_void,
) -> Result<crate::gl::GlFunctions, String> {
    let loader = move |name: &CStr| -> *const c_void {
        // SAFETY: 见本函数的 `# Safety`；name 是本 crate 传入的 NUL 结尾字符串。
        unsafe { get_proc_address(name.as_ptr()) as *const c_void }
    };
    load_gl_functions(&loader)
}

/// 装载阶段的裸地址表（全部按 `usize` 存，避免在函数体内出现未初始化的函数指针）。
#[derive(Default)]
pub(crate) struct RawGlTable {
    pub gen_textures: usize,
    pub delete_textures: usize,
    pub bind_texture: usize,
    pub tex_image_2d: usize,
    pub tex_parameter_i32: usize,
    pub gen_framebuffers: usize,
    pub delete_framebuffers: usize,
    pub bind_framebuffer: usize,
    pub framebuffer_texture_2d: usize,
    pub check_framebuffer_status: usize,
    pub get_integer_v: usize,
    pub get_float_v: usize,
    pub is_enabled: usize,
    pub enable: usize,
    pub disable: usize,
    pub viewport: usize,
    pub scissor: usize,
    pub blend_func_separate: usize,
    pub blend_equation_separate: usize,
    pub clear_color: usize,
    pub active_texture: usize,
    pub get_string: usize,
}

/// 把装载阶段的结果转换成 [`crate::gl::GlFunctions`]。
///
/// # Safety
/// `raw` 里的每个字段都必须是对应 GL 符号的真实地址（`load_gl_functions` 保证这一点）。
pub(crate) unsafe fn build_gl_functions(raw: RawGlTable) -> crate::gl::GlFunctions {
    /// 把一个绝对地址转成声明的函数指针类型。
    ///
    /// # Safety
    /// `addr` 必须指向签名与 `$ty` 完全一致的函数。
    macro_rules! cast {
        ($addr:expr, $ty:ty) => {{
            // SAFETY: 见外层函数的要求；调用方保证地址与签名的对应关系。
            unsafe { std::mem::transmute::<usize, $ty>($addr) }
        }};
    }
    crate::gl::GlFunctions {
        gen_textures: cast!(raw.gen_textures, extern "C" fn(c_int, *mut u32)),
        delete_textures: cast!(raw.delete_textures, extern "C" fn(c_int, *const u32)),
        bind_texture: cast!(raw.bind_texture, extern "C" fn(u32, u32)),
        tex_image_2d: cast!(
            raw.tex_image_2d,
            extern "C" fn(u32, c_int, c_int, c_int, c_int, c_int, u32, u32, *const c_void)
        ),
        tex_parameter_i32: cast!(raw.tex_parameter_i32, extern "C" fn(u32, u32, c_int)),
        gen_framebuffers: cast!(raw.gen_framebuffers, extern "C" fn(c_int, *mut u32)),
        delete_framebuffers: cast!(raw.delete_framebuffers, extern "C" fn(c_int, *const u32)),
        bind_framebuffer: cast!(raw.bind_framebuffer, extern "C" fn(u32, u32)),
        framebuffer_texture_2d: cast!(
            raw.framebuffer_texture_2d,
            extern "C" fn(u32, u32, u32, u32, c_int)
        ),
        check_framebuffer_status: cast!(raw.check_framebuffer_status, extern "C" fn(u32) -> u32),
        get_integer_v: cast!(raw.get_integer_v, extern "C" fn(u32, *mut c_int)),
        get_float_v: cast!(raw.get_float_v, extern "C" fn(u32, *mut f32)),
        is_enabled: cast!(raw.is_enabled, extern "C" fn(u32) -> u8),
        enable: cast!(raw.enable, extern "C" fn(u32)),
        disable: cast!(raw.disable, extern "C" fn(u32)),
        viewport: cast!(raw.viewport, extern "C" fn(c_int, c_int, c_int, c_int)),
        scissor: cast!(raw.scissor, extern "C" fn(c_int, c_int, c_int, c_int)),
        blend_func_separate: cast!(raw.blend_func_separate, extern "C" fn(u32, u32, u32, u32)),
        blend_equation_separate: cast!(raw.blend_equation_separate, extern "C" fn(u32, u32)),
        clear_color: cast!(raw.clear_color, extern "C" fn(f32, f32, f32, f32)),
        active_texture: cast!(raw.active_texture, extern "C" fn(u32)),
        get_string: cast!(raw.get_string, extern "C" fn(u32) -> *const u8),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 符号缓存 / resolver / epoch 都是进程级全局状态，碰它们的测试必须串行（并行跑会
    /// 互相清掉对方的缓存）。
    static SYMBOLS_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// 测试用的假地址：落在"可调用"范围内，但不是真的入口点——只在纯逻辑路径里比大小。
    const FAKE_GOOD_ADDRESS: usize = 0x7f00_dead_0000;

    /// 把整数变成裸指针：WGL 的失败哨兵本来就是几个整数（1/2/3/-1）。走
    /// `with_exposed_provenance_mut` 而不是 `n as *mut c_void`，免得 clippy 的
    /// `manual_dangling_ptr` 把它当成笔误（这里的意图恰恰就是"不可调用的地址"）。
    fn addr(value: usize) -> *const c_void {
        std::ptr::with_exposed_provenance_mut::<c_void>(value).cast_const()
    }

    /// 缓存里当前的项（测试用：缓存是私有静态，这里直接读）。
    fn cached(name: &CStr) -> Option<usize> {
        proc_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name.to_bytes())
            .copied()
    }

    /// 假的原生取符号入口点：对任何名字都返回哨兵 1。签名与 `wglGetProcAddress` /
    /// `eglGetProcAddress` 逐字一致，所以它走的就是 `resolve() → call_proc_resolver()`
    /// 这条**既有**路径，测试里没有新增任何 unsafe 操作。
    extern "C" fn resolver_returning_sentinel(_name: *const c_char) -> *mut c_void {
        addr(1).cast_mut()
    }

    /// 同上的假入口点，但返回一个"像样的"地址。
    extern "C" fn resolver_returning_address(_name: *const c_char) -> *mut c_void {
        addr(FAKE_GOOD_ADDRESS).cast_mut()
    }

    fn install_fake_resolver(f: extern "C" fn(*const c_char) -> *mut c_void) {
        install_proc_resolver(f as *const () as *const c_void);
    }

    /// 哨兵值不能当函数地址：0 / 1 / 2 / 3 / -1 全部不可调用，零页里的地址也不可调用。
    ///
    /// 这是纯函数测试：不碰 GL、不碰缓存、不碰平台 API。
    #[test]
    fn wgl_failure_sentinels_are_not_callable() {
        for sentinel in [0usize, 1, 2, 3, usize::MAX] {
            assert!(
                !is_callable_proc(addr(sentinel)),
                "{sentinel:#x} 不是入口点"
            );
        }
        assert!(!is_callable_proc(addr(0xfff)), "零页不可执行");
        assert!(is_callable_proc(addr(FIRST_CALLABLE_ADDRESS)));
        assert!(is_callable_proc(addr(FAKE_GOOD_ADDRESS)));
    }

    /// 哨兵既不进缓存也不返回；真地址既返回也进缓存。
    #[test]
    fn remember_proc_rejects_sentinels_and_keeps_real_addresses() {
        let _guard = SYMBOLS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        begin_proc_epoch();
        let name = c"glNovaProbeProc";
        for sentinel in [1usize, 2, 3, usize::MAX] {
            assert!(
                remember_proc(name, addr(sentinel)).is_null(),
                "{sentinel:#x} 不能当成入口点返回"
            );
        }
        assert_eq!(cached(name), None, "哨兵不能被缓存");
        let real = addr(FAKE_GOOD_ADDRESS);
        assert_eq!(remember_proc(name, real), real);
        assert_eq!(cached(name), Some(FAKE_GOOD_ADDRESS));
    }

    /// 原生取符号入口点返回哨兵时，`resolve` 必须当解析失败（返回 NULL 且不缓存）；
    /// 返回真地址时必须缓存下来且第二次直接命中缓存。
    #[test]
    fn resolve_filters_sentinel_from_native_entry_point() {
        let _guard = SYMBOLS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        begin_proc_epoch();

        install_fake_resolver(resolver_returning_sentinel);
        assert!(resolve(c"glNovaSentinelOnly").is_null(), "1 不是入口点");
        assert_eq!(cached(c"glNovaSentinelOnly"), None);

        install_fake_resolver(resolver_returning_address);
        assert_eq!(resolve(c"glNovaGoodProc") as usize, FAKE_GOOD_ADDRESS);
        assert_eq!(cached(c"glNovaGoodProc"), Some(FAKE_GOOD_ADDRESS));
        // 第二次不再经过 resolver（缓存命中）：换成一个只会返回哨兵的 resolver 也不影响。
        install_fake_resolver(resolver_returning_sentinel);
        assert_eq!(resolve(c"glNovaGoodProc") as usize, FAKE_GOOD_ADDRESS);

        begin_proc_epoch(); // 收尾：不给其它测试留假 resolver / 假缓存
    }

    /// 换一代（= 冷启动 / 上下文重建后的新一次装载）必须丢掉旧 resolver 与旧缓存。
    #[test]
    fn begin_proc_epoch_drops_stale_cache_and_resolver() {
        let _guard = SYMBOLS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let first = begin_proc_epoch();
        // 模拟上一个 GL 上下文留下的状态：一个缓存项 + 一个 resolver。
        assert_eq!(
            remember_proc(c"glNovaEpochProbe", addr(FAKE_GOOD_ADDRESS)) as usize,
            FAKE_GOOD_ADDRESS
        );
        install_fake_resolver(resolver_returning_address);
        assert_ne!(
            PROC_RESOLVER.load(Ordering::Acquire),
            0,
            "resolver 得先装上"
        );

        let second = begin_proc_epoch();
        assert!(second > first, "代号必须递增（{first} → {second}）");
        assert_eq!(
            PROC_RESOLVER.load(Ordering::Acquire),
            0,
            "旧 resolver 必须丢弃"
        );
        assert_eq!(cached(c"glNovaEpochProbe"), None, "旧缓存必须清空");
        // 清空之后 resolve 只能拿到 NULL（没有 resolver 可用），不能拿到旧地址。
        assert!(resolve(c"glNovaEpochProbe").is_null());
    }

    /// 平台取符号入口点的选择顺序：非 Windows 只能是 `eglGetProcAddress`（Linux 路径
    /// 不许变），Windows 必须 WGL 优先、EGL 只做 ANGLE 的兜底。
    #[test]
    fn proc_resolver_symbols_prefer_the_native_entry_point() {
        if cfg!(windows) {
            assert_eq!(
                *PROC_RESOLVER_SYMBOLS,
                [c"wglGetProcAddress", c"eglGetProcAddress"]
            );
        } else {
            assert_eq!(*PROC_RESOLVER_SYMBOLS, [c"eglGetProcAddress"]);
        }
    }

    /// mpv 0.42 `get_property_string("demuxer-cache-state")` 的**原文**（本地 HTTP 服务，
    /// 现生成的 20s 测试片；来源见 `Handle::node_map` 的文档）。
    /// 原样拷进来是为了钉住"读法成立"这件事：子键读不到、整份 JSON 可解析。
    const HTTP_STREAM_SNAPSHOT: &str = concat!(
        r#"{"cache-end":19.960000,"reader-pts":1.600000,"cache-duration":18.360000,"#,
        r#""eof":true,"underrun":false,"idle":true,"total-bytes":2755040,"#,
        r#""fw-bytes":2538704,"raw-input-rate":2262052,"debug-low-level-seeks":0,"#,
        r#""debug-byte-level-seeks":0,"debug-ts-last":19.991780,"#,
        r#""ts-per-stream":[{"type":"video","cache-duration":18.360000,"reader-pts":1.600000,"cache-end":19.960000},"#,
        r#"{"type":"audio","cache-duration":18.622000,"reader-pts":1.369780,"cache-end":19.991780}],"#,
        r#""bof-cached":true,"eof-cached":true,"seekable-ranges":[{"start":0.000000,"end":19.991780}]}"#
    );

    /// 同一个属性在 `av://lavfi:` 源上的原文：没有 `raw-input-rate`（不是网络流），
    /// `eof` 是 `false`。没这个键时调用方必须拿到 `None`，不能拿 0 当“读到了”。
    const LAVFI_SNAPSHOT: &str = concat!(
        r#"{"cache-end":1.560000,"reader-pts":0.600000,"cache-duration":0.960000,"#,
        r#""eof":false,"underrun":false,"idle":false,"total-bytes":2974848,"#,
        r#""fw-bytes":2974848,"debug-low-level-seeks":0,"debug-byte-level-seeks":0,"#,
        r#""debug-ts-last":1.560000,"ts-per-stream":[{"type":"video","cache-duration":0.960000}],"#,
        r#""bof-cached":false,"eof-cached":false,"seekable-ranges":[]}"#
    );

    #[test]
    fn node_map_reads_integer_and_flag_entries() {
        let map = parse_node_map(HTTP_STREAM_SNAPSHOT).expect("mpv 的 JSON 必须能解析");
        assert_eq!(map.int("fw-bytes"), Some(2_538_704));
        assert_eq!(map.int("total-bytes"), Some(2_755_040));
        assert_eq!(map.int("raw-input-rate"), Some(2_262_052));
        assert_eq!(map.flag("eof"), Some(true));
        assert_eq!(map.flag("underrun"), Some(false));
        assert_eq!(map.flag("bof-cached"), Some(true));
        // mpv 把 DOUBLE 打成 `18.360000`：`as_i64` 拿不到，走 f64 截断。
        assert_eq!(map.int("cache-duration"), Some(18));
    }

    #[test]
    fn node_map_missing_key_or_wrong_type_is_none() {
        let map = parse_node_map(LAVFI_SNAPSHOT).expect("mpv 的 JSON 必须能解析");
        // 不是网络流：mpv 干脆不给这个键。
        assert_eq!(map.int("raw-input-rate"), None);
        assert_eq!(map.int("no-such-field"), None);
        // 类型不对：数字不是 flag，数组 / 对象不是整数。
        assert_eq!(map.flag("total-bytes"), None);
        assert_eq!(map.int("ts-per-stream"), None);
        assert_eq!(map.flag("seekable-ranges"), None);
        // 这一份里 eof 是 false。
        assert_eq!(map.flag("eof"), Some(false));
    }

    #[test]
    fn node_map_rejects_unparseable_text() {
        assert!(parse_node_map("").is_none());
        assert!(parse_node_map("property unavailable").is_none());
        assert!(parse_node_map(r#"{"eof":"yes"}"#).is_some_and(|map| map.flag("eof").is_none()));
    }

    /// 真机对照：证明 `OptionError::rc()` 拿到的就是 libmpv 自己的错误码。
    ///
    /// 需要真实 libmpv（本机 0.42），所以 `#[ignore]`：
    ///
    /// ```bash
    /// cargo test -p nova-playback-mpv --lib -- --ignored live_set_option_reports_libmpv_error_codes
    /// ```
    ///
    /// 三件事：
    /// 1. 不存在的 option → `MPV_ERROR_OPTION_NOT_FOUND`（-5），即 `options::OPTION_NOT_FOUND`；
    /// 2. 不存在的 option 不能被 `skip_reason` 当成可跳过（名字不在名单里）；
    /// 3. 存在的 option + 非法取值 → 不是 -5（实测是 -7 `MPV_ERROR_OPTION_FORMAT`），
    ///    所以「同名 option 的其它错误码照旧失败」在真机上也是真的。
    #[test]
    #[ignore = "需要真实 libmpv；验证错误码映射，不需要 GPU / 服务端"]
    fn live_set_option_reports_libmpv_error_codes() {
        let handle = Handle::create().expect("mpv_create 失败");
        let missing = handle
            .set_option("no-such-option-xyz", "no")
            .expect_err("不存在的 option 必须失败");
        eprintln!("missing option → {missing:?}");
        assert_eq!(
            missing.rc(),
            Some(crate::options::OPTION_NOT_FOUND),
            "libmpv 的 OPTION_NOT_FOUND 不是 -5：{missing:?}"
        );
        assert!(
            crate::options::skip_reason("no-such-option-xyz", -5).is_none(),
            "不存在的 option 名字不在跳过名单里，不能跳过"
        );

        // 存在的 option + 非法取值：错误码必须不是 -5，否则「只跳过 -5」的规则会在真机上
        // 把真正的格式错误也一并吞掉。
        let bad_value = handle
            .set_option("sub-ass-override", "no-such-value-xyz")
            .expect_err("非法取值必须失败");
        eprintln!("bad value → {bad_value:?}");
        assert_ne!(
            bad_value.rc(),
            Some(crate::options::OPTION_NOT_FOUND),
            "非法取值不能报成 OPTION_NOT_FOUND：{bad_value:?}"
        );
        // 值非法时就算名字在跳过名单里也不能跳过。
        let rc = bad_value.rc().unwrap_or(0);
        assert!(!crate::options::is_skippable_option("ytdl", rc));
    }
}
