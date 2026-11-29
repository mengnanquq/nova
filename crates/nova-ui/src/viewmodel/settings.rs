// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 设置页视图模型：客户端刮削开关的三个口径 + 错误文案。
//!
//! 纯数据，无 I/O。写库 / 写密钥环都在上层（`nova-app`），这里只描述
//! “界面该显示什么”。

/// 焦点行槽位：客户端刮削开关。
pub const SLOT_SCRAPE_TOGGLE: usize = 0;

/// 焦点行槽位：返回按钮（栈只有一层时不存在，见 [`SettingsView::focus_rows`]）。
pub const SLOT_BACK: usize = 1;

/// 设置页的视图模型。
///
/// S4a 只有开关；`tmdb_key_set` 先固定为 `false` 占位，S4b 接密钥环后填值
/// （字段与调试通道 `view.settings` 的 JSON 形状在这里一次定好）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SettingsView {
    /// **实际生效**的刮削开关（落库真值 || 调试通道覆盖开关）。
    pub scrape_enabled: bool,
    /// 落库真值（用户偏好里的 `scrape_enabled`，也是界面开关显示的值）。
    pub pref_scrape_enabled: bool,
    /// 调试通道的覆盖开关是否打开（只写内存，仅本次运行）。
    pub override_enabled: bool,
    /// 密钥环里是否存了 TMDB key（S4a 恒为 `false`，不做占位控件）。
    pub tmdb_key_set: bool,
    /// 错误文案（写库失败时回滚开关并显示在这里）。
    pub error: Option<String>,
}

impl SettingsView {
    /// 空视图（开关关闭、无错误）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 焦点行：每行一个控件，`↑` / `↓` 在行间移动。
    ///
    /// 返回按钮只在**导航栈不止一层**时实例化（否则点了没反应），焦点行也跟着少一格。
    pub fn focus_rows(&self, back_available: bool) -> Vec<usize> {
        if back_available { vec![1, 1] } else { vec![1] }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_rows_drop_the_back_slot_without_a_previous_route() {
        let view = SettingsView::new();
        assert_eq!(view.focus_rows(true), vec![1, 1], "开关 + 返回各占一行");
        assert_eq!(view.focus_rows(false), vec![1], "栈只有一层时没有返回槽");
    }

    #[test]
    fn defaults_keep_scraping_off() {
        let view = SettingsView::new();
        assert!(!view.scrape_enabled, "默认关：一个第三方请求都不发");
        assert!(!view.pref_scrape_enabled);
        assert!(!view.override_enabled);
        assert!(!view.tmdb_key_set, "S4a 不接密钥环");
        assert!(view.error.is_none());
    }
}
