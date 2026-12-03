# 正式发布前清单

[发布工作流](../.github/workflows/release.yml) 成功只说明构建任务通过。手工运行产生 artifact；版本标签产生的草稿不是正式 Release。以下由发布执行人核验、仓库所有者决定是否发布。本页是操作清单，不是已完成的法律审核。

## 点 Publish 之前

- [ ] **锁定版本。** 记录拟发 tag 对应的完整 commit、构建 run、Rust/Cargo 版本及构建容器版本。核对 tag 的 `Cargo.toml` 版本、`Cargo.lock` 与产物 `--version`。不要移动已发布标签。发布流程会在构建前检查 tag 必须精确等于 `v` 加工作区版本。
- [ ] **先确认 environment 真的有保护。** environment 名字本身不是保护。正式运行的 `env-guard` job 会**实时只读** GET `TMDB key` 元数据：`deployment_branch_policy` 必须是 custom（`protected_branches=false`、`custom_branch_policies=true`），部署策略分页读全后必须恰好是 branch `master` + tag `v*`，不能是 `null` / `No restriction` / `*` / `protected branches` 代替。非 200、字段歧义、分页不一致或读不到就 fail closed；`build`、`build-pkg`、`native-candidate` 都必须等它通过才进 environment。命令与期望 JSON 见 [release-assets/README](../packaging/release-assets/README.md) §5。分支/PR dry-run 会跳过这两项，不得把真实 key 放进 dry-run。
- [ ] **逐一认领产物。** 对照当次 workflow 矩阵，确认 Linux 的 1 个 AppImage、8 个原生包，以及 Windows x64 zip 和 macOS arm64 tar.gz，每件都有 `.sha256`；缺任一平台不得当作三平台首发。产物必须来自同一个 commit：最终包/源码归档的 `commit.txt`、Linux `PACK-INFO.json`、原生 `PROVENANCE.json` 三者一致。在只含本次下载物的临时目录跑 `verify-release.sh`（或 `sha256sum -c SHA256SUMS.release`），并核对 `RELEASE-MANIFEST.json` 的 `counts`（AppImage 1、deb 3、rpm 4、arch 1、Windows 1、macOS 1）。把文件名、hash、run 和 commit 记在一起。
- [ ] **扁平附件没有互相覆盖。** 两个源码归档的 `SHA256SUMS` / `verify.sh` / `PACK-INFO.json` 在 Release 里必须分别是 `Nova-<版本>-source.*` 与 `native-sources-<版本>.*`；下载后分别跑重命名后的 `*.verify.sh`，确认分卷、整包与逐文件 sha256 都能独立校验。任何 basename 冲突、缺件或重命名后脚本失效都不得发布。`packaging/release-assets/tests/red_green.sh` 覆盖这些红/绿用例。
- [ ] **按产物写兼容范围。** 确认原生包的同发行版干净容器安装检查通过；AppImage 用本次 `abi-gate.sh` 的逐 ELF 读数和干净 `ubuntu:24.04` 容器的 `--version` 实测，不把 Arch 本机构建的数值当成 GitHub 产物数值。未验的桌面、声音和硬解不要写成支持证据。
- [ ] **无签名原生包验收。** 在 Windows 和 macOS 分别检查实际包的架构、动态库闭包、GUI 启动与合成片播放；记录系统与版本以及未经验证的硬件路径。不使用发布者签名，不要求用户关闭系统安全防护。
- [ ] **最终包真播放 exit 0，并绑定到下载的字节。** 草稿门禁认三份播放载体：Linux AppImage、Windows x64 zip、macOS arm64 tar.gz。Linux 用 `nova-native-smoke/run/1` + `hashes.json`（`appimage.sha256` 等于清单字节、报告 `run.binary.sha256` 等于解包后的 `AppRun`）；Windows 用 `nova-windows-smoke/run/1`；macOS 用 `nova-native-smoke/run/1`。Windows/macOS 的 `run.binary.sha256` 必须等于**从下载的 zip/tar.gz 里重新解出的 exe**（装配时写入 `payload_sha256`），不能只信报告自报字段。必需检查全部 `ok`；窗口句柄、`--version`、`accept.sh` 的 GUI 启动项、宿主 mpv CLI 都不算播放；`gui_only=true`、全桌面截图、缺 `stream_served`/`window_owned`/`frames_change` 直接拒绝。证据目录只允许审过的 JSON，`accept.log`/截图/控制台文本一律拒绝。8 个 Linux 分发包由装配逐件 sha256 与数量校验，播放身份由 AppImage accept 覆盖，不各造空壳报告。
- [ ] **来源/许可归档完整。** `packaging/native-sources/collect.sh --require-proven` 必须在 Windows + macOS 上通过（`PROVENANCE.json` 的 `overall.release_blocking=false`、两平台 `gaps` 为空）才能进草稿。Windows 的供应商是 MSYS2 UCRT64（2026-12-03 项目所有者接受）：`provider.facts`（候选已接受、112 包签名、140 DLL 闭包 sha、342/342 source ref 已归档）全为 `true` 才通过；任何一项不成立时 `native-source` job 会真实拒绝。不得补假数据，也不得用开关/白名单跳过。**残留偏差**：mpv 构建时依赖 `ffmpeg 9.0.2`、随包闭包是 `9.1-1`，归档按“以实际分发的二进制为准”的口径（`accepted_deviations`，non-blocking）；不得把它写成“完整复现构建”。Linux 源码归档的 `runtime.json` 必须证明最终 AppImage 只改了 `.digest_md5` 的 16 字节。
- [ ] **归档 Nova 与 Rust 依赖。** 保存准确 tag 对应的源码、构建脚本、工作流、锁文件，以及重建所需的依赖源码和许可证。可在独立源码副本中用 `cargo vendor --locked` 生成离线依赖；归档不含凭证、不含 `target/`。保存归档 hash，在干净环境按[构建说明](build.md)核对可构建性。不要求接收者持有发布密钥，不把重新编译成功写成二进制逐字节可复现。
- [ ] **核对本次实际分发的库。** 原生包依赖发行版的 libmpv，不能把系统安装的依赖算成 Nova 附件内的库。AppImage 则要逐行核对包内 `usr/share/licenses/nova/bundled-libraries.txt`：由库文件 hash、二进制包名和版本找到准确的**源码包及版本**，保存上游源码、发行版补丁、构建脚本和相应许可证。对打包运行时及静态链接依赖另外核对；不要假设动态库清单涵盖了整个产物。命令和版本映射示例见[第三方库与源码获取](packaging.md)。
- [ ] **按接收者视角核查来源。** 每条记录应回答：「这个二进制对应哪份源码、从哪取得、如何验证、许可证在哪里？」在拟发渠道准备源码附件或满足适用许可要求的可靠获取途径，记录地址、sha256、核验日期和维护人。不能只贴上游首页；取不到准确版本、补丁或必需声明时，保持草稿。
- [ ] **保留署名。** 检查包内 Nova `LICENSE`、TMDB logo 与独立 `NOTICE`；按各依赖的实际条款保留版权与许可文本。Nova 的 [GPL-3.0-or-later 决定](adr/0002-license.md)不替代第三方许可检查。
- [ ] **不覆盖已公开 tag/Release。** 发布 job 在 `gh release create` 前检查同名 Release：已存在就直接失败，不重试、不覆盖、不替换同名附件。移动已发布 tag 或重发是所有者的人工决定；不得用重新打包的附件静默替换已有产物。
- [ ] **人工放行。** 执行人把以上证据交给所有者。文件缺失、hash 或对应源码不符、应保留的许可未满足、兼容承诺未经确认时不发布；所有者签字不是对第三方许可要求的豁免。任何说明与日志都不得包含密钥、带认证参数的 URL 或用户数据。

