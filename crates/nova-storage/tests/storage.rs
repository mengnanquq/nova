// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! `nova-storage` 的集成测试：只走公开 API（损坏数据的构造例外，直接用 rusqlite 改文件）。

use std::time::{Duration, Instant};

use nova_core::{
    AuthState, ImageSet, ItemId, Language, MediaItem, MediaKind, MediaSource, MediaStream,
    ProviderIds, ServerId, ServerInfo, ServerKind, SubtitleMode, UserPreferences,
};
use nova_storage::{CachedImage, Database, StorageError, SyncState};
use rusqlite::Connection;

const SERVER: &str = "server-1";

fn server_id() -> ServerId {
    ServerId::new(SERVER)
}

fn server_info() -> ServerInfo {
    ServerInfo {
        id: server_id(),
        kind: ServerKind::Jellyfin,
        name: "Home".into(),
        base_url: "https://media.example.com:8926".into(),
        version: Some("10.9.0".into()),
        user_id: Some("user-1".into()),
        auth: AuthState::Authorized {
            user_name: "alice".into(),
            credential_key: "nova/jellyfin/server-1/token".into(),
        },
        metadata_language: Language::new("zh-CN"),
    }
}

fn item(id: &str, kind: MediaKind, parent: Option<&str>, index: Option<u32>) -> MediaItem {
    MediaItem {
        parent_index_number: None,
        id: ItemId::new(id),
        kind,
        title: format!("Title {id}"),
        sort_title: format!("title {id}"),
        original_title: None,
        year: Some(2024),
        overview: Some("简介".into()),
        genres: vec!["剧情".into()],
        runtime: Some(Duration::from_secs(3600)),
        parent_id: parent.map(ItemId::new),
        index_number: index,
        index_number_end: None,
        child_count: None,
        images: ImageSet {
            poster: Some("https://media.example.com/Items/x/Images/Primary".into()),
            ..ImageSet::default()
        },
        user_data: Default::default(),
        provider_ids: ProviderIds::default(),
        date_created: None,
    }
}

fn movie(id: &str, resume: Duration, played: bool) -> MediaItem {
    let mut entry = item(id, MediaKind::Movie, None, None);
    entry.user_data.resume_position = resume;
    entry.user_data.played = played;
    entry
}

fn source(item_id: &str, source_id: &str) -> MediaSource {
    MediaSource {
        id: nova_core::SourceId::new(source_id),
        item_id: ItemId::new(item_id),
        name: Some("BluRay 2160p".into()),
        container: Some("mkv".into()),
        size: Some(42 * 1024 * 1024 * 1024),
        bitrate: Some(60_000_000),
        runtime: Some(std::time::Duration::from_secs(7245)),
        streams: vec![MediaStream::subtitle(2, "pgs", Language::new("zh-Hans"))],
    }
}

// ---------------------------------------------------------------------------
// 服务器
// ---------------------------------------------------------------------------

#[test]
fn server_crud_roundtrip_and_timestamps() {
    let db = Database::open_in_memory().expect("内存库");
    assert!(db.servers().expect("列表").is_empty());
    assert!(db.server(&server_id()).expect("查询").is_none());

    db.upsert_server(&server_info(), 100).expect("写入");
    let stored = db.server(&server_id()).expect("查询").expect("存在");
    assert_eq!(stored.info, server_info());
    assert_eq!(stored.created_at, 100);
    assert_eq!(stored.last_seen_at, 100);

    // 再次写入：元数据更新，created_at 不变，last_seen_at 前进。
    let mut updated = server_info();
    updated.name = "客厅".into();
    db.upsert_server(&updated, 200).expect("更新");
    let stored = db.server(&server_id()).expect("查询").expect("存在");
    assert_eq!(stored.info.name, "客厅");
    assert_eq!(stored.created_at, 100);
    assert_eq!(stored.last_seen_at, 200);

    // 只刷新时间。
    assert!(db.touch_server(&server_id(), 300).expect("touch"));
    assert_eq!(db.servers().expect("列表")[0].last_seen_at, 300);
    assert!(!db.touch_server(&ServerId::new("nope"), 300).expect("touch"));

    // 不同认证状态也能往返。
    let mut expired = server_info();
    expired.auth = AuthState::Expired {
        user_name: "alice".into(),
    };
    db.upsert_server(&expired, 400).expect("更新");
    assert_eq!(
        db.server(&server_id())
            .expect("查询")
            .expect("存在")
            .info
            .auth,
        AuthState::Expired {
            user_name: "alice".into()
        }
    );

    assert!(db.remove_server(&server_id()).expect("删除"));
    assert!(db.server(&server_id()).expect("查询").is_none());
    assert!(!db.remove_server(&server_id()).expect("重复删除"));
}

// ---------------------------------------------------------------------------
// 条目
// ---------------------------------------------------------------------------

#[test]
fn upsert_items_is_idempotent() {
    let db = Database::open_in_memory().expect("内存库");
    db.upsert_server(&server_info(), 1).expect("服务器");

    let entries = vec![
        movie("a", Duration::ZERO, false),
        movie("b", Duration::ZERO, false),
    ];
    db.upsert_items(&server_id(), &entries, 10).expect("写入");
    db.upsert_items(&server_id(), &entries, 20)
        .expect("重复写入");
    assert_eq!(db.item_count(&server_id()).expect("计数"), 2);

    // 内容更新走覆盖。
    let mut changed = entries.clone();
    changed[0].title = "改过的标题".into();
    db.upsert_items(&server_id(), &changed, 30).expect("更新");
    assert_eq!(db.item_count(&server_id()).expect("计数"), 2);
    assert_eq!(
        db.item(&server_id(), &ItemId::new("a"))
            .expect("查询")
            .expect("存在")
            .title,
        "改过的标题"
    );

    // 空切片是合法空操作。
    db.upsert_items(&server_id(), &[], 40).expect("空写入");
    assert_eq!(db.item_count(&server_id()).expect("计数"), 2);
}

#[test]
fn children_are_sorted_by_index_number_with_missing_last() {
    let db = Database::open_in_memory().expect("内存库");
    db.upsert_server(&server_info(), 1).expect("服务器");

    let series = item("series", MediaKind::Series, None, None);
    let season = item("season-1", MediaKind::Season, Some("series"), Some(1));
    let episodes = vec![
        item("ep-3", MediaKind::Episode, Some("season-1"), Some(3)),
        item("ep-1", MediaKind::Episode, Some("season-1"), Some(1)),
        item("ep-extra", MediaKind::Episode, Some("season-1"), None),
        item("ep-2", MediaKind::Episode, Some("season-1"), Some(2)),
        // 别的季不应混进来。
        item("ep-other", MediaKind::Episode, Some("season-2"), Some(1)),
    ];
    let mut all = vec![series, season];
    all.extend(episodes);
    db.upsert_items(&server_id(), &all, 1).expect("写入");

    let ids = |items: Vec<MediaItem>| -> Vec<String> {
        items
            .into_iter()
            .map(|entry| entry.id.as_str().to_owned())
            .collect()
    };

    assert_eq!(
        ids(db
            .children(&server_id(), Some(&ItemId::new("season-1")))
            .expect("子项")),
        vec!["ep-1", "ep-2", "ep-3", "ep-extra"]
    );
    // 顶层：只有父项为空的条目。
    assert_eq!(
        ids(db.children(&server_id(), None).expect("顶层")),
        vec!["series"]
    );
    // 季的子项按季号排。
    assert_eq!(
        ids(db
            .children(&server_id(), Some(&ItemId::new("series")))
            .expect("子项")),
        vec!["season-1"]
    );
    // 不存在的父项：空列表，不报错。
    assert!(
        db.children(&server_id(), Some(&ItemId::new("ghost")))
            .expect("子项")
            .is_empty()
    );
}

#[test]
fn continue_watching_matches_is_in_progress_semantics() {
    let db = Database::open_in_memory().expect("内存库");
    db.upsert_server(&server_info(), 1).expect("服务器");

    let runtime = Duration::from_secs(3600);
    let cases = vec![
        movie("fresh", Duration::ZERO, false),
        movie("short", Duration::from_secs(10), false),
        movie("resumed", Duration::from_secs(600), false),
        movie("finished", Duration::from_secs(3500), false),
        movie("watched", Duration::from_secs(600), true),
        // 进度超过总时长：比例被 clamp 到 1.0，因此不算"继续观看"。
        movie("overdue", Duration::from_secs(7200), false),
    ];
    for entry in &cases {
        assert_eq!(entry.runtime, Some(runtime));
    }
    db.upsert_items(&server_id(), &cases, 1).expect("写入");

    let got: Vec<String> = db
        .continue_watching(&server_id(), 30)
        .expect("继续观看")
        .into_iter()
        .map(|entry| entry.id.into_inner())
        .collect();
    assert_eq!(got, vec!["resumed"]);

    let got_600: Vec<String> = db
        .continue_watching(&server_id(), 600)
        .expect("继续观看")
        .into_iter()
        .map(|entry| entry.id.into_inner())
        .collect();
    assert_eq!(got_600, vec!["resumed"]);

    // 与 core 的判定逐条对齐。
    for entry in &cases {
        assert_eq!(
            got.iter().any(|id| id == entry.id.as_str()),
            entry.is_in_progress(30),
            "条目 {} 阈值 30",
            entry.id
        );
        assert_eq!(
            got_600.iter().any(|id| id == entry.id.as_str()),
            entry.is_in_progress(600),
            "条目 {} 阈值 600",
            entry.id
        );
    }
}

