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

## 5. environment `TMDB key` 的实时只读核验（真实 key 的硬前提）

**environment 名字不等于保护。** 已知问题：`GET /repos/{owner}/{repo}/environments/TMDB%20key`
曾返回 `deployment_branch_policy: null`、`protection_rules: []`——任何能推分支的人
都能让挂了这个 environment 的 job 拿到真实 key。

现在的做法不是“执行人写一份 90 天有效的 JSON”，而是每次正式运行**实时只读**核验：

- `GET .../environments/TMDB%20key` 必须 200；
- `deployment_branch_policy.custom_branch_policies` 必须 `true`；
- `deployment_branch_policy.protected_branches` 必须 `false`（**禁止**用
  protected branches 代替 selected branches/tags）；
- `GET .../deployment-branch-policies` 分页读全，`total_count` 与条目数一致，
  每条必须有合法 `type`（`branch`/`tag`），最终**恰好**是
  `{"name":"master","type":"branch"}` + `{"name":"v*","type":"tag"}`；
- 非 200、字段缺失/歧义、分页不一致、连不上 → fail closed，所有真实 key job
  不进入 environment。

CI 的 `env-guard` job 只申请 `contents: read`，不申请 `administration`/
`environments` 写权限，并且用 `env -u GH_TOKEN -u GITHUB_TOKEN` 运行核验，不把
任何 token 交给这一步。核验只在 `master` 与 `v*` tag 上运行；分支/PR 的 dry-run
会跳过 `env-guard`/`env-probe`，因此 `build`、`build-pkg`、`native-candidate`
（真实 key 的三个 job）也不会运行。

所有者需要在 GitHub 上配置：

1. Settings → Environments → `TMDB key`；
2. Deployment branches and tags → **Selected branches and tags**（不要用 “No restriction”/“Protected branches only”）；
3. 添加 branch `master`，添加 tag `v*`；除此之外**不要**加任何 branch/tag；
4. 保存后可在本地只读复核：

```bash
gh api "repos/$OWNER/$REPO/environments/TMDB%20key" \
  --jq '{name, deployment_branch_policy, protection_rules}'
gh api "repos/$OWNER/$REPO/environments/TMDB%20key/deployment-branch-policies" \
  --jq '.branch_policies[] | {name, type}'
```

> 元数据读不到就阻塞；**不要**为了“先跑起来”把真实 `TMDB_KEY` 放进任何分支
> dry-run 或候选 job。

### 5.1 匿名只读实测（2026-12）

`env-guard` 不传 token，靠匿名 GET。实测结果：

```text
# 公共仓库 mengnanquq/nova
GET https://api.github.com/repos/mengnanquq/nova/environments/TMDB%20key
→ HTTP 200；deployment_branch_policy=null，protection_rules=[]
GET .../environments/TMDB%20key/deployment-branch-policies?per_page=100&page=1
→ HTTP 404

# 对比：已配置 custom policy 的公共仓库（证明 404 不是匿名鉴权失败）
GET https://api.github.com/repos/rust-lang/rust/environments/bors/deployment-branch-policies
→ HTTP 200，能读到 branch_policies
GET .../rust-lang/rust/environments/publish-crates-io/deployment-branch-policies
→ HTTP 200，能读到 {"name":"main","type":"branch"}
```

结论：本仓库的 404 是因为 `deployment_branch_policy` 为 `null`（没有 policy 可列），
不是匿名不可读；GitHub 对此接口的读取不要求 `actions:read`，也不需要把
`GITHUB_TOKEN` 交给这一步。若未来匿名被收紧，`env-probe` 会把非 200 当失败
（fail closed），不会退化成“读不到就放行”。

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

## 6. 当前硬阻塞（如实拒绝，不补假数据）

1. **environment 未配置 selected branches/tags**：本仓库实测
   `deployment_branch_policy=null`，`env-guard` 实时核验红；真实 key 不使用，
   `build`/`build-pkg`/`native-candidate` 全部不运行。
2. **Windows 来源/驱动阶段仍未收口**：`packaging/native-sources` 的
   `PROVENANCE.json` 仍会 `release_blocking=true`，`--require-proven` 拒绝产出；
   `native-source` job 因此红。
3. **Windows/macOS build.sh 仍有 key 环境暴露**：静态审计（纯读码，不执行）
   确认 appimage/deb/rpm/arch 已用 `TMDB_KEY_RAW` / `NOVA_KEY_SAVE` + `unset`
   隔离；Windows 仍在 L200/L227/L240/L271、macOS 仍在 L176/L192/L231 把
   `NOVA_TMDB_KEY` 留在下载/解压子进程环境里。`key-scope-audit` 现在是**阻塞**
   job（没有 `continue-on-error`），这些暴露点会让发布 workflow 真实红。需要
   packager 按同一隔离块修，不能放宽 secret，也不能把审计改回只观测。
4. **macOS runner 的 WindowServer / native-smoke**：没有会话时 blocked(2)，不冒充通过。
5. **port-pack 的 accept/harness/key_scope 尚未合并**：本 release workflow 不依赖
   它的 CI；如果后续把 port-pack 产物接进 Release，必须按同一证据契约重跑。
6. **接口契约**：`packaging/windows-smoke` 与 `packaging/linux-candidate` 已合入
   `origin/release/integration`；workflow 按它们的真实 CLI 调用。未在真实
   Windows/macOS runner 上跑通前，**不得宣称已交付** 正式 Release。