## 发布后的公开可取性

草稿附件通常对未登录接收者不可见，不能把登录状态下的下载当成匿名验证。发布前核验草稿附件与独立的公开源码来源；批准发布后，再以未登录身份下载正式二进制、源码和校验文件，逐项核 hash。如公开链接失效或内容不符，停止分发、告知接收者并修正，不得静默替换同名产物。

**当前状态（2026-12）：** 三平台无签名首发的硬阻塞仍未全部解除：

- `TMDB key` environment 的 `deployment_branch_policy` 为 `null`、`protection_rules` 为空，真实 key 不使用；需所有者启用 selected branches/tags（`master`、`v*`）。配置后由 CI 每次实时只读核验，不再接受 90 天自报 attestation。`env-guard` 匿名 GET 实测：environment 本体 200；本仓库 branch-policies 404 只是因为 policy 为 `null`；对已配置 custom policy 的公共仓库（rust-lang/rust）匿名 GET 同一接口为 200，所以不需要 `GITHUB_TOKEN` / `actions:read`，读不到仍 fail closed。
- Windows 原生 libmpv 的来源缺口**已解决**：改用 MSYS2 UCRT64（所有者 2026-12-03 接受），112 包 / 140 DLL / 374 个 source ref 已锁定，342 个应归档 ref 全量归档并核 hash，`--require-proven` 在真实归档上通过。残留偏差：构建时依赖 `ffmpeg 9.0.2` 已从仓库淘汰，归档对应随包 `9.1-1`（所有者接受“以实际分发的二进制为准提供源码”）；真实 Windows 上的渲染/硬解/播放验证仍未做，见 [native-sources.md](native-sources.md) §4.3。
- `packaging/windows-smoke` 已合入 `origin/release/integration`，workflow 按 `windows-smoke.sh run --binary <解包 exe>` 的真实接口调用；真实 Windows runner 跑通前不得用 `accept.sh` 的 GUI 启动/窗口句柄替代。
- `packaging/linux-candidate/accept-appimage.sh` 已合入，提供 AppImage 解包 + `native-smoke` + `hashes.json` 绑定；真实 Ubuntu runner 跑通前 `appimage-accept` 仍可能真实失败。
- 有 `contents: write` 的 release job **不 checkout、不执行附件代码**：只下载扁平暂存与 gate 报告，做 `sha256sum -c SHA256SUMS.release`、manifest/gate/run_id/ref SHA 的数据式校验；`--run-verify` 只在无凭据、只读的 asset-gate 里跑。
- 静态审计（`audit_key_scope.py --strict`，纯读码不执行）确认 appimage/deb/rpm/arch 已用 `TMDB_KEY_RAW` / `NOVA_KEY_SAVE` + `unset` 隔离；Windows/macOS 的 `build.sh` 仍在下载/解压子进程环境里保留 `NOVA_TMDB_KEY`（Windows L200/L227/L240/L271，macOS L176/L192/L231）。审计同时扫描 `.github/workflows/*.yml` 的内联 `run:`：挂 `NOVA_TMDB_KEY: ${{ secrets.TMDB_KEY }}` 的步骤必须在首个外部命令（grep 等）前 `unset`；env 整体交给 `build.sh` 的步骤由脚本自身审计。`key-scope-audit` 已是**阻塞** job，不再 `continue-on-error`；正式 keyed 构建前需由 packager 按同一隔离块修掉，不能放宽 secret。

**当前状态：**仓库提供清单、源码定位方法与包内库清单；这不表示某一次正式 Release 的逐库许可和对应源码已归档或已通过审核。相关阻塞见[路线图阶段 5](roadmap.md)。
