# 路线图

每个阶段都有明确的**出口条件**。出口条件不满足就不进入下一阶段——尤其是阶段 1，
播放引擎选错会让后面所有 UI 工作白做。

对账口径：未勾选项只有拿到**当前源码 + 测试/实测证据**才打勾；部分实现、跳过的用例、
"环境不具备所以没跑"都不算通过。首发范围已扩为 Windows、Linux、macOS；发布者签名不做，zsync 与 Flatpak 不在本次范围（见阶段 5）。

## 阶段 0 — 骨架（已完成）

- [x] Cargo workspace、工具链、fmt/clippy/CI
- [x] `nova-core` 统一媒体模型 + 轨道选择 + 播放状态机（阶段收尾时 41 个单元测试；
      现行测试清单见 [测试说明](testing.md)）
- [x] 架构文档、ADR 流程
- 出口：`cargo test --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo fmt --all -- --check` 全绿（与 `.github/workflows/ci.yml` 的三条命令一致）

## 阶段 1 — 播放技术原型（选型已定：libmpv 零拷贝）

必须先做完，才能决定引擎，然后才开始写界面。

- [x] 环境摸底：GStreamer 1.28.9 / libmpv 0.42 / libVLC 3.0.24 头文件齐全
- [x] `spikes/playback-proto`：GStreamer 解码 → RGBA 帧，硬解探测，Slint 图像路径实测
- [x] `spikes/libmpv-proto`：libmpv SW 渲染 API headless 实测 + 逐段计时
- [x] libVLC 评估：vmem 路径会削弱硬解，Rust 绑定停更 → 排除
- [x] ADR-0001：主引擎定为 libmpv（OpenGL 零拷贝），GStreamer 备选，libVLC 排除
- [x] **Gate 1.5-A 真机通过**：Slint 窗口 + libmpv 零拷贝跑通（Arc B580，`hwdec-current=vaapi`），
      render p50 206 µs（1080p60）/ 274 µs（4K），CPU 0.07–0.14 核

出口条件：

1. ~~1080p60 一帧"解码 + 转 RGBA + 交给界面"的 p95 成本 < 8ms~~ → **已修正**：CPU 回读路径在 4K 上不可能达标
   （实测 21–70 ms/帧），真正的出口条件改为"**零拷贝路径**在 1080p60/4K30 下不掉帧"。
2. 已批准发布平台（Linux/Wayland + VA-API）上硬解**真实生效且无回读**：Arc B580 实测
   `hwdec-current=vaapi`、4K HEVC10 零丢帧（见阶段 4 的表）。Windows（d3d11va）/
   macOS（videotoolbox）未测；首次三平台发行需分别记录验证边界。
3. 许可证与本项目兼容 → **已满足**：ADR-0002 已 Accepted，定为 `GPL-3.0-or-later`，
   与 GPL 构建的 libmpv 兼容（不再需要 `-Dgpl=false`）。
4. 结论写进 ADR，含被否决方案与反转条件 → **已满足**（ADR-0001）。

### Gate 1.5（曾是阶段 4 的前置；阶段 4 已落地，剩余项见下）

- [x] **A** Slint + libmpv OpenGL 零拷贝实机验证（`spikes/slint-mpv-gl`）
  - [ ] **A′ 1080p60 窗口零丢帧：未通过。** 嵌套 KWin 下确认了 `render_mode=window`、VA-API 零拷贝；播放中缩放和全屏未中断。两次原型各丢 14 帧，产品窗口 8.4 秒内丢 8 帧；解码器丢帧均为 0。实际显示器的垂直同步未测。[环境、判据及逐项结果](testing/wayland-acceptance.md)。
- [ ] **B** Linux/VA-API 已验证合成 4K HEVC Main10 HDR10 的解码、元数据与 SDR 窗口输出；未验证真实 HDR 显示。Windows/macOS 硬解另行验证。
- **原 C 不适用（不是通过）**：mpv `-Dgpl=false` 构建不再是当前分发的前置条件。ADR-0002 定为
      `GPL-3.0-or-later`，直接动态链接发行版的 GPL 构建 libmpv（见 `docs/packaging-distro.md`），
      不再需要 LGPL 构建。剩下的分发合规（随二进制提供 libmpv / FFmpeg 的源码获取方式）
      不是构建问题，见阶段 5。
