// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 2 小时播放长跑（soak）：真实 libmpv + 真实 GPU + 真实 render，**累计墙钟至少 7200s**。
//!
//! # 为什么单独一个测试目标、还要 feature + `#[ignore]`
//!
//! 这是一条要跑两小时的用例。放进 `tests/live.rs` 会让 `docs/testing.md` 里那条
//! "跑全部 live 用例"的命令悄悄变成两小时（主代理/CI 都会踩），所以：
//!
//! 1. 独立目标 `tests/soak.rs`，在 `Cargo.toml` 里用 `required-features = ["soak"]`
//!    钉住：没有 `--features soak` 时 cargo **根本不编译**它，`cargo test --workspace`
//!    与 `cargo test --test live -- --ignored` 都不会跑；
//! 2. 再加 `#[ignore]`：即使带了 feature，也要显式 `--ignored` 才执行；
//! 3. 还要 `NOVA_SOAK_MEDIA` / `NOVA_SOAK_DIR` 两个环境变量，没有就直接失败并打印
//!    用法（不静默跳过、不拿短素材顶替）。
//!
//! # 素材
//!
//! 由 `scripts/playback-soak.sh media` 用 ffmpeg 在**临时目录**里现生成：10s 有运动的
//! `testsrc` + 一个横向移动的红块，再用 `-stream_loop` + `-c copy` 拼成一段
//! `NOVA_SOAK_MEDIA_SECONDS`（默认 8100s = 2h15m）的单文件。视频真有帧（编码参数与
//! 帧数写在 `media.txt`），不是重复短测试，也不访问网络/用户数据/Jellyfin。
//!
//! # 判定
//!
//! 纯逻辑在 `tests/support/soak_judge.rs`（有平时就跑的回归测试）：
//!
//! - 20s 内没有首帧 → `no_first_frame`
//! - 引擎报错 → `engine_error`
//! - 预算没跑满就到片尾 → `early_eof`
//! - `time-pos` 30s 不涨 → `position_stalled`（`keep-open` 停在 EOF 就是这个形态）
//! - 渲染帧数 30s 不涨 → `frames_stalled`（进程还在，但没画面）
//! - 墙钟不到 7200s → `too_short`
//! - 位置/墙钟比不在 0.95..=1.05 → `rate_too_slow` / `rate_too_fast`（1x 的硬约束）
//!
//! 每分钟往 stdout（systemd journal）+ `$NOVA_SOAK_DIR/soak.log` 打一行可审计读数，
//! 同时把 `metrics.csv`（机器可读）与 `status.json`（原子替换，供外部 `verify` 查询）写好。
//!
//! 音轨固定 `ao=null`：**绝不发出声音**；不需要显示会话（EGL surfaceless）。

// EGL surfaceless 夹具（tests/support/headless_gl.rs）只在 Linux 上存在：它 dlopen
// "libEGL.so.1"。macOS 没有 EGL、Windows 的 EGL 是 ANGLE 的可选组件，两边的真机验证由
// runner 那一侧按 `docs/playback-platforms.md` 的清单做，这里不假装能跑。
#![cfg(target_os = "linux")]

#[path = "support/headless_gl.rs"]
mod headless_gl;
#[path = "support/soak_judge.rs"]
mod soak_judge;

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nova_playback::{EngineEvent, OpenRequest, PlaybackEngine};
use nova_playback_mpv::{EngineMetrics, EngineOptions, MpvEngine};

use soak_judge::{Fail, Heartbeat, Limits, SoakTracker};

/// 正式验收的默认时长：7200s（2 小时），与 `docs/roadmap.md` 阶段 4 的出口条件一致。
const DEFAULT_SECONDS: u64 = 7200;
/// 每分钟一行审计读数。
const REPORT_EVERY: Duration = Duration::from_secs(60);
/// 渲染目标尺寸（headless，无窗口；真实 GPU 上做两跳纹理 blit）。
const RENDER_WIDTH: u32 = 1280;
/// 渲染目标高度。
const RENDER_HEIGHT: u32 = 720;

fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// 一次长跑的全部输入。
struct Config {
    media: PathBuf,
    dir: PathBuf,
    label: String,
    seconds: u64,
    /// 只给负向对照用：播到第 N 秒时 `pause()`，用来证明"有进程没播"会被判定失败。
    pause_after: Option<Duration>,
}