/// 「继续观看」按服务端 Resume 的顺序（`resume_rank`）排；整库同步之后顺序不变。
///
/// 修复前这一行按 `last_played_date` 分块排序：列表接口把这个字段冲成 null 之后
/// 顺序退化成标题序；而「有日期 / 没日期」两块之间还会倒挂。
#[test]
fn continue_watching_follows_the_server_resume_order_across_a_full_sync() {
    let db = Database::open_in_memory().expect("内存库");
    db.upsert_server(&server_info(), 1).expect("服务器");

    // 标题顺序（AAA, ZZZ）与服务端顺序（zzz 最近播放在前）故意相反。
    let mut aaa = movie("aaa", Duration::from_secs(600), false);
    aaa.title = "AAA".into();
    aaa.sort_title = "AAA".into();
    let mut zzz = movie("zzz", Duration::from_secs(600), false);
    zzz.title = "ZZZ".into();
    zzz.sort_title = "ZZZ".into();
    db.upsert_items(&server_id(), &[aaa, zzz], 10)
        .expect("写入");

    // 服务端 Resume：zzz 在前，aaa 在后。
    db.set_resume_order(&server_id(), &[ItemId::new("zzz"), ItemId::new("aaa")])
        .expect("写顺序");

    let ids = |items: Vec<MediaItem>| -> Vec<String> {
        items
            .into_iter()
            .map(|entry| entry.id.into_inner())
            .collect()
    };
    assert_eq!(
        ids(db.continue_watching(&server_id(), 30).expect("继续观看")),
        vec!["zzz", "aaa"],
        "服务端顺序优先于标题 / 本地写库时间"
    );

    // 整库同步：同一批写入、列表响应没有 LastPlayedDate。
    let mut aaa_list = movie("aaa", Duration::from_secs(600), false);
    aaa_list.title = "AAA".into();
    aaa_list.sort_title = "AAA".into();
    let mut zzz_list = movie("zzz", Duration::from_secs(600), false);
    zzz_list.title = "ZZZ".into();
    zzz_list.sort_title = "ZZZ".into();
    db.upsert_items(&server_id(), &[aaa_list, zzz_list], 100)
        .expect("整库同步");
    assert_eq!(
        ids(db.continue_watching(&server_id(), 30).expect("继续观看")),
        vec!["zzz", "aaa"],
        "整库同步不能把服务端顺序冲掉"
    );
}

/// 服务端不给 `LastPlayedDate` 时（真机：Emby 的列表接口就是不给），
/// 「继续观看」保持 v6 之前的顺序，**不能**退化成字母序。
#[test]
fn continue_watching_without_played_dates_keeps_the_legacy_order() {
    let db = Database::open_in_memory().expect("内存库");
    db.upsert_server(&server_info(), 1).expect("服务器");
    // 标题顺序（AAA, ZZZ）与写库顺序（aaa 先写、zzz 后写）相反。
    let mut aaa = movie("aaa", Duration::from_secs(600), false);
    aaa.title = "AAA".into();
    aaa.sort_title = "AAA".into();
    let mut zzz = movie("zzz", Duration::from_secs(600), false);
    zzz.title = "ZZZ".into();
    zzz.sort_title = "ZZZ".into();
    db.upsert_items(&server_id(), &[aaa], 10).expect("写入");
    db.upsert_items(&server_id(), &[zzz], 20).expect("写入");
    let ids: Vec<String> = db
        .continue_watching(&server_id(), 30)
        .expect("继续观看")
        .into_iter()
        .map(|entry| entry.id.into_inner())
        .collect();
    assert_eq!(ids, vec!["zzz", "aaa"], "没有播放时间 → 保持原来的倒序");
}

// ---------------------------------------------------------------------------
// 资源 + 级联删除
// ---------------------------------------------------------------------------

#[test]
fn sources_roundtrip_and_cascade_delete() {
    let db = Database::open_in_memory().expect("内存库");
    db.upsert_server(&server_info(), 1).expect("服务器");
    db.upsert_items(&server_id(), &[movie("a", Duration::ZERO, false)], 1)
        .expect("条目");

    let sources = vec![source("a", "s1"), source("a", "s2")];
    db.upsert_sources(&server_id(), &sources).expect("写入");
    db.upsert_sources(&server_id(), &sources).expect("重复写入");
    assert_eq!(db.source_count(&server_id()).expect("计数"), 2);

    let back = db.sources(&server_id(), &ItemId::new("a")).expect("读取");
    assert_eq!(back, sources);

    // 删服务器 → items / sources 全部级联删除。
    assert!(db.remove_server(&server_id()).expect("删除服务器"));
    assert_eq!(db.item_count(&server_id()).expect("计数"), 0);
    assert_eq!(db.source_count(&server_id()).expect("计数"), 0);
    assert!(
        db.sources(&server_id(), &ItemId::new("a"))
            .expect("读取")
            .is_empty()
    );

    // 外键真的开着：写资源前必须有条目。
    let written = db.upsert_sources(&server_id(), &[source("ghost", "s1")]);
    assert!(written.is_err(), "缺父条目时外键应拒绝写入");
}

#[test]
fn sync_state_roundtrip() {
    let db = Database::open_in_memory().expect("内存库");
    db.upsert_server(&server_info(), 1).expect("服务器");

    assert!(
        db.sync_state(&server_id(), "lib-1")
            .expect("查询")
            .is_none()
    );
    let state = SyncState {
        server_id: server_id(),
        library_id: "lib-1".into(),
        last_sync_at: 1000,
        cursor: Some("cursor-abc".into()),
    };
    db.set_sync_state(&state).expect("写入");
    assert_eq!(
        db.sync_state(&server_id(), "lib-1").expect("查询"),
        Some(state.clone())
    );

    let updated = SyncState {
        last_sync_at: 2000,
        cursor: None,
        ..state.clone()
    };
    db.set_sync_state(&updated).expect("更新");
    assert_eq!(
        db.sync_state(&server_id(), "lib-1").expect("查询"),
        Some(updated)
    );

    // 服务器删掉后同步状态跟着走。
    db.remove_server(&server_id()).expect("删除");
    assert!(
        db.sync_state(&server_id(), "lib-1")
            .expect("查询")
            .is_none()
    );
}

// ---------------------------------------------------------------------------
// 偏好
// ---------------------------------------------------------------------------

#[test]
fn preferences_default_then_roundtrip_with_durations() {
    let db = Database::open_in_memory().expect("内存库");

    // 没有记录时返回默认值。
    assert_eq!(
        db.preferences().expect("默认偏好"),
        UserPreferences::default()
    );

    let prefs = UserPreferences {
        subtitle_languages: vec![Language::new("ja"), Language::new("zh-Hant")],
        subtitle_mode: SubtitleMode::ForeignAudioOnly,
        allow_hearing_impaired: true,
        audio_languages: vec![Language::new("ja")],
        prefer_surround_audio: false,
        // `Theme` 目前没有从 nova-core 重新导出，这里只能用默认值（见最终报告）。
        theme: Default::default(),
        start_fullscreen: true,
        // 带纳秒的 Duration 也必须完整往返。
        resume_min_position: Duration::new(45, 250_000_000),
        finished_threshold: Duration::new(120, 999_999_999),
        progress_report_interval: Duration::new(7, 1),
        scrape_enabled: true,
        // 「上次使用的服务器」也走同一条 prefs JSON，必须完整往返。
        active_server_id: Some("srv-1".to_owned()),
    };
    db.set_preferences(&prefs).expect("写入");
    assert_eq!(db.preferences().expect("读取"), prefs);
    assert_eq!(
        db.preferences().expect("读取").resume_min_position,
        Duration::new(45, 250_000_000)
    );

    // 覆盖写：仍是默认值。
    db.set_preferences(&UserPreferences::default())
        .expect("覆盖");
    assert_eq!(db.preferences().expect("读取"), UserPreferences::default());
}

/// 两个线程各持**一个连接**，交替改写同一条 prefs JSON 里的**不同字段**：
/// 设置页的刮削开关在后台线程、登录 / 切服务器在 UI 线程。
///
/// 旧写法（`preferences()` 读、`set_preferences()` 写，两语句各拿一次锁）下两个写者
/// 会读到同一份旧值，后提交的一方把先提交的字段整条盖掉；被盖掉的若是用户刚拨的开关，
/// 用户直接看得见。`update_preferences` 把读-改-写放进一个 `BEGIN IMMEDIATE` 事务后，
/// 两个字段都必须等于各自最后一次写入的值。
///
/// 两边的 `Barrier` 只是把每轮的「读 → 写」对到同一时刻，让竞争窗口重叠；没有它，
/// 事务很短，旧写法也可能连续跑完 200 轮看不出问题。
#[test]
fn concurrent_preference_field_writes_do_not_lose_each_other() {
    use std::sync::{Arc, Barrier};

    const ROUNDS: usize = 200;

    let dir = tempfile::tempdir().expect("临时目录");
    let path = dir.path().join("nova.db");
    // 先单独建库跑完迁移：两个线程同时对着一个空文件启动会抡迁移锁。
    drop(Database::open(&path).expect("建库"));

    let barrier = Arc::new(Barrier::new(2));
    let scrape_db = Database::open(&path).expect("连接 A");
    let server_db = Database::open(&path).expect("连接 B");

    let scrape_barrier = Arc::clone(&barrier);
    let scrape = std::thread::spawn(move || {
        // 不在线程里 panic：那边还卡在 `Barrier` 上，会在失败时额外挂住另一个线程。
        // 每轮返回的整条偏好都记下来，等两边 join 完再断言。
        let mut seen = Vec::with_capacity(ROUNDS);
        for _ in 0..ROUNDS {
            scrape_barrier.wait();
            seen.push(
                scrape_db
                    .update_preferences(|prefs| prefs.scrape_enabled = !prefs.scrape_enabled)
                    .map(|prefs| prefs.scrape_enabled),
            );
            scrape_barrier.wait();
        }
        seen
    });

    let server_barrier = Arc::clone(&barrier);
    let server = std::thread::spawn(move || {
        let mut written = Vec::with_capacity(ROUNDS);
        for round in 0..ROUNDS {
            let id = format!("srv-{round}");
            server_barrier.wait();
            written.push(
                server_db
                    .update_preferences(|prefs| prefs.active_server_id = Some(id))
                    .map(|prefs| prefs.active_server_id),
            );
            server_barrier.wait();
        }
        written
    });

    let scrape = scrape.join().expect("线程 A 未 panic");
    let server = server.join().expect("线程 B 未 panic");

    // 翻转必须一轮一轮接上：本轮读到的是上一轮写进去的值（默认 false，第 0 轮变 true）。
    for (round, seen) in scrape.iter().enumerate() {
        assert_eq!(
            *seen.as_ref().expect("写刮削开关"),
            round % 2 == 0,
            "第 {round} 轮的翻转没接上上一轮（读到的是被并发写盖旧的偏好）"
        );
    }
    let last_server = format!("srv-{}", ROUNDS - 1);
    let server_last = server.last().expect("至少跑一轮");
    assert_eq!(
        server_last.as_ref().expect("写当前服务器").as_deref(),
        Some(last_server.as_str())
    );

    // 两边的最后一次写入都必须在库里：任何一方的改动被另一方盖掉都会在这里露出来。
    let prefs = Database::open(&path)
        .expect("读回")
        .preferences()
        .expect("读偏好");
    assert_eq!(
        prefs.scrape_enabled,
        *scrape
            .last()
            .expect("至少跑一轮")
            .as_ref()
            .expect("写刮削开关"),
        "刮削开关被并发的服务器写入覆盖了"
    );
    assert_eq!(
        prefs.active_server_id.as_deref(),
        Some(last_server.as_str()),
        "当前服务器被并发的刮削写入覆盖了"
    );
}

