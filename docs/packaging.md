# 打包（AppImage）

> 发行版原生包（.deb / .rpm / .pkg.tar.zst，只作为 GitHub Release 附件）见
> [`docs/packaging-distro.md`](packaging-distro.md)；本文只讲 AppImage。

AppImage 的定位：一份文件、无需安装、不需要 root，是自建媒体中心用户最省事的形态；
deb/rpm 见上面链接的文档，Flatpak 不做。

产物：`dist/Nova-x86_64.AppImage`（**109 283 832 字节 ≈ 104.2 MiB**，noble 容器实测
2026-12；体积随捆绑库数量浮动）。历史数值：Arch 本机构建 97 249 784 字节 ≈ 92.8 MiB、
173 个捆绑库——那是开发验证包，不是本轮复核的发布基线。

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
- 编译产物位置跟随 `CARGO_TARGET_DIR`（与 `packaging/common.sh` 同口径：绝对路径直接用，
  相对路径按仓库根解析）；未设置时是 `target/release/nova-desktop`；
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

**工具 pin 与 type2 runtime（打包前强制核对）**：`build.sh` 在真正打包前读
`packaging/source/tools.lock`，核对（1）appimagetool 下载文件/本地缓存的 sha256 等于
pin；（2）**raw** type2-runtime ELF 的整文件 sha256 等于 pin，且它的 `.digest_md5` 段
唯一、恰好 16 字节、边界合法、原字节全零。不匹配直接失败（上游 `continuous` 会移动；
必须用 `git ls-remote` 复核 commit、用 `sha256sum` 复核实际文件后再更新 `tools.lock`）。
appimagetool **每次都从已核对的文件重新解包**，不信任
`.dev/cache/appimagetool-<arch>/` 里的旧 `squashfs-root/`；runtime 固定用
`--runtime-file` 交给 appimagetool，不让它自行下载。

appimagetool（pinned `11d54c9` 的 `src/appimagetool.c:1473-1520` + `src/digest.c`）拼完
AppImage 后，会在 `.digest_md5` 写入按最终文件算出的 16 字节 MD5；这**不是** raw
runtime 的 sha256 变了。`build.sh` 收尾调用
`packaging/appimage/runtime_prefix.py` 独立核验：

- **不执行**产物去取 `--appimage-offset`；raw runtime 的整文件长度就是前缀长度；
- 最终 AppImage 前 N 字节除 `.digest_md5` 的 16 字节外，必须与 raw runtime 逐字相同；
  `.upd_info`、`.sha256_sig`、`.sig_key` 等签名/更新保留段因此也不许变；
- 按上游 `digest.c` 的分块/缓冲复用行为独立复算 MD5，并与产物里的 16 字节比对；
- 记录 raw runtime sha256、shipped-prefix sha256、digest、完整 AppImage sha256；
  完整 sha256 还要与随包 `.sha256` 一致。

pinned appimagetool 没有“禁用嵌入 digest”的受支持选项（`--no-appstream` 只关
AppStream），所以走校验而不是绕过。真实工具回归：
`tests/runtime_prefix_real_appimagetool.sh`（真 appimagetool + 真 raw runtime + 极小合成
AppDir；两个 payload 通过、改 `.upd_info`/`.sha256_sig` 1 字节或伪造 digest 必红）；
离线工具 pin 回归：`tests/tools_lock_pins_and_runtime_file.sh`。

只给 `packaging/appimage/tests/` 用的隔离钩子（正常打包不要设）：`NOVA_BIN` 覆盖复用
的二进制路径；`NOVA_APPDIR_ONLY=1` 让脚本在 AppDir 组装完（含许可文件与第三方库清单）
就退出——不跑 appimagetool、不下载、不碰 `dist/`；`NOVA_TOOLS_LOCK`、
`NOVA_APPIMAGETOOL_APPIMAGE`、`NOVA_RUNTIME_FILE`、`NOVA_WORK_DIR`、`NOVA_CACHE_DIR`、
`NOVA_DIST_DIR` 把工具锁/工具文件/中间目录/产物目录指到临时位置（**不能绕过 sha256
核对**）；`NOVA_PKG_TOOL=dpkg|pacman|none` 覆盖包管理器探测；
`NOVA_COMMON_LICENSES_DIR` 覆盖 `/usr/share/common-licenses`（测试用假公共许可证
正文）；`NOVA_SKIP_FINAL_PACKAGE_VERIFY=1` 只给假 appimagetool 测试跳过“最终 AppImage
字节核对”——真实构建不能设；`NOVA_REQUIRE_LICENSE_FILES=1` 是发布模式：任何捆绑库
缺版权/许可文本都失败。

