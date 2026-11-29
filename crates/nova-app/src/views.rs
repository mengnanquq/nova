// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! `nova-core` 媒体模型 → `nova-ui` 视图模型。
//!
//! 这里是"装配"的核心，全部是纯函数/同步函数：只读 [`Database`]，不发网络请求。
//! 抽出来的好处是离线启动、`--print-view`、`--snapshot`、窗口模式跑的是同一套
//! 视图构建逻辑，测试可以直接断言卡片数量与顺序。

use nova_core::{ItemId, MediaItem, MediaKind, MediaSource, ServerId, UserPreferences};
use nova_playback::{resume_label, resume_position_for_item};
use nova_storage::Database;
use nova_ui::viewmodel::{detail_meta_line, format_duration, meta_line};
use nova_ui::{
    CardView, DetailView, EpisodeRow, HomeView, LibraryRowView, LibraryTab, LibraryView,
    PlayerShellView, SearchView, SeasonRow, SourceOption,
};

use crate::scrape::{Overlay, ScrapeSettings};
use crate::status::Status;

/// 播放页状态文案（阶段 3 只有外壳）。
pub const PLAYER_STATUS: &str = "播放引擎将在阶段 4 接入";

/// 媒体库页没有服务端库归属时的说明。
const FALLBACK_SORT_LABEL: &str = "本地缓存（服务端列表不含 ParentId）";

/// 默认排序条文案。
pub const DEFAULT_SORT_LABEL: &str = "排序：最近添加";

/// 媒体库排序方式：点「排序」按钮循环切换（顺序就是这个枚举的声明顺序）。
///
/// 排序只作用于**本地缓存**里的 `MediaItem` 列表，不改 provider 的查询参数
/// （那会引入网络依赖，排序按钮在离线时也必须立刻生效）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LibrarySort {
    /// 最近添加：保持数据库顺序（服务端按加入时间倒序返回）。
    #[default]
    RecentlyAdded,
    /// 标题 A→Z。
    TitleAsc,
    /// 标题 Z→A。
    TitleDesc,
    /// 发行年份从新到旧（缺年份的排在最后）。
    YearDesc,
}

impl LibrarySort {
    /// 排序条上显示的文案（`LibraryView::sort_label`）。
    pub const fn label(self) -> &'static str {
        match self {
            Self::RecentlyAdded => DEFAULT_SORT_LABEL,
            Self::TitleAsc => "排序：标题 A→Z",
            Self::TitleDesc => "排序：标题 Z→A",
            Self::YearDesc => "排序：发行年份从新到旧",
        }
    }

    /// 下一次点击的排序方式（`最近添加 → 标题 A→Z → 标题 Z→A → 年份从新到旧 → …`）。
    pub const fn next(self) -> Self {
        match self {
            Self::RecentlyAdded => Self::TitleAsc,
            Self::TitleAsc => Self::TitleDesc,
            Self::TitleDesc => Self::YearDesc,
            Self::YearDesc => Self::RecentlyAdded,
        }
    }

    /// 就地排序；缺少排序键的条目也必须有**稳定**顺序。
    ///
    /// 每种排序的最后一级比较都是条目 id：标题相同、年份缺失（按 0 处理）时
    /// 顺序仍然确定，不会因为 `sort` 的不稳定性导致每次点击结果不同。
    pub fn apply(self, items: &mut [MediaItem]) {
        match self {
            // 查询已经按 `date_created` 倒序取回（`Database::children_recent`），
            // 这里保持原样，不要再按标题洗一遍。
            Self::RecentlyAdded => {}
            Self::TitleAsc => items.sort_by(|left, right| {
                title_key(left)
                    .cmp(&title_key(right))
                    .then_with(|| left.id.as_str().cmp(right.id.as_str()))
            }),
            Self::TitleDesc => items.sort_by(|left, right| {
                title_key(right)
                    .cmp(&title_key(left))
                    .then_with(|| left.id.as_str().cmp(right.id.as_str()))
            }),
            Self::YearDesc => items.sort_by(|left, right| {
                let left_year = left.year.unwrap_or(0);
                let right_year = right.year.unwrap_or(0);
                right_year.cmp(&left_year).then_with(|| {
                    title_key(left)
                        .cmp(&title_key(right))
                        .then_with(|| left.id.as_str().cmp(right.id.as_str()))
                })
            }),
        }
    }
}

/// 一批条目 → 去重后的 id 列表（刮削 overlay 的查询参数）。
pub fn item_ids(items: &[MediaItem]) -> Vec<ItemId> {
    let mut ids: Vec<ItemId> = items.iter().map(|item| item.id.clone()).collect();
    ids.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    ids.dedup();
    ids
}

/// 标题排序键：优先 `sort_title`（服务端给的排序标题），缺失时退回显示标题。
fn title_key(item: &MediaItem) -> String {
    let key = item.sort_key().trim();
    if key.is_empty() {
        item.title.trim().to_lowercase()
    } else {
        key.to_lowercase()
    }
}

/// 用本地缓存构建首页。
///
/// 每个库行最多展示的条目数（Netflix 首页每行约 20 张卡）。
const LIBRARY_ROW_LIMIT: usize = 20;

/// 「最近添加」一次最多取多少条（跨库；够几屏横向滚动）。
///
/// 以前这一行取的是"`parent_id` 为 NULL 的条目"，列表刷新把库归属写进
/// 电影 / 剧集后它就永远是空的了（只有列表里漏掉父项的季 / 集会落进去，
/// 标题还是"第 N 集"）。现在按**类型**挑顶层条目并跨库排序。
const HOME_RECENT_LIMIT: usize = 200;

/// 顺序：
/// 1. “继续观看”来自 [`Database::continue_watching`]（SQL 侧过滤）；
/// 2. “最近添加”来自所有库的电影 / 剧集（按服务端的 `DateCreated` 倒序，见 [`HOME_RECENT_LIMIT`]）；
/// 3. 各媒体库前 [`LIBRARY_ROW_LIMIT`] 条（标题 = 库名；缓存里没有该库的条目时整行略过）；
/// 4. hero 取继续观看第一条，否则最近添加第一条；
/// 5. 离线/过期状态不再占用 hero 位：hero 始终是真实内容，状态由顶部横幅表达
///    （`Status::banner_data`，窗口模式在 `ui.rs` 里接入）。
pub fn home_view(
    db: &Database,
    server_id: &ServerId,
    preferences: &UserPreferences,
    _status: &Status,
    tabs: Vec<LibraryTab>,
    search: Option<&str>,
    scrape: &ScrapeSettings,
) -> Result<HomeView, nova_storage::StorageError> {
    let mut view = HomeView::empty(tabs);
    let in_progress = db.continue_watching(server_id, preferences.resume_min_position.as_secs())?;
    // 「最近添加」= 所有库的电影 / 剧集，按加入时间倒序（不限 `parent_id`，
    // 理由见 `HOME_RECENT_LIMIT`）。
    let recent = db.browse_recent(
        server_id,
        &[MediaKind::Movie, MediaKind::Series],
        HOME_RECENT_LIMIT,
    )?;
    // 只为**真正的媒体库**建行：「首页」是导航哨兵（`local::HOME_TAB_ID`），用它查子项
    // 永远是空的。空行会渲染成一整行空白（`visible: false` 的行在纵向布局里照样占位），
    // 用户滑到底会看到一大块空白和它后面的空标题。
    let library_items: Vec<(LibraryTab, Vec<MediaItem>)> = view
        .library_tabs
        .iter()
        .filter(|tab| !tab.id.is_empty() && tab.id != crate::local::HOME_TAB_ID)
        .map(
            |tab| -> Result<(LibraryTab, Vec<MediaItem>), nova_storage::StorageError> {
                let parent = ItemId::new(tab.id.clone());
                let items = db
                    .children(server_id, Some(&parent))?
                    .into_iter()
                    .take(LIBRARY_ROW_LIMIT)
                    .collect();
                Ok((tab.clone(), items))
            },
        )
        .collect::<Result<Vec<_>, _>>()?;

    // 刮削只补空缺：先把这一屏涉及的所有条目一次性读出来，再套 overlay。
    let mut ids: Vec<ItemId> = in_progress.iter().map(|item| item.id.clone()).collect();
    ids.extend(recent.iter().map(|item| item.id.clone()));
    ids.extend(
        library_items
            .iter()
            .flat_map(|(_, items)| items.iter().map(|item| item.id.clone())),
    );
    ids.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    ids.dedup();
    let overlay = Overlay::load(db, server_id, &ids, scrape);

    view.continue_watching = in_progress
        .iter()
        .map(|item| card_view(item, &overlay))
        .collect();
    view.recently_added = recent
        .iter()
        .map(|item| card_view(item, &overlay))
        .collect();
    view.library_rows = library_items
        .into_iter()
        .map(|(tab, items)| LibraryRowView {
            library_id: tab.id.clone(),
            title: tab.title.clone(),
            items: items.iter().map(|item| card_view(item, &overlay)).collect(),
        })
        .collect();
    view.hero = view
        .continue_watching
        .first()
        .cloned()
        .or_else(|| view.recently_added.first().cloned());

    apply_home_search(&mut view, search);
    // 同一条理由：缓存里没有该库的条目、或搜索把所有卡都过滤掉了，这一行就不给界面
    // （否则渲染成一整行空白）。
    view.library_rows.retain(|row| !row.items.is_empty());
    Ok(view)
}

/// 用本地缓存构建媒体库页。
///
/// Jellyfin 12.4 的列表响应不带 `ParentId`（见 `docs/testing.md`），所以按库查缓存
/// 可能为空；此时与 CLI 的 `--cached` 一样退化为"按顶层列出"，并在排序条上说明原因。
pub fn library_view(
    db: &Database,
    server_id: &ServerId,
    tab: &LibraryTab,
    tabs: Vec<LibraryTab>,
    search: Option<&str>,
    sort: LibrarySort,
    scrape: &ScrapeSettings,
) -> Result<LibraryView, nova_storage::StorageError> {
    let parent = if tab.id.is_empty() {
        None
    } else {
        Some(ItemId::new(tab.id.clone()))
    };
    // 「最近添加」要真的按服务端入库时间排（`date_created`），不能用 `children` 的顺序
    // ——那是 `index_number, sort_title`，电影没有集号时就退化成字母序。
    // 合成的「全部」标签（空 id，老缓存 / 媒体库列表还没持久化时才有）
    // 按类型跨库列电影 / 剧集：库归属写对之后 `parent_id IS NULL` 的顶层行几乎不存在。
    let mut items = if tab.id.is_empty() {
        db.browse_recent(server_id, &SEARCH_KINDS, usize::MAX)?
    } else if sort == LibrarySort::RecentlyAdded {
        db.children_recent(server_id, parent.as_ref())?
    } else {
        db.children(server_id, parent.as_ref())?
    };
    let mut sort_label = sort.label().to_owned();
    if items.is_empty() && parent.is_some() {
        let top_level = db.children(server_id, None)?;
        if !top_level.is_empty() {
            items = top_level;
            // 退化列表 + 默认排序保持原来的文案（快照/文档都与它对齐）；
            // 用户切换排序后显示新排序，退化说明让位给排序状态。
            if sort == LibrarySort::RecentlyAdded {
                sort_label = FALLBACK_SORT_LABEL.to_owned();
            }
        }
    }
    sort.apply(&mut items);

    let overlay = Overlay::load(db, server_id, &item_ids(&items), scrape);
    let mut cards: Vec<CardView> = items.iter().map(|item| card_view(item, &overlay)).collect();
    if let Some(term) = search {
        retain_matching(&mut cards, term);
    }

    let current_tab = tabs
        .iter()
        .position(|candidate| candidate.id == tab.id)
        .unwrap_or(0);
    Ok(LibraryView {
        id: tab.id.clone(),
        title: tab.title.clone(),
        sort_label,
        cards,
        library_tabs: tabs,
        current_tab,
    })
}

/// 搜索页一次最多展示的结果数（与服务端的 `limit` 一致）。
pub const SEARCH_LIMIT: usize = 60;

/// 搜索页只收这两种类型（`is_search_kind` 的口径）：
/// 集（Episode）/ 季（Season）是播放层级，只应出现在详情页的选集里；
/// 混进搜索结果会让"找片"变成"找某一集"，所以这里明确过滤掉。
///
/// 定义成常量是因为本地搜索要把同一份类型下推到 `Database::search_items`
/// （在 SQL 游标上先过滤类型、再计 `limit`，季 / 集不会占掉名额）。
const SEARCH_KINDS: [MediaKind; 2] = [MediaKind::Movie, MediaKind::Series];

/// 是否属于「找片」页收录的类型。
pub fn is_search_kind(kind: MediaKind) -> bool {
    SEARCH_KINDS.contains(&kind)
}

/// 搜索页收录的类型（本地计数 / 搜索共用同一份）。
pub fn search_kinds() -> &'static [MediaKind] {
    &SEARCH_KINDS
}

/// 媒体条目 → 搜索结果卡片。
///
/// 复用 [`card_view`]（首页/媒体库同一个映射函数），只额外过滤类型。
pub fn search_cards(items: &[MediaItem], overlay: &Overlay) -> Vec<CardView> {
    items
        .iter()
        .filter(|item| is_search_kind(item.kind))
        .map(|item| card_view(item, overlay))
        .collect()
}

/// 由已经拿到的条目构建搜索结果视图（服务端搜索回来后用这个）。
pub fn search_view_from_items(term: &str, items: &[MediaItem], overlay: &Overlay) -> SearchView {
    SearchView::from_cards(term, search_cards(items, overlay))
}

/// 用本地缓存构建搜索结果页（离线可用，也是输入时的即时反馈）。
///
/// 缓存里没有服务端的搜索索引，这里按"标题包含关键字"做与首页/媒体库一致的
/// 本地过滤；联网结果回来后界面会被服务端结果替换。
///
/// 标题匹配在 SQL 侧做（[`Database::search_items`]）：列表刷新把电影 / 剧集的
/// 父项写成所属媒体库后，按"顶层行"（`parent_id IS NULL`）取条目几乎什么也
/// 取不到，本地搜索会整页落空。
pub fn search_view(
    db: &Database,
    server_id: &ServerId,
    term: &str,
    limit: usize,
    scrape: &ScrapeSettings,
) -> Result<SearchView, nova_storage::StorageError> {
    // 单次遍历同时拿到前 `limit` 条与精确总数：以前命中数 ≥ limit 时还要再跑
    // 一次 `search_item_count`，宽泛词（“的”/“大”/“a”）在真实库上要多扫一遍全表。
    let (items, total) = db.search_items_with_count(server_id, &SEARCH_KINDS, term, limit)?;
    // 结果头必须能说出真实总数，而不是本页卡片数：否则会显示“共 60 部”，
    // 用户不知道后面还有（R6-10）。没被截断时 `total == items.len()`。
    let overlay = Overlay::load(db, server_id, &item_ids(&items), scrape);
    Ok(search_view_from_items(term, &items, &overlay).with_total(total))
}

