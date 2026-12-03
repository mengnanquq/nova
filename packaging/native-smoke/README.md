# 原生包的播放冒烟（packaging/native-smoke）

让**被测的 `nova-desktop`**（由 packager 提供的 release 构建产物；本仓库本地
`cargo build --release` 出来的只是该 profile 的构建，不等于正式安装包）对一个
**私有 loopback Jellyfin 夹具**完成：登录 → 同步媒体库 → 打开条目 → 取播放直链
→ 真的拉流 → 真的出画，并留下**能区分「界面在动」与「视频在播」**的证据。

只用 Python 标准库：不需要 Docker、不需要 ffmpeg、不需要 Pillow/numpy、
不联网、不读写真实账号或系统密钥环。素材是签入仓库的 21 KB 合成色块片。

**凭据只在内存**：夹具与 driver 同进程（线程内）运行，密码 / 令牌不写文件、
不进 argv、不进环境变量、不进日志；连临时 `0600` 令牌文件都没有。落盘的唯一
产物是整个临时根目录（产品日志 / DB / 缓存 / 截图），一旦扫到凭据 / `api_key=` 就整目录
删除。**不提供 `--keep`**：临时目录总是清理，只允许导出一份白名单 JSON。

```bash
# 单测（红/绿，本地必跑；无窗口、无二进制、不联网）
packaging/native-smoke/native-smoke.sh selftest

# 能力探测：当前机器能不能给出窗口内像素证据（不能就精确说缺什么，退出码 2）
packaging/native-smoke/native-smoke.sh capability --binary dist/nova-desktop

# 跑一次验收（需要 Wayland 会话；Unix socket 调试通道）
packaging/native-smoke/native-smoke.sh run --binary dist/nova-desktop \
    --report /tmp/nova-native-smoke.json
```

退出码：`0` 通过；`1` 证据不通过（附原因）；`2` 环境能力不足（blocked，附精确
原因）；`3` harness 装配错误（参数 / 临时目录 / 进程启动）。**blocked 永远不算
通过**，不会被吞成 `0`。

---

## 1. 它证明什么 / 不证明什么

| 证明 | 依据 |
|---|---|
| 被测文件就是 packager 给的那份构建 | `--version` 输出 `nova-desktop <version>` + 文件 sha256 写进证据 |
| 产品真的登录了 | 夹具只接受本次运行随机生成的临时账户；缺令牌的探针请求被 401 拒绝 |
| 产品真的同步了目录 | 夹具记 `/Users/{id}/Views`、`/Users/{id}/Items`、条目详情的命中次数 |
| 产品真的取了播放信息 | `GET /Items/{id}/PlaybackInfo` 命中，且返回的素材尺寸/时长与签名素材一致 |
| 产品真的拉了这份视频 | `/Videos/{id}/stream` 的 Range 请求把签入素材**逐字节**发完（覆盖度 100%，sha256 与 `clip.mp4` 相同），且认证走产品的真实路径（当前版本把 `api_key` 摘到认证头里，夹具两种都认并记录来源） |
| 产品自己上报了播放会话 | `POST /Sessions/Playing`（Started）+ Progress / Stopped，条目 id 与位置都对得上 |
| 窗口里真的是这段视频 | Nova 自己 `capture` 回读的窗口 PNG，四象限平均色按**引擎自报的 position** 对应的相位轮转；相位由素材内容决定，界面背景动画不可能伪造 |
| 「界面在动、视频没播」会被判负 | 传输层与会话层证据缺失时，画面层必须单独成立；两者都不成立 → 失败并写明原因 |

| 不证明 | 说明 |
|---|---|
| 正式安装包一定能跑 | 本 harness 只对**你传入的那个文件**负责；正式包（AppImage / deb / rpm / 安装器）要在对应产物上各跑一次，不能拿本地 release 构建替代 |
| Windows 上的自动化验收 | 产品在非 Unix 上**不提供**调试通道（`debug.rs` 显式失败）。本修订没有实现/验证无调试通道的界面自动化，Windows 固定 blocked(2)，见 §7 的研究方案 |
| macOS CI runner 一定有 GUI 会话 | 设计上支持（Unix socket + Nova 自己的窗口回读，**不需要屏幕录制权限**）；runner 没有 WindowServer 会话时会失败 / blocked，不会假装通过 |
| Linux 的 X11 / 虚拟 X 服务器 | **只接受 Wayland**。检测到 `DISPLAY`（X11）或缺 Wayland socket 时一律 blocked(2)；不会建议、也不会回退到 X11 |
| 硬件解码、性能、长时间稳定性、HDR/多音轨等 | 属于 `crates/nova-playback-mpv/tests/live.rs` 的 live 用例与人工体检；这里只看「这一份构建能不能把这一条视频放到窗口里」 |
| 真实 Jellyfin 的协议兼容性 | 夹具只实现 Nova 客户端实际会打的那几个端点（见 `fixture/jellyfin_loopback.py` 顶部）；真正的服务端兼容性由 `scripts/jellyfin-dev.sh` + live 用例覆盖，两者互补 |

