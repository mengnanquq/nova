# Windows 无调试端口桌面验收（packaging/windows-smoke）

对**解压后的最终包** `nova-desktop.exe` 做一次真实桌面验收：

```
解压包里的 nova-desktop.exe
        │  （不带 --debug-socket；产品在 Windows 上本来就没有调试通道）
        ▼
隔离用户数据 + 内存凭据 ──► loopback Jellyfin 夹具（仅内存密码 / 令牌）
        │
        ▼
PostMessageW 定向消息（只投给本 PID 的 HWND；不经过全局输入队列 / 剪贴板）
        │
        ▼
登录 → 同步目录 → 搜索「色块校验片」→ 打开详情 → 播放 → 暂停 / 恢复 → 停止
        │
        ├─ 服务端：带认证的 Range 拉流覆盖 + 会话 Started/Progress/Stopped
        └─ 窗口：PrintWindow / GetDC(hwnd)+BitBlt 只抓目标窗口，四象限色块相位
```

这里**不**使用产品调试端口、不新增产品入口、不依赖宿主 `mpv`、不抓全桌面截图、
不写密码 / 令牌到磁盘、argv 或环境变量。夹具、素材与判定口径复用
`packaging/native-smoke/`（只读引用，不在本目录复制 / 修改）。

> 当前状态：纯函数与 CLI 装配已可在 Linux 上跑单测；**真正的 Windows 窗口 /
> 键鼠 / PrintWindow 路径尚未在本机执行**（本机无 Windows 桌面）。首次真实验收
> 必须在 Windows 交互式会话的 CI 或人工桌面上跑；在此之前不要把它当成已通过。

---

## 1. 用法

```bash
# 单测（纯标准库；无窗口、无二进制、不联网；红/绿都覆盖）
packaging/windows-smoke/windows-smoke.sh selftest

# 能力探测：不能做就精确说明缺什么，退出码 2
packaging/windows-smoke/windows-smoke.sh capability \
    --binary /path/to/unpacked/nova-desktop.exe

# 真实验收
packaging/windows-smoke/windows-smoke.sh run \
    --binary /path/to/unpacked/nova-desktop.exe \
    --report evidence.json

# Windows cmd 包装
packaging\windows-smoke\windows-smoke.cmd run --binary C:\nova\nova-desktop.exe --report evidence.json
```

`run` 参数：

| 参数 | 含义 |
|---|---|
| `--binary PATH` | 必填；解压后的最终包里的 `nova-desktop.exe` |
| `--work-dir DIR` | 可选；必须是空目录。临时根目录会建在它下面 |
| `--report FILE` | 可选；写白名单证据 JSON。不传时只打印摘要，不落证据文件。**不得放在临时根目录内**（临时根目录每次跑完必定删除） |

退出码：

| 码 | 含义 |
|---|---|
| `0` | 证据全部通过 |
| `1` | 证据不通过（UI 步骤没走通 / 拉流不完整 / 相位不符 / 抓不到窗口内容等），附原因 |
| `2` | 环境能力不足（blocked）：非 Windows、会话 0、无交互桌面、缺 OpenGL、目标窗口抓不到内容、无法取得前台 / 焦点 |
| `3` | harness 装配错误：参数不对、`--work-dir` 非空、进程起不来、签入素材 sha256 不一致 |

**blocked 永远不算通过**；不会被吞成 `0`。

---

## 2. 它证明什么 / 不证明什么

