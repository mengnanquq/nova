# 打包（发行版原生包）

AppImage 之外的原生包：`.deb`（Debian/Ubuntu）、`.rpm`（Fedora/openSUSE）、
`.pkg.tar.zst`（Arch）。**只作为 GitHub Release 附件发布**——不上 PPA/COPR/AUR/OBS
（公开构建会把内置 TMDB key 漏出去），不签名，只提供 `.sha256`。不做 Flatpak。

> AppImage 的构建方式、`target/` 与内置 key 的注意事项见 [`docs/packaging.md`](packaging.md)
> （「内置 key 与 `target/`」「GitHub 构建」两节）。本文只写发行版原生包的现行行为。

## 支持矩阵

每个目标都在**对应发行版的容器里从源码编译**（`cargo build --release --locked -p nova-app`），
所以二进制的 glibc 与 libmpv ABI 天然对应该发行版；**动态链接系统 libmpv，不捆绑**。

AppImage 是**另一条线**：它捆绑 libmpv/ffmpeg，发布基线固定为 `ubuntu:24.04`（glibc 上限
2.39、libmpv 0.37.0），由 `packaging/appimage/abi-gate.sh` 与 release 的干净 noble 容器
验证；本文件的 8 个原生包矩阵不受影响。

| 目标 | 镜像 | 格式 | 包名 | 该发行版的 libmpv | glibc |
|---|---|---|---|---|---|
| Debian 13 | `debian:13` | `.deb` | `nova` | `libmpv2` 0.40.0 | 2.41 |
| Ubuntu 24.04 | `ubuntu:24.04` | `.deb` | `nova` | `libmpv2` 0.37.0 | 2.39 |
| Ubuntu 26.04 | `ubuntu:26.04` | `.deb` | `nova` | `libmpv2` 0.41.0 | 2.43 |
| Fedora 43 | `fedora:43` | `.rpm` | `nova` | `mpv-libs` 0.40.0 | 2.42 |
| Fedora 最新 | `fedora:latest`（浮动标签） | `.rpm` | `nova` | `mpv-libs` 0.41.0 | 2.44 |
| openSUSE Tumbleweed | `opensuse/tumbleweed` | `.rpm` | `nova-desktop` | `libmpv2` 0.42.0 | 2.44 |
| openSUSE Leap 16 | `opensuse/leap:16.0` | `.rpm` | `nova-desktop` | `libmpv2` 0.40.0 | 2.40 |
| Arch | `archlinux:latest` | `.pkg.tar.zst` | `nova` | `mpv` 0.42（`libmpv.so=2-64`） | 2.44 |

- 版本号取 `Cargo.toml` 的 `workspace.package.version`（当前 `0.1.0`）；
- **产物文件名带目标标识**（8 个目标两两不同，否则 Release 附件会互相覆盖）：

  | 目标 | 产物 |
  |---|---|
  | Debian 13 | `nova_0.1.0_amd64-debian-13.deb` |
  | Ubuntu 24.04 | `nova_0.1.0_amd64-ubuntu-24.04.deb` |
  | Ubuntu 26.04 | `nova_0.1.0_amd64-ubuntu-26.04.deb` |
  | Fedora 43 | `nova-0.1.0-1.fedora43.x86_64.rpm` |
  | Fedora 最新 | `nova-0.1.0-1.fedora45.x86_64.rpm`（release 段来自 `/etc/os-release` 的 `VERSION_ID`） |
  | Tumbleweed | `nova-desktop-0.1.0-1.tumbleweed.x86_64.rpm` |
  | Leap 16 | `nova-desktop-0.1.0-1.leap.x86_64.rpm` |
  | Arch | `nova-0.1.0-1-x86_64.pkg.tar.zst` |

  实现：deb 在文件名里加 `-<目标>`；rpm 走 `Release` 段（**rpm 的 Release 不允许 `-`**，
  rpmbuild 会报 `Illegal char '-'`，所以用 `.`）；目标从 `/etc/os-release` 推
  （`NOVA_PKG_TARGET` / `NOVA_PKG_RELEASE` 可覆盖）。中间目录也按目标分开
  （`.dev/{deb,rpm,arch}/<目标>/`），同一台机器上并行打多个目标互不踩踏；
