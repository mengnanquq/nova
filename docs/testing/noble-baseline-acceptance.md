# noble 基线验收：libmpv 0.37 播放链路 + AppImage GUI

> 只记本次实测数字与结论。命令都在 `ubuntu:24.04` 容器里执行，路径用变量，
> 不含宿主绝对路径、不含任何 key。背景是发布基线从 ubuntu-26.04（glibc 2.43）换到
> noble（glibc 2.39）、包内 libmpv 从 0.42 降到 **0.37.0**（`libmpv2 0.37.0-1ubuntu4`）。
> 构建与 `--version` 已经在 `docs/packaging.md`「打包后自检」里验过，本文补的是
> **0.37 下的真实播放/渲染**这一块（方案 A 的主要风险面）。

## 0. 方法与边界

### 0.1 环境（本次实测）

| 项 | 值 |
|---|---|
| 发行版 | Ubuntu 24.04.5 LTS（`ubuntu:24.04`），glibc 2.39-0ubuntu8.12 |
| libmpv | `libmpv2` / `libmpv-dev` **0.37.0-1ubuntu4**，SONAME `libmpv.so.2`，client API **2.2** |
| 包内 libmpv 二进制 | sha256 `f2aa4728…dead0a`（与 `AppDir/usr/lib/libmpv.so.2`、解包后的 `squashfs-root/usr/lib/libmpv.so.2` 三者一致） |
| GL | Mesa llvmpipe（`llvmpipe (LLVM 20.1.2, 256 bits)`，surfaceless EGL，无 `/dev/dri`） |
| 合成器 | weston **13.0.0**，headless 后端，1280×720 |
| 素材 | ffmpeg **6.1.1** 现造：`h264_5s.mp4`（640×480@30，150 帧）、`hevc_5s.mp4`（640×480@30 + AAC）、`h264_1080p.mp4`（1920×1080@20，3s） |
| 工具链 | rustc 1.100.1（容器内 stable），`CARGO_BUILD_JOBS=9` |

资源上限：容器一律 `docker run --rm --cpus=9 --memory=24g`（本机 12 核 / 31 GiB 的 80%），
容器内 cargo `-j 9`，容器用完即删；解包/编译产物只落在容器 `/tmp`、`/work`（`/work` 是
容器内副本，宿主仓库以只读方式挂载）。

### 0.2 被测对象

1. **包内那份 libmpv**：`packaging/appimage/build.sh` 在 noble 容器里打出
   `dist/Nova-x86_64.AppImage`（本轮 **109 607 416 字节 ≈ 104.5 MiB**，193 个捆绑库、
   34 个宿主库按白名单排除），`--appimage-extract` 得到 `squashfs-root`。
2. **引擎**：`nova-playback-mpv` 的真 `MpvEngine`（libmpv OpenGL render API），GL 上下文由
   仓库既有 `tests/support/headless_gl.rs` 用 `dlopen("libEGL.so.1")` 建 surfaceless 上下文
   （Mesa llvmpipe 软渲染），音频固定 `ao=null`。
3. **GUI**：解包后的 `squashfs-root/AppRun`，在 weston headless 下起窗口，经
   `--debug-socket` 观测与退出。

验收容器里为了取数字写了两个一次性探针（`cargo` 的 `examples/` 下），只在容器的仓库副本里
编译运行，**不进版本库**：一个打印引擎事件/指标（`rendered`/`presented`/首帧/位置/EOF），
一个用 `tests/support/target_probe.rs` 把引擎交出的纹理读回来算分段亮度。引擎本身零改动。

### 0.3 边界（这些事本文**不能**证明）

容器里只有 llvmpipe 软渲染 + `ao=null`，所以下面这些**仍是本机真实桌面的事，本次未测**：

- **硬解码**：没有 `/dev/dri`，`hwdec=vaapi` 实测退成 `hwdec-current=no`（见 1.1）；
- **零拷贝上屏**（DRM/DMABUF 直出）、**真实出声**、**音画同步**、**HDR 上屏**；
- **真实显示器 vsync / 撕裂**，以及 weston 之外的合成器（KWin / GNOME）；
- **真实片源**：素材全是 ffmpeg 合成片（`testsrc2` / `sine`），不是用户媒体；
- 0.37 下**像素正确性**的稳定复现（见 1.4 的异常，需要在真 GPU 上复核）。

