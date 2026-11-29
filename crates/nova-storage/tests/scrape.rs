// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! `nova-storage` 的刮削缓存（`scrape_cache` / `scrape_dismissed`）集成测试。
//!
//! 只走公开 API；时间全部由参数传入（Unix 秒），不读真实时钟。

use nova_core::{
    AuthState, ImageSet, ItemId, Language, MediaItem, MediaKind, ProviderIds, ServerId, ServerInfo,
    ServerKind,
};
use nova_storage::{Database, ScrapeFailure, ScrapeRow, ScrapeSource, ScrapeStatus};

const SERVER: &str = "server-1";

fn server_info() -> ServerInfo {
    ServerInfo {
        id: ServerId::new(SERVER),
        kind: ServerKind::Jellyfin,
        name: "Home".into(),
        base_url: "https://media.example.com:8926".into(),
        version: Some("10.9.0".into()),
        user_id: Some("user-1".into()),
        auth: AuthState::Unauthorized,
        metadata_language: Language::new("zh-CN"),
    }
}

fn item(id: &str, parent: Option<&str>) -> MediaItem {
    MediaItem {
        parent_index_number: None,
        id: ItemId::new(id),
        kind: MediaKind::Movie,
        title: format!("Title {id}"),
        sort_title: format!("title {id}"),
        original_title: None,
        year: Some(2024),
        overview: None,
        genres: Vec::new(),
        runtime: None,
        parent_id: parent.map(ItemId::new),
        index_number: None,
        index_number_end: None,
        child_count: None,
        images: ImageSet::default(),
        user_data: Default::default(),
        provider_ids: ProviderIds::default(),
        date_created: None,
    }
}

fn row(source: ScrapeSource) -> ScrapeRow {
    ScrapeRow {
        source,
        external_id: Some("ext-1".into()),
        status: ScrapeStatus::Ok,
        overview: Some("简介".into()),
        overview_lang: Some("zh".into()),
        poster_url: None,
        poster_credit: None,
        backdrop_url: None,
        backdrop_credit: None,
        page_url: Some("https://example.com/page".into()),
        episodes: None,
        fetched_at: 100,
        fail_count: 0,
        next_retry_at: None,
    }
}

/// 建好服务器与条目，返回句柄。
fn seeded_db(items: &[MediaItem]) -> Database {
    let db = Database::open_in_memory().expect("内存库");
    db.upsert_server(&server_info(), 1).expect("写服务器");
    db.upsert_items(&ServerId::new(SERVER), items, 1)
        .expect("写条目");
    db
}

#[test]
fn upsert_and_read_roundtrip_including_json_columns() {
    let a = item("a", None);
    let db = seeded_db(std::slice::from_ref(&a));
    let server = ServerId::new(SERVER);
    let item_id = ItemId::new("a");

    let mut wiki = row(ScrapeSource::Wikipedia);
    wiki.poster_url = Some("https://upload.wikimedia.org/poster.jpg".into());
    wiki.poster_credit = Some(serde_json::json!({
        "author": "Alice",
        "license": "CC BY-SA 4.0",
        "license_url": "https://creativecommons.org/licenses/by-sa/4.0/",
    }));
    wiki.backdrop_url = Some("https://upload.wikimedia.org/backdrop.jpg".into());
    wiki.backdrop_credit = Some(serde_json::json!({ "author": "Bob" }));
    let mut tv = row(ScrapeSource::TvMaze);
    tv.status = ScrapeStatus::NoMatch;
    tv.overview = None;
    // 非 `ok` 行不带成功时间（存储层会把它们归一化成 0，见 `scrape.rs` 模块文档）。
    tv.fetched_at = 0;
    tv.next_retry_at = Some(2_592_000);
    tv.episodes = Some(serde_json::json!({
        "1:1": { "overview": "首集", "still_url": "https://static.tvmaze.com/1x1.jpg", "still_credit": null },
        "1:2": { "overview": "第二集", "still_url": null, "still_credit": null },
    }));

    db.upsert_scrape_row(&server, &item_id, &wiki)
        .expect("写维基行");
    db.upsert_scrape_row(&server, &item_id, &tv)
        .expect("写 TVmaze 行");

    let rows = db.scrape_rows(&server, &item_id).expect("读行");
    assert_eq!(rows.len(), 2, "每个来源一行");
    // 按 source 排序：文本值 "tmdb" < "tvmaze" < "wikipedia"。
    assert_eq!(rows[0].source, ScrapeSource::TvMaze);
    assert_eq!(rows[1].source, ScrapeSource::Wikipedia);
    assert_eq!(rows[1], wiki);
    assert_eq!(rows[0], tv);

    // 同一条目同一来源重复写：仍是一行，内容被覆盖（不是新增）。
    let mut updated = wiki.clone();
    updated.overview = Some("改过的简介".into());
    updated.fetched_at = 200;
    db.upsert_scrape_row(&server, &item_id, &updated)
        .expect("覆盖写");
    let rows = db.scrape_rows(&server, &item_id).expect("再读行");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].overview.as_deref(), Some("改过的简介"));
    assert_eq!(rows[1].fetched_at, 200);

    // NULL 列保持 NULL（不是空串 / 空 JSON）。
    let movie = row(ScrapeSource::Tmdb);
    db.upsert_scrape_row(&server, &ItemId::new("a"), &movie)
        .expect("写 TMDB 行");
    let rows = db.scrape_rows(&server, &item_id).expect("读行");
    assert_eq!(rows.len(), 3);
    let tmdb = rows
        .iter()
        .find(|row| row.source == ScrapeSource::Tmdb)
        .expect("有 TMDB 行");
    assert!(tmdb.episodes.is_none());
    assert!(tmdb.poster_credit.is_none());
}

