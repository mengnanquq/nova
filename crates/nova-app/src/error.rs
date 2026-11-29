// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 应用级错误。
//!
//! 错误信息里不出现访问令牌，也不出现带查询串的完整地址（provider / images 的错误
//! 类型已经在构造时做过脱敏）。

/// `nova-desktop` 的错误。
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AppError {
    /// 命令行参数不合法。
    #[error("用法错误：{0}")]
    Usage(String),

    /// 运行环境不满足要求（状态目录无法确定、显式指定的服务器不存在等）。
    #[error("配置错误：{0}")]
    Config(String),

    /// 本地 SQLite 故障。
    #[error("本地数据库错误：{0}")]
    Storage(#[from] nova_storage::StorageError),

    /// 图片缓存故障。
    #[error("图片缓存错误：{0}")]
    Image(#[from] nova_images::ImageError),

    /// provider 构造失败。
    #[error("服务端错误：{0}")]
    Provider(#[from] nova_provider::ProviderError),

    /// Slint 平台错误（窗口创建、事件循环、自截）。
    ///
    /// 只支持 Wayland 会话（见 README「已知限制」与打包脚本）：其它会话下这里会失败，
    /// 提示里因此只提 Wayland（字符串里不出现别的会话类型，免得把人引到
    /// 不受支持的路径上）。
    #[error("界面错误：{0}")]
    Platform(#[from] slint::PlatformError),

    /// 标准 IO。
    #[error("IO 错误：{0}")]
    Io(#[from] std::io::Error),

    /// 无法创建 tokio runtime。
    #[error("无法创建 tokio runtime：{0}")]
    Runtime(#[source] std::io::Error),

    /// 播放失败（退出码 3，与其它错误的 1 区分）。
    #[error("播放失败：{0}")]
    Playback(String),
}

impl AppError {
    /// 是否是参数用法错误（`main` 据此在错误前打印 USAGE）。
    pub fn is_usage(&self) -> bool {
        matches!(self, Self::Usage(_))
    }

    /// 进程退出码：播放验证失败是 3（与普通错误的 1 区分）。
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Playback(_) => 3,
            _ => 1,
        }
    }

    /// 下一步该做什么；`None` 表示错误信息本身已经够用。
    pub fn hint(&self) -> Option<&'static str> {
        match self {
            Self::Usage(_) => Some("运行 `nova-desktop --help` 查看用法"),
            Self::Config(_) | Self::Runtime(_) | Self::Io(_) => None,
            Self::Storage(_) => Some("本地缓存可删除后重建（服务端是唯一事实来源）"),
            Self::Image(_) => Some("图片缓存损坏时可删掉数据目录下的 images/"),
            Self::Provider(_) => Some("检查服务器是否在运行；未登录时用应用内的「重新登录」"),
            Self::Platform(_) => Some("确认在 Wayland 会话下运行，并检查 GPU 驱动"),
            Self::Playback(_) => Some("重跑一次看是偶发（网络/首帧慢）还是稳定失败"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::AppError;

    /// 提示只提 Wayland：README 与打包脚本都写明只支持 Wayland 会话，
    /// 提示里再让用户去查 X11 等于把人引到不受支持的路上。
    #[test]
    fn platform_hint_only_mentions_wayland() {
        let error = AppError::Platform(slint::PlatformError::Other("没有显示会话".to_owned()));
        let hint = error.hint().expect("平台错误要有下一步提示");
        assert!(hint.contains("Wayland"), "提示里要写明 Wayland：{hint}");
        assert!(!hint.contains("X11"), "提示不该再提不支持的方式：{hint}");
    }
}
