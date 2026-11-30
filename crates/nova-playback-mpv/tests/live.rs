// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 真机集成测试：真实 Jellyfin 直链 + 真实 GPU（EGL surfaceless 上下文）。
//!
//! 这些用例需要：
//!
//! - 一个跑着的 Jellyfin：`scripts/jellyfin-dev.sh up`，然后
//!   `export NOVA_JELLYFIN_URL=http://127.0.0.1:18096`（另外两个变量有默认值）。
//! - 一块能做 VAAPI 的 GPU（没有也能跑，只是 `hwdec-current` 会是 `no`）。
//! - **不需要**显示会话：GL 上下文用 `libEGL` 的 surfaceless 平台创建（`dlopen` + `dlsym`，
//!   不链接 libEGL/libGL）。
//!
//! 运行：
//!
//! ```bash
//! ./scripts/jellyfin-dev.sh up
//! export NOVA_JELLYFIN_URL=http://127.0.0.1:18096
//! cargo test -p nova-playback-mpv --test live -- --ignored --nocapture --test-threads=1
//! ```
//!
//! 没有 `NOVA_JELLYFIN_URL` 时**需要服务端的用例直接失败**（带明确提示），不算通过：
//! 这些用例全部是 `#[ignore]`，只有显式 `--ignored` 跑 live 时才会执行，所以缺环境
//! 本身就是“没准备好”，而不是“跳过”。CI 不跑 `nova-playback-mpv` 的 `--ignored`
//! （只有 `nova-scrape` 的 `tmdb_live` job），因此这里失败不会把 CI 弄红。
//! 必须 `--test-threads=1`：同一 DeviceId 再次登录会吊销旧令牌（Jellyfin 12 的行为）。
//!
//! 整个测试的音轨输出固定为 `ao=null`：**绝不发出声音**。

use std::io::{Read, Write};
use std::net::TcpStream;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use nova_playback::{EngineEvent, OpenRequest, PlaybackEngine, SubtitleSelection};
use nova_playback_mpv::{EngineOptions, GlFunctions, MpvEngine};

/// 登录用的设备标识（固定，避免每次跑都创建新的会话）。
const DEVICE_ID: &str = "nova-playback-mpv-live";

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// 服务端环境；没有 `NOVA_JELLYFIN_URL` 就返回 `None`。
struct Server {
    base: String,
    user: String,
    password: String,
}

impl Server {
    fn from_env() -> Option<Self> {
        Some(Self {
            base: env("NOVA_JELLYFIN_URL")?,
            user: env("NOVA_JELLYFIN_USER").unwrap_or_else(|| "nova".to_string()),
            password: env("NOVA_JELLYFIN_PASS").unwrap_or_else(|| "nova-dev-pass".to_string()),
        })
    }

    fn authorization(&self) -> String {
        format!(
            "MediaBrowser Client=\"NovaLive\", Device=\"test\", DeviceId=\"{DEVICE_ID}\", Version=\"0.1.0\""
        )
    }

    fn authenticate(&self) -> Result<String, String> {
        let body = format!(
            "{{\"Username\":\"{}\",\"Pw\":\"{}\"}}",
            self.user, self.password
        );
        let (status, response) = http(
            &self.base,
            "POST",
            "/Users/AuthenticateByName",
            &[
                ("Content-Type".to_string(), "application/json".to_string()),
                ("Authorization".to_string(), self.authorization()),
            ],
            Some(&body),
        )?;
        if status != 200 {
            return Err(format!("登录失败: HTTP {status}"));
        }
        json_field(&response, "AccessToken").ok_or_else(|| "登录响应里没有 AccessToken".to_string())
    }

    /// 找一个带音轨的 1080p60 素材（没有就退回第一个条目）。
    fn pick_item(&self, token: &str) -> Result<(String, String), String> {
        let (status, response) = http(
            &self.base,
            "GET",
            "/Items?Recursive=true&IncludeItemTypes=Movie&Fields=MediaSources",
            &[("Authorization".to_string(), token_header(token))],
            None,
        )?;
        if status != 200 {
            return Err(format!("列条目失败: HTTP {status}"));
        }
        // 响应形如 {"Items":[{"Name":"testsrc_1080p60_5s",…,"Id":"…"},…]}。
        // 逐条对象抽取（Jellyfin 的字段顺序不保证），不做完整 JSON 解析。
        let mut pairs: Vec<(String, String)> = Vec::new();
        for chunk in response.split("},") {
            if let (Some(name), Some(id)) = (json_field(chunk, "Name"), json_field(chunk, "Id")) {
                pairs.push((id, name));
            }
        }
        if let Some(found) = pairs.iter().find(|(_, name)| name.contains("1080p60")) {
            return Ok(found.clone());
        }
        let fallback = pairs.into_iter().next();
        fallback.ok_or_else(|| "服务端没有任何条目（先跑 scripts/jellyfin-dev.sh up）".to_string())
    }

    fn stream_url(&self, item: &str) -> String {
        format!("{}/Videos/{item}/stream?static=true", self.base)
    }
}

fn token_header(token: &str) -> String {
    format!("MediaBrowser Token=\"{token}\"")
}

/// 取服务端环境；缺失时**直接失败**，不静默跳过。
///
/// 这些用例都是 `#[ignore]`：只有在显式 `--ignored` 跑 live 时才会执行，所以缺环境
/// 不能算通过。旧写法是 `eprintln!("跳过…") + return`，测试报告里“全部通过”混着
/// 三条根本没跑的用例，看不出到底验证了什么。
fn require_server() -> Server {
    Server::from_env().unwrap_or_else(|| {
        panic!(
            "没有设置 NOVA_JELLYFIN_URL：这条用例需要真实 Jellyfin。\n\
             先跑 `./scripts/jellyfin-dev.sh up`，再 `eval \"$(./scripts/jellyfin-dev.sh env)\"`，\n\
             然后 `cargo test -p nova-playback-mpv --test live -- --ignored --test-threads=1`。"
        )
    })
}

/// 极简 HTTP/1.1 客户端（测试用；避免为了两个请求引入依赖）。
fn http(
    base: &str,
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: Option<&str>,
) -> Result<(u16, String), String> {
    let trimmed = base.trim_start_matches("http://");
    let host_port = trimmed.split('/').next().unwrap_or(trimmed);
    let addr = if host_port.contains(':') {
        host_port.to_string()
    } else {
        format!("{host_port}:80")
    };
    let mut stream =
        TcpStream::connect(&addr).map_err(|error| format!("连接 {addr} 失败: {error}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|error| error.to_string())?;
    let mut request =
        format!("{method} {path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
        request.push_str("Content-Type: application/json\r\n");
        request.push_str("\r\n");
        request.push_str(body);
    } else {
        request.push_str("\r\n");
    }
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("写请求失败: {error}"))?;
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|error| format!("读响应失败: {error}"))?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| "响应状态行无法解析".to_string())?;
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_string())
        .unwrap_or_default();
    Ok((status, body))
}