| 证明 | 依据 |
|---|---|
| 被测文件是调用者给的那份最终包 | `nova-desktop.exe --version` 首个版本行 + 文件 sha256 写进证据 |
| 产品数据没有污染真实用户目录 | `HOME` / `USERPROFILE` / `LOCALAPPDATA` / `APPDATA` / `TEMP` / `TMP` / `NOVA_DATA_DIR` 全在本次临时根目录；`NOVA_CREDENTIALS=memory`；不继承调用者 `NOVA_*` / 代理 / 疑似凭据变量 |
| 登录 / 目录 / 详情真的走了产品 UI | `PostMessageW` 把 `WM_KEYDOWN` / `WM_CHAR` / `WM_KEYUP` / `WM_MOUSEMOVE` / `WM_LBUTTON*` 只投给被测 HWND（文字的整组消息在目标 UI 线程短暂挂起期间原子入队）；夹具记录认证成功、`Views` / `Items` / 条目详情命中 |
| 产品真的拉了这段视频 | 夹具只发签入的 `clip.mp4`；带认证的 Range 请求覆盖全部字节，sha256 与 `clip_manifest.json` 一致 |
| 产品自己上报了播放会话 | `POST /Sessions/Playing`（Started）+ Progress / Stopped；位置来自真实回执 |
| 窗口里真的是这段视频 | 只抓**目标窗口客户区**；四象限平均色按「暂停回执锚点 + 单调时钟」推算的相位轮转，界面动画无法伪造 |
| 输入没有进入其他应用的输入队列 | 没有 `SendInput` / `keybd_event` / `SetCursorPos` / 剪贴板；每条消息只 `PostMessageW` 给本 PID 的 HWND，发送前还校验前台 / 焦点归属，失败立即 blocked |
| 没有把桌面截进来 | 只 `PrintWindow(hwnd)` 或 `GetDC(hwnd)+BitBlt`；代码里没有全桌面 DC / 桌面窗口截图路径，目标 HWND 是桌面 / Shell 时直接拒绝 |
| 凭据没有落盘 | 夹具密码 / 令牌只在内存；扫临时根目录里的原值与 `api_key=` / `Bearer ` 等标记；扫描完整且零命中才算通过，命中整目录立即删除 |

| 不证明 | 说明 |
|---|---|
| 正式安装器 / 其他构建 | 只对传入的 `nova-desktop.exe` 负责；安装器、MSIX、其他 profile 要各自跑 |
| 真实 Jellyfin 协议兼容性 | 夹具只实现 Nova 客户端实际会打的端点；真实服务端由 `scripts/jellyfin-dev.sh` + live 用例覆盖 |
| 硬件解码 / 性能 / 长时间稳定性 / HDR / 多音轨 | 不属于本冒烟；这里只回答「这一份构建能不能在 Windows 窗口里播完这一条合成片」 |
| 无交互桌面的 runner / 会话 0 / 锁屏 | 直接 blocked(2)，不会建议用虚拟显示器或改产品来绕过 |

---

## 3. Windows 前置条件与 blocked 语义

真实执行要求：

- Windows 10/11 交互式用户会话，`ProcessIdToSessionId != 0`；
- `OpenInputDesktop` 成功（有可访问的输入桌面；锁屏 / 服务会话不算）；
- `opengl32.dll` 可加载且 `wglCreateContext` 存在（产品在 Windows 上要求桌面
  OpenGL 3.2）；
- 目标窗口能被 `PrintWindow(PW_RENDERFULLCONTENT)` 或 `GetDC(hwnd)+BitBlt`
  采到**非全黑**内容；
- 能把被测窗口置为前台并取得键盘焦点；
- 产品的 winit 消息泵会处理 `PostMessageW` 投递的 `WM_KEYDOWN` / `WM_CHAR` /
  `WM_KEYUP`，且 Slint 的 `TextInput` 确实持有焦点。文字由**我们投的**
  `WM_CHAR` 提供；每个字符的三条消息在目标窗口所属 UI 线程被短暂挂起期间一次
  投完（`win32.post_atomic`），因此不会出现“按键先被取走、字符后到”的窗口。
  挂起只针对被测进程自己的窗口线程（`GetWindowThreadProcessId` + pid 校验），
  期间只调 `PostMessageW`，不是全局输入、不抢前台。打开对话框后还会点一次
  地址输入框、用产品自己画的聚焦边框确认焦点；任一步失败都 blocked，
  **不会**退回 `SendInput` / 剪贴板，也**不会**退回无保护的裸投递。

任何一条不满足都返回 `2`，并在 `reasons` 里写精确原因，例如：

- `当前进程在会话 0（服务会话）...`
- `OpenInputDesktop 失败：当前会话没有可访问的交互式输入桌面...`
- `opengl32.dll / wglCreateContext 不可用...`
- `采不到目标窗口像素（PrintWindow / GetDC(hwnd)+BitBlt 都拿不到内容）...`
- `无法把被测窗口置为前台：当前前台窗口不属于被测 PID...`
- `定向点击没有打开“连接服务器”对话框...`
- `定向输入（PostMessage WM_SETFOCUS + WM_KEYDOWN/WM_CHAR/WM_KEYUP，整组在目标 UI 线程挂起期间入队）没有到达产品...`
- `只能在 Windows 交互式桌面上运行；当前系统不是 Windows...`

