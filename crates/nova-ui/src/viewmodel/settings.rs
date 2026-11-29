// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 设置页视图模型：客户端刮削开关、TMDB key 状态与来源许可。
//!
//! 纯数据，无 I/O。写库 / 写密钥环 / 打开外部链接都在上层（`nova-app`），这里只描述
//! “界面该显示什么”。

/// 焦点槽：客户端刮削开关。
pub const SLOT_SCRAPE_TOGGLE: usize = 0;

/// 焦点槽：TMDB API Key 输入框（`Enter` = 把焦点交给输入框）。
pub const SLOT_KEY_INPUT: usize = 1;

/// 焦点槽：「保存」按钮（**只在输入框非空时存在**）。
pub const SLOT_KEY_SAVE: usize = 2;

/// 焦点槽：「删除 key」按钮（**只在已保存 key 时存在**）。
pub const SLOT_KEY_DELETE: usize = 3;

/// 焦点槽：「返回」按钮（导航栈只有一层时不存在，见 [`SettingsView::focus_rows`]）。
pub const SLOT_BACK: usize = 4;

/// 焦点槽：「数据来源与许可」里的第一条可点链接；第 `i` 条 = `SLOT_CREDITS + i`。
///
/// 许可链接在**开关与 key 区之后**，键盘 `↓` 一路能走到最后一条（`Enter` 打开
/// 浏览器，白名单在 `nova-app`）；`url` 为空的行不占槽。
pub const SLOT_CREDITS: usize = 5;

/// 第 `index` 条许可链接的焦点槽号。
pub fn credit_slot(index: usize) -> usize {
    SLOT_CREDITS + index
}

/// 设置页「数据来源与许可」区里**可点击**的一行。
///
/// `text` 是界面上看得见的整行文字（含来源与许可说明），`url` 是点它要打开的
/// 页面（空串 = 不可点击的纯文字行，例如 TMDB 的 notice）。URL 只允许 https + 白名单域（判据在 `nova-app` 的
/// `settings::external_url_allowed`，界面不自己判断）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreditLink {
    /// 界面上那一行文字。
    pub text: String,
    /// 点击要打开的页面。
    pub url: String,
}

impl CreditLink {
    /// 构造一行。
    pub fn new(text: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            url: url.into(),
        }
    }
}

/// 设置页的来源与许可链接（顺序即界面顺序，目标 id 是 `settings.credit.N`）。
///
/// 文案来自 `scrape-s4-plan.md` §2 / §8：TVmaze 的条款点明「linking back」即满足
/// 署名，所以整行做成链接；维基正文是 CC BY-SA 4.0（图片只显示实际那张的作者 +
/// 许可，不写死许可名）；Wikidata 数据是 CC0。
pub fn credit_links() -> Vec<CreditLink> {
    vec![
        CreditLink::new(
            "剧集：TVmaze（CC BY-SA，版本以其站点声明为准；链回 TVmaze 即满足署名）",
            "https://www.tvmaze.com/api",
        ),
        CreditLink::new("电影：Wikidata（CC0）", "https://www.wikidata.org/"),
        CreditLink::new(
            "电影简介：维基百科（正文 CC BY-SA 4.0）",
            "https://www.wikipedia.org/",
        ),
        // 维基图片不是统一许可：只用自由许可图，每张图的作者与许可随图显示在详情页署名里。
        CreditLink::new(
            "电影图片：维基百科的自由许可图片（作者与许可随图显示在详情页）",
            "https://creativecommons.org/licenses/",
        ),
    ]
}

/// 设置页的视图模型。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SettingsView {
    /// **实际生效**的刮削开关（落库真值 || 调试通道覆盖开关）。
    pub scrape_enabled: bool,
    /// 落库真值（用户偏好里的 `scrape_enabled`，也是界面开关显示的值）。
    pub pref_scrape_enabled: bool,
    /// 调试通道的覆盖开关是否打开（只写内存，仅本次运行）。
    pub override_enabled: bool,
    /// 密钥环里是否存了 TMDB key（**永不**带出 key 本身）。
    pub tmdb_key_set: bool,
    /// 缓存里还有多少行 TMDB 来源的刮削结果（删 / 换 key 后应当归零）。
    pub tmdb_rows: usize,
    /// 凭证后端是否持久化（`NOVA_CREDENTIALS=memory` / 密钥环不可用时为假）。
    pub credentials_persistent: bool,
    /// 凭证后端退化说明（状态行里照原样显示）。
    pub credential_note: Option<String>,
    /// TMDB key 的状态行（未设置 / 已保存 / 本次运行内有效）。
    pub key_status: String,
    /// TMDB 条款要求的 notice 原文（设置页「数据来源与许可」区与详情页署名共用，
    /// 由上层从 `nova-app` 的 `scrape::TMDB_NOTICE` 填）。
    pub tmdb_notice: String,
    /// 「数据来源与许可」区的可点击行。
    pub credits: Vec<CreditLink>,
    /// 开关写库失败的文案（开关区块的错误区）。
    pub error: Option<String>,
    /// key 保存 / 删除失败的文案（key 区块的错误区，**不含明文**）。
    pub key_error: Option<String>,
}

