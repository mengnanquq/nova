// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Nova contributors
//
// 链接 + 运行冒烟：证明「拿到的 libmpv 能被 MSVC 链接器吃下去，而且 DLL 真能加载」。
//
// 为什么需要它：mpv 的 Windows 开发包给的是 GNU 格式的 `libmpv.dll.a`，而本项目走
// `x86_64-pc-windows-msvc`（默认工具链，避免去找 MinGW）。两者能不能互通没有在本机
// 验证过的依据，所以在花几分钟编译整个 nova-app **之前**先用 30 行程序试一遍：
//   1. rustc 链接 `-l mpv` 成功 → 导入库格式被接受；
//   2. 跑起来打印 client API 版本 → `libmpv-2.dll` 找得到、导出符号解析得到；
//   3. `mpv_create()` 返回非空 → DLL 不只是「能加载」，核心入口真的可用。
// 三种导入库候选（上游 .dll.a 改名 / llvm-dlltool / MSVC lib.exe）逐个试到能跑为止。
//
// 只调用 libmpv 的 C API，不建窗口、不加载配置、不联网（`mpv_create` 不初始化，安全）。

use std::ffi::c_void;

extern "C" {
    fn mpv_client_api_version(major: *mut i64, minor: *mut i64) -> i64;
    fn mpv_create() -> *mut c_void;
    fn mpv_destroy(ctx: *mut c_void);
}

fn main() {
    let (mut major, mut minor) = (0i64, 0i64);
    // SAFETY: 两个出参都指向本帧的局部变量；mpv 只写不读，签名与 client.h 一致。
    let abi = unsafe { mpv_client_api_version(&mut major, &mut minor) };
    if major < 2 {
        panic!("libmpv 主版本必须 >= 2，拿到 {major}.{minor}");
    }
    // SAFETY: mpv_create 失败时返回 NULL，这里判空后再用；不初始化就销毁是允许的。
    let ctx = unsafe { mpv_create() };
    if ctx.is_null() {
        panic!("mpv_create 返回 NULL");
    }
    unsafe { mpv_destroy(ctx) };
    println!("link-smoke ok: libmpv {major}.{minor} (abi {abi})");
}
