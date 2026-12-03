# 逐库许可证与对应源码归档（发布阻塞）

本页是 `packaging/source/` 的接口文档，面向发布执行人/发布工作流。目标是回答
接收者的问题：**这个 AppImage 里的每个库，对应哪份源码、从哪取得、如何验证、
许可证正文在哪里。** 归档必须能从明确白名单的包管理器/git 重新取得，不能用
“上游首页 + 勾清单”代替。

> 当前状态：工具与红绿测试已落地；`docs/packaging.md` 里“许可合规未完成”的描述
> 仍适用于**尚未运行本工具生成的某一轮正式 Release**。是否已归档、归档 hash 与
> 审核签字必须以当次 `dist/source/` 产物和 `docs/release-checklist.md` 的记录为准，
> 不能把本页当成已完成的法律审核。

## 1. 产物与接口

发布工作流在 **noble 构建出 AppImage 之后**调用（不需要 TMDB key）：

```bash
packaging/source/collect.sh \
  --version "$(awk -F'"' '/^\[workspace\.package\]$/{f=1} f && /^version = /{print $2; exit}' Cargo.toml)" \
  --manifest squashfs-root/usr/share/licenses/nova/bundled-libraries.txt \
  --binary squashfs-root/usr/bin/nova-desktop \
  --runtime-file .dev/cache/type2-runtime-x86_64 \
  --out dist/source \
  --volume-size 1900M
```

- `--manifest`：本次 AppImage 包内的 `bundled-libraries.txt`（4 列：文件名、
  sha256、发行版包、版本）。工具会**重新严格校验**；任何 `未知`、空列、坏 hash、
  同名不同 hash 都直接失败。
- `--binary`：同一次构建的 `nova-desktop`。用于 `ldd` 记录宿主运行时库（白名单内、
  不随 AppImage 分发）的包/版本/hash。加 `--include-host-runtime-sources` 会连宿主
  运行时的 dpkg 源码一起归档；默认只记录来源。
- `--runtime-file`：**上游 raw type2 runtime**（不是 `appimagetool` 构建工具，也不是
  宿主 libruntime）。发布归档必须提供；工具会校验它的 sha256 等于 `tools.lock` 的
  **raw** pin，并归档该 commit 的源码、MIT LICENSE 与 raw runtime。
  `packaging/appimage` 工位负责把 raw 传给 appimagetool（`--runtime-file`），再验证
  raw→最终 AppImage 前缀（shipped runtime）的映射；`collect.sh` 不接收 shipped
  runtime，也不把它当成 raw pin。测试可加 `--allow-missing-runtime` 跳过，正式发布
  不得使用。
- `--out`：产物目录。必须为空/不存在；失败时不会留下半个 `--out`。`--out` 的父目录
  和 `--work` 父目录都不会被递归删除；工具只在其中 `mktemp` 私有子目录，失败/成功
  只清理自己的那个。
- `--volume-size`：分卷阈值（支持 `1900M`、`1G` 或字节）。
- `--commit`：要归档的 git 提交（默认 `HEAD`）。要求工作区没有未提交的跟踪文件改动；
  `--allow-dirty` 只用于本地测试。
- `--work`：**父目录**，不是工作目录本身；工具在其下 `mktemp -d work.XXXXXX`。
  `--keep-work` 保留的是这个私有子目录，便于失败重跑，绝不删除父目录。
- `--apt-mode auto|native|docker`：默认有 `apt-get` 用 native，否则用 docker。
  docker 固定 `ubuntu:24.04`，容器参数 `--rm --name nova-source-... --cpus=3
  --memory=8g --memory-swap=8g`，收尾删除自己的容器。
- `--apt-mirror <URL>`：本地/容器验证时可换可信镜像（host 必须在
  `packaging/source/allowlist.txt` 里）；发布 runner 不传，用系统默认源。
- `--cargo-home`：复用已有 cargo 缓存以加速；只读缓存，不把 `CARGO_HOME` 打进归档。
- `--tool-binary name=path`：核对 `tools.lock` 里钉住的工具 hash（默认自动找
  `.dev/cache/appimagetool-x86_64.AppImage`）。