**不会**用全桌面截图、虚拟显示器、改产品入口或放宽判定来把 blocked 变成通过。

---

## 4. 驱动细节（为什么没有调试端口也能点）

产品在 Windows 上没有 `--debug-socket` 路径（传入会显式失败但窗口照常运行），
所以驱动只用**发布构建本来就有**的视觉入口与键盘入口，且**所有事件都定向到
被测 HWND**：

| 步骤 | 输入 | 源码依据 |
|---|---|---|
| 打开连接对话框 | 在目标窗口画面下半部找最大的 accent（`#E50914`）矩形，`WM_MOUSEMOVE` + `WM_LBUTTONDOWN/UP` 点击其中心；点击前后各抓一帧，画面没变就 blocked | `empty_state.slint` 主按钮 / `theme.slint` |
| 聚焦地址框 | 点一下对话框里的地址输入框，读产品自己画的聚焦边框（`address-input.has-focus ? Theme.accent`）确认 | `components/add_server.slint` |
| 登录 | 定向 `WM_CHAR` 地址 → `Tab` → 用户名 → `Tab` → 密码 → `Return` | `components/add_server.slint`；`pages/app.rs` 的 `ConnectServer` |
| 搜索 | 点击目标窗口顶栏搜索图标 → 定向 `WM_CHAR` 文本 → `Return` | `navbar.slint`；搜索框 `Enter` 提交 |
| 进结果 | `Down` → `Return` | 搜索结果网格焦点 |
| 开详情 / 播放 | 详情页 `Return` | `activate_detail` / `play_current` |
| 暂停 / 恢复 | `Space` | 播放器快捷键 |
| 停止 | `Esc` | 返回 / 结束会话 |

键盘消息不是 `SendInput`：`PostMessageW` 只把消息排进目标 HWND 的队列，不进入
前台窗口的全局输入队列。每条键盘消息前先补一条 `WM_SETFOCUS`（winit 只在收到它
时才把窗口标成 focused）。

**文字（登录框三个字段、搜索框）= 一个字符三条消息，整组原子入队**：
`WM_KEYDOWN`（真实 VK：`VkKeyScanW` 低字节 + `MapVirtualKeyW` 扫描码）→
我们自己的 `WM_CHAR`（**文字来源**）→ `WM_KEYUP`。三条消息在目标窗口所属 UI
线程**被挂起期间**一次投完（`post_atomic`：`GetWindowThreadProcessId` 拿 tid 并
核对 pid → `OpenThread(THREAD_SUSPEND_RESUME)` → `SuspendThread` → 三条
`PostMessageW` → `ResumeThread`（在 `finally` 里）→ `CloseHandle`）。投完一个
字符再向同一目标 HWND 发一条 `WM_NULL` 同步屏障（`SendMessageTimeoutW` +
`SMTO_BLOCK|SMTO_ABORTIFHUNG`，2 s 超时即 blocked）做限流与健康检查。导航键
（`Tab` / `Return` / `Esc` / `Space` / `Down`）的 `WM_KEYDOWN` + `WM_KEYUP` 也走
同一个原子路径。

为什么是“我们投 `WM_CHAR`”（真机证据）：曾经改成“一个字符只投一条
`WM_KEYDOWN`（wParam=`VK_PACKET`，UTF-16 码元放在 lParam 的 bit16-31），让被测
进程自己的 `TranslateMessage` 生成那条 `WM_CHAR`”。这个方案在 Wine 上逐字符
正确（真 `PeekMessageW`/`TranslateMessage` + 照搬 `keyboard.rs` 配对逻辑的模拟），
但**在真实 Windows Server 2025 上被否证**：run 47056576819 里夹具收到 **0 个
请求、0 次登录尝试**，连地址都没输进去——真机的 `TranslateMessage` 不从
`PostMessage` 投的消息里取 VK_PACKET 的码元（那是内核输入包里的数据，
`SendInput(KEYEVENTF_UNICODE)` 才有）。旧的三消息方案则是 run 47040090400 /
47047289886 都 15/15。

