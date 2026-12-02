# Linux 候选 AppImage 验收（packaging/linux-candidate）

本目录只做一件事：对**最终 AppImage**做一次可复用的、红/绿的验收。它不构建产品、
不发布包、不接触任何真实凭据。

| 文件 | 作用 |
|---|---|
| `accept-appimage.sh` | 验收脚本：解包最终 AppImage → runtime 前缀 → ABI → 逐库许可 → AppRun/包内 libmpv → Weston headless 下跑 `packaging/native-smoke/` |
| `tests/run.sh` | 本目录的红/绿测试入口（不编译 Nova、不联网、不碰 `dist/` 与 `target/`） |
| `tests/accept_red_green.sh` | 验收脚本的红/绿对照（夹具树 + 真 libmpv + 桩 smoke） |
| `tests/workflow_policy.sh` | `.github/workflows/linux-candidate.yml` 的口径检查（无密钥/无缓存/只传脱敏报告） |
| `tests/fixture_appdir.sh` | 只给测试用的最小 AppDir 夹具；另造一个**合成 type2 AppImage**（真 ELF runtime + 假解包）来走通 `appimage` 模式管线 |

工作流在 `.github/workflows/linux-candidate.yml`：push 到 `release/integration`，
或手动 `workflow_dispatch`。

---

## 1. 它证明什么 / 不证明什么

| 证明 | 依据 |
|---|---|
| 被测的是**最终 AppImage** | `appimage` 模式先核 type2 魔数（offset 8 = `AI\x02`），再自己 `--appimage-extract`；裸二进制/预先编译的 `nova-desktop` 会被拒绝 |
| AppRun 用的是**包内** libmpv | 在解包树里 `LD_DEBUG=libs <AppRun> --version`，要求 libmpv 的 `calling init` 只有一条且 `readlink -f` 等于 `<root>/usr/lib/libmpv.so.2`；不是看 `ldd` 猜，也不是宿主路径 |
| 播放证据来自 Nova 自己的窗口 | `packaging/native-smoke/` 的 14 项检查：传输层（签名素材逐字节发完）+ 会话层（Started/Progress/Stopped）+ 画面层（Nova `capture` 回读的四象限相位） |
| ABI / runtime 前缀 | `packaging/appimage/abi-gate.sh --check-runtime` 逐 ELF；`runtime_prefix.py` 按 `packaging/source/tools.lock` 的 pin 核对 raw runtime，并复算 `.digest_md5` |
| 逐库许可随包 | `bundled-libraries.txt` 的 4 列/hash ↔ 包内文件 ↔ `third-party-licenses.tsv` 的 5 列/`status=ok`/正文 hash；LICENSE / TMDB NOTICE / logo 与仓库原件逐字节一致 |
| blocked 不会变绿 | native-smoke 退出码 2 时验收退出码也是 2（工作流步骤失败），报告明确写“不算通过” |

| 不证明 | 说明 |
|---|---|
| 真实显示器上屏 / vsync / 撕裂 | 只有 Weston **headless**；没有物理显示器 |
| 硬件解码 / 零拷贝 / 真实出声 / HDR | runner 没有 GPU、声卡；这些仍由真机与 `crates/nova-playback-mpv/tests/live.rs` 覆盖 |
| llvmpipe 一定被用到 | 只有 Weston 日志里出现 `llvmpipe`/`GL renderer` 才算确认；否则报告写“未确认”，不猜 |
| 干净宿主能跑 | `--check-runtime` 在构建机上跑；干净 `ubuntu:24.04` 容器验证仍在 `release.yml` |
| 其他发行版 / 合成器 / 真实片源 / 长时间稳定性 | 一次构建 + 一次 headless 冒烟只覆盖这一个组合 |
| 这是发布包 | 候选链用**公开测试占位符** key，产物不上传、不发布 |