- [x] FFI 层按 ADR-0001"复用前必须加固"的五条改造（已在 `spikes/slint-mpv-gl/src/sys.rs` 落地）
- [x] **D（断言与 watchdog）** `hwdec-current` 运行时断言 + 帧回调 watchdog 已进产品代码：
      `nova-playback-mpv` 的 `assert_hwdec`（首次拿到真实值时比对，不一致 warn）与
      `MpvEngine::needs_redraw`（播放中超过阈值没 `render()` 就要求上层重绘），
      单测 + `crates/nova-playback-mpv/tests/live.rs` 的真机用例覆盖。
- [ ] **D（用户可见提示）** 硬解降级提示在画面上**没有**了：播放页诊断块按 Netflix 1:1
      整块移除（`docs/ui-netflix-1to1.md` §11.6），`hwdec_notice` 只剩 `PlayerData` 里的数据
      与 `tracing::warn!`，用户看不到。ADR-0001 要求"界面上明确提示硬件解码未生效"，
      两者冲突，需要确认是否恢复提示。

阶段 1 曾以 Gate 1.5 阻塞阶段 4；阶段 4 已实现并实测（见下），但上面 A'/B/提示项
仍算未完成。阶段 2/3 不受 Gate 1.5 影响。

## 阶段 2 — 服务端接入（无界面）— 已完成

**不依赖播放引擎结论，可以与 Gate 1.5 并行。**

- [x] `nova-secrets`：`SecretString`（不可序列化、Debug 脱敏、`expose()` 才能拿明文）+ 平台凭证存储 + 内存实现
- [x] `nova-provider`：`MediaProvider` trait、错误模型、重试（POST 不重试）、地址校验、websocket 之外的 API 全覆盖
- [x] Jellyfin / Emby 共用映射核心 + 各自差异（`x-emby-authorization`、`Password` 字段、`X-Emby-Token` 响应头）
- [x] `nova-storage`：SQLite（WAL、`user_version` 前向迁移、事务回滚）、条目/资源/媒体库/偏好/同步状态/图片 LRU
- [x] 真实 Jellyfin 开发服务端：`scripts/jellyfin-dev.sh`（含 Jellyfin 12 的初始化顺序坑，见 `docs/testing.md`）
- [x] 安全加固：拒绝基址 userinfo、拒绝 `..` 路径段、设备名严格校验、429 `Retry-After`、数组长度上限（见 provider 测试）
- [x] ~~`nova-cli`~~：阶段 2 的验证入口（登录 / 媒体库 / 条目 / 播放地址 / 进度），**已整体移除**：
  现在只有 `nova-desktop`，界面能力全部由调试通道驱动（见 `docs/debugging.md`）
- [x] 真机集成测试（Jellyfin 12.4.0）：登录 → 1 个库 → 8 条 → 详情时长 → 1 个资源 → `Range 206 video/mp4` → 进度上报
- [x] 跨进程会话恢复：进程 1 `login`，进程 2/3 不重新登录即可工作（`user_id` 落库 + 惰性 `/Users/Me`）
- [x] 离线缓存：调试通道 `{"cmd":"items","parent":…}` 只读本地缓存（`data_source:"cache"`），
  服务端不可达时仍可列出条目与媒体库（见 `docs/debugging.md` §1.1.5）
- [x] 防泄漏实测：SQLite 里密码与令牌出现次数均为 **0**，只存 `credential_key`

**出口条件已满足。** 阶段收尾时全仓 251 个测试通过，clippy/fmt 干净；现行测试分层与
清单见 [`docs/testing.md`](testing.md)（数量随代码增长，不再抄进本文件）。

### 阶段 2 遗留债（已修，保留根因备查）

1. ~~列表响应不带 `ParentId`~~ **已修**：递归列表按类型回填（电影/剧集是库的直接子项才回填，
   季/集的父项各不相同，不能统一写），`children()` 全量回填。
