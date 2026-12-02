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
| Windows | 同一个回调 | `wglGetProcAddress`（从宿主 loader 里取到；宿主走 ANGLE 时退到 `eglGetProcAddress`）**+ 预热的 GL 1.x 核心表** | `wglGetProcAddress` **不返回 GL 1.0/1.1 的函数**，这批只能从 `opengl32.dll` 导出表拿，而那是宿主 loader 干的活（glutin `api/wgl/display.rs`：先 `wglGetProcAddress`，拿不到再 `GetProcAddress(opengl32)`）。必须在离开 loader 作用域前把核心表灌进缓存（`src/gl_symbols.rs`） |
| macOS | **直接把 `libc::dlsym` 交给 mpv**（`ctx = RTLD_DEFAULT`） | `dlsym` | `dlsym` 的签名 `void *(void *, const char *)` 与 `mpv_opengl_get_proc_address` 逐字一致，不需要我们这层回调；Apple 的 `OpenGL.framework` 导出全部 GL 符号（含 3.2 core），而 glutin 在 macOS 上链接 `-framework OpenGL`，进程启动时框架已在全局作用域里 |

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

## 2. 宿主（runner）必须做的事

1. **要 core 上下文**：`slint::BackendSelector::new().require_opengl_with_version(3, 2)`
   （Windows 上还顺带缩短启动；见 `i-slint-backend-selector` 的 `require_opengl*`）。
   - macOS：glutin 的 CGL 后端会自己挑最新 profile（4.1 core → 3.2 core → legacy），
     默认请求 GLES 2.0 会先失败再退到默认属性，结果通常是 4.1 core；显式要 3.2 更确定。
   - Windows：Slint 默认请求 GLES 2.0，没有 ANGLE 时退到桌面 GL；GLES 2.0 上
     `glGenFramebuffers` 不存在，`GlFunctions::from_slint_api` 会直接报"入口点解析失败"。
2. **在 `RenderingSetup` 里** `MpvEngine::new` + `attach_gl`（GL 上下文 current），
   **在 `BeforeRendering` 里** `render(fbo, w, h)`，`AfterRendering` 之后再让 Slint 呈现。
3. **同一个线程**：render context 只在持有 GL 上下文的那个线程用（`PlaybackEngine: Send`
   只表示可以搬家，不表示可以并发）。mpv/macOS 的 Cocoa 也要求渲染在主线程。
4. 视频纹理来自 `MpvEngine::texture()`，交给
   `BorrowedOpenGLTextureBuilder::new_gl_2d_rgba_texture`——三平台一致，8bit RGBA8。

## 3. 选项（哪些是平台相关的）

`EngineOptions::mpv_options()` 的固定清单三平台通用（`config=no`、`load-scripts=no`、
`vo=libmpv`、`gpu-api=opengl`、`osd-level=0`、`tone-mapping=auto` …），平台差异只有硬解：

| 平台 | 默认 `hwdec` | 零拷贝的前提 |
|---|---|---|
| Linux | `vaapi` | 必须把 DRM render node（`/dev/dri/renderD*`）通过 `MPV_RENDER_PARAM_DRM_DISPLAY_V2` 交给 mpv，否则 `Could not create a VA display.` 并静默退软解（ADR-0001 坑 1） |
| Windows | `d3d11va` | GL 上下文与 D3D11 的 interop 只有 **WGL_NV_DX_interop2**（NVIDIA）能真零拷贝；Intel/AMD 驱动通常落到 `d3d11va-copy`（硬解 + 每帧回读），此时界面必须明说"走了回读路径"，见 §5 |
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
| macOS | `libmpv.dylib` | 需要 rpath：本 crate 的测试用 `cargo:rustc-link-arg-tests` 指向同一目录；**产品二进制的 rpath 由 runner 加**（`@loader_path/../Frameworks` 或绝对路径），公证按 `docs/packaging.md` |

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

**未验证（无真机，且本机无法交叉编译：没有 rustup target，`rust-src`/std 里没有
`x86_64-pc-windows-msvc`、`aarch64-apple-darwin`）**

| 项 | 阻塞原因 | 需要什么证据 |
|---|---|---|
| Windows 端到端播放 | 无 Windows 机器；`wglGetProcAddress` + 核心表预热只做了逻辑单测 | `hwdec-current=d3d11va`、`video-params/pixelformat=d3d11`、`render` 成本与分辨率无关 |
| Windows 真零拷贝 | 取决于 WGL_NV_DX_interop2（NVIDIA）；Intel/AMD 预期落 `d3d11va-copy` | 驱动 + 显卡型号记录，以及是否出现"回读路径"提示 |
| macOS 端到端播放 | 无 Mac 机器；`dlsym` 作为 mpv 回调只做了签名一致性论证 | `hwdec-current=videotoolbox`、GL 版本串为 4.1 core、无逐帧回读 |
| macOS 公证/分发 | 属于打包范畴 | 见 `docs/packaging.md` 与 runner |
| Windows/macOS 集成测试 | `tests/support/headless_gl.rs` 是 Linux EGL 夹具（`dlopen("libEGL.so.1")`），因此 `tests/tracks.rs`、`tests/live.rs`、`tests/soak.rs` 整个目标用 `#![cfg(target_os = "linux")]` 关掉——**不假装它们在那两个平台上跑过** | 需要平台自己的无窗口 GL 夹具（Windows: WGL + 隐藏窗口；macOS: CGL） |

平台适配本身仍有已知限制：

- macOS 的 OpenGL 已被 Apple 标记为 deprecated（4.1 core 是上限），mpv 也只在 GL 上给到这条
  路径；要换 Metal 得同时换掉 Slint 的渲染后端（wgpu/skia），不在本次范围。
- Windows 上 `--hwdec=d3d11va` 在 GL render API 下永远受 WGL/D3D11 interop 限制；真正的
  零拷贝需要 mpv 的 D3D11 render API，而它与 femtovg 的 GL 上下文不共享设备。
- 3 平台之外（Android/iOS）没有适配，`TargetOs::Other` 落到 `hwdec=auto-safe`。
