# 调试接口

界面是"点出来的"，所以诊断问题时最缺的是**驱动能力**。这里的工具都不需要截屏协议、
不抢焦点、不碰用户屏幕。

`nova-desktop` 的启动参数只有三个：`--debug-socket <path>`、`-h/--help`、`-V/--version`。
**其余能力全部走调试通道**（本文档的命令表）：起窗口是默认行为，尺寸用 `resize`、
页面用 `route` / `open` / `tab`、搜索用 `search`、自截用 `screenshot`、起播用 `play`
（也可 `open` + `key Enter`）；其它参数一律报错并打印 USAGE。

调试通道除了"切路由 + 自截"，还能**枚举界面上所有可点控件、按名字点击/悬停/输入**，
并对整页做一次"交互扫描"找出"点了没反应"的按钮（真实事故：媒体库的「排序」按钮回调
注册了但实现是空的，任何测试都没发现）。

## 1. `--debug-socket <path>`：本地命令通道

```bash
nova-desktop --debug-socket /tmp/nova.sock
```

**行分隔 JSON**，一问一答。传输按平台分两种：

- **Linux / macOS**：Unix socket，权限收紧到 `0600`。用 `socat`/`nc -U` 每次连一条命令最省心：

  ```bash
  printf '{"cmd":"view"}\n' | socat - UNIX-CONNECT:/tmp/nova.sock
  ```

- **Windows**：`std` 没有命名管道服务端，改用 `127.0.0.1` 上的**回环 TCP**（不监听外部网络）。
  `<path>` 是一个普通文件，启动后内容为两行：

  ```text
  127.0.0.1:54321
  token=0123456789abcdef0123456789abcdef
  ```

  每条连接的第一行必须原样发送这个令牌，否则服务端回一条 `{"ok":false,"error":"未授权"}`
  并断开；之后才是命令 JSON。例如（PowerShell）：

  ```powershell
  $endpoint = Get-Content .\nova-debug.txt
  $port = ($endpoint[0] -split ':')[-1]
  $token = $endpoint[1] -replace '^token=', ''
  $client = [System.Net.Sockets.TcpClient]::new('127.0.0.1', [int]$port)
  $stream = $client.GetStream()
  $writer = [System.IO.StreamWriter]::new($stream)
  $reader = [System.IO.StreamReader]::new($stream)
  $writer.WriteLine($token); $writer.Flush()
  $writer.WriteLine('{"cmd":"view"}'); $writer.Flush()
  $reader.ReadLine()
  ```

  令牌是一次性随机值，只用于挡掉同机其它用户的随手连接；回环 TCP 本身**没有 TLS /
  鉴权之外的加密**，只该在开发机 / 测试机上开启。Windows 上不会创建 `0600` 的 socket
  文件，令牌文件的保护依赖用户数据目录的 ACL。

**流水线发送时要逐条读回应答**：服务端读一行 → 执行 → 回一行，再读下一行；
回写失败（客户端已经把连接关了）就 `break`，**还没读到的后续命令一条都不会执行**。
所以 `printf '{...}\n{...}\n' | socat ...` 只会在你读完回包的情况下才可靠：要么
一条命令开一个连接（推荐），要么把多条粘在同一个连接里但务必把每行回包都读掉。
提前关连接看到的“命令没生效”不是命令的 bug，是后面的命令根本没跑（实现见
`crates/nova-app/src/debug.rs` 的 `handle`：写回失败即 `break`）。

| 命令 | 作用 |
|---|---|
| `{"cmd":"view"}` | 当前路由、连接状态、首页/库/详情摘要（含标签列表与数量） |
| `{"cmd":"open","item":"<id>"}` | 打开条目详情（走界面导航，会切页并拉数据） |
| `{"cmd":"route","value":"home"\|"library"}` | 切到首页 / 第一个媒体库 |
| `{"cmd":"route","value":"detail","item":"<id>"}` | 同上，直达详情 |
| `{"cmd":"tab","library":"<id>"}` | 切媒体库标签；`"library":"@home"` = 首页，空串 / 缺省也按首页处理（合成「全部」库不能从这条命令直达） |
| `{"cmd":"search","term":"..."}` | 用本地缓存过滤首页（旧行为，兼容保留） |
| `{"cmd":"search","term":"...","page":true}` | 进搜索页并把查询词填好（本地缓存立即出结果，同时打一次服务端搜索） |
| `{"cmd":"scrape","enable":true}` | 打开 / 关闭客户端刮削（`enable` 必填）。**只写内存**：不动 `preferences`、不碰密钥环、不产生文件，所以可以在真实数据目录上开。界面上的开关入口已经存在（首页 / 媒体库顶栏右侧「设置」→ 客户端刮削），这条命令保留作**只读调试路径**：它不写偏好，进程退出就回到偏好里的值。回包 `{"ok":true,"enabled":…,"override":…}`；开关真的变了时按当前路由从缓存重贴一次（关掉立刻回到纯服务端数据）。**release 构建直接返回 `{"ok":false,"error":"release 不支持"}`**，不会静默生效 |
| `{"cmd":"screenshot","path":"/tmp/x.png"}` | 窗口自截（见下），**异步**：等文件出现；无显示器 / 锁屏 / 窗口被遮挡时约 200ms 后自动改走离屏渲染，不必等帧回调（窗口已隐藏时回一句明确的失败，见 §2） |
| `{"cmd":"targets"}` | 当前页面的**可交互目标清单**（按钮 / 开关 / 输入框 / 卡片 / 标签 / 滑杆 / 滚动箭头） |
| `{"cmd":"click","target":"library.sort"}` | 按名字点一个目标（发 `PointerMoved` → `PointerPressed` → `PointerReleased`） |
| `{"cmd":"click","x":123,"y":45}` | 按窗口坐标点（验证"名字清单是否覆盖真实可点区域"） |
| `{"cmd":"hover","target":"home.row.continue.card.0"}` | 只发 `PointerMoved`（验证悬停才出现的东西：音量滑杆、卡片放大、行箭头） |
| `{"cmd":"scroll","x":400,"y":300,"dy":360}` | 在该坐标滚一下（先 `PointerMoved` 再 `PointerScrolled`），见下 |
| `{"cmd":"scroll","target":"library.grid","dy":360,"dx":0}` | 同上，但坐标取目标中心（`target` 与 `x`/`y` 二选一） |
| `{"cmd":"key","key":"Enter"}` | 发一次按键：`Enter` / `Escape` / `Left` / `Right` / `Up` / `Down` / `Space` / `Tab` / `Backspace` 或单个字符（含中文等非 ASCII 字符），直接送给**当前焦点**（不预点击） |
| `{"cmd":"type","text":"沙丘"}` | 逐字符输入：每个字符作为按键事件直接送给**当前焦点**，不预点击（无输入目标的页面也不会落空） |
| `{"cmd":"type","text":"沙丘","target":"search.input"}` | 同上，但先点一下 `target`（输入框不在当前焦点上时用；坐标按 `targets` 的最新登记） |
| `{"cmd":"wait","ms":400}` | 在 UI 线程上**不阻塞**地等一段时间（动画 / 异步加载结算）|
| `{"cmd":"sweep"}` | 对当前页每个目标"悬停 → 点击"，记录状态摘要是否变化（行箭头另看点击计数，不点击清单直接跳过，见下文） |
| `{"cmd":"dead"}` | `sweep` 的过滤版：只返回"点击后状态没有任何变化"的目标（行箭头同上）；带 `skipped` / `no_op` 标记的那几项**不算 dead，也不出现在 `results` 里** |
| `{"cmd":"play","item":"<id>","source":"<可选>","resume":<可选毫秒>}` | 直接起播指定条目 / 版本 / 位置（剧集按 hero 规则选一集，见 §1.1） |
| `{"cmd":"metrics"}` | 当前播放会话的量化指标（首帧耗时 / 推进量 / 编码 / 丢帧 / 缓冲 / 轨道 / 帧率 / 画面亮度方差）；没有会话时 `session:false` |
| `{"cmd":"capture","seconds":5,"path":"<可选 png>"}` | 播够 N 秒后回读窗口，返回指标 + `passed` + `failures`（原 `--play --capture` 的判定与修好的 EOF 口径） |
| `{"cmd":"servers"}` | 已保存的服务器（id / 名称 / 类型 / host / 认证状态 / 是否当前；不含令牌与 query） |
| `{"cmd":"server","id":"<id>"}` | 运行时切到指定服务器（重建首页 + 刷新），并记下“上次使用”；启动时用哪台见 §1.1.4 |
| `{"cmd":"libraries"}` | 缓存里的媒体库列表（只读本地，不联网） |
| `{"cmd":"items","parent":"<id>","limit":N}` | 缓存里某个父项的子项（只读本地；`search` 可选） |
| `{"cmd":"info","item":"<id>","remote":true}` | 条目详情（版本 / 轨道 / 续播点 / `resume_rank` / provider_ids / 日期 / 刮削字段）；`remote:true` 时向服务端**只读**一次，不写缓存、不上报 |
| `{"cmd":"refresh","scope":"home"\|"full"}` | 手动刷新，返回结果与耗时（`home` = 媒体库列表 + 继续观看顺序，`full` = 整库分页同步 + 清理） |
| `{"cmd":"offline","enable":true}` | 只在内存里强制离线 / 恢复（**release 构建不开放**，见 §1.1） |
| `{"cmd":"log","level":"debug","target":"<可选>"}` | 运行时改日志过滤（tracing reload；返回实际生效的规则） |
| `{"cmd":"timings"}` | 最近一次切库 / 开详情（缓存 / 联网）/ 搜索 / 刷新的耗时（`null` = 还没发生） |
| `{"cmd":"quit"}` | 退出 |

### 目标清单长什么样

```bash
printf '{"cmd":"targets"}\n' | socat - UNIX-CONNECT:/tmp/nova.sock | head -c 600
```

```json
{"ok":true,"page":"library","count":37,"targets":[
  {"id":"library.card.0","kind":"card","label":"沙丘：第二部","x":200.0,"y":164.0,"w":232.0,"h":356.0},
  {"id":"library.nav.tab.1","kind":"tab","label":"电影","x":253.0,"y":0.0,"w":28.0,"h":68.0},
  {"id":"library.sort","kind":"button","label":"排序：最近添加  ▼","x":1016.0,"y":108.0,"w":144.0,"h":36.0}
]}
```

坐标是**窗口逻辑像素**，直接可点。`kind` 只会是
`button` / `toggle` / `input` / `card` / `tab` / `slider` / `scroll`。

按名字点击成功时回 `{"ok":true,"target":"library.sort","kind":"button","label":"…","x":…,"y":…,"page":"library"}`；
id 不存在时回 `{"ok":false,"error":"unknown target: library.sortt","available":[…前 20 个 id…]}`——
脚本可以直接从 `available` 里挑一个正确的。

### `scroll`：滚轮

```bash
printf '{"cmd":"scroll","x":400,"y":300,"dy":360}\n' | socat - UNIX-CONNECT:/tmp/nova.sock
```

- `dy` **必填**，`dx` 缺省 0；两者不能同时为 0（那样什么都没滚，只会得到假结论）；
- 单位是**逻辑像素**，符号跟 winit / Slint 原始语义（**正 = 向上滚，负 = 向下滚**，
  也就是 `content-y` 加上 `dy`）；实测：`dy:-360` 让媒体库 `scroll_y` 从 0 → -680.9，
  `dy:720` 又把它推回 0（顶）。一行滚轮 ≈ 60（winit 把 line delta 乘 60）；
- 位置参数与 `click` / `hover` 一样：`target` 或 `x`/`y`；
- 先发 `PointerMoved` 再发 `PointerScrolled`（真机的滚轮事件也带当前位置，悬停态与命中测试都要它）。

滚动到底/顶时 `content-y` 会被钳住，`scroll` 仍然回 `{"ok":true}`：判断"到底滚了没有"
要看 `view` 的数值（首页 `home_geometry.scroll_y`、媒体库 `library_geometry.scroll_y`、
搜索页 `search_geometry.scroll_y`），不要看 `ok`。真机实测（800×600）：首页 `dy:-420`
把 `home_geometry.scroll_y` 从 0 推到 -420；媒体库 `dy:-360` 推到 -680.9，`dy:720` 又钳回 0。
滚过一屏后原来在窗口外的卡片会进 `targets`，可以直接 `click` 验证。