2. ~~`Limit` 数的是服务端原始记录~~ **已修**：`items()` **总是**带 `IncludeItemTypes`
   （调用方没指定类型时用 `DEFAULT_BROWSE_KINDS` = 电影/剧集/季/集），`Folder`/`CollectionFolder`
   不再占 `Limit` 与 `TotalRecordCount`，`Page::total` 报告过滤后的总数。
   回归测试：`nova-provider/tests/core_type_compat.rs::empty_kinds_and_paged_request_keep_wire_params`
   钉住空 `kinds` 的默认过滤（`Movie,Series,Season,Episode`）与分页参数。
3. ~~无法只发 `Stopped`~~ **已修**：`report_stopped` 是独立方法（结束会话由它独占），
   `report_progress` 不再兼职发停播——`played=true` 也只报位置。
4. ~~`public_info()` 返回完整 `ServerInfo`~~ **已修**：改为窄结构体 `PublicServerInfo`，
   另给 `public_info_as_server_info()` 只合并 name/kind/version，不碰会话字段。
5. ~~`Library` 没有被缓存~~ **已修**：SQLite `libraries` 表（schema v4，带 `position` 保留服务端顺序，
   `replace_libraries` 先删后插），离线启动恢复真实库名与顺序，不再是合成的「全部」标签。
6. ~~`MediaSource` 缺 `runtime`~~ **已修**：`MediaSource::runtime` 已在，来源
   `MediaSources[].RunTimeTicks`（详情 / `PlaybackInfo`）；列表里通常 `None`，
   `RunTimeTicks` 不在 `ItemFields` 枚举里。
7. ~~`ImageSet` 没有版本 tag~~ **已修**：图片缓存键是 `sha256(url ‖ 0x00 ‖ tag)`，
   `poster_tag` / `backdrop_tag` 来自 `ImageTags`；空 tag 与没有 tag 算同一个键。
8. ~~`ServerInfo.version` 恒为 `None`~~ **已修**：`authenticate()` 会拉一次
   `/System/Info/Public` 填上。
9. ~~`Page<T>` / `SortBy` / `Library` 仍在 `nova-provider`~~ **已修**：三者上移到
   `nova-core`（`crates/nova-core/src/library.rs`）单一定义，`nova-provider` 在原路径
   re-export（`nova_provider::Library` 等不变），`SortBy::as_api()` 固有方法与历史 wire
   值一起保留。分页语义随类型进入 core；`StoredLibrary` 仍是 `libraries` 表的独立
   持久化投影，由 `nova-app` 显式转换（不合并）。
10. ~~`Language` 的 ISO 639-2 归一化仍在 provider~~ **已修**：唯一实现是
   `nova_core::normalize_language`，provider 映射与 mpv `track-list → TrackSet` 共用；
   `Language::new` / serde 仍原样保存，旧偏好里的 `chi`/`zho` 不被静默改写。

### 阶段 2 遗留债（仍开放，不阻塞）

1. **`ServerInfo.version` 还没有界面用途**：目前只用于服务器信息变更检测
   （`nova-app/src/local.rs` 比较 version），界面不展示；`--json` 之类说法已随 `nova-cli` 移除而过时。

## 阶段 3 — 界面（只读浏览）— 主体完成

- [x] Slint 组件：首页、媒体库、详情页、播放页外壳（`crates/nova-ui`，17 个 `ui/*.slint`，
      设计令牌集中在 `theme.slint`）
- [x] 纯 Rust 视图模型：进度/时长/元信息格式化、badge 优先级、焦点网格移动、导航栈
      （单测在 `crates/nova-ui/src`，清单见 `docs/testing.md`）
- [x] 图片：`nova-images`——sha256(url+tag) 为键、原子落盘、坏缓存自愈、并发去重、LRU；
      界面只消费 `slint::Image`
- [x] 装配层 `nova-app`：先渲染 SQLite 缓存、后台刷新、令牌过期/未连接降级、
      可见窗口下载并发 4（预取另有独立 1 个名额，不占可见窗口）
- [x] 无头快照测试 + 逐像素断言：`crates/nova-ui/tests/snapshots.rs`（1280×800 基准）与
      1920×1080 的 vw 缩放基准；布局回归在 `nova-ui/tests/` 其余用例里
