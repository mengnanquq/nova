// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 设置页的写操作与外部链接：TMDB key（密钥环）、刮削偏好、白名单链接。
//!
//! 这里全部是**可以在普通单测里跑**的函数：不碰 Slint、不碰 tokio。`Shell`
//! （`ui.rs`）只负责把结果包成 `UiMessage` 回主线程、按序号丢弃乱序结果。
//!
//! 硬规则（与 `docs/ui-architecture.md` 的「设置页」一节一致）：
//!
//! - key 明文只在 `SecretString` 里进出，**不写日志、不进错误信息、不进视图**；
//! - 形状不合法（[`nova_scrape::validate_tmdb_key`]）一个字节都不写；
//! - 删 key / 换成不同的 key 时清掉全部 TMDB 刮削行（连同图片文件）。

use nova_core::UserPreferences;
use nova_secrets::{CredentialStore, SecretString};
use nova_storage::{Database, ScrapeSource};

use nova_images::ImageCache;

use crate::local::Local;

/// 密钥环里 TMDB key 的条目名（服务名固定是 `nova`，见 [`nova_secrets::KeyringStore`]）。
pub const TMDB_KEY_ENTRY: &str = "tmdb/api-key";

/// 内置 key 构建的状态行（设置页 key 区只剩这一行；**不含** key 的任何片段）。
pub const BUILTIN_KEY_STATUS: &str = "TMDB：已内置于本构建";

/// key 形状不合法时的提示（**不回显输入**）。
///
/// 面向上层的**可见文案**：不带反引号（反引号在界面上原样显示，不是代码格式）。
pub const KEY_SHAPE_ERROR: &str = "TMDB key 格式不对：需要 v4 读取令牌（eyJ 开头）或 32 位十六进制的 \
                                   v3 api_key。没有写入。";

/// 允许打开的外部链接域（含子域）。
///
/// 只有这些来源会出现在署名 / 许可行里；白名单缩短了"数据里带一个恶意 URL"能造成
/// 的影响面（系统默认浏览器会被拉起）。
pub const EXTERNAL_HOSTS: &[&str] = &[
    "themoviedb.org",
    "tvmaze.com",
    "wikidata.org",
    "wikipedia.org",
    "creativecommons.org",
];

/// 一次 key 保存 / 删除的结果（后台线程算好，UI 线程按序号落地）。
#[derive(Debug)]
pub struct KeyOutcome {
    /// 落地后的内存缓存：`Some` = 现在有 key（明文只在内存里），`None` = 没有。
    pub key: Option<SecretString>,
    /// 这次清掉了多少行 TMDB 刮削缓存。
    pub purged_tmdb_rows: usize,
    /// key 是否**真的写进了密钥环**（删除永远是 `false`）。
    ///
    /// 设置页只在它为真时清空输入框：形状校验失败 / 写密钥环失败时输入内容要留着，
    /// 用户改一个字符就能重试（[`crate::ui`] 的 `apply_key_outcome`）。
    pub key_saved: bool,
    /// 失败文案（key 本身永远不在里面）。
    pub error: Option<String>,
}

/// 从密钥环读 TMDB key（`Local::open` 启动时调一次；**只在内置 key 不存在时**）。
///
/// 读失败只记 `warn` 并当作"没有 key"：设置页 / 刮削都不该因为密钥环没解锁而
/// 起不来，错误信息也不该带明文（`SecretError` 本来就不带）。
pub fn read_tmdb_key(store: &dyn CredentialStore) -> Option<SecretString> {
    match store.get(TMDB_KEY_ENTRY) {
        Ok(key) => key,
        Err(error) => {
            tracing::warn!(%error, "读取 TMDB key 失败，本次运行按未设置处理");
            None
        }
    }
}

/// 校验 key 形状；不通过时不写任何东西。
pub fn validate_tmdb_key(raw: &str) -> Result<(), String> {
    nova_scrape::validate_tmdb_key(raw).map_err(|_| KEY_SHAPE_ERROR.to_string())
}

