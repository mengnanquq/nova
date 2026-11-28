// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 图片契约：界面只声明需要哪些图，由上层把 `slint::Image` 推进来。

/// 图片种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageKind {
    /// 竖版海报（2:3）。
    Poster,
    /// 横版背景图。
    Backdrop,
    /// 透明标题 logo。
    Logo,
    /// 横版剧照缩略图（16:9）。选集面板里每一集的那张小图。
    ///
    /// 图源是该条目自己的 Primary（剧集 / 集的 Primary 本身就是 16:9 剧照），
    /// 只是按更小的宽度请求，所以它和 [`ImageKind::Poster`] 是两张分开缓存的图。
    Thumb,
}

/// 图片键：条目 id + 图片种类。
///
/// 上层缓存时还应带上服务端的版本 tag（`ImageSet::poster_tag`），
/// 这里只负责让界面表达“我要哪张图”。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ImageKey {
    /// 条目标识。
    pub item_id: String,
    /// 图片种类。
    pub kind: ImageKind,
}

impl ImageKey {
    /// 构造图片键。
    pub fn new(item_id: impl Into<String>, kind: ImageKind) -> Self {
        Self {
            item_id: item_id.into(),
            kind,
        }
    }

    /// 海报键。
    pub fn poster(item_id: impl Into<String>) -> Self {
        Self::new(item_id, ImageKind::Poster)
    }

    /// 背景图键。
    pub fn backdrop(item_id: impl Into<String>) -> Self {
        Self::new(item_id, ImageKind::Backdrop)
    }

    /// 集缩略图键（16:9 剧照，选集面板用）。
    pub fn thumb(item_id: impl Into<String>) -> Self {
        Self::new(item_id, ImageKind::Thumb)
    }
}