### `view` 里的几何探针：焦点矩形是**视口相对**坐标

`view` 的 `library_geometry` / `search_geometry` / `home_geometry` 里的焦点矩形一律是
**视口相对**坐标（相对结果区 / 首页内容区的可见窗口左上角）：

| 字段 | 含义 |
|---|---|
| `library_geometry.focus_top/focus_bottom` | 焦点卡上下沿（相对结果网格的视口） |
| `search_geometry.focus_top/focus_bottom` | 同上（搜索页结果网格） |
| `home_geometry.focus_top/focus_bottom` | 焦点卡上下沿（相对首页外层 Flickable 的视口） |
| `home_geometry.focus_left/focus_right` | 焦点卡左右沿（相对**焦点行自己的**横向 Flickable 视口） |

首页的这四个字段只覆盖**继续观看 / 最近添加**两行：库行是 `for` 重复元素，页面拿不到
它们的 `y` / `flick`。焦点不在前两行时
`home_geometry.focus_top/bottom/left/right` 与 `row_scroll_x` / `row_viewport_w`
**一律返回 `-1`**（与 `probe-focus-left` 同一口径，不能拿库行下标去点亮前两行的几何）。
焦点在库行时用 `targets` 里的 `home.row.lib.N.card.M` 矩形（窗口坐标）判断可见性。
首页布局还暴露 `hero-bottom`、`row1-title-bottom`、`cards-offset`、`row1-zoom-on` 等 Slint 几何/悬停探针（供布局与悬停测试使用）。

所以判断「焦点卡在视口内」**不需要**再拿 `scroll_y` 换算：

- 纵向：`0 ≤ focus_top` 且 `focus_bottom ≤ viewport_h`；
- 横向（首页行）：`0 ≤ focus_left` 且 `focus_right ≤ row_viewport_w`。

`scroll_y` / `row_scroll_x` 仍然报滚动偏移本身（向下 / 向右为负），只用来看"滚没滚、
滚了多少"。注意首页的「最近添加」是**一整条很长的横向行**（不是嵌套网格）：行内滚动
只体现在 `row_scroll_x` / `focus_left/right` 上，`scroll_y` 可以一直不变。不能用内容坐标：
行内滚出一屏后焦点矩形看起来仍在视口里，很容易误判成"不滚动"。

快速连按方向键时，键盘跟随（`scroll-to-index`）是**直接写** `content-y` / `content-x`，
没有平滑动画；但一次注入多个按键时渲染帧可能还没跟上（`targets` 里的坐标会短暂落后）。
`Enter` 打开的是**焦点所在的条目**（`view.focus` / `focus_ui` 指向的那张卡），不是
"屏幕上看起来"的那张——滚动只是视觉跟随，不影响按键语义。

`view` 里还有一组悬停探针：`home_geometry.row0_zoom_on`（继续观看行的放大覆盖层是否
打开），以及 `library_geometry` / `search_geometry` 里的 `zoom_on`。悬停卡片后从
`false` 变 `true`、指针移开又变回 `false`，这就是“`hover` 真的命中了吗”的直接证据。
网格与首页行用同一条放大规则：**悬停优先，其次键盘焦点**（键盘焦点只在按过方向键、
`nav-active` 为真时才放大，避免一打开页面第一张卡就是放大状态）。

悬停还会把**键盘焦点对齐到鼠标下的那张卡**：`hover` 之后的方向键从这张卡继续。
这条规则在放大覆盖层（`CardZoom`，接管命中区）上同样生效——包括“指针本来就停在
这张卡上、同一坐标再 `hover` 一次”。判断焦点看 `view.focus_ui`（即时的
UI 属性）；`view.focus` 是 Rust 侧镜像，只在键盘移动 / 确认时更新，悬停后可能是旧值。

- **清单是两路合并的**：页面里固定摆放的控件写在 `.slint` 的 `targets` 数组里（活绑定，
  标签永远是最新的）；重复元素（卡片 / 标签 / 菜单行）和条件子树（hero / 空态 / 对话框）
  通过 `TargetBus` 登记到 Rust。取清单前调试通道会推进两轮 `TargetBus.gen` 并各让出一拍
  事件循环，所以 `targets` / `sweep` / `dead` / `click`（带 `target`）/ `hover` / `scroll`
  会比其它命令晚 100ms 左右回包。按 `x`/`y` 给的 `click` / `hover` / `scroll` 不刷新，
  不付这 100ms——代价是：**刚滚过 / 刚换页时不要用旧坐标**。
- 坐标来自元素的 `absolute-position`，包含滚动偏移与页面偏移；**被窗口裁掉一半的卡片**
  （中心点已在窗口外）不会进清单——点它的中心只会命中窗口外，报告"没反应"是噪音。
- 「添加服务器」对话框打开时，清单只剩 `dialog.*`：下层的按钮被遮罩挡住，点它们只会得到假结论。

### `view` 里的其它状态探针

| 字段 | 含义 |
|---|---|
| `page` | 当前页面名：`home` / `library` / `detail` / `player` / `search` / `settings`（与 `targets` 回包的 `page` 同一口径；设置页就是 `settings`） |
| `route` | 路由栈**顶**（`Some(Home)` / `Some(Library { id, title })` / …）。它跟随真实导航：`tab` 换库是**替换栈顶**，所以切库后这里就是新库的 id / 标题；`route` 还停在旧库 id 就是路由栈没更新 |
| `status` | 连接状态（`nova_app::status::Status` 的 `Debug` 输出）：`Connected { … }` / `NoServer` / `MissingToken { … }` / `Expired { … }` / `RefreshFailed { message, kind }`（`kind` 是 `Retryable` 或 `Tls`）。横幅背后真正的状态，离线排查先看它 |
| `refreshing` | 是否有一次刷新在飞（启动后的后台刷新、调试通道 `refresh`、横幅上的「重试」都算）。界面上**不显示**后台刷新；`refreshing:true` 只代表“库里正在同步”，不能当成有提示 |
| `retrying` | 其中「用户点了横幅上的重试」那一段：此时横幅是「正在重新连接…」、没有动作按钮。与 `refreshing` 一起读就能分清“静默同步”和“用户正在等的重试” |
| `banner.visible` / `banner.text` / `banner.action` | 横幅**实际渲染**成什么：是否显示、文案、动作按钮标签（空串 = 没有按钮，例如证书失败时没有「重试」）。横幅隐藏时（刷新成功、切到播放页）`text` 与 `action` **也是空串**——不会留着上一句，所以“文案还在、`visible:false`”不是正常状态。播放页不显示横幅（画面优先），退出播放后按当前状态重新出现。核对“重试期间按钮该消失”“成功后横幅该收起”用这三个字段 |
| `search_focused` | 顶栏搜索框是否真的持有焦点（Ctrl+F / 点击搜索后的交接态） |
| `focus_layer` | 键盘焦点层：`content` / `hero` / `navbar` / `banner`。纯键盘 / 遥控器能不能到顶栏、hero 按钮与横幅的动作按钮看它。首页 / 媒体库 / 搜索 / 设置页是 内容 → hero → 顶栏 → 横幅；详情页没有顶栏，首行 `↑` 直接到横幅；播放页不显示横幅，这个字段固定是 `content` |
| `nav_focus` | 顶栏焦点下标：`0..nav_tabs-1` = 库标签，`nav_tabs` = 搜索按钮，`-1` = 不在顶栏。详情页 / 播放页不画顶栏，`focus_layer` 也不会是 `navbar` |
| `banner_focus` | 横幅动作按钮的焦点槽：`0` = 那个按钮（`banner.action`）。只在 `focus_layer == "banner"` 时有意义——离开这一层时和 `nav_focus` 一样保留上次的槽位，所以判断“焦点在不在横幅上”看 `focus_layer`，不要看它是不是 `-1`。横幅没有动作按钮时（`banner.action` 为空串，例如「正在重新连接…」）这一层不存在，`↑` 从顶栏 / 详情页首行都进不去 |
| `hero_focus` | hero 按钮行的焦点：`0` = 「▶ 播放」，`1` = 「更多信息」（只在 `focus_layer == "hero"` 时有意义）；主推是剧集且缓存里算不出一集时没有播放入口，只剩「更多信息」，它占 `0`。数据刷新后槽位会跟着走：有播放入口 → 没有时退回 `0`，反过来「更多信息」从 `0` 挪到 `1`、焦点也跟到 `1`（同一份视图重贴不动它） |
| `nav_tabs` / `home.hero_item` / `home.hero_overview_len` | 顶栏标签个数；hero 的条目 id 与简介字符数（简介为 0 时 hero 没有按钮行，`↑` 会跳过 hero 层直接去顶栏——不是 bug） |
| `nav_geometry.focus_tab_left` / `focus_tab_right` / `tabs_viewport_w` / `tabs_scroll_x` | 焦点标签（本体）在标签区视口里的左右沿与标签区滚动量。窄窗口下“焦点标签完整可见”要连焦点环一起算：`left - focus-offset ≥ 0 && right + focus-offset ≤ viewport_w`，`focus-offset` / `focus-width` 从 `Theme` 取（当前 4px / 2px），**不在探针里重复上报**。左右沿是**即时**值（内容坐标 + 当前 `content-x`），不受“按下方向键那一刻已经滚到哪儿”影响；标签行左右各留 `Theme.focus-offset` 内边距并算进 `content-width`，所以 800px 下滚到底时 `focus_tab_right == tabs_viewport_w - focus-offset`（环外沿贴住视口右沿） |
| `detail.in_my_list` | 详情页是否已在「我的列表」（读即时 UI 属性，切换后立刻可见） |
| `detail.play_target` / `detail.play_label` / `detail.playable` | hero 播放按钮：`play_target` 是起播条目（电影 / 单集是自身 id，剧集是**下一集**的 id，没有可播的集时是 `null`），`play_label` 是按钮文案（`"播放 第1季第1集"` / `"继续 第1季第2集"` / 电影的 `"播放"` / `"从 12:34 继续"`），`playable` 是按钮是否实例化。打开剧集详情后核对“按钮指向哪一集”先读这三项 |
| `detail.play_source` | hero 播放目标的来源：`next_up`（服务端 `NextUp` 给的下一集）/ `local`（拿不到结论或服务端回空列表 → 本地规则：续播点 → 第一个未看完 → 本季第 1 集）。与 `detail.play_target` / `detail.play_label` 一起核对“hero 到底按哪个口径算”；`null` 表示不是剧集（电影 / 单集的入口就是自身） |
| `detail.seasons` / `detail.selected_season` / `detail.episodes_count` | 剧集的选集数据（`nova-app` 侧 `views::SeriesEpisodes`）：`seasons` 是 `[{index, episodes}]`（季号 + 该季集数，**特别篇排最后**），`selected_season` 是默认 / 选中季的季号，`episodes_count` 是选中季已缓存的集数。核对“季数 / 默认季 / 集数是否和服务端一致”看这三项；不一致先看日志里 `拉取季 / 集失败`（失败时季 / 集为空，不会弹错误卡） |
| `detail.scrape` | 客户端刮削状态（详情页才有）：`enabled`（实际生效，含调试覆盖）/ `override`（是否来自 `{"cmd":"scrape"}`）/ `dismissed`（已解除匹配）/ `sources`（`[{source,status,fetched_at,fail_count,next_retry_at}]`）/ `fields_from_scrape`（实际补到的字段：`overview` / `poster` / `backdrop` / `episode_stills`）/ `credits`（署名行，`[[文字, URL], …]`；`URL` 为空串的行（TMDB notice）不可点击）/ `buttons`（详情页此刻**存在**的纠错按钮：有刮削内容且未解除时是 `["unmatch","rematch"]`，解除后只剩 `["rematch"]`（文案变「恢复匹配」，目标 id 不变），关闭刮削 / 没有刮削内容时是 `[]`）。核对“开关是否生效、哪个来源成功、补了哪些字段、按钮该不该在”先读它 |
| `detail.season_open` / `detail.season_cursor` | 季菜单是否展开、菜单光标停在第几季（下标）。核对“切季后焦点停在季选择器上”“Enter 重新打开菜单”“没误播第一集”时先读这两个值（真机事故后加的探针）。它与顶层 `detail_drop_open` 是**两个不同的菜单**：后者是 hero 里「播放版本：…」下拉的展开态（片源多到要选版本时才有这个入口），两者可同时存在、互不影响 |
| `detail.episodes` | 选集面板**实际渲染**的集：`[{id, number, progress}]`（集 id / 集号 / 进度，没有进度时 `progress` 是 `null`）。核对“真机 18778 有 16 集”“点第 3 集播的是第 3 集”“进度条只在 progress > 0 时出现”用它 |
| `settings` | 设置页：`scrape_enabled`（实际生效 = 偏好 \|\| 调试覆盖）/ `pref_scrape_enabled`（落库真值，也就是开关显示的值）/ `override`（是否来自 `{"cmd":"scrape"}`）/ `tmdb_key_set`（有没有生效的 TMDB key，**永不输出 key**；`state_digest` 也只放输入框的长度指纹）/ `tmdb_key_source`（生效 key 的来源：`builtin`（发布包内置）/ `user`（设置页自填、存密钥环）/ `none`；**永不输出 key 本身、长度或前缀**；`builtin` 时设置页没有 key 输入区）/ `tmdb_rows`（缓存里还有多少行 TMDB 刮削结果；删 / 换 key 后应归零）/ `credentials_persistent`（`NOVA_CREDENTIALS=memory` / 密钥环不可用时是 `false`）/ `credential_note`（凭证后端的退化说明）/ `key_status`（key 区的状态行原文）/ `credits`（来源许可链接，`[[文字, URL], …]`，与界面上的行一一对应）/ `focus`（`{index, target}`：焦点槽下标 + 控件 id；槽号由视图模型算——`0` 开关，有 key 区时 `1` Key 输入框 / `2` 保存 / `3` 删除 key / `4` 返回、`5` 导出崩溃日志，**内置 key 时没有 key 区、返回是 `1`、导出是 `2`**，许可链接从导出的下一槽起（`target` 给 `settings.credit.i`），不存在的槽被跳过）/ `crash_export`（上一次「导出崩溃日志」的结果：`Ok(路径)` / `Err(原因)` / `null`；本机路径，不联网）/ `error`（开关写库失败的文案）/ `key_error`（保存 / 删除 key 失败的文案，**不含明文**）。核对“开关真的写进偏好没有”“key 存进去了没有”“删 key 有没有清掉 TMDB 行”先读它 |
| `dialog.open` / `address` / `user` / `password_len` / `error` | 「添加服务器」对话框的字段与错误文案；**密码只报字符长度**，不回显明文 |
| `player.playing` / `player.buffering` / `player.ended` / `player.position_ms` / `player.error` / `player.volume` / `player.muted` | 播放页即时状态。`ended` 是**引擎侧**的“已播完”（`SessionState::Ended` 直传，不靠“位置 ≥ 时长”猜）；界面侧的播完判定是 `ended && !playing`。要确认“是不是真的播完了”就看这三个字段，或看日志。播完后 `Enter` / 播放键 / 拖动进度条都已生效：重播会把 `position_ms` 拉回 0（新会话），拖动会落到目标位置并回到 `playing: true`。**从片尾往回拖之后必须仍是 `playing: true` 且位置在中段**；如果拖完立刻变回 `playing: false` + 位置到底，就是引擎又把旧 `eof-reached=true` 当成了一次新片尾（日志里会有一条 `忽略重复 / 过期的 eof-reached=true`）。片尾后**直接拖到 100%**（或 `→` 连按到片尾）时 `ended` 可能仍是 `false`（mpv 不会为“seek 到时长”再报一次 `Ended`），但 `position_ms` 会钉在时长上：宿主按“停在片尾”处理（`Player::at_end_of_media`：位置距时长一帧以内，**或**引擎自己已报到 `eof-reached`——后者兜底“元数据时长比真实文件长”，这时 `position_ms` 会停在真实 EOF、离元数据时长还差一截；但引擎报的 EOF 只在“位置仍在它记下的片尾附近”时算数，而且 seek **不清**这份引擎侧记账：拖回中段后 `eof-reached=false` 还没到的窗口里不会再被当成播完，拖到 100% 时位置正好落在记下的片尾上、仍算播完；过期的 `eof-reached=true` 不会再报一次 `Ended`，也不会写回引擎状态），所以此时按播放 / `Enter` 仍是**从头重播**而不是从片尾恢复一秒 |
| `player.controls_visible` | 控制层当前是否可见。**隐藏时 `targets` 里绝大多数 `player.*` 会消失**（控制块不布局，只剩 `player.mute` 这类登记总线的快照），按 id 点它们会得到 `unknown target`：先发一个唤醒键（例如 `{"cmd":"key","key":"Down"}`，控制层可见时 `↑` / `↓` 才是音量键）或一次 `hover` / `click` 再点。验证“片尾 / 隐藏控制层”的分支时先读这个字段，别靠猜 |
| `player.fullscreen` | 窗口**真实**的全屏状态（`Window::is_fullscreen()`，不是 nova-ui 侧“想切”的标记）。点 `player.fullscreen` 或用 `F` 后应变成 `true`，再点一次（先唤醒控制层）变回 `false`。若点击后一直是 `false`，就是窗口全屏没生效，而不是界面状态没跟上 |
| `player.audio_track` / `player.subtitle_track` | 当前选中的音轨 / 字幕轨：`{"index": <mpv aid/sid>, "label": "…"}`；`null` = 字幕「关闭」或引擎还没枚举到轨道 |

