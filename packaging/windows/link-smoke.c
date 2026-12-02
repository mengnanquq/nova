/* SPDX-License-Identifier: GPL-3.0-or-later
 * Copyright (c) 2026 Nova contributors
 *
 * Windows 链接 + 加载冒烟的**最小 C 客户端**（非 Nova：不编译 nova-app、不建窗口、
 * 不加载配置、不联网）。
 *
 * 为什么是 C，而且必须由真实上游 mpv/client.h 编译并链接：
 *   这一步要自检的是「拿到的头文件声明」与「拿到的 mpv.lib + libmpv-2.dll」是不是
 *   同一套 ABI。只有 #include 上游头文件再编译链接，才同时覆盖两边；任何**手写的
 *   FFI 声明**都只能证明“我自己写对了”，证明不了头文件与库一致。
 *   （2026-12-02 的 CI run 46888273578 就是前一版用 Rust 手写 extern，把上游
 *    `unsigned long mpv_client_api_version(void)` 写成两个出参，两个出参永远是 0，
 *    探针读到 0.0 直接 panic——错在探针，不在 libmpv。）
 *
 * 它证明三件事：
 *   1. 上游头文件能被 C 编译器吃下去，且我们按它的声明取到了符号；
 *   2. lib.exe/llvm-dlltool 造出来的 mpv.lib 能被 MSVC 链接器吃下去；
 *   3. libmpv-2.dll 能加载、导出符号解析得到、mpv_create() 返回非空。
 *
 * Nova 自己的链接与运行是另一回事，由 cargo build + accept.sh 独立验收，这里不代劳。
 */
#include <mpv/client.h>
#include <stdio.h>

int main(void)
{
    /* 上游声明：MPV_EXPORT unsigned long mpv_client_api_version(void);
     * 返回值按头文件里的 MPV_MAKE_VERSION() 编码：高 16 位 major、低 16 位 minor。 */
    unsigned long ver = mpv_client_api_version();
    unsigned major = (unsigned)(ver >> 16);
    unsigned minor = (unsigned)(ver & 0xFFFF);
    unsigned hdr_major = (unsigned)(MPV_CLIENT_API_VERSION >> 16);
    unsigned hdr_minor = (unsigned)(MPV_CLIENT_API_VERSION & 0xFFFF);
    mpv_handle *ctx;

    if (major < 2) {
        fprintf(stderr, "link-smoke: libmpv 主版本必须 >= 2，拿到 %u.%u（头文件是 %u.%u）\n",
                major, minor, hdr_major, hdr_minor);
        return 1;
    }
    /* mpv_create() 只建 client 句柄、不初始化播放（mpv_initialize 才会），失败返回 NULL。 */
    ctx = mpv_create();
    if (ctx == NULL) {
        fprintf(stderr, "link-smoke: mpv_create 返回 NULL\n");
        return 1;
    }
    mpv_destroy(ctx);
    printf("link-smoke ok: libmpv %u.%u (header %u.%u)\n",
           major, minor, hdr_major, hdr_minor);
    return 0;
}
