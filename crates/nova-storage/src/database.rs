// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 数据库句柄、连接配置与迁移。

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use rusqlite::{Connection, params};

use crate::errors::{Result, StorageError};
use crate::schema::{self, SCHEMA_VERSION};

/// 打开数据库时等待锁释放的上限。
///
/// 媒体中心的写入是短促爆发（一次同步一批条目），但同一进程里可能同时有图片缓存的
/// 后台写入；5 秒足以吃掉一次 checkpoint 或另一个连接的短事务，又不至于把界面卡住。
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// 本地 SQLite 数据库。
///
/// 内部是一个 `Mutex<Connection>`：**不做连接池**。理由是媒体中心的访问模式是
/// "一次性拉一批条目 + 偶尔写一条进度"，单条语句都是毫秒级，池化带来的
/// 并发度用不上，却要付出连接间 `PRAGMA` 一致性、WAL 文件句柄数量、
/// 以及事务可见性管理的复杂度。真正的并发压力（HTTP、解码）都不在本层。
/// 需要多线程时，`Mutex` 保证串行化，调用方不必关心这一点。
///
/// 打开时会做三件事：配置连接、跑迁移、校验 `user_version`。任何一步失败都返回
/// 错误而不是 panic；迁移在事务内执行，失败即回滚，不会留下半迁移状态。
pub struct Database {
    conn: Mutex<Connection>,
    /// 条目内容的代次：每次写 / 删条目 +1。
    ///
    /// 上层用它做「缓存没变就不重算」的键（例如首页 hero 的下一集：每次搜索输入、
    /// 切标签都会重建首页，但季 / 集没变时结果必然相同）。
    generation: AtomicU64,
}

impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Database").finish_non_exhaustive()
    }
}

impl Database {
    /// 打开（必要时创建）指定路径的数据库文件。
    ///
    /// 传进来一个不是 SQLite 数据库、或已被截断损坏的文件会返回
    /// [`StorageError::Open`]，错误信息里带上路径。
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let conn =
            Connection::open(path).map_err(|source| StorageError::open(Some(path), source))?;
        Self::initialize(conn, Some(path))
    }

    /// 打开一个纯内存数据库（测试与"临时缓存"场景）。
    pub fn open_in_memory() -> Result<Self> {
        let conn =
            Connection::open_in_memory().map_err(|source| StorageError::open(None, source))?;
        Self::initialize(conn, None)
    }

    /// 当前的 `PRAGMA user_version`，即已应用的 schema 版本。
    pub fn schema_version(&self) -> Result<i64> {
        let conn = self.conn()?;
        read_user_version(&conn).map_err(|source| StorageError::open(None, source))
    }

    fn initialize(mut conn: Connection, path: Option<&Path>) -> Result<Self> {
        configure(&conn, path)?;
        migrate(&mut conn, path)?;
        Ok(Self {
            conn: Mutex::new(conn),
            generation: AtomicU64::new(0),
        })
    }

    /// 条目内容的代次：每次写 / 删条目 +1（只用于缓存失效，不保证跨进程持久）。
    pub fn content_generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    /// 写 / 删条目之后调用，让按代次缓存的视图失效。
    pub(crate) fn bump_content_generation(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    /// 借用连接。公开 API 只暴露具体方法，连接本身不外流。
    pub(crate) fn conn(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn.lock().map_err(|_| StorageError::Poisoned)
    }
}

/// 连接级配置。理由逐条写在语句旁。
fn configure(conn: &Connection, path: Option<&Path>) -> Result<()> {
    // 多连接（或另一个进程）争锁时让 SQLite 自己重试，而不是立刻抛 SQLITE_BUSY。
    conn.busy_timeout(BUSY_TIMEOUT)
        .map_err(|source| StorageError::open(path, source))?;

    // WAL：写不阻塞读。媒体同步会一次性写入几千条，同时界面可能正在浏览，
    // 回滚日志模式会让读者在这期间看到 SQLITE_BUSY。
    // journal_mode 会回读实际生效的模式：内存数据库只能是 "memory"，不算错误。
    let mode: String = conn
        .pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))
        .map_err(|source| StorageError::open(path, source))?;
    if !mode.eq_ignore_ascii_case("wal") {
        // 内存库只能是 "memory"（合法，不需要 WAL）；文件库降级说明介质可能不支持 WAL。
        if path.is_some() {
            tracing::warn!(journal_mode = %mode, "SQLite 未启用 WAL");
        } else {
            tracing::debug!(journal_mode = %mode, "内存库不使用 WAL");
        }
    }

    // NORMAL：WAL 下最常用的折中——掉电最多丢最后一次提交，不会损坏数据库；
    // FULL 每次提交都要 fsync，批量写入会慢一个数量级。
    conn.pragma_update(None, "synchronous", "NORMAL")
        .map_err(|source| StorageError::open(path, source))?;

    // 外键默认是关的，必须每个连接显式打开，否则级联删除不生效。
    // 放在事务外：SQLite 在事务内会忽略这个 pragma。
    conn.pragma_update(None, "foreign_keys", "ON")
        .map_err(|source| StorageError::open(path, source))?;

    // 主动读一次 schema 版本：这是打开后第一次真正读文件，
    // 非 SQLite / 被截断的文件会在这里报 "file is not a database" / "malformed"，
    // 从而得到一个带路径的明确错误，而不是等到业务查询时才炸。
    read_user_version(conn).map_err(|source| StorageError::open(path, source))?;
    Ok(())
}