- [x] 端到端：真实 Jellyfin 数据渲染成快照（历史证据 `/tmp/home-real.png`），
      真实海报与占位共存且不跳布局
- [x] 搜索输入即时过滤：本地缓存立即出结果（`begin_search` → `Local::search_view`）→
      输入防抖 300ms 后再打服务端，晚到的旧结果按代次丢弃（`UiMessage::Search` +
      `apply_search_message`；独立 `Page::Search` 路由，见 `docs/ui-architecture.md`）
- [x] 排序交互：`LibrarySort` 四种（最近添加 → 标题 A→Z → 标题 Z→A → 年份从新到旧），
      `cycle_library_sort` 就地重排，刷新重建视图时保留用户当前排序
- [ ] 嵌套 Wayland 窗口下滚动钳位、焦点跟随、缩放/全屏已测；物理指针与触控板手感未测（见 [窗口验收](testing/wayland-acceptance.md)）。

**出口条件已满足**：能一路点到详情页并看到元数据；播放页已接引擎（阶段 4）。

### 阶段 3 遗留债

1. ~~`nova-ui` 缺搜索框的文本属性~~ **已修**：`search-text` 双向绑定 + `search-changed/submit/clear/escape`，
   输入即时过滤已接上。
2. ~~`nova-ui` 没有横幅/通知位~~ **已修**：`BannerData`（info/warning/danger + 可选动作），
   登录过期与未连接服务器改用横幅，hero 恢复显示真实内容。另外加了逐像素断言：
   横幅出现只平移内容、不改任何元素尺寸。
3. ~~`nova-images::FetchError` 无法表达 provider 的错误分类~~ **已修**：新增
   `FetchError::Rejected { endpoint, kind: RejectKind }`（`Decode` / `InvalidResponse` /
   `Server` / `Tls` / `Credentials` / `Unsupported`），provider 的 `other` 分支不再返回
   空体；只有真实的 2xx 空响应才是 `ImageError::EmptyBody`。`Rejected` 按永久失败处理
   （不重试、有下一级图源就换源），错误与日志只带脱敏 `endpoint` 与静态分类，不带
   provider 原文。401 / 403 / 404 / 5xx 仍保留真实状态码，网络 / 超时仍走 `Transient`。
4. ~~SQLite 没有 libraries 表~~ **已修**：见阶段 2 遗留债第 5 条。
5. 真实窗口模式（滚动、焦点手感、窗口缩放/全屏）未在解锁屏幕下验证——与阶段 3
   清单里那一条是同一件事。

## 阶段 4 — 播放与进度（已完成）

- [x] `nova-playback`：引擎无关的状态机/上报/恢复/选轨（虚拟时钟，无 sleep）
- [x] `nova-playback-mpv`：libmpv OpenGL render API 零拷贝；`#[ignore]` 真机用例见
      `docs/testing.md`（12 条，缺环境算失败、不算跳过）
- [x] 引擎接进 `nova-app`：GL 在 Slint notifier 里、tokio 在后台、帧 watchdog、
      `hwdec_notice` 数据（常驻诊断行已按 Netflix 1:1 从画面移除，见 Gate 1.5-D）
- [x] 播放页控制层（功能对标 Infuse，现行为视觉按 Netflix 1:1 复刻，见 `docs/ui-netflix-1to1.md`）：
      渐变遮罩、进度三态、±15s、音轨/字幕菜单、3s 自动隐藏、快捷键
- [x] 起播与播放实测（Intel Arc B580，`hwdec-current=vaapi`）：

| 素材 | 首帧 | 渲染帧 | 丢帧 | 位置推进 |
|---|---|---|---|---|
| 1080p60 H.264 | **72 ms** | 298 | 1 | 5.00s / 5.11s |
| 1080p HEVC10 | 77 ms | 298 | 0 | 5.00s |
| 4K HEVC10 | **105 ms** | 92 | 0 | 3.00s |
| 1080p30 (120s) | 105 ms | 179 | 0 | 5.97s / 6.12s |

- [x] 服务端会话注册（`POST /Sessions/Playing`）与会话标识（`PlaySessionId`）——
  没有这两样时服务端日志是 `PlaybackStopped reported with null media info`，续播点永远不更新