#[test]
fn batch_read_uses_one_query_and_skips_items_without_rows() {
    let items = vec![item("a", None), item("b", None), item("c", None)];
    let db = seeded_db(&items);
    let server = ServerId::new(SERVER);

    db.upsert_scrape_row(&server, &ItemId::new("a"), &row(ScrapeSource::Wikipedia))
        .expect("写 a");
    db.upsert_scrape_row(&server, &ItemId::new("a"), &row(ScrapeSource::TvMaze))
        .expect("写 a 第二个来源");
    db.upsert_scrape_row(&server, &ItemId::new("c"), &row(ScrapeSource::Tmdb))
        .expect("写 c");

    let wanted = vec![ItemId::new("a"), ItemId::new("b"), ItemId::new("c")];
    let rows = db.scrape_rows_for(&server, &wanted).expect("批量读");
    assert_eq!(rows.len(), 3, "b 没有行，不应出现在结果里");
    let ids: Vec<&str> = rows.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, vec!["a", "a", "c"], "按 item_id、source 排序");
    assert_eq!(rows[0].1.source, ScrapeSource::TvMaze);
    assert_eq!(rows[1].1.source, ScrapeSource::Wikipedia);
    assert_eq!(rows[2].1.source, ScrapeSource::Tmdb);

    // 单个条目与批量读结果一致。
    let single = db.scrape_rows(&server, &ItemId::new("a")).expect("单条读");
    assert_eq!(
        rows.iter()
            .filter(|(id, _)| id.as_str() == "a")
            .map(|(_, row)| row.clone())
            .collect::<Vec<_>>(),
        single
    );

    assert!(db.scrape_rows_for(&server, &[]).expect("空切片").is_empty());
}

#[test]
fn transient_failure_backs_off_one_hour_six_hours_day_week_then_week() {
    let a = item("a", None);
    let db = seeded_db(std::slice::from_ref(&a));
    let server = ServerId::new(SERVER);
    let item_id = ItemId::new("a");
    const NOW: i64 = 1_000_000;
    const HOUR: i64 = 3_600;
    const DAY: i64 = 86_400;

    for (index, delay) in [HOUR, 6 * HOUR, DAY, 7 * DAY, 7 * DAY]
        .into_iter()
        .enumerate()
    {
        let count = db
            .record_scrape_failure(
                &server,
                &item_id,
                ScrapeSource::TvMaze,
                ScrapeFailure::Error,
                NOW,
            )
            .expect("记失败")
            .expect("没被跳过");
        assert_eq!(count as usize, index + 1, "失败次数逐次递增");
        let rows = db.scrape_rows(&server, &item_id).expect("读行");
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.status, ScrapeStatus::Error);
        assert_eq!(row.fail_count as usize, index + 1);
        assert_eq!(row.next_retry_at, Some(NOW + delay));
        // 到期判断跟着退避时间走。
        assert!(
            !db.due_for_scrape(&server, &item_id, ScrapeSource::TvMaze, NOW + delay - 1)
                .expect("查询是否到期")
        );
        assert!(
            db.due_for_scrape(&server, &item_id, ScrapeSource::TvMaze, NOW + delay)
                .expect("查询是否到期")
        );
    }
}

