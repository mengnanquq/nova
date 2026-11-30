// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 横幅文案在窄窗口下必须**整句画得下**（不被 `elide` 截成省略号）。
//!
//! 修复前：证书失败的横幅是「无法刷新服务器数据：TLS 证书校验失败：证书不受信任
//! （自签名或证书链不完整）；在系统里信任这台服务器的证书，或用「换地址」连接一台
//! 受信任的服务器；本地缓存仍可浏览」——960 宽下后半句（该怎么做）整段被省略号
//! 吃掉，正好是用户唯一需要读的那一段。
//!
//! 判据用几何探针而不是截图：`Banner.probe-text-width` 是文案实际分到的宽度，
//! `probe-text-preferred-width` 是整句不换行所需的宽度，后者 > 前者就是被截断了。

use nova_app::status::{RefreshFailure, Status};
use nova_ui::{App, AppWindow, BannerData};
use slint::ComponentHandle;

fn init_backend() {
    let backend = i_slint_backend_testing::TestingBackend::new(
        i_slint_backend_testing::TestingBackendOptions {
            mock_time: true,
            threading: false,
            renderer_name: Some("software".into()),
        },
    );
    let _ = slint::platform::set_platform(Box::new(backend));
}

/// 真的证书失败状态（文案与按钮都来自 `Status::banner_data()`，不是手写字符串）。
fn tls_banner() -> BannerData {
    Status::RefreshFailed {
        message: nova_provider::ProviderError::Tls("证书不受信任（自签名或证书链不完整）")
            .to_string(),
        kind: RefreshFailure::Tls,
    }
    .banner_data()
    .expect("证书失败应有横幅")
}

/// 各条会出现在横幅上的失败文案（含最长的证书失败）。
fn banners() -> Vec<(&'static str, BannerData)> {
    let tls_mismatch = Status::RefreshFailed {
        message: nova_provider::ProviderError::Tls("证书与服务器地址不匹配").to_string(),
        kind: RefreshFailure::Tls,
    }
    .banner_data()
    .expect("证书失败应有横幅");
    let tls_expired = Status::RefreshFailed {
        message: nova_provider::ProviderError::Tls("证书已过期").to_string(),
        kind: RefreshFailure::Tls,
    }
    .banner_data()
    .expect("证书失败应有横幅");
    let network = Status::RefreshFailed {
        message: "网络错误：连接超时".to_string(),
        kind: RefreshFailure::Retryable,
    }
    .banner_data()
    .expect("刷新失败应有横幅");
    vec![
        ("证书不受信任", tls_banner()),
        ("证书不匹配", tls_mismatch),
        ("证书过期", tls_expired),
        ("网络失败", network),
    ]
}

fn measure(text: &str, action: &str, width: f32) -> (f32, f32) {
    let app = App::new_with(AppWindow::new().expect("创建窗口"));
    app.ui()
        .window()
        .set_size(slint::LogicalSize::new(width, 600.0));
    app.ui().set_window_w(width);
    app.ui().set_window_h(600.0);
    app.set_banner(Some(
        BannerData::new(text, nova_ui::BannerLevel::Warning).with_action(action),
    ));
    app.ui().show().expect("显示窗口");
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(600));
    (
        app.ui().get_banner_probe_text_width(),
        app.ui().get_banner_probe_text_preferred_width(),
    )
}

/// 960（任务里的目标宽度）与 800（最小可用宽度）下，每条横幅文案都要整句画得下。
///
/// 覆盖**证书失败**（三种原因）与同一分支的其它刷新失败（`RefreshFailed` 的两条
/// 文案都走 `{标题}：{提示}`）。其余状态（未登录 / 缺令牌）的文案仍是旧的
/// “标题：提示；本地缓存仍可浏览”，800 宽下放不下（704px 文案 / 652px 可用），
/// 不在本次修复范围内，见分支报告。
#[test]
fn certificate_banner_copy_fits_at_960() {
    init_backend();
    for (name, banner) in banners() {
        let action = banner.action_label.clone().unwrap_or_default();
        for width in [800.0_f32, 960.0] {
            let (fits, needed) = measure(&banner.text, &action, width);
            assert!(
                needed <= fits + 0.5,
                "{name} 的文案在 {width} 宽下被截断：需要 {needed}px，只有 {fits}px\n{}",
                banner.text
            );
        }
    }
}