密码只给长度的原因：回包会进脚本与日志，回显明文等于把凭据写出去。验证“输入框里有东西”
看 `password_len` 就够了。

从播放页用 `route` / `open` / `tab` 切走时，播放会话会像 Esc 一样先收尾（提交进度、
复位错误 / 轨道 / 标题）——所以 `view.player` 不会把上一部片子的错误带进下一个详情页。
收尾后（含 Esc）`view.player` 是 `null`：`nova-app` 的播放器**对象**仍留在槽里以复用引擎与
音量 / 静音，但会话已经不是“活会话”（`Player::session_alive` 为假），降级与正常两条读取
路径都按“活会话”判，不按“槽里有没有对象”判。

设计取舍：

- 命令在 **UI 线程**执行（线程只负责收发），所以能安全改 Slint 与播放器状态；串行执行，
  不会两条命令同时改状态。
- 只监听本地文件、无鉴权、无加密——**只在开发机上开**。
- 交互是通过 **Slint 自己的 `Window::dispatch_event`** 注入的（`PointerMoved` /
  `PointerPressed` / `PointerReleased` / `KeyPressed` / `KeyReleased`）：不需要操作系统级
  注入工具，也不会干扰用户桌面。
- 目标清单是界面**自己登记**的（`ui/models.slint` 的 `Target` / `TargetBus`），不是从截图
  或可访问性树里猜的——新增控件必须登记，否则 `crates/nova-ui/tests/interaction_targets.rs`
  会因为"有 `TouchArea` 没登记"而红灯。

## 1.1 播放指标、服务器、数据查询、刷新（替代已删除的 CLI 与启动参数）

删掉 `nova-cli` 与 `--play/--capture/--server/--refresh/--print-view` 之后，这些能力全部
落回调试通道。命令的命名与 JSON 风格与上面一致（`{"cmd":"…"}`），回包一律经过
**脱敏**（见 §1.1.7）。

### 1.1.1 `play`：直接起播

```bash
printf '{"cmd":"play","item":"6489"}\n'                       | socat - UNIX-CONNECT:/tmp/nova.sock
printf '{"cmd":"play","item":"6489","resume":90000}\n'       | socat - UNIX-CONNECT:/tmp/nova.sock
printf '{"cmd":"play","item":"ep-1","source":"src-4k"}\n'    | socat - UNIX-CONNECT:/tmp/nova.sock
```

```json
{"ok":true,"requested":"6489","item":"6489","source":null,"resume_ms":null,"note":null,"error":null}
```

- `item`：电影 / 单集 id 直接播；**剧集 id 会按详情页 hero 的同一规则选一集**（服务端
  `NextUp` → 本地规则：续播点 → 第一个未看完 → 本季第 1 集），回包里的 `item` 是实际起播
  的那一集，`note` 说明是怎么选的。旧 `--play` 把剧集 id 直接交给播放页，会得到一张没有
  资源的“剧集卡”——这里按 GUI 规则解析，不再有那条路径。
- 季 / 文件夹：`{"ok":false,"error":"季 … 不能直接播放：用剧集 id（自动选一集）或单集 id"}`。
- `source`：指定版本（播放源 id）；不给我们沿用详情页里用户选中的版本 / 第一个。
- `resume`：起播位置（毫秒）——显式位置，但仍经过离片尾阈值（与重试同一口径：
  `min(runtime-离片尾阈值)` 以内就从头开始）。
- 条目不在本地缓存时直接报错：先 `open` 一次让它落地，或 `refresh`。
- 起播会切到播放页、建立播放会话并上报 `Started`（与点播放按钮完全同一条路径）。
  **结果是异步的**：`ok:true` 只表示“起播已经开始”，取直链 / 出画的失败会落在
  `view.player.error` / `metrics.error` 里（例如服务端 526 时先起播、随后进错误卡）。
- **会真实出声**（旧 `--capture` 用 `ao=null` 静音）。要静音先
  `{"cmd":"click","target":"player.mute"}` 再 `play`，或播后点它。

### 1.1.2 `metrics`：量化指标

```bash
printf '{"cmd":"metrics"}\n' | socat - UNIX-CONNECT:/tmp/nova.sock
```

```json
{"ok":true,"session":true,"item":"6489","source":"src-1","title":"沙丘",
 "state":"Playing","playing":true,"paused":false,"buffering":false,"ended":false,
 "error":null,"position_ms":12345,"duration_ms":9123000,"advance_ms":12000,
 "first_frame_ms":412.3,"first_frame_at_ms":20100,
 "hwdec_requested":"vaapi","hwdec_active":"vaapi",
 "video_codec":"hevc (Main 10)","audio_codec":"eac3","width":3840,"height":2160,
 "frame_drop_count":0,"decoder_frame_drop_count":0,
 "paused_for_cache":false,"demuxer_cache_duration_s":42.1,"engine_buffering":false,
 "rendered_frames":1200,"fps":59.8,
 "net":{"speed_bps":1542000,"speed_mbps":12.3,"fw_bytes":8598323,"total_bytes":9437184,
        "file_size":41234567890,"stream_pos":112345678,"raw_input_rate_bps":1542000,
        "bitrate_bps":15600000,"throughput_ok":false},
 "audio_track":{"index":1,"label":"国语 · EAC3 5.1","detail":"6 声道"},
 "subtitle_track":null,
 "volume":1.0,"muted":false,"rate":1.0,
 "frame":{"width":1920,"height":1080,"mean_luma":87.4,"variance":2130.6,"looks_like_video":true,
          "regions":[[0,270,480,540],[1440,270,480,540]]}}
```

- 每项来源：位置 / 时长 / 状态来自播放会话（与界面同一份）；编码 / 硬解 / 丢帧 / 缓冲来自
  mpv（`EngineMetrics`）；`rendered_frames` / `fps` 是**本次会话**把 mpv 纹理画进窗口的
  次数与首帧以来的平均帧率（每次 `play` / 起播都会归零，换片后不会带着上一部片的帧数）；`frame` 是**当场 `glReadPixels` 回读**的亮度 / 方差。
