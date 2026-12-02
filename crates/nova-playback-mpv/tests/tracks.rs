// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 轨道验收（真机）：无声双音轨切换 + 自造 PGS 图形字幕的像素级回归。
//!
//! 这里的两个用例都走**真实的 `MpvEngine` / 真实 libmpv / 真实 GPU 渲染**，但都
//! `#[ignore]`：需要本机有 libmpv、能建 EGL surfaceless 上下文的 GPU，以及 ffmpeg。
//! 没有显示会话也能跑（`tests/support/headless_gl.rs`），**不打开任何窗口**。
//!
//! # 不许出声
//!
//! 两个用例的引擎都固定 `--ao=null`（[`EngineOptions::audio_output`]）：音轨会真的被
//! mpv 解码（`audio-codec` 才有读数），但**没有任何声音输出**。这条用例能证明"枚举 / 切
//! 换 / 读回 / 位置推进"，**不能**证明真实出声、直通或音画同步。
//!
//! # 素材
//!
//! 全部用 ffmpeg 在临时目录里现生成，**不碰用户媒体**：
//!
//! - 双音轨：`testsrc` + 两条 `sine`，`aac`/`ac3` 两种编码，元数据语言 `eng`/`jpn`
//!   （枚举层经 `nova_core::normalize_language` 归一化成 `en`/`ja`）。
//!   两种编码不同是为了能**读回已选轨**：引擎没有暴露 `aid` 的公开读法，而
//!   [`EngineMetrics::audio_codec`] 是 mpv `audio-codec` 的真实读数，切轨后会变。
//! - PGS：`tests/support/pgs.rs` 手写的最小 `.sup`（320×120 白块，1s 显示到 4s），
//!   与一段纯色背景一起封装进 mkv。没有任何外部样本，字节完全确定。
//!
//! 运行：
//!
//! ```bash
//! cargo test -p nova-playback-mpv --test tracks -- --ignored --test-threads=1 --nocapture
//! ```
//!
//! 判定与边界见 `docs/testing/track-acceptance.md`。

// EGL surfaceless 夹具（tests/support/headless_gl.rs）只在 Linux 上存在：它 dlopen
// "libEGL.so.1"。macOS 没有 EGL、Windows 的 EGL 是 ANGLE 的可选组件，两边的真机验证由
// runner 那一侧按 `docs/playback-platforms.md` 的清单做，这里不假装能跑。
#![cfg(target_os = "linux")]

use std::pin::Pin;
use std::process::Command;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use nova_playback::{EngineEvent, OpenRequest, PlaybackEngine, SubtitleSelection, TrackSet};
use nova_playback_mpv::{EngineOptions, MpvEngine};

#[path = "support/headless_gl.rs"]
mod headless_gl;
// 纹理回读 / 状态设置：原 `live.rs` 的 `target_probe` 模块整块搬来，两个测试目标共用。
#[path = "support/pgs.rs"]
mod pgs;
#[path = "support/target_probe.rs"]
pub mod target_probe;

use headless_gl::gl_functions;

/// 渲染目标尺寸：与 PGS 夹具里的画布一致（mpv 会按视频尺寸渲染）。
const RENDER_WIDTH: u32 = 640;
const RENDER_HEIGHT: u32 = 360;

/// PGS 白块的位置与大小（与 `docs/testing/track-acceptance.md` 记的数字一致）。
const BLOCK: pgs::Block = pgs::Block {
    x: 160,
    y: 200,
    width: 320,
    height: 120,
};

/// 本机有没有可用的 ffmpeg（没有时用例打印“跳过”并返回，不是通过）。
fn ffmpeg_available() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|output| output.status.success())
}

