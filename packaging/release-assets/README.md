# packaging/release-assets

Release 附件的**清单、扁平装配、独立校验与草稿门禁**。回答三件事：

1. 这次要发的到底是哪些字节？（每个最终包 + 每个 `.sha256`，同一个 commit）
2. 附件平铺到 GitHub Release 后会不会互相覆盖？重命名后 `verify.sh` 还能用吗？
3. 每个平台的最终包是否**真的播放过**（exit 0），来源/许可归档是否 `--require-proven`？

工具本身不接触 secret、不建 Release。`assemble/verify/gate` 只读本地文件；
`env-probe` 只做一次匿名只读 GET（GitHub environment metadata），不写 environment。
`verify --run-verify` 会执行源码归档自带的 verify.sh，只允许放在**无凭据、只读**的
asset-gate job；有 `contents:write` 的 release job 只做数据式校验。

```bash
# 1) 装配扁平暂存目录（输入目录只允许白名单文件）
python3 packaging/release-assets/release_assets.py assemble \
  --linux-dist        inputs/linux \
  --linux-source      inputs/linux-source \
  --native-source     inputs/native-source \
  --windows           inputs/windows \
  --macos             inputs/macos \
  --out               staging \
  --version           0.1.0 \
  --commit            "$GITHUB_SHA"

# 2) 逐件 sha256 + 无白名单外文件 + 重命名后的源码 verify.sh 真跑
python3 packaging/release-assets/release_assets.py verify \
  --dir staging --manifest staging/RELEASE-MANIFEST.json --run-verify

# 3) 草稿门禁：三份播放载体都有实际运行报告 + 来源归档 + 内建 key 标记
python3 packaging/release-assets/release_assets.py gate \
  --manifest staging/RELEASE-MANIFEST.json \
  --evidence evidence \
  --run-id "${GITHUB_RUN_ID}-${GITHUB_RUN_ATTEMPT}" \
  --out release-gate.json

# 4) environment `TMDB key` 的实时只读核验（见 §5；不读自报 JSON）
python3 packaging/release-assets/release_assets.py env-probe \
  --repo "$GITHUB_REPOSITORY" --environment "TMDB key" --out env-probe.json

# 红/绿（临时目录、假产物、真 tar/zstd/split；不联网、不碰 dist/）
bash packaging/release-assets/tests/red_green.sh
```

退出码：`0` 通过 / `1` 拒绝（原因逐条打印，不含 secret）。`assemble` 先在私有
暂存目录里完成，全部成功后才 `rename` 到 `--out`；失败不会留下半成品。

---

## 1. 输入目录与白名单

`assemble` 对每个输入目录做白名单检查：出现 `target/`、`.dev/`、日志、key 文件等
**任何**未列明文件都直接拒绝。

| 目录 | 允许的文件 |
|---|---|
| `linux` | `*.AppImage`、`*.deb`、`*.rpm`、`*.pkg.tar.zst` 及各自 `.sha256`、`commit.txt`、`key-marker.txt` |
| `linux-source` | `*.tar.zst.part-*`、`*.tar.zst.sha256`、`SHA256SUMS`、`verify.sh`、`PACK-INFO.json`、`*.runtime.json`、`commit.txt` |
| `native-source` | `*.tar.zst.part-*`、`SHA256SUMS`、`WHOLE.sha256`、`verify.sh`、`PACK-INFO.json`、`PROVENANCE.json`、`commit.txt` |
| `windows` | `nova-*-windows-x64.zip` + `.sha256`、`build-report.txt`、`commit.txt`、`key-marker.txt` |
| `macos` | `nova-*-macos-arm64.tar.gz` + `.sha256`、`build-report.txt`、`commit.txt`、`key-marker.txt` |

硬性数量：**AppImage 1 + deb 3 + rpm 4 + arch 1 = 8 个 Linux 分发包**，Windows x64
zip 1，macOS arm64 tar.gz 1。少一个、多一个、或两个 AppImage 都拒绝。