中间目录 `.dev/appimage/`（AppDir）与 `.dev/cache/`（appimagetool / type2-runtime）都在
`.gitignore` 里，仓库只提交 `packaging/appimage/{build.sh,abi-gate.sh,host-libs.txt,
nova.desktop,nova.svg,nova.png,tests/}`；`dist/`、`/squashfs-root/` 也已忽略。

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
- `Nova-source-inputs` 只传 build 实际用过的 appimagetool、**raw runtime** 与
  `Nova-x86_64.AppImage.runtime.json`（shipped-prefix 记录），给无 secret 的源码归档
  job 核对 `tools.lock` 并交给 `collect.sh`；
- workflow artifact `Nova-x86_64-source`：`dist/source/` 的分卷、`SHA256SUMS`、
  `verify.sh`、`PACK-INFO.json` 与 `*.runtime.json` 记录（严格白名单，见下一节）；
- 打 `v*` tag 时，同一份文件（AppImage、发行版包、源码归档及其 checksums）同时挂到该
  tag 的草稿 Release 上，建 Release 前先校验 AppImage/发行版包的 `.sha256` 与源码
  归档的 `SHA256SUMS`（整包 hash 由 `verify.sh` 重组后再校验）。
  草稿不自动发布；三端齐全门禁由 lead 后续接。

**无 secret 的源码/许可归档 job（`source-archive`）**

AppImage 构建完成后，独立的 `ubuntu-24.04` job 只下载上面两个 artifact，**不写
`environment: TMDB key`、不引用任何 `secrets`**：

1. 先 `sha256sum -c` 校验下载到的 AppImage、appimagetool；核对 raw runtime 的整文件
   sha256 等于 `tools.lock`；
2. `runtime_prefix.py verify`：用 raw runtime 长度做前缀，证明最终 AppImage 只改了
   `.digest_md5` 16 字节、digest 复算正确、完整 AppImage sha256 等于 `.sha256`；再
   `cmp` build 传来的 `*.runtime.json`，确认记录可复现——**不执行 AppImage 取 offset**；
3. 通过核验后才 `--appimage-extract` 取 `bundled-libraries.txt` 与 `nova-desktop`，
   并在最终产物上复核 `third-party-licenses.tsv` 的逐库许可文件与 hash；
4. 调 `packaging/source/collect.sh --commit "$GITHUB_SHA" --manifest … --binary …
   --runtime-file <raw runtime> --tool-binary appimagetool=…`，归档逐库 dpkg 源码/
   copyright/公共许可证正文、Cargo vendor 与工具来源；`collect.sh` 会再次严格校验清单、
   raw runtime pin 与工具 sha256；`--apt-mode docker` 用干净的 `ubuntu:24.04` 容器
   （runner 镜像里的 `azure.archive.ubuntu.com`/第三方 apt 源不在 allowlist），
   `--apt-mirror http://archive.ubuntu.com/ubuntu` 固定到 allowlist 里的源；
5. 校验 `SHA256SUMS` 与 `PACK-INFO.json` 的 commit 等于 `GITHUB_SHA`；把
   `runtime-prefix.json` 作为旁车 `dist/source/Nova-x86_64.AppImage.runtime.json`
   上传/附到 Release（不是源码 tar 成员，tar 的 `SOURCE-MANIFEST.tsv` 不管它）；
6. job 结束前删掉自己解包出来的二进制（内嵌发布 key，归档不需要）与私有 work 目录。

`Nova-x86_64.AppImage.runtime.json`（`format: 1`）是 build 与 source 两个 job 的
接口，至少含：`runtime`/`runtime_size`/`runtime_sha256`（raw 整文件）、
`appimage`/`appimage_size`/`appimage_sha256`（最终产物）、`shipped_prefix_sha256`
（最终产物前 `runtime_size` 字节）、`digest_md5.{offset,size,raw_hex,shipped_hex,
algorithm_hex}`、`unchanged_sections` 与 `algorithm`。source job 用同一 helper 重算后
`cmp`，不一致就失败；该记录只随源码归档/Release 旁车发布，不是
`SOURCE-MANIFEST.tsv` 的成员。

两个 job 都先 `df` 核对空闲磁盘（build ≥ 10 GiB、source-archive ≥ 12 GiB），构建完
先删 `target/`（含明文 `env-dep:NOVA_TMDB_KEY`）、AppDir、解包树与已用完的 AppImage，
避免 GitHub runner 根盘在编译或归档中途 ENOSPC。

**key 从哪来**

environment `TMDB key`（Settings → Environments）里的 `TMDB_KEY`。工作流在 job 级别挂
`environment: TMDB key`，但 key **只在需要它的那几步**用 `env:` 逐级传入（检查非空、
调用 `build.sh`、复核解包后的二进制），不放 job / workflow 级别；缺失或只有空白时先一步
`::error::`「environment TMDB key 缺少 TMDB_KEY」失败，不 echo 值、长度或前缀。

