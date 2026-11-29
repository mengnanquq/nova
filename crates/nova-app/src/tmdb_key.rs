// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! TMDB key 的来源：编译期内置（发布包）或用户自填（开发构建）。
//!
//! 放在 `nova-app` 而不是 `nova-scrape`：`nova-scrape` 是纯库，key 由调用方传入
//! （它不认识密钥环，也不该认识构建环境）；读密钥环、决定生效 key、拼
//! [`crate::scrape::ScrapeSettings`] 都在应用层。`nova-app` 的 `build.rs` 负责校验
//! 编译期注入的形状，见 `build_support/tmdb_key_shape.rs`。
//!
//! 规则（`scrape-plan.md` 用户定稿）：
//!
//! - 构建内置了 key → **生效 key = 内置 key**；密钥环里的用户 key 不读、不用、不删；
//! - 没内置 → 维持原行为，从密钥环读用户 key；
//! - 内置 key 变化不 purge（key 来自环境变量，进程里没有"旧内置 key"可比）；
//!   用户删 / 换自己的 key 照旧 purge（[`crate::settings`]）。
//!
//! 二进制里能提取出内置 key 是**已知且接受**的（见 `docs/architecture.md`）。

use nova_secrets::SecretString;

/// 编译期注入 TMDB key 的环境变量名（`build.rs` 用同一个）。
pub const BUILTIN_ENV: &str = "NOVA_TMDB_KEY";

/// 编译期内置的 TMDB key（发布包有，开发构建通常没有）。
///
/// 由 `build.rs` 在编译时校验形状：不合法直接编译失败（错误信息不回显 key）。
/// 空 / 只有空白按「未内置」处理，首尾空白在这里去掉（与
/// `nova_scrape::TmdbKey::parse` 同口径）。
///
/// `pub(crate)`：只给 [`crate::local::Local::open`] 用。集成测试（`tests/`）要内置 key
/// 走 [`crate::local::Local::open_with`] 的参数，不要把这个函数放出去——它把构建环境
/// 泄进库的公开 API，谁都能拿到发布包里的 key。
#[must_use]
pub(crate) fn builtin_tmdb_key() -> Option<&'static str> {
    option_env!("NOVA_TMDB_KEY")
        .map(str::trim)
        .filter(|key| !key.is_empty())
}

/// 生效 key 的来源。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KeySource {
    /// 编译期内置（发布包）：用户 key 不参与。
    Builtin,
    /// 用户在设置页填的 key（存系统密钥环）。
    User,
    /// 没有 key：TMDB 完全不参与。
    #[default]
    None,
}

impl KeySource {
    /// 决定生效 key。**测试不读编译期环境变量**：两路输入都从参数进。
    ///
    /// 内置 key 优先：有内置 key 时连用户 key 都不看（调用方也不该去读密钥环）。
    /// 内置 key 为空 / 只有空白按 `None` 处理（见 [`builtin_tmdb_key`]）。
    #[must_use]
    pub fn resolve(builtin: Option<&str>, user: Option<SecretString>) -> ResolvedKey {
        if let Some(key) = builtin.map(str::trim).filter(|key| !key.is_empty()) {
            return ResolvedKey {
                key: Some(SecretString::new(key)),
                source: Self::Builtin,
            };
        }
        match user {
            Some(key) => ResolvedKey {
                key: Some(key),
                source: Self::User,
            },
            None => ResolvedKey {
                key: None,
                source: Self::None,
            },
        }
    }

    /// 写进 `view.settings.tmdb_key_source` 的字符串（**永不**带出 key 本身）。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::User => "user",
            Self::None => "none",
        }
    }
}

impl From<KeySource> for nova_ui::TmdbKeySource {
    fn from(source: KeySource) -> Self {
        match source {
            KeySource::Builtin => Self::Builtin,
            KeySource::User => Self::User,
            KeySource::None => Self::None,
        }
    }
}

/// [`KeySource::resolve`] 的结果：生效 key 与它的来源。
///
/// `Debug` 不打印明文（[`SecretString`] 自己的 `Debug` 已经脱敏）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedKey {
    /// 生效的 key（明文只在内存里）；`None` = 没有 key。
    pub key: Option<SecretString>,
    /// key 从哪来。
    pub source: KeySource,
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUILTIN: &str = "0123456789abcdef0123456789abcdef";
    const USER: &str = "fedcba9876543210fedcba9876543210";

    /// 四种组合：有无内置 key × 有无用户 key。
    #[test]
    fn resolve_prefers_builtin_and_never_falls_back_to_the_user_key() {
        let both = KeySource::resolve(Some(BUILTIN), Some(SecretString::new(USER)));
        assert_eq!(both.source, KeySource::Builtin);
        assert_eq!(both.key.as_ref().map(SecretString::expose), Some(BUILTIN));

        let builtin_only = KeySource::resolve(Some(BUILTIN), None);
        assert_eq!(builtin_only.source, KeySource::Builtin);
        assert_eq!(
            builtin_only.key.as_ref().map(SecretString::expose),
            Some(BUILTIN)
        );

        let user_only = KeySource::resolve(None, Some(SecretString::new(USER)));
        assert_eq!(user_only.source, KeySource::User);
        assert_eq!(user_only.key.as_ref().map(SecretString::expose), Some(USER));

        let none = KeySource::resolve(None, None);
        assert_eq!(none.source, KeySource::None);
        assert!(none.key.is_none());
    }

    /// 空 / 只有空白的内置 key = 未内置（与 `build.rs` 的判据同一口径）。
    #[test]
    fn blank_builtin_counts_as_not_built_in() {
        for blank in ["", "   ", "\n\t"] {
            let resolved = KeySource::resolve(Some(blank), Some(SecretString::new(USER)));
            assert_eq!(resolved.source, KeySource::User, "内置值为 {blank:?}");
            assert_eq!(resolved.key.as_ref().map(SecretString::expose), Some(USER));
        }
    }

    /// 内置 key 的首尾空白在生效时去掉（`TmdbKey::parse` 也会 trim）。
    #[test]
    fn builtin_key_is_trimmed() {
        let resolved = KeySource::resolve(Some(&format!("  {BUILTIN}\n")), None);
        assert_eq!(resolved.source, KeySource::Builtin);
        assert_eq!(
            resolved.key.as_ref().map(SecretString::expose),
            Some(BUILTIN)
        );
    }

    /// 来源字符串就是 `view.settings` 的三个取值。
    #[test]
    fn source_strings_are_stable() {
        assert_eq!(KeySource::Builtin.as_str(), "builtin");
        assert_eq!(KeySource::User.as_str(), "user");
        assert_eq!(KeySource::None.as_str(), "none");
    }

    /// `Debug` 不泄漏明文。
    #[test]
    fn debug_never_prints_the_key() {
        let resolved = KeySource::resolve(Some(BUILTIN), Some(SecretString::new(USER)));
        let debug = format!("{resolved:?}");
        assert!(!debug.contains(BUILTIN), "{debug}");
        assert!(!debug.contains(USER), "{debug}");
    }
}
