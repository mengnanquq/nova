// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! schema 定义：全部 DDL 与 DML 语句集中在本模块。
//!
//! 约定（全 crate 遵守）：
//!
//! - 所有值都走占位符绑定（`?1`、`?2` …），**从不**把值拼进 SQL 字符串；
//! - 表名、列名只在本模块出现，其他模块只引用这里的语句常量；
//! - 本模块的语句都是静态字面量，不存在运行期拼装。

/// 当前 schema 版本，写入 `PRAGMA user_version`。
pub(crate) const SCHEMA_VERSION: i64 = 8;

/// `preferences` 表里 [`nova_core::UserPreferences`] 的键名。
pub(crate) const PREFERENCES_KEY: &str = "user_preferences";

/// v1 迁移：建表与索引。
///
/// 设计取舍：**归一化少量可查/可排序的列 + `payload` 存完整 `nova_core` 结构的 JSON**。
///
/// - 查询（按父项列子项、按标题排序、"继续观看"过滤）只碰归一化列，能走索引；
/// - 读取永远以 `payload` 为准，所以 `nova-core` 以后给 `MediaItem` / `MediaSource`
///   加字段时，**不需要**写数据库迁移——旧记录缺的字段由 serde 默认值兜底；
/// - 反过来，归一化列只服务于 SQL，不参与重建实体，因此不必和 payload 逐字段同步。
///
/// `updated_at` 是**本地记账**时间（这一行最后一次被写进来的时间），不参与任何
/// 用户可见的排序；「最近添加」看服务端的 `DateCreated`（v6 的 `date_created` 列）。
///
/// 外键：`items` / `sync_state` 挂 `servers`，`sources` 挂 `items`，全部
/// `ON DELETE CASCADE`。级联删除交给 SQLite 而不是手写多表事务，
/// 理由是一处定义、任何删除路径都生效（包括以后直接 `DELETE FROM servers` 的运维手段），
/// 代价只是每个连接必须记得开 `PRAGMA foreign_keys=ON`（见 [`crate::Database`]）。
///
/// `items.parent_id` 故意**不**做自引用外键：增量同步可能先拿到子项再拿到父项，
/// 而删一个季也不应该连带删掉它的集——集的去留由服务端同步决定。
pub(crate) const MIGRATION_V1: &str = "
CREATE TABLE servers (
    id                TEXT PRIMARY KEY NOT NULL,
    kind              TEXT    NOT NULL,
    name              TEXT    NOT NULL,
    base_url          TEXT    NOT NULL,
    version           TEXT,
    user_id           TEXT,
    auth_state        TEXT    NOT NULL,
    metadata_language TEXT    NOT NULL,
    created_at        INTEGER NOT NULL,
    last_seen_at      INTEGER NOT NULL
);

CREATE TABLE items (
    server_id    TEXT    NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
    id           TEXT    NOT NULL,
    kind         TEXT    NOT NULL,
    title        TEXT    NOT NULL,
    sort_title   TEXT    NOT NULL,
    year         INTEGER,
    runtime_ms   INTEGER,
    parent_id    TEXT,
    index_number INTEGER,
    played       INTEGER NOT NULL,
    resume_ms    INTEGER NOT NULL,
    payload      TEXT    NOT NULL,
    updated_at   INTEGER NOT NULL,
    PRIMARY KEY (server_id, id)
);

CREATE TABLE sources (
    server_id TEXT NOT NULL,
    item_id   TEXT NOT NULL,
    id        TEXT NOT NULL,
    payload   TEXT NOT NULL,
    PRIMARY KEY (server_id, item_id, id),
    FOREIGN KEY (server_id, item_id) REFERENCES items(server_id, id) ON DELETE CASCADE
);

CREATE TABLE preferences (
    key   TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
);

CREATE TABLE sync_state (
    server_id    TEXT    NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
    library_id   TEXT    NOT NULL,
    last_sync_at INTEGER NOT NULL,
    cursor       TEXT,
    PRIMARY KEY (server_id, library_id)
);

CREATE TABLE image_cache (
    url_hash  TEXT PRIMARY KEY NOT NULL,
    rel_path  TEXT    NOT NULL,
    bytes     INTEGER NOT NULL,
    last_used INTEGER NOT NULL
);

-- 按父项列子项（含 index_number 排序）。
CREATE INDEX idx_items_parent ON items(server_id, parent_id, index_number);
-- 按标题排序浏览。
CREATE INDEX idx_items_sort_title ON items(server_id, sort_title);
-- 图片缓存的 LRU 淘汰。
CREATE INDEX idx_image_cache_last_used ON image_cache(last_used);
";

// ---------------------------------------------------------------------------
// servers
// ---------------------------------------------------------------------------

/// 写入服务器；`created_at` 只在首次插入时保留。
pub(crate) const SQL_UPSERT_SERVER: &str = "
INSERT INTO servers (
    id, kind, name, base_url, version, user_id,
    auth_state, metadata_language, created_at, last_seen_at
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)
ON CONFLICT(id) DO UPDATE SET
    kind              = excluded.kind,
    name              = excluded.name,
    base_url          = excluded.base_url,
    version           = excluded.version,
    user_id           = excluded.user_id,
    auth_state        = excluded.auth_state,
    metadata_language = excluded.metadata_language,
    last_seen_at      = excluded.last_seen_at
";

/// 只刷新"上次见到"时间。
pub(crate) const SQL_TOUCH_SERVER: &str = "UPDATE servers SET last_seen_at = ?2 WHERE id = ?1";

/// 服务器列表（按显示名排序）。
pub(crate) const SQL_SELECT_SERVERS: &str = "
SELECT id, kind, name, base_url, version, user_id,
       auth_state, metadata_language, created_at, last_seen_at
FROM servers
ORDER BY name COLLATE NOCASE, id
";

/// 按 id 取一台服务器。
pub(crate) const SQL_SELECT_SERVER: &str = "
SELECT id, kind, name, base_url, version, user_id,
       auth_state, metadata_language, created_at, last_seen_at
FROM servers
WHERE id = ?1
";

/// 删除服务器（`items` / `sources` / `sync_state` / `libraries` /
/// `scrape_cache` / `scrape_dismissed` 由外键级联）。
pub(crate) const SQL_DELETE_SERVER: &str = "DELETE FROM servers WHERE id = ?1";