/// 保存（或覆盖）TMDB key。
///
/// `previous` 是当前内存缓存里的旧 key（明文）：与新的**不同**时清掉 TMDB 缓存
/// （旧 key 的授权终止，两份 key 的数据不该混在一起）。写密钥环失败时**不换缓存**，
/// 错误文案说清"本次运行内不会用这个 key"。
pub fn save_key(
    db: &Database,
    cache: &ImageCache,
    store: &dyn CredentialStore,
    previous: Option<&SecretString>,
    raw: &str,
) -> KeyOutcome {
    if let Err(error) = validate_tmdb_key(raw) {
        return KeyOutcome {
            key: previous.cloned(),
            purged_tmdb_rows: 0,
            key_saved: false,
            error: Some(error),
        };
    }
    let key = SecretString::new(raw.trim());
    let replaced = previous.is_some_and(|old| old.expose() != key.expose());
    if let Err(error) = store.set(TMDB_KEY_ENTRY, &key) {
        return KeyOutcome {
            key: previous.cloned(),
            purged_tmdb_rows: 0,
            key_saved: false,
            error: Some(format!(
                "无法写入密钥环：{error}（本次运行内不会使用这个 key）"
            )),
        };
    }
    let purged = if replaced { purge_tmdb(db, cache) } else { 0 };
    KeyOutcome {
        key: Some(key),
        purged_tmdb_rows: purged,
        key_saved: true,
        error: None,
    }
}

/// 删除 TMDB key：先尽力删密钥环里的条目，再清内存缓存与 TMDB 缓存。
///
/// 密钥环侧删除失败也照样清本地缓存与 TMDB 行（条款优先：不再使用这个 key，
/// 就不该再留着它换来的内容），错误文案说明"本次运行内已不再使用"。
pub fn delete_key(db: &Database, cache: &ImageCache, store: &dyn CredentialStore) -> KeyOutcome {
    let error = match store.delete(TMDB_KEY_ENTRY) {
        Ok(()) => None,
        Err(error) => Some(format!(
            "密钥环里的 key 没删掉：{error}（本次运行内已不再使用它）"
        )),
    };
    let purged = purge_tmdb(db, cache);
    KeyOutcome {
        key: None,
        purged_tmdb_rows: purged,
        // 删除不是「保存成功」：设置页的输入框与删除按钮无关，不该被清空。
        key_saved: false,
        error,
    }
}

/// 清掉全部 TMDB 刮削行（连同图片文件）；失败只记日志并返回 0 行。
fn purge_tmdb(db: &Database, cache: &ImageCache) -> usize {
    match crate::scrape::purge(db, cache, ScrapeSource::Tmdb, None) {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "删除 TMDB key 后清理刮削缓存失败");
            0
        }
    }
}

/// 当前缓存里还有多少行 TMDB 刮削结果（`view.settings.tmdb_rows`）。
pub fn tmdb_rows(db: &Database) -> usize {
    match db.scrape_rows_by_source(ScrapeSource::Tmdb) {
        Ok(rows) => rows.len(),
        Err(error) => {
            tracing::warn!(%error, "统计 TMDB 刮削行失败");
            0
        }
    }
}

/// 写 `prefs.scrape_enabled`，返回落库后的完整偏好。
///
/// 走 [`Database::update_preferences`]：读-改-写在同一个 `BEGIN IMMEDIATE` 事务里，
/// 与 [`set_active_server`] 并发（后台线程 ↔ UI 线程）时谁也盖不掉谁。
pub fn set_scrape_enabled(
    db: &Database,
    enabled: bool,
) -> Result<UserPreferences, crate::error::AppError> {
    Ok(db.update_preferences(|preferences| preferences.scrape_enabled = enabled)?)
}

/// 写「上次使用的服务器」（`prefs.active_server_id`），返回落库后的完整偏好。
///
/// 与 [`set_scrape_enabled`] 同口径，走 [`Database::update_preferences`] 的
/// `BEGIN IMMEDIATE` 事务：只改 `active_server_id` 一个字段，同一条 prefs JSON 里
/// 别的字段（例如用户刚在设置页拨的刮削开关）不会被这次写覆盖。
///
/// 启动路径仍保留 `last_seen_at` 最新的回退（见 [`crate::local`] 的选服务器规则）：
/// 那条是为了数据库里记的服务器已经被删掉的情况，与并发写无关。
pub fn set_active_server(
    db: &Database,
    id: Option<&str>,
) -> Result<UserPreferences, crate::error::AppError> {
    Ok(db.update_preferences(|preferences| {
        preferences.active_server_id = id.map(str::to_owned);
    })?)
}

/// key 区的状态行。
///
/// `NOVA_CREDENTIALS=memory` / 密钥环不可用时必须写明「本次运行内有效」（缓冲区里
/// 的 key 进程退出就丢），否则用户会以为它已经存进了系统密钥环。同一段里还要带上
/// `SettingsView::credential_note` 的**原文**（为什么退化），设置页不给用户
/// 「去终端 / 重新登录」的入口，所以这里只说重启后要**重新填写**。
pub fn key_status(key_set: bool, persistent: bool, credential_note: Option<&str>) -> String {
    let status = match (key_set, persistent) {
        (false, true) => return "未设置（留空则完全不使用 TMDB）".to_string(),
        (true, true) => return "已保存到系统密钥环".to_string(),
        (false, false) => "未设置：凭证后端是本次运行内的存储，重启后需要重新填写".to_string(),
        (true, false) => "已保存：本次运行内有效，重启后需要重新填写".to_string(),
    };
    match credential_note.map(str::trim) {
        Some(note) if !note.is_empty() => format!("{status}\n{note}"),
        _ => status,
    }
}