> environment `TMDB key` 不配部署分支策略（所有者 2026-12-03 决定）。真实 key 只由
> workflow 的 ref 限制（`env-probe` job：master / `v*` tag）约束；有仓库写权限的人仍
> 可以改 workflow 读到它。key 随 builtin 包公开分发，泄露后在 TMDB 后台重新生成。

**为什么不缓存 `target/`**

`Swatinem/rust-cache`、`actions/cache` 一律不用（`target/` 里的 fingerprint/dep-info
存着 `env-dep:NOVA_TMDB_KEY=<明文>`，见上一节）。这是公开仓库：PR（包括 fork PR）的
工作流可以恢复基线分支上的缓存，等于把 key 交给任何人。所以每次全量编译，慢一点换
key 不外泄；这条约束也写在 `release.yml` 顶部的注释里。

**runner 基线与 ABI 上限（方案 A）**

`runs-on` 固定写 `ubuntu-24.04`（noble；不用 `ubuntu-latest`，免得镜像升级悄悄改变捆绑
进包的库）。所有者已确认方案 A：AppImage 的兼容上限定为 **glibc 2.39**，同时保住项目
下限 **libmpv >= 0.37**——noble 的 `libmpv2` 是 **0.37.0**，正好是“有 mpv 0.37 的最老
受支持基线”（更老的 bullseye/focal 只有 mpv 0.32，见「已知限制」1）。

上限不是“构建机报多少算多少”，而是 `packaging/appimage/abi-gate.sh` 的固定参数：
**GLIBC <= 2.39、GLIBCXX <= 3.4.33、CXXABI <= 1.3.15**（noble 的 libstdc++ 提供到
3.4.33 / 1.3.15）。门禁**逐 ELF** 解析必需符号版本：任一文件读不出符号版本（截断/
非动态段/readelf 报错）或任一符号超限都失败；同时核对包内 `libmpv.so.2` 的来源版本、
SONAME 与 `nova-desktop` 引用的每个 `mpv_*` 符号。本轮 noble 容器实测包内最高需求：
`GLIBC_2.39` / `GLIBCXX_3.4.32` / `CXXABI_1.3.13`，libmpv 0.37.0。

**打包后自检**（同一个 job）

1. `./dist/Nova-x86_64.AppImage --appimage-extract-and-run --version`：退出码 0，且输出里
   含 `Cargo.toml` 的版本号（指向临时 `NOVA_DATA_DIR`）；
2. `--appimage-extract` 后，在 `LD_LIBRARY_PATH=squashfs-root/usr/lib` 下
   `ldd squashfs-root/usr/bin/nova-desktop`：输出不得出现 `not found`；
3. **ABI 门禁**：`packaging/appimage/abi-gate.sh --root squashfs-root`——逐 ELF 解析
   GLIBC/GLIBCXX/CXXABI 需求（缺读数或超 2.39/3.4.33/1.3.15 即失败）、NEEDED 闭合
   （要么在包里，要么在 `host-libs.txt` 白名单里），并核对 libmpv 版本/SONAME/符号；
4. 用 `grep -qF -f <(printf %s …)` 复核解包后的二进制里含当前 key（沿用 `build.sh` 的
   做法：key 走文件描述符，不进 argv、不回显）；
5. 解包后 `squashfs-root/usr/share/licenses/nova/` 必须有 `LICENSE`、`tmdb-logo.NOTICE`、
   `tmdb-logo.svg`、`bundled-libraries.txt`、`third-party-licenses.tsv` 与 `third-party/`，
   缺一个就失败（见「第三方库与源码获取」一节）；
6. **逐库许可复核**：`bundled-libraries.txt` 每个 4 列数据行必须在
   `third-party-licenses.tsv` 里有同包同版本、状态 `ok` 的 5 列记录，且
   `third-party/` 下文件存在、sha256 对得上（在**解包后的最终产物**上算，不只信
   build.sh 的 AppDir）；
7. **干净 `ubuntu:24.04` 容器**：只装声明的宿主运行时依赖（不装构建依赖），解包后跑
   `abi-gate.sh --check-runtime`（逐 ELF `ldd` 不得缺库），再跑包本身的
   `--version`（退出码 0，输出含 Cargo 版本号）。构建机装了开发包，`ldd` 在构建机上通过
   不代表用户机器能跑，所以这一步不能用构建机代替。

另外，`build.sh` 收尾时已经用 `runtime_prefix.py` 核对过 `.digest_md5`、
shipped-prefix 与完整 AppImage sha256；`release.yml` 在写 `.sha256` 后再断言记录里的
完整 AppImage sha256 等于该文件的内容。之后的自检都建立在“产物里的 runtime 前缀已
确认为本次 pin 的 raw runtime + 唯一 digest”之上。

