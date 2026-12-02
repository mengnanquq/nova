// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 浏览列表的共享领域类型：排序字段、一页结果、媒体库。
//!
//! 这三个类型描述"向服务端要什么、回来的是什么形状"，原先定义在 `nova-provider`。
//! 多服务器聚合与界面层的视图模型都要用到它们，所以上移到这里做**单一定义**；
//! `nova-provider` 在原路径 re-export（`nova_provider::Library` 等仍可用）。
//!
//! 这里只放纯数据与不依赖 I/O 的判定，也不依赖 provider / 数据库。
//! [`SortBy::as_api`] 是例外：那组字符串是**历史 wire 协议**（Emby/Jellyfin 的
//! `SortBy` 查询参数），从 provider 搬来时原样保留固有方法，任何只 `use nova_provider::SortBy;`
//! 的旧调用方都能继续写 `SortBy::Random.as_api()`。core 不解析接口，只持有这几个常量。

use crate::{ItemId, MediaKind};

/// 条目列表的排序字段。
///
/// 只列出浏览界面真正会用到的几种；服务端支持更多，但它们属于"由界面决定"的细节，
/// 需要时再往这里加，而不是先把整个 API 抄一遍。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SortBy {
    /// 按排序标题（`SortName`）。
    SortName,
    /// 按入库时间。
    DateCreated,
    /// 按最近播放时间。
    DatePlayed,
    /// 按首播日期。
    PremiereDate,
    /// 按评分。
    CommunityRating,
    /// 随机（"随便看看"）。
    Random,
}

impl SortBy {
    /// 服务端查询参数 `SortBy` 的取值。
    ///
    /// 这是从 `nova-provider` 搬来的**历史 wire 协议**：字符串不能改，否则服务端排序
    /// 行为会变（见 `docs/architecture.md`「统一模型在 core」）。方法留在 core 是为了让
    /// 旧的 `use nova_provider::SortBy;` + `.as_api()` 调用点不改一行代码；固有方法无法
    /// 在别的 crate 里实现，用 trait 反而要求调用方多 import 一次，不算兼容。
    pub fn as_api(self) -> &'static str {
        match self {
            Self::SortName => "SortName",
            Self::DateCreated => "DateCreated",
            Self::DatePlayed => "DatePlayed",
            Self::PremiereDate => "PremiereDate",
            Self::CommunityRating => "CommunityRating",
            Self::Random => "Random",
        }
    }
}

/// 一页结果。
///
/// `total` 是服务端报告的**过滤后总数**（`TotalRecordCount`），用于滚动条与"共 N 条"，
/// 不等于 `items.len()`。服务端没给总数时退化为本页条数。
#[derive(Clone, Debug, PartialEq)]
pub struct Page<T> {
    /// 本页条目。
    pub items: Vec<T>,
    /// 服务端报告的条目总数。
    pub total: u32,
    /// 本页起始偏移（回显请求里的 `start`，未指定则为 0）。
    pub start: u32,
    /// 本页最多条数（回显请求里的 `limit`，未指定则为 0，表示"服务端决定"）。
    pub limit: u32,
}

impl<T> Page<T> {
    /// 是否还有下一页。
    pub fn has_more(&self) -> bool {
        self.start
            .saturating_add(u32::try_from(self.items.len()).unwrap_or(u32::MAX))
            < self.total
    }
}

/// 媒体库（服务端上的一个顶层视图）。
///
/// 目前只暴露电影库与剧集库：`nova_core::MediaKind` 还没有音乐 / 照片类型，
/// 把它们硬塞进 `Movie` 会让界面显示错误的图标与详情页。
///
/// 落库时不要直接存这个结构体：`nova-storage` 有自己的持久化投影
/// `StoredLibrary`（只含 `libraries` 表的列），两者由 `nova-app` 显式转换。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Library {
    /// 库标识（服务端作用域）。
    pub id: ItemId,
    /// 显示名。
    pub name: String,
    /// 库里装的是什么：电影库为 [`MediaKind::Movie`]，剧集库为 [`MediaKind::Series`]。
    pub kind: MediaKind,
    /// 服务端原始 `CollectionType`（`movies` / `tvshows` / `music` …）。
    ///
    /// `kind` 是归一化后的结果，信息有损（音乐库、照片库都拿不到 `kind`）；
    /// 界面做筛选、拼子库查询时需要原值。
    pub collection_type: Option<String>,
    /// 条目数量；服务端在列表接口上通常不提供，此时为 `None`。
    pub item_count: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_has_more_accounts_for_offset_and_total() {
        let page = Page {
            items: vec![1, 2, 3],
            total: 10,
            start: 0,
            limit: 3,
        };
        assert!(page.has_more());

        let last = Page {
            items: vec![9, 10],
            total: 10,
            start: 8,
            limit: 3,
        };
        assert!(!last.has_more());

        // 服务端把 total 报成 0 时不要谎称还有下一页。
        let unknown = Page {
            items: vec![1],
            total: 0,
            start: 0,
            limit: 0,
        };
        assert!(!unknown.has_more());
    }

    #[test]
    fn page_echoes_request_start_and_limit() {
        let page = Page {
            items: Vec::<u8>::new(),
            total: 0,
            start: 40,
            limit: 20,
        };
        assert_eq!(page.start, 40);
        assert_eq!(page.limit, 20);
        assert!(!page.has_more());
    }

    #[test]
    fn sort_api_values_are_the_historical_wire_protocol() {
        // 这些字面值就是服务端查询参数 `SortBy` 的取值，一个都不能改。
        assert_eq!(SortBy::SortName.as_api(), "SortName");
        assert_eq!(SortBy::DateCreated.as_api(), "DateCreated");
        assert_eq!(SortBy::DatePlayed.as_api(), "DatePlayed");
        assert_eq!(SortBy::PremiereDate.as_api(), "PremiereDate");
        assert_eq!(SortBy::CommunityRating.as_api(), "CommunityRating");
        assert_eq!(SortBy::Random.as_api(), "Random");
    }

    #[test]
    fn sort_by_is_copy_hashable_and_value_comparable() {
        let sort = SortBy::DatePlayed;
        let copied = sort;
        assert_eq!(sort, copied);

        let mut set = std::collections::HashSet::new();
        set.insert(SortBy::Random);
        assert!(set.contains(&SortBy::Random));
        assert!(!set.contains(&SortBy::SortName));
    }

    #[test]
    fn library_keeps_collection_type_next_to_normalized_kind() {
        let library = Library {
            id: ItemId::new("lib-music"),
            name: "音乐".to_owned(),
            kind: MediaKind::Movie,
            collection_type: Some("music".to_owned()),
            item_count: None,
        };
        // `kind` 有损（音乐库只能落到 `Movie`），原始 `collection_type` 必须保留。
        assert_eq!(library.kind, MediaKind::Movie);
        assert_eq!(library.collection_type.as_deref(), Some("music"));
        assert_eq!(library.item_count, None);
    }
}