// ---------------------------------------------------------------------------
// 图片缓存
// ---------------------------------------------------------------------------

#[test]
fn image_cache_lru_eviction() {
    let db = Database::open_in_memory().expect("内存库");
    db.record_image("hash-old", "images/old.jpg", 10)
        .expect("记录");
    db.record_image("hash-mid", "images/mid.jpg", 10)
        .expect("记录");
    db.record_image("hash-new", "images/new.jpg", 10)
        .expect("记录");
    assert_eq!(db.image_cache_bytes().expect("字节数"), 30);

    // 显式指定使用顺序：old 最久未用。
    assert!(db.touch_image("hash-old", 100).expect("touch"));
    assert!(db.touch_image("hash-mid", 200).expect("touch"));
    assert!(db.touch_image("hash-new", 300).expect("touch"));
    assert!(!db.touch_image("hash-missing", 400).expect("touch"));

    // 预算只够两条：淘汰最久未使用的 old。
    let evicted = db.evict_images_to_budget(20).expect("淘汰");
    assert_eq!(evicted, vec!["images/old.jpg".to_owned()]);
    assert_eq!(db.image_cache_bytes().expect("字节数"), 20);
    assert!(db.cached_image("hash-old").expect("查询").is_none());
    let mid: CachedImage = db
        .cached_image("hash-mid")
        .expect("查询")
        .expect("仍在缓存里");
    assert_eq!(mid.rel_path, "images/mid.jpg");
    assert_eq!(mid.bytes, 10);
    assert_eq!(mid.last_used, 200);

    // 已经达标：不再淘汰。
    assert!(db.evict_images_to_budget(20).expect("淘汰").is_empty());

    // 预算 0：全部淘汰，顺序为 LRU（mid 在 new 之前）。
    assert_eq!(
        db.evict_images_to_budget(0).expect("淘汰"),
        vec!["images/mid.jpg".to_owned(), "images/new.jpg".to_owned()]
    );
    assert_eq!(db.image_cache_bytes().expect("字节数"), 0);

    // 重新记录同一张图只更新，不产生第二行。
    db.record_image("hash-a", "images/a.jpg", 5).expect("记录");
    db.record_image("hash-a", "images/a2.jpg", 7).expect("重记");
    assert_eq!(db.image_cache_bytes().expect("字节数"), 7);
    assert_eq!(
        db.cached_image("hash-a")
            .expect("查询")
            .expect("存在")
            .rel_path,
        "images/a2.jpg"
    );
}

// ---------------------------------------------------------------------------
// 迁移与损坏文件
// ---------------------------------------------------------------------------

#[test]
fn migration_is_idempotent_across_opens() {
    let dir = tempfile::tempdir().expect("临时目录");
    let path = dir.path().join("nova.db");

    for _ in 0..3 {
        let db = Database::open(&path).expect("打开");
        assert_eq!(db.schema_version().expect("版本"), 8);
        db.upsert_server(&server_info(), 1).expect("写入");
    }

    // 直接看文件里的 user_version。
    let conn = Connection::open(&path).expect("原始连接");
    let version: i64 = conn
        .pragma_query_one(None, "user_version")
        .expect("读取版本");
    assert_eq!(version, 8);

    // 文件库必须走 WAL。
    let journal: String = conn
        .pragma_query_one(None, "journal_mode")
        .expect("读取日志模式");
    assert_eq!(journal.to_ascii_lowercase(), "wal");
}

#[test]
fn schema_newer_than_supported_is_rejected() {
    let dir = tempfile::tempdir().expect("临时目录");
    let path = dir.path().join("nova.db");
    drop(Database::open(&path).expect("打开"));
    {
        let conn = Connection::open(&path).expect("原始连接");
        conn.pragma_update(None, "user_version", 99_i64)
            .expect("写入高版本号");
    }

    let error = Database::open(&path).expect_err("高版本应拒绝");
    assert!(
        matches!(
            error,
            StorageError::SchemaTooNew {
                found: 99,
                supported: 8
            }
        ),
        "错误的变体：{error:?}"
    );
}

#[test]
fn migration_failure_rolls_back() {
    let dir = tempfile::tempdir().expect("临时目录");
    let path = dir.path().join("nova.db");

    // 造一个"用户手上有旧结构、user_version 还是 0"的库：v1 迁移里的 items 会冲突。
    {
        let conn = Connection::open(&path).expect("原始连接");
        conn.execute_batch("CREATE TABLE items (whatever TEXT) STRICT;")
            .expect("预置冲突表");
    }

    let error = Database::open(&path).expect_err("迁移应失败");
    assert!(
        matches!(error, StorageError::Migrate { from: 0, to: 8, .. }),
        "错误的变体：{error:?}"
    );

    // 回滚：版本没前进，迁移里先建出来的 servers 表也不该留下。
    let conn = Connection::open(&path).expect("原始连接");
    let version: i64 = conn
        .pragma_query_one(None, "user_version")
        .expect("读取版本");
    assert_eq!(version, 0);
    let leftovers: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'servers'",
            [],
            |row| row.get(0),
        )
        .expect("统计");
    assert_eq!(leftovers, 0);
}

#[test]
fn opening_non_sqlite_file_reports_clear_error() {
    let dir = tempfile::tempdir().expect("临时目录");
    let path = dir.path().join("notes.txt");
    std::fs::write(&path, b"this is definitely not a sqlite database\n").expect("写文件");

    let error = Database::open(&path).expect_err("应报错而不是 panic");
    match &error {
        StorageError::Open { path: reported, .. } => {
            assert_eq!(reported, &path.display().to_string());
        }
        other => panic!("期望 Open 变体，实际是 {other:?}"),
    }
    assert!(error.to_string().contains("打开 SQLite 数据库失败"));
}

#[test]
fn opening_truncated_database_reports_clear_error() {
    let dir = tempfile::tempdir().expect("临时目录");
    let path = dir.path().join("nova.db");
    {
        let db = Database::open(&path).expect("打开");
        db.upsert_server(&server_info(), 1).expect("服务器");
        let entries: Vec<MediaItem> = (0..300)
            .map(|index| movie(&format!("m{index}"), Duration::from_secs(60), false))
            .collect();
        db.upsert_items(&server_id(), &entries, 1).expect("写入");
    }

    let bytes = std::fs::read(&path).expect("读文件");
    assert!(bytes.len() > 8192);
    std::fs::write(&path, &bytes[..1000]).expect("截断");

    let error = Database::open(&path).expect_err("截断的库应报错");
    assert!(
        matches!(error, StorageError::Open { .. }),
        "错误的变体：{error:?}"
    );
}

#[test]
fn corrupt_payload_is_reported_not_skipped() {
    let dir = tempfile::tempdir().expect("临时目录");
    let path = dir.path().join("nova.db");
    {
        let db = Database::open(&path).expect("打开");
        db.upsert_server(&server_info(), 1).expect("服务器");
        // 进度 60 秒：既落在"继续观看"的条件里，也能被按父项/按 id 读出来。
        db.upsert_items(
            &server_id(),
            &[movie("a", Duration::from_secs(60), false)],
            1,
        )
        .expect("写入");
    }
    {
        let conn = Connection::open(&path).expect("原始连接");
        conn.execute("UPDATE items SET payload = '{'", [])
            .expect("破坏");
        conn.execute("UPDATE servers SET auth_state = 'nope'", [])
            .expect("破坏");
    }

    let db = Database::open(&path).expect("打开");
    let error = db
        .item(&server_id(), &ItemId::new("a"))
        .expect_err("损坏的 payload 应报错");
    match &error {
        StorageError::CorruptPayload { table, key, .. } => {
            assert_eq!(*table, "items");
            assert!(key.contains("server=server-1"), "key = {key}");
            assert!(key.contains("item=a"), "key = {key}");
        }
        other => panic!("期望 CorruptPayload，实际是 {other:?}"),
    }
    // 列表类查询也不能悄悄跳过。
    assert!(db.children(&server_id(), None).is_err());
    assert!(db.continue_watching(&server_id(), 30).is_err());

    // 服务器行的 JSON 同理。
    assert!(matches!(
        db.server(&server_id()).expect_err("应报错"),
        StorageError::CorruptPayload {
            table: "servers",
            ..
        }
    ));
}

