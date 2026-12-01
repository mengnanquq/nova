// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 本地状态与会话：SQLite + 凭证 + provider + 图片缓存。
//!
//! 这一层是应用的核心：**服务器选择、provider 构造、会话恢复**：
//!
//! - 服务器来自 `nova.db.servers()` + `prefs.active_server_id`：只有一台直接用它；
//!   多台时用上次使用的那台，记录指向已删除的服务器时回退到 `last_seen_at`
//!   最新的那台（应用内没有切换服务器的界面，所以启动**不会**停在“选不出来”）；
//! - provider 用 `ProviderConfig::with_user_id(ServerInfo.user_id)` 构造，
//!   令牌交给 `nova-secrets`，桌面端自己从不保存明文；
//! - 令牌缺失/过期只改变 [`Status`]，不阻止启动，也不清空缓存。
//!
//! 所有数据库操作都是同步的；async 上下文里由 [`crate::refresh`] 放进
//! `spawn_blocking`，避免阻塞 tokio 工作线程。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use nova_core::{
    AuthState, MediaItem, MediaKind, MediaSource, ServerId, ServerKind, UserPreferences,
};
use nova_images::ImageCache;
use nova_provider::{DeviceInfo, Flavor, Library, MediaProvider, Provider, ProviderConfig};
use nova_secrets::{CredentialStore, SecretString};

/// 「首页」标签的哨兵 id（与真实库 id 不会冲突）。
pub const HOME_TAB_ID: &str = "@home";

/// 首页 hero 下一集的缓存：`(剧集 id, 条目代次, NextUp 代次, 结果)`。
type HeroPlayCache = Option<(String, u64, u64, Option<views::HeroPlay>)>;
use nova_storage::{Database, StoredServer};
use nova_ui::{
    DetailView, HomeView, ImageKey, LibraryTab, LibraryView, PlayerShellView, SearchView,
    SettingsView,
};

use crate::env::Env;
use crate::error::AppError;
use crate::images::{IMAGE_CACHE_BUDGET, ImageSpec};
use crate::scrape::{self, MAX_CACHE_AGE_SECONDS, Overlay, ScrapePlan, ScrapeSettings};
use crate::status::{RefreshFailure, Status};
use crate::views;

/// 「当前是哪台服务器」的取样（代次 + 服务器 id）。
///
/// 异步任务（刷新、刮削、详情 / 搜索结果回写）在**开始时**取一份，写之前用
/// [`Local::still_current`] 比对；不一致就整份丢弃。写库用的是取样里的服务器 id，
/// 所以就算检查和写之间恰好切了服务器，旧数据也不会落到新服务器名下。
///
/// 为什么需要它：切服务器换的是 `Local` 的会话（provider / 状态 / 媒体库），而
/// 切之前发出去的请求还在飞。没有这道守卫时，旧服务器的刷新结果会写进新服务器的
/// 缓存，`prune` 还会拿旧服务器的列表去删新服务器的行（复审 🔴1）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerSnapshot {
    /// 取样的代次（`Local::server_generation`）。
    generation: u64,
    /// 取样时的那台服务器（没有服务器时为 `None`）。
    server: Option<ServerId>,
}

impl ServerSnapshot {
    /// 取样时的服务器 id。
    pub fn server(&self) -> Option<&ServerId> {
        self.server.as_ref()
    }

    /// 取样时的代次（与 [`Local::server_generation`] 比对用；界面消息里带的是它）。
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

/// 本地状态：一次启动内共享（`Arc<Local>`）。
pub struct Local {
    /// 状态目录。
    pub data_dir: PathBuf,
    /// SQLite 句柄（数据目录里唯一的 `nova.db`）。
    pub db: Arc<Database>,
    /// 图片磁盘缓存（`<data>/images`）。
    pub image_cache: Arc<ImageCache>,
    /// 凭证存储。
    pub credentials: Arc<dyn CredentialStore>,
    /// 令牌是否会持久化。
    pub credentials_persistent: bool,
    /// 凭证后端退化说明。
    pub credential_note: Option<String>,
    /// 用户偏好（启动时读一次）。
    pub preferences: UserPreferences,
    /// 选中的服务器；没有服务器时为 `None`。
    ///
    /// 加锁是为了支持应用内登录：`adopt_server` 通过 `&self` 热替换会话，
    /// 与只读的视图构建互不竞争。
    pub server: Mutex<Option<StoredServer>>,
    /// 当前会话的 provider；未登录/地址不合规时为 `None`。
    pub provider: Mutex<Option<Arc<Provider>>>,
    /// 调试通道强制离线时被替换掉的状态（`{"cmd":"offline","enable":true}`）。
    ///
    /// **只写内存**（同 `scrape` 的调试覆盖）：关掉时把原状态放回去，进程退出即恢复。
    /// 发布构建里命令直接报错，这个槽永远是空的。
    offline_saved: Mutex<Option<Status>>,
    /// 「当前是哪台服务器」的代次：换服务器（`switch_server` / `adopt_server`）时 +1。
    ///
    /// 异步任务（刷新、刮削、详情 / 搜索结果回写）在开始时取一份
    /// [`ServerSnapshot`]，写库 / 写界面之前用 [`Local::still_current`] 比对：
    /// 不一致就是“旧服务器的结果晚到了”，整份丢弃。没有这道守卫时，切服务器
    /// 前发出去的刷新会把旧服务器的条目写进新服务器的缓存，`prune` 还会拿旧
    /// 服务器的列表去删新服务器的行（复审 🔴1）。
    server_generation: AtomicU64,
    /// 刷新代次：每发起一次刷新 +1（[`Local::begin_refresh`]）。
    ///
    /// 与 [`Local::server_generation`] 是两层守卫：服务器代次挡「刷新期间换了
    /// 服务器」，刷新代次挡「同一台服务器上两次刷新重叠」（启动后的自动刷新还没
    /// 结束，用户登录 / 切服务器又起了一次）。刷新写状态——以及由此广播出去的
    /// `UiMessage::Status`——之前都比对：不是最新一次就一个字都不写，否则旧刷新
    /// 晚到的失败结论会把新刷新刚写下的 `Connected` 顶掉，横幅闪一次失败。
    refresh_generation: AtomicU64,
    status: Mutex<Status>,
    /// 状态变化回调（窗口模式用它把新状态投给界面）。
    status_listener: Mutex<Option<StatusListener>>,
    libraries: Mutex<Vec<Library>>,
    /// 首页 hero 下一集的缓存（见 [`HeroPlayCache`]）。
    ///
    /// 首页在每次搜索输入 / 切标签时都会重建，季 / 集的查询与续播规则不必每次都算；
    /// 代次由 `Database` 在写 / 删条目时推进（刷新、切季、退出播放回拉都会推），
    /// `next_up_generation` 在 NextUp 结论变化时推，所以只会在数据真的变了之后重算。
    hero_play: Mutex<HeroPlayCache>,
    /// 服务端 `NextUp` 的结论（按剧集 id）。
    ///
    /// **只在内存里**：首页渲染不联网，`Local::home` 只读这份缓存，没有就退回本地
    /// 规则（见 [`views::hero_play`]）。写入只有两个地方：打开剧集详情时的详情刷新，
    /// 以及退出播放回拉成功后的刷新（看完一集，下一集会变）。
    next_up: Mutex<std::collections::HashMap<String, views::NextUpEpisode>>,
    /// NextUp 结论的代次（`hero_play` 缓存的键之一）。
    next_up_generation: std::sync::atomic::AtomicU64,
    /// 每个剧集**最近一次** NextUp 请求的序号（乱序返回时以它为准）。
    next_up_requests: Mutex<std::collections::HashMap<String, u64>>,
    /// NextUp 请求序号的发号器。
    next_up_seq: std::sync::atomic::AtomicU64,
    /// 刮削偏好（`prefs.scrape_enabled`）的**即时值**。
    ///
    /// `preferences` 仍是启动时读一次的普通字段（播放 / 字幕等偏好读它，见
    /// `docs/ui-architecture.md`）；刮削开关会在运行中改，所以单独用一个原子值：
    /// `scrape_enabled()` 是唯一即时读点，写库在后台、由 UI 线程先在
    /// [`Local::set_scrape_pref`] 里更新它（失败时回滚）。
    scrape_enabled: AtomicBool,
    /// 刮削开关写库请求的**最近序号**（乱序返回时以它为准）。
    ///
    /// 连点开关会在后台并发写 `prefs.scrape_enabled`：旧请求的写库结果可能后到，
    /// 用它的 `actual` 回滚会把新值盖掉（旧 actual 覆盖新 actual）。UI 线程发请求前
    /// [`Local::begin_scrape_write`] 取号，结果落地时 [`Local::apply_scrape_result`]
    /// 只接受序号等于最近一次的那个，旧结果整份丢弃。
    scrape_write_seq: AtomicU64,
    /// 调试通道的刮削开关（`{"cmd":"scrape","enable":true}`）。
    ///
    /// **只在 debug 构建里生效**，只写内存：不写 `preferences`、不写密钥环、不产生
    /// 文件，所以在真实数据目录上也能开（真机验收用，见 `docs/testing.md`）。
    /// 发布构建里命令直接报错，这个标志永远是 `false`。
    scrape_override: AtomicBool,
    /// 刮削来源地址（生产用 [`nova_scrape::BaseUrls::default`]，测试注入 wiremock）。
    scrape_bases: nova_scrape::BaseUrls,
    /// TMDB key 的内存副本（启动时解析一次：内置 key 优先，否则读密钥环）。
    ///
    /// 写密钥环在后台、由 UI 线程按序号落地（[`Local::apply_key_result`]），
    /// 明文只在这个 `SecretString` 里：`Debug` 脱敏，日志 / 视图 / 调试快照都拿不到。
    tmdb_key: Mutex<Option<SecretString>>,
    /// 生效 key 的来源（`view.settings.tmdb_key_source`）。
    ///
    /// 启动时定下：内置 key（发布包）→ [`crate::tmdb_key::KeySource::Builtin`]，
    /// 且**不读密钥环**；否则按密钥环里有没有用户 key 给 `User` / `None`。
    tmdb_key_source: crate::tmdb_key::KeySource,
    /// key 写入请求的**最近序号**（乱序返回时以它为准，同刮削开关的序号）。
    key_write_seq: AtomicU64,
}

/// 状态变化回调：参数是刚刚生效的 [`Status`]。
type StatusListener = Arc<dyn Fn(&Status) + Send + Sync>;

impl Local {
    /// 打开数据目录、数据库、图片缓存，并尽力构造 provider。
    ///
    /// 任何"没有服务器 / 没有令牌 / 令牌过期"的情况都只表现为 [`Status`] 的差异，
    /// 不返回错误——离线浏览是设计目标。
    ///
    /// 内置 key 用编译期注入的那份（[`crate::tmdb_key::builtin_tmdb_key`]）；
    /// 测试要走 [`Local::open_with`] 并显式传 `None` / 假 key。
    pub fn open(env: &Env) -> Result<Self, AppError> {
        Self::open_with(env, crate::tmdb_key::builtin_tmdb_key())
    }

    /// 同 [`Local::open`]，但内置 key 由调用方给出（`None` = 这个构建没内置）。
    ///
    /// `NOVA_TMDB_KEY` 是**编译期**变量：让测试结果依赖它，等于「设了 key 的构建」
    /// 里另一套行为（内置 key 时 key 区整块不存在、不读密钥环）。所以测试全部走这里
    /// 并显式传 `None` 或假 key，与外部环境无关（见 `docs/testing.md`）。
    /// 空 / 只有空白与 [`crate::tmdb_key::KeySource::resolve`] 同口径：按未内置处理。
    pub fn open_with(env: &Env, builtin: Option<&str>) -> Result<Self, AppError> {
        std::fs::create_dir_all(&env.data_dir)?;
        let db_path = env.data_dir.join("nova.db");
        let db = Arc::new(Database::open(&db_path)?);
        let preferences = db.preferences()?;
        let scrape_enabled = AtomicBool::new(preferences.scrape_enabled);

        let credentials = crate::env::open_credentials(env.credentials);
        if let Some(note) = &credentials.note {
            tracing::info!(note, "凭证存储退化");
        }
        // TMDB key 只在启动时解析一次：之后 `tmdb_key()` 读缓存，写密钥环由设置页的
        // 后台任务 + [`Local::apply_key_result`] 更新它（`Scraper` 每次现建，
        // `ScrapeSettings` 每次现取，没有要失效的缓存）。
        //
        // 内置 key（发布包）优先：有内置 key 时**不读密钥环**——用户的旧 key 不参与、
        // 也不删除（用户之后可能换回没有内置 key 的开发构建）。
        let builtin_key = builtin.map(str::trim).filter(|key| !key.is_empty());
        let user_key = if builtin_key.is_some() {
            None
        } else {
            crate::settings::read_tmdb_key(credentials.store.as_ref())
        };
        let resolved_key = crate::tmdb_key::KeySource::resolve(builtin_key, user_key);
        let servers = db.servers()?;
        let (server, mut status) = select_server(servers, preferences.active_server_id.as_deref());

        // 这次选中的一台就是「当前 / 上次使用」的服务器：落盘后下次启动直接用它，
        // 回退选出来的那台也因此被固化成“上次使用”（不是每次启动都重新猜）。
        if let Some(stored) = &server {
            if preferences.active_server_id.as_deref() != Some(stored.info.id.as_str()) {
                if let Err(error) =
                    crate::settings::set_active_server(&db, Some(stored.info.id.as_str()))
                {
                    tracing::warn!(%error, "记录当前服务器失败（下次启动会重新选）");
                }
            }
        }

        let mut provider = None;
        if let Some(stored) = &server {
            let (built, session_status) =
                build_session(stored, &credentials.store, credentials.note.as_deref());
            provider = built.map(Arc::new);
            status = session_status;
        }

        let cache_dir = env.data_dir.join("images");
        let image_cache = Arc::new(ImageCache::new(
            cache_dir,
            Arc::clone(&db),
            IMAGE_CACHE_BUDGET,
        )?);
        match image_cache.evict() {
            Ok(freed) if freed > 0 => tracing::info!(freed, "启动时淘汰了超出预算的图片缓存"),
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "启动时清理图片缓存失败"),
        }
        // TMDB 条款：缓存不得超过 6 个月。启动清一次（每天一次的定时任务在
        // `ui::run_window` 里），连同对应的图片文件一起删。
        match scrape::purge(
            &db,
            &image_cache,
            nova_storage::ScrapeSource::Tmdb,
            Some(nova_storage::unix_now() - MAX_CACHE_AGE_SECONDS),
        ) {
            Ok(0) => {}
            Ok(deleted) => tracing::info!(deleted, "启动时清理了过期的 TMDB 刮削缓存"),
            Err(error) => tracing::warn!(%error, "启动时清理过期刮削缓存失败"),
        }

        // 媒体库列表是持久化的（schema v3）：离线启动时标签仍是真实库名，
        // 而不是靠"缓存里有条目就合成一个「全部」"。旧库里还没写过列表时
        // `tabs()` 会继续用那个兜底。
        let libraries = libraries_for(&db, server.as_ref());

        Ok(Self {
            data_dir: env.data_dir.clone(),
            db,
            image_cache,
            credentials: credentials.store,
            credentials_persistent: credentials.persistent,
            credential_note: credentials.note,
            preferences,
            server: Mutex::new(server),
            provider: Mutex::new(provider),
            offline_saved: Mutex::new(None),
            server_generation: AtomicU64::new(0),
            refresh_generation: AtomicU64::new(0),
            status: Mutex::new(status),
            status_listener: Mutex::new(None),
            libraries: Mutex::new(libraries),
            hero_play: Mutex::new(None),
            next_up: Mutex::new(std::collections::HashMap::new()),
            next_up_generation: std::sync::atomic::AtomicU64::new(0),
            next_up_requests: Mutex::new(std::collections::HashMap::new()),
            next_up_seq: std::sync::atomic::AtomicU64::new(0),
            scrape_enabled,
            scrape_write_seq: AtomicU64::new(0),
            scrape_override: AtomicBool::new(false),
            scrape_bases: nova_scrape::BaseUrls::default(),
            tmdb_key: Mutex::new(resolved_key.key),
            tmdb_key_source: resolved_key.source,
            key_write_seq: AtomicU64::new(0),
        })
    }

    /// 当前选中的服务器快照（应用内登录可热替换）。
    pub fn server(&self) -> Option<StoredServer> {
        lock(&self.server).clone()
    }