/// 只接受 https + 无 userinfo + 白名单域（含子域）的外部链接，返回规范化后的 URL。
///
/// 拒绝 `http`、带 `user:pass@` 的地址、`evil-themoviedb.org`（后缀不是
/// `.themoviedb.org`）与 `themoviedb.org.evil.com`（host 不在白名单里）。
pub fn external_url_allowed(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw.trim()).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let allowed = EXTERNAL_HOSTS
        .iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")));
    allowed.then(|| parsed.to_string())
}

/// 打开外部链接：交给系统默认浏览器（`spawn`），**不阻塞 UI 线程**；失败只记 `warn`。
///
/// 平台命令：
/// - Linux / BSD：`xdg-open`
/// - macOS：`/usr/bin/open`
/// - Windows：`rundll32.exe url.dll,FileProtocolHandler`（不经过 `cmd`，URL 不参与
///   shell 解析）
///
/// `spawn` 之后立刻起一个线程 `wait`，把退出码收走：不 wait 的子进程退出后会变成
/// 僵尸进程（设置页的许可链接会被反复点开，僵尸会一直攒着；Windows 上则由系统回收）。
///
/// 不在白名单里的地址直接拒绝（一次进程都不 spawn）。返回是否真的发起了打开。
pub fn open_external(raw: &str) -> bool {
    open_external_with(raw, |url| {
        let mut child = spawn_browser(url)?;
        std::thread::spawn(move || {
            if let Err(error) = child.wait() {
                tracing::warn!(%error, "回收浏览器打开器子进程失败");
            }
        });
        Ok(())
    })
}

/// 拉起系统默认浏览器（只接收已通过白名单的 `http(s)` URL）。
#[cfg(target_os = "macos")]
fn spawn_browser(url: &str) -> std::io::Result<std::process::Child> {
    std::process::Command::new("/usr/bin/open").arg(url).spawn()
}

#[cfg(windows)]
fn spawn_browser(url: &str) -> std::io::Result<std::process::Child> {
    // `url.dll,FileProtocolHandler` 是 Windows 自带的外壳处理器；作为独立 argv 传 URL，
    // 不经过 cmd，不存在 `&` / `^` 之类的二次解析。
    std::process::Command::new("rundll32.exe")
        .arg("url.dll,FileProtocolHandler")
        .arg(url)
        .spawn()
}

#[cfg(not(any(target_os = "macos", windows)))]
fn spawn_browser(url: &str) -> std::io::Result<std::process::Child> {
    std::process::Command::new("xdg-open").arg(url).spawn()
}

/// 可注入 opener 的版本：测试只记录调用，CI 不会真的拉起浏览器。
///
/// **私有**（`open_external` 是本模块唯一的对外入口）：不给集成测试 / 其他模块留
/// 一个“可以替换掉真正打开逻辑”的公共 API，注入能力只服务本文件的单测。
fn open_external_with<F>(raw: &str, opener: F) -> bool
where
    F: FnOnce(&str) -> std::io::Result<()>,
{
    let Some(url) = external_url_allowed(raw) else {
        tracing::warn!("拒绝打开不在白名单里的外部链接");
        return false;
    };
    match opener(&url) {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(%error, "打开外部链接失败");
            false
        }
    }
}