#[test]
fn payload_with_future_fields_is_tolerated() {
    let dir = tempfile::tempdir().expect("临时目录");
    let path = dir.path().join("nova.db");
    {
        let db = Database::open(&path).expect("打开");
        db.upsert_server(&server_info(), 1).expect("服务器");
        db.upsert_items(&server_id(), &[movie("a", Duration::ZERO, false)], 1)
            .expect("写入");
        db.set_preferences(&UserPreferences::default())
            .expect("偏好");
    }
    {
        let conn = Connection::open(&path).expect("原始连接");
        let payload: String = conn
            .query_row("SELECT payload FROM items WHERE id = 'a'", [], |row| {
                row.get(0)
            })
            .expect("读 payload");
        let mut value: serde_json::Value = serde_json::from_str(&payload).expect("解析");
        value["future_field"] = serde_json::json!({"added_in": "0.2"});
        assert!(
            value["user_data"]
                .as_object_mut()
                .expect("user_data 是对象")
                .insert("future_nested".into(), serde_json::json!(7))
                .is_none()
        );
        conn.execute("UPDATE items SET payload = ?1", [value.to_string()])
            .expect("写回");

        // 偏好里也有未知字段。
        let prefs: String = conn
            .query_row("SELECT value FROM preferences", [], |row| row.get(0))
            .expect("读偏好");
        let mut value: serde_json::Value = serde_json::from_str(&prefs).expect("解析");
        value["future_pref"] = serde_json::json!(true);
        conn.execute("UPDATE preferences SET value = ?1", [value.to_string()])
            .expect("写回");
    }

    let db = Database::open(&path).expect("打开");
    let read = db
        .item(&server_id(), &ItemId::new("a"))
        .expect("读取")
        .expect("存在");
    assert_eq!(read.id.as_str(), "a");
    assert_eq!(read.title, "Title a");
    assert_eq!(db.preferences().expect("偏好"), UserPreferences::default());
}

// ---------------------------------------------------------------------------
// schema 守卫
// ---------------------------------------------------------------------------

#[test]
fn schema_has_no_credential_columns() {
    let dir = tempfile::tempdir().expect("临时目录");
    let path = dir.path().join("nova.db");
    drop(Database::open(&path).expect("打开"));

    let conn = Connection::open(&path).expect("原始连接");
    let tables: Vec<String> = {
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .expect("语句");
        stmt.query_map([], |row| row.get::<_, String>(0))
            .expect("查询")
            .collect::<Result<Vec<_>, _>>()
            .expect("收集")
    };
    assert!(!tables.is_empty());

    let forbidden = ["token", "password", "passwd", "api_key", "apikey", "secret"];
    let mut columns = Vec::new();
    for table in &tables {
        conn.pragma(None, "table_info", table, |row| {
            columns.push(format!("{}.{}", table, row.get::<_, String>(1)?));
            Ok(())
        })
        .expect("table_info");
    }
    assert!(!columns.is_empty());
    for column in &columns {
        let lowered = column.to_ascii_lowercase();
        for word in forbidden {
            assert!(
                !lowered.contains(word),
                "列 {column} 命中敏感词 {word}；令牌只能进系统凭证存储"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// 粗测：批量写入
// ---------------------------------------------------------------------------

#[test]
fn insert_5000_items_single_transaction_prints_duration() {
    let entries: Vec<MediaItem> = (0..5000)
        .map(|index| {
            let mut entry = movie(&format!("item-{index}"), Duration::from_secs(60), false);
            entry.user_data.resume_position = Duration::from_secs((index % 3600) as u64);
            entry
        })
        .collect();

    // 内存储与文件库各跑一次：前者是纯 CPU/SQL 成本，后者包含 WAL 写入，
    // 更接近真实首次同步。只打印不断言，便于以后肉眼回归。
    let dir = tempfile::tempdir().expect("临时目录");
    let file_path = dir.path().join("perf.db");
    let targets = [("内存", None), ("文件", Some(file_path.clone()))];
    for (label, path) in targets {
        let db = match &path {
            Some(path) => Database::open(path).expect("打开"),
            None => Database::open_in_memory().expect("内存库"),
        };
        db.upsert_server(&server_info(), 1).expect("服务器");

        let started = Instant::now();
        db.upsert_items(&server_id(), &entries, 1).expect("写入");
        let elapsed = started.elapsed();

        assert_eq!(db.item_count(&server_id()).expect("计数"), 5000);
        eprintln!(
            "[nova-storage] 单事务插入 5000 条 item（{label}）：{:.1} ms（{:.2} µs/条）",
            elapsed.as_secs_f64() * 1000.0,
            elapsed.as_secs_f64() * 1_000_000.0 / 5000.0
        );
    }
}

/// 刷新后的清理：按库删除过期条目（含递归到季 / 集），以及"父项不可用"的判定。
#[test]
fn library_cleanup_queries_and_tree_delete() {
    let db = Database::open_in_memory().expect("内存库");
    db.upsert_server(&server_info(), 1).expect("写服务器");
    let items = vec![
        item("s1", MediaKind::Series, Some("lib"), None),
        item("s1-1", MediaKind::Season, Some("s1"), Some(1)),
        item("s1-1-1", MediaKind::Episode, Some("s1-1"), Some(1)),
        item("gone", MediaKind::Movie, Some("lib"), None),
        item("keep", MediaKind::Movie, Some("lib"), None),
        // 归属坏掉：父项既不是库也不是本地条目。
        item("dangling", MediaKind::Movie, Some("no-such-parent"), None),
        // 层级断掉：季 / 集没有父项。
        item("stray-episode", MediaKind::Episode, None, Some(2)),
        // 顶层条目（父项 NULL）是合法状态。
        item("top", MediaKind::Movie, None, None),
    ];
    db.upsert_items(&server_id(), &items, 1).expect("写条目");
    let library = ItemId::new("lib");

    // 库内条目：只有直接子项，按类型过滤。
    let ids = db
        .child_ids(&server_id(), &library, &[MediaKind::Movie])
        .expect("列子项");
    let mut ids: Vec<&str> = ids.iter().map(ItemId::as_str).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["gone", "keep"]);

    // 不可达条目：坏归属的电影 + 层级断掉的集；顶层电影与库归属条目不动。
    let libraries = [library.clone()];
    let unreachable = db
        .unreachable_item_ids(&server_id(), &libraries)
        .expect("列不可达");
    let mut unreachable: Vec<&str> = unreachable.iter().map(ItemId::as_str).collect();
    unreachable.sort_unstable();
    assert_eq!(unreachable, ["dangling", "stray-episode"]);

    // 删除剧集要连带它的季与集；其它条目一条不能少。
    let removed = db
        .delete_item_trees(&server_id(), &[ItemId::new("s1"), ItemId::new("gone")])
        .expect("删除子树");
    assert_eq!(removed, 4, "剧集 + 季 + 集 + 电影");
    assert!(
        db.item(&server_id(), &ItemId::new("s1-1-1"))
            .expect("读")
            .is_none()
    );
    assert!(
        db.item(&server_id(), &ItemId::new("s1-1"))
            .expect("读")
            .is_none()
    );
    assert!(
        db.item(&server_id(), &ItemId::new("keep"))
            .expect("读")
            .is_some()
    );
    assert!(
        db.item(&server_id(), &ItemId::new("top"))
            .expect("读")
            .is_some()
    );

    // 删完之后临时表不残留：再删一批只影响这一批。
    let again = db
        .delete_item_trees(&server_id(), &[ItemId::new("dangling")])
        .expect("再删一批");
    assert_eq!(again, 1, "上一批种子不能残留");
}

/// 分批删除期间，另一个线程的读必须**在删除还没做完时就拿到结果**，而不是一路堵到最后。
///
/// `Database` 是 `Mutex<Connection>`：一次删几万行会让界面线程的 `children` /
/// 本地搜索全部堵在锁上（实测：整批删除 3.3 万行期间读要等几分钟）。刷新后的清理
/// 因此按 200 行一批、批间释放锁（`refresh::DELETE_BATCH`）。
///
/// **判据不用墙钟阈值**：旧版断言“单次读最长 < 500ms”，CI 上因此翻过红（548ms）——
/// 慢盘 + 抢占会把一批 200 行的删除本身拖到几百毫秒（本机 `taskset -c 0` 实测最长
/// 一批 1.5s），500ms 量的是 runner 的 I/O 和调度，不是“锁有没有按批释放”。
/// 现在的判据是结构性的，与机器速度无关：
///
/// - 一次 `delete_items` 是**一个事务且整段持锁**，所以读者只可能看到“某一批删完、
///   下一批还没开始”时的条目数。分批删除时读者必然能看到 `0 < count < 4000`；
///   一次删完 4000 行（单事务）时，读者在删完之前只能看到 4000、之后只能看到 0，
///   中间值**不可能**出现——这条断言必红。
/// - 写线程删完一批后**等读者完整跑过一轮**（拿锁 → 两次查询 → 放锁）再删下一批：
///   这就是“批间释放了锁”的直接证据，不靠调度运气，也不忙等（`Condvar` 阻塞）。
///   等待有 5 秒上限：万一 `delete_items` 以后变成跨批持锁（不会让读者进来），
///   用例是**失败**而不是挂死。
/// - 读到中间条目数不止一次（`reads_mid > 1`）：读不是恰好挤进一次。
///
/// 真实调用方在批间 `await` 回到 tokio 事件循环（见 `refresh::delete_in_batches`），
/// 界面线程就是在这个窗口里拿到锁的。
#[test]
fn chunked_deletes_keep_reads_responsive() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Condvar, Mutex};

    /// 批间握手：写线程每删完一批把 `generation` 加一，然后等读者回报它在这一代
    /// 上开始过一轮读。用 `Condvar` 等，不忙等（忙等会把读者饿死）。
    struct Gate {
        generation: u64,
        completed: u64,
    }

    let dir = tempfile::tempdir().expect("临时目录");
    let db = Arc::new(Database::open(dir.path().join("nova.db")).expect("建库"));
    db.upsert_server(&server_info(), 1).expect("写服务器");
    let junk: Vec<MediaItem> = (0..4000)
        .map(|index| {
            item(
                &format!("junk-{index}"),
                MediaKind::Episode,
                None,
                Some(index),
            )
        })
        .collect();
    db.upsert_items(&server_id(), &junk, 1).expect("写垃圾行");

    const TOTAL: u64 = 4000;
    let gate = Arc::new((
        Mutex::new(Gate {
            generation: 0,
            completed: 0,
        }),
        Condvar::new(),
    ));
    let mid = Arc::new(AtomicU64::new(0));
    let reads = Arc::new(AtomicU64::new(0));
    let done = Arc::new(AtomicBool::new(false));

    let reader = {
        let db = Arc::clone(&db);
        let sid = server_id();
        let gate = Arc::clone(&gate);
        let mid = Arc::clone(&mid);
        let reads = Arc::clone(&reads);
        let done = Arc::clone(&done);
        std::thread::spawn(move || {
            loop {
                let generation = gate.0.lock().expect("批间门").generation;
                let count = db.item_count(&sid).expect("读条目数");
                // 换一张表再读一次：真实界面一轮是“条目数 + children”，也让读者
                // 持锁时间接近真机，而不是一次纯内存 COUNT。
                let _ = db.item(&sid, &ItemId::new("junk-0")).expect("读条目");
                reads.fetch_add(1, Ordering::SeqCst);
                if count > 0 && count < TOTAL {
                    let seen = mid.fetch_add(1, Ordering::SeqCst) + 1;
                    if seen <= 3 {
                        println!("删除进行中读到条目数 {count}（第 {seen} 次）");
                    }
                }
                {
                    let mut state = gate.0.lock().expect("批间门");
                    state.completed = state.completed.max(generation);
                }
                gate.1.notify_all();
                if done.load(Ordering::SeqCst) {
                    break;
                }
            }
        })
    };

    let (removed, released_between_batches) = {
        let db = Arc::clone(&db);
        let sid = server_id();
        let gate = Arc::clone(&gate);
        let done = Arc::clone(&done);
        let ids: Vec<ItemId> = junk.iter().map(|item| item.id.clone()).collect();
        let tree = db.item_tree_ids(&sid, &ids).expect("展开后");
        assert_eq!(tree.len(), 4000, "待删条目全部展开");
        let batches = tree.chunks(200).count();
        let mut removed = 0_u64;
        let mut released = true;
        for (index, chunk) in tree.chunks(200).enumerate() {
            removed = removed.saturating_add(db.delete_items(&sid, chunk).expect("删除"));
            if index + 1 == batches {
                break;
            }
            // 批间：把本批的代次交给读者，等它在这一代上完整跑过一轮再删下一批。
            let mut state = gate.0.lock().expect("批间门");
            state.generation += 1;
            let generation = state.generation;
            let (state, wait) = gate
                .1
                .wait_timeout_while(state, Duration::from_secs(5), |state| {
                    state.completed < generation
                })
                .expect("批间门");
            released = !wait.timed_out();
            drop(state);
            if !released {
                break;
            }
        }
        done.store(true, Ordering::SeqCst);
        (removed, released)
    };

    reader.join().expect("读线程");
    let reads = reads.load(Ordering::SeqCst);
    let reads_mid = mid.load(Ordering::SeqCst);
    println!("分批删除期间读 {reads} 次，读到中间条目数 {reads_mid} 次");

    assert!(
        released_between_batches,
        "删完一批后等了 5 秒也没等到读者拿到锁：删除期间锁没有释放"
    );
    assert_eq!(removed, TOTAL, "垃圾行全部删掉");
    assert_eq!(db.item_count(&server_id()).expect("读条目数"), 0);
    assert!(reads > 0, "读线程至少跑过一次");
    assert!(
        reads_mid > 1,
        "删除过程中只读到 {reads_mid} 次中间条目数（共 {reads} 次读）：\
         读被堵到删除结束才拿到锁，删除没有按批释放锁"
    );
}

/// 「最近添加」：跨库按**服务端入库时间**倒序，只含电影 / 剧集。
#[test]
fn browse_recent_spans_libraries_and_filters_kinds() {
    let db = Database::open_in_memory().expect("内存库");
    db.upsert_server(&server_info(), 1).expect("写服务器");
    let mut older = movie("older", Duration::ZERO, false);
    older.parent_id = Some(ItemId::new("lib-a"));
    older.date_created = Some(1_600_000_000);
    let mut newer = movie("newer", Duration::ZERO, false);
    newer.parent_id = Some(ItemId::new("lib-b"));
    newer.date_created = Some(1_700_000_000);
    let mut season = item("season", MediaKind::Season, Some("series"), Some(1));
    season.parent_id = Some(ItemId::new("series"));
    season.date_created = Some(1_800_000_000);
    // 写库时间与入库时间**相反**：按老口径（updated_at）排会得到 older 在前。
    db.upsert_items(&server_id(), &[older], 20).expect("写旧片");
    db.upsert_items(&server_id(), &[newer], 10).expect("写新片");
    db.upsert_items(&server_id(), &[season], 30).expect("写季");

    let kinds = [MediaKind::Movie, MediaKind::Series];
    let recent = db
        .browse_recent(&server_id(), &kinds, 10)
        .expect("最近添加");
    let ids: Vec<&str> = recent.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["newer", "older"], "按 DateCreated 倒序，且不含季");

    let limited = db.browse_recent(&server_id(), &kinds, 1).expect("取一条");
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0].id.as_str(), "newer");
}