impl SettingsView {
    /// 空视图（开关关闭、无 key、无错误；许可链接照常列出）。
    pub fn new() -> Self {
        Self {
            credits: credit_links(),
            ..Self::default()
        }
    }

    /// 某个焦点槽此刻是否有控件。
    ///
    /// 「保存」跟输入框内容走，「删除 key」跟密钥环状态走：「返回」跟导航栈走，
    /// `5` 起是「数据来源与许可」里的许可链接（`url` 非空才有，顺序与 `credits` 一致）。
    pub fn slot_present(&self, slot: usize, back_available: bool, key_input_filled: bool) -> bool {
        match slot {
            SLOT_SCRAPE_TOGGLE | SLOT_KEY_INPUT => true,
            SLOT_KEY_SAVE => key_input_filled,
            SLOT_KEY_DELETE => self.tmdb_key_set,
            SLOT_BACK => back_available,
            _ => self
                .credits
                .get(slot - SLOT_CREDITS)
                .is_some_and(|credit| !credit.url.is_empty()),
        }
    }

    /// 此刻存在的焦点槽（升序）。
    pub fn present_slots(&self, back_available: bool, key_input_filled: bool) -> Vec<usize> {
        (0..credit_slot(self.credits.len()))
            .filter(|slot| self.slot_present(*slot, back_available, key_input_filled))
            .collect()
    }

    /// 焦点行：每个槽一行，**宽度 0 = 那个控件不存在**。
    ///
    /// 槽位编号固定（`0` 开关、`1` 输入框、`2` 保存、`3` 删除、`4` 返回、`5` 起是许可
    /// 链接），条件控件消失时对应行宽为 0——`.slint` 侧的焦点环与 `nova-app` 的
    /// `view.settings.focus.target` 都按同一个槽号比较，不各自算一份。
    pub fn focus_rows(&self, back_available: bool, key_input_filled: bool) -> Vec<usize> {
        (0..credit_slot(self.credits.len()))
            .map(|slot| usize::from(self.slot_present(slot, back_available, key_input_filled)))
            .collect()
    }

    /// `↑` / `↓` 在**存在的**控件之间移动，`←` / `→` 不动（每行一个控件）。
    ///
    /// 焦点落在不存在的槽上（刚清空输入 / 刚删掉 key）时先夹到最近的现存槽：
    /// 直接沿用旧下标会让焦点停在一个画不出来的控件上。
    pub fn move_focus(
        &self,
        focus: usize,
        dy: i32,
        back_available: bool,
        key_input_filled: bool,
    ) -> usize {
        let present = self.present_slots(back_available, key_input_filled);
        let Some(last) = present.len().checked_sub(1) else {
            return 0;
        };
        let at = match present.iter().position(|slot| *slot == focus) {
            Some(at) => at,
            // 不存在的槽：取它前面最近的现存槽，没有就取第一个。
            None => present.iter().rposition(|slot| *slot < focus).unwrap_or(0),
        };
        if dy > 0 {
            present[(at + 1).min(last)]
        } else if dy < 0 {
            present[at.saturating_sub(1)]
        } else {
            present[at]
        }
    }

