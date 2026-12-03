# 原生 libmpv 的对应源码与许可证归档（Windows / macOS）

本页是 `packaging/native-sources/` 的接口文档。目标与 Linux AppImage 的
[`release-sources.md`](release-sources.md) 相同：接收者要能回答「这个 `libmpv-2.dll`
/ `Mpv.xcframework` 里的每一段代码对应哪份源码、从哪取得、怎么验证、许可证正文在哪」。
区别是这两个平台**没有发行版包管理器**：libmpv、FFmpeg、libass、libplacebo 等由第三方
CI 预编译，FFmpeg 等还是**静态链接**进 libmpv 的，所以必须从「精确二进制发行包 +
上游构建记录」反推，而不能只写一个短 SHA 和仓库首页。

> 当前结论（2026-12-03）：
> - **Windows：供应商换成 MSYS2 UCRT64，项目所有者已接受**（“接受 MSYS2 方案”）。
>   112 个分发包 / 140 个非系统 DLL / 374 个 source ref 全部锁定；342 个应归档的
>   source ref 已全量归档并核过 hash，`--require-proven` 在真实归档上通过。
> - **macOS：源码与许可证可以完整归档**（15 个 lock 条目 + 8 个补丁），与本次
>   Windows 改动无关，回归通过。
> - 两者都**不是**法律意见；正式发布仍需所有者/律师审核。
> - **已知偏差（已接受、non-blocking）**：mpv 构建时依赖 `ffmpeg 9.0.2`，随包闭包是
>   `9.1-1`；归档按“以实际分发的二进制为准提供源码”的口径，**不**声称逐字节可复现
>   构建。详见 §4.3。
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
<base>/<platform>/PACKAGES.tsv       供应商平台：实际分发的包/签名/DLL/许可证数
<base>/<platform>/provider/          供应商平台：fetch.py 的完整产物
  sources/<pkg>/                       url / recipe_file / git archive 的源码字节
  licenses/<pkg>/                      提取到的许可证正文
  packages/<pkg>.pkg.tar.zst           实际随包分发的二进制包（逐包对账用）
  runtime/ sdk/                        扁平 DLL 闭包与 libmpv.dll.a/头文件
  PROVENANCE.json                      facts、逐包证据、source_gaps
  SOURCES.tsv / LICENSES.tsv / PACKAGES.tsv
  SHA256SUMS / verify.sh / provider.lock.json   可在原地独立校验
