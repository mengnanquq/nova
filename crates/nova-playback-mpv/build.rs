// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! libmpv 的原生链接（Windows / macOS 需要显式搜索路径；Linux 保持原样）。
//!
//! `libmpv2-sys` 的 build.rs 只做一件事：`cargo:rustc-link-lib=mpv`。它**不发搜索路径**，
//! 于是在 Linux 上靠发行版装到默认目录的 `libmpv.so` 就能链上，而 Windows/macOS 上
//! 链接器根本不知道 `mpv.lib` / `libmpv.dll.a` / `libmpv.dylib` 放在哪，最后只给一句
//! `cannot find -lmpv`。
//!
//! 这个 build.rs 因此只做两件**不改任何语义**的事：
//!
//! 1. 把 `NOVA_MPV_LIB_DIR`（如果设了）加成 `-L` 搜索路径——三平台通用，Linux 上不设就
//!    和以前完全一样；
//! 2. 在 Windows/macOS 上额外检查目录里到底有没有对应平台的 libmpv 产物，没有就
//!    `cargo:warning` 说清缺什么、该设哪个环境变量（链接失败会紧接在后面发生，这条
//!    警告是给维护者的第一条线索）。
//!
//! `-L` 能传到最终消费方（`nova-app` 的二进制与各集成测试）的前提是 `-l mpv` 是**动态**
//! 库、由 rustc 在最终链接时解析——`libmpv2-sys` 正好是这么发的；静态 libmpv 会在
//! `libmpv2-sys` 自己那一步就解析失败，依赖方的 `-L` 帮不上（实测见
//! `docs/playback-platforms.md` §4）。
//!
//! 不做的事（每一条都会让"能不能播"变成不可解释的黑盒）：
//!
//! - 不打印 `cargo:rustc-link-lib=mpv`（那是 `libmpv2-sys` 的职责，重复加会放大链接错误）；
//! - 不探测 `pkg-config`（Linux 上现在也不探，探了会改变 Linux 的既有行为）；
//! - 不下载、不编译 libmpv（分发由 `packaging/` 与 runner 那一侧负责）。

use std::path::PathBuf;

/// 环境变量名：libmpv 的库目录（含 `mpv.lib` / `libmpv.dll.a` / `libmpv.dylib`）。
const LIB_DIR_ENV: &str = "NOVA_MPV_LIB_DIR";

/// 各平台上"能链接的 libmpv 文件名"。MSVC 用 `mpv.lib`（部分发行包叫 `libmpv.lib`），
/// GNU 工具链用 `libmpv.dll.a`（或直接的 `libmpv.a`），macOS 用 `libmpv.dylib`（静态分发
/// 时是 `libmpv.a`）。这里只用来判定"目录里到底有没有东西"，不影响怎么链。
fn candidates(target_os: &str) -> &'static [&'static str] {
    match target_os {
        "windows" => &["mpv.lib", "libmpv.lib", "libmpv.dll.a", "libmpv.a"],
        "macos" => &["libmpv.dylib", "libmpv.a"],
        _ => &["libmpv.so"],
    }
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed={LIB_DIR_ENV}");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let Some(dir) = std::env::var_os(LIB_DIR_ENV).map(PathBuf::from) else {
        // 未设置：Linux/macOS 走链接器默认搜索路径（发行版装在 /usr/lib 的情况），与改动前一致。
        // Windows 上有 HOME 之类没有默认路径可依赖，这里把话说清楚，免得只看到一句 -lmpv 失败。
        if target_os == "windows" {
            println!(
                "cargo:warning=没有设置 {LIB_DIR_ENV}：链接器会在默认搜索路径里找 mpv.lib。\
                 从官方包分发 libmpv 时需要把它设成含 mpv.lib（MSVC）或 libmpv.dll.a（GNU）的目录"
            );
        }
        // macOS 不提示：Homebrew 的 `/opt/homebrew/lib`、`/usr/local/lib` 本来就在 clang 默认
        // 搜索路径里，每次构建都刷一条警告只会变噪音（运行期 rpath 由 runner 负责）。
        return;
    };

    if dir.as_os_str().is_empty() {
        println!("cargo:warning={LIB_DIR_ENV} 是空字符串，忽略");
        return;
    }
    if !dir.is_dir() {
        println!(
            "cargo:warning={LIB_DIR_ENV}={} 不是目录；链接会失败",
            dir.display()
        );
        return;
    }

    // `-L` 只针对本 crate 的链接，不会改依赖的搜索顺序。
    println!("cargo:rustc-link-search=native={}", dir.display());

    let names = candidates(&target_os);
    let found = names.iter().any(|name| dir.join(name).is_file());
    if !found && target_os != "linux" {
        println!(
            "cargo:warning={} 里找不到 {}（需要 {}）；链接会失败",
            dir.display(),
            names.join(" / "),
            LIB_DIR_ENV
        );
    }

    // macOS 的 dylib 不会自动被 dyld 找到：本 crate 的测试/示例用 `-rpath` 指过去，
    // 产品二进制的 rpath 由 runner / 打包那一步加（`@loader_path/../Frameworks` 或
    // 指向这里的绝对路径）。`rustc-link-arg` 只影响本 crate 自己的目标，不会泄漏给别人。
    if target_os == "macos" {
        let rpath = format!("-Wl,-rpath,{}", dir.display());
        println!("cargo:rustc-link-arg-tests={rpath}");
        println!("cargo:rustc-link-arg-benches={rpath}");
        println!("cargo:rustc-link-arg-examples={rpath}");
    }

    // 目录存在但产物不在：把目录里看起来相关的东西列出来，省掉一次猜。
    if !found {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            let mut related: Vec<String> = entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.contains("mpv"))
                .collect();
            related.sort();
            if !related.is_empty() {
                println!(
                    "cargo:warning={} 里与 mpv 相关的文件：{}",
                    dir.display(),
                    related.join(", ")
                );
            }
        }
    }
}
