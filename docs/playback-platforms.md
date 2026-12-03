# 播放引擎的平台适配：Windows / macOS / Linux

适用代码：`crates/nova-playback`（引擎无关的会话/进度/恢复策略）、`crates/nova-playback-mpv`
（libmpv + OpenGL render API 实现）。本文只描述**播放这一层**：窗口、原生 runner 与安装包
不在本文范围（`docs/packaging.md`）。

状态一句话：**Linux 已真机验证；Windows/macOS 的代码路径已按平台实现并用 Linux 上可跑的
单测把能测的部分测了，但没有在真机上跑过播放**——下面「未验证项」把每一项的阻塞原因和
需要的证据都写清楚，不把未验证说成支持。

## 1. 三平台各自靠什么拿到 GL 符号

mpv 的 `MPV_RENDER_PARAM_OPENGL_INIT_PARAMS` 要求调用方提供 `get_proc_address`
（`mpv/render_gl.h`，绑定见 `libmpv2-sys` 的 `mpv_opengl_init_params`）。这段回调**必须**
在之后的每次 `mpv_render_context_render()` 里都还能用，而宿主（Slint 的 femtovg 后端）只在
`RenderingSetup` / `BeforeRendering` / `AfterRendering` 回调里给一个
`GraphicsAPI::NativeOpenGL { get_proc_address: &dyn Fn(...) }`——那个借用活不过回调
（`i-slint-renderer-femtovg` 的 `with_graphics_api` 每次都新建一个闭包，见其 `opengl.rs`）。
所以符号来源分三段：

| 阶段 | 谁提供 | 说明 |
|---|---|---|
| 装载我们自己的 GL 入口点（22 个） | 宿主 loader | `GlFunctions::from_slint_api`，回调作用域内完成 |
| `mpv_render_context_create` 期间的批量取符号 | 平台入口点 | 见下表 |
| 之后每次 `render()` 里的零散取符号 | 进程级缓存 / 平台入口点 | mpv 会在第一次用到新特性时再来要 |

平台入口点（全部**不链接** libGL/libEGL/libd3d，只用宿主已加载的库）：

| 平台 | mpv 的 `get_proc_address` | 平台入口点 | 为什么这样够用 |
|---|---|---|---|
| Linux | 我们自己的 C 回调（`ffi::mpv_get_proc_address`） | `eglGetProcAddress`（从宿主 loader 里取到并记住） | Mesa 的 `eglGetProcAddress` 连 GL/GLES 核心函数一起返回；现有真机路径是 GLES 3.2 |
| Windows | 同一个回调 | `wglGetProcAddress`（从宿主 loader 里取到；宿主走 ANGLE 时退到 `eglGetProcAddress`）**+ 预热的 GL 1.x 核心表** | `wglGetProcAddress` **不返回 GL 1.0/1.1 的函数**，这批只能从 `opengl32.dll` 导出表拿，而那是宿主 loader 干的活（glutin `api/wgl/display.rs:182`：先 `wglGetProcAddress`，拿不到再 `GetProcAddress(opengl32)`）。必须在离开 loader 作用域前把核心表灌进缓存（`src/gl_symbols.rs`） |
| macOS | **直接把 `libc::dlsym` 交给 mpv**（`ctx = RTLD_DEFAULT`） | `dlsym` | `dlsym` 的签名 `void *(void *, const char *)` 与 `mpv_opengl_get_proc_address` 逐字一致，不需要我们这层回调；Apple 的 `OpenGL.framework` 导出全部 GL 符号（含 3.2 core profile 用到的入口点），而 glutin 在 macOS 上链接 `-framework OpenGL`，进程启动时框架已在全局作用域里 |

### 1.1 缓存的两个硬条件：只收可调用地址、每代必清

`wglGetProcAddress` 的返回值**不能只看是否 NULL**：

1. **非 NULL 的失败哨兵**。WGL 的 ICD 转发层出现过用 `1` / `2` / `3` / `-1` 表示"这个名字在当前
   pixel format 下没有入口点"。本机没有 Windows 真机，无法在这里复现，所以写法是**不依赖驱动
   行为**：`ffi::is_callable_proc` 先挡掉这四个哨兵与零页（`< 0x1000`），过不了就当解析失败返回
   NULL，且**不写缓存**（`ffi::remember_proc` 是所有写入的唯一入口）。
   - 宿主那一侧**不能指望**：glutin 0.32.3 的 WGL loader 只判 `is_null()`
     （`glutin-0.32.3/src/api/wgl/display.rs:183`），会把哨兵原样返回，所以
     `ffi::load_required` 对 loader 给的值同样过滤一遍。
2. **指针的生命周期跟着 pixel format / 上下文走**。`wglGetProcAddress` 的地址只保证对**当前
   pixel format** 的上下文可用；glutin 每建一次窗口/上下文都会重新 `SetPixelFormat`
   （`api/wgl/config.rs:295`、探测版本时用另一个 dummy pixel format，`api/wgl/mod.rs:119`），
   而它自己从不缓存取符号结果（`display.rs:183` 每次现取）。`eglGetProcAddress` 同理依赖上下文。
   因此符号缓存是**进程级但有世代**的：每次装载（= 每次 `RenderingSetup`）调
   `ffi::begin_proc_epoch()`，先清空缓存并清掉旧 resolver，再装新的——冷启动只是清一个空表，
   上下文重建则保证不会把上一个上下文的地址喂给新上下文。

