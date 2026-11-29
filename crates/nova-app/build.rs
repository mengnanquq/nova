// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 编译期注入 TMDB key（`NOVA_TMDB_KEY`）。
//!
//! `src/tmdb_key.rs` 用 `option_env!("NOVA_TMDB_KEY")` 读它；这里只做两件事：
//!
//! 1. `cargo:rerun-if-env-changed=NOVA_TMDB_KEY`。Cargo 会自动追踪源码里
//!    `env!` / `option_env!` 引用的环境变量（写进 dep-info），但仍显式输出：
//!    本脚本自己也读这个变量，而且显式声明不依赖 Cargo 的隐式行为。
//! 2. 形状校验：不合法就让编译失败。错误信息**绝不回显 key**，也不带它的长度 /
//!    前缀——构建日志会被贴到 issue 里。
//!
//! 空 / 只有空白 = 未内置（开发构建），不报错。

#[path = "build_support/tmdb_key_shape.rs"]
mod tmdb_key_shape;

/// 环境变量名（与 `src/tmdb_key.rs` 的 `option_env!` 同一个）。
const ENV_NAME: &str = "NOVA_TMDB_KEY";

fn main() {
    println!("cargo:rerun-if-env-changed={ENV_NAME}");

    let Ok(raw) = std::env::var(ENV_NAME) else {
        return;
    };
    if tmdb_key_shape::is_blank(&raw) {
        return;
    }
    if !tmdb_key_shape::is_valid(&raw) {
        // `cargo::error=` 让 Cargo 以一条编译错误显示这段文案并让本次编译失败；
        // 这里**不 panic**（build.rs 也要零 panic：崩溃只会给用户一串 backtrace，
        // 而不是一条能读的错误）。文案里不能出现 key 本身（连片段 / 长度也不给）。
        println!(
            "cargo::error=NOVA_TMDB_KEY 的形状不合法：需要 32 位十六进制的 v3 api_key，或 eyJ 开头的 v4 读取令牌。这个值不会被打出来；请检查环境变量（首尾空白会被忽略）。"
        );
        return;
    }
}