/// 「最近添加」按入库时间排，**不是**按标题排。
///
/// 修复前整库同步把所有条目写在同一秒（`updated_at = unix_now()`），
/// `ORDER BY updated_at DESC, sort_title` 于是退化成 `sort_title` 序：标题
/// `AAA`（最新入库）会排在 `ZZZ`（最旧入库）后面。这里让两个顺序完全相反。
#[test]
fn recent_order_follows_date_created_not_title() {
    let db = Database::open_in_memory().expect("内存库");
    db.upsert_server(&server_info(), 1).expect("写服务器");
    // 标题顺序与入库时间顺序**完全相反**：按标题排会得到 aaa, mmm, zzz。
    let mut aaa_oldest = movie("aaa", Duration::ZERO, false);
    aaa_oldest.title = "AAA".into();
    aaa_oldest.sort_title = "AAA".into();
    aaa_oldest.date_created = Some(1_700_000_000);
    let mut mmm_middle = movie("mmm", Duration::ZERO, false);
    mmm_middle.title = "MMM".into();
    mmm_middle.sort_title = "MMM".into();
    mmm_middle.date_created = Some(1_700_001_000);
    let mut zzz_newest = movie("zzz", Duration::ZERO, false);
    zzz_newest.title = "ZZZ".into();
    zzz_newest.sort_title = "ZZZ".into();
    zzz_newest.date_created = Some(1_700_002_000);
    // 整库同步：一次调用写完全部条目，`updated_at` 全是同一个值（旧实现在这里退化成标题序）。
    db.upsert_items(
        &server_id(),
        &[aaa_oldest, zzz_newest, mmm_middle],
        1_700_000_100,
    )
    .expect("整库同步");

    let kinds = [MediaKind::Movie, MediaKind::Series];
    let recent = db
        .browse_recent(&server_id(), &kinds, 10)
        .expect("最近添加");
    let ids: Vec<&str> = recent.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["zzz", "mmm", "aaa"], "入库时间新的在前，不是标题序");

    // 库页的「最近添加」排序走同一条口径（`children_recent`）。
    let children = db
        .children_recent(&server_id(), None)
        .expect("库页最近添加");
    let ids: Vec<&str> = children.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["zzz", "mmm", "aaa"]);
}

/// 旧 payload / 服务端没给 `DateCreated` 的条目照常读得出来，并且排在最后。
#[test]
fn items_without_date_created_read_back_and_sort_last() {
    let db = Database::open_in_memory().expect("内存库");
    db.upsert_server(&server_info(), 1).expect("写服务器");
    let mut dated = movie("dated", Duration::ZERO, false);
    dated.title = "ZZZ 有入库时间".into();
    dated.sort_title = "ZZZ 有入库时间".into();
    dated.date_created = Some(1_700_000_000);
    let mut undated = movie("undated", Duration::ZERO, false);
    undated.title = "AAA 没有入库时间".into();
    undated.sort_title = "AAA 没有入库时间".into();
    undated.date_created = None;
    db.upsert_items(&server_id(), &[dated, undated], 10)
        .expect("写入");

    let kinds = [MediaKind::Movie, MediaKind::Series];
    let recent = db
        .browse_recent(&server_id(), &kinds, 10)
        .expect("最近添加");
    let ids: Vec<&str> = recent.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(
        ids,
        ["dated", "undated"],
        "没有入库时间的排最后（标题挡不住）"
    );
    // payload 里没有这个键时也能解码（`serde(default)`）。
    let read_back = db
        .item(&server_id(), &ItemId::new("undated"))
        .expect("读条目")
        .expect("存在");
    assert_eq!(read_back.date_created, None);
}

/// 详情刷新 / 搜索命中再写一次同一条，不能把入库时间冲掉、也不能顶到最前。
///
/// 修复前 `cache_item_and_sources` 用 `unix_now()` 写 `updated_at`，
/// 「最近添加」按它排序 → 点开过的片立刻跳到第一位。
#[test]
fn rewriting_an_item_keeps_its_recent_position() {
    let db = Database::open_in_memory().expect("内存库");
    db.upsert_server(&server_info(), 1).expect("写服务器");
    let mut newest = movie("newest", Duration::ZERO, false);
    newest.date_created = Some(1_700_002_000);
    let mut oldest = movie("oldest", Duration::ZERO, false);
    oldest.date_created = Some(1_700_000_000);
    db.upsert_items(&server_id(), &[newest, oldest.clone()], 10)
        .expect("写入");

    // 详情响应不带 DateCreated（`Fields` 没请求时就是这样）：入库时间不能变。
    let mut detail = oldest.clone();
    detail.date_created = None;
    detail.overview = Some("详情页刚拉到的简介".into());
    db.upsert_items(&server_id(), &[detail], 9_999)
        .expect("详情写回");

    let kinds = [MediaKind::Movie, MediaKind::Series];
    let recent = db
        .browse_recent(&server_id(), &kinds, 10)
        .expect("最近添加");
    let ids: Vec<&str> = recent.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["newest", "oldest"], "详情刷新不能改变顺序");
    let back = db
        .item(&server_id(), &ItemId::new("oldest"))
        .expect("读条目")
        .expect("存在");
    assert_eq!(back.overview.as_deref(), Some("详情页刚拉到的简介"));
    // 列层面“NULL 不能盖掉已有入库时间”由 `database::tests` 的单测钉住；
    // payload 里保住值由 `nova-app` 的 `keep_library_membership` 负责（`local::tests`）。
}