为什么必须原子（run 47043357661 的根因）：winit 的 `KeyEventBuilder` 处理
`WM_KEYDOWN` 时用 `PeekMessageW(hwnd, WM_KEYFIRST..WM_KEYLAST)` 看下一条**按键
消息**，只有紧跟 `WM_CHAR` 才把字符挂到这个按键事件上；否则它立刻 finalize 一个
没有文字的事件，随后到达的 `WM_CHAR` 因为 `event_info` 为空被当成 IME 消息丢掉。
三条消息是三次 `PostMessageW`，在 llvmpipe 占满 CPU 的 runner 上，产品线程偶尔
就会在中间把 `WM_KEYDOWN` 取走 → **丢字**（run 47043357661：attempts=1、
failures=1，地址里的 `:` 却是对的，说明丢的是密码里的某个字符）。把三条消息放在
目标线程被挂起的时间窗里投，产品线程恢复后看到的一定是完整的一组。

挂起方案的风险评估：

- 挂起的是**被测进程自己的**窗口线程（`GetWindowThreadProcessId` 同时拿 tid 与
  pid 并核对，tid 是本进程线程时直接拒绝），不是全局输入、不抢前台、不改键位
  状态；日志 / 报告里只有计数，没有 tid。
- `SuspendThread` 由内核用 IPI 让目标处理器在下一次返回用户态之前停下，因此
  暂停期间目标**不会**在持有内核锁的状态下停住；用户态锁（堆锁 / SRW）可能被
  短暂持有，但我们暂停期间只调 `PostMessageW`（由 win32k 直接入队，不需要目标
  线程配合），也不发 `SendMessage`、不读目标进程内存，所以不会因为那些锁死锁。
- `SuspendThread` 是**异步生效**的（内核把挂起计数加上、IPI 送达后才真正停下），
  所以投递前先 `SUSPEND_SETTLE_S = 0.5 ms` 让目标停下来（实测挂起时延在微秒级，
  这里留两个数量级余量）。这个余量不是形式化证明，是本方案剩下的唯一窄窗口。
- `ResumeThread` 写在 `finally` 里，异常路径也一定恢复；失败会重试
  `RESUME_ATTEMPTS = 3` 次，仍失败才报错（进程由 Session 收尾时终止）。
- 任何一步（`OpenThread` / `SuspendThread` / `PostMessageW`）失败都直接抛
  `FocusBlocked` → 上层判 blocked，**不**退回到无保护的裸投递。
- 没有更好的严格定向方案：`SendMessageTimeoutW(WM_NULL)` 屏障只是启发式（发送
  消息可能先于已投递消息被处理），`SendMessage` 投按键会被目标线程在取消息时
  乱序执行，钩子 / 调试通道都被本 harness 的硬约束禁止；所以“挂起目标 UI 线程
  + 只投 `PostMessageW`”是唯一能保证三条消息“先全部入队、再被处理”的定向手段。

地址必须带 `http://`：产品的 `validate_address`（`crates/nova-ui/src/viewmodel/
add_server.rs`）要求 `://`，`can_submit()` 不合法就禁用“连接”，所以 `:`
**必须**能可靠输入——它的文字同样来自我们投的 `WM_CHAR`，与宿主真实键盘是否按
Shift 无关。临时密码也收窄成小写字母 + 数字（`PASSWORD_ALPHABET`）。

鼠标点击必须先发 `WM_MOUSEMOVE`：Slint 的 winit 适配层用**最近一次
`CursorMoved`** 给鼠标事件定位（`winitwindowadapter.rs` 的 `MouseInput` 分支读
`self.cursor_pos`），只发按下 / 抬起会落到窗口左上角。点击坐标在目标客户区内，
并先校验该点下方的根窗口就是目标 HWND；失败直接 blocked，不盲点、不重试到别的
窗口。

真实 Windows 会话里若产品收不到字符，夹具会记录 0 次登录尝试，driver 判 blocked
并写出夹具请求数与地址框聚焦观察结果。

窗口选择只接受**本 PID**、可见、无 owner、客户区非空、标题 `nova-desktop*`
（Slint 默认标题来自 exe 文件名）或 winit 类名 `Window Class` 的顶层窗口；多个
候选取客户区最大。桌面 / Shell 句柄一律拒绝。

### 为什么位置锚点不是引擎自报

Windows 上没有调试通道可以读引擎 `position`。这里用：