// ---------------------------------------------------------------------------
// items
// ---------------------------------------------------------------------------

/// 写入条目；重复写同一条只更新内容，`updated_at` / `date_created` 另算。
///
/// `updated_at` 是**本地记账**（这条缓存最后一次被写进来的时间），不参与任何
/// 用户可见的排序；`date_created` 是服务端的入库时间，抄进列里只是为了能走索引
/// 排序（见 [`MIGRATION_V6`]）。
///
/// `date_created = COALESCE(excluded.date_created, items.date_created)`：
/// 详情 / 搜索这些端点的响应不一定带 `DateCreated`（`Fields` 没写就不给），
/// 不能把已有的入库时间用 NULL 盖掉——那会让刚点开的片在「最近添加」里掉到最后。
///
/// `resume_rank` **不在**这条语句里：它只由服务端 Resume 顺序（[`SQL_SET_RESUME_RANK`]）
/// 与播放回拉（[`SQL_UPDATE_WATCH_STATE`]）写入，整库同步既不写也不清。
pub(crate) const SQL_UPSERT_ITEM: &str = "
INSERT INTO items (
    server_id, id, kind, title, sort_title, year, runtime_ms,
    parent_id, index_number, played, resume_ms, payload, updated_at, date_created,
    search_key
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
ON CONFLICT(server_id, id) DO UPDATE SET
    kind         = excluded.kind,
    title        = excluded.title,
    search_key   = excluded.search_key,
    sort_title   = excluded.sort_title,
    year         = excluded.year,
    runtime_ms   = excluded.runtime_ms,
    parent_id    = excluded.parent_id,
    index_number = excluded.index_number,
    played       = excluded.played,
    resume_ms    = excluded.resume_ms,
    payload      = excluded.payload,
    updated_at   = excluded.updated_at,
    date_created = COALESCE(excluded.date_created, items.date_created)
";

/// 只更新观看状态（`played` / `resume_ms` / `payload`）并把这条排到「继续观看」
/// 最前（`resume_rank = ?6`，调用方取 [`SQL_NEXT_RESUME_RANK`]），**不动**
/// `updated_at` / `date_created`。
///
/// 退出播放后把服务端回拉的观看状态写回本地（续播点以服务端裁剪结果为准）。
/// `updated_at` 仍是纯本地记账，「最近添加」不会被一次播放打乱。
pub(crate) const SQL_UPDATE_WATCH_STATE: &str = "
UPDATE items SET played = ?3, resume_ms = ?4, payload = ?5, resume_rank = ?6
WHERE server_id = ?1 AND id = ?2
";

/// 下一条「继续观看」顺序号：比现有的都大。
///
/// 刚播完的条目用它写 `resume_rank`，不需要等下一次刷新就排到第一。
pub(crate) const SQL_NEXT_RESUME_RANK: &str =
    "SELECT COALESCE(MAX(resume_rank), 0) + 1 FROM items WHERE server_id = ?1";

/// 服务端 Resume 顺序 → `resume_rank`（数值越大越靠前）。
///
/// 只更新缓存里已有的行（Resume 列表里的新条目会在下一次整库同步 / 详情打开时进来，
/// 这里不做 upsert：列表响应不带 `ParentId`，整行写入会破坏库归属）。
///
/// 写入前调用方先跑 [`SQL_CLEAR_RESUME_RANK`]：服务端这一次没有返回的条目
/// （已经从「继续观看」掉出去）必须失去顺序，否则它会一直带着旧编号卡在行首。
pub(crate) const SQL_SET_RESUME_RANK: &str = "
UPDATE items SET resume_rank = ?3 WHERE server_id = ?1 AND id = ?2
";

/// 清掉一个服务器上所有条目的 `resume_rank`。
///
/// 只在 Resume **成功**之后、写新顺序之前执行：服务端没返回的条目就是不再
/// 「继续观看」的条目，清成 NULL 后按 `updated_at` 的整体老顺序排在后面。
/// Resume 失败 / 离线时一条都不动（见 `refresh::sync_resume_order`）。
pub(crate) const SQL_CLEAR_RESUME_RANK: &str =
    "UPDATE items SET resume_rank = NULL WHERE server_id = ?1 AND resume_rank IS NOT NULL";

/// 读一条条目的 payload。
pub(crate) const SQL_SELECT_ITEM: &str = "
SELECT server_id, id, payload FROM items
WHERE server_id = ?1 AND id = ?2
";

/// 按父项列子项：`index_number` 升序，缺失的排在最后。
pub(crate) const SQL_SELECT_CHILDREN: &str = "
SELECT server_id, id, payload FROM items
WHERE server_id = ?1
  AND ((?2 IS NULL AND parent_id IS NULL) OR parent_id = ?2)
ORDER BY index_number IS NULL, index_number, sort_title
";

/// 跨库、按标题匹配（本地搜索在输入时的即时反馈与离线结果）。
///
/// 匹配在 SQL 侧做，因为库归属写对之后顶层行几乎不存在（`parent_id IS NULL`
/// 只有历史脏数据），不能再用 `children(None)` 拉一小撮再筛；而整库几万行也不
/// 能全读进内存。`LIKE` 的通配符由调用方转义（见
/// [`Database::search_items`](../items/struct.Database.html#method.search_items)），
/// 这里的 `ESCAPE '\\'` 只是告诉 SQLite 用反斜杠做转义符。
///
/// 匹配的是 v8 的 `search_key` 列（写入时用 `nova_core::fold` 归一化过：全角折半角 +
/// `to_lowercase`），**不是** `title`：SQLite 的 `LIKE` / `lower()` 只折 ASCII，
/// 拿 `title` 直接匹配会漏掉 `AMÉLIE` ← `amélie` 这类非 ASCII 大小写，
/// 以及 `ＡＢＣ` ← `abc` 这类全角 / 半角之差。
///
/// `COALESCE(search_key, title)` 只是兜底：回填在 v8 迁移的同一个事务里做完，正常库
/// 不会留下 NULL（真留下了也不会让条目从搜索结果里消失，只是退回旧的 ASCII 口径）。
///
/// 同时下发 `title` 列：SQL 只是预筛，最终语义以 Rust 侧同一口径的
/// `fold(title).contains(fold(term))` 为准（超出 `limit` 之后只计数、不解码 `payload`，
/// 见 [`Database::search_items_with_count`]）。
///
/// 类型过滤仍在 Rust 侧（`MediaKind` 是 `nova-core` 的枚举），索引不需要额外
/// 加：`LIKE '%词%'` 前缀是通配符，任何索引都用不上，扫 `(server_id)` 这一段
/// 已经是最省的读法。
pub(crate) const SQL_SELECT_SEARCH: &str = "
SELECT id, kind, title, payload FROM items
WHERE server_id = ?1
  AND COALESCE(search_key, title) LIKE ?2 ESCAPE '\\'
ORDER BY date_created DESC, sort_title, id
";

/// 同 [`SQL_SELECT_CHILDREN`]，但按**入库时间倒序**（"最近添加"排序）。
///
/// `date_created` 是服务端的 `DateCreated`（v6 列）。SQLite 的 `DESC` 把 NULL
/// 排在最后，所以“服务端没给 / 解析失败”的条目自然落在有时间的条目之后，
/// 再用 `sort_title, id` 兜底保证顺序稳定。
pub(crate) const SQL_SELECT_CHILDREN_RECENT: &str = "
SELECT server_id, id, payload FROM items
WHERE server_id = ?1
  AND ((?2 IS NULL AND parent_id IS NULL) OR parent_id = ?2)
ORDER BY date_created DESC, sort_title, id
";

/// 跨库的顶层条目，按**加入时间倒序**（首页「最近添加」）。
///
/// 不能再用 `parent_id IS NULL` 挑顶层条目：列表刷新把电影 / 剧集的父项写成
/// 所属媒体库（库归属的权威来源），顶层条目的父项基本都不是 NULL。类型过滤在
/// Rust 侧做（`MediaKind` 是 `nova-core` 的枚举），语句本身只负责顺序。
pub(crate) const SQL_SELECT_BROWSE_RECENT: &str = "
SELECT id, kind, payload FROM items
WHERE server_id = ?1
ORDER BY date_created DESC, sort_title, id
";

/// "继续观看"：过滤条件在 SQL 侧完成，等价于 `MediaItem::is_in_progress(min_seconds)`。
///
/// `resume_ms * 100 < runtime_ms * 95` 是 `progress_fraction() < 0.95` 的整数形式
/// （`progress_fraction` 会把比例 clamp 到 1.0，所以 `resume > runtime` 时同样被排除）。
///
/// 顺序：`resume_rank DESC`（服务端 Resume 顺序，最近播放在前）。**不按
/// `last_played_date` 分块**：列表接口不给这个字段，按它排会把「打开过详情」的条目
/// 永远压在「没打开过」的前面，两块之间还会倒挂。没有服务端顺序的行（旧缓存、
/// 刷新失败、Resume 不支持的服务器）统一退回 v6 之前的整体顺序
/// `updated_at DESC, sort_title`；`resume_rank IS NULL` 先把有顺序的排在前面。
///
/// 过滤后只剩几十行，这里的临时排序很便宜，不需要为 `updated_at` 再保留索引
/// （v6 已删掉 `idx_items_updated_at`）。
pub(crate) const SQL_SELECT_IN_PROGRESS: &str = "
SELECT server_id, id, payload FROM items
WHERE server_id = ?1
  AND played = 0
  AND runtime_ms > 0
  AND resume_ms >= ?2
  AND resume_ms * 100 < runtime_ms * 95
ORDER BY resume_rank IS NULL, resume_rank DESC, updated_at DESC, sort_title, id
";

/// 某个服务器的条目总数。
pub(crate) const SQL_COUNT_ITEMS: &str = "SELECT COUNT(*) FROM items WHERE server_id = ?1";

/// 某个父项下的条目 id 与类型（只读 id 列，不碰 payload）。
///
/// 用于刷新后清理过期条目："这个库里现在还有哪些电影 / 剧集"只需要 id 与类型，
/// 类型过滤放在调用方做（`MediaKind` 是 `nova-core` 的枚举，SQL 里没有它）。
pub(crate) const SQL_SELECT_CHILD_ID_KINDS: &str = "
SELECT id, kind FROM items WHERE server_id = ?1 AND parent_id = ?2
";

/// 父项已不可用的条目（归属坏掉、层级断掉，或父项已被删）。
///
/// 取"没有非空父项指向本地条目"的行，判定交给调用方（电影 / 剧集要再看父项
/// 是否是媒体库；季 / 集只要父项不是本地条目就算断了）——
/// 见 [`Database::unreachable_item_ids`](../items/struct.Database.html)。
///
/// 媒体库本身不在 `items` 表里（v3 的 `libraries` 表不参与这条查询），所以这里的子查询
/// 查不到库 id，调用方必须用当前库列表把它们排除，否则会把整个库的条目当成悬空。
/// `parent_id = ''`（空串）也算不可用：它既不是库也不是条目，任何视图都查不到。
pub(crate) const SQL_SELECT_UNREACHABLE_ID_KINDS: &str = "
SELECT id, kind, parent_id FROM items
WHERE server_id = ?1
  AND (parent_id IS NULL
       OR parent_id NOT IN (SELECT id FROM items WHERE server_id = ?1))
";

/// 清理批次用的**连接级**临时表（其它连接看不见）。
///
/// - `prune_seeds`：这一批要删的条目 id（由调用方给出）；
/// - `prune_tree`：把它们在 `items` 里的后代一起展开后的 id 集合。
///
/// 为什么不用"一条递归 `DELETE`"：实测那样删除 3.3 万行要十分钟以上（`IN (子查询)`
/// 被当成相关性求值，退化成二次复杂度），而"先展开进临时表、再按 id 逐条删"是
/// 0.4 秒。
pub(crate) const SQL_CREATE_PRUNE_TABLES: &str = "
CREATE TEMP TABLE IF NOT EXISTS prune_seeds (id TEXT PRIMARY KEY);
CREATE TEMP TABLE IF NOT EXISTS prune_tree (id TEXT PRIMARY KEY);
";

/// 清空上一批种子与展开结果。
pub(crate) const SQL_CLEAR_PRUNE_SEEDS: &str = "DELETE FROM prune_seeds";

/// 清空上一批展开结果。
pub(crate) const SQL_CLEAR_PRUNE_TREE: &str = "DELETE FROM prune_tree";

/// 放入一条种子 id（重复放入无副作用）。
pub(crate) const SQL_INSERT_PRUNE_SEED: &str = "INSERT OR IGNORE INTO prune_seeds (id) VALUES (?1)";

/// 把种子及其全部后代（剧集 → 季 → 集）展开进 `prune_tree`。
///
/// `items.parent_id` 没有自引用外键（理由见 [`MIGRATION_V1`] 的注释），级联只能
/// 在这里显式递归。
///
/// **`CROSS JOIN` 是性能要求，不是写法偏好**：用普通的 `JOIN ... ON` 时 SQLite
/// 会把 `items` 当外层循环、只用 `(server_id)` 前缀扫索引，每行递归都把整表扫一遍
/// ——实测 3.3 万条要 9 分钟。`CROSS JOIN` 固定连接顺序（种子表在外层），内层走
/// `(server_id, parent_id)` 精确探针，同样的数据 50 毫秒。
pub(crate) const SQL_EXPAND_PRUNE_TREE: &str = "
WITH RECURSIVE subtree(id) AS (
    SELECT id FROM items WHERE server_id = ?1 AND id IN (SELECT id FROM prune_seeds)
    UNION
    SELECT child.id FROM subtree CROSS JOIN items child
        ON child.parent_id = subtree.id
    WHERE child.server_id = ?1
)
INSERT OR IGNORE INTO prune_tree (id) SELECT id FROM subtree
";

/// 展开后的待删 id（逐条按主键删除才是线性的）。
pub(crate) const SQL_SELECT_PRUNE_TREE: &str = "SELECT id FROM prune_tree";

/// 按主键删一条条目；`sources` 由外键级联。
pub(crate) const SQL_DELETE_ITEM_BY_ID: &str = "
DELETE FROM items WHERE server_id = ?1 AND id = ?2
";

// ---------------------------------------------------------------------------
// sources
// ---------------------------------------------------------------------------

/// 写入可播放资源；外键要求所属条目已存在。
pub(crate) const SQL_UPSERT_SOURCE: &str = "
INSERT INTO sources (server_id, item_id, id, payload)
VALUES (?1, ?2, ?3, ?4)
ON CONFLICT(server_id, item_id, id) DO UPDATE SET payload = excluded.payload
";

/// 列出一条条目的全部资源。
pub(crate) const SQL_SELECT_SOURCES: &str = "
SELECT server_id, item_id, id, payload FROM sources
WHERE server_id = ?1 AND item_id = ?2
ORDER BY id
";

/// 某个服务器的资源总数。
pub(crate) const SQL_COUNT_SOURCES: &str = "SELECT COUNT(*) FROM sources WHERE server_id = ?1";

// ---------------------------------------------------------------------------
// preferences
// ---------------------------------------------------------------------------

/// 写入用户偏好（单键）。
pub(crate) const SQL_UPSERT_PREFERENCES: &str = "
INSERT INTO preferences (key, value) VALUES (?1, ?2)
ON CONFLICT(key) DO UPDATE SET value = excluded.value
";

/// 读用户偏好。
pub(crate) const SQL_SELECT_PREFERENCES: &str = "SELECT value FROM preferences WHERE key = ?1";

// ---------------------------------------------------------------------------
// sync_state
// ---------------------------------------------------------------------------

/// 写入媒体库同步游标。
pub(crate) const SQL_UPSERT_SYNC_STATE: &str = "
INSERT INTO sync_state (server_id, library_id, last_sync_at, cursor)
VALUES (?1, ?2, ?3, ?4)
ON CONFLICT(server_id, library_id) DO UPDATE SET
    last_sync_at = excluded.last_sync_at,
    cursor       = excluded.cursor
";

/// 读一个媒体库的同步游标。
pub(crate) const SQL_SELECT_SYNC_STATE: &str = "
SELECT server_id, library_id, last_sync_at, cursor FROM sync_state
WHERE server_id = ?1 AND library_id = ?2
";

// ---------------------------------------------------------------------------
// image_cache
// ---------------------------------------------------------------------------

/// 记录一张已落盘的图片。
pub(crate) const SQL_UPSERT_IMAGE: &str = "
INSERT INTO image_cache (url_hash, rel_path, bytes, last_used)
VALUES (?1, ?2, ?3, ?4)
ON CONFLICT(url_hash) DO UPDATE SET
    rel_path  = excluded.rel_path,
    bytes     = excluded.bytes,
    last_used = excluded.last_used
";

/// 刷新使用时间（LRU 用）。
pub(crate) const SQL_TOUCH_IMAGE: &str =
    "UPDATE image_cache SET last_used = ?2 WHERE url_hash = ?1";

/// 读一条图片缓存记录。
pub(crate) const SQL_SELECT_IMAGE: &str = "
SELECT url_hash, rel_path, bytes, last_used FROM image_cache WHERE url_hash = ?1
";

/// 缓存占用总字节数。
pub(crate) const SQL_SUM_IMAGE_BYTES: &str = "SELECT COALESCE(SUM(bytes), 0) FROM image_cache";

/// 按 LRU 顺序（最久未使用在前）列出全部记录。
pub(crate) const SQL_SELECT_IMAGES_BY_LRU: &str = "
SELECT url_hash, rel_path, bytes, last_used FROM image_cache
ORDER BY last_used, rowid
";

/// 淘汰一条记录。
pub(crate) const SQL_DELETE_IMAGE: &str = "DELETE FROM image_cache WHERE url_hash = ?1";

/// v2：本地「我的列表」。
///
/// 只存"这台服务器上的哪个条目被用户加入列表"以及加入时间，不同步到服务端
/// （服务端收藏要走 provider 的写接口，尚未实现）。放在本地的好处是它**真的
/// 会持久化**，而不是详情页里一个刷新就归零的开关。
pub(crate) const MIGRATION_V2: &str = "
CREATE TABLE mylist (
    server_id TEXT    NOT NULL,
    item_id   TEXT    NOT NULL,
    added_at  INTEGER NOT NULL,
    PRIMARY KEY (server_id, item_id)
);
";

/// v3：持久化服务端媒体库列表。
///
/// 以前媒体库只存在 `nova_app::Local` 的内存里（`set_libraries`），进程一退就没了：
/// 离线启动时标签只能靠"缓存里有条目就合成一个「全部」"兜底，真实库名（电影 /
/// 动画电影 / 剧集）看不到。列表本身是服务端结构的本地副本，条目才是缓存；但
/// 它决定顶部标签与库页的 `ParentId`，没有它离线浏览只能退化。
///
/// `kind` 存 `MediaKind` 的 serde 文本（与 `items.kind` 同一编码，见
/// `crate::codec::enum_to_text`）；`collection_type` 保留服务端原值（`movies` /
/// `tvshows`），`item_count` 服务端没给就是 NULL。
pub(crate) const MIGRATION_V3: &str = "
CREATE TABLE libraries (
    server_id       TEXT NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
    id              TEXT NOT NULL,
    name            TEXT NOT NULL,
    kind            TEXT NOT NULL,
    collection_type TEXT,
    item_count      INTEGER,
    PRIMARY KEY (server_id, id)
);
";

/// v4：媒体库保存**服务端顺序**。
///
/// v3 按 `name` 排序读回，而服务端的 `/Users/{id}/Views` 是另一种顺序：离线启动
/// （读回持久化列表）与在线刷新后的顶栏标签顺序不一致，用户刚形成的肌肉记忆
/// 会被一次后台刷新打乱（真机 R6-8）。`position` 是服务端返回顺序（0 起）。
///
/// 旧库用 `rowid` 回填：v3 的 `replace_libraries` 是“先删后插”，插入顺序就是
/// 上一次刷新拿到的服务端顺序，`rowid` 单调递增地记录了它（v3 的 INSERT 带
/// `ON CONFLICT DO UPDATE`，但前置 DELETE 已经清空同一服务器的行，不会走 UPDATE）。
/// 因此升级后旧库也能立即保持上一次刷新后的顺序，不用等下一次刷新才对齐。
///
/// 之后的顺序以显式 `position` 列为准：新写入由 `replace_libraries` 按切片序号
/// 赋值（见 `libraries.rs`），不再依赖 `rowid`（插入语句变化 / 分批写入时它不可靠）。
pub(crate) const MIGRATION_V4: &str = "
ALTER TABLE libraries ADD COLUMN position INTEGER NOT NULL DEFAULT 0;

UPDATE libraries SET position = (
    SELECT COUNT(*) FROM libraries AS earlier
    WHERE earlier.server_id = libraries.server_id
      AND earlier.rowid < libraries.rowid
);
";

/// v5：客户端刮削缓存与「解除匹配」标记。
///
/// 服务端没给海报 / 简介 / 剧照时，Nova 自己（按外部 id）去 TVmaze / Wikipedia /
/// TMDB 查。结果只用于本地显示，不写回服务端。
///
/// `scrape_cache` 每个**条目 × 来源**一行：
///
/// - `source` 取 `tvmaze` / `wikipedia` / `tmdb`（枚举文本列，与 `items.kind` 同一编码）；
/// - `status` 取 `ok` / `no_match` / `error`，`fail_count` + `next_retry_at` 只服务于退避；
/// - `poster_credit` / `backdrop_credit` / `episodes` 是 JSON 文本列（可为 NULL）：
///   署名字段与「（季,集）→ 剧照」的结构由 `nova-scrape` 定义，本层只原样存取；
/// - `page_url` 是署名要链回的来源页面。
///
/// `scrape_dismissed` 是用户「解除匹配」的标记：有标记的条目不再显示刮削结果、
/// 也不再发请求；「重新自动匹配」清掉它。两者都挂 `items(server_id, id)` 外键，
/// 删条目 / 删服务器时级联删除（`prune_unreachable` 走的就是 `delete_items`）。
///
/// 与 `mylist` 不同：这两个表存的都是可重建的缓存（重新刮削即可取回），
/// 所以跟条目一起删是正确行为。
pub(crate) const MIGRATION_V5: &str = "
CREATE TABLE scrape_cache (
    server_id       TEXT    NOT NULL,
    item_id         TEXT    NOT NULL,
    source          TEXT    NOT NULL,
    external_id     TEXT,
    status          TEXT    NOT NULL,
    overview        TEXT,
    overview_lang   TEXT,
    poster_url      TEXT,
    poster_credit   TEXT,
    backdrop_url    TEXT,
    backdrop_credit TEXT,
    page_url        TEXT,
    episodes        TEXT,
    fetched_at      INTEGER NOT NULL,
    fail_count      INTEGER NOT NULL DEFAULT 0,
    next_retry_at   INTEGER,
    PRIMARY KEY (server_id, item_id, source),
    FOREIGN KEY (server_id, item_id) REFERENCES items(server_id, id) ON DELETE CASCADE
);

CREATE TABLE scrape_dismissed (
    server_id    TEXT    NOT NULL,
    item_id      TEXT    NOT NULL,
    dismissed_at INTEGER NOT NULL,
    PRIMARY KEY (server_id, item_id),
    FOREIGN KEY (server_id, item_id) REFERENCES items(server_id, id) ON DELETE CASCADE
);
";

/// v6：把服务端的**入库时间**（`DateCreated`）抄成一列，并停用 `updated_at` 索引。
///
/// 背景：`updated_at` 是本地写库时间（秒级）。整库同步在一次调用里写完全库，
/// 所有条目落在同一秒，`ORDER BY updated_at DESC, sort_title` 实际退化成标题序；
/// 而详情刷新 / 搜索命中 / `NextUp` 补条目又各自写 `unix_now()`，点开过详情的片
/// 会跳到「最近添加」最前。现在排序改用服务端的 `DateCreated`（unix 秒，解析不出
/// 就是 NULL），`updated_at` 退化为纯本地记账。
///
/// 旧行的 `date_created` 是 NULL（旧 payload 里根本没有这个字段，没法回填），
/// 表现是顺序退化为 `sort_title`——与升级前的实际效果一致，下一次整库同步就把
/// 真实时间写进来。`DESC` 在 SQLite 里把 NULL 排最后，所以“没时间”的条目不会
/// 拦住有时间的条目。
///
/// 为什么不直接 `json_extract(payload, '$.date_created')` 排序：真机库副本
/// （9978 行）实测一次排序 18–20ms，加了列之后（走 `idx_items_date_created`）
/// 5ms 左右，而且每次首页重建都要跑一遍；这里跟其它可排序字段一样，摊平成列。
///
/// `idx_items_updated_at` 一并删掉：那一条索引只服务于“按 `updated_at` 排序”，
/// 而那条路径已经全部改成 `date_created`，留着只会拖慢写入。
pub(crate) const MIGRATION_V6: &str = "
ALTER TABLE items ADD COLUMN date_created INTEGER;

CREATE INDEX idx_items_date_created ON items(server_id, date_created);

DROP INDEX IF EXISTS idx_items_updated_at;
";

/// v7：把「继续观看」的顺序落成列。
///
/// 背景：Emby 4.x 的**列表**响应（`/Items`、`Filters=IsResumable`）一律不带
/// `UserData.LastPlayedDate`，只有单条详情端点给；但 `/Users/{id}/Items/Resume`
/// 按最后播放时间倒序返回（实测：35 条续播，顺序与逐条详情的 `LastPlayedDate`
/// 完全一致）。所以顺序只能“抄服务端的顺序”。
///
/// `resume_rank`：服务端 Resume 顺序的编号（越大越靠前，见 [`SQL_SET_RESUME_RANK`]）。
/// 整库同步不碰这一列，所以刷新一次顺序不会丢；每次 Resume 成功后整批重编号，
/// 掉出列表的条目清成 NULL（[`SQL_CLEAR_RESUME_RANK`]）。
///
/// 不回填：旧 payload 里没有这个字段（真机 9991 行里 0 条），回填结果注定全是
/// NULL，没有意义。旧行在下一次刷新拿到 Resume 顺序时自然补齐。
///
/// 播放时间**不**单独占一列：它已经在 `payload`（`MediaItem::user_data`）里，
/// 没有任何生产代码按列读它，多一列只是多一份要同步的状态。
pub(crate) const MIGRATION_V7: &str = "
ALTER TABLE items ADD COLUMN resume_rank INTEGER;
";

/// v8：给标题匹配加一列归一化后的搜索键。
///
/// 背景：本地搜索原来用 `title LIKE '%词%'` 预筛，而 SQLite 的 `LIKE` 与 `lower()`
/// **只折 ASCII 大小写**。标题 `AMÉLIE` 存的是 `É`，查询 `amélie` 里的 `é` 在
/// 字节上不相等，Rust 侧再精确也没用——行根本没被选出来。全角字母（`ＡＢＣ` ←
/// `abc`）同理。
///
/// 所以写入时把标题折成 `search_key`（口径见 `nova_core::fold`：全角 ASCII 折半角 +
/// `to_lowercase`），SQL 只对这个已经折好的串做 `LIKE`，Rust 侧再用同一个口径复核。
///
/// 为什么是**列**而不是注册 SQLite 自定义函数（`rusqlite` 的
/// `create_scalar_function`）：
///
/// - 自定义函数要在**每个连接**上注册（`Database` 每次 `open` 都得记得做一遍），
///   漏掉一处就是悄悄退回 ASCII 口径；
/// - `LIKE` 里套函数意味着每扫一行都要跨 FFI 回调进 Rust 再折一次标题（回填之外的
///   每一次搜索的每一行），而列只在**写入时**付一次成本；
/// - 加列之后 SQL 侧仍然一个索引都用不上（`%词%` 前缀是通配符），但匹配字符串更短、
///   不需要回调，全表扫的常数更小。
///
/// **必须回填**（`database::migrate` 在同一个事务里做）：新列默认 NULL，
/// 不填的话所有旧行都匹配不上 `search_key`。回填走 Rust 的 `nova_core::fold`，
/// 不能用 SQL 的 `lower(title)`——那正是这次要绕开的 ASCII 限制。
/// 回填是一次性的 O(行数) 成本（与 `ALTER` 在同一个事务里），耗时量级见
/// `docs/architecture.md` 的 v8 一节；这里不写具体数字，免得测试机器一换就过期。
pub(crate) const MIGRATION_V8: &str = "
ALTER TABLE items ADD COLUMN search_key TEXT;
";

/// v8 回填用：读出现有行的标题（整份先读进内存，因为同一连接上不能边读边写）。
pub(crate) const SQL_SELECT_TITLES: &str = "SELECT server_id, id, title FROM items";

/// v8 回填用：把 Rust 侧归一化好的搜索键写回一行。
pub(crate) const SQL_SET_SEARCH_KEY: &str =
    "UPDATE items SET search_key = ?3 WHERE server_id = ?1 AND id = ?2";

// ---------------------------------------------------------------------------
// libraries
// ---------------------------------------------------------------------------

/// 覆盖一台服务器的媒体库列表（先删后插，调用方负责放进事务）。
pub(crate) const SQL_DELETE_LIBRARIES: &str = "DELETE FROM libraries WHERE server_id = ?1";

/// 写入一个媒体库（`position` = 服务端返回顺序，0 起）。
pub(crate) const SQL_INSERT_LIBRARY: &str = "
INSERT INTO libraries (server_id, id, name, kind, collection_type, item_count, position)
VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
ON CONFLICT(server_id, id) DO UPDATE SET
    name            = excluded.name,
    kind            = excluded.kind,
    collection_type = excluded.collection_type,
    item_count      = excluded.item_count,
    position        = excluded.position
";

/// 列出一台服务器的媒体库（按服务端返回顺序）。
pub(crate) const SQL_SELECT_LIBRARIES: &str = "
SELECT id, name, kind, collection_type, item_count FROM libraries
WHERE server_id = ?1
ORDER BY position, name COLLATE NOCASE, id
";

// ---------------------------------------------------------------------------
// scrape_cache / scrape_dismissed
// ---------------------------------------------------------------------------

/// 写入一条刮削结果（同一条目同一来源只保留一行）。
///
/// 成功拉取后调用：`fail_count` 与 `next_retry_at` 由调用方按行里的值重置。
///
/// 用 `INSERT … SELECT … WHERE NOT EXISTS` 而不是裸 `VALUES`：dismiss 之后才回来的
/// 在途请求会在一条语句里被拒绝（写 0 行），不会把已删掉的行写回去。
/// `SELECT` 后面必须带一个 `WHERE`（SQLite 规定），否则解析器无法区分 `ON` 是
/// `ON CONFLICT` 还是 JOIN 的 ON。
pub(crate) const SQL_UPSERT_SCRAPE_ROW: &str = "
INSERT INTO scrape_cache (
    server_id, item_id, source, external_id, status, overview, overview_lang,
    poster_url, poster_credit, backdrop_url, backdrop_credit, page_url, episodes,
    fetched_at, fail_count, next_retry_at
)
SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16
WHERE NOT EXISTS (
    SELECT 1 FROM scrape_dismissed WHERE server_id = ?1 AND item_id = ?2
)
ON CONFLICT(server_id, item_id, source) DO UPDATE SET
    external_id     = excluded.external_id,
    status          = excluded.status,
    overview        = excluded.overview,
    overview_lang   = excluded.overview_lang,
    poster_url      = excluded.poster_url,
    poster_credit   = excluded.poster_credit,
    backdrop_url    = excluded.backdrop_url,
    backdrop_credit = excluded.backdrop_credit,
    page_url        = excluded.page_url,
    episodes        = excluded.episodes,
    fetched_at      = excluded.fetched_at,
    fail_count      = excluded.fail_count,
    next_retry_at   = excluded.next_retry_at
";

/// 读一条条目的全部来源（按 `source` 排序，结果稳定）。
pub(crate) const SQL_SELECT_SCRAPE_ROWS: &str = "
SELECT source, external_id, status, overview, overview_lang, poster_url, poster_credit,
       backdrop_url, backdrop_credit, page_url, episodes, fetched_at, fail_count, next_retry_at
FROM scrape_cache
WHERE server_id = ?1 AND item_id = ?2
ORDER BY source
";

/// 一次读出多个条目（列表可见页用）；`?2` 是条目 id 的 JSON 数组。
///
/// 不用运行期拼 `IN (?, ?, …)`：本模块的语句都是静态字面量（见模块文档），
/// `json_each` 让占位符个数保持固定。
pub(crate) const SQL_SELECT_SCRAPE_ROWS_FOR: &str = "
SELECT item_id, source, external_id, status, overview, overview_lang, poster_url, poster_credit,
       backdrop_url, backdrop_credit, page_url, episodes, fetched_at, fail_count, next_retry_at
FROM scrape_cache
WHERE server_id = ?1 AND item_id IN (SELECT value FROM json_each(?2))
ORDER BY item_id, source
";

/// 一次读出多个条目的刮削行，**不读 `episodes` 列**（列表可见页用）。
///
/// 剧集行里的 `episodes` 是「（季,集）→ 剧照」的整份 JSON（327 集实测 50–150 KiB），
/// 列表页一张卡只需要海报 / 简介，连它一起读等于为每张卡解码几十 KiB。
/// 这里把该列固定成 NULL，行结构与 [`SQL_SELECT_SCRAPE_ROWS_FOR`] 保持一致。
pub(crate) const SQL_SELECT_SCRAPE_ROWS_SUMMARY_FOR: &str = "
SELECT item_id, source, external_id, status, overview, overview_lang, poster_url, poster_credit,
       backdrop_url, backdrop_credit, page_url, NULL, fetched_at, fail_count, next_retry_at
FROM scrape_cache
WHERE server_id = ?1 AND item_id IN (SELECT value FROM json_each(?2))
ORDER BY item_id, source
";

/// 一条刮削行的重试状态（失败计数 / 下次重试时间）。
pub(crate) const SQL_SELECT_SCRAPE_RETRY: &str = "
SELECT fail_count, next_retry_at FROM scrape_cache
WHERE server_id = ?1 AND item_id = ?2 AND source = ?3
";

/// 记一次失败：只改状态、失败计数与下次重试时间，不动已缓存的内容与 `fetched_at`。
///
/// 新插入的行 `fetched_at` 写 **0**（从未成功），不用 `now`：这一列只表示最近一次
/// 成功，写 `now` 会让「按时间清缓存」误判（见 `scrape.rs` 模块文档）。
///
/// 同样带 `NOT EXISTS … scrape_dismissed` 判断：已解除匹配的条目连失败都不记（否则
/// 会把行写回去，并在界面上重新变成「有刮削结果」）。
pub(crate) const SQL_UPSERT_SCRAPE_FAILURE: &str = "
INSERT INTO scrape_cache (server_id, item_id, source, status, fetched_at, fail_count, next_retry_at)
SELECT ?1, ?2, ?3, ?4, 0, ?5, ?6
WHERE NOT EXISTS (
    SELECT 1 FROM scrape_dismissed WHERE server_id = ?1 AND item_id = ?2
)
ON CONFLICT(server_id, item_id, source) DO UPDATE SET
    status        = excluded.status,
    fail_count    = excluded.fail_count,
    next_retry_at = excluded.next_retry_at
";

/// 删一条条目的全部刮削行（解除匹配 / 重新自动匹配）。
pub(crate) const SQL_DELETE_SCRAPE_ROWS: &str = "
DELETE FROM scrape_cache WHERE server_id = ?1 AND item_id = ?2
";

/// 标记「解除匹配」。
pub(crate) const SQL_UPSERT_SCRAPE_DISMISSED: &str = "
INSERT INTO scrape_dismissed (server_id, item_id, dismissed_at)
VALUES (?1, ?2, ?3)
ON CONFLICT(server_id, item_id) DO UPDATE SET dismissed_at = excluded.dismissed_at
";

/// 取消「解除匹配」。
pub(crate) const SQL_DELETE_SCRAPE_DISMISSED: &str = "
DELETE FROM scrape_dismissed WHERE server_id = ?1 AND item_id = ?2
";

/// 读「解除匹配」的标记时间。
pub(crate) const SQL_SELECT_SCRAPE_DISMISSED: &str = "
SELECT dismissed_at FROM scrape_dismissed WHERE server_id = ?1 AND item_id = ?2
";

/// 列出某个来源的全部缓存行（按条款清缓存时先取出来，删图片文件用）。
///
/// 语句里没有 `server_id`：与 [`SQL_PURGE_SCRAPE_SOURCE`] 同一口径（见 `scrape.rs`
/// 模块文档）。列顺序与 [`SQL_SELECT_SCRAPE_ROWS`] 相同，只是前面多了 `server_id` /
/// `item_id`。
pub(crate) const SQL_SELECT_SCRAPE_ROWS_BY_SOURCE: &str = "
SELECT server_id, item_id, source, external_id, status, overview, overview_lang, poster_url,
       poster_credit, backdrop_url, backdrop_credit, page_url, episodes, fetched_at, fail_count,
       next_retry_at
FROM scrape_cache
WHERE source = ?1
ORDER BY server_id, item_id
";

/// 列出某个来源里「内容已过期」的行（`0 < fetched_at < ?2`），顺序同
/// [`SQL_SELECT_SCRAPE_ROWS_BY_SOURCE`]。
pub(crate) const SQL_SELECT_SCRAPE_ROWS_BY_SOURCE_OLDER_THAN: &str = "
SELECT server_id, item_id, source, external_id, status, overview, overview_lang, poster_url,
       poster_credit, backdrop_url, backdrop_credit, page_url, episodes, fetched_at, fail_count,
       next_retry_at
FROM scrape_cache
WHERE source = ?1 AND fetched_at > 0 AND fetched_at < ?2
ORDER BY server_id, item_id
";

/// 一次读出多个条目里已「解除匹配」的 id（`?2` 是条目 id 的 JSON 数组）。
pub(crate) const SQL_SELECT_SCRAPE_DISMISSED_FOR: &str = "
SELECT item_id FROM scrape_dismissed
WHERE server_id = ?1 AND item_id IN (SELECT value FROM json_each(?2))
";

/// 删掉某个来源的全部缓存行（删 key / 条款要求清空时用）。
///
/// 语句里没有 `server_id`：同一来源的缓存不分服务器（见 `scrape.rs` 模块文档）。
pub(crate) const SQL_PURGE_SCRAPE_SOURCE: &str = "
DELETE FROM scrape_cache WHERE source = ?1
";

/// 只删某个来源里旧的**成功**行（`status` 与时间都由调用方传入）。
///
/// `fetched_at` 只表示最近一次成功，所以失败行不受影响（见 `scrape.rs` 模块文档）。
pub(crate) const SQL_PURGE_SCRAPE_OLDER_THAN: &str = "
DELETE FROM scrape_cache WHERE source = ?1 AND fetched_at > 0 AND fetched_at < ?2
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statements_have_no_value_interpolation() {
        // 守卫用的小测试：所有语句都只应包含 `?N` 占位符，不应出现引号包裹的字面量值。
        // 这不是完整的 SQL 解析，只是防止以后有人图省事把 URL / 标题拼进语句。
        for sql in [
            SQL_UPSERT_SERVER,
            SQL_TOUCH_SERVER,
            SQL_SELECT_SERVERS,
            SQL_SELECT_SERVER,
            SQL_DELETE_SERVER,
            SQL_UPSERT_ITEM,
            SQL_SELECT_ITEM,
            SQL_SELECT_CHILDREN,
            SQL_SELECT_SEARCH,
            SQL_SELECT_IN_PROGRESS,
            SQL_COUNT_ITEMS,
            SQL_SELECT_CHILD_ID_KINDS,
            SQL_SELECT_UNREACHABLE_ID_KINDS,
            SQL_CREATE_PRUNE_TABLES,
            SQL_CLEAR_PRUNE_SEEDS,
            SQL_CLEAR_PRUNE_TREE,
            SQL_INSERT_PRUNE_SEED,
            SQL_EXPAND_PRUNE_TREE,
            SQL_SELECT_PRUNE_TREE,
            SQL_DELETE_ITEM_BY_ID,
            SQL_UPSERT_SOURCE,
            SQL_SELECT_SOURCES,
            SQL_COUNT_SOURCES,
            SQL_UPSERT_PREFERENCES,
            SQL_SELECT_PREFERENCES,
            SQL_DELETE_LIBRARIES,
            SQL_INSERT_LIBRARY,
            SQL_SELECT_LIBRARIES,
            SQL_UPSERT_SYNC_STATE,
            SQL_SELECT_SYNC_STATE,
            SQL_UPSERT_SCRAPE_ROW,
            SQL_SELECT_SCRAPE_ROWS,
            SQL_SELECT_SCRAPE_ROWS_FOR,
            SQL_SELECT_SCRAPE_ROWS_SUMMARY_FOR,
            SQL_SELECT_SCRAPE_RETRY,
            SQL_UPSERT_SCRAPE_FAILURE,
            SQL_DELETE_SCRAPE_ROWS,
            SQL_UPSERT_SCRAPE_DISMISSED,
            SQL_DELETE_SCRAPE_DISMISSED,
            SQL_SELECT_SCRAPE_DISMISSED,
            SQL_PURGE_SCRAPE_SOURCE,
            SQL_PURGE_SCRAPE_OLDER_THAN,
            SQL_SELECT_SCRAPE_ROWS_BY_SOURCE,
            SQL_SELECT_SCRAPE_ROWS_BY_SOURCE_OLDER_THAN,
            SQL_SELECT_SCRAPE_DISMISSED_FOR,
            SQL_UPSERT_IMAGE,
            SQL_TOUCH_IMAGE,
            SQL_SELECT_IMAGE,
            SQL_SUM_IMAGE_BYTES,
            SQL_SELECT_IMAGES_BY_LRU,
            SQL_DELETE_IMAGE,
        ] {
            // `LIKE ... ESCAPE '\'` 里的单引号是**语法**（转义符字面量），不是值；
            // 守卫的本意是"别把标题 / URL / 令牌拼进 SQL"，这里先把它剔掉再检查。
            let sql = sql.replace("ESCAPE '\\'", "");
            assert!(!sql.contains('\''), "SQL 中出现了字符串字面量：{sql}");
            assert!(!sql.contains("format!"), "SQL 中出现了 format!：{sql}");
        }
    }
}
