# Nova 架构

Nova 是面向个人媒体库与家庭媒体服务器的开源跨平台桌面媒体中心。
它参考 Infuse 的浏览与播放体验，但有自己的品牌、架构与社区路线。

## 分层

```
┌──────────────────────────────────────────────────────┐
│ 桌面界面层        Slint：页面 · 导航 · 动画 · 交互    │
├──────────────────────────────────────────────────────┤
│ 应用核心层        媒体库 · 搜索 · 配置 · 播放会话 · 缓存 │
├──────────────────────────────────────────────────────┤
│ 媒体服务层        Emby Provider / Jellyfin Provider   │
│ 媒体处理          Media Engine（字幕 / 元数据）        │
├──────────────────────────────────────────────────────┤
│ 基础设施层        SQLite · HTTP · 本地缓存 · 日志 · 系统适配 │
└──────────────────────────────────────────────────────┘
```

## Crate 划分与依赖方向

依赖只能向下，不能向上或横穿：

```
nova-app ──┬─> nova-ui
           ├─> nova-playback ──> nova-playback-mpv
           ├─> nova-provider
           ├─> nova-images
           ├─> nova-storage
           └─> nova-secrets
                      所有层 ──> nova-core
```

| crate | 职责 | 状态 |
|---|---|---|
| `nova-core` | 统一媒体数据模型、轨道选择、播放状态机。**无 I/O、无 async、无 UI** | 已建立 |
| `nova-secrets` | 凭证存储门面：`SecretString`（不可序列化、Debug 脱敏）+ `CredentialStore`（Keychain / Credential Manager / Secret Service） | 已建立 |
| `nova-provider` | Provider trait、请求重试、地址校验、Emby/Jellyfin 统一映射 | 已建立 |
| `nova-storage` | SQLite：服务器/条目/资源/偏好/同步状态/图片缓存 | 已建立 |
| `nova-playback` | 播放会话、轨道切换、进度上报、`FrameSource` 抽象（引擎无关） | 已建立 |
| `nova-playback-mpv` | libmpv 引擎实现（ADR-0001 结论，OpenGL 零拷贝） | 已建立 |
| `nova-ui` | Slint 界面（18 个 `.slint`）与纯 Rust 视图模型；不碰网络/DB | 已建立 |
| `nova-images` | 图片获取、解码、磁盘缓存（sha256(url+tag)、LRU、并发去重） | 已建立 |
| `nova-scrape` | 元数据补全：TVmaze / Wikidata→Wikipedia / TMDB，只按外部 id 匹配，每来源独立限流 | 已建立 |
| `nova-app` | 装配：DB 缓存 → 视图模型 → Slint；tokio 后台刷新；调试通道（`--debug-socket`，Unix；Windows 暂不提供） | 已建立 |

`nova-provider` 是一个 crate、两套适配：Emby 与 Jellyfin 的 HTTP API 是同一份代码的两个分支
（字段差异很小，差异点集中在 `Flavor` 与少数 DTO 上）。分两个 crate 会让约 90% 的映射代码重复，
所以这里是"独立的适配模块 + 共用映射核心"，而不是两个 crate。新增第三个服务端（Plex 等）
才需要新的 crate——它的 API 形状完全不同。

## 依赖方向（实测后的版本）

```
nova-app ─┬─> nova-ui
          ├─> nova-playback ──> nova-playback-mpv
          ├─> nova-provider ─┬─> nova-core
          │                  └─> nova-secrets
          ├─> nova-images
          ├─> nova-storage ─────> nova-core
          └─> nova-secrets
```

`nova-provider` 不依赖 `nova-storage`：provider 只负责把服务端数据变成 `nova-core` 类型，
落库由调用方决定。这样 provider 的集成测试不需要数据库，storage 的测试不需要网络。

`nova-app` 另外直接依赖 `zbus 5`，只为 XDG FileChooser portal（本地外挂字幕的选取，
见 `docs/ui-architecture.md` 的「外挂字幕」）：它与 `nova-ui` 的 winit 后端用的是同一个
zbus 版本与 feature（`async-io`），**不新增下载**、也没有新的 unsafe。

`nova-scrape` 只依赖 `nova-core`：它不知道数据库、界面与 `nova-app` 的存在，也不读密钥环
（TMDB key 由调用方传入）。决定「用哪个 key」在 `nova-app`：发布包在编译期通过
`NOVA_TMDB_KEY` 内置（`build.rs` 校验形状，`src/tmdb_key.rs` 的 `option_env!` 读取），
开发构建才从密钥环读用户 key。内置 key 是**二进制里的一段明文，可以被提取**——这是
已知且接受的（用户决定的方案 A），不要试图混淆它。

`spikes/` 下是一次性原型，可随时整体删除，不参与产品构建。

## 关键设计决策

### 1. 统一模型在 core，映射在各 provider

Emby 与 Jellyfin 的字段差异（`RunTimeTicks`、`IndexNumber`、`MediaSources` 结构、字幕索引含义）
全部在各自 provider 内消化。上层只认 `nova-core`。这样新增一个服务端不需要改界面。

列表领域的共享类型（`Library`、`Page<T>`、`SortBy`）只有 `nova-core`
（`crates/nova-core/src/library.rs`）一处定义：界面视图模型、缓存与将来多服务器聚合
都直接用它。`nova-provider` 仍在原路径 re-export（`nova_provider::Library` 等），
旧调用点无需改 `use`。`SortBy::as_api()`（`SortBy=DatePlayed` 这类取值）作为固有方法
随类型留在 core，是明确标注的**历史 wire 协议**：字符串不能改，否则服务端排序行为会变；
这样只 import 旧路径的调用方不需要额外 trait。只有 provider 才用的字段名
（如 `IncludeItemTypes` 的 `kind_to_api`）仍留在 provider 的 `mapping`。
落库不用 `Library` 本身：`nova-storage` 有独立的持久化投影 `StoredLibrary`
（只含 `libraries` 表的列），两者由 `nova-app` 显式转换。界面自己的 `Page`
（`crates/nova-ui/src/pages/app.rs` 的导航页枚举）与此无关，同名不同物。

语言码同理只有一份归一化：`nova_core::normalize_language`
（`crates/nova-core/src/language.rs`）把 ISO 639-2 的 `eng` / `chi` / `zho-Hant`
归一到 `en` / `zh` / `zh-Hant`，provider 映射与 mpv 的 `track-list` → `TrackSet`
都调它——两份规则会让引擎轨道的 `eng` 与用户偏好的 `en` 匹配不上。
`Language::new` 与 serde 仍原样保存，旧偏好（已存下的 `chi`）不被静默改写。