- **openSUSE 的包名是 `nova-desktop` 而不是 `nova`**：Tumbleweed 的 oss 仓库里已经有
  `nova`（Helm chart 检查工具，3.12.4），撞名；Debian/Ubuntu/Fedora/Arch 的仓库里都没有
  叫 `nova` 的包（`apt-cache show nova` / `dnf info nova` / `pacman -Ss '^nova$'` 均为空），
  所以其余目标保持 `nova`；
- `fedora:latest` 是浮动标签：打 tag 那次是谁就是谁，mpv/glibc 会随时间漂移，
  以每次运行 job summary 里的数字为准。

**依赖下限写死 `libmpv >= 0.37`**（deb：`libmpv2 (>= 0.37)`；Fedora：`mpv-libs >= 0.37`；
openSUSE：`libmpv2 >= 0.37`；Arch：`mpv>=0.37`）。理由见下。

### 为什么不支持 Debian 12

Debian 12（bookworm）自带 mpv **0.35.1**，低于 Nova 的支持下限 **0.37**（既定方案）。
Nova 在 `crates/nova-playback-mpv/src/options.rs` 里默认设置 `tone-mapping=auto` 与
`dither-depth=auto`（`mpv_options()` 与对应的回归测试各一处）。

**需要如实说明的一点**：上述「`dither-depth=auto` 要 0.37 起」的说法在本机**没有复现**。
用 Debian 12 容器里的 `mpv 0.35.1` 实测（`mpv --no-config --vo=null --ao=null
--dither-depth=auto …` / `--tone-mapping=auto …`）两个选项都被接受并正常播放，退出码 0；
同一脚本里 `--totally-bogus-option` 与 `--dither-depth=banana` 都会立刻报错退出
（说明 mpv 的选项解析确实是严格校验的）。也就是说 0.37 这条下限来自既定支持矩阵
（只在 0.37+ 上验证过播放行为），**不是**被实测证伪的选项兼容性问题。Debian 12 不在
支持矩阵里：发布前没有在 mpv 0.35 上跑过播放验收，目前也没有可用的替代（AppImage 发布基线是
`ubuntu:24.04` / glibc 2.39，Debian 12 是 2.36）。

## 选型理由

约束：release 流程**禁止缓存 `target/`**（见 `docs/packaging.md` 的「内置 key 与 `target/`」），
每次都要现装工具，所以「少装 cargo 工具、少编译」直接等于「更快、更少泄漏面」。

| 目标 | 选型 | 放弃的方案 | 理由 |
|---|---|---|---|
| deb | `dpkg-deb` + 手写 control + `dpkg-shlibdeps` | `cargo-deb` | `cargo-deb` 要 `cargo install` 现编一个 cargo 子命令（不缓存 target → 每次都编）；`dpkg-dev` 是发行版自带的原生工具，`dpkg-shlibdeps` 直接按**构建机（=目标发行版）**上装好的 shlibs 生成 `libc6 (>= …)`、`libmpv2 (>= …)` 这类准确到版本的约束 |
| rpm | `rpmbuild` + 手写 `.spec`（预编译二进制） | `cargo-generate-rpm` | 同上：`rpm-build` 是发行版自带；spec 里没有 `%build` 步骤，编译已经在同一个容器里用 cargo 完成，rpmbuild 只负责落文件 + AutoReq 自动产出 ELF 依赖 |
| Arch | `PKGBUILD` + `makepkg`（预编译二进制） | 其它 | `makepkg` 随 pacman 自带；依赖手写在 `PKGBUILD` 里，再用 `namcap` 核对 |

Rust 一律用 **rustup 装 stable**（`build.sh` 在没有 cargo 时现场装，`rust-toolchain.toml`
也钉 `stable`），与 CI 的 `dtolnay/rust-toolchain@stable` 同口径，**不用发行版自带的 rustc**。

## 怎么构建

脚本在 `packaging/{deb,rpm,arch}/build.sh`，共用逻辑在 `packaging/common.sh`。
和 AppImage 的 `build.sh` 一样：

- **最开始**检查 `NOVA_TMDB_KEY`（只去首尾空白，不回显 key/长度/前缀），缺失立即退出，
  不留半成品、不触发一次注定重来的编译；
- 编译固定 `cargo build --release --locked -p nova-app`，key 只经环境变量交给 cargo；
- 打包前用 `grep -qF -f <(printf %s "$KEY")` 核对二进制里含当前 key（key 走文件描述符，
  不进 argv）；`NOVA_SKIP_BUILD=1` 复用已有二进制时同样核对。

