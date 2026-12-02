// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 测试侧的 GL 回读 / 状态设置：把引擎交出来的纹理挂到临时 FBO 上读回 RGBA8。
//!
//! 产品代码不回读，所以这里自己从 `eglGetProcAddress` 解析需要的入口点（与
//! `docs/testing.md` 的「真机用例自己搭最小环境」一致）。
//!
//! 这份模块原样来自 `tests/live.rs`（体检 R6-1 的回归需要 spy/状态断言），现在同时给
//! `tests/tracks.rs` 的 PGS 像素用例复用；unsafe 块与 `Probe::load` 的转换形状保持原样。

#![allow(unsafe_code)]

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
    pub fn load(gpa: unsafe extern "C" fn(*const std::ffi::c_char) -> *mut c_void) -> Option<Self> {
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