```

`verify.sh` 先逐卷 `sha256sum -c SHA256SUMS`，再按文件名顺序 `cat` 重组比对
`WHOLE.sha256`，最后解包到临时目录执行 `sha256sum -c SOURCE-MANIFEST.tsv`。
缺卷、截断、改一个字节都会非 0。

## 2. 锁文件（唯一事实来源）

`packaging/native-sources/sources.lock` 是 TOML，每个平台包含：

- `provider` + `provider_sha256`（Windows）：供应商锁文件的仓库内路径与**逐字节**
  sha256；`collect.py` 先核这个 hash，再调用 `windows-provider/fetch.py`。声明了
  `provider` 的平台不许再写 `binary`/`assets`/`build_record`（两套事实会漂移），
  且必须显式 `allow_incomplete_source = false`；
- `binary` / `assets`：**精确二进制**的 URL、字节数、sha256（macOS 走这条）；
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
   必须出现锁定的构建提交与版本（macOS）；
4. **attestation**：解析 DSSE payload，核对 subject name/digest、workflow
   path/ref、`resolvedDependencies[].gitCommit`；bundle 原样归档。签名验证不在
   本工具内执行（Windows 当前走 MSYS2，没有 GitHub attestation）；
5. **短提交解析**：release 资产名里的短提交通过 API 解析成完整 SHA 并核对；
6. **构建记录**：下载 → sha256 → 解包 → 必须文件存在；
   - macOS：重新解析 `darwin/packages.lock.nix`，与锁文件逐项比对
     version/url/sha256；从 `mk-out-archive` 做**可达性分析**，构建未引用的条目
     （如仍留在 lock 里的 mbedtls）不要求归档，引用了而锁文件缺的则失败；
     构建脚本引用的 patch 集合必须与 `patches[]` **完全相等**，且记录里的补丁
     sha256 与锁文件一致；
   - Windows（供应商模式）：不在这里重做一套下载器。`collect.py` 核
     `provider_sha256` → 跑 `fetch.py --sources --require-sources` → 读它的
     `facts`/`source_gaps` 并映射成平台结论（见 §4.1）。`fetch.py` 内部再做：
     包 sha256 + 分离签名、DLL 闭包、逐 ref 取源与 hash（VCS 见 §4.2）；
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

## 4. Windows：MSYS2 UCRT64（2026-12-03 已接受）

Windows 的 libmpv 来自 MSYS2 UCRT64 的 `mingw-w64-ucrt-x86_64-mpv 0.42.0-2`。
`sources.lock` 的 `[platforms.windows]` 不再内联 zhongfly 的二进制/attestation，而是
引用供应商锁文件：

```toml
[platforms.windows]
provider = "packaging/native-sources/windows-provider/provider.lock.json"
provider_sha256 = "b4c4be9a…ad9a"   # 与文件逐字节绑定（换 lock 必须同时改这里）
allow_incomplete_source = false
```

`collect.py` 处理该平台时调用
`windows-provider/fetch.py --lock <provider.lock.json> --sources --require-sources`，
并把它的 `facts` 映射成平台的 `release_blocking`；`sources/`、`licenses/`、
`packages/`（实际分发的 `.pkg.tar.zst`，便于逐包对账）、`PROVENANCE.json`、
`SOURCES.tsv`、`LICENSES.tsv`、`PACKAGES.tsv`、`provider.lock.json` 与它自己的
`verify.sh`/`SHA256SUMS` 一起进 `<platform>/provider/`。

### 4.1 `release_blocking` 只由事实决定

`fetch.py` 不再硬编码候选状态，也不读任何“允许不完整”的开关。它把四个事实写进
`PROVENANCE.json.facts`，`overall.release_blocking = not all(facts.values())`：

| fact | 判定依据 |
| --- | --- |
| `candidate_accepted` | `provider.lock.json` 的 `candidate.status == "ACCEPTED"`（决定写进 lock） |
| `packages_signed` | 112 个包的分离签名逐个用 `msys2-keyring` 验证通过 |
| `closure_hashes` | 140 个非系统 DLL 的 sha256 与 lock 一致、PE 是 x86-64、导入闭包无未解析项 |
| `sources_archived` | 归档条数 == lock 里应归档的 source ref 数（342），且 `source_gaps` 为空 |

`--require-sources` 让任何未归档的 ref 变成硬失败（rc=2，不产出）；
`--require-proven` 让任一事实不成立时拒绝产出。`collect.sh --require-proven` 是发布门禁。

### 4.2 342 个 source ref 怎么取，VCS 怎么核

`provider.lock.json` 的 374 个 ref 里，32 个是 `signature`（makepkg 对签名文件记
`SKIP`，不收），其余 342 个是：219 个 `recipe_file`（PKGBUILD 旁的文件/补丁，
从该包的 recipe 40 位提交的 raw 地址取）、116 个 `url`、7 个 `vcs`。
每条都核 PKGBUILD 声明的 sha256；归档时写 `SOURCES.tsv`，每行带
`verification`（`VERIFIED_HASH` / `VERIFIED_COMMIT` / `VERIFIED_BYTES`）与说明。

7 个 VCS 源（libwinpthread→mingw-w64、libsoxr、x264、rtmpdump、vid.stab、
whisper.cpp、zvbi）没有 archive API 也没关系：按 pacman 6.x/7.x
`libmakepkg/source/git.sh:calc_checksum_git` 的做法取源——

```sh
git init --bare repo && git -C repo remote add origin <url>
git -C repo fetch --depth=1 origin <commit>            # 或 refs/tags/<tag>:refs/tags/<tag>
git -C repo -c core.abbrev=no archive --format tar <commit> | sha256sum
```

注意 **不加 `--prefix`**：makepkg 的 VCS 校验和就是对镜像库里这份无前缀 tar 求的
（源码读作 `git -c core.abbrev=no ... archive --format tar "$fragval" | sha256sum`）。
加前缀会立刻对不上声明值。归档里保存的就是这份 tar 的原始字节，所以：

- 6 个 ref 的 sha256 与 PKGBUILD 声明值**完全一致** → `VERIFIED_HASH`
  （mingw-w64 `adcf8329…`、x264 `e92edc35…`、rtmpdump `0cba5d49…`、
  vid.stab `fa083365…`、whisper.cpp `1f92bac3…`、zvbi `6bfa25de…`）；
- libsoxr 的 PKGBUILD 写的是 `sha256sums=('SKIP' …)` → `VERIFIED_COMMIT`
  （40 位 commit `945b592b…` 在上游解析，tar 的 sha256 仍锁进 lock）；
- 每个 VCS 行同时记录 40 位 `commit`、`tree` 与（tag 的）`tag_object`，
  可在不依赖 tarball 字节的情况下复核源码树身份。

tag 必须解析到 40 位 commit；解析结果与 lock 不一致、或 commit/tree 不是 40 位，
都是失败（`windows-provider/tests/vcs_commit_mismatch.sh`）。上游暂时不可用时
`git fetch` 会重试 3 次，最终仍失败 = `source_gaps` = blocking。

另外两类历史问题也已解决：GCC 快照目录 `gcc.gnu.org/…/16.2.0--/` 已被上游轮转
（404），lock 记 `original_ref` 并改用 `ftp.gnu.org` 上**同字节**的发行版
（声明 sha256 一致）；`gettext-1.0.tar.lz` 是 lzip，Python 的 `tarfile` 不支持，
归档时用 `lzip -dc` 转成 tar 再算内容摘要/提取许可证（CI 装 `lzip`）。

### 4.3 已接受的已知偏差与仍然存在的限制

**已接受（non-blocking，2026-12-03，项目所有者）**

| 偏差 | 事实 | 接受口径 |
| --- | --- | --- |
| 构建时依赖 ≠ 随包依赖 | `mpv` 的 `.BUILDINFO` 记录构建时依赖 `ffmpeg 9.0.2`；UCRT64 仓库现在只剩 `ffmpeg 9.1-1`，闭包按 9.1 运行（Wine 通过） | 接受「以实际分发的二进制为准提供源码」：源码逐包对到实际分发的字节。**不表示**逐字节可复现构建；9.0.2 的构建时源码未归档，也不声称本归档等于那次构建的完整输入。 |

记录位置：`provider.lock.json` 的 `candidate.known_deviations` →
`PROVENANCE.json.known_deviations` → `PROVENANCE.json.platforms.windows.accepted_deviations`
（`blocking: false`）。它不参与 `release_blocking`，但**不得删除或改写**。

**仍然是事实、但不算源码缺口的限制**（写在 `known_limitations`）：

- `libmpv.dll.a` 是 GNU import library，pack 工位若用 MSVC 需 `lib.exe`/`llvm-dlltool`；
- 运行时 112 包 / 140 DLL / 约 188 MiB，必须整包分发 `runtime/`；
- UCRT 要求 Windows 10+；
- 分离签名可密码学验证，但组织级 web-of-trust/keyring 分发链仍需安全团队确认；
- **只做了 Wine CLI 冒烟**（`wine mpv.exe --version`）；没有真实 Windows 上的
  libmpv 渲染、H.264/HEVC/AAC 播放、硬解验证。这条不会被写成“已通过播放验证”。

### 4.4 历史：为什么换掉 zhongfly/mpv-winbuild

原方案（GPL 静态构建）的证据链（2026-12-01 run，均为可复核事实）说明它**无法**
产出可逐库对账的源码归档：

| 事实 | 结果 |
| --- | --- |
| run | `zhongfly/mpv-winbuild` run 46641997545，`success`，head_sha `afac330a…3b4` |
| 二进制 | `mpv-dev-x86_64-20261201-git-6a98198312.7z`，33 230 715 B，sha256 `2d345120…6152` |
| logs | `64_logs` artifact 可取（需登录 gh）；内层 `logs.7z` 447 个非空文件 |
| 组件 commit | **拿不到**。`*-check-git-out.log` 全空，`download-out.log` 多为缓存复用提示 |
| recipe pin | 95 个 git package 里 92 个只写 `master`/`main`/`dev`，同一提交重跑会 clone 到不同源码 |
| SBOM | release 只有 7z + sha256.txt，没有 SBOM/spdx/cyclonedx |

于是 `sources.lock` 的 `allow_incomplete_source=true` 与 `--require-proven` 拒绝产出
是当时唯一诚实的做法。MSYS2 把“不可枚举”缩小成“可枚举 + 可核”：每个包有 recipe
提交、`.BUILDINFO.pkgbuild_sha256sum`、PKGBUILD `source` 数组与声明 sha256，以及
可密码学验证的分离签名。历史取证脚本没有提交（依赖 `gh` 登录与大下载），可复核
命令见 `windows-provider/README.md` §7。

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
# collect.py 侧（macOS 引擎 + Windows 供应商接入）
for t in packaging/native-sources/tests/*.sh; do
  [ "$(basename "$t")" = common.sh ] || bash "$t"
done

# windows-provider 侧（lock 不变量 + fetch.py 的事实判定）
bash packaging/native-sources/windows-provider/tests/run.sh
```

