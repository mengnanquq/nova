// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 媒体条目的读写。
//!
//! 写入时双写：`payload` 列存完整 [`MediaItem`] 的 JSON（读取的唯一来源），
//! 另外把少量查询/排序需要的字段摊平成列（`kind`、`title`、`sort_title`、`year`、
//! `runtime_ms`、`parent_id`、`index_number`、`played`、`resume_ms`、`updated_at`、
//! `date_created`、`resume_rank`）。
//!
//! 这样做的收益是双向的：
//!
//! - `nova-core` 给 [`MediaItem`] 加字段时**不需要迁移**数据库，旧 payload 由 serde
//!   默认值兜底，新 payload 的额外字段被旧代码忽略；
//! - 过滤与排序留在 SQL 侧（可以走索引），不用把整张表读进内存再筛。

use rusqlite::{Connection, OptionalExtension, params};

use nova_core::{ItemId, MediaItem, MediaKind, ServerId};

use crate::codec;
use crate::database::Database;
use crate::errors::Result;
use crate::schema;

impl Database {
    /// 批量写入条目，全部在一个事务里。
    ///
    /// 幂等：以 `(server_id, id)` 为主键 upsert，重复写同一条不会产生第二行，
    /// 只会刷新内容与 `updated_at`（本地记账时间）。`updated_at` **不是**排序键：
    /// 「最近添加」看 `date_created`（服务端的 `DateCreated`），所以写一次详情 / 搜索
    /// 不会把那条排到最前。空切片是合法的空操作。
    pub fn upsert_items(
        &self,
        server_id: &ServerId,
        items: &[MediaItem],
        updated_at: i64,
    ) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(schema::SQL_UPSERT_ITEM)?;
            for item in items {
                stmt.execute(params![
                    server_id.as_str(),
                    item.id.as_str(),
                    codec::enum_to_text(&item.kind)?,
                    item.title.as_str(),
                    item.sort_key(),
                    item.year.map(i64::from),
                    codec::millis(item.runtime),
                    item.parent_id.as_ref().map(ItemId::as_str),
                    item.index_number.map(i64::from),
                    if item.user_data.played { 1_i64 } else { 0_i64 },
                    codec::millis(Some(item.user_data.resume_position)),
                    codec::encode(item)?,
                    updated_at,
                    item.date_created,
                    nova_core::fold(&item.title),
                ])?;
            }
        }
        tx.commit()?;
        self.bump_content_generation();
        Ok(())
    }

    /// 用服务端回拉的条目更新一条本地条目的**观看状态**，返回是否找到了这个条目。
    ///
    /// 续播点由服务端按它自己的阈值裁剪（默认低于 5% 不存、到 90% 标记已看，管理员
    /// 可改），本地没法复刻，所以退出播放后不自己写续播点：等 `Exit` 上报确认送达，
    /// 再 `item()` 回拉一次，用这个函数写回。
    ///
    /// **只回填观看状态**（`played` / 续播点 / `played_percentage` /
    /// `last_played_date`）：单条详情响应里缺的字段（`images` / `runtime` /
    /// `child_count` / 简介…）不能整行覆盖掉缓存；`played_percentage` 与
    /// `last_played_date` 为 `None` 时保留旧值（payload 里的播放时间照旧更新）。
    /// 只更新已存在的行；`updated_at` 与 `date_created` 都不动（「最近添加」的
    /// 排序键不是本地写库时间）。
    ///
    /// 顺序：回拉发生在退出播放之后，所以这条要**排到「继续观看」最前**——把
    /// `resume_rank` 写成当前最大值 +1（[`schema::SQL_NEXT_RESUME_RANK`]）。下一次
    /// 刷新拿到服务端 Resume 顺序时会整批覆盖它（服务端此刻也应当把它排在第一）。
    ///
    /// 读与写在**同一个事务**里（与 [`Database::upsert_items`] 同一写法）：同进程的
    /// 单连接由 `Mutex<Connection>` 串行化，但事务保证 SELECT → 改 payload → UPDATE
    /// 这一组对外是原子的（并发写者 / 另一个连接看不到中间状态）。
    pub fn update_item_watch_state(&self, server_id: &ServerId, item: &MediaItem) -> Result<bool> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let payload: Option<String> = tx
            .query_row(
                schema::SQL_SELECT_ITEM,
                params![server_id.as_str(), item.id.as_str()],
                |row| row.get(2),
            )
            .optional()?;
        let Some(payload) = payload else {
            return Ok(false);
        };
        let mut cached: MediaItem = codec::decode(
            "items",
            codec::item_key(server_id.as_str(), item.id.as_str()),
            &payload,
        )?;
        cached.user_data.played = item.user_data.played;
        cached.user_data.resume_position = item.user_data.resume_position;
        // 详情响应里的 `LastPlayedDate` 是服务端最新的播放时间，留在 payload 里
        // （不再单独占列，也没有排序用途）：以前这里只覆盖 `played` / 续播点，
        // 把这个字段丢掉了。
        if item.user_data.last_played_date.is_some() {
            cached.user_data.last_played_date = item.user_data.last_played_date;
        }
        if item.user_data.played_percentage.is_some() {
            cached.user_data.played_percentage = item.user_data.played_percentage;
        }
        let next_rank: i64 = tx.query_row(
            schema::SQL_NEXT_RESUME_RANK,
            params![server_id.as_str()],
            |row| row.get(0),
        )?;
        let payload = codec::encode(&cached)?;
        let updated = tx.execute(
            schema::SQL_UPDATE_WATCH_STATE,
            params![
                server_id.as_str(),
                item.id.as_str(),
                if cached.user_data.played {
                    1_i64
                } else {
                    0_i64
                },
                codec::millis(Some(cached.user_data.resume_position)),
                payload,
                next_rank,
            ],
        )?;
        tx.commit()?;
        if updated > 0 {
            self.bump_content_generation();
        }
        Ok(updated > 0)
    }

    /// 读一条条目；不存在返回 `None`。
    pub fn item(&self, server_id: &ServerId, id: &ItemId) -> Result<Option<MediaItem>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(schema::SQL_SELECT_ITEM)?;
        let row = stmt
            .query_row(params![server_id.as_str(), id.as_str()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .optional()?;
        match row {
            Some((server_id, item_id, payload)) => Ok(Some(codec::decode(
                "items",
                codec::item_key(&server_id, &item_id),
                &payload,
            )?)),
            None => Ok(None),
        }
    }

    /// 一条条目的「继续观看」顺序编号（`resume_rank`，越大越靠前）。
    ///
    /// 只给调试通道的 `info` 用：它是服务端 Resume 顺序的落库值，界面侧不直接读它
    /// （「继续观看」整行按它排序，见 [`Database::continue_watching`]）。
    pub fn resume_rank(&self, server_id: &ServerId, id: &ItemId) -> Result<Option<i64>> {
        let conn = self.conn()?;
        let mut stmt =
            conn.prepare("SELECT resume_rank FROM items WHERE server_id = ?1 AND id = ?2")?;
        let rank = stmt
            .query_row(params![server_id.as_str(), id.as_str()], |row| {
                row.get::<_, Option<i64>>(0)
            })
            .optional()?;
        Ok(rank.flatten())
    }

    /// 列出某个父项的子项，按**加入时间倒序**（"最近添加"用）。
    pub fn children_recent(
        &self,
        server_id: &ServerId,
        parent_id: Option<&ItemId>,
    ) -> Result<Vec<MediaItem>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(schema::SQL_SELECT_CHILDREN_RECENT)?;
        let mut rows = stmt.query(params![server_id.as_str(), parent_id.map(ItemId::as_str)])?;
        read_items(&mut rows)
    }

    /// 列出某个父项的子项，按 `index_number` 升序（缺集号的排最后）。
    ///
    /// `parent_id == None` 时列出该服务器的顶层条目（电影、剧集）。
    pub fn children(
        &self,
        server_id: &ServerId,
        parent_id: Option<&ItemId>,
    ) -> Result<Vec<MediaItem>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(schema::SQL_SELECT_CHILDREN)?;
        let mut rows = stmt.query(params![server_id.as_str(), parent_id.map(ItemId::as_str)])?;
        read_items(&mut rows)
    }

    /// 跨库按标题匹配，只保留 `kinds` 里的类型，最多 `limit` 条。
    ///
    /// 本地搜索用它：列表刷新把电影 / 剧集的父项写成所属媒体库之后，
    /// `children(None)`（`parent_id IS NULL`）几乎一条都拿不到，本地搜索就废了；
    /// 而把整库拉进内存再筛又会被几万条条目拖垮。标题匹配因此下推到 SQL：
    ///
    /// - `%` / `_` / `\` 按字面量处理（`like_pattern` 转义），搜 `%` 不会
    ///   把所有条目都匹配出来；
    /// - 大小写与全角语义对齐 `views::matches`：两边都走 [`nova_core::fold`]
    ///   （全角 ASCII 折半角 + `to_lowercase`），写入时把标题折成 v8 的
    ///   `search_key` 列，SQL 只对这个已经折好的串做 `LIKE`，Rust 侧再用同一个
    ///   口径复核。所以标题 `AMÉLIE` 能被 `amélie` / `É` 搜到，全角 `ＡＢＣ` 能被
    ///   `abc` 搜到；中文仍是按字节包含匹配；
    /// - 查询词先经 [`nova_core::fold_query`] 去掉首尾空白再折叠（`"沙丘 "` 等价于
    ///   `"沙丘"`），首页 / 媒体库的过滤用同一个函数，不让 trim 这种细节两边分叉；
    /// - 顺序是 `date_created DESC`（入库时间新的在前），与首页「最近添加」一致；
    /// - 类型过滤在 Rust 侧做（`MediaKind` 是 `nova-core` 的枚举），并且**先于**
    ///   `limit` 计数：一页里混着的季 / 集不会占掉电影 / 剧集的名额。
    pub fn search_items(
        &self,
        server_id: &ServerId,
        kinds: &[MediaKind],
        term: &str,
        limit: usize,
    ) -> Result<Vec<MediaItem>> {
        let (items, _) = self.search_scan(server_id, kinds, term, limit)?;
        Ok(items)
    }

    /// 跨库按标题匹配：只扫一遍，同时给出前 `limit` 条与**精确总数**（R6-10）。
    ///
    /// 超出 `limit` 之后只数标题、不再解码 payload：搜索页只展示前 60 条，但结果头
    /// 要说真实总数。以前 `search_items` + `search_item_count` 会各自跑一遍
    /// `LIKE '%词%'` 全表扫（宽泛词“的”在大库上每次按键多花一份扫描时间）。
    pub fn search_items_with_count(
        &self,
        server_id: &ServerId,
        kinds: &[MediaKind],
        term: &str,
        limit: usize,
    ) -> Result<(Vec<MediaItem>, usize)> {
        self.search_scan(server_id, kinds, term, limit)
    }

    /// 跨库按标题匹配的**精确总数**（不受 `limit` 截断，R6-10）。
    ///
    /// 与 [`Self::search_items`] 共用同一个扫描函数（`limit = 0` 时不解码任何
    /// payload），两者的匹配口径因此必然一致。
    pub fn search_item_count(
        &self,
        server_id: &ServerId,
        kinds: &[MediaKind],
        term: &str,
    ) -> Result<usize> {
        let (_, count) = self.search_scan(server_id, kinds, term, 0)?;
        Ok(count)
    }

    /// 搜索的单次遍历：前 `limit` 条解码成条目，其余只计数（不解码）。
    fn search_scan(
        &self,
        server_id: &ServerId,
        kinds: &[MediaKind],
        term: &str,
        limit: usize,
    ) -> Result<(Vec<MediaItem>, usize)> {
        let needle = nova_core::fold_query(term);
        if needle.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let wanted = kind_texts(kinds)?;
        let pattern = like_pattern(&needle);
        let conn = self.conn()?;
        let mut stmt = conn.prepare(schema::SQL_SELECT_SEARCH)?;
        let mut rows = stmt.query(params![server_id.as_str(), pattern])?;
        let mut out = Vec::new();
        let mut count = 0usize;
        while let Some(row) = rows.next()? {
            let kind: String = row.get(1)?;
            if !wanted.is_empty() && !wanted.iter().any(|candidate| candidate == &kind) {
                continue;
            }
            // SQL 的 `LIKE` 命中 `search_key`（写入时折好的），这里用**同一个**
            // 归一化（`nova_core::fold`）在原文上复核：SQL 只是预筛，最终语义与
            // 首页 / 媒体库的 `views::matches` 完全一致；`search_key` 意外为
            // NULL 的旧行也因此退回按原文判定，不会凭空少结果。
            let title: String = row.get(2)?;
            if !nova_core::fold(&title).contains(&needle) {
                continue;
            }
            count += 1;
            if out.len() >= limit {
                // 超出展示上限：只要计数，不再解码 payload。
                continue;
            }
            let id: String = row.get(0)?;
            let payload: String = row.get(3)?;
            let item: MediaItem =
                codec::decode("items", codec::item_key(server_id.as_str(), &id), &payload)?;
            out.push(item);
        }
        Ok((out, count))
    }

    /// "继续观看"：未看完、有进度、且不接近片尾。
    ///
    /// 语义等同于 [`MediaItem::is_in_progress`]，但过滤在 SQL 里完成——
    /// 媒体库可能有几万条条目，不能全表拉出来再筛。
    ///
    /// 顺序在 SQL 里定（[`schema::SQL_SELECT_IN_PROGRESS`]）：`resume_rank DESC`，
    /// 即服务端 `/Users/{id}/Items/Resume` 返回的顺序（最近播放在前）。整库同步
    /// 不会清掉 `resume_rank`，所以刷新后顺序保持；没有服务端顺序的行退回
    /// `updated_at DESC, sort_title` 的整体老顺序，**不再**按有没有播放时间分块。
    ///
    /// 已知限制：只有**打开过详情**的集才会进缓存（列表刷新只拉库的直接子项），
    /// 所以别的设备正在看、本机从没点开过的那一**集**不会出现在这一行里，尽管
    /// 服务端 Resume 会把它排出来（写 `resume_rank` 时找不到行就跳过）。
    /// 用 `set_resume_order` 的返回值（更新行数 < 服务端条数）可以看出这种缺失。
    pub fn continue_watching(
        &self,
        server_id: &ServerId,
        min_seconds: u64,
    ) -> Result<Vec<MediaItem>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(schema::SQL_SELECT_IN_PROGRESS)?;
        let min_ms = codec::seconds(min_seconds).saturating_mul(1000);
        let mut rows = stmt.query(params![server_id.as_str(), min_ms])?;
        read_items(&mut rows)
    }

    /// 把服务端「继续观看」的顺序整体覆盖进 `resume_rank`（数值越大越靠前），
    /// 返回**被写入顺序**的行数。
    ///
    /// `ordered` 是服务端 Resume 列表的原样顺序（最近播放在前），只能来自一次
    /// **成功**的 Resume：调用方失败 / 离线时不要调它，那样旧顺序会保持。
    ///
    /// 覆盖语义：先把这个服务器所有条目的 `resume_rank` 清成 NULL
    /// （[`schema::SQL_CLEAR_RESUME_RANK`]），再按列表顺序编号——服务端这次没返回
    /// 的条目就是掉出「继续观看」的条目，它必须失去顺序，否则会带着旧编号一直卡在
    /// 行首。`ordered` 为空（服务端说一条续播都没有）时全部清成 NULL。
    ///
    /// 列表里不在本地缓存中的 id 会被跳过（不做 upsert：列表响应没有 `ParentId`，
    /// 整行写会破坏库归属），它们会在下一次整库同步 / 打开详情后进来；因此返回的
    /// 行数可能小于 `ordered.len()`（别的设备正在看、本机没打开过详情的集就是这样）。
    pub fn set_resume_order(&self, server_id: &ServerId, ordered: &[ItemId]) -> Result<usize> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let cleared = tx.execute(schema::SQL_CLEAR_RESUME_RANK, params![server_id.as_str()])?;
        let count = i64::try_from(ordered.len()).unwrap_or(i64::MAX);
        let mut updated = 0_usize;
        {
            let mut stmt = tx.prepare(schema::SQL_SET_RESUME_RANK)?;
            for (index, id) in ordered.iter().enumerate() {
                let index = i64::try_from(index).unwrap_or(i64::MAX);
                let rank = count.saturating_sub(1).saturating_sub(index);
                updated += stmt.execute(params![server_id.as_str(), id.as_str(), rank])?;
            }
        }
        tx.commit()?;
        if cleared > 0 || updated > 0 {
            self.bump_content_generation();
        }
        Ok(updated)
    }

    /// 跨库的顶层条目，按**加入时间倒序**；只保留 `kinds` 里的类型，最多 `limit` 条。
    ///
    /// 首页「最近添加」用它：顶层条目（电影 / 剧集）的父项现在是所属媒体库，
    /// 按 `parent_id IS NULL` 挑只会得到空列表。季 / 集不参与（它们是播放层级，
    /// 只该出现在详情页）。
    pub fn browse_recent(
        &self,
        server_id: &ServerId,
        kinds: &[MediaKind],
        limit: usize,
    ) -> Result<Vec<MediaItem>> {
        let wanted = kind_texts(kinds)?;
        let conn = self.conn()?;
        let mut stmt = conn.prepare(schema::SQL_SELECT_BROWSE_RECENT)?;
        let mut rows = stmt.query(params![server_id.as_str()])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            if out.len() >= limit {
                break;
            }
            let id: String = row.get(0)?;
            let kind: String = row.get(1)?;
            if !wanted.is_empty() && !wanted.iter().any(|candidate| candidate == &kind) {
                continue;
            }
            let payload: String = row.get(2)?;
            out.push(codec::decode(
                "items",
                codec::item_key(server_id.as_str(), &id),
                &payload,
            )?);
        }
        Ok(out)
    }

    /// 某个服务器已缓存的条目数。
    pub fn item_count(&self, server_id: &ServerId) -> Result<u64> {
        let conn = self.conn()?;
        count(&conn, schema::SQL_COUNT_ITEMS, server_id)
    }

    /// 列出某个父项下的条目 id；`kinds` 为空表示不按类型过滤。
    ///
    /// 只读 `id` / `kind` 两列（不解析 payload）：刷新后判断"这个库里的哪些条目
    /// 服务端已经不给了"时，几百上千条也只是几次索引扫。
    pub fn child_ids(
        &self,
        server_id: &ServerId,
        parent: &ItemId,
        kinds: &[MediaKind],
    ) -> Result<Vec<ItemId>> {
        let wanted = kind_texts(kinds)?;
        let conn = self.conn()?;
        let mut stmt = conn.prepare(schema::SQL_SELECT_CHILD_ID_KINDS)?;
        let mut rows = stmt.query(params![server_id.as_str(), parent.as_str()])?;
        read_ids(&mut rows, &wanted)
    }

    /// 一次查出**多个父项**下指定类型的直接子项数量（父项 → 数量）。
    ///
    /// 选集面板要显示“每季多少集”：以前对每个季各来一次 `children()`，季多的时候
    /// 就是 N+1 次查库（每次都解码整季的 payload）。这里只读 `parent_id` / `kind`
    /// 两列，按父项在 Rust 侧计数；结果里没有的父项表示“缓存里一集都没有”。
    ///
    /// `parents` 为空时直接返回空表：不能在 SQL 里拼出 `IN ()`（语法错误）。
    pub fn child_counts(
        &self,
        server_id: &ServerId,
        parents: &[ItemId],
        kinds: &[MediaKind],
    ) -> Result<std::collections::HashMap<ItemId, u32>> {
        if parents.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let wanted = kind_texts(kinds)?;
        let placeholders = vec!["?"; parents.len()].join(",");
        let sql = format!(
            "SELECT parent_id, kind FROM items \
             WHERE server_id = ?1 AND parent_id IN ({placeholders})"
        );
        let conn = self.conn()?;
        let mut stmt = conn.prepare(&sql)?;
        let mut values: Vec<&str> = Vec::with_capacity(parents.len() + 1);
        values.push(server_id.as_str());
        values.extend(parents.iter().map(ItemId::as_str));
        let mut rows = stmt.query(rusqlite::params_from_iter(values))?;
        let mut counts: std::collections::HashMap<ItemId, u32> = std::collections::HashMap::new();
        while let Some(row) = rows.next()? {
            let parent: String = row.get(0)?;
            let kind: String = row.get(1)?;
            if !wanted.is_empty() && !wanted.iter().any(|candidate| candidate == &kind) {
                continue;
            }
            let entry = counts.entry(ItemId::new(parent)).or_default();
            *entry = entry.saturating_add(1);
        }
        Ok(counts)
    }

    /// 列出"父项不可用、任何视图都摆不正确"的条目 id。
    ///
    /// 判定规则（`libraries` 是调用方已知的媒体库 id——库不在 `items` 表里，
    /// 不传进来就会把归属正常的条目全当成悬空）：
    ///
    /// - 电影 / 剧集：父项存在、不是本地条目、也不是某个媒体库 → 归属坏掉；
    /// - 季 / 集：父项不是本地条目（`NULL` 或悬空）→ 层级断了。这类行不可能被
    ///   `children(剧集)` 找到，却会漏进顶层列表（首页「最近添加」/ 离线「全部」
    ///   查的是 `parent_id IS NULL`）。
    ///
    /// 其它类型一律不动：本函数只服务于刷新后的过期清理。
    pub fn unreachable_item_ids(
        &self,
        server_id: &ServerId,
        libraries: &[ItemId],
    ) -> Result<Vec<ItemId>> {
        let libraries: std::collections::HashSet<&str> =
            libraries.iter().map(ItemId::as_str).collect();
        let movie = codec::enum_to_text(&MediaKind::Movie)?;
        let series = codec::enum_to_text(&MediaKind::Series)?;
        let season = codec::enum_to_text(&MediaKind::Season)?;
        let episode = codec::enum_to_text(&MediaKind::Episode)?;
        let conn = self.conn()?;
        let mut stmt = conn.prepare(schema::SQL_SELECT_UNREACHABLE_ID_KINDS)?;
        let mut rows = stmt.query(params![server_id.as_str()])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let kind: String = row.get(1)?;
            let parent: Option<String> = row.get(2)?;
            let unreachable = if kind == movie || kind == series {
                // 父项为 NULL 的电影 / 剧集是合法的顶层条目，不在此列。
                parent
                    .as_deref()
                    .is_some_and(|parent| !libraries.contains(parent))
            } else {
                kind == season || kind == episode
            };
            if unreachable {
                out.push(ItemId::new(id));
            }
        }
        Ok(out)
    }

    /// 展开一批条目的**全部后代**（剧集 → 季 → 集），返回"这批 + 后代"的 id。
    ///
    /// 只写连接级临时表、外加一次递归读，实测几万条也只要几十毫秒；真正的删除
    /// 交给 [`Database::delete_items`]，好让调用方按批释放数据库锁。
    pub fn item_tree_ids(&self, server_id: &ServerId, ids: &[ItemId]) -> Result<Vec<ItemId>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn()?;
        conn.execute_batch(schema::SQL_CREATE_PRUNE_TABLES)?;
        conn.execute(schema::SQL_CLEAR_PRUNE_SEEDS, [])?;
        conn.execute(schema::SQL_CLEAR_PRUNE_TREE, [])?;
        {
            let mut seed = conn.prepare(schema::SQL_INSERT_PRUNE_SEED)?;
            for id in ids {
                seed.execute(params![id.as_str()])?;
            }
        }
        conn.execute(schema::SQL_EXPAND_PRUNE_TREE, params![server_id.as_str()])?;
        let tree = {
            let mut stmt = conn.prepare(schema::SQL_SELECT_PRUNE_TREE)?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(ItemId::new(row?));
            }
            out
        };
        conn.execute(schema::SQL_CLEAR_PRUNE_SEEDS, [])?;
        conn.execute(schema::SQL_CLEAR_PRUNE_TREE, [])?;
        Ok(tree)
    }

    /// 按主键删除一批条目（不展开后代），返回实际删除的行数。
    ///
    /// 一条语句一次事务：调用方应当**分批**调用（每批几百条），这样"删完一批就
    /// 放开数据库锁"，界面线程的读不会被一次大清理堵住。`sources` 与刮削缓存
    /// （`scrape_cache` / `scrape_dismissed`）由外键级联；`mylist` 没有外键，
    /// 显式**不动**它（那是用户数据，不是缓存——条目回来后收藏还在）。
    ///
    /// 刮削缓存是可重建的，跟条目一起走：`prune_unreachable` 走的就是这个函数，
    /// 不需要额外清理。
    pub fn delete_items(&self, server_id: &ServerId, ids: &[ItemId]) -> Result<u64> {
        if ids.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let mut removed: u64 = 0;
        {
            let mut delete = tx.prepare(schema::SQL_DELETE_ITEM_BY_ID)?;
            for id in ids {
                let changed = delete.execute(params![server_id.as_str(), id.as_str()])?;
                removed = removed
                    .saturating_add(codec::as_u64(i64::try_from(changed).unwrap_or(i64::MAX)));
            }
        }
        tx.commit()?;
        if removed > 0 {
            self.bump_content_generation();
        }
        Ok(removed)
    }

    /// 删除一批条目及其全部后代（剧集 → 季 → 集），返回实际删除的行数。
    ///
    /// 便捷封装：[`Database::item_tree_ids`] + [`Database::delete_items`]，**一次**
    /// 持有数据库锁删完。需要保持界面响应（刷新后的清理）的调用方应当自己分批，
    /// 而不是用这个（见 `nova_app::refresh`）。
    pub fn delete_item_trees(&self, server_id: &ServerId, ids: &[ItemId]) -> Result<u64> {
        let tree = self.item_tree_ids(server_id, ids)?;
        self.delete_items(server_id, &tree)
    }
}