    /// 当前会话的 provider（应用内登录可热替换）。
    pub fn provider(&self) -> Option<Arc<Provider>> {
        lock(&self.provider).clone()
    }

    /// 当前连接状态。
    pub fn status(&self) -> Status {
        lock(&self.status).clone()
    }

    /// 覆盖连接状态（刷新失败、令牌过期时用）。
    ///
    /// 注册过监听器时会把新状态通知出去：令牌过期不应该等下一次启动才变成横幅。
    pub fn set_status(&self, status: Status) {
        *lock(&self.status) = status.clone();
        let listener = lock(&self.status_listener).clone();
        if let Some(listener) = listener {
            // 在锁外调用：监听器会去投递界面消息，不能持着状态锁。
            listener(&status);
        }
    }

    /// 注册状态变化回调（窗口模式把它投给界面；快照 / 打印模式不注册）。
    ///
    /// 只保留最新注册的那一个：同一个进程只开一个窗口。
    pub fn set_status_listener(&self, listener: StatusListener) {
        *lock(&self.status_listener) = Some(listener);
    }

    /// 当前已知的服务端媒体库（刷新后才有；启动时从 SQLite 读回）。
    pub fn libraries(&self) -> Vec<Library> {
        lock(&self.libraries).clone()
    }

    /// 记录刷新拿到的媒体库列表，并持久化（schema v4 起连**服务端顺序**一起存）。
    ///
    /// 以前只放内存：进程一退，离线启动就只剩一个合成的「全部」标签，真实库名
    /// 全部丢失。写入失败只记日志（内存里仍是新的，下一次刷新还会重试）。
    /// 顺序按传入切片（`/Views` 的服务端顺序）写进 `position` 列，读回保持同一顺序
    /// （真机 R6-8：以前按显示名读回，刷新后顶栏标签会重排）。
    pub fn set_libraries(&self, libraries: Vec<Library>) {
        if let Some(server) = self.server() {
            let stored: Vec<nova_storage::StoredLibrary> =
                libraries.iter().map(library_to_stored).collect();
            if let Err(error) = self.db.replace_libraries(&server.info.id, &stored) {
                tracing::warn!(
                    %error,
                    server = server.info.id.as_str(),
                    "媒体库列表写入本地库失败（离线标签可能退化）"
                );
            }
        }
        *lock(&self.libraries) = libraries;
    }

    /// 顶部导航标签。
    ///
    /// 刷新前没有服务端媒体库记录（SQLite 里没有 libraries 表），此时只要缓存里有内容，
    /// 就合成一个「全部」标签；「首页」标签始终在第一位。
    pub fn tabs(&self) -> Vec<LibraryTab> {
        // 第一个标签永远是「首页」：库标签是刷新之后才出现的，如果没有这个入口，
        // 用户进了媒体库就再也回不到首页（实测：刷新完成时首页入口直接消失）。
        // 用独立哨兵 id 而不是空串——空串在离线分支里表示合成出来的「全部」库，
        // 两者必须区分，否则 `library("")` 会拿到首页标签。
        let mut tabs = vec![LibraryTab::new(HOME_TAB_ID, "首页")];
        let libraries = self.libraries();
        if !libraries.is_empty() {
            tabs.extend(
                libraries
                    .iter()
                    .map(|library| LibraryTab::new(library.id.as_str(), library.name.clone())),
            );
            return tabs;
        }
        match self.server() {
            Some(server) if self.db.item_count(&server.info.id).unwrap_or(0) > 0 => {
                tabs.push(LibraryTab::new("", "全部"));
                tabs
            }
            _ => tabs,
        }
    }

    /// 用缓存构建首页（离线状态由顶部横幅表达，hero 始终是真实内容）。
    pub fn home(&self, search: Option<&str>) -> Result<HomeView, AppError> {
        let status = self.status();
        let tabs = self.tabs();
        match self.server() {
            Some(server) => {
                let mut view = views::home_view(
                    &self.db,
                    &server.info.id,
                    &self.preferences,
                    &status,
                    tabs,
                    search,
                    &self.scrape_settings(),
                )?;
                self.fill_hero_play(&mut view);
                Ok(view)
            }
            None => Ok(HomeView::empty(tabs)),
        }
    }

    /// 剧集 hero 的播放入口（首页）：读下一次 `NextUp` 结论 + 本地规则。
    ///
    /// **不联网**：`NextUp` 的结果由打开详情 / 退出播放后的刷新记在内存里
    /// （[`Local::apply_next_up`]），这里只用缓存；没有缓存就是本地规则。
    /// 电影 / 单集的 `playable` 已经是 `true`，不碰。
    fn fill_hero_play(&self, view: &mut HomeView) {
        let Some(hero) = view.hero.as_mut() else {
            return;
        };
        if hero.playable {
            return;
        }
        let series_id = hero.item_id.clone();
        let Some(play) = self.series_hero_play(&series_id) else {
            return;
        };
        hero.playable = true;
        hero.play_target = Some(play.target);
        hero.play_label = Some(play.label);
    }

    /// 剧集 hero 的播放目标：服务端 `NextUp` 优先，退回本地规则
    /// （规则本体在 [`views::hero_play`]，这里只负责取数据）。
    ///
    /// 详情页与首页共用这一份：`episodes` 一律是**默认季**的集，所以切季不会改变
    /// hero。结果按 `(剧集 id, 条目代次, NextUp 代次)` 缓存，避免每次重建首页都
    /// 查一遍季 / 集。
    pub fn series_hero_play(&self, series_id: &str) -> Option<views::HeroPlay> {
        let generation = self.db.content_generation();
        let next_up_generation = self
            .next_up_generation
            .load(std::sync::atomic::Ordering::SeqCst);
        // 锁只在下面这个表达式里活着：先把命中结果取出来放锁，再去查库
        // （查库要拿数据库锁；两个 Mutex 套着等会放大争用）。
        let cached = lock(&self.hero_play)
            .as_ref()
            .map(|(id, content, next_up, _play)| {
                id == series_id && *content == generation && *next_up == next_up_generation
            });
        if cached == Some(true) {
            return lock(&self.hero_play)
                .as_ref()
                .and_then(|(_, _, _, play)| play.clone());
        }
        let next_up = lock(&self.next_up).get(series_id).cloned();
        let play = match self.series_episodes(series_id) {
            Ok(Some(series)) => views::hero_play(
                next_up.as_ref(),
                &series.episodes,
                series.selected_index,
                &self.preferences,
            ),
            Ok(None) => None,
            Err(error) => {
                tracing::warn!(%error, "读取 hero 的选集缓存失败");
                None
            }
        };
        *lock(&self.hero_play) = Some((
            series_id.to_owned(),
            generation,
            next_up_generation,
            play.clone(),
        ));
        play
    }

    /// 为一次即将发出的 `NextUp` 请求领序号（按剧集 id 记“最近一次”）。
    ///
    /// 打开详情与退出播放后的刷新可能同时在飞：晚发的请求先回来时，早发的旧结果
    /// 必须丢掉（否则 hero 会跳回上一集）。[`Local::apply_next_up`] 落地前比对序号。
    pub fn begin_next_up_request(&self, series_id: &str) -> u64 {
        let seq = self
            .next_up_seq
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            .wrapping_add(1);
        lock(&self.next_up_requests).insert(series_id.to_owned(), seq);
        seq
    }

    /// 这次 `NextUp` 结果是否还是该剧集**最新**的一次请求。
    fn accept_next_up_sequence(&self, series_id: &str, seq: u64) -> bool {
        lock(&self.next_up_requests).get(series_id) == Some(&seq)
    }

    /// 采纳一次 `NextUp` 查询的结论：序号守卫 → 校验归属 → 必要时缓存那一集 → 记住季号。
    ///
    /// `seq` 来自 [`Local::begin_next_up_request`]：不是最近一次请求的结果直接丢弃
    /// （返回 `false`）。
    ///
    /// 归属校验是**放宽后的判据**：这一集的季的父是这部剧（[`Local::episode_belongs_to_series`]），
    /// 不要求它已经在选集面板渲染出来的那一季里。不属于这部剧的集一律不采纳
    /// （返回 `false`，hero 退回本地规则）。
    ///
    /// 缓存里已经有这一集时，**用缓存那一行**（有 `runtime` / 图片），只把服务端刚
    /// 拿到的观看状态（续播点 / 是否看完）覆盖上去：`/Shows/NextUp` 的响应字段不全，
    /// 直接用它覆盖会削掉时长与图片，hero 文案也就没法按时长判「继续」。
    ///
    /// 服务端回空列表时**清掉**这部剧的旧结论（不是“整部看完”，见
    /// [`views::hero_play`]）：hero 退回本地规则，而不是继续指着上一集。
    pub fn apply_next_up(
        &self,
        series: &nova_core::ItemId,
        seq: u64,
        outcome: views::NextUpOutcome,
    ) -> bool {
        if !self.accept_next_up_sequence(series.as_str(), seq) {
            tracing::debug!(
                series = series.as_str(),
                seq,
                "丢弃过期的 NextUp 结果（已有更晚的一次请求）"
            );
            return false;
        }
        match outcome {
            views::NextUpOutcome::Empty => {
                self.clear_next_up(series.as_str());
                true
            }
            views::NextUpOutcome::Episode(item) => {
                if !self.episode_belongs_to_series(series, item.as_ref()) {
                    tracing::warn!(
                        series = series.as_str(),
                        episode = item.id.as_str(),
                        season = item.parent_id.as_ref().map(|id| id.as_str()).unwrap_or(""),
                        "NextUp 返回了不属于这部剧的集，忽略（hero 退回本地规则）"
                    );
                    return false;
                }
                let item = self.merge_next_up_item(*item);
                let season_number = item.parent_index_number.or_else(|| {
                    item.parent_id
                        .as_ref()
                        .and_then(|season| self.season_number(season))
                });
                if let Err(error) = self.cache_item_if_missing(&item) {
                    tracing::warn!(%error, "缓存 NextUp 的集失败（季还没加载时可能播不了）");
                }
                self.set_next_up(
                    series.as_str(),
                    views::NextUpEpisode {
                        item: Box::new(item),
                        season_number,
                    },
                );
                true
            }
        }
    }

    /// 缓存里已有这一集时用缓存那一行（完整字段），观看状态取服务端的。
    fn merge_next_up_item(&self, item: MediaItem) -> MediaItem {
        let Some(server) = self.server() else {
            return item;
        };
        let Ok(Some(mut cached)) = self.db.item(&server.info.id, &item.id) else {
            return item;
        };
        cached.user_data = item.user_data;
        cached.parent_index_number = item.parent_index_number.or(cached.parent_index_number);
        cached.parent_id = cached.parent_id.or(item.parent_id);
        cached
    }

    /// 这一集是否属于这部剧：集的季的父就是这部剧。
    ///
    /// `NextUp` 是**整部剧**的下一集，可能在还没加载的那一季里，所以不能按
    /// 「已在渲染的集列表里」判断；但也不能接受别的剧的集。季不在缓存里时按
    /// 「剧集的直接子项」再查一次，仍找不到就当不属于（宁可退回本地规则）。
    pub fn episode_belongs_to_series(&self, series: &nova_core::ItemId, item: &MediaItem) -> bool {
        if item.kind != MediaKind::Episode {
            return false;
        }
        let Some(season_id) = item.parent_id.as_ref() else {
            return false;
        };
        let Some(server) = self.server() else {
            return false;
        };
        match self.db.item(&server.info.id, season_id) {
            Ok(Some(season)) => {
                season.kind == MediaKind::Season
                    && season.parent_id.as_ref().map(|id| id.as_str()) == Some(series.as_str())
            }
            Ok(None) => match self.db.children(&server.info.id, Some(series)) {
                Ok(seasons) => seasons.iter().any(|season| &season.id == season_id),
                Err(error) => {
                    tracing::warn!(%error, "读取季缓存失败，无法校验 NextUp 的归属");
                    false
                }
            },
            Err(error) => {
                tracing::warn!(%error, "读取季失败，无法校验 NextUp 的归属");
                false
            }
        }
    }

    /// 这一集属于哪部剧（集的季的父）。不是集 / 缓存里查不到时返回 `None`。
    ///
    /// 退出播放回拉成功后要按剧集刷 `NextUp`（看完一集，下一集会变）：播放页路由里
    /// 只有集的 id，剧集 id 得从缓存的层级关系走上来。
    pub fn series_for_episode(&self, episode: &nova_core::ItemId) -> Option<nova_core::ItemId> {
        let server = self.server()?;
        let item = self.db.item(&server.info.id, episode).ok().flatten()?;
        if item.kind != MediaKind::Episode {
            return None;
        }
        let season = self
            .db
            .item(&server.info.id, item.parent_id.as_ref()?)
            .ok()
            .flatten()?;
        season.parent_id
    }

    /// 季号（按季的条目 id 查缓存）。
    fn season_number(&self, season: &nova_core::ItemId) -> Option<u32> {
        let server = self.server()?;
        match self.db.item(&server.info.id, season) {
            Ok(Some(item)) => item.index_number,
            Ok(None) => None,
            Err(error) => {
                tracing::warn!(%error, "读取季号失败，hero 文案省略季部分");
                None
            }
        }
    }

    /// 只在这一条**不在缓存里**时写它（`NextUp` 的响应字段不全：没有图片 / 时长）。
    ///
    /// 季不在缓存里时不写这一集：那会留下一条**孤儿行**（父项不存在，任何按父项
    /// 的查询都看不到它，起播也回不到剧集）。归属校验已经要求季在缓存里，所以正常
    /// 路径不会走到这个分支；真的走到时只保留内存里的结论。
    fn cache_item_if_missing(&self, item: &MediaItem) -> Result<(), AppError> {
        let Some(server) = self.server() else {
            return Ok(());
        };
        if self.db.item(&server.info.id, &item.id)?.is_some() {
            return Ok(());
        }
        let season_cached = match item.parent_id.as_ref() {
            Some(season) => self.db.item(&server.info.id, season)?.is_some(),
            None => false,
        };
        if !season_cached {
            tracing::debug!(
                episode = item.id.as_str(),
                "季不在缓存里，NextUp 的集只留在内存结论里（不写孤儿行）"
            );
            return Ok(());
        }
        self.db.upsert_items(
            &server.info.id,
            std::slice::from_ref(item),
            nova_storage::unix_now(),
        )?;
        Ok(())
    }