这两条都是纯安全代码，**没有新增任何 `unsafe`**：过滤是整数比较，清缓存是 `HashMap::clear`。

mpv 自己的头文件就把这件事写明了（绑定注释原文）：

> Usually, you can simply call the GL context APIs from this callback (e.g.
> glXGetProcAddressARB or wglGetProcAddress), but some APIs do not always return pointers
> for all standard functions (even if present); in this case you have to compensate by
> looking up these functions yourself when libmpv wants to resolve them through this
> callback.

**没有为这些平台新增任何 `unsafe`**：Windows 的入口点是通过宿主的 loader 拿到的普通代码指针
（与 Linux 现有的 `eglGetProcAddress` 同一条路径），macOS 则是把 `libc::dlsym` 的函数地址
直接塞进 `mpv_opengl_init_params`（类型本来就对得上，不需要 `transmute`）。平台相关的
`unsafe` 只有一处**既有**代码按平台换了调用约定（`ProcResolverFn`：Windows 的
`wglGetProcAddress` 是 `WINAPI`）。

> 32 位 Windows 不支持：`GlFunctions` 的入口点按 `extern "C"` 声明，而 GL 在 32 位 Windows
> 上是 `stdcall`。发布目标是 x86_64 / aarch64。

## 2. 宿主（runner / 应用侧）必须做的事

1. **避免 GLES 2.0 / 低于 3.0 的上下文**（**不是**"要 core 上下文"）。应用侧已经在做：
   `crates/nova-app/src/ui.rs` 的 `select_graphics_backend()`，`DESKTOP_OPENGL_VERSION = (3, 2)`
   → `BackendSelector::new().require_opengl_with_version(3, 2)`（在 `release/port-app` /
   `release/integration` 上已接入；本分支的 `nova-app` 还没这个调用，合入后以那边的为准）。
   它到底换来了什么，要按源码看：
   - 传递链：`require_opengl_with_version(3, 2)` → `RequestedOpenGLVersion::OpenGL(Some((3, 2)))`
     （`i-slint-backend-selector-1.19.1/api.rs:94`）；femtovg 的 winit 后端把它变成
     `ContextAttributesBuilder::new().with_context_api(ContextApi::OpenGl(Some(Version { 3, 2 })))`
     （`i-slint-backend-winit-1.19.1/renderer/femtovg/glcontext.rs:117`）——**没有**
     `.with_profile(...)`，即 profile 保持 glutin 的"未指定"（`glutin-0.32.3/src/context.rs:194`）。
   - **Windows 因此拿到的是 Compatibility profile，不是 core**：glutin 的 WGL 后端对
     "未指定 profile"走 `pick_profile(None, Some(3.2))`，而只有 `>= 3.3` 才自动选 Core，
     3.2 落到 **Compatibility**（`context.rs:672-686`）；随后把
     `WGL_CONTEXT_PROFILE_MASK_ARB = CONTEXT_COMPATIBILITY_PROFILE_BIT_ARB` 交给
     `wglCreateContextAttribsARB`（`glutin-0.32.3/src/api/wgl/context.rs:84-97,120-123`）。
     所以别在文档 / 提示文案里说"Windows 上是 core 上下文"，也别指望 3.2 就自动变 core。
   - macOS：这个请求基本不决定 profile。CGL 后端自己按 **4.1 core → 3.2 core → legacy** 的
     顺序挑第一个能用的 pixel format（`glutin-0.32.3/src/api/cgl/config.rs:106-121`），
     所以 macOS 上大概率是 core（哪个 profile、什么 GPU 上——未真机验证）。
   - Linux：EGL 下用同一套 `pick_profile`，3.2 → Compatibility；现有真机路径是 GLES 3.2。
   - **为什么 Compatibility 就可以了**：我们只需要 FBO 与 `glBlend*Separate`、`glGetString`
     这类 GL 2.0–3.0 时代的入口点，它们在 3.2 Compatibility 里全都在；mpv 的 render API
     最低也就是 GL 2.1。真正不能接受的是 **GLES 2.0**（没有 `glGenFramebuffers`）与低于
     3.0 的上下文——那才是 `require_opengl_with_version(3, 2)` 要挡的东西。
   - **它也不是硬保证**：femtovg 在首选属性创上下文失败时会拿默认属性重试
     （`glcontext.rs:137-143`），重试出来的版本/ profile 由驱动决定。那种情况下不会"以为什么都能用"：
     `GlFunctions::from_slint_api` 会报入口点解析失败，FBO 不完整时 `gl.rs` 会把版本串与
     需要的上下文写进错误。
2. **在 `RenderingSetup` 里** `MpvEngine::new` + `attach_gl`（GL 上下文 current），
   **在 `BeforeRendering` 里** `render(fbo, w, h)`，`AfterRendering` 之后再让 Slint 呈现。
3. **同一个线程**：render context 只在持有 GL 上下文的那个线程用（`PlaybackEngine: Send`
   只表示可以搬家，不表示可以并发）。mpv/macOS 的 Cocoa 也要求渲染在主线程。
4. 视频纹理来自 `MpvEngine::texture()`，交给
   `BorrowedOpenGLTextureBuilder::new_gl_2d_rgba_texture`——三平台一致，8bit RGBA8。

