# 打包（AppImage）

> 发行版原生包（.deb / .rpm / .pkg.tar.zst，只作为 GitHub Release 附件）见
> [`docs/packaging-distro.md`](packaging-distro.md)；本文只讲 AppImage。

AppImage 的定位：一份文件、无需安装、不需要 root，是自建媒体中心用户最省事的形态；
deb/rpm 见上面链接的文档，Flatpak 不做。

产物：`dist/Nova-x86_64.AppImage`（**94 988 792 字节 ≈ 90.6 MiB**，本机实测）。

## 构建

发布包**必须内置 TMDB key**（用户决定的方案 A：用户不需要手动填）：

```bash
export NOVA_TMDB_KEY='<32 位十六进制的 v3 api_key，或 eyJ 开头的 v4 读取令牌>'
packaging/appimage/build.sh                     # 编译 release + 打包
NOVA_SKIP_BUILD=1 packaging/appimage/build.sh   # 复用 target/release/nova-desktop（同样要求该变量）
```

- `build.sh` 在**任何文件操作或编译之前**检查 `NOVA_TMDB_KEY`：未设置或只有空白时
  直接 `die` 退出（提示怎么设置，**不回显 key**），不会留下半成品 AppDir，也不会触发
  一次注定重来的 release 编译；空白只按首尾算（与 Rust `str::trim()` 同口径），中间带
  空白的值照样交给 `build.rs`，由它判形状不合法；
- `NOVA_SKIP_BUILD=1` 时脚本还会核对**复用的二进制里确实含当前这个 key**（否则
  `target/release/nova-desktop` 可能还是上一次、或没设 key 时编出来的产物，包打出来看着
  成功、装到用户机器上却没有 key）：用 `grep -qF -f <(printf %s "$TMDB_KEY")` 把 key
  从文件描述符喂给 grep（**不进 argv**），不含就 `die`「先重新编译」，同样不回显 key、
  不建 AppDir。回归测试：`packaging/appimage/tests/skip_build_rejects_a_binary_without_the_key.sh`
  用 `NOVA_BIN=<临时目录里的假二进制>` 只走这条失败路径（正常打包不要设 `NOVA_BIN`）；
- key 通过环境变量传给 `cargo build --release`；`nova-app/build.rs` 输出
  `cargo:rerun-if-env-changed=NOVA_TMDB_KEY` 并校验形状（32 位十六进制或 `eyJ`
  开头的 JWT，与 `nova_scrape::TmdbKey::parse` 同口径）；不合法则**编译失败**，
  错误信息里没有 key；
- 二进制里能提取出内置 key 是已知且接受的（见 `docs/architecture.md`）；key 不进
  仓库，也不会写进 `.dev/` / `dist/` 之外的新文件——但**编译产物里一定有明文**：详见
  「内置 key 与 target/」一节；
- 开发构建（`cargo build -p nova-app` / `cargo test`）不需要这个变量：没有内置 key
  时设置页保留 key 输入框。两个工作流要分开看：`.github/workflows/ci.yml` **没有**
  `NOVA_TMDB_KEY`（PR 拿不到 secret，跑的都是不需要内置 key 的检查）；只有
  `.github/workflows/release.yml` 会从 environment `TMDB key` 读 `TMDB_KEY` 传给
  `build.sh`，见下面的「GitHub 构建」一节。

脚本 `set -euo pipefail`，幂等（每次先 `rm -rf` AppDir）。依赖 `cargo`、`mksquashfs`、
`curl`（首次下载 appimagetool）、`file`（appimagetool 自检要求）。`mksquashfs` 与
`desktop-file-validate` 都由 appimagetool **自带**（解包后的 `squashfs-root/usr/bin/`，
`AppRun` 把它前置到 `PATH`，且 `mksquashfs` 是静态链接的），所以系统里没装
squashfs-tools 也能打包。
**不需要 sudo**：appimagetool 从 GitHub `AppImage/appimagetool` 的 continuous 构建下载后
`--appimage-extract` 解包，用 `squashfs-root/AppRun` 调用，避免依赖 FUSE。

中间目录 `.dev/appimage/`（AppDir）与 `.dev/cache/`（appimagetool）都在 `.gitignore` 里，
仓库只提交 `packaging/appimage/{build.sh,nova.desktop,nova.svg,nova.png}`；
`dist/`、`/squashfs-root/` 也已忽略。

