# packaging/native-sources

Windows / macOS 原生 libmpv 二进制的**对应源码 + 许可证**归档工具。接口、证据等级、
当前缺口与发布集成见 [`docs/native-sources.md`](../../docs/native-sources.md)。

```bash
# 正式发布前（需要网络；3 核 / 6 GiB 上限由包装脚本设置）
packaging/native-sources/collect.sh \
  --lock packaging/native-sources/sources.lock \
  --platform all \
  --out dist/native-sources \
  --volume-size 1900M

# 源码不完整（Windows 目前如此）时拒绝产出：
packaging/native-sources/collect.sh ... --require-proven
```

测试（离线，使用 tests/make_fixture.py 生成的假二进制/假 tarball）：

```bash
for t in packaging/native-sources/tests/*.sh; do
  [ "$(basename "$t")" = common.sh ] || bash "$t"
done
```

`collect.py` 只读取并归档上游文件，**绝不执行**上游构建脚本；`sources.lock` 里的
每个源码/补丁都要求完整 40 位提交（或版本）+ tarball sha256。GitHub/GitLab 按需
生成的 `archive/<rev>.tar.gz` 另锁 `content_sha256`（字节可能变、内容不变）；
用 `python3 packaging/native-sources/collect.py digest <archive>` 打印两个摘要。