`tests/make_fixture.py` 生成**假**二进制/源码/构建记录（版本号故意不真实），
`tests/provider_fixture.py` 生成离线 provider（假 `.pkg.tar.zst` + 真 gpg 签名 +
本地 git 仓库 + 只含该公钥的 keyring 包）。每个用例先让正确 fixture 通过（绿），
再注入一个缺陷让它失败（红）：

| 用例 | 证明 |
| --- | --- |
| `hash_fail_closed.sh` | 二进制、上游 checksums、源码 tarball 任一 hash 不符 → 失败且不产出 `--out`；Windows provider 的包 hash / 未归档 source 同样 fail closed |
| `missing_license.sh` | 源码里没有许可证正文 → 失败（不接受 SPDX/URL） |
| `short_commit_rejected.sh` | 12 位短 SHA 作为源码定位符 → 失败 |
| `mac_reconcile.sh` | 构建记录版本/URL/hash、补丁集合逐项对账；不可达 lock 条目不误收 |
| `binary_marker_mismatch.sh` | 二进制内嵌版本与锁定源码推导值不一致 → 失败 |
| `content_digest.sh` | 同一源码重新打包（字节变、内容不变）→ 绿并记 `VERIFIED_CONTENT_HASH`；`content_sha256` 不符 → 红 |
| `split_verify_tamper.sh` | 分卷/整包/逐文件校验：正常绿；截断、缺卷、改字节全红 |
| `work_out_scope.sh` | `--work`/`--out` 父目录 sentinel 不被删；失败不留下 out/work；非空 `--out` 拒绝 |
| `windows_provider_complete.sh` | 已接受的 provider 上 `--require-proven` **真的通过**；归档含 sources/licenses/packages/逐项表/provider verify.sh；已知偏差单列不进 gaps |
| `windows_provider_blocking.sh` | source 未归档 / 候选不是 ACCEPTED → `--require-proven` 拒绝产出 |
| `accepted_complete.sh`（provider） | facts 全 true、`release_blocking=false`、rc=0、VCS 行有 40 位 commit/tree |
| `source_unarchived.sh`（provider） | 任一 source ref 未归档 → `release_blocking=true`、`--require-proven`/`--require-sources` 不产出 |
| `vcs_commit_mismatch.sh`（provider） | tag 解析出的 commit 与 lock 不符 → 失败，不产出 |
| `status_not_accepted.sh`（provider） | lock 的 status 不是 ACCEPTED → blocking + 拒绝产出 |
| `signature_fail.sh`（provider） | 包签名失败 → `packages_signed=false` → blocking + 拒绝产出 |
| `lock_invariants.py`（provider） | schema=3、status=ACCEPTED、decision/known_deviations 齐全、7 个 VCS 有 commit/tree/archive sha/verification |

