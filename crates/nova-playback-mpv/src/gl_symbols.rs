// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! GL **核心**入口点名表（`gl` 1.0–1.5，不含任何厂商扩展）。
//!
//! 为什么需要这张表：Windows 上 mpv 取符号只能走 `wglGetProcAddress`，而 libmpv 自己的
//! `mpv_opengl_init_params` 文档写着——
//!
//! > Usually, you can simply call the GL context APIs from this callback (e.g.
//! > glXGetProcAddressARB or wglGetProcAddress), but some APIs do not always return
//! > pointers for all standard functions (even if present); in this case you have to
//! > compensate by looking up these functions yourself when libmpv wants to resolve them
//! > through this callback.
//!
//! 对照 `wglGetProcAddress` 的规范行为：它**只**返回 GL 1.1 之后（以及扩展）的入口点，
//! GL 1.0/1.1 的函数必须从 `opengl32.dll` 的导出表拿——也就是必须走宿主的 loader
//! （glutin 的 WGL 实现正是 `wglGetProcAddress` → `opengl32.dll` 兜底）。
//! 而宿主 loader 只在 `RenderingSetup` 回调里有效，mpv 却在回调之外成批来要符号
//! （`mpv_render_context_create` 之后的每次 `mpv_render_context_render`）。
//!
//! 所以：脱离 loader 之前，先把这张表里的名字全部灌进 `ffi` 的符号缓存；之后 mpv 要
//! GL 1.x 的核心函数一律命中缓存，要 1.2+ / 扩展函数则落到 `wglGetProcAddress`。
//!
//! 只有 Windows 需要这张表（Linux 的 `eglGetProcAddress`、macOS 的 `dlsym` 都能拿到
//! 核心函数），所以模块本身只在 Windows 与单元测试里编译，Linux 产物一行都不多。
//!
//! 名单来源：Mesa 的 `/usr/include/GL/gl.h`（GLAPI … GLAPIENTRY 声明）去掉所有厂商后缀
//! （`ARB`/`EXT`/`OES`/`ATI`/`NV`/`SGI`/`APPLE`/`KHR`/`AMD`/`INTEL`/`3DFX`/`MESA`/`IBM`/
//! `SGIS`/`HP`/`SUN`/`WIN`/`PGI`/`GREMEDY`/`INGR`/`OML`/`ANGLE`）后去重，共 420 个。
//! 这是 libmpv 会按名索取的"标准函数"集合的超集：多灌几个没被用到的名字没有副作用，
//! 少一个才会让 mpv 拿到 `NULL`。