另：本机没有发布用的 TMDB key，GUI 验收用的是同一条 `build.sh` + **形状合法的占位 key**
（32 位十六进制，只经环境变量传入、不进命令与日志），与发布包唯一差别是内置的 key
（`docs/packaging.md`「已知限制」1 也是这个口径）。

## 1. 三个问题与结论

### 1.1 引擎在 mpv 0.37 上能真解码 + 出帧 —— **通过**

libmpv 版本字符串（0.37 自己的日志横幅，`v` 级）：

```text
cplayer: mpv 0.37.0 Copyright © 2000-2023 mpv/MPlayer/mplayer2 projects
client-api-version=2.2          # mpv_client_api_version()
```

**加载的确实是包内那份 libmpv**：把 `LD_LIBRARY_PATH` 指向 `AppDir/usr/lib` 后
`LD_DEBUG=libs` 打出 `calling init: …/AppDir/usr/lib/libmpv.so.2`（该文件与
`squashfs-root/usr/lib/libmpv.so.2`、`libmpv2 0.37.0-1ubuntu4` 的 sha256 相同）。

引擎 headless 播放（`hwdec=no`，`ao=null`，llvmpipe），每组数字是三次独立运行的范围：

| 素材 | 渲染进纹理 | `FramePresented` | 首帧 | 位置推进 | 结束 | 纹理 | 丢帧(总/解码) |
|---|---|---|---|---|---|---|---|
| H.264 5s@30fps（150 帧） | 151 | 150 | 66.8–76.7 ms | 0 → 4.9667 s | `Ended`×1 | 640×480 | 0 / 0 |
| HEVC 5s@30fps + AAC | 151 | 150 | 66.2–67.0 ms | 0 → 4.9667 s | `Ended`×1 | 640×480 | 0 / 0 |

- `eof_position` = 4.966666667 s（两段素材一致），`eof_reached=true`；`metrics.video_codec`
  读到 `H.264 / AVC / …`、`HEVC (High Efficiency Video Coding)`，HEVC 那段
  `audio_codec=AAC (Advanced Audio Coding)`，`file_size`/`stream-pos` 与实际文件一致。
- `TracksChanged` 在起播时报出轨道集（`codec: "h264"` / `"hevc"` + `"aac"`，640×480@30）；
  引擎不对外暴露 mpv 的 `file-loaded` 事件（只在内部 `start_trace` 里），所以「文件加载完成」
  用 `TracksChanged` + 首帧 + 位置推进来观测，libmpv 侧由 1.2 的 C 探针日志
  `cplayer: Opening done: …` 对照。
- `hwdec=vaapi`（产品默认）在同一容器里实测 `hwdec-current=no`：没有 `/dev/dri`，mpv 退回
  软解、引擎不报错、帧数/位置/EOF 与 `hwdec=no` 完全相同。**这不是硬解验证**（见 0.3）。
- 仓库自带的真机用例（`cargo test -p nova-playback-mpv --test live -- --ignored
  --test-threads=1`，12 个）：**6 过 6 挂**。挂的 6 个里 3 个是缺 `NOVA_JELLYFIN_URL`
  （`live_first_frame_hwdec_tracks_seek`、`live_drop_without_close_is_clean`、
  `live_hwdec_mismatch_is_reported`），2 个是 1.2 的 `network-timeout` 语义差异
  （`live_stalled_http_stream_reports_network_error_within_the_timeout`、
  `live_stream_dying_mid_playback_reports_network_error`），1 个是 1.4 的像素异常
  （`live_render_fills_whole_target_with_dirty_host_state`）。过的那 6 个包含
  `live_metrics_report_codecs_size_drops_and_first_frame`、
  `live_short_clip_reports_ended_with_eof_position_and_survives_seeks`、
  `live_reopen_after_exit_pause_starts_playing`、
  `live_polled_eof_guard_ignores_stale_true_and_still_reports_the_end`、
  `live_fast_local_stream_does_not_trip_the_network_watchdog`、
  `live_slow_but_steady_stream_is_not_a_network_timeout`——即「本地文件解码/出帧/片尾/
  重开」与「网络看门狗不误报」这两组在 0.37 上是通过的。

