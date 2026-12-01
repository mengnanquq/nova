// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 长跑判定逻辑的回归测试入口（平凡但重要：`cargo test --workspace` 一定会编译并跑它）。
//!
//! 判定本体在 `tests/support/soak_judge.rs`，被 `tests/soak.rs`（feature `soak` + `#[ignore]`，
//! 要两小时）与这个目标共用。真正的 2 小时长跑只在显式 opt-in 时跑，但"卡在 EOF /
//! 位置不推进 / 帧不推进 / 跑不满预算 / 不是 1x"这几条判定必须**平时**就有测试，
//! 否则判定写错了也没人知道。
//!
//! 这个目标是普通 `#[test]`（不 `#[ignore]`、不需要 GPU / mpv / ffmpeg），跑完 < 1ms。
//!
//! `dead_code`：本模块只提供 `#[cfg(test)] mod tests`，主 API 在这个目标里没人调用。

#[allow(dead_code)]
#[path = "support/soak_judge.rs"]
mod soak_judge;