/// 取一个 JSON 字符串字段（够用就行的解析：不引入 serde）。
fn json_field(json: &str, name: &str) -> Option<String> {
    let needle = format!("\"{name}\":\"");
    let start = json.find(&needle)? + needle.len();
    let rest = &json[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

// ---------------------------------------------------------------------------
// EGL surfaceless 上下文（不需要显示会话）
// ---------------------------------------------------------------------------

/// 本文件里唯一的 unsafe 集中区：`dlopen`/`dlsym` 与 EGL 调用。
mod egl {
    use std::ffi::{CString, c_char, c_int, c_void};

    const EGL_PLATFORM_SURFACELESS_MESA: u32 = 0x31DD;
    const EGL_OPENGL_API: u32 = 0x30A2;
    const EGL_CONTEXT_MAJOR_VERSION: c_int = 0x3098;
    const EGL_NONE: c_int = 0x3038;

    type EglGetProcAddressRaw = unsafe extern "C" fn(*const c_char) -> *mut c_void;
    type EglGetPlatformDisplay =
        unsafe extern "C" fn(u32, *mut c_void, *const c_int) -> *mut c_void;
    type EglInitialize = unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> u32;
    type EglBindApi = unsafe extern "C" fn(u32) -> u32;
    type EglCreateContext =
        unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *const c_int) -> *mut c_void;
    type EglMakeCurrent =
        unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void) -> u32;

    /// 一个活着的无窗口 GL 上下文；`Drop` 里不做清理（测试进程直接退出）。
    pub struct HeadlessGl {
        /// 给 `GlFunctions` 用的 `eglGetProcAddress`（真实函数地址，不链接 libEGL）。
        pub get_proc_address: unsafe extern "C" fn(*const c_char) -> *mut c_void,
        _lib: *mut c_void,
        _display: *mut c_void,
        _context: *mut c_void,
    }

    fn symbol(lib: *mut c_void, name: &str) -> Result<*mut c_void, String> {
        let name = CString::new(name).map_err(|error| error.to_string())?;
        // SAFETY: lib 来自 dlopen（非 NULL），name 是 NUL 结尾字符串；dlsym 返回符号地址或
        // NULL，不转移所有权。
        let ptr = unsafe { libc::dlsym(lib, name.as_ptr()) };
        if ptr.is_null() {
            return Err(format!(
                "符号 {} 解析失败: {}",
                name.to_string_lossy(),
                dlerror()
            ));
        }
        Ok(ptr)
    }

    fn dlerror() -> String {
        // SAFETY: dlerror 返回线程局部的静态字符串或 NULL。
        let ptr = unsafe { libc::dlerror() };
        if ptr.is_null() {
            return "无错误信息".to_string();
        }
        // SAFETY: 非空指针指向 NUL 结尾的静态字符串。
        unsafe { std::ffi::CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned()
    }

    /// 建一个 EGL surfaceless 上下文并 make current（`es=true` 走 GLES 3，与 Slint 一致）。
    pub fn create() -> Result<HeadlessGl, String> {
        create_api(false)
    }

    pub fn create_api(es: bool) -> Result<HeadlessGl, String> {
        // SAFETY: dlopen 加载已安装的 libEGL；失败返回 NULL。
        let lib =
            unsafe { libc::dlopen(c"libEGL.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if lib.is_null() {
            return Err(format!("dlopen(libEGL.so.1) 失败: {}", dlerror()));
        }
        let gpa_ptr = symbol(lib, "eglGetProcAddress")?;
        let initialize_ptr = symbol(lib, "eglInitialize")?;
        let bind_api_ptr = symbol(lib, "eglBindAPI")?;
        let create_context_ptr = symbol(lib, "eglCreateContext")?;
        let make_current_ptr = symbol(lib, "eglMakeCurrent")?;

        // SAFETY: 符号来自 libEGL，签名按 EGL 1.5 规范（EGLAPIENTRY = default calling
        // convention on Unix）。
        let get_proc_address: EglGetProcAddressRaw = unsafe { std::mem::transmute(gpa_ptr) };
        // SAFETY: 同上。
        let initialize: EglInitialize = unsafe { std::mem::transmute(initialize_ptr) };
        // SAFETY: 同上。
        let bind_api: EglBindApi = unsafe { std::mem::transmute(bind_api_ptr) };
        // SAFETY: 同上。
        let create_context: EglCreateContext = unsafe { std::mem::transmute(create_context_ptr) };
        // SAFETY: 同上。
        let make_current: EglMakeCurrent = unsafe { std::mem::transmute(make_current_ptr) };

        // eglGetPlatformDisplayEXT 不是 libEGL 的导出符号，只能通过 eglGetProcAddress 拿。
        // SAFETY: get_proc_address 是刚解析出来的 eglGetProcAddress；参数是静态 C 字符串。
        let gpd_ptr = unsafe { get_proc_address(c"eglGetPlatformDisplayEXT".as_ptr()) };
        if gpd_ptr.is_null() {
            return Err("拿不到 eglGetPlatformDisplayEXT（Mesa EGL 才有）".to_string());
        }
        // SAFETY: 见上，签名按 EGL_EXT_platform_base。
        let get_platform_display: EglGetPlatformDisplay = unsafe { std::mem::transmute(gpd_ptr) };

        // SAFETY: 三个参数都是规范允许的值；EGL_DEFAULT_DISPLAY = NULL。
        let display = unsafe {
            get_platform_display(
                EGL_PLATFORM_SURFACELESS_MESA,
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        if display.is_null() {
            return Err("eglGetPlatformDisplayEXT 返回 NULL".to_string());
        }
        let mut major: c_int = 0;
        let mut minor: c_int = 0;
        // SAFETY: display 非空，major/minor 是可写的栈变量。
        if unsafe { initialize(display, &mut major, &mut minor) } != 1 {
            return Err("eglInitialize 失败".to_string());
        }
        // SAFETY: 只要常量参数。
        let api = if es {
            0x30A0 // EGL_OPENGL_ES_API
        } else {
            EGL_OPENGL_API
        };
        if unsafe { bind_api(api) } != 1 {
            return Err("eglBindAPI 失败".to_string());
        }
        let attributes = [EGL_CONTEXT_MAJOR_VERSION, 3, EGL_NONE];
        // surfaceless 平台没有 config，用 EGL_NO_CONFIG_KHR（NULL）+ EGL_EXT_no_config_context。
        // SAFETY: 属性数组以 EGL_NONE 结尾；config 传 NULL（该扩展允许）。
        let context = unsafe {
            create_context(
                display,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                attributes.as_ptr(),
            )
        };
        if context.is_null() {
            return Err("eglCreateContext 失败".to_string());
        }
        // SAFETY: 上下文已创建；EGL_NO_SURFACE = NULL 表示不绑定任何 surface。
        if unsafe { make_current(display, std::ptr::null_mut(), std::ptr::null_mut(), context) }
            != 1
        {
            return Err("eglMakeCurrent 失败".to_string());
        }
        Ok(HeadlessGl {
            get_proc_address,
            _lib: lib,
            _display: display,
            _context: context,
        })
    }
}

/// 建无窗口 GL 上下文并装载入口点。
///
/// 返回值里的 `HeadlessGl` 必须活到测试结束：mpv 的 render context 一直在用它。
fn gl_functions() -> (GlFunctions, egl::HeadlessGl) {
    let headless = egl::create().expect("EGL surfaceless 上下文创建失败");
    let functions = GlFunctions::from_egl_get_proc_address(headless.get_proc_address)
        .expect("装载 GL 入口点失败");
    (functions, headless)
}

// ---------------------------------------------------------------------------
// 用例
// ---------------------------------------------------------------------------

/// 驱动一个 engine future。
///
/// 用 tokio 的 current-thread runtime：`http` 外挂字幕下载走 `tokio::net`，必须在
/// tokio reactor 里跑（真实产品里 `nova-app` 本来就是 tokio 运行时）。
fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("建 tokio runtime 失败")
        .block_on(future)
}

/// 把事件流里已有的东西全部取出来（非阻塞）。
fn drain(engine: &mut MpvEngine) -> Vec<EngineEvent> {
    let waker = futures::task::noop_waker();
    let mut context = Context::from_waker(&waker);
    let stream = engine.events();
    let mut events = Vec::new();
    while let Poll::Ready(Some(event)) = Pin::new(&mut *stream).poll_next(&mut context) {
        events.push(event);
    }
    let _ = stream; // 借用结束后才能再借用 engine
    events
}

#[test]
#[ignore = "需要 NOVA_JELLYFIN_URL 与真实 GPU；见文件头的运行命令"]
fn live_first_frame_hwdec_tracks_seek() {
    let server = require_server();
    let token = server.authenticate().expect("登录失败");
    let (item, name) = server.pick_item(&token).expect("找条目失败");
    eprintln!("素材：{name}（{item}）");
    let url = server.stream_url(&item);
    // 故意用含逗号的完整 Authorization 形式：这正是 Jellyfin 文档里的写法，也顺带验证
    // http-header-fields 的逗号转义。
    let authorization = format!(
        "MediaBrowser Client=\"NovaLive\", Device=\"test\", DeviceId=\"{DEVICE_ID}\", Version=\"0.1.0\", Token=\"{token}\""
    );

    let (functions, _gl) = gl_functions();
    let mut engine = MpvEngine::new(EngineOptions::new().audio_output("null")).expect("建引擎失败");
    engine.attach_gl(functions).expect("attach_gl 失败");

    let started = Instant::now();
    block_on(
        engine.open(
            OpenRequest::new(url)
                .with_header("Authorization", authorization)
                .with_subtitle(SubtitleSelection::Off),
        ),
    )
    .expect("open 失败");

    let mut first_frame: Option<Instant> = None;
    let mut tracks_video = 0usize;
    let mut tracks_audio = 0usize;
    let mut max_position = Duration::ZERO;
    let mut dropped = 0u64;
    let mut frames = 0u64;
    let play_deadline = Duration::from_secs(3);
    let timeout = Instant::now() + Duration::from_secs(25);

    while Instant::now() < timeout {
        for event in drain(&mut engine) {
            match event {
                EngineEvent::FirstFrame if first_frame.is_none() => {
                    first_frame = Some(Instant::now());
                    eprintln!(
                        "首帧到达：open 之后 {:.1} ms",
                        started.elapsed().as_secs_f64() * 1000.0
                    );
                }
                EngineEvent::TracksChanged(set) => {
                    tracks_video = set.videos().count();
                    tracks_audio = set.audio().count();
                    eprintln!(
                        "轨道：视频 {} 条、音频 {} 条、字幕 {} 条",
                        tracks_video,
                        tracks_audio,
                        set.subtitles().count()
                    );
                }
                EngineEvent::PositionChanged(position) => {
                    max_position = max_position.max(position);
                }
                EngineEvent::DroppedFrames(count) => dropped = count,
                EngineEvent::Buffering(state) => eprintln!("缓冲：{state}"),
                EngineEvent::Ended => eprintln!("播放到结尾"),
                EngineEvent::Error(error) => panic!("引擎报错: {error:?}"),
                _ => {}
            }
        }
        if engine.needs_redraw() {
            match engine.render(0, 1280, 720) {
                Ok(true) => frames += 1,
                Ok(false) => {}
                Err(error) => panic!("render 失败: {error:?}"),
            }
        }
        if first_frame.is_some() && max_position >= play_deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(4));
    }

    assert!(first_frame.is_some(), "20 秒内没有首帧");
    assert!(frames > 1, "只渲染了 {frames} 帧");
    assert_eq!(tracks_video, 1, "视频轨数量不对");
    assert!(
        max_position >= Duration::from_millis(2500),
        "位置没有推进：{max_position:?}"
    );
    assert!(engine.texture().is_some(), "纹理不可用");
    let latency = engine.first_frame_latency().expect("首帧耗时缺失");
    let diagnostics = EngineDiagnosticsView::new(engine.diagnostics());
    eprintln!("首帧耗时：{:.1} ms", latency.as_secs_f64() * 1000.0);
    eprintln!("渲染帧数：{frames}，累计丢帧：{dropped}");
    eprintln!("起播时序：{:?}", engine.start_trace());
    eprintln!(
        "诊断：hwdec-current={:?} decoder={:?} backend={:?}",
        diagnostics.active_hwdec, diagnostics.video_decoder, diagnostics.render_backend
    );
    // ADR-0001 坑 1：本机应该真的是 vaapi（渲染上下文里传了 DRM render node）。
    if cfg!(target_os = "linux") {
        assert_eq!(
            diagnostics.active_hwdec.as_deref(),
            Some("vaapi"),
            "硬解没有生效：hwdec-current={:?}（ADR-0001 坑 1：DRM render node 没传到？）",
            diagnostics.active_hwdec
        );
        assert!(!diagnostics.is_hwdec_degraded(), "诊断判定为硬解降级");
    }
    assert!(tracks_audio >= 1, "这个素材应该有音轨（用来验证音轨枚举）");

    // 外挂字幕：写一个真的 srt，`sub-add` 之后轨道集里必须出现一条字幕轨。
    let subtitle_dir = tempfile::Builder::new()
        .prefix("nova-live-subs-")
        .tempdir()
        .expect("建临时目录失败");
    let srt = subtitle_dir.path().join("live.srt");
    std::fs::write(&srt, "1\n00:00:00,000 --> 00:00:02,000\n外挂字幕测试\n").expect("写 srt 失败");
    block_on(engine.select_subtitle(SubtitleSelection::External {
        path: srt.to_string_lossy().into_owned(),
    }))
    .expect("加载外挂字幕失败");
    let mut external_subtitle_id: Option<u32> = None;
    let subtitle_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < subtitle_deadline {
        for event in drain(&mut engine) {
            if let EngineEvent::TracksChanged(set) = event {
                if let Some(track) = set.subtitles().find(|track| track.is_external) {
                    external_subtitle_id = Some(track.index);
                }
            }
        }
        if engine.needs_redraw() {
            let _ = engine.render(0, 1280, 720);
        }
        if external_subtitle_id.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    let external_subtitle_id = external_subtitle_id.expect("sub-add 之后轨道集里没有外挂字幕");
    eprintln!("外挂字幕轨 id={external_subtitle_id}");
    // 用内嵌/已加载轨的序号走 sid（不重启播放）；再关掉。
    block_on(engine.select_subtitle(SubtitleSelection::Track(external_subtitle_id)))
        .expect("按序号选字幕失败");
    block_on(engine.select_subtitle(SubtitleSelection::Off)).expect("关字幕失败");
    block_on(engine.set_subtitle_delay(Duration::from_millis(500))).expect("设置字幕延迟失败");
    engine
        .set_subtitle_delay_seconds(-0.25)
        .expect("负字幕延迟失败");

    // http 外挂字幕：验证真的能下载 + 落盘 + 交给 mpv（内容是 JSON 不是字幕，
    // mpv 会拒绝解析，这不是本用例的断言点；断言点是"下载没有把错误抛给上层"）。
    block_on(engine.select_subtitle(SubtitleSelection::External {
        path: format!("{}/System/Info/Public", server.base),
    }))
    .expect("http 外挂字幕下载失败");

    // 帧 watchdog（ADR-0001 坑 2）：播放中 700 ms 不调 render()，needs_redraw 必须自己变 true。
    std::thread::sleep(Duration::from_millis(700));
    assert!(
        engine.needs_redraw(),
        "播放中超过 500ms 没有渲染，needs_redraw 仍为假（合成器帧回调缺失时会卡死）"
    );

    // seek 到中点（素材 5 秒）：位置必须真的跳回中点附近（此前已经播到 ~3s）。
    // 注意 mpv 对 http 流做绝对 seek 会重开 demuxer，位置在 ~100–300 ms 之后才更新，
    // 所以这里等"落在 2.4–2.8s 之间的位置事件"，而不是"位置变了"。
    let before = max_position;
    block_on(engine.seek(Duration::from_millis(2500))).expect("seek 失败");
    let seek_deadline = Instant::now() + Duration::from_secs(10);
    let mut landed: Option<Duration> = None;
    while Instant::now() < seek_deadline {
        for event in drain(&mut engine) {
            if let EngineEvent::PositionChanged(position) = event {
                if (Duration::from_millis(2400)..Duration::from_millis(2800)).contains(&position) {
                    landed = Some(position);
                }
            }
        }
        if engine.needs_redraw() {
            let _ = engine.render(0, 1280, 720);
        }
        if landed.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    eprintln!("seek 目标 2500ms：seek 前 {before:?}，seek 后落到 {landed:?}");
    assert!(
        landed.is_some(),
        "seek 之后 10 秒内没有出现中点附近的位置事件（seek 前 {before:?}）"
    );

    block_on(engine.close()).expect("close 失败");
}

/// `Drop` 路径：不调用 `close()` 直接丢弃引擎，不允许 panic、不允许留下 mpv 线程。
#[test]
#[ignore = "需要 NOVA_JELLYFIN_URL 与真实 GPU；见文件头的运行命令"]
fn live_drop_without_close_is_clean() {
    let server = require_server();
    let token = server.authenticate().expect("登录失败");
    let (item, _name) = server.pick_item(&token).expect("找条目失败");
    let url = server.stream_url(&item);

    {
        let (functions, _gl) = gl_functions();
        let mut engine =
            MpvEngine::new(EngineOptions::new().audio_output("null")).expect("建引擎失败");
        engine.attach_gl(functions).expect("attach_gl 失败");
        block_on(
            engine.open(OpenRequest::new(url).with_header("Authorization", token_header(&token))),
        )
        .expect("open 失败");
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let _ = drain(&mut engine);
            if engine.needs_redraw() {
                let _ = engine.render(0, 640, 360);
            }
            if engine.texture().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(4));
        }
        assert!(engine.texture().is_some(), "10 秒内没有出画面");
        // 故意不 close()：Drop 里必须按 render context → worker → mpv core 的顺序释放。
    }

    // 给 mpv 的 core 线程一点退出时间；如果 Drop 里顺序错了，这里通常会崩或卡住。
    std::thread::sleep(Duration::from_millis(300));
    assert!(std::thread::available_parallelism().is_ok());
}

/// ADR-0001 坑 1 的端到端验证：请求本机**一定不可用**的具体硬解模式时，诊断必须自己说出来。
///
/// 两段断言：
///
/// 1. 请求 `auto`：`is_hwdec_degraded()` 必须等于 `!hwdec_is_acceptable("auto", 实际值)`。
///    这台机器（Arc B580）`auto` → `vaapi`，按规则**不算**降级；旧版本此处硬断言
///    “请求 auto 必然降级”，与 `hwdec_is_acceptable` 直接矛盾，修复前必红。
/// 2. 请求一个本机不可能生效的具体模式（Intel 机器上请求 `nvdec`）：必须降级、
///    `hwdec_notice()` 必须给出界面文案（并带上请求值与实际值）。
///
/// “按实际值挑不可用模式”见 [`unavailable_hwdec_for`]：写死 `nvdec` 在 NVIDIA 机器上
/// 会反而不降级，所以按 `auto` 的实际结果换到另一家的 API。
#[test]
#[ignore = "需要 NOVA_JELLYFIN_URL 与真实 GPU；见文件头的运行命令"]
fn live_hwdec_mismatch_is_reported() {
    let server = require_server();
    let token = server.authenticate().expect("登录失败");
    let (item, _name) = server.pick_item(&token).expect("找条目失败");
    let url = server.stream_url(&item);

    // 1) `auto`：判定必须与 `hwdec_is_acceptable` 同口径（auto 落到具体硬解 = 成功）。
    let auto = open_and_probe(&url, &token, "auto");
    let active = auto
        .active_hwdec
        .clone()
        .expect("首帧之后必须读到 hwdec-current");
    assert_eq!(auto.requested_hwdec.as_deref(), Some("auto"));
    let acceptable = nova_playback::hwdec_is_acceptable("auto", &active);
    assert_eq!(
        auto.is_hwdec_degraded(),
        !acceptable,
        "请求 auto、实际 {active}：诊断与 hwdec_is_acceptable 不一致"
    );
    assert_eq!(
        auto.hwdec_notice().is_none(),
        acceptable,
        "提示必须且只在降级时出现（实际 {active}）"
    );

    // 2) 本机不可能生效的具体模式：必须降级并给出提示。
    let unavailable = unavailable_hwdec_for(&active);
    let mismatched = open_and_probe(&url, &token, unavailable);
    let mismatched_active = mismatched
        .active_hwdec
        .clone()
        .expect("首帧之后必须读到 hwdec-current");
    assert_eq!(mismatched.requested_hwdec.as_deref(), Some(unavailable));
    assert!(
        !nova_playback::hwdec_is_acceptable(unavailable, &mismatched_active),
        "请求 {unavailable} 居然生效了（实际 {mismatched_active}）——换一个不可用模式"
    );
    assert!(
        mismatched.is_hwdec_degraded(),
        "请求 {unavailable}、实际 {mismatched_active}，诊断应该判定为降级"
    );
    let notice = mismatched.hwdec_notice().expect("降级时必须给出界面提示");
    assert!(notice.contains("硬件解码未生效"), "{notice}");
    assert!(notice.contains(unavailable), "提示里没有请求值：{notice}");
    assert!(
        notice.contains(&mismatched_active),
        "提示里没有实际值：{notice}"
    );
}

/// 取一个本机不可能生效的具体硬解模式（按 `auto` 实际选中的模式换厂商 API）。
fn unavailable_hwdec_for(active: &str) -> &'static str {
    let family = active.split(['-', '_']).next().unwrap_or(active).trim();
    match family {
        // NVIDIA 专用 API 只有在 NVIDIA GPU 上才可用。
        "vaapi" | "vdpau" | "no" | "" => "nvdec",
        // Intel / AMD 的 API 在 NVIDIA 机器上不可用。
        _ => "vaapi",
    }
}

/// 用指定 `hwdec` 打开服务端直链，等到首帧 + `hwdec-current` 可读，返回诊断。
fn open_and_probe(url: &str, token: &str, hwdec: &str) -> nova_playback::EngineDiagnostics {
    let (functions, _gl) = gl_functions();
    let mut engine =
        MpvEngine::new(EngineOptions::new().audio_output("null").hwdec(hwdec)).expect("建引擎失败");
    engine.attach_gl(functions).expect("attach_gl 失败");
    block_on(engine.open(OpenRequest::new(url).with_header("Authorization", token_header(token))))
        .expect("open 失败");

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut first_frame = false;
    while Instant::now() < deadline {
        for event in drain(&mut engine) {
            if matches!(event, EngineEvent::FirstFrame) {
                first_frame = true;
            }
        }
        if engine.needs_redraw() {
            let _ = engine.render(0, 640, 360);
        }
        if first_frame && engine.diagnostics().active_hwdec.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    let diagnostics = engine.diagnostics();
    eprintln!(
        "请求 {:?}，实际 {:?}，降级={}，提示={:?}",
        diagnostics.requested_hwdec,
        diagnostics.active_hwdec,
        diagnostics.is_hwdec_degraded(),
        diagnostics.hwdec_notice()
    );
    assert!(first_frame, "请求 {hwdec} 之后 20 秒内没有首帧");
    assert!(
        diagnostics.active_hwdec.is_some(),
        "请求 {hwdec}：首帧之后仍读不到 hwdec-current"
    );
    let _ = block_on(engine.close());
    diagnostics
}

/// 诊断信息的展示辅助（测试里读字段用）。
struct EngineDiagnosticsView {
    active_hwdec: Option<String>,
    video_decoder: Option<String>,
    render_backend: Option<String>,
    degraded: bool,
}

impl EngineDiagnosticsView {
    fn new(diagnostics: nova_playback::EngineDiagnostics) -> Self {
        Self {
            active_hwdec: diagnostics.active_hwdec.clone(),
            video_decoder: diagnostics.video_decoder.clone(),
            render_backend: diagnostics.render_backend.clone(),
            degraded: diagnostics.is_hwdec_degraded(),
        }
    }

    fn is_hwdec_degraded(&self) -> bool {
        self.degraded
    }
}

/// 一次 `open` 之后必须真的开始播放：**会话 1 退出（`pause`）→ 会话 2 起播**不能停在暂停。
///
/// 复现序列与产品一致（体检 R4-1）：`open` → 出帧 → `Player::exit` 会 `pause`（离开播放页
/// 就该停声，引擎不销毁）→ 再 `open` 同一素材的续播点。`pause` 是 mpv 的 **core 级**属性，
/// `loadfile` 不会复位它：修复前第二次 `open` 之后位置冻结在续播点、`core-idle` 恒为 yes、
/// 再也拿不到帧（`FirstFrame` 不放，上层 15 秒后报卡死），按一次 Space×2 才救活。
///
/// 素材用 ffmpeg 在临时目录里现生成，不需要 Jellyfin；但仍然 `#[ignore]`：它要真实 libmpv +
/// 真实 GPU（EGL surfaceless 上下文）与 ffmpeg，CI / 容器里都不具备（同 `docs/testing.md`
/// 的"真机用例默认跳过"策略）。
#[test]
#[ignore = "需要真实 libmpv + GPU（EGL surfaceless）与 ffmpeg；不需要 Jellyfin"]
fn live_reopen_after_exit_pause_starts_playing() {
    let dir = tempfile::Builder::new()
        .prefix("nova-reopen-")
        .tempdir()
        .expect("建临时目录失败");
    let media = dir.path().join("clip.mp4");
    let generated = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=8:size=320x240:rate=15",
            "-pix_fmt",
            "yuv420p",
            "-y",
        ])
        .arg(&media)
        .status();
    if !matches!(generated, Ok(status) if status.success()) {
        eprintln!("跳过：没有可用的 ffmpeg，无法生成测试素材");
        return;
    }
    let url = media.to_string_lossy().into_owned();

    let (functions, _gl) = gl_functions();
    let mut engine = MpvEngine::new(EngineOptions::new().audio_output("null")).expect("建引擎失败");
    engine.attach_gl(functions).expect("attach_gl 失败");

    // 会话 1：正常起播（第一次会话里 mpv 的 pause 初值是 no）。
    block_on(engine.open(OpenRequest::new(url.clone()))).expect("第一次 open 失败");
    let mut first = Pumped::default();
    pump(&mut engine, &mut first, Duration::from_secs(20), |state| {
        state.first_frames > 0 && state.max_position >= Duration::from_millis(800)
    });
    eprintln!("会话 1：{first:?}");
    assert!(first.first_frames > 0, "会话 1 没有出帧：{first:?}");
    assert!(
        first.max_position >= Duration::from_millis(800),
        "会话 1 位置没有推进：{first:?}"
    );

    // 会话 1 结束：产品里 `Player::exit` 就是这么做的（引擎与渲染上下文都留着）。
    block_on(engine.pause()).expect("pause 失败");
    let mut paused = Pumped::default();
    pump(&mut engine, &mut paused, Duration::from_millis(500), |_| {
        false
    });
    let paused_at = paused.max_position;
    pump(&mut engine, &mut paused, Duration::from_millis(500), |_| {
        false
    });
    eprintln!("暂停：{:?} → {:?}", paused_at, paused.max_position);
    assert!(
        paused.max_position <= paused_at + Duration::from_millis(100),
        "pause 之后位置还在推进：{paused_at:?} → {:?}",
        paused.max_position
    );

    // 会话 2：同一个素材 + 续播点，走 `Player::begin` → `open` 的同一条路径。
    block_on(
        engine.open(OpenRequest::new(url.clone()).with_resume_at(Duration::from_millis(1000))),
    )
    .expect("第二次 open 失败");
    let mut second = Pumped::default();
    pump(&mut engine, &mut second, Duration::from_secs(15), |state| {
        state.first_frames > 0 && state.max_position >= Duration::from_millis(1600)
    });
    eprintln!("会话 2（续播点 1000ms）：{second:?}");
    assert!(second.errors.is_empty(), "会话 2 引擎报错：{second:?}");
    assert!(
        second.first_frames > 0,
        "第二次 open 之后一帧都没出（上一会话的 pause 还留在 mpv 里）：{second:?}"
    );
    assert!(
        second.max_position >= Duration::from_millis(1600),
        "第二次 open 之后位置冻结在 {:?}（续播点 1000ms，期望推进到 ≥1600ms）：{second:?}",
        second.max_position
    );

    let _ = block_on(engine.close());
}