/// 前向迁移：`user_version` 落后就一路补到 [`SCHEMA_VERSION`]。
///
/// 幂等：已经是最新版本时直接返回，不做任何写入。整个迁移包在一个事务里，
/// 中途失败即回滚（SQLite 的 DDL 也是事务性的），`user_version` 也不会前进。
fn migrate(conn: &mut Connection, path: Option<&Path>) -> Result<()> {
    let from = read_user_version(conn).map_err(|source| StorageError::open(path, source))?;
    if from > SCHEMA_VERSION {
        return Err(StorageError::SchemaTooNew {
            found: from,
            supported: SCHEMA_VERSION,
        });
    }
    if from == SCHEMA_VERSION {
        return Ok(());
    }

    let to = SCHEMA_VERSION;
    let tx = conn
        .transaction()
        .map_err(|source| StorageError::Migrate { from, to, source })?;
    if from < 1 {
        tx.execute_batch(schema::MIGRATION_V1)
            .map_err(|source| StorageError::Migrate { from, to, source })?;
    }
    if from < 2 {
        tx.execute_batch(schema::MIGRATION_V2)
            .map_err(|source| StorageError::Migrate { from, to, source })?;
    }
    if from < 3 {
        tx.execute_batch(schema::MIGRATION_V3)
            .map_err(|source| StorageError::Migrate { from, to, source })?;
    }
    if from < 4 {
        tx.execute_batch(schema::MIGRATION_V4)
            .map_err(|source| StorageError::Migrate { from, to, source })?;
    }
    if from < 5 {
        tx.execute_batch(schema::MIGRATION_V5)
            .map_err(|source| StorageError::Migrate { from, to, source })?;
    }
    if from < 6 {
        tx.execute_batch(schema::MIGRATION_V6)
            .map_err(|source| StorageError::Migrate { from, to, source })?;
    }
    if from < 7 {
        tx.execute_batch(schema::MIGRATION_V7)
            .map_err(|source| StorageError::Migrate { from, to, source })?;
    }
    if from < 8 {
        tx.execute_batch(schema::MIGRATION_V8)
            .map_err(|source| StorageError::Migrate { from, to, source })?;
        // 回填必须在**同一个事务**里：加列和填值之间崩一下，`user_version` 不前进，
        // 下次打开重来一遍；反过来（先提交加列再回填）就会留下一批永远搜不到的 NULL 行。
        let rows = backfill_search_key(&tx).map_err(|source| StorageError::Migrate {
            from,
            to,
            source,
        })?;
        tracing::debug!(rows, "已回填 items.search_key");
    }
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)
        .map_err(|source| StorageError::Migrate { from, to, source })?;
    tx.commit()
        .map_err(|source| StorageError::Migrate { from, to, source })?;
    tracing::debug!(from, to, "已完成 SQLite schema 迁移");
    Ok(())
}

/// v8 回填：把 `items.title` 用 [`nova_core::fold`] 归一化后写进 `search_key`。
///
/// 不能用 SQL 的 `lower(title)`：它只折 ASCII，这次要修的正是非 ASCII 大小写与
/// 全角字母。所以标题先读进内存（真实库 ~1 万行，几十 MB 量级的 payload 不读，
/// 只读三列），再逐行 UPDATE——同一条语句集上边读边写会撞上未结的 SELECT。
///
/// 返回回填的行数（日志 / 测试用）。
fn backfill_search_key(conn: &Connection) -> rusqlite::Result<usize> {
    let rows: Vec<(String, String, String)> = {
        let mut stmt = conn.prepare(schema::SQL_SELECT_TITLES)?;
        let mapped = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        mapped.collect::<rusqlite::Result<Vec<_>>>()?
    };
    {
        let mut stmt = conn.prepare(schema::SQL_SET_SEARCH_KEY)?;
        for (server_id, id, title) in &rows {
            stmt.execute(params![server_id, id, nova_core::fold(title)])?;
        }
    }
    Ok(rows.len())
}

fn read_user_version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.pragma_query_one(None, "user_version")
}

#[cfg(test)]
mod tests {
    use nova_core::{ImageSet, ItemId, MediaItem, MediaKind, ProviderIds, ServerId, UserData};
    use rusqlite::params;

    use super::*;
    use crate::codec;