    fn set_next_up(&self, series_id: &str, episode: views::NextUpEpisode) {
        lock(&self.next_up).insert(series_id.to_owned(), episode);
        self.next_up_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// 清掉这部剧的 NextUp 结论（hero 退回本地规则）。
    fn clear_next_up(&self, series_id: &str) {
        if lock(&self.next_up).remove(series_id).is_some() {
            self.next_up_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// 缓存里已经不存在的 NextUp 集 → 清掉内存结论。
    ///
    /// `cache_children(complete)` 按完整列表删掉子树时，被删的可能正好是 hero 记着
    /// 的那一集：留着它首页 hero 会指向一条缓存里已经没有的条目，起播必失败。
    fn prune_next_up(&self) {
        let Some(server) = self.server() else {
            return;
        };
        // 先把 (剧集, 集) 拷出来再查库：不要拿着 `next_up` 的锁去拿数据库的锁。
        let entries: Vec<(String, nova_core::ItemId)> = lock(&self.next_up)
            .iter()
            .map(|(series, episode)| (series.clone(), episode.item.id.clone()))
            .collect();
        let stale: Vec<String> = entries
            .into_iter()
            .filter(|(_, episode)| !matches!(self.db.item(&server.info.id, episode), Ok(Some(_))))
            .map(|(series, _)| series)
            .collect();
        if stale.is_empty() {
            return;
        }
        {
            let mut cache = lock(&self.next_up);
            for series in &stale {
                cache.remove(series);
            }
        }
        self.next_up_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        tracing::debug!(
            count = stale.len(),
            "缓存里已删除 NextUp 的那一集，清掉内存结论"
        );
    }

    /// 用缓存构建媒体库页。
    ///
    /// `sort` 只影响本地缓存的条目顺序（见 [`views::LibrarySort`]），不参与查询。
    pub fn library(
        &self,
        library_id: &str,
        search: Option<&str>,
        sort: views::LibrarySort,
    ) -> Result<LibraryView, AppError> {
        let tabs = self.tabs();
        let tab = tabs
            .iter()
            .find(|tab| tab.id == library_id)
            .cloned()
            .unwrap_or_else(|| {
                let title = if library_id.is_empty() {
                    "全部"
                } else {
                    library_id
                };
                LibraryTab::new(library_id, title)
            });
        let Some(server) = self.server() else {
            return Ok(LibraryView {
                id: tab.id.clone(),
                title: tab.title.clone(),
                library_tabs: tabs,
                ..LibraryView::default()
            });
        };
        Ok(views::library_view(
            &self.db,
            &server.info.id,
            &tab,
            tabs,
            search,
            sort,
            &self.scrape_settings(),
        )?)
    }

    /// 用缓存构建搜索结果页（离线可用；输入时的即时反馈也走这里）。
    pub fn search_view(&self, term: &str, limit: usize) -> Result<SearchView, AppError> {
        match self.server() {
            Some(server) => Ok(views::search_view(
                &self.db,
                &server.info.id,
                term,
                limit,
                &self.scrape_settings(),
            )?),
            None => Ok(SearchView::from_cards(term, Vec::new())),
        }
    }

    /// 本地缓存里匹配 `term` 的条目总数（不受搜索上限截断，R6-10）。
    ///
    /// 服务端搜索只返回前 `limit` 条，且实测 `TotalRecordCount` 也可能等于
    /// 返回条数；结果头要提示“显示前 N 部”就需要一个可信的总数下限，
    /// 本地缓存是现成的（离线时也是唯一来源）。
    pub fn search_count(&self, term: &str) -> usize {
        let Some(server) = self.server() else {
            return 0;
        };
        self.db
            .search_item_count(&server.info.id, views::search_kinds(), term)
            .unwrap_or_else(|error| {
                tracing::warn!(%error, term, "本地搜索计数失败");
                0
            })
    }

    /// 用缓存构建详情页。
    pub fn detail(&self, item_id: &str) -> Result<Option<DetailView>, AppError> {
        let Some(server) = self.server() else {
            return Ok(None);
        };
        Ok(views::detail_view(
            &self.db,
            &server.info.id,
            item_id,
            &self.scrape_settings(),
        )?)
    }

    /// 切换「我的列表」的本地状态，返回切换后的状态。
    pub fn toggle_mylist(&self, item_id: &str) -> Result<bool, AppError> {
        let Some(server) = self.server() else {
            return Err(AppError::Config("还没有连接服务器".to_string()));
        };
        Ok(self
            .db
            .toggle_mylist(&server.info.id, &nova_core::ItemId::new(item_id))?)
    }

    /// 用缓存构建播放外壳。
    pub fn player(&self, item_id: &str) -> Result<Option<PlayerShellView>, AppError> {
        let Some(server) = self.server() else {
            return Ok(None);
        };
        Ok(views::player_view(&self.db, &server.info.id, item_id)?)
    }

    /// 用缓存构建播放外壳（偏好由调用方读好：起播路径只读一次偏好）。
    pub fn player_with_preferences(
        &self,
        item_id: &str,
        prefs: &UserPreferences,
    ) -> Result<Option<PlayerShellView>, AppError> {
        let Some(server) = self.server() else {
            return Ok(None);
        };
        Ok(views::player_view_with_preferences(
            &self.db,
            &server.info.id,
            item_id,
            prefs,
        )?)
    }

    /// 界面图片键 → 具体请求（条目没有这张图时返回 `None`）。
    ///
    /// 服务端图片走 `ImageSpec::from_key`，刮削图片走 `scrape::image_spec`
    /// （地址在 `scrape_cache` 里，合成 URL 换成 `nova-scrape://`，不带服务器令牌）。
    pub fn image_spec(&self, key: &ImageKey) -> Option<ImageSpec> {
        let server = self.server()?;
        match key.kind {
            nova_ui::ImageKind::ScrapedPoster
            | nova_ui::ImageKind::ScrapedBackdrop
            | nova_ui::ImageKind::ScrapedThumb => {
                scrape::image_spec(&self.db, &server.info.id, key, &self.scrape_settings())
            }
            nova_ui::ImageKind::Poster
            | nova_ui::ImageKind::Backdrop
            | nova_ui::ImageKind::Logo
            | nova_ui::ImageKind::Thumb => {
                let item = match self.db.item(
                    &server.info.id,
                    &nova_core::ItemId::new(key.item_id.clone()),
                ) {
                    Ok(Some(item)) => item,
                    Ok(None) => return None,
                    Err(error) => {
                        tracing::warn!(%error, "读取条目失败，跳过图片");
                        return None;
                    }
                };
                ImageSpec::from_key(key, &item)
            }
        }
    }

    /// 刮削是否生效：偏好里的开关，或（仅 debug 构建）调试通道的覆盖开关。
    ///
    /// 这是**唯一**的开关读取点：所有网络入口先过它，关闭时一个请求都不发。
    /// 生效值 = `pref_scrape_enabled() || scrape_override()`。
    pub fn scrape_enabled(&self) -> bool {
        self.pref_scrape_enabled() || self.scrape_override.load(Ordering::SeqCst)
    }

    /// 落库真值（用户偏好里的开关，也是设置页开关显示的值）。
    pub fn pref_scrape_enabled(&self) -> bool {
        self.scrape_enabled.load(Ordering::SeqCst)
    }

    /// 立刻改运行时生效值（**不写库**），返回是否真的变了。
    ///
    /// 设置页的开关是乐观更新：界面先按新值重贴（关掉时 overlay 立刻消失），
    /// 写库在后台做；写失败再由 [`Local::set_scrape_pref`] 回滚到真实值。
    pub fn set_scrape_pref(&self, enabled: bool) -> bool {
        self.scrape_enabled.swap(enabled, Ordering::SeqCst) != enabled
    }

    /// 取一个写库请求序号（发后台任务前调用）。序号单调递增。
    pub fn begin_scrape_write(&self) -> u64 {
        self.scrape_write_seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// 最近一次写库请求的序号。
    pub fn scrape_write_seq(&self) -> u64 {
        self.scrape_write_seq.load(Ordering::SeqCst)
    }

    /// 把一次后台写库结果落地：只有**最近一次**请求的结果算数。
    ///
    /// 乱序回来的旧结果返回 `false` 且不改运行时值——否则旧请求的 `actual`
    /// （失败回滚 / 成功真值）会把后发请求的乐观值或新真值盖回去。
    pub fn apply_scrape_result(&self, seq: u64, actual: bool) -> bool {
        if seq != self.scrape_write_seq() {
            return false;
        }
        self.set_scrape_pref(actual);
        true
    }

    /// 把刮削偏好写进本地库（后台线程调用；不碰 `Local.preferences` 启动快照）。
    pub fn persist_scrape_enabled(&self, enabled: bool) -> Result<(), AppError> {
        crate::settings::set_scrape_enabled(&self.db, enabled).map(|_preferences| ())
    }

    /// 设置页视图：开关的两个口径 + TMDB key 状态 + 凭证后端 + 来源许可。
    ///
    /// 不碰 `server()`：离线也能打开设置页。`error` 由 `ui.rs` 补（它持有上一次
    /// 写库 / 写密钥环的失败文案）。
    pub fn settings_view(&self) -> SettingsView {
        let tmdb_key_set = self.tmdb_key_set();
        let tmdb_key_source = self.tmdb_key_source;
        SettingsView {
            scrape_enabled: self.scrape_enabled(),
            pref_scrape_enabled: self.pref_scrape_enabled(),
            override_enabled: self.scrape_override(),
            tmdb_key_set,
            tmdb_key_source: tmdb_key_source.into(),
            tmdb_rows: crate::settings::tmdb_rows(&self.db),
            credentials_persistent: self.credentials_persistent,
            credential_note: self.credential_note.clone(),
            // 内置 key 时状态行只说明「已内置于本构建」：不提密钥环、不带长度 /
            // 前缀，用户没有输入区可操作。
            key_status: if tmdb_key_source == crate::tmdb_key::KeySource::Builtin {
                crate::settings::BUILTIN_KEY_STATUS.to_owned()
            } else {
                crate::settings::key_status(
                    tmdb_key_set,
                    self.credentials_persistent,
                    self.credential_note.as_deref(),
                )
            },
            tmdb_notice: crate::scrape::TMDB_NOTICE.to_owned(),
            credits: nova_ui::credit_links(),
            error: None,
            key_error: None,
            // 导出结果只活在 UI 层（`Shell`），`Local` 不持有也不落库。
            crash_export: None,
        }
    }

    /// 调试开关当前是否打开（`view.detail.scrape.override` 用）。
    pub fn scrape_override(&self) -> bool {
        self.scrape_override.load(Ordering::SeqCst)
    }

    /// 打开 / 关闭调试用的刮削开关，返回是否真的变了。
    ///
    /// **不写 `preferences`、不写密钥环、不产生文件**：真机验收可以在真实数据目录上
    /// 开它，退出进程就恢复成偏好里的值（默认关）。
    #[cfg(debug_assertions)]
    pub fn set_scrape_override(&self, enable: bool) -> bool {
        let previous = self.scrape_override.swap(enable, Ordering::SeqCst);
        if previous != enable {
            tracing::info!(enable, "调试通道切换了刮削开关（只写内存）");
        }
        previous != enable
    }

    /// 测试专用：把刮削来源地址指向 wiremock。
    ///
    /// 生产路径永远是 [`nova_scrape::BaseUrls::default`]；只在测试里、在 `Arc` 包起来
    /// 之前调用，用来覆盖「关闭开关时编排入口一个请求都不发」。
    #[cfg(test)]
    pub fn set_scrape_bases(&mut self, bases: nova_scrape::BaseUrls) {
        self.scrape_bases = bases;
    }

    /// 当前生效的刮削配置（开关 + key + 来源地址）。
    pub fn scrape_settings(&self) -> ScrapeSettings {
        ScrapeSettings {
            enabled: self.scrape_enabled(),
            tmdb_key: self.tmdb_key(),
            bases: self.scrape_bases.clone(),
            rate_limits: nova_scrape::RateLimits::default(),
        }
    }

    /// TMDB key 的明文（拼 `ScrapeSettings` 用；只在这一处取明文）。
    ///
    /// 缓存为空 = 没设置 key：TMDB 来源既不请求也不参与显示（免 key 的 TVmaze /
    /// 维基照常工作）。
    pub fn tmdb_key(&self) -> Option<String> {
        lock(&self.tmdb_key)
            .as_ref()
            .map(|key| key.expose().to_owned())
    }

    /// 密钥环里有没有 TMDB key（**不带明文**，设置页 / 调试快照用它）。
    pub fn tmdb_key_set(&self) -> bool {
        lock(&self.tmdb_key).is_some()
    }

    /// 生效 key 的来源（`view.settings.tmdb_key_source`；**不带明文**）。
    pub fn tmdb_key_source(&self) -> crate::tmdb_key::KeySource {
        self.tmdb_key_source
    }

    /// 换内存里的 TMDB key（`None` = 没有）。返回是否真的变了。
    ///
    /// 只改缓存，**不写密钥环**：写操作在后台（`crate::settings::save_key` /
    /// `delete_key`），结果由 [`Local::apply_key_result`] 在 UI 线程上落地。
    pub fn set_tmdb_key(&self, key: Option<SecretString>) -> bool {
        let mut cached = lock(&self.tmdb_key);
        let changed =
            cached.as_ref().map(SecretString::expose) != key.as_ref().map(SecretString::expose);
        *cached = key;
        changed
    }

    /// 清掉内存里的 TMDB key（删除流程的落地动作）。
    pub fn clear_tmdb_key(&self) -> bool {
        self.set_tmdb_key(None)
    }

    /// 取一个 key 写入请求序号（发后台任务前调用）。序号单调递增。
    pub fn begin_key_write(&self) -> u64 {
        self.key_write_seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// 最近一次 key 写入请求的序号。
    pub fn key_write_seq(&self) -> u64 {
        self.key_write_seq.load(Ordering::SeqCst)
    }

    /// 把一次后台 key 操作的结果落地：只有**最近一次**请求的结果算数。
    ///
    /// 连点保存 / 删除时旧请求可能后到，它的 `key` 会把新状态盖回去；乱序的旧结果
    /// 返回 `false` 且不改缓存（`Shell` 也就不重贴）。
    pub fn apply_key_result(&self, seq: u64, key: Option<SecretString>) -> bool {
        if seq != self.key_write_seq() {
            return false;
        }
        // 内置 key 的构建里 key 是编译期固定的：后台结果（哪怕序号最新）也不能覆盖。
        // 这里连 `set_tmdb_key` 都不调——key 不变，也就不会连带 purge 掉 TMDB 行。
        if self.tmdb_key_source == crate::tmdb_key::KeySource::Builtin {
            tracing::debug!("内置 key 的构建：丢弃写 TMDB key 的后台结果");
            return false;
        }
        self.set_tmdb_key(key);
        true
    }

    /// 一批条目 → 去重后的 id（刮削 overlay 的查询参数）。
    pub fn item_ids(&self, items: &[MediaItem]) -> Vec<nova_core::ItemId> {
        views::item_ids(items)
    }

    /// 读一批条目的刮削结果（**不含**集剧照，列表页用）。
    pub fn overlay(&self, ids: &[nova_core::ItemId]) -> Overlay {
        let Some(server) = self.server() else {
            return Overlay::empty();
        };
        Overlay::load(&self.db, &server.info.id, ids, &self.scrape_settings())
    }

    /// 读一批条目的完整刮削结果（含集剧照，详情页用）。
    pub fn overlay_detail(&self, ids: &[nova_core::ItemId]) -> Overlay {
        let Some(server) = self.server() else {
            return Overlay::empty();
        };
        Overlay::load_detail(&self.db, &server.info.id, ids, &self.scrape_settings())
    }

    /// 缓存里的条目（不存在 / 读失败时为 `None`）。
    pub fn cached_item(&self, id: &nova_core::ItemId) -> Option<MediaItem> {
        let server = self.server()?;
        match self.db.item(&server.info.id, id) {
            Ok(item) => item,
            Err(error) => {
                tracing::warn!(%error, "读取条目失败");
                None
            }
        }
    }

    /// 现在该不该为这条刮一次；`None` 时一个请求都不发。
    ///
    /// `needs_stills`：当前可见的集里有没有缺剧照的（由调用方按选集数据判断）。
    pub fn scrape_plan(&self, item: &MediaItem, needs_stills: bool) -> Option<ScrapePlan> {
        let server = self.server()?;
        scrape::plan(
            &self.db,
            &server.info.id,
            item,
            &self.scrape_settings(),
            nova_storage::unix_now(),
            needs_stills,
        )
    }

    /// 按来源（或时间）清刮削缓存，连同图片文件一起删。返回删掉的行数。
    pub fn purge_scrape(
        &self,
        source: nova_storage::ScrapeSource,
        before: Option<i64>,
    ) -> Result<usize, AppError> {
        scrape::purge(&self.db, &self.image_cache, source, before)
    }

    /// 写条目缓存（幂等批量）。
    ///
    /// `snapshot` 是这次刷新开始时取的服务器取样（[`Local::server_snapshot`]）：
    /// 代次已经变了（刷新期间切了服务器）就整份丢弃，一条都不写。
    pub fn cache_items(
        &self,
        snapshot: ServerSnapshot,
        items: &[MediaItem],
    ) -> Result<(), AppError> {
        let Some(server) = self.snapshot_server(&snapshot, "cache_items") else {
            return Ok(());
        };
        self.db
            .upsert_items(&server, items, nova_storage::unix_now())?;
        Ok(())
    }

    /// 用服务端「继续观看」的顺序整体覆盖缓存里的顺序（见
    /// [`Database::set_resume_order`]）。
    ///
    /// 返回写入顺序的行数；没有服务器时是空操作。只在 Resume **成功**后调用：
    /// 服务端这次没返回的条目会被清掉顺序（掉到这一行末尾）。顺序只影响
    /// 「继续观看」一行，不碰 `updated_at` / `date_created`，也不改变任何条目的库归属。
    pub fn set_resume_order(
        &self,
        snapshot: ServerSnapshot,
        ordered: &[nova_core::ItemId],
    ) -> Result<usize, AppError> {
        let Some(server) = self.snapshot_server(&snapshot, "set_resume_order") else {
            return Ok(0);
        };
        Ok(self.db.set_resume_order(&server, ordered)?)
    }

    /// 写搜索结果条目（幂等批量）。
    ///
    /// 与 [`Local::cache_items`]（列表刷新，媒体库归属的权威来源）的区别：搜索结果里
    /// 的 `ParentId` 是服务端的**物理父项**（Emby 可能是子文件夹 / 合集，搜索响应
    /// 甚至不带 `ParentId`），拿它覆盖缓存会让条目从当前媒体库消失（体检 R4-3）。
    pub fn cache_search_items(
        &self,
        snapshot: ServerSnapshot,
        items: &[MediaItem],
    ) -> Result<(), AppError> {
        let Some(server) = self.snapshot_server(&snapshot, "cache_search_items") else {
            return Ok(());
        };
        let items: Vec<MediaItem> = items
            .iter()
            .map(|item| keep_library_membership(&self.db, &server, item))
            .collect();
        self.db
            .upsert_items(&server, &items, nova_storage::unix_now())?;
        Ok(())
    }

    /// 写单条条目与它的可播放版本（详情页按需刷新用）。
    ///
    /// 详情接口给的 `ParentId` 是物理父项，不是媒体库归属；直接覆盖缓存会让条目
    /// 从当前媒体库消失，返回时同一下标换成另一部片（体检 R4-3）。
    pub fn cache_item_and_sources(
        &self,
        snapshot: ServerSnapshot,
        item: &MediaItem,
        sources: &[MediaSource],
    ) -> Result<(), AppError> {
        let Some(server) = self.snapshot_server(&snapshot, "cache_item_and_sources") else {
            return Ok(());
        };
        let item = keep_library_membership(&self.db, &server, item);
        self.db.upsert_items(
            &server,
            std::slice::from_ref(&item),
            nova_storage::unix_now(),
        )?;
        self.db.upsert_sources(&server, sources)?;
        Ok(())
    }

    /// 退出播放后回拉服务端观看状态：只更新缓存里这条条目的观看状态。
    ///
    /// 只回填缓存里已有条目的观看状态（`Database::update_item_watch_state` 只读
    /// `user_data`，不会用单条详情响应覆盖 images / runtime 等字段）。排序用的列
    /// （`date_created`）与 `updated_at` 都不动，所以「最近添加」不会被一次播放打乱；
    /// 回拉会**置顶**（写 `resume_rank`，刚播完的排到「继续观看」第一），下一次
    /// 刷新成功后仍以服务端 Resume 顺序为准。条目不在缓存里时是空操作。
    pub fn refresh_item_watch_state(
        &self,
        snapshot: ServerSnapshot,
        item: &MediaItem,
    ) -> Result<(), AppError> {
        let Some(server) = self.snapshot_server(&snapshot, "refresh_item_watch_state") else {
            return Ok(());
        };
        self.db.update_item_watch_state(&server, item)?;
        Ok(())
    }

    /// 写一个容器的**直接子项**（剧集 → 季，季 → 集）。
    ///
    /// `complete` 决定清理语义：
    /// - `false`（分页 / 部分成功）：只 upsert，一条都不删；
    /// - `true`（`children()` 一次给了完整列表）：父项下本地有、这次没返回的直接
    ///   子项要删，并且**连同子树一起删**（季被删时它的集一起走，否则那些集会
    ///   作为孤儿行继续出现在其它列表里）。
    ///
    /// 删除范围严格限定在 `parent` 的直接子项：不碰别的季、别的剧集。
    ///
    /// 不走 `keep_library_membership`：季 / 集的父项就是播放层级（服务端为准，
    /// `children()` 的 `parent_hint` 已经把缺失的 `ParentId` 补上），这里再把父项
    /// 统一写成 `parent`，保证“能按父项查出来”与“能按父项清理”是同一个集合。
    pub fn cache_children(
        &self,
        snapshot: ServerSnapshot,
        parent: &nova_core::ItemId,
        items: &[MediaItem],
        complete: bool,
    ) -> Result<(), AppError> {
        let Some(server) = self.snapshot_server(&snapshot, "cache_children") else {
            return Ok(());
        };
        let items: Vec<MediaItem> = items
            .iter()
            .map(|item| {
                let mut item = item.clone();
                if item.parent_id.as_ref() != Some(parent) {
                    item.parent_id = Some(parent.clone());
                }
                item
            })
            .collect();
        self.db
            .upsert_items(&server, &items, nova_storage::unix_now())?;
        if !complete {
            return Ok(());
        }
        let kept: std::collections::HashSet<&str> =
            items.iter().map(|item| item.id.as_str()).collect();
        let stale: Vec<nova_core::ItemId> = self
            .db
            .child_ids(&server, parent, &[])?
            .into_iter()
            .filter(|id| !kept.contains(id.as_str()))
            .collect();
        if stale.is_empty() {
            return Ok(());
        }
        let removed = self.db.delete_item_trees(&server, &stale)?;
        tracing::debug!(
            parent = parent.as_str(),
            count = stale.len(),
            removed,
            "清理容器下已消失的子项"
        );
        // 删掉的子树里可能正好是 hero 记着的那一集。
        self.prune_next_up();
        Ok(())
    }

    /// 用缓存构建剧集的选集数据（季列表 + 默认季的集）；不是剧集时返回 `None`。
    pub fn series_episodes(
        &self,
        series_id: &str,
    ) -> Result<Option<views::SeriesEpisodes>, AppError> {
        let Some(server) = self.server() else {
            return Ok(None);
        };
        Ok(views::series_episodes(
            &self.db,
            &server.info.id,
            series_id,
        )?)
    }

    /// 同 [`Local::series_episodes`]，但显式指定选中季（切季用）。
    pub fn series_episodes_selected(
        &self,
        series_id: &str,
        selected: Option<&str>,
    ) -> Result<Option<views::SeriesEpisodes>, AppError> {
        let Some(server) = self.server() else {
            return Ok(None);
        };
        let selected = selected.map(nova_core::ItemId::new);
        Ok(views::series_episodes_selected(
            &self.db,
            &server.info.id,
            series_id,
            selected.as_ref(),
        )?)
    }

    /// 把 provider 当前看到的服务器信息写回本地库。
    ///
    /// 关键点：从令牌恢复的会话里 `user_name` 是空串，不能用它覆盖登录时存下的名字。
    /// 收 `&dyn MediaProvider`：刷新路径只需要 `server_info()`，不必要求具体类型。
    pub fn persist_info(&self, provider: &dyn MediaProvider) -> Result<(), AppError> {
        let mut info = provider.server_info();
        let stored = self.db.server(&info.id)?;
        if let Some(stored) = &stored {
            if info.auth.user_name().is_some_and(str::is_empty) {
                if let Some(name) = stored
                    .info
                    .auth
                    .user_name()
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned)
                {
                    info.auth = match &info.auth {
                        AuthState::Authorized { credential_key, .. } => AuthState::Authorized {
                            user_name: name,
                            credential_key: credential_key.clone(),
                        },
                        other => other.clone(),
                    };
                }
            }
        }
        let changed = match &stored {
            Some(stored) => {
                stored.info.user_id != info.user_id
                    || stored.info.name != info.name
                    || stored.info.version != info.version
                    || stored.info.kind != info.kind
                    || stored.info.auth != info.auth
            }
            None => true,
        };
        if changed {
            self.db.upsert_server(&info, nova_storage::unix_now())?;
            tracing::debug!(server = info.id.as_str(), "服务器信息有变化，已写回本地库");
        }
        Ok(())
    }

    /// 应用内登录成功后接管新会话：写 SQLite、替换 provider 与选中服务器。
    ///
    /// 数据库是主记录；`created_at` 已存在时保持不变。成功后状态置为
    /// [`Status::Connected`]，媒体库列表清空（等刷新重建）。
    pub fn adopt_server(
        &self,
        provider: Provider,
        info: &nova_core::ServerInfo,
    ) -> Result<(), AppError> {
        let now = nova_storage::unix_now();
        // 先读旧行拿 created_at（upsert 不改它），再写新信息。
        let created_at = self
            .db
            .server(&info.id)?
            .map(|stored| stored.created_at)
            .unwrap_or(now);
        self.db.upsert_server(info, now)?;
        // 接管新会话也是一次“换服务器”：让还在飞的旧结果（刷新 / 刮削 / 详情）
        // 全部作废，不能写进这台新服务器。
        self.server_generation.fetch_add(1, Ordering::SeqCst);
        *lock(&self.server) = Some(nova_storage::StoredServer {
            info: info.clone(),
            created_at,
            last_seen_at: now,
        });
        *lock(&self.provider) = Some(Arc::new(provider));
        self.set_libraries(Vec::new());
        // 添加 / 登录成功的那台就是「当前服务器」：不记下来的话，下次启动在多台
        // 服务器之间还得回退去猜（用户在界面里刚选的就是它）。
        if let Err(error) = crate::settings::set_active_server(&self.db, Some(info.id.as_str())) {
            tracing::warn!(%error, "记录当前服务器失败（下次启动会重新选）");
        }
        self.set_status(Status::Connected {
            server: info.name.clone(),
            base_url: info.base_url.clone(),
        });
        Ok(())
    }

    /// 记下「上次使用的服务器」（写 `prefs.active_server_id`），**不切当前会话**。
    ///
    /// 只改启动时看的那条记录；运行期要真的换服务器用 [`Local::switch_server`]
    /// （它内部也会调这个语义的写库）。`id` 不要求已保存在本机——记录指向不存在的
    /// 服务器时，下次启动按 [`select_server`] 的回退规则重新选一台。
    pub fn set_active_server(&self, id: &ServerId) -> Result<(), AppError> {
        crate::settings::set_active_server(&self.db, Some(id.as_str()))?;
        Ok(())
    }

    /// 当前服务器是从本机 **servers 表里选出来的那台**（没有选出来时 `None`）。
    ///
    /// 与 `prefs.active_server_id` 不完全等价：偏好里可以有记录而本机没有这台
    /// 服务器（选都不选得出来），这里只报真的在用的那台。
    pub fn active_server_id(&self) -> Option<ServerId> {
        self.server_id()
    }

    /// 本机保存的全部服务器（调试通道的 `servers` 命令用）。
    pub fn saved_servers(&self) -> Result<Vec<StoredServer>, AppError> {
        Ok(self.db.servers()?)
    }

    /// 切到本机已保存的另一台服务器（调试通道的 `server` 命令用）。
    ///
    /// 用库里存的服务器信息重建 provider；令牌在凭证存储里就用，不在就退化为
    /// [`Status::MissingToken`]（与启动路径同一套判定，见 [`build_session`]）。
    /// 不动 servers 表、不写凭证；选中的这台同时被记为「上次使用」。
    /// 本机没有这个 id 时返回 [`AppError::Config`]（不改任何状态）。
    pub fn switch_server(&self, id: &ServerId) -> Result<(), AppError> {
        let stored = self
            .db
            .server(id)?
            .ok_or_else(|| AppError::Config(format!("本机没有保存服务器 {}", id.as_str())))?;
        let (provider, status) =
            build_session(&stored, &self.credentials, self.credential_note.as_deref());
        // 校验通过、真要换会话了才推进代次：还在飞的刷新 / 刮削 / 详情回写据此作废
        // （见 [`ServerSnapshot`]）。id 不存在时上面已经返回，不动代次。
        self.server_generation.fetch_add(1, Ordering::SeqCst);
        *lock(&self.libraries) = libraries_for(&self.db, Some(&stored));
        *lock(&self.server) = Some(stored);
        *lock(&self.provider) = provider.map(Arc::new);
        if let Err(error) = crate::settings::set_active_server(&self.db, Some(id.as_str())) {
            tracing::warn!(%error, "记录当前服务器失败（下次启动会重新选）");
        }
        self.set_status(status);
        tracing::info!(server = id.as_str(), "切换了当前服务器");
        Ok(())
    }

    /// 取一份「当前是哪台服务器」的取样（代次 + 服务器 id）。
    ///
    /// 异步任务开始时取一次，每次写库 / 写界面之前用 [`Local::still_current`] 比对；
    /// 写库时用取样里的服务器 id（而不是写这一刻的 `self.server()`），旧服务器的数据
    /// 永远不会落到新服务器名下。
    pub fn server_snapshot(&self) -> ServerSnapshot {
        ServerSnapshot {
            generation: self.server_generation.load(Ordering::SeqCst),
            server: self.server_id(),
        }
    }

    /// 服务器代次（切服务器 / 接管新会话时 +1）。
    ///
    /// 异步结果落地时用它跟消息里带的代次比对；要写库时用 [`Local::server_snapshot`]
    /// 拿取样（同时带服务器 id）。
    pub fn server_generation(&self) -> u64 {
        self.server_generation.load(Ordering::SeqCst)
    }

    /// 取样之后没换过服务器吗？
    pub fn still_current(&self, snapshot: &ServerSnapshot) -> bool {
        self.server_generation.load(Ordering::SeqCst) == snapshot.generation
    }

    /// 发起一次刷新：分配并返回这次刷新的代次。
    ///
    /// 调用方（`ui::Shell::spawn_refresh_with`、`refresh::refresh*` 的直接调用方）
    /// 要把返回值一路带着：刷新写状态时用 [`Local::set_refresh_status`] 比对，
    /// 落地时用 [`Local::is_current_refresh`] 丢弃旧结论。
    pub fn begin_refresh(&self) -> u64 {
        self.refresh_generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// 最新一次刷新的代次。
    pub fn refresh_generation(&self) -> u64 {
        self.refresh_generation.load(Ordering::SeqCst)
    }

    /// 这个代次的刷新仍是最新一次吗？
    pub fn is_current_refresh(&self, generation: u64) -> bool {
        self.refresh_generation() == generation
    }

    /// 刷新写状态：只有仍是最新一次时才写（并广播给状态监听器）。
    ///
    /// 返回是否真的写进去了。过期的刷新既不写 `Local`，也不发 `UiMessage::Status`：
    /// 它的失败结论不能把新刷新刚写下的 `Connected` 顶掉（横幅会闪一次失败）。
    pub fn set_refresh_status(&self, generation: u64, status: Status) -> bool {
        if !self.is_current_refresh(generation) {
            tracing::info!(
                generation,
                current = self.refresh_generation(),
                "刷新已被更新的一次顶掉，丢弃它的状态"
            );
            return false;
        }
        self.set_status(status);
        true
    }

    /// 写回前的唯一入口：代次不一致就返回 `None`（调用方按“整份丢弃”处理），
    /// 否则给出**取样时那台**服务器的 id。
    fn snapshot_server(&self, snapshot: &ServerSnapshot, what: &str) -> Option<ServerId> {
        if !self.still_current(snapshot) {
            tracing::debug!(what, "刷新期间切了服务器，丢弃旧服务器的写回");
            return None;
        }
        snapshot.server.clone()
    }

    /// 丢掉与「当前这台服务器」绑定的内存缓存：hero 下一集、服务端 `NextUp` 结论、
    /// 调试通道的强制离线槽。
    ///
    /// [`Local::switch_server`] 只管会话（provider / status / 媒体库），不做清理：
    /// 缓存留着的话，首页 hero 会拿旧服务器的 NextUp 结论去拼新服务器的条目。切
    /// 服务器的调用方**在 `switch_server` 之后**调它（见 `Shell::debug_switch_server`）。
    pub fn forget_home_caches(&self) {
        *lock(&self.hero_play) = None;
        lock(&self.next_up).clear();
        self.next_up_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *lock(&self.offline_saved) = None;
    }

    /// 调试通道强制离线：把连接状态换成"刷新失败"（它被当作离线，见
    /// [`Status::is_connected`]），关掉时放回原来的状态。
    ///
    /// 返回是否真的变了。**只在内存里**：不写偏好、不写库。
    #[cfg(debug_assertions)]
    pub fn set_offline(&self, enable: bool) -> bool {
        let saved = if enable {
            let mut slot = lock(&self.offline_saved);
            if slot.is_some() {
                return false;
            }
            let previous = self.status();
            *slot = Some(previous);
            None
        } else {
            lock(&self.offline_saved).take()
        };
        if enable {
            self.set_status(Status::RefreshFailed {
                message: "调试通道已强制离线（{\"cmd\":\"offline\",\"enable\":false} 恢复）"
                    .to_owned(),
                kind: RefreshFailure::Retryable,
            });
            true
        } else if let Some(previous) = saved {
            self.set_status(previous);
            true
        } else {
            false
        }
    }

    /// 是否处于调试通道强制离线。
    pub fn offline(&self) -> bool {
        lock(&self.offline_saved).is_some()
    }

    /// 标记会话过期并写回 SQLite，让下次启动直接显示“登录已过期”。
    pub fn mark_expired(&self) {
        let Some(server) = self.server() else {
            return;
        };
        let user_name = self
            .provider()
            .and_then(|provider| provider.server_info().auth.user_name().map(str::to_owned))
            .or_else(|| server.info.auth.user_name().map(str::to_owned))
            .unwrap_or_default();
        let mut info = server.info.clone();
        info.auth = AuthState::Expired {
            user_name: user_name.clone(),
        };
        if let Err(error) = self.db.upsert_server(&info, nova_storage::unix_now()) {
            tracing::warn!(%error, "写回过期状态失败");
        }
        self.set_status(Status::Expired {
            url: info.base_url.clone(),
        });
        tracing::warn!(server = info.id.as_str(), user = user_name, "会话已过期");
    }

    /// 以 trait object 形式取 provider（图片下载适配器只需要 `MediaProvider`）。
    pub fn provider_dyn(&self) -> Option<Arc<dyn MediaProvider>> {
        self.provider()
            .map(|provider| provider as Arc<dyn MediaProvider>)
    }

    /// 服务器标识（测试与诊断用）。
    pub fn server_id(&self) -> Option<ServerId> {
        self.server().map(|server| server.info.id)
    }

    /// 数据目录里的数据库路径。
    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("nova.db")
    }

    /// 图片缓存目录。
    pub fn images_dir(&self) -> &Path {
        self.image_cache.dir()
    }
}

/// 详情 / 搜索结果写缓存时，保住列表刷新（`refresh`）建立的**媒体库归属**。
///
/// `MediaItem.parent_id` 在本应用里同时承担两件事：播放层级（集→季→剧集）与
/// 媒体库归属（电影 / 剧集→库）。列表刷新按 `ParentId=<库>` 查询，写下的归属就是
/// 事实；详情 / 搜索接口给的却是服务端的物理父项（Emby 里可能是子文件夹或合集，
/// 搜索响应甚至不带 `ParentId`）。直接覆盖会让条目从当前媒体库消失：返回库时
/// `scroll_y` 没变、同一下标却换成了另一部片（体检 R4-3）。
///
/// 季 / 集是真正的层级，仍跟随服务端（不能被这条规则挡住）。
fn keep_library_membership(db: &Database, server: &ServerId, item: &MediaItem) -> MediaItem {
    let mut item = item.clone();
    if !matches!(item.kind, MediaKind::Movie | MediaKind::Series) {
        return item;
    }
    if let Ok(Some(cached)) = db.item(server, &item.id) {
        if cached.parent_id.is_some() {
            if cached.parent_id != item.parent_id {
                tracing::debug!(
                    item = item.id.as_str(),
                    cached = ?cached.parent_id,
                    fresh = ?item.parent_id,
                    "详情 / 搜索的父项与库归属不同，保留库归属"
                );
            }
            item.parent_id = cached.parent_id;
        }
        // 入库时间不是这一条响应的事实：详情 / 搜索不带 `DateCreated`（`Fields` 没写
        // 就不给），用它的 `None` 盖掉缓存值会让刚点开的片在「最近添加」里掉到最后。
        // 缓存里已经有入库时间、新响应又没有时，保留缓存值（payload 与 `date_created`
        // 列因此不会各说各话）。
        if item.date_created.is_none() {
            item.date_created = cached.date_created;
        }
    }
    item
}

/// 选服务器：唯一一台用它；多台时用「上次使用」的那台（`prefs.active_server_id`）。
///
/// 应用内只提供「添加服务器」（Ctrl+N），没有在多台已保存的服务器之间切换的界面，
/// 所以启动必须自己挑一台、不能停在“选不出来”：
///
/// 1. 没有服务器 → [`Status::NoServer`]；
/// 2. 只有一台 → 用它；
/// 3. 多台 → `active` 指向其中一台就用它；记录为空 / 指向已删掉的服务器 → 回退到
///    `last_seen_at` 最新的那台（并列时 `created_at` 新的优先，再并列取 id 小的，
///    只为了保证同一个库每次启动结果一致）。
///
/// 回退选出来的那台由调用方写回 `active_server_id`，所以只有**记录失效后**的第一
/// 次启动会走回退。
fn select_server(
    servers: Vec<StoredServer>,
    active: Option<&str>,
) -> (Option<StoredServer>, Status) {
    if servers.is_empty() {
        return (None, Status::NoServer);
    }
    if let Some(active) = active {
        if let Some(found) = servers
            .iter()
            .find(|server| server.info.id.as_str() == active)
        {
            return (Some(found.clone()), Status::NoServer);
        }
    }
    let chosen = servers.into_iter().max_by(|a, b| {
        (a.last_seen_at, a.created_at)
            .cmp(&(b.last_seen_at, b.created_at))
            .then_with(|| b.info.id.as_str().cmp(a.info.id.as_str()))
    });
    (chosen, Status::NoServer)
}

/// 从一条服务器记录构造会话：provider + 启动时的 [`Status`]。
///
/// 启动（[`Local::open_with`]）与运行期切换（[`Local::switch_server`]）共用，
/// 保证两条路径的判定一致。构造失败不算启动失败，只退化为离线浏览。
fn build_session(
    stored: &StoredServer,
    credentials: &Arc<dyn CredentialStore>,
    credential_note: Option<&str>,
) -> (Option<Provider>, Status) {
    match build_provider(stored, credentials) {
        Ok(built) => {
            let token_present = credentials
                .get(built.credential_key())
                .ok()
                .flatten()
                .is_some_and(|token| !token.is_empty());
            let status = if token_present {
                // 只要凭证存储里有令牌就按已连接启动，交给后台刷新去验证：
                // 库里的 `Expired` 可能是上次真的 401，也可能是“本地曾经
                // 没有令牌”被误写下的。刷新成功会写回 `Authorized`，真 401
                // 再写回 `Expired`。
                Status::Connected {
                    server: stored.info.name.clone(),
                    base_url: stored.info.base_url.clone(),
                }
            } else if matches!(stored.info.auth, AuthState::Expired { .. }) {
                Status::Expired {
                    url: stored.info.base_url.clone(),
                }
            } else {
                Status::MissingToken {
                    url: stored.info.base_url.clone(),
                    note: credential_note.map(str::to_owned),
                }
            };
            (Some(built), status)
        }
        Err(error) => {
            tracing::warn!(%error, "无法构造 provider，退化为离线浏览");
            (
                None,
                Status::RefreshFailed {
                    message: format!("无法构造服务端会话：{error}"),
                    kind: RefreshFailure::Retryable,
                },
            )
        }
    }
}

/// 启动 / 切换时从库读回媒体库列表（离线时标签仍是真实库名）。
fn libraries_for(db: &Database, server: Option<&StoredServer>) -> Vec<Library> {
    let Some(stored) = server else {
        return Vec::new();
    };
    match db.libraries(&stored.info.id) {
        Ok(libraries) => libraries.into_iter().map(library_from_stored).collect(),
        Err(error) => {
            tracing::warn!(%error, "读取媒体库列表失败，离线标签退化为「全部」");
            Vec::new()
        }
    }
}

/// 构造 provider；设备标识按服务器派生（同一台服务器永远是同一个设备）。
fn build_provider(
    server: &StoredServer,
    credentials: &Arc<dyn CredentialStore>,
) -> Result<Provider, AppError> {
    let flavor = match server.info.kind {
        ServerKind::Jellyfin => Flavor::Jellyfin,
        ServerKind::Emby => Flavor::Emby,
    };
    let mut config = ProviderConfig::new(server.info.id.clone(), server.info.base_url.clone())
        .with_display_name(server.info.name.clone())
        .with_device(DeviceInfo::new(
            "Nova Desktop",
            format!("nova-desktop-{}", server.info.id.as_str()),
        ));
    // 上次登录时服务端给的用户标识：有它就不用每个进程都发一次 `GET /Users/Me`。
    if let Some(user_id) = server.info.user_id.clone().filter(|id| !id.is_empty()) {
        config = config.with_user_id(user_id);
    }
    Provider::new(flavor, config, Arc::clone(credentials)).map_err(AppError::from)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `nova_core::Library` → 存储层记录（schema v3 的 `libraries` 表）。
///
/// 显式转换而不是复用同一个结构体：`StoredLibrary` 是 `libraries` 表的持久化投影。
fn library_to_stored(library: &Library) -> nova_storage::StoredLibrary {
    nova_storage::StoredLibrary {
        id: library.id.clone(),
        name: library.name.clone(),
        kind: library.kind,
        collection_type: library.collection_type.clone(),
        item_count: library.item_count,
    }
}

/// 存储层记录 → `nova_core::Library`。
///
/// `StoredLibrary` 是 `libraries` 表的持久化投影，不是 `Library` 的别名：
/// 这里显式转换，避免把 SQL 列结构绑到共享领域模型上。
fn library_from_stored(library: nova_storage::StoredLibrary) -> Library {
    Library {
        id: library.id,
        name: library.name,
        kind: library.kind,
        collection_type: library.collection_type,
        item_count: library.item_count,
    }
}

#[cfg(test)]
mod tests {
    use nova_core::{
        AuthState, ImageSet, Language, MediaItem, MediaKind, ProviderIds, ServerId, ServerInfo,
        UserData,
    };

    use super::*;
    use crate::env::CredentialMode;

    fn info(id: &str) -> ServerInfo {
        ServerInfo {
            id: ServerId::new(id),
            kind: ServerKind::Jellyfin,
            name: "测试".to_owned(),
            base_url: "http://127.0.0.1:8096".to_owned(),
            version: None,
            user_id: None,
            auth: AuthState::Unauthorized,
            metadata_language: Language::undetermined(),
        }
    }

    fn stored(id: &str) -> StoredServer {
        StoredServer {
            info: info(id),
            created_at: 1,
            last_seen_at: 1,
        }
    }

    fn movie(id: &str, title: &str) -> MediaItem {
        MediaItem {
            parent_index_number: None,
            id: nova_core::ItemId::new(id),
            kind: MediaKind::Movie,
            title: title.to_owned(),
            sort_title: title.to_owned(),
            original_title: None,
            year: Some(2024),
            overview: None,
            genres: Vec::new(),
            runtime: None,
            parent_id: None,
            index_number: None,
            index_number_end: None,
            child_count: None,
            images: ImageSet::default(),
            user_data: UserData::default(),
            provider_ids: ProviderIds::default(),
            date_created: None,
        }
    }

    /// 选服务器：唯一一台直接用；多台用「上次使用」；记录失效时回退到最近连过的那台。
    #[test]
    fn server_selection_uses_the_last_used_one_instead_of_giving_up() {
        assert!(matches!(
            select_server(Vec::new(), None),
            (None, Status::NoServer)
        ));
        let (server, _) = select_server(vec![stored("a")], None);
        assert_eq!(server.as_ref().map(|s| s.info.id.as_str()), Some("a"));

        // 两台的 `last_seen_at` 都是 1：没有记录时按 created_at、再按 id 定，绝不返回 None。
        let two = vec![stored("a"), stored("b")];
        let (server, status) = select_server(two.clone(), None);
        assert_eq!(server.as_ref().map(|s| s.info.id.as_str()), Some("a"));
        assert!(matches!(status, Status::NoServer), "不再是“多台选不出来”");

        // 有记录就用记录里的那台（即使它不是最近连过的）。
        let mut older = stored("b");
        older.last_seen_at = 9;
        let two = vec![stored("a"), older];
        let (server, _) = select_server(two.clone(), Some("a"));
        assert_eq!(server.as_ref().map(|s| s.info.id.as_str()), Some("a"));

        // 记录指向已删掉的服务器：回退到 last_seen_at 最新的那台。
        let (server, _) = select_server(two, Some("gone"));
        assert_eq!(server.as_ref().map(|s| s.info.id.as_str()), Some("b"));
    }

    /// 两层代次各管一套号：`server_generation` 只在换服务器时 +1，
    /// `refresh_generation` 只在发起刷新时 +1（改名与 `server_generation` 并列之后，
    /// 别把两者当成同一个东西用）。
    #[test]
    fn refresh_and_server_generations_are_independent() {
        let dir = tempfile::tempdir().expect("临时目录");
        let env = Env {
            data_dir: dir.path().to_path_buf(),
            credentials: CredentialMode::Memory,
        };
        {
            let db = Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&info("srv-a"), 1).expect("写服务器");
        }
        let local = Local::open_with(&env, None).expect("打开状态目录");
        let server_before = local.server_generation();
        assert_eq!(local.refresh_generation(), 0);

        let first = local.begin_refresh();
        assert_eq!(first, 1, "代次从 1 开始（0 = 还没发起过刷新）");
        assert!(local.is_current_refresh(first));
        assert_eq!(
            local.server_generation(),
            server_before,
            "发起刷新不动服务器代次"
        );

        let second = local.begin_refresh();
        assert_eq!(second, first + 1);
        assert!(
            !local.is_current_refresh(first),
            "旧代次的刷新不再是最新一次"
        );
        assert_eq!(local.server_generation(), server_before, "仍然不动");
    }

    /// 两台服务器 + 上次使用记录 → 启动选中记录里的那台（回归：以前多台时报错、
    /// 用户既不能切换也不能删）。
    #[test]
    fn boot_picks_the_last_used_server_among_several() {
        let dir = tempfile::tempdir().expect("临时目录");
        let env = Env {
            data_dir: dir.path().to_path_buf(),
            credentials: CredentialMode::Memory,
        };
        {
            let db = Database::open(dir.path().join("nova.db")).expect("建库");
            let mut a = info("srv-a");
            a.name = "客厅".to_owned();
            let mut b = info("srv-b");
            b.name = "书房".to_owned();
            db.upsert_server(&a, 1).expect("写服务器 a");
            db.upsert_server(&b, 2).expect("写服务器 b");
            crate::settings::set_active_server(&db, Some("srv-a")).expect("写当前服务器");
        }
        let local = Local::open_with(&env, None).expect("打开状态目录");
        assert_eq!(
            local.active_server_id().map(|id| id.as_str().to_owned()),
            Some("srv-a".to_owned()),
            "应当用上次使用的那台（b 的 last_seen_at 更新也不行）"
        );
        assert!(local.server().is_some(), "选中了服务器就不能是“选不出来”");
    }

    /// 记录指向已删除的服务器 → 回退到最近连过的那台，并把回退结果写回记录
    /// （下次启动不再重新猜）。
    #[test]
    fn boot_falls_back_when_the_recorded_server_is_gone() {
        let dir = tempfile::tempdir().expect("临时目录");
        let env = Env {
            data_dir: dir.path().to_path_buf(),
            credentials: CredentialMode::Memory,
        };
        {
            let db = Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&info("srv-a"), 5).expect("写服务器 a");
            db.upsert_server(&info("srv-b"), 7).expect("写服务器 b");
            crate::settings::set_active_server(&db, Some("srv-deleted")).expect("写当前服务器");
        }
        let local = Local::open_with(&env, None).expect("打开状态目录");
        assert_eq!(
            local.active_server_id().map(|id| id.as_str().to_owned()),
            Some("srv-b".to_owned()),
            "记录失效时回退到 last_seen_at 最新的那台"
        );
        drop(local);

        // 回退结果已经落盘：把 b 的 last_seen 改成更旧（前面已经比 a 新，这里只验证
        // 记录确实写进了 prefs，而不是每次启动都重新算）。
        let db = Database::open(dir.path().join("nova.db")).expect("重开建库");
        let prefs = db.preferences().expect("读偏好");
        assert_eq!(prefs.active_server_id.as_deref(), Some("srv-b"));
    }

    /// GUI 里加第二台服务器（Ctrl+N → `adopt_server`）：当场切到新的那台，
    /// 并且重启后仍然是它（回归：以前下次启动就变成 Ambiguous 死胡同）。
    #[test]
    fn adding_a_second_server_wins_now_and_after_restart() {
        let dir = tempfile::tempdir().expect("临时目录");
        let env = Env {
            data_dir: dir.path().to_path_buf(),
            credentials: CredentialMode::Memory,
        };
        {
            let db = Database::open(dir.path().join("nova.db")).expect("建库");
            let mut first = info("srv-first");
            first.name = "客厅".to_owned();
            db.upsert_server(&first, 1).expect("写服务器");
            crate::settings::set_active_server(&db, Some("srv-first")).expect("写当前服务器");
        }
        let local = Local::open_with(&env, None).expect("打开状态目录");
        assert_eq!(
            local.active_server_id().as_ref().map(|id| id.as_str()),
            Some("srv-first")
        );

        // 用户在应用内添加第二台（登录成功走的就是 `adopt_server`）。
        let mut second = info("srv-second");
        second.name = "书房".to_owned();
        second.base_url = "http://127.0.0.1:8097".to_owned();
        let store: Arc<dyn CredentialStore> =
            crate::env::open_credentials(CredentialMode::Memory).store;
        let provider = Provider::new(
            Flavor::Jellyfin,
            ProviderConfig::new(second.id.clone(), second.base_url.clone()),
            store,
        )
        .expect("构造 provider");
        local.adopt_server(provider, &second).expect("接管新服务器");
        assert_eq!(
            local.active_server_id().as_ref().map(|id| id.as_str()),
            Some("srv-second"),
            "添加成功就当场切到新的那台"
        );
        drop(local);

        let local = Local::open_with(&env, None).expect("重启");
        assert_eq!(
            local.active_server_id().as_ref().map(|id| id.as_str()),
            Some("srv-second"),
            "重启后用的是刚添加的第二台，不是 Ambiguous"
        );
        assert!(
            local.status().banner_data().is_some(),
            "没有令牌 → 未登录横幅"
        );
    }

    /// 调试通道的切换接口：切到本机另一台 → 立即生效并记为「上次使用」；
    /// 不存在的 id 报错且不改任何状态。
    #[test]
    fn switch_server_moves_the_session_and_records_it() {
        let dir = tempfile::tempdir().expect("临时目录");
        let env = Env {
            data_dir: dir.path().to_path_buf(),
            credentials: CredentialMode::Memory,
        };
        {
            let db = Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&info("srv-a"), 5).expect("写服务器 a");
            db.upsert_server(&info("srv-b"), 7).expect("写服务器 b");
        }
        let local = Local::open_with(&env, None).expect("打开状态目录");
        assert_eq!(
            local.active_server_id().as_ref().map(|id| id.as_str()),
            Some("srv-b"),
            "没有记录时回退到最近连过的那台"
        );
        local
            .switch_server(&ServerId::new("srv-a"))
            .expect("切到 a");
        assert_eq!(
            local.active_server_id().as_ref().map(|id| id.as_str()),
            Some("srv-a")
        );
        assert_eq!(
            local.db.preferences().expect("读偏好").active_server_id,
            Some("srv-a".to_owned())
        );
        assert_eq!(
            local.saved_servers().expect("列服务器").len(),
            2,
            "切换不动 servers 表"
        );

        let error = local
            .switch_server(&ServerId::new("srv-missing"))
            .expect_err("不存在的服务器要报错");
        assert!(matches!(error, AppError::Config(_)), "实际：{error:?}");
        assert_eq!(
            local.active_server_id().as_ref().map(|id| id.as_str()),
            Some("srv-a"),
            "失败不改当前服务器"
        );
    }

    #[test]
    fn empty_data_dir_starts_offline_without_panicking() {
        let dir = tempfile::tempdir().expect("临时目录");
        let env = Env {
            data_dir: dir.path().to_path_buf(),
            credentials: CredentialMode::Memory,
        };
        let local = Local::open_with(&env, None).expect("空目录应能启动");
        assert!(matches!(local.status(), Status::NoServer));
        assert!(local.server().is_none());
        // 即使没有任何库/缓存，「首页」标签也必须存在——否则用户无法回到首页。
        let tabs = local.tabs();
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0].title, "首页");
        // 状态不再占用 hero 位：首页是空态，状态由顶部横幅表达。
        let home = local.home(None).expect("构建首页");
        assert!(home.hero.is_none());
        assert!(home.continue_watching.is_empty() && home.recently_added.is_empty());
        assert!(local.status().banner_data().is_some());
    }

