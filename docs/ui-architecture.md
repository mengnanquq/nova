# UI 架构与视觉规范（阶段 3）

阶段 3 的目标是**能看**：首页、媒体库、搜索页、详情页、播放页外壳，能一路点进去，图片有占位与失败退化，
键盘/遥控器能导航。设置页提供客户端刮削开关、TMDB key（发布包内置；开发构建自填）与数据来源许可；
不做播放（阶段 4）、不做浅色主题。

## 分层与接缝

```
nova-app（可执行 nova-desktop）
   ├─ 读 SQLite 缓存 / 调 provider 刷新 / 下载并解码图片
   └─ 把 nova-core 模型压成 nova-ui 的"视图模型"，塞进 Slint
        │
        ▼
nova-ui（Slint 标记 + 纯 Rust 视图模型）
   ├─ 不含任何 I/O、async、reqwest、rusqlite
   └─ 只认视图模型与 slint::Image
```

**为什么这样切**：视图模型是纯数据，能用普通单测覆盖分组/排序/格式化（这是界面最容易错的地方）；
Slint 标记只负责摆放和动画。这样界面测试不需要网络和数据库，也不需要显示服务器。

### `State` 借用约定（`Rc<RefCell<State>>`）

回调（`Callbacks` 里的 `*_handler`）会**同步**回到 `nova-app`，而上层拿到回调几乎必然
`App::set_detail` / `set_library` / `set_page` 再 `borrow_mut()` 同一个 `State`。所以：

1. **`if let` / `match` / `while let` 的 scrutinee（被匹配表达式）里不准出现 `borrow()`**：
   那里产生的临时 `Ref` 活到整个块结束，肉眼看不见；块内一旦调回调，上层
   `borrow_mut()` 就会 `RefCell already borrowed`。
   要用的值先在独立作用域里拷出来（`let (..) = { let s = state.borrow(); .. };`），再调回调。
2. **取 handler 一律先克隆再调**：`let handler = { let s = state.borrow(); s.callbacks.x.clone() };`
   然后 `if let Some(handler) = handler { handler(..) }`。不要在匹配表达式里顺手写 `borrow()`。
3. **同一块里既持有借用又要写 `.slint` 属性 / 调 `ui.invoke_*`**：先 `drop` 借用再写。
   `ui.invoke_*` 会同步跑已注册的处理器，`.slint` 的 `changed` 处理器（如 `home.slint` 的
   `changed image-gen => report-images`）同样会同步回到 Rust。找 handler 时用「先取后放」的
   作用域块，别指望临时值在语句末就消失。
4. **借用期间不调 `App::set_*` / `Shell` 的方法**：`nova-app` 只对 `self.player` 有
   「借用冲突就排队延后」的兜底（见「控制层」的 `run_player_action`），`nova-ui` 的
   `State` 没有这层保护，只能靠顺序。

没有现成的 clippy lint 能拦住这一类（`clippy::await_holding_refcell_ref` 只管 async，
这里的回调是同步的），所以靠约定 + 回归测试：`nova-ui/tests/keyboard.rs` 的
`series_detail_enter_my_list_handler_reentering_state_does_not_panic`（handler 真的调
`set_detail`，必炸）。改 `nova-ui` 的回调路径时照着这四条过一遍。

## 核心类型（`nova-ui`，全部纯 Rust）

```rust
pub struct CardView {
    pub item_id: String,
    pub title: String,
    pub subtitle: Option<String>,   // "第 2 季 · 第 5 集" / "2021 · 动作"
    pub progress: Option<f32>,      // 0.0..=1.0，仅"继续观看"
    pub badge: Option<String>,      // "4K" / "HDR" / "S01E05"
    pub playable: bool,             // 条目自身能否直接播（首页 hero 用）
}

pub struct HomeView {
    pub hero: Option<CardView>,               // 最上面那张大图
    pub continue_watching: Vec<CardView>,
    pub recently_added: Vec<CardView>,
    pub library_tabs: Vec<LibraryTab>,        // 顶部导航：电影 / 剧集 / …
}

pub struct DetailView {
    pub item_id: String,
    pub title: String,
    pub original_title: Option<String>,
    pub meta_line: String,          // "2021 · 2 小时 18 分 · 动作 / 科幻"
    pub overview: Option<String>,
    pub play_label: String,         // "播放" / "从 12:34 继续"
    pub sources: Vec<SourceOption>, // 多版本时让用户选
}

pub struct PlayerShellView { title: String, position: f32, status: String }

// 搜索页（独立结果页）。查询本身在上层，这里只装结果。
pub struct SearchView {
    pub term: String,          // 当前查询词（回填搜索框）
    pub cards: Vec<CardView>,  // 只有电影 / 剧集
    pub state: SearchState,    // Idle / Loading / Ready / Empty / Error(String)
    pub total: usize,          // 命中数（服务端总数，或本页卡片数）
}
```

导航也是纯 Rust：

```rust
pub enum Route {
    Home,
    Library { id: String, title: String },
    Detail { item_id: String },
    Player { item_id: String },
    Search { term: String },
}
pub struct Navigator { /* 栈 + back() */ }
```

`.slint` 侧的页面编号：`0` 首页 / `1` 媒体库 / `2` 详情 / `3` 播放 / `4` 搜索 / `5` 设置
（`AppWindow.page`，`Page::index()` 与之对应）。新页面**不重排已有编号**，只在末尾追加。

**换实例 = 替换栈顶**：已经停在媒体库时再打开另一个库（顶栏标签、调试通道 `tab`）
走 `Navigator::replace_top`（替换栈顶，不新增一层）——否则 `current_route()` 会永远
停在第一个进的库上，
而返回仍然只回一层。`Route::Search` 换查询词、播放页下方挂着另一条的详情也是同一
做法（统一用 `replace_top`，不手写 `pop` + `push`）。

从**设置页**离开、但不是 `go_back` 的路径（点顶栏标签、`Ctrl+F` 进搜索、点「首页」）
同样不能用 `push`：那会得到 `[Home, Settings, Library]`，`Esc` 先退回设置页，而且
`settings_return` 残留着上一次进设置页的现场。`open_library` / `open_search` /
`open_empty_search` 用 `replace_settings_route` 把栈顶的设置页换成目标，`show_home`
则直接重置栈并清掉现场；两条路径都同时清 `restore-chrome-focus`。

从**详情页**触发顶栏标签（调试通道 `tab`，以及以后详情页上的顶栏）是**压栈**：
新库压在详情页上，返回先回详情页。点的是当前详情所属的库也一样——栈里会短暂出现
两份相同的 `Route::Library`，这是保留“返回 = 回到来时的页面”的代价（去重会让返回
直接跳过详情页），页面 / 高亮 / 探针只看栈顶，不受影响。

## 搜索页（独立路由）

搜索不"就地过滤首页"：`Route::Search { term }` 是一个真正的页面
（`ui/search.slint` + `pages/search.rs` + `viewmodel/search.rs`）。

数据流（窗口模式）：

```text
输入（顶栏或页内大搜索框）
  └─ AppWindow.search-changed / search-input ──> nova-ui 回调
       └─ nova-app: Shell::begin_search(term, debounce=true)
            ├─ 本地缓存：Local::search_view（SQLite，同步只读）→ App::open_search（立刻出结果）
            └─ 服务端：runtime.spawn { sleep(300ms) 防抖 → provider.items(ItemQuery{search, kinds=[Movie,Series], limit:60})
                         → cache_items → views::search_view_from_items → channel.post(UiMessage::Search{generation, view}) }
```

要点：

- **代次丢弃**：`Shell.search_generation: Arc<AtomicU64>` 每次输入 +1。防抖任务在发请求前、
  请求返回后各检查一次；主线程 `drain` 里也再检查一次，所以晚到的旧结果不会覆盖新结果；
- **离线可用**：`Local::search_view` 直接读缓存（标题包含过滤 + 只留电影/剧集），
  没有 provider 时本地结果就是最终结果；
- **标题匹配口径**（与首页 / 媒体库的标题过滤同一份实现）：查询词走
  `nova_core::fold_query`（先 `trim()` 再折叠，所以 `"沙丘 "` 等价于 `"沙丘"`），
  标题走 `nova_core::fold`：全角
  ASCII 折半角（`ＡＢＣ` ← `abc`）+ `to_lowercase()`（`AMÉLIE` ← `amélie` / `É`），
  中文按字节包含匹配，`%` / `_` 按字面量。不做 NFKC、不去重音（`é` 不等于 `e`）。
  归一化后的串存在 `items.search_key`（schema v8，写入时折、迁移时回填），SQL 的
  `LIKE` 只对它预筛，Rust 侧再用同一口径复核；
- **排序不用这套口径（现行行为，不是这次要改的）**：媒体库「标题 A→Z / Z→A」与
  「年份」的标题兜底比较走 `views::title_key`：`sort_title`（缺失时用 `title`）的
  `trim().to_lowercase()`。它**不折全角、不去重音**，所以 `ＡＢＣ` 按码位（`U+FF41`
  > `U+0061`）排在 `abc` 之后，而同一次搜索能把两者搜到一起。改的话排序结果会变，
  超出标题匹配这次修复的范围；
- **图片**：搜索页的图片与其他页走同一条 `ImageKey`/`request_images` 路径；`apply_image`
  重新应用模型时把 `state.search` 也重贴一遍（否则海报晚到后不显示）；
- **按钮/重试**：`UiMessage::Search` 只在主线程 `apply_message` 里落到
  `App::set_search` + `Page::Search`，`SearchState::Error` 由页面的"重试"回调
  （`on_search_retry`）再发一次同样的查询。

键位（与下文「键盘 / 遥控器导航」的键位表同一条实现）：输入框里 `↓` 把焦点交给结果
网格（`focus_search_grid`；`.slint` 侧识别到方向键后先 `clear-focus()` +
`search-blur()`，再把意图回调上来）。焦点落点与首页「保持列」同口径：优先回到**上次
离开网格时那张卡**（`State::search_return` 记住 `(查询词, item id)`，按 id 在新结果里
找回位置；结果变少 / 重排不会跳到另一张卡上，找不到就回第 0 张）；查询词变了就回
第 0 张；从结果卡**进详情再返回**时也按 item id 回到进详情前那张卡（Netflix 同款，
详情页期间异步结果重排也照样找回；点卡走 `open_item`、不经过键盘焦点，进详情时按
item id 记下）。只有**真的离开搜索**（Esc 回首页 / 切换标签进媒体库）才清空记录，
下次进来从第 0 张开始；空网格首行 `↑` 取不到卡时写入 `None`，不留旧记录。
**结果为空时 `↓` 不移动焦点**——留在输入框，不额外反馈
（Netflix 同款行为，`search_page.rs` 有回归用例钉住）。网格**首行**再按 `↑` 回到页内输入框
（`move_up` 的 `Page::Search` 分支，`focus_search_input`）并记下离开时的位置；输入框里
`↑` 进顶栏（`focus_search_navbar`，标签仍键盘可达）；`Enter` 提交，`Esc` 清空查询并回首页。

**输入法组字（已知限制，推测 / 未验证）**：组字期间 `↑` / `↓` 应该属于输入法
（候选上下移），`search.slint` 在 `TextInput.key-pressed` 里看预编辑状态
`TextInput.preedit-text`：非空就 `reject`、不交接焦点。这个属性是 `i-slint-compiler`
的 `builtin_elements.rs` 里**内置声明**的（`out property <string> preedit-text`，源码注释
写明 "Internal, undocumented property, only exposed for IME"）：语言层可见，但属于内部、
未文档化接口。升级 Slint 时如果它被改名 / 删掉，会在**编译期**报错（`search.slint` 直接
引用）；如果只是语义变了（例如不反映组字态），则会**静默失效**。风险评级：中低。

另外加了兜底：方向键的判据多一道 `ime-rely-on-preedit` 开关（`search.slint` 的
`TextInput.key-pressed`）。因为输入法异常时 `preedit-text` 可能一直不清空，非空会一直
保留，↑ / ↓ 会被永久拒掉；所以文本真的被编辑（`edited`，含提交）/ `Enter` 提交 / `Esc`
之后置假，不拿 `preedit-text` 拦方向键。恢复信任有两条路，缺一不可：
- `search.slint` 把 `preedit-text` 绑到一个本地只读镜像（`preedit-mirror`），`changed`
  时置真。这是「提交一段后紧接着组下一段」唯一一定会经过的点：那段焦点一直在框里，
  新输入的字母被 `TextInput` 吃掉、不经过页面的 `key-pressed`，等下一段组字开始时
  preedit 已经非空，靠按键里的判断走不到（下一段组字里按 `↓` 焦点会进
  网格，正在组的字丢掉）；
- `focus-input()` 在 `has-focus` 提前返回**之前**置真：重新聚焦是新的一段输入。
失焦后输入框不是按键目标，箭头本来就拦不到（Slint 1.19 的 `TextInput` 在
`FocusOut` 时也会自己把 `preedit-text` 清空）。这条同样只做了无头模拟
（`UpdateComposition` 事件 + `search_page.rs` 的回归用例）验证；真实输入法
（ibus / fcitx）在 X11 / Wayland 下是否把方向键交给应用、`preedit-text` 是否在同帧
可读，**未做真机验证**。

网格几何只有一份：`ui/poster_grid.slint`（媒体库与搜索页共用 6 列 / `content-gutter` /
`card-gap` / 5:7 卡 / `CardZoom` 覆盖层）。改列数或卡宽只改这一个文件。

## 添加服务器对话框：本地校验先于联网

`AddServerDialog`（`ui/components/add_server.slint`）只负责摆放与焦点，校验在
`viewmodel/add_server.rs`；提交链路是 `.slint` 回调 → `nova-ui` 的
`on_add_server_submit`（门控 + 本地校验）→ `nova-app` 的 `Shell::submit_add_server`
（后台连接）。两层门都必须过：

- **空地址 / 地址不合规**：`AddServerView::can_submit()` 为假，`.slint` 的
  `submit-disabled` 同时置位——「连接」是禁用态（`enabled: false`），**不进
  `targets` 清单**（`sweep` 因此不会把点不动的按钮记成 dead），Enter 也会被
  `can_submit()` 拦下；
- **用户名为空**：「连接」仍可点，但 `on_add_server_submit` 在本地
  就返回，**不发任何网络请求**，错误区给出「请填写用户名」
  （`AddServerErrorKind::MissingUser`）。空用户名不能真去发登录请求：服务端回 401，
  用户只看到「用户名或密码不对」，看不出是名字没填。
  这条提示是**实时**的：用户名一变且**不是空的 / 全空格**（`add-server-user-edited`）
  就清掉自己那条 `MissingUser`，不用再点一次「连接」；把名字删空或只剩空格时提示
  必须留着（否则看起来像本地校验已经通过）；认证 / 网络错误不随输入消失（它们描述
  的是上一次连接的结果）。
- **密码可以为空**：Emby / Jellyfin 允许空密码账号，`can_submit()` 不看密码，
  空密码照常提交（回归测试 `empty_password_still_submits`）。
- **连接失败的分类**（`AddServerErrorKind`，`viewmodel/add_server.rs`）：401 →「用户名或密码
  不对」（`Auth`）、**TLS 证书校验失败 →「证书校验失败：自签名证书需要导入系统信任，不能跳过
  校验」**（`Tls`）、其余网络 / 超时 / 端口没开 →「连不上服务器」（`Connect`）、有响应但不像
  Emby / Jellyfin →`UnknownServer`、用户名为空 →`MissingUser`。证书一类由 `nova-provider` 从
  `reqwest::Error` 的 source 链上按**类型**认出（`ProviderError::Tls`，见 `architecture.md`），
  不再混进 `Connect`：两者的可行动作相反（重试 / 换网络 vs. 导入证书信任）。
- 地址非法时另有一条内联红字（`address-hint`，在地址框下方），与错误区是两种展示：
  "输入还没填好"走内联提示，"连接失败 / 本地校验"走错误区。

## 顶部横幅（连接状态）

`components/banner.slint` 是所有连接状态提示的**唯一**位置（一句话 + 右侧可选动作按钮，
高 `Theme.banner-height`，三种语义级别），由 `AppWindow` 用 `VerticalLayout` 放在导航栏上方：
出现时内容整体下移，不遮挡导航栏。文案、级别、动作都来自 `nova_app::status::Status` 的
`banner_data()`（见 `docs/architecture.md` 的「状态与降级」），界面侧只多加一层「刷新进行中」：

- 正常在线时的后台刷新**进行中不显示任何东西**（静默同步，不打扰正在浏览的用户），
  失败照常出横幅（状态本身变成 `RefreshFailed`）；
- 只有用户点了横幅上的「重试」，横幅才换成「正在重新连接…」并收起动作按钮
  （`Shell::retrying`），刷新一有结论就交还给状态本身：成功 → 收起，失败 → 失败文案 +
  「重试」。这期间再点也不会发起第二次刷新（`Shell::refresh_in_flight`）。这期间
  没有按钮，所以横幅层也没有焦点槽（见下文）；
- 失败是证书问题（`RefreshFailure::Tls`）时**没有**「重试」：重试只会得到同一张证书的
  同一个错误，按钮换成「换地址」（打开添加服务器对话框，与「重新登录」同一条
  `Shell::open_add_server`）。文案以失败原因为开头（「TLS 证书校验失败：证书不受信任 /
  与服务器地址不匹配 / 已过期；在系统中信任该证书，或用「换地址」」）。

**文案只有一行**：横幅高度固定，文案不允许换行（`wrap: no-wrap` + `overflow: elide`），
所以每一条会出横幅的状态都遵守同一条规则——**以状态本身开头、只说该做什么**，不叠
重复的标题、不带旁枝说明。`Status::banner_data()` 给出的文案：

| 状态 | 横幅文案 | 动作 |
|---|---|---|
| `NoServer` | 还没有连接服务器；用 Ctrl+N 或首页「连接服务器」 | （无） |
| `MissingToken` | 访问令牌不在凭证存储里；用「重新登录」输入密码（地址） | 重新登录 |
| `Expired` | 登录已过期；用「重新登录」输入密码（地址） | 重新登录 |
| `RefreshFailed { Retryable }` | {失败原因}；本地缓存仍可浏览 | 重试 |
| `RefreshFailed { Tls }` | {证书原因}；在系统中信任该证书，或用「换地址」 | 换地址 |

完整提示（含「本地缓存仍可浏览」、凭证后端退化说明 `note` 等）仍由 `Status::hint()`
给调试通道；`note` 同时出现在设置页的凭证状态行与添加服务器对话框里。800 与 960 宽
下每条文案都整句画得下，用 `.slint` 的几何探针钉住（见
`crates/nova-app/tests/banner_copy_fit.rs`）。

写横幅同样受上面的「`State` 借用约定」约束：先在无借用的作用域里
算出 `BannerData`（`Shell::show_banner`），再一次性 `App::set_banner`，不在持有
`state` 借用时写 slint 属性。

**键盘可达**：横幅的动作按钮在焦点链里（`FocusLayer::Banner`），位置在顶栏**之上**——
它画在导航栏上方，往上走的方向与视觉方向一致；顶栏是“选完就走”的高频层，横幅是
低频的故障提示，插在内容与顶栏之间会让每次上移都多跨一层。所以首页 / 媒体库 /
搜索 / 设置页：内容层 `↑`（首页先进 hero）→ 顶栏 → 横幅；横幅里 `←` / `→` 没有去处
（只有一个按钮，键被这一层吃掉），`Enter` 与鼠标点击走同一条 `banner-action` 回调，
`↓` 回顶栏，`Esc` 直接回内容层。触发后先退层再回调：动作会把横幅换成没有按钮的
「正在重新连接…」，焦点留在横幅上就悬空了。横幅消失或按钮没了（`App::set_banner`）
时，停在横幅层的焦点同样退回顶栏（没有顶栏槽位时回内容层）。

详情页与播放页不画顶栏，横幅在这两页的处理不同：

