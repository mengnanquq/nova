// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 连接状态与降级文案。
//!
//! 桌面端把离线 / 过期状态渲染成顶部**横幅**（`BannerData`）：一句话说明 + 下一步该做的
//! 动作；文案只说应用内按钮真正会做的事（不去终端敲命令），因为横幅动作打开的就是
//! 应用内的添加服务器对话框。不再占用首页 hero 位，hero 恢复显示真实内容或空态。
//!
//! `STATUS_ITEM_ID` 仍保留给历史缓存数据（旧版本可能已把状态卡写进 hero 位的引用路径），
//! 界面回调遇到它直接忽略，不会进入详情页或播放页。

use nova_ui::{BannerData, BannerLevel};

/// 状态卡使用的伪条目 id。
pub const STATUS_ITEM_ID: &str = "nova-status";

/// 刷新失败的类别：决定横幅上还有没有能做的事。
///
/// 只有消息文本区分不出“重试还有没有意义”：证书校验失败换多少次重试都是同一张
/// 证书（见 `ProviderError::Tls`），所以单独记一类，横幅不给「重试」按钮，改说该
/// 做什么。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshFailure {
    /// 网络 / 服务端 / 响应问题：过一会儿点「重试」有意义。
    Retryable,
    /// TLS 证书校验失败：重试无用，只能信任这张证书或换一个受信任的地址。
    Tls,
}

/// 用户点了横幅上的「重试」、这次刷新还在跑时显示的横幅。
///
/// 没有动作按钮：这次刷新的结论（成功 → 横幅消失，失败 → 回到失败文案 +「重试」）
/// 由 `UiMessage::RefreshFinished` 决定，中途再点一次没有意义。
pub fn refreshing_banner() -> BannerData {
    BannerData::new(
        "正在重新连接…（刷新进行中：成功即收起横幅，失败会回到「重试」）",
        BannerLevel::Warning,
    )
}

/// 当前连接状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// 已连接并且令牌可用。
    Connected {
        /// 服务器显示名。
        server: String,
        /// 服务器地址。
        base_url: String,
    },
    /// 本机还没有保存任何服务器。
    NoServer,
    /// 令牌不在凭证存储里（密钥环不可用、被清掉，或换了机器）。
    MissingToken {
        /// 服务器地址。
        url: String,
        /// 凭证后端的说明（密钥环退化等）。
        note: Option<String>,
    },
    /// 令牌已过期，需要重新登录。
    Expired {
        /// 服务器地址。
        url: String,
    },
    /// 已连接但本次刷新失败（网络、服务端错误、响应不合规……）。
    RefreshFailed {
        /// 失败原因（已脱敏）。
        message: String,
        /// 失败类别：证书问题没有「重试」按钮。
        kind: RefreshFailure,
    },
}

impl Status {
    /// 是否可以发请求。
    ///
    /// **只有 [`Connected`](Self::Connected) 算在线**。刷新失败（[`RefreshFailed`]
    /// (Self::RefreshFailed)）按离线处理：它意味着上一次联网就失败了，继续发
    /// 搜索 / 详情 / 图片请求只会得到一批注定失败的结果（搜索失败页还会覆盖
    /// 本地命中）。回到在线靠用户点横幅上的「重试」（`refresh_forced`）或下次启动。
    pub fn is_connected(&self) -> bool {
        matches!(self, Self::Connected { .. })
    }

    /// 结论式标题。
    pub fn headline(&self) -> String {
        match self {
            Self::Connected { server, .. } => format!("已连接 {server}"),
            Self::NoServer => "未连接服务器".to_owned(),
            Self::MissingToken { .. } => "未登录".to_owned(),
            Self::Expired { .. } => "登录已过期".to_owned(),
            Self::RefreshFailed { .. } => "无法刷新服务器数据".to_owned(),
        }
    }