- [x] **进度回写打通**（400 秒素材播 30 秒退出 → 服务端 `PlaybackPositionTicks=299666666`、`Played=false`）。
  根因是三个独立的缺陷叠加，都已修：
  1. 上报体缺 `PlaySessionId` → 服务端当成"无媒体信息的会话"直接丢弃（日志 `null media info`）
  2. 从未发 `POST /Sessions/Playing`（起播注册）→ 后续 Progress/Stopped 都无处归属
  3. `Stopped` 只在 `played=true` 时发送 → 正常退出永远不落盘。现在 `report_stopped` 是独立方法，
     由"退出播放"触发，与"看完"解耦
- [x] 缓冲提示与自动重连已接线：缓冲中/重连排期都显示"缓冲中"（重连排期期间错误卡被压掉，
  有单测 `a_scheduled_reconnect_hides_the_error_card_and_keeps_buffering`）；重连退避
  0.5→8s、最多 5 次，约 15 秒用尽（见 `docs/ui-architecture.md`「网络超时与看门狗」）
- [x] 文本字幕：延迟 ±0.5s 已接到 mpv `sub-delay`（可负）；控制层可见时字幕上移让开
  按钮行（mpv `sub-pos`，对 ASS 与纯文本都生效；用 `\pos` 写死位置的事件不受影响，
  见 `docs/ui-architecture.md`「音轨 / 字幕菜单」）。图形字幕（PGS）由引擎渲染，
  菜单标注"引擎渲染，样式不可改"（合成色块夹具的像素验证见 `docs/testing/track-acceptance.md`）
- [x] **外挂字幕两条入口都已接线**：
  - **本地文件**：字幕菜单「加载外挂字幕…」/`U` 走系统 XDG FileChooser portal 挑文件
    （`nova-app/src/player/subtitle_file.rs`，只接受本地绝对路径，见
    `docs/ui-architecture.md`「外挂字幕（本地文件）」）。
  - **服务端外挂轨**（`PlaybackInfo` 的 `MediaStream.is_external` + `DeliveryUrl`）：provider
    用有权客户端、只允许同源 `http`/`https`、认证走请求头、不跟随重定向、10 MiB 有界读取；
    字节落成 `0700` 目录 / `0600` 文件，只有**本地路径**交给 mpv。菜单把服务端外挂轨单独列出，
    选中后经 `sub-add` 生效；换片 / 退出 / 改选内嵌轨 / 切服会作废在飞请求并删临时文件。
    真实 mpv 验收：mock Jellyfin `PlaybackInfo` → 外挂轨 → 临时文件 → `sid=1`。
  - 引擎层不再下载 URL（旧实现会把带令牌的播放头发给 `DeliveryUrl` 的 host）；两条入口
    最终都只把本地路径交给引擎。
- [x] **续播闭环**：同一素材第二次起播从服务端位置继续（40s 退出 → 再播 3s → 服务端记 42.9s）。
  做法：起播前用 400ms 上限向服务端刷新条目与资源（失败/超时退回缓存；本地没有播放源时
  上限放宽到 10s，等服务器的明确答复，见 `docs/ui-architecture.md`），因为续播点只有服务端的是准的——
  只读本地缓存会出现"上次看到 45 秒，这次又从 0 开始"。
