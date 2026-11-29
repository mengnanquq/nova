// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 日志初始化与**运行时**过滤调整（调试通道 `{"cmd":"log",...}`）。
//!
//! 以前过滤只在进程启动时由 `NOVA_LOG` 决定一次，排查"现在这一刻发生了什么"只能
//! 重开进程。这里把 `EnvFilter` 装进 `tracing_subscriber::reload`，主线程上就能换。
//!
//! 代价很小：`reload` 就是一层可原子替换的 `Layer`，一次 `reload` 只做一次字符串
//! 解析 + 原子交换，不开线程、不重建 subscriber、不影响写日志的调用方。
//!
//! 过滤规格（`reload` 命令的口径）：
//! - 不给 `target`：整份过滤换成 `level`（与 `NOVA_LOG=debug` 等价）；
//! - 给了 `target`：在**当前默认级别**后面追加 `target=level`（与
//!   `NOVA_LOG=warn,nova_playback_mpv=debug` 等价），其余 target 的级别不变。
//!
//! 没装过 `init()` 的进程（测试、库使用方）调用 [`reload`] 会得到明确错误，而不是
//! 静默不生效。

use std::sync::{Mutex, OnceLock};

use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::reload;
use tracing_subscriber::util::SubscriberInitExt;

/// 默认级别（与 `NOVA_LOG` 未设置时一致）。
const DEFAULT_LEVEL: &str = "warn";

type Handle = reload::Handle<EnvFilter, tracing_subscriber::Registry>;

static RELOAD: OnceLock<Handle> = OnceLock::new();
/// 当前生效的过滤规格（`reload` 追加 target 时需要默认级别）。
static SPEC: Mutex<String> = Mutex::new(String::new());

/// 安装带 reload 的 subscriber（`main` 在解析参数前调用一次）。
///
/// 已经装过 subscriber（测试里）时不覆盖：`try_init` 失败只说明有人先装了，
/// 这时 `log` 命令会明确报"未启用 reload"，而不是假装成功。
pub fn init() {
    let spec = std::env::var("NOVA_LOG").unwrap_or_else(|_| DEFAULT_LEVEL.to_owned());
    let spec = EnvFilter::try_new(&spec)
        .map(|_| spec)
        .unwrap_or_else(|_| DEFAULT_LEVEL.to_owned());
    let filter = EnvFilter::try_new(&spec).unwrap_or_else(|_| EnvFilter::new(DEFAULT_LEVEL));
    let (filter, handle) = reload::Layer::new(filter);
    let subscriber = tracing_subscriber::registry().with(filter).with(
        tracing_subscriber::fmt::layer()
            .with_writer(std::io::stderr)
            .with_target(false),
    );
    if subscriber.try_init().is_ok() {
        if let Ok(mut current) = SPEC.lock() {
            *current = spec;
        }
        let _ = RELOAD.set(handle);
    }
}

/// 运行时调整过滤；返回生效的规格（脚本可以据此确认）。
pub fn reload(level: &str, target: Option<&str>) -> Result<String, String> {
    let Some(handle) = RELOAD.get() else {
        return Err("日志订阅器未启用 reload（不是由 nova-desktop 的 main 启动的？）".to_owned());
    };
    let spec = {
        let base = SPEC
            .lock()
            .map(|spec| spec.clone())
            .unwrap_or_else(|_| DEFAULT_LEVEL.to_owned());
        filter_spec(level, target, &base)
    };
    let filter = EnvFilter::try_new(&spec).map_err(|error| format!("过滤规则不合法：{error}"))?;
    handle
        .reload(filter)
        .map_err(|error| format!("应用过滤规则失败：{error}"))?;
    if let Ok(mut current) = SPEC.lock() {
        *current = spec.clone();
    }
    Ok(spec)
}

/// 由当前默认规格 + 请求拼出新的过滤规格（纯函数，直接单测）。
fn filter_spec(level: &str, target: Option<&str>, base: &str) -> String {
    match target {
        Some(target) => format!("{base},{target}={level}"),
        None => level.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_replaces_the_default_or_appends_a_target() {
        assert_eq!(filter_spec("debug", None, "warn"), "debug");
        assert_eq!(
            filter_spec("debug", Some("nova_playback_mpv"), "warn"),
            "warn,nova_playback_mpv=debug"
        );
        // 拼出来的规则必须能被 EnvFilter 解析（否则 reload 会在运行时失败）。
        for spec in [
            filter_spec("trace", None, "warn"),
            filter_spec("off", Some("nova_playback"), "info"),
        ] {
            assert!(EnvFilter::try_new(&spec).is_ok(), "{spec}");
        }
    }

    /// 没有装过 reload subscriber 时必须明确报错（不能静默成功）。
    #[test]
    fn reload_without_a_subscriber_reports_an_error() {
        // 本进程里 `init()` 只会由二进制入口调用；测试进程没有它。
        if RELOAD.get().is_none() {
            let error = reload("debug", None).expect_err("没有 subscriber 时不能成功");
            assert!(error.contains("reload"), "{error}");
        }
    }
}
