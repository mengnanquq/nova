// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 真实断流 → 产品自己的自动重连 → 恢复服务后继续出帧（端到端验收）。
//!
//! 与 `nova-playback-mpv/tests/live.rs` 的“引擎必须在 12 秒内报 `Network`”不同，
//! 这条用例走的是 **`nova-app` 的 `Player`**：真实 `MpvEngine` + 真实 `Session` +
//! `Player::tick` / `schedule_reconnect` / `reconnect_if_due` / `retry`。用例不调用
//! `Player::retry`，也不自己安排退避；服务恢复后必须由产品自己的自动重连发出新请求。
//!
//! 服务端是进程内私有 HTTP 服务（`127.0.0.1:0`）：
//!
//! - 首次请求只发固定一小段（[`STALL_AFTER`]，约十秒缓存）就挂住，让 mpv 的 ring
//!   预读**有限**；缓存吃完后引擎的网络看门狗必须报 `Network`；
//! - 观察到产品进入重连排期后把服务切到“恢复”状态，之后的请求按 Range 全速发送；
//! - 记录恢复后的新请求与 Range 起点；断言新请求真的出现、会话位置从断流位置续上、
//!   渲染帧继续推进。
//!
//! 素材用 ffmpeg 现场合成，临时目录随用例删除；`ao=null`，不碰真实服务器 / 凭证 /
//! 数据库 / 窗口输入。日志只打印位置、帧数与 Range 起点，不打印 URL 或令牌。
//!
//! 运行（需要 libmpv、GPU/EGL、ffmpeg；不需要显示会话）：
//!
//! ```bash
//! CARGO_TARGET_DIR=/home/qqmr/nova/target/w-rm-reconnect-live \
//!   cargo test -p nova-app --lib -- --ignored --nocapture --test-threads=1 \
//!   live_disconnect_is_recovered_by_product_auto_reconnect
//! ```

use super::*;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use nova_core::{
    AuthState, ImageSet, ItemId, Language, MediaItem, MediaKind, MediaSource, ProviderIds,
    ServerId, ServerInfo, ServerKind, SourceId, UserData,
};
use nova_playback::PlaybackError;
use nova_playback_mpv::{EngineOptions, MpvEngine};

#[allow(unsafe_code)]
#[path = "../../../../nova-playback-mpv/tests/support/headless_gl.rs"]
mod headless_gl;

/// 首次请求最多发这么多字节就挂住。素材约 1.2 Mbps，这些字节只够缓存十来秒，
/// 不会把整片读进 ring（那正是旧验收 `docker pause` 失败的原因）。
const STALL_AFTER: u64 = 768 * 1024;

/// 一段媒体文件 + 一个可切换“断流 / 恢复”的私有 HTTP 服务。
struct TestServer {
    address: SocketAddr,
    state: Arc<ServerState>,
}

struct ServerState {
    /// `false`：新连接发到 [`STALL_AFTER`] 就挂住；`true`：按 Range 全速发送。
    recovered: AtomicBool,
    /// 所有流请求的记录（不记录 URL / 查询串 / 请求头）。
    requests: Mutex<Vec<StreamRequest>>,
}

#[derive(Clone, Debug)]
struct StreamRequest {
    /// 收到这条请求时服务是否已经恢复。
    recovered: bool,
    /// `Range: bytes=<start>-` 的起点（没有 Range 时是 0）。
    range_start: u64,
    method: String,
}

impl TestServer {
    fn start(path: std::path::PathBuf) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定私有 HTTP 端口");
        let address = listener.local_addr().expect("取私有 HTTP 端口");
        let state = Arc::new(ServerState {
            recovered: AtomicBool::new(false),
            requests: Mutex::new(Vec::new()),
        });
        let shared = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let path = path.clone();
                let state = Arc::clone(&shared);
                std::thread::spawn(move || serve(stream, &path, &state));
            }
        });
        Self { address, state }
    }

    fn recover(&self) {
        self.state.recovered.store(true, Ordering::SeqCst);
    }

    fn requests(&self) -> Vec<StreamRequest> {
        match self.state.requests.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn recovered_requests(&self) -> Vec<StreamRequest> {
        self.requests()
            .into_iter()
            .filter(|request| request.recovered)
            .collect()
    }
}

