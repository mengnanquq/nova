# 原生 libmpv 的对应源码与许可证归档（Windows / macOS）

本页是 `packaging/native-sources/` 的接口文档。目标与 Linux AppImage 的
[`release-sources.md`](release-sources.md) 相同：接收者要能回答「这个 `libmpv-2.dll`
/ `Mpv.xcframework` 里的每一段代码对应哪份源码、从哪取得、怎么验证、许可证正文在哪」。
区别是这两个平台**没有发行版包管理器**：libmpv、FFmpeg、libass、libplacebo 等由第三方
CI 预编译，FFmpeg 等还是**静态链接**进 libmpv 的，所以必须从「精确二进制发行包 +
上游构建记录」反推，而不能只写一个短 SHA 和仓库首页。

> 当前结论（2026-12-02 核验）：
> - **macOS：源码与许可证可以完整归档**（15 个 lock 条目 + 8 个补丁），但**不是**
>   法律意见，正式发布仍需所有者/律师审核。
> - **Windows：硬阻塞未解除**。只证明了 mpv 与 FFmpeg 两个源；statically linked 的
>   其余依赖没有可核对的构建记录/SBOM，`PROVENANCE.json` 会写
>   `source_complete=false`、`release_blocking=true`，`--require-proven` 拒绝产出。
> - 本工具在任何 hash/记录不一致时 fail closed，不会把「一个短 SHA + 上游 URL」
>   当成对应关系。

## 1. 产物与命令

```bash
# 正式归档（需要网络；脚本自设 3 核 / 6 GiB，nice 10）
packaging/native-sources/collect.sh \
  --lock packaging/native-sources/sources.lock \
  --platform all \
  --out dist/native-sources \
  --volume-size 1900M

# 只处理一个平台
packaging/native-sources/collect.sh --platform windows ... --out dist/native-sources-win

# 源码不完整就直接失败（发布门禁用；Windows 目前会失败并打印缺口）
packaging/native-sources/collect.sh ... --require-proven
```

参数：

| 参数 | 说明 |
| --- | --- |
| `--lock` | 默认 `packaging/native-sources/sources.lock` |
| `--platform windows\|macos\|all` | 归档哪些平台；`all` 会按锁文件顺序处理 |
| `--out` | 必须不存在或为空；归档以目录为单位**原子**出现，失败不留半个 |
| `--work` | **父目录**，不是工作目录；工具只在其中 `mktemp -d native-sources-work.XXXXXX` |
| `--volume-size` | 分卷阈值（`1900M` / `48M` / 字节）；每卷不超过该值 |
| `--version` | 默认读 `Cargo.toml` 的 workspace 版本；拼进归档名 |
| `--commit` | 默认 `HEAD`，必须是完整 40 位；写进 `PROVENANCE.json` |
| `--jobs` | 并发下载数，包装脚本固定 3 |
| `--offline` | 只允许 `file://`（测试用）；遇到 https 直接失败 |
| `--require-proven` | 任一平台 `source_complete=false` 就失败，不产出归档 |
| `--keep-work` | 保留私有 work 目录便于排查；默认删除 |
| `--allow-dirty` | 仅本地/测试：允许未提交的跟踪文件改动 |

退出码：`0` 表示归档已完整出现并通过**同一 run** 的 `verify.sh`；非 `0` 表示
缺少任何一项（二进制/源码/补丁/许可证/记录 hash 不符、记录与锁不一致、派生版本
不匹配、分卷校验失败等）。

### 产物布局

```
nova-native-sources-<ver>[-<platform>].tar.zst.part-000 …   分卷（≤ --volume-size）
WHOLE.sha256                                                重组后整包的 sha256
SHA256SUMS                                                  每一卷的 sha256
PACK-INFO.json                                              卷数/大小/整包 hash/时间
verify.sh                                                   分卷→整包→逐文件校验
```

解包后的归档内部：

