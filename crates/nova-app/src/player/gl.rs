// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 窗口 back buffer 的 `glReadPixels` 回读（调试通道 `screenshot` 的取帧手段）。
//!
//! Slint 不暴露 `glReadPixels`，而 `nova-playback-mpv` 的 `GlFunctions` 只装渲染必需的
//! 那几个入口点（回读不属于渲染路径，放那边会把它拖进产品依赖）。所以这里自己从
//! `GraphicsAPI::NativeOpenGL::get_proc_address` 解析 4 个符号，并在**一个** `unsafe`
//! 块里把 `*const c_void` 转成逐字对应 GL 规范签名的函数指针。
//!
//! 回读时机与 `spikes/slint-mpv-gl` 一致：`RenderingState::AfterRendering`（Slint 已经把整帧
//! 画进 back buffer、还没 present），此时读到的是**窗口上真实显示的内容**。
//!
//! 这条路径依赖合成器给帧回调。没有显示器 / 锁屏时 Wayland 合成器根本不下发
//! `wl_surface.frame`，`request_redraw()` 变成空操作（实测整个进程只有首帧一次
//! `AfterRendering`），回读永远等不到。所以截图先给 [`SHOT_FRAME_TIMEOUT`] 的宽限期，
//! 超时就改走 `slint::Window::take_snapshot()`（离屏渲染同一条渲染管线，见
//! [`Frame::from_pixel_buffer`]），不需要任何帧回调或截屏协议。
//!
//! 亮度统计只看**视频画面**（[`video_sample_boxes`]），不看整窗：整窗统计会把控制层
//! 标题 / 按钮行算进去，`视频没合成上去、只剩界面文字` 时同样报“有画面”。

use std::ffi::{CStr, c_int, c_void};
use std::time::{Duration, Instant};

use i_slint_core::graphics::{Rgba8Pixel, SharedPixelBuffer};

/// 等 `AfterRendering` 回读的宽限期：两个 60Hz 帧周期。
///
/// 有显示器时合成器每帧都回调，几十毫秒内就拿得到；超出这个时长还没帧，
/// 说明合成器不再给帧回调（无显示器 / 锁屏 / 窗口被遮挡），改成自己离屏渲染。
pub(crate) const SHOT_FRAME_TIMEOUT: Duration = Duration::from_millis(200);

/// 发起截图后过了 `elapsed` 仍未等到 `AfterRendering`（纯函数，便于单测）。
pub(crate) fn shot_deadline_passed(elapsed: Duration) -> bool {
    elapsed >= SHOT_FRAME_TIMEOUT
}

/// 一次截图请求的等待状态。
///
/// 先等帧回调（`glReadPixels` 读的是窗口真实 back buffer），等不到再改道生效一次
/// `take_snapshot()`（离屏渲染，不需要合成器配合）。
pub(crate) struct ShotWait {
    started: Instant,
    snapshot_tried: bool,
}

impl ShotWait {
    /// 从此刻开始计时。
    pub(crate) fn start() -> Self {
        Self {
            started: Instant::now(),
            snapshot_tried: false,
        }
    }

    /// 是否该改走 `take_snapshot()`：宽限期已过且还没改过道（同一个请求只返回一次 `true`）。
    pub(crate) fn snapshot_due(&mut self, now: Instant) -> bool {
        if self.snapshot_tried {
            return false;
        }
        if !shot_deadline_passed(now.saturating_duration_since(self.started)) {
            return false;
        }
        self.snapshot_tried = true;
        true
    }

    /// 宽限期已经过完的等待状态（单测用：不回读、直接走超时分支）。
    #[cfg(test)]
    pub(crate) fn expired() -> Self {
        Self {
            started: Instant::now()
                .checked_sub(SHOT_FRAME_TIMEOUT + Duration::from_millis(1))
                .unwrap_or_else(Instant::now),
            snapshot_tried: false,
        }
    }
}

/// `glPixelStorei(GL_PACK_ALIGNMENT, 1)`。
const GL_PACK_ALIGNMENT: u32 = 0x0D05;
/// `GL_RGBA`。
const GL_RGBA: u32 = 0x1908;
/// `GL_UNSIGNED_BYTE`。
const GL_UNSIGNED_BYTE: u32 = 0x1401;
/// `GL_FRAMEBUFFER_BINDING`。
const GL_FRAMEBUFFER_BINDING: u32 = 0x8CA6;
/// `GL_BACK`（窗口 back buffer）。
const GL_BACK: u32 = 0x0405;
/// `GL_COLOR_ATTACHMENT0`（离屏 FBO）。
const GL_COLOR_ATTACHMENT0: u32 = 0x8CE0;

