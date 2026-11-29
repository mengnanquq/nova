// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! `build.rs` 的 TMDB key 形状校验必须与 `nova_scrape::TmdbKey::parse` 同口径。
//!
//! `build.rs` 不能依赖 `nova-scrape`（那会为宿主再编译一遍 tokio / reqwest），所以
//! 校验逻辑复写了一份很小的实现在 `build_support/tmdb_key_shape.rs`，这里用
//! `#[path]` 包含**同一份源码**，逐条对着 `nova_scrape::validate_tmdb_key` 比对。

#[path = "../build_support/tmdb_key_shape.rs"]
mod tmdb_key_shape;

/// 代表性输入：合法 / 非法 / 边界（首尾空白、长度 31/33、非十六进制、JWT 前缀）。
const CASES: &[&str] = &[
    // v3 api_key：32 位十六进制。
    "0123456789abcdef0123456789abcdef",
    "FEDCBA9876543210FEDCBA9876543210",
    " 0123456789abcdef0123456789abcdef ",
    "\n0123456789abcdef0123456789abcdef\t",
    // 长度差一位。
    "0123456789abcdef0123456789abcde",
    "0123456789abcdef0123456789abcdef0",
    // 非十六进制。
    "0123456789abcdef0123456789abcdeg",
    "0123456789abcdef 123456789abcdef",
    // v4 读取令牌（eyJ 开头）。
    "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJub3ZhIn0.c2ln",
    " eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJub3ZhIn0.c2ln ",
    "eyJ",
    "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJub3ZhIn0.c2ln+",
    "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJub3ZhIn0.c2ln/",
    // 其它形状。
    "",
    "   ",
    "badkey",
    "Bearer 0123456789abcdef0123456789abcdef",
];

#[test]
fn build_script_shape_matches_nova_scrape() {
    for case in CASES {
        let ours = tmdb_key_shape::is_valid(case);
        let theirs = nova_scrape::validate_tmdb_key(case).is_ok();
        assert_eq!(
            ours, theirs,
            "形状校验与 nova_scrape 不一致：输入 {case:?}（build.rs={ours}, nova-scrape={theirs}）"
        );
    }
}

/// 空 / 只有空白 = 未内置，与 `TmdbKey::parse` 的拒绝一致（这几种输入不会被当成 key）。
#[test]
fn blank_inputs_are_not_builtin() {
    for blank in ["", " ", "\t\n  "] {
        assert!(tmdb_key_shape::is_blank(blank), "{blank:?}");
        assert!(!tmdb_key_shape::is_valid(blank), "{blank:?}");
    }
    assert!(!tmdb_key_shape::is_blank(
        " 0123456789abcdef0123456789abcdef "
    ));
}