## 3. 选项（哪些是平台相关的）

`EngineOptions::mpv_options()` 的固定清单三平台通用（`config=no`、`load-scripts=no`、
`vo=libmpv`、`osd-level=0`、`tone-mapping=auto` …），平台差异只有两处：

- **硬解**（见下表）；
- **`gpu-api`**：Linux / Windows 设 `opengl`；**macOS 不设**——mpv 0.42 在 macOS 上没有任何
  `type = "opengl"` 的 ra_ctx（`video/out/gpu/context.c:78-137`），设了必然 -7；而
  `vo=libmpv` 的 GL 路径不读这个值（`video/out/opengl/libmpv_gl.c:53-56`），render API 由
  `MPV_RENDER_PARAM_API_TYPE=opengl` 决定。详见 §7.5。

| 平台 | 默认 `hwdec` | 零拷贝的前提 |
|---|---|---|
| Linux | `vaapi` | 必须把 DRM render node（`/dev/dri/renderD*`）通过 `MPV_RENDER_PARAM_DRM_DISPLAY_V2` 交给 mpv，否则 `Could not create a VA display.` 并静默退软解（ADR-0001 坑 1） |
| Windows | `d3d11va` | GL 上下文与 D3D11 的 interop 只有 **WGL_NV_DX_interop2**（NVIDIA）这条路能真零拷贝；其它驱动是否支持**未实测**，若不支持 mpv 会自己落到 `d3d11va-copy`（硬解 + 每帧回读），此时界面必须明说"走了回读路径"（见 §5）。不要把它写成"Intel/AMD 必然回读"——那是推测 |
| macOS | `videotoolbox` | CVPixelBuffer → GL 纹理由 mpv 自己完成，不需要我们传原生资源 |

- **不用 `gpu-context`**：render API 用的是调用方给的上下文，`gpu-context` 只影响 mpv 自己
  建上下文（`vo=gpu` 独立窗口），设了没有意义。
- **不用 `*-copy`**：ADR-0001 实测 4K HEVC10 下 `vaapi-copy` 比软解还慢 67%。
- 硬解选型按平台枚举（`options::TargetOs`），三个平台的映射在 Linux 上也有单测
  （`hwdec_mapping_covers_every_target`），避免默认值分支被写错却没人发现。

## 4. 原生链接

`libmpv2-sys` 的 build.rs 只发 `cargo:rustc-link-lib=mpv`，**不发搜索路径**。本 crate 新增的
`build.rs` 因此只做两件事：

- 设了 `NOVA_MPV_LIB_DIR` 就加 `-L`（三平台通用；**不设时 Linux 行为与改动前完全一致**）；
- Windows/macOS 上检查目录里到底有没有对应产物，没有就 `cargo:warning` 说清缺什么。

| 平台 | 需要的产物 | 运行期 |
|---|---|---|
| Linux | `libmpv.so`（发行版/`packaging/` 负责） | 默认搜索路径即可 |
| Windows | `mpv.lib`（MSVC）或 `libmpv.dll.a`（GNU）；运行期是 `libmpv-2.dll` | DLL 必须与 exe 同目录或落在 `PATH`（打包那一步负责） |
| macOS | `libmpv.dylib` | 需要 rpath：本 crate 的集成测试用 `cargo:rustc-link-arg-tests` 指到同一目录；**产品二进制的 rpath、签名与分发都在 runner/打包那一步**，本文不代为规定做法 |

**`-L` 到底能不能到最终消费方？能，但只对动态库成立**（本机实测，两个独立实验）：

- 玩具工程：`sys` 的 build.rs 发 `rustc-link-lib=dylib=probelib`（模拟 `libmpv2-sys`），`mid` 的
  build.rs 发 `rustc-link-search=native=<dir>`（模拟本 crate），`bin` 依赖 `mid`。结果：`bin` 的
  rustc 命令行里**带上了** `-L native=<dir>`，产物出现 `NEEDED libprobelib.so`——依赖的 build
  script 里的搜索路径会随 rlib 元数据传到最终链接。
- 本仓库：`NOVA_MPV_LIB_DIR=/tmp/nova-mpv-libdir cargo build -p nova-app --bin nova-desktop -v`
  的三条 rustc 命令行里都有 `-L native=/tmp/nova-mpv-libdir`（含 `nova-desktop` 那条）；
  `cargo test -p nova-playback-mpv --no-run -v` 的 `live`/`tracks` 目标同样带。
- **静态 libmpv 不成立**：同一玩具工程把 `-l` 换成 `static` 后，`sys` 自己就失败
  （`could not find native static library`）——rustc 在**发 `-l` 的那个 crate** 里就要解析静态库，
  依赖方的 `-L` 帮不上。`libmpv2-sys 4.0.1` 固定发的是动态 `-l mpv`，所以本项目的路径成立；
  若将来改成静态链，得用 `RUSTFLAGS=-Lnative=<dir>` 或把库装进工具链默认目录。

## 5. 硬解降级的文案

`EngineDiagnostics::hwdec_notice()` 区分两种降级（同一句文案会把 Windows 的常见回落说错）：