上面这 7 条只证明「包能解、ABI 不超限、依赖齐、许可文本随包、`--version` 能跑」；
**源码归档 job 另行证明**每个捆绑库都能从清单里的包+版本回到对应源码（见
「第三方库与源码获取」与 `docs/release-sources.md`）。

宿主运行时依赖（noble 包名）本轮实测为：`libc6 libgcc-s1 libstdc++6 libwayland-client0
libwayland-cursor0 libwayland-egl1 libxkbcommon0 libx11-6 libx11-xcb1 libxcb1
libxcb-shape0 libxcb-render0 libxcb-dri3-0 libxcb-shm0 libxcb-xfixes0 libegl1 libgl1
libglx0 libopengl0 libdrm2 libgbm1 libvulkan1 ocl-icd-libopencl1 libfontconfig1 libfreetype6
libdbus-1-3 libasound2t64 libpulse0 libpipewire-0.3-0 libudev1`，外加 `binutils`（门禁的
readelf/nm）。缺其中任何一个都会在干净容器里报 `cannot open shared object file` 或
`ldd` 的 `not found`。

**0.37 下的真实播放与
窗口**是另一件事，已单独实测：解码/出帧、选项与属性覆盖、解包后 `AppRun` 在干净 noble +
weston headless 下起窗口再 `{"cmd":"quit"}` 退出（含实测数字与未测边界）见
[`docs/testing/noble-baseline-acceptance.md`](testing/noble-baseline-acceptance.md)。

**权限**：workflow 顶层 `permissions: contents: read`；只有建 Release 的那个 job 给
`contents: write`，它只下载 artifact，不接触 key、不跑构建。`source-archive` 是**无
secret job**：没有 `environment`、不引用 `secrets`，只拿 build 上传的 AppImage/tool
artifact，并从**最终 AppImage** 重算 manifest/runtime 与逐库许可。`actions/checkout` 设
`persist-credentials: false`，`concurrency` 按 ref 分组防止重复打包。

系统依赖与 `ci.yml` 同一份（去掉 `libgstreamer*`：那是 `spikes/playback-proto` 的依赖，
`cargo build -p nova-app` 用不到），另加 `file`（appimagetool 自检要求）、
`ocl-icd-libopencl1`（包里的 `libavfilter`/`libavutil` 要 `libOpenCL.so.1`，而白名单不捆
它，宿主没有就起不来）与 `binutils`（`abi-gate.sh` 的 readelf/nm 逐 ELF 解析）。

## 目录结构

```
packaging/appimage/
├── build.sh      # 打包脚本（跟随 CARGO_TARGET_DIR 找 release 二进制）
├── abi-gate.sh   # ABI 门禁：逐 ELF 符号版本 + NEEDED + libmpv 版本/SONAME/符号
├── host-libs.txt # “必须由宿主提供”的库白名单（build.sh 与 abi-gate.sh 共用）
├── runtime_prefix.py # raw runtime / AppImage 前缀 / .digest_md5 独立核验
├── tests/skip_build_rejects_a_binary_without_the_key.sh  # 复用二进制的 key 核对（失败路径）
├── tests/appdir_ships_license_and_notice.sh  # AppDir 必须带 LICENSE / TMDB NOTICE（NOVA_APPDIR_ONLY=1）
├── tests/pkg_lookup_keeps_four_columns.sh    # 查包恒两列 + merged-usr 路径（抽函数直测）
├── tests/abi_gate_red_green.sh               # 门禁红/绿对照（截断 ELF、上限、libmpv）
├── tests/cargo_target_dir_binary_is_used.sh  # build.sh 必须跟随 CARGO_TARGET_DIR
├── tests/tools_lock_pins_and_runtime_file.sh  # tools.lock sha256 + 固定 --runtime-file + digest 结构
├── tests/runtime_prefix_real_appimagetool.sh  # 真工具/真 runtime/合成 AppDir 的 digest 红绿
├── tests/third_party_licenses_ship_and_fail_closed.sh  # 逐库许可随包 + 发布模式 fail closed
├── tests/final_package_bytes_match_manifest.sh  # 最终包字节/许可文本必须与清单一致
├── nova.desktop  # Name=Nova / Exec=nova-desktop / Categories=AudioVideo;Video;Player; / StartupWMClass=Nova
├── nova.svg      # 品牌图标：深色圆角方块 + 琥珀色 "N"，纯 path/rect，不依赖字体
└── nova.png      # nova.svg 导出的 256×256 PNG（rsvg-convert 生成）

AppDir/
├── AppRun                                   # 设 LD_LIBRARY_PATH 后 exec，参数原样透传
├── nova.desktop / nova.svg / nova.png / .DirIcon
└── usr/{bin/nova-desktop, lib/*（193 个库）,
         share/{applications,icons},
         share/licenses/nova/{LICENSE, tmdb-logo.NOTICE, tmdb-logo.svg, bundled-libraries.txt,
                              third-party-licenses.tsv, third-party/*}}
```