impl Config {
    fn from_env() -> Self {
        let (Some(media), Some(dir)) = (env_var("NOVA_SOAK_MEDIA"), env_var("NOVA_SOAK_DIR"))
        else {
            panic!(
                "soak 需要 NOVA_SOAK_MEDIA + NOVA_SOAK_DIR（先跑 scripts/playback-soak.sh media）。\
                 这条用例故意没有默认素材：不拿短素材冒充 2 小时长跑。"
            );
        };
        let seconds = env_var("NOVA_SOAK_SECONDS")
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(DEFAULT_SECONDS);
        let pause_after = env_var("NOVA_SOAK_PAUSE_AFTER")
            .and_then(|value| value.parse::<u64>().ok())
            .map(Duration::from_secs);
        Self {
            media: PathBuf::from(media),
            dir: PathBuf::from(dir),
            label: env_var("NOVA_SOAK_LABEL").unwrap_or_else(|| "soak".to_string()),
            seconds,
            pause_after,
        }
    }
}

/// 驱动一个 engine future（与 `tests/live.rs` 同一套：tokio current-thread）。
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
    let _ = stream;
    events
}

// ---------------------------------------------------------------------------
// /proc 读数（RSS / fd / 线程数）：长跑最常见的退化就是这三样慢慢涨
// ---------------------------------------------------------------------------

fn proc_status_field(name: &str) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|line| {
        let rest = line.strip_prefix(name)?.trim_start();
        rest.split_whitespace().next()?.parse().ok()
    })
}

fn rss_kb() -> Option<u64> {
    proc_status_field("VmRSS:")
}

fn thread_count() -> Option<u64> {
    proc_status_field("Threads:")
}

fn fd_count() -> Option<u64> {
    let entries = std::fs::read_dir("/proc/self/fd").ok()?;
    Some(entries.filter_map(Result::ok).count() as u64)
}

fn utc_stamp(now: SystemTime) -> String {
    let secs = now
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rest = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        (rest % 3600) / 60,
        rest % 60
    )
}

/// Howard Hinnant 的 `civil_from_days`（1970-01-01 起的天数 → 年月日），不引入 chrono。
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (if month <= 2 { year + 1 } else { year }, month, day)
}

fn seconds(value: Duration) -> String {
    format!("{:.3}", value.as_secs_f64())
}

fn position_text(value: Duration) -> String {
    let total = value.as_secs();
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        total / 3600,
        (total % 3600) / 60,
        total % 60,
        value.subsec_millis()
    )
}

// ---------------------------------------------------------------------------
// 可审计输出
// ---------------------------------------------------------------------------

struct Recorder {
    dir: PathBuf,
    label: String,
    media: PathBuf,
    target: Duration,
    started_utc: String,
    log: File,
    csv: File,
}

impl Recorder {
    fn new(config: &Config) -> Self {
        std::fs::create_dir_all(&config.dir).expect("建 NOVA_SOAK_DIR 失败");
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(config.dir.join("soak.log"))
            .expect("打开 soak.log 失败");
        let mut csv = File::create(config.dir.join("metrics.csv")).expect("建 metrics.csv 失败");
        writeln!(
            csv,
            "utc,elapsed_s,position_s,rendered_frames,dropped,errors,rss_kb,open_fds,threads"
        )
        .expect("写 metrics.csv 表头失败");
        Self {
            dir: config.dir.clone(),
            label: config.label.clone(),
            media: config.media.clone(),
            target: Duration::from_secs(config.seconds),
            started_utc: utc_stamp(SystemTime::now()),
            log,
            csv,
        }
    }

    fn line(&mut self, text: &str) {
        println!("{text}");
        let _ = writeln!(self.log, "{text}");
        let _ = self.log.flush();
    }

