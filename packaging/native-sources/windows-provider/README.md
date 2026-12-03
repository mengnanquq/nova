# Windows libmpv 供应商：MSYS2 UCRT64

状态：**ACCEPTED**。项目所有者于 **2026-12-03** 接受 MSYS2 方案（"接受 MSYS2 方案"），
取代 `zhongfly/mpv-winbuild`。决定、接受人与接受时已知的偏差都在
`provider.lock.json` 的 `candidate.decision` / `candidate.known_deviations` 里。

本目录是**消费接口 + 事实清单**：`fetch.py` 只读 `provider.lock.json`、下载/校验包、
按 makepkg 的算法取 source refs，并在 `PROVENANCE.json` 里写 `facts`。
`overall.release_blocking` **只由事实决定**：

| fact | 含义 |
| --- | --- |
| `candidate_accepted` | lock 的 `candidate.status == "ACCEPTED"`（决定写进 lock，不只写在文档里） |
| `packages_signed` | 112 个分发包的分离签名全部通过 |
| `closure_hashes` | 140 个非系统 DLL 的 sha256 与 lock 一致，PE 导入闭包完整 |
| `sources_archived` | 342 个 source ref 全部归档并核过 hash（数量必须等于 lock 里的应归档数） |

任何一项不成立 → `release_blocking=true`。`known_deviations`（例如构建时 ffmpeg 9.0.2 /
随包 9.1）是**所有者已接受的已知偏差**，写进 PROVENANCE 与文档，但**不参与**该判定，
也不会被当成缺口。

---

## 1. 为什么换供应商

原方案（`../sources.lock` 里的 `zhongfly/mpv-winbuild`）无法证明静态依赖的源码对应
关系。2026-12-01 的 run 证据链如下（均为可复核事实）：

| 事实 | 结果 |
| --- | --- |
| run | `zhongfly/mpv-winbuild` run **46641997545**，`Daily Build (clang)`，`success`，head_sha `afac330aa7ef39b43defd36bf288e8d4b90873b4` |
| 二进制 | `mpv-dev-x86_64-20261201-git-6a98198312.7z`，artifact id 15489695185，33 230 715 B，sha256 `2d345120…6152` |
| logs artifact | `64_logs`，id 15487968902，343 091 B；**下载需要已登录 gh（直接 curl 返回 401）** |
| logs.7z | 从 `64_logs` 解出 `logs.7z` 342 858 B，sha256 `65e2af94c0e57d6b073724d1a773a7bb3911d16fa462014174f53a38dc0cca59`；解出 1260 个文件 / 447 个非空 |
| 能否从 logs 取每个静态组件的 commit | **不能**。`*-check-git-out.log` 全部 0 字节；`download-out.log` 大多是 “Avoiding repeated git clone, stamp file is up to date”（build64 缓存从 run 46058676680 恢复）；没有任何组件的 git rev/commit |
| 构建脚本 | 从 run 日志的 `git log -1 --format=%H` 事后读出 `shinchiro/mpv-winbuild-cmake` 提交 `7e36e1eab5094a642c5a3c1771551f06b5ec3224`；tarball 可下载，sha256 `11aa6223…6061`，content_sha256 `a2bc603b…a5b3` |
| recipe 是否 pin 组件 | 95 个 git package 中只有 3 个固定 tag（glad `glad2`、libsdl2 `SDL2`、luajit `v2.1-agentzh`），**92 个只写 `master`/`main`/`dev`/默认 HEAD**；同一提交重跑会 clone 到不同源码 |
| SBOM | release 只有 7z + sha256.txt，没有 SBOM/spdx/cyclonedx |

结论：**logs.7z 确实能拿到，mpv 本体和构建脚本也能锁到 40 位提交；但 92 个静态
依赖的源码 commit 不在任何公开记录里**。因此 zhongfly 路径不能产出可逐库对账的
源码归档，维持 `../sources.lock` 的 `allow_incomplete_source = true` 和
`--require-proven` 拒绝产出是正确的。