许可文件（与 deb/rpm/arch 同口径，只是路径按 Linux 惯例放 `usr/share/licenses/nova/`）：

```
usr/share/licenses/nova/LICENSE                 # GPL-3.0-or-later 正文（仓库根 LICENSE 原文）
usr/share/licenses/nova/tmdb-logo.NOTICE        # TMDB logo 不在 GPL 授权范围内
usr/share/licenses/nova/tmdb-logo.svg           # 原样 logo（与 NOTICE 配套）
usr/share/licenses/nova/bundled-libraries.txt   # 本次捆绑的库：文件名 + sha256 + 包 + 版本
usr/share/licenses/nova/third-party-licenses.tsv # 逐库：包/版本/许可文件/hash/状态（恒 5 列）
usr/share/licenses/nova/third-party/<pkg>/…     # 构建机发行版提供的 copyright/license 原文
usr/share/licenses/nova/third-party/common/*.txt # Debian copyright 引用的公共许可证正文
```

`third-party/` 按包名分目录。Ubuntu/Debian 取 `/usr/share/doc/<pkg>/copyright`（`.gz`
会解压）；Arch 取 `/usr/share/licenses/<pkg>/` 下的文件。Debian copyright 里用
`/usr/share/common-licenses/<name>` 引用的公共许可证，把**正文**复制进 `common/`，
不只留路径。少见的 SPDX 风格引用（如 `GPL-3.0`、`GPL-3.0-or-later`）只映射到一份
**精确等价名单**（`GPL-1/2/3`、`LGPL-2/2.1/3`、`AGPL-3`、`GFDL-1.2/1.3` 的
base/`-only`/`-or-later` 写法），与 `packaging/source/apt-source.sh` 在 Noble 的
实测口径以及 `packaging/source/verify_vendor.py` 的 `COMMON_MAP` 一致；**不用**
`GPL-3.0*` 宽通配，`GPL-3.0-with-foo` 这类未知名字不会被当成 `GPL-3`，缺正文就
按缺失处理。发布模式（`NOVA_REQUIRE_LICENSE_FILES=1`，`release.yml` 的 Build AppImage
步骤）下任何捆绑库缺可随包文本都直接失败；本地开发构建只告警，并在
`third-party-licenses.tsv` 里把该行写成 `missing`，不伪装成 `ok`。

回归测试：`packaging/appimage/tests/appdir_ships_license_and_notice.sh`（假 key、
假二进制、`NOVA_APPDIR_ONLY=1`，不编译、不下载、不碰 `dist/`；修复前四个文件一个都
没有，测试失败）与 `packaging/appimage/tests/pkg_lookup_keeps_four_columns.sh`
（抽 `pkg_ver_of` 直测：查不到必须是两列 `未知\t未知`、merged-usr 的 `/lib` 与
`/usr/lib` 同结果；修复前两项都失败）。ABI 门禁的回归是
`packaging/appimage/tests/abi_gate_red_green.sh`（截断 ELF 必须报“读数缺失”、
glibc 上限 2.0 必须失败、libmpv 0.32 清单必须失败、SONAME 冒充必须失败；绿例覆盖
普通 ELF 与真 libmpv 的版本/SONAME/符号）；SONAME 负例的 libc 夹具按 `ldconfig -p`
定位、再退回常见多架构路径（例如 Ubuntu 的路径是
`/lib/x86_64-linux-gnu/libc.so.6`，本机 Arch 是 `/usr/lib/libc.so.6`），夹具造不出来
直接判失败而不是略过；`tests/cargo_target_dir_binary_is_used.sh`
钉住 `build.sh` 跟随 `CARGO_TARGET_DIR`（修复前会去 `$ROOT/target/release` 找死文件）。
逐库许可与工具 pin 的回归：`tests/tools_lock_pins_and_runtime_file.sh`（pin 不匹配、
缺 tools.lock、旧解包缓存、缺 `--runtime-file`）与
`tests/third_party_licenses_ship_and_fail_closed.sh`（假 dpkg/假 ldd：许可文本落盘、
5 列索引、发布模式缺文本/缺公共许可证正文 fail closed、本地模式只标 missing）。
`tests/runtime_prefix_real_appimagetool.sh` 用真实 appimagetool + 真实 raw runtime +
极小合成 AppDir（不编译 Nova、不用 key）验证：两个 payload 都通过且 digest 不同；
改 `.upd_info`/`.sha256_sig` 1 字节、伪造 digest、raw digest 非零都必须红。
`tests/final_package_bytes_match_manifest.sh` 抽 `build.sh` 的
`verify_final_package` 直测：最终包 `usr/lib` 字节/许可文本与清单不一致必须红。