驱动只用**发布构建本来就开放的**入口：登录走 `Ctrl+N` 界面，播放 / 自截走
`play` / `capture`（`docs/debugging.md` §1.1.8 的 release 命令表），**没有**使用
debug-only 命令（`offline` / `scrape`），也没有新增任何生产绕过入口。

**证据只来自 Nova 自己的窗口**：`capture` 走 `glReadPixels` / `take_snapshot` 回读，
不调用操作系统截屏、不抓别的窗口、不需要 macOS 屏幕录制权限。窗口句柄为空
（`frame.width/height == 0`）或截不到图时，直接判失败——见 `driver/evidence.py`
的 `window_pixels` 检查。Linux 上还要求 `display == "wayland"`（X11 证据作废）。

---

## 2. 组成

```
packaging/native-smoke/
├── native-smoke.sh                 入口（capability / run / selftest）
├── fixture/
│   ├── jellyfin_loopback.py        最小 Jellyfin 子集；`Fixture` 线程内运行
│   ├── clip.mp4                    签入的合成素材（640x360、10s、H.264+AAC）
│   └── clip_manifest.json          素材 schema：sha256 / 尺寸 / 相位 / 调色板
├── driver/
│   ├── nova_smoke.py               隔离启动 → 驱动 → 取证 → 判定 → 清理
│   ├── debug_client.py             Unix socket 行分隔 JSON 客户端（无 socat 依赖）
│   ├── png_probe.py                纯标准库 PNG 解码 + 四象限区域统计
│   └── evidence.py                 纯函数判定（单测直接红/绿）
├── tools/make_clip.py              素材生成器（只在改素材时用；需要 ffmpeg）
└── tests/                          独立单测（见 §8）
```

驱动步骤（`driver/nova_smoke.py`）：

1. 能力探测：Linux 必须是可用的 Wayland（`WAYLAND_DISPLAY` + socket 存在），
   否则 blocked(2)；X11 不接受。
2. 临时根目录 `0700`（短路径，保证 Unix socket 不超 `sun_path`）；`HOME` /
   `XDG_*` / `TMPDIR` / `NOVA_DATA_DIR` 全指过去；`NOVA_CREDENTIALS=memory`；
   清掉调用者的 `NOVA_*` / 代理变量。
3. 在**本进程的线程里**起夹具（`jellyfin_loopback.Fixture`）：随机端口、随机
   密码、随机令牌，只绑 `127.0.0.1`；不写任何凭据文件。
4. 起被测二进制 `--debug-socket <workroot>/s`，等 socket 出现并确认 `0600`。
5. 走**产品界面入口**登录：`key Ctrl+N` → 填地址 / 用户名 / 密码 → 点「连接」。
6. 等媒体库与条目同步完成，`play` 夹具条目。
7. 轮询 `view.player.controls_visible`（只读命令）直到控制层**真的**隐藏，然后立刻
   连续 `capture`：每次拿到引擎位置、视频尺寸、窗口尺寸与一张 Nova 自己的窗口 PNG。
   一遍下来四象限可判定的样本不足 3 个时，用产品自己的起播入口 `play`（`resume: 0`）
   从头再放一次，**最多一次**；补播如实写进报告的 `run.sampling`。采样时间线见
   「§3.1 采样时间线」，较真的单测在 `tests/test_sampling.py`（模拟时钟 + 真 PNG）。
8. `Escape` 结束会话、`quit` 退出；停夹具，**从内存**取 summary。
9. 扫整个临时根目录里的凭据痕迹（内存里的密码 / 令牌 + 标记）；命中就整目录删除。
   按 `driver/evidence.py` 判定；清理：杀进程、**总是删除**临时根目录。

**失败也要可诊断**（`DebugError` / `TimeoutError` 等「证据不通过」路径）：产品已经驱动过，
只输出一句界面文案就什么都不剩是没用的（CI run 47028072885 就卡在这里）。所以
`run` 在这类失败时额外打印一份**白名单化、脱敏后**的诊断（stderr，进 job 日志）：

```jsonc
{"ok": false, "error": "播放失败：…", "report": "…/native-smoke.json",
 "diagnostics": {
   "schema": "nova-native-smoke/diagnostics/1",
   "stage": "play",                       // 卡在哪一步：login / catalog / play / capture …
   "engine_category": "Engine",            // 从产品日志里抽出的 PlaybackError 分类
   "engine_line": "… 播放失败，分类=Engine(\"mpv 播放失败（code -20: …）\")，\
                    mpv 日志尾部=[…]",   // 产品自己记的那一行（含 mpv 错误码）
   "metrics": {"state": "Failed", "position_ms": 0, "first_frame_ms": null,
               "hwdec_requested": "videotoolbox", "hwdec_active": null,
               "video_codec": "h264", "error": "…", "net": {…}, "frame": {…}},
   "app": {"log_bytes": 4096, "exit_code": null, "debug_channel": true},
   "app_log_tail": "…产品日志最后 40 行（已脱敏）…"}}
```