/// 一个请求一个线程：首次连接挂住时监听仍在继续接受新连接。
fn serve(mut stream: std::net::TcpStream, path: &std::path::Path, state: &ServerState) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut raw = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                if raw.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => return,
        }
    }
    let request = String::from_utf8_lossy(&raw);
    let method = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().next())
        .unwrap_or_default()
        .to_owned();
    let target = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or_default()
        .to_owned();
    // 只有播放直链走流服务；PlaybackInfo / 条目详情之类一律 404，让起播前刷新
    // 按产品的正常路径退回本地缓存（用例验的是断流重连，不是服务端刷新）。
    if !target.contains("/Videos/") || !target.contains("/stream") {
        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    }

    let range_start = request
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
    let recovered = state.recovered.load(Ordering::SeqCst);
    match state.requests.lock() {
        Ok(mut requests) => requests.push(StreamRequest {
            recovered,
            range_start,
            method: method.clone(),
        }),
        Err(poisoned) => poisoned.into_inner().push(StreamRequest {
            recovered,
            range_start,
            method: method.clone(),
        }),
    }

    let size = std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    if range_start >= size {
        let _ =
            stream.write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\n\r\n");
        return;
    }
    let header = format!(
        "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\n\
         Accept-Ranges: bytes\r\nContent-Length: {}\r\n\
         Content-Range: bytes {}-{}/{}\r\n\r\n",
        size - range_start,
        range_start,
        size - 1,
        size
    );
    if stream.write_all(header.as_bytes()).is_err() || method == "HEAD" {
        return;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return;
    };
    use std::io::Seek;
    if file.seek(std::io::SeekFrom::Start(range_start)).is_err() {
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
        if !recovered && sent >= STALL_AFTER {
            // 连接不关、也不再发一个字节：模拟真实断流（缓存吃完后由引擎看门狗报
            // Network）。恢复服务只影响**新连接**；这条已经断掉的连接保持挂住。
            std::thread::sleep(Duration::from_secs(120));
            return;
        }
        if stream.write_all(&buffer[..n]).is_err() {
            return;
        }
        sent = sent.saturating_add(n as u64);
    }
}

/// 生成带 faststart 的合成片（moov 在文件头，断流前已经能起播）。
fn faststart_clip(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("reconnect.mp4");
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=120:size=320x240:rate=25",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=120",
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
        .status()
        .expect("起 ffmpeg 失败（这条验收需要 ffmpeg 生成合成素材）");
    assert!(status.success(), "ffmpeg 生成合成素材失败");
    let size = std::fs::metadata(&path).expect("合成素材没有落盘").len();
    assert!(
        size > STALL_AFTER * 2,
        "合成素材只有 {size} 字节，不够“断流后还有内容可续播”"
    );
    path
}

/// 临时本地服务端 + 临时数据目录 + 真实 provider（令牌只在内存里）。
fn live_fixture(
    base_url: &str,
    clip_size: u64,
) -> (
    tempfile::TempDir,
    Player,
    tokio::runtime::Runtime,
    Arc<std::sync::Mutex<Vec<Message>>>,
) {
    init_test_backend();
    let dir = tempfile::tempdir().expect("临时目录");
    let server = ServerInfo {
        id: ServerId::new("srv-reconnect-acceptance"),
        kind: ServerKind::Jellyfin,
        name: "重连验收（私有本地服务）".to_owned(),
        base_url: base_url.to_owned(),
        version: None,
        // 给了 user_id 就不会为了取用户再打 /Users/Me；这个私有服务只负责流。
        user_id: Some("user-reconnect".to_owned()),
        auth: AuthState::Unauthorized,
        metadata_language: Language::undetermined(),
    };
    crate::env::open_credentials(crate::env::CredentialMode::Memory)
        .store
        .set(
            &format!("jellyfin/{}/token", server.id.as_str()),
            &nova_secrets::SecretString::new("test-token"),
        )
        .expect("写内存令牌");
    {
        let db = nova_storage::Database::open(dir.path().join("nova.db")).expect("建库");
        db.upsert_server(&server, 1).expect("写服务器");
        let item = MediaItem {
            parent_index_number: None,
            id: ItemId::new("item-1"),
            kind: MediaKind::Movie,
            title: "断流重连验收".to_owned(),
            sort_title: String::new(),
            original_title: None,
            year: None,
            overview: None,
            genres: Vec::new(),
            runtime: Some(Duration::from_secs(120)),
            parent_id: None,
            index_number: None,
            index_number_end: None,
            child_count: None,
            images: ImageSet::default(),
            user_data: UserData::default(),
            provider_ids: ProviderIds::default(),
            date_created: None,
        };
        let source = MediaSource {
            id: SourceId::new("src-1"),
            item_id: ItemId::new("item-1"),
            name: None,
            container: Some("mp4".to_owned()),
            size: Some(clip_size),
            bitrate: Some(1_200_000),
            runtime: Some(Duration::from_secs(120)),
            streams: Vec::new(),
        };
        db.upsert_items(&server.id, &[item], 2).expect("写条目");
        db.upsert_sources(&server.id, &[source])
            .expect("写播放入口");
    }
    let env = crate::env::Env {
        data_dir: dir.path().to_path_buf(),
        credentials: crate::env::CredentialMode::Memory,
    };
    let local = Arc::new(Local::open_with(&env, None).expect("打开本地状态"));
    let app = Rc::new(App::new_with(AppWindow::new().expect("窗口")));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let host = Rc::new(RefCell::new(Host::new(true)));
    let player = Player::new(app, local, runtime.handle().clone(), host);
    let posted = Arc::new(std::sync::Mutex::new(Vec::new()));
    (dir, player, runtime, posted)
}