#[test]
fn no_match_waits_thirty_days_every_time() {
    let a = item("a", None);
    let db = seeded_db(std::slice::from_ref(&a));
    let server = ServerId::new(SERVER);
    let item_id = ItemId::new("a");
    const NOW: i64 = 1_000_000;
    const THIRTY_DAYS: i64 = 30 * 86_400;

    db.record_scrape_failure(
        &server,
        &item_id,
        ScrapeSource::Wikipedia,
        ScrapeFailure::NoMatch,
        NOW,
    )
    .expect("记 no_match");
    let rows = db.scrape_rows(&server, &item_id).expect("读行");
    assert_eq!(rows[0].status, ScrapeStatus::NoMatch);
    assert_eq!(rows[0].next_retry_at, Some(NOW + THIRTY_DAYS));
    assert!(
        !db.due_for_scrape(&server, &item_id, ScrapeSource::Wikipedia, NOW + 86_400)
            .expect("一天后还不到期")
    );

    // 次数不改变间隔：no_match 一律 30 天。
    db.record_scrape_failure(
        &server,
        &item_id,
        ScrapeSource::Wikipedia,
        ScrapeFailure::NoMatch,
        NOW + 1,
    )
    .expect("再记 no_match");
    let rows = db.scrape_rows(&server, &item_id).expect("读行");
    assert_eq!(rows[0].fail_count, 2);
    assert_eq!(rows[0].next_retry_at, Some(NOW + 1 + THIRTY_DAYS));
}

#[test]
fn failure_keeps_previously_cached_content_and_fetched_at() {
    let a = item("a", None);
    let db = seeded_db(std::slice::from_ref(&a));
    let server = ServerId::new(SERVER);
    let item_id = ItemId::new("a");

    let mut cached = row(ScrapeSource::TvMaze);
    cached.fetched_at = 100;
    db.upsert_scrape_row(&server, &item_id, &cached)
        .expect("写成功行");

    // 一条 already-ok 的行不会自动到期（刷新周期由上层决定）。
    assert!(
        !db.due_for_scrape(&server, &item_id, ScrapeSource::TvMaze, 150)
            .expect("查询是否到期")
    );

    db.record_scrape_failure(
        &server,
        &item_id,
        ScrapeSource::TvMaze,
        ScrapeFailure::Error,
        200,
    )
    .expect("记失败");
    let rows = db.scrape_rows(&server, &item_id).expect("读行");
    assert_eq!(rows[0].status, ScrapeStatus::Error);
    assert_eq!(rows[0].overview.as_deref(), Some("简介"), "内容不能丢");
    assert_eq!(rows[0].fetched_at, 100, "失败不算一次成功抓取");
    assert_eq!(rows[0].next_retry_at, Some(200 + 3_600));
}

#[test]
fn dismiss_hides_and_blocks_until_clear_scrape() {
    let a = item("a", None);
    let db = seeded_db(std::slice::from_ref(&a));
    let server = ServerId::new(SERVER);
    let item_id = ItemId::new("a");

    db.upsert_scrape_row(&server, &item_id, &row(ScrapeSource::Wikipedia))
        .expect("写行");
    db.upsert_scrape_row(&server, &item_id, &row(ScrapeSource::TvMaze))
        .expect("写行");

    db.dismiss(&server, &item_id, 500).expect("解除匹配");
    assert!(db.is_dismissed(&server, &item_id).expect("读标记"));
    assert!(
        db.scrape_rows(&server, &item_id).expect("读行").is_empty(),
        "解除匹配要清掉旧结果，界面不必再判断标记"
    );
    assert!(
        !db.due_for_scrape(&server, &item_id, ScrapeSource::Wikipedia, 10_000_000)
            .expect("查询是否到期"),
        "解除匹配后不再拉取"
    );

    // 单纯取消标记：仍不显示旧结果，但会重新到期。
    db.undismiss(&server, &item_id).expect("取消标记");
    assert!(!db.is_dismissed(&server, &item_id).expect("读标记"));
    assert!(db.scrape_rows(&server, &item_id).expect("读行").is_empty());
    assert!(
        db.due_for_scrape(&server, &item_id, ScrapeSource::Wikipedia, 500)
            .expect("查询是否到期")
    );

    // 重新自动匹配：清行 + 取消标记，下一次重新拉。
    let mut fresh = row(ScrapeSource::Wikipedia);
    fresh.overview = Some("重新拉到的简介".into());
    fresh.fetched_at = 600;
    db.upsert_scrape_row(&server, &item_id, &fresh)
        .expect("写新行");
    db.dismiss(&server, &item_id, 700).expect("再次解除");
    db.clear_scrape(&server, &item_id).expect("重新自动匹配");
    assert!(!db.is_dismissed(&server, &item_id).expect("读标记"));
    assert!(db.scrape_rows(&server, &item_id).expect("读行").is_empty());
    assert!(
        db.due_for_scrape(&server, &item_id, ScrapeSource::Wikipedia, 800)
            .expect("查询是否到期")
    );

    // 写入新结果后恢复正常读取。
    db.upsert_scrape_row(&server, &item_id, &fresh)
        .expect("重新写行");
    let rows = db.scrape_rows(&server, &item_id).expect("读行");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].overview.as_deref(), Some("重新拉到的简介"));
}

