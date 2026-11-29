// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 标题匹配用的文本归一化。
//!
//! 首页 / 媒体库的标题过滤（`nova-app` 的 `views::matches`）与本地搜索
//! （SQLite 里的 `search_key` 列 + `LIKE` 预筛）**必须同一口径**：两边都调用
//! [`fold`]，否则会出现"首页能筛出来、搜索页搜不到"的分裂。
//!
//! 归一化口径（刻意保持小）：
//!
//! - **全角 ASCII → 半角**：`U+FF01..=U+FF5E` 减去 `0xFEE0`，全角空格 `U+3000`
//!   折成普通空格。用户搜 `abc` 要能搜到标题 `ＡＢＣ`（反之亦然）；
//! - **`to_lowercase()`**：非 ASCII 字母也折（`É` → `é`）。SQLite 的 `LIKE` /
//!   `lower()` 只折 ASCII，这正是本地搜索以前漏结果的原因；
//! - **不**做 NFKC、**不**去重音（`é` 不等于 `e`）：那需要 Unicode 规范化表
//!   （`unicode-normalization` 之类的新依赖），而"重音算不算同一个字母"是产品
//!   决策，不在这次修复范围内；
//! - **不**做全角假名 / 半角假名互转：同属 Unicode 规范化表，理由同上。
//!
//! 折叠后的字符串只用于**比较**，不用于显示（`title` 列和 `payload` 里的原文
//! 一个字节都不动）。折叠可能让字符数变多（`İ` → `i̇`），所以长度不能拿来当
//! 显示宽度用。

/// 把标题 / 查询词折叠成用于比较的"搜索键"。
///
/// 两边（写入时的标题、查询词）都过这个函数，再按子串比较即可：
/// 全角与半角、大小写都不影响命中结果。
///
/// ```text
/// fold("AMÉLIE")  == "amélie"
/// fold("ＡＢＣ")   == "abc"
/// fold("沙丘")    == "沙丘"        // 中文原样
/// ```
pub fn fold(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    // 常见情况（ASCII / 中文标题）一次扫描就能确定不需要宽度折叠，省掉一次分配。
    if text.chars().all(|ch| width_fold(ch) == ch) {
        return text.to_lowercase();
    }
    text.chars()
        .map(width_fold)
        .collect::<String>()
        .to_lowercase()
}

/// 查询词（用户输入）的归一化：[`fold`] 之前先去掉首尾空白。
///
/// 写入侧的 [`fold`]（标题）**不** trim：标题首尾的空白属于原文，不能改。
/// 查询侧相反——中文输入法选词、遥控器误触、粘贴都会带出尾随空格，`"沙丘 "`
/// 必须和 `"沙丘"` 等价。首页 / 媒体库的标题过滤与本地搜索（SQL 预筛 +
/// Rust 复核）都走这个函数，两边不会再在"要不要 trim"上分叉。
///
/// 全是空白的查询词折成空串，调用方按"没有有效查询词"处理。
///
/// ```text
/// fold_query("沙丘 ")   == "沙丘"
/// fold_query(" ＡＢＣ ") == "abc"
/// ```
pub fn fold_query(term: &str) -> String {
    fold(term.trim())
}

/// 全角 ASCII / 全角空格 → 半角；其余字符原样返回。
fn width_fold(ch: char) -> char {
    match ch {
        '\u{3000}' => ' ',
        // `0xFF01..=0xFF5E` 正好是 `0x21..=0x7E` 平移 0xFEE0，映射结果一定是
        // 合法 ASCII，`from_u32` 不会失败（失败就退回原字符，不 panic）。
        '\u{FF01}'..='\u{FF5E}' => char::from_u32(ch as u32 - 0xFEE0).unwrap_or(ch),
        _ => ch,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_case_for_non_ascii_letters() {
        assert_eq!(fold("AMÉLIE"), "amélie");
        assert_eq!(fold("É"), "é");
        assert_eq!(fold("Pokémon"), "pokémon");
        assert_eq!(fold("AMÉLIE"), fold("amélie"), "两边折完必须相等");
    }

    #[test]
    fn folds_full_width_letters_and_space() {
        assert_eq!(fold("ＡＢＣ"), "abc");
        assert_eq!(fold("ＡＢＣ"), fold("abc"));
        assert_eq!(fold("１００％"), "100%");
        assert_eq!(fold("全角\u{3000}空格"), "全角 空格");
    }

    #[test]
    fn keeps_cjk_and_ascii_untouched() {
        assert_eq!(fold("沙丘"), "沙丘");
        assert_eq!(fold("Dune 第二部"), "dune 第二部");
        assert_eq!(fold(""), "");
        assert_eq!(fold("%_\\"), "%_\\");
    }

    #[test]
    fn query_terms_are_trimmed_before_folding() {
        assert_eq!(fold_query("沙丘 "), "沙丘");
        assert_eq!(fold_query(" \t沙丘\n"), "沙丘");
        assert_eq!(fold_query(" ＡＢＣ "), "abc");
        assert_eq!(fold_query("   "), "");
        assert_eq!(fold_query("沙丘"), fold("沙丘"));
    }

    /// 希腊语的词尾 sigma：整串 `to_lowercase()` 会按上下文折叠，逐字符折叠不会。
    /// 口径用整串折叠，所以标题和查询词折完是同一个串。
    #[test]
    fn lowercase_runs_on_the_whole_string() {
        assert_eq!(fold("ΟΔΟΣ"), fold("οδος"));
    }
}