```
<base>/README.txt                    接收者说明（含缺口与替代）
<base>/PROVENANCE.json               逐项证据等级、未证明项、可行替代
<base>/SOURCE-MANIFEST.tsv           归档内逐文件 sha256（sha256sum -c 格式）
<base>/<platform>/binaries/          本次随包分发的精确二进制（原样）
<base>/<platform>/evidence/          上游 checksums / release JSON / attestation / tag ref
<base>/<platform>/build-record/      构建记录 tarball + 解包树（只归档，不执行）
<base>/<platform>/sources/<comp>/    每个组件的原始源码 tarball（上游字节，不重打包）
<base>/<platform>/patches/           构建实际使用的补丁原文
<base>/<platform>/licenses/<comp>/   从上述源码 tarball 顶层提取的许可证正文
<base>/<platform>/SOURCES.tsv        组件→版本/提交/tarball hash/角色/来源
<base>/<platform>/LICENSES.tsv       每个许可证正文的 sha256 与源码内路径
<base>/<platform>/BINARY-ASSETS.tsv  二进制 hash 与上游 checksums 复核
```

`verify.sh` 先逐卷 `sha256sum -c SHA256SUMS`，再按文件名顺序 `cat` 重组比对
`WHOLE.sha256`，最后解包到临时目录执行 `sha256sum -c SOURCE-MANIFEST.tsv`。
缺卷、截断、改一个字节都会非 0。

## 2. 锁文件（唯一事实来源）

`packaging/native-sources/sources.lock` 是 TOML，每个平台包含：

- `binary` / `assets`：**精确二进制**的 URL、字节数、sha256；
- `published_checksums`：上游同一发布自己发布的 `sha256.txt` / `checksums.txt`，
  连这个文件本身的 sha256 也锁；
- `attestation`：GitHub build provenance 的查询 URL、subject 名/digest、workflow
  path/ref、builder commit；
- `build_record`：构建脚本仓库的**完整 40 位提交**、codeload tarball 的 sha256、
  必须存在的文件、构建记录里 `packages.lock.nix` 的路径；
- `components[]`：每个源码的版本/提交/URL/sha256/角色（`distributed`、
  `distributed-static`、`build-input`、`patch`）、是否必须有许可证、来源级别；
  对 GitHub/GitLab 按需生成的 `archive/<rev>.tar.gz` 还锁一个 `content_sha256`
  ——见下文「字节 hash 与内容摘要」；
- `patches[]`：补丁原文 URL + sha256；
- `derived[]`：从源码文件推导出的版本串 + 在哪个二进制成员里用什么正则核对；
- `binary_checks[]`：必须在二进制里出现的编译配置串；
- `gaps[]`：**已知无法证明**的成分、原因、可行替代（不是法律结论）。

校验规则（`collect.py`）：

1. `sha256`/`content_sha256` 必须是 64 位小写十六进制；每个组件至少要有一个；
   `commit` 必须是完整 40 位——**12 位短 SHA 会被直接拒绝**
   （`tests/short_commit_rejected.sh`）。
2. 每个平台必须有 `build_record`；没有构建脚本/构建记录不能归档。
3. 每个 `component` 必须显式写 `license_required`；`true` 时源码 tarball 顶层必须
   找到至少一份许可证正文，否则失败（不接受只写 SPDX 标识或 URL）。

## 3. 同一 run 的校验链

每次 `collect` 都重新下载并重算，不复用上一次的结论：

1. **二进制**：下载 → 校验字节数与锁文件 sha256；
2. **上游 checksums**：下载 `sha256.txt`/`checksums.txt` → 校验该文件自身 sha256 →
   逐行解析 → 每个二进制的 sha256 必须与锁文件**和**上游文件都相等；
3. **release 元数据**：GitHub Releases API 的 `digest` 必须等于锁文件；body 里
   必须出现锁定的 mpv 完整提交（Windows）或构建提交与版本（macOS）；