### 1.2 0.37 缺不缺我们用到的选项/属性 —— **不缺**（另有两条**行为差异**，不是缺失）

用 C 探针直接对 0.37 设置/读回 `crates/nova-playback-mpv/src/options.rs` 的**全部**产品选项，
以及引擎读写的属性：

| 项 | 结果 |
|---|---|
| 产品选项（21 条，含 `vo=libmpv`、`gpu-api=opengl`、`hwdec=vaapi`、`video-sync=audio`、`blend-subtitles=video`、`sub-ass-override=yes`、`osd-level=0`、`tone-mapping=auto`、`dither-depth=auto`、`network-timeout=12`、`ao=null` 等） | **21/21 被接受**（`mpv_set_option_string` 全部返回 0），初始化后逐条读回，值与设置完全一致 |
| 属性观察（`time-pos`、`pause`、`core-idle`、`cache-buffering-state`、`track-list`、`eof-reached`） | 6/6 `mpv_observe_property` 成功 |
| 属性写入（`volume`、`speed`、`http-header-fields`、`start`、`aid`、`sid`、`sub-delay`、`sub-pos`、`sub-visibility`） | 9/9 成功 |
| 属性读取（`time-pos`、`duration`、`hwdec-current`、`video-codec`、`audio-codec`、`paused-for-cache`、`eof-reached`、`cache-speed`、`demuxer-cache-state`、`video-params/w`、`video-params/h`） | 播放中/片尾全部有值（`demuxer-cache-state` 仍是引擎解析的那份 JSON，字段 `eof`/`fw-bytes`/`total-bytes` 都在） |
| libmpv `v` 级日志 185 行里 `option not found` / `unknown property` / `Invalid parameter` / `not found` 命中 | **0** |

引擎侧同样成立：`MpvEngine::new` 对不在 `fallback_for` 表里的选项失败是**致命**的
（直接返回 `PlaybackError::engine`），而本次所有用例都能建引擎、能播完整段——所以 0.37 上
不存在「静默吞掉某个选项」的情况。**没有任何选项需要删除或降级，本次不改产品代码。**

两条实测到的**行为差异**（选项都在，语义不同，交所有者裁决）：

1. **`network-timeout=12` 在 noble 被 FFmpeg 的 http 协议消费，表现为「自动重连」而不是报错。**
   对一个「回完 512 KiB 就挂住」的本地 HTTP 服务，0.37 的日志是

   ```text
   [play-log] ffmpeg: http: Will reconnect at 524336 in 0 second(s), error=Connection timed out.
   ```

   重连后服务端又发 512 KiB，`stream-pos` 持续增长，于是引擎的「12 秒无新字节 → Network」
   看门狗（`worker` 的网络看门狗）**不会**触发：`live_stalled_http_stream_…` 在 30 秒内
   读到 `stream_pos` 从 1.09 MB 涨到 1.39 MB、`errors=[]`；`live_stream_dying_mid_playback_…`
   同样没有 `paused-for-cache=true`、也没有 Network。0.42 的 libcurl 后端不读这个值
   （`options.rs` 里已写明），所以同一组用例在 Arch 上是过的。
   **影响**：noble 包遇到停滞流会「重连重试」而不是把错误抛给界面；真正的兜底是界面侧
   15 秒卡死判定（`STALL_TIMEOUT`，网络看门狗 12 秒只是留余量）。要不要为 0.37 调整这条
   判定，是产品决策，本次不动。
2. **HDR/色调映射只有「选项被接受」这一层证据。** `tone-mapping=auto`、`dither-depth=auto`
   在 0.37 上被接受并读回一致，但 llvmpipe 软渲染 + 无 HDR 显示器时「色调映射到底走没走、
   和 0.42 是否等价」不可观测，**未测**（见 0.3）。另外 0.37 的 libmpv 走的是哪条 GPU 渲染器
   本次也没有单独取证（见 1.4 的异常，可能与它有关）。

### 1.3 AppImage 在新基线上能真起 GUI —— **通过**

解包真实产物（`--appimage-extract`）后，在**只装宿主运行时依赖 + weston + Mesa 软渲染**的
第二个干净 `ubuntu:24.04` 里跑 `squashfs-root/AppRun`（`XDG_RUNTIME_DIR=/run/user/0`，
weston headless 1280×720）：