`commit.txt` 必须由构建/验收 job 写入同一个 `GITHUB_SHA`；`assemble` 还会交叉核对
Linux 源码归档 `PACK-INFO.commit` 与原生源码归档 `PROVENANCE.nova_commit`。短 SHA、
别的 commit、缺 `commit.txt` 一律拒绝。

---

## 2. 逐件 SHA256 与扁平附件命名

- 每个最终二进制都必须有 `<文件名>.sha256`，内容必须是它的真实字节；
  文件名/哈希对不上、被调包、被改一个字节都拒绝。
- 两个源码归档各自验证：`SHA256SUMS` 与分卷集合完全一致；`cat 分卷 | sha256sum`
  等于整包 sha256（Linux 用 `<name>.tar.zst.sha256`，原生用 `WHOLE.sha256`）；
  `PACK-INFO` 的 `parts`/`whole_sha256`/大小与文件一致。
- Linux 源码归档必须带 `Nova-x86_64.AppImage.runtime.json`，且
  `appimage_sha256` 等于清单里的 AppImage、`digest_md5.shipped_hex == algorithm_hex`。
- 原生源码归档必须有 `PROVENANCE.json`：`nova_commit`/`nova_version` 与本次一致，
  `overall.release_blocking == false`，Windows/macOS 都没有 `gaps`。没有这个证据、
  或仍 `release_blocking=true`，直接拒绝——**不能用开关跳过**。

扁平化时两边同名的 sidecar 必须共存：

| 原始 | Linux 归档 | 原生归档 |
|---|---|---|
| `SHA256SUMS` | `Nova-<版本>-source.SHA256SUMS` | `native-sources-<版本>.SHA256SUMS` |
| `verify.sh` | `Nova-<版本>-source.verify.sh` | `native-sources-<版本>.verify.sh` |
| `PACK-INFO.json` | `Nova-<版本>-source.PACK-INFO.json` | `native-sources-<版本>.PACK-INFO.json` |
| 整包 sha | `Nova-<版本>-source.tar.zst.sha256` | `native-sources-<版本>.WHOLE.sha256` |

分卷文件名本来就不同（`Nova-…` vs `native-sources-…`），保持不变。两个 `verify.sh`
会被重写为引用**新名字**的 `SHA256SUMS` / `WHOLE.sha256`；`verify --run-verify`
会在临时副本里实际执行它们（含解包与逐文件 `SOURCE-MANIFEST.tsv` 校验），证明
“重命名后还能用”。任何 basename 冲突在装配阶段就失败。

产物：

- `RELEASE-MANIFEST.json`：每个附件的 `release_name`、`sha256`、`size`、`role`、
  `platform`、原文件名、版本、commit、各平台 key marker、两个源码归档的整包 hash。
- `SHA256SUMS.release`：覆盖除它自己以外的每个附件（含 manifest 与
  `verify-release.sh`）。
- `verify-release.sh`：`sha256sum -c SHA256SUMS.release`，接收者只带这一目录即可核。

`verify` 会拒绝清单外的任何附件，并再次用 `sha256sum -c` 核对。

---

## 3. 实际运行报告（草稿门禁）

判据不是“窗口起来了”“`--version` 能出”，也不是任何自报的 `passed: true`；只认
harness 真正写出的报告，并把报告里的**被测字节**绑回**下载的最终包**。

| 播放载体 | 报告 | 绑定 |
|---|---|---|
| Linux `Nova-x86_64.AppImage` | `<包名>.native-smoke.json`（`nova-native-smoke/run/1`） | 同目录 `<包名>.accept.json`（linux-candidate 的 `hashes.json`）：`appimage.sha256` == 清单字节，`smoke.report_sha256` == 报告字节，报告 `run.binary.sha256` == `extracted.apprun_sha256` |
| Windows `nova-<ver>-windows-x64.zip` | `<包名>.windows-smoke.json`（`nova-windows-smoke/run/1`） | 报告 `run.binary.sha256` == **zip 里解出的 `nova-desktop.exe`** 的 sha256（装配时从下载的 zip 直接算，记进 manifest 的 `payload_sha256`） |
| macOS `nova-<ver>-macos-arm64.tar.gz` | `<包名>.native-smoke.json`（`nova-native-smoke/run/1`） | 报告 `run.binary.sha256` == **tar.gz 里解出的 `Nova.app/Contents/MacOS/nova-desktop`** 的 sha256（同上） |