| 实际值 | 文案要点 |
|---|---|
| `no` | "硬件解码未生效（请求 …，实际 no），正在使用软件解码" |
| `*-copy` | "硬件解码走了回读路径（请求 …，实际 …-copy）：帧要从 GPU 拷回 CPU，4K 片源可能比软解还慢" |

判据仍是精确匹配（`hwdec_is_acceptable`）：`auto*` 只要没落到 `no` 就算成功，显式请求则
要求逐字相等——`vaapi` 与 `vaapi-copy` 不是同一件事。

## 6. 已验证 / 未验证

**已在 Linux 真机验证（本次改动后重跑）**

- `cargo test -p nova-playback-mpv --test tracks -- --ignored`：libmpv 0.42 + EGL surfaceless
  + VAAPI 硬解 + render API 出帧 + PGS 字幕像素断言，2/2 通过（4.2 s）。
- 单测：`gl_symbols`（核心表完整性、预热只缓存非空）、`options`（三平台硬解映射）、
  `nova-playback`（`*-copy` 文案）全绿。

**纯逻辑回归（Linux 上可跑，`cargo test -p nova-playback-mpv --lib`）**

- `ffi::wgl_failure_sentinels_are_not_callable`：0/1/2/3/-1 与零页地址都不可调用。
- `ffi::remember_proc_rejects_sentinels_and_keeps_real_addresses`：哨兵不入缓存，真地址入缓存。
- `ffi::resolve_filters_sentinel_from_native_entry_point`：原生入口点返回哨兵 → `resolve` 返回
  NULL 且不缓存；返回真地址 → 缓存、第二次命中缓存。
- `ffi::begin_proc_epoch_drops_stale_cache_and_resolver`：换代后旧 resolver 归零、旧缓存清空，
  `resolve` 拿不回旧地址（冷启动 / 上下文重建都不能复用旧指针）。
- `ffi::proc_resolver_symbols_prefer_the_native_entry_point`、`gl_symbols::*`、`options::*`。

**`build.rs` 各平台 cfg 的分支**也直接验过：把 build.rs 单独编成可执行文件，用
`CARGO_CFG_TARGET_OS` 分别喂 `linux` / `windows` / `macos` 观察输出——Linux 只发 `-L`（不设
变量时什么都不发）、Windows 不设变量时给一条提示、缺产物时给一条列出候选文件名的警告、
macOS 只对现有集成测试目标发 `rustc-link-arg-tests`。本 crate 没有 bench 或 example，Cargo 会拒绝针对不存在目标的链接指令；手工执行 build.rs 只能看到输出，验证不了这一层。

**未验证（无真机，且本机无法交叉编译：没有 rustup target，`rust-src`/std 里没有
`x86_64-pc-windows-msvc`、`aarch64-apple-darwin`）**

| 项 | 阻塞原因 | 需要什么证据 |
|---|---|---|
| Windows 端到端播放 | 无 Windows 机器；`wglGetProcAddress` + 核心表预热 + 哨兵过滤只做了逻辑单测 | `hwdec-current=d3d11va`、`video-params/pixelformat=d3d11`、`render` 成本与分辨率无关 |
| Windows 真零拷贝 | 取决于 WGL_NV_DX_interop2；其它驱动的行为**未实测**（不写成必然） | 驱动 + 显卡型号记录，以及是否出现"回读路径"提示 |
| macOS 端到端播放 | 无 Mac 机器；`dlsym` 作为 mpv 回调只做了签名一致性论证 | `hwdec-current=videotoolbox`、GL 版本串、无逐帧回读 |
| macOS 分发（rpath / 签名等） | 属于打包范畴 | 见 `docs/packaging.md` 与 runner |
| Windows/macOS 集成测试 | `tests/support/headless_gl.rs` 是 Linux EGL 夹具（`dlopen("libEGL.so.1")`），因此 `tests/tracks.rs`、`tests/live.rs`、`tests/soak.rs` 整个目标用 `#![cfg(target_os = "linux")]` 关掉——**不假装它们在那两个平台上跑过** | 需要平台自己的无窗口 GL 夹具（Windows: WGL + 隐藏窗口；macOS: CGL） |

平台适配本身仍有已知限制：

- macOS 的 OpenGL 已被 Apple 标记为 deprecated（4.1 core 是上限），mpv 也只在 GL 上给到这条
  路径；要换 Metal 得同时换掉 Slint 的渲染后端（wgpu/skia），不在本次范围。
- Windows 上 `--hwdec=d3d11va` 在 GL render API 下永远受 WGL/D3D11 interop 限制；真正的
  零拷贝需要 mpv 的 D3D11 render API，而它与 femtovg 的 GL 上下文不共享设备。
- 3 平台之外（Android/iOS）没有适配，`TargetOs::Other` 落到 `hwdec=auto-safe`。

## 7. macOS 上「播放引擎内部出错」怎么定位（假设，待 CI 证据）

观测（GitHub run 47028072885，`workflow_dispatch` + `playback_smoke=true`，macos-15 arm64
runner，对**解包后的最终包**跑 `packaging/macos/accept.sh` 第 9 步）：`capability` 通过，
`run` 退出 1，唯一的失败信息是界面文案
`播放引擎内部出错，重试通常能恢复；若反复出现请查看日志`。

