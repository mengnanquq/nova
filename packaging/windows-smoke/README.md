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
| 登录 / 目录 / 详情真的走了产品 UI | `PostMessageW` 把 `WM_KEYDOWN`（文字用 `VK_PACKET` 带码元）/ `WM_KEYUP` / `WM_MOUSEMOVE` / `WM_LBUTTON*` 只投给被测 HWND；夹具记录认证成功、`Views` / `Items` / 条目详情命中 |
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
- 产品的 winit 消息泵会处理 `PostMessageW` 投递的 `WM_KEYDOWN` /
  `WM_KEYUP`，且 Slint 的 `TextInput` 确实持有焦点。文字**不自己投**
  `WM_CHAR`：每个字符只投一条 `WM_KEYDOWN`（wParam=`VK_PACKET`，UTF-16 码元放在
  扫描码字段），由被测进程自己的 `TranslateMessage` 生成那一条 `WM_CHAR`
  （winit 的 `keyboard.rs` 只在 `WM_KEYDOWN` 之后紧跟 `WM_CHAR` 时把字符挂到该
  按键事件上；由目标自己生成时，这条 `WM_CHAR` 在 `DispatchMessage` **之前**
  就已入队，因此不存在“按键先被取走、字符后到”的窗口）。打开对话框后还会点
  一次地址输入框、用产品自己画的聚焦边框确认焦点；任一步失败都 blocked，
  **不会**退回 `SendInput` / 剪贴板。

任何一条不满足都返回 `2`，并在 `reasons` 里写精确原因，例如：

- `当前进程在会话 0（服务会话）...`
- `OpenInputDesktop 失败：当前会话没有可访问的交互式输入桌面...`
- `opengl32.dll / wglCreateContext 不可用...`
- `采不到目标窗口像素（PrintWindow / GetDC(hwnd)+BitBlt 都拿不到内容）...`
- `无法把被测窗口置为前台：当前前台窗口不属于被测 PID...`
- `定向点击没有打开“连接服务器”对话框...`
- `定向输入（PostMessage WM_SETFOCUS + WM_KEYDOWN VK_PACKET）没有到达产品...`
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
| 登录 | 定向字符（`VK_PACKET`）地址 → `Tab` → 用户名 → `Tab` → 密码 → `Return` | `components/add_server.slint`；`pages/app.rs` 的 `ConnectServer` |
| 搜索 | 点击目标窗口顶栏搜索图标 → 定向字符（`VK_PACKET`）文本 → `Return` | `navbar.slint`；搜索框 `Enter` 提交 |
| 进结果 | `Down` → `Return` | 搜索结果网格焦点 |
| 开详情 / 播放 | 详情页 `Return` | `activate_detail` / `play_current` |
| 暂停 / 恢复 | `Space` | 播放器快捷键 |
| 停止 | `Esc` | 返回 / 结束会话 |

键盘消息不是 `SendInput`：`PostMessageW` 只把消息排进目标 HWND 的队列，不进入
前台窗口的全局输入队列。每条键盘消息前先补一条 `WM_SETFOCUS`（winit 只在收到它
时才把窗口标成 focused）。

**文字（登录框三个字段、搜索框）一个字符只投一条消息**：`WM_KEYDOWN`，wParam =
`VK_PACKET`，UTF-16 码元放在 lParam 的 bit16-31（和 Windows 自己的
`SendInput(KEYEVENTF_UNICODE)` 同一个布局）。投完一个字符向**同一个目标 HWND**
发一条 `WM_NULL` 同步屏障（`SendMessageTimeoutW` + `SMTO_BLOCK|SMTO_ABORTIFHUNG`，
超时 2s，超时即 blocked），让目标先把队列抽干再投下一个。导航键
（`Tab` / `Return` / `Esc` / `Space` / `Down`）仍是一条 `WM_KEYDOWN` + 一条
`WM_KEYUP`。

为什么不再自己投 `WM_CHAR`、也不紧跟着投 `WM_KEYUP`（run 47043357661 的根因）：