- `--no-tools`：只给测试/局部排查用；正式归档不应使用（`collect_index.py` 默认要求
  至少一个工具来源）。

产物（全部在 `--out`）：

```
Nova-<ver>-source.tar.zst.part-00 …   分卷（每卷 ≤ --volume-size）
Nova-<ver>-source.tar.zst.sha256      重组后整包的 sha256
SHA256SUMS                            每一卷的 sha256
verify.sh                             只带这些文件即可校验/解包
PACK-INFO.json                        卷数、整包大小/hash、版本、commit、时间
```

`verify.sh` 的行为：检查每卷存在 → `sha256sum -c SHA256SUMS` → 重组比对整包 hash →
解包 → 在解包目录里 `sha256sum -c SOURCE-MANIFEST.tsv`。缺卷/篡改/截断都非 0。

退出码：`0` 表示完整归档已原子出现在 `--out`；非 0 表示缺任何一项（未知库、源码版本
对不上、`.dsc` hash 不符、缺 copyright、缺公共许可证正文、crate checksum 不符、工具
pin 不匹配、canary 命中……），不会发布半成品。

## 2. 归档布局

```
nova/                        Nova 自身源码（git archive <commit>；不含 .git/target/.dev）
apt/<source>-<version>/      每个 dpkg 源码包
  *.dsc                      Debian 源描述（含 Checksums-Sha256）
  *.orig.tar.*               上游源码
  *.debian.tar.*             Debian 打包树（含 patches）
  patches/                   debian/patches 原文 + series + PATCHES.tsv（逐补丁 sha256）
  copyright                  debian/copyright（权威许可证/版权声明）
  binary-copyright/          实际安装的二进制包 /usr/share/doc/<pkg>/copyright
  control / changelog        可选，源码包自带
  SOURCE-INFO.json           源码/版本/二进制包/.dsc 文件 hash/补丁数
licenses/common/*.txt        copyright 引用到的公共许可证**正文**（不是路径）
cargo/Cargo.lock             本次构建的锁文件
cargo/vendor/<crate>-<ver>/  cargo vendor --locked 的逐 crate 源码
cargo/rust-crates.tsv        crate/版本/source/checksum/license/许可证目录
cargo/rust-licenses/<crate>/ 每个 crate 的许可证文件或 SPDX 正文
cargo/CARGO-INFO.json        锁文件 hash、crate 数、校验说明
tools/<name>/                appimagetool 源码、squashfs-tools 源码/manifest、rustc 记录
tools/type2-runtime/         上游 raw type2 runtime + 源码 + MIT LICENSE + raw sha256
runtime-libraries.tsv        宿主运行时库（不随分发）的包/版本/hash
sources.json                 机器可读索引：库→源码包、crate、工具、宿主运行时
README.txt                   接收者说明
SOURCE-MANIFEST.tsv          归档内逐文件 sha256（sha256sum -c 格式）
SYMLINKS.tsv                 源码树内安全相对符号链接的 link→target（如有）
```

## 3. 逐库许可证与源码是怎么取得的

### AppImage 捆绑库（noble / dpkg）

1. 从清单取**二进制包 + 版本**；先确认构建环境安装的版本完全一致（docker 模式下会
   按精确版本安装）。
2. `apt-cache show <pkg>` 找 `Source:` 字段；`apt-cache showsrc <source>` 找**源码版本**。
   binNMU 的 `+bN` 会先剥掉再核对，源码包名与二进制包名不同时以 `Source:` 为准。
3. `apt-get source <source>=<version>` 取 `.dsc` + 上游 tarball + `.debian.tar.*`；
   有 `debian/patches/series` 的包由 `dpkg-source` 解包时应用补丁，失败即中止；
   少数包（如 gcc-14）没有 series、由 `debian/rules` 显式应用，补丁原文仍完整归档，
   并写 `PATCHES-NOTE.txt` 与 `SOURCE-INFO.json` 的 `patches.series=false`。
