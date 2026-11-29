// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 客户端刮削结果的本地缓存。
//!
//! 服务端没给海报 / 简介 / 剧照时，上层可以用客户端刮削补空缺。抓取与解析在
//! `nova-scrape` 里做，本模块只管**存**：`scrape_cache` 每个条目 × 来源一行，
//! `scrape_dismissed` 记用户「解除匹配」的条目。本层不依赖 `nova-scrape`，
//! 行结构（[`ScrapeRow`]）在这里定义，由上层做转换。
//!
//! # 行结构与 JSON 列
//!
//! 署名（`poster_credit` / `backdrop_credit`）与单集补充（`episodes`）以 JSON 文本
//! 存放，本层不解释内容：需要什么字段由 `nova-scrape` 决定，storage 只保证原样往返。
//! 这样来源换一种数据形状时不需要再来一次 schema 迁移。
//!
//! # 重试
//!
//! 失败由 [`Database::record_scrape_failure`] 记账：`fail_count` 递增，`next_retry_at`
//! 按 1 小时 → 6 小时 → 24 小时 → 7 天退避（之后一直 7 天）；`no_match` 固定 30 天
//! 后再试。时间**由调用方传入**（`now`），便于测试与回放。
//!
//! [`Database::due_for_scrape`] 回答「现在该不该拉」：没有行、或重试时间已到才算
//! 到期；`next_retry_at` 为 NULL 的行（刚成功写入）不算到期——刷新周期由上层决定，
//! 存储层不写死缓存时长。已解除匹配的条目一律不算到期。
//!
//! # 解除匹配与重新匹配
//!
//! [`Database::dismiss`] 同时删掉该条目的刮削行并写标记：调用方不必再额外判断
//! 「是否已解除」就能保证不显示解除了的结果；[`Database::clear_scrape`] 是「重新
//! 自动匹配」——清掉全部来源的行并取消标记，下次自然重新拉取。
//!
//! # 解除匹配与在途请求的竞态
//!
//! `dismiss` 之后，之前发出去、还没回来的抓取请求会照样走到
//! [`Database::upsert_scrape_row`] / [`Database::record_scrape_failure`]。这两个写入
//! 在 SQL 里自带 `NOT EXISTS (SELECT 1 FROM scrape_dismissed …)` 判断（失败记账在
//! 同一个事务里），命中标记就一个字都不写，并把「被跳过」反映在返回值里
//! （`Ok(false)` / `Ok(None)`）：调用方据此知道这次结果没落库，不必也不该假装成功。
//! `clear_scrape` / `undismiss` 之后重新到期，再拉一次即可。
//!
//! # `fetched_at` 只表示「最近一次成功」
//!
//! `fetched_at` 是这一行**最近一次成功抓到内容**的时间（Unix 秒）。从未成功过的行
//! （第一次就失败，或 `no_match`）写 `0`；失败只改 `status` 与退避字段，**不动**
//! `fetched_at`。这样「按时间清缓存」（[`Database::purge_older_than`]）不会把只失败过
//! 的行当成旧内容，也不会因为一次失败就把时间往后推、让旧内容躲过清理。
//! 要记录「最近一次尝试的时间」请另加列，别复用这一列。
//!
//! # 按条款清除缓存
//!
//! TMDB 条款要求缓存不得超过 6 个月，用户删掉 key 后必须清空。两个函数负责这件事：
//! [`Database::purge_source`]（某个来源的全部行）与
//! [`Database::purge_older_than`]（某个来源里只删 `status = ok` 且 `fetched_at <` 给定
//! 时间的行）。**两者都不按服务器划分**：同一个来源的缓存行无论属于哪台服务器，都是
//! 同一份第三方条款下的数据，删 key / 过期清理必须一次清干净；按服务器划分只会漏掉
//! 别的库，而 `scrape_cache` 是可重建的缓存，多删没有正确性代价。
//!
//! 两张表都挂 `items(server_id, id)` 外键并级联删除：删条目（含
//! `prune_unreachable` 的清理）时刮削数据一起走，因为它是可重建的缓存。