type ReadBufferFn = extern "C" fn(u32);
type ReadPixelsFn = extern "C" fn(c_int, c_int, c_int, c_int, u32, u32, *mut c_void);
type PixelStoreFn = extern "C" fn(u32, c_int);
type GetIntegerFn = extern "C" fn(u32, *mut c_int);

/// 回读需要的一组 GL 入口点。
#[derive(Clone, Copy)]
pub(crate) struct Readback {
    read_buffer: ReadBufferFn,
    read_pixels: ReadPixelsFn,
    pixel_store: PixelStoreFn,
    get_integer: GetIntegerFn,
}

/// 窗口坐标里的一个像素矩形（左上原点、物理像素）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Region {
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl Region {
    fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// `[x, y, width, height]`（调试通道回包里就这么写）。
    pub(crate) fn to_json(self) -> [u32; 4] {
        [self.x, self.y, self.width, self.height]
    }
}

/// 视频画面在窗口里的矩形。
///
/// `player_shell.slint` 的视频 `Image` 铺满整窗、`image-fit: contain` 且居中，所以画面
/// 矩形由**窗口物理像素**与**视频像素尺寸**（mpv 的 `video-params`，调试通道回包里的
/// `width` / `height`）的宽高比定：等比缩放到窗口内、长边贴边、居中，剩下的部分是
/// letterbox 黑边。
///
/// `video` 未知（会话还没报出尺寸）时退回整窗：后面的中间裁剪仍然躲得开控制层。
pub(crate) fn video_picture_rect(window: (u32, u32), video: Option<(u32, u32)>) -> Region {
    let window = Region::new(0, 0, window.0, window.1);
    let Some((video_width, video_height)) = video.filter(|(w, h)| *w > 0 && *h > 0) else {
        return window;
    };
    if window.width == 0 || window.height == 0 {
        return window;
    }
    let scale = f64::min(
        f64::from(window.width) / f64::from(video_width),
        f64::from(window.height) / f64::from(video_height),
    );
    let width = ((f64::from(video_width) * scale).round() as u32).clamp(1, window.width);
    let height = ((f64::from(video_height) * scale).round() as u32).clamp(1, window.height);
    Region::new(
        window.width.saturating_sub(width) / 2,
        window.height.saturating_sub(height) / 2,
        width,
        height,
    )
}

/// 亮度统计的两块区域：视频画面**垂直中间一半**里的**左右两翼**（各 25% 宽）。
///
/// 为什么不用整块中间 50%：画面正中正是暂停时的大播放图标与「视频画面」占位文字的位置，
/// 视频没合成上去时它们照样能把方差顶起来。左右两翼里只会有画面本身：
///
/// * 垂直方向只取中间一半 → 顶部返回箭头 / 顶部渐变与底部的标题带、进度条、按钮行
///   都被裁在外面（它们贴窗口上下边）；
/// * 水平方向挖掉中间一半 → 居中的大播放图标、占位文字、字幕都不进统计。
///
/// “视频区全黑 + 控制层有白字”因此判黑；真有画面时两翼一定带结构 / 亮度。
pub(crate) fn video_sample_boxes(window: (u32, u32), video: Option<(u32, u32)>) -> [Region; 2] {
    let picture = video_picture_rect(window, video);
    let height = (picture.height / 2).max(1);
    let y = picture.y + picture.height.saturating_sub(height) / 2;
    let width = (picture.width / 4).max(1);
    let left = Region::new(picture.x, y, width, height);
    let right = Region::new(
        picture.x + picture.width.saturating_sub(width),
        y,
        width,
        height,
    );
    [left, right]
}

/// 等不到帧回调、离屏渲染也没成功时的错误文案（`metrics` / `capture` / `screenshot` 共用）。
///
/// 两种情况都要说清楚：为什么没有帧（合成器停帧）以及离屏渲染为什么也没救回来。
pub(crate) fn frame_timeout_error(offscreen: Option<&str>) -> String {
    let mut message = "等不到帧回调（窗口被遮挡或锁屏），无法回读".to_owned();
    if let Some(detail) = offscreen {
        message.push_str("；离屏渲染也失败：");
        message.push_str(detail);
    }
    message
}

