// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 纯 Rust 视图模型：不含 I/O、async、网络、数据库或 Slint 依赖。
//!
//! 上层把 `nova-core` 的媒体模型压成这些结构，界面只读它们。

pub mod add_server;
pub mod banner;
pub mod card;
pub mod detail;
pub mod focus;
pub mod format;
pub mod grid;
pub mod home;
pub mod image;
pub mod library;
pub mod nav;
pub mod player;
pub mod search;
pub mod settings;
pub mod targets;

pub use add_server::{
    AddServerError, AddServerErrorKind, AddServerState, AddServerView, AddressError,
    is_plaintext_address, validate_address,
};
pub use banner::{BannerData, BannerLevel};
pub use card::CardView;
pub use detail::{DetailView, EpisodeRow, SeasonRow, SourceOption, season_label};
pub use focus::move_focus;
pub use format::{
    badge, detail_meta_line, episode_code, format_duration, meta_line, progress_percent,
};
pub use grid::{BUFFER_ROWS, FALLBACK_ROWS, GridWindow, grid_window};
pub use home::{HomeView, LibraryRowView, rebase_home_focus};
pub use image::{ImageKey, ImageKind};
pub use library::{LibraryTab, LibraryView, rebase_focus};
pub use nav::{Navigator, Route};
pub use player::{
    AUTO_HIDE_DELAY, PlayerView, TimeMode, TrackItem, VOLUME_HINT_DURATION, VOLUME_STEP, clock_text,
};
pub use search::{SearchState, SearchView};
pub use settings::{
    CreditLink, SLOT_BACK, SLOT_CREDITS, SLOT_KEY_DELETE, SLOT_KEY_INPUT, SLOT_KEY_SAVE,
    SLOT_SCRAPE_TOGGLE, SettingsView, credit_links, credit_slot,
};
pub use targets::{TARGET_KINDS, TargetInfo};

/// 阶段 3 的旧名字，保留给 `nova-app` 的存量调用点。
pub type PlayerShellView = PlayerView;