- **详情页**：横幅是顶上唯一的一层 chrome。hero 按钮行（扁平焦点第一行）按 `↑` 直接
  进横幅，`↓` / `Esc` 回详情页内容层（不经过顶栏），`Enter` 同样触发按钮。
- **播放页不显示横幅**：全屏画面与自己的控制层优先，故障提示不在播放时打扰；文案数据
  仍留在 `App::banner()`（`State::banner`）里，退出播放后 `set_page` 按当前状态重新画
  出来，上层不用重推。

横幅隐藏时（`App::set_banner(None)`，或切到播放页）`.slint` 的 `banner-text` /
`banner-action-label` 一起清空，所以调试通道的 `view.banner.text` / `banner.action`
不会留着上一句。

调试通道：`view.focus_layer == "banner"`、`view.banner_focus == 0`（离开横幅层后这个槽位
会保留上次的值，判断看 `focus_layer`），目标仍是
`targets` 里的 `banner.action`。回归用例在 `crates/nova-ui/tests/banner_focus.rs`。

## 可交互目标清单（`Target`）：可点元素的事实来源

界面上"用户能点的东西"有一份**显式清单**，定义在 `ui/models.slint`：

```slint
export struct Target {
    id: string;        // "library.sort" / "home.row.continue.card.2"
    kind: string;      // button | toggle | input | card | tab | slider | scroll
    label: string;     // 界面上看得见的文字（报告/无障碍用）
    x: length; y: length;   // 窗口逻辑像素（来自元素的 absolute-position，直接可点）
    width: length; height: length;
}
```

这不是"调试彩蛋"，而是**新增控件的登记义务**：

- 每个页面组件（`HomePage` / `LibraryPage` / `SearchPage` / `DetailPage` /
  `PlayerShellPage` / `SettingsPage` / `Navbar` / `EmptyState` / `Banner` /
  `AddServerDialog`）都有一个
  `out property <[Target]> targets`，用数组字面量声明自己**直接摆放且常驻**的可点控件；
- `AppWindow.targets` 是"当前页面的那份清单"（非当前页为空）；
- **重复元素**（卡片 / 库标签 / 版本行 / 音轨字幕行）和**条件子树**（hero 按钮 / 空态 /
  横幅动作 / 对话框 / 菜单）没法写进父组件的数组（Slint 1.19 的数组属性没有推导、没有拼接），
  它们在 `TargetBus.gen` 变化时调用 `TargetBus.register(...)` 自报坐标。详情页的「播放」
  按钮与「播放版本」入口也都是条件子树（按条目类型 / 片源有无实例化），同样走
  `TargetBus.register`；首页 hero 的「▶ 播放」同理（主推是剧集时整个不实例化、不登记），
  它的登记只能写在那个条件子树里（父作用域看不到未实例化的元素名）。这类目标没有
  “一直登记着”的态：条件刚成立时也只有 `TargetBus.gen` 推进、`changed target-gen`
  重跑一遍才补上登记（即 `App::refresh_targets()` 的那一代）；
- 这两路在 `nova-ui` 的 `App::targets()` 里合并、按当前页命名空间过滤、去掉被窗口裁掉的项。

**登记依赖实例化**：Slint 1.19 的 `for` 项是**惰性创建**的——只有 item tree 被遍历
（渲染 / 命中测试 / `ensure_instantiated`）才会 new 出实例，而推进 `TargetBus.gen`
只让**已存在**的元素重新求值。所以 `App::refresh_targets()` 先调
`WindowInner::ensure_tree_instantiated()` 把重复元素实例化，再推进代次；
否则“刚切过去、还没渲染过一帧的页面”里一张卡都不存在，清单会是空的
（调试通道按 id 点击报 `unknown target`，而窗口一旦出帧/收到指针事件又“自己好了”）。
`PosterCard` 不能用 `width > 0 && height > 0` 门控登记：那层重复过滤会在
“实例化完成但布局还没算”的那一拍把合法卡片挡掉（零尺寸/窗口外的项由
`TargetInfo::is_clickable()` / `center_in_window()` 统一过滤）。

为什么用 `absolute-position` 而不是手写偏移：坐标永远跟着布局/滚动走，改布局不会让清单失准。

**硬性约定**（由测试强制）：

1. 新增一个 `TouchArea` 必须要么登记成 `Target`（在所属组件的 `targets` 数组或登记回调里），
   要么在 `crates/nova-ui/tests/interaction_targets.rs` 的 `TOUCH_AREAS` 表里写明
   **为什么它不是可枚举控件**（例如"面板的事件拦截层，没有行为"）。
2. `id` 必须带页面命名空间前缀（`home.` / `library.` / `search.` / `detail.` /
   `player.` / `settings.`），浮层用 `banner.` / `dialog.`；同一窗口内唯一。
3. `kind` 只能是 `button` / `toggle` / `input` / `card` / `tab` / `slider` / `scroll`。
4. 目标必须是"真的能点到"的矩形：宽高为正、中心点在窗口内。

新增控件的检查清单：

- [ ] 控件有稳定的 `id`（列表项带下标或条目 id）；
- [ ] `label` 是界面上真的看得见的文字（不是内部字段名）；
- [ ] `--debug-socket` 的 `targets` 能看到它，`click` 能点出它该有的效果；
- [ ] `cargo test -p nova-ui --test interaction_targets` 通过（会检查 `TouchArea` 覆盖率）；
- [ ] `cargo test -p nova-app --test interaction_sweep` 通过（新控件如果有行为，它必须让
  "状态摘要"发生变化；否则要把理由写进该测试的 `KNOWN_DEAD`）。

## 图片契约

界面**不下载图片**。它只做两件事：

1. 在视图模型里声明"我需要这些图片"：`ImageKey { item_id, kind }`（`Poster`/`Backdrop`/`Logo`/`Thumb`）。
2. 提供 `set_image(&ImageKey, slint::Image)` 供 app 推入。

没推入时界面显示**占位**（纯色 + 首字母/图标），推入失败时显示**退化态**（与占位一样但不重试）。
缓存键必须含服务端的版本 tag（`ImageSet::poster_tag`），否则换图后永远命中旧图。

各类图的宽度与图源（`crates/nova-app/src/images.rs`，`ImageSpec::from_key`）：

| kind | 宽度 | 服务端图源 | 没有图时 |
|---|---|---|---|
| `Poster` | 300（`POSTER_WIDTH`）；兜底图 640（`THUMB_WIDTH`） | 条目的 `Primary`；没有 Primary 时**启动时选定**服务端的 `Thumb` 端点或 `Backdrop`（可能是父条目的）；选中的是 `Thumb` 时它永久失败才降到 `Backdrop`（没 `Primary` 但缓存里有刮削海报的条目走 `ScrapedPoster` 键，见下） | 不请求，显示首字母占位 |
| `Backdrop` | 1280（`BACKDROP_WIDTH`） | 背景图，可能是父条目的 | 不请求，显示占位 |
| `Thumb` | 640（`THUMB_WIDTH`，集卡缩略图逻辑宽 307px 的约 2×） | **条目自己的 `Primary`**（集的 Primary 就是 16:9 剧照），只缩到更小的宽度 | 不请求，**不显示缩略图** |
| `Logo` | — | 阶段 3 不装载 | — |

**没有 Primary 的卡片（`Poster` 的兜底）**：缓存里有条目没有 `Primary`（有 `Thumb` 或有
父条目的 `Backdrop`）。**取哪一级是启动时静态选定的**：`ImageSpec::poster` 扫一遍条目现有的
图，`Primary` → `Thumb` 端点 → `Backdrop`，三种都没有才返回 `None`（卡片上留首字母）。
装载时这条链上唯一会变的降级是：选中的 `poster-thumb` **永久失败**（4xx / 解码错 / provider 拒绝 / 空体）时，
同一个界面键改请求 `poster-backdrop`（条目或父条目有背景图时），两级都坏才留首字母；
降过的键记在 `RequestState::levels` 里，之后的装载直接从那一级开始，不回头重试已经
失败掉的上级。临时失败（5xx / 网络 / 超时）不降级：那是“这次没联网”，按同一个键的
退避（30s → 2min → 10min 封顶）再试。

兜底图是 16:9，宽度取 `THUMB_WIDTH`（640×360）：`image-fit: cover` 居中裁进竖版海报槽
（`Theme.poster-ratio-w/h` = 5:7）后可见区是 **257×360**，比 300 宽的海报略软，但
**不缩小加黑边**。缓存键的两个成分都没省：合成 URL 的段是 `poster-thumb` /
`poster-backdrop`（与服务端 `Poster` / `Backdrop` / 集缩略图都不同），版本 tag 取
**被请求的那张图**的（`Thumb` 端点的 tag 只在这个 URL 里，从地址的查询串解析；
`Backdrop` 用 `backdrop_tag`）。所以换图后会重新下载，也不会拿旧图顶替。

刮削海报的优先级在生成 `CardView` / `DetailView` 时就定了（`scrape::Overlay::poster_kind`：
服务端有海报用服务端的，否则用刮削键），所以完整顺序是
**服务端 `Primary` → 刮削海报 → 服务端 `Thumb` → 服务端 `Backdrop` → 首字母占位**：
刮削来的是真竖版海报（第三方给 2:3 图），比裁切出来的 16:9 更合适；刮削也没有时才轮到兜底。
缓存清理不受影响：`scrape::purge` 只删除由 `nova-scrape://` 地址算出的刮削缓存键。

**刮削海报失败也降级**：刮削海报用的是同一个界面键 `ImageKey::ScrapedPoster`，层级链写在
`ImageSpec::with_server_poster_fallbacks` 里：`nova-scrape://`（第三方，`ImageOrigin::Remote`）
→ 服务端 `poster-thumb` → 服务端 `poster-backdrop`。第三方图**永久失败**（4xx / 解码错 /
provider 拒绝 / 空体）时同一界面键改请求服务端 `Thumb`，还坏再换 `Backdrop`，三级都坏才留首字母；降过的键
同样记在 `RequestState::levels`（`PosterSource::Scraped` / `Thumb` / `Backdrop`）里，之后的
装载直接从那一级开始，**每一级只请求一次**。临时失败（5xx / 网络 / 超时）照旧不降级，走
同一个键的 30s → 2min → 10min 退避。刮削行已经不在了（解除匹配 / 重新刮削中）时，同一个
刮削海报键直接从服务端 `Thumb` 开始。

**降级到服务端图时换下载器**：`RoutingFetcher` 按合成地址的 scheme 分流——`nova-scrape://`
走独立的 `RemoteImageFetcher`（**只有 UA，绝不带服务器令牌**），`nova-image://` 走
`ProviderFetcher`（带会话令牌）。所以兜底层级的 spec 必须是 `nova-image://`
（`ImageOrigin::Server`），**不能**拿刮削那个无令牌客户端去请求服务端图。

**仍然不降级的**：服务端 `Primary` 失败不降级（有 `Primary` 时兜底层根本不参与取图）。
另：兜底图与刮削海报的图源在每次进入视口时复核（刷新后条目有了 `Primary`、`Thumb` 换了
tag、重新刮削换了地址都会重新请求），但 `Primary` 自己的版本 tag 变了不会触发重取。

**集缩略图（`Thumb`）**：选集面板里每一集的那张 16:9 小图，`ImageKey::thumb(item_id)`
即集的 `item_id`。它与同一条目的 `Poster` 是**两张分开缓存的图**：合成 URL 的末段是
`thumb`（不是 `poster`）且查询串带 `w=640`，两者的缓存键与磁盘文件名不同，面板不会拿
300 宽的海报顶替缩略图（反之亦然）。

**集缩略图的兜底**：`ImageSet` 里没有"父条目缩略图"这类字段；它的 `thumb` 是服务端另一个 `Thumb` 端点的图，
版本 tag 只在 URL 查询串里、没有拆成单独字段，`ImageKind::Thumb` **不复用**它（不能拿 `poster_tag` 去拼缓存键，
否则换图后会命中旧图）。所以集没有 `Primary` 时 `from_key` 的 `Thumb` 分支直接返回 `None`：请求根本不发，
选集面板里那张缩略图**整个不实例化**（不留空位，文字顶格）。不借父剧集的海报/背景图充数。
（上面的海报兜底只管 `ImageKind::Poster`——卡片、详情页竖版海报槽；选集面板的集缩略图不受影响。）

失败记录按 `ImageKey`（条目 + kind）分开：同一集的海报下载失败不会让缩略图被跳过，
反之亦然（`a_failed_poster_does_not_block_the_thumb_of_the_same_item`）。

**按可见窗口请求**（一季 200 集不会一次请求 200 张剧照）：

| 页面 | 窗口来源 | 请求什么 |
|---|---|---|
| 首页 | 每个 `CardRow` 的 `image-window(row, first, count)`（行内 `content-x` + 页面纵向可见） | 该行可见区间 ± 1 张的海报；hero 另有背景图 + 海报 |
| 媒体库 / 搜索页 | `pages::app::sync_grid_window`（`grid_window` 用 `.slint` 的 `probe-*` 几何算可见行 ± `BUFFER_ROWS`） | 网格实例化窗口里的海报 |
| 详情页 | `detail.slint` 的 `episode-image-first/count`（可见集行 ± 3 行） | 海报 + 背景图（常驻）+ 窗口内那几集的剧照 |

详情页的集行**全部实例化**（每行只是一个 Rectangle + 文字），窗口只决定**请求哪几张**
剧照：集行是选集面板的最后几个子项、面板又是内容块的最后一块，所以第一行上沿由
「内容块下沿 − 集行总高」反推，不用重算标题 / 季选择器的高度（季菜单展开会改它们）。
`App::set_detail` 每次推一档 `detail-image-gen`，`.slint` 据此重报一次（电影没有集时
窗口恒为空，也要靠它把海报 / 背景图带上去）；滚动、切季、键盘 `↓` 换集都会让窗口
重算重报。`ImageScope::Detail` 的可见集合因此只包含「海报 + 背景图 + 可见集的剧照」，
切季后旧季还在排队、尚未开始的请求会在拿到下载名额时被
`RequestState::cancel_if_unwanted` 丢掉，不把整季排在前面。

**离屏上报报整份空集**（`pages::app` 的 `on_detail_episode_images`）：`.slint` 只能把
`page-active` 折成「集区间 = 0」，海报 / 背景图是 Rust 拼上去的常驻键。而 Slint 的
`changed` 是**延迟**触发的，离开详情页时报的这一次很可能落在 `release_images_for_page`
之后；只要它带着那 2 个常驻键，就会重新塞回刚释放的 `ImageScope::Detail`（`is_wanted`
从此恒为真、`trim` 永远保护它们）。所以判据放在 Rust：回调里读窗口当前页，不是
`Detail` 就直接返回空键集（回调参数只看集区间，不参与这个判断——延迟上报时页面早已
切走，而 0 集季 / 电影本身也是合法窗口）。

## 键盘 / 遥控器导航

所有页面都必须能纯键盘 / 遥控器走完（不依赖鼠标悬停）。焦点分四层：内容层的扁平
焦点不变，上面叠三层「chrome」（横幅 / 顶栏 / hero）：

```text
  横幅（banner）    横幅的动作按钮（「重试」/「换地址」/「重新登录」），Enter = 点击，
                    ← / → 没有去处（只有一个按钮），↑ 没有去处
      ↑↓
  顶栏（navbar）   ← / → 在「标签 0..N-1 → 搜索按钮 → 设置按钮」之间移动，Enter 激活，↓ 回下一层
      ↑↓
  hero（hero）     首页 billboard 的「▶ 播放」/「更多信息」，← / → 切换，Enter 激活
                  （剧集 hero 算不出下一集时没有播放入口，只剩「更多信息」）
      ↑↓
  内容（content）  卡片 / 网格（扁平焦点）
```

横幅层只在横幅**有动作按钮**时存在（`banner_slots`：没有按钮 = 0 个槽位），所以
「正在重新连接…」期间 `↑` 停在顶栏，不会进一个空层。横幅消失或按钮消失时，停在
横幅层的焦点由 `App::set_banner` 退回顶栏（顶栏没有槽位时回内容层）。

详情页与播放页不画顶栏（页内已有按钮行与自己的键位表），chrome 链在这两页不同：

- **详情页**：内容（hero 按钮行 / 集行）`↑` 到第一行再往上 → 横幅（有动作按钮时）；
  横幅 `↓` / `Esc` 直接回内容层（不经过不存在的顶栏）；
- **播放页**：不显示横幅（全屏画面与控制层优先），方向键 / `Enter` 全是播放器的键位，
  退出播放后横幅按当前状态重新出现。

| 键 | 行为 |
|---|---|
| `←` `→` | 行内移动焦点（首页是横向行，媒体库是网格）；在 hero 层是播放 / 更多信息（不能播时只有更多信息，键无效）；在顶栏是标签 ↔ 搜索按钮 ↔ 设置按钮（搜索页收起搜索框、但保留设置按钮；设置页只有标签）；在横幅层无效（键被这一层吃掉，不会去移动背后的卡片） |
| `↑` | 行/网格之间上移；**内容第一行**再往上：首页先进 hero 按钮行（hero 有简介时），再进顶栏；媒体库首行直接进顶栏；搜索页的结果网格**首行**先进页内搜索框，输入框里再按一次才进顶栏；顶栏再往上进横幅（横幅有动作按钮时，否则顶栏就是最高层）；详情页首行直接进横幅（有动作按钮时，否则停在原地） |
| `↓` | 行/网格之间下移；横幅 → 顶栏（详情页直接回内容层）；顶栏 → 首页先回 hero、其余页回内容层；hero → 内容层 |
| `Enter` / `Space` | 打开详情 / 开始播放；横幅上触发那个按钮（与点击同一条 `banner-action`）；顶栏上激活焦点标签（切库）、展开搜索框并聚焦输入框，或打开设置页；hero 上播放 / 打开详情（主推不能播时永远是打开详情）；播放页上是播放 / 暂停，**播完后是从头重播**、**错误卡上是「重试」**（见「起播与页面导航」） |
| `Esc` / `Backspace` | 在 chrome 层（横幅 / 顶栏 / hero）**只回内容层**，不返回上一页；在内容层返回上一级（栈空时无动作）。设置页上的 `Esc` 与页面上的「返回」同义：回到进入设置前的路由，并把键盘焦点放回原来的层与顶栏槽位 |
| `Ctrl+F` | 聚焦搜索框（首页/媒体库是顶栏胶囊，搜索页是页内大搜索框） |
| 搜索页 `Enter` | 提交并把焦点还给全局键盘（方向键在结果网格里移动） |
| 搜索页 `↓`（输入框里） | 有结果时把焦点交给**结果网格**；优先回到上次离开网格时那张卡，从详情返回也回到进详情前那张卡（按 item id），查询词变了回第 0 张；**结果为空时留在输入框**（无操作，不额外反馈） |
| 搜索页 `↑`（输入框里） | 进顶栏（标签仍键盘可达；没结果时也一样） |
| 搜索页 `↑` / `↓`（输入法组字中） | 交给输入法（候选上下移），不交接焦点：`.slint` 看 `TextInput.preedit-text` + `ime-rely-on-preedit`（编辑 / 提交 / `Esc` 后置假；`preedit-mirror` 变化或重新聚焦输入框后恢复信任，覆盖“提交一段后接着组下一段”）；**推测 / 未做真机输入法验证** |
| 搜索页 `Esc` | 清空查询并回首页 |

设置页（`ui/settings.slint`）是单列内容页，焦点槽**不存在的整格跳过**。槽号由
`SettingsView` 算（`back_slot()` / `export_slot()` / `credits_slot()`，`.slint` 的
`slot-back` / `slot-export` / `slot-credits` 用同一个判据），**没有任何一处写死许可链接的
起始槽号**：