    /// 下一步提示。
    pub fn hint(&self) -> String {
        match self {
            Self::Connected { base_url, .. } => base_url.clone(),
            Self::NoServer => {
                "在应用内连接服务器（Ctrl+N，或首页「连接服务器」）；本地缓存仍可浏览".to_owned()
            }
            Self::MissingToken { url, note } => {
                let base = format!("访问令牌不在凭证存储里：用「重新登录」输入密码（{url}）");
                match note {
                    Some(note) => format!("{base}；{note}"),
                    None => format!("{base}；本地缓存仍可浏览"),
                }
            }
            Self::Expired { url } => {
                // 按钮「重新登录」实际打开的是应用内的添加服务器对话框（已预填地址与用户名），
                // 所以文案说按钮会做的事，不让用户去终端敲命令。
                format!("用「重新登录」输入密码（{url}）；本地缓存仍可浏览")
            }
            // 两种失败的可行动作相反：证书问题重试无用，要说清楚该去信任证书；
            // 其余（网络 / 服务端）点「重试」就行。
            Self::RefreshFailed {
                message,
                kind: RefreshFailure::Tls,
            } => format!(
                "{message}；在系统里信任这台服务器的证书，或用「换地址」连接一台受信任的服务器；本地缓存仍可浏览"
            ),
            Self::RefreshFailed { message, .. } => {
                format!("{message}；本地缓存仍可浏览")
            }
        }
    }