4. **attestation（Windows）**：解析 DSSE payload，核对 subject name/digest、
   workflow path/ref、`resolvedDependencies[].gitCommit`；bundle 原样归档。签名验证
   不在本工具内执行，发布门禁用
   `gh attestation verify <asset> -R zhongfly/mpv-winbuild`；
5. **短提交解析（Windows）**：release 资产名里的 FFmpeg 短提交 `f45a79f62` 通过
   GitHub API 解析成完整 SHA 并核对；
6. **构建记录**：下载 → sha256 → 解包 → 必须文件存在；
   - macOS：重新解析 `darwin/packages.lock.nix`，与锁文件逐项比对
     version/url/sha256；从 `mk-out-archive` 做**可达性分析**，构建未引用的条目
     （如仍留在 lock 里的 mbedtls）不要求归档，引用了而锁文件缺的则失败；
     构建脚本引用的 patch 集合必须与 `patches[]` **完全相等**，且记录里的补丁
     sha256 与锁文件一致；
   - Windows：检查 workflow 是否把 `mpv-winbuild-cmake` 固定到提交；未固定的
     事实会写成 gap；
7. **源码**：每个 tarball 下载 → 字节 sha256；若锁文件有 `content_sha256`，
   再按「相对路径 + 类型 + 可执行位 + 文件内容/symlink 目标」算规范化内容摘要，
   字节 hash 变了而内容摘要一致时接受（记录实际字节 hash，证据级别降为
   `VERIFIED_CONTENT_HASH`），内容摘要不符则失败；打开归档读取版本文件
   （`MPV_VERSION`、`libavformat/version*.h`、`RELEASE`）→ 推导期望版本串；
8. **二进制内证**：在真实 DLL/framework 里用正则找该版本串（例如
   `libavformat 63.21.100`），并检查 `-Dgpl=false`、
   `--disable-gpl --disable-nonfree --enable-version3` 等配置串；
9. **许可证**：从源码归档顶层按 `LICENSE* / COPYING* / Copyright* / NOTICE*`
   提取正文，写 `licenses/` 并记录 sha256；零个即失败；
10. **打包**：生成逐文件 manifest → tar（排序、mtime=0、uid/gid=0）→ zstd -T3 →
     split → 逐卷 hash + 整包 hash → 生成 `verify.sh` → **立即在本机跑一遍
    `verify.sh`** → 原子 rename 到 `--out`。

### 证据等级（`PROVENANCE.json`）

| 等级 | 含义 |
| --- | --- |
| `VERIFIED_HASH` | 本次运行下载的字节与锁文件 sha256 相同 |
| `VERIFIED_CONTENT_HASH` | 上游生成归档的字节变了，但规范化内容摘要与 `content_sha256` 一致（`SOURCES.tsv` 同时记 `bytes_sha256`） |
| `VERIFIED_PUBLISHED_CHECKSUM` | 与上游同一发布自己发布的 checksums 逐项一致 |
| `VERIFIED_BUILD_RECORD` | 源码/补丁的 version/url/sha256 与构建记录里的 lock 完全一致，且通过可达性对账 |
| `ATTESTED_SIGNED_PROVENANCE` | GitHub attestation 把二进制 digest 绑定到 workflow 与构建提交（bundle 已归档，签名需外部验证） |
| `ATTESTED_RELEASE_METADATA` | release API/body/tag 与锁文件的提交、版本、digest 一致（未签名） |
| `VERIFIED_SOURCE_DERIVATION` | 二进制内嵌的版本串由锁定的源码推导并一致 |
| `OBSERVED_BINARY` | 仅字符串观察（如 FFmpeg 的 configure 串） |
| `UNPROVEN` | 只写在 `gaps[]` 里，不能当完成 |

## 4. Windows：具体缺什么，为什么是硬阻塞

已核验的事实（2026-12-02）：

- 二进制：`mpv-dev-x86_64-20261201-git-6a98198312.7z`，33 230 715 字节，
  sha256 `2d34512097c473685d5fc7d0188a1eaaffbef27a33320bf2b59d64e75dba6152`；
  `libmpv-2.dll` 解包后 123 847 168 字节。