## 2. 替代路径比较

| 维度 | zhongfly/mpv-winbuild（GPL 静态） | MSYS2 UCRT64（本候选） |
| --- | --- | --- |
| 二进制可运行 | 是，已验证的 7z | 是，`wine mpv.exe --version` exit 0 |
| 包/清单签名 | GitHub artifact attestation（18 subject，builder `afac330…`），签名验证留给发布门禁 | 每个 `.pkg.tar.zst` 有 detached OpenPGP 签名，可当场用 `msys2-keyring` 验证 |
| 构建脚本/recipe | 不 pin，92/95 浮动 | 每个包有 recipe 提交；用 `.BUILDINFO.pkgbuild_sha256sum` 反查 |
| 逐库源码 | 不可得（本轮已确认 logs 不含） | PKGBUILD `source` 数组给出 URL + 声明 sha256（已全展开，374 条） |
| 运行时形态 | 静态链进 `libmpv-2.dll`，单文件 | 动态链接，112 包 / 140 个非系统 DLL，约 188 MiB |
| 许可 | GPL build（`--enable-gpl`） | `mpv` 包依赖 `ffmpeg`（`GPL-3.0-or-later`），闭包含 x264/x265；仍需逐包履行义务 |
| 版本可复现 | 低（浮动依赖） | 中（包版本固定；但构建时依赖版本可能已从仓库淘汰，见缺口 4.1） |

选择 MSYS2 作为**候选**，不是因为它已经“解决”问题，而是因为它把不可核对项从
“92 个未知 commit”缩小到“可枚举的包 + recipe + 声明 hash”，并留下明确的缺口。

## 3. 锁定包里有什么

`provider.lock.json`（255 KB，只读、可审）记录：

- `forensics`：第 1 节的 run、logs、构建脚本、recipe 浮动统计、结论；
- `candidate`：mpv 包元数据、签名、recipe、UCRT64 索引、keyring、能力扫描；
- `closure.packages`：112 个实际分发的包，每个含
  - 包 URL / 文件名 / 版本 / 大小 / sha256；
  - 分离签名 URL + sha256 + 验证结果 + 签名者指纹；
  - `.PKGINFO` 的 `license`/`pkgdesc`/`builddate`；
  - `.BUILDINFO` 的 `pkgbuild_sha256sum` 与反查到的 40 位 recipe 提交；
  - PKGBUILD `source` 数组解析出的 374 个 ref（URL/声明 sha256/kind）；
- `closure.dlls`：140 个非系统 DLL → 提供它的包 + DLL sha256（扁平运行时）；
- `gaps`：本文件第 4 节逐条缺口。

关键 hash：

```
mpv-0.42.0-2-any.pkg.tar.zst   6dfc8a3c7d81218a225619466dc2d533747a10d3b940dbf31c7198a7a3584692
mpv-0.42.0-2-any.pkg.tar.zst.sig 42c88319d188a75cea3774348f1a0fd525375625a54f54c0d4b2c2e8ea6131c6
libmpv-2.dll                    d23909f9cde783edfabd630ee01ae711d4b96840d23f623b263ba6645bc15ac1
libmpv.dll.a                    147c27eea5b9a6b901d01f2eb39ad8c417f0e212a41d8c3f709c247dfbaaec0f
msys2-keyring-1~20260814-1      a9a02c41bc14eb0965fb23b7e7d43a1d0eb20d9e70cbfeb193fcbf68bb0dc5d0
mpv recipe                       6859e2b2f3fe4daba3f2913f22ce56d8cd300740
mpv PKGBUILD                     4cb0a83c1744cc75e405f8ff1dda5b5a0ed5a8061b13a0b1223aacb6e2545f38
ffmpeg recipe                    3c114bf3437f00d98c0dfd220bae42581539e64d
libplacebo recipe                d468dd4568d3c2e6f07deee83cfbffebe79ac033
```