## 内置 key 与 `target/`

`NOVA_TMDB_KEY` 不只进二进制，它会以**明文**写进 `target/` 里的构建记录：

- `target/release/nova-desktop`：`option_env!` 把值变成字符串字面量，`strings` 直接能
  提取出来；**发出去的发布包本身也一样**（已知且接受，见 `docs/architecture.md`）；
- `target/<profile>/build/nova-app/<hash>/fingerprint/dep-lib-nova_app` 与
  `.../out/*.d`（dep-info）：Cargo 记录 `env-dep:NOVA_TMDB_KEY=<明文>`（`option_env!` /
  `env!` 的环境变量依赖），用于「变量变了就重编」；
- `target/<profile>/incremental/` 下的 `.o` / `query-cache.bin` 等增量产物。

所以 `target/` **不能外发、不能备份**到共享位置，也不能当构建缓存打包给别人；同样不要
把 `NOVA_TMDB_KEY` 写进 `.cargo/config.toml` 或 shell 启动脚本。仓库（git）、`.dev/`
与 `dist/` 里只有内嵌了 key 的二进制，没有单独的 key 文件。

## GitHub 构建

`.github/workflows/release.yml` 在 GitHub 上打 AppImage，用的是仓库 secret 里的真 key。

**怎么触发**

- Actions 页面手动运行（`workflow_dispatch`）：只上传 artifact，不建 Release；
- 推 `v*` tag：上传 artifact，并用 runner 自带的 `gh` + `GITHUB_TOKEN` 建一个
  **草稿**（draft）Release，附 AppImage 与 `.sha256`，**不自动发布**（发布是人工点的）。
  没有第三方 release action。

**产物在哪**

- workflow artifact `Nova-x86_64`：`dist/*.AppImage` + `dist/*.sha256`（只传这两个模式，
  绝不传 `target/`、`.dev/`）；
- 打 `v*` tag 时，同一份文件同时挂到该 tag 的草稿 Release 上。

**key 从哪来**

environment `TMDB key`（Settings → Environments）里的 `TMDB_KEY`。工作流在 job 级别挂
`environment: TMDB key`，但 key **只在需要它的那几步**用 `env:` 逐级传入（检查非空、
调用 `build.sh`、复核解包后的二进制），不放 job / workflow 级别；缺失或只有空白时先一步
`::error::`「environment TMDB key 缺少 TMDB_KEY」失败，不 echo 值、长度或前缀。

> **建议**：给 environment `TMDB key` 设置部署分支策略，只允许 `master` 与 `v*` tag
> 使用它。该 environment 目前没有保护规则、也没有分支策略，等于任何能往仓库推分支的
> 人都能让它跑出内置了真 key 的包。具体由仓库所有者在 Settings → Environments 里设置。

**为什么不缓存 `target/`**

`Swatinem/rust-cache`、`actions/cache` 一律不用（`target/` 里的 fingerprint/dep-info
存着 `env-dep:NOVA_TMDB_KEY=<明文>`，见上一节）。这是公开仓库：PR（包括 fork PR）的
工作流可以恢复基线分支上的缓存，等于把 key 交给任何人。所以每次全量编译，慢一点换
key 不外泄；这条约束也写在 `release.yml` 顶部的注释里。

**runner 基线与 glibc 下限**

`runs-on` 固定写 `ubuntu-26.04`（不用 `ubuntu-latest`，免得镜像升级悄悄改变捆绑进包的
库）。理由：这个基线上捆绑的 libmpv 是 **0.41**，最接近本地实测的 0.42；换更老的基线
mpv 版本差得更多，而播放行为没测过。由此决定的 **glibc 下限**同样是这个基线的函数
（构建机 glibc + 捆绑库引用的最高 `GLIBC_*` 符号）：具体版本号由工作流用 `objdump`
统计后写进 job summary（只写版本号），每次运行以那次的数字为准。想压低 glibc 下限就得
换更老的基线，代价是 mpv 行为未验证——所以先钉住 26.04（见「已知限制」1 与「待办」）。

**打包后自检**（同一个 job）