- **`frame` 只统计视频区，不是整窗**（码层面见 `player::gl` 的 `video_sample_boxes`）：
  视频在窗口里的矩形按 `image-fit: contain` 算（窗口物理尺寸 + 本回包的 `width` /
  `height`，视频尺寸未知时按整窗），再只取**垂直中间一半**里的**左右两翼**（各占画面
  宽 25%）。避开的是：顶部返回箭头 / 顶部渐变、底部标题带 + 进度条 + 按钮行（垂直方向
  裁掉）以及居中的大播放图标、“视频画面”占位文字、字幕（水平方向挖掉中间一半）。
  `frame.regions` 就是这两块矩形的 `[x, y, width, height]`，可以直接对着 PNG 核。
  所以“视频没合成上去、只剩界面文字”会如实报 `looks_like_video=false`：不统计整窗，
  是因为控制层白字能把方差顶到 > 100 而误报有画面。
- `looks_like_video` = 方差 > 100 **或** 均值 > 8：暗但有结构的画面算有画面，
  纯色亮底也算，只有全 0 / 空白缓冲才是全黑。旧口径“均值 > 8 且方差 > 100”会把
  真机片头黑底 logo 卡（实测均值 5.3、方差 877）误判成全黑。
- 没有会话时是明确的空态，不是失败：
  `{"ok":true,"session":false,"note":"没有播放会话：先用 {\"cmd\":\"play\",…} 起播"}`。
- 回读时机与缓冲和 `screenshot` **完全是同一条**：`RenderingState::AfterRendering` 里对
  窗口 back buffer 做 `glReadPixels`（`metrics` / `capture` / `screenshot` 共用
  `Shell::take_frame`）。200ms 内没等到帧回调时改走 `take_snapshot()` 离屏渲染，与
  `screenshot` 同一条兜底；离屏渲染也做不到（窗口已隐藏）时回
  `"metrics_error":"等不到帧回调（窗口被遮挡或锁屏），无法回读；离屏渲染也失败：窗口已隐藏（没有可回读的画面）"`，
  不会一直挂到命令超时。
- `capture` 判定里 `advance_ms` 是“首帧之后推进了多少”；`keep-open` 停在 EOF 时它是
  最后一个可信信号。

#### `net`：网络与缓存（判断“起播慢是线路问题还是别的问题”）

见下面「1.1.2.1」。

#### 1.1.2.1 `net` 字段与判读

全部来自 mpv 属性（`nova-playback-mpv` 每 250ms 采一次），**读不到的字段是 `null`，
不是 0**：

| 字段 | 来源（mpv 0.42 手册） | 含义 |
|---|---|---|
| `speed_bps` | `cache-speed`（读不到时退回 `demuxer-cache-state/raw-input-rate`） | 下层（网络）的读取速度，**字节/秒**，1 秒窗口 |
| `peak_speed_bps` | 本次打开见过的最大 `cache-speed` | 峰值速度，**字节/秒**；`throughput_ok` 与 `capture` 都用它判（起播第一秒的小样本会低于线路真实吞吐） |
| `speed_mbps` | 上一条 ×8 / 1e6 | 兆比特/秒，与 `bitrate_bps` 同单位，可直接和码率比 |
| `fw_bytes` | `demuxer-cache-state/fw-bytes` | 当前解码位置往后已缓冲的字节 |
| `total_bytes` | `demuxer-cache-state/total-bytes` | 整个 demuxer 队列的字节（手册列在 “other fields”） |
| `stream_pos` | `stream-pos` | 已经读到的源字节位置（**不是总下载量**，seek 后会往回走）；首帧前 worker 只在同一次打开里严格上涨时发 `EngineEvent::BytesRead` 给会话当活性证据，首帧后不参与卡死判定；第一个可读样本只建立基线，本身不是进展 |
| `file_size` | `file-size` | 源总字节数（容器声明的大小） |
| `raw_input_rate_bps` | `demuxer-cache-state/raw-input-rate` | 同 `speed_bps`，两个都留着（实测偶尔只有一份可读） |
| `bitrate_bps` | `sources`（服务端给的 `MediaSource.BitRate`） | 该资源声明的总码率，**不是** mpv 读的值 |
| `throughput_ok` | `peak_speed_bps × 8 >= bitrate_bps` | `null` = 任一侧拿不到（或码率是 0），不做判断。峰值读不到时退回 `speed_bps` |

表里 `demuxer-cache-state/x` 的写法只是**字段名**，不是可用的 mpv 属性名：mpv 0.42
不支持 `属性/子键` 的读法（实测 `demuxer-cache-state/fw-bytes`、`.../total-bytes`、
`.../eof` 都回 `error accessing property`）。`demuxer-cache-state` 是 NODE_MAP，引擎
每 250ms 用 `get_property_string` **整份读一次**、在 Rust 侧按 mpv 打出来的 JSON
（`{"eof":true,…,"total-bytes":2755040,"fw-bytes":2538704,"raw-input-rate":2262052,…}`）
取字段；这是 client.h 明写的 string formatter 路径，不需要把 `mpv_node` 的裸指针
路径再开一处。整份解析失败或字段不存在时，上表对应项一律 `null`。

判读方法：

- **`throughput_ok` 比较的是已采到的峰值与声明码率**。`false` 表示还没测到足够高的速度；
  `true` 表示曾达到，不保证持续吞吐。单凭这个值不能定位卡顿。
- **首帧慢**时，头部附件是一种可能。本地 8 Mbps 限速对照：带 6 MB 附件时首帧 7.5s，
  去掉附件后 1.7s。其他文件不能单凭 `stream_pos` 大小认定同因。
- **`speed_bps` 为 `null`** 只代表没有可用读数，不是“速度 0”。
- **预读容器头时，mpv 的流位置、速度和缓存指标可能都不可见**（不包括由服务端提供的码率）。
  在下述 mpv 0.42 实验中，`file-loaded` 事件前 `demuxer` 属性是空串，
  `stream-pos` / `file-size` / `cache-speed` / `stream-end` / `demuxer-cache-state`
  都回 `property unavailable`（`file-loaded` 本身不是 mpv 0.42 的公开属性，IPC 回
  `property not found`）。实测（mpv 0.42 + EGL surfaceless，`ao=null`，本地 Range 服务，
  24 MB MKV、头部约 21 MB 附件）：1.5 MB/s 时 `file-loaded` 在 13.35 s，之前每 250 ms
  采样全是 `null`，第一个读数 `stream_pos=21008220` / `file_size=24854555` 出现在
  13.50 s 的采样；同一段时间服务端一直在发（12 s 已发 18.7 MB，15 s 已发 23.4 MB，
  15.94 s 发完全部 24854555 字节）。也就是说首帧前的这段**预读在 `net` 里不可见**，
  不能拿它当“还在下数据”的证据；网络看门狗按“还没 `file-loaded` = 在等数据”计时，
  因此可能把慢预读误报为 `Network`（同一次打开里 12.37 s 报，1.2 秒后 13.55 s 仍然
  出了首帧；同一文件换 3 MB/s、`file-loaded` 6.74 s，就不报）。
- 起播阶段（`Opening` / `Buffering`）这些值每 2 秒会写一条 `info!` 日志
  （`起播网络进度`：速度、已读字节、文件大小、码率，**不含 URL / 令牌**），
  可对齐首次可读的 `stream_pos` 与首帧时间；若此前一直是 `null`，仅靠该日志不能区分慢预读和断流。

### 1.1.3 `capture`：播 N 秒后判定通过 / 不通过

```bash
printf '{"cmd":"play","item":"6489"}\n'                                   | socat - UNIX-CONNECT:/tmp/nova.sock
printf '{"cmd":"capture","seconds":5,"path":"/tmp/player.png"}\n'        | socat - UNIX-CONNECT:/tmp/nova.sock
```

```json
{"ok":true,"session":true,"…":"与 metrics 相同的指标字段…",
 "frame":{"width":1920,"height":1080,"mean_luma":87.4,"variance":2130.6,"looks_like_video":true,
          "regions":[[0,270,480,540],[1440,270,480,540]]},
 "capture":{"passed":true,"failures":[],"first_frame_s":0.412,"advance_s":4.9,
            "wall_s":5.0,"reached_end":false,"throughput_ok":true,"frames":300,"dropped":0,
            "hwdec":"vaapi","mean_luma":87.4,"variance":2130.6,"window":[1920,1080]},
 "path":"/tmp/player.png"}
```

- `seconds`：**首帧之后**再播多少秒（1..300，默认 5）。命令按事件循环节拍轮询，不死睡；
  回包**只有一条**，在播够秒数并回读窗口之后发出（脚本等这一行；超时是 `seconds + 30` 秒）。
- 判定口径与原 `--play --capture` 相同：首帧 < 1.5s（`max_first_frame` 可覆盖）、位置推进
  ≥ 首帧后可播时长的 90%、`hwdec-current=vaapi`、画面非全黑（判据见上一节
  `looks_like_video`：只统计视频区，暗但有结构的画面不算全黑）、丢帧 ≤ 5（`dropped` =
  显示侧 `frame_drop_count` + 解码器侧 `decoder_frame_drop_count`，两侧都算）。
- `first_frame_ms` 在回包里是**浮点**（毫秒，例如 `3854.885625`）；`capture` 的判定
  按 f64 读它。整数写法（`200`）也认，别按整数解析负值 / 空值。
- **播到素材结尾算通过**：`keep-open` 停在 EOF 时位置不再推进，这是必然现象而不是缺陷
  （旧工具把“请求 660s、素材 400s”误判成未通过）。回包里 `reached_end:true` 说明走了这条。
- `frame` / `capture.mean_luma` / `variance` 都是**视频区**的统计（区域见上一节的
  `frame.regions`），不是整窗。
- 判定失败时，如果 `net.speed_bps` 与 `net.bitrate_bps` 都有值且速度不够，
  `failures` 里会多一条 **「下载 6.2Mbps < 码率 11.3Mbps（线路吞吐不够，不是解码 /
  渲染问题）」**；`capture.throughput_ok` 给出同口径的判断。它**本身不是通过条件**
  （播几秒时缓存够用也能通过），只是失败原因的解释。
- `path` 可选：给就顺带把窗口像素写成 PNG（与 `screenshot` 同一套回读 / 离屏兜底）。
- 与旧工具的区别：**不退出、不结束会话、不关窗口**。要用完就再发 `quit`；会话的退出进度
  上报仍由 `player.back` / Esc / `quit` 触发，`capture` 自己不上报任何进度。
- `metrics` / `capture` / `screenshot` 共用同一个回读槽：**同一时刻只允许一条取帧请求**，
  撞上时回 `{"ok":false,"error":"…正在取帧…"}`。
- 等帧期间发 `quit`（或直接关窗口）：正在等的这条请求立刻回
  `{"ok":false,"error":"界面已关闭"}`，不用等命令超时。
- 用 `socat` 一发一收时记得加 `-t`：`socat` 默认在标准输入 EOF 后只等 0.5s 就退出，
  `capture` 的回包要等好几秒，否则连接先断了：
  `printf '{"cmd":"capture","seconds":5}\n' | socat -t 60 - UNIX-CONNECT:/tmp/nova.sock`。

### 1.1.4 服务器：`servers` / `server`

```bash
printf '{"cmd":"servers"}\n' | socat - UNIX-CONNECT:/tmp/nova.sock
```

```json
{"ok":true,"count":2,"current":"srv-a","servers":[
  {"id":"srv-a","name":"家里","kind":"Jellyfin","scheme":"https",
   "host":"link00.okemby.org:8443","auth":"authorized","user_name":"nova",
   "plaintext":false,"token_available":true,"current":true,"last_seen_at":1764400000},
  {"id":"srv-b","name":"备用","kind":"Emby","scheme":"http","host":"192.168.1.9:8096",
   "auth":"expired","user_name":"nova","plaintext":true,"token_available":false,
   "current":false,"last_seen_at":1764300000}]}
```

- 地址只给 `scheme` + `host`（含端口）：**不带路径、query、令牌**。
- `token_available` 只报凭证存储里有没有令牌，不回显键名或值；`auth` 是
  `authorized` / `expired` / `unauthorized`。

```bash
printf '{"cmd":"server","id":"srv-b"}\n' | socat - UNIX-CONNECT:/tmp/nova.sock
```

```json
{"ok":true,"server":"srv-b","status":"已连接 备用","connected":true}
```