测试只使用 `file://`、本地 git 与 `tar`/`zstd`/`gpg`/`objdump`，不访问网络、
不执行上游脚本、不读真实凭据。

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

1. **同一二进制**：Windows 的 `packaging/windows/**` 必须按
   `provider.lock.json` 的闭包平铺 **140 个 DLL**（112 个包）；包 sha256 与
   `provider.lock.json` 一致。macOS 的 `packaging/macos/pins.lock` 资产 sha256 必须与
   `sources.lock` 的 `assets` 一致。发布前对一次；不一致就先 re-pin，不能归档 A
   却发布 B。
2. 上传 `dist/native-sources/*` 作为 Release 附件；
3. 在 Release notes / `docs/release-checklist.md` 记录
   `PACK-INFO.json` 的整包 sha256、每卷 sha256、`PROVENANCE.json` 的
   `overall.release_blocking`、Windows 的 `provider.facts` 与
   `accepted_deviations`，以及核验日期与执行人；
4. Windows 发布门禁：`--require-proven` 必须在 facts 全 true 时**通过**；任一事实
   不成立就真实失败、不产出。**不得**用开关、白名单或补数据绕过。已知偏差
   （构建时 ffmpeg 9.0.2 / 随包 9.1）随归档与 Release notes 一起如实披露，
   **不得**写成“完整复现构建”。