| 槽 | 控件 | 何时存在 | `Enter` |
|---|---|---|---|
| `0` | 客户端刮削开关 | 常驻 | 切换（写库在后台，失败回滚并显示错误） |
| `1` | TMDB API Key 输入框 | 没有内置 key（开发构建） | 把键盘焦点交给输入框 |
| `2` | 「保存」 | 没有内置 key 且**输入框非空** | 保存（形状校验 → 写密钥环 → 必要时清 TMDB 缓存） |
| `3` | 「删除 key」 | 没有内置 key 且**已保存 key** | 删除（删密钥环条目 + 清 TMDB 缓存） |
| `back_slot()` | 「返回」 | **导航栈不止一层** | 返回进入设置前的页面 |
| `export_slot()` | 「导出崩溃日志」（在「隐私」标题行右侧） | 常驻 | 把 `<数据目录>/crash/` 的本地报告按白名单重建后导出（没有报告 / 格式不匹配 / 没权限各有文案） |
| `credits_slot() + i` | 第 `i` 条许可链接 | `credits[i].url` 非空 | 打开那一行的外链（见下文「外部链接」） |

`back_slot()` 在有 key 区时是 `4`，**内置 key 时是 `1`**（`0` 开关之后直接是返回：
key 区整块不实例化，见下）；`export_slot() = back_slot() + 1`、
`credits_slot() = back_slot() + 2`。导出按钮常驻：有没有崩溃记录都能点，失败文案说清
「没有本地崩溃记录」；成功时页面上显示导出文件的**完整路径**（
`<数据目录>/crash/exports/nova-crash-<UTC>-<pid>-<序号>.txt`，`0600`）。导出只认本程序的严格
文件名与固定字段并重建输出（手改文件整份丢弃）；报告只含白名单字段（线程是固定类别，
不是线程名）、不联网，范围见 [`docs/privacy.md`](privacy.md)。

`↑` / `↓` 在存在的槽之间移动（`SettingsView::move_focus`），`←` / `→` 不动（每槽一行）；
Key 输入框里的 `↑` / `↓` / `Esc` 先把焦点还给全局键盘层再移动 / 退出。说明与来源
许可（TVmaze / Wikidata / 维基百科正文 / 维基自由许可图片）在开关与 key 区之后，每一行来源
许可都是可点击链接（`settings.credit.N`，见下文「外部链接」）**并且占一个焦点槽**
（`credits_slot()` 起，顺序与 `credits` 一致，`url` 为空的行不占槽）：`↓` 从「返回」
先到导出按钮（`export_slot()`），再一路走到最后一条许可链接，`Enter` 与鼠标点击走同一条
回调（导出走 `settings-crash-export`，链接走 `credit-open`）。

内容区是单列 `Flickable`，800×600 下「数据来源与许可」整段落在折叠线以下，所以焦点
移动要**滚动跟随**（与详情页选集 / 库页网格同一套做法：焦点数学在 Rust，滚动几何在
`.slint`）。`pages/app.rs` 的 `scroll_focus_into_view` 对设置页下发
`AppWindow.scroll-settings-to-index(slot)`，`settings.slint` 用「请求序号 + 目标槽号」
让命中的那一行按 `absolute-position` 自己滚（`for` 重复元素与条件子树拿不到名字）；
上下各留 `Theme.space-2`，最后一条许可链接还会把下面的 TMDB logo + notice 一起带进
视口——条款要求的 notice 原文必须完整可见，不能要求用户再滚动一次。

TMDB logo（`Theme.attribution-logo-width` / `-height`，原样嵌入 `ui/assets/tmdb-logo.svg`）
排在许可行之后、notice 正上方，与 notice 同属一个归属块：放在「数据来源与许可」标题
下第一行会让它读起来像 TVmaze 的标识（回归见 `tests/settings_page.rs` 的
`tmdb_logo_sits_with_the_notice_not_with_the_tvmaze_line`）。它的顶栏只有标签
（`show-search: false` + `show-settings: false`），既没有搜索槽也没有设置槽，
`↑` 从内容第一行进顶栏、`Esc` 在顶栏只退层。顶栏的 `current-index` 是 `-1`：
设置页不属于任何库，不高亮任何标签（与搜索页同一口径）。从设置页点标签 / `Ctrl+F`
离开时用目标**替换**栈顶的设置页（见上文「换实例 = 替换栈顶」），`Esc`/返回只回到
进入设置页之前的页面，不会先落回设置页。key 区（输入框 / 保存 / 删除 / 错误区）是**条件
子树**：`builtin-key` 为真时整块用 `if` **不实例化**，只留一行状态
「TMDB：已内置于本构建」（`SettingsView::key_status`）。调试通道的 `view.settings` 给开关的
两个口径、key 状态与来源、凭证后端、焦点槽与两段错误文案（见 `docs/debugging.md`）。

**TMDB key 的五条硬规则**：

1. **明文只活在输入框属性里**：保存回调把明文交出去一次，写进密钥环之后由上层清空
   `settings-key-text` 并把焦点放回输入槽；`state_digest` 只放长度指纹
   （`key_fp=len=N`，与对话框密码同一口径），`view.settings` 只有 `tmdb_key_set` 与
   `tmdb_key_source`（`builtin` / `user` / `none`，永不输出 key 本身、长度或前缀）。
2. **形状不合法一个字节都不写**：保存前先走 `nova_scrape::validate_tmdb_key`
   （v4 读取令牌 `eyJ…` / v3 32 位十六进制），不通过就只在 key 区显示错误。
3. **删 / 换 key 清 TMDB 缓存**：删除、或者换成**不同**的 key 时清掉全部 TMDB 刮削行
   （连同图片文件）；换回同一个 key 不清。写密钥环、清缓存都在后台，结果经
   `UiMessage::SettingsKey` 回主线程，按 `Local::begin_key_write` 的序号丢弃乱序旧结果；
   `spawn_blocking` 的 join 失败时**保留**原来的 key（`ui.rs` 的 `key_task_failed`），
   一次任务失败不能把内存里的 key 抹掉。
4. **输入框只在保存成功后才清空**：保存回调只把明文交出去一次，结果回来之前输入内容
   留着——形状校验失败（`validate_tmdb_key`）与写密钥环失败都保留输入框内容、只在 key
   区显示错误，用户改一个字符就能重试。写进密钥环之后由 `nova-app` 调
   `App::clear_settings_key_input()` 清空并把焦点收回输入槽（`KeyOutcome::key_saved`
   是唯一的判据，删除不算保存成功）。
   `NOVA_CREDENTIALS=memory`（或密钥环不可用）时状态行写明「本次运行内有效，重启后
   需要重新填写」，并把 `credential_note` 的**原文**另起一行照原样显示（为什么退化）；
   设置页不谈「重新登录」——那是服务器的登录流程。
5. **开关写库按序号丢弃乱序结果**：连点两次时，旧请求的 `actual` 不能覆盖后发请求的
   乐观值 / 新真值（`Local::apply_scrape_result`）。

**内置 key 的构建**（用户定稿，见 `scrape-plan.md`）：编译期 `NOVA_TMDB_KEY` 有效时，
生效 key = 内置 key（`nova_app::tmdb_key::builtin_tmdb_key`，`pub(crate)`，只给
`Local::open` 用），**不读、不用、也不删**
密钥环里的用户 key；设置页没有 key 区（槽 `1..=3` 不存在），状态行只说「已内置于本构建」。
没有内置 key 时界面与开发构建完全一致。内置 key 变化不 purge；用户删 / 换自己的
key 照旧 purge（上面第 3 条）。内置构建里「保存 / 删除 key」的两个回调**照样注册着**
（Slint 那边没有控件，但回调是 Rust 侧注册的），所以它们在入口处直接拒绝：不改 key、
不写密钥环、不 purge、连写序号都不取；`Local::apply_key_result` 是最后一道闸，内置构建
里丢弃任何后台结果。测试：`ui::tests::builtin_key_build_rejects_save_and_delete`、
`local::settings_toggle_tests::apply_key_result_is_rejected_for_a_builtin_key`。
二进制里可以提取出内置 key，是**已知且接受**的（见 `docs/architecture.md`）。

## 外部链接（署名 / 许可）

设置页的来源许可行与详情页带来源页的署名行都是链接，点击由 `nova-app` 打开的
**只有** https + 白名单域：`themoviedb.org` / `tvmaze.com` / `wikidata.org` /
`wikipedia.org` / `creativecommons.org`（含子域）。判定在
`nova_app::settings::external_url_allowed`：

- 只接受 `https`（`http` / `file` / `javascript:` 一律拒绝）；
- 不能带 userinfo（`https://user:pass@…` 会让 host 与真正的目标不一致）；
- host 必须**等于**白名单域或是它的子域：`evil-themoviedb.org`（不是
  `.themoviedb.org` 的后缀）与 `themoviedb.org.evil.com` 都拒绝。

打开方式交给系统默认浏览器：Linux/BSD 用 `xdg-open`，macOS 用 `/usr/bin/open`，Windows 用
`rundll32.exe url.dll,FileProtocolHandler`（不经 `cmd`，URL 不参与 shell 解析）。都是
`spawn` + 后台线程 `wait`（不阻塞 UI 线程，失败只 `warn`；不 wait 的进程退出后会变成僵尸），
不引入新 crate。
链接的目标 id 是 `settings.credit.N` / `detail.credit.N`，都按前缀进
`SWEEP_NEVER_CLICK_PREFIXES`（扫描不该给人开浏览器窗口）。

键盘可达性：**设置页**的许可链接各占一个焦点槽（`credits_slot()` 起，见上文设置页的槽表），
`Enter` 与鼠标点击走同一条回调；**详情页**的署名行仍只有鼠标能点（它们不进焦点槽，
不是操作详情页所必需的入口）。测试用注入的 opener（`open_external_with`，私有的
单测入口，只记录调用）验证「只触发 opener」，CI 不会真的拉起浏览器。

白名单的拒绝用例还有两类同形 / 伪装地址：IP 字面量（`https://1.2.3.4/`）与 `xn--`
同形域（显式 punycode 和 `url` 规范化出来的 IDN 都算）。

详情页没有顶栏（页内就是 hero + 按钮行 + 选集面板），它的按钮行、季选择器与每一集
都在内容层的扁平焦点里，`↑` 仍是行间上移。焦点行依次是：**hero 按钮行**（有播放入口时
`0` 是「▶ 播放」，后面是版本行；没有时 `0` 是「我的列表」；刮削纠错按钮 `detail.scrape.*`
排在按钮行末尾，见下文）→ **季选择器**（只在 `seasons.length > 1` 时存在）→ **每一集一行**；
`.slint` 里的焦点环与滚动用派生属性
`episode-base = data.season-index + (seasons.length > 1 ? 1 : 0)`，Rust 侧的 `focus_rows` /
`episode_base` 用同一个口径（`DetailView::hero_slot_count` / `season_index`），两边不各算一份。
剧集详情里 `Enter` 按焦点分派：焦点在「我的列表」
（`0`）时切换列表、在季选择器上展开 / 收起季菜单、在某一集上**播放这一集**（见
「详情页」与「起播与页面导航」）；播放按钮（剧集是「播放 / 继续 第X季第Y集」）起播的是
`play_target`（见「剧集 hero 的播放按钮」），电影 / 单集的 `Enter` 仍是起播整片。
首页 hero 的槽位数跟着**有没有播放入口**走：剧集 hero 只有从缓存里算出了下一集才有
「▶ 播放」，否则 `hero_slots` 返回 `1`，「更多信息」就是槽位 `0`（`←` / `→` 不动，
`Enter` 打开详情，调试通道直接派发 `hero-play` 也会被 Rust 侧门控掉）。播放页有自己的
快捷键表，见 `docs/debugging.md`。

hero 的槽位在**数据刷新**时（`App::set_home`，与悬停规则同一入口）也跟着
「有没有播放入口」走（`hero-playable`；剧集 hero 看缓存里能不能算出下一集）：

- 可播 → 不可播：焦点从「▶ 播放」退回「更多信息」（槽位 `0`）；
- 不可播 → 可播：「更多信息」从槽位 `0` 挪到 `1`，停在它上面的焦点也跟到 `1`；
  留在 `0` 会让环一声不响地跳到「▶ 播放」上，那一刻按 `Enter` 就是意外起播；
- **同一份视图重贴**（每批海报到达时 `apply_images` 走的就是这条路）不动 `hero_focus`，
  只重算内容层的悬停（见「首页焦点模型」）；
- hero 消失（没有 hero 或简介为空）而焦点层还停在 hero 时，**退回内容层**：
  `home.slint` 整个不实例化按钮行，留着就是一个画不出焦点环、`Enter` 也没反馈的死层
  （`move_up` / 顶栏 `↓` 里的 `hero_available` 只挡「进入」，救不了已经在里面的）。

`Tab` **不参与**页面导航：那是 Slint 内建的表单遍历，会和输入框 / 顶栏搜索框抢焦点。

焦点必须有**可见焦点环**（不是只靠颜色变化），并且焦点环与选中态要区分开：

- 焦点环统一用 `crates/nova-ui/ui/focus_ring.slint`（`Theme.focus-width` 的 `accent` 描边）；
- 「当前已选标签」只有字色（`Theme.text`）与字重（semibold）变化，**没有**描边；
- 焦点环只在键盘导航中显示：`AppWindow.focus-layer != 0`（顶栏 / hero 层）才画，
  鼠标点击不会进入这两层，所以不会留下一个「假焦点」；
- 焦点离开内容层时，内容网格 / 行**不放大**焦点卡（避免两处焦点指示同时亮着）；
- 窄窗口下顶栏标签行是横向 Flickable：焦点移到被截断的标签上时，焦点**环**会被
  `ensure-visible` 横向滚入标签区。标签行（`tabs-row`）左右各留 `Theme.focus-offset`
  的内边距，这段余量算进标签区的 `content-width`——否则滚到两端时第一个 / 最后一个
  标签的环描边会被标签区的 `clip` 裁掉。所以“焦点环完整可见”的判定是
  `focus_tab_left - focus-offset >= 0 && focus_tab_right + focus-offset <=
  tabs_viewport_w`（`focus-offset` / `focus-width` 都从 `Theme` 取）；800px 下滚到底时
  标签本体右沿是 `tabs_viewport_w - focus-offset`，环的外沿才贴住视口右沿；
- 搜索页的顶栏**不画**胶囊搜索框（页内已有大搜索框），也不能只把它 `visible: false`：
  那个控件照样占位，800px 下标签区会从 587 掉到 383。
  搜索页仍保留右侧的「设置」入口（Netflix 惯例：搜索时 header 仍有账户入口，**推导**），
  所以搜索槽不存在、设置槽就是 `标签数`；
- 右侧入口（搜索 + 设置）收在同一个容器里并锚定顶栏右边，不参与标签区的
  `HorizontalLayout`。两个都藏起来时容器宽度与它前面的间距都是 0：设置页的标签区
  一直延伸到右缘留白（隐藏的控件不占间距）。
  布局不变量（`tests/navbar_anchoring.rs`）：`*.nav.search*` / `*.nav.settings` 的右沿
  ≤ 窗口宽 − gutter；标签视口右沿 ≤ 右侧容器左沿；设置页上两者都贴住 gutter；

调试通道（`--debug-socket` 的 `view`）里的 `focus_layer`（`content` / `hero` / `navbar` /
`banner`）、`nav_focus`（`0..标签数-1` = 库标签，`标签数` = 搜索按钮，`标签数+1` = 设置按钮，
`-1` = 不在顶栏；搜索页只有「设置」槽，设置页只有标签）与 `banner_focus`（`0` = 横幅的
动作按钮，只在 `focus_layer == "banner"` 时有意义，离开这一层时保留上次的槽位）就是
这条链路的真机探针。
`nav-current-index` 另给当前高亮下标（搜索页 / 设置页为 `-1`）。

### 首页焦点模型

首页的焦点按**视觉行**组织：继续观看 / 最近添加 / 每个库行各是一行，`↓` / `↑` 在行间移动、
保留最接近的列；滚动只由键盘导航触发，悬停本身不滚动。

**空行不占位**：`items` 为空的库行在 `views::home_view`（`crates/nova-app/src/views.rs`）里就被
整行过滤掉了，界面根本不会拿到它；「继续观看」「最近添加」为空时 `CardRow.height` 是
`0px`（`ui/home.slint`），连自己的行间距一起消失。

卡片实例不重建，悬停由 `App::set_home` 的三条规则维持（`convert::home_data` 复用已有的
model，库行按 `library_id` 匹配，所以行内 `PosterCard` 实例不会被重建、`has-hover` 不会被清零）：

- **同一份视图重贴**（每批海报到达时 `home::apply` 走的就是这条路）：不清悬停，指针底下的
  放大保持不动；
- **内容变了、行几何不变**：推进 `home-hover-reset`，各行按每张卡**当前**的 `has-hover`
  按指针位置重算——条数不变、内容整体替换时，同一个下标已经不是指针下面那张卡了；
- **行几何变了**（`home_row_geometry_changed`：hero 有无、继续观看 / 最近添加的条数、库行的
  数量或 `library_id` 顺序）：**硬清**悬停锁存（`home-hover-clear`），不重算。行会整体上下
  挪位，而 `has-hover` 只在指针事件里更新，指针停着不动时它还是旧位置的悬停；

焦点重定位按 `item_id`（`rebase_home_focus`）：条目序列不变（同一份视图重贴）就保留原下标；
序列变了则在所有同 `item_id` 的候选里取离旧下标最近的那个；找不到则退回旧下标并夹进新范围。
焦点**越界**（数据变少）时钳回第 1 张，并把首页滚回顶部（否则 Enter 打开的是屏幕外那张）。

**行左右箭头**（`CardRow.arrow-left-on` / `arrow-right-on`）只在"本行还能往那个方向滚"
且"行被点亮"时可见，与 Netflix 一致：行在横向起点不显示左箭头，到行尾不显示右箭头，
内容装得下时两个都不显示。可见性同时是登记门控——不可见的箭头**不进 `targets`**，`sweep`
也就不会点到"点了没反应"的空箭头。媒体库 / 搜索 / 详情是网格（`poster_grid.slint`），
没有这一对箭头。

"被点亮"（`CardRow.zoom-index >= 0`）有三种来源，**不只键盘**：

- **鼠标悬停卡片**（`hot`）：首屏没按过方向键（`nav-active` 仍为 false）也照样点亮，
  悬停不会抢走键盘焦点，也不会滚动行；
- **悬停在箭头上**（`arrow-left-area` / `arrow-right-area` 的 `has-hover`）：指针从卡片移
  到箭头上时放大层不灭，箭头也跟着保持点亮；
- **键盘焦点落在这一行**（`nav-active && content-focused` 时取 `focused-index`）：方向键
  进来就点亮，并以 `scroll-to-card` 把焦点卡滚进视口。

`zoom-index` 的优先级顺序是 `hot` → （指针在放大层 / 箭头上时）锁存的 `latch` → 键盘焦点，
所以鼠标与键盘同时存在时悬停优先。

**启动时没有焦点指示（设计行为，不改）**：`AppWindow.nav-active` 初值是 false。
页面创建后全局 `keyboard` FocusScope 虽然已经拿到焦点、`*-focus` 也默认是 0，但：

- 顶栏 / hero 的 `nav-focus` / `hero-focus` 在 `nav-active` 为假时按 `-1` 传给子组件，
  所以画不出焦点环；
- 首页行只把 `focused-index` 当放大来源的**第三优先级**，`nav-active` 为假时整行不放大。

结果就是第一屏既没有焦点环也没有放大卡——与 Netflix 一致（首次按方向键后才出现焦点框）。
第一次按键把 `nav-active` 置真（`app.slint` 的 `keyboard` FocusScope 里“任何按键都算用户
开始操作”），之后焦点环 / 放大才出现；鼠标悬停只点亮放大、不画焦点环（鼠标优先）。
不要为了“首屏有焦点”提前把 `nav-active` 置真，也不要让悬停去画焦点环。