/// 调试通道 `view.settings` 里的本层字段（焦点 / 错误由 `ui.rs` 合并进去）。
///
/// **永不输出 key 本身**：只给 `tmdb_key_set`。
pub fn debug_json(local: &Local) -> serde_json::Value {
    let view = local.settings_view();
    serde_json::json!({
        "scrape_enabled": view.scrape_enabled,
        "pref_scrape_enabled": view.pref_scrape_enabled,
        "override": view.override_enabled,
        "tmdb_key_set": view.tmdb_key_set,
        // key 的来源（builtin / user / none）：永不输出 key 本身、长度或前缀。
        "tmdb_key_source": view.tmdb_key_source.as_str(),
        "tmdb_rows": view.tmdb_rows,
        "credentials_persistent": view.credentials_persistent,
        "credential_note": view.credential_note,
        "key_status": view.key_status,
        // 许可链接：`[label, url]`，与界面上的行一一对应。
        "credits": view
            .credits
            .iter()
            .map(|credit| [credit.text.clone(), credit.url.clone()])
            .collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use nova_core::{
        AuthState, ImageSet, ItemId, Language, MediaKind, ServerId, ServerInfo, ServerKind,
    };
    use nova_secrets::{MemoryStore, SecretError};
    use nova_storage::{ScrapeRow, ScrapeStatus};

    use super::*;

    const SERVER: &str = "srv-settings";
    /// 形状合法（32 位十六进制）的**假** v3 key。
    const FAKE_KEY: &str = "0123456789abcdef0123456789abcdef";
    /// 另一个形状合法的假 key（验证"换 key 也清缓存"）。
    const OTHER_KEY: &str = "fedcba9876543210fedcba9876543210";
    /// 用户自己填的假 key（验证内置 key 优先时不读不用不删它）。
    const USER_KEY: &str = "aabbccddeeff00112233445566778899";

    fn server_id() -> ServerId {
        ServerId::new(SERVER)
    }

    /// 临时目录里的真实库：一台服务器 + 一个刮削条目（TMDB 行挂在它上面）。
    fn database(dir: &Path) -> Database {
        let db = Database::open(dir.join("nova.db")).expect("建库");
        db.upsert_server(
            &ServerInfo {
                id: server_id(),
                kind: ServerKind::Jellyfin,
                name: "设置页测试".to_owned(),
                base_url: "http://127.0.0.1:8096".to_owned(),
                version: None,
                user_id: None,
                auth: AuthState::Unauthorized,
                metadata_language: Language::undetermined(),
            },
            1,
        )
        .expect("写服务器");
        let item = nova_core::MediaItem {
            kind: MediaKind::Movie,
            id: ItemId::new("movie-1"),
            title: "测试电影".to_owned(),
            sort_title: String::new(),
            original_title: None,
            year: Some(2020),
            overview: None,
            genres: Vec::new(),
            runtime: None,
            parent_id: None,
            parent_index_number: None,
            index_number: None,
            index_number_end: None,
            child_count: None,
            images: ImageSet::default(),
            user_data: Default::default(),
            provider_ids: Default::default(),
            date_created: None,
        };
        db.upsert_items(&server_id(), &[item], 1).expect("写条目");
        db
    }

    /// 写一行 TMDB 刮削结果（带一张海报）。
    fn write_tmdb_row(db: &Database, poster_url: &str) {
        let row = ScrapeRow {
            source: ScrapeSource::Tmdb,
            external_id: Some("42".to_owned()),
            status: ScrapeStatus::Ok,
            overview: Some("TMDB 简介".to_owned()),
            overview_lang: Some("zh".to_owned()),
            poster_url: Some(poster_url.to_owned()),
            poster_credit: None,
            backdrop_url: None,
            backdrop_credit: None,
            page_url: None,
            episodes: None,
            fetched_at: nova_storage::unix_now(),
            fail_count: 0,
            next_retry_at: None,
        };
        assert!(
            db.upsert_scrape_row(&server_id(), &ItemId::new("movie-1"), &row)
                .expect("写刮削行"),
            "写刮削行不该被跳过"
        );
    }

    fn image_cache(dir: &Path) -> ImageCache {
        // `ImageCache::new` 需要一个 `Arc<Database>`（索引在这里），与测试里的库共用文件。
        let db = Database::open(dir.join("nova.db")).expect("再开一次库");
        ImageCache::new(dir.join("images"), Arc::new(db), 64 * 1024 * 1024).expect("图片缓存")
    }

    /// 形状合法的假 key 在**唯一的**缓存键上落一个文件并返回该键。
    fn seed_scraped_poster(cache: &ImageCache, url: &str) -> String {
        let key = crate::images::scrape_cache_key(
            nova_ui::ImageKind::ScrapedPoster,
            url,
            crate::images::POSTER_WIDTH,
        )
        .expect("合成缓存键");
        let path = cache.path_for(&key);
        std::fs::create_dir_all(path.parent().expect("父目录")).expect("建目录");
        std::fs::write(&path, b"not-an-image").expect("写缓存文件");
        key
    }

    /// 写失败的密钥环（测试注入）。写入 / 删除都报错。
    struct FailingStore {
        inner: MemoryStore,
        fail_set: AtomicBool,
    }

    impl FailingStore {
        fn new() -> Self {
            Self {
                inner: MemoryStore::new(),
                fail_set: AtomicBool::new(true),
            }
        }
    }

    impl CredentialStore for FailingStore {
        fn get(&self, key: &str) -> Result<Option<SecretString>, SecretError> {
            self.inner.get(key)
        }
        fn set(&self, _key: &str, _value: &SecretString) -> Result<(), SecretError> {
            if self.fail_set.load(Ordering::SeqCst) {
                return Err(SecretError::Unavailable("测试注入的写入失败".to_owned()));
            }
            Ok(())
        }
        fn delete(&self, _key: &str) -> Result<(), SecretError> {
            Err(SecretError::Unavailable("测试注入的删除失败".to_owned()))
        }
    }

    /// §9-1：key 存进去读得出来、删掉就没了。
    #[test]
    fn tmdb_key_round_trips_through_the_store() {
        let store = MemoryStore::new();
        assert!(read_tmdb_key(&store).is_none(), "空存储 = 没有 key");
        store
            .set(TMDB_KEY_ENTRY, &SecretString::new(FAKE_KEY))
            .expect("写密钥环");
        let read = read_tmdb_key(&store).expect("读回来");
        assert_eq!(read.expose(), FAKE_KEY);
        store.delete(TMDB_KEY_ENTRY).expect("删除");
        assert!(read_tmdb_key(&store).is_none(), "删掉之后就没有了");
    }

    /// §9-2：形状不合法时**一个字节都不写**。
    #[test]
    fn invalid_tmdb_key_is_rejected_before_writing() {
        let dir = tempfile::tempdir().expect("临时目录");
        let db = database(dir.path());
        let cache = image_cache(dir.path());
        let store = MemoryStore::new();
        for raw in ["", "not-a-key", "0123456789abcdef", &"z".repeat(32)] {
            let outcome = save_key(&db, &cache, &store, None, raw);
            assert!(outcome.key.is_none(), "非法 key 不该进内存缓存");
            assert_eq!(
                outcome.error.as_deref(),
                Some(KEY_SHAPE_ERROR),
                "要给出形状提示（不回显输入）"
            );
            assert!(!outcome.key_saved, "形状不合法：设置页不清空输入框");
            assert!(store.get(TMDB_KEY_ENTRY).expect("读存储").is_none());
        }
        assert_eq!(store.len(), 0, "密钥环里什么都没写");
    }

    /// §9-3：写密钥环失败时保留旧 key、只有错误文案。
    #[test]
    fn key_save_failure_keeps_previous_key_and_reports_error() {
        let dir = tempfile::tempdir().expect("临时目录");
        let db = database(dir.path());
        let cache = image_cache(dir.path());
        let store = FailingStore::new();
        let previous = SecretString::new(FAKE_KEY);
        let outcome = save_key(&db, &cache, &store, Some(&previous), OTHER_KEY);
        let key = outcome.key.expect("失败时仍是旧 key");
        assert_eq!(key.expose(), FAKE_KEY, "旧 key 不能被换掉");
        let error = outcome.error.expect("要报错");
        assert!(error.contains("无法写入密钥环"), "{error}");
        assert!(
            !error.contains(OTHER_KEY) && !error.contains(FAKE_KEY),
            "错误信息里不能出现明文：{error}"
        );
        assert_eq!(outcome.purged_tmdb_rows, 0, "失败不清缓存");
        assert!(!outcome.key_saved, "写密钥环失败：设置页不清空输入框");
    }

    /// §9-4：删除 key 清掉 TMDB 行**和**图片文件。
    #[test]
    fn deleting_the_key_purges_tmdb_rows_and_images() {
        let dir = tempfile::tempdir().expect("临时目录");
        let db = database(dir.path());
        let cache = image_cache(dir.path());
        write_tmdb_row(&db, "https://image.tmdb.org/t/p/w500/poster.jpg");
        let key = seed_scraped_poster(&cache, "https://image.tmdb.org/t/p/w500/poster.jpg");
        assert!(cache.path_for(&key).exists(), "前提：文件写出来了");
        assert_eq!(tmdb_rows(&db), 1);

        let store = MemoryStore::new();
        store
            .set(TMDB_KEY_ENTRY, &SecretString::new(FAKE_KEY))
            .expect("写密钥环");
        let outcome = delete_key(&db, &cache, &store);
        assert!(outcome.key.is_none(), "内存缓存清空");
        assert!(!outcome.key_saved, "删除不是保存成功");
        assert!(outcome.error.is_none(), "删除成功没有错误");
        assert_eq!(outcome.purged_tmdb_rows, 1);
        assert_eq!(tmdb_rows(&db), 0, "TMDB 行必须归零");
        assert!(!cache.path_for(&key).exists(), "图片文件也要删掉");
        assert!(store.get(TMDB_KEY_ENTRY).expect("读存储").is_none());
    }

    /// §9-5：换成不同的 key 也清 TMDB 缓存；同一个 key 重存不动。
    #[test]
    fn replacing_the_key_also_purges_tmdb_rows() {
        let dir = tempfile::tempdir().expect("临时目录");
        let db = database(dir.path());
        let cache = image_cache(dir.path());
        let store = MemoryStore::new();
        let previous = SecretString::new(FAKE_KEY);
        write_tmdb_row(&db, "https://image.tmdb.org/t/p/w500/poster.jpg");
        assert_eq!(tmdb_rows(&db), 1);

        // 同一个 key 重存：不清（内容还是同一个 key 换来的）。
        let same = save_key(&db, &cache, &store, Some(&previous), FAKE_KEY);
        assert_eq!(same.purged_tmdb_rows, 0);
        assert!(
            same.key_saved,
            "写进密钥环就算保存成功（同一个 key 也一样）"
        );
        assert_eq!(tmdb_rows(&db), 1, "同一个 key 不清缓存");

        // 换成另一个 key：清。
        let replaced = save_key(&db, &cache, &store, Some(&previous), OTHER_KEY);
        assert!(replaced.error.is_none());
        assert_eq!(replaced.purged_tmdb_rows, 1);
        assert_eq!(tmdb_rows(&db), 0);
        assert_eq!(
            replaced.key.expect("新 key").expose(),
            OTHER_KEY,
            "缓存换成新 key"
        );
    }

    /// §9-8：`NOVA_CREDENTIALS=memory` 时状态行必须写明「本次运行内有效」
    /// **并带上凭证后端退化的说明原文**（用户要知道为什么退化）。
    #[test]
    fn memory_credentials_mode_reports_not_persistent() {
        let dir = tempfile::tempdir().expect("临时目录");
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let local = Local::open_with(&env, None).expect("打开状态目录");
        assert!(!local.credentials_persistent);
        let note = local
            .settings_view()
            .credential_note
            .clone()
            .expect("memory 模式一定有说明文本");
        let status = local.settings_view().key_status;
        assert!(status.contains("本次运行内的存储"), "{status}");
        assert!(
            status.contains(&note),
            "状态行要显示 note 原文：{status} / {note}"
        );
        // 有 key 时同样要写清楚。
        let with_key = key_status(true, false, None);
        assert!(with_key.contains("本次运行内有效"), "{with_key}");
        assert_eq!(key_status(true, true, None), "已保存到系统密钥环");
        assert_eq!(
            key_status(false, true, None),
            "未设置（留空则完全不使用 TMDB）"
        );
    }

    /// 退化时状态行 = 设置页语义 + `credential_note` **原文**：不再出现
    /// 「重新登录」这种对 TMDB key 说不通的措辞（登录是另一个流程）。
    #[test]
    fn key_status_quotes_the_credential_note_and_speaks_in_settings_terms() {
        let note = "已按 NOVA_CREDENTIALS=memory 使用进程内存储";
        for status in [
            key_status(true, false, Some(note)),
            key_status(false, false, Some(note)),
        ] {
            assert!(status.contains(note), "要显示 note 原文：{status}");
            assert!(status.contains("重启后需要重新填写"), "{status}");
            assert!(!status.contains("重新登录"), "{status}");
        }
        assert!(key_status(true, false, Some(note)).contains("本次运行内有效"));
        // 持久化时没有 note（也不该因为传了 note 就把两种口径混在一起）。
        assert_eq!(key_status(true, true, Some(note)), "已保存到系统密钥环");
        // 空 note 只显示状态本身。
        assert!(
            !key_status(true, false, Some("   ")).contains('\n'),
            "空 note 不该多出一个换行"
        );
    }

    /// 可见文案（`.slint` 的 Text / 高层常量 / 运行期拼出来的错误）里不能有反引号：
    /// Slint 不渲染 Markdown，反引号会原样显示出来。
    #[test]
    fn settings_copy_never_contains_markdown_backticks() {
        let mut copies = vec![
            KEY_SHAPE_ERROR.to_owned(),
            key_status(true, false, Some("凭证后端说明")),
            key_status(false, false, Some("凭证后端说明")),
            key_status(true, true, None),
            key_status(false, true, None),
        ];
        for credit in nova_ui::credit_links() {
            copies.push(credit.text);
        }
        // 运行期拼出来的错误文案也要扫（密钥环写入 / 删除失败）。
        let dir = tempfile::tempdir().expect("临时目录");
        let db = database(dir.path());
        let cache = image_cache(dir.path());
        let store = FailingStore::new();
        copies.extend(save_key(&db, &cache, &store, None, FAKE_KEY).error);
        copies.extend(delete_key(&db, &cache, &store).error);

        // `.slint` 里的每个字符串字面量（注释里的反引号不算：那不是可见文案）。
        let literals = slint_string_literals(include_str!("../../nova-ui/ui/settings.slint"));
        assert!(
            literals.len() > 20,
            "字面量扫描没抓到东西：{}",
            literals.len()
        );
        assert!(
            literals.iter().any(|text| text.contains("TMDB API Key")),
            "扫描结果里应当有 Key 输入框的标签"
        );
        copies.extend(literals);

        for copy in copies {
            assert!(!copy.contains('`'), "可见文案里不能有反引号：{copy}");
            assert!(!copy.contains("```"), "可见文案里不能有代码块：{copy}");
        }
    }

    /// 把 `.slint` 源码里的双引号字面量抠出来（跳过 `//` 注释）。
    ///
    /// 按字节扫：反引号是 ASCII，多字节 UTF-8 的续字节不可能等于它，所以正文里的
    /// 中文即使被拆成单字节也不会造成误判。
    fn slint_string_literals(source: &str) -> Vec<String> {
        let bytes = source.as_bytes();
        let mut out = Vec::new();
        let mut index = 0;
        while index < bytes.len() {
            match bytes[index] {
                b'/' if bytes.get(index + 1) == Some(&b'/') => {
                    while index < bytes.len() && bytes[index] != b'\n' {
                        index += 1;
                    }
                }
                b'"' => {
                    index += 1;
                    let mut literal = Vec::new();
                    while index < bytes.len() && bytes[index] != b'"' {
                        if bytes[index] == b'\\' {
                            index += 1;
                        }
                        if index < bytes.len() {
                            literal.push(bytes[index]);
                            index += 1;
                        }
                    }
                    index += 1;
                    out.push(String::from_utf8_lossy(&literal).into_owned());
                }
                _ => index += 1,
            }
        }
        out
    }

    /// 白名单的拒绝用例：IP 地址与 `xn--` 同形域都不是白名单域。
    #[test]
    fn allowlist_rejects_ip_literals_and_punycode_lookalikes() {
        for url in [
            // IP 地址（不是域名，白名单里只有域）。
            "https://1.2.3.4/",
            "https://1.2.3.4/themoviedb.org",
            // `xn--` 同形域：显式 punycode。
            "https://www.xn--themmdb-9ya.org/",
            "https://xn--themoviedb-org-4ta.com/",
            // IDN 写法：`url` 会把它规范成 `xn--` 形式，白名单里没有这条。
            "https://www.themovédb.org/",
        ] {
            assert!(external_url_allowed(url).is_none(), "应当拒绝：{url}");
        }
    }

    /// §9-9：调试快照里永远没有 key 明文。
    #[test]
    fn debug_json_never_prints_the_key() {
        let dir = tempfile::tempdir().expect("临时目录");
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let local = Local::open_with(&env, None).expect("打开状态目录");
        local.set_tmdb_key(Some(SecretString::new(FAKE_KEY)));
        let json = debug_json(&local).to_string();
        assert!(!json.contains(FAKE_KEY), "明文不能出现在调试快照里：{json}");
        assert!(json.contains("\"tmdb_key_set\":true"), "{json}");
        assert!(json.contains("\"credentials_persistent\":false"), "{json}");
        assert!(json.contains("\"tmdb_rows\":0"), "{json}");
        // 许可链接也要能读到（真机核对「来源与许可」区用）。
        assert!(json.contains("www.tvmaze.com"), "{json}");
    }

    /// 内置 key：`view.settings` 只说来源，**永不**带出 key 本身、长度或前缀。
    #[test]
    fn debug_json_reports_the_builtin_key_source_without_the_key() {
        let dir = tempfile::tempdir().expect("临时目录");
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let local = Local::open_with(&env, Some(OTHER_KEY)).expect("打开状态目录");
        let json = debug_json(&local).to_string();
        assert!(!json.contains(OTHER_KEY), "内置 key 不能进调试快照：{json}");
        assert!(json.contains("\"tmdb_key_source\":\"builtin\""), "{json}");
        assert!(json.contains("\"tmdb_key_set\":true"), "{json}");
        assert!(json.contains(BUILTIN_KEY_STATUS), "{json}");
    }

    /// 内置 key 优先：生效 key = 内置 key；密钥环里的用户条目**原样留着**（不读不用不删）。
    #[test]
    fn builtin_key_wins_and_leaves_the_user_entry_alone() {
        let dir = tempfile::tempdir().expect("临时目录");
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        // 内置 key 走参数注入：不读编译期环境变量，密钥环里的用户条目只在
        // 断言里核验（内置 key 时连读都不读）。
        let mut local = Local::open_with(&env, Some(FAKE_KEY)).expect("打开状态目录");
        // 用独立的 `MemoryStore`：`NOVA_CREDENTIALS=memory` 的 store 是整个测试进程
        // 共享的，往里面种 key 会污染别的用例。
        local.credentials = Arc::new(MemoryStore::new());
        local
            .credentials
            .set(TMDB_KEY_ENTRY, &SecretString::new(USER_KEY))
            .expect("种一个用户 key");

        assert_eq!(
            local.tmdb_key().as_deref(),
            Some(FAKE_KEY),
            "生效 key 是内置的"
        );
        assert_eq!(local.tmdb_key_source().as_str(), "builtin");
        let view = local.settings_view();
        assert_eq!(view.tmdb_key_source.as_str(), "builtin");
        assert!(view.tmdb_key_set, "有生效 key");
        assert_eq!(view.key_status, BUILTIN_KEY_STATUS);
        assert_eq!(
            local.scrape_settings().tmdb_key.as_deref(),
            Some(FAKE_KEY),
            "刮削配置用的是内置 key"
        );
        let stored = local
            .credentials
            .get(TMDB_KEY_ENTRY)
            .expect("读密钥环")
            .map(|key| key.expose().to_owned());
        assert_eq!(
            stored.as_deref(),
            Some(USER_KEY),
            "内置 key 不该改写 / 删除用户的条目"
        );
    }

    /// 内置 key 变化不 purge：启动后的设置视图照常统计已有的 TMDB 行。
    #[test]
    fn builtin_key_does_not_purge_existing_tmdb_rows() {
        let dir = tempfile::tempdir().expect("临时目录");
        let db = database(dir.path());
        write_tmdb_row(&db, "https://img/tmdb.jpg");
        let env = crate::env::Env {
            data_dir: dir.path().to_path_buf(),
            credentials: crate::env::CredentialMode::Memory,
        };
        let local = Local::open_with(&env, Some(FAKE_KEY)).expect("打开状态目录");
        assert_eq!(
            local.settings_view().tmdb_rows,
            1,
            "内置 key 变化不清缓存（只有用户删 / 换自己的 key 才 purge）"
        );
    }

    /// 白名单：只接受 https + 无 userinfo + 白名单域（含子域）。
    #[test]
    fn external_urls_are_limited_to_https_on_allowlisted_hosts() {
        for url in [
            "https://www.themoviedb.org/movie/1",
            "https://themoviedb.org/about/logos-attribution",
            "https://www.tvmaze.com/shows/18",
            "https://zh.wikipedia.org/wiki/Q1",
            "https://creativecommons.org/licenses/by-sa/4.0/",
            "https://www.wikidata.org/wiki/Q1",
        ] {
            assert!(external_url_allowed(url).is_some(), "应当允许：{url}");
        }
        for url in [
            // 只要 https。
            "http://www.themoviedb.org/movie/1",
            // 不能带 userinfo（`user:pass@` 会把 host 藏起来）。
            "https://user:pass@www.themoviedb.org/movie/1",
            "https://user@www.themoviedb.org/movie/1",
            // 后缀伪装：`evil-themoviedb.org` 不是 `.themoviedb.org` 子域。
            "https://evil-themoviedb.org/movie/1",
            // 白名单域做子域名：host 不是白名单域。
            "https://themoviedb.org.evil.com/movie/1",
            "https://www.themoviedb.org.evil.com/x",
            // 完全不相干。
            "https://example.com/",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "not a url",
        ] {
            assert!(external_url_allowed(url).is_none(), "应当拒绝：{url}");
        }
    }

    /// `open_external` 的注入版：只记录调用，CI 不真开浏览器；被拒的 URL 不 spawn。
    #[test]
    fn open_external_uses_the_injected_opener_and_skips_rejected_urls() {
        let opened = std::sync::Mutex::new(Vec::new());
        let ok = open_external_with("https://www.tvmaze.com/shows/18", |url| {
            opened.lock().expect("锁").push(url.to_owned());
            Ok(())
        });
        assert!(ok);
        assert_eq!(
            opened.lock().expect("锁").as_slice(),
            ["https://www.tvmaze.com/shows/18"]
        );

        // 拒绝的地址一次都不打开。
        let opened = std::sync::Mutex::new(Vec::new());
        let ok = open_external_with("http://evil-themoviedb.org/x", |url| {
            opened.lock().expect("锁").push(url.to_owned());
            Ok(())
        });
        assert!(!ok);
        assert!(
            opened.lock().expect("锁").is_empty(),
            "拒绝的地址不该拉起浏览器"
        );

        // opener 失败只记 warn，不 panic。
        let ok = open_external_with("https://www.wikidata.org/wiki/Q1", |_| {
            Err(std::io::Error::other("没有默认浏览器打开器"))
        });
        assert!(!ok);
    }
}
