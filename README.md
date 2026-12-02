# Nova

[![CI](https://github.com/mengnanquq/nova/actions/workflows/ci.yml/badge.svg?branch=master)](https://github.com/mengnanquq/nova/actions/workflows/ci.yml)

**你自己的媒体库，值得一个像样的客厅界面。**

家里那台 Emby 或 Jellyfin 里存着几百上千部片子，网页端当然放得出来，但坐下来看的时候
总差那么一点：鼠标要在浏览器标签之间找，海报要转圈，遥控器按不动，看到一半关掉、
下次还得自己翻回原来那一集。

Nova 就是为这个场景写的 Linux 桌面客户端：Rust + Slint 编出来的原生窗口，libmpv 负责播放，
直接读你已有的 Emby / Jellyfin 服务端——不用迁移媒体，不用重新刮削，不用再注册一个账号，
它也不把你的数据交给项目方。

![首页：主推大图，下面是继续观看与最近添加](docs/screenshots/home.jpg)

> **预发布。** 功能已经可以日常使用，但还没有正式版本，装它要从源码构建；
> Linux 发布只支持 Wayland 会话，Windows / macOS 尚未发布。详见下面「现在还做不到的事」。

## 打开就是正在追的那一屏

首页把「继续观看」放在最前面：上次看到一小时十二分的那部，进来第一屏就能接着播，
不用再想「我看到哪儿了」。往下是最近添加和你自己的每个媒体库，卡片悬停放大、行内可以
横向滑到底，几千部的大库也不会滚成幻灯片——索引和海报都缓存在本地，滚动不等网络。
人在外面、服务器连不上，也照样能翻已经缓存下来的片库；横幅上的「重试」会把服务器数据拉回来。

## 找片子不靠记性

顶栏搜索一次同时查本地缓存和服务器，缓存里有的立刻出结果，不用等网络回话。
媒体库页是一整面海报墙，一屏六列、四种排序；海报加载不出来时占位卡不跳布局，
键盘方向键能沿网格一路走到底。

<p align="center">
  <img src="docs/screenshots/library.jpg" width="49%" alt="媒体库海报墙">
  <img src="docs/screenshots/search.jpg" width="49%" alt="搜索页">
</p>

## 播，是这里最省事的一步

点开一部片子，先看到的是背景大图、简介、年份时长和类型，播放按钮就在简介下面，
播放版本（4K HDR / 1080p 之类）和「我的列表」也在同一屏里，不用翻页找。

播放硬件解码优先，硬件吃不下这个格式就自动回落软解，失败时给的是能看懂的错误卡和「重试」，
不是一层堆一层的堆栈。
进度每十秒同步到服务器，退出时再补交一次；网络抖了先落盘，恢复后自己补发。
字幕和音轨菜单里的每一条都是引擎真正枚举出来的，不是猜的；控制栏升起来时字幕会自动让开，
不会被按钮压住。手边有更好的字幕文件时，字幕菜单最后一行（或直接按 `U`）能用系统文件对话框
挑一个本地字幕加载进来，取消不留痕迹。

剧集不是只能自己翻：详情页下面就是一整套选集面板，可以切季，每集一行带缩略图、时长、
简介和看到哪儿的进度条；上面那颗按钮直接写「播放 第1季第2集」——下一集按整部剧算，
服务端给了 NextUp 就用它。

整套操作键盘和遥控器都能走完：方向键移动焦点、`Enter` 打开、`Esc` 返回，
播放时 `Space` 暂停、`←` `→` 快退快进、`S` 字幕、`A` 音轨、`F` 全屏。
完整键位表在 [`docs/ui-architecture.md`](docs/ui-architecture.md)。

<p align="center">
  <img src="docs/screenshots/detail.jpg" width="49%" alt="电影详情：背景大图、简介、播放与我的列表">
  <img src="docs/screenshots/series.jpg" width="49%" alt="剧集详情：下一集按钮与选集面板">
</p>

![播放页：进度条、音量、字幕、音轨、倍速](docs/screenshots/player.jpg)

## 不收集，也不外传

没有 Nova 账号，没有遥测，没有崩溃上报。访问令牌只存进系统密钥环，本地数据库里只记键名，
密码不落盘；HTTPS 始终校验证书，也不提供「跳过证书校验」这类开关。本地数据在
`~/.local/share/nova`（macOS 为 `~/Library/Application Support/nova`，Windows 为
`%LOCALAPPDATA%\nova`；都可用 `NOVA_DATA_DIR` 改），删掉只是丢缓存，下次连服务器会重新同步。
联网只发生在你的媒体服务器，以及（默认关闭、设置页里可以关掉或打开的）客户端元数据补全；
Rust panic 的崩溃日志只写在本机数据目录、可在设置页「隐私」导出，从不自动上传。
逐条说明在 [`docs/privacy.md`](docs/privacy.md)。

## 装起来

现在只有源码构建一条路。打包成单文件 AppImage 最省事，不用安装、不要 root：

```bash
packaging/appimage/build.sh        # 产物 dist/Nova-x86_64.AppImage
```

系统依赖（libmpv、dbus、fontconfig、CJK 字体等，Arch / Debian 两套写法都有）、直接
`cargo build --release -p nova-app` 的做法、deb / rpm 打包与无显示器下的自检，都在
[`docs/build.md`](docs/build.md)。

第一次启动首页是空的：点「连接服务器」（或按 `Ctrl+N`），填地址、用户名和密码，
连接成功后后台会把各个媒体库同步下来。

## 现在还做不到的事

- **只支持 Wayland**。X11 会话下启动播放会崩，这条路径不打算修。
- **加载本地字幕要走系统文件对话框**：Linux 上需要 `xdg-desktop-portal` 和它的一套后端
  （`xdg-desktop-portal-gtk` / `-kde` 等），没装时点「加载外挂字幕…」只会给一句
  「无法打开文件选择对话框」，其余功能不受影响。macOS / Windows 走系统自带对话框
  （`osascript` / PowerShell 的 `System.Windows.Forms`），**未真机验收**。
- **AppImage 有明确的 glibc 下限**：发布包在 `ubuntu:24.04` 上构建，要求 glibc >= 2.39
  （Ubuntu 24.04+ / Debian 13）；更老的发行版用原生包。本机 Arch 自打的包下限更高，
  不能当成发布兼容承诺。
- 没有 Windows / macOS 版本：应用层的数据目录、凭证存储、本地文件对话框与桌面
  OpenGL 3.2 后端选择已按平台接线；调试通道 Windows 暂不提供（显式失败、不影响 GUI）。
  仍缺原生运行器 / libmpv 分发与真机验收，见 [`docs/roadmap.md`](docs/roadmap.md)。
- **播放页没有「下一集」按钮，也不会自动连播**：一集播完回到详情页，从选集面板接着点。
  投屏也没做——播放器就是本机的 mpv。
- 剧集详情要算得出「下一集」才显示播放按钮：离线、缓存里又没有这一季的集时，只剩「更多信息」
  （首页主推是剧集时同理）。

## 想改点什么

架构在 [`docs/architecture.md`](docs/architecture.md)（crate 划分、依赖方向、关键决策），
界面规范与完整键位在 [`docs/ui-architecture.md`](docs/ui-architecture.md)，测试约定在
[`docs/testing.md`](docs/testing.md)，路线图在 [`docs/roadmap.md`](docs/roadmap.md)。
界面本身也可以用调试通道驱动、截图、做交互扫描，见 [`docs/debugging.md`](docs/debugging.md)。

提交前跑 CI 检查的同样三条：

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

## 许可证

[GPL-3.0-or-later](LICENSE)。界面库 Slint 的开源版是 GPLv3，Nova 因此使用同一许可证，
理由见 [`docs/adr/0002-license.md`](docs/adr/0002-license.md)。