后面还会跟一段同样内容的可读摘要（`stage=` / `mpv 错误类别=` / metrics 逐项 / 日志尾部）。
约束（与成功路径完全一致）：

- 只导出白名单字段：条目 id / 片名 / 源 id / 绝对路径 / URL 都不进诊断；
- 所有文本先过 `mask()`（内存里的密码 / 令牌 + 临时根 + `api_key=` 之类凭据样式），
  再过 `assert_exportable()`；任一步命中就**整份丢弃**，只回 `diagnostics_refused` 的标签
  （fail closed，不打印原文）；
- 给了 `--report` 时同时写一份**结构化失败报告**：与成功报告同一个 schema
  （`nova-native-smoke/run/1`），只是 `verdict.passed=false`、`verdict.reasons` 写明原因，
  `run.failure.{stage,reason}` 与顶层 `diagnostics` 给出失败现场；
- 失败时**不保留**临时根目录（含日志 / DB / 截图）——同样的 `close()`，不因为出问题就留下原文。
  `blocked(2)` 与装配错误(3) 不写失败报告：那种情况还没有证据可写。

补充：`run` 在驱动阶段会把 `nova_playback_mpv` 的 tracing 过滤降到 debug（`{"cmd":"log"}`，
best effort）。产品里「设置 x 失败 / 命令 x 失败」这类只在 debug 出现的行因此会进
`app.log`——macOS 上不支持的 mpv 选项正是从这类行看出来的。

---

## 3. 证据格式与判定

`--report FILE` 写一份 JSON（不含 URL / 密码 / 令牌 / 用户目录 / 端口）：

```jsonc
{
  "schema": "nova-native-smoke/run/1",
  "verdict": {
    "passed": true,
    "checks": [{"id": "stream_served", "ok": true, "detail": "requests=1 …"}],
    "reasons": [],
    "summary": {"verified_color_samples": 4, "phases": [1,2,3], "positions_ms": [...]}
  },
  "run": {"binary": {"version": "nova-desktop 0.1.0", "sha256": "…"},
          "platform": {"system": "Linux", "display": "wayland",
                       "evidence": "nova-window-readback"},
          "isolation": {"socket_mode": "0600", "credentials": "memory", …},
          "fixture_probe": {"rejected_unauthenticated": true},
          "leaks": {"files": ["app.log"], "hits": []},
          "sampling": {"passes": [{…}], "samples": 4, "replayed": false}},
  "fixture": {"clip": {"coverage": 1.0, "sha256": "…", "auth_header_requests": 1},
              "auth": {"successes": 1, …},
              "sessions": {"started": [...], "progress": [...], "stopped": [...]}},
  "samples": [{"position_ms": 3700, "video": [640,360], "window": [1280,720],
               "png": [1280,720], "colors": {"TL": [..], …}, "classified": {…},
               "controls_visible": false}],
  "expect": {"video": [640,360], "phase_ms": 2000, "palette": [...]}
}
```

失败时（`DebugError` / `TimeoutError`）`--report` 写的是**同一份 schema**，只是
`verdict.passed=false`、`verdict.reasons=[原因]`，并多两块：`run.failure.{stage,reason}`
与顶层 `diagnostics`（字段同上节）。成功报告里不出现这两块；`blocked(2)` / 装配错误(3)
不写报告。

14 项检查（全部为真才 `passed`）：

| id | 含义 |
|---|---|
| `binary_identity` | `nova-desktop <version>` + sha256 存在 |
| `isolation` | 临时数据目录 / socket `0600` / 仅回环 / `NOVA_CREDENTIALS=memory` |
| `login` | 临时账户认证成功，且夹具的「无令牌探针」被 401 拒绝 |
| `catalog` | 库 / 条目 / 条目详情都命中夹具 |
| `stream_served` | 拉完签入素材的全部字节（Range、覆盖度、sha256、认证来源） |
| `session_reported` | Started 命中本条目；Progress / Stopped 有位置推进 |
| `window_pixels` | ≥3 张有效自截，窗口与 PNG 尺寸都非零 |
| `video_frames` | 引擎视频尺寸与素材一致，回读不像全黑 / 只有界面文字 |
| `position_advance` | 位置单调推进 ≥ 2 秒 |
| `frames_change` | 四象限颜色在采样窗口内**有变化**（冻结帧判负） |
| `expected_color_phases` | ≥3 个样本的四象限颜色与 `position_ms` 对应的相位一致，且覆盖 ≥2 个相位 |
| `not_gui_only_motion` | 传输层或画面层至少一条成立（两者都无 → 失败） |
| `controls_autohide` | 至少有一遍在**片尾之前**观测到控制层自动隐藏过（`run.sampling.autohide_before_tail`）；没有就单独判红——补播不许把「控制层永不隐藏」这种真回归掩盖掉 |
| `no_secret_leak` | 临时目录**完整**扫描（不可读 / 零文件不算通过）且没有密码、令牌或 `api_key=` 之类标记 |
| `platform_evidence` | 证据来自 `nova-window-readback`；Linux 上还必须是 Wayland |