这一节记录**读代码能确定的部分**与**尚未验证的候选成因**。新版 driver 已经把失败现场
（产品日志尾部 / mpv 错误类别 / 最后一次 metrics）打进 stderr 与 `--report`（见
`packaging/native-smoke/README.md` §2），下一轮 CI 就能用它把下面几条排除掉。

> **已定位，待 CI 复验**：两个原因。①随包的 macOS libmpv 根本没编入 lua，所以
> `load-scripts` / `ytdl` 两个 option 不存在（已由 run 47043357661 复验通过）；②macOS 上
> `gpu-api=opengl` 必然 -7，而它对我们的渲染没有作用。证据、代码路径与修法见 §7.5；
> §7.2 的 H1–H4 假设**不再需要**，保留作判别表的背景。

### 7.1 这句话本身只排除了「网络 / 认证 / 格式 / 解码 / 卡死」

- 界面文案：`crates/nova-playback/src/error.rs:51` —— `PlaybackError::Engine(_)` 的 `hint()`。
- 分类器：`crates/nova-playback-mpv/src/error.rs:35`（`classify()`）只在两种情况下产出
  `Engine`：
  - `MPV_ERROR_VO_INIT_FAILED`（-15）→ `Engine("mpv VO 初始化失败：渲染上下文不可用")`
    （`error.rs:70-73`）；
  - **其它任何没映射的错误码**（-14 `AO_INIT_FAILED`、-20 `GENERIC`、-11 / -12 …）
    → `Engine("mpv 播放失败（code N: …）")`（`error.rs:74-77`）。
  映射表里只有 -17 / -18 / -19 / -16 / -13（`error.rs:12-19`）；`Network` / `Auth` /
  `NotFound` / `Unsupported` / `Decode` / `Stalled` 各有自己的文案（`error.rs:38-49`）。
- 三类**不经 mpv end-file** 的 `Engine` 来源：
  - `loadfile` 命令失败：`crates/nova-playback-mpv/src/worker.rs:1005-1012`；
  - `Player::fail(&str)`：`crates/nova-app/src/player/mod.rs:2594-2601`（涵盖
    `engine.open` 失败 `mod.rs:1718-1719`、`RenderingSetup` 的 setup_error
    `mod.rs:1583-1585`、无服务器 / 无播放源 `mod.rs:1381`、`1435` 等）；
  - 引擎建不起来：`crates/nova-playback-mpv/src/engine.rs:243`（`attach_gl`）、
    `engine.rs:169-215`（option / initialize / worker 线程）、
    `crates/nova-playback-mpv/src/gl.rs:155`（Slint 后端不是 OpenGL）。

结论：这条文案等于「mpv 报了个不属于那几类的东西，或者是播放器自己的准备阶段失败」。
它**既不能**说明是解码问题，也**不能**说明是渲染问题。

### 7.2 候选成因（按可能性排序；都还没在 macOS 上验证）

> **已被 §7.5 取代**：下面 H1–H4 写在本轮定位之前，实际真因是随包 libmpv 没编 lua、
> `load-scripts` / `ytdl` 不存在。保留本节只是因为 H2 里引用的构建配置清单仍是证据。

**H1（最可能，且与「虚拟机 runner」吻合）：mpv 报了一个映射表里没有的错误码。**
- 具体候选：`AO_INIT_FAILED`(-14)（GitHub 的 macOS runner 是没有音频设备的虚拟机，
  默认 `ao` 是 auto；ml 侧的 `ao` 只在 `silent` 测试模式里被设成 `null`，
  见 `crates/nova-app/src/player/mod.rs:371-381`）／`GENERIC`(-20)／`PROPERTY_ERROR`(-11)。
- 依据：`hwdec` 走 `videotoolbox`（`crates/nova-playback-mpv/src/options.rs:70`），
  而目标是**没有 VideoToolbox 硬件解码器的虚拟机**；VT 不可用时 mpv 通常退回软解，
  但退回失败 / 回退发生在 `vd_lavc` 的 hwdec 初始化阶段时会以 end-file 错误收场，
  这类错误码不在映射表里 → 正是这句文案。
- 待证：新版诊断里应出现 `engine_category=Engine` 且 `engine_line` 带
  `code -14` / `code -20`，`mpv 日志尾部` 里有 `vd/` / `vo/` / `[error]` 行。

**H2：VT + OpenGL interop 本身失败（不是解码不可用）。**
- 依据：随包的 libmpv 是**第三方固定构建**（`packaging/macos/pins.lock:43-56`，
  `labyrinth-apps/libmpv-builds` darwin release）。该 release 的构建配置
  （`darwin/nix/packages/mk-pkg-mpv/default.nix`，rev `3fd3031`）用
  `-Dauto_features=disabled` 起步，显式开的是 `gl` / `plain-gl` / `cocoa` /
  `gl-cocoa` / `coreaudio` / `videotoolbox-gl`，**没有**开 `videotoolbox-pl`、
  `vulkan`、`macos-cocoa-cb`。也就是说 interop 代码在，但 `videotoolbox-gl` 要
  在宿主 GL 上下文里用 `CGLTexImageIOSurface2D` 上传 `CVPixelBuffer`；Apple 的
  半虚拟化 GPU + GL 4.1 core 组合下这条路径**未经验证**（本仓库 §6 已把「macOS
  端到端播放」列为未验证）。
- 待证：`metrics.hwdec_active` 是 `null`（没起来）或 `no`，`engine_line` 里
  mpv 尾部有 `videotoolbox` / `interop` / `CGL` 字样。