- Release body 给出 mpv 完整提交
  `6a981983120a7008d206bfd754837749ab8ea128`；同一次 release 的
  `ffmpeg-x86_64-git-f45a79f62.7z` 资产名给出 FFmpeg 短提交，解析为
  `f45a79f62997ee2ee23611a121ec67325e8a7395`。
- GitHub attestation 覆盖 **18 个资产**，subject digest 与上述 DLL 包一致；
  workflow `.github/workflows/mpv.yml`（`refs/heads/main`），builder commit
  `afac330aa7ef39b43defd36bf288e8d4b90873b4`。
- `libmpv-2.dll` 内嵌 `libavformat 63.21.100`，与 FFmpeg
  `f45a79f6…` 的 `libavformat/version*.h` 完全一致——这是内容级对账，不是
  逐字节可复现构建。

**缺什么：**

1. **mpv-winbuild-cmake 的提交没有记录**。workflow 用
   `actions/checkout` 拉 `shinchiro/mpv-winbuild-cmake` 的默认分支，没有
   `ref`/pin；release body 与 attestation 只记录 `zhongfly/mpv-winbuild` 的
   `afac330…`。workflow 的 summary 里其实打印了该仓库的 local/remote 提交，
   但 summary 不随 release 保存。于是无法知道这次构建用了哪一套 package 定义、
   哪些 patch、哪个工具链。
2. **静态链接的其余依赖没有版本/SHA/源码**。mpv 的 configure 串证明这些
   feature 被编进了 DLL：`-Dlibarchive=enabled -Dlibbluray=enabled
   -Ddvdnav=enabled -Duchardet=enabled -Drubberband=enabled -Dlcms2=enabled
   -Dopenal=enabled -Dspirv-cross=enabled -Dvulkan=enabled -Dvapoursynth=enabled
   -Dsubrandr=enabled -Dsixel=enabled -Dgl=enabled -Degl-angle=enabled
   -Dlibcurl=enabled -Dlua=enabled -Djavascript=enabled`。对应至少 dav1d、
   libass、libplacebo、harfbuzz、freetype、fribidi、libpng、libxml2、libcurl、
   libarchive、libbluray、libdvdnav、uchardet、lcms2、rubberband、openal、
   spirv-cross、vulkan-loader、vapoursynth、shaderc、luajit、mujs、ANGLE 等。
   这些既没有锁定的 commit，也没有源码 tarball。
3. **没有该次构建的 build log / SBOM**。workflow 会生成 `logs.7z` artifact
   （含 `ffbuild/config.log`），但 artifact 需要认证、且上游只保留 30 天；
   本次发布已经无法从公开渠道取得。
4. **不是逐字节可复现构建**。即使拿到上述记录，也只能做到「记录级对应」，
   不能证明二进制由该源码逐字节重建。

因此本工具只归档 mpv 与 FFmpeg 两份源（并给出各自的许可证正文），在
`PROVENANCE.json` 里明确 `source_complete=false`。**不能用这份归档宣称
Windows 二进制已满足 GPL/LGPL 的完整对应源码义务。**

**可行替代（按代价从低到高）：**

1. 请上游把该 run 的 `mpv-winbuild-cmake` 提交、各 package 提交、`logs.7z` /
   packages version 表随 release 发布（workflow 已经生成，只需保存/附上）；
   拿到后按本锁文件同样格式逐项补 pin，`--require-proven` 即可作为门禁。
2. 我方 fork 一份固定版：把 `mpv-winbuild-cmake` 固定到 40 位提交，把每个
   package 的 git commit/补丁固定，用同一 workflow 自建 libmpv，发布时同时产出
   SBOM 与 source bundle。这是最干净的长期方案。
