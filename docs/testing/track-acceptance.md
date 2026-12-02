# 轨道验收：无声双音轨 + PGS 图形字幕像素回归

> 只记本机实测数字与结论。这两项补的是 `docs/testing/wayland-acceptance.md` §5 里
> "无声多音轨切换 = 未做"、"PGS 位图渲染 = 未测（本机无样本）"两个缺口。
> 全部素材由 ffmpeg / 仓库内生成器现造，**不碰用户媒体、不下载样本、不出声、不开窗口**。

## 0. 方法与边界

- 被测对象：`crates/nova-playback-mpv` 的真实 `MpvEngine`（真实 libmpv 0.42 的 OpenGL
  render API 路径），GL 上下文由测试自己用 `libEGL` 的 **surfaceless** 平台创建
  （`tests/support/headless_gl.rs`，`dlopen` + `dlsym`，不链接 libEGL/libGL）。
- 引擎固定 `EngineOptions::audio_output("null")`：音频解码真实发生（`audio-codec` 有读数），
  但**没有任何输出设备被打开**。因此下面能证明的是"枚举 / 切换 / 读回 / 位置推进"，
  **不能**证明真实出声、直通、音量或音画同步。
- 不启动 `nova-desktop`、不建窗口、不接 Jellyfin、不用 t10/用户库；两个用例都 `#[ignore]`，
  `cargo test --workspace` 与普通 `cargo test` 都不会执行。
- PGS 样本是 `tests/support/pgs.rs` 按 HDMV PGS 段格式手写的最小显示集：一个 320×120
  纯白块（Y=235/Cr=Cb=128/alpha=255），1s 出现、4s 清屏。没有第三方素材，字节确定，
  相同代码每次生成的文件一致。ffmpeg 只有 PGS **解码器**（`pgssub`）没有编码器，
  所以样本只能自造，不能"用 ffmpeg 写一个"。
- 素材生成失败的处理：本机没有 ffmpeg → 打印一行"跳过"并 return（是缺环境，不是通过）；
  ffmpeg 在但命令失败（编码器/封装器缺失、生成器写错）→ 用例**直接失败**并打印命令行与
  stderr，避免把坏夹具当通过。
- `docs/roadmap.md` 按本次任务约束**未改**；路线图里 "PGS 位图渲染" 仍列在待补，
  实际状态以本文件 §3 为准（需主代理回填路线图）。

## 1. 用例与位置

| 用例 | 覆盖 |
|---|---|
| `tests/tracks.rs::live_dual_audio_tracks_enumerate_switch_and_read_back` | 双音轨枚举、`aid` 1↔2 切换、`audio-codec` 读回、切换后位置推进 |
| `tests/tracks.rs::live_pgs_subtitle_toggle_changes_rendered_pixels` | PGS 轨枚举/图形字幕标注、开/关 PGS 后**渲染纹理字幕区域**的像素比较 |
| `tests/tracks.rs` 的 `pgs::tests::*`（4 条，平时就跑） | 生成器自检：段类型/长度、PCS 位置、PDS 无计数、RLE 解码回整块白 |

```bash
cd /home/qqmr/nova-wt/rm-track-live
CARGO_TARGET_DIR=/home/qqmr/nova/target/w-rm-track-live \
  cargo test -p nova-playback-mpv --test tracks -- --ignored --test-threads=1 --nocapture
```

连 `tests/live.rs` 的渲染回读用例一起跑（本次也重跑了，确认回读提取没有回归）：

```bash
CARGO_TARGET_DIR=/home/qqmr/nova/target/w-rm-track-live \
  cargo test -p nova-playback-mpv --test live -- --ignored --test-threads=1 \
  live_render_fills_whole_target_with_dirty_host_state
```

## 2. 验收 1：无声双音轨 —— 通过

素材（临时目录，ffmpeg 现造，15s）：

```bash
ffmpeg -v error \
  -f lavfi -i testsrc=duration=15:size=320x240:rate=15 \
  -f lavfi -i sine=frequency=440:duration=15 \
  -f lavfi -i sine=frequency=880:duration=15 \
  -map 0:v -map 1:a -map 2:a \
  -c:v mpeg4 -c:a:0 aac -c:a:1 ac3 \
  -metadata:s:a:0 language=eng -metadata:s:a:1 language=jpn \
  -pix_fmt yuv420p -y dual.mp4
```

实测（`--nocapture` 输出，2026-08 本机）：

- `TracksChanged` 枚举出 2 条音轨：id=1 `aac`/`eng`、id=2 `ac3`/`jpn`（顺序与 mpv
  `track-list` 一致）；视频 1 条、字幕 0 条。
- 起播默认选第一条，`EngineMetrics::audio_codec = "AAC (Advanced Audio Coding)"`。
- `select_audio(2)` 后 **513 ms** 内 `audio_codec = "ATSC A/52A (AC-3)"`，
  `time-pos` 333.3ms → 866.7ms。
- 再 `select_audio(1)` 后 `audio_codec` 变回 `"AAC (Advanced Audio Coding)"`，
  `time-pos` 866.7ms → 1.4s。
- 全程无 `EngineEvent::Error`，换轨后 `TracksChanged` 仍是同样两条音轨。