### 2. core 不做 I/O

`nova-core` 只依赖 `serde`。轨道选择、进度判定这类最容易出错的逻辑因此可以用纯单元测试覆盖，
不需要起 HTTP mock，也就不会随着网络层重构而腐化。

### 3. 播放引擎被 `FrameSource` 隔开

界面层只拿到 `VideoFrame`（RGBA + 时间戳）。引擎是 GStreamer / libmpv / libVLC 对界面无差别。
选择依据见 `docs/adr/0001-playback-engine.md`。

### 4. 凭证不进模型、不进日志

`ServerInfo` 只保存凭证存储里的 **键名**（`AuthState::Authorized::credential_key`），
令牌本体由操作系统凭证存储保管（macOS Keychain / Windows Credential Manager / Linux Secret Service）。
结构体整体 `Debug` 打印是安全的。日志中禁止输出 `Authorization` 头与查询串里的 `api_key`。

TLS：`reqwest` 使用 `rustls-tls-native-roots`，默认校验证书与主机名。**不提供**"跳过证书校验"开关；
自签名服务器走"导入自定义根证书"路径。

### 5. 默认零遥测

产品默认不发送任何行为数据。未来若增加，必须满足：显式告知、默认关闭、可随时关闭且不影响功能。

崩溃日志同理：只在**本机**写（`<数据目录>/crash/`），由设置页的「导出崩溃日志」按钮
交给用户自己处理（`nova-app::crash`）。报告字段是白名单（版本 / 时间 / 平台 / 线程**类别** /
源码位置 / payload 类型），不含 panic 文案、URL、凭证或媒体路径；导出只按白名单重建、
不原样拼文件内容；不装 `unsafe`、不加锁，写盘失败就放弃。原生信号（`SIGSEGV` / `SIGKILL`）不经过 Rust panic hook，因此不产生报告，
core dump 由发行版机制负责（详见 `docs/privacy.md`）。

## 在线 / 离线状态模型

"在线"在三层各有一个表示，含义与职责都不同，**不要混用**：

| 层 | 类型 | 取值 | 是否落库 |
|---|---|---|---|
| 持久化认证状态 | `nova_core::AuthState`（`ServerInfo::auth`，`crates/nova-core/src/server.rs`） | `Unauthorized` / `Authorized { user_name, credential_key }` / `Expired { user_name }` | 是（SQLite `servers`） |
| 请求错误 | `nova_provider::ProviderError`（`crates/nova-provider/src/error.rs`） | `NoToken` / `Unauthorized` / `Forbidden` / `NotFound` / `Http { status }` / `Network` / `Tls` / `Decode` / … | 否 |
| 界面状态 | `nova_app::status::Status`（`crates/nova-app/src/status.rs`） | `Connected { server, base_url }` / `NoServer` / `MissingToken { url, note }` / `Expired { url }` / `RefreshFailed { message, kind }`（`kind`：`Retryable` / `Tls`） | 否（内存） |

四个容易混的 `ProviderError` 变体（`Unauthorized` 只是 401，不等于"所有认证失败"）：

- `NoToken`：本机凭证存储里没有令牌，请求**根本没发出去**。上层保持原状态，既不 `mark_expired`
  也不改写成 `RefreshFailed`——否则会把"本地还没登录"误记成"服务器判定会话过期"并写进本地库。
- `Unauthorized`：HTTP 401。`nova-provider` 的 `error_from_response` 先 `mark_expired()`
  （把 provider 内存里的 `ServerInfo::auth` 置为 `AuthState::Expired`）再返回错误；
  上层再 `Local::mark_expired()` 写回 SQLite 并广播 `Status::Expired`。
  **只有这一种错误会让会话变成过期。**
- `Forbidden`：HTTP 403，权限不足，**不是**会话过期——重新登录也不会变好。不动 `AuthState`、
  不 `mark_expired`，按普通失败处理（横幅仍可重试）。
- `Tls`：TLS 证书校验失败（自签名 / 证书链不完整 / 主机名不匹配 / 已过期）。虽然它也发生在
  `reqwest::Error::is_connect()` 为真的路径上，但**不能**归成 `Network`：重试、换网络、查
  端口都不会变好。判定靠类型而不是错误文本：`network_error` 沿 `reqwest::Error` 的 source 链
  找 `rustls::Error::InvalidCertificate`（错误链是 `hyper-util Error → io::Error{Other} →
  io::Error{InvalidData} → rustls::Error`；`io::Error::source()` 会跳过被包裹的错误本身，
  所以还要走 `io::Error::get_ref()`）。`is_transient()` 为假，并且 `failure_status`
  把它写成 `RefreshFailed { kind: RefreshFailure::Tls }`：横幅据此**不给**「重试」按钮
  （点了只会得到同一张证书的同一个错误），动作换成「换地址」，文案以失败原因为开头：
  「TLS 证书校验失败：证书不受信任 / 与服务器地址不匹配 / 已过期；在系统中信任该证书，
  或用「换地址」」。不叠「无法刷新服务器数据：」前缀——原因本身已是完整一句，重复的
  标题会把“该怎么做”挤出 960 / 800 宽的横幅。其它会出横幅的状态（未登录 / 登录已过期 /
  没有服务器）同理：横幅只留“原因 + 该做什么”，完整提示在 `Status::hint()` 里。几何
  探针钉住所有状态在 800 / 960 宽下都整句画得下（`crates/nova-app/tests/banner_copy_fit.rs`）。
  其它失败是 `kind: Retryable`，横幅上仍有「重试」。

> 证书错误只分类文案，**不做任何降级**：没有 `danger_accept_invalid_certs` 这类开关，也不
> 自动信任自签名证书（见 `client.rs` 的 `build_http_client`）。

### 启动时选哪台服务器

应用内只有「添加服务器」（Ctrl+N），没有在多台已保存的服务器之间切换的界面，
所以启动必须自己定一台，**没有“多台就选不出来”的状态**。规则
（`crates/nova-app/src/local.rs` 的 `select_server`）：

1. 本机没有服务器 → `Status::NoServer`；
2. 只有一台 → 用它；
3. 多台 → 用 `prefs.active_server_id` 记的那台（偏好 JSON 里的字段，本机
   `ServerId` 的字符串形式；旧版本写的 prefs 没有这个键，读成 `None`）；
   它指向已删除的服务器或记录为空时，回退到 `last_seen_at` 最新的那台
   （并列时 `created_at` 新的优先，再并列取 id 小的，只为让同一个库每次结果一致）。

