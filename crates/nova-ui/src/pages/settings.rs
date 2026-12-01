// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 设置页绑定层：视图模型 → Slint 属性（含崩溃日志导出的结果行）。

use crate::AppWindow;
use crate::pages::convert;
use crate::viewmodel::SettingsView;

/// 把设置页视图写进 Slint。
///
/// 开关显示的是**落库真值**（`pref_scrape_enabled`）：调试通道的覆盖开关只影响
/// 实际生效值，不冒充用户偏好（打开时页面上会有一行只读说明）。
///
/// **不写 `settings-key-text`**：输入框里的明文只由用户输入与「保存后清空」改动，
/// 重贴视图不能拿视图模型里的字段覆盖它（视图模型里根本没有明文）。
pub fn apply(ui: &AppWindow, view: &SettingsView) {
    ui.set_settings_scrape_enabled(view.pref_scrape_enabled);
    ui.set_settings_override(view.override_enabled);
    ui.set_settings_error(view.error.clone().unwrap_or_default().into());
    ui.set_settings_tmdb_key_set(view.tmdb_key_set);
    // 内置 key（发布包）：key 区整块**不实例化**（输入框 / 保存 / 删除 / 错误区），
    // 只剩状态行。槽位在 `SettingsView` 里按同一个判据算。
    ui.set_settings_builtin_key(!view.tmdb_key_source.has_key_area());
    ui.set_settings_key_status(view.key_status.clone().into());
    ui.set_settings_key_error(view.key_error.clone().unwrap_or_default().into());
    ui.set_settings_tmdb_notice(view.tmdb_notice.clone().into());
    // 崩溃日志导出结果：成功显示路径（本机文件，用户自己决定是否附出去），失败只显示原因。
    let (status, error) = match &view.crash_export {
        Some(Ok(path)) => (path.clone(), String::new()),
        Some(Err(reason)) => (String::new(), reason.clone()),
        None => (String::new(), String::new()),
    };
    ui.set_settings_crash_status(status.into());
    ui.set_settings_crash_error(error.into());
    ui.set_settings_credits(convert::model(
        view.credits.iter().map(convert::credit_line_data).collect(),
    ));
}