5. Windows 签名：分离签名已在 `fetch.py` 里用 `msys2-keyring` 逐个验证
   （`facts.packages_signed`）；组织级 keyring 信任链由安全团队确认，不由本工具放行。
6. 归档不放进 git；`dist/` 已被忽略。
7. 需要在离线环境复跑时：`fetch.py --packages-dir <缓存> --cache <缓存>` 复用
   已下载的包与 git 仓库，校验不变；`collect.py` 每次都会重算 provider lock 的
   sha256 并读同一份 `facts`。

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
- **Windows（MSYS2）是「以实际分发的二进制为准」的对应源码**：112 个包、342 个
  source ref 全部归档并核 hash；但构建时依赖（ffmpeg 9.0.2）已被仓库淘汰，归档的
  是随包 9.1-1 的源码（已接受的偏差，见 §4.3）。本工具不把它称作“完整构建输入”。
- **不是逐字节可复现构建**：只做到包/recipe/source ref/声明 sha256 与二进制内嵌
  版本/配置串级对账。
- **不验证 GitHub attestation 签名**：bundle 只归档（macOS 没有 attestation）。
  Windows 的 MSYS2 分离签名在 `fetch.py` 内验证（`facts.packages_signed`）。
- **不归档工具链**：Nix/Xcode/MSVC/gcc 不随产物分发；Rust 工具链另见
  [`release-sources.md`](release-sources.md)。
- **Windows 需要 `git`/`gpg`/`objdump`/`zstd`/`lzip`**：git 用于 VCS 源，gpg 验证
  分离签名，objdump 核 PE 导入闭包，zstd 读 `.pkg.tar.zst`/分卷，lzip 处理
  `gettext-*.tar.lz`。缺任何一个都失败而不是跳过。
- **Python ≥ 3.14（或等价的 zstd 支持）**：`fetch.py` 用 `tarfile` 直接读
  `.pkg.tar.zst`；发布 job 用 `actions/setup-python` 装 3.14，Ubuntu 自带的 3.12
  不支持。缺 zstd 支持时工具会报错而不是静默跳过包。
- **网络**：默认需要访问 GitHub / SourceForge / VideoLAN / ffmpeg.org / MSYS2；
  `--offline` 只用于 macOS 侧的 `file://` 测试 fixture，provider 侧测试用本地 git。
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

## 11. 本轮实测记录（2026-12-03：Windows=MSYS2 provider + macOS）