`prefs.active_server_id` 在**添加 / 登录成功**（`Local::adopt_server`）与**启动选定**
之后写入，所以“上次使用”就是用户最后一次真正用上的那台；回退只在记录失效后的
第一次启动发生，选定后立刻写回。运行期切换用 `Local::switch_server(&ServerId)`
（重建 provider、重读媒体库、写这条记录），调试通道的 `servers` / `server` 命令
就用它；`Local::saved_servers()` 列本机全部服务器，`Local::active_server_id()`
是当前真的在用的那台。

**换服务器时的代次守卫**（`Local::server_generation` / `ServerSnapshot`）：换会话
（`switch_server` / `adopt_server`）把代次 +1。整库刷新、刮削、详情 / 搜索结果回写
在**开始时**取一份 `ServerSnapshot`（代次 + 服务器 id），写库 / 写界面之前用
`Local::still_current` 比对：代次变了就整份丢弃；写库用的是取样里的服务器 id，
所以旧服务器的数据也不会落到新服务器名下。界面侧的刷新结果（`UiMessage::Refreshed`）
带着发起时的代次，`apply_refresh` 比对后决定丢弃；`prune_library` /
`prune_unreachable` / `delete_in_batches` 用取样里的服务器统计与删除，并在每一批
之前重新比对（切过服务器就不再删）。刷新在切服务器之后返回时，`report.status` /
`libraries` 也只反映**当前**这台（不把旧服务器的库列表贴到新会话上）。

转换关系：

- **启动**：`Local::open` 只要凭证存储里能取到非空令牌就**乐观**置为 `Status::Connected`
  （库里存着 `AuthState::Expired` 也一样），交给后台刷新去验证；取不到令牌时，库里是
  `AuthState::Expired` 就给 `Status::Expired`，否则 `Status::MissingToken`；
  `build_provider` 失败则 `Status::RefreshFailed`（启动与 `Local::switch_server`
  共用 `build_session`，两处的判定完全一致）。
- **刷新成功**：刷新（`refresh::refresh` → 模块内的 `run`）调 `Local::persist_info(provider)` 把 `AuthState::Authorized`
  写回本地库（凭令牌恢复的会话 `user_name` 是空串，不会覆盖登录时存下的名字），
  并把 `Local::status()` 与界面一起置为 `Status::Connected`。
- **刷新失败**（网络 / 5xx / 响应不合规）：刷新模块内的 `failure_status` 把
  `Status::RefreshFailed` 回写 `Local`（代次已过期的那次不写，见下面的「刷新代次」）。
  `Status::is_connected()` 只有 `Connected` 为真，
  所以 `ui::online_provider` 之后不给搜索 / 详情 / 图片发请求，一律只读缓存
  （搜索失败页也不会再覆盖本地命中结果）。
- **回到在线**：横幅上的「重试」调 `Shell::retry_refresh` → `refresh::refresh_forced`
  （`force = true`，当前不是 `Connected` 也照发）；下次启动也会重新刷新。
- **刷新期间的横幅**（`Shell::retrying` / `refresh_in_flight`，都是界面层的标志，不进
  `Status`）：只有**用户点了「重试」**那一次把横幅换成「正在重新连接…」并收起按钮，
  后台自动刷新（启动后的那次）**进行中不显示任何东西**——静默同步，不打扰正在浏览的
  用户；失败照常出横幅（`Status::RefreshFailed`），不会因为“这次是后台刷新”被藏起来。
  刷新一有结论横幅就交还给状态本身：成功 → 收起，失败 → 失败文案 +「重试」。
  重新刷新期间再点 / 键盘 Enter 不落到动作上（`refresh_in_flight` 非零直接返回）。
  `refresh_in_flight` 是在飞刷新的**条数**而不是 bool：登录 / 切服务器触发的刷新不查
  这个闸门就直接起，两次刷新可以真的重叠；计数让先结束的那次只减自己那一份，
  不会在旧刷新还在写库时就放行第三条。
- **刷新代次**（`Local::refresh_generation`，与服务器代次是两层，发号器在 `Local` 上）：
  每发起一次刷新 +1（`Local::begin_refresh`），`UiMessage::Refreshed` /
  `RefreshFinished` 都带着它，刷新自己写 `Local` 状态时也用 `Local::set_refresh_status`
  比对代次。落地 / 写状态时不是最新一次就整份丢弃（也不广播 `UiMessage::Status`）：
  旧那次晚到的失败结果**不能**把已经成功（横幅已收起）的界面刷回失败态，也不能把
  `Local::status()` 从 `Connected` 翻回 `RefreshFailed`（那会让搜索 / 详情 / 图片一起
  退回离线）。
- **广播**：`Local::set_status` 写完状态就调注册的 `status_listener`（窗口模式在 `ui::run_window`
  里注册，投一条 `UiMessage::Status`），所以后台任务里的 `mark_expired` 也能立刻更新横幅，
  不必等下一次刷新或重启。
- **离线 → 在线**：`Shell::apply_status` 用 `recovered_session(previous, next)`
  （`!previous.is_connected() && next.is_connected()`）判断，为真时调用
  `ImageService::clear_failures` 并重排图片预取。反向（在线 → 离线）**不清**，否则一次断网
  就把真正的坏图（404）记录洗掉，恢复后又去重试它们。

## 图片

- 按**可见窗口**请求（只拉当前视口需要的图）：首页按行区间、媒体库 / 搜索页按网格实例化
  窗口、详情页选集面板按可见集行 ± 预取行（海报 / 背景图常驻）；滚出视口且尚未开始的
  请求会被丢掉，不占下载名额。离屏时整份空集；会话恢复重排预取时详情页也只交
  「海报 / 背景图 + 当前可见窗口的剧照」，不拿整季去顶 `MAX_PREFETCH`。
- `FetchError::Unavailable` / `FetchError::Transient` **不**进入失败名单（不把短暂/不可用记成永久失败）。
- 下载失败分三类，**不要互相冒充**：HTTP 状态码（`FetchError::Http`，401 / 403 / 404 原样保留）、
  网络/超时/5xx（`Transient`，本次跳过并退避）、以及“请求根本没成功但状态码表达不了”的
  provider 拒绝（`FetchError::Rejected`，带静态 `RejectKind`：`Decode` / `InvalidResponse` /
  `Server` / `Tls` / `Credentials` / `Unsupported`）。只有**真的拿到 2xx 且响应体为空**才是
  `ImageError::EmptyBody`；`Rejected` 与 `EmptyBody` 同属永久失败（不重试、有下一级图源就换源），
  但日志、诊断与回归测试能分开（以前 provider 拒绝返回空体，与真空响应混成一类）；
  `Rejected` 的错误与日志只带脱敏 `endpoint` 与静态分类，**不带** provider 的原始
  文本（可能回显请求地址与令牌）。

