# Wayland 真机验收（Gate 1.5 A′ / 4K·HDR / 阶段 3 / 音频·PGS 边界）
> 只记本机实测数字与结论。应用侧步骤（起服务端、登录、调试通道）见 `docs/testing.md` /
> `docs/debugging.md`。媒体与数据目录都在临时目录，凭证走进程内存，全程不出声；
> 文中命令均为本次实际执行过的形式，路径用变量。
## 0. 方法与边界
- 用户会话是 KDE Plasma Wayland，测量期间**屏幕锁着**；不允许解锁或抢系统输入。
- 合成器用**嵌套** `kwin_wayland --virtual`：`Virtual-0` 1920×1080@60.000 Hz，私有
  `mktemp -d` 下的 `XDG_RUNTIME_DIR`/`HOME`/配置 + 独立 dbus。GPU：Arc B580 / GLES 3.2 Mesa 26.3.1；
  mpv 0.42、Slint 1.19。服务端是本地 `scripts/jellyfin-dev.sh` 开发实例，库里只有合成样片；
  声音用 `ALSA_CONFIG_PATH` 指向 `pcm.!default { type null }`，运行时无 PipeWire/Pulse 套接字。
- 不用真实会话：锁屏时 KWin 不给客户端发 `wl_surface.frame`（FINDINGS §5.5）。**虚拟输出没有真实
  vblank**（帧回调由 KWin 虚拟输出定时器驱动），所以能证明「窗口模式（`render_mode=window`，读窗口
  back buffer）」与协议路径，**不能**证明真实显示器 vsync/撕裂，也**不能**证明 HDR 上屏。

```bash
D=$(mktemp -d) || exit 1
mkdir -m 700 "$D/run" "$D/config" "$D/data" "$D/cache" || exit 1
export XDG_RUNTIME_DIR=$D/run XDG_CONFIG_HOME=$D/config XDG_DATA_HOME=$D/data \
       XDG_CACHE_HOME=$D/cache HOME=$D XDG_SESSION_TYPE=wayland WAYLAND_DISPLAY=wl-nova
dbus-run-session -- kwin_wayland --virtual --socket wl-nova --no-lockscreen \
    --no-global-shortcuts --width 1920 --height 1080 >"$D/kwin.log" 2>&1 &
SESSION_PID=$!                     # 本次 dbus-run-session 启动进程
```

## 1. Gate 1.5 A′
### 1.1 窗口模式 —— 通过
`$BIN $TD/testsrc_1080p60_5s.mp4 --seconds 4 --hwdec vaapi`（`$BIN`=`${CARGO_TARGET_DIR:-target}/release/slint-mpv-gl`；
`--hwdec no` 为同参数软解对照；每组 2 次，数字依次为两次）：

- 1080p60 vaapi：`render_mode=window`、194/189 帧、58.0/57.0 fps、render p50 296.5/304.7 µs、
  p95 388.3/380.7 µs、frame-drop 14/14、decoder-drop 0/0；同参数**软解对照** 187 帧、56.9 fps、
  render p50 628.1 µs、frame-drop 15（只作环境提示，不作归因）。
- 1080p HEVC10 vaapi：window、85/86 帧、29.0/29.1 fps、render p50 312.6/303.0 µs、frame-drop 8/7。
- 结论：窗口模式**执行通过**——`render_mode=window`、像素来自窗口 back buffer、
  `hwdec-current=vaapi` 且 `pixelformat=vaapi`（零拷贝）、源 60 fps 时 e2e 57–58 fps。
### 1.2 1080p60「零丢帧」—— 不通过
spike `frame_drop` 为 `14/194`、`14/189`，都不是 0；软解对照 `15/187` 只说明环境里同样有丢帧，
**不构成**「这 14 个由环境造成」的证明。产品路径（`nova-desktop` 真窗口 + `metrics`）8.4 s 内
`frame_drop_count=8`（约 500 帧，≈1.6%）、`decoder_frame_drop_count=0`，也不是 0。判据**未满足**；
能确认的是窗口模式可用、当次解码器未丢帧；不能据此认定持续达到 60 fps。
### 1.3 真实显示器 vsync / 撕裂 —— 未测
虚拟输出没有 vblank，且不允许解锁屏幕；解锁后重跑 1.1 的命令并确认 `render_mode=window` 才可能补上。
### 1.4 播放中缩放 / 全屏 —— 通过
`nova-desktop` 真窗口，经调试通道 `resize` / `click player.fullscreen`（步骤见 `docs/debugging.md`）：
起播 1080p60 为 `hwdec_active=vaapi`、1920×1080、`fps=60.06`、位置 0→8450 ms、`error=null`；
播放中 `960x540`→`1600x900` 位置 1366→2916→4383 ms 继续推进、`metrics.frame` 尺寸跟随；
`click player.fullscreen` 后 `view.player.fullscreen=true`、截图 PNG=1920×1080，再点回 `false`；
`resize 800x600/1280x800/1920x1080` 的截图尺寸与请求一致。
## 2. 4K（SDR）
- 4K HEVC10 vaapi：56/56 帧、29.6/29.1 fps、render p50 273.9/264.9 µs（p95 844.0/357.4 µs）、
  frame-drop 7/7、decoder-drop 0；两次最终都记作 `render_mode=snapshot`。
- **snapshot 是播放结束后才翻的**：日志顺序为「像素回读（第 20/32/48 帧，均来自窗口 back buffer）
  → `EOF reached` → `500ms+ 内合成器没有给出任何一帧回调…改用 take_snapshot()`」；最终
  `render_mode` 是 EOF 之后的状态，不能当作播放期间的驱动方式。