```bash
export NOVA_TMDB_KEY='<32 位十六进制的 v3 api_key，或 eyJ 开头的 v4 读取令牌>'
packaging/deb/build.sh     # → dist/nova_0.1.0_amd64-<目标>.deb + .sha256
packaging/rpm/build.sh     # → dist/nova[-desktop]-<版本>-1[.目标].x86_64.rpm + .sha256
packaging/arch/build.sh    # → dist/nova-0.1.0-1-x86_64.pkg.tar.zst + .sha256
```

依赖自动部分：deb 用 `dpkg-shlibdeps`（实测输出 `libc6 (>= 2.39), libdbus-1-3,
libfontconfig1, libgcc-s1, libmpv2 (>= 0.37)`），再把 libmpv 那一项改写成下限 `0.37`；
rpm 用 rpmbuild 默认的 AutoReq（`libmpv.so.2()(64bit)` 等）+ 手写 `Requires`；
Arch 手写 `depends`，并用 `namcap` 核对：

```
depends=(glibc gcc-libs mpv>=0.37 dbus fontconfig libxkbcommon wayland)
```

- 前 5 项对应二进制的 `NEEDED`（`libmpv.so.2` / `libfontconfig.so.1` / `libdbus-1.so.3`
  / `libgcc_s.so.1` / `libc.so.6`）；
- **外挂字幕的文件对话框**要 `xdg-desktop-portal` 加一个后端（`xdg-desktop-portal-gtk` /
  `-kde` 等）：它走会话总线，不是链接期依赖，所以**不进 `depends` / `Requires`**
  （缺了只是「加载外挂字幕…」给一句提示，界面本身照常可用）。打包说明里提一句即可；
- `libxkbcommon`、`wayland` 是 **dlopen 的运行时依赖**（winit / wayland-rs 不进 `NEEDED`），
  所以 `namcap` 会报 “Dependency included, but may not be needed”——这是按 ELF `NEEDED`
  判断的，**刻意保留**；其余 `namcap` 输出只有 `W:`（description 含包名、`ld-linux`
  未用、`hicolor-icon-theme` 隐式满足），没有 `E:`，脚本遇到 `E:` 会直接失败。

系统依赖装好即可（缺了脚本会在编译前报错并打印安装行），发行版各自的一行命令：

```bash
# Debian 13 / Ubuntu 24.04 / 26.04
apt-get update && apt-get install -y --no-install-recommends git curl ca-certificates \
  build-essential pkg-config dpkg-dev libmpv-dev libdbus-1-dev \
  libfontconfig1-dev libxkbcommon-dev libwayland-dev
# Fedora
dnf install -y git curl ca-certificates gcc make pkgconf-pkg-config rpm-build \
  mpv-devel dbus-devel fontconfig-devel libxkbcommon-devel wayland-devel
# openSUSE（Tumbleweed / Leap 16）
zypper -n in git curl ca-certificates gcc make pkg-config rpm-build \
  'pkgconfig(mpv)' 'pkgconfig(dbus-1)' 'pkgconfig(fontconfig)' \
  'pkgconfig(xkbcommon)' 'pkgconfig(wayland-client)'
# Arch
pacman -Sy --noconfirm --needed git curl ca-certificates base-devel pkgconf namcap
```

脚本内部步骤（三种格式相同）：key 检查 → 工具/依赖检查 → rustup + `cargo build`
→ 核对 key → stage 文件树到 `.dev/<fmt>/<目标>/` → 用各自的原生工具打包 → 写 `<包名>.sha256`
→ 自检（包内有二进制、依赖里有 `libmpv >= 0.37`，Arch 还跑 `namcap`）→ 全部日志行写进
`$GITHUB_STEP_SUMMARY`（CI 里）。

### 安装路径（所有目标一致）

```
/usr/bin/nova-desktop
/usr/share/applications/nova.desktop
/usr/share/icons/hicolor/scalable/apps/nova.svg
/usr/share/icons/hicolor/256x256/apps/nova.png
/usr/share/doc/nova/{copyright,LICENSE,tmdb-logo.NOTICE,tmdb-logo.svg}   # deb（Debian 惯例）
/usr/share/licenses/<包名>/{LICENSE,tmdb-logo.NOTICE,tmdb-logo.svg}      # rpm（Fedora/openSUSE 惯例）
/usr/share/licenses/nova/{LICENSE,tmdb-logo.NOTICE,tmdb-logo.svg}        # Arch（同惯例）
```