**已知 llvmpipe 风险**：`docs/testing/noble-baseline-acceptance.md` §1.4 记录过
“0.37 + 容器 llvmpipe 软渲染下像素回读时有时无”。如果本验收在 llvmpipe 上判红，
那是真实的观测结果，不能据此断定是产品缺陷，也不能把红改成绿。

---

## 2. 用法

```bash
# 候选链（工作流里就是这一条）：解包最终 AppImage + 全量验收
packaging/linux-candidate/accept-appimage.sh appimage \
    --appimage dist/Nova-x86_64.AppImage \
    --runtime .dev/cache/type2-runtime-x86_64 \
    --expected-version 0.1.0 \
    --report-dir "$RUNNER_TEMP/linux-candidate-accept" \
    --key-kind public-placeholder \
    --require-key \
    --git-sha "$GITHUB_SHA"

# 发布链可以复用：已经解包好（squashfs-root）时只做树级验收 + 冒烟
packaging/linux-candidate/accept-appimage.sh tree \
    --root squashfs-root --appimage-sha256 "$(awk '{print $1}' dist/Nova-x86_64.AppImage.sha256)" \
    --expected-version 0.1.0 --report-dir out/accept --require-key
```

退出码：`0` 通过；`1` 失败 / 不完整；`2` blocked（**不算通过**）；`3` 用法 / 装配。

`--require-key` 只核对“当前 `NOVA_TMDB_KEY` 在解包后的 `nova-desktop` 里存在”，
**不打印值**；候选链的 key 是公开占位符（见 §3），发布链则传真实 key。

只给测试用的开关：`--smoke-script`（替换 native-smoke 入口）、`--no-weston`
（调用方自己提供 Wayland socket）、`--keep-work`（保留临时目录，不要上传）。
测试还可以用 `NOVA_LINUX_CANDIDATE_TOOLS_LOCK` 指向夹具 `tools.lock` 来隔离
`type2-runtime` 的 pin；**正式链不要设**，必须读 `packaging/source/tools.lock`。

报告目录（工作流只上传这些）：
`accept-report.txt`、`hashes.json`、`appimage-abi.tsv`、`native-smoke.json`、
`runtime-prefix.json`、`environment.txt`、`accept-console.txt`（控制台摘要）。
绝对路径会被替换成 `<work>/<root>/<appimage>/<runtime>`。

---

## 3. 候选链的 key：公开测试占位符

`packaging/appimage/build.sh` 要求 `NOVA_TMDB_KEY` 非空（发布包内置 key），
`crates/nova-app/build.rs` 要求形状是 **32 位十六进制**（或 `eyJ` 开头的 v4 令牌）。
候选工作流因此使用公开常量：

```
0123456789abcdef0123456789abcdef
```

- 它与 `packaging/appimage/tests/` 里的假 key 常量一致；是**测试占位符，不是 TMDB
  凭据**；
- 不接 `secrets`、不挂 `environment`、不读取任何环境里的真实 key；
- 包里内置的就是这串公开值，因此候选产物**只用于 CI 红绿**，不上传、不发布；
- 带真实 key 的发布构建仍走 `release.yml` 的受保护 environment。

`--key-kind public-placeholder` 会把这句写进验收报告，避免报告被误读成发布验证。

---

## 4. 显示：Slint / Wayland / Weston 版本与系统包

- **Slint 1.19 + winit 0.30**：设置了 `WAYLAND_DISPLAY` 时走 Wayland；验收脚本还会
  `unset DISPLAY`，避免落到 X11。X11 不在支持范围（native-smoke 也会 blocked）。
- **合成器**：Ubuntu 24.04 noble 自带的 **weston 13.x**，`--backend=headless-backend.so
  --width=1280 --height=720 --idle-time=0`。`accept-appimage.sh` 会核对
  `weston --version` 主版本是 13，否则失败——不在未验证的组合上悄悄放绿。