详情页 / 设置页这类静态页的焦点环从一开始就画在首槽上（`detail-focus` / `settings` 槽位
不接 `nav-active` 门控）：整页一眼能看完，首槽就是 `Enter` 会激活的那个控件，让鼠标用户
也能看见它；这是同一处取舍的另一面，qa8 / qa9 体检已按「初始未进入键盘导航不画焦点」
列为已知不计，不算缺陷。

## 详情页：选集面板 + 按片源实例化的版本区

**剧集的 hero 播放按钮起播的是「下一集」**（S4，规则见「剧集 hero 的播放按钮」）：
文案「播放 / 继续 第X季第Y集」，`play_target` 是单集的 id。片源挂在单集上，剧集本体
没有任何可播版本；真机实测点剧集本体的「播放」只会压入一个 `Player` 路由，页面
显示错误卡「这个条目没有可播放的版本：确认服务端上文件还在」。所以：

- `DetailView.playable` / `play_target` 由生产方（`nova-app`）填：电影 / 单集可播、
  `play_target` 是自身；剧集只要算出了**整部剧的下一集**（服务端 NextUp 优先，其次默认季
  的本地规则）就 `true`，`play_target` 是那一集。默认季没有集（离线且没缓存 / 拉取失败）
  时下架按钮。**不能按「片源为空」判断电影**：电影离线时 `sources` 也可能为空，联网后能
  播，播放按钮要保留。
- 详情页的**加载占位**（`detail_placeholder`，“正在加载…”）显式 `playable = false`：
  占位不知道条目类型，用 `DetailView::default()` 的默认值会先闪一下可点的「播放」。
- `playable = false` 时 `ui/detail.slint` 里播放按钮**整个不实例化**（`if (root.data.playable)`），
  也不登记 `detail.play`。只写 `visible: false` 不够：不可见的 Slint 元素仍有宽高，仍会被
  命中测试判为可点，清单里也照样留着它。
- 焦点模型：`pages::detail::focus_rows` 返回 `vec![hero_slot_count]`，后面接季选择器
  （多季时一格）与每一集一格。`hero_slot_count`（`DetailView::hero_slot_count`）= 有播放入口
  时的 `1 + sources.len()`、没有时的 `1`（焦点 `0` = 「我的列表」），再加实例化出来的刮削
  纠错按钮个数（`0..=2`）。季选择器的下标是 `season_index()`（= hero 按钮行的槽位数），
  `.slint` 只比较这个下标（`DetailData.season-index`），不自己数按钮。剧集页的 `Enter` 在
  焦点落到「我的列表」上时切列表（`activate_detail`），不会复活一个界面上不存在的播放按钮。
- **同一部剧重贴详情时焦点按逻辑目标换算**（`pages::detail::rebase_focus`，入口是
  `App::set_detail`）：重贴会改**行宽**（刮削纠错按钮消失 → hero 按钮行从 3 格变 1 格）
  与**行数**（集变少），只换 `item_id` 才复位是不够的。规则按行（不按下标）：
  原来在 hero 按钮行 → 仍在 hero 行、行内下标 clamp 到新行宽 - 1；原来在季选择器 → 仍是
  季选择器（季选择器没了退到 hero 行末格）；原来在第 n 集 → 仍是第 n 集（集变少留最后
  一集，一集不剩退季选择器，再没有退 hero 行末格）。**为什么要按行**：真机事故级问题
  ——多季剧集焦点在「重新自动匹配」（下标 2）时匹配落地，两个按钮消失、hero 行从 3 格
  变 1 格，下标 2 在新布局里正好是第 1 集，再按 `Enter` 就直接播第一集。重贴后的焦点
  永远落在**界面上真实存在**的槽位上（回归：`tests/detail_scrape.rs` 的
  `repasting_after_rematch_keeps_focus_on_the_hero_row_and_enter_does_not_play`）。
  行宽没变时下标原样保留（图片到达 / 列表状态重贴不挪焦点）。
- 电影与单集（`MediaKind::Movie` / `MediaKind::Episode`）不受影响：`sources` 为空时
  播放按钮照常在。

### 选集面板（S2）

位置：版本区之后，`seasons.length > 1 || episodes.length > 0` 时整块实例化。结构：
标题「选集」→ 季选择器（只在 `seasons.length > 1` 时；写法照版本下拉，展开的选项也在
**流动布局**里，不做绝对定位浮层——浮层会被后面的集行盖住、点击落到集行上起播）→
每一集一行。**季选择器不依赖集列表**：某一季的集拉取失败 / 全被过滤时仍显示季选择器
（用户还能切季），下方给一行空态文案（`Theme.detail-episodes-empty`）。

- **每一集一行**：集号（大字、固定列宽）→ 16:9 缩略图（逻辑宽 `Theme.detail-episode-thumb-w`
  = 224px，右下角细进度条只在 `progress > 0` 时画）→ 标题 + 时长 → 简介（最多 2 行，
  `max-lines: 2` + `overflow: elide`）。**没有缩略图时整块不实例化**（不占位，文字顶格）。
  行之间一条 `Theme.hairline` 分隔线，悬停时整行铺一层 `Theme.surface-raised`。
- 尺寸全部是 `theme.slint` 的 token（`detail-episode-*` / `detail-season-*`），取值与
  推导过程见 `docs/ui-netflix-1to1.md` §10.12（全部标「推导」：官方详情页要登录，
  拿不到一手 CSS）。
- **焦点 / 滚动**：`episodes` 为空时只有 hero 行与季选择器两格（`episode-base` 仍是
  `1 + (seasons.length > 1)`，Rust 与 Slint 同一口径）；有集时 `↓` / `↑` 逐集移动
  （每一集是独立的一行），焦点行由 `.slint` 自己按 `absolute-position` 滚进视口
  （`scroll-to-index` → 命中的那一行 `scroll-into-view`）；季选择器也有同样的
  焦点/滚动反应（`scroll-to-season`）。Rust 的 `scroll_focus_into_view` 在详情页这一支
  把「第几集 / 季选择器」下发给 `AppWindow::scroll-detail-to-index` /
  `scroll-detail-to-season`。季选择器展开时方向键只在季菜单里移动光标
  （`handle_season_menu_key`），`Enter` 确认、`Esc` 只收起菜单不返回上一页。
- **起播**：点击某一行 / 焦点在这一行按 `Enter` → `play_episode`。它**不做**路由 target
  纠正，并要求点到的集在**当前路由剧集已经渲染出来的集列表**里——迟到的详情（路由换成 A、界面
  还贴着 B）直接拒绝。hero 的播放入口走同一个回调，但判据放宽为「等于
  `nova-app` 算好的 `play_target`」（它可能属于还没加载的那一季，见「剧集 hero 的播放
  按钮」）；别的剧的集两条都不满足。播放页的返回仍回到剧集详情（栈里压的是
  `Player{集 id}`）。
- **切季**：季选择器选中 → `season-selected(季 id)` → `nova-app` 的
  `Shell::select_season` → `Shell::load_season`（缓存立即生效，联网再拉这一季）。
  **选中季的那一刻就按缓存重贴集列表**：缓存里有这一季的集就立刻贴上，没有就**清空**
  集列表（面板给空态 /「正在加载…」），等拉取结果落地再贴。不能只改 `state.series`
  而不重贴详情：界面会带着「第 2 季」的标签继续显示第 1 季的集好几秒，这期间
  按 `Enter` 还能播到旧季的集（集行的归属校验看的就是这份渲染列表，列表清了自然拒绝）。
  结果落地时 `apply_series` 同时更新 `state.series` 与详情视图的季 / 集、重贴界面、
  请求新一季可见窗口内的缩略图（hero 不受影响：它按整部剧算）。**切季后焦点停在季选择器上**（键盘确认与鼠标点选都一样），
  不跟着数据跳到第一集——真机上焦点跟走后用户以为还在原处，一按 `Enter` 就误播了
  第一集；`↓` 才进第一集。切季同时把季选择器滚回视口（季菜单是流动布局，展开 /
  收起会改内容高度，body 又是底端锚定，入口位置会跟着变）。单季（没有选择器）时
  焦点落在第一集。

**首页 hero 的播放入口用同一个判据。** hero 取的是「继续观看 / 最近添加」的第一条，
可能是剧集：电影 / 单集的 `CardView.playable` 由 `card_view` 按
`item.kind.is_playable()` 填写；剧集由 `Local::home` 的 `fill_hero_play` →
`Local::series_hero_play` 算下一集（内存里的 NextUp 结论优先，没有就按默认季的本地
规则），再填 `playable` / `play_target` / `play_label`。首页**不联网**：NextUp 的结论
是打开详情 / 退出播放后的刷新写进内存的，缓存里也没有默认季的集时保持不显示按钮。
结果按 `(剧集 id, Database::content_generation(), NextUp 代次)` 缓存：每次搜索输入 /
切标签重建首页时命中缓存，只有条目真的写 / 删过或 NextUp 结论变了才重算一次。
`HomeView::hero_playable()` 汇总给 `HomeData.hero-playable`，`HomeData.hero-play-label`
带出按钮文案。false 时 `home.slint` 里「▶ 播放」整个不实例化、不登记 `home.hero.play`，
hero 按钮行只剩「更多信息」；`pages::app` 的 `hero_slots` 随之变成 `1`，焦点只落在
「更多信息」上，`on_hero_play` 也做门控（调试通道的 `click` 绕不过去）。剧集 hero 的
按钮走 `play_episode(play_target)`：归属校验要求目标**等于当前 hero 的 `play_target`**
（那份目标由 `nova-app` 按整部剧算出来：NextUp 优先，见「剧集 hero 的播放按钮」），
并且不做路由纠正（纠正会把目标覆盖成剧集本体、落到错误卡）。

**版本区只在有片源时显示。** 整段版本入口（`NETFLIX` 风格的下拉 + 展开面板）包在
`if (root.data.sources.length > 0)` 里：片源为空时既没有版本行，也没有那个只剩
「播放版本：  ▾」的空下拉。`detail.drop` 与展开后的
`detail.source.N` 一样在条件子树里经 `TargetBus.register` 登记，入口消失时一起从
`targets` 里消失（调试通道 `targets` / `sweep` 都看不到它）。

### 剧集 hero 的播放按钮（S4）

按钮文案是「播放 第X季第Y集」/「继续 第X季第Y集」，起播的是 `DetailView.play_target`
（一部**单集**的 id），不是剧集本体。**「下一集」按整部剧算**：优先用服务端的 NextUp，
拿不到才退回本地规则。规则实现是 `views::hero_play`（详情页与首页共用同一份），
`play_target` / `play_label` / `playable` 由 `views::apply_series_to_detail` 一起填：

1. **服务端 `NextUp` 给了一集**（`GET /Shows/NextUp?SeriesId=…&Limit=1`，参数见
   `nova-provider` 的 `MediaProvider::next_up`）→ 就用它，**跨季也对**（第 1 季全部看完
   时服务端返回第 2 季第 1 集）。那一集有**续播点**时文案是「继续」，否则「播放」；起播
   位置仍由 `nova_playback::resume_position_for_item` 决定（阈值 / 「已看完」判定与服务端
   上报同源）。季号优先用服务端的 `ParentIndexNumber`，没给时按集的季 id 去缓存里查；
2. **没有 NextUp 结论**（离线 / 请求失败 / provider 不支持 / **服务端回了空列表**）→
   本地规则 `views::series_play_target`，只在**默认季**的集里按「有续播点的集（多集时取
   集号最大的）→ 第一个未看完的集 → 这一季第 1 集」挑（`play_source = local`）；
3. 默认季一集都没有（离线且没缓存 / 拉取失败）→ 下架按钮（`playable = false`、
   `play_target = None`），焦点行随之少一格。

**“空列表”不等于“整部看完”**：真机实测（Emby）对一部**全新、一集没看过**的剧集
（`67044`）`/Shows/NextUp` 也回空列表。所以空结果只能退回本地规则，不能写死成「第 1 季
第 1 集 + 播放」——第 1 集看到一半时那会变成「按钮写着播放、实际从续播点起播」（文案与
起播位置两套判据）。本地规则对这两件事共用 `resume_position_for_item`，不会分叉。空结果
还会**清掉**这部剧上一份内存结论（否则 hero 一直指着服务端已经不推荐的那一集）。

**hero 与详情页选中的季无关**：`hero_play` 的输入是默认季的集与内存里的 NextUp 结论，
所以在选集面板切季**不会**改变 hero：hero 不跟随选中季。

**NextUp 在什么时候查、结果记在哪**：打开剧集详情时，`fetch_detail_data` 把
`children(剧集)` / `children(默认季)` 与 `next_up(剧集)` **并行**发出（最多多一个请求）；
退出播放、回拉观看状态**成功**之后，后台任务再按「集的季的父」找到剧集刷一次
（看完一集，下一集会变）。结论按剧集 id 存在 `Local` 的**内存**里（`NextUpEpisode`：
`{item, season_number}`；空结果 / 不属于这部剧的集不写）——首页重建不联网，只读这份
缓存，没有就用本地规则。持久化不做：重启后第一次打开详情会重新查。

**请求有代次**：每次 NextUp 请求在发出**之前**领一个按剧集 id 记的序号
（`Local::begin_next_up_request`），落地时 `Local::apply_next_up` 比对——打开详情与退出
播放后的刷新可能同时在飞，晚发的先回来时以那次为准，早发的旧结果直接丢弃（否则 hero
会跳回上一集）。

**写缓存与清理**：NextUp 的集如果还没进缓存（例如属于还没加载的季），先写进缓存，起播
（`player_with_preferences`）才找得到它——但**季不在缓存里就不写**（不产生孤儿行，只保留
内存结论）。缓存里已经有这一集时**用缓存那一行**（有 `runtime` / 图片），只把服务端刚
拿到的观看状态覆盖上去：`/Shows/NextUp` 的响应字段不全（`RunTimeTicks` 不在
`ItemFields` 枚举里，请求也加不上），直接覆盖会削掉时长与图片。`cache_children(complete)`
把这一集从缓存里删掉时，内存结论同步清空（否则 hero 指向一条缓存里已经没有的条目）。

**归属校验放宽为「属于这部剧」**：`play_episode` 对**集行**仍要求目标在当前渲染出来的集
列表里；对 **hero** 只要求目标等于 `nova-app` 算好的 `play_target`（它可能属于还没加载的
那一季）。「属于这部剧」由 `nova-app` 采纳 NextUp 时校验：该集的季的父必须是这部剧
（不在缓存里的季按「剧集的直接子项」再查一次），不属于的集不采纳、hero 退回本地规则。


**续播点以服务端为准后，“同一集一直显示继续”基本消失**：Emby / Jellyfin 会在接近片尾
（默认 90%）时清掉续播点，下一集规则随之落到「第一个未看完 / 下一集」；本地不自己写
续播点，所以不会出现“本地留着一个服务端已经清掉的续播点”的情况。集没有 `RunTimeTicks`
（部分 Emby 响应）时仍只能靠续播点判断“有进度”，但那个续播点本身由服务端维护。

点击 / `Enter` 的路径（`app.slint` 详情页的 `play` 回调）：`play_target != item-id` 时走
`play-episode`；否则仍走
`play-item`（电影 / 单集，保留路由纠正）。首页剧集 hero 的按钮同样走 `play_episode`。
`play_episode` 对集行要求「在渲染出来的集列表里」，对 hero 只要求「等于 `play_target`」
（可能属于还没加载的那一季，所有权在 `nova-app` 采纳 NextUp 时校验）。

**返回后刷新（以服务端为准）**：续播点由 Emby / Jellyfin 按服务端配置裁剪（默认低于
5% 不存、到 90% 标记已看，管理员可改），本地没法复刻，所以退出播放**不自己写续播点**。

- **上报通道绑在服务器上**：`Player` 的进度 worker 在构造时固定 provider。切服务器
  （调试通道 `server`，或应用内登录接管新会话）之后，`Player::begin` 会先
  `Progress::rebind_if_stale` 整份重建上报通道，这次会话的 `Started` / `Progress` /
  `Stopped` 才发往**当前**服务器；`Player` 对象本身留着（引擎级状态、心跳、渲染宿主
  不为一次切换重建）。
- **界面线程不回等上报**：`player_exit` 只**提交**一次 `Exit`（`report` + `stop`），
  立刻返回；`Shell::exit_player` 先用本地缓存重建一次详情 / 首页。完成信号是一个
  oneshot（`Progress::submit_exit` 返回的 receiver），交给 tokio 后台任务 `await`，
  上限 5 秒（`EXIT_REPORT_TIMEOUT`）。
- **送达判据只看本会话**：`ReportOutcome::Sent` 且 `stop` 成功（`ExitOutcome::Sent`）。
  `flush` 是 best-effort：补发队列里与本会话无关的旧失败项**不影响**这次判定；
  失败项照常落盘。worker **先把结果交回**再跑 `flush`，慢补发不会耗掉后台任务
  5 秒的预算。`report` 的 401 会作为 `ExitOutcome::NotSent { unauthorized }` 带回，
  由后台任务统一 `mark_expired`。
- **一直没拿到 `PlaySessionId` 的会话（`ExitOutcome::NotReported`）**：退出时若仍
  `awaiting_session_id`，后台任务在**同一个 5 秒预算里**再补取一次 `PlaybackInfo`
  （自己限 2.5 秒）：取到了就用新标识正常发 `Stopped`，结果同样是 `Sent`；取不到就
  什么都不发（`NotReported`，不猜标识）。`NotReported` **不回拉**——服务端那边是旧值，
  拉回来只会把本地续播点盖掉。player 在交结果之前已经把**本次位置**写进本地缓存
  （`cache_unsynced_position` → `Database::update_item_watch_state`，`updated_at` 不动），
  并记一条 `warn`「本次观看进度未同步到服务端」。写入口径：
  - 没看完：只回填 `resume_position`，`played` / `played_percentage` 保留；
  - **本次看到片尾**（`progress.played`，判据与上报同源）：与服务端标记看完一致，
    `played = true`、`played_percentage = 100`、续播点清零——否则这一集会在
    「继续观看」里一直挂着，详情也一直写「继续」。

  写完缓存后**照常投递 `PlaybackSettled`**（同样的代次守卫）：退出时那次
  `finish_playback_refresh` 跑在写缓存之前，不重建一次的话详情 / 首页看不到本次
  续播点。`sink` 的兜底命令 `ExitWithoutReport`（本会话没有标识、直接 `submit_exit`
  的调用方）同样回报 `NotReported`（不是 `Sent`）：走 UI 的同一条“不回拉 + 重建”
  分支（这条兜底没有 player 侧的缓存写入，重建读的就是现有缓存）。
  这次写入顺带把条目排到「继续观看」第一条（`update_item_watch_state` 同时把
  `resume_rank` 写成当前最大值 +1），所以本次运行里首页那一行、详情都看得到它。
  **已知限制**：本地这个值**只在下一次同步之前有效**——整库同步的 `SQL_UPSERT_ITEM`
  只对 `date_created` 做 COALESCE，`resume_ms` 与 `payload` 整行换成服务端给的值
  （服务端没收到那次上报，还是旧值），置顶用的 `resume_rank` 也会在下一次 Resume
  顺序同步时被服务端顺序改写。**有意不保护**：续播点以服务端为准（见「进度与
  “继续观看”」一节），不带 `PlaySessionId` 的上报会被 Emby 丢弃（见
  `docs/roadmap.md`），本地值永远同步不上去；保护它只会让本地和服务端长期分叉，
  别的设备看到的仍是另一个值。现行行为由 `nova-storage` 的
  `a_full_sync_overwrites_the_unsynced_local_resume_point` 钉住。
- **确认送达** → 后台任务 `provider.item(正在播的条目)` 回拉一次，用
  `Local::refresh_item_watch_state` / `Database::update_item_watch_state` **只回填观看
  状态**（`played` / 续播点 / `played_percentage`，后者缺省时**保留缓存旧值**；不整行
  替换 `payload`，服务端单条响应缺的 `images` / `runtime` / `child_count` 不会削掉
  缓存；也不动排序用的 `date_created`），最后 `channel.post(UiMessage::PlaybackSettled)` 回到
  主线程再重建一次详情 / 首页。