    #[allow(clippy::too_many_arguments)]
    fn minute(
        &mut self,
        heartbeat: Heartbeat,
        metrics: &EngineMetrics,
        error_count: usize,
        rate: f64,
    ) {
        let rss = rss_kb().unwrap_or(0);
        let fds = fd_count().unwrap_or(0);
        let threads = thread_count().unwrap_or(0);
        let utc = utc_stamp(SystemTime::now());
        self.line(&format!(
            "soak {utc} label={} t=+{} elapsed={}s pos={} rendered={} dropped={} dec_dropped={} \
             errors={error_count} hwdec={} codec={} size={} rate={rate:.4} buffering={} rss_kb={rss} \
             fds={fds} threads={threads}",
            self.label,
            position_text(heartbeat.elapsed),
            seconds(heartbeat.elapsed),
            position_text(heartbeat.position),
            heartbeat.rendered_frames,
            metrics.frame_drop_count,
            metrics.decoder_frame_drop_count,
            metrics.active_hwdec.as_deref().unwrap_or("-"),
            metrics.video_codec.as_deref().unwrap_or("-"),
            metrics
                .video_size
                .map(|(w, h)| format!("{w}x{h}"))
                .unwrap_or_else(|| "-".to_string()),
            metrics.buffering,
        ));
        let _ = writeln!(
            self.csv,
            "{utc},{},{},{},{},{error_count},{rss},{fds},{threads}",
            seconds(heartbeat.elapsed),
            seconds(heartbeat.position),
            heartbeat.rendered_frames,
            metrics.frame_drop_count,
        );
        let _ = self.csv.flush();
        self.write_status("running", heartbeat, metrics, error_count, &[]);
    }