/// 逗号/空白分隔的核心入口点名（[`symbol_names`] 负责切分）。
///
/// 用一个大字符串而不是 `&[&CStr]` 是为了让这份"数据表"保持在能一眼 diff 的形态。
pub(crate) const GL_CORE_SYMBOLS: &str = "\
glClearIndex, glClearColor, glClear, glIndexMask, glColorMask, glAlphaFunc,
glBlendFunc, glLogicOp, glCullFace, glFrontFace, glPointSize, glLineWidth,
glLineStipple, glPolygonMode, glPolygonOffset, glPolygonStipple,
glGetPolygonStipple, glEdgeFlag, glEdgeFlagv, glScissor, glClipPlane,
glGetClipPlane, glDrawBuffer, glReadBuffer, glEnable, glDisable,
glIsEnabled, glEnableClientState, glDisableClientState, glGetBooleanv,
glGetDoublev, glGetFloatv, glGetIntegerv, glPushAttrib, glPopAttrib,
glPushClientAttrib, glPopClientAttrib, glRenderMode, glGetError,
glGetString, glFinish, glFlush, glHint, glClearDepth, glDepthFunc,
glDepthMask, glDepthRange, glClearAccum, glAccum, glMatrixMode, glOrtho,
glFrustum, glViewport, glPushMatrix, glPopMatrix, glLoadIdentity,
glLoadMatrixd, glLoadMatrixf, glMultMatrixd, glMultMatrixf, glRotated,
glRotatef, glScaled, glScalef, glTranslated, glTranslatef, glIsList,
glDeleteLists, glGenLists, glNewList, glEndList, glCallList, glCallLists,
glListBase, glBegin, glEnd, glVertex2d, glVertex2f, glVertex2i, glVertex2s,
glVertex3d, glVertex3f, glVertex3i, glVertex3s, glVertex4d, glVertex4f,
glVertex4i, glVertex4s, glVertex2dv, glVertex2fv, glVertex2iv, glVertex2sv,
glVertex3dv, glVertex3fv, glVertex3iv, glVertex3sv, glVertex4dv,
glVertex4fv, glVertex4iv, glVertex4sv, glNormal3b, glNormal3d, glNormal3f,
glNormal3i, glNormal3s, glNormal3bv, glNormal3dv, glNormal3fv, glNormal3iv,
glNormal3sv, glIndexd, glIndexf, glIndexi, glIndexs, glIndexub, glIndexdv,
glIndexfv, glIndexiv, glIndexsv, glIndexubv, glColor3b, glColor3d,
glColor3f, glColor3i, glColor3s, glColor3ub, glColor3ui, glColor3us,
glColor4b, glColor4d, glColor4f, glColor4i, glColor4s, glColor4ub,
glColor4ui, glColor4us, glColor3bv, glColor3dv, glColor3fv, glColor3iv,
glColor3sv, glColor3ubv, glColor3uiv, glColor3usv, glColor4bv, glColor4dv,
glColor4fv, glColor4iv, glColor4sv, glColor4ubv, glColor4uiv, glColor4usv,
glTexCoord1d, glTexCoord1f, glTexCoord1i, glTexCoord1s, glTexCoord2d,
glTexCoord2f, glTexCoord2i, glTexCoord2s, glTexCoord3d, glTexCoord3f,
glTexCoord3i, glTexCoord3s, glTexCoord4d, glTexCoord4f, glTexCoord4i,
glTexCoord4s, glTexCoord1dv, glTexCoord1fv, glTexCoord1iv, glTexCoord1sv,
glTexCoord2dv, glTexCoord2fv, glTexCoord2iv, glTexCoord2sv, glTexCoord3dv,
glTexCoord3fv, glTexCoord3iv, glTexCoord3sv, glTexCoord4dv, glTexCoord4fv,
glTexCoord4iv, glTexCoord4sv, glRasterPos2d, glRasterPos2f, glRasterPos2i,
glRasterPos2s, glRasterPos3d, glRasterPos3f, glRasterPos3i, glRasterPos3s,
glRasterPos4d, glRasterPos4f, glRasterPos4i, glRasterPos4s, glRasterPos2dv,
glRasterPos2fv, glRasterPos2iv, glRasterPos2sv, glRasterPos3dv,
glRasterPos3fv, glRasterPos3iv, glRasterPos3sv, glRasterPos4dv,
glRasterPos4fv, glRasterPos4iv, glRasterPos4sv, glRectd, glRectf, glRecti,
glRects, glRectdv, glRectfv, glRectiv, glRectsv, glVertexPointer,
glNormalPointer, glColorPointer, glIndexPointer, glTexCoordPointer,
glEdgeFlagPointer, glGetPointerv, glArrayElement, glDrawArrays,
glDrawElements, glInterleavedArrays, glShadeModel, glLightf, glLighti,
glLightfv, glLightiv, glGetLightfv, glGetLightiv, glLightModelf,
glLightModeli, glLightModelfv, glLightModeliv, glMaterialf, glMateriali,
glMaterialfv, glMaterialiv, glGetMaterialfv, glGetMaterialiv,
glColorMaterial, glPixelZoom, glPixelStoref, glPixelStorei,
glPixelTransferf, glPixelTransferi, glPixelMapfv, glPixelMapuiv,
glPixelMapusv, glGetPixelMapfv, glGetPixelMapuiv, glGetPixelMapusv,
glBitmap, glReadPixels, glDrawPixels, glCopyPixels, glStencilFunc,
glStencilMask, glStencilOp, glClearStencil, glTexGend, glTexGenf,
glTexGeni, glTexGendv, glTexGenfv, glTexGeniv, glGetTexGendv,
glGetTexGenfv, glGetTexGeniv, glTexEnvf, glTexEnvi, glTexEnvfv, glTexEnviv,
glGetTexEnvfv, glGetTexEnviv, glTexParameterf, glTexParameteri,
glTexParameterfv, glTexParameteriv, glGetTexParameterfv,
glGetTexParameteriv, glGetTexLevelParameterfv, glGetTexLevelParameteriv,
glTexImage1D, glTexImage2D, glGetTexImage, glGenTextures, glDeleteTextures,
glBindTexture, glPrioritizeTextures, glAreTexturesResident, glIsTexture,
glTexSubImage1D, glTexSubImage2D, glCopyTexImage1D, glCopyTexImage2D,
glCopyTexSubImage1D, glCopyTexSubImage2D, glMap1d, glMap1f, glMap2d,
glMap2f, glGetMapdv, glGetMapfv, glGetMapiv, glEvalCoord1d, glEvalCoord1f,
glEvalCoord1dv, glEvalCoord1fv, glEvalCoord2d, glEvalCoord2f,
glEvalCoord2dv, glEvalCoord2fv, glMapGrid1d, glMapGrid1f, glMapGrid2d,
glMapGrid2f, glEvalPoint1, glEvalPoint2, glEvalMesh1, glEvalMesh2, glFogf,
glFogi, glFogfv, glFogiv, glFeedbackBuffer, glPassThrough, glSelectBuffer,
glInitNames, glLoadName, glPushName, glPopName, glDrawRangeElements,
glTexImage3D, glTexSubImage3D, glCopyTexSubImage3D, glColorTable,
glColorSubTable, glColorTableParameteriv, glColorTableParameterfv,
glCopyColorSubTable, glCopyColorTable, glGetColorTable,
glGetColorTableParameterfv, glGetColorTableParameteriv, glBlendEquation,
glBlendColor, glHistogram, glResetHistogram, glGetHistogram,
glGetHistogramParameterfv, glGetHistogramParameteriv, glMinmax,
glResetMinmax, glGetMinmax, glGetMinmaxParameterfv, glGetMinmaxParameteriv,
glConvolutionFilter1D, glConvolutionFilter2D, glConvolutionParameterf,
glConvolutionParameterfv, glConvolutionParameteri,
glConvolutionParameteriv, glCopyConvolutionFilter1D,
glCopyConvolutionFilter2D, glGetConvolutionFilter,
glGetConvolutionParameterfv, glGetConvolutionParameteriv,
glSeparableFilter2D, glGetSeparableFilter, glActiveTexture,
glClientActiveTexture, glCompressedTexImage1D, glCompressedTexImage2D,
glCompressedTexImage3D, glCompressedTexSubImage1D,
glCompressedTexSubImage2D, glCompressedTexSubImage3D,
glGetCompressedTexImage, glMultiTexCoord1d, glMultiTexCoord1dv,
glMultiTexCoord1f, glMultiTexCoord1fv, glMultiTexCoord1i,
glMultiTexCoord1iv, glMultiTexCoord1s, glMultiTexCoord1sv,
glMultiTexCoord2d, glMultiTexCoord2dv, glMultiTexCoord2f,
glMultiTexCoord2fv, glMultiTexCoord2i, glMultiTexCoord2iv,
glMultiTexCoord2s, glMultiTexCoord2sv, glMultiTexCoord3d,
glMultiTexCoord3dv, glMultiTexCoord3f, glMultiTexCoord3fv,
glMultiTexCoord3i, glMultiTexCoord3iv, glMultiTexCoord3s,
glMultiTexCoord3sv, glMultiTexCoord4d, glMultiTexCoord4dv,
glMultiTexCoord4f, glMultiTexCoord4fv, glMultiTexCoord4i,
glMultiTexCoord4iv, glMultiTexCoord4s, glMultiTexCoord4sv,
glLoadTransposeMatrixd, glLoadTransposeMatrixf, glMultTransposeMatrixd,
glMultTransposeMatrixf, glSampleCoverage,
";