- **GL**：`LIBGL_ALWAYS_SOFTWARE=1` 只给 weston 进程；Nova 进程不继承这个变量
  （native-smoke 只保留显示相关变量）。llvmpipe 只在 weston 日志出现时才算确认。
- **系统包**（工作流里）：
  - 构建：`pkg-config libmpv-dev libclang-dev libdbus-1-dev libfontconfig1-dev
    libxkbcommon-dev libwayland-dev`；
  - 工具：`file`（appimagetool 自检）、`ocl-icd-libopencl1`（libOpenCL 宿主依赖）、
    `binutils`（readelf/nm）；
  - 显示 / 软渲染：`weston libegl1 libegl-mesa0 libgl1-mesa-dri libgles2 libgl1
    libglx0 libopengl0 libwayland-egl1 libdrm2 libgbm1 libvulkan1`；
  - 运行：`libasound2t64 libpulse0 fonts-noto-cjk`。
  - 不装 `squashfs-tools`：appimagetool 自带静态 mksquashfs。

---

## 5. 红 / 绿测试

```bash
packaging/linux-candidate/tests/run.sh
```

`accept_red_green.sh` 需要 `cc`、`pkg-config mpv`、真 `libmpv.so.2` 与 `binutils`；
缺任何一个都 **FAIL（不跳过）**。它覆盖：

- 绿：AppRun 解析包内 libmpv + 许可齐全 + smoke 通过；报告无绝对路径；
  另有一个 `appimage` 模式绿：合成 type2 AppImage 走通“type2 魔数 → 解包 →
  runtime 前缀 → 树级检查 → smoke”，并核 `hashes.json` 里的 sha256/pin；
- 红：AppRun 回落宿主 libmpv / 指向诱饵库；`--require-key` 缺 key / 二进制里没有 key；
  许可正文缺失 / 清单 hash 被改；smoke blocked(2)、证据不通过(1)、报告 sha 不是本次 AppRun；
  smoke 入口不存在；裸二进制不是 type2 AppImage；runtime pin 不一致；
  `NOVA_SKIP_BUILD=1`；没有 Wayland（blocked）。

合成 AppImage 只证明**验收脚本的管线**（魔数、解包、pin 比对、树级检查）会正确
放行/拦截，不验证 appimagetool 的打包算法；后者由
`packaging/appimage/tests/runtime_prefix_real_appimagetool.sh` 用真实工具回归。

`workflow_policy.sh` 用文本级检查钉住：触发分支、`ubuntu-24.04`、无 `secrets.`、
不挂 `environment`、无缓存 action、占位符常量一致且形状合法、`--require-key`、
upload-artifact 白名单里没有 AppImage / `dist/` / `target/`，也没有发布动作。

---

## 6. 失败时怎么读

- **退出码 2 / 报告写 blocked**：环境能力不足（没有 Wayland、weston 起不来、
  native-smoke 报 blocked）。**不是通过**，工作流会红。
- **退出码 1 / 报告写失败**：逐条看报告里的“失败原因”：
  - “不是包内” → AppRun 没有把 `LD_LIBRARY_PATH` 指向包内 `usr/lib`，或解包树不完整；
  - “逐库许可复核失败” → 某个捆绑库缺正文、hash 不符，或有库没登记进清单；
  - “runtime 前缀核验失败” → raw runtime 与 `tools.lock` pin 不符，或最终包前缀被改动；
  - “ABI 门禁失败” → 逐 ELF 读不到符号版本，或超过 noble 上限 / NEEDED 闭包缺失；
  - “native-smoke 证据不通过” → 读 `native-smoke.json` 的 `verdict.reasons`
    （窗口像素、拉流、会话、四象限相位、冻结帧……）。
- **退出码 3**：用法 / 装配（参数、临时目录、进程启动）。

临时目录（解包树、weston 日志、smoke 临时根）默认在退出时删除；`--keep-work`
只为排障，保留的东西**不要上传**。