1. `./dist/Nova-x86_64.AppImage --appimage-extract-and-run --version`：退出码 0，且输出里
   含 `Cargo.toml` 的版本号（指向临时 `NOVA_DATA_DIR`）；
2. `--appimage-extract` 后，在 `LD_LIBRARY_PATH=squashfs-root/usr/lib` 下
   `ldd squashfs-root/usr/bin/nova-desktop`：输出不得出现 `not found`；
3. 用 `grep -qF -f <(printf %s …)` 复核解包后的二进制里含当前 key（沿用 `build.sh` 的
   做法：key 走文件描述符，不进 argv、不回显）；
4. `objdump` 统计 glibc 下限、`sha256sum` 算哈希，写进 job summary。

**权限**：workflow 顶层 `permissions: contents: read`；只有建 Release 的那个 job 给
`contents: write`，它只下载 artifact，不接触 key、不跑构建。`actions/checkout` 设
`persist-credentials: false`，`concurrency` 按 ref 分组防止重复打包。

系统依赖与 `ci.yml` 同一份（去掉 `libgstreamer*`：那是 `spikes/playback-proto` 的依赖，
`cargo build -p nova-app` 用不到），另加 `file`（appimagetool 自检要求）、
`ocl-icd-libopencl1`（包里的 `libavfilter`/`libavutil` 要 `libOpenCL.so.1`，而白名单不捆
它，宿主没有就起不来）与 `binutils`（`objdump` 统计 glibc 下限）。

## 目录结构

```
packaging/appimage/
├── build.sh      # 打包脚本
├── tests/skip_build_rejects_a_binary_without_the_key.sh  # 复用二进制的 key 核对（失败路径）
├── nova.desktop  # Name=Nova / Exec=nova-desktop / Categories=AudioVideo;Video;Player; / StartupWMClass=Nova
├── nova.svg      # 品牌图标：深色圆角方块 + 琥珀色 "N"，纯 path/rect，不依赖字体
└── nova.png      # nova.svg 导出的 256×256 PNG（rsvg-convert 生成）

AppDir/
├── AppRun                                   # 设 LD_LIBRARY_PATH 后 exec，参数原样透传
├── nova.desktop / nova.svg / nova.png / .DirIcon
└── usr/{bin/nova-desktop, lib/*（170 个库）, share/{applications,icons}}
```

图标用 `rsvg-convert` 生成（SVG 里刻意没有 `<text>`，`N` 是一条 `path`，避免某些工具链不出字）：

```bash
rsvg-convert -w 256 -h 256 -o packaging/appimage/nova.png packaging/appimage/nova.svg
```

## 自证（无显示环境）

打包后先确认"包能跑、参数能解析、库没有缺失"。`--version` 不建窗口、不碰数据目录，
所以不需要合成器、也不需要 GPU：

```bash
$ ./dist/Nova-x86_64.AppImage --version
nova-desktop 0.1.0
```

`--help` 会打印当前支持的三个参数（`--debug-socket` / `-h` / `-V`），其它参数一律
报错并以非 0 退出——正好可以当"这是新包不是旧包"的判据：

```bash
$ ./dist/Nova-x86_64.AppImage --help | head -5
nova-desktop — Nova 桌面应用

用法：
  nova-desktop                          打开窗口
  nova-desktop --debug-socket <path>    打开窗口，并开一个本地调试通道

$ ./dist/Nova-x86_64.AppImage --print-view; echo "exit=$?"
…（打印 USAGE）…
错误：用法错误：未知选项 `--print-view`
exit=1
```

库的完整性靠**解包 + `ldd` 无 `not found`**（宿主缺库时解包目录里会直接暴露）：

```bash
./dist/Nova-x86_64.AppImage --appimage-extract >/dev/null
LD_LIBRARY_PATH=$PWD/squashfs-root/usr/lib ldd squashfs-root/usr/bin/nova-desktop \
  | grep -c 'not found'          # 必须是 0
```

确认真正用的是包内库（而非宿主同名库）：

```bash
LD_DEBUG=libs ./dist/Nova-x86_64.AppImage --version 2>&1 \
  | grep "calling init: .*\(libmpv\|libavcodec\|libfontconfig\|libGL\.so\|libstdc++\)"
# libmpv / libavcodec 来自 /tmp/.mount_Nova-*/usr/lib/
# libfontconfig / libGL.so.1 / libstdc++ 来自 /usr/lib/
```