4. `packaging/source/dsc_verify.py` 重新核对 `.dsc` 的 `Checksums-Sha256`（大小 +
   逐文件 sha256），并把补丁原文、`series`、每个补丁的 sha256 写进 `patches/`。
5. 复制 `debian/copyright`（老包可能是 `debian/copyright.debian`）与实际二进制包的
   `/usr/share/doc/<pkg>/copyright`；从文本里解析 `/usr/share/common-licenses/<name>`
   引用，把**正文**复制到 `licenses/common/`；SPDX 风格文件名（如 `GPL-3.0`）会映射
   到 Debian 的 `GPL-3`，原始引用记录在 `REFERENCES.tsv`。引用的正文不存在 → 失败，
   不接受“见 /usr/share/common-licenses”。
6. 同一源码的多个二进制库（如 `libmpv2` + `libmpv-dev`）只归档一份源码，避免重复。

### Rust 依赖

- 只用 `Cargo.lock` 和 `cargo vendor --locked --versioned-dirs`；不复制整个
  `~/.cargo`、不复制 `target/`。
- `verify_vendor.py` 逐 crate 重算：
  - `.cargo-checksum.json` 的 `package` 必须等于 lock 的 checksum；
  - `files` 里每个文件的 sha256 必须一致，且 vendor 目录里不能有未列入的文件；
  - vendor 目录集合必须与 lock 的 registry/git 包集合一致（多/少都失败）；
  - 每个 crate 必须有许可证文件；没有文件时只允许用 `Cargo.toml` 的 SPDX 表达式 +
    `packaging/source/spdx/` 或 `/usr/share/common-licenses` 的正文补齐，缺正文失败。
- 当前仓库没有 git 依赖；若以后出现，`source = git+…#<commit>` 会记录 commit，
  并继续要求许可证文件。

### 外部工具 / 运行时

`packaging/source/tools.lock`（6 列：name、kind、source、ref、binary_sha256、note）：

- `appimagetool`（git）：钉住 `refs/tags/continuous` 对应的 40 位 commit，并要求
  build.sh 实际下载的 AppImage sha256 与锁一致；归档该 commit 的源码与许可证。
  `continuous` 会移动，**每轮发布前必须复核并更新** commit/hash，否则 fail closed。
- `type2-runtime`（git）：真正随 AppImage 分发、在 AppImage 头部执行的 ELF，**不是**
  `appimagetool`，也不是宿主 `ldd` 看到的库。当前 pin：
  `fedfad51acc2860b2916a1eef32ba4a500ff31ef`；上游 raw API asset id `657374641`，
  raw sha256 `617aa77314d57c8b8e4fae9c3f0b35af7b30d5529cb69e98f64f92510ed98a46`
  （下载字节已核对），MIT。`collect.sh --runtime-file` 核对的是这个 **raw** hash；归档
  `tools/type2-runtime/` 保存 `source/`、`licenses/`、`runtime`、`runtime.sha256`。

  **raw 与 shipped 必须区分**：appimagetool 在打包时写 ELF 的 `.digest_md5`
  （16 字节，见固定源码 `appimagetool.c:1473-1515` 的 digest 写入逻辑）。因此最终 AppImage
  头部前缀 hash 通常不等于 raw pin；历史包的 shipped 前缀是
  `9ef6c825b548656c47743c6543a98a2486558e72eb750ee794e234f17dffd565`，与 raw
  只差 `.digest_md5` 的 16 字节。`tools.lock` 不能把 shipped hash 当成 raw pin，
  `runtime_type2.sh` 也不要求 shipped == pin；它把 shipped 的 `.digest_md5` 归零后
  与 raw pin 对账。最终 shipped hash 由 `packaging/appimage` 的 raw→shipped 验证与
  发布清单记录，源码归档只声明 raw 来源。`TOOL-INFO.json` 里
  `binary_sha256`/`runtime_sha256`/`runtime_role=raw` 描述 raw；
  `shipped_runtime_sha256` 明确留空，避免把它误当成 raw pin。