/// 用本地缓存构建详情页；条目不在缓存里时返回 `None`。
pub fn detail_view(
    db: &Database,
    server_id: &ServerId,
    item_id: &str,
    scrape: &ScrapeSettings,
) -> Result<Option<DetailView>, nova_storage::StorageError> {
    let id = ItemId::new(item_id);
    let Some(mut item) = db.item(server_id, &id)? else {
        return Ok(None);
    };
    let sources = db.sources(server_id, &id)?;
    let prefs = db.preferences()?;
    // 详情页要读集剧照，所以用完整行；简介只补服务端为空的（不碰标题 / 排序）。
    let overlay = Overlay::load_detail(db, server_id, std::slice::from_ref(&id), scrape);
    // 刮削署名与纠错按钮都按**服务端原始字段**算：`overlay.apply` 把简介填进条目
    // 之后就分不清“这条简介是刮削补的”了。
    let credit_lines = overlay.credits(&item);
    let (show_unmatch, show_rematch, rematch_label) = overlay.buttons(&item);
    overlay.apply(std::slice::from_mut(&mut item));
    let mut view = detail_from_item(&item, &sources, &prefs, &overlay);
    view.in_my_list = db.in_mylist(server_id, &id)?;
    view.credit_lines = credit_lines;
    view.show_unmatch = show_unmatch;
    view.show_rematch = show_rematch;
    view.rematch_label = rematch_label.to_string();
    Ok(Some(view))
}

/// 一季在选集面板里的摘要。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SeasonSummary {
    /// 季的条目 id（切季时用它去 `children()`）。
    pub item_id: String,
    /// 季号（特别篇是 `0`，服务端没给时是 `None`）。
    pub index_number: Option<u32>,
    /// 显示标题（「第一季」/「特别篇」，服务端给的原值）。
    pub title: String,
    /// 集数：优先服务端的 `ChildCount`，缺了就用本地已缓存的集数。
    pub episode_count: u32,
}

/// 剧集详情页的选集数据（季列表 + 选中季的集）。
///
/// 这是 **`nova-app` 侧的中间结构**：`nova-ui` 的 `DetailView` 这轮不动
/// （选集面板是下一轮的事），所以季 / 集先在这里就位，界面层照旧只吃
/// `DetailView`。`debug` 通道的 `view` 读它做真机核对。
///
/// 季的顺序：正常季按季号升序，**特别篇（季号 `0`）排在最后**。默认选中的季
/// 见 [`default_season`]（第一个季号 > 0 的季，全看完也不跳季）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SeriesEpisodes {
    /// 季列表（特别篇在最后）。
    pub seasons: Vec<SeasonSummary>,
    /// 选中季的条目 id（没有季时为 `None`）。
    pub selected: Option<String>,
    /// 选中季的季号。
    pub selected_index: Option<u32>,
    /// 选中季的集（按集号升序，缺失集已被 provider 丢弃）。
    pub episodes: Vec<MediaItem>,
}

/// 默认季：**第一个季号 > 0 的季**，没有就取第一季，一季都没有则为 `None`。
///
/// 不“接着上次看到哪一季”跳季（用户已拍板）：全看完仍停在默认季。特别篇（季号
/// `0`）不默认选中（上一轮真机里它总是排在最前）。
pub fn default_season(seasons: &[MediaItem]) -> Option<&MediaItem> {
    seasons
        .iter()
        .find(|season| season.index_number.is_some_and(|number| number > 0))
        .or_else(|| seasons.first())
}

/// 季列表的显示顺序：特别篇（季号 `0`）排最后，其余保持 SQL 的季号升序。
pub(crate) fn season_order(seasons: &mut Vec<MediaItem>) {
    let mut normal: Vec<MediaItem> = Vec::with_capacity(seasons.len());
    let mut specials: Vec<MediaItem> = Vec::new();
    for season in seasons.drain(..) {
        if season.index_number == Some(0) {
            specials.push(season);
        } else {
            normal.push(season);
        }
    }
    // 两边都保持 SQL 给的顺序：正常季仍是季号升序，特别篇内部也不打乱。
    normal.append(&mut specials);
    *seasons = normal;
}

/// 从缓存读出剧集的季列表与默认季的集；条目不是剧集 / 不在缓存里时返回 `None`。
pub fn series_episodes(
    db: &Database,
    server_id: &ServerId,
    series_id: &str,
) -> Result<Option<SeriesEpisodes>, nova_storage::StorageError> {
    series_episodes_selected(db, server_id, series_id, None)
}

/// 同 [`series_episodes`]，但显式指定选中季（切季用；`None` 走默认季规则）。
///
/// 指定的季不在缓存里时退回默认季：宁可显示别的季，也不要整页空着。
pub fn series_episodes_selected(
    db: &Database,
    server_id: &ServerId,
    series_id: &str,
    selected: Option<&ItemId>,
) -> Result<Option<SeriesEpisodes>, nova_storage::StorageError> {
    let id = ItemId::new(series_id);
    let Some(item) = db.item(server_id, &id)? else {
        return Ok(None);
    };
    if item.kind != MediaKind::Series {
        return Ok(None);
    }
    let mut seasons: Vec<MediaItem> = db
        .children(server_id, Some(&id))?
        .into_iter()
        .filter(|child| child.kind == MediaKind::Season)
        .collect();
    season_order(&mut seasons);
    let selected_item = selected
        .and_then(|wanted| seasons.iter().find(|season| &season.id == wanted))
        .or_else(|| default_season(&seasons));
    let episodes: Vec<MediaItem> = match &selected_item {
        Some(season) => db
            .children(server_id, Some(&season.id))?
            .into_iter()
            .filter(|child| child.kind == MediaKind::Episode)
            .collect(),
        None => Vec::new(),
    };
    // 集数：服务端的 `ChildCount` 优先；缺了就用**一次**分组查询统计缓存里的集数
    // （以前每个季各调一次 `children()`，季多的时候就是 N+1 次查库 + 解码整季）。
    let parents: Vec<ItemId> = seasons.iter().map(|season| season.id.clone()).collect();
    let cached_counts = match db.child_counts(server_id, &parents, &[MediaKind::Episode]) {
        Ok(counts) => counts,
        Err(error) => {
            tracing::warn!(%error, "统计季的集数失败，缺 ChildCount 的季按 0 显示");
            std::collections::HashMap::new()
        }
    };
    let summaries = seasons
        .iter()
        .map(|season| {
            let count = season
                .child_count
                .or_else(|| cached_counts.get(&season.id).copied())
                .unwrap_or(0);
            SeasonSummary {
                item_id: season.id.as_str().to_owned(),
                index_number: season.index_number,
                title: season.title.clone(),
                episode_count: count,
            }
        })
        .collect();
    Ok(Some(SeriesEpisodes {
        seasons: summaries,
        selected: selected_item.map(|season| season.id.as_str().to_owned()),
        selected_index: selected_item.and_then(|season| season.index_number),
        episodes,
    }))
}

/// 用本地缓存构建播放外壳；条目不在缓存里时返回 `None`。
pub fn player_view(
    db: &Database,
    server_id: &ServerId,
    item_id: &str,
) -> Result<Option<PlayerShellView>, nova_storage::StorageError> {
    player_view_with_reader(db, server_id, item_id, || db.preferences())
}

/// [`player_view`] 的实现：偏好怎么读是**可注入**的。
///
/// 偏好行损坏（JSON 解析失败）不好在测试里经 `Database` 的公开 API 造出来
/// （`set_preferences` 只写编码后的值），所以把“读偏好”这一步做成参数：
/// 测试能让它失败，之后的路径（条目查找 → 标题 / 时长 / 续播位置）与真实
/// `player_view` 完全相同。
fn player_view_with_reader(
    db: &Database,
    server_id: &ServerId,
    item_id: &str,
    read_prefs: impl FnOnce() -> Result<UserPreferences, nova_storage::StorageError>,
) -> Result<Option<PlayerShellView>, nova_storage::StorageError> {
    let prefs = preferences_or_default_with(read_prefs);
    player_view_with_preferences(db, server_id, item_id, &prefs)
}

/// 用**已经读好**的偏好构建播放外壳。
///
/// 起播路径（`Shell::play`）用它：播放页初始位置与 `begin()` 的续播位置 / 轨道
/// 必须用同一份偏好，偏好只读一次；两次读之间用户改过偏好就会出现“播放页停在
/// 12:34，起播却从头”的不一致。
pub fn player_view_with_preferences(
    db: &Database,
    server_id: &ServerId,
    item_id: &str,
    prefs: &UserPreferences,
) -> Result<Option<PlayerShellView>, nova_storage::StorageError> {
    let Some(item) = db.item(server_id, &ItemId::new(item_id))? else {
        return Ok(None);
    };
    Ok(Some(player_from_item(&item, prefs)))
}

/// 读用户偏好；读失败时打 warn 并退回默认偏好。
///
/// 偏好只影响续播位置 / 轨道这类“锦上添花”的选择：偏好行损坏（JSON 解析失败）
/// 不该让播放页整页失败（以前 `player_view` 直接 `?` 上抛，播放外壳变成错误页）。
pub fn preferences_or_default(db: &Database) -> UserPreferences {
    preferences_or_default_with(|| db.preferences())
}

/// [`preferences_or_default`] 的可测接缝：构建播放页时怎么处理读偏好的失败。
fn preferences_or_default_with(
    read: impl FnOnce() -> Result<UserPreferences, nova_storage::StorageError>,
) -> UserPreferences {
    match read() {
        Ok(prefs) => prefs,
        Err(error) => {
            tracing::warn!(%error, "读取用户偏好失败，播放页退回默认偏好");
            UserPreferences::default()
        }
    }
}

/// 把一条媒体条目压成卡片。
///
/// `overlay` 只决定**图片来自哪里**（服务端 / 刮削）与简介是否补上；服务端有图时
/// 一律用服务端的键（刮削图不会顶掉服务端的图）。
pub fn card_view(item: &MediaItem, overlay: &Overlay) -> CardView {
    let progress = if item.user_data.played {
        None
    } else {
        item.progress_fraction().filter(|fraction| *fraction > 0.0)
    };
    let mut card = CardView::new(item.id.as_str(), item.title.clone());
    card.poster_kind = overlay.poster_kind(item);
    card.backdrop_kind = overlay.backdrop_kind(item);
    // 首页 hero 取的是第一条卡：主推可能是剧集，播放按钮要按条目类型下架。
    card.playable = item.kind.is_playable();
    // 电影 / 单集的起播条目就是自身；剧集 hero 的下一集由 `home_view` 从缓存补。
    card.play_target = card.playable.then(|| item.id.as_str().to_owned());
    if let Some(subtitle) = subtitle_for(item) {
        card = card.with_subtitle(subtitle);
    }
    // 简介：服务端优先，没有才用刮削 overlay 的（列表页没有走 `overlay.apply`，
    // 这里按同一条口径补；标题 / 排序 / 入库时间一概不碰）。
    let overview = item
        .overview
        .as_deref()
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            overlay
                .overview(&item.id, item.kind)
                .map(|(text, _source, _lang)| text.to_owned())
        });
    if let Some(overview) = overview {
        // billboard 最多 3 行简介；这里不截断，交给界面裁剪。
        card = card.with_overview(overview);
    }
    if let Some(progress) = progress {
        card = card.with_progress(progress);
    }
    card
}

/// 把条目 + 可播放版本压成详情页视图模型。
pub fn detail_from_item(
    item: &MediaItem,
    sources: &[MediaSource],
    prefs: &UserPreferences,
    overlay: &Overlay,
) -> DetailView {
    let mut view = DetailView::new(item.id.as_str(), item.title.clone());
    view.poster_kind = overlay.poster_kind(item);
    view.backdrop_kind = overlay.backdrop_kind(item);
    // 播放入口按条目类型下架，与「片源是否为空」无关：剧集 / 季一律没有片源（挂在
    // 单集上，从选集面板播），点剧集本体的「播放」只会落到错误卡（真机 R9-A2 实测）；
    // 单集与电影可以直接播。电影离线时片源也可能为空，但联网后能播，不能按片源判断。
    view.playable = item.kind.is_playable();
    // 电影 / 单集的起播条目就是自身；剧集由 `apply_series_to_detail` 换成下一集。
    view.play_target = view.playable.then(|| item.id.as_str().to_owned());
    view.original_title = item.original_title.clone();
    view.meta_line = detail_meta_line(item.year, item.runtime, &item.genres);
    view.overview = item.overview.clone();
    // 文案与起播位置**必须**走同一套判断（`resume_position_for_item`）：
    // 以前这里直接用原始 `resume_position`，`Played = true` 的片中段续播点会
    // 显示成「从 45:47 继续」而实际从头播（体检 R7-D2）。
    view.play_label = resume_label(resume_position_for_item(item, prefs));
    view.genres = item.genres.clone();
    view.sources = sources
        .iter()
        .enumerate()
        .map(|(index, source)| {
            let title = source
                .name
                .clone()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| format!("版本 {}", index + 1));
            let mut option = SourceOption::new(source.id.as_str(), title).with_selected(index == 0);
            if let Some(subtitle) = source_subtitle(source) {
                option = option.with_subtitle(subtitle);
            }
            option
        })
        .collect();
    view
}

/// 剧集 hero 的播放目标：**服务端 NextUp 优先**，其余一律本地规则。
///
/// 规则（用户已拍板）：
/// 1. 服务端给了下一集（[`NextUpEpisode`]）→ 用它；那一集有续播点时文案是
///    「继续」，否则「播放」。续播点一律走 [`resume_position_for_item`]（阈值 /
///    「已看完」判定与起播同源，不另写一套），起播位置也由它决定。
/// 2. 没有结论（离线 / 请求失败 / provider 不支持 / **服务端返回空列表**）→
///    本地规则 [`series_play_target`]：有续播点的集 →「继续」，否则第一个未看完的
///    集 →「播放」，全看完 → 这一季第 1 集。
///
/// 第 2 条不能把“空列表”当成“整部看完”：真机上**全新剧集**的
/// `/Shows/NextUp` 也回空列表（实测 Emby）。按“整部看完 = 第 1 集 + 播放”写死，
/// 第 1 集看到一半时就会出现「按钮写着播放、实际从续播点起播」（文案与起播位置
/// 两套判据）。本地规则对这两件事用同一个 `resume_position_for_item`，不会分叉。
///
/// 与详情页选中的季无关：`episodes` 一律传**默认季**的集（切季不会改变 hero）。
/// 默认季也没有集（离线且没缓存）时返回 `None`，调用方下架播放按钮。
pub fn hero_play(
    next_up: Option<&NextUpEpisode>,
    episodes: &[MediaItem],
    season_number: Option<u32>,
    prefs: &UserPreferences,
) -> Option<HeroPlay> {
    if let Some(next) = next_up {
        let verb = if resume_position_for_item(next.item.as_ref(), prefs).is_zero() {
            "播放"
        } else {
            "继续"
        };
        return Some(HeroPlay {
            target: next.item.id.as_str().to_owned(),
            label: hero_label(
                verb,
                next.season_number,
                next.item.index_number.unwrap_or(1),
            ),
            source: HeroPlaySource::NextUp,
        });
    }
    series_play_target(episodes, season_number, prefs).map(|(target, label)| HeroPlay {
        target,
        label,
        source: HeroPlaySource::Local,
    })
}