- 窗口创建（Wayland 协议层取证，`WAYLAND_DEBUG=1`）：
  `wl_compositor.create_surface`、`xdg_wm_base.get_xdg_surface`、`xdg_surface.get_toplevel`、
  `xdg_toplevel.set_title("nova-desktop")`、`xdg_surface.ack_configure(1)`，之后
  `wl_surface.attach + damage_buffer + commit` 与 `wl_surface.frame` 回调持续往返；
- 调试通道：`{"cmd":"view"}` 返回首页结构（`banner.visible=true`、
  `banner.text="还没有连接服务器；用 Ctrl+N 或首页「连接服务器」"`，`detail_geometry` 有实际
  布局数字），`{"cmd":"resize","width":1280,"height":720}` 回
  `{"ok":true,"viewport_width":1280,…}`；
- 自截：`{"cmd":"screenshot","path":…}` 得到 **14 612 字节的 PNG，1280×720**（像素均值 0.269，
  不是黑帧；内容是真实的 Nova 首页）；
- 退出：`{"cmd":"quit"}` → `{"ok":true,"quit":true}`，进程 **exit code 0**（没有 `pkill`）；
- 运行时依赖：这个容器**没有装 libmpv2**，直接 `ldd` 会报 `libmpv.so.2 => not found`；
  `AppRun` 注入 `LD_LIBRARY_PATH` 后 `ldd` 的 `not found` 计数 **0**
  （`libmpv.so.2` 解析到包内那份，`libwayland-client`/`libEGL` 回落到宿主）。
- 容器侧已知噪声（不影响结论，真机不会有）：无 dbus session →
  `XDG Settings Portal did not return response in time`（100 ms 超时、红色 ERROR 行）；
  容器没装 CJK 字体 → 截图中文是豆腐块；mpv 日志有一行
  `libmpv_render warn Suspected software renderer or indirect context.`（它认出了 llvmpipe）。

### 1.4 一处未定性异常：软渲染下像素回读时有时无

用 `tests/support/target_probe.rs` 把引擎交出的纹理读回来算亮度，同一素材、同一配置**重复
运行**，结果是「整个进程内稳定、跨进程随机」两种：要么满幅有画面（均值 ≈128.5，全部像素
非黑），要么几乎全黑（均值 0.0–0.3，非黑像素 0–1920）。数字（0.37 容器内 llvmpipe）：

| 配置 | 满幅 / 总次数 |
|---|---|
| 640×480 素材，桌面 GL，干净宿主状态 | 8 / 12（另一批 7 / 8、6 / 6，比例随批次波动） |
| 1920×1080 素材，GLES，调用方尺寸 1920×1080 | 1 / 6、3 / 5 |
| 1920×1080 素材，GLES，调用方尺寸 640×360 | 2 / 5 |
| 关掉 Mesa shader cache / `LP_NUM_THREADS=1` | 仍然黑（2 / 6、2 / 6、0 / 4） |

对照组：**同一份探针**在宿主（mpv 0.42 + Mesa 26.x llvmpipe，`LIBGL_ALWAYS_SOFTWARE=1`）
640×480 ×6 与 1080p ×2 **全部满幅（8/8）**。仓库自带的
`live_render_fills_whole_target_with_dirty_host_state`（GLES + 1080p）在 0.37 容器里连跑 4 次
**4 次都是 8/8 段亮度接近 0**，与上面的异常一致。

结论口径：这是**实测存在的现象**，但两个变量同时不同（libmpv 0.37 vs 0.42、Mesa/LLVM
24.2/20.1 与宿主 26/21），也只在软渲染下出现，所以**既不能算通过，也不能据此断定是 0.37 的
缺陷**。它对产品的影响是「0.37 下画面可能整帧黑」，必须在带 GPU 的真机上用
`{"cmd":"metrics"}` + `screenshot` 复核后才能真正定论——本次未测。

**归因已补做**：这一条已在 `docs/testing/noble-render-attribution.md` 里用四格矩阵拆开测过，
结论是「容器里 llvmpipe 的软渲染实现导致的，不是 libmpv 0.37 相对 0.42 的回归」——
同一份 noble 0.37 在宿主 llvmpipe 与真 GPU（宿主和容器各一组）上全部满幅，容器内换成
softpipe 也不再黑；容器内把 Mesa 升到 26.3.1 仍然复现，Mesa 版本号不是唯一变量。

