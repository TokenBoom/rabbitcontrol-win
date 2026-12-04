//! `rabbitcontrol.exe`：发布包里给用户双击的启动器（图形程序，自己没有任何窗口）。
//!
//! 它只做一件事：拉起同目录的 `rabbitcontrol-win.exe`（带上原样的参数），然后自己退出。
//! 主程序找不到或起不来时弹系统提示框说明，不悄悄退出。
//!
//! 主程序自己也是图形程序，双击它不会带出控制台窗口；启动器留着是因为已安装的开始菜单 /
//! 桌面快捷方式指向它。

#![windows_subsystem = "windows"]

use std::path::PathBuf;

use windows58::core::{w, PCWSTR};
use windows58::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR};

/// 主程序（与本启动器同目录）。
const MAIN_EXE: &str = "rabbitcontrol-win.exe";

fn main() {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from(MAIN_EXE));
    let main = exe
        .parent()
        .map(|dir| dir.join(MAIN_EXE))
        .unwrap_or_else(|| PathBuf::from(MAIN_EXE));
    if let Err(err) = launch(&main) {
        report(&format!(
            "找不到或无法启动 {}。\n\n请把启动器和主程序放在同一个目录里。\n\n{err}",
            main.display()
        ));
        std::process::exit(1);
    }
    // 不等主程序：启动器只是个跳板，任务管理器里不该多挂着一个进程
}

/// 起主程序：参数原样带过去。
fn launch(main: &std::path::Path) -> Result<(), String> {
    std::process::Command::new(main)
        .args(std::env::args_os().skip(1))
        .spawn()
        .map(|_| ())
        .map_err(|err| format!("启动失败：{err}"))
}

/// 出错时的提示框（启动器没有控制台，`eprintln!` 没人看得见）。
fn report(message: &str) {
    let text: Vec<u16> = format!("{message}\0").encode_utf16().collect();
    // SAFETY: 字符串以 0 结尾，调用期间一直有效。
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            w!("RabbitControl"),
            MB_ICONERROR,
        )
    };
}