use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use nova_core::{ItemId, ServerId};

use crate::codec;
use crate::database::Database;
use crate::errors::{Result, StorageError};
use crate::schema;

/// 刮削来源（存成 `source` 列里的文本）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ScrapeSource {
    /// TVmaze：免 key，只覆盖剧集。
    #[serde(rename = "tvmaze")]
    TvMaze,
    /// Wikidata → Wikipedia：免 key，电影为主。
    #[serde(rename = "wikipedia")]
    Wikipedia,
    /// TMDB：用户填了 key 才参与。
    #[serde(rename = "tmdb")]
    Tmdb,
}

/// 一个来源上一次拉取的结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScrapeStatus {
    /// 拉到了数据。
    #[serde(rename = "ok")]
    Ok,
    /// 来源里没有这条内容（按外部 id 查不到）。
    #[serde(rename = "no_match")]
    NoMatch,
    /// 请求失败（网络 / 限流 / 5xx），可以重试。
    #[serde(rename = "error")]
    Error,
}

/// 记一次失败时的种类，决定重试间隔。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrapeFailure {
    /// 来源明确没有这条内容：30 天后再试（外部 id 可能以后才收录）。
    NoMatch,
    /// 临时失败（网络 / 限流 / 解析）：按失败次数退避。
    Error,
}

impl ScrapeFailure {
    /// 对应的行状态。
    fn status(self) -> ScrapeStatus {
        match self {
            Self::NoMatch => ScrapeStatus::NoMatch,
            Self::Error => ScrapeStatus::Error,
        }
    }

    /// 第 `fail_count` 次失败之后要等多少秒再试。
    fn retry_delay_seconds(self, fail_count: u32) -> i64 {
        match self {
            Self::NoMatch => NO_MATCH_RETRY_SECONDS,
            Self::Error => {
                // 1h → 6h → 24h → 7d，之后保持 7d。
                let index = fail_count.clamp(1, 4) as usize - 1;
                RETRY_BACKOFF_SECONDS[index]
            }
        }
    }
}

/// 临时失败的重试间隔（秒），按失败次数递进。
const RETRY_BACKOFF_SECONDS: [i64; 4] = [60 * 60, 6 * 60 * 60, 24 * 60 * 60, 7 * 24 * 60 * 60];

/// `no_match` 之后固定等待 30 天（秒）。
const NO_MATCH_RETRY_SECONDS: i64 = 30 * 24 * 60 * 60;

/// 服务端 `Retry-After` 最多采信 30 天（秒）。
const MAX_RETRY_AFTER_SECONDS: i64 = NO_MATCH_RETRY_SECONDS;

/// 一个条目在一个来源上的刮削结果。
///
/// 对应 `scrape_cache` 的一行，但**不含** `server_id` / `item_id`：主键由调用
/// [`Database::upsert_scrape_row`] 时的参数给出。
#[derive(Clone, Debug, PartialEq)]
pub struct ScrapeRow {
    /// 来源。
    pub source: ScrapeSource,
    /// 来源侧的外部 id（按它查回来的那个 id）。
    pub external_id: Option<String>,
    /// 上一次拉取的结果。
    pub status: ScrapeStatus,
    /// 简介正文。
    pub overview: Option<String>,
    /// 简介语言（BCP 47 风格，例如 `zh` / `en`）。
    pub overview_lang: Option<String>,
    /// 海报地址。
    pub poster_url: Option<String>,
    /// 海报署名（JSON，结构由 `nova-scrape` 定义）。
    pub poster_credit: Option<serde_json::Value>,
    /// 背景图地址。
    pub backdrop_url: Option<String>,
    /// 背景图署名（JSON，结构由 `nova-scrape` 定义）。
    pub backdrop_credit: Option<serde_json::Value>,
    /// 署名要链回的来源页面。
    pub page_url: Option<String>,
    /// 单集补充（JSON，只用于剧集；键是「季 / 集」，结构由 `nova-scrape` 定义）。
    pub episodes: Option<serde_json::Value>,
    /// 最近一次**成功**抓到内容的时间（Unix 秒）。
    ///
    /// 不是「最近一次尝试的时间」：从未成功过的行是 `0`，失败不改它（见模块文档）。
    /// [`Database::purge_older_than`] 与「缓存多久算过期」都按这一列判断，写错会让
    /// 清理逻辑失效。
    pub fetched_at: i64,
    /// 连续失败次数（成功写入时由调用方重置为 0）。
    pub fail_count: u32,
    /// 下次允许重试的时间；`None` 表示不再自动重试（刚成功写入的行）。
    pub next_retry_at: Option<i64>,
}