#[test]
fn deleting_items_or_servers_cascades_scrape_data() {
    let items = vec![item("a", None), item("b", None)];
    let db = seeded_db(&items);
    let server = ServerId::new(SERVER);

    db.upsert_scrape_row(&server, &ItemId::new("a"), &row(ScrapeSource::TvMaze))
        .expect("写行");
    db.dismiss(&server, &ItemId::new("b"), 100)
        .expect("解除匹配");

    // 删条目：刮削行与解除标记一起级联删除。
    db.delete_items(&server, &[ItemId::new("a"), ItemId::new("b")])
        .expect("删条目");
    assert!(
        db.scrape_rows(&server, &ItemId::new("a"))
            .expect("读行")
            .is_empty()
    );
    assert!(!db.is_dismissed(&server, &ItemId::new("b")).expect("读标记"));

    // 条目不存在时外键拒绝写入（说明外键真的开着，级联才可信）。
    let ghost = db.upsert_scrape_row(&server, &ItemId::new("ghost"), &row(ScrapeSource::TvMaze));
    assert!(ghost.is_err(), "缺父条目时外键应拒绝写入");

    // 删服务器：条目连同刮削数据一起走。
    db.upsert_items(&server, &[item("c", None)], 2)
        .expect("写条目");
    db.upsert_scrape_row(&server, &ItemId::new("c"), &row(ScrapeSource::Wikipedia))
        .expect("写行");
    db.dismiss(&server, &ItemId::new("c"), 100)
        .expect("解除匹配");
    assert!(db.remove_server(&server).expect("删服务器"));
    assert!(
        db.scrape_rows(&server, &ItemId::new("c"))
            .expect("读行")
            .is_empty()
    );
    assert!(!db.is_dismissed(&server, &ItemId::new("c")).expect("读标记"));
}

#[test]
fn prune_of_unreachable_items_also_removes_scrape_data() {
    // 父项既不是本地条目也不是库：`prune_unreachable` 判定为不可达后走
    // `item_tree_ids` + `delete_items`（这里直接调用同一对 API）。
    let db = seeded_db(&[item("a", Some("gone"))]);
    let server = ServerId::new(SERVER);
    let item_id = ItemId::new("a");
    db.upsert_scrape_row(&server, &item_id, &row(ScrapeSource::TvMaze))
        .expect("写行");
    db.dismiss(&server, &item_id, 100).expect("解除匹配");

    let unreachable = db.unreachable_item_ids(&server, &[]).expect("统计不可达");
    assert_eq!(unreachable, vec![item_id.clone()]);
    let tree = db.item_tree_ids(&server, &unreachable).expect("展开");
    db.delete_items(&server, &tree).expect("清理");

    assert!(db.item(&server, &item_id).expect("读条目").is_none());
    assert!(
        db.scrape_rows(&server, &item_id).expect("读行").is_empty(),
        "prune 要连带清掉刮削行"
    );
    assert!(!db.is_dismissed(&server, &item_id).expect("读标记"));
}