/// 把类型过滤条件编成 `kind` 列的文本值（`MediaKind` 以 serde 文本入列，
/// 见 [`crate::codec::enum_to_text`]）。
fn kind_texts(kinds: &[MediaKind]) -> Result<Vec<String>> {
    kinds.iter().map(codec::enum_to_text).collect()
}

/// 把搜索词包成 `LIKE` 模式，并转义通配符。
///
/// `%` / `_` 是 SQL 的通配符，`\` 是语句里声明的转义符：三个都得先转义，
/// 否则搜 `%` 会匹配全表、搜 `_` 会匹配任意单字符。
fn like_pattern(needle: &str) -> String {
    let mut pattern = String::with_capacity(needle.len() + 2);
    pattern.push('%');
    for ch in needle.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            pattern.push('\\');
        }
        pattern.push(ch);
    }
    pattern.push('%');
    pattern
}

/// 把列表刷新拿到的条目压成"媒体库的直接子项"。
///
/// 归属规则只此一份（不要另写）：
///
/// - 电影 / 剧集的父项**一律**写成库。列表刷新是库归属的权威来源（体检 R4-3 的反面）：
///   服务端对子文件夹里的条目会返回物理 `ParentId`，而 provider 只在响应缺字段时
///   回填库 id（见 `nova_provider::client` 的 `items()`），因此这类条目会带着文件夹
///   父项入库、在按 `ParentId=<库>` 查询的库页里消失。这里统一纠正。
/// - 季 / 集**丢弃**：它们不是库的直接子项，父项该是剧集 / 季（播放层级）。列表响应
///   缺 `ParentId`，硬写库归属会让它们在真正的层级里查不到、在顶层列表里凭空出现；
///   即使服务端无视 `IncludeItemTypes` 把它们混进来，这里也不会入库（详情页打开
///   剧集时用 `children()` 拉，父项是准确的）。
pub fn library_items(items: Vec<MediaItem>, library: &ItemId) -> Vec<MediaItem> {
    items
        .into_iter()
        .filter_map(|mut item| {
            if !matches!(item.kind, MediaKind::Movie | MediaKind::Series) {
                tracing::debug!(
                    item = item.id.as_str(),
                    kind = ?item.kind,
                    "媒体库列表里的季 / 集跳过（由详情页按需拉取）"
                );
                return None;
            }
            if item.parent_id.as_ref() != Some(library) {
                tracing::debug!(
                    item = item.id.as_str(),
                    fresh = ?item.parent_id,
                    library = library.as_str(),
                    "按列表刷新纠正库归属"
                );
                item.parent_id = Some(library.clone());
            }
            Some(item)
        })
        .collect()
}

/// 把 `SELECT id, kind` 的结果读成 id 列表，并按 `wanted` 过滤类型。
fn read_ids(rows: &mut rusqlite::Rows<'_>, wanted: &[String]) -> Result<Vec<ItemId>> {
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let kind: String = row.get(1)?;
        if wanted.is_empty() || wanted.iter().any(|candidate| candidate == &kind) {
            out.push(ItemId::new(id));
        }
    }
    Ok(out)
}

pub(crate) fn count(conn: &Connection, sql: &str, server_id: &ServerId) -> Result<u64> {
    let value: i64 = conn.query_row(sql, params![server_id.as_str()], |row| row.get(0))?;
    Ok(codec::as_u64(value))
}

/// 把 `SELECT server_id, id, payload` 的游标读成条目列表。
pub(crate) fn read_items(rows: &mut rusqlite::Rows<'_>) -> Result<Vec<MediaItem>> {
    let mut items = Vec::new();
    while let Some(row) = rows.next()? {
        let server_id: String = row.get(0)?;
        let id: String = row.get(1)?;
        let payload: String = row.get(2)?;
        items.push(codec::decode(
            "items",
            codec::item_key(&server_id, &id),
            &payload,
        )?);
    }
    Ok(items)
}
