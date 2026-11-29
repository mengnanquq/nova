// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 详情页绑定层：视图模型 → Slint 属性。

use crate::AppWindow;
use crate::pages::assets::ImageStore;
use crate::pages::convert;
use crate::viewmodel::DetailView;
// 季标签的实现在视图模型层（`nova-app` 也用它）；这里转出一份，界面绑定层与
// 原有调用点都还能按 `pages::detail::season_label` 取到。
pub use crate::viewmodel::detail::season_label;

/// 把详情页视图模型写进 Slint。
pub fn apply(ui: &AppWindow, view: &DetailView, images: &ImageStore) {
    ui.set_detail(convert::detail_data(view, images));
}

/// 选集面板里第一集的扁平焦点下标。
///
/// 焦点行依次是：hero 按钮行（`0` 起，播放入口 / 版本行 / 刮削纠错按钮，下标由
/// `DetailView::hero_slot_count` 算）→ 季选择器（只在多季时存在）→ 每一集一行。
/// 所以第一集的下标 = hero 按钮行的槽位数 + 有没有季选择器。Slint 侧的焦点环也用
/// 同一个推导（`DetailData.season-index` + `detail.slint` 的 `episode-base`），
/// Rust 与界面不各算一份。
pub fn episode_base(view: &DetailView) -> usize {
    view.season_index() + usize::from(view.seasons.len() > 1)
}

/// 详情页焦点行：能播时是「播放按钮 + 每个版本一格」（`0` = 播放，`1..N` = 版本
/// 行）；不能播（剧集，R9-A2）时播放按钮没有实例化，焦点不能落在不存在的按钮
/// 上——唯一的按钮行控件「我的列表」顶到 `0` 上（焦点环见 `detail.slint`）。
/// 刮削纠错按钮（「解除匹配」/「重新自动匹配」/「恢复匹配」）接在同一行末尾，
/// 个数由视图模型决定（不存在时整块不实例化，也就不占槽位）。
///
/// 之后依次是：季选择器（只在 `seasons.length > 1` 时出现）、每一集一行。
/// 集是一行一格（纵向列表），所以 `↓` / `↑` 正好在集之间移动。
pub fn focus_rows(view: &DetailView) -> Vec<usize> {
    let mut rows = vec![view.hero_slot_count()];
    if view.seasons.len() > 1 {
        rows.push(1);
    }
    rows.resize(rows.len() + view.episodes.len(), 1);
    rows
}

/// 焦点所在的**逻辑行**（与扁平下标解耦：重贴只能重排行宽 / 行数，不改语义）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FocusRow {
    /// hero 按钮行（播放入口 / 版本行 / 我的列表 / 刮削纠错按钮），带行内偏移。
    Hero(usize),
    /// 季选择器（只在多季时存在）。
    Season,
    /// 第 `n` 集（当前季的集序号）。
    Episode(usize),
}

/// 把扁平焦点下标解成逻辑行。`focus` 越界时归到最后一行的末格。
fn focus_row_at(view: &DetailView, focus: usize) -> FocusRow {
    let hero_slots = view.hero_slot_count();
    if focus < hero_slots {
        return FocusRow::Hero(focus);
    }
    if view.seasons.len() > 1 && focus == view.season_index() {
        return FocusRow::Season;
    }
    let base = episode_base(view);
    let index = focus
        .saturating_sub(base)
        .min(view.episodes.len().saturating_sub(1));
    FocusRow::Episode(index)
}