`nova.desktop` 与图标复用 `packaging/appimage/` 下的资源，不重复维护；TMDB logo 的
`tmdb-logo.NOTICE`（以及原样的 `tmdb-logo.svg`）随包安装——它们**不在 GPL 覆盖范围内**。

## 怎么安装

```bash
# Debian 13
sudo apt install ./nova_0.1.0_amd64-debian-13.deb
# Ubuntu 24.04 / 26.04
sudo apt install ./nova_0.1.0_amd64-ubuntu-24.04.deb
# Fedora（43 与最新两个目标的 release 段不同）
sudo dnf install ./nova-0.1.0-1.fedora43.x86_64.rpm
# openSUSE（本地文件没签名；`--no-gpg-checks` 是 zypper 的**全局**选项，必须放在
# 子命令 `install` 之前，放在后面会报 “The flag --no-gpg-checks is not known”）
sudo zypper --no-gpg-checks install ./nova-desktop-0.1.0-1.tumbleweed.x86_64.rpm
# Arch
sudo pacman -U ./nova-0.1.0-1-x86_64.pkg.tar.zst
```

装完 `nova-desktop --version` 应输出 `nova-desktop <版本>`，退出码 0（发布工作流就是拿
它做装包自检；包内自检**只用** `--version`，它在参数解析阶段短路，不需要显示/GL）。

## 产物在哪

- 本地：`dist/`（`dist/*.deb`、`dist/*.rpm`、`dist/*.pkg.tar.zst`，各带一份 `.sha256`）；
  中间文件在 `.dev/{deb,rpm,arch}/<目标>/`，都在 `.gitignore` 里；
- GitHub Actions（`.github/workflows/release.yml`）：
  - `build-pkg`：8 个矩阵 job，每个用 `container: <镜像>` 在对应发行版里编译打包，
    artifact 名 `pkg-<目标>`（**只含包与 `.sha256`**），job summary 列出文件名、字节数、
    sha256 与 libmpv 依赖版本；
  - `verify-pkg`：同样 8 个矩阵、**另起的干净同发行版容器**里
    `apt install ./x.deb` / `dnf install ./x.rpm` /
    `zypper --no-gpg-checks --non-interactive install ./x.rpm` / `pacman -U`，然后跑
    `nova-desktop --version`，退出码必须 0；
  - `release`：只在 push `v*` tag 时跑，把 AppImage 与全部原生包（+ 各自 `.sha256`）
    附到**草稿** Release 上。

防泄漏三条硬约束原样适用（见 `docs/packaging.md` 的「GitHub 构建」）：**不缓存 `target/`**
（容器 job 里也没有任何 cache action，每次全量编译）、artifact 只传 `dist/` 下的包与
`.sha256`、key 只在「Build package」那一步经 `env:` 传入且缺失先 `::error::` 失败；
`actions/checkout` 设 `persist-credentials: false`，workflow 顶层 `permissions: contents: read`。

## 验证情况（本机 docker 29 实跑，2026-11-30）

**全部 8 个目标都真跑完「容器里从源码构建 → 打包 → 另起一个干净的同发行版容器安装 →
`nova-desktop --version` 退出码 0」**（假 key `00000000000000000000000000000000`）：

| 目标 | 构建 | 干净容器安装 | `--version` | 包大小（字节） | sha256（前 16 位） |
|---|---|---|---|---:|---|
| Debian 13 | OK | OK（`apt install ./…deb`） | `nova-desktop 0.1.0`，rc=0 | 12 031 340 | `fe30e42c940964d0` |
| Ubuntu 24.04 | OK | OK（apt） | rc=0 | 12 874 432 | `6af9643079e06403` |
| Ubuntu 26.04 | OK | OK（apt） | rc=0 | 12 857 262 | `2bc6dca4444671f1` |
| Fedora 43 | OK | OK（`dnf install ./…rpm`） | rc=0 | 12 881 225 | `c241a7865b09b2d1` |
| Fedora 45（`fedora:latest`） | OK | OK（dnf） | rc=0 | 12 937 836 | `cf058817a5165e68` |
| openSUSE Tumbleweed | OK | OK（`zypper --no-gpg-checks install ./…`） | rc=0 | 12 940 603 | `2bed9f09067bbff9` |
| openSUSE Leap 16 | OK | OK（同上） | rc=0 | 12 878 322 | `4a5ef381e59120a1` |
| Arch | OK | OK（`pacman -U ./…pkg.tar.zst`） | rc=0 | 14 643 171 | `e7ad8152f2f062c6` |

