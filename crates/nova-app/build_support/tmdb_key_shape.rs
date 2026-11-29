// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

// TMDB key 的形状校验：**同一份源码**被 `build.rs`（`#[path]`）与
// `tests/builtin_key_shape.rs`（`#[path]`）包含，两边不会各自漂移。
//
// 口径与 `nova_scrape::TmdbKey::parse` 一致：
// - v4 读取令牌（JWT）：`eyJ` 开头，且全是 base64url 字符或 `.`；
// - v3 api_key：32 位十六进制。
//
// 这里刻意不依赖任何 crate：build.rs 的依赖会为宿主再编译一遍整个 nova-scrape
// （含 tokio / reqwest）。一致性由 `tests/builtin_key_shape.rs` 对着
// `nova_scrape::validate_tmdb_key` 逐条比对。

/// 去掉首尾空白后是不是空（空 / 只有空白 = 未内置）。
pub fn is_blank(raw: &str) -> bool {
    raw.trim().is_empty()
}

/// 形状是否合法（比较前先去掉首尾空白）。
pub fn is_valid(raw: &str) -> bool {
    let key = raw.trim();
    let is_bearer = key.starts_with("eyJ")
        && key.len() > 3
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    if is_bearer {
        return true;
    }
    key.len() == 32 && key.bytes().all(|byte| byte.is_ascii_hexdigit())
}