/// 一帧窗口像素。
pub(crate) struct Frame {
    /// 窗口像素宽。
    pub(crate) width: u32,
    /// 窗口像素高。
    pub(crate) height: u32,
    /// 行序已翻成自顶向下（PNG 顺序）的 RGBA8。
    pub(crate) rgba: Vec<u8>,
    /// 整窗像素统计（日志 / 排障用：回答“这一帧到底有没有画东西”）。
    ///
    /// **不要拿它做“有没有出画”的判定**：整窗含控制层文字，视频没合成上去时照样有方差。
    /// 判定用 [`Frame::video_stats`]。
    pub(crate) stats: PixelStats,
}

/// 亮度 / 方差：自截日志里用它说明"画面不是全黑"（全黑时两者都贴着 0）。
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PixelStats {
    /// Rec.709 加权平均亮度（0..255）。
    pub(crate) mean_luma: f64,
    /// 亮度方差。
    pub(crate) variance: f64,
}

impl PixelStats {
    /// 从 RGBA8 数据统计。
    pub(crate) fn from_rgba(rgba: &[u8]) -> Self {
        let pixels = rgba.len() / 4;
        if pixels == 0 {
            return Self::default();
        }
        let mut sum = 0.0f64;
        let mut sum_sq = 0.0f64;
        for px in rgba.chunks_exact(4) {
            let luma =
                0.2126 * f64::from(px[0]) + 0.7152 * f64::from(px[1]) + 0.0722 * f64::from(px[2]);
            sum += luma;
            sum_sq += luma * luma;
        }
        let count = pixels as f64;
        let mean = sum / count;
        Self {
            mean_luma: mean,
            variance: (sum_sq / count) - mean * mean,
        }
    }

    /// 只统计给定的几块矩形（`rgba` 是整窗自顶向下的 RGBA8，`width` 是整窗行宽）。
    ///
    /// 矩形越界时按像素缓冲裁剪（宁可少统计，不 panic），全部落在外面时返回默认值。
    pub(crate) fn from_boxes(rgba: &[u8], width: u32, boxes: &[Region]) -> Self {
        if width == 0 {
            return Self::default();
        }
        let stride = width as usize * 4;
        let rows = rgba.len() / stride.max(1);
        let mut sum = 0.0f64;
        let mut sum_sq = 0.0f64;
        let mut count = 0u64;
        for region in boxes {
            let x0 = region.x.min(width) as usize * 4;
            let x1 = region.x.saturating_add(region.width).min(width) as usize * 4;
            if x1 <= x0 {
                continue;
            }
            let y0 = region.y as usize;
            let y1 = region.y.saturating_add(region.height).min(rows as u32) as usize;
            for y in y0.min(rows)..y1 {
                let row = &rgba[y * stride + x0..y * stride + x1];
                for px in row.chunks_exact(4) {
                    let luma = 0.2126 * f64::from(px[0])
                        + 0.7152 * f64::from(px[1])
                        + 0.0722 * f64::from(px[2]);
                    sum += luma;
                    sum_sq += luma * luma;
                    count += 1;
                }
            }
        }
        if count == 0 {
            return Self::default();
        }
        let count = count as f64;
        let mean = sum / count;
        Self {
            mean_luma: mean,
            variance: (sum_sq / count) - mean * mean,
        }
    }

    /// 是否像一段真实画面（全黑 / 空白缓冲不算）。
    ///
    /// 调试通道 `capture` 的"通过 / 不通过"、`metrics.frame.looks_like_video` 都用它。
    ///
    /// 旧判据是"均值 > 8 **且** 方差 > 100"（沿自已删除的 `--play --capture`），
    /// 真机验收发现它把合法的**暗画面**当成"全黑"：12796 的片头黑底 AMPLEX logo 卡
    /// 实测均值 5.3、方差 877（画面里确实有内容，只是整体很暗），夹具里同一帧的
    /// `screenshot` 也是这个数——两者走的是同一条回读（同一个 `AfterRendering`、
    /// 同一个窗口 back buffer），所以"回读坏了"是假象，错的是阈值。
    ///
    /// 真正"什么都没画"的缓冲是**全 0**（均值 0、方差 0）；纯色亮底（均值 > 8、
    /// 方差 0）也不是黑屏。所以两个信号只要有一个成立就算有画面：有结构（方差）
    /// 或者不是暗场（均值）。
    ///
    /// **只对视频区的统计有效**：传入整窗统计（`Frame::stats`）时，控制层的标题 /
    /// 按钮文字会把方差顶到 > 100，“视频没合成上去、只剩界面文字”就识别不了。
    /// 所以判定一律用 [`Frame::video_stats`] 的返回值。
    pub(crate) fn looks_like_video(&self) -> bool {
        self.variance > 100.0 || self.mean_luma > 8.0
    }
}

