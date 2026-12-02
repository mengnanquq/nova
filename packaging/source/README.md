# packaging/source

逐库许可证与对应源码归档工具。接口、产物、fail-closed 规则、测试和剩余事项见
[`docs/release-sources.md`](../../docs/release-sources.md)。

快速入口：

```bash
packaging/source/collect.sh --version <ver> --manifest <bundled-libraries.txt> \
  --binary <nova-desktop> --runtime-file <raw type2-runtime ELF> \
  --out dist/source --volume-size 1900M
```

测试：

```bash
for t in packaging/source/tests/*.sh; do bash "$t"; done
```

除 `apt_source_noble.sh` / `collect_e2e.sh`（docker + 网络）和 `runtime_type2.sh`
（需要本机已有 AppImage，否则跳过）外，其余离线。`--work` 是父目录，工具只在其中
创建私有 `work.XXXXXX`；绝不删除调用方给的父目录。