/// 逐个给出表里的符号名（去掉逗号/空白与空项）。
pub(crate) fn symbol_names() -> impl Iterator<Item = &'static str> {
    GL_CORE_SYMBOLS
        .split([',', ' ', '\n', '\r'])
        .filter(|name| !name.is_empty())
}

/// 逐个名字调用 `loader`，把解析到的指针交给 `cache`；返回 `(成功数, 总数)`。
///
/// 抽成这个形状是为了能在没有 GL 上下文的单元测试里跑：宿主 loader 用假闭包替身，
/// `cache` 用一个 `Vec` 替身。
/// 回调返回 `true` 才算"真正收下了"（宿主侧可能要过滤哨兵值，见 `ffi::remember_proc`）。
pub(crate) fn warm_all(
    loader: &dyn Fn(&std::ffi::CStr) -> *const std::ffi::c_void,
    mut cache: impl FnMut(&std::ffi::CStr, *const std::ffi::c_void) -> bool,
) -> (usize, usize) {
    use std::ffi::CString;

    let mut resolved = 0usize;
    let mut total = 0usize;
    for name in symbol_names() {
        // 表是编译期常量、只含 ASCII 名字，理论上不可能失败；万一有 NUL 就跳过而不是 panic
        // （非测试代码零 panic）。
        let Ok(name) = CString::new(name) else {
            continue;
        };
        total += 1;
        let ptr = loader(name.as_c_str());
        if ptr.is_null() {
            continue;
        }
        if !cache(name.as_c_str(), ptr) {
            continue;
        }
        resolved += 1;
    }
    (resolved, total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::ffi::c_void;

    /// 表里不能有重复、空项、非 `gl` 开头或厂商扩展后缀的名字。
    #[test]
    fn core_symbol_table_is_clean() {
        let mut seen = HashSet::new();
        let names: Vec<&str> = symbol_names().collect();
        assert!(
            names.len() >= 400,
            "核心入口点只有 {} 个，明显缺项（Mesa gl.h 的 1.0–1.5 核心是 420 个）",
            names.len()
        );
        for name in &names {
            assert!(seen.insert(*name), "重复的核心入口点 {name}");
            assert!(name.starts_with("gl"), "{name} 不是 GL 入口点");
            assert!(
                name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "{name} 含非法字符"
            );
            for vendor in [
                "ARB", "EXT", "OES", "ATI", "NV", "SGI", "APPLE", "KHR", "AMD", "ANGLE",
            ] {
                assert!(
                    !name.ends_with(vendor),
                    "{name} 是厂商扩展，不该进核心表（核心表只负责 wglGetProcAddress 拿不到的那批）"
                );
            }
        }
    }

    /// `GlFunctions` 自己要用的 1.x 入口点必须在表里：它们同样是"wglGetProcAddress 拿不到"的。
    #[test]
    fn own_entry_points_are_in_the_table() {
        let names: HashSet<&str> = symbol_names().collect();
        for name in [
            // `gl` 模块的 `GlFunctions` 字段里，属于 GL 1.0–1.5 的那些。
            "glGenTextures",
            "glDeleteTextures",
            "glBindTexture",
            "glTexImage2D",
            "glTexParameteri",
            "glGetIntegerv",
            "glGetFloatv",
            "glIsEnabled",
            "glEnable",
            "glDisable",
            "glViewport",
            "glScissor",
            "glClearColor",
            "glActiveTexture",
            "glGetString",
        ] {
            assert!(names.contains(name), "{name} 不在核心表里");
        }
        // FBO / 分离混合是 GL 2.0+/3.0 的核心，`wglGetProcAddress` 能直接给，不进表。
        for name in [
            "glGenFramebuffers",
            "glBindFramebuffer",
            "glCheckFramebufferStatus",
            "glBlendEquationSeparate",
            "glBlendFuncSeparate",
        ] {
            assert!(!names.contains(name), "{name} 属于 2.0+，不该进 1.x 核心表");
        }
    }

    /// 预热只缓存 loader 真能给出的名字；拿不到（NULL）的不进缓存，也不 panic。
    #[test]
    fn warm_all_skips_null_and_reports_counts() {
        let resolved: std::cell::RefCell<Vec<String>> = std::cell::RefCell::new(Vec::new());
        // 假 loader：偶数个字符的名字给一个假地址，其余返回 NULL。
        let loader = |name: &std::ffi::CStr| -> *const c_void {
            if name.to_bytes().len() % 2 == 0 {
                0x1000usize as *const c_void
            } else {
                std::ptr::null()
            }
        };
        let (ok, total) = warm_all(&loader, |name, _| {
            resolved
                .borrow_mut()
                .push(name.to_string_lossy().into_owned());
            true
        });
        assert_eq!(total, symbol_names().count(), "总数必须等于表长");
        assert!(ok > 0 && ok < total, "假 loader 应当只解析出其中一部分");
        assert_eq!(resolved.borrow().len(), ok);
        // 缓存下来的名字都必须是表里的名字。
        let names: HashSet<&str> = symbol_names().collect();
        for name in resolved.borrow().iter() {
            assert!(names.contains(name.as_str()));
        }
    }
}
