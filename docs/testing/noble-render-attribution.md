# 归因实验：软渲染下「纹理整帧黑」是 llvmpipe 还是 libmpv 0.37

> 只记实测数字与结论。起因是 `docs/testing/noble-baseline-acceptance.md` §1.4 的未定性异常：
> 仓库真机用例 `live_render_fills_whole_target_with_dirty_host_state`（1920×1080、GLES、
> 宿主遗留 GL 状态）在 noble 容器 + 包内 libmpv 0.37 上连跑 4 次全挂、回读分段亮度全 0，
> 而宿主 Arch（mpv 0.42 + Mesa 26.3.1 + Arc B580）8/8 满幅。
> 两个变量同时不同（libmpv 版本、渲染后端/驱动），本文把它们拆开测。

## 0. 方法与边界

| 项 | 值 |
|---|---|
| 容器 | `ubuntu:24.04.5 LTS`（`ubuntu:24.04` 镜像），`--cpus=9 --memory=24g`，`docker run --rm`/收尾即删 |
| 容器内 libmpv | `libmpv2 0.37.0-1ubuntu4`（client API **2.2**），SONAME `libmpv.so.2` |
| 容器内 GL | 默认无 `/dev/dri` → llvmpipe；额外一格挂 `--device /dev/dri` → Arc B580 |
| 宿主 | Arch、`mpv 0.42.0`（client API **131078**）、`mesa 26.3.1-arch1.3`（LLVM 23.1.5）、Arc B580 |
| 被测二进制 | 同一个 `cargo test -p nova-playback-mpv --test live --no-run` 产物，`--ignored --exact live_render_fills_whole_target_with_dirty_host_state --test-threads=1 --nocapture` |
| 素材 | 每个用例进程自己用 ffmpeg 现造 `testsrc2` 1920×1080@10fps 6s（容器 6.1.1 / 宿主 9.1） |
| 引擎配置 | `EngineOptions::new().audio_output("null")`，hwdec 走产品默认 `vaapi`（除注明外） |
| 资源 | `CARGO_BUILD_JOBS=9`；一次只跑一个 cargo/一个容器 |

「满幅」= `target_probe::row_bands` 的 8 段亮度全部 ≥ 8（实测满幅时每段 124–134），
「黑」= 8 段全 0.0。

诊断用的两个一次性探针（**不进版本库**）：`examples/render_diag.rs`（复刻该用例，打印
`/proc/self/maps` 里实际加载的 libmpv/libplacebo/libgallium、`EngineDiagnostics`、
每帧回读的非黑比例，并可注入 hwdec / DRM node / mpv 选项 / 洋红预填充）与一个 C 探针
（直连 libmpv render API 打 mpv 的 v 级日志）。探针、临时库目录、临时容器在收尾时全部删除。

## 1. 四格矩阵（同一二进制、同一素材、`--test-threads 1`）

| 格 | 环境 | libmpv | 后端 | 满幅/总数 | 备注 |
|---|---|---|---|---|---|
| **A** | noble 容器 | 0.37 | llvmpipe（Mesa 25.2.8，LLVM 20.1.2） | **2 / 6** | 4 次 8/8 段亮度全 0.0；满幅时 ≈[127.4,127.8,127.7,127.6,126.8,131.9,129.3,130.2] |
| **B** | noble 容器 + `--device /dev/dri` | 0.37 | **Arc B580 / iris**（同 Mesa 25.2.8） | **8 / 8** | 亮度 ≈[127.3,127.8,127.7,127.6,127.5,130.6,130.6,129.4] |
| **C** | 宿主 Arch | 0.42 | llvmpipe（Mesa 26.3.1，LLVM 23.1.5，`LIBGL_ALWAYS_SOFTWARE=1`） | **6 / 6** | 探针另跑 8 次 `avg_nonblack=1.0000` |
| **D** | 宿主 Arch（noble 的 0.37 用 `LD_LIBRARY_PATH` 加载，含 `libplacebo.so.338`+FFmpeg 6.1 库；glibc/Mesa 仍是宿主的） | 0.37 | 宿主 llvmpipe | **6 / 6** | 探针 8 次 `avg_nonblack=1.0000`；`/proc/self/maps` 确认 `libmpv.so.2.2.0`、`libplacebo.so.338` 来自临时目录 |

