// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 共享领域类型（`Library` / `Page<T>` / `SortBy`）的唯一归属：`nova-core`。
//!
//! 这三个类型原先定义在 `nova-provider`，多服务器聚合与界面层都要用，现在上移。
//! `nova-provider` 必须保留原来的公共路径（`nova_provider::Library` 等）作为 re-export，
//! 否则调用方全部要改 `use`。这里用「函数签名互换」做编译期同一性断言：
//! 两个路径只要不是同一个类型，下面的函数就编译不过。
//!
//! 同时把空 `kinds`（默认 `IncludeItemTypes`）与分页参数钉在 wiremock 上：
//! 类型搬家不能顺手改掉实际发出的请求。

mod common;

use std::sync::Arc;

use common::{JELLYFIN_TOKEN, USER_ID, json_fixture, mount_login, provider};
use nova_core::MediaKind;
use nova_provider::{Flavor, ItemQuery, MediaProvider, SortBy, SortByApi};
use nova_secrets::{MemoryStore, SecretString};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

// 编译期同一性断言：provider 路径与 core 路径必须是同一个类型。
const _: fn(nova_provider::Library) -> nova_core::Library = |library| library;
const _: fn(nova_core::Library) -> nova_provider::Library = |library| library;
const _: fn(nova_provider::Page<u8>) -> nova_core::Page<u8> = |page| page;
const _: fn(nova_core::Page<u8>) -> nova_provider::Page<u8> = |page| page;
const _: fn(nova_provider::SortBy) -> nova_core::SortBy = |sort| sort;
const _: fn(nova_core::SortBy) -> nova_provider::SortBy = |sort| sort;

#[test]
fn provider_reexports_are_the_core_types() {
    let library = nova_core::Library {
        id: nova_core::ItemId::new("lib-movies"),
        name: "电影".to_owned(),
        kind: MediaKind::Movie,
        collection_type: Some("movies".to_owned()),
        item_count: Some(7),
    };
    // 同一个类型，值可以直接比较（`PartialEq` 不会跨类型实现）。
    assert_eq!(library, library.clone());
    let via_provider: nova_provider::Library = library.clone();
    assert_eq!(via_provider.name, "电影");

    // `Page` 的 `start` / `limit` 回显与 `has_more` 语义不变。
    let page: nova_core::Page<u8> = nova_core::Page {
        items: vec![1, 2, 3],
        total: 10,
        start: 0,
        limit: 3,
    };
    let via_provider: nova_provider::Page<u8> = page.clone();
    assert!(via_provider.has_more());
    assert_eq!(via_provider.start, 0);
    assert_eq!(via_provider.limit, 3);
    assert_eq!(via_provider, page);

    // 排序字段的取值（含 `Hash` / `Copy`）跨路径一致。
    let sort: nova_provider::SortBy = nova_core::SortBy::DatePlayed;
    assert_eq!(sort, SortBy::DatePlayed);
    let mut set = std::collections::HashSet::new();
    set.insert(sort);
    assert!(set.contains(&nova_core::SortBy::DatePlayed));
}

/// 旧调用写法 `SortBy::as_api()` 仍可用（trait `SortByApi` 保留同名方法），
/// 取值与内部 `mapping::sort_to_api` 一致。
#[test]
fn legacy_sort_by_as_api_syntax_still_works() {
    assert_eq!(SortBy::Random.as_api(), "Random");
    assert_eq!(SortBy::DatePlayed.as_api(), "DatePlayed");
    assert_eq!(SortByApi::as_api(&nova_core::SortBy::SortName), "SortName");
}

/// 空 `kinds` + 分页：默认 `IncludeItemTypes` 与 `StartIndex` / `Limit`
/// 必须原样发出，`Page` 的 `start` / `limit` / `total` 回显也不能变。
#[tokio::test]
async fn empty_kinds_and_paged_request_keep_wire_params() {
    let server = MockServer::start().await;
    let store = Arc::new(MemoryStore::new());
    let provider = provider(&server, Flavor::Jellyfin, Arc::clone(&store));
    mount_login(&server, Flavor::Jellyfin).await;
    provider
        .authenticate("tester", &SecretString::new("correct horse"))
        .await
        .expect("登录应当成功");

    // 调用方没指定类型时按"能渲染的类型"过滤（`DEFAULT_BROWSE_KINDS`）。
    // 不带 `IncludeItemTypes` 时服务端会把 `Folder` 之类算进 `Limit` / `TotalRecordCount`。
    Mock::given(method("GET"))
        .and(path(format!("/Users/{USER_ID}/Items")))
        .and(query_param(
            "IncludeItemTypes",
            "Movie,Series,Season,Episode",
        ))
        .and(query_param("StartIndex", "0"))
        .and(query_param("Limit", "5"))
        // `SortBy` 的 wire 值在类型上移后必须保持原样（`mapping::sort_to_api`）。
        .and(query_param("SortBy", "DatePlayed"))
        .and(query_param("SortOrder", "Ascending"))
        .and(query_param("Recursive", "true"))
        .and(common::auth_header("authorization", Some(JELLYFIN_TOKEN)))
        .respond_with(ResponseTemplate::new(200).set_body_json(json_fixture("items_movies")))
        .expect(1)
        .mount(&server)
        .await;

    let page = provider
        .items(ItemQuery::new().with_sort(SortBy::DatePlayed).paged(0, 5))
        .await
        .expect("空 kinds 的查询应当成功");

    assert_eq!(page.total, 4, "TotalRecordCount 映射到 Page::total");
    assert_eq!(page.start, 0, "回显请求里的 StartIndex");
    assert_eq!(page.limit, 5, "回显请求里的 Limit");
    assert_eq!(page.items.len(), 3, "BoxSet 仍应被映射层跳过");
}