- 运行时切换：换 provider / 连接状态 / 媒体库列表，丢掉与旧服务器绑定的 hero / `NextUp`
  缓存，重建首页并触发一次后台刷新；正在播放时会先按 Esc 的路径结束会话（进度交给
  **旧**服务器）。
- 选中的这台同时被记为“上次使用”（`prefs.active_server_id`），所以它对**下次启动**也生效；
  启动时用哪台的规则见 `docs/architecture.md`（多台时没记录就用最近见到的那台）。
- 冲突守卫：切服务器会让代次 +1，切换前已经飞出去的刷新 / 刮削 / 详情回写结果一律
  丢弃（不会把旧服务器的内容写进新服务器）。
- 没有保存过这个 id 时回 `{"ok":false,"error":"没有保存过服务器 …"}`。

### 1.1.5 数据查询：`libraries` / `items` / `info`

```bash
printf '{"cmd":"libraries"}\n'                                     | socat - UNIX-CONNECT:/tmp/nova.sock
printf '{"cmd":"items","parent":"lib-movies","limit":20}\n'        | socat - UNIX-CONNECT:/tmp/nova.sock
printf '{"cmd":"info","item":"6489"}\n'                           | socat - UNIX-CONNECT:/tmp/nova.sock
printf '{"cmd":"info","item":"6489","remote":true}\n'             | socat - UNIX-CONNECT:/tmp/nova.sock
```

```json
{"ok":true,"server":"srv-a","count":2,"libraries":[
  {"id":"lib-movies","name":"电影","kind":"movie","collection_type":"movies","item_count":7324},
  {"id":"lib-tv","name":"剧集","kind":"series","collection_type":"tvshows","item_count":311}]}
```

```json
{"ok":true,"server":"srv-a","parent":"lib-movies","data_source":"cache",
 "matched":20,"returned":20,"cached_total":7635,"note":null,
 "items":[{"id":"6489","title":"沙丘","sort_title":"沙丘","kind":"movie","year":2021,
           "runtime_secs":9123,"parent_id":"lib-movies","index_number":null,
           "parent_index_number":null,"child_count":null,"genres":["科幻"],
           "poster_source":"primary","has_poster":true,"poster_tag":"abc",
           "has_backdrop":true}]}
```

- 这两条**只读本地缓存**，一个请求都不发（离线可用）。缓存里的条目可能没有 `ParentId`
  （服务端列表响应不提供），`items` 会退回顶层并在 `note` 里说明。
- `poster_source`：海报槽位**实际在用**哪一级图源，取值 `primary` / `scraped` /
  `thumb` / `backdrop` / `none`，与图片服务的取图顺序同口径
  （`Primary` → 刮削海报 → 服务端 `Thumb` → 服务端 `Backdrop` → 首字母，见
  `docs/ui-architecture.md` 的「没有 Primary 时的海报兜底」）。读取图片服务的
  `RequestState::levels`：运行中永久失败降过级之后，这里报**降级后**的那一级
  （例如刮削海报 404 → `thumb`），不再是启动时静态选定的第一次请求那一级。
- `has_poster`：“**最终有图可显示**”（`poster_source != "none"`），不是“服务端
  `images.poster` 非空”：只有 `Thumb` / `Backdrop` / 刮削海报兜底的条目也报 `true`。
- `info` 的字段：`item`（基础字段，含上面两个海报字段）、`played` / `play_count` / `favorite`、
  `resume_secs`（与起播同一套偏好判定）、`resume_rank`（服务端 Resume 顺序的落库值，越大
  越靠前）、`provider_ids`（tmdb / imdb / tvdb）、`date_created`、`last_played_date`、
  `overview_len`、`scrape`（`enabled` + 实际来自刮削的字段）、`sources`（每个版本的容器 /
  大小 / 码率，以及全部音轨 / 字幕轨：编码 / 语言 / 标题 / 默认 / 强制 / 外挂）。
- 外挂轨的直链带令牌：只给 `has_url`，**不给地址**。
- `remote:true`：`GET /Items/{id}` + `PlaybackInfo` 读一次（**不写缓存、不报进度**），
  回包 `data_source:"server"`；离线时回 `{"ok":false,"error":"当前离线…"}`。

### 1.1.6 `refresh` / `offline` / `log` / `timings`

```bash
printf '{"cmd":"refresh","scope":"home"}\n' | socat - UNIX-CONNECT:/tmp/nova.sock
```

```json
{"ok":true,"scope":"home","elapsed_ms":183,
 "report":{"status":"已连接 家里","connected":true,"libraries":2,
           "libraries_detail":[{"id":"lib-movies","name":"电影","kind":"Movie"}],
           "item_count":7635,"synced":[]}}
```

- `scope:"home"`：只刷媒体库列表 + 服务端「继续观看」顺序（改首页 / 排续播时用，不翻库）。
  `scope:"full"`（缺省）：整库分页同步 + 清理 + 续播顺序，与界面后台刷新同一条路径
  （大库可能几十秒到几分钟，回包超时是 600s）。
- 同一时刻只允许一次；重复请求（**包括自动刷新正在跑**的时候）回
  `{"ok":false,"error":"已经有一次刷新在进行（自动刷新或另一条 refresh）…"}`。
  这个“在飞”标志只能被刷新自己的完成回包清掉：`metrics` / `info remote` 之类
  别的异步回包不会把它清零，否则两条刷新会互相覆盖缓存。
- 离线 / 未连接时不会偷偷联网：`report.connected:false`、`synced:[]`。要像横幅上的
  「重试」一样在 `RefreshFailed` 状态下**强制**发一次请求，加 `"force":true`
  （`{"cmd":"refresh","scope":"full","force":true}`）。
- 完成后界面也会按结果重建（与后台刷新一致）。

```bash
printf '{"cmd":"offline","enable":true}\n' | socat - UNIX-CONNECT:/tmp/nova.sock
```

```json
{"ok":true,"offline":true,"changed":true,"status":"无法刷新服务器数据"}
```

- 只在内存里把连接状态换成“刷新失败”（所有联网路径都会按离线处理），`enable:false`
  放回原状态；不写偏好、不写库。
- **release 构建直接回 `{"ok":false,"error":"release 不支持…"}`**（同 `scrape`：它会伪造
  状态，不属于产品能力）。

```bash
printf '{"cmd":"log","level":"debug","target":"nova_playback_mpv"}\n' | socat - UNIX-CONNECT:/tmp/nova.sock
```

```json
{"ok":true,"filter":"warn,nova_playback_mpv=debug"}
```

- 不带 `target`：整份过滤换成 `level`（等价 `NOVA_LOG=debug`）；带 `target`：在当前默认
  级别后面追加 `target=level`（等价 `NOVA_LOG=warn,nova_playback_mpv=debug`）。
- 依赖 `main` 启动时装的 `tracing_subscriber::reload`；没有它（例如库被别的进程嵌入）时
  回 `{"ok":false,"error":"日志订阅器未启用 reload…"}`，不会假装成功。

```bash
printf '{"cmd":"timings"}\n' | socat - UNIX-CONNECT:/tmp/nova.sock
```

```json
{"ok":true,"library_switch_ms":12,"detail_cache_ms":4,"detail_network_ms":230,
 "search_ms":310,"refresh_ms":183,
 "note":"各自是**最近一次**的耗时；null = 还没发生过"}
```

- `detail_cache_ms`：详情页先用缓存贴一屏的耗时；`detail_network_ms`：服务端详情落地
  （从 `open` 开始算）。离线时后者可能是 `null`。
- `search_ms`：从提交查询到服务端结果落地（含 300ms 防抖窗口）；本地缓存命中不走它。
- `refresh_ms`：最近一次刷新的“刷新 + 重建视图”耗时。

### 1.1.7 安全：所有回包都脱敏

`debug.rs` 在写回**任何**回包（包括解析错误）之前统一过一遍 `sanitize`：

1. 文本里每个 URL 的 userinfo / query / fragment 换成 `<已脱敏>`（播放直链的令牌就在
   query 里）；URL **路径**里长度 ≥ 24 的十六进制段 / 含数字的 base64 段也换成
   `<已脱敏>`（签名直链、Plex 风格把令牌放在路径里）；
2. 仍然出现 `api_key=` / `X-Emby-Token` / `AccessToken` / `access_token` /
   `X-Plex-Token` / `token=` / `signature=` / `password=` / `Bearer` 的字符串
   **整串**换成 `<已脱敏>`（预期之外的错误文案也不能泄漏）。

对象键名与结构不动（脚本靠字段名读结果）。`crates/nova-app/src/debug.rs` 的
`every_command_reply_is_redacted` 遍历**每一条命令**，给最坏情况的回包（URL 带
`api_key`、头里带 `X-Emby-Token`、错误文案带 `token=`）断言输出里一个标记都不剩；
`info_remote_reply_is_redacted_before_it_reaches_the_socket` 与
`metrics_reply_is_redacted_before_it_reaches_the_socket` 走**真实命令**（服务端回的
地址 / 引擎指标里塞的地址）验证同一层出口。

Unix socket 文件本身也会 `chmod 0600`（`serve` 在 `bind` 之后立刻收紧）：能连上它就能
起播、读缓存、驱动界面，不能留给同机的其他用户。Windows 没有这一步：回环端口先要求
令牌文件里的 32 位令牌，能读到令牌文件等价于能连上。

### 1.1.8 release 构建里开放哪些命令

约定与 `scrape` 一致：**只读命令与产品里本来就有的动作开放；伪造产品状态的调试开关关闭**。

| 命令 | release |
|---|---|
| `view` / `targets` / `sweep` / `dead` / `metrics` / `servers` / `libraries` / `items` / `info` / `timings` | 开放（只读） |
| `play` / `capture` / `refresh` / `server` | 开放（与界面上的播放 / 刷新 / 选择服务器同类；`capture` 只多一次回读） |
| `screenshot` / `resize` / `route` / `open` / `tab` / `search` / `click` / `hover` / `scroll` / `key` / `type` / `wait` | 开放（驱动界面） |
| `offline` / `scrape` | **关闭**：在**解析阶段**就回 `{"ok":false,"error":"offline 只在调试构建里开放（发布构建里的命令表不含它）"}`（会伪造连接 / 刮削状态；不拖到执行时才报） |
| `log` | 开放（只改本进程日志过滤） |

### 1.1.9 `--print-view` / `--snapshot` 的替代

- **`--print-view`** 的摘要已经并进 `view`：`status` / `status_headline` / `status_hint`、
  `home.hero` / `home.hero_item` / `home.hero_overview_len`、`home.tabs`、`home.continue` +
  `home.continue_titles`、`home.recent` + `home.recent_titles`。原来打印的
  `hero:` / `tabs:` / `continue[i]:` / `recent[i]:` 一行不少。
- **`--snapshot`（无头渲染 PNG）的能力没有了**：调试通道本身要开窗口（它注入的是 Slint
  窗口事件、回读的是窗口 back buffer），没有“不开窗口出图”的入口。替代办法：
  1. 需要的图用 `{"cmd":"screenshot","path":…}`（窗口可以无显示器，但进程仍要能建窗口；
     没帧回调时自动离屏渲染，见 §2）；
  2. 纯渲染 / 布局回归走 `nova-ui` 自己的 snapshot 测试（testing backend +
     `window.take_snapshot()` 存 `target/snapshots/*.png`，见 `docs/ui-architecture.md`），
     它本来就不需要合成器。
- 因此“CI 里不建窗口拿一张首页图”这条路径**确实没有了**：CI 用 `nova-ui` 的 snapshot
  测试，真机取证用 `screenshot`。

**故意没有补回来的（都有不可撤销的副作用或会泄漏令牌）**：

- `nova login`：写密钥环 / 服务端会话，还要在可信终端里读密码——应用内 Ctrl+N 仍是唯一
  入口；
- `nova progress`：直接改服务端观看记录（`Sessions/Playing/Progress` + `Stopped`），调试通道
  不该替代真实播放会话去写它；