/// 跑一次 ffmpeg；失败时返回完整的命令行 + stderr（调用方直接失败，不把坏夹具当通过）。
fn run_ffmpeg(args: &[&str]) -> Result<(), String> {
    let output = Command::new("ffmpeg")
        .args(args)
        .output()
        .map_err(|error| format!("启动 ffmpeg 失败：{error}"))?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "$ ffmpeg {}\n{}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

/// 驱动一个 engine future（`select_*` 等是 async trait 方法）。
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

/// `pump` 的观测结果。
#[derive(Debug, Default)]
struct Pumped {
    first_frames: usize,
    frames: u64,
    max_position: Duration,
    /// 最近一次 `TracksChanged` 的轨道集（引擎真实枚举）。
    tracks: Option<TrackSet>,
    /// 最近一次 `metrics().audio_codec`（mpv `audio-codec` 的真实读数）。
    audio_codec: Option<String>,
    errors: Vec<String>,
}

/// 泵事件 + 按需渲染一帧，并持续采样轨道集与 `audio-codec`。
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
                EngineEvent::TracksChanged(set) => state.tracks = Some(set),
                EngineEvent::Error(error) => state.errors.push(format!("{error:?}")),
                _ => {}
            }
        }
        state.audio_codec = engine.metrics().audio_codec;
        if engine.needs_redraw() {
            match engine.render(0, RENDER_WIDTH, RENDER_HEIGHT) {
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

/// mpv 的 `audio-codec` 是长名字（`AAC (Advanced Audio Coding)` /
/// `ATSC A/52A (AC-3)`），按编码族做包含判断。
fn codec_is(codec: &str, family: &str) -> bool {
    let codec = codec.to_ascii_uppercase();
    match family {
        "aac" => codec.contains("AAC"),
        "ac3" => codec.contains("AC-3") || codec.contains("A/52"),
        other => codec.contains(&other.to_ascii_uppercase()),
    }
}

/// 枚举结果：(mpv 轨道 id, 编码, 语言标签)。
fn audio_tracks(tracks: &TrackSet) -> Vec<(u32, String, String)> {
    tracks
        .audio()
        .map(|stream| {
            (
                stream.index,
                stream.codec.clone(),
                stream.language.as_str().to_string(),
            )
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 验收 1：无声双音轨 —— 枚举 / 切换 / 读回已选轨 / 位置推进
// ---------------------------------------------------------------------------

/// 用 ffmpeg 现生成一段**两条音轨**的短片：视频 `mpeg4`，音轨 1 = `aac`/`eng`，
/// 音轨 2 = `ac3`/`jpn`。两种音频编码不同，才能靠 `audio-codec` 读回"选的是哪条"。
fn generate_dual_audio(path: &std::path::Path) -> Result<(), String> {
    let path = path.to_string_lossy().into_owned();
    run_ffmpeg(&[
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc=duration=15:size=320x240:rate=15",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:duration=15",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=880:duration=15",
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-map",
        "2:a",
        "-c:v",
        "mpeg4",
        "-c:a:0",
        "aac",
        "-c:a:1",
        "ac3",
        "-metadata:s:a:0",
        "language=eng",
        "-metadata:s:a:1",
        "language=jpn",
        "-pix_fmt",
        "yuv420p",
        "-y",
        path.as_str(),
    ])
}

/// 真实 `MpvEngine` + 真实 libmpv：`TracksChanged` 必须枚举出**两条**音轨；把 `aid` 从
/// 第一条切到第二条再切回来，`audio-codec`（mpv 的真实读数）必须跟着变，且切换前后
/// `time-pos` 继续推进。**全程 `ao=null`，不出声**。
#[test]
#[ignore = "需要真实 libmpv + GPU（EGL surfaceless）与 ffmpeg；不需要 Jellyfin；ao=null 不出声"]
fn live_dual_audio_tracks_enumerate_switch_and_read_back() {
    let dir = tempfile::Builder::new()
        .prefix("nova-tracks-audio-")
        .tempdir()
        .expect("建临时目录失败");
    let media = dir.path().join("dual.mp4");
    if !ffmpeg_available() {
        eprintln!("跳过：本机没有 ffmpeg，无法生成双音轨素材（不是通过）");
        return;
    }
    generate_dual_audio(&media)
        .unwrap_or_else(|error| panic!("ffmpeg 生成双音轨素材失败：\n{error}"));
    let url = media.to_string_lossy().into_owned();

    let (functions, _gl) = gl_functions();
    let mut engine = MpvEngine::new(EngineOptions::new().audio_output("null")).expect("建引擎失败");
    engine.attach_gl(functions).expect("attach_gl 失败");
    block_on(engine.open(OpenRequest::new(url).with_subtitle(SubtitleSelection::Off)))
        .expect("open 失败");

    let mut state = Pumped::default();
    pump(&mut engine, &mut state, Duration::from_secs(20), |state| {
        state.first_frames > 0
            && state.max_position >= Duration::from_millis(300)
            && state
                .tracks
                .as_ref()
                .is_some_and(|tracks| tracks.audio().count() == 2)
    });
    assert!(
        state.errors.is_empty(),
        "起播阶段引擎报错：{:?}",
        state.errors
    );
    let tracks = state.tracks.clone().expect("没有收到 TracksChanged");
    let audio = audio_tracks(&tracks);
    assert_eq!(audio.len(), 2, "音轨枚举数量不对：{audio:?}");
    let (first_id, first_codec, first_lang) = audio[0].clone();
    let (second_id, second_codec, second_lang) = audio[1].clone();
    assert_ne!(first_id, second_id, "两条音轨的 mpv id 不能相同");
    assert!(
        first_codec.eq_ignore_ascii_case("aac") && second_codec.eq_ignore_ascii_case("ac3"),
        "音轨编码与素材不符（顺序应当与 track-list 一致）：{audio:?}"
    );
    // mpv 的 `lang` 是 ISO 639-2/B（`eng`/`jpn`），引擎枚举层经
    // `nova_core::normalize_language` 归一化成 2 字母（选轨时才与用户偏好对得上）。
    assert_eq!(
        (first_lang.as_str(), second_lang.as_str()),
        ("en", "ja"),
        "音轨语言没有归一化成 2 字母：{audio:?}"
    );

    // mpv 默认选第一条；这也是"读回当前已选轨"的基线。
    assert!(
        state
            .audio_codec
            .as_deref()
            .is_some_and(|codec| codec_is(codec, "aac")),
        "起播后默认音轨不是第一条（audio-codec={:?}）",
        state.audio_codec
    );

    // 切到第二条（ac3）：audio-codec 必须变成 AC-3，且位置继续推进。
    let before_switch = state.max_position;
    let switch_at = Instant::now();
    block_on(engine.select_audio(second_id)).expect("select_audio(第二条) 失败");
    pump(&mut engine, &mut state, Duration::from_secs(15), |state| {
        state
            .audio_codec
            .as_deref()
            .is_some_and(|codec| codec_is(codec, "ac3"))
            && state.max_position >= before_switch + Duration::from_millis(500)
    });
    assert!(
        state.errors.is_empty(),
        "切到第二条音轨后引擎报错：{:?}",
        state.errors
    );
    eprintln!(
        "切到音轨 {second_id}（{second_codec}/{second_lang}）：audio-codec={:?}，\
         位置 {:?} → {:?}（{:.0} ms 内）",
        state.audio_codec,
        before_switch,
        state.max_position,
        switch_at.elapsed().as_secs_f64() * 1000.0
    );
    assert!(
        state
            .audio_codec
            .as_deref()
            .is_some_and(|codec| codec_is(codec, "ac3")),
        "切换后 audio-codec 没有变成 AC-3（读回失败）：{:?}",
        state.audio_codec
    );
    assert!(
        state.max_position >= before_switch + Duration::from_millis(500),
        "切换后位置没有推进：{before_switch:?} → {:?}",
        state.max_position
    );

    // 再切回第一条（aac）：同样要读回 + 位置推进。
    let before_switch_back = state.max_position;
    block_on(engine.select_audio(first_id)).expect("select_audio(第一条) 失败");
    pump(&mut engine, &mut state, Duration::from_secs(15), |state| {
        state
            .audio_codec
            .as_deref()
            .is_some_and(|codec| codec_is(codec, "aac"))
            && state.max_position >= before_switch_back + Duration::from_millis(500)
    });
    assert!(
        state.errors.is_empty(),
        "切回第一条音轨后引擎报错：{:?}",
        state.errors
    );
    eprintln!(
        "切回音轨 {first_id}（{first_codec}/{first_lang}）：audio-codec={:?}，\
         位置 {:?} → {:?}",
        state.audio_codec, before_switch_back, state.max_position
    );
    assert!(
        state
            .audio_codec
            .as_deref()
            .is_some_and(|codec| codec_is(codec, "aac")),
        "切回后 audio-codec 没有变回 AAC（读回失败）：{:?}",
        state.audio_codec
    );
    assert!(
        state.max_position >= before_switch_back + Duration::from_millis(500),
        "切回后位置没有推进：{before_switch_back:?} → {:?}",
        state.max_position
    );
    // 切换不能把轨道集弄丢：最后一次枚举仍然是两条音轨。
    let last = state.tracks.clone().expect("切换后没有 TracksChanged");
    assert_eq!(audio_tracks(&last), audio, "切换后音轨枚举变了：{last:?}");

    let _ = block_on(engine.close());
}

// ---------------------------------------------------------------------------
// 验收 2：PGS 图形字幕 —— 选择/关闭必须改变字幕区域的像素
// ---------------------------------------------------------------------------

/// 一块连续区域的像素统计（亮度用 Rec.709 加权）。
#[derive(Clone, Copy, Debug)]
struct RegionStats {
    pixels: usize,
    bright: usize,
    luma_mean: f64,
}

impl RegionStats {
    fn of(rgba: &[u8], width: u32, height: u32, block: pgs::Block) -> Self {
        let mut stats = Self {
            pixels: 0,
            bright: 0,
            luma_mean: 0.0,
        };
        let mut sum = 0.0;
        let x_end = (u32::from(block.x) + u32::from(block.width)).min(width);
        let y_end = (u32::from(block.y) + u32::from(block.height)).min(height);
        for y in u32::from(block.y)..y_end {
            for x in u32::from(block.x)..x_end {
                let index = ((y * width + x) * 4) as usize;
                let luma = luma(rgba, index);
                sum += luma;
                stats.pixels += 1;
                if luma >= 200.0 {
                    stats.bright += 1;
                }
            }
        }
        if stats.pixels > 0 {
            stats.luma_mean = sum / stats.pixels as f64;
        }
        stats
    }

    fn bright_ratio(&self) -> f64 {
        if self.pixels == 0 {
            return 0.0;
        }
        self.bright as f64 / self.pixels as f64
    }
}

fn luma(rgba: &[u8], index: usize) -> f64 {
    0.2126 * f64::from(rgba[index])
        + 0.7152 * f64::from(rgba[index + 1])
        + 0.0722 * f64::from(rgba[index + 2])
}

/// 两张帧之间"亮度差 ≥ 40"的像素里，落在字幕区域外的比例。
///
/// 确定性纯色背景上，开/关 PGS 的差异应当几乎全部压在字幕区域里；区域外只是编码噪声。
fn changed_outside_block(
    a: &[u8],
    b: &[u8],
    width: u32,
    height: u32,
    block: pgs::Block,
) -> (usize, usize) {
    let x_start = u32::from(block.x);
    let x_end = (u32::from(block.x) + u32::from(block.width)).min(width);
    let y_start = u32::from(block.y);
    let y_end = (u32::from(block.y) + u32::from(block.height)).min(height);
    let mut changed = 0usize;
    let mut outside = 0usize;
    for y in 0..height {
        for x in 0..width {
            let index = ((y * width + x) * 4) as usize;
            if (luma(a, index) - luma(b, index)).abs() < 40.0 {
                continue;
            }
            changed += 1;
            let inside = (x_start..x_end).contains(&x) && (y_start..y_end).contains(&y);
            if !inside {
                outside += 1;
            }
        }
    }
    (changed, outside)
}

/// 生成 PGS 夹具：纯色背景（640×360、10 fps、6s）+ 自造 `.sup`（1s 显示白块，4s 清屏），
/// 用 `-c copy` 封装成 mkv。返回 mkv 路径。
fn generate_pgs_fixture(dir: &std::path::Path) -> Result<std::path::PathBuf, String> {
    let sup = dir.join("block.sup");
    let bytes = pgs::sup(
        pgs::Canvas {
            width: u16::try_from(RENDER_WIDTH).expect("渲染宽度装得进 u16"),
            height: u16::try_from(RENDER_HEIGHT).expect("渲染高度装得进 u16"),
        },
        BLOCK,
        Duration::from_secs(1),
        Duration::from_secs(4),
    );
    // 写夹具失败是测试环境问题，直接失败（不是 ffmpeg 的锅）。
    std::fs::write(&sup, &bytes).expect("写 .sup 夹具失败");
    eprintln!(
        "PGS 夹具：{} 字节，白块 {BLOCK:?}，1s 显示 / 4s 清屏",
        bytes.len()
    );

    let media = dir.join("pgs.mkv");
    let sup = sup.to_string_lossy().into_owned();
    let media_arg = media.to_string_lossy().into_owned();
    run_ffmpeg(&[
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=0x202020:s=640x360:d=6:r=10",
        "-i",
        sup.as_str(),
        "-map",
        "0:v",
        "-map",
        "1:s",
        "-c:v",
        "mpeg4",
        "-c:s",
        "copy",
        "-pix_fmt",
        "yuv420p",
        "-y",
        media_arg.as_str(),
    ])?;
    Ok(media)
}

/// 同一段确定性背景上，比较"选 PGS"与"关 PGS"的**渲染纹理像素**（不是只看枚举）：
///
/// - 关闭时字幕区域应当是背景（几乎无亮像素）；
/// - 选中 PGS 后同一区域应当出现白块（>90% 亮像素），位置与夹具一致；
/// - 再关掉必须回到背景；
/// - 开/关两帧的显著差异必须集中在字幕区域（区域外只是编码噪声）。
///
/// 判定的是 `MpvEngine::render` 交出来的真实 GL 纹理（`blend-subtitles=video` 把字幕
/// 烧进视频层），不是 mpv 的枚举/属性。
#[test]
#[ignore = "需要真实 libmpv + GPU（EGL surfaceless）与 ffmpeg；不需要 Jellyfin；ao=null 不出声"]
fn live_pgs_subtitle_toggle_changes_rendered_pixels() {
    let dir = tempfile::Builder::new()
        .prefix("nova-tracks-pgs-")
        .tempdir()
        .expect("建临时目录失败");
    if !ffmpeg_available() {
        eprintln!("跳过：本机没有 ffmpeg，无法生成 PGS 素材（不是通过）");
        return;
    }
    let media = generate_pgs_fixture(dir.path())
        .unwrap_or_else(|error| panic!("生成 PGS 夹具失败：\n{error}"));
    let url = media.to_string_lossy().into_owned();

    let (functions, headless) = gl_functions();
    let probe = target_probe::Probe::load(headless.get_proc_address).expect("装载回读入口点失败");
    let mut engine = MpvEngine::new(EngineOptions::new().audio_output("null")).expect("建引擎失败");
    engine.attach_gl(functions).expect("attach_gl 失败");
    block_on(engine.open(OpenRequest::new(url).with_subtitle(SubtitleSelection::Off)))
        .expect("open 失败");

    // 基线（PGS 关闭）：播到白块该出现的时间点，但字幕关着。
    let mut state = Pumped::default();
    pump(&mut engine, &mut state, Duration::from_secs(20), |state| {
        state.first_frames > 0
            && state.frames >= 5
            && state.max_position >= Duration::from_millis(1300)
            && state
                .tracks
                .as_ref()
                .is_some_and(|tracks| tracks.subtitles().count() == 1)
    });
    assert!(
        state.errors.is_empty(),
        "起播阶段引擎报错：{:?}",
        state.errors
    );
    let tracks = state.tracks.clone().expect("没有收到 TracksChanged");
    let subtitles: Vec<_> = tracks.subtitles().collect();
    assert_eq!(subtitles.len(), 1, "字幕轨枚举数量不对：{tracks:?}");
    let subtitle = subtitles[0];
    assert!(
        subtitle.codec.to_ascii_lowercase().contains("pgs"),
        "字幕轨编码不是 PGS：{}",
        subtitle.codec
    );
    assert!(
        subtitle.is_bitmap_subtitle(),
        "PGS 必须被标注成图形字幕（不能当文本字幕）"
    );
    let subtitle_id = subtitle.index;

    let (texture, width, height) = engine.texture().expect("基线没有渲染纹理");
    assert_eq!(
        (width, height),
        (RENDER_WIDTH, RENDER_HEIGHT),
        "渲染目标尺寸不对"
    );
    let off_frame = probe.read_texture(texture, width, height);
    let off = RegionStats::of(&off_frame, width, height, BLOCK);
    eprintln!(
        "PGS 关闭：字幕区域 {off:?}（亮像素比例 {:.4}）",
        off.bright_ratio()
    );
    assert!(
        off.bright_ratio() < 0.01,
        "字幕关闭时字幕区域不该有亮像素：{off:?}"
    );

    // 选中 PGS：同一时刻的字幕区域必须变白。
    let before_select = state.max_position;
    block_on(engine.select_subtitle(SubtitleSelection::Track(subtitle_id)))
        .expect("select_subtitle(PGS) 失败");
    pump(&mut engine, &mut state, Duration::from_secs(15), |state| {
        state.frames >= 5 && state.max_position >= before_select + Duration::from_millis(400)
    });
    assert!(
        state.errors.is_empty(),
        "选中 PGS 后引擎报错：{:?}",
        state.errors
    );
    let (texture, width, height) = engine.texture().expect("选中 PGS 后没有纹理");
    let on_frame = probe.read_texture(texture, width, height);
    let on = RegionStats::of(&on_frame, width, height, BLOCK);
    eprintln!(
        "PGS 选中（id={subtitle_id}）：字幕区域 {on:?}（亮像素比例 {:.4}），位置 {:?}",
        on.bright_ratio(),
        state.max_position
    );
    assert!(
        on.bright_ratio() > 0.90,
        "选中 PGS 后字幕区域没有出现白块（亮像素比例 {:.4}，期望 >0.90）：{on:?}",
        on.bright_ratio()
    );
    // 区域外（左上角 64×64）保持背景：背景是确定性的，白块没有跑偏。
    let corner = pgs::Block {
        x: 0,
        y: 0,
        width: 64,
        height: 64,
    };
    let off_corner = RegionStats::of(&off_frame, width, height, corner);
    let on_corner = RegionStats::of(&on_frame, width, height, corner);
    eprintln!("区域外背景：关闭 {off_corner:?} / 选中 {on_corner:?}");
    assert!(
        (on_corner.luma_mean - off_corner.luma_mean).abs() < 4.0,
        "字幕区域外也变了（背景不确定或白块跑偏）：{off_corner:?} → {on_corner:?}"
    );
    let (changed, outside) = changed_outside_block(&off_frame, &on_frame, width, height, BLOCK);
    eprintln!("开/关差异像素：{changed}，其中字幕区域外 {outside}");
    assert!(changed > 0, "开/关 PGS 的渲染帧完全相同，字幕没有画进纹理");
    assert!(
        outside * 100 <= changed,
        "开/关差异有 {outside}/{changed} 个像素落在字幕区域外（超过 1%）"
    );

    // 再关掉：必须回到背景。
    block_on(engine.select_subtitle(SubtitleSelection::Off)).expect("select_subtitle(Off) 失败");
    let before_off = state.max_position;
    pump(&mut engine, &mut state, Duration::from_secs(15), |state| {
        state.frames >= 5 && state.max_position >= before_off + Duration::from_millis(400)
    });
    assert!(
        state.errors.is_empty(),
        "关闭 PGS 后引擎报错：{:?}",
        state.errors
    );
    let (texture, width, height) = engine.texture().expect("关闭 PGS 后没有纹理");
    let after_off_frame = probe.read_texture(texture, width, height);
    let after_off = RegionStats::of(&after_off_frame, width, height, BLOCK);
    eprintln!(
        "PGS 再次关闭：字幕区域 {after_off:?}（亮像素比例 {:.4}），位置 {:?}",
        after_off.bright_ratio(),
        state.max_position
    );
    assert!(
        after_off.bright_ratio() < 0.01,
        "关闭 PGS 后字幕区域仍然是亮的（没有清掉）：{after_off:?}"
    );

    let _ = block_on(engine.close());
}