`provider.lock.json` 自身的 sha256 由 `fetch.py` 写进 `PROVENANCE.json.lock_sha256`，
并复制进产物，便于事后审计。

## 4. 已知缺口（如实列出，不当作已解决）

1. **构建时依赖 ≠ 随包分发的依赖**
   `mpv` 的 `.BUILDINFO` 记录构建时 `ffmpeg 9.0.2`，但 UCRT64 仓库现在只剩
   `ffmpeg 9.1-1`；闭包按 9.1 运行（Wine 通过），源码只能对到实际分发的 9.1。
   随包二进制与源码的对应成立；“libmpv 构建那一刻用的源码”不成立。分发义务
   通常以随包二进制为准，但这是法律判断，**本工具不替律师下结论**。
2. **lock 不含源码字节**
   lock 只记录 URL/声明 sha256；`fetch.py --sources` 才真正下载。全量实测 723 MB
   （336 条），每个结果写 `SOURCES.tsv`，失败写 `PROVENANCE.json.source_gaps`，
   不会静默跳过。发布归档必须包含这 723 MB 源码树，不能只发 lock。
3. **source ref 展开：已解决（保留记录）**
   初次解析有 21 个 ref 残留 `${pkgver//./_}`、`$pkgver%.*` 等 shell 表达式；
   修正 PKGBUILD 解析器（处理 `//`/`%`/`:0:`、去注释）后，374 个 ref 全部展开成
   具体 URL。lock 的 `source-refs-unresolved` 缺口现在写明 0。
4. **全量源码：342/342（已解决；下面保留首轮记录）**
   `--sources` 全量跑过一次，336 条成功、6 条失败（3 条 GCC 快照 + 3 条 VCS），
   逐条核对 PKGBUILD 声明 sha256，产物 723 MB。
   - **GCC 快照已轮转**：`gcc.gnu.org/pub/gcc/snapshots/16.2.0--/` 已 404。声明
     sha256 `e6738e29…5c3e` 与 `ftp.gnu.org/gnu/gcc/gcc-16.2.0/gcc-16.2.0.tar.xz`
     **完全一致**，lock 记 `original_ref` 并改用同字节发行版；libgcc 单独重跑
     `--sources` 已通过（libgomp/libstdc++ 共用同一 URL）。
   - **7 个 VCS 源全部改为 `git archive` 取**（不再依赖 GitLab/GitHub archive API）：
     `git fetch --depth=1 <ref>` → `git -c core.abbrev=no archive --format tar <commit>`
     → sha256。这与 pacman 6.x/7.x `libmakepkg/source/git.sh:calc_checksum_git` 是
     同一字节流（镜像库、`--format tar`、**不加 `--prefix`**），因此 6 个与 PKGBUILD
     声明 sha256 完全一致（`VERIFIED_HASH`）；libsoxr 的 `sha256sums` 是 `SKIP`，
     记为 `VERIFIED_COMMIT`（40 位 commit 已在上游解析，归档字节仍锁 sha256）。
   - 修正后**已重跑全量**：342/342（见 `../tests` 与 `docs/native-sources.md` 的实测记录）。
5. **import library 是 GNU 格式**
   包内是 `libmpv.dll.a`，没有 MSVC `.lib`。pack 工位若用 MSVC，需要用
   `lib.exe`/`llvm-dlltool` 从 DLL 生成，或改用 MinGW 链接。**未在 pack 工位验证。**
6. **运行时体积**
   112 包 / 140 DLL / 约 188 MiB（不含源码）。必须整包分发 `runtime/`，不能只拷
   `libmpv-2.dll`；否则动态闭包不完整。
7. **系统版本**
   UCRT + `api-ms-win-crt-*` 要求 Windows 10+；不支持 Win7/8。
8. **签名信任**
   分离签名可密码学验证（密钥来自 `msys2-keyring`），但本地没有建立组织级
   web-of-trust/trustedkeys；发布门禁仍需安全团队确认 keyring 分发链。