## 元数据补全（nova-scrape）

服务端已有的海报 / 简介 / 剧照优先，`nova-scrape` 只在缺的时候按外部 id 补，结果只用于显示
（本 crate 不写库、不发请求给媒体服务器）。

| 条目 | 来源 | 做什么 |
|---|---|---|
| 剧集 | TVmaze（免 key） | `/lookup/shows?imdb=` / `?thetvdb=`（301/302 到 `/shows/{id}`，只跟随同 origin 或 `*.tvmaze.com`、最多 3 跳）取海报、简介与署名页；`/shows/{id}/episodes` 取整部剧的单集简介与剧照，按 `(季号, 集号)` 建索引 |
| 电影 | Wikidata → Wikipedia（免 key） | IMDb `P345` / TMDB `P4947` 找实体 → zhwiki / enwiki 条目 → `extracts` 简介（中文优先，空则英文）与 `pageimages`（`pilicense=free`）自由图片 |
| 剧集兜底 | Wikidata → Wikipedia | TVmaze 查不到时同上，TMDB 属性用 `P4983` |
| 可选 | TMDB（调用方传 key） | `/movie/{id}` / `/tv/{id}` / `/find/{imdb}`，`language=zh-CN`，简介空回退 `en-US`；图片用 `/configuration` 的 `secure_base_url`，尺寸优先 w500 / w1280 |

**只按外部 id 匹配，不按片名搜索。** 没有可用 id（或 id 形状不对：IMDb 必须是 `tt` +
7–10 位数字，TMDB / TVDB 必须是 1–10 位纯数字）时返回
`ScrapeError::NoMatch`，且**一个请求都不发**（wiremock 用例断言 `received_requests` 为空）。
好处是不会误配，也不需要打分器。

发给第三方的只有外部 id：TVmaze 的 `imdb` / `thetvdb` 查询参数、Wikimedia 的
`haswbstatement:P345=…`、TMDB 的 `/find/{imdb}`。**不发片名、不发媒体服务器地址、不发任何令牌**；
TMDB key 按格式走两条通道：v4 读取令牌（`eyJ` 开头的 JWT）放 `Authorization: Bearer`，
v3 `api_key`（32 位十六进制）放查询串；两种都不像时 `Scraper::new` 返回 `KeyInvalid`，
一个请求都不发。错误类型不含地址，错误文案与日志也不会带出 key。

图片署名：

- 维基自由图片必须有作者（`extmetadata.Artist`，剥掉 HTML）与许可（`LicenseShortName`），
  并带上 `LicenseUrl` 与文件描述页；缺任一项就不用这张图（合理使用的海报本来也过不了
  `pilicense=free`）。
- TVmaze / TMDB 的图片只要求链接回来源页（`ScrapeResult::page_url`）。

限流与客户端：独立 `reqwest::Client`（rustls + 平台根证书，不共享 provider 的鉴权头），
User-Agent 固定为 `Nova/<版本> (https://github.com/mengnanquq/nova)`。每来源一个限流器：
TVmaze ≤2 次/秒、Wikimedia 串行 ≤1 次/秒、TMDB ≤4 次/秒；
429 读 `Retry-After`：不超过库内上限（默认 2 秒）就等这么久再重试，超过就**立刻**返回
`RateLimited`（带着服务端给的原始等待时长）由上层退避；超时 15 秒；只对幂等 GET
最多重试 2 次。
错误分为 `Network` / `RateLimited` / `NotFound` / `KeyInvalid` / `Decode` 五类（TMDB 的
`status_code 7` → `KeyInvalid`，`34` → `NotFound`）。

跳转也按来源限制：TMDB **一个都不跟随**（key 不能跟着 `Location` 发出去）；TVmaze 只允许
同一 origin 或 `*.tvmaze.com`、最多 3 跳；Wikidata / Wikipedia 只允许同一 origin。不符合
策略的 3xx 不跟随、按 HTTP 失败处理，跳转目标收不到任何请求（wiremock 用例断言）。

来源 base URL 可注入（`BaseUrls`），所以全部网络用例用 wiremock 离线跑；真机抽查是
`#[ignore]` 测试（`tests/live.rs`），TMDB 的真机测试从 `NOVA_TMDB_LIVE_KEY` 读 key，
没设置就直接跳过。

### 应用侧接入（合并层 / 触发 / 图片 / 清理）

`crates/nova-app/src/scrape.rs` 把 `nova-scrape`（抓）与 `scrape_cache`（存）接到视图层。
三件事各有一个唯一出口：

| 问题 | 出口 | 行为 |
|---|---|---|
| 该不该拉 | `scrape::plan` | 只看本地状态，返回 `None` 时**一个请求都不发** |
| 怎么显示 | `scrape::Overlay` | 服务端优先，刮削只补空缺；关闭功能时是**空** overlay |
| 怎么清 | `scrape::purge` | 按来源 / 时间删行，并删掉对应的图片文件 |

**开关与零请求。** 唯一的开关读取点是 `Local::scrape_enabled()` =
`Local::pref_scrape_enabled()`（默认 false，`Local` 内的 `AtomicBool`，启动时由偏好播种）
`||` debug 构建下的调试开关。设置页切开关时先改这个原子值（立即生效、关掉时
overlay 立刻消失、**不清缓存**），再在后台把 `prefs.scrape_enabled` 写进 SQLite；
写失败则回滚到库里的真值并在页面上显示错误。唯一的网络入口是
`scrape::scrape_target`，它第一件事就是检查开关（关闭 → `ScrapeError::NoMatch`，不发请求）；
`plan` 在关闭时直接返回 `None`。wiremock 用例 `disabled_scrape_makes_zero_requests`
断言 `received_requests` 为空，并在同一组 mock 上打开开关证明“真的会发”。

**合并层只补空缺。** `Overlay::apply` 只填服务端为空的简介，不动标题 / 排序键
（所以「最近添加」顺序与本地搜索都不受影响：本地搜索只匹配标题）。
海报 / 背景图同理：服务端有图就用服务端图片键，没有才用 `ImageKind::ScrapedPoster` /
`ScrapedBackdrop`（`CardView.poster_kind` / `DetailView.backdrop_kind`）。
简介在**详情页与列表页**口径一致：详情页走 `Overlay::apply`，首页 / 媒体库 / 搜索的
`card_view` 也在服务端简介为空时取 overlay 的简介（只补 `overview`，不动标题 / 排序 /
入库时间；首页 hero 就是第一张卡，因此同样生效）。

