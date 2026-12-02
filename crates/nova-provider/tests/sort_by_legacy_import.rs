// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 旧调用方只写 `use nova_provider::SortBy;` 就能调固有方法 `as_api()`。
//!
//! 这个文件的 import 是故意"最小"的：除 `SortBy` 外不引入任何 trait / 扩展。
//! `SortBy` 上移到 `nova-core` 时如果把 `as_api()` 改成 trait 方法，这里会编译失败
//! （方法不存在），也就把这层源码兼容钉住了。

use nova_provider::SortBy;

#[test]
fn as_api_is_usable_with_only_the_old_path_imported() {
    assert_eq!(SortBy::SortName.as_api(), "SortName");
    assert_eq!(SortBy::DateCreated.as_api(), "DateCreated");
    assert_eq!(SortBy::DatePlayed.as_api(), "DatePlayed");
    assert_eq!(SortBy::PremiereDate.as_api(), "PremiereDate");
    assert_eq!(SortBy::CommunityRating.as_api(), "CommunityRating");
    assert_eq!(SortBy::Random.as_api(), "Random");

    // 旧代码也常用"先绑定再调"的写法。
    let sort = SortBy::DatePlayed;
    assert_eq!(sort.as_api(), "DatePlayed");
}