impl Frame {
    /// 视频区（[`video_sample_boxes`]）的亮度统计——“有没有出画”的判定只看它。
    ///
    /// `video` 是视频像素尺寸（`metrics` 回包里的 `width` / `height`）；未知时按整窗算
    /// （仍然裁掉上下两带与中央一列）。
    pub(crate) fn video_stats(&self, video: Option<(u32, u32)>) -> PixelStats {
        let boxes = video_sample_boxes((self.width, self.height), video);
        PixelStats::from_boxes(&self.rgba, self.width, &boxes)
    }

    /// 本次统计用到的两块区域（调试通道回包里的 `frame.regions`，让人能直接对着坐标核）。
    pub(crate) fn video_regions(&self, video: Option<(u32, u32)>) -> [Region; 2] {
        video_sample_boxes((self.width, self.height), video)
    }

    /// 从 `Window::take_snapshot()` 的像素缓冲构造一帧。
    ///
    /// 缓冲的行序已经是自顶向下（PNG 顺序），不需要像 `glReadPixels` 那样翻行；
    /// 像素是 GL 上下文里同一份场景的离屏渲染结果（视频纹理也照常合成）。
    pub(crate) fn from_pixel_buffer(
        buffer: &SharedPixelBuffer<Rgba8Pixel>,
    ) -> Result<Self, String> {
        let width = buffer.width();
        let height = buffer.height();
        if width == 0 || height == 0 {
            return Err(format!("离屏渲染尺寸非法：{width}x{height}"));
        }
        let pixels = buffer.as_slice();
        let expected = (width as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| format!("离屏渲染尺寸 {width}x{height} 溢出 usize"))?;
        if pixels.len() != expected {
            return Err(format!(
                "离屏渲染像素数 {} 与 {width}x{height}={expected} 不符",
                pixels.len()
            ));
        }
        let mut rgba = Vec::with_capacity(
            expected
                .checked_mul(4)
                .ok_or_else(|| format!("离屏渲染字节数 {expected}x4 溢出 usize"))?,
        );
        for pixel in pixels {
            rgba.extend_from_slice(&[pixel.r, pixel.g, pixel.b, pixel.a]);
        }
        let stats = PixelStats::from_rgba(&rgba);
        Ok(Self {
            width,
            height,
            rgba,
            stats,
        })
    }
}

impl std::fmt::Debug for Readback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Readback { … }")
    }
}

#[allow(unsafe_code)]
fn resolve(loader: &dyn Fn(&CStr) -> *const c_void, name: &CStr) -> Option<*const c_void> {
    let pointer = loader(name);
    (!pointer.is_null()).then_some(pointer)
}

impl Readback {
    /// 解析入口点。**必须在 GL 上下文 current 时调用**（Slint 的 notifier 回调里）。
    ///
    /// 任何一个符号拿不到就返回 `None`（窗口后端不是 OpenGL 时就是这种情况），
    /// 调用方据此跳过捕获并给出可读原因。
    #[allow(unsafe_code)]
    pub(crate) fn load(loader: &dyn Fn(&CStr) -> *const c_void) -> Option<Self> {
        let read_buffer = resolve(loader, c"glReadBuffer")?;
        let read_pixels = resolve(loader, c"glReadPixels")?;
        let pixel_store = resolve(loader, c"glPixelStorei")?;
        let get_integer = resolve(loader, c"glGetIntegerv")?;
        // SAFETY: 四个符号都来自当前 GL 上下文的 loader；下面的函数指针类型逐字对应
        // `glReadBuffer(GLenum)`、`glReadPixels(GLint,GLint,GLsizei,GLsizei,GLenum,GLenum,void*)`、
        // `glPixelStorei(GLenum,GLint)`、`glGetIntegerv(GLenum,GLint*)` 的 C ABI 签名
        // （见 gl.xml）。转换后只在持有同一上下文的线程上调用。
        Some(unsafe {
            Self {
                read_buffer: std::mem::transmute::<*const c_void, ReadBufferFn>(read_buffer),
                read_pixels: std::mem::transmute::<*const c_void, ReadPixelsFn>(read_pixels),
                pixel_store: std::mem::transmute::<*const c_void, PixelStoreFn>(pixel_store),
                get_integer: std::mem::transmute::<*const c_void, GetIntegerFn>(get_integer),
            }
        })
    }