结论已可看出方向：**同一份 0.37 二进制在宿主 llvmpipe 与两块真 GPU 上都满幅，只在容器的
llvmpipe 上黑**——libmpv 版本不是这条失败的必要条件。

## 2. 再加的对照组（用来钉死「哪个变量」）

| 组 | 环境 | 结果 |
|---|---|---|
| E | noble 容器 + kisak PPA 的 **Mesa 26.3.1**（LLVM 21.1.8，与宿主同版本）llvmpipe | **3 / 8** 满幅（5 黑） → 不是「Mesa 版本低」这么简单 |
| F | E 的配置 + `LP_NUM_THREADS=1` / `=0` | **0 / 6**、**1 / 6** → 线程数不是开关 |
| G | E 的配置 + `GALLIUM_DRIVER=softpipe`（同一容器、同一 libmpv，换纯 C 光栅器） | **6 / 6** 满幅 → 同一容器里换掉 llvmpipe 就好了 |
| H | E 的配置 + `dither-depth=no`（mpv 选项，绕开 rgba16f→8bit 抖动 pass） | 1 / 6 满幅 → 与抖动 pass 无关 |
| I | 宿主 Arch 0.42 + **真 GPU**（iris，无 `LIBGL_ALWAYS_SOFTWARE`） | 6 / 6 满幅 |
| J | 宿主 llvmpipe + `taskset -c 0-8`（把 CPU 压到容器同等的 9 核） | 8 / 8 满幅 → 不是核数/cgroup 配额 |
| K | 容器探针（Mesa 25.2.8）默认 `hwdec=vaapi` / 强制 `hwdec=no` | 各 **5 / 8** 满幅 → 与 VAAPI 回退路径无关 |
| L | 宿主 llvmpipe + `drm_render_node` 指向不存在的路径（模拟容器无 render node，mpv 拿不到 DRM 参数） | 8 / 8 满幅 → 不是「没有 DRM 节点」 |

## 3. 是「回读/同步逻辑」还是「mpv 真的画了黑」

三条证据都指向 **mpv 真的把黑画进去了**，我们的回读与 FBO 同步没问题：

1. **洋红预填充**：每帧渲染前用自建 FBO 把引擎纹理 `glClear` 成洋红（填充自检读到
   `magenta=1.0000`），渲染后回读是 `magenta=0.0000`、`nonblack=0.0000`——纹理被 mpv
   覆盖过，只是内容是黑的；不是「纹理没被碰过 / 读到旧内容」。
2. **mpv 自己的日志（容器黑的那次，v 级）**：正常走到
   `VO: [libmpv] 1920x1080 yuv420p` → `Testing FBO format rgba16f` → `Using FBO format
   rgba16f.` → `Dither to 8.` → `first video frame after restart shown`；
   同一个用例在宿主 llvmpipe 上打的是完全相同的这几行（`GL_VERSION='OpenGL ES 3.2 Mesa
   26.3.1-arch1.3'`）。即 mpv 选的是同一条渲染路径。
3. **mpv 报的是 VO 初始化失败，而且是「迟到的」**：黑的那次在收尾前后出现
   `Video: no video` / `EOF code: 6` / `finished playback, video output initialization
   failed (reason 4)`，引擎据此发出 `Engine("mpv VO 初始化失败：渲染上下文不可用")`
   （`MPV_ERROR_VO_INIT_FAILED = -15`）。这条错误在 20 帧之后才到，所以用例的
   `assert!(state.errors.is_empty())` 仍然过，最终挂在分段亮度断言上——两条断言不矛盾。
4. 我们也核过 `mpv_render_context_update` 时序：黑的那次 `render()` 依旧连续返回
   `true`（25 帧/2.4s，实测 10fps 实时），`MPV_RENDER_UPDATE_FRAME` 没有丢；`texture()`
   尺寸恒为 1920×1080。没有看到「我们把 update 回调读错」的迹象。
5. 现象不止「全黑」：探针里也出现过 `avg_nonblack=0.9946`、`0.0036` 这类**部分**内容，
   与验收里「时有时无、有时只有部分」一致——是 llvmpipe 漏画，不是尺寸/裁剪算错。

## 4. 结论