- `--show-url`：会打印带令牌的直链，与“所有回包脱敏”的约定冲突；
- `--verify`（对直链发一次 Range 请求）：只读，但会在日志 / 回包里碰到带令牌的地址；需要
  验证直链时用 `play` + `metrics`（`error` 会说明服务端返回了什么）。

## 2. `screenshot`：窗口自截（只含自己的窗口）

```bash
printf '{"cmd":"resize","width":1280,"height":800}\n' | socat - UNIX-CONNECT:/tmp/nova.sock
printf '{"cmd":"wait","ms":8000}\n'                      | socat - UNIX-CONNECT:/tmp/nova.sock
printf '{"cmd":"screenshot","path":"/tmp/out.png"}\n'    | socat - UNIX-CONNECT:/tmp/nova.sock
```

只有调试通道这一条路（没有对应的启动参数）。两条取帧路径，都只拍 Nova 自己的窗口
（不截屏、不碰用户桌面）：

1. **有帧回调时**走 `glReadPixels` 回读自己的 back buffer，读到的是窗口那一刻真实
   显示的内容。
2. **等不到帧回调时**（无显示器 / 锁屏 / 窗口被完全遮挡：Wayland 合成器不下发
   `wl_surface.frame`，`request_redraw()` 是空操作）宽限 200ms（两个帧周期）后改走
   `slint::Window::take_snapshot()`：离屏渲染同一帧再读回像素。这条路**不需要任何**
   帧回调，也不需要截屏协议；视频画面（`BorrowedOpenGLTexture`）照样合成在图中。

   实现依据（Slint 1.19）：`i-slint-renderer-femtovg` 的 `OpenGLBackend::take_snapshot_pixels`
   会临时建一张与窗口同尺寸的离屏纹理，`render_snapshot` 把整帧渲进去（`FLIP_Y` 不设，
   行序按 `screenshot()` 的假设），再用 `canvas.screenshot()` 读回。所以这条路在
   winit + femtovg **OpenGL 后端上是支持的**，不需要 `renderer-software`，也不需要自建 FBO。

   **唯一的失败态是渲染器没有图形上下文**：窗口隐藏后 Wayland 会销毁 surface，渲染器
   被 suspend（离屏画布被释放），这时 Slint 只回
   `take_snapshot is not supported by this FemtoVG backend`。Nova 提前判
   `Window::is_visible()`，直接给
   `等不到帧回调（窗口被遮挡或锁屏），无法回读；离屏渲染也失败：窗口已隐藏（没有可回读的画面）`，
   不把后端原文丢出来；`Player::tick` 那边的兜底驱动也跳过隐藏的窗口，不会每 16ms 刷一条。
   （锁屏 / 遮挡时是“有上下文、只是合成器不给帧”，离屏渲染仍然出图。）

所以：

- **不依赖 screencopy 协议**（这台机器的 KDE 没有，`grim` 直接失败）
- **不会抓到别人的窗口**（`spectacle -a` 抓的是"活动窗口"，会截到用户正在播的视频）
- **不抢焦点、不碰用户屏幕**（离屏路径连 present 都不做）
- **没有显示器也能截**（当前机器的 HDMI 拔掉、只剩无输出的会话时就是这条路径）
- **窗口已隐藏就没有图**：Wayland 下 hide 会销毁 surface，渲染器连离屏画布都被释放，
  这时没有像素可读；`screenshot` 会在日志里留一条 `调试自截失败：等不到帧回调…`，
  `metrics` / `capture` 在回包里给出同一句话

**等多久再截**：用 `wait` 命令给时间。库标签要等后台刷新完成才出现，
`{"cmd":"wait","ms":1500}` 时只能看到「首页 + 全部」，看完整标签给 `ms: 8000`。

**要特定尺寸**：先发 `resize`，再 `wait` 让重排结算。

## 3. 日志

```bash
NOVA_LOG=debug nova-desktop      # 或 info / warn（默认）
```

播放相关诊断走 `nova_playback` / `nova_playback_mpv` 两个 target，可以只开它们：

```bash
NOVA_LOG=warn,nova_playback_mpv=debug nova-desktop
```

mpv 自己的日志按**它自己的级别**落地（`worker::log_level_for`）：`fatal` → `error`、
`error` / `warn` → `warn`、`info` → `debug`、`v` / `debug` / `trace` → `trace`。
`EngineOptions::log_level` 默认只要 `warn` 及以上，所以默认日志（`NOVA_LOG=warn`）里
就能看到 mpv 的解码 / 网络报错原文（文本已脱敏，不含直链 / 令牌）；要看到更多就把
`NOVA_LOG` 调到 `debug` / `trace` 并配合 `EngineOptions::log_level` 调低。

`error` / `warn` 两级有限流（`worker::LogLimiter`）：同一个 mpv prefix 每 10 秒最多 5 条
原文，超出的部分降级为 `debug`（**原文不丢**，只是默认过滤下不显示），窗口滑动时补一条
“已抑制 n 条”。TrueHD / DTS 那类不产生 `end-file` 的解码错误也走这条路：被抑制的原文
把 `NOVA_LOG` 调到 `debug` 就能看到，`end-file` 的 `log_tail` 不受限流影响。

`end-file` 的 `log_tail` 每行是 `[level] prefix: text`（`worker::log_tail_line`，已脱敏）：
prefix 是 mpv 模块名（`curl` / `stream` / `ffmpeg` / `ytdl_hook` …），播放失败的分类只认
流后端那几行（见 `ui-architecture.md`「缓冲与错误」）。内置 `ytdl_hook` 默认关掉
（`EngineOptions` 的 `ytdl=no`）：直链不需要 yt-dlp，开着它会把 yt-dlp 子进程的
`HTTP Error 403` 写进日志、盖掉 curl 的真实状态码（526 会被误报成「登录已失效」）。

起播位置的决定有一条 **info**（`起播位置`）：`item`、`resume_at_ms` 与 `reason`——
`stored`（服务端 / 缓存里的续播点）、`current`（重试保留当前会话的位置）、
`replay-from-start`（播完重播，固定 0）。排查“按了播放却从头开始”先看这一条。

退出 / 换片时的进度日志（`crates/nova-app/src/player/{mod,sink}.rs` 与 `ui.rs` 的后台收尾）。
退出播放**不在界面线程等上报**，一条链路分几段（都是 debug 级，带 `item` 与
`elapsed_ms`，不含 URL / 令牌）：

| 日志 | 位置 | 含义 |
|---|---|---|
| `Exit 上报处理完成` | 上报 worker `Command::ExitAndWait` | `result` 是 `Sent` / `NotSent { unauthorized }` / `StopFailed(..)`；这是本会话 `report` + `stop` 的最终结论 |
| `退出播放：收到 Exit 结果` | 后台任务 | 拿到上面的结果（含 `elapsed_ms`） |
| `退出播放：开始回拉观看状态` | 后台任务 | 只有 `Sent` 才走到这里 |
| `退出播放：已按服务端回拉的观看状态更新缓存` | 后台任务 | `item()` 回拉 + 写缓存成功 |
| `退出播放：投递 PlaybackSettled` | 后台任务 | 回到主线程重建界面（失败 / 未送达 / 超时分支不会发） |

未送达 / 超时 / 没有 provider / 401 等失败分支各有一条 **info**（`退出播放...` 前缀），
写明 `item` 与原因；`NoToken` / 回拉 403 是 warn/debug 并沿用缓存。换片仍是
`结束播放会话：进度已交给上报 worker（换片不等待补发）`（debug 级，只有 `submitted`），
不会触发回拉。

播放中的定时进度是同一条 `播放进度上报`（debug 级），`trigger=Tick`。它**不是**每拍都打：
player 的每拍（8ms）先问 `Progress::tick_due`，不到上报间隔（默认 10 秒，见偏好
`progress_report_interval`，最少 5 秒）就不调 `submit`。所以正常情况下这条日志每 10 秒才一条，
`outcome=Skipped` 只在"位置没动被去重"或"补发退避还没到期"时按同一个间隔出现，
不会每拍一条。
暂停 / 切轨 / seek / 退出照样立即上报（`trigger=Pause` / `TrackChange` / `Seek` / `Exit`）。
暂停或缓冲期间被去重 / 被取走的 Tick 会让门控一直往后顺延，所以**恢复播放**（`Paused` /
`Buffering` → `Playing`）的那个边沿显式放行一次：player 调 `Progress::release_tick`，
界面侧门控（`TickGate::release`）与上报 worker 里的 `ProgressReporter::release_once` 各放行一条。
恢复后的第一条定时上报就在下一拍（约 8ms，远小于 1 秒）发出，不等满一个间隔
（若那一拍的进度与上一条完全相同会被去重，放行随之作废——服务端已有这个位置）；
所以“恢复播放后、下一次上报前进程被强杀”只会丢掉不足一个间隔的播放进度。
放行只作用于一条：一次暂停 + 恢复是 `Pause` 一条加恢复后 `Tick` 一条，反复暂停 / 恢复时请求数随轮次线性增加、但不会每拍一条；恢复后本次打开还没出过画面时
（`Session::reportable_position()` 为 `None`）那一拍一条都不发、放行留到出画之后——
不会为了补这一条发出 `Progress@0`。间隔与去重的判据仍然只在 `ProgressReporter` 一份。
（暂停点本身已由 `Pause` 立即上报；正常退出有 `Exit` 补交，不受影响。）

图片下载失败的日志按错误分类各一条（`crates/nova-app/src/images.rs`，字段只有脱敏的
`endpoint`，不含查询串 / 令牌）：

| 日志（级别） | 含义 |
|---|---|
| `图片请求无法完成（不重试）`（warn，只带脱敏 `endpoint` 与静态 `kind`） | provider 拒绝：`kind=` `响应无法解析` / `响应结构不合规` / `服务端报错` / `TLS 证书校验失败` / `本机凭证存储故障` / `下载器不支持该请求`；永久失败，有下一级图源就换源。**provider 原文不进日志**（可能回显地址 / 令牌） |
| `图片装载失败（不重试）`（warn，带 `error`） | 这一级永久失败的最终结论：4xx（含 401 / 403 / 404）/ 解码错 / provider 拒绝 / 空体，且已经没有下一级图源 |
| `图片本次跳过：按键退避后重试`（debug） | `Unavailable`（没有令牌 / 未登录）与 `Transient`（网络 / 超时 / 5xx / 429）：不进失败名单，按 30s → 2min → 10min 退避 |

“`图片响应为空`”是 `ImageError::EmptyBody` 的文本，**只**在真的拿到 2xx 且响应体为空时出现；
provider 的 `Decode` / `Server` 等以前被当成空体，现在走 `图片请求无法完成（不重试）`，
两者在日志和回归测试里都能分开（见 `docs/testing.md`「下载错误的分类」）。

### 崩溃日志（panic 报告）

进程因 Rust **panic** 退出时，`nova-app` 的 panic hook 会在 `<数据目录>/crash/` 写一份
报告（目录必须是 `0700`，收不到就拒绝写；文件 `0600`，最多 20 份）。报告只有白名单字段：
`format` / `version` / `time` / `os` / `arch` / `thread`（**固定类别** `main` / `tokio` /
`nova` / `other`，不是线程名）/ `payload`（类型，不含文案）/ `location`（`crates/…`
相对路径，否则 `unknown`）。**没有** panic 文案、URL、令牌、媒体路径——排查靠源码位置 +
版本 + 时间，不靠原文。

设置页「隐私」一行右侧的「导出崩溃日志」把报告**按白名单重建**成
`<数据目录>/crash/exports/nova-crash-<UTC>-<pid>-<序号>.txt`（`0600`，最多 10 份），成功后
页面上给出完整路径。导出只认严格文件名（`crash-<UTC>-<pid>-<3 位序号>.txt`）与固定字段：
手改过 / 不是本程序写的文件整份丢弃，不写原文件名、不照抄正文；有候选文件但一份都解析
不出来时说「格式不匹配」，没有报告 / 没有权限也各有各的说法，不谎报。导出只读普通文件
（`O_NOFOLLOW`）、不覆盖上一份；单份报告读入上限 64 KiB、导出包上限 1 MiB。