判定细节（`driver/evidence.py`）：

- **采样边界守卫**：位置距离相位边界 < 250ms 的样本不做颜色判定（H.264 帧边界 +
  回读时刻抖动），但样本仍计入位置推进；可判定样本不足 3 个 → 失败，不降级；
- **颜色模糊**：四象限平均色归类到调色板最近色，最近/次近距离差 < 30 或距离 > 60
  都按「分不清」处理，不当作命中；
- **冻结帧**：位置在推进但四象限颜色完全不变 → 单独判负；
- **只有界面在动**：没有拉流字节、四象限也不符合期望色块 → 明确写进 `reasons`；
- **控制层永不隐藏**：`sampling.autohide_before_tail` 不为真 → `controls_autohide`
  判负（下半部一直暗着却「颜色对得上」是另一个方向的假绿）；
- **导出 fail closed**：报告先按白名单重建、再对序列化结果自检；发现内存里的
  密码 / 令牌原值或 `api_key=…` / `Token="…"` / `Bearer …` / `password=…` 形态，
  就既不写 `--report` 也不打印原文（退出码 1，只输出类别标签）。

### 3.1 采样时间线（为什么不能“先 sleep 3.2s 再拍”）

两件事叠在一起会吃掉采样窗口（实测：CI run 47047289886，macOS arm64，10s 素材）：

1. `wait_playing` 只要求「位置 > 0 且视频尺寸已知」——那次运行返回时位置已经在
   2.3s 以上（产品自己上报的 Started 就是 `position_ms=2300`）；
2. `capture` 的 `seconds` 是**首帧之后又播了多少秒才回读**（依据 `first_frame_at_ms`，
   见 `crates/nova-app/src/ui.rs` 的 `FrameKind::Capture`），**不**给采样留时间；每次调用
   的真实成本是一次窗口回读：那次运行两张样本的墙钟差 1127ms、位置前进 1200ms。

旧顺序（固定 `sleep(3.2)` + `seconds=1.0`）在这个时间线上的推演：
`3.7s`（wait_playing 返回）`+ 3.2s` 睡完 `≈6.9s`，两张样本落在 `8.1s` / `9.3s`，
第二张已经过了 `duration-800` → 只剩 **2 个样本**：`position_advance=1200 < 2000`、
`window_pixels=2 < 3`，全红（与 CI 报告一致）。

现在的顺序：

- **轮询** `view.player.controls_visible`（release 开放的只读命令）直到它真的隐藏，
  而不是死等一个常数。控制层隐藏是产品行为：3s 无输入（`AUTO_HIDE_DELAY`，按**真实
  墙钟**计，见 `docs/ui-architecture.md` 的「控制层」），缓冲 / 暂停 / 片尾 / 错误卡 /
  菜单展开时**不**隐藏（`can_auto_hide`）；超时 8s 后照常采样，但把当时的
  `playing/buffering/ended/position_ms/audio_menu/subtitle_menu/has_error` 写进
  `run.sampling`——下半部被底部渐变盖住时，报告里能直接看出原因。
  - 看到 `ended=true` 或 `playing=false` 就**立即**按未隐藏返回（片尾 / 暂停时
    `can_auto_hide` 恒为假，再等满 8s 只会把采样推得更贴片尾）；
  - 超时后再**确认一次**：最后一次轮询与超时判定之间可能刚好隐藏（实测就差一拍）。
- `capture` 的 `seconds` 取 `0.5`（已是「立刻回读」），`max_first_frame` 保持 10s
  （首帧预算，只进 capture 自己的判定，语义不变）。
- 一遍下来 `evidence.color_verified` 数出的可判定样本仍不足 3 个时，用产品自己的
  起播入口 `play`（`resume: 0`，播完再播同一条也是新会话、从 0 开始）**从头再放一次，
  以补一次为限**。补播会清掉上一遍的样本（`position_advance` 要求位置单调），
  上一遍的统计照样写进 `run.sampling.passes`，报告不隐瞒。
- 补播闸门看的是**本遍最后观测到的状态**，不是超时那一刻的快照：`controls.hidden`
  为真，或本遍任一样本的 `controls_visible` 为 `false`，二者满足其一。CI run
  47115243656 就是「超时快照 `hidden=false`、下一拍样本 `controls_visible=false`」，
  只看快照会拒绝补播，把已经恢复的现场判成「控制层永不隐藏」。
