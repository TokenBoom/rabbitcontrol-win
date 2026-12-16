//! RabbitControl Windows 后台服务（Session 0 LocalSystem）与 Session N 极简桌面辅助器（`desktop-helper`）。
//!
//! # 子命令
//!
//! ```text
//! rc-daemon run                                # SCM 服务入口（Session 0，勿手动运行）
//! rc-daemon desktop-helper --session <sid>     # Session N LocalSystem 极简采集/输入沙盒（由 daemon 拉起）
//! rc-daemon install                            # 幂等注册或更新服务（AUTO_START + 崩溃重启策略，需管理员）
//! rc-daemon uninstall                          # 停止并删除服务
//! rc-daemon start | stop                       # 启动 / 停止服务
//! rc-daemon setup                              # 一键幂等装启 + SoftwareSASGeneration + 防火墙
//! rc-daemon teardown [--purge]                 # 停卸服务（--purge 同时清空 HKLM\SOFTWARE\RabbitControl）
//! rc-daemon status                             # SCM 状态 / 管道探测
//! rc-daemon ping                               # 管道探测（服务在跑才可达）
//! ```

#![allow(unsafe_code)] // 入口 PerMonitorV2 DPI 声明

mod auth_service;
mod auth_storage;
mod desktop_helper;
mod firewall;
mod protocol;
mod registry;
mod security;
mod service;
mod supervisor;
mod updater;
mod vdd;
mod vdd_setup;

use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("run") => {
            if let Err(err) = service::run_service() {
                tracing::error!("{err}");
                std::process::exit(1);
            }
        }
        Some("desktop-helper") => {
            // 入口第一行双保险声明 PerMonitorV2（配合 build.rs 嵌入的 app.manifest），绝不调用 register_all()
            unsafe {
                let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            }
            let Some(session_id) = parse_session_arg(&args[2..]) else {
                eprintln!("用法：rc-daemon desktop-helper --session <session_id>");
                std::process::exit(2);
            };
            if let Err(err) = desktop_helper::run_desktop_helper(session_id) {
                tracing::error!("[desktop-helper] 异常退出：{err}");
                std::process::exit(1);
            }
        }
        Some("install") => report(service::install()),
        Some("uninstall") => report(service::uninstall()),
        Some("start") => report(service::control(true)),
        Some("stop") => report(service::control(false)),
        Some("status") => report(service::status()),
        Some("setup") => report(service::setup()),
        Some("teardown") => {
            let purge = args.iter().skip(2).any(|arg| arg == "--purge");
            report(service::teardown(purge));
        }
        Some("vdd-install") => {
            let Some(path) = args.get(2) else {
                eprintln!("用法：rc-daemon vdd-install <installer_path>");
                std::process::exit(2);
            };
            report(vdd_setup::cli_vdd_install(path));
        }
        Some("vdd-uninstall") => match vdd_setup::cli_vdd_uninstall() {
            Ok(outcome) => {
                if let Some(detail) = outcome.detail {
                    println!("{detail}");
                } else {
                    println!("完成");
                }
                if outcome.reboot_required {
                    std::process::exit(3010);
                }
            }
            Err(err) => {
                eprintln!("失败：{err}");
                std::process::exit(1);
            }
        },
        Some("ping") => match rc_appcore::daemon_ipc::call(r#"{"op":"ping"}"#, 3_000) {
            Ok(reply) => println!("pong：{reply}"),
            Err(err) => {
                println!("ping 失败：{err}");
                std::process::exit(1);
            }
        },
        Some("--version") | Some("-V") => {
            println!("rc-daemon {}", env!("CARGO_PKG_VERSION"));
        }
        None => {
            println!(
                "rc-daemon {}（缺省子命令）\n用法：run / desktop-helper --session <id> / install / uninstall / start / stop / setup / teardown [--purge] / status / ping",
                env!("CARGO_PKG_VERSION")
            );
        }
        Some(unknown) => {
            eprintln!(
                "rc-daemon {}（未知子命令：{unknown}）\n用法：run / desktop-helper --session <id> / install / uninstall / start / stop / setup / teardown [--purge] / status / ping",
                env!("CARGO_PKG_VERSION")
            );
            std::process::exit(2);
        }
    }
}

fn parse_session_arg(rest: &[String]) -> Option<u32> {
    let mut i = 0usize;
    while i < rest.len() {
        if rest[i] == "--session" {
            return rest.get(i + 1).and_then(|s| s.parse::<u32>().ok());
        }
        if let Some(v) = rest[i].strip_prefix("--session=") {
            return v.parse::<u32>().ok();
        }
        i += 1;
    }
    None
}

fn report(result: Result<(), String>) {
    match result {
        Ok(()) => println!("完成"),
        Err(err) => {
            println!("失败：{err}");
            std::process::exit(1);
        }
    }
}