/// 本地搜索：跨库按标题匹配（库归属已写好的数据），只回电影 / 剧集，`limit` 生效。
///
/// 修复前 `views::search_view` 用的是 `children(None)`（`parent_id IS NULL`），
/// 库归属写对之后这条查询几乎取不到任何条目。
#[test]
fn search_matches_across_libraries_and_skips_hierarchy() {
    let db = Database::open_in_memory().expect("内存库");
    db.upsert_server(&server_info(), 1).expect("写服务器");
    let mut dune = movie("dune", Duration::ZERO, false);
    dune.title = "Dune".into();
    dune.sort_title = "Dune".into();
    dune.parent_id = Some(ItemId::new("lib-movies"));
    let mut prophecy = item("prophecy", MediaKind::Series, Some("lib-series"), None);
    prophecy.title = "Dune Prophecy".into();
    prophecy.sort_title = "Dune Prophecy".into();
    let mut episode = item("ep", MediaKind::Episode, Some("prophecy"), Some(1));
    episode.title = "Dune 第 1 集".into();
    episode.sort_title = episode.title.clone();
    let mut season = item("season", MediaKind::Season, Some("prophecy"), Some(1));
    season.title = "Dune 第 1 季".into();
    season.sort_title = season.title.clone();
    db.upsert_items(&server_id(), &[dune, prophecy, episode, season], 10)
        .expect("写条目");

    let kinds = [MediaKind::Movie, MediaKind::Series];
    let hits = db
        .search_items(&server_id(), &kinds, "dune", 10)
        .expect("搜索");
    let ids: Vec<&str> = hits.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["dune", "prophecy"], "大小写不敏感，且不含季 / 集");

    // `limit` 在迭代时生效，且类型过滤先于计数（季 / 集不占名额）。
    let limited = db
        .search_items(&server_id(), &kinds, "dune", 1)
        .expect("搜索");
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0].id.as_str(), "dune");

    // 只要电影时，剧集不出现。
    let movies = db
        .search_items(&server_id(), &[MediaKind::Movie], "dune", 10)
        .expect("搜索");
    assert_eq!(movies.len(), 1);

    // 中文标题按字节包含匹配。
    let cn = db
        .search_items(&server_id(), &kinds, "第 1 季", 10)
        .expect("搜索");
    assert!(cn.is_empty(), "季不在搜索类型里");
}

/// `%` / `_` 必须按字面量匹配，不能当通配符。
#[test]
fn search_escapes_like_wildcards() {
    let db = Database::open_in_memory().expect("内存库");
    db.upsert_server(&server_info(), 1).expect("写服务器");
    let mut percent = movie("pct", Duration::ZERO, false);
    percent.title = "100% 纯爱".into();
    percent.sort_title = percent.title.clone();
    let mut underscore = movie("under", Duration::ZERO, false);
    underscore.title = "A_B 计划".into();
    underscore.sort_title = underscore.title.clone();
    let mut plain = movie("plain", Duration::ZERO, false);
    plain.title = "普通片".into();
    plain.sort_title = plain.title.clone();
    db.upsert_items(&server_id(), &[percent, underscore, plain], 10)
        .expect("写条目");

    let kinds = [MediaKind::Movie, MediaKind::Series];
    let hits = db
        .search_items(&server_id(), &kinds, "%", 10)
        .expect("搜索");
    let ids: Vec<&str> = hits.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["pct"]);

    let hits = db
        .search_items(&server_id(), &kinds, "_", 10)
        .expect("搜索");
    let ids: Vec<&str> = hits.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["under"]);

    // 全角 ``％`` 折成 ``%`` 之后仍是**字面量**（Fold 在拼 `LIKE` 模式之前做），
    // 不能变回通配符把全表匹配出来。
    let hits = db
        .search_items(&server_id(), &kinds, "％", 10)
        .expect("搜索");
    let ids: Vec<&str> = hits.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["pct"], "全角百分号只命中标题里真的含 % 的条目");
    assert_eq!(
        db.search_item_count(&server_id(), &kinds, "％")
            .expect("计数"),
        1,
        "计数也不能把全表算进去"
    );

    // 全角下划线同理。
    let hits = db
        .search_items(&server_id(), &kinds, "＿", 10)
        .expect("搜索");
    let ids: Vec<&str> = hits.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["under"], "全角下划线也是字面量");

    // 反斜杠本身也是转义符，不能把后面那个字符吃掉。
    let mut slash = movie("slash", Duration::ZERO, false);
    slash.title = r"路径 C:\media".into();
    slash.sort_title = slash.title.clone();
    db.upsert_items(&server_id(), &[slash], 10).expect("写条目");
    let hits = db
        .search_items(&server_id(), &kinds, r"C:\media", 10)
        .expect("搜索");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id.as_str(), "slash");
}

/// 标题匹配的大小写折叠与全角折叠必须在 **SQL 预筛**里生效，不能只在 Rust 侧做。
///
/// 修复前：SQL 用 `LIKE` 直接匹配 `title`，而 SQLite 的 `LIKE` 只折 ASCII 大小写，
/// 所以标题 `AMÉLIE` 用 `amélie` / `É` 搜不到，标题 `ＡＢＣ` 用 `abc` 也搜不到
/// （Rust 侧的 `to_lowercase().contains` 永远等不到这些行）。
#[test]
fn search_folds_non_ascii_case_and_full_width_letters() {
    let db = Database::open_in_memory().expect("内存库");
    db.upsert_server(&server_info(), 1).expect("写服务器");
    let titled = |id: &str, title: &str| {
        let mut entry = movie(id, Duration::ZERO, false);
        entry.title = title.into();
        entry.sort_title = title.into();
        entry
    };
    db.upsert_items(
        &server_id(),
        &[
            titled("accented", "AMÉLIE"),
            titled("wide", "ＡＢＣ 全角"),
            titled("ascii", "abc 半角"),
            titled("cjk", "沙丘"),
        ],
        10,
    )
    .expect("写条目");

    let kinds = [MediaKind::Movie, MediaKind::Series];
    let ids = |term: &str| -> Vec<String> {
        let mut ids: Vec<String> = db
            .search_items(&server_id(), &kinds, term, 10)
            .expect("搜索")
            .into_iter()
            .map(|entry| entry.id.into_inner())
            .collect();
        ids.sort();
        ids
    };

    assert_eq!(ids("amélie"), ["accented"], "小写重音词命中大写重音标题");
    assert_eq!(ids("É"), ["accented"], "单个大写重音字符也要命中");
    assert_eq!(ids("AMÉLIE"), ["accented"], "查询本身大写同样命中");
    assert_eq!(ids("abc"), ["ascii", "wide"], "全角标题能被半角查询搜到");
    assert_eq!(ids("ＡＢＣ"), ["ascii", "wide"], "全角查询也折成半角");
    assert_eq!(ids("沙丘"), ["cjk"], "中文照旧按字节包含匹配");
}

/// `search_items` 与 `search_item_count` 的匹配口径必须完全一致（R6-10）：
/// 两者现在是同一个扫描函数的两半（`search_scan`），超出 `limit` 的部分只计数、
/// 不再解码 payload，所以总数与命中条目不能对不上。
#[test]
fn search_items_and_count_share_the_same_match_semantics() {
    let db = Database::open_in_memory().expect("内存库");
    db.upsert_server(&server_info(), 1).expect("写服务器");
    let mut entries = Vec::new();
    for (index, title) in [
        "Dune",
        "DUNE 第二部",
        "dune 的传说",
        "100% 纯爱",
        "A_B 计划",
        "大饭店",
        "普通片",
    ]
    .into_iter()
    .enumerate()
    {
        let mut hit = movie(&format!("m{index}"), Duration::ZERO, false);
        hit.title = title.into();
        hit.sort_title = hit.title.clone();
        entries.push(hit);
    }
    // 季 / 集永远不参与搜索：计数与条目都要把它们排除。
    let mut episode = item("ep", MediaKind::Episode, Some("show"), Some(1));
    episode.title = "Dune 第 1 集".into();
    episode.sort_title = episode.title.clone();
    entries.push(episode);
    db.upsert_items(&server_id(), &entries, 10).expect("写条目");

    let kinds = [MediaKind::Movie, MediaKind::Series];
    for term in ["dune", "DUNE", "山", "%", "_", "第 1 集", "不存在"] {
        let all = db
            .search_items(&server_id(), &kinds, term, 1000)
            .expect("搜索");
        let count = db
            .search_item_count(&server_id(), &kinds, term)
            .expect("计数");
        assert_eq!(all.len(), count, "term={term:?}: 条目数与计数必须一致");

        let (limited, counted) = db
            .search_items_with_count(&server_id(), &kinds, term, 1)
            .expect("单次扫描");
        assert_eq!(
            limited.len(),
            count.min(1),
            "term={term:?}: limit=1 只回 1 条"
        );
        assert_eq!(counted, count, "term={term:?}: 计数不受 limit 截断");
        assert_eq!(
            limited.first().map(|item| item.id.clone()),
            all.first().map(|item| item.id.clone()),
            "term={term:?}: 截断时返回的必须是同一批的前几条"
        );
    }
}