    /// 回读**当前绑定的**帧缓冲。
    ///
    /// 窗口渲染时绑定的是默认帧缓冲（读 `GL_BACK`）；Slint 用离屏 FBO 时读
    /// `GL_COLOR_ATTACHMENT0`。两种情况都在 `AfterRendering` 里发生。
    pub(crate) fn read(&self, width: u32, height: u32) -> Result<Frame, String> {
        let bytes = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| format!("回读 {width}x{height} 的字节数溢出 usize"))?;
        if width == 0 || height == 0 {
            return Err(format!("回读尺寸非法：{width}x{height}"));
        }
        if width > i32::MAX as u32 || height > i32::MAX as u32 {
            return Err(format!("回读尺寸超出 i32：{width}x{height}"));
        }
        let mut buffer = vec![0u8; bytes];
        let mut bound = 0i32;
        (self.get_integer)(GL_FRAMEBUFFER_BINDING, &mut bound);
        (self.pixel_store)(GL_PACK_ALIGNMENT, 1);
        if bound == 0 {
            (self.read_buffer)(GL_BACK);
        } else {
            (self.read_buffer)(GL_COLOR_ATTACHMENT0);
        }
        (self.read_pixels)(
            0,
            0,
            width as i32,
            height as i32,
            GL_RGBA,
            GL_UNSIGNED_BYTE,
            buffer.as_mut_ptr().cast(),
        );

        let stride = width as usize * 4;
        let mut flipped = vec![0u8; bytes];
        for row in 0..height as usize {
            let source = (height as usize - 1 - row) * stride;
            let target = row * stride;
            flipped[target..target + stride].copy_from_slice(&buffer[source..source + stride]);
        }
        let stats = PixelStats::from_rgba(&flipped);
        Ok(Frame {
            width,
            height,
            rgba: flipped,
            stats,
        })
    }
}