1. `TranslateMessage` 会对**每一条** `WM_KEYDOWN` 按**真实键盘状态**再翻译出一条
   `WM_CHAR`。我们自己补的那条 `WM_CHAR` 与它是两条独立消息，谁先被 winit 取到
   取决于投递时序：被测进程若在两条之间取走了 `WM_KEYDOWN`，字符要么变成
   `TranslateMessage` 的版本（`_` → `-`、`:` → `;`、大写 → 小写），要么一个都
   收不到（先到的 `WM_CHAR` 因为 `event_info` 为空被当成 IME 消息丢掉）。
   实测（Wine 上的等价模拟，见 §7 第 3 条）会同时出现丢字、重字、Shift 字符
   变体三种结果。
2. 改成“只有一条 `WM_KEYDOWN`”之后，`WM_CHAR` 由目标的 `TranslateMessage` 在
   `DispatchMessage` 之前投进同一个队列，winit 的 `PeekMessageW` 必定能看到它，
   投递时序不再影响结果。
3. `VK_PACKET` 的码元**不经过**键盘布局 / Shift 翻译，所以 `: _ / 大写 CJK`
   都能原样到达；不再需要 `VkKeyScanW`。
4. `WM_KEYUP` 也在 `WM_KEYFIRST..WM_KEYLAST` 范围里，紧跟 `WM_KEYDOWN` 投会让
   winit 的 `next_kbd_msg` 先看到它、判定“下一条不属于这个按键”，随即丢字符。
   真实键盘的抬起晚几十毫秒才到，所以那条路径没问题；`PostMessage` 贴着投不行。
   文字输入只需要“按下 + 字符”。

地址必须带 `http://`：产品的 `validate_address`（`crates/nova-ui/src/viewmodel/
add_server.rs`）要求 `://`，`can_submit()` 不合法就禁用“连接”，所以 `:`
**必须**能可靠输入——它现在由 `VK_PACKET` 保证，与宿主真实键盘是否按 Shift 无关。
临时密码也收窄成小写字母 + 数字（`PASSWORD_ALPHABET`），从源头去掉 Shift 歧义。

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
  扫描码且 repeat=0、`WM_KEYUP` 的 previous/transition 位；文字**只有一条**
  `WM_KEYDOWN(VK_PACKET)`、码元放在 bit16-31（`_ : / 大写 CJK` 一律原样）、
  `post_text` 绝不投 `WM_CHAR` / `WM_KEYUP`、每字符一次 `WM_NULL` 屏障；
  屏障失败 / 目标不是本 PID 时 blocked；点击必须先 `WM_MOUSEMOVE`、对话框地址框
  坐标与聚焦边框判定、点击后画面未变即 blocked。
- `test_login_wait.py`：登录等待与失败诊断——401 之后按“尝试数停滞”提前收尾
  （不傻等 60s）、失败不重试、诊断只含计数 / 布尔 / 长度差 / 下标、进程退出报
  `exit=`。
- `test_delivery_contract.py`：静态钉住无全局输入 / 无桌面截图 / 文字只走
  `VK_PACKET`→目标的 `TranslateMessage`、`SendMessageTimeoutW` 只允许在 `_flush`
  里发 `WM_NULL`、密码字母表不需要 Shift、无保留选项、报告不得在临时根目录、
  `close()` 必删私有根。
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
   （`keyboard.rs` 的 `next_kbd_msg`）。旧实现给每个字符背靠背投三条消息
   （`WM_KEYDOWN` + 自己的 `WM_CHAR` + `WM_KEYUP`），只要产品线程在
   `WM_KEYDOWN` 与自己那条 `WM_CHAR` 之间取走消息，结果就会变成
   「丢字 / 重字 / `TranslateMessage` 按真实键盘状态翻译出的变体字符」三种之一。
   本地用 Wine 上的等价模拟（真 `PeekMessageW`/`TranslateMessage` + 逐行照搬
   `keyboard.rs` 的配对逻辑，两种投递节奏 0~1000µs）复现：旧写法在每一种节奏下
   都产生错误文本（长度差、`:` → `;`、`_` → `-`、重复字符），新写法（一条
   `WM_KEYDOWN(VK_PACKET)`）在同样节奏下**全部逐字符一致**，包括 CJK。
   结论落点：文字改成“一个字符一条消息，`WM_CHAR` 交给目标自己生成”，驱动不再
   依赖投递时序；`packaging/windows-smoke/driver/win32.py` 的
   `build_text_messages` 里有完整说明。**注意**这只是 Wine + 源码推演，不是
   真实 Windows 桌面上的执行结果，首次 CI 仍要盯 `auth.diagnostic`。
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