9. **只做了 Wine CLI 冒烟**
   `wine mpv.exe --version` 通过；**没有**在真实 Windows 上做 libmpv 渲染、
   H.264/HEVC/AAC 实际播放、硬解（D3D11VA/DXVA2）验证。
10. **已解决：候选已被接受（2026-12-03）**
    旧状态 `CANDIDATE_NOT_ACCEPTED` 已改为 `ACCEPTED`；`fetch.py` 现在从 lock 读状态，
    不再硬编码。接受时已知的偏差（见 §4.1）写成 `candidate.known_deviations`，
    在 PROVENANCE 里单列为 `accepted_deviations`（non-blocking），不当作缺口。

### 4.1 已接受的已知偏差（non-blocking，2026-12-03）

| 偏差 | 事实 | 接受口径 |
| --- | --- | --- |
| 构建时依赖 ≠ 随包依赖 | `mpv` 的 `.BUILDINFO` 记录构建时依赖 `ffmpeg 9.0.2`；UCRT64 仓库现在只剩 `ffmpeg 9.1-1`，闭包按 9.1 运行（Wine 通过） | 项目所有者接受「以实际分发的二进制为准提供源码」：归档的源码逐包对到实际分发的字节。**不表示**逐字节可复现构建；9.0.2 的构建时源码未归档，也不能把本归档当成那次构建的完整输入。 |

这条偏差写在 `provider.lock.json` 的 `candidate.known_deviations`，由 `fetch.py`
原样写进 `PROVENANCE.json.known_deviations`，`collect.py` 再放进
`platforms.windows.accepted_deviations`（`blocking: false`）。它**不参与**
`release_blocking`，但也不能被删掉或改写成“没有偏差”。

## 5. 架构 / UCRT / 链接 / 编解码 / OpenGL

- **架构**：UCRT64 是 x86_64 + Universal CRT（`ucrtbase`），PE machine 为
  `x86-64`；`fetch.py` 用 `objdump -p` 逐 DLL 检查，非 x86-64 直接失败。
- **UCRT**：仅 Windows 10+ 自带；`api-ms-win-crt-*.dll` 属系统 DLL，不进入闭包。
- **动态闭包**：不是按包依赖递归，而是从 `libmpv-2.dll` 的 PE 导入表出发，
  对每个非系统 DLL 用 `ucrt64.files` 索引找提供者，再继续解析该 DLL 的导入。
  结果 140 个 DLL / 112 包。系统 DLL 白名单见 `fetch.py:SYSTEM_DLL`。
- **importlib**：`libmpv.dll.a` 是 GNU import library；头文件在
  `sdk/include/mpv/`。MSVC 场景见缺口 5。
- **H.264/HEVC/AAC**：对 `libmpv-2.dll` + 闭包内 FFmpeg 库做字符串扫描，命中
  `h264`、`libx264`、`hevc`、`libx265`、`aac`；`aac_fixed` 未命中。证据等级是
  “二进制里存在该 codec 名称”，**不是**实际解码验证。
- **OpenGL**：`libmpv-2.dll` 直接导入 `OPENGL32.dll`、`dwmapi.dll`、`GDI32.dll`；
  `vulkan-1.dll`、`libva.dll`/`libva_win32.dll` 在传递闭包里。OpenGL 由系统/
  显卡驱动提供，不打包 mesa；D3D11 走系统 `d3d11.dll`/`dxgi.dll`。渲染用
  libplacebo `v7.387.0`（Wine 输出）。**没有做真实窗口渲染测试。**

## 6. 用法（pack 工位接口）

```sh
cd packaging/native-sources/windows-provider

# 只验证二进制闭包（会下载 112 个包；可用 --packages-dir 离线复用）
./fetch.py --out dist/windows-provider

# 连同源码 refs 一起归档（推荐；会逐条记录失败）
./fetch.py --out dist/windows-provider --sources

# 只跑某个包的源码（调试）
./fetch.py --out /tmp/wp --sources --source-package mingw-w64-ucrt-x86_64-mpv-0.42.0-2

# Wine 冒烟
./fetch.py --out /tmp/wp --smoke
```