图标用 `rsvg-convert` 生成（SVG 里刻意没有 `<text>`，`N` 是一条 `path`，避免某些工具链不出字）：

```bash
rsvg-convert -w 256 -h 256 -o packaging/appimage/nova.png packaging/appimage/nova.svg
```

## 第三方库与源码获取（AppImage）

**包里的 libmpv / FFmpeg 是什么版本**：AppImage 捆绑的库来自**构建机的发行版包**，
没有单独编译过。每次打包由 `build.sh` 把清单写进包里：
`usr/share/licenses/nova/bundled-libraries.txt`——每行是
`文件名<TAB>sha256<TAB>发行版包<TAB>版本`，开头记录构建时间、`/etc/os-release` 与
构建机 glibc。查包名/版本用 `pacman -Qo`（Arch，脚本里固定 `LC_ALL=C`，免得本地化文案
混进列）或 `dpkg -S` + `dpkg-query -W`（Debian/Ubuntu，先 `readlink -f` 规范化路径：
merged-usr 下 ldd 给 `/lib/...`、dpkg 数据库记 `/usr/lib/...`，直接查会
`no path found matching pattern`，debian:13 实测）；查不到时写**两列** `未知\t未知`，
每行恒为 4 列（release.yml 与 `tests/pkg_lookup_keeps_four_columns.sh` 按 `NF==4` 断言），
也不会让打包失败。**清单只给线索，不代替许可文本**：与它同包的
`third-party-licenses.tsv`（5 列）和 `third-party/` 才是本次实际随包的逐库
copyright/license 原文；发布 job 在**解包后的最终 AppImage** 上重新核对两边映射与
文件 hash，`source-archive` job 再把同一份清单交给 `collect.sh` 归档 dpkg 源码。

**sha256 不是“装 AppDir 时”的旧值**：清单里的 hash 确实先在 AppDir 的
`usr/lib/<file>` 上算（因为清单要在打包前生成），但 `build.sh` 在 appimagetool 写完
AppImage、且 `runtime_prefix.py` 核验过 runtime 前缀之后，会解包**最终 AppImage**，
逐条重算 `usr/lib` 的 sha256，并核对随包的 `bundled-libraries.txt` 与
`third-party-licenses.tsv`/`third-party/*` 的文件 hash；有任何差异直接失败，不会把
打包前 hash 冒充成随包字节。依据：pinned appimagetool `11d54c9` 的
`src/appimagetool.c:502-622` 只把 AppDir 交给 `mksquashfs`（参数只有
`-offset/-comp/-root-owned/-noappend` 等），没有 `strip`/`objcopy`；本轮用真
appimagetool + 真 raw runtime 对合成 AppDir 实测，打包前后 `libsample.so.1` 的
sha256 都是 `3141dd35…`，逐字节 `cmp` 相同。若未来工具开始改写，最终包核对会红。

当前两个构建环境的 libmpv：

| 构建环境 | libmpv | 依据 |
|---|---|---|
| GitHub `ubuntu-24.04` runner（发布基线，本轮） | **0.37.0** | `libmpv2 0.37.0-1ubuntu4`；本轮 noble 容器实测：清单记 `libmpv2 0.37.0-1ubuntu4`，库内嵌串 `mpv 0.37.0`，SONAME `libmpv.so.2` |
| 历史：GitHub `ubuntu-26.04`（旧基线，未采用） | 0.41 | 上一轮基线；已因 glibc 2.43 上限换掉 |
| 本机 Arch（开发验证包，历史数值） | 0.42 | `pacman -Qi mpv`；注意 `pkg-config --modversion mpv` 给的是 client API 版本（如 `2.6.0`），**不是** mpv 发行版号 |

FFmpeg 同理：`libavcodec`/`libavformat`/… 都是构建机发行版的版本，逐个记在
`bundled-libraries.txt` 里（发布基线 Ubuntu 24.04 本轮是 ffmpeg 6.1.1 / `7:6.1.1-3ubuntu5`，见当次 `apt-cache policy`）。

**怎么拿到对应源码**：

1. 解包看清单：`./dist/Nova-x86_64.AppImage --appimage-extract`，读
   `squashfs-root/usr/share/licenses/nova/bundled-libraries.txt`；