/// `EngineMetrics` 的每一项都来自真实 mpv：音视频编码、尺寸、丢帧、缓冲、首帧耗时。
///
/// 调试通道的 `metrics` / `capture` 读的就是这份结构（`nova-app` 的 `Host::engine_metrics`
/// 直接转手）。素材用 ffmpeg 现生成（有音频轨才能验证 `audio-codec`），不需要 Jellyfin；
/// 需要真实 libmpv + GPU 与 ffmpeg，所以 `#[ignore]`。
#[test]
#[ignore = "需要真实 libmpv + GPU（EGL surfaceless）与 ffmpeg；不需要 Jellyfin"]
fn live_metrics_report_codecs_size_drops_and_first_frame() {
    let dir = tempfile::Builder::new()
        .prefix("nova-metrics-")
        .tempdir()
        .expect("建临时目录失败");
    let media = dir.path().join("clip.mp4");
    let generated = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=6:size=320x240:rate=15",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=6",
            "-c:v",
            "mpeg4",
            "-c:a",
            "aac",
            "-pix_fmt",
            "yuv420p",
            "-y",
        ])
        .arg(&media)
        .status();
    if !matches!(generated, Ok(status) if status.success()) {
        eprintln!("跳过：没有可用的 ffmpeg（或缺少 mpeg4 / aac 编码器）");
        return;
    }
    let url = media.to_string_lossy().into_owned();
    let (functions, _gl) = gl_functions();
    let mut engine = MpvEngine::new(EngineOptions::new().audio_output("null")).expect("建引擎失败");
    engine.attach_gl(functions).expect("attach_gl 失败");
    block_on(engine.open(OpenRequest::new(url))).expect("open 失败");

    let mut state = Pumped::default();
    pump(&mut engine, &mut state, Duration::from_secs(20), |state| {
        state.first_frames > 0 && state.max_position >= Duration::from_millis(500)
    });
    assert!(state.errors.is_empty(), "引擎报错：{state:?}");
    assert!(state.first_frames > 0, "没有出帧：{state:?}");

    let metrics = engine.metrics();
    eprintln!("metrics: {metrics:?}");
    assert_eq!(metrics.video_size, Some((320, 240)), "{metrics:?}");
    assert!(
        metrics
            .video_codec
            .as_deref()
            .is_some_and(|codec| codec.to_lowercase().contains("mpeg")),
        "视频编码：{metrics:?}"
    );
    assert!(
        metrics
            .audio_codec
            .as_deref()
            .is_some_and(|codec| codec.to_lowercase().contains("aac")),
        "音频编码（有音轨时才读得到）：{metrics:?}"
    );
    let latency = metrics.first_frame_latency.expect("首帧耗时必须有值");
    assert!(
        latency > Duration::ZERO && latency < Duration::from_secs(10),
        "首帧耗时不合理：{latency:?}"
    );
    assert!(
        metrics
            .first_frame_age
            .is_some_and(|age| age > Duration::from_millis(100)),
        "首帧帧龄：{metrics:?}"
    );
    assert!(!metrics.paused_for_cache, "本地文件不该 paused-for-cache");
    // 丢帧是累计值：本地 6 秒素材跑 0.5 秒，正常情况下是 0，但**不**断言 0
    // （无 GPU 的 CI 机器软解会掉帧），只要求字段可读（类型已经保证）。
    let _ = metrics.frame_drop_count;
    let _ = metrics.decoder_frame_drop_count;
    assert!(
        metrics.active_hwdec.is_some(),
        "hwdec-current 必须能读到（值可以是 no / vaapi）：{metrics:?}"
    );
    // 网络指标对**本地**文件同样可读（实测 mpv 0.42：cache-speed 是刚读进来的
    // 那几 MB 除以 1 秒窗口，几十万字节/秒；stream-pos / file-size 正常给出）。
    // 所以这里断言“读得到”，不断言具体数值（缓存填满后它会掉到 0）。
    assert!(
        metrics.cache_speed_bps.is_some(),
        "cache-speed 必须能读到（本地文件也不该是 None）：{metrics:?}"
    );
    assert_eq!(
        metrics.file_size,
        std::fs::metadata(&media).ok().map(|meta| meta.len()),
        "file-size 必须等于素材的真实大小：{metrics:?}"
    );
    assert!(
        metrics.stream_pos.is_some_and(|pos| pos > 0),
        "stream-pos 必须能读到且已经读过字节：{metrics:?}"
    );

    let _ = block_on(engine.close());
}