/// 同一部剧**重贴详情**后，把扁平焦点从旧布局换算到新布局。
///
/// 重贴（刮削结果落地、解除 / 重新匹配、切季后重排、图片到达）会改**行宽**
/// （刮削纠错按钮消失 → hero 按钮行从 3 格变 1 格）、也可能改**行数**（集变少）。
/// 保留下标不动是错的：焦点会滑到下一行，多季剧集上「重新自动匹配」（下标 2）
/// 落地后正好落到第 1 集行，再按 Enter 就**误播第一集**。
///
/// 换算规则（按逻辑目标，不按下标）：
/// - 原来在 hero 按钮行 → 仍在 hero 按钮行，行内下标 clamp 到新行宽 - 1；
/// - 原来在季选择器 → 仍是季选择器（季选择器没了就退到 hero 行末格）；
/// - 原来在第 n 集 → 仍是第 n 集（集变少时退到最后一集；一集都不剩时退到季选择器，
///   再没有就退到 hero 行末格）。
///
/// 结果一定落在合法下标上（`focus_rows` 的行宽之和 - 1 以内），所以 Enter 只会
/// 命中界面上**真的存在**的那个控件。
pub fn rebase_focus(old: &DetailView, focus: usize, next: &DetailView) -> usize {
    let hero = next.hero_slot_count().saturating_sub(1);
    // 重贴后季选择器 / 第一集行的位置（`episode_base` 已经含季选择器那一格）。
    let season = next.season_index();
    let base = episode_base(next);
    match focus_row_at(old, focus) {
        FocusRow::Hero(slot) => slot.min(hero),
        FocusRow::Season => {
            if next.seasons.len() > 1 {
                season
            } else {
                hero
            }
        }
        FocusRow::Episode(index) => {
            if !next.episodes.is_empty() {
                base + index.min(next.episodes.len() - 1)
            } else if next.seasons.len() > 1 {
                season
            } else {
                hero
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::viewmodel::{EpisodeRow, ImageKey, SeasonRow};

    fn season(id: &str, label: &str) -> SeasonRow {
        SeasonRow {
            id: id.to_string(),
            label: label.to_string(),
            episode_count: 2,
        }
    }

    fn episode(id: &str) -> EpisodeRow {
        EpisodeRow {
            item_id: id.to_string(),
            number_label: "1".to_string(),
            title: "第 1 集".to_string(),
            duration_label: None,
            overview: None,
            progress: None,
            thumb: ImageKey::thumb(id),
        }
    }

    #[test]
    fn season_labels_follow_the_season_number() {
        assert_eq!(season_label(Some(1), "第一季"), "第 1 季");
        assert_eq!(season_label(Some(12), "S12"), "第 12 季");
        assert_eq!(season_label(Some(0), "Specials"), "特别篇");
        assert_eq!(season_label(None, "未编号"), "未编号");
        assert_eq!(season_label(None, ""), "其他");
    }

    #[test]
    fn focus_rows_append_one_row_per_episode() {
        let mut view = DetailView::new("s1", "剧集");
        view.playable = false;
        assert_eq!(focus_rows(&view), vec![1], "没有集时只有「我的列表」一行");

        view.seasons = vec![season("s1-1", "第 1 季")];
        assert_eq!(episode_base(&view), 1, "单季没有季选择器");
        view.episodes = vec![episode("e1"), episode("e2")];
        assert_eq!(focus_rows(&view), vec![1, 1, 1]);
        assert_eq!(focus_rows(&view).len(), episode_base(&view) + 2);

        view.seasons.push(season("s1-2", "第 2 季"));
        assert_eq!(episode_base(&view), 2, "多季时季选择器占一格");
        assert_eq!(focus_rows(&view), vec![1, 1, 1, 1]);
    }

    /// S4：剧集的 hero 播放按钮与选集面板并存——`0` 是「▶ 播放」，季选择器与
    /// 每一集随后；`episode_base` 不因为多出播放入口而变。
    #[test]
    fn playable_series_keeps_the_play_row_before_episodes() {
        let mut view = DetailView::new("s1", "剧集");
        view.playable = true;
        view.play_target = Some("e1".to_string());
        view.seasons = vec![season("s1-1", "第 1 季")];
        view.episodes = vec![episode("e1")];
        assert_eq!(episode_base(&view), 1, "单季没有季选择器");
        assert_eq!(focus_rows(&view), vec![1, 1], "播放按钮 + 一集");

        view.seasons.push(season("s1-2", "第 2 季"));
        assert_eq!(episode_base(&view), 2);
        assert_eq!(focus_rows(&view), vec![1, 1, 1], "播放 + 季选择器 + 一集");
    }

    #[test]
    fn playable_detail_keeps_the_play_row() {
        let mut view = DetailView::new("m1", "电影");
        view.sources = vec![crate::viewmodel::SourceOption::new("a", "4K")];
        assert_eq!(focus_rows(&view), vec![2], "播放 + 1 个版本在同一行");
        assert_eq!(
            episode_base(&view),
            2,
            "季选择器 / 集行的起点 = hero 按钮行的槽位数（不是写死的 1）"
        );
    }

    /// S3b：刮削纠错按钮接在 hero 按钮行末尾，季选择器与集行整体后移。
    ///
    /// 修复前 `DetailView` 没有这两个按钮，季选择器永远在 `1`；有了刮削内容却仍写死
    /// `1` 的话，`←` / `→` 会停在“看不见的槽”上，`Enter` 还会去展开季菜单。
    #[test]
    fn scrape_buttons_take_the_last_slots_of_the_hero_row() {
        let mut view = DetailView::new("s1", "剧集");
        view.playable = true;
        view.play_target = Some("e1".to_string());
        view.seasons = vec![season("s1-1", "第 1 季"), season("s1-2", "第 2 季")];
        view.episodes = vec![episode("e1")];
        assert_eq!(view.season_index(), 1, "没有刮削按钮时季选择器仍在 1");

        view.show_unmatch = true;
        view.show_rematch = true;
        assert_eq!(view.unmatch_index(), Some(1));
        assert_eq!(view.rematch_index(), Some(2));
        assert_eq!(view.season_index(), 3);
        assert_eq!(view.hero_slot_count(), 3);
        assert_eq!(focus_rows(&view), vec![3, 1, 1], "hero 行 3 格 + 季 + 一集");
        assert_eq!(episode_base(&view), 4);

        // 解除匹配后只剩「恢复匹配」：它顶到第一个刮削槽位上。
        view.show_unmatch = false;
        view.rematch_label = "恢复匹配".to_string();
        assert_eq!(view.unmatch_index(), None);
        assert_eq!(view.rematch_index(), Some(1));
        assert_eq!(focus_rows(&view), vec![2, 1, 1]);

        // 两个都不存在时回到没有按钮时的行宽（不占槽位）。
        view.show_rematch = false;
        assert_eq!(view.hero_slot_count(), 1);
        assert_eq!(focus_rows(&view), vec![1, 1, 1]);
    }

    /// 不可播 + 刮削按钮：`0` 是「我的列表」，两个按钮在 `1` / `2`（不再撞上
    /// 季选择器）。
    #[test]
    fn scrape_buttons_do_not_collide_with_the_my_list_slot() {
        let mut view = DetailView::new("s1", "剧集");
        view.playable = false;
        view.show_unmatch = true;
        view.show_rematch = true;
        assert_eq!(focus_rows(&view), vec![3]);
        assert_eq!(view.unmatch_index(), Some(1));
        assert_eq!(view.rematch_index(), Some(2));
        assert_eq!(view.season_index(), 3);
    }

    /// S3b 复审：同一部剧重贴后焦点按**逻辑目标**换算，不保留可能已越界的下标。
    ///
    /// 多季剧集 + 两个刮削按钮：hero 行 3 格（我的列表 / 解除 / 重新匹配）、
    /// 季选择器 1 格、两集各一行。去掉两个按钮后 hero 行只剩 1 格，季选择器与
    /// 集行整体前移两格。
    #[test]
    fn rebase_focus_follows_the_logical_target_after_repasting() {
        let mut old = DetailView::new("s1", "剧集");
        old.playable = false;
        old.seasons = vec![season("s1-1", "第 1 季"), season("s1-2", "第 2 季")];
        old.episodes = vec![episode("e1"), episode("e2")];
        old.show_unmatch = true;
        old.show_rematch = true;
        assert_eq!(focus_rows(&old), vec![3, 1, 1, 1]);
        assert_eq!(episode_base(&old), 4);

        let mut next = old.clone();
        next.show_unmatch = false;
        next.show_rematch = false;
        assert_eq!(focus_rows(&next), vec![1, 1, 1, 1], "hero + 季 + 两集");
        assert_eq!(episode_base(&next), 2);

        // hero 行：clamp 到新行宽 - 1（不落到季选择器 / 集行上）。
        assert_eq!(rebase_focus(&old, 0, &next), 0, "「我的列表」原地不动");
        assert_eq!(
            rebase_focus(&old, 1, &next),
            0,
            "「解除匹配」消失后回 hero 行末格"
        );
        assert_eq!(
            rebase_focus(&old, 2, &next),
            0,
            "「重新匹配」不能滑到第 1 集"
        );
        // 季选择器：整体前移，仍是季选择器。
        assert_eq!(rebase_focus(&old, 3, &next), 1);
        // 集行：仍是同一集（下标随 `episode_base` 前移）。
        assert_eq!(rebase_focus(&old, 4, &next), 2, "第 1 集");
        assert_eq!(rebase_focus(&old, 5, &next), 3, "第 2 集");

        // 行宽没变：下标原样保留（图片到达 / 列表状态重贴不该挪焦点）。
        assert_eq!(rebase_focus(&old, 2, &old), 2);
        assert_eq!(rebase_focus(&old, 5, &old), 5);

        // 集变少：留在最后一集；一集都不剩：退到季选择器。
        let mut fewer = next.clone();
        fewer.episodes.truncate(1);
        assert_eq!(rebase_focus(&old, 5, &fewer), 2, "第 2 集没了，留在第 1 集");
        let mut empty = fewer.clone();
        empty.episodes.clear();
        assert_eq!(rebase_focus(&old, 4, &empty), 1, "没有集时退到季选择器");
        let mut single = empty.clone();
        single.seasons.truncate(1);
        assert_eq!(
            rebase_focus(&old, 4, &single),
            0,
            "连季选择器也没了，退到 hero 行"
        );
    }
}