要看界面 / 截图的完整流程需要真实显示会话（窗口 + GL 3.2+）：用
`--debug-socket` 起窗口，再按 `docs/debugging.md` 的 `screenshot` 命令自己拍一张。

## 捆绑边界（这是 AppImage 最容易做错的地方）

脚本对 `target/release/nova-desktop` 跑一次 `ldd`（已是完整传递闭包），逐条判断：
命中白名单的跳过；其余**只要落在系统库目录**（`/usr/lib`、`/lib`、`lib64`）就 `cp -L` 进
`usr/lib/`（解引用符号链接，文件名保留 soname）。`/opt`、`$HOME` 等 `LD_LIBRARY_PATH`
泄漏进来的私有运行时一律不捆（例如本机 Intel oneAPI 的 `libOpenCL/libsvml/libimf`），
否则等于把某台机器的编译器运行时塞进包里。

实测捆绑 **170 个库**（AppDir 未压缩 241 MiB：`usr/lib` 204 MiB + 二进制 38 MiB），
按白名单跳过 **39 个宿主库**。核心是 `libmpv` 与它那一整套 ffmpeg 依赖：
`libavcodec`、`libavformat`、`libavfilter`、`libavdevice`、`libavutil`、`libswscale`、
`libswresample`，以及 `libass`、`libplacebo`、`libdav1d`、`libx264`/`libx265`、
`libvpx`/`libaom`/`libSvtAv1Enc`/`librav1e`、`libdvdnav`/`libdvdread`、`libbluray`、
`libcurl`、`libgnutls`/`libssl`、`libicu`、`libharfbuzz`/`libfribidi` 等。

列出全部捆绑库：

```bash
./dist/Nova-x86_64.AppImage --appimage-extract >/dev/null
ls squashfs-root/usr/lib | wc -l && ls squashfs-root/usr/lib
```

**刻意不捆**（必须用宿主自己的；脚本里是 `HOST_LIBS_ERE`，并在每轮结束时自查
`usr/lib` 里没有白名单库，有就 `exit 1`）：

| 类别 | 库 | 捆了会怎样 |
|---|---|---|
| 动态链接器 / libc ABI | `ld-linux*`、`libc`、`libm`、`libpthread`、`libdl`、`librt`、`libgcc_s`、`libstdc++` | 直接起不来或随机段错误；一个进程只能有一份 libc；`libstdc++` 会和宿主 C++ 库的 `GLIBCXX_*` 版本打架 |
| 显卡驱动 / GL | `libGL*`、`libEGL*`、`libGLX*`、`libGLdispatch`、`libOpenGL.so`、`libOpenCL`、`libdrm*`、`libgbm*`、`libvulkan*` | GL 入口点由（Mesa/nvidia）驱动导出；捆了 Mesa 的 `libGL` 会绕开宿主驱动 → 黑屏 / `EGL_BAD_DISPLAY`；DRM/GBM/Vulkan 与内核驱动配对，Vulkan loader 还要读宿主 ICD |
| 显示服务器 | `libwayland-*`、`libX11`、`libxcb*`、`libxkbcommon*` | 要和正在跑的 compositor / X server 协议一致，捆了建不出窗口或输入失效 |
| 字体栈 | `libfontconfig*`、`libfreetype*` | 必须读宿主 `/etc/fonts` 与字体缓存，捆了中文变豆腐块 |
| 音频服务 | `libasound`、`libpulse`（含 `libpulsecommon-*`）、`libpipewire` | 要和宿主 ALSA/PulseAudio/PipeWire daemon 通信，服务端 ABI 不匹配 → 没声音甚至挂起 |
| 系统服务 | `libdbus-1`、`libsystemd`、`libudev` | 要连宿主 session bus 与 udev 数据库 |

白名单按题目要求只排除 `libX11*`/`libxcb*`/`libwayland-*`；
`libXext/libXfixes/libXrandr/libXrender/libXss/libXv/libXpresent`
这些 **X 客户端扩展库仍会被捆绑**——ABI 长期稳定、只是薄封装，风险可接受。

手工复核（期望无输出）：