3. 换供应商：选能提供逐库 SBOM、源码包、构建日志与商业支持的 libmpv 构建。
4. 若只发布 LGPL 变体（`mpv-dev-lgpl-*`）并动态链接 libmpv，仍需 libmpv 自身与
   允许的 LGPL 依赖源码；不能因此跳过对应源码归档。**是否满足 LGPL 由律师判断，
   本工具不做结论。**

### 4.1 后续取证：MSYS2 UCRT64 候选（见 `packaging/native-sources/windows-provider/`）

2026-12-03 追加调查，结论仍是缺口未解除，但把「不可枚举」缩小成「可枚举 + 明确缺口」：

- **run 的 logs.7z 实际可以取得**：`64_logs` artifact 343 091 B（需已登录 `gh`，
  直接 curl 是 401），sha256 `788742d9…2d89`；内层 `logs.7z` 342 858 B，
  sha256 `65e2af94…cca59`。解出 1260 文件 / 447 非空。
- **但 logs 不含静态组件的 commit**：`*-check-git-out.log` 全空；
  `download-out.log` 多为“Avoiding repeated git clone, stamp file is up to date”
  （build64 缓存复用了 2026-11-27 的 checkout）。因此第 4 节「缺什么」第 1 条
  可进一步精确为：构建脚本提交能从 run 日志事后读出
  `shinchiro/mpv-winbuild-cmake@7e36e1eab5094a642c5a3c1771551f06b5ec3224`，
  但 95 个 git package 里 92 个只写 `master`/`main`/`dev`，日志没有这些 clone 的
  rev，仍无法逐库定位源码。
- **候选替代**：MSYS2 UCRT64 的 `mingw-w64-ucrt-x86_64-mpv 0.42.0-2` 有分离签名
  （`msys2-keyring` 可验证）、`libmpv-2.dll`、GNU import library、头文件；从 DLL
  导入表推出 112 包 / 140 个非系统 DLL（约 188 MiB），已用 Wine 跑通
  `mpv.exe --version`（mpv v0.42.0 / FFmpeg 9.0.2 / libplacebo v7.387.0）。每个包
  用 `.BUILDINFO.pkgbuild_sha256sum` 反查到 40 位 recipe 提交，并解析 PKGBUILD
  `source` 数组得到 374 个 source ref（URL + 声明 sha256）。
- **仍未解决**：构建时依赖（ffmpeg 9.0.2）已从仓库淘汰，实际闭包用 9.1；
  source ref 已全部展开（374 个）；全量 `--sources` 首轮 336 条成功、6 条失败
  （GCC 快照已轮转，改用同字节发行版后单独重跑通过；剩余 3 条 SourceForge/
  ffmpeg.org VCS 无 archive API），修正后未重跑全量；
  `libmpv.dll.a` 不是 MSVC `.lib`；只有 Wine CLI 冒烟，没有真实 Windows
  渲染/硬解/播放测试。候选状态是 `CANDIDATE_NOT_ACCEPTED`，
  `fetch.py` 默认写 `release_blocking=true` 并返回 1。

详细证据、锁文件、消费接口与缺口清单见
[`../packaging/native-sources/windows-provider/README.md`](../packaging/native-sources/windows-provider/README.md)。

## 5. macOS：可以完整归档的部分

已核验的事实（2026-12-02）：

- 二进制：15 个 `macos-universal-video-default` xcframework zip（含 Mpv、Avcodec、
  Avfilter、Avformat、Avutil、Dav1d、Freetype、Fribidi、Harfbuzz、Png16、
  Swresample、Swscale、Xml2、Ass、Uchardet），`checksums.txt`
  sha256 `de7dd0203c3ab19d15cd16233150caa603fe5286c312200a6f532779b572838e`；
  每个 zip 的 sha256 与 release API digest、上游 checksums 三方一致。
- 构建记录：`labyrinth-apps/libmpv-builds` 提交
  `3fd303172fd55a874232dd9bf4ff992f21afad51`（release tag 也指向该提交），
  codeload tarball sha256
  `7f1070507c95595b2d8023b6fbe50df8558c65311563a06c05c83b9dba3d6348`。