产物（含各自 `.sha256`）目前在本机 `dist/`（构建中间树在 `.dev/{deb,rpm,arch}/<目标>/`）。

### live 播放测试（`cargo test -p nova-playback-mpv --test live -- --ignored --test-threads=1`）

真机 Jellyfin（`scripts/jellyfin-dev.sh` 数据 + 一段 `testsrc2` 生成的 1080p60 素材）、
真 EGL surfaceless 上下文：

| 环境 | 结果 | 备注 |
|---|---|---|
| **Ubuntu 24.04（mpv 0.37）+ 宿主 GPU**（`--device /dev/dri`，Mesa Intel Arc B580 硬件 GL） | **6 过 / 1 挂** | 首帧 62.7 ms；渲染后端 `libmpv OpenGL render API（Mesa Intel(R) Arc(tm) B580）`；唯一挂的是 `live_first_frame_hwdec_tracks_seek` 的 `hwdec-current == Some("vaapi")` 断言 |
| **Debian 13（mpv 0.40）+ llvmpipe**（无 `/dev/dri`） | **6 过 / 1 挂** | 同一个 vaapi 断言；渲染后端 llvmpipe |
| Ubuntu 24.04（mpv 0.37）+ llvmpipe（无 `/dev/dri`） | 5 过 / 2 挂 | vaapi 断言 + `live_render_fills_whole_target…` 在软渲下偶发（同一台机器 Debian 13 上该用例通过） |

**为什么 vaapi 断言过不了（环境限制，不是 mpv 版本问题）**：容器里 `vainfo` 打开
`xe_drv_video.so` 失败（宿主是 Intel Arc B580/Battlemage，容器内 `intel-media-va-driver`
24.1 太老、不支持 BMG），于是 `hwdec-current=no`。**同一个断言在 mpv 0.40（Debian 13）
上同样失败**，所以不能把它算到 0.37 头上；真正被 0.37 影响的部分目前没有观察到
（渲染、起播、续播、EOF、字幕、外挂字幕、轨道枚举用例全过）。

**mpv 选项兼容性实测**（`mpv --no-config … --tone-mapping=auto / --dither-depth=auto`，
`av://lavfi:testsrc2`）：

| 容器 | mpv | `tone-mapping=auto` | `dither-depth=auto` |
|---|---|---|---|
| Debian 12（不支持） | 0.35.1 | OK | **OK** |
| Ubuntu 24.04 | 0.37.0 | OK | OK |
| Ubuntu 26.04 | 0.41.0 | OK | OK |

对照组（同一脚本）：`--totally-bogus-option` 与 `--dither-depth=banana` 都立刻报错退出，
说明 mpv 的选项校验确实是严格的——上面的 “OK” 不是把选项当成了文件名。

### 只是推测 / 未验证

- **VAAPI 硬解路径**：容器内驱动打不开（见上），`hwdec=vaapi`、硬解降级提示这条链路
  在本次验证里没有真正跑起来；mpv 0.37/0.40 在**带可用 VA-API 的机器**上的表现未测。
- **release.yml 的矩阵工作流**：本机只用 `actionlint` v1.7.7 校验语法与表达式
  （`rc=0`，另需把 `ubuntu-26.04` 登记进 actionlint 的 runner label 才不报既有告警），
  **没有真跑 GitHub Actions**（任务禁止触发远端工作流）；容器镜像名已逐一 `docker pull`
  确认可用。
- `fedora:latest` 是浮动标签：这次实测是 Fedora 45（mpv 0.41 / glibc 2.44），下次打 tag
  是谁就是谁。
- 音频输出、Wayland 会话、中文字体（容器里没装 CJK 字体）、真实 Jellyfin 播放（只测到
  短素材）都没在这些容器里验证；X11 会话本来就不在支持范围（见 `packaging.md`）。
- 包没有签名、没有 PPA/COPR/AUR/OBS 渠道、没有 Flatpak——**这是刻意的**（公开构建会
  泄露内置 key），只发 GitHub Release 附件 + `.sha256`。