/// 把 RGBA8（自顶向下）写成 PNG。
pub(crate) fn write_png(path: &std::path::Path, frame: &Frame) -> Result<(), String> {
    let expected = (frame.width as usize)
        .checked_mul(frame.height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| format!("PNG 尺寸 {}x{} 溢出", frame.width, frame.height))?;
    if frame.rgba.len() != expected {
        return Err(format!(
            "PNG 数据长度 {} 与 {}x{}x4={expected} 不符",
            frame.rgba.len(),
            frame.width,
            frame.height
        ));
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建目录 {} 失败：{error}", parent.display()))?;
    }
    let file = std::fs::File::create(path)
        .map_err(|error| format!("创建 {} 失败：{error}", path.display()))?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), frame.width, frame.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|error| format!("PNG 头写入失败：{error}"))?;
    writer
        .write_image_data(&frame.rgba)
        .map_err(|error| format!("PNG 数据写入失败：{error}"))?;
    writer
        .finish()
        .map_err(|error| format!("PNG 收尾失败：{error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn black_frame_has_no_luma() {
        let stats = PixelStats::from_rgba(&[0u8; 16]);
        assert_eq!(stats.mean_luma, 0.0);
        assert_eq!(stats.variance, 0.0);
        assert!(!stats.looks_like_video());
    }

    /// 真机 12796 片头黑底 AMPLEX logo 卡的实测值（均值 5.3、方差 877）：它是**合法的
    /// 暗画面**，不能判成"全黑"。修复前 `mean > 8 && variance > 100` 判 false。
    #[test]
    fn dark_frame_with_structure_still_looks_like_video() {
        let stats = PixelStats {
            mean_luma: 5.309674542499431,
            variance: 876.569197149554,
        };
        assert!(
            stats.looks_like_video(),
            "暗但有的结构的画面不是全黑：{stats:?}"
        );
    }

    /// 纯色亮底（淡入 / 闪白 / 字幕卡）方差是 0，但不是黑屏；旧判据也把它判成失败。
    #[test]
    fn flat_bright_frame_is_not_black() {
        let stats = PixelStats {
            mean_luma: 120.0,
            variance: 0.0,
        };
        assert!(stats.looks_like_video(), "纯色亮底的方差是 0，但不是全黑");
    }

    /// 真"什么都没画"的缓冲：全 0。这一项必须继续判失败。
    #[test]
    fn uniform_zero_buffer_is_still_black() {
        let stats = PixelStats {
            mean_luma: 0.0,
            variance: 0.0,
        };
        assert!(!stats.looks_like_video());
    }

    #[test]
    fn shot_deadline_boundaries() {
        assert!(!shot_deadline_passed(Duration::ZERO));
        assert!(!shot_deadline_passed(
            SHOT_FRAME_TIMEOUT - Duration::from_millis(1)
        ));
        assert!(shot_deadline_passed(SHOT_FRAME_TIMEOUT));
        assert!(shot_deadline_passed(
            SHOT_FRAME_TIMEOUT + Duration::from_secs(1)
        ));
    }

    #[test]
    fn shot_wait_falls_back_once() {
        let mut wait = ShotWait::start();
        let start = wait.started;
        // 宽限期内不改道（有显示器时这条路能直接回读）。
        assert!(!wait.snapshot_due(start + Duration::from_millis(50)));
        // 宽限期到了就改道，且只改一次。
        assert!(wait.snapshot_due(start + SHOT_FRAME_TIMEOUT));
        assert!(!wait.snapshot_due(start + SHOT_FRAME_TIMEOUT));
        assert!(!wait.snapshot_due(start + Duration::from_secs(5)));
    }

    #[test]
    fn snapshot_buffer_converts_to_frame() {
        let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(2, 2);
        let colors = [
            Rgba8Pixel {
                r: 0,
                g: 0,
                b: 0,
                a: 255,
            },
            Rgba8Pixel {
                r: 10,
                g: 20,
                b: 30,
                a: 255,
            },
            Rgba8Pixel {
                r: 200,
                g: 100,
                b: 50,
                a: 255,
            },
            Rgba8Pixel {
                r: 255,
                g: 255,
                b: 255,
                a: 255,
            },
        ];
        buffer.make_mut_slice().copy_from_slice(&colors);

        let frame = Frame::from_pixel_buffer(&buffer).expect("2x2 缓冲应当转换成功");
        assert_eq!((frame.width, frame.height), (2, 2));
        // 行序保持自顶向下（不像 glReadPixels 那样需要翻行）。
        assert_eq!(
            frame.rgba,
            vec![
                0, 0, 0, 255, 10, 20, 30, 255, 200, 100, 50, 255, 255, 255, 255, 255
            ]
        );
        assert!(frame.stats.mean_luma > 8.0);
        assert!(frame.stats.variance > 100.0);
        assert!(frame.stats.looks_like_video());
    }

    #[test]
    fn empty_snapshot_buffer_is_rejected() {
        let buffer = SharedPixelBuffer::<Rgba8Pixel>::new(0, 0);
        assert!(Frame::from_pixel_buffer(&buffer).is_err());
    }

    #[test]
    fn gradient_frame_has_luma_spread() {
        let mut rgba = Vec::new();
        for value in 0..64u8 {
            rgba.extend_from_slice(&[value, value, value, 255]);
        }
        let stats = PixelStats::from_rgba(&rgba);
        // 灰度像素的 Rec.709 亮度等于它的字节值：0..=63 的均值 31.5、方差 (64²−1)/12。
        assert!((stats.mean_luma - 31.5).abs() < 1e-9);
        assert!((stats.variance - 341.25).abs() < 1e-6);
        assert!(stats.looks_like_video());
    }

    /// 构造一帧 800×600 的真机窗口：视频 1920×1080 按 `contain` 落在 y=75..525。
    fn frame_with(window: (u32, u32), paint: impl Fn(u32, u32) -> [u8; 4]) -> Frame {
        let (width, height) = window;
        let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
        for y in 0..height {
            for x in 0..width {
                rgba.extend_from_slice(&paint(x, y));
            }
        }
        let stats = PixelStats::from_rgba(&rgba);
        Frame {
            width,
            height,
            rgba,
            stats,
        }
    }

    /// 视频画面矩形：`contain` 等比缩放 + 居中，letterbox 留黑边。
    #[test]
    fn video_picture_rect_is_letterboxed_and_centered() {
        // 真机尺寸：800×600 窗口放 1920×1080 → 画面 800×450，上下各 75。
        assert_eq!(
            video_picture_rect((800, 600), Some((1920, 1080))),
            Region {
                x: 0,
                y: 75,
                width: 800,
                height: 450,
            }
        );
        // 竖屏素材：左右留黑边。
        assert_eq!(
            video_picture_rect((800, 600), Some((1080, 1920))),
            Region {
                x: 231,
                y: 0,
                width: 338,
                height: 600,
            }
        );
        // 尺寸未知时按整窗算（后面的中间裁剪照样生效）。
        assert_eq!(
            video_picture_rect((800, 600), None),
            Region {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            }
        );
    }

    /// 统计区域：垂直中间一半、左右两翼；控制层与中央图标都在区域外。
    #[test]
    fn video_sample_boxes_avoid_the_overlay_chrome() {
        let boxes = video_sample_boxes((800, 600), Some((1920, 1080)));
        assert_eq!(
            boxes,
            [
                Region {
                    x: 0,
                    y: 187,
                    width: 200,
                    height: 225,
                },
                Region {
                    x: 600,
                    y: 187,
                    width: 200,
                    height: 225,
                },
            ]
        );
    }

    /// 回归（必红于修复前）：整窗统计把控制层的白字当成画面，视频区全黑也报“有画面”。
    ///
    /// 修复前 `looks_like_video` 用的是整窗 `Frame::stats`（均值 > 8 / 方差 > 100）：
    /// 顶部返回箭头、底部标题带 + 按钮行、中央暂停图标足够把判据顶成 `true`。
    #[test]
    fn black_video_with_white_controls_is_still_black() {
        let frame = frame_with((800, 600), |x, y| {
            let chrome = (10..40).contains(&y)
                || (500..560).contains(&y)
                || ((270..330).contains(&y) && (370..430).contains(&x));
            if chrome {
                [255, 255, 255, 255]
            } else {
                [0, 0, 0, 255]
            }
        });
        // 前提：整窗统计确实会被控制层顶起来（这正是修复前的错判）。
        assert!(
            frame.stats.looks_like_video(),
            "前提：整窗统计把控制层白字算成画面：{:?}",
            frame.stats
        );
        let video = frame.video_stats(Some((1920, 1080)));
        assert!(
            !video.looks_like_video(),
            "视频区全黑就该判黑，不管控制层写着什么：{video:?}"
        );
    }

    /// 同一帧，只要视频区（左右两翼）有内容就算有画面。
    #[test]
    fn video_area_with_content_looks_like_video() {
        let frame = frame_with((800, 600), |x, y| {
            if (75..525).contains(&y) && !(300..500).contains(&x) {
                // 暗但有结构的画面（真机片头 logo 卡那种）。
                let value = if (x / 20 + y / 20) % 2 == 0 { 60 } else { 0 };
                [value, value, value, 255]
            } else {
                [0, 0, 0, 255]
            }
        });
        let video = frame.video_stats(Some((1920, 1080)));
        assert!(
            video.looks_like_video(),
            "视频区有结构就是有画面（即使均值很低）：{video:?}"
        );
    }

    /// 视频尺寸未知时也要躲开控制层：窗口中间的 50% × 50%。
    #[test]
    fn unknown_video_size_still_ignores_the_controls() {
        let frame = frame_with((800, 600), |x, y| {
            let chrome = (0..60).contains(&y)
                || y >= 520
                || ((280..320).contains(&y) && (380..420).contains(&x));
            if chrome {
                [255, 255, 255, 255]
            } else {
                [0, 0, 0, 255]
            }
        });
        assert!(!frame.video_stats(None).looks_like_video());
    }

    /// 等帧超时的错误文案：说清楚“等不到帧回调”，并带上离屏渲染的失败原因。
    #[test]
    fn frame_timeout_error_explains_what_is_missing() {
        let bare = frame_timeout_error(None);
        assert!(bare.contains("等不到帧回调"), "{bare}");
        assert!(bare.contains("无法回读"), "{bare}");
        let detailed = frame_timeout_error(Some("窗口已隐藏（没有可回读的画面）"));
        assert!(detailed.contains("离屏渲染也失败"), "{detailed}");
        assert!(detailed.contains("窗口已隐藏"), "{detailed}");
    }
}