/// 真机基准（不跑在 CI）：宽泛词的单次遍历 vs 旧的两遍扫描。
///
/// 先备份一份临时副本库，**不要直接读写真实库**：
///
/// ```text
/// sqlite3 ~/.local/share/nova/nova.db ".backup /tmp/nova-bench.db"
/// NOVA_BENCH_DB=/tmp/nova-bench.db cargo test -p nova-storage --test storage \
///     -- --ignored bench_broad_search --nocapture
/// ```
#[test]
#[ignore = "需要 NOVA_BENCH_DB 指向真实库的临时副本"]
fn bench_broad_search_against_a_real_library() {
    let Some(path) = std::env::var("NOVA_BENCH_DB").ok() else {
        eprintln!("跳过：未设置 NOVA_BENCH_DB");
        return;
    };
    let db = Database::open(std::path::Path::new(&path)).expect("打开基准库");
    let server = db
        .servers()
        .expect("读服务器")
        .into_iter()
        .next()
        .expect("基准库里没有服务器")
        .info
        .id;
    // 旧实现（修复前）的两遍扫描用原始 SQL 复现，否则 `search_items` 已经被改成
    // 单次遍历，拿它当“旧遍一”会把旧成本算高（它现在也会数到底）。
    let conn = Connection::open(&path).expect("打开基准库（旧实现复现）");
    let kinds = [MediaKind::Movie, MediaKind::Series];
    for term in ["的", "大", "a"] {
        // 预热（文件系统 / SQLite 页缓存）。
        let _ = db.search_items(&server, &kinds, term, 60).expect("预热");
        let _ = db.search_item_count(&server, &kinds, term).expect("预热");

        let started = Instant::now();
        let (items, total) = db
            .search_items_with_count(&server, &kinds, term, 60)
            .expect("单次遍历");
        let single = started.elapsed();

        // 旧实现 = `search_items`（解码到底、命中 60 就 break）+ `search_item_count`
        // （只读 kind/title 再扫一遍）。
        let started = Instant::now();
        let old_items = old_search_items(&conn, &server, &kinds, term, 60);
        let old_items_time = started.elapsed();
        let started = Instant::now();
        let old_total = old_search_item_count(&conn, &server, &kinds, term);
        let old_count_time = started.elapsed();
        let old_total_time = old_items_time + old_count_time;

        eprintln!(
            "term={term:?} 命中={total}（旧计数={old_total}） 返回={}（旧返回={old_items}） \
             单次={single:?} 旧两遍={old_total_time:?}（items={old_items_time:?} + \
             count={old_count_time:?}）",
            items.len()
        );
    }
}

/// 修复前 `Database::search_items` 的等价复现（解码 payload，命中 `limit` 就 break）。
fn old_search_items(
    conn: &Connection,
    server: &ServerId,
    kinds: &[MediaKind],
    term: &str,
    limit: usize,
) -> usize {
    let needle = term.trim().to_lowercase();
    let mut stmt = conn
        .prepare(
            "SELECT id, kind, payload FROM items \
             WHERE server_id = ?1 AND title LIKE ?2 ESCAPE '\\' \
             ORDER BY updated_at DESC, sort_title, id",
        )
        .expect("准备旧搜索语句");
    let mut rows = stmt
        .query(rusqlite::params![server.as_str(), like_pattern(&needle)])
        .expect("查询旧搜索");
    let mut count = 0usize;
    while let Some(row) = rows.next().expect("旧搜索结果行") {
        let kind: String = row.get(1).expect("kind");
        if !kinds.iter().any(|candidate| {
            let text = match candidate {
                MediaKind::Movie => "movie",
                MediaKind::Series => "series",
                _ => "",
            };
            text == kind
        }) {
            continue;
        }
        let id: String = row.get(0).expect("id");
        let payload: String = row.get(2).expect("payload");
        let item: MediaItem = serde_json::from_str(&payload).expect("payload 解码");
        assert!(item.id.as_str() == id);
        if !item.title.to_lowercase().contains(&needle) {
            continue;
        }
        count += 1;
        if count >= limit {
            break;
        }
    }
    count
}

/// 修复前 `Database::search_item_count` 的等价复现（只读 kind/title）。
fn old_search_item_count(
    conn: &Connection,
    server: &ServerId,
    kinds: &[MediaKind],
    term: &str,
) -> usize {
    let needle = term.trim().to_lowercase();
    let mut stmt = conn
        .prepare(
            "SELECT kind, title FROM items \
             WHERE server_id = ?1 AND title LIKE ?2 ESCAPE '\\'",
        )
        .expect("准备旧计数语句");
    let mut rows = stmt
        .query(rusqlite::params![server.as_str(), like_pattern(&needle)])
        .expect("查询旧计数");
    let mut count = 0usize;
    while let Some(row) = rows.next().expect("旧计数行") {
        let kind: String = row.get(0).expect("kind");
        if !kinds.iter().any(|candidate| {
            let text = match candidate {
                MediaKind::Movie => "movie",
                MediaKind::Series => "series",
                _ => "",
            };
            text == kind
        }) {
            continue;
        }
        let title: String = row.get(1).expect("title");
        if title.to_lowercase().contains(&needle) {
            count += 1;
        }
    }
    count
}

fn like_pattern(needle: &str) -> String {
    let mut pattern = String::with_capacity(needle.len() + 2);
    pattern.push('%');
    for character in needle.chars() {
        if matches!(character, '\\' | '%' | '_') {
            pattern.push('\\');
        }
        pattern.push(character);
    }
    pattern.push('%');
    pattern
}

/// 库归属规则只有一份（`nova_storage::library_items`）：电影 / 剧集的父项一律
/// 写成库，季 / 集丢弃。列表刷新都走它。
#[test]
fn library_items_force_membership_and_drop_hierarchy() {
    let mut in_folder = movie("in-folder", Duration::ZERO, false);
    in_folder.parent_id = Some(ItemId::new("folder-physical"));
    let mut no_parent = movie("no-parent", Duration::ZERO, false);
    no_parent.parent_id = None;
    let mut series = item("series", MediaKind::Series, None, None);
    series.parent_id = Some(ItemId::new("lib"));
    let season = item("season", MediaKind::Season, Some("series"), Some(1));
    let episode = item("episode", MediaKind::Episode, Some("season"), Some(1));

    let library = ItemId::new("lib");
    let normalized = nova_storage::library_items(
        vec![in_folder, no_parent, series, season, episode],
        &library,
    );
    let ids: Vec<&str> = normalized.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["in-folder", "no-parent", "series"]);
    assert!(
        normalized
            .iter()
            .all(|item| item.parent_id.as_ref() == Some(&library)),
        "列表刷新是库归属的权威来源"
    );
}

/// 刷新后的清理不能误删**按需拉取的季 / 集缓存**。
///
/// 季 / 集没有库归属（父项是剧集 / 季，不在 `libraries` 里），所以判定规则必须看
/// “父项在不在本地条目里”，而不是“父项是不是媒体库”。父项还在的季 / 集一条都不能
/// 进不可达名单——否则下一次完整刷新就会把它们全清掉，用户点开剧集又得重新拉一遍
/// （离线时直接变空页）。
#[test]
fn unreachable_prune_keeps_cached_seasons_and_episodes_with_live_parents() {
    let db = Database::open_in_memory().expect("内存库");
    db.upsert_server(&server_info(), 1).expect("写服务器");
    let items = vec![
        item("s1", MediaKind::Series, Some("lib"), None),
        item("s1-1", MediaKind::Season, Some("s1"), Some(1)),
        item("s1-1-1", MediaKind::Episode, Some("s1-1"), Some(1)),
        item("s1-1-2", MediaKind::Episode, Some("s1-1"), Some(2)),
        // 层级真的断了：父项不是本地条目（也不可能是库）。
        item(
            "broken-season",
            MediaKind::Season,
            Some("gone-series"),
            Some(1),
        ),
        item("broken-episode", MediaKind::Episode, None, Some(2)),
    ];
    db.upsert_items(&server_id(), &items, 1).expect("写条目");

    let libraries = [ItemId::new("lib")];
    let mut unreachable: Vec<String> = db
        .unreachable_item_ids(&server_id(), &libraries)
        .expect("列不可达")
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect();
    unreachable.sort();
    assert_eq!(
        unreachable,
        vec!["broken-episode".to_owned(), "broken-season".to_owned()],
        "父项还在的季 / 集不能被当成不可达（否则季 / 集缓存每轮刷新被清空）"
    );

    // 真的按名单删一次：保留的季 / 集一条不能少。
    let removed = db
        .delete_item_trees(
            &server_id(),
            &[ItemId::new("broken-season"), ItemId::new("broken-episode")],
        )
        .expect("删子树");
    assert_eq!(removed, 2, "只删两条真断层的行");
    for id in ["s1", "s1-1", "s1-1-1", "s1-1-2"] {
        assert!(
            db.item(&server_id(), &ItemId::new(id))
                .expect("读条目")
                .is_some(),
            "季 / 集缓存被误删了：{id}"
        );
    }
}

/// 选集面板的“每季多少集”：一次查询统计多个父项的子项数。
#[test]
fn child_counts_groups_by_parent_and_filters_kinds() {
    let db = Database::open_in_memory().expect("内存库");
    db.upsert_server(&server_info(), 1).expect("写服务器");
    let items = vec![
        item("s1", MediaKind::Series, Some("lib"), None),
        item("s1-1", MediaKind::Season, Some("s1"), Some(1)),
        item("s1-2", MediaKind::Season, Some("s1"), Some(2)),
        item("s1-1-e1", MediaKind::Episode, Some("s1-1"), Some(1)),
        item("s1-1-e2", MediaKind::Episode, Some("s1-1"), Some(2)),
        item("s1-2-e1", MediaKind::Episode, Some("s1-2"), Some(1)),
        // 季下混着别的类型（真实服务端会有 Trailer / 花絮）：不计入集数。
        item("s1-2-extra", MediaKind::Movie, Some("s1-2"), None),
    ];
    db.upsert_items(&server_id(), &items, 1).expect("写条目");

    let counts = db
        .child_counts(
            &server_id(),
            &[ItemId::new("s1"), ItemId::new("s1-1"), ItemId::new("s1-2")],
            &[MediaKind::Episode],
        )
        .expect("统计集数");
    assert_eq!(counts.get(&ItemId::new("s1-1")).copied(), Some(2));
    assert_eq!(counts.get(&ItemId::new("s1-2")).copied(), Some(1));
    assert_eq!(
        counts.get(&ItemId::new("s1")).copied(),
        None,
        "没有集的父项不出现在结果里"
    );

    // 空父项列表不能拼出 `IN ()`（语法错误）。
    let empty = db
        .child_counts(&server_id(), &[], &[MediaKind::Episode])
        .expect("空列表");
    assert!(empty.is_empty());
}