**H3：我们自己的 GL/FBO 路径在 macOS 上没建起来（`Engine` 来自 player 侧，不是 mpv）。**
- 依据：`attach_gl` 失败会把 `error.hint()` 存进 `setup_error`
  （`crates/nova-app/src/player/mod.rs:390-392`），随后 `tick` 里 `fail(&error)`
  （`mod.rs:1583-1585`）→ 同样是这句文案；`gl.rs` 的 FBO 完整性检查、
  `from_slint_api` 的入口点装载都可能在这里失败。macOS 的 GL 4.1 core 上下文与
  Linux 的 GLES/GL 3.x 是两套行为。
- 待证：诊断里 `engine_category=unknown`（app.log 里没有 `播放失败，分类=` 行），
  但 `engine_line` 是 `无法从 Slint 装载 GL 入口点` / `mpv 接入 GL 失败` 之类。

**H4：起播前的产品侧失败（与 macOS 无关）。**
- 依据：`Player::fail(&str)` 的同一条路径也覆盖「这个条目没有可播放的版本」等
  （`mod.rs:1435`）。但同一份夹具在 CI 的 Linux 侧从未如此失败过（**未验证**：
  本机没有跑通过完整 `run`，因为 Linux 侧要求 Wayland 合成器）。
- 待证：`metrics.state` 是失败态而 `position_ms == 0`、`first_frame_ms == null`，
  且 app.log 里完全没有 mpv 的行。

### 7.3 判别表（下一轮 CI 用新诊断直接对号）

| 诊断里看到什么 | 结论 |
|---|---|
| `engine_category=Engine` + `engine_line` 带 `code -15` | VO 初始化失败：mpv 认为渲染上下文不可用 → 查 H2/H3 |
| `engine_category=Engine` + `code -14` | 音频输出初始化失败 → runner 无音频设备，属环境问题，不修产品 |
| `engine_category=Engine` + `code -20/-11` + 尾部有 `vd`/`videotoolbox` | hwdec 相关 → H2（先在测试侧用 `hwdec=no` 复跑确认，再决定产品是否按平台降级） |
| `engine_category=unknown` + `engine_line` 是 `engine.open 失败` / `播放器 setup 错误` | player 侧（H3/H4），与 mpv 错误码无关 |
| `app.log_bytes` 极小、`app.log_tail` 为空 | 产品没来得及记日志（崩溃 / 卡在更早的阶段）→ 看 `app.exit_code` 是否 -11 之类 |

### 7.4 已知的诊断缺口（**曾经**是缺口：现在已补）

`Player` 侧把 `Engine` 错误写进日志时只用了 `Display`（即 `hint()`），原始文本丢掉——
这就是产品日志里只剩一行「播放引擎内部出错」的原因。这条缺口已经在本轮补上：

- `crates/nova-app/src/player/mod.rs:363`（GL 入口点装载）/ `386`（建引擎）/ `392`（接入 GL）
  / `1718`（`engine.open`）/ `1756`（引擎错误）现在的写法是
  `tracing::warn!(%error, raw = ?error.raw_message(), "…")`：`error` 仍是给人和界面看的
  `hint()`，`raw` 是脱敏后的原始文本（`PlaybackError::raw_message()`，
  `crates/nova-playback/src/error.rs:68`，内部走 `redact_secrets`，见 `error.rs:112`）。
- 脱敏覆盖 http(s) 地址、**不带 scheme** 的 `host:port/…`、以及
  `api_key` / `token` / `password` / `secret` / `authorization` 这几类键（含 `Authorization:
  Bearer <令牌>` 这种键值被空格分开的写法，`error.rs:248-262` 有用例）；直链里的一次性
  令牌不会因为加了 `raw` 就漏进日志。
- `setup_error`（界面文案）仍然只存 `hint()`：用户看到的文案不变，原始文本只进日志。

### 7.5 已定位，待 CI 复验：随包的 libmpv 没有 lua + macOS 不设 `gpu-api`

**结论（已定位，待 CI 复验）——两个原因，都发生在 `MpvEngine::new` 逐个 `set_option` 阶段：**

1. **随包的 `Mpv.framework` 没有编入 lua**，因此 `load-scripts` / `ytdl` 两个 option 不存在，
   `mpv_set_option_string` 返回 `MPV_ERROR_OPTION_NOT_FOUND`（-5），`fallback_for` 里没有这一项
   → `PlaybackError::engine("mpv option ytdl: …")`。（已由 CI run 47043357661 复验：两条跳过日志
   都出现了，这一条不再是阻塞点。）
2. **macOS 上 `gpu-api=opengl` 必然非法**（-7 `MPV_ERROR_OPTION_FORMAT`），而它对我们
   的渲染没有任何作用——CI 拿到的原始错误是：
   `创建 mpv 引擎失败 … raw=Some("mpv option gpu-api: mpv_set_option_string(gpu-api) 失败:
   error setting option (error -7)")`。

原因 1 的证据（本地对**随包二进制本身**做的，不是推测）：