工具/锁文件提交：`6568f0da7083f953924d176dfaa598deb1bda958`。
本记录的数字全部来自**干净工作区**（没有 `--allow-dirty`）的一次
`--platform all --require-proven` 实跑；产物跑完即删，只有本节的数字留存。

```bash
packaging/native-sources/collect.sh \
  --lock packaging/native-sources/sources.lock \
  --platform all \
  --out dist/native-sources \
  --work <repo 外的临时父目录> \
  --volume-size 1900M \
  --require-proven \
  --commit HEAD
# 本机跑法：systemd-run --user --scope -p CPUQuota=200% -p MemoryMax=4G
#           -p MemorySwapMax=0；PYTHONDONTWRITEBYTECODE=1；下载与产物放固态盘目录
```

| 项 | 值 |
| --- | --- |
| `sources.lock` sha256 | `7db0e8a833883797f7dce9acff21a52b972c1b3f181fd0227323aa274098af54` |
| `provider.lock.json` sha256 | `b4c4be9ad738af281c6a3d6608d586e2f2f896c890a6d7a6c1fd297d9f14ad9a` |
| 整包 | `nova-native-sources-0.1.0.tar.zst`，1 020 972 664 字节（973.7 MiB），**1 卷**（1900M 上限） |
| 整包 sha256 | `29f8a795df1cc68dc160c0d32c500214cff4eab9fe2a671d448360c50d7627b3` |
| 归档条目 | **1229 个文件**（`SOURCE-MANIFEST.tsv` 1228 行 + manifest 本身） |
| 耗时 | **1105 秒（18 分 25 秒）**：112 个包 + 342 条 source ref + macOS 15 个源/8 个补丁 + 打包/分卷 |
| 校验 | 打包后自动跑 `verify.sh` 通过（分卷 → 整包 → 逐文件 sha256） |

解包后的体积（按目录）：

| 目录 | 大小 |
| --- | --- |
| `windows/provider/sources/` | 866 MiB（342 条 source ref 的实际字节） |
| `windows/provider/packages/` | 151 MiB（112 个实际分发的 `.pkg.tar.zst`） |
| `windows/provider/runtime/` | 188 MiB（140 个 DLL + `mpv.exe`） |
| `windows/provider/licenses/` | 2.9 MiB（275 份许可证正文） |
| `macos/` | 71 MiB（15 个源 + 8 个补丁 + 二进制资产 + 构建记录树） |

平台结论（来自当次 `PROVENANCE.json`）：

- **Windows（MSYS2 provider）**：`status=COMPLETE`、`release_blocking=false`、`gaps=[]`；
  `provider.status=ACCEPTED`，`provider.facts` 四项全 `true`
  （`candidate_accepted` / `packages_signed` / `closure_hashes` / `sources_archived`）；
  `source_refs = 342/342`，`VERIFIED_HASH=341`、`VERIFIED_COMMIT=1`（libsoxr，`SKIP`）；
  112 包 / 140 DLL / `runtime_bytes=192657249`；
  `accepted_deviations=[build-time-deps-not-shipped]`（构建时 ffmpeg 9.0.2 / 随包 9.1）。
- **macOS**：`status=COMPLETE`、`release_blocking=false`、`gaps=[]`；15 个源、8 个补丁、
  24 份许可证正文，派生版本串与配置串核对通过——与本次改动前一致，没有回归。

**这意味着什么**：Windows 的对应源码归档第一次在 `--require-proven` 下**真的通过**
（不是靠开关跳过），其事实是“实际分发的 112 个包 + 342 条 source ref 全部归档并核
hash”，**不是**“逐字节复现了 libmpv 的构建”。签名 attestation 的组织级信任、真实
Windows 上的渲染/硬解/播放验证仍未做（见 §4.3）。

## 12. 历史实测记录（2026-12-02，zhongfly 硬阻塞）

（历史记录：zhongfly 方案已从 `sources.lock` 移除，Windows 现在走 §4 的 MSYS2。
保留本节是为了说明当时的缺口与失败行为是真实的，不是事后编的。）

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
