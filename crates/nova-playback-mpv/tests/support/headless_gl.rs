// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 无窗口 GL 上下文（`libEGL` 的 surfaceless 平台），`live.rs` 与 `soak.rs` 共用。
//!
//! 用 `dlopen`/`dlsym` 拿 EGL 入口点，**不链接** libEGL/libGL，所以没有显示会话的机器
//! （CI、ssh、systemd 单元）也能跑真机用例。`tests/` 下的子目录不会被当成独立测试目标，
//! 两个测试文件各自 `#[path = "support/headless_gl.rs"] mod headless_gl;` 引入同一份源码。

use nova_playback_mpv::GlFunctions;

/// 本文件里唯一的 unsafe 集中区：`dlopen`/`dlsym` 与 EGL 调用。
pub mod egl {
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

    /// 建一个 EGL surfaceless 上下文并 make current（桌面 GL 3.x）。
    pub fn create() -> Result<HeadlessGl, String> {
        create_api(false)
    }

    /// `es=true` 走 GLES 3（与 Slint 的 femtovg 后端一致）。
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
pub fn gl_functions() -> (GlFunctions, egl::HeadlessGl) {
    let headless = egl::create().expect("EGL surfaceless 上下文创建失败");
    let functions = GlFunctions::from_egl_get_proc_address(headless.get_proc_address)
        .expect("装载 GL 入口点失败");
    (functions, headless)
}