Linux 的 deb/rpm/arch 不再各造一份“报告”（它们没有独立播放运行）；8 个格式由
`assemble` 逐件 sha256/数量校验，播放身份由 AppImage 的 accept 绑定覆盖，gate
报告里会标 `playback: covered-by-appimage-accept`。Windows/macOS 的 exe 绑定是
**从归档字节重新算的**，不是读附件里自报的字段。

必需检查（全部 `ok: true` 且有非空 `detail`）：

- Linux / macOS：`binary_identity, isolation, login, catalog, stream_served,
  session_reported, window_pixels, video_frames, position_advance, frames_change,
  expected_color_phases, not_gui_only_motion, no_secret_leak, platform_evidence`
- Windows（与 `packaging/windows-smoke/driver/evidence.py` 的 `check(...)` 完全一致）：
  `binary_identity, isolation, platform_evidence, window_owned, login, catalog,
  stream_served, session_reported, window_pixels, video_frames, position_advance,
  frames_change, expected_color_phases, not_gui_only_motion, no_secret_leak`

窗口句柄、`--version`、宿主 mpv CLI、`accept.sh` 的 GUI 启动项都**不是**播放证据。
证据目录是严格白名单：只允许上述 `*.native-smoke.json` / `*.windows-smoke.json` /
`*.accept.json`；`accept.log`、截图、控制台文本一律拒绝。

门禁还要求三个平台的 key marker 都是 `"tmdb_key_mode":"builtin"`。正式
Windows/macOS 构建（`native-candidate` job）用 `--key-mode builtin` 并挂
environment；无密钥候选构建不能进正式草稿，缺失 marker 直接拒绝，不猜测、不补假。

---

## 4. 红/绿测试覆盖

`tests/red_green.sh` 在临时目录里生成真 tar/zstd 分卷、真 zip/tar.gz 假包，覆盖：

- 绿：11 个最终包 + 两个源码归档装配、逐件 sha、`--run-verify` 真跑、扁平目录
  `SHA256SUMS.release` 自校验、两边 sidecar 不覆盖且引用已重写。
- 红：少件（7 个包 / 缺 `.sha256` / 缺 `commit.txt` / 缺 `SHA256SUMS` /
  缺 `PROVENANCE` / 缺证据目录）、多件（9 个包 / 两个 AppImage / 多 sidecar /
  白名单外文件）、调包（改字节保 hash）、错 SHA、分卷改一字节、错 commit、
  `PACK-INFO.commit` 不符、runtime digest 不符、`release_blocking=true`、短 commit、
  装配后篡改、扁平目录多文件、重命名后的 `verify.sh` 引用错名。
- 门禁：缺任一播放载体的报告、Windows 报告 exe sha 与 zip 里的 exe 不符、Linux
  accept 绑定的 AppImage/AppRun 不一致、`blocked(2)`、schema 混用、缺
  `window_owned`/`stream_served`、`gui_only`、全桌面截图、拉流不完整、证据目录
  白名单外文件；以及无密钥/缺 key marker 的最终包被拒绝。
- environment：`tests/test_env_probe.py` 用本地合成 HTTP server 覆盖
  `deployment_branch_policy=null`、`protected_branches=true` 代替、`custom=false`、
  多出分支、`type` 缺失、`total_count` 不一致、403/404、连不上等 fail closed。

---

## 5. 真实 key 的前提：ref 限制（environment 分支策略**未配置**）