来源优先级固定成 `scrape::priority` 里的表（不是散落的 `if`）：

| 字段 | 电影 | 剧集 |
|---|---|---|
| 简介 / 海报 / 背景图 | TMDB（有 key）→ Wikipedia | TVmaze → TMDB（有 key）→ Wikipedia |
| 集剧照 | — | TVmaze → TMDB（只从剧集行的 `episodes` 映射里取，不逐集请求） |

三条额外规则：

- **中文简介跨来源优先**：先按优先级找第一个中文简介，没有中文再按优先级取第一个任意
  语言的（例：TVmaze 英文 + TMDB 中文 → 用 TMDB 的中文）。`Overlay::overview` 把
  实际取用的来源一起返回，署名（`Overlay::credits`）与界面显示同源：正文来自 TMDB
  就署 TMDB 并带 TMDB notice，不会按优先级重新猜成 TVmaze。
- **没有 TMDB key 时 TMDB 行完全不参与**（连已缓存的也不用）。生效 key 的优先级是
  「内置 key → 用户 key → 没有」：内置 key 存在时（发布包）**不读、不用、也不删**密钥环
  里的 `tmdb/api-key`；没有内置 key 时（开发构建）从密钥环读用户 key
  （`Local::tmdb_key()`：启动解析一次、之后读内存缓存；设置页保存 / 删除在后台写，
  结果按序号落地）。删用户 key 或换成不同的用户 key 时 `purge_scrape(Tmdb, None)`
  清掉全部 TMDB 行与图片文件；**内置 key 变化不 purge**（进程里没有可比的旧内置 key）。
- **已「解除匹配」的条目整条不参与**：`plan` 不发请求，`Overlay` 也不显示。
  `scrape_dismissed` 只给详情页的调试通道读（`Overlay::load_detail`）；列表页的
  `Overlay::load` 不额外查这张表（dismiss 时行已经删掉，列表本来就不会显示）。
- **关闭功能 ⇒ 连已缓存的刮削内容也不显示**（方案 §12.1）：用户关掉功能时期望界面回到
  纯服务端数据；真机验收会往真实库里写 `scrape_cache`，下次正常启动（prefs=false）不能看到。

**图片管线。** 第三方图片用独立 scheme `nova-scrape://image/<段>?u=<真实地址>&w=<宽度>`：

- 缓存键由合成 URL 决定，服务端图与刮削图**不会互相顶替**（同一个条目同一视角换图源时，
  同键会被图片服务当成“已请求”而永远看不到新图）。路径里**不含条目 id**：键只由
  「真实地址 + 图片种类 + 宽度」决定，清理时用同一个函数就能从缓存行还原全部键
  （见下文 `scrape::purge`）；同一个真实地址被多个条目引用也只落一份文件；
- `u=` 只接受 **https**：`http` / `data` / `file` / `javascript` 等 scheme 一律拒绝
  （`parse_scrape_url` 返回 `None`，远程下载器不会去访问非 TLS 资源）；
- `ImageSpec::from_key` 对三种 `Scraped*` kind 直接返回 `None`，服务端图片解析器从不认
  `nova-scrape://`；
- 下载器按 scheme 分流（`images::RoutingFetcher`）：服务端图片走 `ProviderFetcher`（带会话
  令牌），第三方图片走 `RemoteImageFetcher`（**独立** `reqwest::Client`，只有 UA
  `Nova/<版本> (…)`）。鉴权头因此不可能泄漏到第三方；
- 复用同一个 `<data>/images` 目录与 `ImageCache`：键空间已由 scheme 隔开；暂不按来源分
  配额（要分预算得给 `image_cache` 加 `origin` 列 = 下一次迁移）。

**触发。** 不做整库扫描：

- **详情按需**：`Shell::open_detail` 先用缓存贴一屏，再 `spawn_scrape`（剧集走
  `Scraper::scrape(Series)`，一次带回整部剧的简介 / 海报 / 327 集剧照；电影走
  `scrape(Movie)`）。季 / 集不单独请求，一律上溯到所在剧集。
- **后台慢补**：一次视图落地后 1 秒（去抖）取图片服务的**可见窗口并集**，挑服务端缺图的
  条目，每轮最多 4 条（`MAX_SLOWFILL_PER_PASS`）、并发 2（`SLOWFILL_CONCURRENCY`）。
- **按来源记账**：`Scraper::scrape_with_attempts` 返回每个真正访问过的站点的
  `ScrapeReport`（`Vec<ScrapeAttempt>`）。TVmaze 404、Wikipedia 成功时两行都写：
  只取最终结果会把 TVmaze 的失败盖掉，它就没有退避行、每次打开都重来。
- **失败只写退避行，不推消息**：`NotFound` / `NoMatch` → `no_match`（30 天），其余
  （含 `RateLimited`）→ `error`（1h → 6h → 24h → 7d）。429 带 `Retry-After` 时
  `next_retry_at = max(退避表, now + min(Retry-After, 30 天))`（存储层
  `record_scrape_failure_with_retry`；封顶防止离谱的大数让条目永不重试）。成功写 `status = ok`、`fetched_at = now`；
  已被解除匹配的写入被 SQL 层跳过，界面不重建。
- 结果落地走 `UiMessage::Scrape` → `Shell::apply_scrape`：详情页重贴（保留选中季），列表页
  按当前路由重建；代次 / 路由不匹配的晚到结果丢弃并打一条 debug 日志。
- **SQLite 与 JSON 不占 async 线程**：`scrape_item` 的 `plan`（读库）和写回
  （`commit_report`：退避行 / 成功行 + 327 集 JSON 序列化）都放进 `spawn_blocking`；
  网络请求仍走 async。

**列表页不读 `episodes`。** 剧集行的 `episodes` 是整份「（季,集）→ 剧照」JSON（327 集实测
50–150 KiB），列表只需要海报 / 简介：`Overlay::load` 用
`Database::scrape_rows_summary_for`（该列固定成 NULL），详情页才用 `scrape_rows_for` 读全行。
详情页的 `Overlay` 在装载时把每行 JSON **解析一次**成 `(季, 集) → 条目` 的内存索引
（`CachedRow.episodes`）；`still` / `episode_overview` 直接查表，不逐集反序列化
（327 集 × 每集一次就是 O(n²)）。

**清理时机。** TMDB 条款要求缓存不超过 6 个月：