- `squashfs-tools`（apt）：归档发行版源码；`mksquashfs` 由 appimagetool 内置，
  这里作为压缩实现的可核对来源。
- `rust`（record）：构建工具链，不随产物分发；记录 `rustc -vV` 的版本/commit 与理由，
  不归档 Rust 编译器源码（不是分发物，体量也不适合塞进源码包）。

**两种“运行时”不要混淆**：`type2-runtime` 是 AppImage 头部随包分发的 ELF（已归档）；
宿主运行时（`host-libs.txt` 白名单：libc、GL、Wayland、字体、音频、dbus/systemd 等）
不随 AppImage 分发，`runtime-libraries.tsv` 只记录实际解析到的包/版本/文件 hash。
`--include-host-runtime-sources` 会再按 dpkg 源码归档这些宿主包（可选，默认只记录来源）。

发布构建侧必须把同一个 **raw** runtime 显式交给 appimagetool：

```bash
appimagetool --runtime-file /path/to/type2-runtime-x86_64 AppDir Nova-x86_64.AppImage
# 或 APPIMAGETOOL_RUNTIME_FILE=/path/to/type2-runtime-x86_64 appimagetool AppDir ...
```

`packaging/appimage/build.sh` 已显式传 `--runtime-file`；`packaging/appimage` 工位还会
在无 secret 的 source job 校验 raw→shipped 映射（只允许 `.digest_md5` 差异）。本分支
不修改该工位，也不宣称真 CI/正式 Release 已通过：正式归档仍需在真实的 AppImage
构建后运行并签字。

## 4. 允许的来源与安全边界

- `packaging/source/allowlist.txt`：git 源精确匹配仓库 URL；apt 源检查
  `apt-get indextargets` 的实际 host，任何一个不在表内就失败。
- 只使用包管理器（apt / cargo registry）和白名单 git；不执行上游安装脚本、不跑
  维护者脚本、不把任意 URL 当下载源。
- `collect.sh` 启动时主动 `unset` 常见凭证变量；不使用、不打印 `NOVA_TMDB_KEY`。
- Nova 源码只来自 `git archive <commit>`：未跟踪文件（`.dev/`、`target/`、本地
  `credentials*`、临时目录）不会进入归档。
- `scan_tree.py` 再检查：根级 `target/`、`.dev/`、任何 `.git`、绝对/逃逸符号链接、
  元数据里的带用户名 URL、以及测试用 `NOVA_SOURCE_CANARY`（命中即失败）。
- `pack-archive.sh` 只允许指向源码树内部的相对符号链接（绝对/断链/逃逸失败），
  保留链接并写 `SYMLINKS.tsv`；逐文件清单同时覆盖链接目标 hash。
- 不复制整个 Cargo 目录；`cargo vendor` 输出只含 crate 源码和 `.cargo-checksum.json`。

## 5. 测试（红/绿）

```bash
packaging/source/tests/manifest_strict.sh        # 未知/缺列/坏 hash/同名冲突 fail closed
packaging/source/tests/cargo_vendor_verify.sh    # Cargo.lock↔vendor checksum、许可证正文
packaging/source/tests/snapshot_secret_scope.sh  # 只收 git 跟踪文件；canary/凭证 URL/符号链接
packaging/source/tests/archive_split_verify.sh   # 分卷、SHA256SUMS、缺卷/篡改、verify.sh
packaging/source/tests/tools_lock.sh             # 工具来源 kind/pin/白名单/理由
packaging/source/tests/runtime_type2.sh          # raw pin ↔ shipped 前缀：.digest_md5 归零后对账
packaging/source/tests/work_out_scope.sh         # --work/--out 父目录哨兵；只删自己的 mktemp
packaging/source/tests/apt_source_noble.sh       # 真实 noble：.dsc/补丁/copyright/公共正文/去重
packaging/source/tests/collect_e2e.sh            # docker+cargo 端到端：归档→verify.sh→sources.json
```