    /// 重贴后把焦点夹到存在的槽上（`view.settings.focus` 与 `.slint` 焦点环同口径）。
    pub fn clamp_focus(&self, focus: usize, back_available: bool, key_input_filled: bool) -> usize {
        self.move_focus(focus, 0, back_available, key_input_filled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_rows_drop_the_back_slot_without_a_previous_route() {
        let view = SettingsView::new();
        assert_eq!(
            view.focus_rows(true, false),
            vec![1, 1, 0, 0, 1, 1, 1, 1, 1],
            "开关 + 输入框 + 返回 + 4 条许可链接；没有输入时没有「保存」，没有 key 时没有「删除」"
        );
        assert_eq!(
            view.focus_rows(false, false),
            vec![1, 1, 0, 0, 0, 1, 1, 1, 1]
        );
    }

    #[test]
    fn focus_rows_follow_the_input_and_the_saved_key() {
        let mut view = SettingsView::new();
        assert_eq!(view.focus_rows(true, true), vec![1, 1, 1, 0, 1, 1, 1, 1, 1]);
        view.tmdb_key_set = true;
        assert_eq!(view.focus_rows(true, true), vec![1, 1, 1, 1, 1, 1, 1, 1, 1]);
    }

    /// 许可链接也是焦点槽（`5` 起，顺序与 `credits` 一致）：`↓` 能一条条走到最后。
    #[test]
    fn credit_links_take_focus_slots_after_the_back_button() {
        let view = SettingsView::new();
        assert_eq!(SLOT_CREDITS, 5, "跳转槽号是固定编号，不能随手改");
        assert_eq!(credit_slot(0), 5);
        assert_eq!(credit_slot(3), 8);
        assert!(view.slot_present(credit_slot(3), true, false));
        assert!(
            !view.slot_present(credit_slot(4), true, false),
            "没有第 5 条链接"
        );

        // 从「返回」一路 `↓`：依次经过每一条许可链接，最后停在那里。
        let mut focus = SLOT_BACK;
        for index in 0..view.credits.len() {
            focus = view.move_focus(focus, 1, true, false);
            assert_eq!(focus, credit_slot(index), "第 {index} 条许可链接");
        }
        let last = view.credits.len() - 1;
        assert_eq!(
            view.move_focus(focus, 1, true, false),
            credit_slot(last),
            "最后一条再 `↓` 不动"
        );
        assert_eq!(view.move_focus(credit_slot(0), -1, true, false), SLOT_BACK);
    }

    /// `url` 为空的行是纯文字（例如 notice）：不占槽，`↓` 直接跳过。
    #[test]
    fn credit_links_without_a_url_have_no_focus_slot() {
        let mut view = SettingsView::new();
        view.credits[1].url.clear();
        assert!(!view.slot_present(credit_slot(1), true, false));
        assert_eq!(
            view.move_focus(credit_slot(0), 1, false, false),
            credit_slot(2),
            "跳过不可点的那一行"
        );
        assert_eq!(view.focus_rows(false, false).len(), 4 + credit_slot(0));
    }

    #[test]
    fn move_focus_skips_absent_slots_and_clamps_at_the_ends() {
        let mut view = SettingsView::new();
        // 没有输入、没有 key、栈只有一层：开关 → 输入框 → 「返回」不在 → 许可链接。
        assert_eq!(
            view.move_focus(SLOT_SCRAPE_TOGGLE, 1, false, false),
            SLOT_KEY_INPUT
        );
        assert_eq!(
            view.move_focus(SLOT_KEY_INPUT, 1, false, false),
            credit_slot(0),
            "「保存」/「删除」/「返回」都不存在：直接落到第一条许可链接"
        );
        assert_eq!(
            view.move_focus(SLOT_SCRAPE_TOGGLE, -1, false, false),
            SLOT_SCRAPE_TOGGLE
        );
        // 有输入 + 已保存 + 能返回：四格全在。
        view.tmdb_key_set = true;
        assert_eq!(
            view.move_focus(SLOT_KEY_INPUT, 1, true, true),
            SLOT_KEY_SAVE
        );
        assert_eq!(
            view.move_focus(SLOT_KEY_SAVE, 1, true, true),
            SLOT_KEY_DELETE
        );
        assert_eq!(view.move_focus(SLOT_KEY_DELETE, 1, true, true), SLOT_BACK);
        // 删掉 key 后从「返回」往上：跳过消失的「删除」。
        assert_eq!(view.move_focus(SLOT_BACK, -1, true, true), SLOT_KEY_DELETE);
        view.tmdb_key_set = false;
        assert_eq!(view.move_focus(SLOT_BACK, -1, true, true), SLOT_KEY_SAVE);
        assert_eq!(
            view.move_focus(SLOT_KEY_DELETE, 0, true, true),
            SLOT_KEY_SAVE,
            "焦点停在不存在的槽上时夹到最近的现存槽"
        );
    }

    #[test]
    fn defaults_keep_scraping_off_and_lists_the_licenses() {
        let view = SettingsView::new();
        assert!(!view.scrape_enabled, "默认关：一个第三方请求都不发");
        assert!(!view.pref_scrape_enabled);
        assert!(!view.override_enabled);
        assert!(!view.tmdb_key_set);
        assert_eq!(view.tmdb_rows, 0);
        assert!(!view.credentials_persistent, "空视图不代表持久凭证");
        assert!(view.credential_note.is_none());
        assert!(view.error.is_none());
        assert!(view.key_error.is_none());
        assert!(view.key_status.is_empty());
        assert!(view.tmdb_notice.is_empty());
        assert_eq!(
            view.credits.len(),
            4,
            "TVmaze / Wikidata / 维基 / CC 各一行"
        );
        for credit in &view.credits {
            assert!(credit.url.starts_with("https://"), "{}", credit.url);
            assert!(!credit.text.trim().is_empty());
        }
    }
}
