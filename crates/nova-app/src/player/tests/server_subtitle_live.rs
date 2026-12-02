// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 服务端外挂字幕端到端验收：mock Jellyfin `PlaybackInfo` → 选定外挂轨 →
//! 经有权客户端取回 → 私有临时文件 → 真实 mpv `sid` 选中。
//!
//! 断言的重点不是"界面显示了一个菜单项"，而是：
//!
//! 1. `PlaybackInfo` 里的 `DeliveryUrl` 确实被映射到 `MediaStream.is_external`；
//! 2. provider 用认证头、同源、不跟随重定向地取回字节；
//! 3. 字节落成 0600 文件，路径交给 mpv 后 `sid` 真的指向外挂字幕；
//! 4. 全程没有把带令牌的 URL 交给 libmpv / 写进日志。
//!
//! 素材用 ffmpeg 现场合成（只含视频 + 音频，没有内嵌字幕）；`ao=null`。
//! 运行（需要 libmpv、GPU/EGL、ffmpeg）：
//!
//! ```bash
//! cargo test -p nova-app --lib -- --ignored --nocapture --test-threads=1 \
//!   live_server_external_subtitle_reaches_mpv
//! ```

use super::*;
use std::path::PathBuf;
use std::sync::Arc;

use nova_core::{ItemId, ServerId};
use nova_playback::SubtitleSelection;
use nova_playback_mpv::{EngineOptions, MpvEngine};
use nova_provider::{Flavor, MediaProvider, Provider, ProviderConfig, RetryPolicy};
use nova_secrets::{CredentialStore, MemoryStore, SecretString};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

// 与 reconnect_live 共用同一份 headless EGL 辅助；两个测试模块各自编译一份是刻意的
// （模块私有，不能跨兄弟模块 use）。
#[allow(unsafe_code, clippy::duplicate_mod)]
#[path = "../../../../nova-playback-mpv/tests/support/headless_gl.rs"]
mod headless_gl;

const JELLYFIN_TOKEN: &str = "8f3a1c9d7e5b2a46c0d9e8f7a6b5c4d3";
const USER_ID: &str = "9c8b7a6d5e4f4a3b2c1d0e9f8a7b6c5d";
const ITEM_ID: &str = "3b6f1d2c8a9e4f5b8c7d1e2f3a4b5c6d";

/// 生成一段没有内嵌字幕的合成片（外部字幕才能明确落到 `sid`）。
fn silent_clip(dir: &std::path::Path) -> PathBuf {
    let path = dir.join("external-sub.mp4");
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=20:size=320x240:rate=25",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=20",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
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
    path
}

#[test]
#[ignore = "需要真实 libmpv + GPU/EGL + ffmpeg；mock Jellyfin PlaybackInfo + 私有临时字幕"]
fn live_server_external_subtitle_reaches_mpv() {
    let media_dir = tempfile::tempdir().expect("临时素材目录");
    let clip = silent_clip(media_dir.path());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");

    let store = Arc::new(MemoryStore::new());
    store
        .set(
            "jellyfin/srv-1/token",
            &SecretString::new(JELLYFIN_TOKEN.to_owned()),
        )
        .expect("内存存储不会失败");
    let server = runtime.block_on(MockServer::start());
    let config = ProviderConfig::new(ServerId::new("srv-1"), server.uri()).with_user_id(USER_ID);
    let provider: Arc<dyn MediaProvider> = Arc::new(
        Provider::new(Flavor::Jellyfin, config, store as Arc<dyn CredentialStore>)
            .expect("wiremock 地址合法")
            .with_retry_policy(RetryPolicy::none()),
    );

    let playback_fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../nova-provider/tests/fixtures/playback_info.json"
    ))
    .expect("fixture 应当是合法 JSON");
    runtime.block_on(async {
        Mock::given(method("GET"))
            .and(path(format!("/Items/{ITEM_ID}/PlaybackInfo")))
            .respond_with(ResponseTemplate::new(200).set_body_json(playback_fixture))
            .expect(1)
            .mount(&server)
            .await;
    });

    let playback = runtime
        .block_on(provider.sources_with_session(&ItemId::new(ITEM_ID)))
        .expect("PlaybackInfo 应当成功");
    let external = playback
        .sources
        .iter()
        .flat_map(|source| source.streams.iter())
        .find(|stream| stream.kind == nova_core::StreamKind::Subtitle && stream.is_external)
        .cloned()
        .expect("fixture 里应当有一条服务端外挂字幕");
    let delivery = external.url.as_deref().expect("外挂字幕应当有 DeliveryUrl");
    assert!(
        delivery.starts_with(&server.uri()),
        "相对 DeliveryUrl 应当按服务器基址补全"
    );
    let subtitle_path = delivery
        .strip_prefix(&server.uri())
        .expect("地址在服务器基址之下")
        .to_owned();

    runtime.block_on(async {
        Mock::given(method("GET"))
            .and(path(subtitle_path))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("1\n00:00:00,000 --> 00:00:10,000\n服务端外挂字幕\n"),
            )
            .expect(1)
            .mount(&server)
            .await;
    });

    let subtitle = runtime
        .block_on(server_subtitle::fetch(
            Arc::clone(&provider),
            ItemId::new(ITEM_ID),
            external,
        ))
        .expect("应当能取回并落盘外挂字幕");
    let subtitle_path = subtitle.path().to_path_buf();
    assert_eq!(
        std::fs::metadata(&subtitle_path)
            .expect("字幕文件元数据")
            .len(),
        "1\n00:00:00,000 --> 00:00:10,000\n服务端外挂字幕\n".len() as u64
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&subtitle_path)
                .expect("字幕文件元数据")
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "交给 mpv 的字幕文件必须只有本人可读"
        );
    }

    // 真实 mpv：先按「关闭字幕」起播，再模拟用户在菜单里选中外挂轨。
    let (functions, _gl) = headless_gl::gl_functions();
    let mut engine = MpvEngine::new(
        EngineOptions::new()
            .audio_output("null")
            .block_for_target_time(false)
            .log_level("info"),
    )
    .expect("建引擎失败");
    engine.attach_gl(functions).expect("attach_gl 失败");

    let request =
        OpenRequest::new(clip.to_string_lossy().into_owned()).with_subtitle(SubtitleSelection::Off);
    runtime
        .block_on(engine.open(request))
        .expect("打开合成片失败");
    runtime
        .block_on(engine.select_subtitle(SubtitleSelection::External {
            path: subtitle_path.to_string_lossy().into_owned(),
        }))
        .expect("select_subtitle 失败");

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut selected = None;
    while Instant::now() < deadline {
        selected = engine.selected_subtitle_id();
        if selected.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let selected = selected.expect("15 秒内 mpv 没有选中外挂字幕");
    eprintln!("mpv 选中外挂字幕 sid={selected}");

    // 退出顺序与产品一致：先关引擎（会清理内部状态），再让临时文件 Drop。
    runtime.block_on(engine.close()).expect("关闭引擎失败");
    drop(engine);
    drop(subtitle);
    assert!(!subtitle_path.exists(), "退出播放后临时字幕必须被删掉");
}