产物：

```
runtime/            140 个 DLL + mpv.exe（扁平闭包，必须整体分发）
sdk/                libmpv.dll.a + include/mpv/*.h
packages/           112 个 .pkg.tar.zst（已核 sha256 + 分离签名）
sources/<pkg>/      url / recipe_file / git archive 的源码字节（--sources）
licenses/<pkg>/     从源码归档中提取的 LICENSE/COPYING（事实收集，不是法律意见）
PROVENANCE.json     facts、逐包证据、签名、闭包、source_gaps、known_deviations
PACKAGES.tsv / SOURCES.tsv / LICENSES.tsv
SHA256SUMS, verify.sh, provider.lock.json
```

`SOURCES.tsv` 的每一行都有 `verification`（`VERIFIED_HASH` / `VERIFIED_COMMIT` /
`VERIFIED_BYTES`）与说明；VCS 行另有 40 位 `commit`、`tree`、`refkind`/`refname`、
`tag_object`。git 仓库缓存在 `--cache git/`，可用 `--packages-dir` 复用已下载的包。

`--out` 必须不存在或为空；失败不留半成品。`fetch.py` **不执行**包内
`.INSTALL`/PKGBUILD/上游构建脚本；只解 tar、读 PE、跑 `git`/`gpg`/`objdump`/`wine`。

退出码：

- `0`：facts 全 true（已接受 + 签名 + 闭包 + 全部 source ref）+ 产物已生成；
- `1`：产物已生成，但 `release_blocking=true`（PROVENANCE 里逐条写原因）；
- `2`：硬错误（hash/签名/闭包/下载失败）或 `--require-sources` / `--require-proven`
  拒绝，不产出。

## 7. 复现本轮取证

```sh
# 1) run 与 artifact 元数据
gh api repos/zhongfly/mpv-winbuild/actions/runs/46641997545
gh api repos/zhongfly/mpv-winbuild/actions/runs/46641997545/artifacts?per_page=100

# 2) logs（必须已登录 gh；直接 curl 是 401）
gh api repos/zhongfly/mpv-winbuild/actions/artifacts/15487968902/zip > 64_logs.zip
7z x 64_logs.zip logs.7z && 7z x logs.7z -ologs

# 3) 构建脚本提交（从 run 日志的 git log -1 输出事后复核）
gh run view -R zhongfly/mpv-winbuild 46641997545 --log | grep -m1 7e36e1eab5094a642c5a3c1771551f06b5ec3224
curl -L https://codeload.github.com/shinchiro/mpv-winbuild-cmake/tar.gz/7e36e1eab5094a642c5a3c1771551f06b5ec3224 -o cmake.tar.gz

# 4) MSYS2 包与签名
curl -LO https://repo.msys2.org/mingw/ucrt64/mingw-w64-ucrt-x86_64-mpv-0.42.0-2-any.pkg.tar.zst
curl -LO https://repo.msys2.org/mingw/ucrt64/mingw-w64-ucrt-x86_64-mpv-0.42.0-2-any.pkg.tar.zst.sig
curl -LO https://repo.msys2.org/msys/x86_64/msys2-keyring-1~20260814-1-any.pkg.tar.zst

# 5) 验证签名（私有 GNUPGHOME，不碰用户 keyring）
bsdtar -xOf msys2-keyring-*.pkg.tar.zst usr/share/pacman/keyrings/msys2.gpg > msys2.gpg
GNUPGHOME=$(mktemp -d) gpg --import msys2.gpg
GNUPGHOME=$GNUPGHOME gpg --verify *.pkg.tar.zst.sig *.pkg.tar.zst
# → Good signature from "Christoph Reiter (MSYS2 development key) …"

# 6) recipe 反查：.BUILDINFO 的 pkgbuild_sha256sum 必须等于该提交的 PKGBUILD sha256
bsdtar -xOf mpv-*.pkg.tar.zst .BUILDINFO | grep -E 'pkgbuild_sha256sum|builddate'
curl -L https://raw.githubusercontent.com/msys2/MINGW-packages/6859e2b2f3fe4daba3f2913f22ce56d8cd300740/mingw-w64-mpv/PKGBUILD | sha256sum

# 7) 动态闭包（本目录 fetch.py 会重做；手工可用 objdump）
objdump -p libmpv-2.dll | grep 'DLL Name'
```