- 启动时 `Local::open` 调一次 `scrape::purge(Tmdb, now - 180 天)`；
- `ui::run_window` 里挂一个 24 小时的后台任务（首 tick 立即跑，与启动那次幂等）；
- 用户删 key 时调 `purge(Tmdb, None)`（S4 接入；S3 只提供函数 + 测试）；
- `purge` 用图片服务**同一个函数**（`images::scrape_cache_key`）从行里的海报 / 背景图 /
  每集剧照合成缓存键（按 `Scraped*` 种类与对应宽度），调 `ImageCache::remove` 删文件与
  索引，再删行。直接拿真实地址算 `cache_key` 是另一把钥匙，会留下文件和索引；
- `ImageCache::remove` **先删文件、再删索引**：删文件失败时保留索引并打日志（下次清理 /
  LRU 淘汰还会再试），不会留下磁盘上找不回的孤儿文件。

## 本地数据

| 数据 | 位置 | 说明 |
|---|---|---|
| 配置与偏好 | SQLite `preferences` | 见 `UserPreferences`；客户端刮削开关 `scrape_enabled` 默认关 |
| 媒体索引缓存 | SQLite `items` / `sources` / `streams` | 可整表重建，服务端是唯一事实来源 |
| 刮削缓存 | SQLite `scrape_cache` | 客户端刮削结果，每个条目每个来源一行；可重建，默认关闭 |
| 刮削解除标记 | SQLite `scrape_dismissed` | 用户「解除匹配」的条目：不显示刮削结果，也不拉取 |
| 图片缓存 | 文件系统，按内容哈希命名 | 有容量上限与 LRU 淘汰 |
| 凭证 | 系统凭证存储 | 不落 SQLite，不落日志 |
| 崩溃报告 | `<data>/crash/` | panic hook 写的本地诊断（Unix `0600` / 目录 `0700`；Windows 依赖用户目录 ACL，最多 20 份）；导出包在 `crash/exports/`（最多 10 份），不联网 |

`<data>` 的解析顺序：`NOVA_DATA_DIR` 优先；否则 Linux/BSD 用 `$XDG_DATA_HOME/nova` >
`$HOME/.local/share/nova`，macOS 用 `$HOME/Library/Application Support/nova`（显式
`XDG_DATA_HOME` 时优先），Windows 用 `%LOCALAPPDATA%\nova` > `%USERPROFILE%\AppData\Local\nova`
> `%APPDATA%\nova`。实现在 `nova-app::env`（`Platform` / `DataDirEnv`），平台规则是显式
字段，非宿主平台也能在 Linux 上单测。

### 本地 schema 版本（v8）

`PRAGMA user_version` 当前是 **8**。旧库在 `Database::open` 时按 v1→v8 顺序补齐，
整个迁移在一个事务里，失败回滚、重复打开幂等，无需手动迁移（DDL 见
`crates/nova-storage/src/schema.rs`）。

v5 新增两张表，存客户端刮削（服务端缺海报 / 简介 / 剧照时自己按外部 id 补）的结果。
两张表都是可重建的缓存，`ON DELETE CASCADE` 挂在 `items(server_id, id)` 上：删条目
（包括整库刷新后的 `prune_unreachable`）或删服务器时一起清掉。

- `scrape_cache(server_id, item_id, source)`：`source` 取 `tvmaze` / `wikipedia` / `tmdb`，
  `status` 取 `ok` / `no_match` / `error`；`poster_credit` / `backdrop_credit` / `episodes`
  是 JSON 文本列（署名与「（季,集）→ 剧照」的结构由 `nova-scrape` 定义，存储层原样
  存取）；`fail_count` + `next_retry_at` 记失败退避（1h → 6h → 24h → 7d，`no_match`
  固定 30 天），时间由调用方传入。
- `scrape_dismissed(server_id, item_id)`：「解除匹配」的标记。解除时同时删掉该条目的
  缓存行，`due_for_scrape` 对已解除的条目一律返回 false；「重新自动匹配」
  （`clear_scrape`）清行并取消标记。

`fetched_at` 的语义是**最近一次成功抓到内容的时间**（不是最近一次尝试的时间）：
从未成功过的行（第一次就失败 / `no_match`）写 `0`，失败只改 `status` 与退避字段，
不动 `fetched_at`。代价是这一列不能当「最近一次尝试时间」用——需要那个时间就另加列。
好处是按时间清缓存时不会把只失败过的行当成旧内容，也不会因为一次失败把时间往后推、
让旧内容躲过清理（S3 写行时不要用 `now` 填 `fetched_at`；失败路径根本不传这一列，
就算传了存储层也会归一化成 0）。

v6 给 `items` 加了 `date_created`（服务端的 `DateCreated`，unix 秒）与索引
`idx_items_date_created(server_id, date_created)`，并删掉 `idx_items_updated_at`；
v7 又给「继续观看」加了 `resume_rank`（服务端 Resume 的返回顺序）：

- **`updated_at` 是纯本地记账**（这一行最后一次被写进来的时间），不是任何用户可见
  的排序键。整库同步在一次调用里写完全库，秒级时间戳全落在同一秒，
  `ORDER BY updated_at DESC` 实际退化成标题序；详情刷新 / 搜索命中 / `NextUp` 补条目
  又各自写 `unix_now()`，点开过详情的片会跳到「最近添加」最前。
- 「最近添加」（首页那一行、库页的「最近添加」排序、本地搜索的顺序）改成
  `ORDER BY date_created DESC, sort_title, id`。SQLite 的 `DESC` 把 NULL 排最后，
  所以“服务端没给 / 解析失败”的条目自然落在有时间的条目之后，再用标题兜底保证稳定。
- 「继续观看」的顺序来自**服务端 Resume 列表**（`/Users/{id}/Items/Resume`，实测
  Emby 4.15 按 `DatePlayed` 倒序，Jellyfin 未验证）：刷新时把这个顺序写进 `resume_rank`（数值越大越靠前），
  首页按 `resume_rank DESC` 排。整库同步不写 `resume_rank`，所以刷新一次顺序不会丢。
  **不按有没有 `last_played_date` 分块**：Emby 4.x 的列表响应一律不给这个字段
  （只有单条详情给），按它排会让「打开过详情」的条目永远压在「没打开过」的前面，
  两块之间还会倒挂。没有服务端顺序的行（旧缓存 / Resume 失败 / 不支持的服务器）
  退回整体老顺序 `updated_at DESC, sort_title`，`resume_rank IS NULL` 保证有顺序的
  排在前面；过滤后只剩几十行，排序不需要 `updated_at` 索引。