`runtime_type2.sh` 读取本地 AppImage 和原始 runtime（可分别用 `NOVA_APPIMAGE`、
`NOVA_RAW_RUNTIME` 指定）。它先按 `tools.lock` 核对原始文件，再按其长度读取成品前缀，
不执行待验 AppImage。默认文件缺失时标为跳过；显式指定了输入却找不到文件则失败。`apt_source_noble.sh`、`collect_e2e.sh` 需要 docker +
网络。其余离线。
测试创建的一次性容器都显式 `--name` 并在退出时删除；不使用共享卷。

**红/绿说明**：这些测试在 `packaging/source/` 实现前是红的（脚本/校验器不存在，
或未实现未知项 fail closed、vendor checksum 重算、分卷校验、canary 扫描）。实现后全绿。
修复具体缺陷时按仓库约定先让对应用例失败，再改到通过。

## 6. 剩余/未覆盖（如实列出）

1. **尚未接入 `.github/workflows/release.yml`**：本分支只改 `packaging/source/` 与
   本页；发布工作流需要在 AppImage job 之后增加“运行 collect.sh + 上传
   `dist/source/*` + 在发布清单记录 hash”的步骤。接口见 §1。
2. **原生包（.deb/.rpm/.pkg.tar.zst）**：它们动态依赖发行版 libmpv，不使用 AppImage
   的 `bundled-libraries.txt`，也**不要求**把未分发的系统库塞进这份源码归档。
   本工具目前只覆盖 AppImage；原生包的逐库源码映射仍需按目标发行版的包管理器补
   （deb 可复用 `apt-source.sh`，rpm/Arch 尚未实现）。不能把 AppImage 清单当成
   原生包的覆盖证明。
3. **正式 Release 尚未跑这一轮**：需要所有者/执行人在 noble 构建后实际运行，
   记录 `dist/source/` 的卷 hash、核验日期与维护人，并按 `docs/release-checklist.md`
   签字。本页与测试不能替代当次归档。
4. **runtime 真 CI/正式归档尚未通过**：`packaging/appimage/build.sh` 已显式传
   `--runtime-file`，但本分支没有运行真实 CI/正式 Release。raw→shipped 映射由
   `packaging/appimage` 工位在无 secret source job 验证；`collect.sh` 只接收 raw。
   正式归档仍要在真实构建后运行、记录 shipped 前缀 hash 并签字，不能把本页或测试
   当成已完成。
5. **appimagetool 的 `continuous` 会移动**：每轮发布前要复核 `tools.lock` 的 commit
   与 AppImage sha256；未更新会 fail closed（这是有意的）。
6. **Rust 静态依赖/各平台 bundle 尚未逐平台证明**：`cargo vendor` 按
   `Cargo.lock` 归档源码与 checksum，但这不等于“每个平台最终二进制只包含这些
   crate”，也不等于所有 target-specific 依赖都实际进入 AppImage。发布前仍需用
   `cargo tree --target <triple>` / 实际二进制符号/许可证清单交叉核对；本工具目前
   不生成 target-specific 覆盖矩阵。
7. **Rust 工具链源码不归档**：rustc/cargo 不随产物分发，只记录版本/commit 与理由。
   若发布政策要求连构建工具链源码一起提供，需要另立任务。
8. **宿主运行时源码默认只记录**：加 `--include-host-runtime-sources` 才归档其 dpkg
   源码；是否纳入正式归档由所有者/发布执行人决定。原生包不使用这份 AppImage 宿主
   运行时清单。
9. **上游 URL 只作为线索**：`docs/packaging.md` 里的 mpv/FFmpeg 上游链接不能代替本
   工具产出的 `.dsc`/tarball/补丁/copyright；正式归档以 `sources.json` 与
   `SOURCE-MANIFEST.tsv` 为准。
10. **Windows / macOS 原生 libmpv 不在本工具范围**：由 `packaging/native-sources/`
    负责，接口见 [native-sources.md](native-sources.md)。Windows 已于 2026-12-03 改用
    MSYS2 UCRT64（项目所有者接受），其 342 个 source ref 归档与 `--require-proven`
    门禁见该页 §4；本页只覆盖 Linux AppImage 的 dpkg/cargo 来源。