/// 刚播完的条目要排到「继续观看」最前，并且详情里最新的 `LastPlayedDate` 必须写回缓存。
///
/// 修复前 `update_item_watch_state` 只覆盖 `played` / `resume_position`，服务端在详情
/// 里给的新播放时间被丢掉；排序又只看 `last_played_date`，于是刚播完的片子仍停在
/// 原来（更旧）的位置。
#[test]
fn a_just_played_item_goes_first_and_keeps_the_server_play_time() {
    let db = Database::open_in_memory().expect("内存库");
    db.upsert_server(&server_info(), 1).expect("服务器");

    let mut older = movie("aaa", Duration::from_secs(600), false);
    older.title = "AAA".into();
    older.sort_title = "AAA".into();
    older.user_data.last_played_date = Some(1_700_000_000);
    let mut newer = movie("zzz", Duration::from_secs(600), false);
    newer.title = "ZZZ".into();
    newer.sort_title = "ZZZ".into();
    newer.user_data.last_played_date = Some(1_700_000_900);
    db.upsert_items(&server_id(), &[older], 10).expect("写入");
    db.upsert_items(&server_id(), &[newer], 20).expect("写入");

    // 用户刚播完 aaa：服务端回拉的详情给了更新的播放时间与新的续播点。
    let mut fresh = movie("aaa", Duration::from_secs(700), false);
    fresh.user_data.last_played_date = Some(1_700_001_000);
    assert!(
        db.update_item_watch_state(&server_id(), &fresh)
            .expect("更新观看状态")
    );

    let ids: Vec<String> = db
        .continue_watching(&server_id(), 30)
        .expect("继续观看")
        .into_iter()
        .map(|entry| entry.id.into_inner())
        .collect();
    assert_eq!(ids, vec!["aaa", "zzz"], "刚播完的条目排第一");

    let back = db
        .item(&server_id(), &ItemId::new("aaa"))
        .expect("读条目")
        .expect("存在");
    assert_eq!(
        back.user_data.last_played_date,
        Some(1_700_001_000),
        "详情里最新的 LastPlayedDate 不能丢"
    );
}

/// 从没打开过详情的条目（没有播放时间）不能被“打开过详情”的条目永远压住。
///
/// 修复前按 `last_played_date` 把条目分成「有日期 / 没日期」两块：哪怕这一条刚刚
/// 被写进缓存（`updated_at` 更新），只要点开过的那条有日期，它就永远排在前面。
/// 没有服务端顺序时应当退回**整体的本地记账顺序**，而不是分块。
#[test]
fn a_newer_unopened_item_is_not_pushed_below_an_older_opened_one() {
    let db = Database::open_in_memory().expect("内存库");
    db.upsert_server(&server_info(), 1).expect("服务器");

    let mut opened = movie("zzz", Duration::from_secs(600), false);
    opened.title = "ZZZ".into();
    opened.sort_title = "ZZZ".into();
    opened.user_data.last_played_date = Some(1_700_000_000);
    // 先写“打开过详情”的那条（旧的写库时间）。
    db.upsert_items(&server_id(), &[opened], 10).expect("写入");

    let mut unopened = movie("aaa", Duration::from_secs(600), false);
    unopened.title = "AAA".into();
    unopened.sort_title = "AAA".into();
    // 后写、且没有播放时间：老逻辑里它会因为有日期的那块而排到后面。
    db.upsert_items(&server_id(), &[unopened], 20)
        .expect("写入");

    let ids: Vec<String> = db
        .continue_watching(&server_id(), 30)
        .expect("继续观看")
        .into_iter()
        .map(|entry| entry.id.into_inner())
        .collect();
    assert_eq!(
        ids,
        vec!["aaa", "zzz"],
        "没有播放时间的条目按本地记账顺序排，不分块倒挂"
    );
}

/// 掉出服务端 Resume 的条目必须失去顺序：排在「继续观看」最后，而不是带着旧编号
/// 卡在前面。
///
/// 修复前 `set_resume_order` 只写列表里的行、从不清理没返回的行：一条已经看完 /
/// 被服务端移出续播的电影会永远占着 `resume_rank` 的高位。
#[test]
fn an_item_that_left_the_resume_list_goes_to_the_end() {
    let db = Database::open_in_memory().expect("内存库");
    db.upsert_server(&server_info(), 1).expect("服务器");
    let ids = |items: Vec<MediaItem>| -> Vec<String> {
        items
            .into_iter()
            .map(|entry| entry.id.into_inner())
            .collect()
    };
    // 三条都“在继续观看”：老顺序（updated_at DESC）是 ccc, bbb, aaa。
    db.upsert_items(
        &server_id(),
        &[movie("aaa", Duration::from_secs(600), false)],
        10,
    )
    .expect("写入");
    db.upsert_items(
        &server_id(),
        &[movie("bbb", Duration::from_secs(600), false)],
        20,
    )
    .expect("写入");
    db.upsert_items(
        &server_id(),
        &[movie("ccc", Duration::from_secs(600), false)],
        30,
    )
    .expect("写入");

    // 服务端 Resume：aaa 最先，bbb 次之；ccc 不在列表里（刚看完，被移出续播）。
    assert_eq!(
        db.set_resume_order(&server_id(), &[ItemId::new("aaa"), ItemId::new("bbb")])
            .expect("写顺序"),
        2,
        "ccc 不在列表里，不写顺序"
    );
    assert_eq!(
        ids(db.continue_watching(&server_id(), 30).expect("继续观看")),
        vec!["aaa", "bbb", "ccc"],
        "有服务端顺序的在前，掉出列表的按老顺序排在后面"
    );

    // 下一次 Resume 只剩 bbb：aaa 也掉出去，两条都回到老顺序（ccc 比 aaa 晚写）。
    assert_eq!(
        db.set_resume_order(&server_id(), &[ItemId::new("bbb")])
            .expect("再次写顺序"),
        1
    );
    assert_eq!(
        ids(db.continue_watching(&server_id(), 30).expect("继续观看")),
        vec!["bbb", "ccc", "aaa"],
        "掉出列表的条目不带旧编号"
    );
}

/// 服务端说一条续播都没有（Resume 成功但返回空列表）时，顺序全清：这一行退回
/// 整体老顺序，而不是继续用缓存里的旧编号。
#[test]
fn an_empty_resume_list_clears_the_whole_order() {
    let db = Database::open_in_memory().expect("内存库");
    db.upsert_server(&server_info(), 1).expect("服务器");
    let ids = |items: Vec<MediaItem>| -> Vec<String> {
        items
            .into_iter()
            .map(|entry| entry.id.into_inner())
            .collect()
    };
    db.upsert_items(
        &server_id(),
        &[movie("aaa", Duration::from_secs(600), false)],
        10,
    )
    .expect("写入");
    db.upsert_items(
        &server_id(),
        &[movie("zzz", Duration::from_secs(600), false)],
        20,
    )
    .expect("写入");
    db.set_resume_order(&server_id(), &[ItemId::new("aaa"), ItemId::new("zzz")])
        .expect("写顺序");
    assert_eq!(
        ids(db.continue_watching(&server_id(), 30).expect("继续观看")),
        vec!["aaa", "zzz"]
    );

    assert_eq!(db.set_resume_order(&server_id(), &[]).expect("清空顺序"), 0);
    assert_eq!(
        ids(db.continue_watching(&server_id(), 30).expect("继续观看")),
        vec!["zzz", "aaa"],
        "空列表 → 全部清成 NULL，退回老顺序"
    );
}

/// 本地的「未同步续播点」只在下一次同步之前有效：`SQL_UPSERT_ITEM` 只对
/// `date_created` 做 COALESCE，`resume_ms` 与 payload 整行都换成服务端给的值。
///
/// 这是**有意的现行行为**（续播点以服务端为准，见 `docs/ui-architecture.md`
/// 「进度与"继续观看"」的已知限制）：不带 `PlaySessionId` 的上报会被服务端丢弃，
/// 本地写下的值永远同步不上去；保护它只会让本地和服务端长期分叉、别的设备也看不到。
/// 这条测试钉住"会被覆盖"，免得以后有人当成 bug 顺手加 COALESCE。
#[test]
fn a_full_sync_overwrites_the_unsynced_local_resume_point() {
    let db = Database::open_in_memory().expect("内存库");
    db.upsert_server(&server_info(), 1).expect("服务器");
    db.upsert_items(
        &server_id(),
        &[movie("aaa", Duration::from_secs(600), false)],
        10,
    )
    .expect("写入");

    // 退出播放时没拿到会话标识：player 只把本次位置写进本地缓存
    // （`cache_unsynced_position` → `Database::update_item_watch_state`），顺带置顶。
    db.upsert_items(
        &server_id(),
        &[movie("zzz", Duration::from_secs(300), false)],
        20,
    )
    .expect("写入");
    let mut local = movie("aaa", Duration::from_secs(1200), false);
    local.user_data.played_percentage = Some(20.0);
    assert!(
        db.update_item_watch_state(&server_id(), &local)
            .expect("写本地续播点"),
        "本地写入要命中这一行"
    );
    assert_eq!(
        db.item(&server_id(), &ItemId::new("aaa"))
            .expect("读条目")
            .expect("存在")
            .user_data
            .resume_position,
        Duration::from_secs(1200),
        "前提：本地续播点是这次的位置"
    );

    // 下一次整库同步：服务端那边还是旧值（它没收到那次上报）。
    db.upsert_items(
        &server_id(),
        &[movie("aaa", Duration::from_secs(600), false)],
        30,
    )
    .expect("整库同步");

    let back = db
        .item(&server_id(), &ItemId::new("aaa"))
        .expect("读条目")
        .expect("存在");
    assert_eq!(
        back.user_data.resume_position,
        Duration::from_secs(600),
        "服务端是续播点的权威：整库同步用它的值覆盖本地未同步的位置"
    );
    assert_eq!(
        back.user_data.played_percentage, None,
        "payload 也是整行覆盖（本地写入的百分比留不住）"
    );
    let ids: Vec<String> = db
        .continue_watching(&server_id(), 30)
        .expect("继续观看")
        .into_iter()
        .map(|entry| entry.id.into_inner())
        .collect();
    assert_eq!(
        ids,
        vec!["aaa", "zzz"],
        "`resume_rank` 不在整库同步语句里，置顶顺序要等下一次 Resume 顺序同步才被改写"
    );
}
