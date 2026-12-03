# packaging/native-sources

Windows / macOS 原生 libmpv 二进制的**对应源码 + 许可证**归档工具。接口、证据等级、
当前缺口与发布集成见 [`docs/native-sources.md`](../../docs/native-sources.md)。

- **Windows**：供应商是 MSYS2 UCRT64（2026-12-03 项目所有者接受）。`sources.lock`
  的 `[platforms.windows]` 只引用 `windows-provider/provider.lock.json` 及其
  `provider_sha256`；`collect.py` 调用 `windows-provider/fetch.py --sources
  --require-sources`，把它的 **facts** 映射成平台结论。
- **macOS**：仍按 release 元数据 + 构建记录（`packages.lock.nix`）逐项对账。

```bash
# 正式发布前（需要网络；3 核 / 6 GiB 上限由包装脚本设置）
packaging/native-sources/collect.sh \
  --lock packaging/native-sources/sources.lock \
  --platform all \
  --out dist/native-sources \
  --volume-size 1900M

# 发布门禁：任一事实不成立就失败、不产出归档（不许开关跳过）
packaging/native-sources/collect.sh ... --require-proven
```

测试（全部离线：假二进制/假 tarball + 假 `.pkg.tar.zst`、真 gpg 签名、本地 git）：

```bash
for t in packaging/native-sources/tests/*.sh; do
  [ "$(basename "$t")" = common.sh ] || bash "$t"
done
bash packaging/native-sources/windows-provider/tests/run.sh
```

`collect.py` 只读取并归档上游文件，**绝不执行**上游构建脚本；`sources.lock` 里的
每个源码/补丁都要求完整 40 位提交（或版本）+ tarball sha256。GitHub/GitLab 按需
生成的 `archive/<rev>.tar.gz` 另锁 `content_sha256`（字节可能变、内容不变）；
用 `python3 packaging/native-sources/collect.py digest <archive>` 打印两个摘要。

Windows 供应商侧的细节（VCS 源怎么按 makepkg 的算法取、已知偏差、facts 的四项）
见 [`windows-provider/README.md`](windows-provider/README.md) 与
[`docs/native-sources.md`](../../docs/native-sources.md) §4。
