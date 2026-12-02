# 从源码构建

Nova 目前没有正式发行版，安装就是从源码构建。需要 Rust stable（版本由
`rust-toolchain.toml` 固定）和下面这些系统库。

Arch Linux：

```bash
sudo pacman -S --needed base-devel clang mpv fontconfig libxkbcommon wayland dbus \
  gstreamer gst-plugins-base noto-fonts-cjk
```

Debian / Ubuntu：

```bash
sudo apt install build-essential pkg-config libclang-dev libmpv-dev libdbus-1-dev \
  libfontconfig1-dev libxkbcommon-dev libwayland-dev \
  libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev fonts-noto-cjk
```

GStreamer 只被仓库里的一个引擎选型原型 `spikes/playback-proto` 用到，Nova 本身不依赖它；
因为它在同一个 Cargo workspace 里，构建整个 workspace 时需要装上（只构建 `-p nova-app`
时用不到）。

## 构建并运行

```bash
cargo build --release -p nova-app
./target/release/nova-desktop
```

第一次启动首页是空的：点「连接服务器」（或按 `Ctrl+N`），填服务器地址、用户名和密码，
连接成功后会在后台同步各媒体库。

## Windows / macOS（应用层已接线，未验收）

当前发布流程只覆盖 Linux；Windows / macOS 没有安装包，也没有真机验收记录。应用层已按
平台拆开的地方：

- 数据目录：macOS `~/Library/Application Support/nova`，Windows `%LOCALAPPDATA%\nova`
  （`NOVA_DATA_DIR` 仍然优先，见 `docs/architecture.md`「本地数据」）；
- 本地字幕文件选择：macOS 用 `/usr/bin/osascript` 的 `choose file`，Windows 用系统
  PowerShell 的 `System.Windows.Forms.OpenFileDialog`；
- 图形后端：Windows / macOS 在创建窗口前用
  `slint::BackendSelector::new().require_opengl_with_version(3, 2).select()` 显式请求
  桌面 OpenGL 3.2（播放层的要求见 `release/port-mpv` 的
  `docs/playback-platforms.md` §2）；Linux 保持 Slint 默认的 GLES 路径。请求失败按
  「界面错误」退出，不会回退到 GLES 2.0；
- 调试通道：**Windows 暂不提供**。`std` 没有命名管道服务端，安全 API 又无法设置
  “仅当前用户”的 DACL；不开放未验证访问控制的端点，`--debug-socket` 会显式失败并只打
  一条 `warn`，窗口照常运行（见 `docs/debugging.md`）。Windows 打包 / smoke 不要依赖它；
- 凭证：macOS Keychain / Windows Credential Manager（`nova-secrets` 的 `keyring` feature
  已按目标平台选择后端，不用明文文件）。

还缺的是**原生运行器 / libmpv 分发**（由并行任务负责）与 Windows D3D11 / macOS
VideoToolbox 的播放验收；没有这些就不要把 Windows / macOS 当成可用平台。

## 打包

单文件 AppImage：

```bash
packaging/appimage/build.sh        # 产物在 dist/
```

发布包需要内置 TMDB key（`NOVA_TMDB_KEY`），细节与 deb/rpm 等发行版包见
[`packaging.md`](packaging.md) 与 [`packaging-distro.md`](packaging-distro.md)。

## 命令行工具

仓库里还有一个调试用的命令行工具 `nova`：

```bash
cargo build --release -p nova-cli
./target/release/nova help          # 登录、列媒体库、查条目、检查播放地址
```

## 没有显示器时

```bash
./target/release/nova-desktop --print-view [--no-refresh]   # 打印当前视图摘要，不联网
./target/release/nova-desktop --snapshot /tmp/out.png       # 无头渲染一张快照
```

两者都不需要合成器，适合 CI 与「装完先看看能不能跑」。界面调试、截图与交互验证见
[`debugging.md`](debugging.md)。