2. 按清单里的**包 + 版本**回发行版源码仓取源码（以下命令均在容器里实测过）：
   - **Debian/Ubuntu**：清单里记的是**二进制包**版本（含 epoch，如 `7:8.0.1-3ubuntu2`），
     取源码要用**源码包**信息，两者不一定相等（binNMU 时二进制版本会多 `+bN` 后缀，
     源码包名也可能与二进制包名不同，看 `Source:` 字段）：
     1. `sources.list` 里加与二进制行**同一 suite** 的 `deb-src` 行——默认镜像只有 `deb`，
        没有时 `apt-cache showsrc` 直接报 `You must put some 'deb-src' URIs`；suite 写错
        （实测拿 noble 的源码索引查 26.04 的包）会得到另一个发行版的版本；
     2. `apt-cache showsrc <包>`：看 `Version:`（源码版本）、`Binary:`（反查哪些二进制包
        由它出）与 `Directory:`（如 `pool/universe/f/ffmpeg`）；
     3. `apt-get source <包>=<源码版本>`；或直接下 `Directory:` 里的
        `.orig.tar.*` + `.debian.tar.*`（Debian：`https://deb.debian.org/pool/...`，
        Ubuntu：`https://archive.ubuntu.com/pool/...`）。
   - **Arch**：`pacman -S --print-src` **不存在**（实测 `pacman: unrecognized option
     '--print-src'`），`pacman -Sp` 打出来的也只是**二进制包** URL。取源码用官方 packaging
     仓库（`pkgctl` 由 `pacman -S devtools` 提供，实测属 `devtools 1:1.5.3-1`）：
     1. `pkgctl repo clone --protocol https <包名>`（不带 `--protocol https` 会走 SSH 而失败）；
     2. 在克隆下来的仓库里定位清单版本对应的提交：tag 形如 `epoch-pkgver-pkgrel`
        （实测 mpv 有 `1-0.42.0-3`），或 `git log --oneline | grep 'upgpkg: 1:0.42.0-3'`
        （实测 `a32432b upgpkg: 1:0.42.0-3`）——清单里 `mpv 1:0.42.0-3` 就是
        `epoch=1 / pkgver=0.42.0 / pkgrel=3`；
     3. 上游源码 URL 在该提交的 `PKGBUILD` `source=()` 里（实测 mpv 是
        `git+https://github.com/mpv-player/mpv.git?signed#tag=v${pkgver}` + sha256）。
3. 上游原码（发行版补丁之外的通用参考）：FFmpeg https://ffmpeg.org/releases、
   mpv https://github.com/mpv-player/mpv、libass/libplacebo/libbluray 等各自 release 页；
4. Rust 侧依赖不在这份清单里：以仓库 `Cargo.lock` + crates.io 对应版本为准，
   `cargo vendor` 可一次性导出全部源码。

**这仍不是一次法律审核/签署**：包里带了 Nova 自己的 LICENSE、TMDB 的 NOTICE/logo、
`bundled-libraries.txt`、逐库 `third-party/` 版权/许可文本与索引；`source-archive` job
还会把同一份清单对应的 dpkg 源码/copyright/公共许可证正文、Cargo vendor 与工具来源
打成 `dist/source/` 分卷，随草稿 Release 一起附上（`collect.sh` 严格校验，缺项即失败）。
但这些只证明“本次产物里的每个捆绑库都有可随包的许可文本，且能按清单回到明确白名单的
源码”；是否已对某一轮正式 Release 实际跑过、卷 hash 与审核签字，仍以当次
`dist/source/` 产物与 [`docs/release-checklist.md`](release-checklist.md) 的记录为准。
不覆盖原生包（deb/rpm/arch）的逐库源码映射，也不把草稿附件当成永久源码镜像/要约
（GPL 第 6 节对下游的完整履行仍需发布执行人确认）。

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
Windows 打包**不要照搬**：Windows 暂不提供 `--debug-socket`（未验证命名管道的当前用户
ACL，传入即显式失败），不能拿它做 Windows smoke。

## 捆绑边界（这是 AppImage 最容易做错的地方）

脚本对 `target/release/nova-desktop` 跑一次 `ldd`（已是完整传递闭包），逐条判断：
命中白名单的跳过；其余**只要落在系统库目录**（`/usr/lib`、`/lib`、`lib64`）就 `cp -L` 进
`usr/lib/`（解引用符号链接，文件名保留 soname）。`/opt`、`$HOME` 等 `LD_LIBRARY_PATH`
泄漏进来的私有运行时一律不捆（例如本机 Intel oneAPI 的 `libOpenCL/libsvml/libimf`），
否则等于把某台机器的编译器运行时塞进包里。