/// 剧集 hero 的播放目标（起播集 + 文案 + 来源）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeroPlay {
    /// 起播集的条目 id。
    pub target: String,
    /// 按钮文案（`"播放 第1季第2集"` / `"继续 第1季第2集"`）。
    pub label: String,
    /// 这个目标是怎么来的（调试 `view.detail.play_source`）。
    pub source: HeroPlaySource,
}

/// 剧集 hero 播放目标的来源。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeroPlaySource {
    /// 服务端 `NextUp` 给的下一集。
    NextUp,
    /// 本地规则（离线 / 请求失败 / 还没查过 NextUp / 服务端返回空列表）。
    Local,
}

impl HeroPlaySource {
    /// 调试通道里的取值（`next_up` / `local`）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NextUp => "next_up",
            Self::Local => "local",
        }
    }
}

/// 一次 `NextUp` 查询的结论（`MediaProvider::next_up` 原样返回的那一集）。
#[derive(Clone, Debug, PartialEq)]
pub enum NextUpOutcome {
    /// 服务端回了空列表。**不等于“整部看完”**（全新剧集也是空，实测 Emby）：
    /// 只用来清掉内存里可能过期的旧结论，hero 随后退回本地规则。
    Empty,
    /// 服务端给的下一集。
    Episode(Box<MediaItem>),
}

/// 采纳后按剧集 id 记在内存里的 `NextUp` 结论（季号已解析）。
///
/// 首页渲染不联网：只读这份缓存，没有就退回本地规则。
#[derive(Clone, Debug, PartialEq)]
pub struct NextUpEpisode {
    /// 下一集。
    pub item: Box<MediaItem>,
    /// 所属季号（`None` = 服务端与缓存都不知道）。
    pub season_number: Option<u32>,
}

/// 「播放 / 继续 第X季第Y集」文案（季号 `0` 是特别篇）。
fn hero_label(verb: &str, season_number: Option<u32>, episode_number: u32) -> String {
    match season_number {
        Some(0) => format!("{verb} 特别篇第{episode_number}集"),
        Some(season) => format!("{verb} 第{season}季第{episode_number}集"),
        None => format!("{verb} 第{episode_number}集"),
    }
}

/// 剧集 hero 的播放目标：从**已加载的那一季**里挑一集。
///
/// 规则（用户已拍板；本轮不调 NextUp，所以只看当前加载的季）：
/// 1. 有续播点的集 → 「继续」。多集都有时取**最近看的那集**；但列表响应不给
///    `LastPlayedDate`（真机 Emby 4.x 一律是 null），拿不到可比较的时间戳，
///    所以退化为「集号最大」的那一集；
/// 2. 否则取第一个未看完（`played == false`）的集 → 「播放」；
/// 3. 全部看完 → 这一季第 1 集。
///
/// 续播点一律复用 [`resume_position_for_item`]（续播阈值 / 「已看完」判定与
/// 服务端上报同源，不另写一套）。没有集时返回 `None`，调用方下架播放按钮。
///
/// 返回值是 `(起播集 id, 按钮文案)`。文案的季号取传入季的 `index_number`
/// （`0` 是「特别篇」）；季号缺失时省掉季部分。
///
/// 这是**本地规则**：只有拿不到服务端 NextUp 时（离线 / 请求失败 / provider 不支持）
/// 才走它，正常路径见 [`hero_play`]。默认季也没有集时返回 `None`。
pub fn series_play_target(
    episodes: &[MediaItem],
    season_number: Option<u32>,
    prefs: &UserPreferences,
) -> Option<(String, String)> {
    let number_of = |index: usize, episode: &MediaItem| -> u32 {
        episode
            .index_number
            .unwrap_or_else(|| u32::try_from(index + 1).unwrap_or(u32::MAX))
    };
    // 有续播点的插：取集号最大的一集（没有时间戳时「最近看的那集」的退化）。
    let resumable = episodes
        .iter()
        .enumerate()
        .filter(|(_, episode)| !resume_position_for_item(episode, prefs).is_zero())
        .max_by_key(|(index, episode)| number_of(*index, episode));
    let (index, episode, verb) = match resumable {
        Some((index, episode)) => (index, episode, "继续"),
        None => match episodes
            .iter()
            .enumerate()
            .find(|(_, episode)| !episode.user_data.played)
        {
            Some((index, episode)) => (index, episode, "播放"),
            None => (0, episodes.first()?, "播放"),
        },
    };
    let episode_number = number_of(index, episode);
    Some((
        episode.id.as_str().to_owned(),
        hero_label(verb, season_number, episode_number),
    ))
}

/// 把剧集的季 / 集填进详情视图模型（`DetailView.seasons` / `selected_season` /
/// `episodes`）。
///
/// 数据源是 [`SeriesEpisodes`]（`nova-app` 的中间结构，季顺序 / 默认季规则都在
/// 那边定好），这里只做**展示映射**：
/// - 季标签：季号 `≥1` → 「第 N 季」，`0` → 「特别篇」，没季号时用服务端标题；
/// - 集号：服务端集号优先，缺失时用列表下标 + 1；
/// - 时长：`MediaItem::runtime` 经 `format_duration`；
/// - 进度：**一律** `MediaItem::progress_fraction()`（不在这里重算），
///   0 当作没有进度（界面只在 `progress > 0` 时画细进度条）；
/// - 缩略图：`ImageKey::thumb(集 id)`（集自身的 Primary，640 宽，见 S3）；
/// - hero 播放按钮：用调用方算好的 [`HeroPlay`]（服务端 NextUp 优先，见
///   [`hero_play`]）——**不跟着选中季走**，所以不在这里重算。
///
/// 不是剧集（没有季 / 集）时把这三个字段清空：详情页复用同一个
/// `DetailView`，残留的选集会让面板显示上一部剧的内容。
pub fn apply_series_to_detail(
    view: &mut DetailView,
    series: &SeriesEpisodes,
    hero: Option<&HeroPlay>,
    overlay: &Overlay,
) {
    view.seasons = series
        .seasons
        .iter()
        .map(|season| SeasonRow {
            id: season.item_id.clone(),
            // 季标签只保留一份实现（`nova-ui`）：季号为 0 → 「特别篇」。
            label: nova_ui::viewmodel::season_label(season.index_number, &season.title),
            episode_count: season.episode_count as usize,
        })
        .collect();
    // `selected` 是季的条目 id（不是下标）：按 id 反查，找不到就回 0
    // （`series_episodes_selected` 的 fallback 已经保证正常情况下找得到）。
    view.selected_season = series
        .selected
        .as_ref()
        .and_then(|selected| {
            series
                .seasons
                .iter()
                .position(|season| &season.item_id == selected)
        })
        .unwrap_or(0);
    // 集剧照的映射只有 `(季, 集)`：季号取选中季（特别篇是 0），集号取服务端集号。
    let season_number = series
        .seasons
        .get(view.selected_season)
        .and_then(|season| season.index_number);
    let series_id = ItemId::new(view.item_id.clone());
    view.episodes = series
        .episodes
        .iter()
        .enumerate()
        .map(|(index, episode)| {
            let number_label = episode
                .index_number
                .map(|number| number.to_string())
                .unwrap_or_else(|| (index + 1).to_string());
            let mut title = episode.title.clone();
            if title.trim().is_empty() {
                title = format!("第 {number_label} 集");
            }
            // 简介同一条口径：服务端有就用手，没有才用刮削的（整季一次带回的映射）。
            let overview = episode.overview.clone().or_else(|| {
                overlay.episode_overview(&series_id, season_number, episode.index_number)
            });
            EpisodeRow {
                item_id: episode.id.as_str().to_owned(),
                number_label,
                title,
                duration_label: episode.runtime.map(format_duration),
                overview,
                progress: episode
                    .progress_fraction()
                    .filter(|fraction| *fraction > 0.0),
                thumb: match season_number {
                    Some(season) => nova_ui::ImageKey::new(
                        episode.id.as_str(),
                        overlay.thumb_kind(&series_id, season, episode),
                    ),
                    None => nova_ui::ImageKey::thumb(episode.id.as_str()),
                },
            }
        })
        .collect();
    // hero 播放按钮：剧集本体不可播，入口是**整部剧的下一集**
    // （[`hero_play`]：服务端 NextUp 优先）。没有集（离线且没缓存 / 拉取失败）时
    // 下架按钮。
    match hero {
        Some(hero) => {
            view.playable = true;
            view.play_target = Some(hero.target.clone());
            view.play_label = hero.label.clone();
        }
        None => {
            view.playable = false;
            view.play_target = None;
            view.play_label = "播放".to_owned();
        }
    }
}

/// 把条目压成播放页视图模型。
///
/// 初始位置与详情页的播放文案同源（[`resume_position_for_item`]）：以前这里直接
/// 用原始 `resume_position`，已看完 / 太靠前的续播点会显示成“从 45:47 继续”，
/// 而真正起播是 0（体检 R7-D2）。
pub fn player_from_item(item: &MediaItem, prefs: &UserPreferences) -> PlayerShellView {
    let mut view = PlayerShellView::new(item.title.clone())
        .with_position(resume_position_for_item(item, prefs))
        .with_playing(false)
        .with_engine_line(PLAYER_STATUS);
    if let Some(runtime) = item.runtime {
        view = view.with_duration(runtime);
    }
    view
}

/// `--print-view` 的稳定摘要格式（脚本/CI 断言用）。
pub fn summary(status: &Status, home: &HomeView) -> String {
    let mut lines = status.summary_lines();
    lines.push(format!(
        "hero: {}",
        home.hero
            .as_ref()
            .map(|hero| hero.title.as_str())
            .unwrap_or("-")
    ));
    lines.push(format!(
        "tabs: {}",
        home.library_tabs
            .iter()
            .map(|tab| tab.title.as_str())
            .collect::<Vec<_>>()
            .join(",")
    ));
    lines.push(format!("continue: {}", home.continue_watching.len()));
    lines.push(format!("recent: {}", home.recently_added.len()));
    for (index, card) in home.continue_watching.iter().enumerate() {
        lines.push(format!("continue[{index}]: {}", card.title));
    }
    for (index, card) in home.recently_added.iter().enumerate() {
        lines.push(format!("recent[{index}]: {}", card.title));
    }
    lines.join("\n")
}

pub(crate) fn subtitle_for(item: &MediaItem) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    match item.kind {
        MediaKind::Episode => {
            if let Some(index) = item.index_number {
                parts.push(format!("第 {index} 集"));
            }
        }
        MediaKind::Season => {
            if let Some(index) = item.index_number {
                parts.push(format!("第 {index} 季"));
            }
        }
        MediaKind::Movie | MediaKind::Series => {}
    }
    if let Some(year) = item.year {
        parts.push(year.to_string());
    }
    if !item.genres.is_empty() {
        parts.push(
            item.genres
                .iter()
                .take(2)
                .cloned()
                .collect::<Vec<_>>()
                .join(" / "),
        );
    }
    non_empty(meta_line(&refs(&parts)))
}

fn source_subtitle(source: &MediaSource) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(container) = source
        .container
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        parts.push(container.to_owned());
    }
    if let Some(video) = source.video_stream() {
        parts.push(video.codec.clone());
    }
    if let Some(bitrate) = source.bitrate.filter(|value| *value > 0) {
        #[allow(clippy::cast_precision_loss)]
        let mbps = bitrate as f64 / 1_000_000.0;
        parts.push(format!("{mbps:.1} Mbps"));
    }
    if let Some(runtime) = source.runtime.filter(|value| !value.is_zero()) {
        parts.push(format_duration(runtime));
    }
    non_empty(meta_line(&refs(&parts)))
}

fn refs(parts: &[String]) -> Vec<&str> {
    parts.iter().map(String::as_str).collect()
}

fn non_empty(text: String) -> Option<String> {
    (!text.trim().is_empty()).then_some(text)
}

fn apply_home_search(view: &mut HomeView, search: Option<&str>) {
    let Some(term) = search else { return };
    // 查询词一律走 [`nova_core::fold_query`]（trim + 折叠），与本地搜索同一口径：
    // 首页拿 `fold(term)` 时，输入框里多一个尾随空格就一张卡都不剩。
    let needle = nova_core::fold_query(term);
    view.continue_watching
        .retain(|card| matches(&card.title, &needle));
    view.recently_added
        .retain(|card| matches(&card.title, &needle));
    for row in &mut view.library_rows {
        row.items.retain(|card| matches(&card.title, &needle));
    }
    let hero_matches = view.hero.as_ref().is_some_and(|hero| {
        hero.item_id == crate::status::STATUS_ITEM_ID || matches(&hero.title, &needle)
    });
    if !hero_matches {
        view.hero = view
            .continue_watching
            .first()
            .cloned()
            .or_else(|| view.recently_added.first().cloned());
    }
}

fn retain_matching(cards: &mut Vec<CardView>, term: &str) {
    let needle = nova_core::fold_query(term);
    cards.retain(|card| matches(&card.title, &needle));
}