本轮实际跑过的结果：

- mpv 包签名：**有效**（`Christoph Reiter (MSYS2 development key)`；本地未做
  web-of-trust，故 gpg 提示“金鑰並非受信任簽章認證”）。
- `libmpv-2.dll` + 闭包：112 包 / 140 DLL，`fetch.py` 校验全部 sha256 和签名，
  `closure.ok=true`。
- `wine mpv.exe --no-config --version`：exit 0，输出
  `mpv v0.42.0`、`FFmpeg version 9.0.2`、`libplacebo v7.387.0`、
  `libavcodec 63.1.102 (runtime 63.24.100)`。
- 源码模式全量（`--sources --require-sources`）：342/342 条 source ref 归档，
  逐条核 hash；7 个 VCS 源用 `git archive` 复现 PKGBUILD 声明值（6 个
  `VERIFIED_HASH`、libsoxr 因 `sha256sums=SKIP` 记 `VERIFIED_COMMIT`）。
  具体数字见 `docs/native-sources.md` 的实测记录。

## 8. 发布集成建议

1. **不要**直接把本目录产物塞进安装包。发布时由 pack 工位消费：
   `fetch.py --out <release>/native-sources/windows --sources --require-proven`，
   检查 `PROVENANCE.json.overall.release_blocking == false`（facts 全 true）。
2. 受访问/离线场景：`--packages-dir` 复用已下载的 `.pkg.tar.zst`，`--cache git/`
   复用已 fetch 的 git 仓库；两者都不改变校验。
3. 仍然需要人工/后续处理的事项（不是源码缺口，也不由本工具放行）：
   - 真实 Windows 上的渲染/硬解/播放测试（目前只有 Wine CLI 冒烟）；
   - MSVC 链接方案（`lib.exe` 生成 `.lib` 或改 MinGW）；
   - keyring 分发链的组织级信任确认（签名本身可密码学验证）；
   - 若政策要求逐字节可复现构建：需要 fork `MINGW-packages` 固定**构建时**依赖并
     自建 `.BUILDINFO`/SBOM——这超出“对应源码”的口径，且所有者已接受当前口径。
4. 发布门禁就是 `../collect.sh --require-proven --platform windows`：`sources.lock`
   的 windows 段已经指向本 lock（含 `provider_sha256`），`collect.py` 调用
   `fetch.py --sources --require-sources` 并把 facts 映射成平台的
   `release_blocking`；事实不成立时 `--require-proven` 真实失败。

## 9. 目录内容

```
provider.lock.json   锁定的供应商事实（含 decision/known_deviations/VCS commit+tree+archive sha256）
fetch.py             下载/校验/重建 runtime+sdk+sources 的消费接口（facts → release_blocking）
README.md            本文件
tests/               离线测试：lock 不变量 + fetch.py 行为守卫 + 4 个事实用例
                     （accepted_complete / source_unarchived / vcs_commit_mismatch /
                     status_not_accepted / signature_fail）；bash tests/run.sh
```

生成 `provider.lock.json` 的一次性取证脚本没有提交：它依赖 `gh` 登录和大规模
网络下载，不适合当发布工具；可复核的命令在 §7，锁文件本身可用 `fetch.py`
逐项重放（包 sha、签名、recipe sha、闭包）。