    /// 令牌过期发生在后台任务里（详情 / 搜索 / 刷新）：状态变化必须立刻通知界面，
    /// 否则横幅要等到下一次启动才变成「登录已过期」。
    #[test]
    fn mark_expired_notifies_the_status_listener_and_persists() {
        let dir = tempfile::tempdir().expect("临时目录");
        let env = Env {
            data_dir: dir.path().to_path_buf(),
            credentials: CredentialMode::Memory,
        };
        let server_id = "srv-status-listener";
        {
            let db = Database::open(dir.path().join("nova.db")).expect("建库");
            let mut server = info(server_id);
            server.auth = AuthState::Authorized {
                user_name: "阿明".to_owned(),
                credential_key: format!("jellyfin/{server_id}/token"),
            };
            db.upsert_server(&server, 1).expect("写服务器");
        }
        let local = Local::open_with(&env, None).expect("打开状态目录");
        let seen: Arc<Mutex<Vec<Status>>> = Arc::new(Mutex::new(Vec::new()));
        let recorder = Arc::clone(&seen);
        local.set_status_listener(Arc::new(move |status: &Status| {
            lock(&recorder).push(status.clone());
        }));

        local.mark_expired();

        assert!(
            matches!(local.status(), Status::Expired { .. }),
            "内存状态要变成过期：{:?}",
            local.status()
        );
        let stored = local
            .db
            .server(&ServerId::new(server_id))
            .expect("读服务器")
            .expect("服务器还在");
        assert!(
            matches!(stored.info.auth, AuthState::Expired { .. }),
            "过期要落到本地库：{:?}",
            stored.info.auth
        );
        let seen = lock(&seen).clone();
        assert_eq!(seen.len(), 1, "监听器应当只被通知一次：{seen:?}");
        assert!(
            matches!(seen[0], Status::Expired { .. }),
            "通知的应当是刚生效的状态：{:?}",
            seen[0]
        );
    }