- **鉴权约定**（与详情 / 刷新路径一致）：回拉或 `stop` 遇到 401 → `local.mark_expired()`；
  `NoToken` → debug 日志后跳过（请求没发出去，不是登录过期）；403（`Forbidden`）按普通
  失败处理，**不**标过期。
- **代次守卫**：回拉期间用户可能已经开始播下一条（`Shell::playback_epoch` +1）；
  写缓存前与**发送 `PlaybackSettled` 前**各比对一次，变了就丢弃结果 / 不重建界面并记
  debug，不打扰新会话。
- **离线 / 超时 / 未送达 / 没有 provider** → **不回拉**（服务端还没存下新值，读回来
  只会是旧续播点），记一条 info。退出时已经用缓存重建过一次，这些分支**不**发
  `PlaybackSettled`（没有新数据，不重复重建）。离线播放的进度要等下次联网刷新才显示；
  上报队列照样会补发。唯一例外是 `NotReported`：它写入了**新的本地续播点**，所以
  要再发一次 `PlaybackSettled`（见上一条）。
- **详情结果不能写播放页**：`accept_detail` 对 `Route::Player` 一律返回 `false`。
  `Shell::play` 末尾**不能** `spawn_detail(正在播的条目)`：剧集播单集时这条晚到的
  单集详情会把 `state.detail/series` 换成单集（没有季），退出后季选择回默认季、
  焦点归 0。起播只推进详情代次（让在飞的旧刷新作废），不从播放页刷详情；播放页的
  标题 / 进度由 `Player` 自己的视图负责。电影走同一条路，与代次守卫不变。
- **退出恢复进入播放时的现场**：`Shell::play` 在栈顶是 `Player`、下面一层是同一个
  `Detail` 时记下 `PlaybackReturn { detail_id, season, focus }`（季选择来自选集面板，
  焦点来自 `detail-focus`）。退出后的第一次重建（`finish_playback_refresh`）用这份现场
  恢复选中季与焦点；后台回拉的第二次重建跟随**当前** `state.series.selected`、不抢
  焦点。栈是 `[Home, Player]`（首页 hero 起播）时同时重建首页 hero / 「继续观看」。
- **防误播兜底**：现场丢失 / 行号越界时，剧集详情**不**停在 hero「播放」（Enter 会播
  `play_target`，不是用户以为的那一集）：多季回退到季选择器（第 1 行），否则回退到第一集行。
  「我的列表」与「播放」在剧集页共用第 0 行，无法单独选中，所以不作为回退。
- 真机 / 测试按 4 秒试播核对：服务端把续播点裁成 0，本地回拉后也是 0（与服务端一致）。

### 选集数据流（季 / 集从哪来）

数据链路：provider → `views::SeriesEpisodes` → `DetailView.seasons/episodes` → 界面。
`SeriesEpisodes` 是 `nova-app` 的中间结构（季号 / 默认季规则 / 切季代次都在这层），
`views::apply_series_to_detail` 只做**展示映射**（季标签、集号、时长、
`MediaItem::progress_fraction()`、`ImageKey::thumb`）：

- `nova-app` 侧新增中间结构 `views::SeriesEpisodes { seasons, selected, selected_index, episodes }`：
  `seasons` 是 `SeasonSummary { item_id, index_number, title, episode_count }`，`selected`
  是选中季的条目 id，`episodes` 是选中季的集。它由 `views::series_episodes` 从
  **本地缓存**读出（`Database::children`），不是网络响应。
- **默认季**（`views::default_season`）：第一个季号 > 0 的季；没有就取第一季；
  一季都没有为 `None`。全看完也**不**跳季。**特别篇（季号 `0`）保留、不默认选中、
  在季列表里排最后**。
- 打开剧集详情（`Shell::open_detail`）先用缓存渲染，再 `Shell::spawn_detail` 按需拉：
  `children(剧集)` → 季，`children(默认季)` → 集，以及**整部剧的 `next_up(剧集)`**
  （hero 的下一集，与季 / 集并行发出，最多多一个请求），写回缓存后重建 `DetailView` 与
  `SeriesEpisodes`，并把 NextUp 结论记进 `Local` 的内存缓存（见「剧集 hero 的播放
  按钮」）。离线（`online_provider` 为 `None`）**不发请求**，只用缓存。
  **`sources()`（`PlaybackInfo`）只对可播条目发**（电影 / 单集）：剧集 / 季的片源挂在
  单集上，Emby 对它们的 `PlaybackInfo` 回 HTTP 500（`client.rs` 只把 400 / 404 当“容器
  条目，空结果”），发了也只会失败（幂等 GET 还会按 5xx 重试最多 3 次），白等几百毫秒
  还留一条 warn。
  写缓存时**只有“请求成功且没有缺失集被丢弃”才算完整列表**（才允许删旧子项）：
  集请求失败时一条不删、有 `LocationType=Virtual` 被丢弃时也只写不删（NAS 掉线会
  让整季变 `Virtual`，按完整列表清理会清空缓存）。详情缓存读失败时清空
  `state.series`，不留上一部剧集的季 / 集。
- 拉取失败**不弹错误卡**：季 / 集为空即可，只写一条 warn（60 秒节流）。
- 切季 `Shell::load_season(series, season)`（入口是选集面板的季选择器）：离线时只重排
  缓存，在线时 `children(季)` 写回再重建。结果落地时按
  **最近请求的季**比对（`accept_season`）：连续点季 1、季 2 时，季 1 晚到的结果不会把
  `selected` 改回去。
- 缺失集（服务端 `LocationType == "Virtual"`，没抓到文件）在 provider 层就被丢弃：
  不显示、不写缓存。
- 调试通道 `view` 的 `detail.seasons` / `detail.selected_season` /
  `detail.episodes_count` 读的是 `SeriesEpisodes`（季号 + 每季集数），`detail.episodes`
  读的是面板实际渲染的集（id / 集号 / 进度），`detail.play_source` 是 hero 目标的来源
  （`next_up` / `local`），见 `docs/debugging.md`。

### 刮削署名与纠错按钮（S3b）

客户端刮削（`docs/architecture.md` 的刮削章节）在详情页只暴露两块界面，都在简介区域之后、
按钮行末尾：

- **署名文字**：`DetailView.credit_lines`（`Vec<CreditLink>`：`text` + `url`）→
  `DetailData.credit-lines`（`[CreditLineData]`），逐行渲染成 `Theme.font-12` +
  `Theme.text-muted` 的小字。内容来自 `nova-app` 的 `scrape::Overlay::credits`，
  **只给实际展示的刮削字段署名**（服务端有简介 / 海报时那几行不出现）；显示了 TMDB
  来源的字段时最后一行是条款要求的 notice 原文
  `This application uses TMDB and the TMDB APIs but is not endorsed, certified, or otherwise approved by TMDB.`
  （与设置页「数据来源与许可」区共用同一段文字）。渲染顺序与来源判断只有
  `Overlay::credits` 一份实现，界面不拼署名；布局跟 `overview-wrap` 同一写法：
  **整块不定宽**，每行 `width: parent.width`，左沿与简介 / 标题对齐（给内层布局定宽会被居中）；
- **带来源页的行可点击**：`url` 非空的那几行（TVmaze / 维基 / TMDB 的条目页）整行挂
  `TouchArea` 并登记成 `detail.credit.N`（`kind: "button"`，`label` 是那一行文字），
  点击只把 URL 交给上层；notice 行没有 `url`，是纯文字、不登记。这些目标**不进键盘
  焦点槽**（只能鼠标点；设置页「数据来源与许可」的链接是另一回事，它们从
  `credits_slot()` 起各占
  一个焦点槽，见上文设置页的槽表），并按前缀进 `SWEEP_NEVER_CLICK_PREFIXES`
  （会拉起浏览器）。

纠错按钮（同一个按钮行的末尾，次要按钮样式，与「我的列表」同款）：

| 条件 | 界面 |
|---|---|
| `has_scrape_data && !dismissed` | 「解除匹配」+「重新自动匹配」 |
| `dismissed` | 「恢复匹配」（= undismiss + 清行 + 重新刮） |
| 两者都不满足（包括刮削开关关着 / 这个条目没有刮削内容） | **一个按钮都不实例化** |

- 「刮削开关关着一个按钮都没有」是 `Overlay::load*` 在关闭时返回空 overlay 的直接结果：
  连 `dismissed` 都不读，所以「恢复匹配」也不会冒出来（S3 审定的 §12.1）；
- 条件不成立时整个 `Rectangle` 不实例化（`if (root.data.show-unmatch)`），不是
  `visible: false`——同 `detail.play` 的理由：不可见元素仍有宽高、仍会被命中测试与
  清单收进去；
- 「重新自动匹配」与「恢复匹配」是**同一个按钮、同一个回调、同一个目标 id**
  `detail.scrape.rematch`（两种状态互斥，文案由 `DetailData.rematch-label` 下发），
  因此只需要一个焦点槽；
- 目标 id：`detail.scrape.unmatch` / `detail.scrape.rematch`（`kind: "button"`，条件子树 →
  在 `TargetBus.register` 里自报坐标）。两者都进 `SWEEP_NEVER_CLICK`（`pages/app.rs`）：
  点下去会**写入库**（`scrape_dismissed` / `scrape_cache`）并**发第三方请求**（重新匹配 /
  恢复匹配会立即重新刮），与 `detail.episode.*` / `dialog.connect` 同类，恢复器回不去；
- 焦点槽下标**由 Rust 算**：`DetailView::unmatch_index()` / `rematch_index()` /
  `season_index()`，经 `DetailData.unmatch-index` / `rematch-index` / `season-index` 下发
  （`-1` = 那个按钮不存在），`.slint` 只比较。`focus_rows` 的行宽用
  `DetailView::hero_slot_count()`，所以 `←` / `→` 能到这两个按钮，`↓` 才进季选择器；
  `Enter` 在 `activate_detail` 里按同一组下标派发回调。动作落地重贴时焦点按
  `pages::detail::rebase_focus` 换算（规则见「详情页」的焦点模型）：按钮消失后
  hero 行变窄，焦点必须 clamp 回 hero 行，不能漂到集行上误播；
- 回调链路：`DetailPage.scrape-unmatch` / `scrape-rematch` → `AppWindow` 的
  `detail-scrape-unmatch` / `detail-scrape-rematch` → `nova-ui` 的
  `App::on_detail_scrape_unmatch` / `on_detail_scrape_rematch` → `nova-app` 的
  `Shell::unmatch_scrape` / `rematch_scrape`。**写库在后台线程**（`spawn_blocking`），
  完成后经 `UiMessage::ScrapeAction` 回 UI 线程重贴详情（持有 `State` 借用时不写库、
  不写 slint 属性，见上文「`State` 借用约定」）；**三种动作**（解除 / 重新匹配 /
  恢复匹配）落地时都先 `ImageService::forget` 当前详情的刮削图片键（`scraped_image_keys`，
  在**重贴之前**取）：重贴后这些图可能是同一个键（重新刮到同一张海报、解除后回到
  服务端图），留着「已请求」标记它们永远不会重新装载。

## 视觉规范

深色、克制、以内容为主。不用渐变堆装饰，不用霓虹发光。

**颜色**

| 名称 | 值 | 用途 |
|---|---|---|
| `bg` | `#0A0B0D` | 窗口底色 |
| `surface` | `#14161A` | 卡片、面板 |
| `surface-raised` | `#1C1F25` | 悬停/选中项 |
| `hairline` | `#2A2E36` | 1px 分隔线 |
| `text` | `#F2F4F7` | 主文字 |
| `text-muted` | `#9AA3AF` | 次要信息 |
| `text-faint` | `#6B7280` | 占位、禁用 |
| `accent` | `#E9A03C` | 进度条、焦点环、主按钮 |
| `accent-hover` | `#F5B85C` | 悬停 |
| `danger` | `#E5484D` | 错误提示 |

**间距**：4 / 8 / 12 / 16 / 24 / 32 / 48 的 8 点栅格。页面左右留白 48，区块间距 32。

**字号/字重**：12 常规（元信息）/ 14 常规（正文）/ 16 中粗（卡片标题）/ 22 中粗（区块标题）/
34 粗（页面标题）/ 48 粗（hero 标题）。字体族：`"Inter", "Noto Sans CJK SC", "PingFang SC", "DejaVu Sans"`。

**圆角**：海报 6，面板 10，胶囊 999。**海报比例** 5:7（`Theme.poster-ratio-w/h`，三档官方尺寸
150×210 / 184×257.6 / 240×336 都是 5:7）；结果网格固定 6 列（`poster_grid.slint` 的 `columns` 属性，媒体库与搜索页共用同一份几何，不随窗口宽度减少列数；窗口变窄只让列宽变窄）。

**动效**：只做 120–160ms 的 opacity/位移过渡，用于焦点移动与页面切换；不做弹簧、不做视差。

## 测试策略

1. **纯视图模型单测**：分组、排序、进度格式化、badge 判定、导航栈。
2. **无头快照测试**：用 Slint 的 testing backend（`slint::testing::init()`）渲染到内存，
   `window.take_snapshot()` 存 `target/snapshots/*.png`。这些 PNG 要能被人眼直接看，
   用来判断布局是否崩坏（不是像素级回归基线）。
3. **键盘导航测试**：testing backend 发键事件，断言焦点索引与路由变化。
4. **交互目标 / 交互扫描测试**：`interaction_targets.rs` 断言每个页面的目标清单完整
   （含 `TouchArea` 覆盖率），`interaction_sweep.rs` 点每个目标并检查"死按钮"清单
   （见 `docs/testing.md`）。

如果 testing backend 在本机跑不起来（缺字体、缺后端），必须**如实报告**并退化为"启动真实窗口 + 截图"，
不允许把"没验证"写成"通过"。

## 阶段 3 的非目标

播放、浅色主题、图片预取策略、多语言、动画系统、列表虚拟化。（设置页目前有客户端
刮削开关、TMDB API Key 与数据来源许可；客户端的刮削算法与来源细节见
`docs/architecture.md`。）

---

# 播放器交互规范（阶段 4）

对标 Infuse：起播要快、控制层要退到后面、切换音轨/字幕要即时且不打断播放。

## 状态

```
Idle → Opening（黑底 + 标题 + 转圈，超过 400ms 才显示转圈，避免闪一下）
     → Playing ⇄ Paused
     → Buffering（保留画面最后一帧 + 居中转圈，不要黑屏）
     → Ended（回到详情页，并显示"已看完"/"继续观看"已更新）
     → Failed（居中错误卡：可读原因 + 重试按钮）
```

**不许出现**：黑闪（opening 时就铺底色）、控制层盖住起播（前 1.2 秒不显示控件）、
加载中转圈闪烁（<400ms 不显示）。

## 起播与页面导航

- 起播条目由**路由**决定：`Route::Player { item_id }` 指向哪个条目就播哪个。
- 在播放页**换片**会把当前路由栈顶替换为新片的 `Player`，返回时回到**新片**的详情页。
- 播放页的 `Enter` / `Space` / 控制层播放键都是**播放 / 暂停**。播完（`SessionState::Ended`，
  界面侧判定 `player_finished(&view)` = `PlayerView::ended && !view.playing`）之后，同一个键
  就是**从头重播**：走起播路径（`play_current` → `play` → `nova-app` 的 `Player::begin`），
  会话代号递增（同一部片重播也是**新会话**，见 `PlaybackProgress::session_seq`）、旧会话
  交出 `Exit`（服务端收到 `stop` 与「已看完」），起播位置钉在 **0**——不沿用服务端 / 缓存里
  那份常常还贴在片尾的续播点。
  重播期间照旧受 `Session::reportable_position` 保护：首帧之前一条进度都不发，所以起播 / 缓冲
  不会产生 `Progress@0` 把续播点清掉。
- 正常播放时按 `Enter` **不会**重开；同一部片重开只发生在两种“看起来在播放页、其实没在放”
  的状态上，且两个键的语义不同：**播完（`Ended`）时 `Enter` = 重播**（新会话、位置 0，见上），
  **出错（`Failed`）时 `Enter` = 重试**（重跑一遍起播，不强制把位置重置成 0）。`ended` 由
  `SessionState::Ended` 直传，不靠「位置 ≥ 时长」猜：时长未知时位置永远推不到头，续播点
  贴片尾时位置又会一开始就 ≥ 时长。
- **“停在片尾”也算播完**：拖 / 跳到 100%、或 `→` 连按到片尾时，`Session::seek`
  只把位置 clamp 到时长，状态可能停在 `Paused`（mpv 的 `eof-reached` 本来就是 `true`，不
  产生第二次 `Ended`）。这类“钉在时长上的暂停”按播完处理（`Player::at_end_of_media`），
  按播放 / `Enter` 仍是**从头重播**——否则只是“从片尾恢复”，一秒后又结束（用户看到的是
  “按了没从头播”）。判定有三条，任一条成立就算播完：
  1. 会话是 `Ended`；
  2. 会话是 `Paused` 且**位置距 `duration` 不超过一帧（40ms）**。容差只留一帧：放宽到
     几百毫秒会把“片尾前 200ms 暂停”误判成播完（按播放会从头重播），短素材在开头
     暂停也会被误判。真机读数（`position_ms=6002078` vs 时长 6002079）在这个
     容差下仍然算片尾。`duration` 未知时这一条不成立。
  3. 会话是 `Paused` 且**引擎自己已经到 EOF**（mpv 的 `eof-reached`，通过
     `MpvEngine::eof_reached` → `Host` → `Player::engine_at_eof` 透上来）。这条是**不看
     元数据时长**的兜底：服务端给的 `runtime` 可能比真实文件长（差几十毫秒到几秒），
     这时位置永远贴不到 `duration`，mpv 又不会再补发 `Ended`——只靠容差就会把“停在
     真实 EOF 的暂停态”当成没播完，按播放什么都不发生。
     这条还要求**位置仍在片尾附近**：引擎在 `eof-reached` 翻成 `true` 时记下当时的
     `time-pos`（`MpvEngine::eof_position`），`position + 40ms >= eof_position` 才算
     片尾。用户从片尾拖回中段后，mpv 的 `eof-reached=false` 可能晚好几秒才到（网络流
     尤甚），只看 `eof-reached` 会把这时的暂停当“播完”，按播放从 0 重播、吞掉刚做的
     seek。**引擎没记下那个位置（`eof_position` 为 `None`）时按位置比例兜底**：
     worker 在 `time-pos` 缺失（换片 / 刚 `file-loaded`）时会实时补读一次，正常情况
     下 `eof_position` 不会缺；真读不到时宿主要求位置不早于时长的 90%
     （`ENGINE_EOF_MIN_RATIO`）才认作片尾，`duration` 未知或为 0 就是“不知道”，
     一律不认作片尾。90% 两边都要：只按一帧容差贴 `duration` 时，元数据偏长的片子
     停在真实 EOF 也永远贴不上（按播放没反应）；不看位置则会把中途暂停当成播完，
     把 277s 的位置重播成 0。代价是很短的素材（十几秒）在中段暂停也会被判成片尾。
     宿主借用中（同一拍里重入）读不到引擎状态同样当作“不知道”。
     拖动 / 跳转（`Command::Seek`）**不清理**引擎侧的 `eof` / `eof_position`：mpv 在片尾之后 `eof-reached` 一直是 `true`，seek 到时长不会让它翻转、也就
     不会再发属性通知，一旦清掉就再也补不回来——两种拖动全靠位置守卫区分：拖回中段
     时 `position + 40ms >= eof_position` 不成立（继续播），拖到 100% 时位置约等于
     `eof_position`（算片尾，按播放从头重播）。所以这条兜底既覆盖“元数据时长偏长、
     停在真实 EOF 的暂停态”，也覆盖“拖到 100%”（元数据时长偏长时 `time-pos` 会回到
     真实片尾，第二条同样命中不了）。换片时 `file-loaded` 之前收到的 `eof-reached`
     观察属于上一部片子，一律丢弃；`file-loaded` 之后 worker 会实时读一次
     `eof-reached` 作为初值（极短文件的事件顺序可能颠倒），过期的观察既不会再报一次
     `Ended`、也不会写回引擎侧的 `eof`。**轮询兜底**：实时采样（`poll_properties`：
     250ms 定时一拍，另加 `FileLoaded` 与 `PlaybackRestart` 各一次）会读一次
     `eof-reached`：`false` 直接落地（属性通知丢失时清掉 `stale_eof`），`true` 只在同一拍
     实时读到的 `time-pos` 贴着 `duration`（`time_pos + 40ms >= duration`）时才落地——
     `keep-open` 下片尾没有 `end-file`，这是属性通知丢失时唯一还能补 `Ended` 的路
     （细节与两条不误报的保证见下面「播完之后」的第 3 条）。
  这一条在宿主侧判断，**不依赖界面视图**：`view.player` 是节流推送的，控制层隐藏 /
  那一拍刚好没推时，靠界面的 `player_finished` 判断会漏掉。