- `darwin/packages.lock.nix` 的 15 个可达条目（mpv 0.42.0、FFmpeg 9.1、
  dav1d 1.5.5、freetype 2.14.3、fribidi 1.0.18、harfbuzz 14.6.0、libass 0.17.5、
  libplacebo 7.387.0、libpng 1.6.59、libpng patch 1.6.59-1、libxml2 2.15.4、
  uchardet 0.0.8、glad/fast_float/Vulkan-Headers 子模块提交）全部按
  version/url/sha256 与锁文件一致；源码 tarball 已逐个下载重算。
- 8 个补丁（FFmpeg 2 个、mpv 5 个、libtool 1 个）原文与 sha256 一致，且构建脚本
  引用的集合与锁文件完全相等。
- `Mpv.framework` 二进制里有 `0.42.0` 与 `-Dgpl=false`；`Avcodec.framework` 的
  configure 串含 `--disable-gpl --disable-nonfree --enable-version3`，并启用
  `--enable-libxml2 --enable-libdav1d --enable-videotoolbox`。这独立佐证了
  「video-default 是 LGPL-only」的**配置层事实**，但**不是**对上游法律结论的背书。
- Nix 工具链（Xcode、nixpkgs）不随产物分发，不归档；Apple SDK/系统框架不可
  再分发，也不在归档里。

注意：macOS release **没有** GitHub attestation（API 404）；这里依赖的是
release body/tag + 构建记录 + 逐项 hash，属于 `ATTESTED_RELEASE_METADATA`，
比签名 attestation 弱。正式发布仍要求所有者做许可证审核。

## 6. 测试（离线红/绿）

```bash
for t in packaging/native-sources/tests/*.sh; do
  [ "$(basename "$t")" = common.sh ] || bash "$t"
done
```

`tests/make_fixture.py` 生成**假**二进制/源码/构建记录（版本号故意不真实），
每个用例先让正确 fixture 通过（绿），再注入一个缺陷让它失败（红）：

| 用例 | 证明 |
| --- | --- |
| `hash_fail_closed.sh` | 二进制、上游 checksums、源码 tarball 任一 hash 不符 → 失败且不产出 `--out` |
| `missing_license.sh` | 源码里没有许可证正文 → 失败（不接受 SPDX/URL） |
| `short_commit_rejected.sh` | 12 位短 SHA 作为源码定位符 → 失败 |
| `windows_provenance_gap.sh` | 源码不完整时归档照实标 `release_blocking`；`--require-proven` 拒绝产出 |
| `mac_reconcile.sh` | 构建记录版本/URL/hash、补丁集合逐项对账；不可达 lock 条目不误收 |
| `binary_marker_mismatch.sh` | 二进制内嵌版本与锁定源码推导值不一致 → 失败 |
| `content_digest.sh` | 同一源码重新打包（字节变、内容不变）→ 绿并记 `VERIFIED_CONTENT_HASH`；`content_sha256` 不符 → 红 |
| `split_verify_tamper.sh` | 分卷/整包/逐文件校验：正常绿；截断、缺卷、改字节全红 |
| `work_out_scope.sh` | `--work`/`--out` 父目录 sentinel 不被删；失败不留下 out/work；非空 `--out` 拒绝 |

测试只使用 `file://` 与 `7z`/`tar`/`zstd`，不访问网络、不执行上游脚本、不读凭据。

## 7. 发布集成（最小接口）

发布工作流在**构建出最终 Windows/macOS 产物之后**增加一个 job：

```bash
packaging/native-sources/collect.sh \
  --lock packaging/native-sources/sources.lock \
  --platform all \
  --out dist/native-sources \
  --volume-size 1900M \
  --commit "$GITHUB_SHA"
```

必须做的最小动作：

1. **同一二进制**：打包脚本（`packaging/windows/pins.lock`、
   `packaging/macos/pins.lock`）下载的资产 sha256 必须与
   `sources.lock` 的 `binary/assets` 一致。发布前用
   `sha256sum` 对一次；不一致就先 re-pin，不能归档 A 却发布 B。