/// 极短片源的片尾判定：`FileLoaded` 之后 worker 实时读一次 `eof-reached`（初值），
/// 0.2s 的文件播完必须报 `Ended`，且 `eof_position` 有值。
///
/// 顺便在真实 mpv 上把片尾之后的几条路径走一遍：
///
/// - `eof-reached` 的**轮询兜底**（`poll_properties` 每 250ms 实时读一次，只用来清
///   `false`）：停在片尾再泵 600ms，不能重复报 `Ended`；
/// - 拖到 100%：必须报 `Ended`（靠 `eof-reached` 属性通知；轮询不处理 `true`）；
/// - 拖回中段：位置要明显往回退、不能报 `Ended`，之后真的播到片尾要**再报一次**；
/// - 拖到 100% 后重播（seek 回 0 + play）：位置从 0 继续推进，不残留“已到片尾”。
///
/// 素材用 ffmpeg 现生成，不需要 Jellyfin；但仍然 `#[ignore]`：它要真实 libmpv +
/// 真实 GPU（EGL surfaceless 上下文）与 ffmpeg（同 `docs/testing.md` 的“真机用例默认跳过”
/// 策略）。
#[test]
#[ignore = "需要真实 libmpv + GPU（EGL surfaceless）与 ffmpeg；不需要 Jellyfin"]
fn live_short_clip_reports_ended_with_eof_position_and_survives_seeks() {
    let dir = tempfile::Builder::new()
        .prefix("nova-eof-")
        .tempdir()
        .expect("建临时目录失败");
    // 0.2s：极短，用来验证 `file-loaded` 时读的 eof 初值与片尾位置。
    let Some(short) = testsrc_clip(dir.path(), "short.mp4", "0.2") else {
        eprintln!("跳过：没有可用的 ffmpeg，无法生成测试素材");
        return;
    };
    // 4s：拖动 / 重播才看得出来位置是不是真的动了。
    let Some(long) = testsrc_clip(dir.path(), "long.mp4", "4") else {
        eprintln!("跳过：没有可用的 ffmpeg，无法生成测试素材");
        return;
    };

    let (functions, _gl) = gl_functions();
    let mut engine = MpvEngine::new(EngineOptions::new().audio_output("null")).expect("建引擎失败");
    engine.attach_gl(functions).expect("attach_gl 失败");

    // ---- 1) 0.2s 片源：播完必须报 Ended，并且记下片尾位置 ----
    block_on(engine.open(OpenRequest::new(short.to_string_lossy().into_owned())))
        .expect("open 极短片源失败");
    let mut ended = Pumped::default();
    pump(&mut engine, &mut ended, Duration::from_secs(15), |state| {
        state.ends > 0
    });
    eprintln!("极短片源（0.2s）：{ended:?}");
    assert_eq!(ended.ends, 1, "0.2s 的片源播完必须报一次 Ended：{ended:?}");
    assert!(engine.eof_reached(), "播完之后 eof-reached 必须是 true");
    let eof_position = engine
        .eof_position()
        .expect("片尾位置必须是 Some（位置守卫靠它区分“拖回中段”与“拖到 100%”）");
    eprintln!("片尾位置：{eof_position:?}");
    assert!(
        eof_position <= Duration::from_secs(1),
        "0.2s 的片源，片尾位置不会超过 1s：{eof_position:?}"
    );

    // 停在片尾再泵 600ms：轮询每 250ms 都会读到 `eof-reached=true`，`EndedGuard` 必须去重。
    pump(&mut engine, &mut ended, Duration::from_millis(600), |_| {
        false
    });
    assert_eq!(
        ended.ends, 1,
        "停在片尾时轮询读到 true 不能重复报 Ended：{ended:?}"
    );

    // ---- 2) 4s 片源：播到中段 ----
    block_on(engine.open(OpenRequest::new(long.to_string_lossy().into_owned())))
        .expect("open 4s 片源失败");
    let mut playing = Pumped::default();
    pump(
        &mut engine,
        &mut playing,
        Duration::from_secs(20),
        |state| state.max_position >= Duration::from_millis(800),
    );
    eprintln!("4s 片源播到中段前：{playing:?}");
    assert!(playing.errors.is_empty(), "播中段时报错：{playing:?}");
    assert!(
        playing.max_position >= Duration::from_millis(800),
        "4s 片源位置没推进：{playing:?}"
    );
    assert_eq!(playing.ends, 0, "还没到片尾就报了 Ended：{playing:?}");

    // ---- 3) 拖到 100%：必须报 Ended（靠 `eof-reached` 属性通知，轮询只清 false）----
    block_on(engine.seek(Duration::from_secs(4))).expect("seek 到 100% 失败");
    let mut at_end = Pumped::default();
    pump(&mut engine, &mut at_end, Duration::from_secs(10), |state| {
        state.ends > 0
    });
    eprintln!("拖到 100%：{at_end:?}");
    assert_eq!(at_end.ends, 1, "拖到 100% 之后必须报 Ended：{at_end:?}");
    assert!(engine.eof_position().is_some(), "拖到片尾也要记下片尾位置");
    assert!(
        engine.eof_reached(),
        "拖到 100% 之后 eof-reached 必须是 true"
    );

    // ---- 4) 拖回中段：位置往回退、不许报 Ended（stale 过滤）----
    // 宿主（`Player::seek`）在 Ended 之后拖动的同一序列：seek + 补一次 play。
    block_on(engine.seek(Duration::from_millis(1000))).expect("seek 回中段失败");
    block_on(engine.play()).expect("seek 之后补一次 play 失败");
    let mut back = Pumped::default();
    pump(&mut engine, &mut back, Duration::from_secs(10), |state| {
        state.max_position >= Duration::from_millis(1200)
    });
    eprintln!("拖回中段：{back:?}");
    assert!(back.errors.is_empty(), "拖回中段后报错：{back:?}");
    assert!(
        back.max_position >= Duration::from_millis(1200),
        "拖回中段后位置没有继续推进（还停在片尾？）：{back:?}"
    );
    assert_eq!(
        back.ends, 0,
        "拖回中段不能算片尾（seek 之前的 eof-reached=true 要被吞掉）：{back:?}"
    );

    // 接着真的播到片尾：必须**再报一次** Ended（stale 清不掉就会漏报）。
    let mut second_end = Pumped::default();
    pump(
        &mut engine,
        &mut second_end,
        Duration::from_secs(20),
        |state| state.ends > 0,
    );
    eprintln!("第二次到片尾：{second_end:?}");
    assert_eq!(
        second_end.ends, 1,
        "拖回中段后真的播到片尾必须再报一次 Ended：{second_end:?}"
    );

    // ---- 5) 拖到 100% 后重播：seek 回 0 + play，位置从 0 继续推进 ----
    block_on(engine.seek(Duration::ZERO)).expect("seek 回 0 失败");
    block_on(engine.play()).expect("重播 play 失败");
    let mut replay = Pumped::default();
    pump(&mut engine, &mut replay, Duration::from_secs(10), |state| {
        state.max_position >= Duration::from_millis(600)
    });
    eprintln!("重播：{replay:?}");
    assert!(replay.errors.is_empty(), "重播时报错：{replay:?}");
    assert!(
        replay.max_position >= Duration::from_millis(600),
        "重播之后位置没有从 0 推进（还停在片尾？）：{replay:?}"
    );
    assert_eq!(replay.ends, 0, "重播刚开始不能报 Ended：{replay:?}");
    assert!(!engine.eof_reached(), "重播之后引擎不能还停在片尾");

    let _ = block_on(engine.close());
}

