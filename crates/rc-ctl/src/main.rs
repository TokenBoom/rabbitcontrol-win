//! `rcctl.exe` — RabbitControl Windows 原生 Agent 命令行工具入口。

#![deny(unsafe_code)]
#![deny(missing_docs)]

fn main() -> std::process::ExitCode {
    rc_ctl::run_windows_cli()
}