2. 上传 `dist/native-sources/*` 作为 Release 附件；
3. 在 Release notes / `docs/release-checklist.md` 记录
   `PACK-INFO.json` 的整包 sha256、每卷 sha256、`PROVENANCE.json` 的
   `source_complete`/`release_blocking`，以及核验日期与执行人；
4. Windows 发布门禁：先跑 `--require-proven`。它现在会失败并列出缺口——这是
   **预期行为**。未解除前不能把归档标成「完整对应源码」；若所有者决定带披露
   发布，必须在 Release notes 明文写出缺哪些源码、获取方式与替代方案。
5. Windows attestation 签名验证（需要已登录的 `gh`，本工具不代替）：
   `gh attestation verify <asset>.7z -R zhongfly/mpv-winbuild`；
6. 归档不放进 git；`dist/` 已被忽略。
7. （可选，候选）Windows 若改用 MSYS2 UCRT64，先跑
   `packaging/native-sources/windows-provider/fetch.py --sources --out <release>/native-sources/windows`，
   检查 `PROVENANCE.json.overall.release_blocking`。当前该值必然为 `true`
   （候选未接受 + 源码缺口），不能代替第 4 步的 `--require-proven` 门禁。

## 8. 维护：换二进制 = 人工复核

1. 从 `packaging/{windows,macos}/pins.lock` 取新的资产名/sha256；
2. 用 `sha256sum`、Releases API `digest`、上游 `sha256.txt`/`checksums.txt`
   三方核对；
3. 更新 `sources.lock` 的 `binary/assets`、`published_checksums`、`release_tag`；
   macOS 还要更新 `build_record.commit`/`sha256`、`components`、`patches`，
   并先验证新 `packages.lock.nix` 的每个条目；
4. Windows 的 mpv/FFmpeg 提交从 release body 与资产名解析，必须写完整 40 位；
5. 先 `--require-proven` 跑一遍（预期 Windows 失败），再归档；
6. 把新的整包/分卷 hash 与缺口写进发布记录。

上游保留策略：Windows release 只保留 30 天，过期会 404；macOS 的 tag/记录理论上
长期存在。每次发布都应重新跑本工具，不能复用上一次的归档结论。

## 9. 已知限制

- **不是法律意见**：`licenses/` 是许可证正文与来源的实物归档；是否满足 GPL/LGPL、
  是否需要 written offer、静态链接的边界，必须由所有者/律师判断。
- **Windows 不是完整对应源码**（见 §4），且本工具不伪造完整性。
- **不是逐字节可复现构建**：只做到记录级 + 二进制内嵌版本/配置串级对账。
- **不验证 attestation 签名**：bundle 只归档；发布门禁要另跑 `gh attestation verify`。
- **不归档工具链**：Nix/Xcode/MSVC/rustc 不随产物分发；Rust 工具链另见
  [`release-sources.md`](release-sources.md)。
- **需要 `7z`**：检查 Windows DLL 时需要解包 7z；没有则失败而不是跳过。
- **网络**：默认需要访问 GitHub / 上游下载站；`--offline` 仅用于测试 fixture。
- **字节 hash 与内容摘要**：GitHub/GitLab 的 `archive/<rev>.tar.gz` 是按需生成的，
  同一提交的字节 sha256 可能因压缩实现/缓存后端变化（本任务实测遇到过一次，
  重试即恢复）。因此这些组件的对应关系以 `content_sha256` 为准，`sha256` 只记录
  首次核验到的字节；稳定发布资产（ffmpeg.org、GNOME、SourceForge、GitHub
  release 附件）仍以字节 sha256 为准。`SOURCES.tsv` 同时记录
  `sha256`/`content_sha256`/`bytes_sha256`，归档里保存的是本次实际下载的字节。
  维护者可用 `collect.py digest <archive>` 打印两个摘要。这不是「放宽校验」：
  内容摘要不符仍然 fail closed。
