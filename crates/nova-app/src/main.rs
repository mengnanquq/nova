// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! `nova-desktop` 入口：初始化日志、解析参数、把错误翻译成人话。
//!
//! UI、网络、数据库的装配都在 `nova_app` 库里；这里只做进程级的事。

use std::process::ExitCode;

fn main() -> ExitCode {
    // 日志默认只到 `warn`：正常启动不该被图片/刷新日志淹没。带 reload，调试通道的
    // `{"cmd":"log",...}` 才能在运行中改过滤（见 `nova_app::logging`）。
    nova_app::logging::init();
    let argv: Vec<String> = std::env::args().skip(1).collect();
    match nova_app::run(argv) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // 参数不对时先给 USAGE：只报一句「未知选项」等于让用户去猜还有什么。
            if error.is_usage() {
                eprint!("{}", nova_app::args::USAGE);
                eprintln!();
            }
            eprintln!("错误：{error}");
            if let Some(hint) = error.hint() {
                eprintln!("下一步：{hint}");
            }
            ExitCode::from(error.exit_code())
        }
    }
}