    /// 体检：库里写着「登录已过期」、但凭证存储里其实有令牌时，不能一启动就判死。
    ///
    /// 以前 `Local::open` 先看 `AuthState::Expired`、后看 `token_present`，状态直接是
    /// `Expired`；而 `refresh()` 只处理 `is_connected` 的状态，于是一次请求都不发，
    /// 横幅永远显示「登录已过期」。有令牌时应当按 `Connected` 启动，交给刷新去验证：
    /// 验证成功写回 `Authorized`，真 401 再写回 `Expired`。
    #[test]
    fn an_expired_record_with_a_token_starts_connected() {
        let dir = tempfile::tempdir().expect("临时目录");
        let env = Env {
            data_dir: dir.path().to_path_buf(),
            credentials: CredentialMode::Memory,
        };
        let server_id = "srv-selfheal";
        {
            let db = Database::open(dir.path().join("nova.db")).expect("建库");
            let mut server = info(server_id);
            server.auth = AuthState::Expired {
                user_name: "阿明".to_owned(),
            };
            db.upsert_server(&server, 1).expect("写服务器");
        }

        // 没有令牌：保持原来的语义（过期就是过期）。
        let local = Local::open_with(&env, None).expect("打开状态目录");
        assert!(matches!(local.status(), Status::Expired { .. }));
        drop(local);

        // 有令牌：按已连接启动，交给 refresh 验证。
        let store = crate::env::open_credentials(CredentialMode::Memory).store;
        store
            .set(
                &format!("jellyfin/{server_id}/token"),
                &nova_secrets::SecretString::new("token-selfheal"),
            )
            .expect("写令牌");
        let local = Local::open_with(&env, None).expect("重新打开状态目录");
        assert!(
            local.status().is_connected(),
            "有令牌就该按 Connected 启动（交给刷新验证），实际：{:?}",
            local.status()
        );
    }