- **分卷大小**：`--volume-size` 是上限；实际卷可能更小，卷内文件不会再切分。
- **macOS 未使用 Apple 公证/attestation**：tag 与 release body 是未签名元数据。

## 10. 与 Linux AppImage 工具的关系

| | Linux AppImage | Windows / macOS 原生 |
| --- | --- | --- |
| 工具 | `packaging/source/collect.sh` | `packaging/native-sources/collect.sh` |
| 来源 | dpkg 源码包 + Cargo.lock/vendor + 工具 pin | 第三方 CI 二进制 + 构建记录 lock + 上游 tarball |
| 传递依赖 | `.dsc`/patches/copyright | `packages.lock.nix`/build 脚本/二进制 configure 串 |
| 覆盖 | AppImage 内每个捆绑库 | Windows 未完整；macOS 15 个可达源 |
| 文档 | [`release-sources.md`](release-sources.md) | 本页 |

两者共用同一套原则：只使用可核对来源、同一次运行重算 hash、fail closed、分卷 +
逐文件 manifest + 生成 `verify.sh`、不把「上游 URL」当许可证/源码。

## 11. 本轮实测记录（2026-12-02）

工具/锁文件所在提交：`ec968b97026c1f15698b3d0b5c30d2c062348c26`
（本记录是随后补的文档提交，不改变工具与锁文件）。

```bash
packaging/native-sources/collect.sh \
  --lock packaging/native-sources/sources.lock \
  --platform all --out dist/native-sources --volume-size 48M --commit HEAD
# 用 48M 是为了真实走一遍分卷；正式发布可用默认 1900M。
```

结果（`dist/native-sources/`，已被 `.gitignore` 忽略，不随仓库提交）：

| 项 | 值 |
| --- | --- |
| 锁文件 sha256 | `d830dbe94da5d6661a06ea43a4c0897905aed87fba36fcf2c0f094aebb2967b3` |
| 整包 | `nova-native-sources-0.1.0.tar.zst`，130 532 724 字节 |
| 整包 sha256 | `c8bc36f6e6653380c7565b2453deeee4c43f7509d863378b6a1ccc51c8d9ec51` |
| part-000 | 50 331 648 字节，`fc8cfbc585270cdc1fdf63c89c98f25b1dff6988077c0c54f2db6adfdcf92d33` |
| part-001 | 50 331 648 字节，`4fc82693435d20fbe76d7d238bffcd6aec9efef40d91bb4c3ead43647ce9c44a` |
| part-002 | 29 869 428 字节，`3d8a25def8ee0f5b1d05f357ada9a20ff352a658c761571038cf3a49fac72154` |
| 校验 | 打包后自动跑 `verify.sh` 通过；事后重跑 `bash dist/native-sources/verify.sh` 再次通过 |
| 解包后 | `SOURCE-MANIFEST.tsv` 445 个文件 |

平台结论（来自当次 `PROVENANCE.json`）：

- macOS：`status=COMPLETE`、`source_complete=true`、15 个组件、8 个补丁、
  24 份许可证正文；二进制内证：`libavformat`/`MPV_VERSION` 派生值匹配，
  `-Dgpl=false` 与 `--disable-gpl --disable-nonfree --enable-version3` 命中。
- Windows：`status=INCOMPLETE`、`source_complete=false`、
  `release_blocking=true`，缺口 `unpinned-mpv-winbuild-cmake` 与
  `unarchived-static-dependencies`；只归档 mpv、FFmpeg 与 8 份许可证正文。
  `--require-proven` 在本次锁文件上按预期失败。

**这意味着什么**：macOS 的「源码 + 补丁 + 许可证」实物已经可以交付审核；
Windows 的归档是一份**带缺口的证据包**，不是完整对应源码，不能据此宣布 GPL
合规。签名 attestation 的验证与法律审核仍未执行。