- 错误卡（`PlayerView::error` 非空）上的 `Enter` / `Space` / 控制层播放键 = 卡上的「重试」，
  与点击按钮同一条路径（`player_retry` → `Player::retry`）。起播（含取直链）失败时
  `request` / `pending` / `target` 已被清空，`retry` 靠最后一次起播目标的快照
  （`Player::last_start`：条目 + 版本）重跑一遍 `begin`（偏好传 `None`，与重播一样读
  数据库里的当前值）——没有快照时只能静默返回，表现就是“点了没反应”。这条重开
  **保留当前位置**：起播位置用当前会话已经播到的位置（`Session::reportable_position`），
  不从存储里重算续播点（否则本次已经播过的一段会被丢掉，位置跳回上次退出时服务端
  记的值）；本次打开还没出过画面（没有可信位置）时沿用原规则。两条夹取与存储续播点
  一致：**已停在片尾（`Player::at_end_of_media`）时明确从头重播**
  （`StartResume::FromStart`；不依赖 `begin` 的重播启发式，那条要求 `target` /
  `pending` 还指向同一条目，而错误卡形态下它们已经清空），**离片尾太近时也从头**
  （`nova_playback::clamp_near_end`：剩余时长不大于 `finished_threshold` → 0，
  与 `resume_position_for_item` 同一条规则）。
  起播位置的决定会打一条 `info!`（`item` / `resume_at_ms` / `reason` = `stored` /
  `current` / `replay-from-start`，不记直链与令牌），排查“按了播放却从头开始”先看它。
- 续播判定在 `nova_playback::resume::resume_position`（纯函数）：续播点为空、或
  `resume_position < resume_min_position`（太靠前）、或剩余时长不大于 `finished_threshold`
  （已看完）时从头播，否则从续播点起播。**`played` 不参与判定**：
  服务端会把看完的片重新标成未看完，也会给 `Played = true` 的条目保留中段的续播点。
  按钮文案同样读它的结果（`resume_label`：`"播放"` / `"从 12:34 继续"`）。
  调试通道的 `view.detail` 与播放页的进度条也读同一份结果：有有效续播点就从那里起播，
  否则才按 `played` 显示「已看完」/「未看」（偏好同样读本地库）。
- 音量与静音在**本次运行内**跨会话保留（退出播放页只复位标题/进度/时长/轨道/倍速）。

**播完之后（`Ended`）**：位置固定为时长、界面显示「已看完」，三个入口的行为与 Netflix 一致：

> 前提：引擎给 mpv 设了 `keep-open=yes` / `idle=yes`（`crates/nova-playback-mpv/src/options.rs`
> 的默认选项），播完停最后一帧而不是销毁媒体。用户用额外 mpv options（`NOVA_MPV_OPTIONS`）
> 把 `keep-open` 改成 `no` 时，播完后的拖动行为**不保证**：媒体已卸载，seek 可能没反应，
> 也不会再产生第二次 `Ended`。

1. 控制层播放键 / `Enter` / `Space` = 从头重播（新会话、位置 0，见上）。生产路径由
   `Player::replay`（走 `begin`：递增会话代号、重取直链）处理；`Session::play` /
   `toggle_pause` 的 `Ended` 分支（位置回 0、状态转回 `Playing`）只是状态机的**一致性**
   保障，app 路径到不了那里，不要把它当成起播路径改；
2. 拖动进度条、`←` / `→`（含 `Shift` 的 ±60s）= 跳到目标位置并**继续播放**：
   `Session::seek` 在 `Ended` 下也生效（位置立刻生效、状态转回 `Playing`），并按
   `ProgressTrigger::Seek` 上报一次进度。引擎这时还停在 EOF（mpv `keep-open`），
   所以宿主在 seek 之后要补一次 `play`，否则进度条动了、画面仍是最后一帧；
3. 同一个 session 继续播到片尾会**再报一次** `Ended`，不会卡在「播放中」：worker 的
   `Command::Seek` 分支**无条件**清掉「已报过 Ended」的标记，同时**置位**旧观察标记
   `stale_eof`（`worker::EndedGuard::after_seek`：`stale_eof |= reported`，**累积**而不是覆盖），
   不依赖 mpv 的具体时序（实测 mpv 0.42 + `keep-open=yes`：片尾**只有** `eof-reached=true`
   属性、没有 `end-file` 事件；seek 之后才送 `eof-reached=false` + `playback-restart`）。
   只靠 `eof-reached` 回到 `false` 来清不够：第二次播完就可能不产生 `Ended`。
   同一个 `Command::Seek` **不清理**共享的 `eof` / `eof_position`：mpv 到片尾后
   `eof-reached` 一直是 `true`，seek 到时长不会让它翻转、也就不会再发属性通知，清了就再也
   补不回来。“拖回中段”交给位置守卫（`position + 40ms >= eof_position` 不成立就不算片尾），
   “拖到 100%”反而靠它（位置约等于记下的片尾 → 仍算片尾，按播放从头重播）。
   过期的 `eof-reached=true` 只有在 `EndedGuard` 过滤**通过之后**才写共享状态
   ：写在前面会把 `eof` 写回 `true`，而 `time-pos` 未知时 `eof_position`
   是 `None`，位置守卫只能按“位置 ≥ 时长 90%”粗判（worker 会先实时补读一次，
   补读不到才落到这条），刚拖走的位置又被当成片尾。
   换片时新文件 `file-loaded` 之前收到的 `eof-reached` 观察一律丢弃
   （`worker::apply_eof_observation` 的 `loaded`）：否则旧文件迟到的 `eof-reached=true`
   会把新会话写回“已到片尾”；`file-loaded` 之后 worker 还会实时读一次 `eof-reached`
   作为初始值（极短文件的事件顺序可能颠倒，真实的 EOF 否则会被丢掉）。
   同时 seek 还要把“seek 之前产生、seek 之后才被处理到”的 `eof-reached=true` 标成旧观察
   （`EndedGuard::stale_eof`）：主循环**先处理命令再处理事件**，不吞掉它就会在清标记之后
   立刻误报第二次 `Ended`——界面把状态钉成 `Ended`、位置钉到时长（显示「已看完」），
   引擎其实还在播，这时按 `Enter` 会从 0 重播，位置就丢了。旧观察在**确认 seek 已生效**、
   或者**这是一次新片尾**时才失效：`playback-restart` 时读到的 `eof-reached` 已经翻成
   `false`（`EndedGuard::on_playback_restart(Some(false))`，读不到属性按“还不知道”处理）、
   `eof-reached=false`（含下面轮询兜底读到的 `false`）、新的 `end-file`。`playback-restart` **本身**不是无条件证据：
   `keep-open` 下它与 `eof-reached=false` 的先后由 mpv 决定，restart 之后仍可能排着一条
   seek 之前产生的 `eof-reached=true`，不能在这里无条件清 `stale_eof`：那会把它当成
   新片尾误报第二次 `Ended`（理论风险，事件乱序）。
   **轮询兜底**（`worker::apply_polled_eof`）：上面这些清除路径全靠 mpv 把
   `eof-reached=false`（或新的 `end-file`）送出来。一旦那条属性通知丢失（理论上可能，
   没法在真机上稳定复现），`stale_eof` 就永远为真，之后真的播到片尾时 `Ended` 会被当成
   旧观察吞掉，界面停在「播放中」。所以 `poll_properties` 也实时读一次
   `eof-reached`：它除了 250ms 定时一拍，还会被 `FileLoaded` 与 `PlaybackRestart`
   调用。轮询的两种读数：
   - `false`：直接落地（清掉 `stale_eof` / `reported`，同 `apply_eof_observation`
     的 `false` 路径）；
   - `true`：**带位置守卫**才落地。轮询在**同一拍**把 `time-pos` 与 `duration` 一起
     实时读出来（不读上一拍的 `last_time_pos`），只有 `time_pos + 40ms >= duration`
     时才当成片尾：于是 `eof_position` 写的是这一拍的位置，不是 seek 之前的旧位置；
     「拖回中段」时位置离 `duration` 很远，不会误报；暂停在片尾前 1 秒同样不报。
     读不到 `time-pos` / `duration`（含 `duration` 未知或 0）时什么都不做。
   这条是 `keep-open` 下片尾**唯一**还能补 `Ended` 的兜底：片尾没有 `end-file` 事件，
   mpv 一旦漏发 `eof-reached=true` 的属性通知，就只有轮询看得见（真机上 matroska
   定时送，所以这个场景复现不了，由 `worker::tests::polled_eof_*` 锁住）。
   `FileLoaded` 里的顺序仍然是「播种 `time-pos` → `handle_eof` → `poll_properties`」
   （`worker::handle_file_loaded_eof`）：先用播种好的位置落地这一次读数，再让轮询看同一个
   读数，极短文件的 `eof_position` 才不会是 `None`。读不到属性（三态里的 `None`）时
   轮询什么都不做——不能拿一份未知读数当成 `false` 去清标记。
   注意：暂停状态下 seek 到 100% 时 mpv **不会**把 `eof-reached` 翻成 `true`（实测），
   所以这种情况没有 `Ended`；“停在片尾”由宿主按 `duration` 判（`Player::at_end_of_media`）；
   这一条与轮询无关。
   用**累积**是因为片尾后可能连着拖两次：第二次拖时 `reported` 已经是 `false`，覆盖赋值会把
   第一次设下的“吞掉旧观察”清掉，队列里更早的 `eof-reached=true` 又被当成新片尾误报。
   已经停在 `Ended` 时重复收到的 `Ended` 也不补报一条 `Pause` 进度（`Player::pump_events`）。
   这几条路径都有单测（`worker::tests::seek_after_end_*` / `stale_eof_*` /
   `two_seeks_after_end_*` / `restart_while_eof_is_still_reached_*` /
   `restart_after_eof_is_cleared_*` /
   `seek_keeps_the_shared_eof_so_the_position_guard_still_works` /
   `stale_eof_observation_does_not_rewrite_the_shared_state` /
   `polled_eof_false_clears_the_stale_flag_so_the_next_end_reports` /
   `polled_eof_true_at_the_end_reports_the_missed_end` /
   `polled_eof_true_away_from_the_end_does_not_report` /
   `polled_eof_true_paused_one_second_before_the_end_does_not_report` /
   `polled_eof_true_without_a_position_reading_does_nothing` /
   `file_loaded_order_keeps_the_eof_position` /
   `polled_eof_read_failure_keeps_the_stale_flag` /
   `late_eof_observation_from_the_previous_file_does_not_mark_the_new_one` /
   `player::tests::duplicate_ended_does_not_report_again` /
   `player::tests::pressing_play_after_seeking_out_of_the_end_continues_from_the_seek` /
   `player::tests::seeking_to_the_metadata_duration_after_the_real_end_replays_from_the_start`）。

**已知限制（推测，未验证）**：播完后**直接拖到 100%（`duration`）** 时，`Session::seek`
把位置 clamp 到时长、状态转回 `Playing`，界面靠引擎再报一次 `Ended` 才会回到「已看完」。
但 mpv 这时可能只送 `playback-restart`，`eof-reached` 本来就是 `true`、seek 到时长也不会
变成 `false`，于是没有新的 `eof-reached` 变化，也就没有第二次 `Ended`——`ended` 停在 `false`，
位置钉在片尾。界面**不会**因此误判成“还在播”：进度条位置的“播完”由宿主按
`Player::at_end_of_media` 兜底（位置贴到时长、或引擎已经到 EOF 且位置仍在那个片尾附近就算播完，
播完按钮语义不变），但
`view.player.ended` 仍是引擎口径的 `false`，体检时不要拿它当“没播完”的证据。
（未验证的是 mpv 的 `eof-reached` 属性日志，不是界面行为。）

**时长精度**：`Session.duration` 只在起播时由元数据（`source.runtime` /
`item.runtime`）定一次，起播后不由引擎更新，而 mpv 的真实时长与元数据可能相差几十毫秒到
几秒。所以“停在片尾”的判定不能只靠 40ms 容差，必须叠加引擎自己的 `eof-reached`（见上）；
而 `eof-reached` 只在“位置还贴着片尾”时才算数（引擎记下的 `eof_position`），否则用户拖回中段后、
`eof-reached=false` 还没到的这段时间会被误判成播完。

## 控制层

自动隐藏：3 秒无输入隐藏（鼠标不动也算），任何键/移动立即显示。隐藏时只留光标隐藏，画面不动。

**3 秒是墙钟时间，不是“Timer 触发 12 次”**：`player_overlay.slint` 的 `Timer`
（250ms）只表示“该看一眼了”，Slint 的重复 Timer 用 `now() + interval` 排下一拍、
**不补发漏掉的触发**。所以绑层用 `pages::player::PlayerTickClock` 把触发时刻
（`Instant`）换算成真实增量再喂给 `PlayerView::tick(delta)`：事件循环慢成 700ms/拍时，
累计 3.5s 就隐藏，而不是旧实现（每拍固定 250ms）的 12 拍 / 8.4s。同一份增量也推进
`VOLUME_HINT_DURATION`（音量数字短时显示）。首拍（或刚离开再回来）没有“上一次”可比，
回退到 `TICK_INTERVAL`；单拍增量封顶 1s，避免主线程挂起很久之后一拍就把 `idle`
推过 3s；离开播放页（`player_exit`）显式清掉“上一次”，`Timer` 停跑的空档不算计时。
单测：`pages::player::tests::slow_700ms_tick_loop_hides_controls_after_three_seconds_of_wall_clock`
（同时钉住旧口径要 12 拍）、`first_tick_falls_back_to_the_timer_interval`、
`oversized_gap_is_clamped_to_one_second`、`reentering_the_player_page_does_not_hide_instantly`。

片尾（`ended`）/ 暂停 / 缓冲 / 错误卡 / 菜单展开时 `can_auto_hide` 为假，控制层**保持可见**
（片尾停住控制层是正确 UX，不是“超时没隐藏”）。

**隐藏时调试目标会消失**：控制块隐藏后不参与布局，`targets` 里绝大多数 `player.*`
（含 `player.fullscreen`）都不在清单里，只有登记总线留下的快照（如 `player.mute`）还在。
这不是“按钮没了”：先发一次唤醒（任意键 / `hover` / `click`）再点；`↑` / `↓` 在控制层
隐藏时**只唤醒**、不改音量。`view.player.controls_visible` 能看到当前是哪一态。

**全屏切换 = 一次窗口 resize**：布局高度变了，字幕安全区要重算（`player-shell.slint` 的
`changed height` / `changed subtitle-safe-inset` → `player-subtitle-reflow`）。这条回调会
**同步**回到 `nova-app` 的 `Shell::set_player_subtitle_margin`，而它在心跳（`tick_playback`
→ `Player::tick`）里可能正被 `take_snapshot()` 驱动的布局求值触发——`self.player` 还在
借用中。所以 `Shell` 里所有播放器动作都走 `run_player_action`：借用冲突时**排队延后**，
借用放掉后（`after_player_borrow`）按顺序补跑，动作不会丢，也不允许退回 `borrow_mut()`
硬来：全屏后 1–2 秒内就会撞上 `RefCell already borrowed`。

补跑有两道闸：

- **一次最多补跑 32 个动作**（`MAX_CATCH_UP_ACTIONS`）：动作可能在执行时又入队（或触发
  reflow 再入队），没有上限时同一次 drain 会自激成死循环、卡死主线程。到上限打 warn，
  剩下的留给下一拍心跳。warn 是**节流**的（`Shell::catch_up_warned`）：同一次连续超限只打
  一条，排队排空后打一条“补跑已恢复正常”，并重新武装——否则 8ms 心跳会把日志刷满。
- **字幕安全区只保留最新值**（last-write-wins，不走 FIFO）：全屏切换时
  `apply_pending_view()` 同步触发 reflow，新 margin 会内联执行；若旧的 margin 还排在
  FIFO 里，drain 补跑会把它盖回去（字幕停在错误高度）。所以 margin 用单槽合并语义：
  借用中只覆盖槽里的最新值，内联成功就清掉旧值。其他动作仍按 FIFO 顺序补跑。

借用期间 `has_player` / `live_player_view` 用独立的“**活会话**”标志（`Shell::player_live`）
降级：它按 `Player::session_alive`（会话状态不是 `Idle`）维护，而**不是**“槽里有没有
播放器对象”。两者会分开是因为 `Esc` 退出播放页后播放器对象**留在槽里**（它带着引擎级
状态：音量 / 静音是用户偏好，本次运行内跨会话保留；下次起播直接复用），但会话已经收尾
（`Player::exit` → `Session::reset` → `Idle`）：这时 `has_player()` 返回 `false`、
`live_player_view()` 返回 `None`，不凭界面镜像报出一个已经结束的会话。

关窗 / 收尾（`Shell::stop_playback`）除了把播放器从槽里拿走，还要**丢掉残留的排队动作与
字幕安全区**（上一会话的 Play/Pause/Seek 不能落到下一个会话上）。顺序是先清队列再排 stop：
队列是先清后排的，所以 stop 自己是队首那条（旧动作不会跑到 stop 前面），而 stop 也不会
把自己清掉（反过来先排后清就会连它一起丢掉）。

布局（自下而上）：

| 区域 | 内容 |
|---|---|
| 底部（全宽，官方两层渐变：`rgba(0,0,0,.7)`×`.75` + `rgba(0,0,0,.3)`，外加一层我们自己的标题带修正层） | 第一行：标题 + 副标题（年份 / 类型）；第二行：进度条；第三行（官方底栏分组）：**左组** 播放/暂停、音量、-15s、+15s —— 弹性间距 —— **右组** 字幕、音轨、倍速、全屏 —— 最右：剩余时间 `-2:05:26` |
| 顶部（全宽，`rgba(0,0,0,.651)` → 透明，高 11.11em） | 左上返回箭头（Esc 同义） |
| 中央 | 暂停时显示大播放图标（半透明）；在**字幕安全区之上**的可用高度里垂直居中，不侵入字幕带 |

**标题带的可读性**：官方两层渐变在标题行所在的淡出段只合成到约 0.61
的不透明度，亮帧（米白画面、过曝窗户）上副标题 `#ADADAD` 对底色的对比度约 **3.7:1**
（800×600 实测，旧报告原话“几乎融入背景”）。所以在官方两层之上再加**第三层
`player-title-scrim`**（`#000000BF`，我们的修正层，不是官方值）：从标题行上沿上方
`title-scrim-rise = max(2em, 22% 视口高)` 处淡入，之后一直铺到窗口底边——上沿没有硬边，
下沿与窗口边缘重合，不会出现横带。标题带的合成不透明度因此到约 0.91，官方两层仍原样
叠在下面，副标题颜色 / 字号 / 字重都是官方值（`#ADADAD` / 1.33em）。