- **但闸门不能把真回归盖住**：每遍额外记 `controls_hidden_before_tail`，会话级结论在
  `run.sampling.autohide_before_tail`，由 `evidence.evaluate` 的 `controls_autohide`
  单独判红——没有任何一遍在片尾之前（`duration - 800ms`）观测到控制层自动隐藏，
  就判失败并写 `autohide_reason`。它**不放宽**任何证据判据（仍要 ≥3 个可判定样本、
  ≥2 相位、`failures==0`、`MIN_ADVANCE_MS`、调色板距离）。

报告里的现场（`run.sampling`）：

```jsonc
"sampling": {
  "passes": [{"controls": {"hidden": true, "waited_ms": 1699, "polls": 17,
                          "last": {"playing": true, "buffering": false,
                                   "ended": false, "position_ms": 6900,
                                   "audio_menu": false, "subtitle_menu": false,
                                   "has_error": false},
                          "reason": null},
              "controls_hidden": true,
              "controls_hidden_before_tail": true,
              "samples": 4, "positions_ms": [6527, 7654, 8781, 9908],
              "color_verified": 3, "phases": [3, 4], "rejected": [],
              "kept": true}],
  "samples": 4,
  "replayed": false,
  "autohide_before_tail": true
}
```

补播过时额外有 `replayed: true`、`replay_reason`、`replay: {"cmd": "play resume=0",
"position_ms": …}`，控制台摘要也会打一行 `sampling[...]`。

> 已知余量：10s 素材 + 2s 相位 + 慢机 ≈1.1s 回读，一遍只够 4–6 张样本，而相守卫
> （±250ms）会吃掉边界附近的样本。所以「不足就补一次」不是锦上添花，而是这个
> 时间线上补足样本的必要手段；它不会降低判定口径（仍要 ≥3 个可判定样本、≥2 个相位）。

---

## 4. 素材 schema（`fixture/clip_manifest.json`）

```jsonc
{
  "schema": "nova-native-smoke/clip/1",
  "path": "clip.mp4",
  "sha256": "3b23f9…",          // 夹具发出的字节必须与它一致（传输层证据）
  "bytes": 21958,
  "width": 640, "height": 360,  // 必须与 PlaybackInfo / 引擎报告的尺寸一致
  "fps": 30,
  "duration_ms": 10000,
  "phase_ms": 2000,             // 每 2 秒换一个相位
  "palette": [{"name": "R", "rgb": [220,40,40]}, …],  // R / G / B / W
  "quadrants": ["TL", "TR", "BL", "BR"],
  "phase_schedule": "phase p: TL=p, TR=p+1, BL=p+2, BR=p+3 (mod 4)"
}
```

素材是**签入的权威副本**：`tests/test_clip_asset.py` 用最小 MP4 解析核对尺寸 / 时长，
用 sha256 钉死字节。改素材必须同时更新 manifest（`tools/make_clip.py` 会重算），
否则单测与冒烟都会失败。

**不预置产品缓存**：`nova.db` 由被测 Nova 在临时数据目录里自己创建，harness 不写
任何表（因此不依赖内部 schema）。schema 的权威定义在
`crates/nova-storage/src/schema.rs`；将来若需要预置（例如离线场景），必须把
「写了哪些表 / 哪些行 / 对应哪个版本」写进 README 与测试，不能悄悄塞数据。

---

## 5. 隔离与凭据（硬约束）

- **凭据只存在内存**：夹具与 driver 同进程、线程内运行（不是子进程），随机
  密码 / 令牌只作为 Python 对象存在；不写 `token` 文件、不写 `ready.json`、
  不传环境变量、不进 argv、不打印。
- **不碰真实账号 / 密钥环**：`NOVA_CREDENTIALS=memory`；`DBUS_SESSION_BUS_ADDRESS`
  不传给子进程；测试账户名固定、密码每次随机。
- **不继承调用者的环境**：`NOVA_*`、`HTTP(S)_PROXY` 等一律不进入子进程；只保留
  `PATH`、语言与 Wayland 显示变量（`WAYLAND_DISPLAY` / `XDG_RUNTIME_DIR`）。
- **夹具只在回环**：绑定 `127.0.0.1`，端口由内核分配；`NO_PROXY=127.0.0.1`。
- **落盘产物全部受检**：产品的 `app.log`、`nova.db`、缓存与自截图都在临时根目录
  里。driver 用内存里的密码 / 令牌 + 标记（`api_key=`、`Token="`、`Bearer ` 等）
  **流式扫整个目录**（1 MiB 分块，不按大小跳过）；命中就删除整个临时根目录。
  有读不了的文件 / 一个文件都没扫到 → 扫描不完整，`no_secret_leak` 直接判负，
  绝不把「没扫完」说成「无泄漏」。