    fn write_status(
        &mut self,
        state: &str,
        heartbeat: Heartbeat,
        metrics: &EngineMetrics,
        error_count: usize,
        fails: &[Fail],
    ) {
        let payload = serde_json::json!({
            "state": state,
            "label": self.label,
            "media": self.media.display().to_string(),
            "target_seconds": self.target.as_secs(),
            "started_utc": self.started_utc,
            "updated_utc": utc_stamp(SystemTime::now()),
            "elapsed_seconds": heartbeat.elapsed.as_secs_f64(),
            "position_seconds": heartbeat.position.as_secs_f64(),
            "rendered_frames": heartbeat.rendered_frames,
            "dropped_frames": metrics.frame_drop_count,
            "decoder_dropped_frames": metrics.decoder_frame_drop_count,
            "buffering": metrics.buffering,
            "errors": error_count,
            "hwdec": metrics.active_hwdec,
            "video_codec": metrics.video_codec,
            "video_size": metrics.video_size.map(|(w, h)| format!("{w}x{h}")),
            "rss_kb": rss_kb(),
            "open_fds": fd_count(),
            "threads": thread_count(),
            "fails": fails.iter().map(Fail::code).collect::<Vec<_>>(),
        });
        let path = self.dir.join("status.json");
        let tmp = self.dir.join("status.json.tmp");
        if std::fs::write(
            &tmp,
            serde_json::to_vec_pretty(&payload).unwrap_or_default(),
        )
        .is_ok()
        {
            let _ = std::fs::rename(&tmp, &path);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn verdict(
        &mut self,
        heartbeat: Heartbeat,
        metrics: &EngineMetrics,
        errors: usize,
        ends: usize,
        fails: &[Fail],
    ) {
        let state = if fails.is_empty() { "pass" } else { "fail" };
        let codes: Vec<&str> = fails.iter().map(Fail::code).collect();
        self.write_status(state, heartbeat, metrics, errors, fails);
        if fails.is_empty() {
            self.line(&format!(
                "soak VERDICT {state} label={} elapsed={}s pos={} rendered={} dropped={} ends={} \
                 (墙钟 ≥ {}s，位置/墙钟比 {:.4})",
                self.label,
                seconds(heartbeat.elapsed),
                position_text(heartbeat.position),
                heartbeat.rendered_frames,
                metrics.frame_drop_count,
                ends,
                self.target.as_secs(),
                if heartbeat.elapsed.is_zero() {
                    0.0
                } else {
                    heartbeat.position.as_secs_f64() / heartbeat.elapsed.as_secs_f64()
                },
            ));
        } else {
            self.line(&format!(
                "soak VERDICT {state} label={} elapsed={}s pos={} rendered={} dropped={} fails={codes:?}",
                self.label,
                seconds(heartbeat.elapsed),
                position_text(heartbeat.position),
                heartbeat.rendered_frames,
                metrics.frame_drop_count,
            ));
            for fail in fails {
                self.line(&format!("soak FAIL detail: {fail:?}"));
            }
        }
    }
}

/// 一次长跑的结果。
struct Report {
    elapsed: Duration,
    position: Duration,
    rendered_frames: u64,
    dropped_frames: u64,
    errors: usize,
    fails: Vec<Fail>,
}

/// 跑一次长跑：真引擎、真渲染、真墙钟。
fn run(config: &Config) -> Report {
    let mut tracker = SoakTracker::new(Limits::soak(config.seconds));
    let mut recorder = Recorder::new(config);
    recorder.line(&format!(
        "soak START utc={} label={} media={} target={}s stall_limit={:?} pause_after={:?}         （真实墙钟，1x，不加速）",
        recorder.started_utc,
        config.label,
        config.media.display(),
        config.seconds,
        tracker.limits().stall_limit,
        config.pause_after,
    ));

    let (functions, _gl) = headless_gl::gl_functions();
    let mut engine = MpvEngine::new(EngineOptions::new().audio_output("null")).expect("建引擎失败");
    engine.attach_gl(functions).expect("attach_gl 失败");
    let url = config.media.to_string_lossy().into_owned();
    block_on(engine.open(OpenRequest::new(url))).expect("open 失败");

    let started = Instant::now();
    let mut rendered_frames: u64 = 0;
    let mut latest_position = Duration::ZERO;
    let mut first_frame_logged = false;
    let mut paused = false;
    let mut fails: Vec<Fail> = Vec::new();
    let mut next_sample = Duration::ZERO;
    let mut next_report = Duration::from_secs(60);

    loop {
        for event in drain(&mut engine) {
            match event {
                EngineEvent::FirstFrame => {
                    if !first_frame_logged {
                        first_frame_logged = true;
                        recorder.line(&format!(
                            "soak FIRST_FRAME elapsed={}s（首帧已上屏）",
                            seconds(started.elapsed()),
                        ));
                    }
                }
                EngineEvent::PositionChanged(position) => {
                    latest_position = latest_position.max(position);
                }
                EngineEvent::Error(error) => tracker.note_error(format!("{error:?}")),
                EngineEvent::Ended => tracker.note_end(),
                EngineEvent::FramePresented
                | EngineEvent::BytesRead(_)
                | EngineEvent::Buffering(_)
                | EngineEvent::TracksChanged(_)
                | EngineEvent::DroppedFrames(_) => {}
            }
        }

        if engine.needs_redraw() {
            match engine.render(0, RENDER_WIDTH, RENDER_HEIGHT) {
                Ok(true) => rendered_frames += 1,
                Ok(false) => {}
                Err(error) => tracker.note_error(format!("render: {error:?}")),
            }
        }

        let elapsed = started.elapsed();
        if let Some(after) = config.pause_after {
            if !paused && elapsed >= after {
                block_on(engine.pause()).expect("pause 失败");
                paused = true;
                recorder.line(&format!(
                    "soak 负向对照：第 {}s 主动 pause，位置应当冻结并被判定失败",
                    seconds(elapsed)
                ));
            }
        }

        if elapsed >= next_sample {
            next_sample = elapsed + Duration::from_secs(1);
            let heartbeat = Heartbeat {
                elapsed,
                position: latest_position.max(tracker.max_position()),
                rendered_frames,
            };
            if let Some(fail) = tracker.sample(heartbeat) {
                let metrics = engine.metrics();
                recorder.line(&format!(
                    "soak ABORT elapsed={}s pos={} rendered={} first_frame_at={:?} ends={} —— 判定失败：{}",
                    seconds(elapsed),
                    position_text(heartbeat.position),
                    rendered_frames,
                    tracker.first_frame_at(),
                    tracker.end_count(),
                    fail.code(),
                ));
                recorder.write_status(
                    "fail",
                    heartbeat,
                    &metrics,
                    tracker.error_count(),
                    std::slice::from_ref(&fail),
                );
                fails.push(fail);
                break;
            }
        }

        if elapsed >= next_report {
            next_report = elapsed + REPORT_EVERY;
            let metrics = engine.metrics();
            let heartbeat = Heartbeat {
                elapsed,
                position: latest_position,
                rendered_frames,
            };
            let rate = if elapsed.is_zero() {
                0.0
            } else {
                heartbeat.position.as_secs_f64() / elapsed.as_secs_f64()
            };
            recorder.minute(heartbeat, &metrics, tracker.error_count(), rate);
        }

        if elapsed >= Duration::from_secs(config.seconds) {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }

    let elapsed = started.elapsed();
    let heartbeat = Heartbeat {
        elapsed,
        position: latest_position.max(tracker.max_position()),
        rendered_frames,
    };
    // `Abort` 已经记过的那条不再重复（同一代号只留第一条）。
    for fail in tracker.finish(heartbeat) {
        if !fails.iter().any(|seen| seen.code() == fail.code()) {
            fails.push(fail);
        }
    }
    let metrics = engine.metrics();
    recorder.verdict(
        heartbeat,
        &metrics,
        tracker.error_count(),
        tracker.end_count(),
        &fails,
    );
    let _ = block_on(engine.close());

    Report {
        elapsed,
        position: heartbeat.position,
        rendered_frames,
        dropped_frames: metrics.frame_drop_count,
        errors: tracker.error_count(),
        fails,
    }
}

// ---------------------------------------------------------------------------
// 用例
// ---------------------------------------------------------------------------

/// 正式验收：连续播满 `NOVA_SOAK_SECONDS`（默认 7200s）真实墙钟，全程 1x、无停滞、无错误。
///
/// 素材必须长于预算（`scripts/playback-soak.sh media` 默认生成 8100s），
/// 否则会以 `early_eof` 失败——这正是"素材短了不能冒充长跑"的闸门。
#[test]
#[ignore = "2 小时长跑：只由 scripts/playback-soak.sh start 显式启动（需要真实 GPU + ffmpeg 素材）"]
fn soak_continuous_playback_meets_wall_clock_budget() {
    let config = Config::from_env();
    let report = run(&config);
    assert!(
        report.fails.is_empty(),
        "长跑未通过：elapsed={:?} pos={:?} rendered={} dropped={} errors={} fails={:?}",
        report.elapsed,
        report.position,
        report.rendered_frames,
        report.dropped_frames,
        report.errors,
        report.fails.iter().map(Fail::code).collect::<Vec<_>>(),
    );
}

/// 负向对照 1：素材比预算短 → 必须判 `early_eof`（`keep-open` 停在片尾也算失败）。
///
/// 证明"卡在 EOF 会失败"这件事在真引擎上成立，而不只是在纯逻辑单测里成立。
#[test]
#[ignore = "负向对照：由 scripts/playback-soak.sh smoke 显式跑（约 40s）"]
fn soak_negative_control_short_clip_is_rejected() {
    let dir = tempfile::Builder::new()
        .prefix("nova-soak-neg-eof-")
        .tempdir()
        .expect("建临时目录失败");
    let media = dir.path().join("short.mp4");
    generate_short_clip(&media);
    let config = Config {
        media,
        dir: dir.path().to_path_buf(),
        label: "negative-eof".to_string(),
        seconds: 60,
        pause_after: None,
    };
    let report = run(&config);
    assert!(
        report
            .fails
            .iter()
            .any(|fail| matches!(fail, Fail::EarlyEof { .. })),
        "8s 素材 + 60s 预算本应判 early_eof，实际 fails={:?}",
        report.fails.iter().map(Fail::code).collect::<Vec<_>>(),
    );
}

/// 负向对照 2：进程还在、引擎还在，但播放被主动暂停 → 必须判停滞。
///
/// 这条钉的是"有进程没播"：只看进程存活 / CPU 占用是抓不到的，只有位置与帧数都在
/// 增长才算在播。
#[test]
#[ignore = "负向对照：由 scripts/playback-soak.sh smoke 显式跑（约 40s）"]
fn soak_negative_control_paused_playback_is_rejected() {
    let dir = tempfile::Builder::new()
        .prefix("nova-soak-neg-pause-")
        .tempdir()
        .expect("建临时目录失败");
    let media = dir.path().join("paused.mp4");
    generate_short_clip(&media);
    let config = Config {
        media,
        dir: dir.path().to_path_buf(),
        label: "negative-pause".to_string(),
        seconds: 90,
        pause_after: Some(Duration::from_secs(3)),
    };
    let report = run(&config);
    assert!(
        report.fails.iter().any(|fail| matches!(
            fail,
            Fail::PositionStalled { .. } | Fail::FramesStalled { .. }
        )),
        "暂停之后位置/帧数冻结本应判停滞，实际 fails={:?}",
        report.fails.iter().map(Fail::code).collect::<Vec<_>>(),
    );
}

/// 负向对照用的短素材（8s，有运动），`ao=null` 下只验证"到片尾会失败"。
fn generate_short_clip(path: &Path) {
    let status = std::process::Command::new("ffmpeg")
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
        .arg(path)
        .status()
        .expect("跑 ffmpeg 失败（负向对照需要 ffmpeg）");
    assert!(status.success(), "ffmpeg 生成短素材失败");
}