- 单独的 `--seconds 1` 短测只统计到 2 帧，`render_p50=223537 µs`；这不是完整播放的 p50，也不是单独测得的首帧时间。
## 3. HDR
- **解码/元数据：通过（系统软件渲染路径）**。合成 HDR10（4K HEVC Main10、`bt2020`/`smpte2084`、
  `max-cll=1000,400`）经 `libmpv-proto probe` 读到 `primaries=bt.2020`、`gamma=pq`、
  `colormatrix=bt.2020-ncl`、`max-cll=1000`、`max-fall=400`、`max-luma=1000`、`min-luma=0.0001`、
  `pixelformat=p010`，判定「源为 HDR」。该命令 `hwdec-current=vaapi-copy` 是**下载路径**，
  只证明解码/元数据，不证明零拷贝。
- **窗口零拷贝 + 色调映射：通过**。`slint-mpv-gl`（`--seconds 3 --hwdec vaapi`，2 次）：window、
  `hwdec-current=vaapi`、`pixelformat=vaapi`、4K、45 帧、23.2/22.9 fps（源 24）、render p50
  307.0/294.7 µs、frame-drop 6、decoder-drop 0；窗口回读 luma 139.4、方差 5273、非黑 100%
  （mpv 色调映射后的 SDR 8bit 画面）。
- **HDR 上屏：未测**。虚拟输出是 SDR、无 HDR 显示器；产品方向本身是「HDR 片源色调映射到 SDR」
  （`docs/research/player.md`），本次不主张任何 HDR 直通能力。产品 `metrics` 也不报
  `primaries`/`gamma`/`max-cll`，应用内无法确认片源是 HDR。
## 4. 阶段 3：真实窗口滚动 / 焦点
调试通道 `scroll`/`key` + `targets`/`view.*_geometry` + `screenshot`（口径见 `docs/debugging.md`）；
合成器侧不注入输入。实测：

- 设置页 800×600：`scroll dy=-500` 让 `settings.key.input` y 444→162（−282，钳住）、目标 5→7；
  `key Down`×40 的焦点矩形 40 步**全部在视口内**（越界 0），终点 `settings.credit.3` y 488…503。
- 媒体库 640×300，`scroll dy=-200/-400/+400`：`scroll_y` 0→**−212.77**（钳住）→**0**。
- 媒体库 `Right` 0→5、`Down`→6：每步焦点矩形 y∈[10.0,290.0]（视口 300），`scroll_y` −134.0→−162.8。
- `resize` 800×600→1280×800→1920×1080→800×600：截图尺寸与请求一致，布局无报错。
- 结论：滚动/焦点/缩放**执行通过**。边界：输入是调试通道合成的 `PointerScrolled`/`Key`，不是
  合成器真实指针；触控板惯性、hidpi 分数缩放、多输出未测。
## 5. 音频 / PGS 边界

| 项 | 状态 | 证据 / 说明 |
|---|---|---|
| 音轨枚举 + 外挂文本字幕 | **通过（真机）** | `live_first_frame_hwdec_tracks_seek`：1 passed / 0 failed / 0 skipped（11 filtered），5.28 s；含音轨枚举、SRT 加载/选中/关闭/延迟、seek 后仍可用 |
| 无声多音轨切换 | **通过（合成素材，headless）** | `tests/tracks.rs::live_dual_audio_tracks_enumerate_switch_and_read_back`：2 条音轨（aac、ac3；元数据语言 eng/jpn 归一化成 en/ja）枚举，`aid` 1↔2 切换后 `audio-codec` 读回变成 AC-3 / 变回 AAC，位置推进；`ao=null` 不出声。详见 `docs/testing/track-acceptance.md` |
| PGS 判定 / 标注 | **通过（单测）** | `nova-core --lib stream` 4 passed（含「音频流 codec 名带 pgs 不算字幕」）；`nova-app --lib bitmap` 1 passed |
| PGS 位图渲染 | **通过（自造夹具，headless）** | `tests/tracks.rs::live_pgs_subtitle_toggle_changes_rendered_pixels`：自造 320×120 白块 `.sup` 内嵌进纯色背景 mkv；字幕区域亮像素 关闭 0/38400 → 选中 38400/38400 → 再关闭 0，区域外差异 0。详见 `docs/testing/track-acceptance.md` |
| 音频输出 / 直通 / 音画同步 | **未测** | 强制 null sink（禁止出声）；自动化与 soak 同样 `ao=null` |

## 6. 结论与待补
- **通过**：A′ 窗口模式（1080p60 `render_mode=window`）、播放中缩放/全屏；4K HEVC10 SDR 零拷贝；
  HDR10 解码/元数据与窗口零拷贝+色调映射；阶段 3 真窗口滚动/焦点/缩放；音轨枚举+SRT；PGS 判定/标注。
- **补充通过（headless，合成素材）**：无声双音轨切换与 PGS 位图渲染，见 `docs/testing/track-acceptance.md`；
  两者证明枚举/切换/读回/像素，不证明真实出声或真实片源的复杂 PGS。
- **不通过**：A′ 的「1080p60 零丢帧」（spike 14/194、14/189；产品 8/8.4 s；decoder 0）。
- **未测（环境/任务约束）**：真实显示器 vsync/撕裂（锁屏、虚拟输出无 vblank）；HDR 上屏；
  音频输出/直通/音画同步（禁止出声）。
- **需另改产品**（本次不改）：`metrics` 增 `primaries`/`gamma`/`max-cll`（或 `is_hdr`）。
## 7. 收尾
仅停止本次启动的嵌套会话与其子进程，确认全部退出后再清理私有目录 `$D`。本地开发服务端按 `scripts/jellyfin-dev.sh` 的既定方式停止
（端口/容器名由脚本管理）。本次未触碰真实数据、真实凭证、密钥环，未向合成器注入真实输入、未出声。