stderr 那条（panic hook 链式调用旧 hook）与本地报告是两条独立路径：前者照旧打到终端 /
系统日志，后者只落 `<数据目录>/crash/`、由用户自己决定是否导出。

**抓不到原生崩溃**：`SIGSEGV` / `SIGBUS` / `SIGKILL` 不经过 Rust 运行时，不会进 panic hook。
需要这类现场时用发行版的 core dump（`systemd-coredump` + `coredumpctl`，或内核
`kernel.core_pattern`）；core 文件是整段进程内存，可能带令牌 / 媒体路径，Nova 不读取、
不上传、不自动打开。**推测 / 未在本仓库验证**：不同发行版默认是否落 core 各不相同，
且可能被 `ulimit -c 0` 关掉——具体按发行版文档确认。

## 用 `targets` + `sweep` 找"死按钮"

1. 起一个真实窗口（**必须**真实窗口：无头后端不跑异步刷新，卡片坐标也可能不同）：

   ```bash
   export NOVA_DATA_DIR=$HOME/.local/share/nova
   ./target/release/nova-desktop --debug-socket /tmp/t.sock &
   printf '{"cmd":"resize","width":1920,"height":1080}\n' | socat - UNIX-CONNECT:/tmp/t.sock
   ```

2. 确认目标清单有东西，并按 id 看一眼：

   ```bash
   printf '{"cmd":"targets"}\n' | socat - UNIX-CONNECT:/tmp/t.sock
   ```

3. 切到要检查的页面（`route` / `tab` / `search`），再扫一遍：

   ```bash
   printf '{"cmd":"route","value":"library"}\n' | socat - UNIX-CONNECT:/tmp/t.sock
   printf '{"cmd":"sweep"}\n' | socat - UNIX-CONNECT:/tmp/t.sock > /tmp/sweep.json
   ```

   回包结构：

   ```json
   {"ok":true,"page":"library","count":37,"changed":34,"aborted":false,
    "abort_reason":null,
    "dead":[],
    "audio_restored":true,
    "results":[{"id":"library.sort","kind":"button","label":"排序：最近添加  ▼",
                "changed":true,"restored":true,"skipped":false,"no_op":false,
                "before":"…","after":"…"},
               {"id":"library.nav.tab.1","kind":"tab","label":"电影",
                "changed":false,"restored":true,"skipped":false,"no_op":true,
                "before":"…","after":"…"}]}
   ```

   - `changed:false` **不是失败**：有的按钮只改局部状态（悬停态），有的是"点当前项"的空操作；
     下面的 `skipped` / `no_op` 两条豁免说明了哪两种不算 dead；
   - 每条都带 `kind` / `label`，方便人工核对；
   - `restored:false` 表示点击把应用带到了回不去的状态（页面或路由回不到扫描前），
     扫描会提前收尾（`aborted:true`），并在 `abort_reason` 里写明**是在哪一项之后**、
     扫描前是什么 `page`/`route`、现在错位成了什么——这时先对着
     `abort_reason` 手动 `route` 回原页再继续；
   - `dead` 命令的回包是同一结构的过滤版：`dead` 列表与 `results` 都**只留真正的
     死目标**（`skipped` 与 `no_op` 两项既不算 dead、也不出现在 `results` 里，“故意
     不点 / 预期空操作”不是失败，不必在 CI 里再看一遍）；
   - `skipped:true`：**故意不点**的目标，见下面「不点击清单」。它既不判 dead，也不代表
     控件有行为；`changed` 恒为 `false`（因为根本没点）；
   - `no_op:true`：点了、状态也没变，但是**预期内的空操作**——重建的是同一份视图，不该记成 dead。它只在**状态确实没变**时才标
     （真的改了状态就是有行为）；
   - 恢复器除了路由 / 页面 / 对话框，还会把**视图模型**放回扫描前的那一份：点顶栏标签
     会换库（栈顶被替换）、点 `search.clear` 会清空查询词并回首页，这两类点击都能
     回到被扫描的页面。视图模型**只在真的变了时**才写回：
     否则每个目标都会重建一次网格、清掉图片窗口、换库时还会把滚动归零。恢复完会把
     本层的搜索结果镜像用 `App::search_view()` 同步回填，否则点过 `search.clear` 之后
     扫描结束明明回到了搜索页，`view.search` 摘要还是 `null`；
   - 首页各行的**行内横向滚动**（`CardRow.flick.content-x`）也是每轮写回的：它是
     Slint 的局部状态，`sweep` 点 `home.row.*.left` / `*.right` 会把它滚走，不滚回原位
     后面按扫描开始时的坐标点同一行的卡片就会点到**别的卡**。上行是
     `AppWindow.report-home-row-scrolls()`（各行主动上报）；下行改由
     `home-row-scroll-targets` 数组属性一次写整份快照、再推一档 `home-row-scroll-gen`
     代次，每行按 `row-key` 取自己那一格执行 `ScrollBehavior.instant`（顺带停掉进行中
     的平滑滚动）。代次让“目标值与当前值相同、但动画还没走完”的情况也能写回；整轮
     恢复最多 flush 一次，不逐行 flush（也不依赖 `changed` 的合并语义）。
   - 行箭头（`home.row.*.left` / `*.right`）走平滑滚动：点击那一刻 `flick.content-x`
     还没变（动画要等 tick），所以判定它们是否 dead 时看的是**箭头所在行的点击计数**
     （`CardRow.scroll-requests`，在箭头的 `clicked` 处理器里同帧 +1，随
     `home-row-scroll-activity` 上报），而不是恢复后的滚动偏移。判据是“这次点击
     **交出了滚动请求**”——也就是箭头 `clicked` 处理器真的跑了：该行计数点完比点前
     多 = `changed:true`，反之 = dead。只比**这一箭头所在行**（按 id 取 `row-key`），
     且只看**增大**：别的行的计数变化不会算到它头上，计数变小（行组件被模型重建）
     也不当作交出了滚动请求。边界：箭头本身显示不显示已经由 `can-scroll`
     控制（`arrow-left-on` / `arrow-right-on`，不可滚动的箭头不登记进 `targets`），
     所以这一项只能识别出“回调断了”那种真死，看不到滚动方向 / 距离是否合理；
   - `audio_restored`：**扫描结束时音量 / 静音与扫描前一致**。扫描会点到
     音量 / 静音，扫完会把两者改回去；`true` = 一致（包括根本没改过、无需恢复的
     库页 / 搜索页 / 详情页），`false` = 扫描结束后仍与扫描前不同（真机上出现就是 bug，
     同时日志里会有一条 `交互扫描改了音量 / 静音，恢复后仍与扫描前不同` 的 warn）。

**恢复器的边界**（知道这些才好判断 `sweep` 的结果）：

- 恢复是「把状态写回扫描前」，所以它会**盖掉扫描期间真实发生的变化**：后台刷新刚落地
  的库 / 首页数据、搜索词改动、横幅、登录状态变化，扫描结束后都回到扫描开始时的样子。
  要看那些变化，请在扫描之后重新取一次 `view` / `targets`，不要在扫描期间同时操作。
- **不恢复**的项目：键盘焦点与焦点层（`focus` / `focus_layer`）、首页纵向滚动
  （`flick.content-y`）、播放页的会话与播放进度、悬停 / 放大态、媒体库与搜索页网格的
  纵向滚动位置。`sweep` 自己不会动它们（不走滚轮、不按键、不拖拽），但**点击**会：
  点卡片会把键盘焦点挪过去，点箭头会改行内横向滚动（这一项已经恢复，见上）；
  点库标签会换库，`set_library` 会把媒体库网格的纵向滚动归零（换库本来就要回到顶部）。
  播放页的**会话内副作用也不会被恢复**：播放 / 暂停状态（点 `player.play-pause`）、
  seek 后的位置（点进度条 / `player.seek-*`）、倍速（`player.rate`）扫完就停在点击后
  的状态。它们只影响本次观看，不写服务端记录，所以不进不点击清单（但体检完要自己
  把暂停 / 位置 / 倍速调回去）。
- 播放页不会重开会话：恢复的判据仍是「页面**与路由**都回到扫描前」，
  但 `player.back` 在「不点击清单」里（点它就必然离开会话，而唯一的“恢复”是重新
  `play`：替用户结束旧会话、重新取直链、重开 mpv、按服务端续播点起播、上报 Started，
  全写进服务端记录）。不点就永远不需要恢复，也就不会重开；万一页面 / 路由还是
  错位了，恢复器**不重开播放**，直接报 `aborted:true` + `abort_reason`（原因里会写明
  “不会重开播放会话”），不在错位状态上继续扫。播放页不能靠“外壳回到播放页就算恢复”：
  路由可能留在下层（`page=3;route=Some(Home)`），后半目标全在错位状态上点——扫出一堆
  假 dead（progress / seek-forward / subtitles / time / fullscreen），而报告里
  `aborted:false`、`restored:false` 一个也没有。扫描期间从别处（首页 hero / 详情页）
  点开的播放器由上层（`nova-app`）在扫描结束后收掉；音量 / 静音另由 `audio_restored` 报告。

4. 只看"死按钮"，适合 CI / 人工核对：

   ```bash
   printf '{"cmd":"dead"}\n' | socat - UNIX-CONNECT:/tmp/t.sock
   ```

5. 单独复现某个按钮：先 `hover` 再 `click`，然后用 `view` 看状态有没有变。

   ```bash
   printf '{"cmd":"click","target":"library.sort"}\n' | socat - UNIX-CONNECT:/tmp/t.sock
   printf '{"cmd":"view"}\n' | socat - UNIX-CONNECT:/tmp/t.sock   # library.sort 变了没有
   ```

**空表单不会真的联网**：用户名为空时手动点 `dialog.connect` 只会在错误区留下
「请填写用户名」；地址为空 / 不合规时按钮本身是禁用态、不在
`targets` 里，也就不会被点到。这条提示会在**用户名改成有效值后立刻消失**（用户编辑回调清掉
`MissingUser`），不用再点一次「连接」；把名字删空 / 只剩空格时提示会**留着**；密码留空是
合法输入（Emby / Jellyfin 允许空密码账号）。

**不点击清单**（`SWEEP_NEVER_CLICK`）：里面列的目标 `sweep` 一律
**跳过不点**。静态条目按「精确 id」与「前缀」两段登记（另有一条**按状态**判断的
规则，见下面的「错误卡状态」），理由不同：

- `dialog.connect`：提交回调在上层（`nova-app` 的 `Shell::submit_add_server`）是真的去连
  `address` 指向的服务器；对话框用 Ctrl+N 打开时会预填最近服务器的地址 / 用户名（密码
  从不存，所以是空），于是体检一次就是一次**真实登录尝试**；
- `player.back`：点下去必然离开播放会话（`player_exit` → 上层交 `Exit`），而恢复器
  不能凭空重建 mpv：唯一的“恢复”是重新 `play`——替用户结束原会话（`session_seq+1`）、
  在 UI 线程上 `block_on` 取直链、重开 mpv、按服务端续播点起播、上报 Started。**sweep
  不发起会话级副作用：登录、结束会话、重开会话、改轨道或偏好**——它只验证界面，会话
  语义不属于界面状态，这条目标的有效性靠手动 `click {"target":"player.back"}` 与真机
  体检（按它 → 回下层页面 → 服务端会话结束）验证，而不是靠扫描；
- `player.retry`（错误卡上的「重试」）：`Player::retry` 在 `request == None` 时走
  `begin()`：先 `end_session(Switch)`、`session_seq+1`，再重新上报 Started——没点就
  已经“重开了一个会话”，与 `player.back` 同一类副作用，同样靠手动 `click` 验证；
- `player.menu.audio.*` / `player.menu.subtitle.*`（按**前缀**匹配）：菜单行点下去会
  `close_menus()`，选中某条轨道还会写偏好（`remember_language` / `remember_subtitle_off`）
  并上报一次 `TrackChange`，三件都撤不回来；而且菜单一关，清单里后面那些菜单行的坐标
  就落到画面上，扫出一堆假 dead。同一前缀里的 `player.menu.subtitle.external`
  （「加载外挂字幕…」）还会弹**系统文件对话框**并等一个没人点的回执，同样不点。
