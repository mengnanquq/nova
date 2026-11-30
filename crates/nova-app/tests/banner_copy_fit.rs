// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 横幅文案在窄窗口下必须**整句画得下**（不被 `elide` 截成省略号）。
//!
//! 修复前：证书失败的横幅是「无法刷新服务器数据：TLS 证书校验失败：证书不受信任
//! （自签名或证书链不完整）；在系统里信任这台服务器的证书，或用「换地址」连接一台
//! 受信任的服务器；本地缓存仍可浏览」——960 宽下后半句（该怎么做）整段被省略号
//! 吃掉，正好是用户唯一需要读的那一段。后来「未登录 / 登录已过期」仍是
//! 「标题：提示；本地缓存仍可浏览」的形状：800 宽下文案要 704px，可用只有 652px。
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

/// 真实服务器地址（默认端口的本地库，以及带路径 / 子域名的较长地址）。
const LOCAL_URL: &str = "http://127.0.0.1:8096";
const LONG_URL: &str = "https://link00.okemby.org:8443/emby";

fn banner_of(status: Status) -> BannerData {
    status.banner_data().expect("离线状态应有横幅")
}

/// 各条会出现在横幅上的文案：**每个会出横幅的状态**都进来（不只证书失败）。
fn banners() -> Vec<(&'static str, BannerData)> {
    let tls = |reason: &'static str| {
        banner_of(Status::RefreshFailed {
            message: nova_provider::ProviderError::Tls(reason).to_string(),
            kind: RefreshFailure::Tls,
        })
    };
    vec![
        ("没有服务器", banner_of(Status::NoServer)),
        (
            "缺令牌（短地址）",
            banner_of(Status::MissingToken {
                url: LOCAL_URL.to_owned(),
                note: None,
            }),
        ),
        (
            "缺令牌（长地址 + 凭证说明）",
            banner_of(Status::MissingToken {
                url: LONG_URL.to_owned(),
                note: Some(
                    "系统密钥环不可用（没有 Secret Service / Keychain，或未解锁）→ \
                     已退化为进程内存储：令牌只在本次运行内有效，重启后需要重新填写\
                     （Ctrl+N，或首页「连接服务器」）"
                        .to_owned(),
                ),
            }),
        ),
        (
            "登录过期（短地址）",
            banner_of(Status::Expired {
                url: LOCAL_URL.to_owned(),
            }),
        ),
        (
            "登录过期（长地址）",
            banner_of(Status::Expired {
                url: LONG_URL.to_owned(),
            }),
        ),
        ("证书不受信任", tls("证书不受信任（自签名或证书链不完整）")),
        ("证书不匹配", tls("证书与服务器地址不匹配")),
        ("证书过期", tls("证书已过期")),
        (
            "网络失败",
            banner_of(Status::RefreshFailed {
                message: "网络错误：连接超时".to_owned(),
                kind: RefreshFailure::Retryable,
            }),
        ),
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
/// 覆盖所有会出横幅的状态：`NoServer`（没有动作按钮）、`MissingToken` /
/// `Expired`（「重新登录」）、`RefreshFailed` 的两类（`Retryable` 的「重试」与
/// `Tls` 的「换地址」，三种证书原因各一条）。
#[test]
fn every_banner_copy_fits_at_800_and_960() {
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