- Resume **成功**时才整体覆盖顺序：先把该服务器所有 `resume_rank` 清成 NULL，再按
  返回顺序编号，所以掉出「继续观看」的条目必须回到底部（否则它会带着旧编号永远卡在
  行首）。Resume 返回空列表 → 全部清掉；Resume 失败 / 离线 / 端不支持 → 一条都不动
  （失败表示“不知道”，不能当成“没有续播”）。只有 401 例外：它会把会话标成过期。
- Resume 会按 `TotalRecordCount` 翻页取全（每页 200 条，总上限 2000 条，超出打 warn），
  因为首页这一行不截断。请求只要顺序，所以带 `EnableUserData=false`、
  `EnableImages=false`、`Fields=` 置空，把响应体压到最小。
- 播放时间**不单独占列**：它已经在 `payload`（`MediaItem::user_data`）里，没有生产
  代码按列读它。退出播放后回拉的单条详情会把最新的 `LastPlayedDate` 写进 payload，
  同时把 `resume_rank` 写成当前最大值 +1——刚播完的片不需要等下一次刷新就排到第一；
  下一次 Resume 成功后被服务端顺序整批覆盖（服务端此刻也应当把它排在第一）。
- 已知限制：别的设备正在看、本机从没打开过详情的**集**不会进缓存（列表刷新只拉库的
  直接子项），所以它不会出现在首页「继续观看」里；写顺序时找不到这一行会跳过。
- 旧行的 `date_created` 是 NULL（旧 payload 里没有这个字段，没法回填）。升级后
  首次整库同步完成前，「最近添加」暂时按标题排序，同步后恢复。迁移里**不回填**：
  旧 payload 根本没有这个字段，回填结果注定全是 NULL。
- 为什么摊平成列而不是 `json_extract(payload, '$.date_created')`：真机库副本
  （9978 行）实测一次排序 18–20ms，加了列之后（走索引）约 5ms，而且每次首页重建都
  要跑一遍。索引只在 `(server_id, date_created)` 上，末尾的 `sort_title, id` 交给
  SQLite 的临时排序。

v8 给 `items` 加了 `search_key`：标题按**本地搜索的口径**归一化之后的串（见
`docs/ui-architecture.md` 的搜索章节）。`ALTER` + 全表回填是**一次性**的 O(行数)
成本，量级：**约 1 万行在 debug 构建下 0.1–0.2 s，10 万行约 1–1.5 s**。1 万行那档
有一次 debug 构建下的真实迁移做依据，10 万行是按 `nova_core::fold` 的逐行处理量线性
外推的**推导值**（未实测）。两个数都包含 `ALTER`（与回填在同一个事务里），release
构建会更快。

- 为什么要这一列：SQLite 的 `LIKE` / `lower()` **只折 ASCII 大小写**，标题 `AMÉLIE`
  用 `amélie` / `É` 查不到（`É` 与 `é` 字节不等），全角 `ＡＢＣ` 用 `abc` 也查不到。
  把归一化搬到写入时（`upsert_items` 与迁移回填都走 `nova_core::fold`），SQL 只对
  折好的 `search_key` 做 `LIKE`，Rust 侧再用同一口径复核，两边不会漂移。
- **不用** SQLite 自定义函数（`rusqlite` 的 `create_scalar_function`）：那要在每个
  连接上注册（漏一处就悄悄退回 ASCII），而且把折叠放进每行每次搜索的 FFI 回调里；
  列只在写入时付一次成本。`LIKE '%词%'` 本来就吃不到索引，全表扫的常数反而更小。
- **必须回填**，且回填走 Rust 而不是 SQL（SQL 的 `lower()` 正是要绕开的限制）。回填
  与 `ALTER TABLE` 在同一个迁移事务里：要么都生效，要么都回滚。

### 刮削缓存的清除（TMDB 条款 / 删 key）

TMDB 条款要求缓存不得超过 6 个月、用户删掉 key 后要把缓存清空。两个函数负责这件事
（都在 `crates/nova-storage/src/scrape.rs`）：

| 函数 | 删什么 |
|---|---|
| `purge_source(source)` | 某个来源的**全部**行（删 key、条款要求清空时用） |
| `purge_older_than(source, before_ts)` | 某个来源里 `0 < fetched_at < before_ts` 的行（定期过期清理） |

**两者都不按服务器划分**：同一来源的缓存行无论属于哪台服务器，都是同一份第三方条款
下的数据，删 key / 过期清理必须一次清干净；按服务器划分只会漏掉别的库，而
`scrape_cache` 是可重建的缓存，多删没有正确性代价（反正下次会重新拉）。两者都返回
被删行数，方便上层打日志与测试。

`purge_older_than` 按成功时间判，与当前 `status` 无关：一次成功之后又失败的行仍带着那次
成功的内容，条款限制的是内容的缓存时长，所以它一样会过期。`fetched_at = 0` 的行从未成功、
不含内容，不删（只会丢掉退避状态）。

### 解除匹配与在途请求的竞态

`dismiss` 之后，之前发出去、还没回来的抓取请求会照样走到写入（`upsert_scrape_row` /
`record_scrape_failure`）。两个写入在 SQL 里自带
`NOT EXISTS (SELECT 1 FROM scrape_dismissed …)` 判断（失败记账在同一个事务里），命中
标记就一个字都不写，并把「被跳过」反映在返回值里（`Ok(false)` / `Ok(None)`）。
调用方必须当真：被跳过表示这次结果没落库，不要当成写入成功去更新界面状态。
`clear_scrape` / `undismiss` 之后重新到期，再拉一次即可。

刮削相关的读写只在 `crates/nova-storage/src/scrape.rs`，本层不依赖 `nova-scrape`：
行结构与来源枚举在 storage 里定义，由 S3 做转换。

### 整库刷新请求哪些字段（`Fields`）

`items()`（整库刷新，每页 200 条）和 `children()`（季 / 集）都是**列表类**端点，
服务端默认只给一部分字段，想要的必须写进 `Fields=`：

| 端点 | `Fields` |
|---|---|
| `GET /Users/{id}/Items`（`items()`） | `MediaSources,ChildCount,ProductionYear,Overview,ProviderIds,DateCreated` |
| `GET /Users/{id}/Items?ParentId=…`（`children()`） | `ChildCount,ProductionYear,Overview,ProviderIds,DateCreated` |
| `GET /Shows/NextUp` / 单条详情 | 详情与 NextUp 本身就是完整 DTO（详情不带 `Fields`），NextUp 只额外要 `Overview` |

为什么要这些字段（`children()` 不要 `MediaSources`，其余相同）：