- **这条失败是容器里 llvmpipe（软渲染实现）导致的，不是 libmpv 0.37 相对 0.42 的回归。**
  - 0.37 这个变量被三个独立环境排除：宿主 llvmpipe（D 6/6 + 8/8）、宿主真 GPU（I 6/6）、
    容器真 GPU（B 8/8）用的都是同一份 noble `libmpv.so.2.2.0`。
  - 同一容器里把 llvmpipe 换成 softpipe（G 6/6）就好，说明锅在 llvmpipe 这一次光栅化/
    JIT 执行，而不在我们的 GL 状态复位、FBO 读取或 mpv 选项。
  - 容器里把 Mesa 从 25.2.8 升到 26.3.1（与宿主同版本，但 Ubuntu 构建、LLVM 21.1.8）
    **仍然复现**（E 3/8），所以「Mesa 版本号」不是唯一变量；剩下的差异落在 Ubuntu 构建的
    llvmpipe + LLVM 20.1.2/21.1.8 与宿主 Arch 的 LLVM 23.1.5 之间（未进一步二分）。
- 对方案 A 的含义：**不需要因为这条重新评估 0.37**；但要记住这是一条**真实上屏**的问题
  （mpv 画黑，不只是回读用例），只出现在「没有可用 GPU / 走 llvmpipe 的环境」里，且是
  环境侧（llvmpipe）性质，与包内 libmpv 版本无关。
- 定位到这里就停：没有改任何产品代码，也没有为它加规避（例如强制 `GALLIUM_DRIVER=softpipe`
  属于运行环境决定的事，不进产品）。

## 5. 未测边界

- **没能在容器里跑 mpv 0.42**（noble 仓库只有 0.37；`ubuntu:26.04` 容器里 libmpv 是 0.41，
  但那里 rustup 反复超时/装不上工具链，放弃）。所以「同一 llvmpipe 下 0.42 是否也黑」
  没有直接反证；反向证据（同一 0.37 在宿主 llvmpipe 上 14/14 满幅）已足以排除 0.37 回归。
- **LLVM 版本没有二分**（容器 20.1.2 / 21.1.8，宿主 23.1.5）；也没试 `MESA_SHADER_CACHE`
  目录为空/只读等组合，因此「llvmpipe 具体哪一步漏画」本文不给定论。
- 没在**其他** llvmpipe 机器上复测（只有本机 12 核 / Arc B580 一台）；
- 真机桌面（compositor + 真实 vsync）、HDR、硬解零拷贝不涉及本次归因；
- 只归因「整帧/部分黑」这一条，没覆盖 `live.rs` 的其它用例（网络超时那两条另有记录）。

## 6. 复现要点

```bash
# A：容器 + 0.37 + llvmpipe（仓库只读挂载，容器内另拷一份编译）
docker run -d --name nova-render-attrib --cpus=9 --memory=24g -v "$PWD:/src:ro" -w /work ubuntu:24.04 sleep infinity
docker exec nova-render-attrib bash -c 'mkdir -p /work && cd /src && tar -cf - --exclude=./target --exclude=./.git . | (cd /work && tar -xf -)'
docker exec nova-render-attrib bash -c 'apt-get update -qq && apt-get install -y --no-install-recommends \
  pkg-config libmpv-dev libclang-dev libdbus-1-dev libfontconfig1-dev libxkbcommon-dev libwayland-dev \
  build-essential curl ca-certificates xz-utils ffmpeg libegl1 libegl-mesa0 libgl1-mesa-dri libgles2'
docker exec -w /work nova-render-attrib bash -lc 'export PATH=$HOME/.cargo/bin:$PATH; CARGO_BUILD_JOBS=9 cargo test -p nova-playback-mpv --test live --no-run'
# 6 次重复，看 rc 与 [target] 分段亮度
docker exec -w /work -e LIBGL_ALWAYS_SOFTWARE=1 nova-render-attrib bash -lc 'for i in 1 2 3 4 5 6; do \
  target/debug/build/nova-playback-mpv/*/out/live-* run --ignored --exact \
  live_render_fills_whole_target_with_dirty_host_state --test-threads=1 --nocapture 2>&1 | grep -E "分段亮度|test result"; done'

# B：同上加 --device /dev/dri（Mesa 25.2.8 的 iris 已能驱动 Arc B580）
# C/D：宿主上 LIBGL_ALWAYS_SOFTWARE=1；D 再叠 LD_LIBRARY_PATH=<noble libmpv 及其依赖>
# G：容器里加 GALLIUM_DRIVER=softpipe（对照：应满幅）
```