| 检查 | macOS `Mpv.framework`（`028ddf21…`） | Linux libmpv 0.42（带 lua） |
|---|---|---|
| `strings -a <dylib> \| grep -c '^ytdl$'` 等计数 | `ytdl` **0**、`load-scripts` **0**、`lua` **0**、`osc` **0** | `ytdl` / `load-scripts` 均存在 |
| 其它 option 名（`config`、`terminal`、`idle`、`keep-open`、`network-timeout`、`sub-ass-override` …） | 都在 | 都在 |
| 真机 `set_option` 行为 | 未跑（CI 才会跑） | `no-such-option-xyz` → **-5**；`sub-ass-override=no-such-value-xyz` → **-7** |

二进制来源：`packaging/macos/pins.lock:43`（`labyrinth-apps/libmpv-builds`
`darwin-20261124-mpv0.42.0-ff9.1-g3fd3031`，asset `libmpv-xcframeworks_…_Mpv.zip`，
sha256 `028ddf21a47ef3fb7919fa8a87d50e8a38a3592c197d6d32974b55a0d3c054f9`）。构建侧用
`-Dauto_features=disabled` 起步，lua 不在显式开启的清单里（见 §7.2 H2 的引用）。

原因 2 的证据（mpv v0.42.0 源码，`video/out/`）：

- `gpu-api` 的定义：`video/out/gpu/context.c:216`
  `{"gpu-api", OPT_SETTINGSLIST(context_type_list, &ra_ctx_type_obj_list)}`；合法值是
  `get_type_desc`（同文件 `:172-192`）从 `contexts[]`（同文件 `:78-137`）里枚举出的 `type`
  字符串，不在列表里的值 → `MPV_ERROR_OPTION_FORMAT`(-7)。
- `contexts[]` 在 macOS 上只有两项：`ra_ctx_dummy`（`type = "auto"`，同文件 `:71`）与
  `HAVE_COCOA && HAVE_SWIFT` 下的 `ra_ctx_vulkan_mac`（`type = "vulkan"`，
  `video/out/vulkan/context_mac.m:156`）。
- 所有 `type = "opengl"` 的 ra_ctx 都在 `video/out/opengl/context_*.c`
  （`context_android.c:131`、`context_angle.c:593`、`context_drm_egl.c:737`、
  `context_dxinterop.c:591`、`context_glx.c:343`、`context_wayland.c:236`、
  `context_win.c:381`、`context_x11egl.c:216`），由 `HAVE_EGL_X11` / `HAVE_GL_WIN32` /
  `HAVE_GL_DXINTEROP` / `HAVE_EGL_WAYLAND` / `HAVE_GL_X11` / `HAVE_EGL_DRM` /
  `HAVE_EGL_ANGLE_WIN32` / `HAVE_EGL_ANDROID` 控制，macOS 上一个都不成立。
- 但它对我们本来就没用：`vo=libmpv` 的 GL 路径（`video/out/opengl/libmpv_gl.c:53-56`）
  只从 `ra_ctx_conf` 读 `debug`，不碰 `context_type_list`；render API 由调用方传的
  `MPV_RENDER_PARAM_API_TYPE=opengl` 决定（`video/out/gpu/libmpv_gpu.c:47-56`）。

修法一（原因 1，窄范围，只对这两个 option 放宽）：

- `crates/nova-playback-mpv/src/ffi.rs`：`Handle::set_option` 返回结构化的
  `OptionError`（`Mpv { rc, message }` / `Invalid(String)`），调用方拿得到 libmpv 的**错误码**
  （`OptionError::rc()`）。
- `crates/nova-playback-mpv/src/options.rs`：`OPTION_NOT_FOUND = -5`、
  `skippable_when_missing(name)`（只认 `load-scripts` / `ytdl`）、
  `is_skippable_option(name, rc)`（名字**与**错误码都要对上）、`skip_reason(name, rc)`
  （日志文案）。
- `crates/nova-playback-mpv/src/engine.rs`：`MpvEngine::new` 在设 option 时，只有
  `is_skippable_option` 为真才 `tracing::info!(target: "nova_playback_mpv", "本 libmpv
  未编入 lua：<name> 不存在，等价于已关闭")` 并继续；**其它 option、或同名 option 的其它
  错误码（如 -7 值格式错）仍然直接失败**。跳过的语义是正确的：我们传的就是 `no`，没有
  lua 的构建本来就不加载脚本、也没有 ytdl_hook，目标已自然满足。

为什么不是「所有 option 缺了就跳过」：那会把拼错的 option 名、以及换了构建后真正缺失的
能力一律吞掉，等于静默丢配置。这也是单测 `other_missing_options_still_fail` /
`other_error_codes_still_fail_for_lua_only_options` 锁住的部分。

修法二（原因 2，按平台决定设不设，**不是**错误码放宽）：

- `crates/nova-playback-mpv/src/options.rs`：新增纯函数
  `gpu_api_value(target: TargetOs) -> Option<&'static str>`：Linux / Windows →
  `Some("opengl")`（已实测被接受，行为不变），macOS / Other → `None`（**不设**）。
  `EngineOptions::mpv_options_for(target)` 把 `gpu-api` 插在 `vo` 后面，只有
  `gpu_api_value` 给出值时才插；`mpv_options()` 只是 `mpv_options_for(TargetOs::current())`。
  同样地 `requested_hwdec_for(target)` 让 macOS 的默认硬解也能在 Linux 上断言。
