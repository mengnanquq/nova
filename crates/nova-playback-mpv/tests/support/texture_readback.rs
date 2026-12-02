// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 测试侧的纹理回读：把引擎交出来的 GL 纹理挂到临时 FBO 上读回 RGBA8。
//!
//! 产品代码不回读（4K 一次回读 16 ms/帧），所以真机用例自己从 `eglGetProcAddress`
//! 解析需要的入口点（与 `docs/testing.md` 的「真机用例自己搭最小环境」一致）。
//! 这份实现给 `tests/tracks.rs` 与 `tests/live.rs` 共用：入口点装载、`glReadPixels`、
//! 行序约定都只写一次。
//!
//! 行序：引擎用 `MPV_RENDER_PARAM_FLIP_Y = 0` 渲染进自有 FBO，纹理第 0 行就是画面顶部
//! （见 `src/ffi.rs` 的 SAFETY 注释），读回的第 0 行同理。

use std::ffi::{CStr, c_char, c_int, c_void};

type GenFramebuffers = extern "C" fn(c_int, *mut u32);
type BindFramebuffer = extern "C" fn(u32, u32);
type FramebufferTexture2D = extern "C" fn(u32, u32, u32, u32, c_int);
type DeleteFramebuffers = extern "C" fn(c_int, *const u32);
type ReadPixels = extern "C" fn(c_int, c_int, c_int, c_int, u32, u32, *mut c_void);
type PixelStore = extern "C" fn(u32, c_int);

const GL_FRAMEBUFFER: u32 = 0x8D40;
const GL_COLOR_ATTACHMENT0: u32 = 0x8CE0;
const GL_TEXTURE_2D: u32 = 0x0DE1;
const GL_PACK_ALIGNMENT: u32 = 0x0D05;
const GL_RGBA: u32 = 0x1908;
const GL_UNSIGNED_BYTE: u32 = 0x1401;

/// 一个 GL 回读器；只能在创建 EGL 上下文的线程上使用。
pub struct Readback {
    gen_fbo: GenFramebuffers,
    bind_fbo: BindFramebuffer,
    attach: FramebufferTexture2D,
    delete_fbo: DeleteFramebuffers,
    read: ReadPixels,
    store: PixelStore,
}

impl Readback {
    /// 从 `eglGetProcAddress` 装载回读需要的入口点；缺任何一个返回 `None`。
    pub fn load(gpa: unsafe extern "C" fn(*const c_char) -> *mut c_void) -> Option<Self> {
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
        // SAFETY: 每个符号的签名都与 GL 规范一致（见 gl.xml），转换后只在持有同一
        // 上下文的线程上调用。
        Some(unsafe {
            Self {
                gen_fbo: std::mem::transmute::<*mut c_void, GenFramebuffers>(gen_fbo),
                bind_fbo: std::mem::transmute::<*mut c_void, BindFramebuffer>(bind_fbo),
                attach: std::mem::transmute::<*mut c_void, FramebufferTexture2D>(attach),
                delete_fbo: std::mem::transmute::<*mut c_void, DeleteFramebuffers>(delete_fbo),
                read: std::mem::transmute::<*mut c_void, ReadPixels>(read),
                store: std::mem::transmute::<*mut c_void, PixelStore>(store),
            }
        })
    }

    /// 把纹理读回成 RGBA8（第 0 行 = 画面顶部）。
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