- **只导出白名单 JSON，发现原值即拒绝**：报告只保留显式白名单字段；写盘与打印前
  都会对序列化结果再做一次自检（内存里的密码 / 令牌 + 凭据样式），命中就
  **既不写文件也不打印原文**（`SensitiveReport`，退出码 1，输出只有类别标签）。
  异常路径同样先脱敏再输出；`--report` 不允许指向临时目录（会被清理）。
- **临时根目录 `0700`，总是清理**：`HOME`、`XDG_DATA_HOME/CONFIG_HOME/CACHE_HOME/
  STATE_HOME`、`TMPDIR/TEMP/TMP`、`NOVA_DATA_DIR` 全部指向它；正常 / 异常结束都
  删除（含截图与产品 DB）。`--work-dir` 只用来指定「在哪个空目录里建本次临时根」，
  harness 只删自己建的那个子目录。
- **socket 路径短**：用单字符文件名 `s`，并校验 `<workroot>/s` 长度 < 100 字节
  （macOS `sun_path` 上限 104，Linux 108）。默认临时根在 macOS 上优先
  `/private/tmp`，避免 `/var/folders/…` 把路径顶爆；`--work-dir` 过长会以精确
  错误退出（不退回命名管道 / TCP）。
- **不输出媒体鉴权 URL / 用户目录 / 真实数据**：证据里只有计数、尺寸、位置、
  颜色与二进制哈希；夹具请求日志（仅在手动模式显式给 `--state-dir` 时）只记
  方法 / 端点名 / 状态 / 字节数 / Range / 认证来源，**不记 query 串**。
- **不保留任何原始产物**：自截图只用于本次判定，不导出；需要附件时只附加
  `--report` 的白名单 JSON（不含 PNG / 日志 / DB）。

---

## 6. CI 对接提议（给 lead / packager，本目录不改 `.github/`）

> 这一段是建议，不是已启用的工作流。落地时请由 packager 决定放在哪条流水线
> （发布候选构建之后最合适：那时才存在 packager 产出的二进制）。

### Linux：Wayland（Weston headless）——目前唯一有明确自动化路径的平台

```yaml
# 示意：在现有系统依赖之外只需要 weston；显示用 Weston headless。
- run: |
    sudo apt-get install -y --no-install-recommends \
      weston libmpv-dev libclang-dev libdbus-1-dev \
      libfontconfig1-dev libxkbcommon-dev libwayland-dev fonts-noto-cjk
- run: cargo build --release --locked -p nova-app --bin nova-desktop
  env: { CARGO_BUILD_JOBS: '3' }
- run: |
    export XDG_RUNTIME_DIR="$RUNNER_TEMP/weston"
    mkdir -p "$XDG_RUNTIME_DIR" && chmod 700 "$XDG_RUNTIME_DIR"
    weston --backend=headless-backend.so --socket=wayland-nova \
           --idle-time=0 &
    for _ in $(seq 50); do
      [ -S "$XDG_RUNTIME_DIR/wayland-nova" ] && break
      sleep 0.2
    done
    WAYLAND_DISPLAY=wayland-nova packaging/native-smoke/native-smoke.sh run \
      --binary target/release/nova-desktop \
      --report "$RUNNER_TEMP/nova-native-smoke.json"
- uses: actions/upload-artifact@v4
  if: always()
  with:
    name: native-smoke-evidence
    path: ${{ runner.temp }}/nova-native-smoke.json
```

注意：

- **Weston headless + Slint / mpv 的 GL 组合尚未在本仓库验证**。如果它建不出
  窗口，harness 会以 `2`（blocked）退出并给出精确原因，不会绿。先把这条当
  「观测」跑几次，稳定后再设为必需门禁；**不要**改成 X11 / 虚拟 X 服务器。
- 构建是重活：建议 `CARGO_BUILD_JOBS=3`、复用现有 rust-cache，单次冒烟本身 ~12s。
- 不需要任何 secret、不需要 TMDB key、不需要 Docker。
- 证据是「这次构建」的，不是「所有 Linux 用户」的：不同发行版 / 安装包各自跑。

### macOS

```yaml
- run: packaging/native-smoke/native-smoke.sh run \
         --binary target/release/nova-desktop --report "$RUNNER_TEMP/evidence.json"
```

- 设计上可行（Unix socket + Nova 自己的窗口回读，不需要屏幕录制权限）；
- socket 路径按 §5 的短路径规则处理（macOS `sun_path` 104）；
- 但 GitHub macOS runner 是否有可用 WindowServer 会话**未验证**：没有时会
  blocked / 失败。建议先作为 non-blocking 的观测 job，验证过再转必需。

### Windows

- 本修订**不提供**自动化路径：产品不提供调试通道，且无调试通道的界面自动化
  尚未实现 / 未在 Windows runner 验证。固定返回 blocked(2)。