    #[test]
    fn cached_items_are_browsable_without_a_token() {
        let dir = tempfile::tempdir().expect("临时目录");
        let env = Env {
            data_dir: dir.path().to_path_buf(),
            credentials: CredentialMode::Memory,
        };
        {
            let db = Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&info("srv-a"), 1).expect("写服务器");
            db.upsert_items(&ServerId::new("srv-a"), &[movie("m1", "缓存电影")], 1)
                .expect("写条目");
        }
        let local = Local::open_with(&env, None).expect("打开状态目录");
        assert!(matches!(local.status(), Status::MissingToken { .. }));
        // 「首页」+「全部」
        assert_eq!(local.tabs().len(), 2, "离线时应是 首页 + 全部 两个标签");
        let home = local.home(None).expect("构建首页");
        assert_eq!(home.recently_added.len(), 1);
        assert_eq!(home.recently_added[0].title, "缓存电影");
        let library = local
            .library("", None, views::LibrarySort::default())
            .expect("构建媒体库");
        assert_eq!(library.cards.len(), 1);
        assert_eq!(library.title, "全部");
    }

    /// 把一部电影写进库 `lib-anime`（列表刷新建立的库归属），并返回打开的 `Local`。
    fn local_with_library_movie(dir: &tempfile::TempDir) -> Local {
        let env = Env {
            data_dir: dir.path().to_path_buf(),
            credentials: CredentialMode::Memory,
        };
        {
            let db = Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&info("srv-a"), 1).expect("写服务器");
            let mut item = movie("m1", "五等分的新娘＊");
            item.parent_id = Some(nova_core::ItemId::new("lib-anime"));
            db.upsert_items(&ServerId::new("srv-a"), &[item], 1)
                .expect("写条目");
        }
        Local::open_with(&env, None).expect("打开状态目录")
    }

    /// 打开详情页（`spawn_detail` → `cache_item_and_sources`）不能改变「最近添加」的顺序。
    ///
    /// 修复前这条路径用 `unix_now()` 写 `updated_at`，而首页那一行按它排序，
    /// 于是点开过的片立刻跳到第一位。现在排序键是服务端的 `DateCreated`：
    /// 详情响应里没有这个字段时保留缓存值（`keep_library_membership`），
    /// 有值也只写列，不参与任何“按写库时间”的排序。
    #[test]
    fn detail_refresh_does_not_reorder_recently_added() {
        let dir = tempfile::tempdir().expect("临时目录");
        let env = Env {
            data_dir: dir.path().to_path_buf(),
            credentials: CredentialMode::Memory,
        };
        let server = ServerId::new("srv-a");
        {
            let db = Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&info("srv-a"), 1).expect("写服务器");
            let mut newest = movie("aaa", "AAA");
            newest.parent_id = Some(nova_core::ItemId::new("lib-anime"));
            newest.date_created = Some(1_700_002_000);
            let mut oldest = movie("zzz", "ZZZ");
            oldest.parent_id = Some(nova_core::ItemId::new("lib-anime"));
            oldest.date_created = Some(1_700_000_000);
            // 整库同步：一次写入，`updated_at` 全是同一秒（旧实现就在这里退化成标题序）。
            db.upsert_items(&server, &[oldest, newest], 1_700_000_100)
                .expect("写条目");
        }
        let local = Local::open_with(&env, None).expect("打开状态目录");
        let titles = |local: &Local| -> Vec<String> {
            local
                .home(None)
                .expect("构建首页")
                .recently_added
                .into_iter()
                .map(|card| card.title)
                .collect()
        };
        assert_eq!(titles(&local), vec!["AAA", "ZZZ"], "入库时间新的在前");

        // 详情响应：没带 DateCreated（`Fields` 没写就是这样），只有简介之类的字段。
        let mut detail = movie("zzz", "ZZZ");
        detail.parent_id = Some(nova_core::ItemId::new("zzz-physical-parent"));
        detail.overview = Some("详情页刚拉到的简介".to_owned());
        local
            .cache_item_and_sources(local.server_snapshot(), &detail, &[])
            .expect("写详情缓存");

        assert_eq!(titles(&local), vec!["AAA", "ZZZ"], "打开详情后顺序不变");
        let stored = local
            .db
            .item(&server, &nova_core::ItemId::new("zzz"))
            .expect("读条目")
            .expect("条目还在");
        assert_eq!(
            stored.date_created,
            Some(1_700_000_000),
            "payload 里的入库时间也要保住"
        );
        assert_eq!(stored.overview.as_deref(), Some("详情页刚拉到的简介"));

        // 详情响应带了 DateCreated（`Fields=DateCreated` 生效时）：照抄，顺序照旧。
        let mut with_date = movie("zzz", "ZZZ");
        with_date.date_created = Some(1_700_000_000);
        local
            .cache_item_and_sources(local.server_snapshot(), &with_date, &[])
            .expect("写详情缓存");
        assert_eq!(titles(&local), vec!["AAA", "ZZZ"], "带时间也不改顺序");
    }

    /// 体检 R4-3：详情刷新回来的 `ParentId` 是物理父项（Emby 里可能是合集 / 子
    /// 文件夹，本地根本没有这条），不能把列表刷新建立的库归属覆盖掉——否则条目
    /// 从库里消失，返回时同一下标换成另一部片。
    #[test]
    fn detail_refresh_keeps_the_library_membership() {
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_library_movie(&dir);
        let before = local
            .library("lib-anime", None, views::LibrarySort::TitleAsc)
            .expect("构建媒体库");
        assert_eq!(before.cards.len(), 1);

        let mut fresh = movie("m1", "五等分的新娘＊");
        fresh.parent_id = Some(nova_core::ItemId::new("boxset-12675"));
        local
            .cache_item_and_sources(local.server_snapshot(), &fresh, &[])
            .expect("写详情缓存");

        let after = local
            .library("lib-anime", None, views::LibrarySort::TitleAsc)
            .expect("重建媒体库");
        assert_eq!(
            after.cards.len(),
            1,
            "详情刷新不能把条目踢出媒体库（R4-3 的同一下标换片）"
        );
        assert_eq!(after.cards[0].item_id, "m1");
        assert_eq!(after.cards[0].title, "五等分的新娘＊");
        let stored = local
            .db
            .item(&ServerId::new("srv-a"), &nova_core::ItemId::new("m1"))
            .expect("读条目")
            .expect("条目还在");
        assert_eq!(
            stored.parent_id.map(|id| id.as_str().to_owned()),
            Some("lib-anime".to_owned()),
            "服务端的物理父项不能覆盖库归属"
        );
    }

    /// 同一族：搜索结果不带 `ParentId`（或带物理父项）时，也不能把库归属写成空 / 别的 id。
    #[test]
    fn search_results_keep_the_library_membership() {
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_library_movie(&dir);

        // Emby 的搜索响应不带 `ParentId`：映射后 `parent_id` 是 `None`。
        let hit = movie("m1", "五等分的新娘＊");
        local
            .cache_search_items(local.server_snapshot(), &[hit])
            .expect("写搜索缓存");

        // 直接看缓存：写成 NULL 时库查询会因为“库为空”退化为顶层列表，
        // 卡片数仍然可能是 1——那会掩盖真正的归属丢失。
        let stored = local
            .db
            .item(&ServerId::new("srv-a"), &nova_core::ItemId::new("m1"))
            .expect("读条目")
            .expect("条目还在");
        assert_eq!(
            stored.parent_id.map(|id| id.as_str().to_owned()),
            Some("lib-anime".to_owned()),
            "搜索不能清空列表刷新建立的库归属"
        );

        let after = local
            .library("lib-anime", None, views::LibrarySort::TitleAsc)
            .expect("重建媒体库");
        assert_eq!(after.cards.len(), 1, "搜索不能把条目踢出媒体库");
        assert_eq!(after.cards[0].item_id, "m1");
    }

    fn library(id: &str, name: &str, kind: MediaKind) -> Library {
        let collection_type = match kind {
            MediaKind::Movie => "movies",
            MediaKind::Series => "tvshows",
            MediaKind::Season | MediaKind::Episode => "",
        };
        Library {
            id: nova_core::ItemId::new(id),
            name: name.to_owned(),
            kind,
            collection_type: Some(collection_type.to_owned()),
            item_count: None,
        }
    }

    /// 离线启动时标签要来自**持久化**的媒体库列表，而不是靠“缓存里有条目就合成
    /// 一个「全部」”。
    ///
    /// 修复前：`Local::set_libraries` 只写内存，重启后 `libraries` 是空的，标签
    /// 退化成 `首页,全部`——库里真实的名字（“动画电影”）丢了。
    #[test]
    fn offline_start_keeps_persisted_library_tabs() {
        let dir = tempfile::tempdir().expect("临时目录");
        let env = Env {
            data_dir: dir.path().to_path_buf(),
            credentials: CredentialMode::Memory,
        };
        {
            let db = Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&info("srv-a"), 1).expect("写服务器");
            let mut movie = movie("m1", "五等分的新娘＊");
            movie.parent_id = Some(nova_core::ItemId::new("lib-anime"));
            db.upsert_items(&ServerId::new("srv-a"), &[movie], 1)
                .expect("写条目");
        }

        // 第一次启动：刷新把媒体库列表写进本层（内存 + SQLite）。
        // 顺序故意不是显示名序（“儿童节目”在“动画电影”前），锁住 R6-8：
        // 读回必须保持服务端顺序，而不是重新按 name 排序。
        {
            let local = Local::open_with(&env, None).expect("打开状态目录");
            local.set_libraries(vec![
                library("lib-anime", "动画电影", MediaKind::Movie),
                library("lib-kids", "儿童节目", MediaKind::Movie),
                library("lib-movie", "电影", MediaKind::Movie),
            ]);
            assert_eq!(
                local
                    .tabs()
                    .iter()
                    .map(|tab| tab.title.as_str())
                    .collect::<Vec<_>>(),
                vec!["首页", "动画电影", "儿童节目", "电影"]
            );
        }

        // 第二次启动（离线）：标签仍是真实库名 + 服务端顺序，库页也能按库列出条目。
        let local = Local::open_with(&env, None).expect("重新打开状态目录");
        let titles: Vec<String> = local.tabs().into_iter().map(|tab| tab.title).collect();
        assert_eq!(
            titles,
            vec![
                "首页".to_owned(),
                "动画电影".to_owned(),
                "儿童节目".to_owned(),
                "电影".to_owned()
            ],
            "离线启动必须按服务端顺序读回持久化的媒体库标签"
        );
        let library = local
            .library("lib-anime", None, views::LibrarySort::default())
            .expect("构建媒体库");
        assert_eq!(library.title, "动画电影");
        assert_eq!(library.cards.len(), 1);
        assert_eq!(library.cards[0].title, "五等分的新娘＊");
    }

    /// 旧缓存（媒体库列表还没持久化）离线启动时只剩合成的「全部」标签：
    /// 这一页也必须是内容，而不是空的顶层列表。
    #[test]
    fn offline_all_tab_lists_library_owned_items() {
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_library_movie(&dir);

        let titles: Vec<String> = local.tabs().into_iter().map(|tab| tab.title).collect();
        assert_eq!(titles, vec!["首页".to_owned(), "全部".to_owned()]);

        let all = local
            .library("", None, views::LibrarySort::default())
            .expect("构建「全部」");
        assert_eq!(all.cards.len(), 1, "「全部」不能是空的：{all:?}");
        assert_eq!(all.cards[0].item_id, "m1");
    }

    /// 层级（季 / 集）仍以服务端为准：这条规则只保电影 / 剧集的库归属。
    #[test]
    fn episode_parent_still_follows_the_server() {
        let dir = tempfile::tempdir().expect("临时目录");
        let env = Env {
            data_dir: dir.path().to_path_buf(),
            credentials: CredentialMode::Memory,
        };
        {
            let db = Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&info("srv-a"), 1).expect("写服务器");
            let mut episode = movie("e1", "第 1 集");
            episode.kind = MediaKind::Episode;
            episode.parent_id = Some(nova_core::ItemId::new("season-1"));
            db.upsert_items(&ServerId::new("srv-a"), &[episode], 1)
                .expect("写条目");
        }
        let local = Local::open_with(&env, None).expect("打开状态目录");

        let mut fresh = movie("e1", "第 1 集");
        fresh.kind = MediaKind::Episode;
        fresh.parent_id = Some(nova_core::ItemId::new("season-2"));
        local
            .cache_item_and_sources(local.server_snapshot(), &fresh, &[])
            .expect("写详情缓存");

        let stored = local
            .db
            .item(&ServerId::new("srv-a"), &nova_core::ItemId::new("e1"))
            .expect("读条目")
            .expect("条目还在");
        assert_eq!(
            stored.parent_id.map(|id| id.as_str().to_owned()),
            Some("season-2".to_owned()),
            "集的父项必须跟随服务端"
        );
    }

    /// 剧集层级：`s1`（剧集）→ `s1-1` / `s1-2`（季）→ 集；另一部剧集 `s9` 与它无关。
    ///
    /// 返回已打开的 `Local`（服务器在库里，所以缓存可写）。
    fn local_with_series_tree(dir: &tempfile::TempDir) -> Local {
        let env = Env {
            data_dir: dir.path().to_path_buf(),
            credentials: CredentialMode::Memory,
        };
        {
            let db = Database::open(dir.path().join("nova.db")).expect("建库");
            db.upsert_server(&info("srv-a"), 1).expect("写服务器");
            let mut items = vec![child("s1", MediaKind::Series, None, None)];
            items.push(child("s1-1", MediaKind::Season, Some("s1"), Some(1)));
            items.push(child("s1-2", MediaKind::Season, Some("s1"), Some(2)));
            items.push(child("s1-1-e1", MediaKind::Episode, Some("s1-1"), Some(1)));
            items.push(child("s1-1-e2", MediaKind::Episode, Some("s1-1"), Some(2)));
            items.push(child("s1-2-e1", MediaKind::Episode, Some("s1-2"), Some(1)));
            items.push(child("s9", MediaKind::Series, None, None));
            items.push(child("s9-1", MediaKind::Season, Some("s9"), Some(1)));
            items.push(child("s9-1-e1", MediaKind::Episode, Some("s9-1"), Some(1)));
            db.upsert_items(&ServerId::new("srv-a"), &items, 1)
                .expect("写条目");
        }
        Local::open_with(&env, None).expect("打开状态目录")
    }

    /// 领一个 NextUp 序号并落地结果（真实路径是 `fetch_next_up` + `apply_next_up`）。
    fn apply_next_up_now(local: &Local, series: &str, outcome: views::NextUpOutcome) -> bool {
        let seq = local.begin_next_up_request(series);
        local.apply_next_up(&nova_core::ItemId::new(series), seq, outcome)
    }

    fn child(id: &str, kind: MediaKind, parent: Option<&str>, index: Option<u32>) -> MediaItem {
        let mut item = movie(id, id);
        item.kind = kind;
        item.parent_id = parent.map(nova_core::ItemId::new);
        item.index_number = index;
        item
    }

    fn cached_ids(local: &Local) -> Vec<String> {
        let mut ids: Vec<String> = [
            "s1", "s1-1", "s1-2", "s1-1-e1", "s1-1-e2", "s1-2-e1", "s9", "s9-1", "s9-1-e1",
        ]
        .iter()
        .filter(|id| {
            local
                .db
                .item(&ServerId::new("srv-a"), &nova_core::ItemId::new(**id))
                .expect("读条目")
                .is_some()
        })
        .map(|id| (*id).to_owned())
        .collect();
        ids.sort();
        ids
    }

    /// `complete = false`（分页 / 部分成功）：只 upsert，一条缓存也不能删。
    #[test]
    fn cache_children_without_complete_never_deletes() {
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_series_tree(&dir);

        local
            .cache_children(
                local.server_snapshot(),
                &nova_core::ItemId::new("s1"),
                &[child("s1-1", MediaKind::Season, Some("s1"), Some(1))],
                false,
            )
            .expect("写子项");

        assert_eq!(
            cached_ids(&local).len(),
            9,
            "不完整的列表不能删任何缓存：{:?}",
            cached_ids(&local)
        );
    }

    /// `complete = true`：删掉这个父项下本次没返回的直接子项，且**连着子树一起删**；
    /// 别的季（同剧集的 `s1-2`）、别的剧集（`s9`）与保留季的集一条不能动。
    #[test]
    fn cache_children_complete_deletes_only_stale_direct_children() {
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_series_tree(&dir);

        // 服务端这次只给了一个季：`s1-2`（及其下的集）要删。
        // 传进来的条目故意不带父项：`cache_children` 要按参数补上。
        local
            .cache_children(
                local.server_snapshot(),
                &nova_core::ItemId::new("s1"),
                &[child("s1-1", MediaKind::Season, None, Some(1))],
                true,
            )
            .expect("写子项");

        assert_eq!(
            cached_ids(&local),
            vec!["s1", "s1-1", "s1-1-e1", "s1-1-e2", "s9", "s9-1", "s9-1-e1"],
            "只删 `s1` 下没返回的直接子项及其子树，不能越过父项波及别的季 / 别的剧集"
        );
        let season = local
            .db
            .item(&ServerId::new("srv-a"), &nova_core::ItemId::new("s1-1"))
            .expect("读条目")
            .expect("保留的季还在");
        assert_eq!(
            season.parent_id.map(|id| id.as_str().to_owned()),
            Some("s1".to_owned()),
            "父项缺失时要按 cache_children 的参数补上"
        );

        // 删集：同一个季的集按本次返回求差集，季自己不能动。
        local
            .cache_children(
                local.server_snapshot(),
                &nova_core::ItemId::new("s1-1"),
                &[child("s1-1-e2", MediaKind::Episode, Some("s1-1"), Some(2))],
                true,
            )
            .expect("写子项");
        assert_eq!(
            cached_ids(&local),
            vec!["s1", "s1-1", "s1-1-e2", "s9", "s9-1", "s9-1-e1"],
            "季下的集按本次返回求差集，季与其它剧集不动"
        );
    }

    /// S4b：hero 优先用服务端 NextUp。季号由服务端 `ParentIndexNumber` 给出时直接用；
    /// 没给时按集的 `SeasonId`（`parent_id`）去缓存里查季的季号——「第2季第1集」的
    /// 文案就靠这一步。
    #[test]
    fn next_up_episode_is_adopted_and_drives_the_series_hero() {
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_series_tree(&dir);
        let before = local
            .series_hero_play("s1")
            .expect("本地规则也能给出下一集");
        assert_eq!(
            before.source,
            views::HeroPlaySource::Local,
            "还没查过 NextUp：来源是本地规则"
        );

        // 服务端的下一集在第 2 季（默认季是第 1 季），有续播点，**没给季号**。
        let mut next = child("s1-2-e1", MediaKind::Episode, Some("s1-2"), Some(1));
        next.parent_index_number = None;
        next.user_data.resume_position = std::time::Duration::from_secs(120);
        assert!(
            apply_next_up_now(&local, "s1", views::NextUpOutcome::Episode(Box::new(next))),
            "属于这部剧的集要采纳"
        );

        let hero = local.series_hero_play("s1").expect("hero");
        assert_eq!(hero.target, "s1-2-e1", "跨季：用服务端给的下一集");
        assert_eq!(hero.label, "继续 第2季第1集", "有续播点 → 「继续」");
        assert_eq!(hero.source, views::HeroPlaySource::NextUp);
        assert_eq!(
            hero.label,
            local.series_hero_play("s1").expect("hero").label,
            "同一份缓存再读一次结论不变"
        );
    }

    /// 服务端给的季号优先于缓存（`NextUp` 与本地季数据分叉时以服务端为准）。
    #[test]
    fn next_up_season_number_from_the_server_wins() {
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_series_tree(&dir);
        let mut next = child("s1-2-e1", MediaKind::Episode, Some("s1-2"), Some(1));
        next.parent_index_number = Some(2);
        assert!(apply_next_up_now(
            &local,
            "s1",
            views::NextUpOutcome::Episode(Box::new(next))
        ));
        let hero = local.series_hero_play("s1").expect("hero");
        assert_eq!(hero.label, "播放 第2季第1集");
    }

    /// 归属校验放宽为「属于这部剧」：**别的剧**的集仍然不采纳（hero 退回本地规则）。
    #[test]
    fn next_up_refuses_an_episode_from_another_series() {
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_series_tree(&dir);
        let foreign = child("s9-1-e1", MediaKind::Episode, Some("s9-1"), Some(1));
        assert!(
            !local.episode_belongs_to_series(&nova_core::ItemId::new("s1"), &foreign),
            "s9 的集不属于 s1"
        );
        assert!(
            !apply_next_up_now(
                &local,
                "s1",
                views::NextUpOutcome::Episode(Box::new(foreign))
            ),
            "不属于这部剧的集不能采纳"
        );
        assert_eq!(
            local.series_hero_play("s1").expect("hero").source,
            views::HeroPlaySource::Local,
            "没采纳就还是本地规则"
        );
    }

    /// `NextUp` 的集可能属于**还没加载过集**的那一季：先把它缓存下来，
    /// `play_episode` 的归属校验与起播（`player_with_preferences`）才找得到它。
    /// 已经在缓存里的条目**不覆盖**（NextUp 的响应缺图片 / 时长）。
    #[test]
    fn next_up_caches_a_missing_episode_but_never_overwrites_a_cached_one() {
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_series_tree(&dir);

        // 第 2 季第 2 集：季在缓存里，这一集还没加载过。
        let mut missing = child("s1-2-e2", MediaKind::Episode, Some("s1-2"), Some(2));
        missing.parent_index_number = Some(2);
        assert!(apply_next_up_now(
            &local,
            "s1",
            views::NextUpOutcome::Episode(Box::new(missing.clone()))
        ));
        let stored = local
            .db
            .item(&ServerId::new("srv-a"), &missing.id)
            .expect("读条目")
            .expect("NextUp 的集要写进缓存");
        assert_eq!(stored.index_number, Some(2));

        // 已经在缓存里的一集：NextUp 响应里的标题不能覆盖缓存。
        let mut cached = child("s1-2-e1", MediaKind::Episode, Some("s1-2"), Some(1));
        cached.title = "来自 NextUp 的标题".to_owned();
        assert!(apply_next_up_now(
            &local,
            "s1",
            views::NextUpOutcome::Episode(Box::new(cached))
        ));
        let stored = local
            .db
            .item(&ServerId::new("srv-a"), &nova_core::ItemId::new("s1-2-e1"))
            .expect("读条目")
            .expect("条目还在");
        assert_eq!(stored.title, "s1-2-e1", "稀疏的 NextUp 响应不能覆盖缓存");
    }

    /// 服务端回空列表**不等于整部看完**（真机上全新剧集也回空）：hero 退回本地
    /// 规则，文案与起播位置用同一个判据。
    ///
    /// 修复前：空 → 写死「播放 第1季第1集」（`fallback_first`），第 1 集看到一半时
    /// 按钮写着「播放」、实际从续播点起播（这里断言「继续」）。
    #[test]
    fn empty_next_up_keeps_the_resume_point_of_the_first_episode() {
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_series_tree(&dir);
        // 第 1 集看到一半（续播点 600s / 时长 2700s）。
        let mut first = child("s1-1-e1", MediaKind::Episode, Some("s1-1"), Some(1));
        first.runtime = Some(std::time::Duration::from_secs(2700));
        first.user_data.resume_position = std::time::Duration::from_secs(600);
        local
            .cache_items(local.server_snapshot(), &[first])
            .expect("写条目");

        assert!(apply_next_up_now(&local, "s1", views::NextUpOutcome::Empty));
        let hero = local.series_hero_play("s1").expect("hero");
        assert_eq!(hero.target, "s1-1-e1");
        assert_eq!(hero.label, "继续 第1季第1集", "文案与起播位置必须同源");
        assert_eq!(hero.source, views::HeroPlaySource::Local);
    }

    /// 同上，但续播点在默认季第 3 集：空列表也要指向**那一集**，不是第 1 集。
    #[test]
    fn empty_next_up_points_at_the_resumable_episode() {
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_series_tree(&dir);
        let mut third = child("s1-1-e3", MediaKind::Episode, Some("s1-1"), Some(3));
        third.runtime = Some(std::time::Duration::from_secs(2700));
        third.user_data.resume_position = std::time::Duration::from_secs(600);
        local
            .cache_items(local.server_snapshot(), &[third])
            .expect("写条目");

        assert!(apply_next_up_now(&local, "s1", views::NextUpOutcome::Empty));
        let hero = local.series_hero_play("s1").expect("hero");
        assert_eq!(hero.target, "s1-1-e3", "有续播点的那一集");
        assert_eq!(hero.label, "继续 第1季第3集");
        assert_eq!(hero.source, views::HeroPlaySource::Local);
    }

    /// 空列表要**清掉**上一份结论：否则 hero 会一直指着看了之后服务端已经不再推荐的
    /// 那一集（看完一集后服务端回空就是这种情况）。
    #[test]
    fn empty_next_up_clears_a_previous_conclusion() {
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_series_tree(&dir);
        let mut next = child("s1-2-e1", MediaKind::Episode, Some("s1-2"), Some(1));
        next.parent_index_number = Some(2);
        assert!(apply_next_up_now(
            &local,
            "s1",
            views::NextUpOutcome::Episode(Box::new(next))
        ));
        assert_eq!(
            local.series_hero_play("s1").expect("hero").target,
            "s1-2-e1"
        );

        assert!(apply_next_up_now(&local, "s1", views::NextUpOutcome::Empty));
        assert_eq!(
            local.series_hero_play("s1").expect("hero").source,
            views::HeroPlaySource::Local,
            "空列表 → 回到本地规则"
        );
    }

    /// 乱序返回：打开详情（seq 1）与退出播放后的刷新（seq 2）同时在飞，seq 2 先落地、
    /// seq 1 后到——以**后发出的那次**为准，早发的旧结果丢弃。
    #[test]
    fn stale_next_up_reply_is_dropped() {
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_series_tree(&dir);
        let series = nova_core::ItemId::new("s1");
        let first_seq = local.begin_next_up_request("s1");
        let second_seq = local.begin_next_up_request("s1");
        assert!(second_seq > first_seq, "序号单调递增");

        let mut later = child("s1-2-e1", MediaKind::Episode, Some("s1-2"), Some(1));
        later.parent_index_number = Some(2);
        assert!(local.apply_next_up(
            &series,
            second_seq,
            views::NextUpOutcome::Episode(Box::new(later))
        ));

        let mut earlier = child("s1-1-e2", MediaKind::Episode, Some("s1-1"), Some(2));
        earlier.parent_index_number = Some(1);
        assert!(
            !local.apply_next_up(
                &series,
                first_seq,
                views::NextUpOutcome::Episode(Box::new(earlier))
            ),
            "晚到的旧结果必须丢弃"
        );
        let hero = local.series_hero_play("s1").expect("hero");
        assert_eq!(hero.target, "s1-2-e1", "以后再发出的那次为准");
        assert_eq!(hero.label, "播放 第2季第1集");
    }

    /// `cache_children(complete)` 删掉了 hero 记着的那一集 → 内存结论一起清掉，
    /// 否则 hero 指向一条缓存里已经不存在的条目（起播必失败）。
    #[test]
    fn deleting_the_cached_episode_clears_the_next_up_conclusion() {
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_series_tree(&dir);
        let mut next = child("s1-2-e1", MediaKind::Episode, Some("s1-2"), Some(1));
        next.parent_index_number = Some(2);
        assert!(apply_next_up_now(
            &local,
            "s1",
            views::NextUpOutcome::Episode(Box::new(next))
        ));

        // 服务端的第 2 季只剩别的集：`s1-2-e1` 作为过期子项被删掉。
        local
            .cache_children(
                local.server_snapshot(),
                &nova_core::ItemId::new("s1-2"),
                &[child("s1-2-e2", MediaKind::Episode, Some("s1-2"), Some(2))],
                true,
            )
            .expect("写子项");
        assert!(
            local
                .db
                .item(&ServerId::new("srv-a"), &nova_core::ItemId::new("s1-2-e1"))
                .expect("读条目")
                .is_none(),
            "前提：那一集已经从缓存里删掉"
        );
        let hero = local.series_hero_play("s1").expect("hero");
        assert_eq!(hero.source, views::HeroPlaySource::Local, "结论已清掉");
        assert_eq!(hero.target, "s1-1-e1", "回到本地规则给出的集");
    }

    /// 首页 hero 用**缓存里**的 NextUp：`Local::home` 不联网，读的是
    /// [`Local::apply_next_up`] 记下的结论（详情刷新 / 退出播放后刷新才会写）。
    #[test]
    fn home_hero_uses_the_cached_next_up() {
        let dir = tempfile::tempdir().expect("临时目录");
        let local = local_with_series_tree(&dir);
        let home = local.home(None).expect("首页");
        let hero = home.hero.clone().expect("缓存里有剧集主推");
        let series_id = hero.item_id.clone();
        assert!(
            hero.playable,
            "没有 NextUp 结论时用本地规则，缓存里默认季有集就该有入口"
        );

        let mut next = child(
            &format!("{series_id}-1-e1"),
            MediaKind::Episode,
            Some(&format!("{series_id}-1")),
            Some(1),
        );
        next.parent_index_number = Some(1);
        next.user_data.resume_position = std::time::Duration::from_secs(300);
        assert!(apply_next_up_now(
            &local,
            &series_id,
            views::NextUpOutcome::Episode(Box::new(next))
        ));

        let home = local.home(None).expect("首页");
        let hero = home.hero.as_ref().expect("hero");
        assert_eq!(
            hero.play_target.as_deref(),
            Some(format!("{series_id}-1-e1").as_str()),
            "首页 hero 用缓存里的 NextUp 结论"
        );
        assert_eq!(hero.play_label.as_deref(), Some("继续 第1季第1集"));
    }
}

