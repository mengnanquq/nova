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
}