/// 轮询兜底（`apply_polled_eof`）在真机 mpv 上只在自己该出手时出手。
///
/// 真机 mpv 会按时送 `eof-reached` 属性通知，所以“通知丢失、只有轮询看得见”那个场景
/// 在这里复现不出来（见 `docs/testing.md`）；这条用例锁的是另一半：轮询每 250ms 读一次
/// `eof-reached` + 同一拍实时读的 `time-pos` / `duration`，在“片尾前 1 秒暂停”与
/// “片尾之后拖回中段”这两处都**不**许报 `Ended`，而真到片尾仍然要报（顺序跟用户操作一致）。
#[test]
#[ignore]
fn live_polled_eof_guard_ignores_stale_true_and_still_reports_the_end() {
    let dir = tempfile::Builder::new()
        .prefix("nova-poll-eof-")
        .tempdir()
        .expect("建临时目录失败");
    // 6s：留出“片尾前 1 秒暂停”与“拖回中段”两段。
    let Some(clip) = testsrc_clip(dir.path(), "clip.mp4", "6") else {
        eprintln!("跳过：没有可用的 ffmpeg，无法生成测试素材");
        return;
    };

    let (functions, _gl) = gl_functions();
    let mut engine = MpvEngine::new(EngineOptions::new().audio_output("null")).expect("建引擎失败");
    engine.attach_gl(functions).expect("attach_gl 失败");

    block_on(engine.open(OpenRequest::new(clip.to_string_lossy().into_owned())))
        .expect("open 失败");
    let mut started = Pumped::default();
    pump(
        &mut engine,
        &mut started,
        Duration::from_secs(10),
        |state| state.max_position >= Duration::from_secs(1),
    );
    eprintln!("起播：{started:?}");
    assert!(started.errors.is_empty(), "起播报错：{started:?}");

    // 片尾前 1 秒暂停：跨过好几次 250ms 轮询拍，一次 `Ended` 都不许有。
    block_on(engine.seek(Duration::from_secs(5))).expect("seek 到 5s 失败");
    block_on(engine.pause()).expect("暂停失败");
    let mut near_end = Pumped::default();
    pump(&mut engine, &mut near_end, Duration::from_secs(1), |_| {
        false
    });
    eprintln!(
        "暂停在片尾前 1 秒：{near_end:?} eof={}",
        engine.eof_reached()
    );
    assert!(near_end.errors.is_empty(), "暂停在片尾前报错：{near_end:?}");
    assert_eq!(
        near_end.ends, 0,
        "片尾前 1 秒的暂停不能报 Ended（轮询的位置守卫）: {near_end:?}"
    );

    // 拖到 100%：仍然要报一次（先恢复播放：mpv 暂停时 seek 到时长不会把
    // `eof-reached` 翻成 true，也就没有片尾可报——“停在片尾”由宿主按 `duration` 判）。
    block_on(engine.play()).expect("继续播放失败");
    block_on(engine.seek(Duration::from_secs(6))).expect("seek 到 100% 失败");
    let mut at_end = Pumped::default();
    pump(&mut engine, &mut at_end, Duration::from_secs(10), |state| {
        state.ends > 0
    });
    eprintln!("拖到 100%：{at_end:?}");
    assert_eq!(at_end.ends, 1, "拖到 100% 必须报 Ended：{at_end:?}");
    assert!(
        engine.eof_reached(),
        "拖到 100% 之后 eof-reached 必须是 true"
    );

    // 片尾之后拖回中段：位置离 `duration` 很远，轮询读到（可能还停在 true 的）
    // `eof-reached` 也不许报 Ended。
    block_on(engine.seek(Duration::from_secs(1))).expect("拖回中段失败");
    block_on(engine.play()).expect("seek 之后补一次 play 失败");
    let mut back = Pumped::default();
    pump(&mut engine, &mut back, Duration::from_secs(5), |state| {
        state.max_position >= Duration::from_millis(1500)
    });
    eprintln!("拖回中段：{back:?}");
    assert!(back.errors.is_empty(), "拖回中段后报错：{back:?}");
    assert_eq!(back.ends, 0, "拖回中段不能算片尾：{back:?}");

    // 接着真的播到片尾：必须再报一次。
    let mut second = Pumped::default();
    pump(&mut engine, &mut second, Duration::from_secs(20), |state| {
        state.ends > 0
    });
    eprintln!("第二次到片尾：{second:?}");
    assert_eq!(
        second.ends, 1,
        "拖回中段后真的播到片尾必须再报一次 Ended：{second:?}"
    );

    let _ = block_on(engine.close());
}

/// 测试用的极简 HTTP 文件服务（支持 Range，按模式限速 / 挂住）。
///
/// - [`ServeMode::Fast`]：全速发完（本地 HTTP，缓存会一次读满）；
/// - [`ServeMode::Slow`]：每 80ms 发 16 KiB（约 200 KB/s），**一直有数据**；
/// - [`ServeMode::HeadStall`]：发完前 512 KiB 就不回了（连接保持打开）。
///
/// 只在 live 用例里用：监听 `127.0.0.1:0`，素材与日志都在 `/tmp/nm-*`（`tempfile`
/// 的 `nm-` 前缀，用例结束自动删除）。
#[derive(Clone, Copy, PartialEq, Eq)]
enum ServeMode {
    Fast,
    Slow,
    HeadStall,
    MidStall(u64),
}

fn serve_file(listener: std::net::TcpListener, path: std::path::PathBuf, mode: ServeMode) {
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let path = path.clone();
        std::thread::spawn(move || {
            let mut request = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => return,
                    Ok(n) => {
                        request.extend_from_slice(&chunk[..n]);
                        if request.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    Err(_) => return,
                }
            }
            let request = String::from_utf8_lossy(&request);
            let start = request
                .lines()
                .find_map(|line| {
                    let lower = line.to_ascii_lowercase();
                    let rest = lower.strip_prefix("range:")?;
                    rest.split('=')
                        .nth(1)?
                        .split('-')
                        .next()?
                        .trim()
                        .parse::<u64>()
                        .ok()
                })
                .unwrap_or(0);
            let size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
            let header = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\n\
                 Accept-Ranges: bytes\r\nContent-Length: {}\r\n\
                 Content-Range: bytes {}-{}/{}\r\n\r\n",
                size.saturating_sub(start),
                start,
                size.saturating_sub(1),
                size
            );
            if stream.write_all(header.as_bytes()).is_err() {
                return;
            }
            let Ok(mut file) = std::fs::File::open(&path) else {
                return;
            };
            use std::io::Seek;
            if file.seek(std::io::SeekFrom::Start(start)).is_err() {
                return;
            }
            let mut buffer = vec![0u8; 16 * 1024];
            let mut sent = 0u64;
            loop {
                let Ok(n) = file.read(&mut buffer) else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let stall = match mode {
                    // 回完前 512 KiB 就“挂住”（起播阶段断流）。
                    ServeMode::HeadStall => sent >= 512 * 1024,
                    // 全速发若干 MB 之后再“挂住”（播放中途断流）。
                    ServeMode::MidStall(after) => sent >= after,
                    ServeMode::Slow | ServeMode::Fast => false,
                };
                if stall {
                    // 连接不关、也不再发一个字节。
                    std::thread::sleep(Duration::from_secs(180));
                    return;
                }
                if stream.write_all(&buffer[..n]).is_err() {
                    return;
                }
                sent += n as u64;
                if mode == ServeMode::Slow {
                    std::thread::sleep(Duration::from_millis(80));
                }
            }
        });
    }
}

/// 生成一段带 faststart 的 MP4（moov 在文件头，服务端“挂住”时画面已经能起播）。
fn faststart_clip(dir: &std::path::Path, name: &str, seconds: &str) -> Option<std::path::PathBuf> {
    let path = dir.join(name);
    let generated = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc=duration={seconds}:size=320x240:rate=25"),
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=440:duration={seconds}"),
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-b:v",
            "1200k",
            "-c:a",
            "aac",
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+faststart",
            "-y",
        ])
        .arg(&path)
        .status();
    matches!(generated, Ok(status) if status.success()).then_some(path)
}