/// 设置页开关的持久化 / 运行时语义。
///
/// 单独成模块：这几条要同时碰 `Local`、SQLite 与 wiremock，与上面的纯视图测试分开。
#[cfg(test)]
mod settings_toggle_tests {
    use std::path::Path;
    use std::sync::Arc;

    use nova_core::{
        AuthState, ImageSet, ItemId, Language, MediaKind, ProviderIds, ServerId, ServerInfo,
        ServerKind,
    };
    use nova_scrape::{BaseUrls, ScrapeTarget};
    use nova_storage::{Database, ScrapeRow, ScrapeSource, ScrapeStatus};
    use wiremock::MockServer;

    use super::*;
    use crate::env::CredentialMode;

    const SERVER: &str = "srv-settings";

    fn server_info() -> ServerInfo {
        ServerInfo {
            id: ServerId::new(SERVER),
            kind: ServerKind::Jellyfin,
            name: "设置测试".to_owned(),
            base_url: "http://127.0.0.1:8096".to_owned(),
            version: None,
            user_id: None,
            auth: AuthState::Unauthorized,
            metadata_language: Language::undetermined(),
        }
    }

    /// 一部带 IMDb id 的剧集（有外部 id = 打开开关后“本来会发请求”的条目）。
    fn series() -> MediaItem {
        MediaItem {
            parent_index_number: None,
            id: ItemId::new("s1"),
            kind: MediaKind::Series,
            title: "测试剧".to_owned(),
            sort_title: "测试剧".to_owned(),
            original_title: None,
            year: Some(2020),
            overview: None,
            genres: Vec::new(),
            runtime: None,
            parent_id: None,
            index_number: None,
            index_number_end: None,
            child_count: None,
            images: ImageSet::default(),
            user_data: Default::default(),
            provider_ids: ProviderIds {
                imdb: Some("tt1234567".to_owned()),
                ..ProviderIds::default()
            },
            date_created: None,
        }
    }

