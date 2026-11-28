// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 详情页绑定层：视图模型 → Slint 属性。

use crate::AppWindow;
use crate::pages::assets::ImageStore;
use crate::pages::convert;
use crate::viewmodel::DetailView;

/// 把详情页视图模型写进 Slint。
pub fn apply(ui: &AppWindow, view: &DetailView, images: &ImageStore) {
    ui.set_detail(convert::detail_data(view, images));
}

/// 选集面板里第一集的扁平焦点下标。
///
/// 焦点行依次是：hero 按钮行（`0`）→ 季选择器（只在多季时存在）→ 每一集一行。
/// 所以第一集的下标 = `1` + 有没有季选择器。Slint 侧的焦点环也用同一个推导
/// （`detail.slint` 的 `episode-base`），Rust 与界面不各算一份。
pub fn episode_base(view: &DetailView) -> usize {
    1 + usize::from(view.seasons.len() > 1)
}

/// 把季号变成选集面板里的季标签：`≥1` → 「第 N 季」，`0` → 「特别篇」。
///
/// 服务端没给季号（老库 / 部分 Jellyfin 版本）时退回它自己的标题，不编号——
/// 猜一个季号会把它排到错误的位置（`nova-app` 侧已按季号排序）。
pub fn season_label(index_number: Option<u32>, title: &str) -> String {
    match index_number {
        Some(0) => "特别篇".to_string(),
        Some(number) => format!("第 {number} 季"),
        None if title.trim().is_empty() => "其他".to_string(),
        None => title.to_string(),
    }
}

/// 详情页焦点行：能播时是「播放按钮 + 每个版本一格」（`0` = 播放，`1..N` = 版本
/// 行）；不能播（剧集，R9-A2）时播放按钮没有实例化，焦点不能落在不存在的按钮
/// 上——唯一的按钮行控件「我的列表」顶到 `0` 上（焦点环见 `detail.slint`）。
///
/// 之后依次是：季选择器（只在 `seasons.length > 1` 时出现）、每一集一行。
/// 集是一行一格（纵向列表），所以 `↓` / `↑` 正好在集之间移动。
pub fn focus_rows(view: &DetailView) -> Vec<usize> {
    let mut rows = vec![if view.playable {
        1 + view.sources.len()
    } else {
        1
    }];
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

    #[test]
    fn playable_detail_keeps_the_play_row() {
        let mut view = DetailView::new("m1", "电影");
        view.sources = vec![crate::viewmodel::SourceOption::new("a", "4K")];
        assert_eq!(focus_rows(&view), vec![2], "播放 + 1 个版本在同一行");
        assert_eq!(episode_base(&view), 1);
    }
}