1. 播放后按一次 `Space` 暂停，等夹具收到**暂停时的真实 `position_ms`**；
2. 再按 `Space` 恢复，记本地单调时钟 `t_mono`；
3. 采样时用 `anchor.position_ms + (now - anchor.t_mono) * 1000` 外推，并在
   相位边界前后 `PHASE_GUARD_MS = 300ms` 内不做颜色判定。

恢复回执若在 2 秒内没到，退化用「暂停回执位置 + 恢复按键时刻」作锚点；两种
情况都只影响相位外推，不会把缺失的服务端证据补成通过。

---

## 5. 证据 JSON（白名单）

`--report FILE` 只写以下顶层键：`schema` / `verdict` / `run` / `fixture` /
`samples` / `expect`。`run` / `samples` 等子结构也有字段白名单，额外字段直接
拒绝写入（`ReportNotSafe`，退出码 `1`）。登录失败时 `run.failure` 会多一个
`diagnostics` 子对象（`attempts` / `successes` / `failures` / `user_match` /
`pw_length_match` / `pw_length_delta` / `pw_first_mismatch`）：只有计数、布尔、
长度差与下标，没有密码或用户名原文。写盘前还会再扫一遍：

- 本次运行的内存密码 / 令牌原值；
- `http://` / `https://`（不记录夹具 URL / 端口）；
- `\\Users\\` / `\Users\` 与本次临时根路径（不记录用户目录 / 绝对路径）；
- `api_key=` / `Bearer ` / `X-Emby-Token` 等凭据标记。

只保留：计数、位置、颜色、窗口 / 视频尺寸、布尔、版本行、sha256、相对文件名。
临时根目录（产品日志 / DB / 缓存 / 截图缓冲）每次跑完都删除，没有保留选项；
`--report` 也不能写进这个目录。

15 项检查（全部为真才 `passed`）：

| id | 含义 |
|---|---|
| `binary_identity` | 版本行以 `nova-desktop ` 开头 + sha256 存在 |
| `isolation` | 数据目录 / HOME / TEMP 都在临时根内；`credentials=memory`；无 `NOVA_*` 继承；未使用调试通道；只连回环 |
| `platform_evidence` | Windows；非会话 0；交互桌面；OpenGL 可用；输入为 `PostMessage` 定向；无全桌面截图 |
| `window_owned` | 窗口属于本 PID；非桌面；前台 / 焦点曾成功且抓取失败数为 0 |
| `login` | 夹具认证成功，且无令牌探针被 401 拒绝 |
| `catalog` | `Views` / `Items` / 条目详情都命中夹具 |
| `stream_served` | Range 拉流覆盖全部签入字节，sha256 一致，且认证走真实路径 |
| `session_reported` | Started 命中本条目；Progress 有位置；Stopped 存在 |
| `window_pixels` | ≥3 个有效样本，窗口尺寸非零 |
| `video_frames` | 视频区域非全黑 / 方差足够 |
| `position_advance` | 位置单调推进 ≥ 2 秒 |
| `frames_change` | 四象限颜色在采样窗口内有变化（冻结帧判负） |
| `expected_color_phases` | ≥3 个有效样本颜色符合期望相位，且覆盖 ≥2 个相位 |
| `not_gui_only_motion` | 传输层或画面层至少一条成立 |
| `no_secret_leak` | 临时目录扫描无凭据原值 / 标记 |

代码以 `driver/evidence.py` 的 `checks` 为准；任何一项失败都会写进
`verdict.reasons`，且退出码为 `1`。

颜色判定与 `native-smoke` 同口径：四象限探针避开中心暂停图标和上下控制层；
颜色归类到调色板最近色，最近 / 次近差 < `30` 或距离 > `60` 记为分不清；
只有 `phase_usable` 的样本参与颜色判定。

---

## 6. 单测覆盖（Linux 可跑）

```bash
packaging/windows-smoke/windows-smoke.sh selftest
```

- `test_window_probe.py`：只选本 PID / 可见 / 无 owner / 非桌面；其他 PID、
  桌面句柄、隐藏窗口、控制台类名全部拒绝；BGRA 解码、裁剪、四象限均值、颜色
  分类、相位守卫、位置外推 / clamp。
- `test_evidence.py`：完整证据判绿；全黑、桌面截图、会话 0、前台丢失、抓取失败、
  错误相位、单相位、冻结帧、拉流不完整、无认证、无令牌探针、位置不推进、缺
  Stopped、缺目录请求、泄漏、调试通道、错误二进制逐项判红。
- `test_isolation.py`：环境清洗、临时根目录、回环判定、脱敏、泄漏扫描、命中删除
  整目录、大文件跨块命中、不可读文件判不完整、报告禁止 token。
- `test_report.py`：白名单字段、额外字段拒绝、凭据 / URL / 路径阻止写盘、标签不误伤。
- `test_win32.py`：`WM_KEY*` lParam 位域、前台 / 焦点门控、点击归属、搜索图标坐标、
  accent 按钮检测、非 Windows 后端拒绝。
- `test_input_sequence.py`：按 winit 的读法钉住消息序列——导航键 `WM_KEYDOWN` 带
  扫描码且 repeat=0、`WM_KEYUP` 的 previous/transition 位；文字是
  `WM_KEYDOWN` → 我们自己的 `WM_CHAR` → `WM_KEYUP` 三条一组（wParam 是真实 VK
  / 码元），`character_key` 走 `VkKeyScanW`+`MapVirtualKeyW` 且布局没有该字符时
  退回 `VK_PACKET`；`post_atomic` 的顺序是 open → suspend → 三条 post →
  resume → close，挂起期间不许有别的动作，`post` 抛异常也一定 resume，
  open / suspend / resume 失败一律 blocked 且不退化为裸投递，tid 不属于被测 pid
  或等于本进程线程时拒绝挂起；`OpenThread` / `SuspendThread` / `ResumeThread` /
  `CloseHandle` 的 ctypes 原型静态钉住（句柄必须 `wintypes.HANDLE` = `c_void_p`，
  不能用 `int` / `c_uint32` 截断，返回值必须是 `DWORD`）；每字符一次 `WM_NULL`
  屏障；屏障失败 / 目标不是本 PID 时 blocked；点击必须先 `WM_MOUSEMOVE`、对话框
  地址框坐标与聚焦边框判定、点击后画面未变即 blocked。
- `test_login_wait.py`：登录等待与失败诊断——401 之后按“尝试数停滞”提前收尾
  （不傻等 60s）、失败不重试、诊断只含计数 / 布尔 / 长度差 / 下标、进程退出报
  `exit=`。
- `test_delivery_contract.py`：静态钉住无全局输入 / 无桌面截图 / 文字是
  `WM_KEYDOWN`+`WM_CHAR`+`WM_KEYUP` 一组、投递必须经过 `post_atomic`（裸投
  `PostMessageW` 只允许出现在 `_post` 与焦点 / 屏障辅助里）、`post_atomic` 里
  挂起在投递之前、恢复写在 `finally`、没有 `except` 兜底成裸投；
  `SendMessageTimeoutW` 只允许在 `_flush` 里发 `WM_NULL`、密码字母表不需要
  Shift、无保留选项、报告不得在临时根目录、`close()` 必删私有根。
- `test_cli.py`：非 Windows / 缺二进制 blocked、`--work-dir` 非空装配错误、
  `--keep` 不是选项、只删私有子目录、`Win32()` 非 Windows 拒绝。
- `test_fixture_contract.py`：签入素材 sha256 与 manifest 一致；夹具拒绝无令牌
  请求，summary 不含密码 / 令牌 / URL。

---

## 7. 已知限制 / 首次 CI 要盯的点

1. **本机未执行 Windows 路径**：`win32.py` 的 `PrintWindow` / `BitBlt` /
   `PostMessageW` / 焦点校验只做了代码审查、静态契约与 Linux 桩化单测（消息序列）；
   首次 Windows CI 失败时先看 `capability` 的 `reasons`，再按 `run` 的
   `failure.stage` 定位。
2. **对话框布局是常数**：地址框坐标与聚焦边框判定依赖 `add_server.slint` 的
   `440px` 面板 / `space-6` / `input-height`；改了对话框布局必须同步
   `win32.DIALOG_*`（`windows_smoke` 的 `ADDRESS_*` 直接复用它们）。坐标错了
   只会落在目标窗口内，不会变成全局鼠标，但聚焦判定会失败（不阻塞，只是在
   blocked 原因里如实写出“没有观察到聚焦边框”）。
3. **`WM_KEYDOWN → WM_CHAR` 的配对竞态（已修，run 47043357661）**：winit 用
   `PeekMessageW(hwnd, WM_KEYFIRST..WM_KEYLAST)` 看**下一条按键消息**
   （`keyboard.rs` 的 `next_kbd_msg`）。旧实现给每个字符背靠背投三条消息，只要
   产品线程在 `WM_KEYDOWN` 与自己那条 `WM_CHAR` 之间取走消息，结果就会变成
   「丢字 / 重字 / `TranslateMessage` 按真实键盘状态翻译出的变体字符」三种之一。
   本地用 Wine 模拟（真 `PeekMessageW`/`TranslateMessage` + 逐行照搬
   `keyboard.rs` 的配对逻辑，0~1000µs 多种节奏）复现了错误文本。
   **一度**据此改成“一个字符只投一条 `WM_KEYDOWN(VK_PACKET)`，让目标自己翻译”，
   但真机否证了它：run 47056576819 夹具收到 0 个请求、0 次登录尝试（地址都没
   进去），说明真实 Windows 的 `TranslateMessage` 并不从 `PostMessage` 投的
   `VK_PACKET` 里取码元（码元属于内核输入包，只有 `SendInput(KEYEVENTF_UNICODE)`
   才有）。现行方案：**三条消息照旧、但整组在目标窗口线程被挂起期间原子入队**
   （`post_atomic`），因此既保留了真机上唯一被验证过的文字来源（我们投的
   `WM_CHAR`），又消除了配对竞态。首次 CI 仍要盯 `run.failure.diagnostics`：
   `pw_length_delta != 0` 才是“丢字 / 重字”，`user_match=false` 是用户名问题，
   两者都为“正常”却仍 401 则说明是字符内容差异。
   **剩余风险**：`SuspendThread` 是异步生效的，投递前的 0.5 ms 余量是经验值
   而非形式化保证；真若在这个窗口里被抢跑，仍可能丢字（会被
   `pw_length_delta` 抓到，不会被误判成通过）。另一个残留点是布局：`:` 在
   US 布局上要 Shift，而我们只投“真实 VK + 自己的 `WM_CHAR`”，目标的
   `TranslateMessage` 因此可能额外生成一个不带 Shift 的字符；真机三次运行
   （47040090400 / 47047289886 / 47043357661）里地址（含 `:8080`）都完整正确，
   说明那个多余翻译字符不会变成可见文本——但这条只有运行证据，没有 API 保证。
   若它哪天真的生效，表现是地址变成 `;` → `can_submit()` 为假 → 0 个请求的
   blocked，而不是误判成通过。
4. **登录失败的诊断（只含形状）**：夹具 401 时会记录
   `auth.diagnostic = {user_match, pw_length_delta, pw_first_mismatch,
   pw_length_match}`，driver 在 401 后**不再傻等 60s**（尝试数停滞
   `LOGIN_FAILURE_GRACE_S` 秒即收尾），并把它写进 `run.failure.diagnostics`
   （白名单见 `report.ALLOWED_DIAGNOSTICS`）。这里**没有**密码 / 用户名原文，
   也**没有**字符类别序列——只有长度差、布尔与下标；要还原密码得同时拿到期望
   密码，而它只在夹具内存里。失败不自动重试，`evidence.py` 仍要求
   `failures == 0`。
5. **窗口标题依赖 exe 文件名**：Slint 默认标题取 `argv[0]` 词干，因此包里的
   文件名必须是 `nova-desktop.exe`。若 packager 改名，需要同步改
   `window_probe.choose_main_window` 的标题判据（类名 `Window Class` 仍可兜底）。
6. **Tab 焦点链**：登录对话框按「地址 → 用户名 → 密码」三跳；若产品后续插入
   可聚焦控件，`login()` 需要按实际焦点顺序调整。为了不保留任何未检查内容，
   失败时只输出脱敏后的步骤 / 类别，不保留产品日志；需要细节时应在受控环境
   复现，而不是打开保留开关。
7. **暂停锚点**：相位外推依赖暂停回执及时到达；如果播放器在暂停时不立即上报，
   会退化成「暂停位置 + 恢复按键时刻」，相位可能整体偏移。判定会因此失败而
   不是误通过。
8. **DPI / 多显示器**：点击探测用 `ClientToScreen` + `WindowFromPoint` 校验，
   但 driver 进程未显式声明 DPI awareness；首次在高 DPI runner 上跑要确认点击
   不会落到窗口外（失败会 blocked，不会乱点其他窗口）。
