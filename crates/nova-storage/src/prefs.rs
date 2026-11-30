// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 用户偏好的读写。
//!
//! 偏好整体存成一条 JSON（键 [`PREFERENCES_KEY`]），而不是一列一个字段：
//! 偏好项目前还在随原型变化，整条 JSON 让"加一个偏好"不需要迁移数据库；
//! 偏好数据量小、也不需要 SQL 过滤，拆列没有收益。
//!
//! 改**一个**偏好必须走 [`Database::update_preferences`]：它把读、改、写放进一个
//! `BEGIN IMMEDIATE` 事务，两个写者并发时不会互相盖掉对方改的字段。
//!
//! `Duration` 字段由 serde 的默认表示（`{"secs":…,"nanos":…}`）往返，精度不丢。

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use nova_core::UserPreferences;

use crate::codec;
use crate::database::Database;
use crate::errors::Result;
use crate::schema::{self, PREFERENCES_KEY};

impl Database {
    /// 读用户偏好；数据库里还没有记录时返回 [`UserPreferences::default`]。
    pub fn preferences(&self) -> Result<UserPreferences> {
        let conn = self.conn()?;
        read_preferences(&conn)
    }

    /// 在**一个** `BEGIN IMMEDIATE` 事务里读-改-写用户偏好，返回落库后的完整偏好。
    ///
    /// 整条偏好是一行 JSON，所以"改一个字段"天然是读-改-写。用
    /// [`Database::preferences`] + [`Database::set_preferences`] 分两步做时，两个写者
    /// （设置页的刮削开关在后台线程、登录 / 切服务器在 UI 线程）会各自读到同一份旧值，
    /// 后写的一方把先写的那条改动整条盖掉——被盖掉的若是用户刚拨的开关，用户直接看得见。
    ///
    /// `IMMEDIATE` 让事务一开始就拿写锁（而不是等到第一条写语句才从读锁升级，那一步在
    /// WAL 下会直接 `SQLITE_BUSY` 而不进 `busy_timeout` 重试）：另一个连接要么在连接上
    /// 配置的 `busy_timeout` 内等这次提交，要么提交后才读，读到的必然是前一个写者的结果。
    /// 锁的等待逻辑因此完全交给 SQLite，本层不加锁、不加重试。
    ///
    /// `mutate` 只改传进来的这一份偏好；改完无论是否变化都会写回（幂等，少一次比较）。
    pub fn update_preferences<F>(&self, mutate: F) -> Result<UserPreferences>
    where
        F: FnOnce(&mut UserPreferences),
    {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut preferences = read_preferences(&tx)?;
        mutate(&mut preferences);
        tx.execute(
            schema::SQL_UPSERT_PREFERENCES,
            params![PREFERENCES_KEY, codec::encode(&preferences)?],
        )?;
        tx.commit()?;
        Ok(preferences)
    }

    /// 覆盖写入用户偏好（单行 upsert）。
    ///
    /// 这是**盲写**：调用方给的整条偏好会原样落库，不做合并。只想改一个字段时用
    /// [`Database::update_preferences`]，否则并发写会丢掉别人的改动。
    pub fn set_preferences(&self, preferences: &UserPreferences) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            schema::SQL_UPSERT_PREFERENCES,
            params![PREFERENCES_KEY, codec::encode(preferences)?],
        )?;
        Ok(())
    }
}

/// 在给定连接（或事务）上读一条偏好；没有记录时返回默认值。
///
/// 抽出来是为了让 [`Database::preferences`] 与 [`Database::update_preferences`] 用同一段
/// 解码逻辑：后者必须在事务内的连接上读，而不是重新借一次连接。
fn read_preferences(conn: &Connection) -> Result<UserPreferences> {
    let mut stmt = conn.prepare(schema::SQL_SELECT_PREFERENCES)?;
    let raw: Option<String> = stmt
        .query_row(params![PREFERENCES_KEY], |row| row.get(0))
        .optional()?;
    match raw {
        Some(json) => codec::decode("preferences", PREFERENCES_KEY, &json),
        None => Ok(UserPreferences::default()),
    }
}