- 不要为此新增回环端口 / 令牌文件 / 环境变量后门；研究方案见 §7。

---

## 7. Windows：研究方案（未实现、未验证）与人工验收

### 7.1 无调试通道的自动化（后续工作，当前 blocked）

目标是「不加产品入口也能证明真的播放」。可行方向（**均未验证**）：

1. **界面自动化**：用 Windows UI Automation（如 `pywinauto` / `uiautomation`）
   驱动真实窗口：打开添加服务器对话框、填地址 / 用户 / 密码、点连接与播放。
   不做进程注入、不改产品、不依赖 debug-only 命令。
2. **夹具仍在 driver 进程内**：driver 在 Python 线程里起 `Fixture`，密码 / 令牌
   只存在内存；Nova 走真实 HTTP 访问 `127.0.0.1`，不写任何凭据文件。
3. **只截产品自己的窗口**：从 `nova-desktop.exe` 的进程拿 HWND，用
   `PrintWindow` / Windows.Graphics.Capture 只抓该窗口（不抓桌面），再用
   `driver/png_probe.py` 做四象限判定；同时从内存里的 fixture summary 取
   拉流字节 / 会话 / 位置。
4. **证据口径不变**：传输层 + 会话层 + 画面层三者交叉；窗口抓不到就失败。
5. **runner 前提**：需要交互式桌面会话。若 runner 是 session 0 / 无桌面，
   直接 blocked(2) 并写明原因；不得用服务会话伪造通过。

在上述实现并跑通之前，Windows 的 `capability` 保持 blocked(2)。

### 7.2 当前可用：人工验收清单

前提：交互式桌面会话（**不要** session 0 / 服务里跑），干净用户或 VM，不使用
个人账号。夹具是纯标准库的 HTTP 服务，Windows 上可以直接跑：

1. 记录：安装包版本、`nova-desktop.exe` 的 sha256、Windows 版本。
2. 起夹具（同一台机器，只在回环）：
   ```powershell
   python packaging\native-smoke\fixture\jellyfin_loopback.py `
     --clip packaging\native-smoke\fixture\clip.mp4
   ```
   终端会用 `getpass` 提示输入密码（不回显、不写盘、不接受命令行 / 环境变量）；
   随后只打印 `base_url` 与用户名——**没有令牌、没有密码**。按 Ctrl+C 结束。
3. 打开产品（正常安装的最终包），用界面 `Ctrl+N` 添加服务器：地址用上一步打印的
   `http://127.0.0.1:<port>`，用户名 `smoke-user`，密码是你刚才输入的那个。
4. 打开库里的「色块校验片」并播放；**人工确认**：每 2 秒四象限颜色按
   R→G→B→W 轮转（左上/右上/左下/右下依次错开），持续 6 秒以上。
5. 退出播放。把终端输出 / 自行记录的观察写进验收记录，并注明
   「Windows：人工验收（无调试通道），无自动化证据」。
6. 不要为了自动化在 Windows 上加调试端口、令牌文件、环境变量后门。

---

## 8. 独立单测（红 / 绿都必跑）

```bash
packaging/native-smoke/native-smoke.sh selftest      # 108 个用例，~3s
```

