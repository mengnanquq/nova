// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 语言标签。
//!
//! 服务端与播放引擎返回的语言字段非常不统一（`zh`、`chi`、`zh-Hans`、`Chinese`、空字符串都有）。
//! 这里保留原样保存 + 主语言子标签比较：宁可匹配失败，也不要匹配错误语言的字幕
//! 或音轨——错配字幕比没有字幕更糟。
//!
//! 服务端（`eng` / `chi`）与 mpv（`lang` 通常也是 ISO 639-2/B）都会给 3 字母码，
//! 而 [`Language::matches`] 只比较主语言子标签：不归一化的话 `eng` 与用户偏好的 `en`
//! 永远匹配不上。归一化因此放在这里做**唯一实现**（[`normalize_language`]），
//! `nova-provider` 与 `nova-playback-mpv` 共用。
//!
//! 注意：归一化是**显式**的。[`Language::new`] 与 serde 都保持原样字符串的
//! 身份语义——用户偏好里已经存下的 `chi` 不会被静默改写，显示与回写也不变。

use serde::{Deserialize, Serialize};
use std::fmt;

/// BCP-47 风格的语言标签。ETag 级别的原样字符串，比较时只看主语言子标签。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Language(String);

impl Language {
    /// 原样保存语言标签。
    pub fn new(tag: impl Into<String>) -> Self {
        Self(tag.into())
    }

    /// 未标注语言（服务端常见）。
    pub fn undetermined() -> Self {
        Self::new("und")
    }

    /// 英语。
    pub fn english() -> Self {
        Self::new("en")
    }

    /// 底层字符串。
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 主语言子标签（`zh-Hans-CN` -> `zh`）。
    pub fn primary(&self) -> &str {
        self.0.split(['-', '_']).next().unwrap_or(&self.0)
    }

    /// 语言未知。
    pub fn is_undetermined(&self) -> bool {
        matches!(self.primary(), "" | "und" | "unknown")
    }

    /// 主语言子标签是否相同（大小写不敏感）。任一方未标注时恒为 `false`。
    pub fn matches(&self, other: &Self) -> bool {
        !self.is_undetermined()
            && !other.is_undetermined()
            && self.primary().eq_ignore_ascii_case(other.primary())
    }
}

impl Default for Language {
    fn default() -> Self {
        Self::undetermined()
    }
}