#[test]
fn dismissed_item_rejects_late_scrape_writes() {
    // 竞态回归：dismiss 之后，在途请求才回来调 upsert / 记失败，不能把行写回去。
    let a = item("a", None);
    let db = seeded_db(std::slice::from_ref(&a));
    let server = ServerId::new(SERVER);
    let item_id = ItemId::new("a");

    db.dismiss(&server, &item_id, 500).expect("解除匹配");

    let written = db
        .upsert_scrape_row(&server, &item_id, &row(ScrapeSource::TvMaze))
        .expect("在途请求写结果");
    assert!(!written, "已解除匹配：这次写入应当被跳过");

    let count = db
        .record_scrape_failure(
            &server,
            &item_id,
            ScrapeSource::Wikipedia,
            ScrapeFailure::Error,
            600,
        )
        .expect("在途请求记失败");
    assert_eq!(count, None, "已解除匹配：失败记账也应当被跳过");

    assert!(
        db.scrape_rows(&server, &item_id).expect("读行").is_empty(),
        "解除匹配后回来的结果不能把行写回去"
    );
    assert!(db.is_dismissed(&server, &item_id).expect("标记还在"));
    assert!(
        !db.due_for_scrape(&server, &item_id, ScrapeSource::TvMaze, 10_000_000)
            .expect("查询是否到期"),
        "被跳过的写入不能顺带把条目变回「到期」"
    );

    // 「重新自动匹配」之后写入恢复正常。
    db.clear_scrape(&server, &item_id).expect("重新自动匹配");
    assert!(
        db.upsert_scrape_row(&server, &item_id, &row(ScrapeSource::TvMaze))
            .expect("写行")
    );
    assert_eq!(db.scrape_rows(&server, &item_id).expect("读行").len(), 1);
}

#[test]
fn first_failure_row_records_zero_fetched_at() {
    // `fetched_at` 只表示「最近一次成功」：从未成功的行是 0，不能写 now。
    let a = item("a", None);
    let db = seeded_db(std::slice::from_ref(&a));
    let server = ServerId::new(SERVER);
    let item_id = ItemId::new("a");

    let count = db
        .record_scrape_failure(
            &server,
            &item_id,
            ScrapeSource::Tmdb,
            ScrapeFailure::NoMatch,
            1_000,
        )
        .expect("记失败")
        .expect("没被跳过");
    assert_eq!(count, 1);
    let rows = db.scrape_rows(&server, &item_id).expect("读行");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, ScrapeStatus::NoMatch);
    assert_eq!(rows[0].fetched_at, 0, "失败不算一次成功抓取");
    assert_eq!(rows[0].next_retry_at, Some(1_000 + 30 * 86_400));
}

#[test]
fn purge_source_deletes_every_row_of_one_source_across_servers() {
    let a = item("a", None);
    let db = seeded_db(std::slice::from_ref(&a));
    let server = ServerId::new(SERVER);
    let item_id = ItemId::new("a");

    // 第二台服务器：删 key / 过期清理必须一次清干净，不能只清当前库。
    let mut other = server_info();
    other.id = ServerId::new("server-2");
    other.name = "Other".into();
    let other_server = ServerId::new("server-2");
    db.upsert_server(&other, 2).expect("写第二台服务器");
    db.upsert_items(&other_server, &[item("x", None)], 2)
        .expect("写第二台的条目");

    db.upsert_scrape_row(&server, &item_id, &row(ScrapeSource::Tmdb))
        .expect("写 TMDB 行");
    db.upsert_scrape_row(&other_server, &ItemId::new("x"), &row(ScrapeSource::Tmdb))
        .expect("写第二台的 TMDB 行");
    db.upsert_scrape_row(&server, &item_id, &row(ScrapeSource::Wikipedia))
        .expect("写维基行");

    assert_eq!(db.purge_source(ScrapeSource::Tmdb).expect("清 TMDB"), 2);
    assert!(
        db.scrape_rows(&server, &item_id)
            .expect("读行")
            .iter()
            .all(|row| row.source != ScrapeSource::Tmdb),
        "当前库的 TMDB 行要删掉"
    );
    assert!(
        db.scrape_rows(&other_server, &ItemId::new("x"))
            .expect("读行")
            .is_empty(),
        "别的服务器的 TMDB 行也要删掉"
    );
    let left = db.scrape_rows(&server, &item_id).expect("读行");
    assert_eq!(left.len(), 1, "别的来源不动");
    assert_eq!(left[0].source, ScrapeSource::Wikipedia);

    // 幂等：再清一次删 0 行。
    assert_eq!(db.purge_source(ScrapeSource::Tmdb).expect("再清"), 0);
}