淡入曲线是 smoothstep（`0.75 × (3t² − 2t³)`）的五个 stop，端点斜率为 0，所以淡入起点和
标题行上沿都没有“折线”。这一层是**整窗独立图层**，不是底部渐变矩形的子项：1080p 下淡入
起点比官方渐变矩形上沿还高约 160px，当子项会被父级 `clip` 剪出一条新的硬边；三层都是
纯黑叠色（`1 − Π(1 − α)`），绘制顺序不影响合成结果，所以放在官方两层之前也一样。

淡入距离曾经是固定 2em（32px）：1080p 下只占 3% 视口高，和官方渐变自己的 ramp 叠成一段
30px 的陡坡，真机截图上（960×540 缩略图）标题带上沿在 y≈385 处是一条明显的横边、画面
下方约四分之一糊成一块近黑的横条。改成按视口高度取比例（1080p → 236px）+ smoothstep
之后，过渡区里 8 行跨度的坡度从 **2.62/255 降到 1.12/255**，过渡区高度从 6.7% 升到
21.9%（800×600 下 1.88/255、21.8%）。

这一层为什么取到 0.75 而不是更浅：真机上难读的不是“纯色白底”，而是**文字叠文字**——
片头亮白字卡 / 烧在画面里的白字幕正垫在副标题后面。合成 0.84 时白条仍有 8/255 的起伏，
灰度字压在带高频纹理的底上边缘会互相吃掉。压到 0.91 后白条与米白底的差只剩 1/255
（纹理被压平），亮度对比度实测：纯米白亮帧 **8.3:1**（取整行中位数）、带白条纹理的字卡
**7.9:1**（取最坏背景像素）。

回归放在 `nova-ui/tests/player_overlay_geometry.rs`，按 `player-title-top/bottom`
裁快照、算 sRGB 相对亮度对比度，两条都钉住这一层：

- `title_row_metadata_stays_readable_on_a_bright_frame`：纯米白亮帧，背景取整行中位数，
  要求 ≥ 4.5:1（AA）；去掉修正层即 3.7:1。
- `subtitle_stays_readable_on_a_textured_bright_frame`：亮字卡纹理帧
  （`common::bright_text_card`，米白底 + 2px 白条），背景取**整带最亮**的像素，要求
  ≥ **7:1**（AAA）：条纹越亮、字缘越容易糊，所以这里不用中位数、也不用 AA。
  最坏背景来自**无字参照帧**（同一视图 / 同一遮罩，只把副标题留空），不按亮度阈值
  “剔除字形像素”——那个阈值落在抗锯齿斜坡中间，字体 / hinting 一变就会把阈值本身
  量成背景（CI 上 1.81:1，恰好是字色亮度的一半）。`#000000BF` 时实测 23/255、
  **7.99:1**；控制层隐藏（所有遮罩都不画）时同一帧整带最亮 255，对比度只剩 2.2:1。
- `subtitle_scrim_fades_without_a_seam`：**淡入区不是一条横边**。纯中灰帧
  （`common::solid_frame(128)`）+ 空标题，逐行算中间 60% 列的平均亮度：8 行跨度的坡度
  ≤ 2.5/255，且过渡区高度在 15%–30% 视口高之间；800×600 / 1280×800 / 1920×1080
  三个尺寸都要满足。`9c13783` 上实测 2.62/255、6.7% / 9.0% / 12.0%（红）。

**中央大播放图标在字幕安全区之上**：图标不按整屏高度居中，而是取
`subtitle-safe-inset`（控制块顶边 + `player-subtitle-gap`）之上的可用高度再垂直居中。
800×600 下旧位置的下沿 344px 越过安全区顶边 333.6px（与画面底部字幕带相触），新位置
下沿 ≤ 安全区顶边。安全区为 0（控制层隐藏 / 布局未完成）时退回整屏居中。回归：
同文件的 `center_play_icon_never_reaches_into_the_subtitle_safe_area`（800×600 /
1280×720 / 1280×800 / 1600×900 四个尺寸断言两矩形不相交）。

进度条（官方 `.nfp .scrubber-container`）：已播 `#E50914` / 已缓冲 `hsla(0,0%,100%,.2)` /
轨道 `#5b5b5b`；轨道 8px，hover / 拖动变 16px；红色圆把手 36.8px 常驻、hover / 拖动放大 1.2×，
过渡 200ms `ease`；可点区高 3.3em（52.8px）。拖动时时间气泡跟随，松手才真正 seek，拖动期间画面不动。
尺寸体系见 `docs/ui-netflix-1to1.md` §11（`Theme.player-unit × 官方 em`，基数 16px 由我们选定）。

画面上**只有**播放需要的东西：返回、标题、进度条、剩余时间、播放/暂停、±15s、音量、字幕、音轨、
倍速、全屏、缓冲转圈、错误卡、菜单弹层。引擎诊断（直连/转码、hwdec、1080p60）**不上屏**——
数据仍在 `PlayerData`（`transport-mode` / `engine-line` / `hwdec-notice`），用 `--debug-socket`
的 `view` 命令读（§11.7 有逐元素对照）。

**控件语言统一**（官方底栏）：控制行里所有按钮都是**透明底、无描边、白色图标/文字**，
hover 只有 `rgba(255,255,255,.1)` 的极淡高亮（`Theme.player-control-hover`），
只有"菜单已打开"的按钮才出现 3px 白边框（官方 `:focus` 环）。
hero 上那种深色圆钮（`rgba(22,22,22,.7)` + 描边）**不用于播放器控制条**。

**音量**：喇叭图标（点击 = 静音 / 取消），鼠标悬停时向右展开一段水平滑杆
（轨道 `#5b5b5b`、已填充 `#e50914`、红色圆手柄 `1em`、hover ×1.2，与进度条同一套 token），
按下 / 拖动直接设到百分比（`volume-set` 回调）。滑杆总宽 6em 是我们自定的（官方没给总宽，
且官方 CSS 里那是个垂直 popup）。短时音量数字已从界面移除（官方没有数字），数据仍留在 `PlayerData`。

音量与静音属于用户偏好，**在同一次运行内跨播放会话保留**（退出播放页只复位标题 / 进度 /
时长 / 轨道 / 倍速），**重启后恢复默认**（未做持久化；要改的话得先决定写进
`UserPreferences` 还是本地状态）。

## 快捷键（客厅遥控与键盘都要能操作）

| 键 | 行为 |
|---|---|
| `Space` / `K` | 播放 / 暂停（播完后是**从头重播**，出错时是错误卡上的**重试**，`Enter` 同义） |
| `←` / `→` | -15s / +15s（与 Infuse 一致） |
| `Shift+←` / `Shift+→` | -60s / +60s |
| `↑` / `↓` | 音量 ±5%（控制层**隐藏时**第一下只唤醒、不改音量：这两个键同时是唤醒键） |
| `M` | 静音 |
| `A` | 音轨菜单 |
| `S` | 字幕菜单（含"关闭"、延迟 ±0.5s 与「加载外挂字幕…」） |
| `U` | 字幕菜单里的「加载外挂字幕…」（等价于点那一行：弹系统文件对话框选本地字幕） |
| `F` | 全屏切换 |
| `Esc` | 菜单展开时先收菜单（再按一次才退出）；否则退出播放（回到详情页），**退出前必须提交一次进度** |

播放页没有 `Ctrl+D`：引擎诊断行已从画面移除（不留"按了没反应"的键），要看诊断走
`--debug-socket` 的 `view`。

## 音轨 / 字幕菜单

- 列表来自引擎真实枚举，不是猜的；当前项打勾。
- 选择后**不重启播放**（引擎侧切轨），并立刻写回用户偏好（下次自动选同一条）。
- 字幕菜单额外提供：关闭、延迟 -0.5s/+0.5s、**加载外挂字幕…**；这三类动作行字号更小（12px）、
  行高更矮、与轨道列表之间有一条分隔线，层级低于轨道列表。
- 「加载外挂字幕…」的选取入口见下一节；失败时菜单末尾（动作行下方）会多一行短提示
  （`Theme.warning`，12px，计入菜单高度——菜单贴底，所以整块向上长一行）。
- 服务端外挂字幕（`PlaybackInfo` 里 `is_external` 且带 `DeliveryUrl` 的字幕轨）单独追加在
  内嵌字幕之后，标签带「外挂」、详情带「服务端外挂」。它的菜单编号是
  `SERVER_SUBTITLE_MENU_BASE + 服务端流序号`，**不是** mpv 的 `sid`；选中后先经 provider
  取回字节并落成 `0600` 临时文件，再把**本地路径**交给 mpv。取回失败时菜单恢复点击前的
  选择，旧外挂文件不被删；成功后才替换临时目录。
- 图形字幕（PGS）标明"引擎渲染，样式不可改"，避免用户以为能调字体。
- 控制层可见时字幕上移让开按钮行（mpv `sub-pos`）。**已知限制（不处理）**：ASS 里用 `\pos` 等
  写死位置的排版/特效事件不受 `sub-pos` 影响，可能与控制层短暂重叠，控制层自动隐藏后即消失；
  强制 `sub-ass-override` 会抹掉这类字幕的样式与定位，代价不可接受。

  这条限制在引擎侧有实测记录（`nova-playback-mpv` 的 `worker.rs`，`apply_subtitle_margin`
  的文档注释）：`sub-margin-y` 只对**无样式**文本字幕生效，`sub-margin-y-offset` 同一条路径，
  `sub-ass-force-margins` 只管黑边里的那一种情况；ASS 字幕（含 `\pos` 事件）只有 `sub-pos`
  能抬动，而且只动**底部对齐**的事件（顶部 / 居中的事件不动，所以不会把特效字幕弄乱）。
  Nova 的推送链路本身是通的：控制层布局 / 窗口高度变化 → `player-subtitle-reflow` →
  `subtitle-safe-inset` → `sub-pos`；控制层隐藏时归零。所以「控制层可见但用 `\pos` 的
  字幕没让开」不是 UI 没推，而是 mpv 不提供改这类事件位置的能力。

### 外挂字幕（本地文件）

「加载外挂字幕…」是字幕菜单最后一行，也可以直接按 `U`（遥控走同一套键位映射）。

- **用系统文件对话框**，按平台：
  - Linux：XDG FileChooser portal（`org.freedesktop.portal.FileChooser.OpenFile`），经 `zbus`
    连**会话总线**——与 `i-slint-backend-winit` 用的是同一个 zbus 5，所以没有新增下载、
    没有新的 unsafe。不自建文件浏览器、也不用 GTK/Qt 私有 API：Wayland / 沙箱里都是同一个
    入口。`parent_window` 传空串（我们还没有 xdg-foreign 导出的窗口句柄），所以对话框
    **不跟主窗口模态**——这是已知限制。
  - macOS：`/usr/bin/osascript` 的 `choose file`（标准 Cocoa 打开面板）；取消时 AppleScript
    的 `-128` 被吞掉并映射成「取消」。
  - Windows：Windows PowerShell 5.1 的 `System.Windows.Forms.OpenFileDialog`
    （`-NoProfile -NonInteractive -STA`，`CREATE_NO_WINDOW` 不弹控制台，输出编码固定 UTF-8）。
  两条原生路径都不新增 crate / `unsafe`，在 `spawn_blocking` 里等用户，不阻塞 UI；脚本是
  常量，选中的路径不参与脚本拼接。**未真机验收**（见 `docs/testing.md` 的平台说明）。
- **异步，不阻塞 UI**：`nova-app` 起一个后台任务等回执（`spawn_subtitle_picker` →
  `player::subtitle_file::choose_subtitle_file`），界面照常响应；回执经
  `Message::SubtitleFilePicked { generation, outcome }` 回到主线程。
- **只接受本地字幕**：对话框过滤器（Linux portal；Windows 的 `Filter`；macOS 的 `choose file`
  不过滤）之外，三条路径都会再校验一次白名单后缀
  （`srt/ass/ssa/vtt/sub/smi/sami/ttml/dfxp/sup`，大小写不敏感）：Linux 只认
  `file://`（`localhost` 视为本机）或裸绝对路径，`http(s)://`、`ftp://`、相对路径一律当失败；
  macOS / Windows 只认绝对路径。**不会把任何 URL 交给网络**：路径只用于本机 `sub-add`。
  落到 `Player::select_subtitle_external` 之前还有一道 `is_absolute()` 检查，带 scheme 的
  地址即使从别处塞进来也只会得到「字幕文件不存在或无法读取」。
- **只认门户本人发的回执**：请求对象路径是公开可推算的（`…/request/<我们的唯一名>/<令牌>`），
  任何连上会话总线的进程都能往那个路径上发一条 `Response(0, {uris:[file:///…]})`，替用户
  "选"一个它自己造的文件。所以匹配规则里有 `sender`——取 `org.freedesktop.portal.Desktop`
  的**唯一名**（`GetNameOwner`），别的发送者发来的回执在 zbus 侧就被丢掉。拿不到唯一名
  （门户起不来）时连订阅都不会发生。
- **门户没在跑就先激活（`GetNameOwner` 不触发激活）**：桌面的常态是 `.service` 文件在、
  `xdg-desktop-portal` 进程还没起（第一次有人要文件对话框时才拉起）。`GetNameOwner` 对这种
  状态只回 `NameHasNoOwner`，把它当"没装门户"会误报不可用——所以要按标准动作
  `org.freedesktop.DBus.StartServiceByName`（`flags = 0`：已在跑不算错）先激活，再读唯一名
  （`wait_for_owner` 最多 2s 兜底；激活调用本身 20s 上限，起不来不会把选择挂住）。
  真的没装（`servicedir` 里没有 `.service`）回 `ServiceUnknown`，`.service` 有但 `Exec` 起不来
  回 `Spawn.*`：两种都归到「无法打开文件选择对话框」，日志只记静态类别。
- **接现有引擎链路**：选中 → `SubtitleSelection::External { path }` → 引擎 `sub-add` + `select`，
  轨道列表仍由引擎的 `TracksChanged` 回来，外挂轨在菜单里标「外挂文件」并打勾
  （`view.rs` 的 `external_subtitle_index`：`is_external` 里 index 最大的那条）。
  **不伪造选中、不写偏好、不落库**：外挂文件是一次性的。
- **取消无副作用**：轨道、提示、偏好都不动。
- **失败只有一句短文案**（菜单末尾一行 `Theme.warning`，见上）：`无法打开文件选择对话框`
  （没有 portal / 没有会话总线）、
  `选中的文件不是字幕文件`、`字幕文件不存在或无法读取`、`文件选择没有返回文件`。
  文案**不含路径**：不记用户文件名、不进日志。
- **晚到回执不污染新会话**：每次发起递增代号（`subtitle_pick_seq`），回执过三道门——
  没有在飞请求 / 已被新一次选择取代 / `session_seq` 变了或会话已结束——命中任一条整条丢弃。
- **真机前提**：会话总线 + `xdg-desktop-portal` 与至少一个后端（`-gtk` / `-kde`）。发行版把
  二进制装在 `/usr/lib/xdg-desktop-portal` / `/usr/lib64/…`、把
  `org.freedesktop.portal.Desktop.service` 装在 `/usr/share/dbus-1/services/`——**是否安装不看
  `PATH`**（门户通常是总线激活的，路径里根本没有它）。缺了给第一条提示，不崩。
  `Player::pick_subtitle_file` 在测试构建里用 `cfg!(test)` 短路，
  **不会弹真对话框**（会挂住无头用例、也会打扰开发机桌面）；D-Bus 那一层的时序与作恶场景
  用「私有 `dbus-daemon` + 桩门户」的用例钉住，真实门户的交互仍靠真机体检，见
  `docs/testing.md` 的「外挂字幕的文件选择」。

#### 范围：本地文件与服务端外挂字幕轨

这两件事来源不同，但**最终都必须落成本地路径**再交给引擎（引擎层不联网）：

| | 本地文件 | 服务端 `External` 字幕轨 |
|---|---|---|
| 来源 | 用户在系统对话框里挑的本地文件 | 服务端 `MediaStream { is_external: true, url: Some(DeliveryUrl) }`（`nova-provider/src/mapping.rs` 把 `IsExternal` / `DeliveryUrl` 映射进来） |
| 用户动作 | 字幕菜单「加载外挂字幕…」/`U` | 字幕菜单里「服务端外挂」那一行 |
| 网络 | 没有 | provider 用同源、只走认证头、不跟随重定向、10 MiB 有界的客户端取回字节 |
| 传给引擎的 | **本地绝对路径** | 先落成私有目录 / 临时文件（Unix `0700` / `0600`；Windows 依赖用户临时目录 ACL），再传**本地路径** |
| 菜单编号 / 打勾 | 引擎 `sub-add` 后的本地 `is_external` 轨按 mpv `sid` 打勾 | `SERVER_SUBTITLE_MENU_BASE + 服务端流序号`，按 `selected_server_subtitle` 打勾 |
| 生命周期 | 用户挑的文件由用户负责，会话内不复制 | 临时文件随选择 / 会话结束 / 退出 / 切服删除；失败保留旧文件并回滚选择 |

**两套外挂不能互相冒充**：服务端轨选中时，引擎里那条本地外挂只是它的临时文件载体，
`Player::view` 会隐藏该引擎轨并只给服务端菜单行打勾；本地文件选中时没有
`selected_server_subtitle`，引擎外挂轨照常显示并打勾。本地文件入口和服务端轨互相切换时，
会先取消对方在飞请求 / 清掉对方的临时文件；本地文件选择回执与服务端取回结果都不会落到
已切换的会话上。

**绝不把服务器令牌附到不可信的字幕地址上**：引擎的旧 `http://` 下载分支会把播放请求的
header（含服务器令牌）写进对字幕地址的请求，所以现在引擎层不再接受任何带 scheme 的地址；
服务端轨由 `player::server_subtitle` 经 provider 取回，provider 在发请求前做同源 / 协议 /
userinfo 校验，认证只走请求头。跨源 `DeliveryUrl` 是拒绝，不是代理。

## 进度与"继续观看"

- 会话身份是 `(会话代号 + 条目 + 资源)`：`PlaybackProgress::session_seq` 由 player 每次起播
  （`begin`）递增，所以同一部片**重播也是新会话**；`0` 表示"不知道"（缺会话代号字段的
  待发文件、测试构造的进度），sink 不会为它补发 `Started`。
- 服务端的 `PlaySessionId` 绑在**会话**上，不是绑在条目上：`PlaybackInfo` 每取一次都会给一个
  新标识。player 在起播前那次刷新成功的那一刻就把它记进**本会话**
  （`Player::play_session_id`），`build_progress_at` 写进每条 `PlaybackProgress::play_session_id`，
  上报时原样带回。标识与资源出自**同一个响应**（`MediaProvider::sources_with_session` 返回
  `PlaybackSources`）：不能「先 `sources()`、再查 `latest_play_session_id()`」——两次调用
  之间能插进一次详情页刷新，本会话就会拿到那次刷新的标识。既不能等到发送时按条目查“最近一次”
  （同一部片重播时，新会话的 `PlaybackInfo` 会在旧会话异步发出的 `Exit`/`stop` 之前就把条目上的
  记录覆盖掉），也不能在入队时去查：同一部片重播（或任何一次再取 `PlaybackInfo`）同样会覆盖条目上的
  记录，入队时查到的是第三个标识，`Exit` 照样关错会话。
  `sink::Progress::stamp` 只给**代号 `0` 的落盘进度**（缺会话代号字段的待发文件）兜底：它没有别的来源，
  只能退回“按条目查最近一次”（`MediaProvider::latest_play_session_id`）。本进程的会话
  （代号 `> 0`）绝不走这条路（见下一条）。provider 的上报路径**自己不查**这一份
  “最近一次”：连它也查不到时直接打一条 `warn`、不发这条上报，按不可发报错
  （`ProviderError::Unsupported`，sink 归为被拒：不重试、也不算送达）。