impl fmt::Display for Language {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for Language {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for Language {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<Option<String>> for Language {
    fn from(value: Option<String>) -> Self {
        match value {
            Some(tag) if !tag.trim().is_empty() => Self::new(tag),
            _ => Self::undetermined(),
        }
    }
}

/// ISO 639-2（3 字母）→ ISO 639-1（2 字母）。
///
/// 服务端（Emby / Jellyfin）与 mpv 都给 3 字母码（`eng` / `chi` / `zho`），而
/// [`Language::matches`] 只比较主语言子标签，`eng` 与 `en` 匹配不上——不归一化的话，
/// 按语言挑字幕 / 音轨会全部落空。这张表只覆盖常见语种；查不到就原样保留
/// （宁可匹配失败，也不要匹配错）。
const ISO639_2_TO_1: &[(&str, &str)] = &[
    ("ara", "ar"),
    ("bul", "bg"),
    ("ces", "cs"),
    ("chi", "zh"),
    ("zho", "zh"),
    ("dan", "da"),
    ("dut", "nl"),
    ("nld", "nl"),
    ("ell", "el"),
    ("gre", "el"),
    ("eng", "en"),
    ("est", "et"),
    ("fin", "fi"),
    ("fra", "fr"),
    ("fre", "fr"),
    ("ger", "de"),
    ("deu", "de"),
    ("heb", "he"),
    ("hin", "hi"),
    ("hrv", "hr"),
    ("hun", "hu"),
    ("ind", "id"),
    ("ita", "it"),
    ("jpn", "ja"),
    ("kor", "ko"),
    ("lav", "lv"),
    ("lit", "lt"),
    ("may", "ms"),
    ("msa", "ms"),
    ("nor", "nb"),
    ("pol", "pl"),
    ("por", "pt"),
    ("ron", "ro"),
    ("rum", "ro"),
    ("rus", "ru"),
    ("slo", "sk"),
    ("slk", "sk"),
    ("slv", "sl"),
    ("spa", "es"),
    ("srp", "sr"),
    ("swe", "sv"),
    ("tha", "th"),
    ("tur", "tr"),
    ("ukr", "uk"),
    ("vie", "vi"),
];

/// 把服务端 / 播放引擎给的语言字段归一化成 [`Language`]。
///
/// - 空串 / `und` / `unknown` / `mul` / `zxx` → [`Language::undetermined`]
/// - 3 字母 ISO 639-2 码 → 2 字母 ISO 639-1（`chi` / `zho` → `zh`）
/// - 主语言统一小写，区域子标签保持原样（`ZH-Hans` → `zh-Hans`）
///
/// 只在这一层归一化：它不修改已保存的值（[`Language::new`] / serde 仍原样保存），
/// 所以旧偏好与旧缓存不受影响。
pub fn normalize_language(raw: Option<&str>) -> Language {
    let Some(raw) = raw else {
        return Language::undetermined();
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Language::undetermined();
    }

    let mut parts = trimmed.split(['-', '_']);
    let Some(primary_raw) = parts.next() else {
        return Language::undetermined();
    };
    let primary = primary_raw.to_ascii_lowercase();
    if matches!(primary.as_str(), "und" | "unknown" | "mul" | "zxx") {
        return Language::undetermined();
    }

    let normalized = ISO639_2_TO_1
        .iter()
        .find(|(three, _)| *three == primary)
        .map_or(primary, |(_, two)| (*two).to_owned());

    let suffix: Vec<&str> = parts.filter(|part| !part.is_empty()).collect();
    if suffix.is_empty() {
        Language::new(normalized)
    } else {
        Language::new(format!("{normalized}-{}", suffix.join("-")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_subtag_is_extracted() {
        assert_eq!(Language::new("zh-Hans-CN").primary(), "zh");
        assert_eq!(Language::new("pt_BR").primary(), "pt");
        assert_eq!(Language::new("en").primary(), "en");
        assert_eq!(Language::new("").primary(), "");
    }

    #[test]
    fn matching_ignores_region_and_case() {
        let zh_hans = Language::new("zh-Hans");
        let zh_tw = Language::new("ZH-TW");
        assert!(zh_hans.matches(&zh_tw));
        assert!(!zh_hans.matches(&Language::english()));
    }

    #[test]
    fn undetermined_never_matches() {
        let und = Language::undetermined();
        assert!(und.is_undetermined());
        assert!(!und.matches(&Language::undetermined()));
        assert!(!Language::new("").matches(&Language::new("")));
        // 服务端偶尔返回空字符串，不能因此认为两者语言一致。
        assert!(!Language::from(Some(String::new())).matches(&Language::english()));
    }

    #[test]
    fn from_optional_string() {
        assert_eq!(Language::from(None::<String>), Language::undetermined());
        assert_eq!(Language::from(Some("  ".into())), Language::undetermined());
        assert_eq!(Language::from(Some("ja".into())), Language::new("ja"));
    }

    #[test]
    fn normalize_language_trims_and_lowercases_the_primary_subtag() {
        assert_eq!(normalize_language(Some("ENG")).as_str(), "en");
        assert_eq!(normalize_language(Some("  Eng  ")).as_str(), "en");
        assert_eq!(
            normalize_language(Some("ZH-Hans-CN")).as_str(),
            "zh-Hans-CN"
        );
        assert_eq!(normalize_language(Some("en_US")).as_str(), "en-US");
        // 不认识的三字母码原样保留，不要猜。
        assert_eq!(normalize_language(Some("tlh")).as_str(), "tlh");
    }

    #[test]
    fn normalize_language_maps_iso639_2_and_undetermined_markers() {
        assert_eq!(normalize_language(Some("chi")).as_str(), "zh");
        assert_eq!(normalize_language(Some("zho-Hant")).as_str(), "zh-Hant");
        assert_eq!(normalize_language(Some("jpn")).as_str(), "ja");
        for raw in ["und", "unknown", "mul", "zxx"] {
            assert!(normalize_language(Some(raw)).is_undetermined(), "{raw}");
        }
        assert!(normalize_language(None).is_undetermined());
    }
}