#[test]
fn purge_older_than_expires_content_by_success_time() {
    let items = vec![
        item("a", None),
        item("b", None),
        item("c", None),
        item("d", None),
    ];
    let db = seeded_db(&items);
    let server = ServerId::new(SERVER);
    const CUT: i64 = 1_000;

    // a：旧成功行（要删）。
    let mut old_ok = row(ScrapeSource::Tmdb);
    old_ok.fetched_at = CUT - 1;
    db.upsert_scrape_row(&server, &ItemId::new("a"), &old_ok)
        .expect("写旧成功行");
    // b：刚好在分界线上（`<` 不含等于，保留）。
    let mut new_ok = row(ScrapeSource::Tmdb);
    new_ok.fetched_at = CUT;
    db.upsert_scrape_row(&server, &ItemId::new("b"), &new_ok)
        .expect("写新成功行");
    // c：旧成功之后又失败（status=error）：内容还是那次旧成功的，同样过期（要删）。
    let mut old_then_error = row(ScrapeSource::Tmdb);
    old_then_error.fetched_at = CUT - 1;
    db.upsert_scrape_row(&server, &ItemId::new("c"), &old_then_error)
        .expect("写行");
    db.record_scrape_failure(
        &server,
        &ItemId::new("c"),
        ScrapeSource::Tmdb,
        ScrapeFailure::Error,
        CUT + 10,
    )
    .expect("记失败");
    // d：从未成功（fetched_at = 0），更不能被当成「很旧」删掉。
    db.record_scrape_failure(
        &server,
        &ItemId::new("d"),
        ScrapeSource::Tmdb,
        ScrapeFailure::NoMatch,
        CUT + 20,
    )
    .expect("记失败");
    // 别的来源同样很旧，但按来源清理，不动。
    let mut wiki = row(ScrapeSource::Wikipedia);
    wiki.fetched_at = CUT - 100;
    db.upsert_scrape_row(&server, &ItemId::new("a"), &wiki)
        .expect("写维基行");

    assert_eq!(
        db.purge_older_than(ScrapeSource::Tmdb, CUT)
            .expect("清过期 TMDB"),
        2,
        "旧成功行，以及带着旧成功内容的失败行"
    );
    assert!(
        db.scrape_rows(&server, &ItemId::new("a"))
            .expect("读行")
            .iter()
            .all(|row| row.source != ScrapeSource::Tmdb),
        "旧成功行要删掉"
    );
    let b = db.scrape_rows(&server, &ItemId::new("b")).expect("读行");
    assert_eq!(b.len(), 1, "到分界线为止的成功行保留");
    assert_eq!(b[0].fetched_at, CUT);
    assert!(
        db.scrape_rows(&server, &ItemId::new("c"))
            .expect("读行")
            .is_empty(),
        "失败行带着旧成功的内容，按成功时间一样过期"
    );
    let d = db.scrape_rows(&server, &ItemId::new("d")).expect("读行");
    assert_eq!(d[0].fetched_at, 0, "从未成功的行不是「旧内容」");
    let wiki = db.scrape_rows(&server, &ItemId::new("a")).expect("读行");
    assert_eq!(wiki.len(), 1, "按来源清理，别的来源不动");
    assert_eq!(wiki[0].source, ScrapeSource::Wikipedia);

    // 条款要求的彻底清空走 purge_source。
    assert_eq!(db.purge_source(ScrapeSource::Tmdb).expect("清 TMDB"), 2);
    assert!(
        db.scrape_rows(&server, &ItemId::new("d"))
            .expect("读行")
            .is_empty()
    );
}

#[test]
fn non_ok_upsert_never_stores_now_as_fetched_at() {
    // S3 容易犯的错：把 now 填进失败行。存储层归一化成 0，按时间清理才不会被骗。
    let a = item("a", None);
    let db = seeded_db(std::slice::from_ref(&a));
    let server = ServerId::new(SERVER);
    let item_id = ItemId::new("a");

    let mut no_match = row(ScrapeSource::Tmdb);
    no_match.status = ScrapeStatus::NoMatch;
    no_match.overview = None;
    no_match.page_url = None;
    no_match.fetched_at = 1_000_000;
    db.upsert_scrape_row(&server, &item_id, &no_match)
        .expect("写 no_match 行");
    let rows = db.scrape_rows(&server, &item_id).expect("读行");
    assert_eq!(rows[0].status, ScrapeStatus::NoMatch);
    assert_eq!(rows[0].fetched_at, 0, "非 ok 行不带成功时间");

    // 成功行照常写入时间。
    let mut ok = row(ScrapeSource::Tmdb);
    ok.fetched_at = 1_000_000;
    db.upsert_scrape_row(&server, &item_id, &ok)
        .expect("写成功行");
    assert_eq!(
        db.scrape_rows(&server, &item_id).expect("读行")[0].fetched_at,
        1_000_000
    );
}