- [x] 长时间播放实测（150s）：位置 149.97s / 墙钟 150.14s（比值 0.999），丢帧 0
- [x] 内存与句柄实测（90s）：RSS 294,976 → 295,316 kB（+340 kB），fd 稳定 41，线程稳定 40
- [x] **本机播放引擎 2 小时长跑**：640×360@30 H.264 合成片，VA-API 解码、EGL 无窗口渲染、`ao=null`。
      实测墙钟 7300.020s、播放位置 7299.853s；121 个分钟采样中位置与渲染帧均持续推进，
      共渲染 218828 帧，丢帧 0、引擎错误 0。复测方法见 [测试说明](testing.md#2-小时播放长跑soak)。
- [x] **真实 Emby 联调**（4.10.2.0 / HTTPS / WAN）：登录、10 个媒体库、条目、直链 206、真实播放零丢帧
  —— 顺带修掉 4 个 Emby 差异（`/UserViews` 404、`/Users/Me` 500、无 `ProductName`、只认 `Pw`）

- 出口：进度与服务端一致（Jellyfin 已验证）；本机播放引擎 2 小时长跑通过；
  网络错误分类与自动重连有单测 + 真机（Network 判定）覆盖；**端到端重连已由合成断流
  验收覆盖**（`crates/nova-app/src/player/tests/reconnect_live.rs`，私有本地 HTTP 首次只发
  768 KiB 后挂住 → 产品报 `Network` 并自动重连 → 恢复服务后不手工 retry，会话位置
  11.4s→13.4s、帧约 287→339 继续出帧；步骤与边界见 [断流重连验收](testing/reconnect-acceptance.md)）；
  Emby 的进度回写未闭环实测。

### 服务端的续播策略（排查时会对你有用）

Jellyfin `UserDataManager.UpdatePlayState` 有三道闸门，任何一条不满足都会导致"位置不落盘"：

| 闸门 | 默认值 | 表现 |
|---|---|---|
| `MinResumePct` | 5% | 位置低于片长 5% → 位置清零 |
| `MaxResumePct` | 90% | 高于 90% 或距结尾 1 秒内 → 标记看完、位置清零 |
| `MinResumeDurationSeconds` | **300 秒** | **片长不足 5 分钟 → 直接标记看完** |

第三条最坑：用 2–5 秒的测试片验证续播，无论代码多正确都只会得到 `Played=true, position=0`。
验证续播必须用 ≥5 分钟的素材。

### 阶段 4 修掉的判定 bug

播放验收曾经有一个一次性工具（`--play --capture`）按"位置推进量"判定是否通过，碰上 `keep-open`
停在 EOF 会误判（实测：660s 的请求碰上 400s 素材，位置停在 400s，被报成"未通过"）。
启动参数删掉后它先退化成"读 `view.player` 再自截"，现在**判定回到了调试通道**：
`{"cmd":"capture","seconds":N}` 保留原阈值，并把"播到素材结尾算通过"这条修好的判定一起带回来
（回包 `reached_end:true`）。`{"cmd":"metrics"}` 随时可查同一批指标，见 `docs/debugging.md` §1.1。

### 阶段 4 已确认的事实（省得重踩）

- 首帧判定只能用"真的把一帧画进 FBO"，`VIDEO_RECONFIG` 与 `PLAYBACK_RESTART` 都会提前到达
  （`PLAYBACK_RESTART` 在纯音频文件上也触发）。
- `hwdec-current` 在首帧前读不到，此时**不能**判定降级（否则每台机器都会闪假警报）；
  且 `auto` 最终选中 `vaapi` 是成功，不是不匹配。
- mpv 0.42 不接受 `audio=yes`（`audio` 是轨道选择）与 `sub-ass-override=style`（合法值 `no/yes/scale/force/strip`），
  实现在启动时降级并 warn。

## 阶段 5 — 发布（进行中）

**首发目标**：无发布者签名的 Windows、Linux、macOS 桌面版。以下已验证的构建记录仍只涵盖 Linux/Wayland（AppImage 和原生包）；首发目标不等于三个平台已经可下载。zsync 与 Flatpak 不在本次范围。

- [x] AppImage：`packaging/appimage/build.sh` → `dist/Nova-x86_64.AppImage`。本轮 noble
      容器实测 **109 283 832 字节 ≈ 104.2 MiB，193 个捆绑库，34 个宿主库**按白名单排除
      （历史 Arch 构建 97 249 784 字节 ≈ 92.8 MiB / 173 / 39；体积随基线发包变化）
- [x] 发行版原生包：`packaging/{deb,rpm,arch}/build.sh` 在**对应发行版容器里从源码编译**，
      动态链接系统 libmpv、不捆绑；8 个目标全部完成「容器构建 → 包 → 另起干净同发行版容器
      安装 → `nova-desktop --version` 退出码 0」（矩阵与包大小见 `docs/packaging-distro.md`）
- [x] Linux 显示协议：**只支持 Wayland**，X11 不在支持范围（不修 X11 下 `mpv_render_context_create()` 的崩溃）
- [x] **AppImage ABI 上限（方案 A，已落地）**：所有者确认取 **glibc 2.39** 上限、保住
      **libmpv >= 0.37**；AppImage 构建 job 固定 `ubuntu:24.04`（noble，libmpv 0.37.0）。
      本轮本地 noble 容器用假 key 实跑同一份 `build.sh`：包内最高 `GLIBC_2.39` /
      `GLIBCXX_3.4.32` / `CXXABI_1.3.13`，libmpv 0.37.0（SONAME `libmpv.so.2`），
      并在**干净** noble 容器里 `--version` → `nova-desktop 0.1.0`（rc=0）。
      release 流程新增 `packaging/appimage/abi-gate.sh`：**逐 ELF** 解析必需符号版本与
      NEEDED，缺读数或超上限直接失败；核对 libmpv 版本/SONAME/`mpv_*` 符号；再用干净
      `ubuntu:24.04` 容器跑 `--check-runtime` 与包本身的 `--version`。红/绿对照见
      `packaging/appimage/tests/abi_gate_red_green.sh`。
      **兼容范围（如实写）**：glibc >= 2.39（Ubuntu 24.04+、Debian 13 2.41）；
      Debian 12（2.36）、Ubuntu 22.04（2.35）起不来。更老的 bullseye 2.30 方案因
      libmpv 0.32 < 0.37 + Debian 11 EOL 未采用，历史实测保留在 `docs/packaging.md`
      「已知限制」1，不再作为待选项。
      方案 A 的播放风险面已单独验收：0.37 上的解码/出帧、选项与属性覆盖、解包 AppDir 起
      GUI 都有实测数字（[`docs/testing/noble-baseline-acceptance.md`](testing/noble-baseline-acceptance.md)）；
      硬件解码、零拷贝上屏、出声、HDR 仍是真机未测项，那篇文档里列了边界与一处像素异常；
      黑帧集中在 Noble 容器的 llvmpipe 路径；同份 0.37 在容器真 GPU 与宿主 llvmpipe 上均满幅。
      未排除版本与驱动的交互，见
      [`docs/testing/noble-render-attribution.md`](testing/noble-render-attribution.md)。
- [x] 崩溃日志本地落盘 + 用户可导出；不得自动上传或泄露凭证。**Rust panic** 已支援
      （白名单字段、目录 `0700` / 文件 `0600`、设置页导出、零上传）；Native `SIGSEGV` /
      `SIGBUS` / `SIGKILL` 不经过 panic hook，归发行版 core dump，不在本项范围。
- [x] 隐私说明与实际行为对齐（零遥测）
- [ ] GPLv3 分发合规：**已修（本分支）**——AppImage 现在随包带
      `usr/share/licenses/nova/{LICENSE,tmdb-logo.NOTICE,tmdb-logo.svg,bundled-libraries.txt}`，
      与 deb/rpm/arch 同口径；清单逐库记 文件名/sha256/发行版包/版本，查不到写两列
      `未知/未知`（恒 4 列），release.yml 解包自检 + 两个回归测试把关
      （`tests/appdir_ships_license_and_notice.sh`、`tests/pkg_lookup_keeps_four_columns.sh`）。
      **精确剩余**：①193 个第三方库各自的许可证文本仍未逐个随包；②"对应源码"仍没有
      仓库/要约（GPLv3 §6 完整履行未完成），目前只有按清单回发行版/上游取源码的指引；
      ③发布 checklist 已建（[`docs/release-checklist.md`](release-checklist.md)），但逐项执行、证据与所有者签署尚未做。
- **签名已决定不做**：首发不使用发布者证书或发布密钥；提供 SHA-256 校验文件。zsync 更新通道另议。
- [ ] Windows、macOS 原生包、干净环境启动与播放验收、动态依赖与许可证/源码核对、首发附件齐全。

不在已批准范围（未经所有者批准不开工）：

- Flatpak：刻意不做——公开构建会把内置 TMDB key 漏出去（理由见 `docs/packaging-distro.md`）。
- 自建 PPA/COPR/AUR/OBS 渠道：同上，只发 GitHub Release 附件 + `.sha256`。

## 未决问题

1. **许可证**：已定 `GPL-3.0-or-later`（ADR-0002 Accepted 2026-11-16，`Cargo.toml` 与
   `LICENSE` 一致）。剩下的是**分发合规**动作（源码 offer/checklist），见阶段 5。
2. **跨平台硬解**：Linux/Arc B580 已实测通过；Windows（d3d11va）与 macOS（videotoolbox）
   等价验证未做，不能从 Linux 的记录推出支持。所以"硬件解码 极高"这一项目前**只对 Linux 成立**。
3. **图形字幕（PGS）**：必须由引擎渲染到画面上，不能用文本字幕层代替。
   这会把"字幕样式自定义"限制在文本字幕上。合成 320×120 白块 `.sup` 已在 headless 真机
   路径做过像素级验证（`tests/tracks.rs`，见 `docs/testing/track-acceptance.md`）；
   真实片源的多对象 / 裁剪 / 调色板更新仍未验。
4. **音频输出**：所有自动化与 soak 都固定 `ao=null`；多音轨切换已在 `ao=null` 下实测
   （枚举/切换/`audio-codec` 读回/位置推进，`tests/tracks.rs`，见
   `docs/testing/track-acceptance.md`），但那是**无声**验证；真实出声、直通（passthrough）、
   音画同步仍**没有实测记录**，不能算测过。
5. **硬解降级提示**：断言与 watchdog 已有，但用户可见的提示在画面移除后不存在
   （Gate 1.5-D），需要决定是恢复一处提示还是接受只在日志/调试通道可见。
6. **外挂字幕**：本地文件与服务端外挂轨均已接线（阶段 4 已勾项）。仍保留的边界：
   PGS 位图外挂只走同一条下载 / 落盘 / `sub-add` 路径，未用真实片源做像素级验收；
   跨源 `DeliveryUrl` 是拒绝而不是代理（不把服务器令牌发给第三方）。
7. **AppImage 兼容范围（已决）**：所有者选方案 A——发布基线 `ubuntu:24.04` / glibc 2.39 /
   libmpv 0.37，ABI 门禁与干净容器验证已进 release 流程（见阶段 5）。承诺范围是
   glibc >= 2.39 的发行版；Debian 12 / Ubuntu 22.04 不在支持范围。要再降下限需重新批准
   并解决 libmpv >= 0.37 的来源（历史 bullseye 实测见 `docs/packaging.md`「已知限制」1）。

## 下一步（对账后剩下的真缺口）

1. **AppImage 兼容**：方案 A 已落地（noble / glibc 2.39 / libmpv 0.37 + 逐 ELF 门禁与
   干净容器 `--version`）。剩下的是随发布 checklist 把“只支持 glibc >= 2.39”写进发布说明。
2. **发布合规**：AppImage 的 `LICENSE` / TMDB logo `NOTICE` 与第三方库清单已随包（已修）；
   逐库许可证文本与 libmpv / FFmpeg 的"对应源码获取方式"（GPLv3 §6）已写进发布 checklist
   [`docs/release-checklist.md`](release-checklist.md)，剩下按它归档源码与许可证、留证并
   由所有者签署（现状仍只有取源码指引，见 `docs/packaging.md`「第三方库与源码获取」）。
3. **需确认的冲突**：硬解降级提示要不要恢复用户可见（ADR-0001 vs Netflix 1:1 移除诊断块）；
   外挂字幕两条入口已接线；跨源字幕源要不要做产品化代理仍是待定项（当前拒绝且不转发凭据）。
4. **待真机/环境**：物理显示器下的 1080p60 丢帧与实际输入手感、真实 WAN 断流恢复（私有本地 HTTP 端到端已验）、真实音频输出/直通/音画同步。PGS 位图渲染已用自造色块 `.sup` 在 headless 真机路径验过（不是真实片源，见 `docs/testing/track-acceptance.md`）；合成 HDR10 解码与 SDR 输出已测，不代表 HDR 上屏。
5. **三平台发布**：补 Windows、macOS 移植与原生验证；无发布者签名。zsync 与 Flatpak 不在本次范围。