判定：枚举、切换、读回已选轨、位置推进四项都满足；失败信息会带上 `audio-codec` 的实际值
与位置差值。

**读回方式的边界**：引擎没有暴露 `aid` 的公开读法，所以"已选轨"用
`EngineMetrics::audio_codec`（mpv `audio-codec` 属性）读回，靠两条音轨**编码不同**
（aac vs ac3）区分。它证明"解码器换到了另一条轨"，不证明 `aid` 数值本身；同一个读法
在切回时也必须变回来，防止"只变一次就卡住"。

## 3. 验收 2：PGS 图形字幕像素 —— 通过

夹具（临时目录）：

1. `tests/support/pgs.rs` 生成 `block.sup`（874 字节）：640×360 画布，白块
   `x=160,y=200,w=320,h=120`，PTS 1s 显示、4s 清屏。
2. ffmpeg 造 6s 纯色背景并封装：

```bash
ffmpeg -v error \
  -f lavfi -i color=c=0x202020:s=640x360:d=6:r=10 \
  -i block.sup -map 0:v -map 1:s \
  -c:v mpeg4 -c:s copy -pix_fmt yuv420p -y pgs.mkv
```

3. `MpvEngine` 打开 mkv（`SubtitleSelection::Off`），`render()` 到 640×360，用
   `tests/support/texture_readback.rs` 把引擎纹理读回 RGBA8；`blend-subtitles=video`
   会把字幕烧进这一层，所以读回的就是"观众看到的字幕"。

实测（同一段背景，字幕区域 320×120 = 38400 像素）：

| 状态 | 亮像素（luma ≥ 200） | 区域平均亮度 | 位置 |
|---|---|---|---|
| PGS 关闭（基线） | 0 / 38400（0%） | 31.52 | 1.3s |
| 选中 PGS（id=1） | **38400 / 38400（100%）** | **255.00** | 1.7s |
| 再次关闭 | 0 / 38400（0%） | 31.52 | 2.1s |

- 字幕轨枚举：1 条，codec 含 `pgs`（`hdmv_pgs_subtitle`），`is_bitmap_subtitle() = true`
  （图形字幕标注没丢）。
- 区域外对照（左上 64×64）：关闭 / 选中两帧平均亮度都是 31.5027，差 0 →
  背景确定、白块没有跑偏，差异确实来自字幕。
- 开/关两帧逐像素比较：亮度差 ≥ 40 的像素 **38400 个，全部落在字幕区域内**
  （区域外 0 个）。

判定：选择 PGS 与关闭 PGS 在**渲染纹理**上产生可量化差异，且差异位置与夹具一致；
不是只看 `track-list` 枚举或 `sid` 属性。

**夹具的边界**：只覆盖"单对象 + 单窗口 + 固定调色板 + 无裁剪 + 无调色板更新"的 PGS。
真实片源里的多对象、分片 RLE（ODS 续段）、裁剪、调色板动画没有覆盖；`.sup` 作为
**外挂字幕**（`sub-add`）的路径也没走，用例走的是封装进 mkv 的内嵌轨。

## 4. 本次实际执行的环境与结果

- 环境：Arch Linux；GPU `Mesa Intel(R) Arc(tm) B580 Graphics (BMG G21)`，
  Mesa 26.3.1，EGL 1.5（Surfaceless 平台）；mpv 0.42.0（libmpv）；ffmpeg 9.1
  （`sup` 解复用器 + `pgssub` 解码器，`aac`/`ac3`/`mpeg4` 编码器）。
- `cargo test -p nova-playback-mpv --test tracks`：4 passed（生成器自检）、2 ignored。
- `cargo test -p nova-playback-mpv --test tracks -- --ignored --test-threads=1`：
  **2 passed / 0 failed**，4.3–4.9 s（两次运行；两条用例都真实跑了 libmpv + EGL，不是跳过）。
- `cargo test -p nova-playback-mpv --test live -- --ignored ... live_render_fills_whole_target_with_dirty_host_state`：
  **1 passed**，2.54 s；1920×1080 八段亮度 127.3–130.6（把回读实现提取到
  `support/texture_readback.rs` 之后没有回归）。
- `cargo clippy -p nova-playback-mpv --all-targets -- -D warnings`、`cargo fmt --all -- --check`：
  干净。

## 5. 未覆盖 / 不能宣称的部分

- **真实出声**：全程 `ao=null`。音量、静音、直通（AC3/DTS passthrough）、音画同步、
  多声道下混都没有验证，也不能用这两条用例宣称。
- **真实片源**：没有用用户媒体或下载样本；双音轨是 ffmpeg 合成，PGS 是自造色块。
  真实 PGS 的复杂排版、字号、描边、多语言切换未测。
- **`aid` 数值读回**：见 §2；引擎没有公开 `aid` 访问器，读回走 `audio-codec`。
- **界面层**：不验证 TV/播放页菜单里的轨道列表渲染与点击（那由 `nova-app` 的单测与
  调试通道覆盖）；本用例只到引擎。
- **PGS 外挂路径 / 字幕延迟 / 上抬**：不在本次范围（`sub-delay`/`sub-pos` 另有单测与
  Wayland 验收记录）。
- **性能**：没有测 PGS 叠加的开销、4K 下的回读成本（产品不做回读）。