- **没有**把 -7 加进 `is_skippable_option`：错误码级放宽会把真正的“值写错了”一起吞掉；
  这里只是不设一个在 macOS 上既非法又无意义的 option。
- 锁这条规则的测试：`gpu_api_is_opengl_only_where_a_gl_ra_ctx_exists`、
  `macos_option_list_differs_only_by_gpu_api`（macOS 与 Linux 的清单除 `gpu-api` 与
  `hwdec` 外逐条相同）、`macos_hwdec_name_is_videotoolbox`、
  `vo_stays_libmpv_on_every_platform`。

锁原因 1 规则的测试：`lua_only_options_are_skippable_when_missing`、
`other_missing_options_still_fail`、
`other_error_codes_still_fail_for_lua_only_options`、`skip_reason_says_why_and_what_it_means`、
`skippable_names_are_exactly_the_lua_options_in_the_checklist`；真机对照是
`crates/nova-playback-mpv/src/ffi.rs` 里 `#[ignore]` 的
`live_set_option_reports_libmpv_error_codes`（在带 lua 的 libmpv 0.42 上实测
-5 / -7 两个码）。

**macOS 选项合法性逐条核对（mpv v0.42.0 源码）：**

| option | macOS 取值 | 合法性 | 源码出处 |
|---|---|---|---|
| `gpu-api` | **不设**（原来 `opengl`） | 原值 **非法（-7）**；现在不设 | `video/out/gpu/context.c:216`、`:172-192`、`:78-137`；opengl 型 ra_ctx 见 `video/out/opengl/context_*.c` |
| `hwdec` | `videotoolbox` | 合法（`OPT_STRINGLIST`，解析阶段不校验取值） | `video/decode/vd_lavc.c:156`（`OPT_STRINGLIST(hwdec_api)`）、`:281`（`{"videotoolbox", …}`）、`:655-682`（`hwdec_opt_help` 只打印不校验） |
| `vo` | `libmpv` | 合法 | `video/out/vo.c:55`、`:103`（`&video_out_libmpv` 无条件编入） |
| `ao` | 不设（走 mpv 默认 auto） | 合法；`ao=null` 仅测试用 | `audio/out/ao.c:135-147`（`OPT_SETTINGSLIST(audio_driver_list)`）、`:41`/`:71`（coreaudio） |
| `video-sync` | `audio` | 合法（第一个枚举项） | `options/options.c:193-202` |
| `interpolation` | `no` | 合法（`OPT_BOOL`） | `video/out/gpu/video.c:548` |
| `tone-mapping` | `auto` | 合法 | `video/out/gpu/video.c:460-475` |
| `dither-depth` | `auto` | 合法 | `video/out/gpu/video.c:526-527` |
| `blend-subtitles` | `video` | 合法 | `video/out/gpu/video.c:550-553` |
| `sub-auto` | `exact` | 合法 | `options/options.c:743-744` |
| `sub-ass-override` | `yes` | 合法 | `options/options.c:390-396` |
| `osd-level` / `osd-bar` | `0` / `no` | 合法 | `options/options.c:814-815`、`:764` |
| `config` / `terminal` / `idle` / `keep-open` / `network-timeout` | `no` / `no` / `yes` / `yes` / `12` | 合法 | `options/options.c:554`、`:529`、`:913-914`、`:627-630`；`stream/network.c:46` |
| `audio` | `auto` | 合法（`audio` 是 `aid` 的别名） | `options/options.c:644`（`{"audio", OPT_ALIAS("aid")}`）、`options/m_option.h:706-708`（`OPT_TRACKCHOICE` 的 `no`/`auto`） |
| `load-scripts` / `ytdl` | `no` | 名字**不存在**（无 lua 构建）→ 跳过 | `options/options.c:559-564`（`load-scripts` 在 `#if HAVE_LUA` / `HAVE_JAVASCRIPT` / `HAVE_CPLUGINS` 的 `#if` 里）、`:569-571`（`osc` / `ytdl` 在 `#if HAVE_LUA` 里） |

（上一行就是原因 1 的源码侧依据：没编 lua / JS / cplugins 就没有 `load-scripts`，没编 lua 就没有 `ytdl`——与 `strings` 计数为 0、CI 拿到 -5 完全对得上。）

**CI 复验要看什么（本轮）：**

1. macos-15 `playback_smoke=true` 的 app.log 里应出现**两条**
   `本 libmpv 未编入 lua：load-scripts 不存在，等价于已关闭` /
   `…：ytdl 不存在，等价于已关闭`（`target=nova_playback_mpv`，INFO），并且**不再**有
   `创建 mpv 引擎失败`；
2. 应出现 `mpv 引擎已接入 GL`（`crates/nova-app/src/player/mod.rs:395`），且日志里不再有
   `mpv option gpu-api`；
3. 若仍失败，`创建 mpv 引擎失败` 那行现在带 `raw=Some("mpv option …")`，直接给出
   是哪条 option、什么错误码；`mpv 接入 GL 失败` / `engine.open 失败` 同理。

风险与边界：原因 1 的规则**只**在「option 不存在」时生效；原因 2 只是**不设**一个 macOS
上没有意义的 option（Linux/Windows 一字未改）。如果那份构建里有 lua 但缺其它 option，或值
不合法，行为与之前完全一致（直接失败）；没有放宽任何其它错误码，也没有新增 `unsafe`。