#[test]
#[ignore = "需要真实 libmpv + GPU/EGL + ffmpeg；私有本地 HTTP 断流后由产品自己重连"]
fn live_disconnect_is_recovered_by_product_auto_reconnect() {
    let dir = tempfile::tempdir().expect("临时素材目录");
    let clip = faststart_clip(dir.path());
    let clip_size = std::fs::metadata(&clip).expect("素材元数据").len();
    let server = TestServer::start(clip);
    let (_data_dir, mut player, _runtime, posted) =
        live_fixture(&format!("http://{}", server.address), clip_size);

    // 真实引擎交给宿主（渲染上下文是 headless EGL；测试线程就是产品主线程的替身）。
    let (functions, _gl) = headless_gl::gl_functions();
    let mut engine = MpvEngine::new(
        EngineOptions::new()
            .audio_output("null")
            .block_for_target_time(false)
            .log_level("info"),
    )
    .expect("建引擎失败");
    engine.attach_gl(functions).expect("attach_gl 失败");
    {
        let mut host = player.host.borrow_mut();
        host.engine = Some(engine);
        host.player_active = true;
    }

    let post = post_to(&posted);
    player.begin("item-1", Some("src-1".to_owned()), None, &post);
    let request = match wait_for_open(&posted) {
        Ok(request) => request,
        Err(failure) => panic!("取播放直链失败：{failure:?}"),
    };
    assert_eq!(
        request.resume_at,
        Duration::ZERO,
        "首次起播必须从 0 开始（用例前提）"
    );
    player.on_open_ready(player.generation, Ok(request));

    // 1）先真正起播：首帧 + 位置推进，证明断流发生在“已经在播”之后。
    let started = Instant::now();
    let mut first_frame = false;
    let mut before_break = Duration::ZERO;
    let start_deadline = started + Duration::from_secs(30);
    while Instant::now() < start_deadline {
        player.tick();
        player.host.borrow_mut().before_rendering((1280, 720));
        first_frame |= player.saw_first_frame;
        before_break = player.session.position();
        if player.saw_first_frame
            && matches!(
                player.session.state(),
                SessionState::Playing | SessionState::Buffering
            )
            && before_break >= Duration::from_secs(2)
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    assert!(first_frame, "30 秒内没有起播（首帧未到）");
    assert!(
        before_break >= Duration::from_secs(2),
        "断流前没有真的播起来：{before_break:?}"
    );

    // 2）等产品自己把断流判成 Network（引擎网络看门狗，不手工注入错误）。
    let network_deadline = Instant::now() + Duration::from_secs(45);
    let mut network_seen = false;
    while Instant::now() < network_deadline {
        player.tick();
        player.host.borrow_mut().before_rendering((1280, 720));
        if player.session.error() == Some(&PlaybackError::Network) {
            network_seen = true;
            break;
        }
        assert_ne!(
            player.session.state(),
            SessionState::Ended,
            "缓存还没吃完就播到结尾，素材太短，用例前提不成立"
        );
        std::thread::sleep(Duration::from_millis(8));
    }
    assert!(
        network_seen,
        "45 秒内没有由真实断流触发 Network（产品自己的判定）"
    );
    let position_at_break = player.session.position();
    let frames_at_break = player.host.borrow().frames;
    let requests_at_break = server.requests();
    assert!(
        requests_at_break.iter().any(|request| !request.recovered),
        "断流阶段应该有流请求：{requests_at_break:?}"
    );
    assert!(
        position_at_break >= Duration::from_secs(2),
        "Network 时报的位置不合理：{position_at_break:?}"
    );
    assert!(frames_at_break > 0, "断流前一帧都没渲染");
    eprintln!(
        "断流：位置 {position_at_break:?}，帧 {frames_at_break}，请求 {} 条，用时 {:?}",
        requests_at_break.len(),
        started.elapsed()
    );

    // 3）恢复服务，**不手工 retry**：让产品自己的退避到点后重新 open。
    server.recover();
    let recover_deadline = Instant::now() + Duration::from_secs(45);
    let mut recovered = false;
    let mut opening_position = None;
    let mut final_position = position_at_break;
    let mut frames_after = frames_at_break;
    let mut last_state = player.session.state();
    while Instant::now() < recover_deadline {
        player.tick();
        player.host.borrow_mut().before_rendering((1280, 720));
        if player.session.state() != last_state {
            eprintln!(
                "状态 {:?} → {:?}（位置 {:?}，auto_retry={}，retry_at={:?}，请求 {}）",
                last_state,
                player.session.state(),
                player.session.position(),
                player.auto_retry,
                player.retry_at,
                server.requests().len()
            );
            last_state = player.session.state();
        }
        let recovered_requests = server.recovered_requests();
        if !recovered && !recovered_requests.is_empty() {
            recovered = true;
        }
        // 恢复服务之后没有手工 retry：观察到的任何 Opening 都来自产品自己的
        // 自动重连。重连请求可能比状态晚几毫秒才出现在私有服务上，所以位置在
        // “看到新请求”之前就记下来。
        if opening_position.is_none() && player.session.state() == SessionState::Opening {
            opening_position = Some(player.session.position());
        }
        if recovered {
            final_position = player.session.position();
            frames_after = player.host.borrow().frames;
            if final_position >= position_at_break + Duration::from_secs(2)
                && frames_after >= frames_at_break + 5
            {
                break;
            }
        }
        if player.session.state() == SessionState::Failed && player.retry_at.is_none() {
            panic!(
                "自动重连排期消失了：auto_retry={} error={:?}",
                player.auto_retry,
                player.session.error()
            );
        }
        std::thread::sleep(Duration::from_millis(8));
    }

    assert!(
        recovered,
        "恢复服务后产品自己的自动重连没有发出新请求（auto_retry={} retry_at={:?}）",
        player.auto_retry, player.retry_at
    );
    let opening_position = opening_position.expect("没有观察到重连后的 Opening");
    assert!(
        opening_position + Duration::from_secs(1) >= position_at_break,
        "重连把会话位置退回去了：断流时 {position_at_break:?}，重开时 {opening_position:?}"
    );
    assert!(
        final_position >= position_at_break + Duration::from_secs(2),
        "恢复后位置没有继续推进：断流时 {position_at_break:?}，现在 {final_position:?}"
    );
    assert!(
        frames_after >= frames_at_break + 5,
        "恢复后没有继续出帧：断流时 {frames_at_break} 帧，现在 {frames_after} 帧"
    );

    let recovered_requests = server.recovered_requests();
    let ranges: Vec<(String, u64)> = recovered_requests
        .iter()
        .map(|request| (request.method.clone(), request.range_start))
        .collect();
    eprintln!(
        "恢复：重开位置 {opening_position:?}，现在 {final_position:?}，帧 {frames_at_break}→{frames_after}，\
         新请求 {ranges:?}（断流后累计 {} 条）",
        server.requests().len()
    );
    // 新请求必须比断流阶段多：产品自己重新 open 了流（不是只在旧连接上等）。
    assert!(
        server.requests().len() > requests_at_break.len(),
        "恢复后没有新的流请求：断流时 {} 条，现在 {} 条",
        requests_at_break.len(),
        server.requests().len()
    );
    assert_eq!(player.session.error(), None, "重连成功后会话不应还挂着错误");

    // 收尾：按产品路径离开播放页（触发一次 Exit；私有服务会回 404，不影响断言）。
    let _ = player.exit(Duration::ZERO);
    drop(player);
}