**所有者决定（2026-12-03）：不给 environment `TMDB key` 配 deployment branch policy。**
原来的 `env-guard`（匿名实时 GET environment 元数据、要求 selected branches/tags 恰好
是 `master` + `v*`）因此移除。`release_assets.py env-probe` 子命令与它的红/绿测试保留，
所有者日后若配置了策略，可以重新接回 workflow。

现在 `env-probe` job 只做 ref 级限制：

- `if:` 只在 `refs/heads/master` 或 `v*` tag 上运行；步骤里再用 `github.ref` /
  `github.ref_type` 核一次，不符就红；
- 分支 / PR dry-run 跳过 `env-probe`，所以 `build`、`build-pkg`、`native-candidate`
  （真实 key 的三个 job）也不会运行；
- 不挂 environment、不引用 secrets、只有 `contents: read`。

**剩余风险（如实记录）**：ref 限制写在 workflow 里，有仓库写权限的人可以在分支上
改 workflow 读到 `TMDB_KEY`。外部 fork 的 PR 拿不到 secrets。TMDB key 本身随 builtin
包公开分发（二进制里可提取），泄露后在 TMDB 后台重新生成即可。其余 key 卫生不变：
不打印值或长度、不进 argv、内联 run 在首个外部命令前 `unset`、只交给
`cargo build --offline --locked`、`key-scope-audit --strict` 阻塞。

### 5.2 Linux AppImage accept 的产物命名映射

`appimage-accept` 调用的真实 CLI 是（以已合入的脚本为准）：

```bash
packaging/linux-candidate/accept-appimage.sh appimage \
  --appimage dist/Nova-x86_64.AppImage \
  --runtime source-inputs/type2-runtime-x86_64 \
  --expected-version 0.1.0 \
  --report-dir "$RUNNER_TEMP/appimage-accept" \
  --key-kind real \
  --git-sha "$GITHUB_SHA"
```

不传 `--require-key`：它会读当前 job 的 `NOVA_TMDB_KEY` 与解包后的二进制比对，
而本 job 不接触 secret；builtin key 由 build 的 `key-marker` 与静态审计负责。
产物只映射两份 JSON，**不上传** `accept-console.txt` / `accept-report.txt` /
`environment.txt` / `appimage-abi.tsv` / 解包树：

| accept 输出 | 上传/证据名 |
|---|---|
| `native-smoke.json` | `evidence/Nova-x86_64.AppImage.native-smoke.json` |
| `hashes.json` | `evidence/Nova-x86_64.AppImage.accept.json` |

### 5.3 workflow 内联 run 的 key 作用域

`audit_key_scope.py --strict` 除了 7 个 `build.sh`/`common.sh`，还会静态扫描
`.github/workflows/*.yml`：凡是 step `env` 里挂了
`NOVA_TMDB_KEY: ${{ secrets.TMDB_KEY }}` 且 `run:` 是内联脚本的步骤，必须在
**首个非内建命令**（grep/curl/awk 等）之前 `unset NOVA_TMDB_KEY`。只含 bash
内建的 “Check TMDB key” 也必须 unset，避免后续子进程继承。
`run: .../build.sh` 或 `${{ matrix.build }}` 的步骤不在这里判断，由
build.sh 自身的隔离块审计。审计仍是纯静态读码，不执行 workflow/附件。

---

## 6. 当前状态

原先列在这里的硬阻塞已逐项处理：environment 分支策略按所有者决定不配（见 §5）；
Windows libmpv 改用 MSYS2 UCRT64，`--require-proven` 在 CI 实跑通过；Windows/macOS
`build.sh` 的 key 作用域已隔离，`audit_key_scope.py --strict` rc=0；Windows/macOS
native-smoke 已在真实 runner 上跑通。正式 Release 是否交付，以 release workflow 在
`v*` tag 上的实际结果和 [release-checklist](../../docs/release-checklist.md) 为准。