    /// 预置：一台服务器 + 一部剧 + 一条 TVmaze 刮削行（有海报 = overlay 里看得见）。
    fn seeded_dir(dir: &Path) {
        let db = Database::open(dir.join("nova.db")).expect("建库");
        db.upsert_server(&server_info(), 1).expect("写服务器");
        db.upsert_items(&ServerId::new(SERVER), &[series()], 1)
            .expect("写条目");
        let row = ScrapeRow {
            source: ScrapeSource::TvMaze,
            external_id: Some("42".to_owned()),
            status: ScrapeStatus::Ok,
            overview: Some("刮削简介".to_owned()),
            overview_lang: Some("zh".to_owned()),
            poster_url: Some("https://example.invalid/poster.jpg".to_owned()),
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
            db.upsert_scrape_row(&ServerId::new(SERVER), &ItemId::new("s1"), &row)
                .expect("写刮削行"),
            "写刮削行不该被跳过"
        );
    }

    fn env(dir: &Path) -> Env {
        Env {
            data_dir: dir.to_path_buf(),
            credentials: CredentialMode::Memory,
        }
    }

    /// 内置 key 只从参数进，**不读编译期环境变量**：`None` = 未内置（哪怕这个构建
    /// 注入了 `NOVA_TMDB_KEY`），`Some(假 key)` 才是内置，空白按未内置。
    ///
    /// 修复前 `Local::open` 直接读 `builtin_tmdb_key()`：设了 `NOVA_TMDB_KEY` 的构建里
    /// 这条用例的第二段（`None` 应该没有 key）会失败；`scrape_toggle_persists_to_prefs_and_updates_local`
    /// 的 `!tmdb_key_set` 与 `settings::tests::memory_credentials_mode_reports_not_persistent`
    /// 的状态行断言同样翻车。
    #[test]
    fn open_with_takes_the_builtin_key_from_the_argument_not_the_environment() {
        const FAKE: &str = "0123456789abcdef0123456789abcdef";
        let dir = tempfile::tempdir().expect("临时目录");

        let plain = Local::open_with(&env(dir.path()), None).expect("打开状态目录");
        assert_eq!(plain.tmdb_key_source(), crate::tmdb_key::KeySource::None);
        assert!(!plain.tmdb_key_set(), "没传内置 key 就不该有 key");
        assert!(plain.scrape_settings().tmdb_key.is_none());

        let builtin = Local::open_with(&env(dir.path()), Some(FAKE)).expect("打开状态目录");
        assert_eq!(
            builtin.tmdb_key_source(),
            crate::tmdb_key::KeySource::Builtin
        );
        assert_eq!(builtin.tmdb_key().as_deref(), Some(FAKE));

        // 空白与 `KeySource::resolve` 同口径：按未内置处理（不去读密钥环）。
        let blank = Local::open_with(&env(dir.path()), Some("  \t")).expect("打开状态目录");
        assert_eq!(blank.tmdb_key_source(), crate::tmdb_key::KeySource::None);
        assert!(!blank.tmdb_key_set());
    }

    /// 内置 key 的构建：`apply_key_result` 直接拒绝——key 不变、也没有 purge 的机会。
    ///
    /// 修复前这里只比序号：内置构建里后台结果照旧落地，把内置 key 换成用户的 key
    /// （或删成 `None`）。`Shell` 的两个入口现在也会拦，这是最后一道闸。
    #[test]
    fn apply_key_result_is_rejected_for_a_builtin_key() {
        const BUILTIN: &str = "0123456789abcdef0123456789abcdef";
        const USER: &str = "fedcba9876543210fedcba9876543210";
        let dir = tempfile::tempdir().expect("临时目录");
        let local = Local::open_with(&env(dir.path()), Some(BUILTIN)).expect("打开状态目录");
        let seq = local.begin_key_write();

        assert!(
            !local.apply_key_result(seq, Some(SecretString::new(USER))),
            "内置构建里换 key 的请求必须被丢弃"
        );
        assert_eq!(local.tmdb_key().as_deref(), Some(BUILTIN));
        assert_eq!(local.tmdb_key_source(), crate::tmdb_key::KeySource::Builtin);
        // 删除同样被拒：key 不能被抹掉。
        assert!(!local.apply_key_result(seq, None));
        assert_eq!(local.tmdb_key().as_deref(), Some(BUILTIN));

        // 对照：没有内置 key 的构建照旧落地（否则闸门开太大，正常流程也会坏）。
        let plain = Local::open_with(&env(dir.path()), None).expect("打开状态目录");
        let seq = plain.begin_key_write();
        assert!(plain.apply_key_result(seq, Some(SecretString::new(USER))));
        assert_eq!(plain.tmdb_key().as_deref(), Some(USER));
    }

    /// §9-6：开关写进偏好、运行时值立刻生效、重启后仍为开。
    #[test]
    fn scrape_toggle_persists_to_prefs_and_updates_local() {
        let dir = tempfile::tempdir().expect("临时目录");
        {
            let local = Local::open_with(&env(dir.path()), None).expect("打开状态目录");
            assert!(!local.scrape_enabled(), "默认关");
            assert!(!local.pref_scrape_enabled());
            assert!(
                !local.settings_view().tmdb_key_set,
                "没存过 key：密钥环里没有 tmdb/api-key"
            );

            assert!(local.set_scrape_pref(true), "运行时值应当变了");
            local.persist_scrape_enabled(true).expect("写偏好");
            assert!(local.pref_scrape_enabled(), "落库真值 = 开");
            assert!(local.scrape_enabled(), "实际生效 = 开");
            assert!(
                local.db.preferences().expect("读回偏好").scrape_enabled,
                "偏好必须真的写进库"
            );
        }
        // 重启：从库里读回来。
        let reopened = Local::open_with(&env(dir.path()), None).expect("重开");
        assert!(reopened.pref_scrape_enabled(), "重启后开关仍是开");
        assert!(reopened.scrape_enabled());
    }

    /// 连点开关：两个写库请求同时在飞，乱序回来的旧结果不能覆盖新值。
    ///
    /// 修复前 `Shell::apply_settings` 直接 `set_scrape_pref(outcome.pref_scrape_enabled)`：
    /// 第一次点「开」的写库结果若在第二次点「关」之后才到，会把运行时值改回开。
    #[test]
    fn stale_scrape_write_result_is_dropped() {
        let dir = tempfile::tempdir().expect("临时目录");
        let local = Local::open_with(&env(dir.path()), None).expect("打开状态目录");

        // 第一次点：开（乐观值）。第二次点：关（新的乐观值）。
        let first = local.begin_scrape_write();
        local.set_scrape_pref(true);
        let second = local.begin_scrape_write();
        local.set_scrape_pref(false);
        assert!(second > first, "序号必须单调递增");

        // 旧请求（开）的结果后到：必须整份丢弃，不能把值改回 true。
        assert!(
            !local.apply_scrape_result(first, true),
            "旧序号的结果必须被丢弃"
        );
        assert!(
            !local.pref_scrape_enabled(),
            "旧 actual 不能覆盖后发请求的乐观值"
        );
        // 新请求的结果才落地。
        assert!(local.apply_scrape_result(second, false));
        assert!(!local.pref_scrape_enabled());
    }

    /// 测试辅助：装好 mock + Local（bases 指向 wiremock），返回 `（Local, 条目 id）`。
    async fn local_with_mock(dir: &Path, mock: &MockServer, enabled: bool) -> (Arc<Local>, ItemId) {
        seeded_dir(dir);
        let mut local = Local::open_with(&env(dir), None).expect("打开状态目录");
        local.set_scrape_bases(BaseUrls::all(&mock.uri()));
        local.set_scrape_pref(enabled);
        (Arc::new(local), ItemId::new("s1"))
    }

    /// 关开关时“本来会发请求”的入口一个请求都不发（证明下面的零请求不是空断言）。
    async fn assert_disabled_makes_no_requests(local: &Local, mock: &MockServer) {
        let settings = local.scrape_settings();
        assert!(!settings.enabled, "前提：开关是关的");
        let target = ScrapeTarget::movie(series().provider_ids);
        assert!(
            scrape::scrape_target(&settings, &target).await.is_err(),
            "关闭时 scrape_target 必须直接拒绝"
        );
        assert!(
            local.scrape_plan(&series(), false).is_none(),
            "关闭时连计划都不该排"
        );
        assert!(
            mock.received_requests()
                .await
                .unwrap_or_default()
                .is_empty(),
            "关闭时一个第三方请求都不该发"
        );
    }

    /// §9-7：关开关不清缓存、关掉就不显示、零请求。
    #[tokio::test]
    async fn toggle_off_keeps_cache_and_sends_no_requests() {
        let mock = MockServer::start().await;
        let dir = tempfile::tempdir().expect("临时目录");
        let (local, id) = local_with_mock(dir.path(), &mock, false).await;

        let overlay = local.overlay(std::slice::from_ref(&id));
        assert!(!overlay.has_rows(&id), "关闭时 overlay 必须是空的");
        assert_disabled_makes_no_requests(&local, &mock).await;

        // 打开：缓存**还在**，立刻就能显示（关闭没有清缓存）。
        local.set_scrape_pref(true);
        let overlay = local.overlay(std::slice::from_ref(&id));
        assert!(
            overlay.has_rows(&id),
            "重开开关应当立刻恢复原来的刮削结果（关闭不清缓存）"
        );
        assert!(
            mock.received_requests()
                .await
                .unwrap_or_default()
                .is_empty(),
            "只读缓存，不该发任何请求"
        );
    }

    /// 关 → 开 → 关：每一步的 overlay 都正确，全程零请求（wiremock）。
    #[tokio::test]
    async fn toggle_off_on_off_keeps_the_overlay_correct_with_zero_requests() {
        let mock = MockServer::start().await;
        let dir = tempfile::tempdir().expect("临时目录");
        let (local, id) = local_with_mock(dir.path(), &mock, false).await;

        for round in 0..2 {
            assert!(
                !local.overlay(std::slice::from_ref(&id)).has_rows(&id),
                "第 {round} 轮：关闭时不该显示刮削内容"
            );
            local.set_scrape_pref(true);
            assert!(
                local.overlay(std::slice::from_ref(&id)).has_rows(&id),
                "第 {round} 轮：打开后缓存里的刮削内容必须回来"
            );
            local.set_scrape_pref(false);
            assert!(
                !local.overlay(std::slice::from_ref(&id)).has_rows(&id),
                "第 {round} 轮：再次关闭后 overlay 立刻消失"
            );
            assert_disabled_makes_no_requests(&local, &mock).await;
        }
        assert!(
            mock.received_requests()
                .await
                .unwrap_or_default()
                .is_empty(),
            "整个过程一个请求都不该发"
        );
    }
}