    /// v5 及更早的 `items` 写入语句（13 个参数，没有 `date_created`）。
    ///
    /// 造旧库的用例必须在**加列之前**写数据，所以不能复用 [`schema::SQL_UPSERT_ITEM`]。
    const LEGACY_UPSERT_ITEM: &str = "
INSERT INTO items (
    server_id, id, kind, title, sort_title, year, runtime_ms,
    parent_id, index_number, played, resume_ms, payload, updated_at
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
";

    /// 按旧参数把一条电影写进旧库（`server_id = srv-old`、`parent_id = lib-old`）。
    fn insert_legacy_item(conn: &Connection, item: &MediaItem) {
        conn.execute(
            LEGACY_UPSERT_ITEM,
            params![
                "srv-old",
                "m1",
                codec::enum_to_text(&MediaKind::Movie).expect("枚举文本"),
                item.title.as_str(),
                item.sort_key(),
                item.year.map(i64::from),
                Option::<i64>::None,
                "lib-old",
                Option::<i64>::None,
                0_i64,
                0_i64,
                codec::encode(item).expect("payload"),
                10_i64,
            ],
        )
        .expect("写条目");
    }

    /// 读旧 payload 与写新 payload 在同一个事务里：解码失败时 UPDATE 不会执行，
    /// 行保持原样（不会出现“状态字段已改、payload 还是坏的”中间态）。
    ///
    /// `Database` 内部是单连接 + `Mutex`，进程内构造不出真正的交错写；这里用坏
    /// payload 让事务在 SELECT 之后、UPDATE 之前失败，验证没有部分写入。
    #[test]
    fn watch_state_update_is_atomic_on_decode_failure() {
        use nova_core::{AuthState, Language, ServerId, ServerInfo, ServerKind};

        let db = Database::open_in_memory().expect("内存库");
        let server = ServerInfo {
            id: ServerId::new("srv-atomic"),
            kind: ServerKind::Jellyfin,
            name: "测试".to_owned(),
            base_url: "http://127.0.0.1:8096".to_owned(),
            version: None,
            user_id: None,
            auth: AuthState::Unauthorized,
            metadata_language: Language::undetermined(),
        };
        db.upsert_server(&server, 1).expect("写服务器");
        let item = MediaItem {
            parent_index_number: None,
            id: ItemId::new("m-atomic"),
            kind: MediaKind::Movie,
            title: "条目".to_owned(),
            sort_title: "条目".to_owned(),
            original_title: None,
            year: None,
            overview: None,
            genres: Vec::new(),
            runtime: None,
            parent_id: None,
            index_number: None,
            index_number_end: None,
            child_count: None,
            images: ImageSet::default(),
            user_data: UserData {
                resume_position: std::time::Duration::from_secs(600),
                ..UserData::default()
            },
            provider_ids: ProviderIds::default(),
            date_created: None,
        };
        db.upsert_items(&server.id, &[item], 1).expect("写条目");
        // 直接破坏 payload：下一次回拉解码失败。
        db.conn()
            .expect("连接")
            .execute(
                "UPDATE items SET payload = ?3 WHERE server_id = ?1 AND id = ?2",
                params!["srv-atomic", "m-atomic", "not-json"],
            )
            .expect("破坏 payload");

        let mut fresh = MediaItem {
            parent_index_number: None,
            id: ItemId::new("m-atomic"),
            kind: MediaKind::Movie,
            title: "条目".to_owned(),
            sort_title: "条目".to_owned(),
            original_title: None,
            year: None,
            overview: None,
            genres: Vec::new(),
            runtime: None,
            parent_id: None,
            index_number: None,
            index_number_end: None,
            child_count: None,
            images: ImageSet::default(),
            user_data: UserData {
                played: true,
                resume_position: std::time::Duration::ZERO,
                ..UserData::default()
            },
            provider_ids: ProviderIds::default(),
            date_created: None,
        };
        fresh.user_data.played_percentage = None;

        assert!(
            db.update_item_watch_state(&server.id, &fresh).is_err(),
            "坏 payload 应当让事务失败"
        );
        let (played, resume, payload): (i64, i64, String) = db
            .conn()
            .expect("连接")
            .query_row(
                "SELECT played, resume_ms, payload FROM items WHERE server_id = ?1 AND id = ?2",
                params!["srv-atomic", "m-atomic"],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("读行");
        assert_eq!(played, 0, "失败的事务不能改 played");
        assert_eq!(resume, 600_000, "失败的事务不能改续播点");
        assert_eq!(payload, "not-json", "payload 也不该被部分写回");
    }

    /// 退出播放回拉只回填观看状态：服务端单条响应里缺的字段（images / runtime /
    /// child_count…）不能把缓存里的值削掉，排序用的列也不能被刷新。
    #[test]
    fn watch_state_update_keeps_cached_fields_and_updated_at() {
        use nova_core::{AuthState, Language, ServerId, ServerInfo, ServerKind};

        let db = Database::open_in_memory().expect("内存库");
        let server = ServerInfo {
            id: ServerId::new("srv-watch"),
            kind: ServerKind::Jellyfin,
            name: "测试".to_owned(),
            base_url: "http://127.0.0.1:8096".to_owned(),
            version: None,
            user_id: None,
            auth: AuthState::Unauthorized,
            metadata_language: Language::undetermined(),
        };
        db.upsert_server(&server, 1).expect("写服务器");
        let cached = MediaItem {
            parent_index_number: None,
            id: ItemId::new("m-watch"),
            kind: MediaKind::Movie,
            title: "条目".to_owned(),
            sort_title: "条目".to_owned(),
            original_title: None,
            year: Some(2020),
            overview: Some("缓存里的简介".to_owned()),
            genres: vec!["科幻".to_owned()],
            runtime: Some(std::time::Duration::from_secs(2680)),
            parent_id: None,
            index_number: None,
            index_number_end: None,
            child_count: Some(3),
            images: ImageSet {
                poster: Some("http://host/Items/m-watch/Images/Primary".to_owned()),
                ..ImageSet::default()
            },
            user_data: UserData {
                resume_position: std::time::Duration::from_secs(600),
                ..UserData::default()
            },
            provider_ids: ProviderIds::default(),
            date_created: None,
        };
        db.upsert_items(&server.id, std::slice::from_ref(&cached), 7)
            .expect("写条目");

        // 服务端回拉的单条响应：只带观看状态，其它字段都缺。
        let mut fresh = MediaItem {
            parent_index_number: None,
            id: ItemId::new("m-watch"),
            kind: MediaKind::Movie,
            title: "条目".to_owned(),
            sort_title: "条目".to_owned(),
            original_title: None,
            year: None,
            overview: None,
            genres: Vec::new(),
            runtime: None,
            parent_id: None,
            index_number: None,
            index_number_end: None,
            child_count: None,
            images: ImageSet::default(),
            user_data: UserData {
                played: true,
                resume_position: std::time::Duration::ZERO,
                played_percentage: None,
                ..UserData::default()
            },
            provider_ids: ProviderIds::default(),
            date_created: None,
        };
        fresh.user_data.played_percentage = Some(92.0);

        assert!(
            db.update_item_watch_state(&server.id, &fresh)
                .expect("更新观看状态")
        );
        let read = db
            .item(&server.id, &ItemId::new("m-watch"))
            .expect("读条目")
            .expect("条目存在");
        assert!(read.user_data.played);
        assert_eq!(read.user_data.resume_position, std::time::Duration::ZERO);
        assert_eq!(read.user_data.played_percentage, Some(92.0));
        assert_eq!(
            read.images.poster.as_deref(),
            Some("http://host/Items/m-watch/Images/Primary"),
            "服务端响应缺 images 时不能削掉缓存里的图"
        );
        assert_eq!(read.runtime, Some(std::time::Duration::from_secs(2680)));
        assert_eq!(read.child_count, Some(3));
        assert_eq!(read.overview.as_deref(), Some("缓存里的简介"));

        let updated_at: i64 = db
            .conn()
            .expect("连接")
            .query_row(
                "SELECT updated_at FROM items WHERE server_id = ?1 AND id = ?2",
                params!["srv-watch", "m-watch"],
                |row| row.get(0),
            )
            .expect("读 updated_at");
        assert_eq!(updated_at, 7, "回拉不能刷新本地记账时间");
    }

    /// 写条目时不带 `DateCreated`（详情 / 搜索响应可能不给）不能把列上的入库时间冲成 NULL。
    ///
    /// 修复前排序键是 `updated_at`：详情刷新会用 `unix_now()` 把它刷成“刚刚”，
    /// 于是点开过的片跳到「最近添加」第一位。现在排序键是 `date_created`，
    /// SQL 里用 `COALESCE(excluded.date_created, items.date_created)` 保住旧值。
    #[test]
    fn upsert_without_date_created_keeps_the_column() {
        use nova_core::{AuthState, Language, ServerId, ServerInfo, ServerKind};

        let db = Database::open_in_memory().expect("内存库");
        let server = ServerInfo {
            id: ServerId::new("srv-date"),
            kind: ServerKind::Jellyfin,
            name: "测试".to_owned(),
            base_url: "http://127.0.0.1:8096".to_owned(),
            version: None,
            user_id: None,
            auth: AuthState::Unauthorized,
            metadata_language: Language::undetermined(),
        };
        db.upsert_server(&server, 1).expect("写服务器");
        let mut item = MediaItem {
            parent_index_number: None,
            id: ItemId::new("m-date"),
            kind: MediaKind::Movie,
            title: "条目".to_owned(),
            sort_title: "条目".to_owned(),
            original_title: None,
            year: None,
            overview: None,
            genres: Vec::new(),
            runtime: None,
            parent_id: None,
            index_number: None,
            index_number_end: None,
            child_count: None,
            images: ImageSet::default(),
            user_data: UserData::default(),
            provider_ids: ProviderIds::default(),
            date_created: Some(1_700_000_000),
        };
        db.upsert_items(&server.id, std::slice::from_ref(&item), 10)
            .expect("写条目");

        // 详情刷新：响应没有 DateCreated，写库时间前进到 20。
        item.date_created = None;
        db.upsert_items(&server.id, std::slice::from_ref(&item), 20)
            .expect("详情写回");

        let (created, updated_at): (Option<i64>, i64) = db
            .conn()
            .expect("连接")
            .query_row(
                "SELECT date_created, updated_at FROM items WHERE server_id = ?1 AND id = ?2",
                params!["srv-date", "m-date"],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("读行");
        assert_eq!(created, Some(1_700_000_000), "入库时间不能被 NULL 盖掉");
        assert_eq!(updated_at, 20, "updated_at 仍然照常前进（纯本地记账）");
    }

    /// 条目内容代次：每次写 / 删条目都要推进（上层用它做「缓存没变就不重算」的键）。
    #[test]
    fn content_generation_advances_on_item_writes() {
        use nova_core::{AuthState, Language, ServerId, ServerInfo, ServerKind};

        let db = Database::open_in_memory().expect("内存库");
        let server = ServerInfo {
            id: ServerId::new("srv-gen"),
            kind: ServerKind::Jellyfin,
            name: "测试".to_owned(),
            base_url: "http://127.0.0.1:8096".to_owned(),
            version: None,
            user_id: None,
            auth: AuthState::Unauthorized,
            metadata_language: Language::undetermined(),
        };
        db.upsert_server(&server, 1).expect("写服务器");
        let start = db.content_generation();
        let item = MediaItem {
            parent_index_number: None,
            id: ItemId::new("m-gen"),
            kind: MediaKind::Movie,
            title: "条目".to_owned(),
            sort_title: "条目".to_owned(),
            original_title: None,
            year: None,
            overview: None,
            genres: Vec::new(),
            runtime: None,
            parent_id: None,
            index_number: None,
            index_number_end: None,
            child_count: None,
            images: ImageSet::default(),
            user_data: UserData::default(),
            provider_ids: ProviderIds::default(),
            date_created: None,
        };
        db.upsert_items(&server.id, &[item], 1).expect("写条目");
        let after_upsert = db.content_generation();
        assert!(after_upsert > start, "写条目要推进代次");

        db.delete_items(&server.id, &[ItemId::new("m-gen")])
            .expect("删条目");
        assert!(db.content_generation() > after_upsert, "删条目也要推进代次");
    }

    /// v2 旧库一路升到最新版本：`libraries` 表要建出来，旧数据一条不能丢。
    ///
    /// 迁移前（`SCHEMA_VERSION == 2`）：这条用例读不到 `libraries` 表，会直接失败。
    #[test]
    fn v2_database_is_upgraded_to_latest_without_losing_data() {
        let dir = tempfile::tempdir().expect("临时目录");
        let path = dir.path().join("nova.db");
        let item = MediaItem {
            parent_index_number: None,
            id: ItemId::new("m1"),
            kind: MediaKind::Movie,
            title: "旧库里的电影".to_owned(),
            sort_title: "旧库里的电影".to_owned(),
            original_title: None,
            year: Some(2001),
            overview: None,
            genres: Vec::new(),
            runtime: None,
            parent_id: Some(ItemId::new("lib-old")),
            index_number: None,
            index_number_end: None,
            child_count: None,
            images: ImageSet::default(),
            user_data: UserData::default(),
            provider_ids: ProviderIds::default(),
            date_created: None,
        };
        {
            // 手工做一个 v2 库（v1 + v2 的 DDL + user_version=2），写入要保住的旧数据。
            let conn = Connection::open(&path).expect("建旧库");
            conn.execute_batch(schema::MIGRATION_V1).expect("建 v1");
            conn.execute_batch(schema::MIGRATION_V2).expect("建 v2");
            conn.pragma_update(None, "user_version", 2_i64)
                .expect("标记 v2");
            conn.execute(
                schema::SQL_UPSERT_SERVER,
                params![
                    "srv-old",
                    codec::enum_to_text(&nova_core::ServerKind::Jellyfin).expect("服务器类型文本"),
                    "旧服务器",
                    "http://127.0.0.1:8096",
                    Option::<String>::None,
                    Option::<String>::None,
                    "{\"state\":\"unauthorized\"}",
                    "zh-CN",
                    1_i64,
                ],
            )
            .expect("写服务器");
            // 旧库的 `items` 没有 v6 才加的 `date_created` 列：这里按旧参数手写
            // （用 `schema::SQL_UPSERT_ITEM` 会写 14 个参数、直接报没有这一列）。
            insert_legacy_item(&conn, &item);
            conn.execute(
                "INSERT INTO mylist (server_id, item_id, added_at) VALUES (?1, ?2, ?3)",
                params!["srv-old", "m1", 20_i64],
            )
            .expect("写收藏");
        }

        let db = Database::open(&path).expect("打开旧库并升级");
        assert_eq!(db.schema_version().expect("读版本"), SCHEMA_VERSION);
        // 旧数据都在。
        let server_id = ServerId::new("srv-old");
        assert!(db.server(&server_id).expect("读服务器").is_some());
        let stored = db
            .item(&server_id, &ItemId::new("m1"))
            .expect("读条目")
            .expect("旧条目还在");
        assert_eq!(stored.title, "旧库里的电影");
        assert_eq!(
            stored.parent_id.as_ref().map(ItemId::as_str),
            Some("lib-old")
        );
        assert!(
            db.in_mylist(&server_id, &ItemId::new("m1"))
                .expect("读收藏"),
            "v2 写入的收藏不能在升级时丢掉"
        );
        // 新表建好了，而且是空的（等下一次刷新 / `set_libraries` 写入）。
        assert!(
            db.libraries(&server_id).expect("读媒体库").is_empty(),
            "升级出来的 libraries 表应当为空"
        );

        // 再次打开是幂等的，版本不回退、数据不变。
        drop(db);
        let db = Database::open(&path).expect("再次打开");
        assert_eq!(db.schema_version().expect("读版本"), SCHEMA_VERSION);
        assert_eq!(db.item_count(&server_id).expect("条目数"), 1);
    }

    /// v3 旧库升到 v4：`libraries` 加 `position` 列，已有行一条不丢，顺序保持
    /// 上一次刷新写入（= 服务端）的顺序。
    ///
    /// v4 之前读回是按显示名排序的。迁移用 `rowid` 回填 `position`：v3 的
    /// `replace_libraries` 先删后插，插入顺序就是服务端顺序。这里故意按
    /// “电影 → 剧集”写入（按显示名排序则是“剧集 → 电影”），迁移后读回必须
    /// 仍是写入顺序。
    #[test]
    fn v3_database_is_upgraded_to_v4_and_keeps_libraries() {
        let dir = tempfile::tempdir().expect("临时目录");
        let path = dir.path().join("nova.db");
        {
            let conn = Connection::open(&path).expect("建旧库");
            conn.execute_batch(schema::MIGRATION_V1).expect("建 v1");
            conn.execute_batch(schema::MIGRATION_V2).expect("建 v2");
            conn.execute_batch(schema::MIGRATION_V3).expect("建 v3");
            conn.pragma_update(None, "user_version", 3_i64)
                .expect("标记 v3");
            conn.execute(
                schema::SQL_UPSERT_SERVER,
                params![
                    "srv-old",
                    codec::enum_to_text(&nova_core::ServerKind::Jellyfin).expect("服务器类型文本"),
                    "旧服务器",
                    "http://127.0.0.1:8096",
                    Option::<String>::None,
                    Option::<String>::None,
                    "{\"state\":\"unauthorized\"}",
                    "zh-CN",
                    1_i64,
                ],
            )
            .expect("写服务器");
            // v3 的插入语句（没有 position 列）。
            conn.execute(
                "INSERT INTO libraries (server_id, id, name, kind, collection_type, item_count)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params!["srv-old", "lib-a", "电影", "movie", "movies", 5_i64],
            )
            .expect("写旧库列表 A（先插入）");
            conn.execute(
                "INSERT INTO libraries (server_id, id, name, kind, collection_type, item_count)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params!["srv-old", "lib-b", "剧集", "series", "tvshows", 3_i64],
            )
            .expect("写旧库列表 B（后插入）");
        }

        let db = Database::open(&path).expect("打开旧库并升级");
        assert_eq!(db.schema_version().expect("读版本"), SCHEMA_VERSION);
        let libraries = db.libraries(&ServerId::new("srv-old")).expect("读媒体库");
        assert_eq!(libraries.len(), 2, "旧库列表一条不能丢");
        // 顺序 = 上一次写入顺序（rowid），而不是显示名序（按名字排会是 lib-b, lib-a）。
        let ids: Vec<&str> = libraries
            .iter()
            .map(|library| library.id.as_str())
            .collect();
        assert_eq!(ids, vec!["lib-a", "lib-b"]);
    }

    /// v5 旧库升到 v6：`date_created` 列建出来、旧行是 NULL 且排最后，索引就位。
    ///
    /// 迁移前（`SCHEMA_VERSION == 5`）：`items` 没有 `date_created` 列，下面的
    /// `upsert_items`（写 14 个参数）会直接报 "table items has no column named
    /// date_created"，`browse_recent` 也会因为 ORDER BY 引用了不存在的列而失败。
    #[test]
    fn v5_database_is_upgraded_to_latest_and_gets_date_created() {
        let dir = tempfile::tempdir().expect("临时目录");
        let path = dir.path().join("nova.db");
        let legacy = MediaItem {
            parent_index_number: None,
            id: ItemId::new("m1"),
            kind: MediaKind::Movie,
            title: "AAA 旧库里的电影".to_owned(),
            sort_title: "AAA 旧库里的电影".to_owned(),
            original_title: None,
            year: Some(2001),
            overview: None,
            genres: Vec::new(),
            runtime: None,
            parent_id: Some(ItemId::new("lib-old")),
            index_number: None,
            index_number_end: None,
            child_count: None,
            images: ImageSet::default(),
            user_data: UserData::default(),
            provider_ids: ProviderIds::default(),
            date_created: None,
        };
        let mut fresh = legacy.clone();
        fresh.id = ItemId::new("m2");
        fresh.title = "ZZZ 新入库的电影".to_owned();
        fresh.sort_title = "ZZZ 新入库的电影".to_owned();
        fresh.date_created = Some(1_700_000_000);
        {
            let conn = Connection::open(&path).expect("建旧库");
            for migration in [
                schema::MIGRATION_V1,
                schema::MIGRATION_V2,
                schema::MIGRATION_V3,
                schema::MIGRATION_V4,
                schema::MIGRATION_V5,
            ] {
                conn.execute_batch(migration).expect("建 v5");
            }
            conn.pragma_update(None, "user_version", 5_i64)
                .expect("标记 v5");
            conn.execute(
                schema::SQL_UPSERT_SERVER,
                params![
                    "srv-old",
                    codec::enum_to_text(&nova_core::ServerKind::Jellyfin).expect("服务器类型文本"),
                    "旧服务器",
                    "http://127.0.0.1:8096",
                    Option::<String>::None,
                    Option::<String>::None,
                    "{\"state\":\"unauthorized\"}",
                    "zh-CN",
                    1_i64,
                ],
            )
            .expect("写服务器");
            // v5 的 `items` 只有 13 个参数（没有 date_created）。
            //
            // 第二行带大写重音字母：v8 回填要在 v5 → v8 连跳时也把它归一化好，
            // 而 SQLite 的 `lower()` 折不了 `É`。
            let mut accented = legacy.clone();
            accented.id = ItemId::new("accent");
            accented.title = "AMÉLIE 旧库里的电影".to_owned();
            accented.sort_title = "amélie 旧库里的电影".to_owned();
            for (item, updated_at) in [(&legacy, 10_i64), (&accented, 30_i64)] {
                conn.execute(
                    "INSERT INTO items (
                        server_id, id, kind, title, sort_title, year, runtime_ms,
                        parent_id, index_number, played, resume_ms, payload, updated_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                    params![
                        "srv-old",
                        item.id.as_str(),
                        codec::enum_to_text(&MediaKind::Movie).expect("枚举文本"),
                        item.title.as_str(),
                        item.sort_key(),
                        item.year.map(i64::from),
                        Option::<i64>::None,
                        "lib-old",
                        Option::<i64>::None,
                        0_i64,
                        0_i64,
                        codec::encode(item).expect("payload"),
                        updated_at,
                    ],
                )
                .expect("写条目");
            }
        }

        let server_id = ServerId::new("srv-old");
        let db = Database::open(&path).expect("打开旧库并升级");
        assert_eq!(db.schema_version().expect("读版本"), SCHEMA_VERSION);
        // v8 的回填：v5 → v8 连跳时，旧行标题里非 ASCII 字母的大小写折叠也要在
        // SQL 预筛里生效（`search_key` 列由 Rust 侧归一化后写回）。
        let hits: Vec<String> = db
            .search_items(
                &server_id,
                &[MediaKind::Movie, MediaKind::Series],
                "amélie",
                10,
            )
            .expect("搜回填过的旧行")
            .into_iter()
            .map(|item| item.id.into_inner())
            .collect();
        assert_eq!(hits, ["accent"], "v5 → v8 连跳后旧行也要搜得到");
        // 旧行照常读出来，入库时间是 NULL（旧 payload 里没有这个字段）。
        let old = db
            .item(&server_id, &ItemId::new("m1"))
            .expect("读条目")
            .expect("条目还在");
        assert_eq!(old.date_created, None);
        // 新列可写，`browse_recent` 的 `ORDER BY date_created` 能跑：没有入库时间
        // 的旧行排在有时间的条目之后。
        db.upsert_items(&server_id, &[fresh], 20).expect("写新条目");
        let ids: Vec<String> = db
            .browse_recent(&server_id, &[MediaKind::Movie, MediaKind::Series], 10)
            .expect("最近添加")
            .into_iter()
            .map(|item| item.id.into_inner())
            .collect();
        assert_eq!(
            ids,
            ["m2", "m1", "accent"],
            "旧行（NULL）排在后面，NULL 之间按标题序"
        );
        // v7 加的 `resume_rank` 列可读可写，旧行是 NULL（旧 payload 里没有服务端
        // Resume 顺序）。
        let rank: Option<i64> = {
            let conn = db.conn().expect("连接");
            conn.query_row(
                "SELECT resume_rank FROM items WHERE server_id = 'srv-old' AND id = 'm1'",
                [],
                |row| row.get(0),
            )
            .expect("读 resume_rank")
        };
        assert_eq!(rank, None, "旧行没有服务端 Resume 顺序");
        assert_eq!(
            db.set_resume_order(&server_id, &[ItemId::new("m1")])
                .expect("写顺序"),
            1,
            "v7 的新列可写"
        );
        let rank: Option<i64> = {
            let conn = db.conn().expect("连接");
            conn.query_row(
                "SELECT resume_rank FROM items WHERE server_id = 'srv-old' AND id = 'm1'",
                [],
                |row| row.get(0),
            )
            .expect("再读 resume_rank")
        };
        assert_eq!(rank, Some(0), "单条列表编号为 0（非 NULL）");
        // 索引就位（新库不再建 `idx_items_updated_at`，旧库升级时删掉）。
        let indexes: Vec<String> = {
            let conn = db.conn().expect("连接");
            let mut stmt = conn
                .prepare(
                    "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'items'",
                )
                .expect("查索引");
            stmt.query_map([], |row| row.get::<_, String>(0))
                .expect("读索引")
                .collect::<rusqlite::Result<Vec<String>>>()
                .expect("收集索引")
        };
        assert!(indexes.iter().any(|name| name == "idx_items_date_created"));
        assert!(!indexes.iter().any(|name| name == "idx_items_updated_at"));
        // 再次打开幂等。
        drop(db);
        let db = Database::open(&path).expect("再次打开");
        assert_eq!(db.schema_version().expect("读版本"), SCHEMA_VERSION);
        assert_eq!(db.item_count(&server_id).expect("条目数"), 3);
    }

    /// v6 旧库升到 v7：`resume_rank` 列建出来、旧行是 NULL；条目一条不丢，
    /// 新列上的两条写入路径（`set_resume_order` / `update_item_watch_state`）都能用。
    ///
    /// 迁移前（`SCHEMA_VERSION == 6`）：`items` 没有 `resume_rank` 列，下面的
    /// `set_resume_order` 会报 "no such column: resume_rank"，
    /// `update_item_watch_state` 的 `SELECT MAX(resume_rank)` 同样失败。
    #[test]
    fn v6_database_is_upgraded_to_latest_and_gets_resume_rank() {
        let dir = tempfile::tempdir().expect("临时目录");
        let path = dir.path().join("nova.db");
        let legacy = MediaItem {
            parent_index_number: None,
            id: ItemId::new("m1"),
            kind: MediaKind::Movie,
            title: "AAA 旧库里的电影".to_owned(),
            sort_title: "AAA 旧库里的电影".to_owned(),
            original_title: None,
            year: Some(2001),
            overview: None,
            genres: Vec::new(),
            runtime: Some(std::time::Duration::from_secs(600)),
            parent_id: Some(ItemId::new("lib-old")),
            index_number: None,
            index_number_end: None,
            child_count: None,
            images: ImageSet::default(),
            user_data: UserData {
                resume_position: std::time::Duration::from_secs(60),
                ..UserData::default()
            },
            provider_ids: ProviderIds::default(),
            date_created: Some(1_700_000_000),
        };
        let mut other = legacy.clone();
        other.id = ItemId::new("m2");
        other.title = "ZZZ 旧库里的电影".to_owned();
        other.sort_title = "ZZZ 旧库里的电影".to_owned();
        other.date_created = Some(1_700_000_100);
        {
            let conn = Connection::open(&path).expect("建旧库");
            for migration in [
                schema::MIGRATION_V1,
                schema::MIGRATION_V2,
                schema::MIGRATION_V3,
                schema::MIGRATION_V4,
                schema::MIGRATION_V5,
                schema::MIGRATION_V6,
            ] {
                conn.execute_batch(migration).expect("建 v6");
            }
            conn.pragma_update(None, "user_version", 6_i64)
                .expect("标记 v6");
            conn.execute(
                schema::SQL_UPSERT_SERVER,
                params![
                    "srv-old",
                    codec::enum_to_text(&nova_core::ServerKind::Jellyfin).expect("服务器类型文本"),
                    "旧服务器",
                    "http://127.0.0.1:8096",
                    Option::<String>::None,
                    Option::<String>::None,
                    "{\"state\":\"unauthorized\"}",
                    "zh-CN",
                    1_i64,
                ],
            )
            .expect("写服务器");
            // v6 的 `items`（有 `date_created`，没有 `resume_rank`）。
            for (item, updated_at) in [(&legacy, 10_i64), (&other, 20_i64)] {
                conn.execute(
                    "INSERT INTO items (
                        server_id, id, kind, title, sort_title, year, runtime_ms,
                        parent_id, index_number, played, resume_ms, payload, updated_at,
                        date_created
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                    params![
                        "srv-old",
                        item.id.as_str(),
                        codec::enum_to_text(&item.kind).expect("枚举文本"),
                        item.title.as_str(),
                        item.sort_key(),
                        item.year.map(i64::from),
                        codec::millis(item.runtime),
                        "lib-old",
                        Option::<i64>::None,
                        0_i64,
                        codec::millis(Some(item.user_data.resume_position)),
                        codec::encode(item).expect("payload"),
                        updated_at,
                        item.date_created,
                    ],
                )
                .expect("写条目");
            }
        }

        let server_id = ServerId::new("srv-old");
        let db = Database::open(&path).expect("打开旧库并升级");
        assert_eq!(db.schema_version().expect("读版本"), SCHEMA_VERSION);
        assert_eq!(
            db.item_count(&server_id).expect("条目数"),
            2,
            "条目一条不丢"
        );
        let ranks: Vec<Option<i64>> = {
            let conn = db.conn().expect("连接");
            let mut stmt = conn
                .prepare("SELECT resume_rank FROM items WHERE server_id = 'srv-old' ORDER BY id")
                .expect("查顺序");
            stmt.query_map([], |row| row.get(0))
                .expect("读顺序")
                .collect::<rusqlite::Result<Vec<_>>>()
                .expect("收集顺序")
        };
        assert_eq!(ranks, vec![None, None], "旧行没有服务端 Resume 顺序");

        let ids = |items: Vec<MediaItem>| -> Vec<String> {
            items
                .into_iter()
                .map(|entry| entry.id.into_inner())
                .collect()
        };
        // 没有顺序时按整体老顺序（`updated_at DESC`）：m2 后写，排在前面。
        assert_eq!(
            ids(db.continue_watching(&server_id, 30).expect("继续观看")),
            vec!["m2", "m1"]
        );
        // 新列可写：服务端 Resume 顺序（m1 最近播放）覆盖它。
        assert_eq!(
            db.set_resume_order(&server_id, &[ItemId::new("m1"), ItemId::new("m2")])
                .expect("写顺序"),
            2
        );
        assert_eq!(
            ids(db.continue_watching(&server_id, 30).expect("继续观看")),
            vec!["m1", "m2"]
        );
        // 播放回拉也能用：把 m2 置顶（`resume_rank = MAX + 1`）。
        let mut fresh = other.clone();
        fresh.user_data.resume_position = std::time::Duration::from_secs(120);
        assert!(
            db.update_item_watch_state(&server_id, &fresh)
                .expect("更新观看状态"),
            "观看状态写入要命中旧行"
        );
        assert_eq!(
            ids(db.continue_watching(&server_id, 30).expect("继续观看")),
            vec!["m2", "m1"],
            "刚播完的置顶"
        );
        // 掉出 Resume 的条目失去顺序：下一次失败前它排在最后。
        assert_eq!(
            db.set_resume_order(&server_id, &[ItemId::new("m1")])
                .expect("再次写顺序"),
            1
        );
        assert_eq!(
            ids(db.continue_watching(&server_id, 30).expect("继续观看")),
            vec!["m1", "m2"],
            "服务端没返回的 m2 不再带着旧编号卡在前面"
        );
        // 再次打开幂等。
        drop(db);
        let db = Database::open(&path).expect("再次打开");
        assert_eq!(db.schema_version().expect("读版本"), SCHEMA_VERSION);
        assert_eq!(db.item_count(&server_id).expect("条目数"), 2);
    }

    /// v7 旧库升到 v8：`search_key` 列建出来后**回填**现有行，回填走 Rust 侧归一化
    /// （`nova_core::fold`），不用 SQLite 的 `lower()`——后者只折 ASCII，`É` 折不成
    /// `é`，回填出来的键仍然搜不到。
    ///
    /// 迁移前（`SCHEMA_VERSION == 7`）：没有 `search_key` 列，标题 `AMÉLIE` 用
    /// `amélie` / `É` 搜不到（SQL 的 `LIKE` 只折 ASCII）。
    #[test]
    fn v7_database_backfills_search_key_for_accented_titles() {
        let dir = tempfile::tempdir().expect("临时目录");
        let path = dir.path().join("nova.db");
        let entries = [(ItemId::new("m1"), "AMÉLIE"), (ItemId::new("m2"), "沙丘")];
        {
            let conn = Connection::open(&path).expect("建旧库");
            for migration in [
                schema::MIGRATION_V1,
                schema::MIGRATION_V2,
                schema::MIGRATION_V3,
                schema::MIGRATION_V4,
                schema::MIGRATION_V5,
                schema::MIGRATION_V6,
                schema::MIGRATION_V7,
            ] {
                conn.execute_batch(migration).expect("建 v7");
            }
            conn.pragma_update(None, "user_version", 7_i64)
                .expect("标记 v7");
            conn.execute(
                schema::SQL_UPSERT_SERVER,
                params![
                    "srv-old",
                    codec::enum_to_text(&nova_core::ServerKind::Jellyfin).expect("服务器类型文本"),
                    "旧服务器",
                    "http://127.0.0.1:8096",
                    Option::<String>::None,
                    Option::<String>::None,
                    "{\"state\":\"unauthorized\"}",
                    "zh-CN",
                    1_i64,
                ],
            )
            .expect("写服务器");
            // v7 的 `items`（14 个参数，没有 `search_key`）。
            for (index, (id, title)) in entries.iter().enumerate() {
                let item = MediaItem {
                    parent_index_number: None,
                    id: id.clone(),
                    kind: MediaKind::Movie,
                    title: (*title).to_owned(),
                    sort_title: (*title).to_owned(),
                    original_title: None,
                    year: Some(2001),
                    overview: None,
                    genres: Vec::new(),
                    runtime: None,
                    parent_id: Some(ItemId::new("lib-old")),
                    index_number: None,
                    index_number_end: None,
                    child_count: None,
                    images: ImageSet::default(),
                    user_data: UserData::default(),
                    provider_ids: ProviderIds::default(),
                    date_created: None,
                };
                conn.execute(
                    "INSERT INTO items (
                        server_id, id, kind, title, sort_title, year, runtime_ms,
                        parent_id, index_number, played, resume_ms, payload, updated_at,
                        date_created
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                    params![
                        "srv-old",
                        item.id.as_str(),
                        codec::enum_to_text(&item.kind).expect("枚举文本"),
                        item.title.as_str(),
                        item.sort_key(),
                        item.year.map(i64::from),
                        Option::<i64>::None,
                        "lib-old",
                        Option::<i64>::None,
                        0_i64,
                        0_i64,
                        codec::encode(&item).expect("payload"),
                        10_i64 + index as i64,
                        item.date_created,
                    ],
                )
                .expect("写条目");
            }
        }

        let server_id = ServerId::new("srv-old");
        let kinds = [MediaKind::Movie, MediaKind::Series];
        let found = |db: &Database, term: &str| -> Vec<String> {
            let mut ids: Vec<String> = db
                .search_items(&server_id, &kinds, term, 10)
                .expect("搜索")
                .into_iter()
                .map(|item| item.id.into_inner())
                .collect();
            ids.sort();
            ids
        };
        let db = Database::open(&path).expect("打开旧库并升级");
        assert_eq!(db.schema_version().expect("读版本"), SCHEMA_VERSION);
        assert_eq!(found(&db, "amélie"), ["m1"], "回填后小写重音词命中旧行");
        assert_eq!(found(&db, "É"), ["m1"], "单个大写重音字符也命中");
        assert_eq!(found(&db, "沙丘"), ["m2"], "中文旧行照旧");
        // 回填写回去的是归一化后的键（不是原样抄一份标题）。
        let key: String = {
            let conn = db.conn().expect("连接");
            conn.query_row("SELECT search_key FROM items WHERE id = 'm1'", [], |row| {
                row.get(0)
            })
            .expect("读 search_key")
        };
        assert_eq!(key, "amélie");
        assert_eq!(db.item_count(&server_id).expect("条目数"), 2, "一条不丢");
        // 再次打开幂等：不重复回填，搜索仍能命中。
        drop(db);
        let db = Database::open(&path).expect("再次打开");
        assert_eq!(db.schema_version().expect("读版本"), SCHEMA_VERSION);
        assert_eq!(db.item_count(&server_id).expect("条目数"), 2);
        assert_eq!(found(&db, "amélie"), ["m1"]);
    }

    /// v4 旧库升到最新（v5 的刮削表 + v6 的 `date_created`）：原数据一条不丢，
    /// 两张刮削表建出来且为空、可写；重复打开幂等。
    ///
    /// 迁移前（`SCHEMA_VERSION == 4`）：`scrape_cache` / `scrape_dismissed` 不存在，
    /// 下面的读 / 写都会直接报错。
    #[test]
    fn v4_database_is_upgraded_to_latest_and_gets_scrape_tables() {
        use crate::{ScrapeRow, ScrapeSource, ScrapeStatus};

        let dir = tempfile::tempdir().expect("临时目录");
        let path = dir.path().join("nova.db");
        let item = MediaItem {
            parent_index_number: None,
            id: ItemId::new("m1"),
            kind: MediaKind::Movie,
            title: "旧库里的电影".to_owned(),
            sort_title: "旧库里的电影".to_owned(),
            original_title: None,
            year: Some(2001),
            overview: None,
            genres: Vec::new(),
            runtime: None,
            parent_id: Some(ItemId::new("lib-old")),
            index_number: None,
            index_number_end: None,
            child_count: None,
            images: ImageSet::default(),
            user_data: UserData::default(),
            provider_ids: ProviderIds::default(),
            date_created: None,
        };
        {
            let conn = Connection::open(&path).expect("建旧库");
            for migration in [
                schema::MIGRATION_V1,
                schema::MIGRATION_V2,
                schema::MIGRATION_V3,
                schema::MIGRATION_V4,
            ] {
                conn.execute_batch(migration).expect("建 v4");
            }
            conn.pragma_update(None, "user_version", 4_i64)
                .expect("标记 v4");
            conn.execute(
                schema::SQL_UPSERT_SERVER,
                params![
                    "srv-old",
                    codec::enum_to_text(&nova_core::ServerKind::Jellyfin).expect("服务器类型文本"),
                    "旧服务器",
                    "http://127.0.0.1:8096",
                    Option::<String>::None,
                    Option::<String>::None,
                    "{\"state\":\"unauthorized\"}",
                    "zh-CN",
                    1_i64,
                ],
            )
            .expect("写服务器");
            // 旧库的 `items` 没有 v6 才加的 `date_created` 列：这里按旧参数手写
            // （用 `schema::SQL_UPSERT_ITEM` 会写 14 个参数、直接报没有这一列）。
            insert_legacy_item(&conn, &item);
            conn.execute(
                schema::SQL_INSERT_LIBRARY,
                params![
                    "srv-old", "lib-old", "电影", "movie", "movies", 1_i64, 0_i64
                ],
            )
            .expect("写媒体库");
        }

        let server_id = ServerId::new("srv-old");
        let item_id = ItemId::new("m1");
        let db = Database::open(&path).expect("打开旧库并升级");
        assert_eq!(db.schema_version().expect("读版本"), SCHEMA_VERSION);
        // 旧数据都在。
        assert_eq!(db.item_count(&server_id).expect("条目数"), 1);
        assert_eq!(db.libraries(&server_id).expect("读媒体库").len(), 1);
        assert_eq!(
            db.item(&server_id, &item_id)
                .expect("读条目")
                .expect("条目还在")
                .title,
            "旧库里的电影"
        );
        // 新表建好了：读是空的、也没被解除匹配。
        assert!(
            db.scrape_rows(&server_id, &item_id)
                .expect("读刮削行")
                .is_empty(),
            "升级出来的 scrape_cache 应当为空"
        );
        assert!(!db.is_dismissed(&server_id, &item_id).expect("读解除标记"));
        assert!(
            db.due_for_scrape(&server_id, &item_id, ScrapeSource::TvMaze, 100)
                .expect("查询是否到期"),
            "没有行时应当到期"
        );
        // 新表可写。
        db.upsert_scrape_row(
            &server_id,
            &item_id,
            &ScrapeRow {
                source: ScrapeSource::Wikipedia,
                external_id: Some("Q1".to_owned()),
                status: ScrapeStatus::Ok,
                overview: Some("简介".to_owned()),
                overview_lang: Some("zh".to_owned()),
                poster_url: None,
                poster_credit: None,
                backdrop_url: None,
                backdrop_credit: None,
                page_url: Some("https://zh.wikipedia.org/wiki/Q1".to_owned()),
                episodes: None,
                fetched_at: 100,
                fail_count: 0,
                next_retry_at: None,
            },
        )
        .expect("写刮削行");

        // 再次打开幂等：版本不回退、数据不变。
        drop(db);
        let db = Database::open(&path).expect("再次打开");
        assert_eq!(db.schema_version().expect("读版本"), SCHEMA_VERSION);
        assert_eq!(db.item_count(&server_id).expect("条目数"), 1);
        assert_eq!(
            db.scrape_rows(&server_id, &item_id)
                .expect("读刮削行")
                .len(),
            1,
            "重复打开不能丢刮削行"
        );
    }
}