| 文件 | 钉住什么 |
|---|---|
| `tests/test_evidence.py` | 判定口径的**红/绿**：完整证据通过；窗口为空、只有界面在动、色块冻结、相位不对、素材没拉全、sha 不符、认证没强制、凭据泄漏、socket 0644、非 memory 凭据、错误二进制、全黑视频区、样本都在相位边界、X11 证据 —— 逐一必须失败并给出原因 |
| `tests/test_png_probe.py` | 五种行过滤器解码；RGBA；区域均值；画面矩形（letterbox）；截断 / CRC 坏 / 调色板 / 隔行 PNG 必须报错；颜色分类与模糊判定 |
| `tests/test_fixture_server.py` | 真 HTTP：公开信息免令牌、缺令牌 401、错密码 401、Range 206 精确切片、416 越界、完整字节 sha256、认证头 / `api_key` 两种来源、会话上报（位置 ticks→ms）、日志无 query 串 / 用户名 / 凭据、summary 无凭据；**凭据只在内存**：无 `state_dir` 时零文件、有目录时也找不到令牌 / 密码 / `token` 文件 / `http://`；手动模式不接受 `--password`、无 tty 时拒绝、不读环境变量 |
| `tests/test_isolation.py` | 子进程环境全在临时目录；临时根走符号链接（macOS `/var` → `/private/var`）时 env 里不留符号链接路径；`NOVA_*` / 代理不被继承；脱敏；泄漏扫描只报相对文件名与标签（不报原值 / 绝对路径）；**整目录扫描**（嵌套 DB、跨分块大文件、不可读文件 → 扫描不完整判负）；**导出闸门**（白名单字段、原值 / 凭据样式拒绝写与打印、标签不误伤）；**端到端负例**（假二进制把 sentinel 写进日志 + `--report`，磁盘 / 输出 / 临时目录都不得残留 sentinel；`--keep` 已移除）；**Wayland 严格**（无 Wayland blocked、仅 X11 blocked 且不提 X11 方案、socket 不存在 blocked、真实 socket 通过）；socket 路径长度校验（macOS `sun_path`）；错误路径脱敏（假二进制在日志尾部写 `api_key=` / `Token="…"`，stderr 必须看不到原值）；**失败诊断**（`Engine` 分类抽取、metrics 白名单、日志 / 路径 / 密码脱敏；端到端：假产品真的起调试通道、真的播放失败 → stderr 与 `--report` 都要有脱敏诊断且不残留临时根） |
| `tests/test_clip_asset.py` | 素材 sha256 / 尺寸 / 时长与 manifest 一致（最小 MP4 解析，不需要 ffmpeg）；相位覆盖 ≥4；manifest 不含个人信息 |
| `tests/test_sampling.py` | 采样时间线（模拟时钟 + 真 PNG，无窗口 / 无二进制）：按 CI 实测时间线重建旧逻辑，复现 `[8100, 9300]` 与三条红因；同一时间线新逻辑 ≥3 个四象限可判定样本、≥2 相位且 verdict 通过；`seconds` / `max_first_frame` 语义不变；控制层不隐藏时写清原因、**不**补播，并且 `autohide_before_tail=false` 让 `controls_autohide` 单独判红；样本不足时**只补播一次**且 `run.sampling` 如实记录；**超时快照漏拍但下一样本看到隐藏 → 仍然补播**（闸门看最后观测状态）；`ended` / `playing=false` 立即返回不空等 8s；超时后确认能补上「刚好那一拍隐藏」；`wait_controls_hidden` 的隐藏 / 探针缺失 / 通道报错三个边界 |

单测不建窗口、不碰外网（只连本机回环临时 HTTP 服务）、不需要被测二进制，
所以可以在任何机器上跑；它们失败意味着**证据口径本身**坏了，此时冒烟的
「通过」不可信。

---

## 9. 失败时怎么读

- **退出码 2（blocked）**：看 `reason`。Linux 最常见是「没有 WAYLAND_DISPLAY」
  「检测到 DISPLAY（X11），只接受 Wayland」「Wayland socket 不存在」；Windows 是
  「不提供调试通道」；二进制不存在 / 不可执行也在这一档。
- **退出码 3（装配）**：临时目录非空（`--work-dir`）、socket 路径过长（按提示换
  短目录）、Nova 启动前退出（附脱敏后的日志尾部）、签名素材与 manifest 不一致。
- **退出码 1（证据 / 拒导出）**：逐条看 `reasons`；如果看到
  「导出被拒绝」，说明报告或控制台文本里仍有密码 / 令牌原值或凭据样式，
  此时 `--report` **没有被写出**，也不会打印原文：
  - 「窗口句柄为空 / 截不到图」→ 窗口没建出来、被隐藏或锁屏；
  - 「没有拉到视频字节 / 素材只被拉走 x%」→ 播放器没走真实流，或 Range 读取失败；
  - 「没有收到本条目 `/Sessions/Playing`」→ 播放会话没建立；
  - 「四象限颜色…对不上 / 冻结」→ 画面不是这段视频（UI 覆盖层、冻结帧、解码失败）；
  - 「凭据痕迹」→ 临时根目录里出现了密码、令牌或 `api_key=`；整个目录已被删除，
    报告里只留相对文件名与标签；
  - 「泄漏扫描不完整」→ 有文件读不了 / 一个文件都没扫到；不允许说成「无泄漏」；
  - 「调试 socket 不是 0600」→ 本机其他用户能驱动应用，按安全问题处理。

临时目录（含 `shots/*.png` 与产品 DB）**总是删除**，不留下进程或文件；
能带走的只有 `--report` 指定的白名单 JSON，且它必须写在临时目录之外。
截图为 Nova 自己的窗口，不含桌面上其他窗口；不出现在导出物里。

---

## 10. 与现有夹具的分工

| | `scripts/jellyfin-dev.sh`（已有） | 本目录 |
|---|---|---|
| 用途 | 阶段 2 live 集成测试 / 开发 | **packager 产出的构建**的播放验收 |
| 服务端 | 真实 `jellyfin/jellyfin` 容器 | 21 KB 的 loopback 最小子集（无 Docker、同进程线程） |
| 账号 / 密钥 | 开发账号 + 环境变量 | 每次随机临时账户；`memory` 凭据；凭据只在内存 |
| 网络 | 拉镜像、容器网络 | 只 `127.0.0.1`，不联网 |
| 证据 | 断言 + 日志 | 传输层 + 会话层 + 窗口像素时序，三者缺一不可 |
