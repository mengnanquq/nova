# Nova

[![CI](https://github.com/mengnanquq/nova/actions/workflows/ci.yml/badge.svg?branch=master)](https://github.com/mengnanquq/nova/actions/workflows/ci.yml)

Nova 是一个开源的 Linux 桌面媒体中心，用来浏览和播放你自己媒体服务器上的电影与剧集。
用 Rust 和 Slint 编写，播放基于 libmpv。

兼容 Emby 与 Jellyfin 服务端（同一套适配，两种实现分支）。

> **状态：预发布。** 功能已经可以日常使用，但还没有正式版本，安装需要自己从源码构建。
> 目前只支持 Linux 的 Wayland 会话，详见下文「已知限制」。

## 截图

首页：主推大图，下面依次是「继续观看」与「最近添加」。

![首页：主推大图与继续观看、最近添加两行海报](docs/screenshots/home.jpg)

<p align="center">
  <img src="docs/screenshots/library.jpg" width="49%" alt="媒体库网格：海报墙、数量与排序">
  <img src="docs/screenshots/detail.jpg" width="49%" alt="详情页：背景大图、简介、播放与我的列表">
</p>
<p align="center">
  <img src="docs/screenshots/search.jpg" width="49%" alt="搜索页：本地缓存立即出结果">
  <img src="docs/screenshots/player.jpg" width="49%" alt="播放页：进度条、音量、字幕、音轨、倍速">
</p>

截图由应用自己的调试通道生成（`--debug-socket` + `screenshot` 命令），重新生成的步骤见
[`docs/screenshots/README.md`](docs/screenshots/README.md)。

## 功能

- **浏览**：首页（继续观看、最近添加、各媒体库）、媒体库网格（四种排序）、搜索、详情页。
  大媒体库（几千部）也能流畅滚动。
- **剧集**：详情页列出季与集（集号、16:9 剧照、时长、简介、进度），键盘上下选、
  `Enter` 直接播这一集；多季时用季选择器切换。hero 的「播放 / 继续 第X季第Y集」按钮
  从上次看到的位置接着播这一集（当前只在这一季里挑，见「已知限制」）。
- **播放**：硬件解码优先，自动回落软解；进度条拖动、±15 秒 / ±60 秒、倍速、全屏。
- **音轨与字幕**：多音轨、多字幕切换，字幕延迟调整；控制栏出现时字幕自动上移，不被遮挡。
- **续播**：播放进度定期同步到服务器，退出时补交；网络失败会落盘，恢复后补发。
  退出播放立刻回到界面；联网时后台等这次上报确认送达，再按服务端返回的观看状态刷新
  详情页与首页（续播点以服务端裁剪后的值为准）。离线播放的进度要等下次联网刷新才显示，
  补发队列照常重试。
- **我的列表**：在详情页把影片加入本地列表。
- **客户端元数据补全（默认关闭）**：服务端缺海报 / 简介 / 剧照时，按外部 id 从
  TVmaze（剧集）、Wikidata → 维基百科（电影）以及 TMDB 补空缺，服务端已有的一律优先。
  **发布包内置 TMDB key**，开启刮削后就用它补全；自行编译时可以用环境变量
  `NOVA_TMDB_KEY` 注入，没有注入就在设置页自己填写。开关在设置页，关闭时不查询这些元数据来源，
  也不显示之前抓到的内容。
- **离线浏览**：媒体库索引和海报缓存在本地，连不上服务器时仍可浏览和搜索已缓存的内容；横幅上的「重试」会重新刷新服务器数据——点下去横幅立刻变成「正在重新连接…」（这期间不能重复点击），成功就收起，失败会回到失败文案和「重试」。证书校验失败时横幅给的是「换地址」，并提示信任服务器证书。后台刷新进行中不显示提示，失败照常出横幅。
- **键盘 / 遥控器**：所有页面都能只用键盘走完，焦点有清晰的描边提示。横幅上的「重试」/「换地址」/「重新登录」也在焦点链里：首页 / 媒体库 / 搜索 / 设置页从内容层一路按 `↑` 经过 hero、顶栏就到了横幅，详情页首行 `↑` 直接到横幅，`Enter` 与鼠标点击同效；播放时不显示横幅，退出播放后按当前状态重新出现。

## 隐私与安全

- 不需要 Nova 账号，不向项目方发送使用统计或崩溃报告。连接 Emby / Jellyfin 后，
  客户端会同步媒体库，并向你的服务器上报播放进度。
- 第三方元数据补全默认关闭。开启后按条目的外部 ID 查询，图片可能从来源的 CDN 下载；
  Nova 不把媒体服务器的登录凭证或播放进度发送给刮削服务。
- 发布包内置的 TMDB key 会被编译进可执行文件，**可以从二进制里提取出来**——这是
  已知且接受的（内置 key 用于所有用户，不承担账号权限）。自行编译时可以用
  `NOVA_TMDB_KEY` 注入，也可以不注入、在设置页填自己的 key。
- 访问令牌与设置页里填的 TMDB API Key 只存进系统密钥环（Secret Service），本地
  数据库里只记录键名；密码不落盘。用 `NOVA_CREDENTIALS=memory` 时凭证只在本次
  运行内有效。
- HTTPS 始终校验证书，不提供"跳过证书校验"的开关。
- 本地数据目录除了缓存，还保存服务器配置、偏好、本地列表和待补发的进度。
  删除整个目录会丢失这些本地数据，但不会清除系统密钥环或服务器上的观看记录。

详细的行为对照（网络目标、缓存、密钥环、日志、调试通道等）见
[`docs/privacy.md`](docs/privacy.md)。

## 从源码构建

需要 Rust stable（版本由 `rust-toolchain.toml` 固定）和下列系统库。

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

（GStreamer 只被仓库里的一个引擎选型原型 `spikes/playback-proto` 用到，Nova 本身不依赖它；
因为它在同一个 Cargo workspace 里，构建整个 workspace 时需要装上。）

构建并运行：

```bash
cargo build --release -p nova-app
./target/release/nova-desktop
```

自行编译的构建没有内置 TMDB key：想要用它，要么在编译时注入
`NOVA_TMDB_KEY=<32 位十六进制或 eyJ 开头的 v4 读取令牌> cargo build …`，要么在
设置页填写。打发布包（`packaging/appimage/build.sh`）则**必须**设置该环境变量。

打包成单文件 AppImage：`packaging/appimage/build.sh`，产物在 `dist/`，细节见
[`docs/packaging.md`](docs/packaging.md)。

## 使用

第一次打开时首页是空的，点「连接服务器」（或按 `Ctrl+N`），填服务器地址、用户名和密码。
连接成功后会在后台同步各媒体库。

常用按键：

| 场景 | 按键 | 作用 |
|---|---|---|
| 浏览 | 方向键 / `Enter` / `Esc` | 移动焦点 / 打开 / 返回 |
| 浏览 | 在第一行按 `↑` | 进入首页大图按钮和顶栏（切换媒体库、搜索） |
| 任意页面 | `Ctrl+F` | 搜索 |
| 浏览页面 | `Ctrl+N` | 连接服务器 |
| 播放 | `Space` / `K` / `Enter` | 播放 / 暂停；片子播完后是**从头重播**（拖进度条则从目标位置继续播；拖 / 跳到片尾也当作播完）；错误卡上等同「重试」 |
| 播放 | `←` `→`（加 `Shift` 为 60 秒） | 后退 / 前进 15 秒 |
| 播放 | `↑` `↓` / `M` | 音量 / 静音 |
| 播放 | `S` / `A` | 字幕菜单 / 音轨菜单 |
| 播放 | `F` / `Esc` | 全屏 / 退出播放 |

完整的按键说明见 [`docs/ui-architecture.md`](docs/ui-architecture.md)。

## 已知限制

- **只支持 Wayland**。在 X11 会话下启动播放会崩溃，这条路径不打算修。
- **AppImage 的兼容范围取决于构建机器**：在较新的发行版（例如 Arch）上打出的包，
  无法在 Debian stable / Ubuntu LTS 这类 glibc 较旧的系统上运行。
- 没有 Windows / macOS 版本；还没有下一集自动播放、播放器内的集数按钮、投屏。
- **剧集 hero 的「下一集」按整部剧算**（服务端 `NextUp`，跨季也对）；拿不到结论或服务端
  回空列表时（离线 / 请求失败 / **全新剧集服务端也回空**）退回本地规则，只在默认季里按
  「有续播点的那集（文案「继续」）→ 第一个未看完的集 → 这一季第 1 集」挑。首页 hero 是
  剧集时不联网：用最近一次 `NextUp` 的内存缓存，没有缓存就按本地规则；缓存里也没有默认季
  的集时不显示「播放 / 继续 第X季第Y集」。

## 项目结构

```
crates/     Rust crate（见下表）
docs/       架构、测试、打包、界面规范、决策记录（ADR）
packaging/  AppImage 构建脚本与桌面文件
spikes/     早期引擎选型原型，不进入发布产物
scripts/    开发辅助脚本
```

| crate | 职责 |
|---|---|
| `nova-core` | 媒体模型、轨道选择、播放状态机（不做 I/O） |
| `nova-secrets` | 凭证存储（系统密钥环） |
| `nova-provider` | 服务端 API 适配、请求重试 |
| `nova-storage` | SQLite 本地缓存 |
| `nova-images` | 海报获取、解码与磁盘缓存 |
| `nova-playback` | 与引擎无关的播放核心（会话、进度上报） |
| `nova-playback-mpv` | libmpv 播放引擎（OpenGL 渲染） |
| `nova-ui` | Slint 界面与视图模型 |
| `nova-app` | 桌面应用（`nova-desktop`） |

## 参与开发

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

提交前请确保这三条都通过（CI 会检查同样的内容）。界面调试有一个本地调试通道
（`nova-desktop --debug-socket <path>`），可以读取界面状态、模拟点击和截图，还能起播并查
量化指标 / 回读判定（`play` / `metrics` / `capture`）、查服务器与缓存数据、手动刷新，见
[`docs/debugging.md`](docs/debugging.md)；测试约定见 [`docs/testing.md`](docs/testing.md)。

## 许可证

[GPL-3.0-or-later](LICENSE)。界面库 Slint 的开源版采用 GPLv3，Nova 因此使用同一许可证，
理由见 [`docs/adr/0002-license.md`](docs/adr/0002-license.md)。

设置页里的 TMDB logo 是 TMDB 的商标，按 TMDB 的 Logos & Attribution 条款原样嵌入
（不改色、不裁切），**不在** GPL-3.0-or-later 的授权范围内，详见
[`crates/nova-ui/ui/assets/tmdb-logo.NOTICE`](crates/nova-ui/ui/assets/tmdb-logo.NOTICE)。