- `settings.scrape.toggle`：设置页的刮削开关会写用户偏好（`prefs.scrape_enabled`），
  恢复器撤不回来，扫描不该替用户改设置；手动 `click` 与真机验收照常可用；
- `settings.key.save` / `settings.key.delete`（精确 id）：写系统密钥环（`tmdb/api-key`），
  删除还会清掉全部 TMDB 刮削行与图片文件——两条都是不可撤销的写操作，
  **不要**在 `sweep` 里点；手动验证见 `docs/testing.md` 的两段式真机流程。内置 key 的
  构建里这两个目标根本不存在（key 区整块不实例化），`settings.key.input` 也不存在；
  扫描清单按**实际目标 id** 匹配，不假设槽号；
- `detail.credit.*` / `settings.credit.*`（按**前缀**匹配）：署名 / 许可链接点下去会
  拉起浏览器（Linux/BSD `xdg-open`、macOS `open`、Windows `rundll32`）。它不改任何持久状态，但扫描不该在体检时给用户开一堆窗口，
  而且恢复器也关不掉它们；
- `detail.episode.*`（按**前缀**匹配）：选集面板里的集行，点下去**直接起播这一集**
  （`play_episode` → `Shell::play`：取直链、开 mpv、按续播点起播、上报 Started），
  同样撤不回来——恢复器没法把会话“退回”到没播过。集行可以在详情页上手动
  `click {"target":"detail.episode.2"}` 验证，但**不要**在 `sweep` 里点。
  季**选项**行（`detail.season.option.N`，按前缀匹配）也不是纯界面操作：点下去会发
  切季回调，上层 `Shell::load_season` 立刻按缓存换集、联网时还会**拉这一季的集并写
  缓存**，恢复器回不去（旧一季的集列表已经被替换）。所以整类跳过。季选择器**入口**
  （`detail.season`）只展开 / 收起菜单，是纯界面操作，照常扫；`sweep` 会把季菜单的
  展开态一起快照 / 恢复（`ViewSnapshot.detail_season_open`），点完入口不会把菜单留在
  屏幕上（也就不会让后面的目标坐标错位）。

结果里它们照样出现，带 `skipped:true`、`changed:false`，不算 dead、也不进 `dead` 命令的
`results`。要验证行为，请手动 `click {"target":"..."}`（或者直接用人点）。

**错误卡状态下，会触发重试的目标一律跳过**（`SWEEP_SKIP_ON_PLAYER_ERROR`）。播放页处于错误卡（`player.error` 非空）时，`player.play-pause` 与
`player.center-play` 都走 `player_play_pause`，而它在错误态下**直接转
`player_retry`**：`Player::retry` 在 `request == None` 时先 `end_session(Switch)`、
`session_seq+1`，再重新上报 Started——点一下「播放」就是「结束会话 + 重开会话」，
与清单里的 `player.retry` 等价。这两个键**不能写进静态清单**：非错误态下它们只是
播放 / 暂停，必须照常扫；所以判据是**扫描当时的状态**，每轮现读。同理，键盘上的
播放 / 暂停键（错误卡上 = 「重试」，见 `ui-architecture.md` 的键位表）也不该按，
但键盘不是扫描目标（`sweep` 只用坐标点击）。加新目标时两层判据都要想：不可撤销的
写进清单，只在特定状态下会落到重试的写成状态规则。

清单这么短是有原因的：其余“有副作用”的点击（播放 / 全屏 / 音量 / 静音 / 切库 / 切排序）
都能在扫描后恢复或不影响用户数据（播放 / 暂停状态、seek 后的位置、倍速不会被恢复，见
上面的「不恢复」列表）；登录会在服务端留下记录（还可能写库）、离开播放页会结束用户
正在看的会话、改轨道会写偏好并上报，只能由人决定。新增目标时如果它也不可撤销，就加进
这份清单，并在文档里写明理由。

**对话框开关状态保证一致，字段在每轮恢复时复位**：扫描前开着就扫完还开着
（每轮恢复都按快照重开，字段 / 焦点 / 状态机复位），扫描前没开就扫完仍然关着——提前
收尾 / 点击失败的路径跳过了某一轮恢复时，`sweep` 收尾会再对齐一次。**不能点
`dialog.connect`**：它发起真实登录，失败结果在扫描**结束之后**落地，
`set_add_server_error` 把错误写进恢复出来的那个开着的对话框（`AddServerView::fail`
不改 `open`）——于是下一次 `sweep` 扫到的全是 `dialog.*`，还会再点一次「连接」。
两条闸合起来才挡得住：不点 connect（不产生登录）+ 收尾对齐开关状态；
**对话框关着时收到的连接失败会被静默丢弃，只记日志**，
不会点亮一个没人打开的框，也不会把错误留给下一次扫描。

**`sweep` 还是会点「播放」「全屏」这类有副作用的按钮**（播放页的 `player.back` /
`player.retry` / 菜单行，以及错误卡状态下的 `player.play-pause` / `player.center-play`
除外，它们在不点击清单或状态规则里）：全屏会被恢复、对话框开关按扫描前
对齐，但播放 / 暂停状态、seek 后的位置、倍速会停在点击后的值，**连接的服务器 / 写盘
操作也不会被撤销**（除了上面清单里的登录、会话结束 / 重开与轨道偏好）。在真实服务器上
跑之前先想清楚（或者只 `click` 具体目标）。

## 典型用法

**"首页为什么是黑的"**（真实踩过的坑）：

```bash
nova-desktop --debug-socket /tmp/nova.sock &
printf '{"cmd":"view"}\n' | socat - UNIX-CONNECT:/tmp/nova.sock      # 数据在不在？
printf '{"cmd":"screenshot","path":"/tmp/a.png"}\n' | socat - UNIX-CONNECT:/tmp/nova.sock
```

数据在但画面黑 → 渲染层问题（当时是 mpv 无条件画到窗口上盖掉了界面）。

**验证某个页面**：

```bash
printf '{"cmd":"open","item":"196390"}\n' | socat - UNIX-CONNECT:/tmp/nova.sock
sleep 1
printf '{"cmd":"screenshot","path":"/tmp/detail.png"}\n' | socat - UNIX-CONNECT:/tmp/nova.sock
```

## 用 `click` / `sweep` 排查"按钮点了没反应"

### 先唤醒，再点

播放页的控制层 **3 秒无输入就自动隐藏**，隐藏后 `targets` 是空的——这时候去
`click {"target":"player.play-pause"}` 会得到 `unknown target`，看起来像"按钮不存在"。
先发一个按键把控制层叫醒，再点：

```bash
printf '{"cmd":"key","key":"Down"}\n{"cmd":"targets"}\n' | socat - UNIX-CONNECT:$SOCK
printf '{"cmd":"click","x":101,"y":619}\n'                            | socat - UNIX-CONNECT:$SOCK
```

用 `key Down` 唤醒是安全的：控制层**隐藏时**第一下 `↑` / `↓` **只唤醒、不改音量**
。控制层**可见时**
`↑` / `↓` 才是音量 ±5%。`←` / `→` 的快进快退、`Space` 的暂停在隐藏时仍直接生效，
所以拿它们唤醒会**带**上 seek / 暂停副作用——只想唤醒就用 `Down`（或 `Up`）。

**`hover` 同样要先唤醒**（实测过一次误判）：控制层隐藏时那一次 `PointerMoved` 只会
把它叫醒，控件本身当时不在命中区里，`has-hover` 没被置上——看起来就像"hover 不生效"。
真机鼠标没问题，因为移动是一串事件。播放页验证悬停（音量滑杆展开）的完整序列：

```bash
printf '{"cmd":"key","key":"Down"}\n{"cmd":"hover","target":"player.mute"}\n{"cmd":"targets"}\n' \
  | socat - UNIX-CONNECT:$SOCK     # targets 里应出现 player.volume（收起时宽 0，不登记）
```

### 判断"有没有生效"要用即时状态，不要读 `state.player`

`view` 里的 `player` 字段读的是**即时视图**（`Player::live_view`）。
`UiState.player` 受 `VIEW_INTERVAL` 节流、只在
`set_player` 时更新——播放中读它会得到 `playing: false`，据此下结论会得到
**完全相反**的判断（我就因此误判过"播放器所有按钮点不动"）。

判断播放是否真的在跑，两个可靠信号：

1. `view` 的 `player.position_ms` 在两秒后是否增长（暂停时不增长）；
2. `targets` 里 `player.progress` 的 `label`（形如 `"0:07 / 1:54:57"`）是否在走。

### 已验证的一次完整点击链

```
playing=True  pos=6   → 点 play-pause
playing=False pos=6   → 两秒后 pos 仍是 6（确实暂停了）
playing=False pos=6   → 再点一次
playing=True  pos=8   → 恢复播放
                      → 点 back：route 从 Player 变回 Home
```

## 播放验收：`play` / `open` + `key Enter` → `wait` → `view` + `metrics` → `screenshot`

播放没有启动参数（没有 `--play` / `--capture`），验收全靠调试通道这几步。真机约束
（真实数据目录、`flock`、不登录、只播 3–5 秒、播前记续播点）见 `docs/testing.md`：

```bash
SOCK=/tmp/nova.sock
./target/release/nova-desktop --debug-socket $SOCK &
printf '{"cmd":"resize","width":1280,"height":800}\n' | socat - UNIX-CONNECT:$SOCK

# 1. 打开条目详情（剧集要再点一集，电影直接按 Enter）
printf '{"cmd":"open","item":"6489"}\n' | socat - UNIX-CONNECT:$SOCK
printf '{"cmd":"wait","ms":800}\n'      | socat - UNIX-CONNECT:$SOCK

# 2. 起播前先确认焦点在播放入口（view.detail.playable / play_target / play_label），
#    再按 Enter —— Enter 播的是**焦点所在的条目**，不是"屏幕上看起来"的那张卡
printf '{"cmd":"view"}\n'          | socat - UNIX-CONNECT:$SOCK
printf '{"cmd":"key","key":"Enter"}\n' | socat - UNIX-CONNECT:$SOCK
printf '{"cmd":"wait","ms":3000}\n'    | socat - UNIX-CONNECT:$SOCK

# 3. 看播放页即时状态：playing=true、position_ms 在涨、error 为空；
#    再看量化指标（首帧 / 编码 / 丢帧 / 缓冲 / 画面）
printf '{"cmd":"view"}\n'    | socat - UNIX-CONNECT:$SOCK
printf '{"cmd":"metrics"}\n' | socat - UNIX-CONNECT:$SOCK
# 想一步拿到量化结论（原 --capture）：播够 5 秒回读并判定
# printf '{"cmd":"capture","seconds":5,"path":"/tmp/player.png"}\n' | socat - UNIX-CONNECT:$SOCK

# 4. 出图（960 宽交给后续缩放；这里存原图）
printf '{"cmd":"screenshot","path":"/tmp/player.png"}\n' | socat - UNIX-CONNECT:$SOCK

# 5. 收尾：Esc 退出播放会话（提交进度），再 quit 结束进程
printf '{"cmd":"key","key":"Escape"}\n' | socat - UNIX-CONNECT:$SOCK
printf '{"cmd":"quit"}\n'               | socat - UNIX-CONNECT:$SOCK
```

要点：

- **按 Enter 前先 `view`**：`detail.playable` 为假（没有播放入口）时按 Enter 不会起播，
  这时先修数据 / 换条目，不要把"没反应"当成播放 bug。
- **`position_ms` 增长**才是"真的在播"；`player.playing` 单个字段可能被 8ms 一拍的状态
  抖动骗到，两个一起看。
- 只想点按钮而不是按 Enter 时用 `click {"target":"player.play-pause"}` 一类目标；细节页的
  hero 播放入口在 `targets` 里的 id 由详情页登记（`detail.play`），点之前先唤醒（见
  「先唤醒，再点」）。
- 控制层 3 秒无输入会隐藏，所以 `screenshot` 之前要么立刻拍，要么先发一个 `Down` 唤醒。
