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
    // 总长正好 32 的 v4 令牌："eyJ" + 29 位十六进制。不能因为「32 位」就被当成 v3
    // 的 api_key（两条分支都必须先看 eyJ 前缀）。
    "eyJ0123456789abcdef0123456789abc",
    // 32 位、含 `-` / `_`、但不以 eyJ 开头：既不是十六进制、也不是 JWT，两边都得拒。
    "0123456789abcdef0123456789abcd-_",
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

/// 两条「长得像另一种形状」的输入：总长 32 的 `eyJ…`（29 位十六进制）必须走 JWT 分支；
/// 32 位、含 `-` / `_`、不以 `eyJ` 开头的必须被拒（不是十六进制，也不是 JWT）。
///
/// 修复前 `CASES` 只有「明显的」两种形状，这两种最容易让两份实现漂移：一份按长度
/// 先判十六进制、另一份按前缀先判 JWT，就会给出不同答案。
#[test]
fn ambiguous_shapes_are_resolved_the_same_way_on_both_sides() {
    let jwt_like_32 = "eyJ0123456789abcdef0123456789abc";
    assert_eq!(jwt_like_32.len(), 32);
    assert!(tmdb_key_shape::is_valid(jwt_like_32), "{jwt_like_32:?}");
    assert!(
        nova_scrape::validate_tmdb_key(jwt_like_32).is_ok(),
        "{jwt_like_32:?} 应被当成 v4 令牌"
    );

    let base64url_like_32 = "0123456789abcdef0123456789abcd-_";
    assert_eq!(base64url_like_32.len(), 32);
    assert!(
        !tmdb_key_shape::is_valid(base64url_like_32),
        "{base64url_like_32:?}"
    );
    assert!(
        nova_scrape::validate_tmdb_key(base64url_like_32).is_err(),
        "{base64url_like_32:?} 既不是 v3 api_key 也不是 v4 令牌"
    );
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

/// `build.rs` 也要零 panic：形状不合法时打 `cargo::error=` 并正常 `return`。
///
/// 修复前这里是 `panic!`，用户只会看到 `thread 'main' panicked at build.rs:…`
/// 加一段 backtrace；`cargo::error=` 给出的是一条普通的编译错误。
#[test]
fn build_script_reports_bad_shape_as_a_cargo_error() {
    let source = include_str!("../build.rs");
    assert!(
        source.contains("cargo::error="),
        "build.rs 必须用 cargo::error 报错"
    );
    for forbidden in ["panic!", "unreachable!", "todo!", "expect(", "unwrap("] {
        assert!(
            !source.contains(forbidden),
            "build.rs 不得出现 {forbidden}（要么用 cargo::error，要么正常返回）"
        );
    }
}
