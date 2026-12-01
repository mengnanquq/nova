// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! ISO 639-2 → ISO 639-1 归一化的唯一实现（原在 `nova-provider::mapping`）。
//!
//! 服务端与 mpv 给的语言码不统一（`eng` / `chi` / `zho-Hant` / `ZH-Hans` / `und`），
//! 而 [`Language::matches`] 只比较主语言子标签。归一化必须**同一份规则**，
//! 否则 provider 映射出的 `en` 与引擎轨道的 `eng` 会在选轨时互相匹配不上。
//!
//! 归一化是显式函数：`Language::new` 与 serde 的身份语义保持不变，
//! 用户偏好里已经存下的 `chi` 不会被静默改写。

use nova_core::{Language, UserPreferences, normalize_language};

#[test]
fn maps_iso639_2_to_iso639_1() {
    assert_eq!(normalize_language(Some("eng")).as_str(), "en");
    assert_eq!(normalize_language(Some("chi")).as_str(), "zh");
    assert_eq!(normalize_language(Some("zho")).as_str(), "zh");
    assert_eq!(normalize_language(Some("jpn")).as_str(), "ja");
    assert_eq!(normalize_language(Some("ger")).as_str(), "de");
    assert_eq!(normalize_language(Some("deu")).as_str(), "de");
}

#[test]
fn handles_case_and_region_subtags() {
    assert_eq!(normalize_language(Some("ENG")).as_str(), "en");
    assert_eq!(normalize_language(Some("zho-Hant")).as_str(), "zh-Hant");
    assert_eq!(
        normalize_language(Some("ZH-Hans-CN")).as_str(),
        "zh-Hans-CN"
    );
    assert_eq!(normalize_language(Some("en_US")).as_str(), "en-US");
    assert_eq!(normalize_language(Some("  Eng  ")).as_str(), "en");
    // 不认识的三字母码原样保留（小写），不要猜。
    assert_eq!(normalize_language(Some("tlh")).as_str(), "tlh");
}

#[test]
fn undetermined_markers_collapse_to_und() {
    for raw in [
        None,
        Some(""),
        Some("   "),
        Some("und"),
        Some("unknown"),
        Some("mul"),
        Some("zxx"),
    ] {
        assert!(
            normalize_language(raw).is_undetermined(),
            "{raw:?} 应当归一化成未标注语言"
        );
    }
}

#[test]
fn normalized_server_language_matches_user_preferences() {
    assert!(normalize_language(Some("eng")).matches(&Language::english()));
    assert!(normalize_language(Some("chi")).matches(&Language::new("zh-CN")));
    // 归一化后同一规则也适用于引擎（mpv）给的 3 字母码。
    assert!(normalize_language(Some("jpn")).matches(&Language::new("ja")));
}

#[test]
fn language_new_stays_raw_and_serde_identity_is_unchanged() {
    // 归一化是显式函数：`Language::new` 不做隐式改写。
    assert_eq!(Language::new("chi").as_str(), "chi");
    assert_eq!(Language::new("ENG").as_str(), "ENG");

    // 旧数据（用户偏好里存下的 3 字母码）读回来还是原样，不被机械替换。
    let stored = r#"{
        "subtitle_languages": ["chi", "en"],
        "subtitle_mode": "always",
        "allow_hearing_impaired": false,
        "audio_languages": ["zho", "en"],
        "prefer_surround_audio": true,
        "theme": "system",
        "start_fullscreen": false,
        "resume_min_position": { "secs": 30, "nanos": 0 },
        "finished_threshold": { "secs": 90, "nanos": 0 },
        "progress_report_interval": { "secs": 10, "nanos": 0 }
    }"#;
    let prefs: UserPreferences = serde_json::from_str(stored).expect("旧 prefs JSON 应当可读");
    assert_eq!(prefs.subtitle_languages[0].as_str(), "chi");
    assert_eq!(prefs.audio_languages[0].as_str(), "zho");

    // 再写回去也是同一份字符串（serde transparent）。
    let json = serde_json::to_value(&prefs).expect("应当能序列化");
    assert_eq!(json["subtitle_languages"][0], "chi");
    assert_eq!(json["audio_languages"][0], "zho");
}