## 2. 复现要点（容器命令）

```bash
# 1) 一次性验收容器（80% 资源），仓库只读挂载，容器内另拷贝一份用于编译
docker run -d --name nova-noble-acc --cpus=9 --memory=24g \
  -v "$PWD:/src:ro" -w /work ubuntu:24.04 sleep infinity
docker exec nova-noble-acc bash -c 'mkdir -p /work && cd /src && tar -cf - --exclude=./target \
  --exclude=./.git . | (cd /work && tar -xf -)'

# 2) 构建依赖（与 .github/workflows/release.yml 同一份）+ 软渲染 + ffmpeg
docker exec nova-noble-acc bash -c 'apt-get update -qq && apt-get install -y --no-install-recommends \
  pkg-config libmpv-dev libclang-dev libdbus-1-dev libfontconfig1-dev libxkbcommon-dev \
  libwayland-dev build-essential curl ca-certificates xz-utils ffmpeg socat \
  libegl1 libegl-mesa0 libgl1-mesa-dri libgles2'

# 3) 打 AppImage（key 走环境变量，命令里不出现值）
docker exec -e NOVA_TMDB_KEY -w /work nova-noble-acc bash -c \
  'export PATH=$HOME/.cargo/bin:$PATH; CARGO_BUILD_JOBS=9 packaging/appimage/build.sh'
docker exec -w /tmp nova-noble-acc bash -c './Nova-x86_64.AppImage --appimage-extract'

# 4) 引擎 headless 用例（llvmpipe + ao=null）
docker exec -w /work -e LIBGL_ALWAYS_SOFTWARE=1 nova-noble-acc bash -c \
  'cargo test -p nova-playback-mpv --test live -- --ignored --nocapture --test-threads=1'

# 5) GUI：干净容器 + weston headless + 解包后的 AppRun
weston --backend=headless-backend.so --socket=wl-nova --width=1280 --height=720 --idle-time=0 &
XDG_RUNTIME_DIR=/run/user/0 WAYLAND_DISPLAY=wl-nova LIBGL_ALWAYS_SOFTWARE=1 \
  squashfs-root/AppRun --debug-socket /tmp/nova.sock &
printf '{"cmd":"screenshot","path":"/tmp/shot.png"}\n' | socat - UNIX-CONNECT:/tmp/nova.sock
printf '{"cmd":"quit"}\n' | socat - UNIX-CONNECT:/tmp/nova.sock
```

选项/属性覆盖那一节用同一套容器里的 C 探针（`cc … -lmpv`）复核，做法就是上面 1.2 的表格；
探针与素材都只落在容器 `/tmp`，验收结束随容器一起销毁。

## 3. 结论

- **Q1（0.37 真解码/出帧）**：通过。H.264 与 HEVC(+AAC) 各 151 帧渲染 / 150 帧出场、
  首帧 66–77 ms、位置推进到 4.9667 s、`Ended`、`eof_position` 有值、丢帧 0/0；
  加载的是包内那份 `libmpv 0.37.0`。像素回读另有 1.4 的未定性异常。
- **Q2（0.37 缺选项/属性）**：不缺。21/21 选项 + 15/15 属性全部被接受并读回一致，
  `v` 级 185 行日志零告警。两条行为差异（`network-timeout` 变「自动重连」、
  HDR/色调映射未测）已列在 1.2，**不需要删改任何选项**。
- **Q3（新基线起 GUI）**：通过。解包的 `AppRun` 在干净 noble + weston headless + llvmpipe 下
  建出 `xdg_toplevel("nova-desktop")`、持续提帧、1280×720 自截有效、`{"cmd":"quit"}` 干净退出
  （exit 0）；只装宿主运行时依赖的容器里 `ldd` 的 `not found` 计数为 0。
- **仍未测**：硬解码、零拷贝上屏、真实出声/音画同步、HDR 上屏、真实 vsync、真实片源、
  以及 1.4 那个像素异常在真 GPU 上的表现（这一条建议作为方案 A 的后续验证项）。