    /// 顶部横幅；已连接时返回 `None`（不显示）。
    ///
    /// 令牌问题（过期 / 缺失）是 warning，动作是重新登录；
    /// 没配服务器是 info；刷新失败是 warning，动作是重试。证书失败（
    /// [`RefreshFailure::Tls`]）重试无用，按钮换成「换地址」——同样打开应用内的
    /// 添加服务器对话框（`ui.rs` 的 `on_banner_action`）。
    ///
    /// 文案一律**以状态本身开头**：不叠 [`headline`](Self::headline) 那层标题，
    /// 也不带「本地缓存仍可浏览」这类补充说明——横幅只有一行，重复的标题与旁枝
    /// 会把“该做什么”挤出 800 宽的窗口（几何断言见
    /// `tests/banner_copy_fit.rs`）。完整提示（含凭证后端的说明）仍在
    /// [`hint`](Self::hint) 里，调试通道与设置页 / 添加服务器对话框照常显示。
    pub fn banner_data(&self) -> Option<BannerData> {
        match self {
            Self::Connected { .. } => None,
            // 没配服务器：没有动作按钮，文案直接说共存的两条入口。
            Self::NoServer => Some(BannerData::new(
                "还没有连接服务器；用 Ctrl+N 或首页「连接服务器」",
                BannerLevel::Info,
            )),
            // 令牌问题：原因（令牌没了 / 过期）在前，按钮会做的事在后。按钮
            // 「重新登录」打开的是应用内的添加服务器对话框（已预填地址与用户名），
            // 所以文案说按钮会做的事，不让用户去终端敲命令。
            Self::MissingToken { url, .. } => Some(
                BannerData::new(
                    format!("访问令牌不在凭证存储里；用「重新登录」输入密码（{url}）"),
                    BannerLevel::Warning,
                )
                .with_action("重新登录"),
            ),
            Self::Expired { url } => Some(
                BannerData::new(
                    format!("登录已过期；用「重新登录」输入密码（{url}）"),
                    BannerLevel::Warning,
                )
                .with_action("重新登录"),
            ),
            // 证书失败不给「重试」（点了只会得到同一张证书的同一个错误），改给
            // 「换地址」：换一台受信任的服务器是这个状态唯一能做的事。
            //
            // 文案不叠 [`headline`](Self::headline)：失败原因本身已是一整句（
            // 「TLS 证书校验失败：证书不受信任 / 与服务器地址不匹配 / 已过期」），
            // 再套一层「无法刷新服务器数据」既重复又把“该怎么做”挤出横幅。
            // 完整提示（含“本地缓存仍可浏览”）仍在 [`hint`](Self::hint) 里。
            Self::RefreshFailed {
                message,
                kind: RefreshFailure::Tls,
            } => Some(
                BannerData::new(
                    format!("{message}；在系统中信任该证书，或用「换地址」"),
                    BannerLevel::Warning,
                )
                .with_action("换地址"),
            ),
            Self::RefreshFailed { message, .. } => Some(
                BannerData::new(format!("{message}；本地缓存仍可浏览"), BannerLevel::Warning)
                    .with_action("重试"),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_states_are_explicit_and_actionable() {
        let no_server = Status::NoServer;
        assert_eq!(no_server.headline(), "未连接服务器");
        assert!(no_server.hint().contains("Ctrl+N"));
        assert!(!no_server.is_connected());

        let expired = Status::Expired {
            url: "http://127.0.0.1:8096".to_owned(),
        };
        assert_eq!(expired.headline(), "登录已过期");
        assert!(expired.hint().contains("重新登录"));

        let missing = Status::MissingToken {
            url: "http://host:8096".to_owned(),
            note: Some("密钥环不可用".to_owned()),
        };
        assert_eq!(missing.headline(), "未登录");
        assert!(missing.hint().contains("密钥环不可用"));
    }

    /// 横幅文案不得让桌面用户去终端敲命令：带动作按钮的两个状态，按钮打开的是
    /// 应用内的添加服务器对话框（`ui.rs` 的 `on_banner_action`），文案必须与之对应。
    #[test]
    fn banner_copy_never_sends_the_user_to_the_terminal() {
        for status in [
            Status::NoServer,
            Status::MissingToken {
                url: "http://host:8096".to_owned(),
                note: None,
            },
            Status::Expired {
                url: "http://host:8096".to_owned(),
            },
            Status::RefreshFailed {
                message: "网络不可达".to_owned(),
                kind: RefreshFailure::Retryable,
            },
            Status::RefreshFailed {
                message: "TLS 证书校验失败：证书不受信任".to_owned(),
                kind: RefreshFailure::Tls,
            },
        ] {
            let text = status.banner_data().expect("离线应有横幅").text;
            assert!(
                !text.contains("nova login") && !text.contains("终端"),
                "横幅不应把用户推回终端：{text}"
            );
        }
        // 按钮确实存在时，文案里必须有同名按钮的名字（点它就能做）。
        for status in [
            Status::Expired {
                url: "http://host:8096".to_owned(),
            },
            Status::MissingToken {
                url: "http://host:8096".to_owned(),
                note: None,
            },
        ] {
            let banner = status.banner_data().expect("应有横幅");
            let action = banner.action_label.expect("过期 / 缺令牌应有动作按钮");
            assert!(
                banner.text.contains(&action),
                "文案应指向「{action}」按钮：{}",
                banner.text
            );
        }
    }

    #[test]
    fn connected_status_has_no_banner() {
        let status = Status::Connected {
            server: "家里".to_owned(),
            base_url: "http://host:8096".to_owned(),
        };
        assert!(status.is_connected());
        assert!(status.banner_data().is_none());
        assert!(status.headline().contains("家里"));
    }

    #[test]
    fn offline_states_have_banners_with_levels_and_actions() {
        let no_server = Status::NoServer.banner_data().expect("离线应有横幅");
        assert_eq!(no_server.level, BannerLevel::Info);
        assert_eq!(no_server.action_label, None);
        assert!(no_server.text.contains("Ctrl+N"));

        let expired = Status::Expired {
            url: "http://127.0.0.1:8096".to_owned(),
        }
        .banner_data()
        .expect("过期应有横幅");
        assert_eq!(expired.level, BannerLevel::Warning);
        assert_eq!(expired.action_label.as_deref(), Some("重新登录"));

        let failed = Status::RefreshFailed {
            message: "网络不可达".to_owned(),
            kind: RefreshFailure::Retryable,
        }
        .banner_data()
        .expect("刷新失败应有横幅");
        assert_eq!(failed.level, BannerLevel::Warning);
        assert_eq!(failed.action_label.as_deref(), Some("重试"));
    }

    /// 证书失败与其它刷新失败的可行动作相反：横幅不给「重试」（重试只会得到同一张
    /// 证书），文案要说“信任证书 / 换地址”，按钮是「换地址」。修复前两者都是同一个
    /// `RefreshFailed`，横幅上一定有「重试」，点下去必然再错一次。
    #[test]
    fn a_tls_failure_offers_no_retry_but_says_what_to_do() {
        let tls = Status::RefreshFailed {
            message: "TLS 证书校验失败：证书不受信任（自签名或证书链不完整）".to_owned(),
            kind: RefreshFailure::Tls,
        };
        let banner = tls.banner_data().expect("失败时应有横幅");
        assert_eq!(
            banner.action_label.as_deref(),
            Some("换地址"),
            "证书问题重试无用：按钮要换成「换地址」"
        );
        assert!(
            banner.text.contains("换地址"),
            "文案要指向那个按钮：{}",
            banner.text
        );
        assert!(
            banner.text.contains("证书") && banner.text.contains("信任"),
            "横幅要告诉用户去信任证书 / 换地址：{}",
            banner.text
        );
        // 其它失败仍然可以重试。
        let network = Status::RefreshFailed {
            message: "网络错误：连接超时".to_owned(),
            kind: RefreshFailure::Retryable,
        };
        assert_eq!(
            network
                .banner_data()
                .expect("失败时应有横幅")
                .action_label
                .as_deref(),
            Some("重试")
        );
    }

    /// 证书失败的横幅**以原因为开头**：不叠「无法刷新服务器数据：」——原因本身
    /// 已是完整一句（不受信任 / 不匹配 / 已过期），重复的标题会把“该怎么做”挤出
    /// 960 宽的横幅（几何断言在 `tests/banner_copy_fit.rs`）。
    #[test]
    fn a_tls_banner_leads_with_the_certificate_reason() {
        for reason in [
            "证书不受信任（自签名或证书链不完整）",
            "证书与服务器地址不匹配",
            "证书已过期",
        ] {
            let status = Status::RefreshFailed {
                message: format!("TLS 证书校验失败：{reason}"),
                kind: RefreshFailure::Tls,
            };
            let banner = status.banner_data().expect("证书失败应有横幅");
            assert!(
                banner.text.starts_with("TLS 证书校验失败："),
                "证书失败的原因要在最前面：{}",
                banner.text
            );
            assert!(
                banner.text.contains(reason),
                "要保留具体原因（不受信任 / 不匹配 / 过期）：{}",
                banner.text
            );
            assert!(
                banner
                    .text
                    .ends_with("；在系统中信任该证书，或用「换地址」"),
                "要做的事在句子末尾且完整：{}",
                banner.text
            );
            assert!(
                !banner.text.contains("无法刷新服务器数据"),
                "不再叠重复的标题：{}",
                banner.text
            );
            // 完整提示（含“本地缓存仍可浏览”）仍由 `hint()` 给调试通道。
            assert!(status.hint().contains("本地缓存仍可浏览"));
        }
    }

    /// 「重试」进行中的横幅：没有动作按钮（避免重复点击）。
    #[test]
    fn the_refreshing_banner_has_no_action_button() {
        let banner = refreshing_banner();
        assert_eq!(banner.level, BannerLevel::Warning);
        assert!(banner.text.contains("正在重新连接"), "{}", banner.text);
        assert_eq!(banner.action_label, None, "刷新在飞时不能再点一次重试");
    }

    /// 刷新失败视为离线：搜索 / 详情 / 图片不去发注定失败的请求（见 `is_connected`
    /// 的文档）。回到在线只能靠「重试」或下次启动。
    #[test]
    fn refresh_failure_counts_as_offline() {
        assert!(
            !Status::RefreshFailed {
                message: "网络错误".to_owned(),
                kind: RefreshFailure::Retryable,
            }
            .is_connected()
        );
        assert!(
            Status::Connected {
                server: "家里".to_owned(),
                base_url: "http://host:8096".to_owned(),
            }
            .is_connected()
        );
    }
}