```bash
./dist/Nova-x86_64.AppImage --appimage-extract
ls squashfs-root/usr/lib | grep -E '^(libGL|libEGL|libwayland-|libxkbcommon|libfontconfig|libfreetype|libc\.so|libstdc\+\+|libX11|libxcb)'
```

`AppRun` 只做一件事：把 `$APPDIR/usr/lib` 前置到 `LD_LIBRARY_PATH`，然后 `exec` 二进制并透传参数。

```sh
export LD_LIBRARY_PATH="$APPDIR/usr/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
exec "$APPDIR/usr/bin/nova-desktop" "$@"
```

## 已知限制

1. **glibc / libstdc++ 下限由构建机决定（最大的坑）**。本机（Arch，2026-11）打出来的包，
   捆绑库最高引用 `GLIBC_2.44`，二进制本身要 `GLIBC_2.43`；C++ 库要
   `GLIBCXX_3.4.36` / `CXXABI_1.3.15`（`libstdc++` 按白名单取自宿主）。
   也就是说这个包**只能在 glibc ≥ 2.44、GCC 15/16 级别的发行版上跑**
   （Arch 滚动、最新 Fedora 等），Debian stable / Ubuntu LTS 会报
   `version 'GLIBC_2.44' not found`。要广谱兼容，必须在更老的基线环境构建
   （例如 Debian/Ubuntu 容器里跑同一份 `build.sh`，或走 CI 容器构建）。GitHub Actions
   打包目前钉在 `ubuntu-26.04`（理由与实测下限见「GitHub 构建」一节）。
   核对：

   ```bash
   for f in squashfs-root/usr/lib/* squashfs-root/usr/bin/*; do
     objdump -p "$f" 2>/dev/null | grep -o 'GLIBC_[0-9.]*'; done | sort -uV | tail -1
   ```

2. 宿主需要 **OpenGL 3.2+**（Slint 的 femtovg 后端）。Mesa 软件渲染能起来但 4K 播放会很慢。
   无 GL 的环境起不了窗口，只能跑 `--version` / `--help` 这类不建窗口的参数。
3. 硬解走宿主驱动：VA-API 需要宿主装了 iHD/radeonsi 等驱动；NVIDIA 需要宿主 `libcuda`/`nvidia-vaapi`。
   我们只捆 `libva*` / `libvdpau*` / `libvpl` 这层 API，不捆驱动。没驱动时自动回落软解。
4. **只支持 Wayland（X11 不在支持范围）**：项目决定不做 X11 后端。在只有 `DISPLAY` 的环境里
   启动会在 `mpv_render_context_create()` 里 SIGSEGV（`MpvEngine::attach_gl` 首次渲染），
   这是已知的、**不修**的路径。若要强制 Wayland 后端，可设 `WAYLAND_DISPLAY`；
   X11 会话用户请使用 Wayland 会话。
5. 运行需要 FUSE；没有 FUSE 的环境（容器、精简系统）用：

   ```bash
   ./dist/Nova-x86_64.AppImage --appimage-extract-and-run --version
   ./dist/Nova-x86_64.AppImage --appimage-extract && ./squashfs-root/AppRun --version
   ```

6. 图标同时提供 256×256 PNG（`nova.png`）与 SVG，二者都放进 `usr/share/icons/hicolor/`，
   根目录也有 `nova.png`/`nova.svg`/`.DirIcon`；个别老桌面环境只认固定尺寸 PNG。
7. 字体看宿主（`libfontconfig`/`libfreetype` 用宿主的），建议装 Noto Sans CJK 之类。
8. 体积 90.6 MiB 主要来自 ffmpeg 全家桶（`libx265`、`libaom`、`libSvtAv1Enc`、`libicudata`…）。
   要瘦身可在 `build.sh` 里额外排除编码器（`libx265/libaom/librav1e/libSvtAv1Enc/libvpx/libx264`），
   代价是这些格式只能软解/无法编码。
9. 未做签名与更新通道（`zsync`）、未带 `.desktop` 安装器（需要 `AppImageLauncher`
   或手工装到 `~/.local/share/applications`）；发布前要补。

## 待办

- 引入老基线容器构建，把 glibc 下限压到 2.28~2.31 量级，否则跨发行版分发名不副实。