impl Database {
    /// 读一条条目的全部来源，按 `source` 排序。
    pub fn scrape_rows(&self, server_id: &ServerId, item_id: &ItemId) -> Result<Vec<ScrapeRow>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(schema::SQL_SELECT_SCRAPE_ROWS)?;
        let mut rows = stmt.query(params![server_id.as_str(), item_id.as_str()])?;
        let key = codec::item_key(server_id.as_str(), item_id.as_str());
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(read_row(row, 0, &key)?);
        }
        Ok(out)
    }

    /// 一次读出多个条目的刮削结果（列表可见页用）。
    ///
    /// 一条 `IN` 查询，按 `(item_id, source)` 排序；空切片返回空。没有行的条目
    /// 不出现在结果里——调用方按 `item_id` 分组即可。
    pub fn scrape_rows_for(
        &self,
        server_id: &ServerId,
        item_ids: &[ItemId],
    ) -> Result<Vec<(ItemId, ScrapeRow)>> {
        if item_ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids = item_ids.iter().map(ItemId::as_str).collect::<Vec<_>>();
        let ids = serde_json::to_string(&ids).map_err(StorageError::Encode)?;
        let conn = self.conn()?;
        let mut stmt = conn.prepare(schema::SQL_SELECT_SCRAPE_ROWS_FOR)?;
        let mut rows = stmt.query(params![server_id.as_str(), ids])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let item_id = row.get::<_, String>(0)?;
            let key = codec::item_key(server_id.as_str(), &item_id);
            out.push((ItemId::new(item_id), read_row(row, 1, &key)?));
        }
        Ok(out)
    }

    /// 一次读出多个条目的刮削结果（列表可见页用），**不读 `episodes` 列**。
    ///
    /// 与 [`Database::scrape_rows_for`] 同一形状，但单集映射列固定为 `None`：
    /// 剧集行的 `episodes` 是整份「（季,集）→ 剧照」JSON（327 集实测 50–150 KiB），
    /// 列表页只补海报 / 简介，不该把这份 JSON 一并读回来。需要剧照时用
    /// [`Database::scrape_rows_for`]（详情页才读全行）。
    pub fn scrape_rows_summary_for(
        &self,
        server_id: &ServerId,
        item_ids: &[ItemId],
    ) -> Result<Vec<(ItemId, ScrapeRow)>> {
        if item_ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids = item_ids.iter().map(ItemId::as_str).collect::<Vec<_>>();
        let ids = serde_json::to_string(&ids).map_err(StorageError::Encode)?;
        let conn = self.conn()?;
        let mut stmt = conn.prepare(schema::SQL_SELECT_SCRAPE_ROWS_SUMMARY_FOR)?;
        let mut rows = stmt.query(params![server_id.as_str(), ids])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let item_id = row.get::<_, String>(0)?;
            let key = codec::item_key(server_id.as_str(), &item_id);
            out.push((ItemId::new(item_id), read_row(row, 1, &key)?));
        }
        Ok(out)
    }

    /// 一次读出多个条目里已「解除匹配」的 id。
    ///
    /// 解除匹配会删掉缓存行（[`Database::dismiss`]），所以列表页光看行就能判断
    /// “没有刮削结果”；详情页要告诉用户「恢复匹配」才需要这份标记。
    pub fn dismissed_items(
        &self,
        server_id: &ServerId,
        item_ids: &[ItemId],
    ) -> Result<Vec<ItemId>> {
        if item_ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids = item_ids.iter().map(ItemId::as_str).collect::<Vec<_>>();
        let ids = serde_json::to_string(&ids).map_err(StorageError::Encode)?;
        let conn = self.conn()?;
        let mut stmt = conn.prepare(schema::SQL_SELECT_SCRAPE_DISMISSED_FOR)?;
        let mut rows = stmt.query(params![server_id.as_str(), ids])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(ItemId::new(row.get::<_, String>(0)?));
        }
        Ok(out)
    }

    /// 列出某个来源的全部缓存行（跨服务器，顺序同 [`Database::scrape_rows`]）。
    ///
    /// 按条款清缓存时先用它取出待删行的图片地址（删文件），再删行。返回的条目 id
    /// 属于各自行里的服务器，所以带上 `server_id`。
    pub fn scrape_rows_by_source(
        &self,
        source: ScrapeSource,
    ) -> Result<Vec<(ServerId, ItemId, ScrapeRow)>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(schema::SQL_SELECT_SCRAPE_ROWS_BY_SOURCE)?;
        collect_rows_by_source(&mut stmt.query(params![codec::enum_to_text(&source)?])?)
    }

    /// 同 [`Database::scrape_rows_by_source`]，但只取「内容已过期」的行
    /// （`0 < fetched_at < before_ts`，与 [`Database::purge_older_than`] 同一判据）。
    pub fn scrape_rows_by_source_older_than(
        &self,
        source: ScrapeSource,
        before_ts: i64,
    ) -> Result<Vec<(ServerId, ItemId, ScrapeRow)>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(schema::SQL_SELECT_SCRAPE_ROWS_BY_SOURCE_OLDER_THAN)?;
        collect_rows_by_source(&mut stmt.query(params![codec::enum_to_text(&source)?, before_ts])?)
    }

    /// 写入一条刮削结果（同一条目同一来源只保留一行）。
    ///
    /// 成功拉取后调用：`fail_count` 重置为 0、`next_retry_at` 置 NULL 由调用方
    /// 通过行里的值表达（存储层不猜刷新周期）。条目必须已存在（外键）。
    ///
    /// 返回 `false` 表示这次写入被跳过（条目已在 `scrape_dismissed` 里，通常是在途
    /// 请求在 `dismiss` 之后才回来）：一条语句里带 `NOT EXISTS` 判断，所以不会把
    /// 已删掉的行写回去。
    ///
    /// 行里的 `fetched_at` 只在 `status` 为 `ok` 时被采用：非 `ok` 行一律存 0（见模块
    /// 文档），免得调用方把 `now` 填进失败行、让按时间清理失效。
    pub fn upsert_scrape_row(
        &self,
        server_id: &ServerId,
        item_id: &ItemId,
        row: &ScrapeRow,
    ) -> Result<bool> {
        let conn = self.conn()?;
        // 再挡一次：`fetched_at` 只表示最近一次成功，非 `ok` 的行一律存 0。调用方（S3）
        // 把 `now` 填进失败行是容易犯的错，而一次这样的错就会让按时间清理失效。
        let fetched_at = match row.status {
            ScrapeStatus::Ok => row.fetched_at,
            ScrapeStatus::NoMatch | ScrapeStatus::Error => 0,
        };
        let written = conn.execute(
            schema::SQL_UPSERT_SCRAPE_ROW,
            params![
                server_id.as_str(),
                item_id.as_str(),
                codec::enum_to_text(&row.source)?,
                row.external_id.as_deref(),
                codec::enum_to_text(&row.status)?,
                row.overview.as_deref(),
                row.overview_lang.as_deref(),
                row.poster_url.as_deref(),
                encode_json(&row.poster_credit)?,
                row.backdrop_url.as_deref(),
                encode_json(&row.backdrop_credit)?,
                row.page_url.as_deref(),
                encode_json(&row.episodes)?,
                fetched_at,
                i64::from(row.fail_count),
                row.next_retry_at,
            ],
        )?;
        Ok(written > 0)
    }

    /// 记一次拉取失败，返回累计失败次数；条目已解除匹配时返回 `None`（没写）。
    ///
    /// `now` 由调用方传入（Unix 秒）。`fail_count` 递增后按 1h → 6h → 24h → 7d
    /// 计算 `next_retry_at`；[`ScrapeFailure::NoMatch`] 固定 30 天。已缓存的内容
    /// 与 `fetched_at` 都不动（内容还是上一次成功时的样子，`fetched_at` 仍是那次成功
    /// 的时间）；从未成功过的行 `fetched_at` 写 0。
    ///
    /// 写入在事务里做，语句自带「不在 `scrape_dismissed` 里」的判断：在途请求在
    /// `dismiss` 之后才回来时返回 `None`，不会把行写回去。
    pub fn record_scrape_failure(
        &self,
        server_id: &ServerId,
        item_id: &ItemId,
        source: ScrapeSource,
        kind: ScrapeFailure,
        now: i64,
    ) -> Result<Option<u32>> {
        self.record_scrape_failure_with_retry(server_id, item_id, source, kind, now, None)
    }

    /// 与 [`Database::record_scrape_failure`] 相同，但允许来源给出最短等待时间。
    ///
    /// `retry_after_seconds` 来自 429 的 `Retry-After`：`next_retry_at` 取
    /// `max(退避表, now + retry_after)`。服务端说「两小时后再来」时，退避表先排到
    /// 一小时没有意义——那次请求注定还是 429。`None` 时与上面完全一致。
    ///
    /// `retry_after` 封顶 [`MAX_RETRY_AFTER_SECONDS`]（30 天，与 `no_match` 相同）：
    /// 服务端给一个离谱的大数时不能让条目永远不再重试。
    pub fn record_scrape_failure_with_retry(
        &self,
        server_id: &ServerId,
        item_id: &ItemId,
        source: ScrapeSource,
        kind: ScrapeFailure,
        now: i64,
        retry_after_seconds: Option<u64>,
    ) -> Result<Option<u32>> {
        let mut conn = self.conn()?;
        if self.is_dismissed_with(&conn, server_id, item_id)? {
            return Ok(None);
        }
        let tx = conn.transaction()?;
        let previous: Option<i64> = tx
            .query_row(
                schema::SQL_SELECT_SCRAPE_RETRY,
                params![
                    server_id.as_str(),
                    item_id.as_str(),
                    codec::enum_to_text(&source)?
                ],
                |row| row.get(0),
            )
            .optional()?;
        let fail_count = codec::as_u64(previous.unwrap_or(0))
            .saturating_add(1)
            .min(u64::from(u32::MAX));
        let fail_count = u32::try_from(fail_count).unwrap_or(u32::MAX);
        let delay = kind.retry_delay_seconds(fail_count);
        let retry_after = retry_after_seconds
            .map(|seconds| i64::try_from(seconds).unwrap_or(i64::MAX))
            .unwrap_or(0)
            .min(MAX_RETRY_AFTER_SECONDS);
        let next_retry_at = now.saturating_add(delay.max(retry_after));
        let written = tx.execute(
            schema::SQL_UPSERT_SCRAPE_FAILURE,
            params![
                server_id.as_str(),
                item_id.as_str(),
                codec::enum_to_text(&source)?,
                codec::enum_to_text(&kind.status())?,
                i64::from(fail_count),
                next_retry_at,
            ],
        )?;
        tx.commit()?;
        // 影响 0 行 = 数据库层判定为已解除匹配（检查与写入之间被别的连接 dismiss 了）。
        Ok((written > 0).then_some(fail_count))
    }

    /// 现在该不该按这个来源拉一次。
    ///
    /// 到期条件：没有行，或 `next_retry_at` 已到。刚成功写入的行（`next_retry_at`
    /// 为 NULL）不算到期；已解除匹配的条目一律不算到期。
    pub fn due_for_scrape(
        &self,
        server_id: &ServerId,
        item_id: &ItemId,
        source: ScrapeSource,
        now: i64,
    ) -> Result<bool> {
        let conn = self.conn()?;
        if self.is_dismissed_with(&conn, server_id, item_id)? {
            return Ok(false);
        }
        let retry: Option<Option<i64>> = conn
            .query_row(
                schema::SQL_SELECT_SCRAPE_RETRY,
                params![
                    server_id.as_str(),
                    item_id.as_str(),
                    codec::enum_to_text(&source)?
                ],
                |row| row.get(1),
            )
            .optional()?;
        match retry {
            None => Ok(true),
            Some(Some(deadline)) => Ok(deadline <= now),
            Some(None) => Ok(false),
        }
    }

    /// 标记「解除匹配」：删掉这个条目的全部刮削行并写标记。
    ///
    /// 删除是为了让调用方不必再判断标记就不会显示旧结果；标记让
    /// [`Database::due_for_scrape`] 一律不再到期。
    pub fn dismiss(&self, server_id: &ServerId, item_id: &ItemId, now: i64) -> Result<()> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        tx.execute(
            schema::SQL_DELETE_SCRAPE_ROWS,
            params![server_id.as_str(), item_id.as_str()],
        )?;
        tx.execute(
            schema::SQL_UPSERT_SCRAPE_DISMISSED,
            params![server_id.as_str(), item_id.as_str(), now],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 取消「解除匹配」标记（不动已缓存的刮削行）。
    ///
    /// 用户的「重新自动匹配」应当用 [`Database::clear_scrape`]（清行 + 取消标记）。
    pub fn undismiss(&self, server_id: &ServerId, item_id: &ItemId) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            schema::SQL_DELETE_SCRAPE_DISMISSED,
            params![server_id.as_str(), item_id.as_str()],
        )?;
        Ok(())
    }

    /// 这个条目是否已被「解除匹配」。
    pub fn is_dismissed(&self, server_id: &ServerId, item_id: &ItemId) -> Result<bool> {
        let conn = self.conn()?;
        self.is_dismissed_with(&conn, server_id, item_id)
    }

    /// 「重新自动匹配」：删掉这个条目全部来源的行并取消解除标记。
    ///
    /// 下次 [`Database::due_for_scrape`] 就会重新到期，按外部 id 重新拉取。
    pub fn clear_scrape(&self, server_id: &ServerId, item_id: &ItemId) -> Result<()> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        tx.execute(
            schema::SQL_DELETE_SCRAPE_ROWS,
            params![server_id.as_str(), item_id.as_str()],
        )?;
        tx.execute(
            schema::SQL_DELETE_SCRAPE_DISMISSED,
            params![server_id.as_str(), item_id.as_str()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 删掉某个来源的全部缓存行，返回删除的行数。
    ///
    /// TMDB 条款要求缓存不得超过 6 个月、用户删掉 key 后要把缓存清空：删 key 时
    /// 调这个函数就能一次清干净。**不按服务器划分**：同一来源的缓存属于同一份第三方
    /// 条款，按服务器清只会漏掉别的库；缓存本身可重建，多删没有正确性代价。
    pub fn purge_source(&self, source: ScrapeSource) -> Result<usize> {
        let conn = self.conn()?;
        let deleted = conn.execute(
            schema::SQL_PURGE_SCRAPE_SOURCE,
            params![codec::enum_to_text(&source)?],
        )?;
        Ok(deleted)
    }

    /// 删掉某个来源里「内容已过期」的行：`0 < fetched_at < before_ts`，返回删除的行数。
    ///
    /// `fetched_at` 只表示最近一次成功（见模块文档），所以判据与当前 `status` 无关：
    /// 一次成功之后又失败的行仍带着那次成功的内容，同样要按成功时间过期（条款限制的
    /// 是内容的缓存时长）。`fetched_at = 0` 的行从未成功、不含内容，不归它删（删了只会
    /// 丢掉退避状态）。同样不按服务器划分。
    pub fn purge_older_than(&self, source: ScrapeSource, before_ts: i64) -> Result<usize> {
        let conn = self.conn()?;
        let deleted = conn.execute(
            schema::SQL_PURGE_SCRAPE_OLDER_THAN,
            params![codec::enum_to_text(&source)?, before_ts],
        )?;
        Ok(deleted)
    }

    fn is_dismissed_with(
        &self,
        conn: &rusqlite::Connection,
        server_id: &ServerId,
        item_id: &ItemId,
    ) -> Result<bool> {
        let dismissed: Option<i64> = conn
            .query_row(
                schema::SQL_SELECT_SCRAPE_DISMISSED,
                params![server_id.as_str(), item_id.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(dismissed.is_some())
    }
}

/// 把「一个来源的多行」查询结果读完（列顺序见 `schema::SQL_SELECT_SCRAPE_ROWS_BY_SOURCE`）。
fn collect_rows_by_source(
    rows: &mut rusqlite::Rows<'_>,
) -> Result<Vec<(ServerId, ItemId, ScrapeRow)>> {
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let server_id = row.get::<_, String>(0)?;
        let item_id = row.get::<_, String>(1)?;
        let key = codec::item_key(&server_id, &item_id);
        out.push((
            ServerId::new(server_id),
            ItemId::new(item_id),
            read_row(row, 2, &key)?,
        ));
    }
    Ok(out)
}

/// 把一行的 JSON 列原样编码成文本列。
fn encode_json(value: &Option<serde_json::Value>) -> Result<Option<String>> {
    value.as_ref().map(codec::encode).transpose()
}

/// 把文本列还原成 JSON（NULL 保持 NULL）。
fn decode_json(raw: Option<String>, key: &str) -> Result<Option<serde_json::Value>> {
    match raw {
        Some(raw) => codec::decode("scrape_cache", key, &raw).map(Some),
        None => Ok(None),
    }
}

/// 从 `offset` 开始读一行 `scrape_cache`（列顺序见 `schema::SQL_SELECT_SCRAPE_ROWS`）。
fn read_row(row: &Row<'_>, offset: usize, key: &str) -> Result<ScrapeRow> {
    let source: String = row.get(offset)?;
    let status: String = row.get(offset + 2)?;
    let fail_count: i64 = row.get(offset + 12)?;
    Ok(ScrapeRow {
        source: codec::enum_from_text("scrape_cache", "source", &source)?,
        external_id: row.get(offset + 1)?,
        status: codec::enum_from_text("scrape_cache", "status", &status)?,
        overview: row.get(offset + 3)?,
        overview_lang: row.get(offset + 4)?,
        poster_url: row.get(offset + 5)?,
        poster_credit: decode_json(row.get(offset + 6)?, key)?,
        backdrop_url: row.get(offset + 7)?,
        backdrop_credit: decode_json(row.get(offset + 8)?, key)?,
        page_url: row.get(offset + 9)?,
        episodes: decode_json(row.get(offset + 10)?, key)?,
        fetched_at: row.get(offset + 11)?,
        fail_count: u32::try_from(codec::as_u64(fail_count)).unwrap_or(u32::MAX),
        next_retry_at: row.get(offset + 13)?,
    })
}