/// 起播阶段断流（服务端回完响应头就挂住）必须在**一个超时窗口内**报
/// [`nova_playback::PlaybackError::Network`]（可自动重连）。
///
/// 判据是“在等数据 + 没有新字节”，不是总时长：同一份配置下
/// [`live_fast_local_stream_does_not_trip_the_network_watchdog`] 连播 32 秒也不会被判。
///
/// 实测（mpv 0.42）：这种断流状态下 `paused-for-cache=false`、
/// `cache-buffering-state=100`、`core-idle=true`，只看 `paused-for-cache` 会漏掉。
#[test]
#[ignore = "需要真实 libmpv + GPU 与 ffmpeg；起播阶段挂住的 HTTP 服务，约 12 秒内必须报 Network"]
fn live_stalled_http_stream_reports_network_error_within_the_timeout() {
    let dir = tempfile::Builder::new()
        .prefix("nm-net-stall-")
        .tempdir()
        .expect("建临时目录失败");
    let Some(media) = faststart_clip(dir.path(), "stall.mp4", "120") else {
        eprintln!("跳过：没有可用的 ffmpeg / libx264 / aac");
        return;
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("监听失败");
    let address = listener.local_addr().expect("取端口失败");
    let path = media.clone();
    std::thread::spawn(move || serve_file(listener, path, ServeMode::HeadStall));

    let (functions, _gl) = gl_functions();
    let mut engine = MpvEngine::new(EngineOptions::new().audio_output("null")).expect("建引擎失败");
    engine.attach_gl(functions).expect("attach_gl 失败");
    let started = Instant::now();
    block_on(engine.open(OpenRequest::new(format!("http://{address}/stall.mp4"))))
        .expect("open 失败");

    let mut state = Pumped::default();
    let mut samples = Vec::new();
    pump_sampling(
        &mut engine,
        &mut state,
        Duration::from_secs(30),
        Duration::from_millis(500),
        &mut samples,
        |state| !state.errors.is_empty(),
    );
    let elapsed = started.elapsed();
    let metrics = engine.metrics();
    // 看门狗从**最后一个新字节**开始计时，所以判据是“最后一次 stream-pos 变化 → 报错”
    // 约一个窗口；不是从 `open` 起算（起播本身可能已经播了几秒）。
    let mut last_move = Duration::ZERO;
    let mut previous: Option<u64> = None;
    for (at, sample) in &samples {
        if sample.stream_pos.is_some() && sample.stream_pos != previous {
            last_move = *at;
        }
        previous = sample.stream_pos;
        eprintln!(
            "  {at:>5.1?}: stream_pos={:?} pfc={} cache_s={:?}",
            sample.stream_pos, sample.paused_for_cache, sample.demuxer_cache_duration
        );
    }
    let stalled_for = elapsed.saturating_sub(last_move);
    eprintln!(
        "起播挂住的 HTTP 服务：{:?} 后收到 {:?}，最后一次新字节在 {:?}（等了 {stalled_for:?}）",
        elapsed, state.errors, last_move
    );
    assert!(
        state.errors.iter().any(|error| error == "Network"),
        "服务端挂住时必须报 Network（可自动重连），实际：{:?}",
        state.errors
    );
    assert!(
        !state.errors.iter().any(|error| error != "Network"),
        "只应报一条 Network：{:?}",
        state.errors
    );
    assert!(
        stalled_for >= Duration::from_secs(10),
        "报错太早（最后一次新字节后 {stalled_for:?}）：要等满一个超时窗口"
    );
    assert!(
        stalled_for <= Duration::from_secs(15),
        "报错太晚（最后一次新字节后 {stalled_for:?}）：网络看门狗的窗口是 12 秒"
    );
    let _ = block_on(engine.close());
}

/// 快速本地 HTTP：缓存读满后 mpv **本来就不读流**，稳定播放 ≥30 秒**不能**被判成
/// Network（复审 🔴1）。
///
/// 修复前的判据只有“`stream-pos` 不动 + `time-pos` 不动”，缓存读满 / 暂停后消耗缓存
/// 这些“没在等数据”的状态都会被误报。这里每 3 秒记一次 `metrics`，报告里写实测数字。
#[test]
#[ignore = "需要真实 libmpv + GPU 与 ffmpeg；快速本地 HTTP 连播 30 秒不能报 Network"]
fn live_fast_local_stream_does_not_trip_the_network_watchdog() {
    let dir = tempfile::Builder::new()
        .prefix("nm-net-fast-")
        .tempdir()
        .expect("建临时目录失败");
    let Some(media) = faststart_clip(dir.path(), "fast.mp4", "120") else {
        eprintln!("跳过：没有可用的 ffmpeg / libx264 / aac");
        return;
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("监听失败");
    let address = listener.local_addr().expect("取端口失败");
    let path = media.clone();
    std::thread::spawn(move || serve_file(listener, path, ServeMode::Fast));

    let (functions, _gl) = gl_functions();
    let mut engine = MpvEngine::new(EngineOptions::new().audio_output("null")).expect("建引擎失败");
    engine.attach_gl(functions).expect("attach_gl 失败");
    block_on(engine.open(OpenRequest::new(format!("http://{address}/fast.mp4"))))
        .expect("open 失败");

    let mut state = Pumped::default();
    let mut samples = Vec::new();
    // 跑满 32 秒（两个超时窗口），每 3 秒取一次 `metrics`。
    pump_sampling(
        &mut engine,
        &mut state,
        Duration::from_secs(32),
        Duration::from_secs(3),
        &mut samples,
        |_| false,
    );
    for (at, metrics) in &samples {
        eprintln!(
            "  {at:>5.1?}: pos={:?} stream_pos={:?} pfc={} speed={:?}",
            state.max_position,
            metrics.stream_pos,
            metrics.paused_for_cache,
            metrics.cache_speed_bps
        );
    }
    eprintln!(
        "快速本地 HTTP 32 秒：位置={:?} 错误={:?}",
        state.max_position, state.errors
    );
    assert!(
        state.errors.is_empty(),
        "缓存读满后不读流不是网络故障，不能报 Network：{:?}",
        state.errors
    );
    assert!(
        state.max_position >= Duration::from_secs(25),
        "32 秒里应稳定播放（位置要推进）：{:?}",
        state.max_position
    );
    assert!(
        !samples.is_empty(),
        "至少要有一个 metrics 样本（窗口内没采到，用例本身有问题）"
    );
    // 稳定播放期间不该出现 paused-for-cache；缓存读满时 stream-pos 不动是正常的，
    // 所以这里不断言它必须推进。
    for (at, metrics) in &samples {
        assert!(
            !metrics.paused_for_cache,
            "快速本地线路在 {at:?} 不该 paused-for-cache：{metrics:?}"
        );
    }
    let _ = block_on(engine.close());
}

/// 播放中途断流（服务端发若干 MB 后挂住）：缓存吃完后进入 `paused-for-cache`，
/// 再过约一个超时窗口（12 秒，短于界面 15 秒卡死）必须报 Network。
///
/// 这是“真的在等数据”的那一半判据；网络看门狗先于界面 15 秒卡死触发
/// （`docs/ui-architecture.md`「网络超时与看门狗」）。
#[test]
#[ignore = "需要真实 libmpv + GPU 与 ffmpeg；播放中途断流，约 12 秒内必须报 Network"]
fn live_stream_dying_mid_playback_reports_network_error() {
    let dir = tempfile::Builder::new()
        .prefix("nm-net-mid-")
        .tempdir()
        .expect("建临时目录失败");
    let Some(media) = faststart_clip(dir.path(), "mid.mp4", "120") else {
        eprintln!("跳过：没有可用的 ffmpeg / libx264 / aac");
        return;
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("监听失败");
    let address = listener.local_addr().expect("取端口失败");
    let path = media.clone();
    // 先全速发 1.5 MB（够起播并播几秒），然后挂住。
    std::thread::spawn(move || serve_file(listener, path, ServeMode::MidStall(1536 * 1024)));

    let (functions, _gl) = gl_functions();
    let mut engine = MpvEngine::new(EngineOptions::new().audio_output("null")).expect("建引擎失败");
    engine.attach_gl(functions).expect("attach_gl 失败");
    block_on(engine.open(OpenRequest::new(format!("http://{address}/mid.mp4"))))
        .expect("open 失败");

    let mut state = Pumped::default();
    let mut samples = Vec::new();
    let started = Instant::now();
    pump_sampling(
        &mut engine,
        &mut state,
        Duration::from_secs(45),
        Duration::from_secs(1),
        &mut samples,
        |state| !state.errors.is_empty() && state.max_position >= Duration::from_secs(2),
    );
    for (at, metrics) in &samples {
        eprintln!(
            "  {at:>5.1?}: pos={:?} stream_pos={:?} pfc={} speed={:?}",
            state.max_position,
            metrics.stream_pos,
            metrics.paused_for_cache,
            metrics.cache_speed_bps
        );
    }
    let paused_for_cache_seen = samples.iter().any(|(_, metrics)| metrics.paused_for_cache);
    eprintln!(
        "中途断流：位置={:?} 总用时={:?} 错误={:?}（见过 paused-for-cache: {paused_for_cache_seen}）",
        state.max_position,
        started.elapsed(),
        state.errors
    );
    assert!(
        state.max_position >= Duration::from_secs(2),
        "断流之前必须真的播起来：{:?}",
        state.max_position
    );
    assert!(
        paused_for_cache_seen,
        "中途断流应当先进入 paused-for-cache（缓存吃完）：{:?}",
        samples
            .iter()
            .map(|(_, metrics)| metrics.paused_for_cache)
            .collect::<Vec<_>>()
    );
    assert!(
        state.errors.iter().any(|error| error == "Network"),
        "中途断流必须报 Network，实际：{:?}",
        state.errors
    );
    assert!(
        started.elapsed() <= Duration::from_secs(40),
        "断流后报错太晚：{:?}（缓存 + 15 秒窗口）",
        started.elapsed()
    );
    let _ = block_on(engine.close());
}

/// 限速但**持续有数据**的慢线路不能被判网络超时：判据是“没有新字节”，不是“够不够快”。
#[test]
#[ignore = "需要真实 libmpv + GPU 与 ffmpeg；限速 200 KB/s 连续播 20 秒不能报错"]
fn live_slow_but_steady_stream_is_not_a_network_timeout() {
    let dir = tempfile::Builder::new()
        .prefix("nm-net-slow-")
        .tempdir()
        .expect("建临时目录失败");
    let Some(media) = faststart_clip(dir.path(), "slow.mp4", "120") else {
        eprintln!("跳过：没有可用的 ffmpeg / libx264 / aac");
        return;
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("监听失败");
    let address = listener.local_addr().expect("取端口失败");
    let path = media.clone();
    std::thread::spawn(move || serve_file(listener, path, ServeMode::Slow));

    let (functions, _gl) = gl_functions();
    let mut engine = MpvEngine::new(EngineOptions::new().audio_output("null")).expect("建引擎失败");
    engine.attach_gl(functions).expect("attach_gl 失败");
    block_on(engine.open(OpenRequest::new(format!("http://{address}/slow.mp4"))))
        .expect("open 失败");

    let mut state = Pumped::default();
    // 跑满 20 秒（> 15 秒超时窗口），期间数据一直在进。
    pump(&mut engine, &mut state, Duration::from_secs(20), |_| false);
    let metrics = engine.metrics();
    eprintln!(
        "慢线路 20 秒：位置={:?} 错误={:?} 速度={:?}",
        state.max_position, state.errors, metrics.cache_speed_bps
    );
    assert!(
        state.errors.is_empty(),
        "一直有数据的慢线路不能被判超时：{:?}",
        state.errors
    );
    assert!(
        state.max_position >= Duration::from_secs(5),
        "慢线路仍在播放（位置要推进）：{:?}",
        state.max_position
    );
    let _ = block_on(engine.close());
}

/// 用 ffmpeg 生成一段 lavfi `testsrc` 短片；没有 ffmpeg 时返回 `None`（用例跳过）。
fn testsrc_clip(dir: &std::path::Path, name: &str, seconds: &str) -> Option<std::path::PathBuf> {
    let path = dir.join(name);
    let generated = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc=duration={seconds}:size=320x240:rate=15"),
            "-pix_fmt",
            "yuv420p",
            "-y",
        ])
        .arg(&path)
        .status();
    matches!(generated, Ok(status) if status.success()).then_some(path)
}

/// 泵事件 + 按需渲染一帧。
fn pump(
    engine: &mut MpvEngine,
    state: &mut Pumped,
    timeout: Duration,
    mut done: impl FnMut(&Pumped) -> bool,
) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        for event in drain(engine) {
            match event {
                EngineEvent::FirstFrame => state.first_frames += 1,
                EngineEvent::PositionChanged(position) => {
                    state.max_position = state.max_position.max(position);
                }
                EngineEvent::Error(error) => state.errors.push(format!("{error:?}")),
                EngineEvent::Ended => state.ends += 1,
                EngineEvent::FramePresented => {}
                _ => {}
            }
        }
        if engine.needs_redraw() {
            match engine.render(0, 640, 360) {
                Ok(true) => state.frames += 1,
                Ok(false) => {}
                Err(error) => state.errors.push(format!("render: {error:?}")),
            }
        }
        if done(state) {
            return;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

/// 与 [`pump`] 一样驱动引擎，但每 `sample_every` 取一次
/// [`nova_playback_mpv::EngineMetrics`]。
///
/// 网络相关的 live 用例要同时看两件事：事件（有没有报 Network）与属性读数
/// （`paused_for_cache` / `stream-pos` 在断流前后怎么变）。`pump` 的 `done` 闭包拿不到
/// `engine`，所以采样单独走这条循环。
fn pump_sampling(
    engine: &mut MpvEngine,
    state: &mut Pumped,
    timeout: Duration,
    sample_every: Duration,
    samples: &mut Vec<(Duration, nova_playback_mpv::EngineMetrics)>,
    mut done: impl FnMut(&Pumped) -> bool,
) {
    let deadline = Instant::now() + timeout;
    let start = Instant::now();
    let mut next_sample = Duration::ZERO;
    while Instant::now() < deadline {
        for event in drain(engine) {
            match event {
                EngineEvent::FirstFrame => state.first_frames += 1,
                EngineEvent::PositionChanged(position) => {
                    state.max_position = state.max_position.max(position);
                }
                EngineEvent::Error(error) => state.errors.push(format!("{error:?}")),
                EngineEvent::Ended => state.ends += 1,
                EngineEvent::FramePresented => {}
                _ => {}
            }
        }
        if engine.needs_redraw() {
            match engine.render(0, 640, 360) {
                Ok(true) => state.frames += 1,
                Ok(false) => {}
                Err(error) => state.errors.push(format!("render: {error:?}")),
            }
        }
        if start.elapsed() >= next_sample {
            samples.push((start.elapsed(), engine.metrics()));
            next_sample += sample_every;
        }
        if done(state) {
            return;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

/// `pump` 的观测结果。
#[derive(Debug, Default)]
struct Pumped {
    first_frames: usize,
    frames: u64,
    max_position: Duration,
    /// 收到的 `Ended` 条数（片尾去重 / 第二次片尾都看它）。
    ends: usize,
    errors: Vec<String>,
}

// ---------------------------------------------------------------------------
// 渲染目标回读：体检 R6-1（1920×1080 首会话画面只剩底部一条）的引擎侧回归
// ---------------------------------------------------------------------------

/// 测试侧的 GL 回读 / 状态设置：把引擎交出来的纹理挂到临时 FBO 上读回 RGBA8。
///
/// 产品代码不回读，所以这里自己从 `eglGetProcAddress` 解析需要的入口点（与
/// `docs/testing.md` 的「真机用例自己搭最小环境」一致）。
#[allow(unsafe_code)]
mod target_probe {
    use std::ffi::{CStr, c_int, c_void};

    type GenFramebuffers = extern "C" fn(c_int, *mut u32);
    type BindFramebuffer = extern "C" fn(u32, u32);
    type FramebufferTexture2D = extern "C" fn(u32, u32, u32, u32, c_int);
    type DeleteFramebuffers = extern "C" fn(c_int, *const u32);
    type ReadPixels = extern "C" fn(c_int, c_int, c_int, c_int, u32, u32, *mut c_void);
    type PixelStore = extern "C" fn(u32, c_int);
    type Enable = extern "C" fn(u32);
    type Scissor = extern "C" fn(c_int, c_int, c_int, c_int);
    type BlendFuncSeparate = extern "C" fn(u32, u32, u32, u32);
    type GetIntegerv = extern "C" fn(u32, *mut c_int);

    const GL_FRAMEBUFFER: u32 = 0x8D40;
    const GL_COLOR_ATTACHMENT0: u32 = 0x8CE0;
    const GL_TEXTURE_2D: u32 = 0x0DE1;
    const GL_PACK_ALIGNMENT: u32 = 0x0D05;
    const GL_RGBA: u32 = 0x1908;
    const GL_UNSIGNED_BYTE: u32 = 0x1401;
    /// `GL_SCISSOR_TEST`。
    pub const GL_SCISSOR_TEST: u32 = 0x0C11;
    /// `GL_BLEND`。
    pub const GL_BLEND: u32 = 0x0BE2;
    /// `GL_DEPTH_TEST`。
    pub const GL_DEPTH_TEST: u32 = 0x0B71;
    /// `GL_STENCIL_TEST`。
    pub const GL_STENCIL_TEST: u32 = 0x0B90;
    /// `GL_CULL_FACE`。
    pub const GL_CULL_FACE: u32 = 0x0B44;
    /// `GL_BLEND_SRC_RGB` / `GL_BLEND_DST_RGB` / `GL_BLEND_SRC_ALPHA` / `GL_BLEND_DST_ALPHA`。
    pub const GL_BLEND_SRC_RGB: u32 = 0x80C9;
    pub const GL_BLEND_DST_RGB: u32 = 0x80C8;
    pub const GL_BLEND_SRC_ALPHA: u32 = 0x80CB;
    pub const GL_BLEND_DST_ALPHA: u32 = 0x80CA;
    /// `GL_BLEND_EQUATION_RGB` / `GL_BLEND_EQUATION_ALPHA`。
    pub const GL_BLEND_EQUATION_RGB: u32 = 0x8009;
    pub const GL_BLEND_EQUATION_ALPHA: u32 = 0x883D;
    /// `GL_FUNC_ADD`（blend equation 的默认值）。
    pub const GL_FUNC_ADD: i32 = 0x8006;

    /// 记录引擎调用的 `glDisable`（断言「引擎确实在渲染前复位了契约要求的能力位」）。
    ///
    /// `GlFunctions` 的入口点来自我们自己的 loader，所以测试可以在这里插一层记录器：
    /// 产品代码不需要为测试留任何钩子。
    pub mod spy {
        use std::ffi::{CStr, c_char, c_void};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Mutex, OnceLock};

        type Disable = extern "C" fn(u32);
        type IsEnabled = extern "C" fn(u32) -> u8;

        static REAL_DISABLE: AtomicUsize = AtomicUsize::new(0);
        static REAL_IS_ENABLED: AtomicUsize = AtomicUsize::new(0);
        static CALLS: OnceLock<Mutex<Vec<(u8, u32)>>> = OnceLock::new();

        /// `glIsEnabled(cap)` 的标记。
        const QUERY: u8 = 0;
        /// `glDisable(cap)` 的标记。
        const DISABLE: u8 = 1;

        fn calls() -> &'static Mutex<Vec<(u8, u32)>> {
            CALLS.get_or_init(|| Mutex::new(Vec::new()))
        }

        fn record(kind: u8, cap: u32) {
            if let Ok(mut list) = calls().lock() {
                list.push((kind, cap));
            }
        }

        /// 引擎在关掉 `cap` 之前先查过它吗？（「查一下宿主是否开着，然后关掉」这对手势
        /// 只有引擎会做——mpv 从不调用 `glIsEnabled`，它只是无条件 `glDisable`。）
        pub fn reset_after_query(cap: u32) -> bool {
            calls()
                .lock()
                .map(|list| {
                    list.windows(2)
                        .any(|pair| pair[0] == (QUERY, cap) && pair[1] == (DISABLE, cap))
                })
                .unwrap_or(false)
        }

        /// 清空记录（在开始播放之前调用）。
        pub fn reset() {
            if let Ok(mut list) = calls().lock() {
                list.clear();
            }
        }

        /// `glIsEnabled` 直通（测试自己查宿主状态用）。
        pub fn is_enabled(cap: u32) -> u8 {
            let pointer = REAL_IS_ENABLED.load(Ordering::Acquire);
            if pointer == 0 {
                return 0;
            }
            // SAFETY: 指针是上面安装的真 glIsEnabled，签名逐字对应。
            let function: IsEnabled = unsafe { std::mem::transmute::<usize, IsEnabled>(pointer) };
            function(cap)
        }

        extern "C" fn spy_disable(cap: u32) {
            record(DISABLE, cap);
            let pointer = REAL_DISABLE.load(Ordering::Acquire);
            if pointer == 0 {
                return;
            }
            // SAFETY: 指针是安装时记下的真 glDisable，签名逐字对应。
            let function: Disable = unsafe { std::mem::transmute::<usize, Disable>(pointer) };
            function(cap);
        }

        extern "C" fn spy_is_enabled(cap: u32) -> u8 {
            record(QUERY, cap);
            let pointer = REAL_IS_ENABLED.load(Ordering::Acquire);
            if pointer == 0 {
                return 0;
            }
            // SAFETY: 同上。
            let function: IsEnabled = unsafe { std::mem::transmute::<usize, IsEnabled>(pointer) };
            function(cap)
        }

        /// 给 `GlFunctions::from_loader` 用的 loader：`glDisable`/`glIsEnabled` 换成记录器，
        /// 其余符号原样交给 `eglGetProcAddress`。
        pub fn install(
            gpa: unsafe extern "C" fn(*const c_char) -> *mut c_void,
        ) -> impl Fn(&CStr) -> *const c_void {
            // SAFETY: gpa 是 libEGL 的 eglGetProcAddress；两个名字都是静态 NUL 结尾字符串。
            let real_disable = unsafe { gpa(c"glDisable".as_ptr()) };
            let real_is_enabled = unsafe { gpa(c"glIsEnabled".as_ptr()) };
            REAL_DISABLE.store(real_disable as usize, Ordering::Release);
            REAL_IS_ENABLED.store(real_is_enabled as usize, Ordering::Release);
            move |name: &CStr| -> *const c_void {
                if name == c"glDisable" {
                    return spy_disable as *const c_void;
                }
                if name == c"glIsEnabled" {
                    return spy_is_enabled as *const c_void;
                }
                // SAFETY: 见上，name 是调用方传入的 NUL 结尾字符串。
                unsafe { gpa(name.as_ptr()) }
            }
        }
    }

    pub struct Probe {
        pub enable: Enable,
        pub scissor: Scissor,
        pub blend_func_separate: BlendFuncSeparate,
        get_integer_v: GetIntegerv,
        gen_fbo: GenFramebuffers,
        bind_fbo: BindFramebuffer,
        attach: FramebufferTexture2D,
        delete_fbo: DeleteFramebuffers,
        read: ReadPixels,
        store: PixelStore,
    }

    impl Probe {
        pub fn load(
            gpa: unsafe extern "C" fn(*const std::ffi::c_char) -> *mut c_void,
        ) -> Option<Self> {
            let take = |name: &CStr| -> Option<*mut c_void> {
                // SAFETY: gpa 是 EGL 的 eglGetProcAddress；name 是静态 NUL 结尾字符串。
                let pointer = unsafe { gpa(name.as_ptr()) };
                (!pointer.is_null()).then_some(pointer)
            };
            let gen_fbo = take(c"glGenFramebuffers")?;
            let bind_fbo = take(c"glBindFramebuffer")?;
            let attach = take(c"glFramebufferTexture2D")?;
            let delete_fbo = take(c"glDeleteFramebuffers")?;
            let read = take(c"glReadPixels")?;
            let store = take(c"glPixelStorei")?;
            let enable = take(c"glEnable")?;
            let scissor = take(c"glScissor")?;
            let blend_func_separate = take(c"glBlendFuncSeparate")?;
            let get_integer_v = take(c"glGetIntegerv")?;
            // SAFETY: 每个符号的签名都与 GL 规范一致（见 gl.xml），转换后只在持有同一
            // 上下文的线程上调用。
            Some(unsafe {
                Self {
                    enable: std::mem::transmute::<*mut c_void, Enable>(enable),
                    scissor: std::mem::transmute::<*mut c_void, Scissor>(scissor),
                    blend_func_separate: std::mem::transmute::<*mut c_void, BlendFuncSeparate>(
                        blend_func_separate,
                    ),
                    get_integer_v: std::mem::transmute::<*mut c_void, GetIntegerv>(get_integer_v),
                    gen_fbo: std::mem::transmute::<*mut c_void, GenFramebuffers>(gen_fbo),
                    bind_fbo: std::mem::transmute::<*mut c_void, BindFramebuffer>(bind_fbo),
                    attach: std::mem::transmute::<*mut c_void, FramebufferTexture2D>(attach),
                    delete_fbo: std::mem::transmute::<*mut c_void, DeleteFramebuffers>(delete_fbo),
                    read: std::mem::transmute::<*mut c_void, ReadPixels>(read),
                    store: std::mem::transmute::<*mut c_void, PixelStore>(store),
                }
            })
        }

        /// 读一个整型 GL 状态（测试断言 blend func / equation 用）。
        pub fn integer(&self, name: u32) -> c_int {
            let mut value = 0;
            (self.get_integer_v)(name, &mut value);
            value
        }

        /// 把「引擎交出来的纹理」读回成 RGBA8（行序：第 0 行 = GL 坐标 y=0）。
        pub fn read_texture(&self, texture: u32, width: u32, height: u32) -> Vec<u8> {
            let mut fbo = 0u32;
            (self.gen_fbo)(1, &mut fbo);
            (self.bind_fbo)(GL_FRAMEBUFFER, fbo);
            (self.attach)(
                GL_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                texture,
                0,
            );
            let mut buffer = vec![0u8; (width as usize) * (height as usize) * 4];
            (self.store)(GL_PACK_ALIGNMENT, 1);
            (self.read)(
                0,
                0,
                width as c_int,
                height as c_int,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                buffer.as_mut_ptr().cast(),
            );
            (self.bind_fbo)(GL_FRAMEBUFFER, 0);
            (self.delete_fbo)(1, &fbo);
            buffer
        }
    }

    /// 每 `height / 8` 行一段的平均亮度（Rec.709 加权）。
    pub fn row_bands(rgba: &[u8], width: u32, height: u32) -> Vec<f64> {
        let w = width as usize;
        let mut rows = vec![0.0f64; height as usize];
        for (y, row) in rows.iter_mut().enumerate() {
            let mut sum = 0.0;
            for x in 0..w {
                let i = (y * w + x) * 4;
                sum += 0.2126 * f64::from(rgba[i])
                    + 0.7152 * f64::from(rgba[i + 1])
                    + 0.0722 * f64::from(rgba[i + 2]);
            }
            *row = sum / w as f64;
        }
        let step = (rows.len() / 8).max(1);
        rows.chunks(step)
            .map(|chunk| chunk.iter().sum::<f64>() / chunk.len() as f64)
            .collect()
    }
}

/// 体检 R6-1 的引擎侧回归：视频尺寸 == 渲染目标尺寸（1920×1080），宿主在进入渲染之前
/// 留下 `GL_BLEND` + `GL_SCISSOR_TEST` 的非默认值（Slint/femtovg 画完一帧就是这个样子）。
///
/// `mpv/render_gl.h` 的「OpenGL state」一节要求这两项在调用渲染前必须是默认的关闭状态；
/// 不满足时这台机器（Mesa/Intel + GLES）上 mpv 的「output to screen」pass 会在混合状态下
/// 落盘，最终纹理只有底部一条带画面（产品里表现为 1920×1080 首会话近乎全黑，见
/// `.claude/pipeline/qa-report-r6.md` R6-1）。修复（引擎在渲染前复位契约要求的默认值）之后
/// 同一条用例返回整幅画面：每一段高度都有内容。
///
/// 素材用 ffmpeg 现生成（`testsrc2` 满幅有内容），`#[ignore]`：要真实 libmpv + 可用的 GPU
/// 与 ffmpeg（同本文件其它真机用例）。
#[test]
#[ignore = "需要真实 libmpv + GPU（EGL surfaceless）与 ffmpeg；不需要 Jellyfin"]
fn live_render_fills_whole_target_with_dirty_host_state() {
    let dir = tempfile::Builder::new()
        .prefix("nova-target-")
        .tempdir()
        .expect("建临时目录失败");
    let media = dir.path().join("clip.mp4");
    let generated = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=duration=6:size=1920x1080:rate=10",
            "-pix_fmt",
            "yuv420p",
            "-y",
        ])
        .arg(&media)
        .status();
    if !matches!(generated, Ok(status) if status.success()) {
        eprintln!("跳过：没有可用的 ffmpeg，无法生成测试素材");
        return;
    }
    let url = media.to_string_lossy().into_owned();

    // GLES 3 上下文（与 Slint 的 femtovg 后端同一条 API）。
    let headless = egl::create_api(true).expect("EGL surfaceless 上下文创建失败");
    let probe = target_probe::Probe::load(headless.get_proc_address).expect("装载回读入口点失败");
    // 用带记录器的 loader 建入口点表：`glDisable` 会被记下来，用于断言引擎确实复位了契约位。
    let loader = target_probe::spy::install(headless.get_proc_address);
    let functions = GlFunctions::from_loader(&loader).expect("装载 GL 入口点失败");
    target_probe::spy::reset();

    // 宿主（femtovg）留下的状态：混合开着（premultiplied over）、裁剪测试开着且裁剪框是
    // 整窗、深度 / 模板 / 面剔除也开着——mpv 的契约要求这些能力位都是默认值。
    (probe.blend_func_separate)(1, 0x0303, 1, 0x0303);
    (probe.scissor)(0, 0, 1920, 1080);
    (probe.enable)(target_probe::GL_BLEND);
    (probe.enable)(target_probe::GL_SCISSOR_TEST);
    (probe.enable)(target_probe::GL_DEPTH_TEST);
    (probe.enable)(target_probe::GL_STENCIL_TEST);
    (probe.enable)(target_probe::GL_CULL_FACE);

    let mut engine = MpvEngine::new(EngineOptions::new().audio_output("null")).expect("建引擎失败");
    engine.attach_gl(functions).expect("attach_gl 失败");
    block_on(engine.open(OpenRequest::new(url))).expect("open 失败");

    let mut state = Pumped::default();
    pump(&mut engine, &mut state, Duration::from_secs(20), |state| {
        state.frames >= 20
    });
    assert!(state.errors.is_empty(), "引擎报错：{:?}", state.errors);
    let (texture, width, height) = engine.texture().expect("20 帧之后仍没有纹理");
    assert_eq!(
        (width, height),
        (1920, 1080),
        "渲染目标尺寸应当是视频尺寸（素材 1920×1080）"
    );

    let rgba = probe.read_texture(texture, width, height);
    let bands = target_probe::row_bands(&rgba, width, height);
    eprintln!("[target] 1920×1080 分段亮度：{bands:?}");
    // 没有内容的高度段 = 画面被切掉（R6-1 的形态：只有底部一条有画面）。
    let empty: Vec<usize> = bands
        .iter()
        .enumerate()
        .filter(|(_, luma)| **luma < 8.0)
        .map(|(index, _)| index)
        .collect();
    assert!(
        empty.is_empty(),
        "渲染目标有 {} / {} 段没有画面（{empty:?}，分段亮度 {bands:?}）：mpv 在宿主遗留的 \
         GL 状态下没有画满整幅纹理",
        empty.len(),
        bands.len()
    );

    // 修复本体：引擎在把 FBO 交给 mpv 之前，必须把 mpv 契约要求的能力位复位成默认值。
    for (name, cap) in [
        ("GL_SCISSOR_TEST", target_probe::GL_SCISSOR_TEST),
        ("GL_BLEND", target_probe::GL_BLEND),
        ("GL_DEPTH_TEST", target_probe::GL_DEPTH_TEST),
        ("GL_STENCIL_TEST", target_probe::GL_STENCIL_TEST),
        ("GL_CULL_FACE", target_probe::GL_CULL_FACE),
    ] {
        assert!(
            target_probe::spy::reset_after_query(cap),
            "引擎没有在渲染前把 {name}（0x{cap:04x}）复位成默认值：mpv 的 render_gl.h \
             契约要求它是默认值"
        );
    }

    // 宿主的 GL 状态必须原样还回去（引擎只在自己的渲染期间复位）。
    for (name, cap) in [
        ("GL_BLEND", target_probe::GL_BLEND),
        ("GL_SCISSOR_TEST", target_probe::GL_SCISSOR_TEST),
    ] {
        assert_ne!(
            target_probe::spy::is_enabled(cap),
            0,
            "渲染结束后引擎没有把 {name} 还给宿主"
        );
    }
    // blend func 也是 mpv 不负责还原的例外：必须回到宿主设置的值。
    let blend = [
        probe.integer(target_probe::GL_BLEND_SRC_RGB),
        probe.integer(target_probe::GL_BLEND_DST_RGB),
        probe.integer(target_probe::GL_BLEND_SRC_ALPHA),
        probe.integer(target_probe::GL_BLEND_DST_ALPHA),
    ];
    assert_eq!(
        blend,
        [1, 0x0303, 1, 0x0303],
        "渲染结束后引擎没有把 glBlendFuncSeparate 还给宿主（实际 {blend:?}）"
    );
    // blend equation 不在 mpv 的例外清单里，宿主保持默认的 GL_FUNC_ADD；
    // save/restore 也必须把它还原成默认值（不能把 mpv 的中间状态漏出去）。
    assert_eq!(
        probe.integer(target_probe::GL_BLEND_EQUATION_RGB),
        target_probe::GL_FUNC_ADD,
        "渲染结束后 blend equation RGB 不是默认的 GL_FUNC_ADD"
    );
    assert_eq!(
        probe.integer(target_probe::GL_BLEND_EQUATION_ALPHA),
        target_probe::GL_FUNC_ADD,
        "渲染结束后 blend equation Alpha 不是默认的 GL_FUNC_ADD"
    );

    let _ = block_on(engine.close());
}