- `MediaSources`：资源的 `Size` / `Container` / `MediaStreams`（详情页的规格行）。
- `ChildCount`：剧集的季数 / 季的集数。
- `ProductionYear`：不请求时列表整页年份为 `null`（实测 Emby 4.15；Jellyfin 未验证），
  「发行年份从新到旧」
  排序会退化成标题序。
- `Overview`：不请求时**全库**简介为空——实测 Emby 4.15（Jellyfin 未验证）：7324 部电影 +
  2500 部剧集里简介非空的 **0 条**（只有点开过详情的几条会单独补齐）；加进 `Fields`
  之后整页都有。
- `ProviderIds`：TMDB / IMDb / TVDB 外部 id（`MediaItem::provider_ids`），同样只有
  显式请求才给；不请求时全库一条都没有。字典的键大小写不可信（Jellyfin 写 `Tmdb`，
  部分 Emby 库写 `TMDB`），所以映射层按大小写不敏感归一化（`RawProviderIds`）。
- `DateCreated`：服务端的入库时间（`MediaItem::date_created`，unix 秒），「最近添加」
  的排序键。列表接口不请求时是 `null`（与 `ProductionYear` 同理，实测 Emby 4.15；
  Jellyfin 未验证），整库缓存里就一条
  入库时间都没有，那一行只能退化成标题序。值形如 `2023-05-01T12:34:56.0000000Z`，
  由 `mapping::parse_server_date` 解析（小数位任意、带 `Z` 或时区偏移或都不带都认，
  认不出就是 `None`）。详情（`/Users/{id}/Items/{id}`）与 `/Shows/NextUp` 的 DTO
  本来就带这个字段，不用额外写进 `Fields`；详情响应万一没给，写缓存时保留列上的旧值
  （`COALESCE`）与 payload 里的旧值（`keep_library_membership`）。

两个坑：

1. **不在 `ItemFields` 枚举里的字段会被服务端静默忽略**（例如 `RunTimeTicks`，它不
   是合法成员，列表里永远拿不到时长；枚举见 Jellyfin OpenAPI 的
   `components.schemas.ItemFields`）。加字段前先去枚举里确认，不要凭 DTO 字段名猜。
2. `MediaSources` 虽然能把资源带回来，但列表里 `MediaSources[].RunTimeTicks` 仍然是
   `null`，时长只有详情 / `PlaybackInfo` 才有。

体积与超时（真机实测，Emby 4.x、7324 部电影 + 2500 部剧集）：单部电影的 payload
947 B → 1214 B（简介平均 195 字节，外部 id 额外几十字节），全库 `items.payload`
合计约 +2.6 MB（≈11.96 MB）；一页 200 条约 200–300 KB 响应，远低于 30 秒的单请求
超时（`DEFAULT_REQUEST_TIMEOUT`）。所以分页策略（`ITEMS_PER_PAGE`）、超时、重试都
不需要改。同一台服务器上整库刷新的耗时：约 19 s（同一台机器、
同一天、同一命令行，单次采样）。

仍为空的部分是**服务端真的没有数据**，不是同步漏字段：6 部电影没有简介、
4 部电影一个外部 id 都没有、96 部电影 + 1 部剧集没有海报也没有背景图。

`provider_ids` 在 `MediaItem` 上是 `#[serde(default)]`：`items.payload` 存整个结构，
旧行没有这个键也能反序列化，加字段**不需要数据库迁移**，刷新后自然写上新值。

### 季 / 集是按需缓存，不是刷新的一部分

列表刷新（`refresh::sync_library`）只拉**媒体库的直接子项**（电影 / 剧集）：季与集
在服务端没有库归属，递归拉回夹在几万行里写不出正确的 `parent_id`（见上文
「在线 / 离线状态模型」与 `refresh.rs` 里 `with_kinds` 的注释）。季 / 集由
**打开剧集详情时按需拉取**：

1. `children(剧集)` → 季，`Local::cache_children(剧集, 季, complete = true)` 写缓存；
2. 默认季（第一个季号 > 0 的季，没有就第一季）→ `children(季)` → 集，同样写缓存。

`cache_children` 的清理只在 `complete = true` 时发生：
**只删这个父项下本次没返回的直接子项，并递归删子树**（季被删时它的集一起走）。
删除范围永远限定在 `parent_id = <这个父项>`，不会波及别的季 / 别的剧集。

`complete` 的判定（`ui::children_complete`）只有两个条件都成立才为真：

1. **请求成功**。请求失败（网络 / 5xx / 没令牌）时**完全不写缓存**——集这一层失败时
   连 `cache_children` 都不调，否则“失败”会被折成空列表，整季已缓存的集按“服务端
   删了”全清掉（`failed_episode_fetch_keeps_cached_episodes` 锁这条）。
2. **没有一条因为 `LocationType == "Virtual"` 被丢弃**。缺失集通常意味着服务端暂时
   看不到文件（NAS / 挂载点掉线时整季都会变 `Virtual`），这时只 upsert、一条不删，
   debug 日志会写明“只写不删”的原因（`virtual_items_disable_cache_pruning`）。

其余情况（分页 / 部分成功 / 有缺失集）一律只 upsert，一条不删。

刷新后的 `prune_unreachable` **不会**误删这些缓存：`unreachable_item_ids` 对季 / 集
的判据是“父项不是本地条目”（层级断了），父项还在的季 / 集一条都不进清理名单
（`crates/nova-storage/tests/storage.rs` 的
`unreachable_prune_keeps_cached_seasons_and_episodes_with_live_parents` 锁这一点）。

剧集条目上的观看进度优先用服务端给的 `PlayedPercentage`（`UserData::played_percentage`）：
`children(季)` 回来的集一般**没有** `RunTimeTicks`，退回 `resume_position / runtime`
会恒为空。缺字段（旧版服务端 / 本地写入的行）时才退回按时长算，两者统一在
`MediaItem::progress_fraction()` 里，不重复实现。

实测（一台 Emby 4.x、`children(季)` 16 集，`NOVA_LOG=…provider=debug` 的
“子项字段可用性”日志）：`RunTimeTicks` 16/16、`Overview` 16/16、
`PlayedPercentage` **0/16**、`LocationType` **0/16**。所以：

- 进度不能只靠百分比：这台服务器上就完全拿不到，`resume_position / runtime`
  仍是主力（阈值判断因此必须两条都支持）；
- “缺失集过滤”（`LocationType == "Virtual"`）在这台服务器上是**空跑**：它只在
  真的报了 `Virtual` 的服务端 / 库上生效，不能拿它当“为什么这集不显示”的默认解释。
