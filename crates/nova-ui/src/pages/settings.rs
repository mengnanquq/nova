// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 设置页绑定层：视图模型 → Slint 属性。

use crate::AppWindow;
use crate::viewmodel::SettingsView;

/// 把设置页视图写进 Slint。
///
/// 开关显示的是**落库真值**（`pref_scrape_enabled`）：调试通道的覆盖开关只影响
/// 实际生效值，不冒充用户偏好（打开时页面上会有一行只读说明）。
pub fn apply(ui: &AppWindow, view: &SettingsView) {
    ui.set_settings_scrape_enabled(view.pref_scrape_enabled);
    ui.set_settings_override(view.override_enabled);
    ui.set_settings_error(view.error.clone().unwrap_or_default().into());
}