- 起播前那次刷新的预算分两档（`refresh_before_play`，这段是同步阻塞起播的）：
  本地缓存里**已有播放源**时用 400ms，到点退回缓存（片子照样能播，只是可能少一次
  续播点刷新）；本地**没有播放源**时等 10s。后者是真机上剧集单集第一次起播的路径
  （从没打开过详情，本地没有这一集的 `PlaybackInfo`）：400ms 一到退回空缓存就会报
  「这个条目没有可播放的版本」，而重试时后台补取已经把缓存填上，看起来“重试就好了”。
  本地无源而服务器 10s 也没回应时直接报错，文案区分「服务器没有响应（稍后重试）」与
  「服务器说这个条目没有可播放的版本」（后者重试无意义）。
  超时 / 失败时**不猜标识**。
  条目上的“最近一次”属于上一次 `PlaybackInfo`，服务端还认不认它没有任何已验证的依据，
  所以不用它上报。**服务端在 `PlaybackInfo` 里本来就没给标识**（字段为空）也是同一
  条路：两种情形都置 `Player::awaiting_session_id`，player 永远不会把
  `play_session_id = None` 交给 provider 的上报路径。
  随后在后台按退避重试取新标识（`Player::spawn_session_id_refresh` /
  `Player::service_session_id_refresh`）：**5s → 15s → 45s → 之后每 5 分钟一次**
  （常量 `SESSION_ID_RETRY_STEPS` / `SESSION_ID_RETRY_INTERVAL`），每次失败记一条
  debug，直到拿到标识或会话结束（`Exit` / 换片把 `id_refresh` 与
  `awaiting_session_id` 清掉，晚到的结果没人接收；结束之后不发请求）。
  请求量级：起播后 65 秒内 3 次，之后每小时 12 次——一场 2 小时的片子约 26 次
  `PlaybackInfo`。
  **暂停期间不发补取请求**（用户没在看、位置也不会变）：暂停超过
  `SESSION_ID_RETRY_PAUSE_LIMIT`（10 分钟）就丢掉排期（停止补取），恢复播放时从
  第一步（`steps[0]` = 5s）重新开始退避，不立刻打服务端。
  在标识到达之前（`awaiting_session_id`）实时进度一条都不发（没有标识的上报服务端会当
  成“无媒体信息的会话”丢掉，Jellyfin 实测）。最终有三种结果：
  1. **播放中补到标识**：正常上报（首报带新标识），退出时正常发 `Stopped`，回拉照常；
  2. **退出时才补到**（退出后台流程最后再取一次 `PlaybackInfo`，见上一节）：只发
     `Stopped`（带本次位置），不回补别的实时进度，结果 `Sent`，回拉照常；
  3. **一直没补到**：不上报任何东西（`ExitOutcome::NotReported`），也**不回拉**；
     本次位置写进本地缓存（没看完只回填续播点；看到片尾则同时 `played` /
     `played_percentage = 100`、续播点清零），本次运行里的续播点是对的，界面照常
     重建（`PlaybackSettled`）。已知限制：这个本地值只在下一次同步之前有效（整库同步
     会用服务端的 `resume_ms` / payload 覆盖它，详见上一节的「已知限制」；Emby 会丢弃
     不带 `PlaySessionId` 的上报，见 `docs/roadmap.md`）。
  代价：第 3 种情形下服务端续播点不更新。取直链（`stream_target`）只按已有资源
  拼地址、不取 `PlaybackInfo`，所以补取是拿标识的唯一机会。
  这条降级路径有单测（`player::tests::startup_refresh_timeout_*` 证明本地**有**缓存
  播放源时走 400ms 超时分支且等待期间零上报、拿到新标识后才上报；
  `first_play_without_cached_sources_waits_for_a_slow_playback_info` 证明本地无源时
  会等到慢（1s）的 `PlaybackInfo` 并正常起播，不再报“没有可播放的版本”；
  `no_local_sources_with_an_empty_playback_info_reports_no_version` 锁住“服务器说
  没有版本”与“服务器没响应”两条文案不同；
  `session_id_refresh_retries_with_backoff_until_it_succeeds` 证明一次失败后会重试；
  `playback_info_without_a_session_id_never_reports_a_none_progress` 证明服务端不给
  标识时也不会上报；`session_id_result_arriving_after_exit_is_dropped` 证明退出后才
  回来的标识不会落到已结束的会话；`exit_fetches_one_more_*` /
  `exit_without_a_session_id_keeps_this_watch_in_the_local_cache` /
  `exit_without_a_session_id_marks_a_finished_watch_as_played` 证明退出时的两种结果；
  `exit_without_a_session_id_puts_this_watch_first_in_continue_watching` 证明写进本地
  的那条同时排到「继续观看」第一条；
  `paused_playback_stops_refetching_and_resuming_restarts_the_backoff` 锁住“暂停期间
  零请求、超过上限停掉排期、恢复后重新开始退避”；
  `submit_exit_without_a_session_id_returns_not_reported` 锁住兜底路径的结果是
  `NotReported`）。
- **起播前刷新成功时把 `item` + `sources` 写回缓存**（`Player::cache_refreshed` →
  `Local::cache_item_and_sources`）：**只写缓存，不碰界面模型**（`state.detail/series`、
  焦点都不动）。从首页 hero、继续观看、搜索起播的条目因此也能把播放源
  存下来（离线可重播），错误卡「重试」成功后也能自愈。
- 上报节奏：播放中每 10 秒、暂停/切轨/退出时立即、seek 后立即。player 的 8ms 心跳不直接
  每拍调 `submit`，而是先用 `Progress::tick_due`（判据来自 `ProgressReporter::next_tick_at`）
  门控：不到上报间隔（或补发退避到期）就不调，避免每拍一条注定 `Skipped` 的 debug 日志。
  换片 / 重播是新会话，门控按会话代号立刻放行第一条。
  恢复播放（`Paused` / `Buffering` → `Playing`）的边沿也放行：player 调
  `Progress::release_tick`，界面侧门控与上报器各放行一条，恢复后的下一拍（约 8ms）就上报，
  不等满一个间隔（否则暂停 / 缓冲被去重的 Tick 会把门控顺延掉）。放行只作用于一条
  （反复暂停 / 恢复不刷屏）；缓冲恢复但本次打开还没出画面时位置不可上报，这一拍不提交，
  放行留到出画之后（不会发出 `Progress@0`）。间隔与去重的判据仍然只在 `ProgressReporter` 一份。
- 上报失败不能阻塞播放：进队列，退避重试，退出时若仍失败要本地落盘并在下次启动补发。
- 重试队列是跨条目共用的，但压制只针对**同一个会话**（会话代号 + 条目 + 资源）：条目 A 的
  待发项在退避时不会吞掉条目 B 的上报，也不会吞掉同一部片**重播**时新会话的第一条上报
  （player 每次起播递增代号）；旧待发项保留自己原来的位置，不会被改写成新会话刚开始的位置。
  同一个（条目, 资源）的待发项只保留**最新会话**的一条：服务端只关心最终续播点，离线时
  反复重播同一部片不会把队列越攒越长。
- 换片时旧会话的最后进度（`Exit` + `stop`）交给后台 worker **异步**发送，界面线程不等；
  进程在这之前被强杀的话会丢掉这一次上报（正常退出不受影响）。
- 每个新会话的第一条上报都先发 `Started`（`Sessions/Playing`）：换片或重播后要重新发，
  否则服务端不会把新会话的进度算到条目上。`Started` 只对**从没见过的会话代号**发：已经
  `stop` 过的会话被队列补发时（比如重试旧的 `Exit`）绝不发——即使用这个代号的老 `Started`
  还有重试次数没用完（sink 记一个"已结束代号"的水位，代号相等的也一并拦住）；否则服务端
  会把那个会话一直记成在播，而之后再也没人 `stop`。`Started` 遇到 transient 失败在本会话
  后续的上报里重试，最多 3 次（不阻塞播放）。
- 待发文件里的会话代号字段带默认值：缺这个字段的文件仍能读回并补发。**读回时一律
  清零代号**（上个进程的会话都已结束），所以补发只发 `Progress`、不发 `Started`——否则服务端
  会把已结束的会话记成在播，而之后再也没人 `stop`。服务端会话标识（`play_session_id`）相反是
  **保留**的：它标识"这条进度属于哪个会话"，带着已死会话的标识补发最多被服务端忽略；清掉就会
  退回 `sink::Progress::stamp` 的兜底（按条目查最近一次），把旧位置记到一个还活着的新会话上
  （provider 收到没有标识的进度则根本不发，见「进度与“继续观看”」）。
- "看完"用剩余时长阈值（`UserPreferences::finished_threshold`），不用百分比。
- 从详情页进来时，按钮文案与起播位置都走 `resume::resume_position`：续播点
  `>= resume_min_position` 且剩余时长多于 `finished_threshold` 时，文案为"从 12:34 继续"
  并从该位置起播；否则从头播。`played` 不参与这个判定。

## 缓冲与错误

- 缓冲中：画面保留、画面正中显示红色转圈（官方 `.nf-loading-spinner`：0.9 秒一圈、边长
  `max(7vh, 5rem)`，无文字）、控件不自动隐藏。起播超过 400ms 与自动重连排期也走同一枚转圈；
  首帧前转圈期间不叠“视频画面”占位字。
- **起播的转圈一直显示到引擎真正开始推进为止**。`Session` 只在 `Opening` 里因首帧转
  `Playing`；如果首帧到时引擎仍是 `Buffering`（`core-idle` 为真），状态保持 `Buffering`，
  等引擎发 `Buffering(false)` 才回 `Playing` 并收转圈，不会露出一帧静止的预滚画面而
  位置不动。引擎假如一直不发 `Buffering(false)`，由下面的 15 秒卡死判定兜底。
- **深续播点在 WAN 上可能需要几秒预滚，这是正常现象**（mpv 在做 seek 与填缓存），
  不是 Nova 的 bug；这期间画面与位置都不动是预期的，只有转圈必须一直在。
- 连续 15 秒没有任何引擎证据（新帧 / 位置 / 丢帧 / 缓冲变化，或首帧前的有效字节
  进展）→ 判定卡死，显示错误卡并提供"重试"（重新 open，不清进度）。
  这一条**不会**自动重连（用户得点"重试"）；网络故障走下面那条自动重连。
- **首帧之前**，同一次打开里 `stream-pos` 严格上涨（引擎发 `EngineEvent::BytesRead`）
  也算引擎还活着的证据，起播慢但一直在下数据时不会误报 15 秒 `Stalled`。别的读数
  不算：`stream-pos` 读不到、同值、回退，或换片 / 重连 / seek 之后的旧基线都不行。
  首帧之后**不再**把字节进展当会话证据——持续下载不能掩盖解码 / 渲染卡死，那时只认
  帧与位置；字节真的停了（没有新数据）仍然由 15 秒判定兜底。

### 网络超时与看门狗、自动重连的时序

三层超时，判据各不相同：网络侧 **12 秒**，界面卡死 **15 秒**：

| 层 | 位置 | 判据 | 到点之后 |
|---|---|---|---|
| 网络读超时 | `EngineOptions` 的 `network-timeout=12` | mpv / FFmpeg 的 http 读**多久没有数据** | mpv 报 end-file 错误 → `Network` → 自动重连 |
| 网络看门狗 | `nova-playback-mpv` worker（`NETWORK_STALL_LIMIT`，= 12 秒） | 网络地址、**真的在等数据**时连续 12 秒**没有新字节**（`stream-pos` 不涨） | 引擎发 `EngineEvent::Error(Network)` → 自动重连 |
| 卡死看门狗 | `Session::tick`（`STALL_TIMEOUT`，15 秒） | 连续 15 秒**没有任何引擎证据**（位置 / 新帧 / 丢帧 / 缓冲变化，或首帧前同一次打开里 `stream-pos` 的严格上涨） | 会话 `Failed(Stalled)`，显示错误卡 + "重试" |

- 网络侧 12 秒比界面 15 秒短 3 秒只是留一段余量，**不承诺谁永远先到**：网络看门狗
  从 worker 收到本次 `open` 之后、最近一次字节进展（或进入“等数据”状态）起算，会话
  的 15 秒从 `Session::begin`（取直链之前）起算，两个起点不是同一个。正常情况下网络
  看门狗先报 `Network` 并交给自动重连；界面那条只做兜底，首帧前有有效字节进展时不会
  判卡死（`options::tests::network_timeout_stays_below_the_ui_stall_timeout` 只钉住
  12 < 15 的数值关系）。

- `network-timeout` 的语义是**无数据超时**，不是总时长：mpv 把它换算成 FFmpeg http 的
  `timeout`（微秒），只在 socket I/O 没有数据时失败（`stream/stream_lavf.c`）。实测
  （mpv 0.42 + FFmpeg n9.0.2）：服务端发完响应头就挂住，15 秒整报
  `Connection timed out`；限速 200 KB/s 但一直有数据的慢线路连续播 30 秒以上不报超时。
  所以慢线路读 6 MB 头部（约 7.5 秒）不会被它打断。
- **mpv 0.42 默认的 libcurl 后端不读 `network-timeout`**（`stream/stream_curl.c` 只给
  libcurl 设 `CURLOPT_CONNECTTIMEOUT_MS`，网络读没有超时；实测 `network-timeout=5` 挂住
  2 分钟也不报错）。所以真正兜底的是 worker 里的**网络看门狗**：它按“有没有新字节”
  判，和 mpv 的后端无关。`network-timeout` 仍然下发，给没有 libcurl 的构建兜底。
- 网络看门狗只在**网络地址**、`open` 之后、`end-file` 之前判，并且**只在真的在等数据
  时才计时**：`paused-for-cache=true`、或本次打开还没出首帧 / 还没 `file-loaded`。
  这几种情况一律不计时（`stream-pos` 不动是正常状态）：
  - **缓存读满**（`demuxer-cache-state/eof`，或 `total-bytes` 达到 `demuxer-max-bytes`
    的 95%）：mpv 手上没有要读的字节了，快线路 / 整片已缓存时 `stream-pos`、
    `time-pos` 都可能长时间不动；
  - 用户暂停 / 播完 / 正在拖进度（会重新发 Range 请求）；
  - 正常播放、缓存里还有数据（`paused-for-cache=false`）：暂停后继续消耗缓存就是这个
    状态，`stream-pos` 可能一直不动，但并没有在等网络。
  离开“等数据”状态就重新计时，下次真的等数据时重新给满一个 12 秒窗口；慢线路只要字节
  在进（`stream-pos` 在涨）就不会被判。
- mpv 0.42 实测（本地 HTTP 服务，`--input-ipc-server` 逐 0.5 秒读属性）：播放中途断流是
  `paused-for-cache=true` + `cache-buffering-state=0`；**起播阶段断流**（响应头发完就挂住）
  是 `paused-for-cache=false`、`cache-buffering-state=100`、`core-idle=true`——只看
  `paused-for-cache` 会漏掉起播，所以起播期（`!loaded` / 还没出首帧）一律按“等数据”算。
- 网络看门狗报过一条 `Network` 后就关掉本次打开的窗口（`NetworkWatch::report` 同时把
  `active` 置 `false`）：同一次故障不会再判一次，`Session::tick` 也不会在 `Failed`
  之后重复报。反过来，界面 15 秒若先到会把会话置 `Failed`，网络看门狗随后仍可能报
  `Network` 并排自动重连——重连排期期间错误卡被压掉，不会同时弹两张。
- 到点后引擎发 `PlaybackError::Network`（可重试）并把 mpv 暂停，等上层重新 open。
  服务端“接了连接却一个字节也不回”时 mpv 记的是 `unrecognized file format`，分类会看
  流后端日志里的超时字样改判成 `Network`（`error::mentions_network_failure`）——
  否则会误报“容器 / 编码解不了”，还不会重连。
- 自动重连：`Player::schedule_reconnect` 的退避是 **0.5s → 1s → 2s → 4s → 8s**
  （`MAX_AUTO_RETRY=5`，合计约 15.5 秒），重试位置取当前会话已经播到的位置；5 次都失败
  才落到错误卡（"已重试多次仍失败"）。
- 时序：线路在 T 时刻断掉（最后一个新字节）→ 引擎正常时在 **T+12s** 报 `Network` →
  0.5 秒后第一次重连 → 若 5 次退避全部失败，约 T+27.5s 进错误卡（"已重试多次仍失败"）。
  界面侧 15 秒的 `Stalled` 只在没有引擎证据时兜底，它与会话 `begin` 的时间差可能让
  两者先后互换，不要把它当成“网络必先到”的保证。重连排期期间界面显示
  "缓冲中"、**不显示错误卡**（`fill_view` 在 `retry_at.is_some()` 时压掉
  `session.error()`）；用户明确的失败（如取直链失败）照常显示。换句话说，**12 秒网络
  超时 + 约 15.5 秒重连退避**是网络看门狗正常报错时的最坏等待；两个计时器不是同一个
  起点，也不叠加在同一个故障判定上。
- 网络错误文案要可行动（"服务器不可达，检查网络或服务器状态"），不要只打印 `reqwest` 原始错误。
- **播放失败按状态码分类**（`nova-playback-mpv/src/error.rs`）：只看流后端那几行日志
  （`curl` / `stream` / `stream_callback` / `file` / `lavf` / `demux` / `cache` / `ffmpeg`，
  即 `log_tail` 里 `[level] prefix: text` 的 prefix），并且只取紧跟在 `HTTP error ` 后面的
  数字。401 / 403 → 「登录状态已失效」；429 与 5xx（含反代的 526）→ 网络类且可重试；
  其他 4xx → 「服务器上找不到这个文件」。**5xx 绝不提示重新登录**：登录状态没坏，重登
  解决不了问题；**只有 provider 的 401 会把登录状态标成过期**（`AuthState::Expired`）。
  取直链失败时 `ProviderError::Http { status }` 的 5xx / 429 走同一套网络文案，与
  `ProviderError::is_transient()` 同口径。mpv 内置的 ytdl_hook 已关（`ytdl=no`）：直链
  不需要 yt-dlp，否则它的 `HTTP Error 403` 会盖掉 curl 拿到的真实状态码。

## 图形后端（Windows / macOS）

`ui::run_window` 在 `AppWindow::new()` **之前**调用
`slint::BackendSelector::new().require_opengl_with_version(3, 2).select()`（Slint 1.19
的公开 API，见 `Cargo.lock` 的 `slint` / `i-slint-backend-selector`）。原因：

- Slint 默认先请求 GLES 2.0；Windows 没有 ANGLE 时退到桌面 GL，macOS 失败后才退到
  默认属性（通常是 4.1 core）。播放层需要桌面 GL 3.2 的入口点
  （`glGenFramebuffers` 等；见 `release/port-mpv` 的 `docs/playback-platforms.md` §2）；
- `select()` 在创建窗口前完成，失败返回 [`AppError::Platform`]；不能让 `BackendSelector`
  在析构时隐式选择，那条路会 `unwrap`；
- Linux 不调用它：Slint 默认的 GLES 路径已真机验证，显式改桌面 GL 不在本次范围。

真实上下文创建与播放首帧仍只在 Linux 上验证过，Windows / macOS 未验收。

## HDR（现实约束，写清楚免得返工）

Slint 的 `BorrowedOpenGLTextureBuilder::new_gl_2d_rgba_texture` 只接受 8bit `GL_RGBA` 纹理，
所以 **HDR 片源必须在 mpv 侧色调映射到 SDR 8bit**。界面文案只能写"支持 HDR 片源的色调映射"，
不能写"HDR 直通"。详见 `docs/research/player.md`。

## 性能预算（会被实测）

| 指标 | 目标 |
|---|---|
| 起播到首帧 | < 1.5s（局域网直连、已认证） |
| seek 到画面更新 | < 400ms（关键帧对齐） |
| 1080p60 播放主线程占用 | < 15%（零拷贝路径） |
| 控制层显示/隐藏 | 不引起掉帧 |
