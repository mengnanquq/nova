#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# macOS 平台工具的**测试桩**（lipo / otool / codesign / file / shasum）。
#
# 本仓库的测试要能在没有 macOS SDK 的机器上红/绿：这些工具只在 accept.sh 的
# 架构 / 闭包 / 签名检查里被调用，桩按“最诚实的最小实现”回答，不碰真实工具、
# 不写源码树，只进**调用方自己**的 PATH（`make_platform_stubs <dir>` 由调用方
# 自己把 <dir> 放到 PATH 前面）。
#
# 用法（在测试脚本里）：
#   . packaging/macos/tests/platform_stubs.sh
#   make_platform_stubs "$TMP/bin"
#   export PATH="$TMP/bin:$PATH"
#   ……然后跑 accept.sh……

make_platform_stubs() {
    local dir="$1"
    mkdir -p "$dir"

    cat >"$dir/shasum" <<'EOF'
#!/usr/bin/env bash
# macOS 上有 /usr/bin/shasum（保留 -a 256）；Linux 上没有，翻译成 sha256sum。
if [ -x /usr/bin/shasum ]; then exec /usr/bin/shasum "$@"; fi
args=()
while [ $# -gt 0 ]; do
    case "$1" in
    -a) shift 2 ;;
    *) args+=("$1"); shift ;;
    esac
done
exec sha256sum "${args[@]}"
EOF

    cat >"$dir/lipo" <<'EOF'
#!/usr/bin/env bash
echo "arm64"
EOF

    cat >"$dir/file" <<'EOF'
#!/usr/bin/env bash
# 只把被测可执行文件报成 Mach-O，其余当文本（bash 3.2 没有 ${@: -1}，手写取最后一个）。
last=""
for a in "$@"; do last="$a"; done
case "$(basename "$last")" in
nova-desktop) echo "Mach-O 64-bit executable arm64" ;;
*) echo "ASCII text" ;;
esac
EOF

    cat >"$dir/otool" <<'EOF'
#!/usr/bin/env bash
# 与真 otool 同形：-D / -L 都先回「<path>:」标题行；这里无依赖、无 install id，
# 所以只有标题行。（旧桩 -D 回不带冒号的路径，会被当成绝对路径 id。）
case "$1" in
-L | -D) echo "$2:" ;;
*) echo "$2:" ;;
esac
EOF

    cat >"$dir/codesign" <<'EOF'
#!/usr/bin/env bash
case "$1" in
--verify) exit 0 ;;
-dv)
    echo "Executable=/tmp/Nova.app/Contents/MacOS/nova-desktop"
    echo "Signature=adhoc"
    ;;
esac
exit 0
EOF

    chmod +x "$dir"/*
}