/// 标题包含匹配：`needle` 必须是已经过 [`nova_core::fold_query`] 的查询词。
///
/// 口径与本地搜索（SQLite 的 `search_key` 列 + `LIKE` 预筛）**完全一致**：
/// 去首尾空白 + 全角 ASCII 折半角 + `to_lowercase`。以前这里直接
/// `title.to_lowercase()`，SQL 侧却拿 `LIKE` 匹配原串，非 ASCII 大小写与全角
/// 字母会在搜索页漏结果；trim 也是同一类漂移（搜索页 trim、首页不 trim）。
fn matches(title: &str, needle: &str) -> bool {
    nova_core::fold(title).contains(needle)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use nova_core::{
        AuthState, ImageSet, ItemId, Language, MediaItem, MediaKind, ProviderIds, ServerId,
        ServerInfo, ServerKind, UserData, UserPreferences,
    };
    use nova_storage::{Database, ScrapeRow, ScrapeSource, ScrapeStatus, StoredServer};

    use super::*;

    /// 本地规则算出的 hero（测试里替代 `Local::series_hero_play` 的取数）。
    fn local_hero(series: &SeriesEpisodes, prefs: &UserPreferences) -> Option<HeroPlay> {
        hero_play(None, &series.episodes, series.selected_index, prefs)
    }

    fn item(
        id: &str,
        title: &str,
        kind: MediaKind,
        resume: Duration,
        runtime: Option<u64>,
    ) -> MediaItem {
        MediaItem {
            parent_index_number: None,
            id: ItemId::new(id),
            kind,
            title: title.to_owned(),
            sort_title: title.to_owned(),
            original_title: None,
            year: Some(2024),
            overview: Some("简介".to_owned()),
            genres: vec!["科幻".to_owned()],
            runtime: runtime.map(Duration::from_secs),
            parent_id: None,
            index_number: None,
            index_number_end: None,
            child_count: None,
            images: ImageSet::default(),
            user_data: UserData {
                played: false,
                resume_position: resume,
                play_count: 0,
                favorite: false,
                played_percentage: None,
                last_played_date: None,
            },
            provider_ids: ProviderIds::default(),
            date_created: None,
        }
    }

    fn server(id: &str) -> StoredServer {
        StoredServer {
            info: ServerInfo {
                id: ServerId::new(id),
                kind: ServerKind::Jellyfin,
                name: "测试服务器".to_owned(),
                base_url: "http://127.0.0.1:8096".to_owned(),
                version: None,
                user_id: None,
                auth: AuthState::Unauthorized,
                metadata_language: Language::undetermined(),
            },
            created_at: 1,
            last_seen_at: 1,
        }
    }

    fn movie_with(id: &str, title: &str, sort_title: &str, year: Option<u16>) -> MediaItem {
        let mut item = item(id, title, MediaKind::Movie, Duration::ZERO, Some(7200));
        item.sort_title = sort_title.to_owned();
        item.year = year;
        item
    }

    #[test]
    fn sort_cycles_through_the_documented_order() {
        use LibrarySort::{RecentlyAdded, TitleAsc, TitleDesc, YearDesc};
        // 顺序写进文档与 `docs/ui-architecture.md`：循环一次回到原点。
        assert_eq!(RecentlyAdded.next(), TitleAsc);
        assert_eq!(TitleAsc.next(), TitleDesc);
        assert_eq!(TitleDesc.next(), YearDesc);
        assert_eq!(YearDesc.next(), RecentlyAdded);
        // 每种排序都有自己的文案（排序条要能看出当前状态）。
        for sort in [RecentlyAdded, TitleAsc, TitleDesc, YearDesc] {
            assert!(!sort.label().is_empty());
        }
        assert_eq!(LibrarySort::default(), RecentlyAdded);
    }

    #[test]
    fn title_sort_is_case_insensitive_and_stable_without_sort_keys() {
        let mut items = vec![
            // 缺标题、缺排序标题的条目：键为空串，必须靠 id 稳定排序（不能随机）。
            movie_with("b", "", "", None),
            movie_with("a", "", "", None),
            movie_with("c", "Beta", "beta", Some(2020)),
            movie_with("d", "alpha", "", Some(2021)),
        ];
        LibrarySort::TitleAsc.apply(&mut items);
        let ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "d", "c"]);

        LibrarySort::TitleDesc.apply(&mut items);
        let ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["c", "d", "a", "b"]);

        // 再排一次结果不变（幂等 + 稳定）。
        let before: Vec<String> = items.iter().map(|item| item.id.to_string()).collect();
        LibrarySort::TitleDesc.apply(&mut items);
        let after: Vec<String> = items.iter().map(|item| item.id.to_string()).collect();
        assert_eq!(before, after);
    }

    #[test]
    fn year_sort_puts_missing_years_last_and_ties_break_by_title() {
        let mut items = vec![
            movie_with("old", "Old", "old", Some(1999)),
            movie_with("none", "NoYear", "noyear", None),
            movie_with("new", "New", "new", Some(2023)),
            movie_with("new-b", "Another", "another", Some(2023)),
        ];
        LibrarySort::YearDesc.apply(&mut items);
        let ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
        // 2023 两条按标题（another < new），然后 1999，最后是没有年份的。
        assert_eq!(ids, ["new-b", "new", "old", "none"]);
    }

    /// 体检 R4-3 的前半：同一排序下，结果只能取决于**条目集合**，不能取决于
    /// 输入顺序（SQL 返回顺序、刷新前后）。平局（同标题 / 缺年份）由 id 决出。
    #[test]
    fn sort_is_a_pure_function_of_the_item_set() {
        let base = vec![
            movie_with("b", "", "", None),
            movie_with("a", "", "", None),
            movie_with("c", "Same", "same", Some(2020)),
            movie_with("d", "Same", "same", Some(2020)),
            movie_with("e", "alpha", "", None),
            movie_with("f", "Beta", "beta", Some(1999)),
        ];
        for sort in [
            LibrarySort::TitleAsc,
            LibrarySort::TitleDesc,
            LibrarySort::YearDesc,
        ] {
            let ids = |items: &[MediaItem]| -> Vec<String> {
                let mut items = items.to_vec();
                sort.apply(&mut items);
                items.into_iter().map(|item| item.id.to_string()).collect()
            };
            let forward = ids(&base);
            let mut reversed = base.clone();
            reversed.reverse();
            assert_eq!(ids(&reversed), forward, "{sort:?} 不能依赖输入顺序");
            let mut rotated = base.clone();
            rotated.rotate_left(2);
            assert_eq!(ids(&rotated), forward, "{sort:?} 不能依赖输入顺序");
        }
    }

    /// 列表刷新把库归属写进电影 / 剧集后，「最近添加」不能再靠
    /// `parent_id IS NULL` 挑条目——那样首页这一行会永远是空的。
    #[test]
    fn recently_added_spans_libraries_by_kind_not_by_missing_parent() {
        let db = Database::open_in_memory().expect("内存库");
        let server = server("srv-1");
        db.upsert_server(&server.info, 1).expect("写服务器");
        let mut older = movie_with("a", "旧片", "旧片", Some(1999));
        older.parent_id = Some(ItemId::new("lib-a"));
        let mut newer = movie_with("b", "新片", "新片", Some(2024));
        newer.parent_id = Some(ItemId::new("lib-b"));
        // 季 / 集是播放层级，不进「最近添加」。
        let mut season = item("s", "第 1 季", MediaKind::Season, Duration::ZERO, None);
        season.parent_id = Some(ItemId::new("series"));
        db.upsert_items(&server.info.id, &[older], 10)
            .expect("写旧片");
        db.upsert_items(&server.info.id, &[newer], 20)
            .expect("写新片");
        db.upsert_items(&server.info.id, &[season], 30)
            .expect("写季");

        let home = home_view(
            &db,
            &server.info.id,
            &UserPreferences::default(),
            &Status::NoServer,
            vec![LibraryTab::new("lib-a", "A 库")],
            None,
            &ScrapeSettings::disabled(),
        )
        .expect("构建首页");

        let ids: Vec<&str> = home
            .recently_added
            .iter()
            .map(|card| card.item_id.as_str())
            .collect();
        assert_eq!(ids, ["b", "a"], "跨库按加入时间倒序，且不含季");
    }

    /// S3b：详情页视图带上刮削署名与两个纠错按钮。
    ///
    /// 修复前 `DetailView` 没有这几个字段（详情页也就没有署名与按钮），所以这条
    /// 用例在实现前连编译都过不去。断言点：
    /// - 署名只给**实际展示**的刮削字段署名（服务端有简介时不该有「简介：…」行）；
    /// - TMDB notice 只在真的用了 TMDB 字段时出现（末尾一行）；
    /// - 按钮状态：有内容 → 解除 + 重新自动匹配；解除后 → 只剩「恢复匹配」。
    #[test]
    fn detail_view_carries_credits_and_scrape_buttons() {
        let db = Database::open_in_memory().expect("内存库");
        let server = server("srv-1");
        db.upsert_server(&server.info, 1).expect("写服务器");
        let mut movie = movie_with("a", "沙丘", "沙丘", Some(2024));
        movie.overview = None;
        movie.parent_id = Some(ItemId::new("lib-a"));
        db.upsert_items(&server.info.id, std::slice::from_ref(&movie), 1)
            .expect("写条目");
        db.upsert_scrape_row(
            &server.info.id,
            &movie.id,
            &ScrapeRow {
                source: ScrapeSource::Wikipedia,
                external_id: Some("Q1".to_owned()),
                status: ScrapeStatus::Ok,
                overview: Some("刮削来的简介".to_owned()),
                overview_lang: Some("zh".to_owned()),
                poster_url: Some("https://img/free.jpg".to_owned()),
                poster_credit: Some(serde_json::json!({"author": "甲", "license": "CC BY 4.0"})),
                backdrop_url: None,
                backdrop_credit: None,
                page_url: None,
                episodes: None,
                fetched_at: 10,
                fail_count: 0,
                next_retry_at: None,
            },
        )
        .expect("写刮削行");

        let settings = ScrapeSettings::default().with_enabled();
        let view = detail_view(&db, &server.info.id, "a", &settings)
            .expect("构建详情")
            .expect("条目存在");
        assert_eq!(
            view.credit_lines
                .iter()
                .map(|line| line.text.as_str())
                .collect::<Vec<&str>>(),
            vec!["简介：维基百科（CC BY-SA 4.0）", "图片：甲 / CC BY 4.0"],
            "署名行逐条对应展示的字段（只用了维基，没有 TMDB notice）"
        );
        assert!(view.show_unmatch, "有刮削内容时应有「解除匹配」");
        assert!(view.show_rematch, "有刮削内容时应有「重新自动匹配」");
        assert_eq!(view.rematch_label, "重新自动匹配");
        assert_eq!(
            view.unmatch_index(),
            Some(1),
            "电影：播放占 0（这条没有片源），刮削按钮接在后面"
        );
        assert_eq!(view.rematch_index(), Some(2));

        // 解除匹配：署名消失、按钮换成「恢复匹配」。
        db.dismiss(&server.info.id, &movie.id, 11)
            .expect("解除匹配");
        let view = detail_view(&db, &server.info.id, "a", &settings)
            .expect("构建详情")
            .expect("条目存在");
        assert!(view.credit_lines.is_empty(), "解除后署名清空");
        assert!(!view.show_unmatch);
        assert!(view.show_rematch);
        assert_eq!(view.rematch_label, "恢复匹配");
        assert_eq!(view.unmatch_index(), None);
        assert_eq!(
            view.rematch_index(),
            Some(1),
            "只剩一个按钮时它顶到第一个槽"
        );
    }

    /// S3b：用了 TMDB 字段才追加 TMDB 的 notice 行（署名跟着正文走）。
    ///
    /// 电影来源优先级是 TMDB → 维基：有 key 且 TMDB 行有中文简介时，正文与署名
    /// 都来自 TMDB，最后一行必须是条款要求的那句 notice。
    #[test]
    fn tmdb_notice_is_appended_only_when_tmdb_is_used() {
        let db = Database::open_in_memory().expect("内存库");
        let server = server("srv-1");
        db.upsert_server(&server.info, 1).expect("写服务器");
        let mut movie = movie_with("a", "沙丘", "沙丘", Some(2024));
        movie.overview = None;
        movie.parent_id = Some(ItemId::new("lib-a"));
        db.upsert_items(&server.info.id, std::slice::from_ref(&movie), 1)
            .expect("写条目");
        db.upsert_scrape_row(
            &server.info.id,
            &movie.id,
            &ScrapeRow {
                source: ScrapeSource::Tmdb,
                external_id: Some("693134".to_owned()),
                status: ScrapeStatus::Ok,
                overview: Some("TMDB 的中文简介".to_owned()),
                overview_lang: Some("zh".to_owned()),
                poster_url: Some("https://img/tmdb.jpg".to_owned()),
                poster_credit: None,
                backdrop_url: None,
                backdrop_credit: None,
                page_url: None,
                episodes: None,
                fetched_at: 10,
                fail_count: 0,
                next_retry_at: None,
            },
        )
        .expect("写刮削行");

        let settings = ScrapeSettings {
            enabled: true,
            tmdb_key: Some("0123456789abcdef0123456789abcdef".to_owned()),
            ..ScrapeSettings::default()
        };
        let view = detail_view(&db, &server.info.id, "a", &settings)
            .expect("构建详情")
            .expect("条目存在");
        assert_eq!(
            view.credit_lines.last().map(|line| line.text.as_str()),
            Some(crate::scrape::TMDB_NOTICE),
            "用了 TMDB 字段就必须带上 notice：{:?}",
            view.credit_lines
        );
        assert!(
            view.credit_lines
                .iter()
                .any(|line| line.text == "简介：TMDB"),
            "正文来自 TMDB，署名也只能写 TMDB"
        );

        // 服务端本来就有简介 / 海报时，刮削没有任何字段被展示 → 没有署名、没有 TMDB notice。
        let mut with_data = movie.clone();
        with_data.overview = Some("服务端的简介".to_owned());
        with_data.images.poster = Some("https://srv/poster.jpg".to_owned());
        db.upsert_items(&server.info.id, std::slice::from_ref(&with_data), 1)
            .expect("写条目");
        let view = detail_view(&db, &server.info.id, "a", &settings)
            .expect("构建详情")
            .expect("条目存在");
        assert!(
            !view
                .credit_lines
                .iter()
                .any(|line| line.text == crate::scrape::TMDB_NOTICE),
            "没有显示任何 TMDB 字段时不该出现 notice：{:?}",
            view.credit_lines
        );
    }

    /// 首页 hero 的服务端简介为空时，要显示刮削补上的简介（列表页也要套 overlay）。
    /// 回归背景：`card_view` 以前只看 `item.overview`，`overlay.apply` 只在详情页调，
    /// 于是刮削简介只在详情页出现，首页 / 媒体库 / 搜索卡片全是空的。
    #[test]
    fn home_hero_uses_scraped_overview_when_the_server_has_none() {
        let db = Database::open_in_memory().expect("内存库");
        let server = server("srv-1");
        db.upsert_server(&server.info, 1).expect("写服务器");
        let mut movie = movie_with("a", "沙丘", "沙丘", Some(2024));
        movie.overview = None;
        movie.parent_id = Some(ItemId::new("lib-a"));
        db.upsert_items(&server.info.id, std::slice::from_ref(&movie), 1)
            .expect("写条目");
        db.upsert_scrape_row(
            &server.info.id,
            &movie.id,
            &ScrapeRow {
                source: ScrapeSource::Wikipedia,
                external_id: Some("Q1".to_owned()),
                status: ScrapeStatus::Ok,
                overview: Some("刮削来的简介".to_owned()),
                overview_lang: Some("zh".to_owned()),
                poster_url: None,
                poster_credit: None,
                backdrop_url: None,
                backdrop_credit: None,
                page_url: None,
                episodes: None,
                fetched_at: 10,
                fail_count: 0,
                next_retry_at: None,
            },
        )
        .expect("写刮削行");

        let home = home_view(
            &db,
            &server.info.id,
            &UserPreferences::default(),
            &Status::NoServer,
            vec![LibraryTab::new("lib-a", "A 库")],
            None,
            &ScrapeSettings::default().with_enabled(),
        )
        .expect("构建首页");

        let hero = home.hero.as_ref().expect("有 hero");
        assert_eq!(hero.overview.as_deref(), Some("刮削来的简介"));
        assert_eq!(hero.title, "沙丘", "title 不能被刮削改掉");
        assert!(
            home.recently_added
                .iter()
                .all(|card| card.overview.as_deref() == Some("刮削来的简介")),
            "列表卡片也补同一条简介"
        );
    }

    /// 体检 R7-1：首页的库行只能是**真的有内容的媒体库**。
    ///
    /// 回归背景：`home_view` 以前把「首页」导航哨兵（`local::HOME_TAB_ID`）也当库建行，
    /// 它下面没有条目 → 空行。`.slint` 的纵向布局不会剔除 `visible: false` 的行，
    /// 空行会渲染成一整行空白（R7-1：真机滑到底能看到一大块空白与空标题）。
    #[test]
    fn home_rows_skip_the_home_tab_and_empty_libraries() {
        let db = Database::open_in_memory().expect("内存库");
        let server = server("srv-1");
        db.upsert_server(&server.info, 1).expect("写服务器");
        let mut movie = movie_with("a", "沙丘", "沙丘", Some(2024));
        movie.parent_id = Some(ItemId::new("lib-a"));
        db.upsert_items(&server.info.id, &[movie], 1)
            .expect("写条目");

        let home = home_view(
            &db,
            &server.info.id,
            &UserPreferences::default(),
            &Status::NoServer,
            vec![
                LibraryTab::new(crate::local::HOME_TAB_ID, "首页"),
                LibraryTab::new("lib-a", "A 库"),
                LibraryTab::new("lib-b", "B 库（缓存里还没有条目）"),
            ],
            None,
            &ScrapeSettings::disabled(),
        )
        .expect("构建首页");

        let titles: Vec<&str> = home
            .library_rows
            .iter()
            .map(|row| row.title.as_str())
            .collect();
        assert_eq!(titles, ["A 库"], "「首页」哨兵与空库都不能变成库行");
        assert!(
            home.library_rows.iter().all(|row| !row.items.is_empty()),
            "库行不能空着进界面（会渲染成一整行空白）"
        );
        // 焦点行：最近添加 1 张 + A 库 1 张。
        assert_eq!(home.focus_rows(), vec![1, 1]);
    }

    #[test]
    fn recently_added_keeps_the_database_order() {
        let mut items = vec![
            movie_with("z", "Zulu", "zulu", Some(2001)),
            movie_with("a", "Alpha", "alpha", Some(2020)),
        ];
        LibrarySort::RecentlyAdded.apply(&mut items);
        let ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["z", "a"]);
    }

    #[test]
    fn home_orders_continue_first_and_maps_cards() {
        let db = Database::open_in_memory().expect("内存库");
        let server = server("srv-1");
        db.upsert_server(&server.info, 1).expect("写服务器");
        db.upsert_items(
            &server.info.id,
            &[
                item(
                    "a",
                    "A 片",
                    MediaKind::Movie,
                    Duration::from_secs(0),
                    Some(6000),
                ),
                item(
                    "b",
                    "B 片",
                    MediaKind::Movie,
                    Duration::from_secs(1200),
                    Some(6000),
                ),
            ],
            1,
        )
        .expect("写条目");

        let home = home_view(
            &db,
            &server.info.id,
            &UserPreferences::default(),
            &Status::Connected {
                server: "测试服务器".to_owned(),
                base_url: "http://127.0.0.1:8096".to_owned(),
            },
            vec![LibraryTab::new("lib", "电影")],
            None,
            &ScrapeSettings::disabled(),
        )
        .expect("构建首页");

        assert_eq!(home.continue_watching.len(), 1);
        assert_eq!(home.continue_watching[0].title, "B 片");
        assert_eq!(home.recently_added.len(), 2);
        assert_eq!(
            home.hero.as_ref().map(|hero| hero.item_id.as_str()),
            Some("b")
        );
        assert_eq!(home.card_count(), 3);
    }

    #[test]
    fn offline_keeps_real_hero_and_cached_cards() {
        let db = Database::open_in_memory().expect("内存库");
        let server = server("srv-1");
        db.upsert_server(&server.info, 1).expect("写服务器");
        db.upsert_items(
            &server.info.id,
            &[item(
                "a",
                "缓存里的片子",
                MediaKind::Movie,
                Duration::from_secs(0),
                Some(6000),
            )],
            1,
        )
        .expect("写条目");

        let home = home_view(
            &db,
            &server.info.id,
            &UserPreferences::default(),
            &Status::NoServer,
            Vec::new(),
            None,
            &ScrapeSettings::disabled(),
        )
        .expect("构建首页");

        // 状态不再占用 hero 位：hero 恢复为真实内容，状态由顶部横幅表达。
        assert_eq!(
            home.hero.as_ref().map(|hero| hero.title.as_str()),
            Some("缓存里的片子")
        );
        assert_eq!(home.recently_added.len(), 1);
        let summary = summary(&Status::NoServer, &home);
        assert!(summary.contains("status: 未连接服务器"), "{summary}");
        assert!(summary.contains("recent[0]: 缓存里的片子"), "{summary}");
    }

    #[test]
    fn search_filters_local_cards_and_hero() {
        let db = Database::open_in_memory().expect("内存库");
        let server = server("srv-1");
        db.upsert_server(&server.info, 1).expect("写服务器");
        db.upsert_items(
            &server.info.id,
            &[
                item(
                    "a",
                    "Dune",
                    MediaKind::Movie,
                    Duration::from_secs(0),
                    Some(6000),
                ),
                item(
                    "b",
                    "Arrival",
                    MediaKind::Movie,
                    Duration::from_secs(0),
                    Some(6000),
                ),
            ],
            1,
        )
        .expect("写条目");

        let home = home_view(
            &db,
            &server.info.id,
            &UserPreferences::default(),
            &Status::Connected {
                server: "测试服务器".to_owned(),
                base_url: "http://127.0.0.1:8096".to_owned(),
            },
            Vec::new(),
            Some("arr"),
            &ScrapeSettings::disabled(),
        )
        .expect("构建首页");
        assert_eq!(home.recently_added.len(), 1);
        assert_eq!(home.recently_added[0].title, "Arrival");
        assert_eq!(
            home.hero.as_ref().map(|hero| hero.title.as_str()),
            Some("Arrival")
        );
    }

    /// 查询词首尾的空白必须对所有标题过滤同等生效。
    ///
    /// 修复前：`apply_home_search` / `retain_matching` 直接 `fold(term)`，输入
    /// `"沙丘 "`（末尾空格——中文输入法选词、遥控器手滑都很容易带出来）折出的
    /// needle 是 `"沙丘 "`，`"沙丘".contains("沙丘 ")` 为假，首页和媒体库一张卡
    /// 都不剩；搜索页因为 `Database::search_scan` 里是 `fold(term.trim())` 照样能搜到。
    /// 现在三条路径都走 `nova_core::fold_query`。
    #[test]
    fn title_filters_trim_the_query_like_local_search() {
        let db = Database::open_in_memory().expect("内存库");
        let server = server("srv-1");
        db.upsert_server(&server.info, 1).expect("写服务器");
        let with_lib = |id: &str, title: &str| {
            let mut entry = item(id, title, MediaKind::Movie, Duration::ZERO, Some(6000));
            entry.parent_id = Some(ItemId::new("lib-a"));
            entry
        };
        db.upsert_items(
            &server.info.id,
            &[with_lib("a", "沙丘"), with_lib("b", "降临")],
            1,
        )
        .expect("写条目");

        let term = "沙丘 ";
        let tabs = vec![LibraryTab::new("lib-a", "A 库")];
        let home = home_view(
            &db,
            &server.info.id,
            &UserPreferences::default(),
            &Status::NoServer,
            tabs.clone(),
            Some(term),
            &ScrapeSettings::disabled(),
        )
        .expect("构建首页");
        let recent: Vec<&str> = home
            .recently_added
            .iter()
            .map(|card| card.item_id.as_str())
            .collect();
        assert_eq!(recent, ["a"], "首页的「最近添加」要忽略尾随空格");
        let rows: Vec<&str> = home.library_rows[0]
            .items
            .iter()
            .map(|card| card.item_id.as_str())
            .collect();
        assert_eq!(rows, ["a"], "首页的库行同一条口径");
        assert_eq!(
            home.hero.as_ref().map(|hero| hero.item_id.as_str()),
            Some("a")
        );

        let library = library_view(
            &db,
            &server.info.id,
            &LibraryTab::new("lib-a", "A 库"),
            tabs,
            Some(term),
            LibrarySort::default(),
            &ScrapeSettings::disabled(),
        )
        .expect("构建媒体库页");
        let cards: Vec<&str> = library
            .cards
            .iter()
            .map(|card| card.item_id.as_str())
            .collect();
        assert_eq!(cards, ["a"], "媒体库页的过滤也要忽略尾随空格");

        // 搜索页本来就会 trim：三条路径现在给出同一个结果。
        let search = search_view(
            &db,
            &server.info.id,
            term,
            SEARCH_LIMIT,
            &ScrapeSettings::disabled(),
        )
        .expect("本地搜索");
        let hits: Vec<&str> = search
            .cards
            .iter()
            .map(|card| card.item_id.as_str())
            .collect();
        assert_eq!(hits, ["a"], "搜索页与首页 / 媒体库同一口径");
    }

    #[test]
    fn detail_and_player_use_real_item_data() {
        let db = Database::open_in_memory().expect("内存库");
        let server = server("srv-1");
        db.upsert_server(&server.info, 1).expect("写服务器");
        let movie = item(
            "a",
            "沙丘",
            MediaKind::Movie,
            Duration::from_secs(754),
            Some(8280),
        );
        db.upsert_items(&server.info.id, &[movie], 1)
            .expect("写条目");

        let detail = detail_view(&db, &server.info.id, "a", &ScrapeSettings::disabled())
            .expect("读缓存")
            .expect("条目存在");
        assert_eq!(detail.title, "沙丘");
        assert_eq!(detail.play_label, "从 12:34 继续");
        assert_eq!(detail.meta_line, "2024 · 2 小时 18 分 · 科幻");

        let player = player_view(&db, &server.info.id, "a")
            .expect("读缓存")
            .expect("条目存在");
        assert_eq!(player.title, "沙丘");
        assert_eq!(player.engine_line.as_deref(), Some(PLAYER_STATUS));
        assert_eq!(player.position, Duration::from_secs(754));
        assert_eq!(player.duration, Some(Duration::from_secs(8280)));
    }

    /// R9-A2：播放入口只按条目类型判断，不看片源——剧集 / 季（片源挂在单集上，走选集面板）
    /// 没有播放入口；电影与单集可以直接播（电影离线时片源可能为空，但联网后能播）。
    #[test]
    fn detail_playable_follows_item_kind_not_source_count() {
        let db = Database::open_in_memory().expect("内存库");
        let server = server("srv-kind");
        db.upsert_server(&server.info, 1).expect("写服务器");
        let movie = item("m", "沙丘", MediaKind::Movie, Duration::ZERO, Some(8280));
        let series = item("s", "X局密档", MediaKind::Series, Duration::ZERO, None);
        let season = item(
            "s1",
            "X局密档 第一季",
            MediaKind::Season,
            Duration::ZERO,
            None,
        );
        let episode = item(
            "e1",
            "X局密档 S01E01",
            MediaKind::Episode,
            Duration::ZERO,
            None,
        );
        db.upsert_items(&server.info.id, &[movie, series, season, episode], 1)
            .expect("写条目");

        let movie_detail = detail_view(&db, &server.info.id, "m", &ScrapeSettings::disabled())
            .expect("读详情")
            .expect("条目存在");
        assert!(movie_detail.sources.is_empty(), "本用例的电影没有片源");
        assert!(
            movie_detail.playable,
            "电影即使暂时没有片源也要保留播放入口"
        );
        assert_eq!(
            movie_detail.play_target.as_deref(),
            Some("m"),
            "电影的起播条目是自身（S4 前后行为不变）"
        );
        assert_eq!(movie_detail.play_label, "播放");

        let series_detail = detail_view(&db, &server.info.id, "s", &ScrapeSettings::disabled())
            .expect("读详情")
            .expect("条目存在");
        assert!(!series_detail.playable, "还没填选集时剧集没有播放入口");
        assert_eq!(series_detail.play_target, None);

        let season_detail = detail_view(&db, &server.info.id, "s1", &ScrapeSettings::disabled())
            .expect("读详情")
            .expect("条目存在");
        assert!(
            !season_detail.playable,
            "季也是容器（片源挂在单集上），不该有播放入口"
        );

        let episode_detail = detail_view(&db, &server.info.id, "e1", &ScrapeSettings::disabled())
            .expect("读详情")
            .expect("条目存在");
        assert!(episode_detail.playable, "单集可以直接播");
        assert_eq!(
            episode_detail.play_target.as_deref(),
            Some("e1"),
            "单集的起播条目是自身"
        );
    }

    /// 选集数据 → 详情视图模型：季标签 / 集号 / 时长 / 进度 / 缩略图键。
    ///
    /// 新功能测试（S2）：`DetailView.seasons/episodes` 之前不存在。
    #[test]
    fn series_episodes_map_into_detail_rows() {
        let mut first = item(
            "s1-1-1",
            "",
            MediaKind::Episode,
            Duration::from_secs(45),
            Some(100),
        );
        first.index_number = Some(1);
        first.overview = Some("第一集简介".to_owned());
        let mut second = item(
            "s1-1-2",
            "暗流",
            MediaKind::Episode,
            Duration::ZERO,
            Some(2700),
        );
        // 服务端没给集号：用列表下标 + 1（这里故意排在第二位）。
        second.index_number = None;
        let third = item(
            "s1-1-3",
            "收网",
            MediaKind::Episode,
            Duration::from_secs(10),
            Some(100),
        );

        let series = SeriesEpisodes {
            seasons: vec![
                SeasonSummary {
                    item_id: "s1-1".to_owned(),
                    index_number: Some(1),
                    title: "第一季".to_owned(),
                    episode_count: 3,
                },
                SeasonSummary {
                    item_id: "s1-2".to_owned(),
                    index_number: Some(2),
                    title: "第二季".to_owned(),
                    episode_count: 5,
                },
                // 特别篇排在最后（`season_order` 的约定）。
                SeasonSummary {
                    item_id: "s1-0".to_owned(),
                    index_number: Some(0),
                    title: "特别篇".to_owned(),
                    episode_count: 1,
                },
            ],
            selected: Some("s1-2".to_owned()),
            selected_index: Some(2),
            episodes: vec![first, second, third],
        };

        let mut view = DetailView::new("s1", "X局密档");
        view.playable = false;
        let hero = local_hero(&series, &UserPreferences::default());
        apply_series_to_detail(&mut view, &series, hero.as_ref(), &Overlay::empty());

        assert_eq!(
            view.seasons
                .iter()
                .map(|season| season.label.as_str())
                .collect::<Vec<_>>(),
            ["第 1 季", "第 2 季", "特别篇"],
            "季标签：≥1 用「第 N 季」，0 是「特别篇」，顺序原样保留"
        );
        assert_eq!(view.selected_season, 1, "按季 id 反查选中的下标");
        assert_eq!(view.seasons[1].episode_count, 5);

        assert_eq!(view.episodes.len(), 3);
        assert_eq!(view.episodes[0].number_label, "1");
        assert_eq!(
            view.episodes[0].title, "第 1 集",
            "空标题用集号补一个可读标题"
        );
        assert_eq!(view.episodes[0].duration_label.as_deref(), Some("1 分"));
        assert_eq!(view.episodes[0].overview.as_deref(), Some("第一集简介"));
        assert_eq!(
            view.episodes[0].progress,
            Some(0.45),
            "进度一律用 progress_fraction()"
        );
        assert_eq!(
            view.episodes[1].number_label, "2",
            "没有集号时用列表下标 + 1"
        );
        assert_eq!(
            view.episodes[1].progress, None,
            "没有续播点 / 已播放百分比 = 没有进度"
        );
        assert_eq!(
            view.episodes[0].thumb,
            nova_ui::ImageKey::thumb("s1-1-1"),
            "缩略图键是集自身的 Primary"
        );

        assert!(view.playable, "有集时剧集 hero 的播放按钮要出现");
        assert_eq!(
            view.play_target.as_deref(),
            Some("s1-1-1"),
            "第 1 集有有效续播点（45s），第 3 集的 10s 低于续播阈值"
        );
        // 第 1 集时长只有 100s、续播点 45s：剩余 55s ≤ finished_threshold(90s)，
        // 续播判定视为看完，所以文案是「播放」（阈值与服务端上报同源）。
        assert_eq!(view.play_label, "播放 第2季第1集", "文案用选中季的季号");

        // 同一份 DetailView 复用给电影时必须清空选集，否则会显示上一部剧的集。
        let mut movie = DetailView::new("m1", "沙丘");
        apply_series_to_detail(
            &mut movie,
            &SeriesEpisodes::default(),
            None,
            &Overlay::empty(),
        );
        assert!(movie.seasons.is_empty() && movie.episodes.is_empty());
        assert_eq!(movie.selected_season, 0);
    }

    /// 剧集的 hero 播放目标（S4）：拿不到 NextUp 时只在**默认季**里按
    /// 「续播点 → 第一个未看完 → 第 1 集」挑（本地规则）。
    #[test]
    fn series_play_target_follows_the_next_episode_rules() {
        let prefs = UserPreferences::default();
        let episode = |id: &str, number: u32, resume: u64, played: bool| {
            let mut item = item(
                id,
                "",
                MediaKind::Episode,
                Duration::from_secs(resume),
                Some(2700),
            );
            item.index_number = Some(number);
            item.user_data.played = played;
            item
        };

        // 全新剧集：全部未看、没有续播点 → 第 1 集「播放」。
        let fresh = vec![
            episode("e1", 1, 0, false),
            episode("e2", 2, 0, false),
            episode("e3", 3, 0, false),
        ];
        assert_eq!(
            series_play_target(&fresh, Some(1), &prefs),
            Some(("e1".to_owned(), "播放 第1季第1集".to_owned()))
        );

        // 有续播点 → 「继续」那一集。
        let mut resumed = fresh.clone();
        resumed[1].user_data.resume_position = Duration::from_secs(600);
        assert_eq!(
            series_play_target(&resumed, Some(1), &prefs),
            Some(("e2".to_owned(), "继续 第1季第2集".to_owned()))
        );

        // 多集都有续播点：模型里没有时间戳，退化为「集号最大」的那一集。
        resumed[0].user_data.resume_position = Duration::from_secs(300);
        assert_eq!(
            series_play_target(&resumed, Some(1), &prefs),
            Some(("e2".to_owned(), "继续 第1季第2集".to_owned()))
        );
        resumed[2].user_data.resume_position = Duration::from_secs(900);
        assert_eq!(
            series_play_target(&resumed, Some(1), &prefs),
            Some(("e3".to_owned(), "继续 第1季第3集".to_owned()))
        );

        // 看完一部分：第一个未看完的集。
        let partial = vec![
            episode("e1", 1, 0, true),
            episode("e2", 2, 0, false),
            episode("e3", 3, 0, false),
        ];
        assert_eq!(
            series_play_target(&partial, Some(1), &prefs),
            Some(("e2".to_owned(), "播放 第1季第2集".to_owned()))
        );

        // 全部看完 → 这一季第 1 集。
        let all = vec![episode("e1", 1, 0, true), episode("e2", 2, 0, true)];
        assert_eq!(
            series_play_target(&all, Some(1), &prefs),
            Some(("e1".to_owned(), "播放 第1季第1集".to_owned()))
        );

        // 只有特别篇（季号 0）。
        let specials = vec![episode("sp1", 1, 0, false)];
        assert_eq!(
            series_play_target(&specials, Some(0), &prefs),
            Some(("sp1".to_owned(), "播放 特别篇第1集".to_owned()))
        );

        // 没有集 / 服务端没给季号：前者没有播放入口，后者省掉季部分。
        assert_eq!(series_play_target(&[], Some(1), &prefs), None);
        assert_eq!(
            series_play_target(&fresh, None, &prefs),
            Some(("e1".to_owned(), "播放 第1集".to_owned()))
        );
    }

    /// 剧集详情填上选集后，`playable` / `play_target` / `play_label` 一起就位；
    /// 没有集（离线且没缓存 / 拉取失败）时下架按钮。
    #[test]
    fn series_detail_play_button_follows_the_loaded_episodes() {
        let prefs = UserPreferences::default();
        let mut episode = item(
            "e1",
            "第 1 集",
            MediaKind::Episode,
            Duration::from_secs(600),
            Some(2700),
        );
        episode.index_number = Some(1);
        let series = SeriesEpisodes {
            seasons: vec![SeasonSummary {
                item_id: "s1-1".to_owned(),
                index_number: Some(1),
                title: "第一季".to_owned(),
                episode_count: 1,
            }],
            selected: Some("s1-1".to_owned()),
            selected_index: Some(1),
            episodes: vec![episode],
        };
        let mut view = DetailView::new("s1", "剧集");
        view.playable = false;
        let hero = local_hero(&series, &prefs);
        apply_series_to_detail(&mut view, &series, hero.as_ref(), &Overlay::empty());
        assert!(view.playable, "有可播的单集时剧集 hero 要有播放入口");
        assert_eq!(view.play_target.as_deref(), Some("e1"));
        assert_eq!(view.play_label, "继续 第1季第1集");

        let mut empty = DetailView::new("s1", "剧集");
        empty.playable = true;
        apply_series_to_detail(
            &mut empty,
            &SeriesEpisodes::default(),
            None,
            &Overlay::empty(),
        );
        assert!(!empty.playable, "没有集时不能留一个会落到错误卡的按钮");
        assert_eq!(empty.play_target, None);
        assert_eq!(empty.play_label, "播放");
    }

    /// 首页 hero 主推是剧集：缓存里有这一季的集时，「▶ 播放」指向下一集；
    /// 缓存里没有集时保持不显示（首页不联网拉选集）。
    ///
    /// 入口是 `Local::home`（带 `(剧集 id, 条目代次)` 缓存），不是 `home_view`：
    /// 首页每次搜索输入 / 切标签都会重建，hero 目标不能每次都重查季 / 集。
    #[test]
    fn series_home_hero_plays_the_next_cached_episode() {
        use crate::env::{CredentialMode, Env};

        let dir = tempfile::tempdir().expect("临时目录");
        let server = server("srv-hero-series");
        {
            let db = Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&server.info, 1).expect("写服务器");
            db.upsert_items(
                &server.info.id,
                &[item("h", "主推剧", MediaKind::Series, Duration::ZERO, None)],
                1,
            )
            .expect("写条目");
        }
        let env = Env {
            data_dir: dir.path().to_path_buf(),
            credentials: CredentialMode::Memory,
        };
        let local = crate::local::Local::open_with(&env, None, None).expect("打开状态目录");

        // 还没有缓存任何一季的集：保持不显示按钮。
        let home = local.home(None).expect("构建首页");
        assert!(!home.hero_playable());
        assert_eq!(
            home.hero.as_ref().and_then(|hero| hero.play_target.clone()),
            None
        );

        let mut season = item("h-1", "第一季", MediaKind::Season, Duration::ZERO, None);
        season.index_number = Some(1);
        season.child_count = Some(2);
        season.parent_id = Some(ItemId::new("h"));
        let mut first = item("h-1-1", "", MediaKind::Episode, Duration::ZERO, Some(2700));
        first.index_number = Some(1);
        first.parent_id = Some(ItemId::new("h-1"));
        let mut second = item("h-1-2", "", MediaKind::Episode, Duration::ZERO, Some(2700));
        second.index_number = Some(2);
        second.parent_id = Some(ItemId::new("h-1"));
        local
            .db
            .upsert_items(&server.info.id, &[season, first, second], 1)
            .expect("写季 / 集");

        // 写条目推进了内容代次 → hero 目标重算一次。
        let home = local.home(None).expect("构建首页");
        let hero = home.hero.as_ref().expect("hero");
        assert!(home.hero_playable(), "缓存里有集时剧集 hero 要有播放入口");
        assert_eq!(hero.play_target.as_deref(), Some("h-1-1"));
        assert_eq!(hero.play_label.as_deref(), Some("播放 第1季第1集"));
    }

    /// 卡片的 `playable` 跟着条目类型走（首页 hero 靠它决定要不要给播放入口）。
    #[test]
    fn card_playable_follows_item_kind() {
        for (kind, playable) in [
            (MediaKind::Movie, true),
            (MediaKind::Episode, true),
            (MediaKind::Series, false),
            (MediaKind::Season, false),
        ] {
            let card = card_view(
                &item("i", "条目", kind, Duration::ZERO, Some(6000)),
                &Overlay::empty(),
            );
            assert_eq!(card.playable, playable, "kind = {kind:?}");
            assert_eq!(
                card.play_target.is_some(),
                playable,
                "可播卡片的起播条目是自身（剧集 hero 的下一集由 home_view 补）"
            );
        }
    }

    /// 首页 hero 取「继续观看 / 最近添加」的第一条：主推是剧集、缓存里又没有这一季
    /// 的集时 `hero_playable()` 必须是 false（界面上没有「▶ 播放」），电影仍是 true。
    /// 有缓存集的正例见 `series_home_hero_plays_the_next_cached_episode`。
    #[test]
    fn home_hero_playable_follows_the_hero_item_kind() {
        for (kind, playable) in [(MediaKind::Movie, true), (MediaKind::Series, false)] {
            let db = Database::open_in_memory().expect("内存库");
            let server = server("srv-hero");
            db.upsert_server(&server.info, 1).expect("写服务器");
            db.upsert_items(
                &server.info.id,
                &[item("h", "主推条目", kind, Duration::ZERO, Some(6000))],
                1,
            )
            .expect("写条目");

            let home = home_view(
                &db,
                &server.info.id,
                &UserPreferences::default(),
                &Status::NoServer,
                Vec::new(),
                None,
                &ScrapeSettings::disabled(),
            )
            .expect("构建首页");
            assert_eq!(
                home.hero.as_ref().map(|hero| hero.item_id.as_str()),
                Some("h"),
                "hero 应取到唯一一条内容"
            );
            assert_eq!(home.hero_playable(), playable, "hero kind = {kind:?}");
        }
    }

    /// 播放页初始位置与详情页文案必须读同一份偏好（都是 `db.preferences()`）：
    /// 以前详情读 DB、播放页直接用原始 `resume_position`，改高
    /// `resume_min_position` 后会出现“详情写播放、播放页却停在 12:34”。
    #[test]
    fn player_position_uses_the_same_preferences_as_the_detail_label() {
        let db = Database::open_in_memory().expect("内存库");
        let server = server("srv-prefs");
        db.upsert_server(&server.info, 1).expect("写服务器");
        let movie = item(
            "a",
            "沙丘",
            MediaKind::Movie,
            Duration::from_secs(754),
            Some(8280),
        );
        db.upsert_items(&server.info.id, &[movie], 1)
            .expect("写条目");

        // 运行中改高续播阈值：754s 不再算有效进度。
        let prefs = UserPreferences {
            resume_min_position: Duration::from_secs(800),
            ..UserPreferences::default()
        };
        db.set_preferences(&prefs).expect("写偏好");

        let detail = detail_view(&db, &server.info.id, "a", &ScrapeSettings::disabled())
            .expect("读详情")
            .expect("条目存在");
        assert_eq!(detail.play_label, "播放");
        let player = player_view(&db, &server.info.id, "a")
            .expect("读播放页")
            .expect("条目存在");
        assert_eq!(
            player.position,
            Duration::ZERO,
            "播放页初始位置必须与详情文案同源（同一份数据库偏好）"
        );
    }

    /// 偏好行损坏（JSON 解析失败）时，播放页不能整页失败：`player_view` 退回默认偏好，
    /// 标题与时长照常。以前 `db.preferences()?` 会把错误一路抛给上层，播放外壳变成错误页。
    ///
    /// 损坏的行不好在测试里直接造（`Database` 只暴露编码后的写入），所以走 `player_view`
    /// 自己那条实现（[`player_view_with_reader`]）注一个会失败的读函数：之后的路径
    /// （条目查找 → 标题 / 时长 / 续播位置）与真实调用完全相同。
    #[test]
    fn player_view_still_shows_title_and_duration_when_preferences_fail() {
        let db = Database::open_in_memory().expect("内存库");
        let server = server("srv-prefs-broken");
        db.upsert_server(&server.info, 1).expect("写服务器");
        let movie = item(
            "a",
            "沙丘",
            MediaKind::Movie,
            Duration::from_secs(754),
            Some(8280),
        );
        db.upsert_items(&server.info.id, &[movie], 1)
            .expect("写条目");

        let player = player_view_with_reader(&db, &server.info.id, "a", || {
            Err(nova_storage::StorageError::CorruptPayload {
                table: "preferences",
                key: "preferences".to_owned(),
                source: serde_json::from_str::<serde_json::Value>("{").expect_err("坏 JSON"),
            })
        })
        .expect("偏好坏了也不能让播放页报错")
        .expect("条目存在");
        assert_eq!(player.title, "沙丘", "标题照常上屏");
        assert_eq!(
            player.duration,
            Some(Duration::from_secs(8280)),
            "时长照常上屏"
        );
        assert_eq!(
            player.position,
            Duration::from_secs(754),
            "退回默认偏好后按原续播点继续（754s 高于默认阈值 30s）"
        );
    }

    #[test]
    fn search_keeps_only_movies_and_series() {
        let items = vec![
            item(
                "mv",
                "沙丘",
                MediaKind::Movie,
                Duration::from_secs(0),
                Some(6000),
            ),
            item(
                "sr",
                "沙丘：预言",
                MediaKind::Series,
                Duration::from_secs(0),
                None,
            ),
            // 集 / 季是播放层级，不能出现在"找片"结果里。
            item(
                "ep",
                "沙丘 第 1 集",
                MediaKind::Episode,
                Duration::from_secs(0),
                None,
            ),
            item(
                "se",
                "沙丘 第 1 季",
                MediaKind::Season,
                Duration::from_secs(0),
                None,
            ),
        ];
        let view = search_view_from_items("沙丘", &items, &Overlay::empty());
        assert_eq!(view.state, nova_ui::SearchState::Ready);
        assert_eq!(view.total, 2, "命中数只算电影 / 剧集");
        let ids: Vec<&str> = view
            .cards
            .iter()
            .map(|card| card.item_id.as_str())
            .collect();
        assert_eq!(ids, vec!["mv", "sr"]);
        // 卡片映射与首页/媒体库共用 `card_view`：副标题同样带年份/类型。
        assert_eq!(view.cards[0].subtitle.as_deref(), Some("2024 · 科幻"));
    }

    #[test]
    fn search_without_hits_is_empty_not_error() {
        let view = search_view_from_items("没有这部片", &[], &Overlay::empty());
        assert_eq!(view.state, nova_ui::SearchState::Empty);
        assert_eq!(view.total, 0);
        assert!(view.is_empty());
    }

    /// 本地搜索结果被 `limit` 截断时，`total` 仍是真实命中数（R6-10）。
    ///
    /// 修复前：`search_view_from_items` 的 `total` = 本页卡片数，界面会把
    /// “共 60 部”当成真实总数，用户不知道后面还有。
    #[test]
    fn cached_search_total_is_not_truncated_by_the_limit() {
        let db = Database::open_in_memory().expect("内存库");
        let server = server("srv-1");
        db.upsert_server(&server.info, 1).expect("写服务器");
        let movies: Vec<MediaItem> = (1..=7)
            .map(|index| {
                movie_with(
                    &format!("m{index}"),
                    &format!("沙丘 {index}"),
                    &format!("沙丘 {index}"),
                    Some(2021),
                )
            })
            .collect();
        db.upsert_items(&server.info.id, &movies, 1)
            .expect("写条目");

        let limited = search_view(&db, &server.info.id, "沙丘", 2, &ScrapeSettings::disabled())
            .expect("本地搜索");
        assert_eq!(limited.cards.len(), 2, "本页只给 limit 条");
        assert_eq!(limited.total, 7, "总数不能被 limit 截成 2");

        // 没触发截断时总数就是卡片数（不多跑一次计数）。
        let full = search_view(
            &db,
            &server.info.id,
            "沙丘",
            SEARCH_LIMIT,
            &ScrapeSettings::disabled(),
        )
        .expect("本地搜索");
        assert_eq!(full.cards.len(), 7);
        assert_eq!(full.total, 7);
    }

    #[test]
    fn cached_search_matches_titles_and_skips_episodes() {
        let db = Database::open_in_memory().expect("内存库");
        let server = server("srv-1");
        db.upsert_server(&server.info, 1).expect("写服务器");
        db.upsert_items(
            &server.info.id,
            &[
                item(
                    "a",
                    "Dune",
                    MediaKind::Movie,
                    Duration::from_secs(0),
                    Some(6000),
                ),
                item(
                    "b",
                    "Arrival",
                    MediaKind::Movie,
                    Duration::from_secs(0),
                    Some(6000),
                ),
                item(
                    "c",
                    "Dune Prophecy",
                    MediaKind::Series,
                    Duration::from_secs(0),
                    None,
                ),
                item(
                    "d",
                    "Dune 第 1 集",
                    MediaKind::Episode,
                    Duration::from_secs(0),
                    None,
                ),
            ],
            1,
        )
        .expect("写条目");

        let view = search_view(
            &db,
            &server.info.id,
            "dune",
            SEARCH_LIMIT,
            &ScrapeSettings::disabled(),
        )
        .expect("本地搜索");
        assert_eq!(view.state, nova_ui::SearchState::Ready);
        let ids: Vec<&str> = view
            .cards
            .iter()
            .map(|card| card.item_id.as_str())
            .collect();
        assert_eq!(ids, vec!["a", "c"], "大小写不敏感，且不含集");

        // limit 生效；`total` 仍是真实命中数（2 条命中，不是本页的 1 条）。
        let limited = search_view(&db, &server.info.id, "dune", 1, &ScrapeSettings::disabled())
            .expect("本地搜索");
        assert_eq!(limited.cards.len(), 1);
        assert_eq!(limited.total, 2);

        // 没有命中 → Empty（不是 Error）。
        let none = search_view(
            &db,
            &server.info.id,
            "zzz",
            SEARCH_LIMIT,
            &ScrapeSettings::disabled(),
        )
        .expect("本地搜索");
        assert_eq!(none.state, nova_ui::SearchState::Empty);
    }

    /// 列表刷新把库归属写进电影 / 剧集之后（`parent_id` = 库 id），本地搜索
    /// 再按“顶层行”（`parent_id IS NULL`）取条目就基本一条都搜不到。
    ///
    /// 修复前：`children(server, None)` 只返回顶层行，这个用例的条目全都挂在库 /
    /// 剧集下，`search_view` 命中 0 条。修复后按类型跨库做 SQL 标题匹配。
    #[test]
    fn cached_search_finds_library_owned_movies_and_series() {
        let db = Database::open_in_memory().expect("内存库");
        let server = server("srv-1");
        db.upsert_server(&server.info, 1).expect("写服务器");
        let mut movie = movie_with("m1", "沙丘", "沙丘", Some(2021));
        movie.parent_id = Some(ItemId::new("lib-movies"));
        let mut series = item("s1", "沙丘：预言", MediaKind::Series, Duration::ZERO, None);
        series.parent_id = Some(ItemId::new("lib-series"));
        let mut season = item(
            "se1",
            "沙丘 第 1 季",
            MediaKind::Season,
            Duration::ZERO,
            None,
        );
        season.parent_id = Some(ItemId::new("s1"));
        let mut episode = item(
            "e1",
            "沙丘 第 1 集",
            MediaKind::Episode,
            Duration::ZERO,
            None,
        );
        episode.parent_id = Some(ItemId::new("se1"));
        db.upsert_items(&server.info.id, &[movie, series, season, episode], 1)
            .expect("写条目");

        let view = search_view(
            &db,
            &server.info.id,
            "沙丘",
            SEARCH_LIMIT,
            &ScrapeSettings::disabled(),
        )
        .expect("本地搜索");
        assert_eq!(view.state, nova_ui::SearchState::Ready);
        let ids: Vec<&str> = view
            .cards
            .iter()
            .map(|card| card.item_id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec!["m1", "s1"],
            "库归属的电影 / 剧集都要搜到，季 / 集不要"
        );

        // limit 在 SQL / 迭代上生效（不是先全取再截断）；`total` 仍是真实命中数。
        let limited = search_view(&db, &server.info.id, "沙丘", 1, &ScrapeSettings::disabled())
            .expect("本地搜索");
        assert_eq!(limited.cards.len(), 1);
        assert_eq!(limited.total, 2);
        assert_eq!(limited.cards[0].item_id, "m1");

        let none = search_view(
            &db,
            &server.info.id,
            "不存在的片",
            SEARCH_LIMIT,
            &ScrapeSettings::disabled(),
        )
        .expect("本地搜索");
        assert_eq!(none.state, nova_ui::SearchState::Empty);
    }

    /// `%` / `_` 是 SQL `LIKE` 的通配符，必须按字面量匹配（转义）：
    /// 搜 `%` 不能把所有电影都匹配出来，搜 `_` 不能匹配任意单字符。
    #[test]
    fn cached_search_treats_like_wildcards_as_literals() {
        let db = Database::open_in_memory().expect("内存库");
        let server = server("srv-1");
        db.upsert_server(&server.info, 1).expect("写服务器");
        let with = |id: &str, title: &str, parent: &str| {
            let mut item = movie_with(id, title, title, Some(2020));
            item.parent_id = Some(ItemId::new(parent));
            item
        };
        db.upsert_items(
            &server.info.id,
            &[
                with("pct", "100% 纯爱", "lib-a"),
                with("under", "A_B 计划", "lib-a"),
                with("plain", "普通片", "lib-a"),
            ],
            1,
        )
        .expect("写条目");

        let percent = search_view(
            &db,
            &server.info.id,
            "%",
            SEARCH_LIMIT,
            &ScrapeSettings::disabled(),
        )
        .expect("本地搜索");
        let ids: Vec<&str> = percent
            .cards
            .iter()
            .map(|card| card.item_id.as_str())
            .collect();
        assert_eq!(ids, vec!["pct"], "`%` 只能匹配标题里真的含 % 的条目");

        // 全角 `％` 归一化后就是 `%`，必须同样按字面量处理（不能匹配全表）。
        let full_width = search_view(
            &db,
            &server.info.id,
            "％",
            SEARCH_LIMIT,
            &ScrapeSettings::disabled(),
        )
        .expect("本地搜索");
        let ids: Vec<&str> = full_width
            .cards
            .iter()
            .map(|card| card.item_id.as_str())
            .collect();
        assert_eq!(ids, vec!["pct"], "全角百分号也只能字面量命中");
        assert_eq!(full_width.total, 1, "计数不能把整张表算进去");

        let underscore = search_view(
            &db,
            &server.info.id,
            "_",
            SEARCH_LIMIT,
            &ScrapeSettings::disabled(),
        )
        .expect("本地搜索");
        let ids: Vec<&str> = underscore
            .cards
            .iter()
            .map(|card| card.item_id.as_str())
            .collect();
        assert_eq!(ids, vec!["under"], "`_` 不能匹配任意单字符");
    }

    /// 本地搜索的 SQL 预筛也要折非 ASCII 大小写与全角字母（与首页过滤同一口径）。
    ///
    /// 修复前：`search_view("amélie")` 与 `search_view("abc")` 都是 0 条
    /// （SQLite 的 `LIKE` 只折 ASCII，全角字母根本不等于半角）。
    #[test]
    fn cached_search_folds_accented_and_full_width_titles() {
        let db = Database::open_in_memory().expect("内存库");
        let server = server("srv-1");
        db.upsert_server(&server.info, 1).expect("写服务器");
        let mut accented = item(
            "a",
            "AMÉLIE",
            MediaKind::Movie,
            Duration::from_secs(0),
            Some(6000),
        );
        accented.parent_id = Some(ItemId::new("lib-movies"));
        let mut wide = item(
            "w",
            "ＡＢＣ 全角",
            MediaKind::Movie,
            Duration::from_secs(0),
            Some(6000),
        );
        wide.parent_id = Some(ItemId::new("lib-movies"));
        db.upsert_items(&server.info.id, &[accented, wide], 1)
            .expect("写条目");

        let found = |term: &str| -> Vec<String> {
            let view = search_view(
                &db,
                &server.info.id,
                term,
                SEARCH_LIMIT,
                &ScrapeSettings::disabled(),
            )
            .expect("本地搜索");
            view.cards
                .iter()
                .map(|card| card.item_id.as_str().to_owned())
                .collect()
        };

        assert_eq!(found("amélie"), vec!["a"], "小写重音词命中大写重音标题");
        assert_eq!(found("É"), vec!["a"], "单个大写重音字符也要命中");
        assert_eq!(found("abc"), vec!["w"], "全角标题能被半角查询搜到");
    }

    /// 首页 / 媒体库的标题过滤（`matches`）与本地搜索必须同一口径：
    /// needle 先经 `nova_core::fold` 归一化再传进来。
    #[test]
    fn title_match_uses_the_same_fold_as_local_search() {
        assert!(matches("AMÉLIE", &nova_core::fold("amélie")));
        assert!(matches("ＡＢＣ", &nova_core::fold("abc")));
        assert!(matches("沙丘", &nova_core::fold("沙丘")));
        assert!(!matches("沙丘", &nova_core::fold("沙丘 2")));
    }

    #[test]
    fn missing_item_is_not_an_error() {
        let db = Database::open_in_memory().expect("内存库");
        let id = ServerId::new("srv-x");
        assert!(
            detail_view(&db, &id, "nope", &ScrapeSettings::disabled())
                .expect("读缓存")
                .is_none()
        );
        assert!(player_view(&db, &id, "nope").expect("读缓存").is_none());
    }

    /// 剧集层级的一批条目：`seasons` 是季号列表（`None` = 服务端没给季号），
    /// 每季固定两集（`episodes` 里的 id 形如 `<season>-e1`）。
    fn series_tree(series_id: &str, seasons: &[Option<u32>]) -> Vec<MediaItem> {
        let mut items = Vec::new();
        let mut series = item(
            series_id,
            "X局密档",
            MediaKind::Series,
            Duration::ZERO,
            None,
        );
        series.parent_id = Some(ItemId::new("lib-tv"));
        items.push(series);
        for index in seasons {
            let season_id = match index {
                Some(number) => format!("{series_id}-{number}"),
                None => format!("{series_id}-none"),
            };
            let mut season = item(
                &season_id,
                &format!("第 {index:?} 季"),
                MediaKind::Season,
                Duration::ZERO,
                None,
            );
            season.parent_id = Some(ItemId::new(series_id));
            season.index_number = *index;
            season.child_count = Some(2);
            items.push(season);
            for number in 1..=2u32 {
                let episode_id = format!("{season_id}-e{number}");
                let mut episode = item(
                    &episode_id,
                    &format!("第 {number} 集"),
                    MediaKind::Episode,
                    Duration::ZERO,
                    None,
                );
                episode.parent_id = Some(ItemId::new(&season_id));
                episode.index_number = Some(number);
                items.push(episode);
            }
        }
        items
    }

    fn series_db(series_id: &str, seasons: &[Option<u32>]) -> (Database, StoredServer) {
        let db = Database::open_in_memory().expect("内存库");
        let server = server("srv-1");
        db.upsert_server(&server.info, 1).expect("写服务器");
        db.upsert_items(&server.info.id, &series_tree(series_id, seasons), 1)
            .expect("写条目");
        (db, server)
    }

    /// 默认季：第一个季号 > 0 的季；没有的话取第一季（全看完也不跳季）。
    ///
    /// 三种真机形态：季号从 0 开始（有特别篇）、只有特别篇、只有一季。
    #[test]
    fn default_season_skips_specials_and_follows_the_documented_rule() {
        let specials = |numbers: &[Option<u32>]| -> Vec<MediaItem> {
            series_tree("s1", numbers)
                .into_iter()
                .filter(|item| item.kind == MediaKind::Season)
                .collect()
        };

        // 季号从 0 开始：特别篇（0）不默认选中，选第一季（1）。
        let seasons = specials(&[Some(0), Some(1), Some(2)]);
        assert_eq!(
            default_season(&seasons).and_then(|season| season.index_number),
            Some(1)
        );

        // 只有特别篇：它是唯一的选择（不能返回 None 让面板空着）。
        let seasons = specials(&[Some(0)]);
        assert_eq!(
            default_season(&seasons).and_then(|season| season.index_number),
            Some(0)
        );

        // 只有一季：就是它。
        let seasons = specials(&[Some(3)]);
        assert_eq!(
            default_season(&seasons).and_then(|season| season.index_number),
            Some(3)
        );

        // 服务端没给季号：按 SQL 的顺序取第一条（季号缺失排在有季号的后面，但
        // 这里只有一条）。
        let seasons = specials(&[None]);
        assert_eq!(
            default_season(&seasons).map(|season| season.title.as_str()),
            Some("第 None 季")
        );

        // 一季都没有：None。
        assert!(default_season(&[]).is_none());
    }

    /// 列表顺序：特别篇（季号 0）排最后；默认季是第一季，集按集号升序。
    #[test]
    fn series_episodes_puts_specials_last_and_selects_the_first_real_season() {
        let (db, server) = series_db("s1", &[Some(0), Some(1), Some(2)]);
        let series = series_episodes(&db, &server.info.id, "s1")
            .expect("读选集")
            .expect("是剧集");
        let indexes: Vec<Option<u32>> = series.seasons.iter().map(|s| s.index_number).collect();
        assert_eq!(indexes, [Some(1), Some(2), Some(0)], "特别篇要排最后");
        assert_eq!(series.selected.as_deref(), Some("s1-1"));
        assert_eq!(series.selected_index, Some(1));
        assert_eq!(
            series
                .episodes
                .iter()
                .map(|episode| episode.id.as_str())
                .collect::<Vec<_>>(),
            ["s1-1-e1", "s1-1-e2"]
        );
        assert_eq!(
            series
                .seasons
                .iter()
                .map(|season| season.episode_count)
                .collect::<Vec<_>>(),
            [2, 2, 2],
            "集数优先用服务端 ChildCount"
        );
    }

    /// 切季：显式指定的季成为选中季，集换成它的；指定的季不在缓存里时退回默认季。
    #[test]
    fn series_episodes_selected_switches_the_episode_list() {
        let (db, server) = series_db("s1", &[Some(0), Some(1)]);
        let series =
            series_episodes_selected(&db, &server.info.id, "s1", Some(&ItemId::new("s1-0")))
                .expect("读选集")
                .expect("是剧集");
        assert_eq!(series.selected.as_deref(), Some("s1-0"));
        assert_eq!(series.selected_index, Some(0));
        assert_eq!(
            series
                .episodes
                .iter()
                .map(|episode| episode.id.as_str())
                .collect::<Vec<_>>(),
            ["s1-0-e1", "s1-0-e2"]
        );

        // 指定的季不存在（服务端删了 / 缓存过期）：退回默认季，不返回空列表。
        let fallback =
            series_episodes_selected(&db, &server.info.id, "s1", Some(&ItemId::new("s1-9")))
                .expect("读选集")
                .expect("是剧集");
        assert_eq!(fallback.selected.as_deref(), Some("s1-1"));
    }

    /// 非剧集条目没有选集数据：电影返回 `None`（调试输出里的季 / 集保持空）。
    #[test]
    fn series_episodes_is_none_for_movies() {
        let db = Database::open_in_memory().expect("内存库");
        let server = server("srv-1");
        db.upsert_server(&server.info, 1).expect("写服务器");
        db.upsert_items(
            &server.info.id,
            &[item("m1", "沙丘", MediaKind::Movie, Duration::ZERO, None)],
            1,
        )
        .expect("写条目");
        assert!(
            series_episodes(&db, &server.info.id, "m1")
                .expect("读选集")
                .is_none()
        );
        assert!(
            series_episodes(&db, &server.info.id, "nope")
                .expect("读选集")
                .is_none()
        );
    }

    /// 季没有服务端 `ChildCount` 时，集数退回缓存里的统计（一次分组查询，不是每季一查）。
    #[test]
    fn season_episode_count_falls_back_to_cached_children() {
        let (db, server) = series_db("s1", &[Some(1)]);
        // 把季的 `child_count` 抹掉（模拟服务端没给）。
        let mut season = item("s1-1", "第 1 季", MediaKind::Season, Duration::ZERO, None);
        season.parent_id = Some(ItemId::new("s1"));
        season.index_number = Some(1);
        season.child_count = None;
        db.upsert_items(&server.info.id, &[season], 1)
            .expect("写季");

        let series = series_episodes(&db, &server.info.id, "s1")
            .expect("读选集")
            .expect("是剧集");
        assert_eq!(
            series.seasons[0].episode_count, 2,
            "缺 ChildCount 时按缓存里的集数显示"
        );
    }

    /// S4b：hero 优先用服务端 NextUp——**跨季**也给得出来（第 1 季全部看完时返回
    /// 第 2 季第 1 集），这是本地规则做不到的（它只看默认季）。
    #[test]
    fn hero_play_uses_next_up_across_seasons() {
        let prefs = UserPreferences::default();
        // 默认季（第 1 季）两集都已看完：本地规则会给「第1季第1集」。
        let mut first = item("s1-1-1", "", MediaKind::Episode, Duration::ZERO, Some(2700));
        first.index_number = Some(1);
        first.user_data.played = true;
        let mut second = item("s1-1-2", "", MediaKind::Episode, Duration::ZERO, Some(2700));
        second.index_number = Some(2);
        second.user_data.played = true;
        let episodes = vec![first, second];

        // 服务端 NextUp：第 2 季第 1 集，没有续播点。
        let mut next = item("s1-2-1", "", MediaKind::Episode, Duration::ZERO, Some(2700));
        next.index_number = Some(1);
        next.parent_index_number = Some(2);
        let next_up = NextUpEpisode {
            item: Box::new(next),
            season_number: Some(2),
        };

        let hero = hero_play(Some(&next_up), &episodes, Some(1), &prefs).expect("hero");
        assert_eq!(hero.target, "s1-2-1", "跨季：第 1 季看完 → 第 2 季第 1 集");
        assert_eq!(hero.label, "播放 第2季第1集");
        assert_eq!(hero.source, HeroPlaySource::NextUp);
    }

    /// NextUp 给的那一集有续播点 → 文案「继续」，起点仍由
    /// `resume_position_for_item` 决定（这里只验文案与来源）。
    #[test]
    fn hero_play_says_continue_when_next_up_has_a_resume_point() {
        let prefs = UserPreferences::default();
        let mut next = item(
            "s1-1-2",
            "",
            MediaKind::Episode,
            Duration::from_secs(600),
            Some(2700),
        );
        next.index_number = Some(2);
        next.parent_index_number = Some(1);
        let next_up = NextUpEpisode {
            item: Box::new(next),
            season_number: Some(1),
        };
        let episodes = vec![item("s1-1-1", "", MediaKind::Episode, Duration::ZERO, None)];
        let hero = hero_play(Some(&next_up), &episodes, Some(1), &prefs).expect("hero");
        assert_eq!(hero.label, "继续 第1季第2集");
        assert_eq!(hero.target, "s1-1-2");
        assert_eq!(hero.source, HeroPlaySource::NextUp);
    }

    /// 没有 NextUp 结论（离线 / 请求失败 / provider 不支持 / **服务端回空列表**）
    /// → 本地规则，来源 `local`。
    ///
    /// 文案与起播位置必须用同一个判据：有续播点的一集是「继续」，没有才是「播放」
    /// （以前“空 = 整部看完”写死成「播放 第1季第1集」，第 1 集看到一半时按钮写着
    /// 播放、实际却从续播点起播）。
    #[test]
    fn hero_play_falls_back_to_the_local_rule_without_next_up() {
        let prefs = UserPreferences::default();
        let mut resumable = item(
            "s1-1-1",
            "",
            MediaKind::Episode,
            Duration::from_secs(600),
            Some(2700),
        );
        resumable.index_number = Some(1);
        let hero = hero_play(None, &[resumable], Some(1), &prefs).expect("hero");
        assert_eq!(hero.label, "继续 第1季第1集");
        assert_eq!(hero.target, "s1-1-1");
        assert_eq!(hero.source, HeroPlaySource::Local);

        let mut third = item(
            "s1-1-3",
            "",
            MediaKind::Episode,
            Duration::from_secs(600),
            Some(2700),
        );
        third.index_number = Some(3);
        let hero = hero_play(None, &[third], Some(1), &prefs).expect("hero");
        assert_eq!(
            hero.target, "s1-1-3",
            "本地规则取有续播点的那一集，不是默认季第 1 集"
        );
        assert_eq!(hero.label, "继续 第1季第3集");

        assert!(
            hero_play(None, &[], None, &prefs).is_none(),
            "默认季没有集时不能留一个会落到错误卡的按钮"
        );
    }
    /// 「库页简介不另行优化」的**可复现**计时入口（默认不跑）。
    ///
    /// 复现命令（合成副本，规模对齐真实库）：
    ///
    /// ```text
    /// cargo test -p nova-app --lib library_overview_timing -- --ignored --nocapture
    /// ```
    ///
    /// 口径：4546 部电影（真实「海外电影」库的条目数）、每部 550 字节简介
    /// （合计 ≈ 2.5 MB，与真实库同期量级）；各量 5 次取中位数，三项分别是
    /// `library_view` 全流程（SQLite 读 + JSON 解码 + `card_view`）、同一批条目的
    /// `card_view`，以及把简介置空后的 `card_view`（差值 ≈ 简介字段的成本）。
    ///
    /// 判据见 `docs/testing.md`：「简介相关」的成本 ≤ 5 ms 就不动代码。
    #[test]
    #[ignore = "计时测试：cargo test -p nova-app --lib library_overview_timing -- --ignored --nocapture"]
    fn library_overview_timing() {
        use std::time::{Duration as StdDuration, Instant};

        fn median(mut samples: Vec<StdDuration>) -> StdDuration {
            samples.sort();
            samples[samples.len() / 2]
        }

        const COUNT: usize = 4546;
        let db = Database::open_in_memory().expect("内存库");
        let server = server("srv-1");
        db.upsert_server(&server.info, 1).expect("写服务器");
        // 27 个汉字 ≈ 81 字节，×7 ≈ 567 字节（真实库平均简介 550 字节）。
        let overview = "保罗·厄崔迪与契妮及弗雷曼人并肩作战，走上复仇之路。".repeat(7);
        let library_id = ItemId::new("lib-movies");
        let movies: Vec<MediaItem> = (0..COUNT)
            .map(|index| {
                let mut movie = item(
                    &format!("m{index:05}"),
                    &format!("第 {index} 部"),
                    MediaKind::Movie,
                    StdDuration::ZERO,
                    Some(7200),
                );
                movie.parent_id = Some(library_id.clone());
                movie.overview = Some(overview.clone());
                movie
            })
            .collect();
        let bytes: usize = movies
            .iter()
            .map(|movie| movie.overview.as_deref().unwrap_or("").len())
            .sum();
        db.upsert_items(&server.info.id, &movies, 1)
            .expect("写条目");

        let tab = LibraryTab::new("lib-movies", "海外电影");
        let items = db
            .children(&server.info.id, Some(&library_id))
            .expect("按库取条目");
        assert_eq!(items.len(), COUNT, "前提：合成库的规模要和真实库对齐");
        let overlay = Overlay::load(
            &db,
            &server.info.id,
            &item_ids(&items),
            &ScrapeSettings::disabled(),
        );
        let stripped: Vec<MediaItem> = items
            .iter()
            .cloned()
            .map(|mut movie| {
                movie.overview = None;
                movie
            })
            .collect();

        // Slint 装配：真实启动尺寸 1280×800，量 `App::set_library`（卡片模型 + 网格窗口）。
        // 无头 testing 后端只影响渲染，`.slint` 的属性写入与模型转换同一条路径。
        let _ =
            slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
                i_slint_backend_testing::TestingBackendOptions {
                    mock_time: true,
                    threading: false,
                    renderer_name: Some("software".into()),
                },
            )));
        let app = nova_ui::App::new_with(nova_ui::AppWindow::new().expect("窗口"));
        use slint::ComponentHandle as _;
        app.ui().set_window_w(1280.0);
        app.ui().set_window_h(800.0);
        app.ui()
            .window()
            .set_size(slint::LogicalSize::new(1280.0, 800.0));

        let (mut full, mut cards, mut without_overview, mut assemble) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for _ in 0..5 {
            let start = Instant::now();
            let view = library_view(
                &db,
                &server.info.id,
                &tab,
                vec![tab.clone()],
                None,
                LibrarySort::RecentlyAdded,
                &ScrapeSettings::disabled(),
            )
            .expect("建库页视图");
            full.push(start.elapsed());
            assert_eq!(view.cards.len(), COUNT);

            let start = Instant::now();
            let built: Vec<CardView> = items.iter().map(|item| card_view(item, &overlay)).collect();
            cards.push(start.elapsed());
            assert_eq!(built.len(), COUNT);

            let start = Instant::now();
            app.set_library(&view);
            assemble.push(start.elapsed());

            let start = Instant::now();
            let bare: Vec<CardView> = stripped
                .iter()
                .map(|item| card_view(item, &overlay))
                .collect();
            without_overview.push(start.elapsed());
            assert_eq!(bare.len(), COUNT);
        }

        let full = median(full);
        let cards = median(cards);
        let bare = median(without_overview);
        let assemble = median(assemble);
        println!(
            "库页简介计时：{} 部 / 简介共 {:.2} MB；library_view 中位 {:.2} ms（其中 card_view \
             {:.2} ms、简介置空后 {:.2} ms，简介本身 Δ {:.2} ms）；App::set_library 中位 {:.2} ms",
            COUNT,
            bytes as f64 / (1024.0 * 1024.0),
            full.as_secs_f64() * 1e3,
            cards.as_secs_f64() * 1e3,
            bare.as_secs_f64() * 1e3,
            (cards.saturating_sub(bare)).as_secs_f64() * 1e3,
            assemble.as_secs_f64() * 1e3,
        );
    }
}