本轮 noble 容器实测捆绑 **193 个库**（AppDir 未压缩 274 MiB：`usr/lib` 229 MiB +
二进制 45 MiB），按白名单跳过 **34 个宿主库**。历史 Arch 构建是 173 / 39，数字会随
发行版打包拆分变化，以当次包的 `bundled-libraries.txt` 为准。核心是 `libmpv` 与它那一整套 ffmpeg 依赖：
`libavcodec`、`libavformat`、`libavfilter`、`libavdevice`、`libavutil`、`libswscale`、
`libswresample`，以及 `libass`、`libplacebo`、`libdav1d`、`libx264`/`libx265`、
`libvpx`/`libaom`/`libSvtAv1Enc`/`librav1e`、`libdvdnav`/`libdvdread`、`libbluray`、
`libcurl`、`libgnutls`/`libssl`、`libicu`、`libharfbuzz`/`libfribidi` 等。

列出全部捆绑库：

```bash
./dist/Nova-x86_64.AppImage --appimage-extract >/dev/null
ls squashfs-root/usr/lib | wc -l && ls squashfs-root/usr/lib
```

**刻意不捆**（必须用宿主自己的；白名单在 `packaging/appimage/host-libs.txt`，
`build.sh` 与 `abi-gate.sh` 共用同一份，避免两边漂移；`build.sh` 每轮还会自查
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

1. **glibc 上限 = 2.39（方案 A，发布基线 noble）**。发布包在 `ubuntu:24.04` 上构建，
   本轮用假 key 在本地 noble 容器实跑同一份 `build.sh`：包内最高需求 `GLIBC_2.39`
   （`nova-desktop`）、`GLIBCXX_3.4.32`、`CXXABI_1.3.13`，libmpv 0.37.0。所以包要求
   **glibc >= 2.39**：Ubuntu 24.04+、Debian 13（2.41）可以；Debian 12（2.36）、
   Ubuntu 22.04（2.35）会报 `version 'GLIBC_2.39' not found`。这是所有者确认的取舍：
   不降低 mpv >= 0.37，也不接受更老发行版里没有 mpv 0.37 的组合。核对：

   ```bash
   packaging/appimage/abi-gate.sh --root squashfs-root   # release.yml 每次跑，逐 ELF
   ```

   **历史（未采用，保留备查）**：
   - 本机 Arch（2026-11）构建：二进制要 `GLIBC_2.43`、捆绑库最高 `GLIBC_2.44`，
     `GLIBCXX_3.4.36` / `CXXABI_1.3.15`——只能跑在 Arch/最新 Fedora 这类环境，
     这组数字**不是**本轮发布包的数值。
   - `debian:bullseye`（glibc 2.31）实测能出包，包内上限 `GLIBC_2.30` /
     `GLIBCXX_3.4.25`，干净 bullseye 容器 `AppRun --version` 通过；但包里是
     **libmpv 0.32**（`libmpv.so.1`）/ ffmpeg 4.3.9，低于 libmpv >= 0.37，且 Debian 11
     LTS 已于 2026-08-31 结束（live security 源 404，只能钉 snapshot）；
     `debian:buster`（2.28）实测 `GLIBC_2.29/2.30 not found`，这条路到不了 2.28。
   - glibc <= 2.31 的发行版里没有 mpv >= 0.37（bullseye/focal 0.32；0.37 最早见
     `ubuntu:24.04` / glibc 2.39）。要再往下压只能改 mpv 下限或从源码编 mpv+ffmpeg，
     都需要所有者重新批准并补播放验收。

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
8. 体积 104.2 MiB（noble 基线）主要来自 ffmpeg 全家桶（`libx265`、`libaom`、`libSvtAv1Enc`、`libicudata`…）。
   要瘦身可在 `build.sh` 里额外排除编码器（`libx265/libaom/librav1e/libSvtAv1Enc/libvpx/libx264`），
   代价是这些格式只能软解/无法编码。
9. 未做签名与更新通道（`zsync`）、未带 `.desktop` 安装器（需要 `AppImageLauncher`
   或手工装到 `~/.local/share/applications`）；发布前要补。

## 待办

- AppImage 兼容下限：**已按所有者方案 A 落地**——发布基线 `ubuntu:24.04`、glibc 上限
  2.39、libmpv 0.37.0；`release.yml` 有逐 ELF ABI 门禁 + 干净 noble 容器 `--version`。
  历史备选（bullseye 2.30 + mpv 0.32、老容器源码编 mpv、维持 Arch 2.43/2.44）不再执行；
  要再降必须重新批准、补 mpv 0.32 播放验收并接受 EOL 构建环境。
- 许可合规：AppImage 已逐库随包版权/许可文本（含 Debian 公共许可证正文），并有
  `source-archive` job 用同一份最终产物清单归档 dpkg 源码与 Cargo vendor；仍待做的是
  **对每一轮正式 Release 实际跑通并留证/签字**（`dist/source/` 卷 hash、核验日期、
  维护人），以及原生包（deb/rpm/arch）的逐库源码映射。逐项核对与签署见
  [`docs/release-checklist.md`](release-checklist.md)。
