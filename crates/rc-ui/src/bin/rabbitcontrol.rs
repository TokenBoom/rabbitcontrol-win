//! `rabbitcontrol.exe`：发布包里给用户双击的启动器（图形程序，自己没有任何窗口）。
//!
//! 它只做一件事：给同目录的 `rabbitcontrol-win.exe` 开一个**看不见的新控制台**（带上原样的
//! 参数，继承工作目录和环境），然后自己退出。
//!
//! # 为什么要多这一个程序
//!
//! 主程序是控制台程序，而且得是：core 的信令心跳会起 `ipconfig` 这类命令行程序，进程里
//! 有控制台它们就不另开窗口（没有的话每次心跳闪一个黑框；原因写在 `rc-host-win` 的
//! `main.rs` 里）。可这样直接双击主程序就会带出一个黑色控制台窗口。经这个启动器拉起，
//! 主程序拿到的是看不见的控制台：既不闪黑框，也没有多余的窗口。
//!
//! # 为什么是 `CREATE_NEW_CONSOLE` + `SW_HIDE`，不是 `CREATE_NO_WINDOW`
//!
//! 实测（Windows 11，默认终端是 Windows Terminal）：父进程自己没有控制台时，用
//! `CREATE_NO_WINDOW` 新开的控制台会被 Windows Terminal 先接手再放手——主程序启动的瞬间闪出
//! 一个终端窗口（约 200 毫秒）。`CREATE_NEW_CONSOLE` 配上 `STARTF_USESHOWWINDOW` / `SW_HIDE`
//! 则是从一开始就隐藏的，整个过程 0 个可见窗口（对照：不用启动器直接起主程序，每次
//! `ipconfig` 闪一个）。所以这里不走 `std::process::Command`（它设不了 `SW_HIDE`），直接调
//! `CreateProcessW`。
//!
//! 调试或用命令行参数（`--connect-probe`、`--version`）时直接跑 `rabbitcontrol-win.exe`，
//! 控制台正好用来看输出。主程序不在或起不来时弹系统提示框说明，不悄悄退出。

#![windows_subsystem = "windows"]

use std::path::PathBuf;

use windows58::core::{w, PCWSTR};
use windows58::Win32::Foundation::{CloseHandle, HANDLE};
use windows58::Win32::System::Threading::{
    CreateProcessW, CREATE_NEW_CONSOLE, PROCESS_INFORMATION, STARTF_USESHOWWINDOW, STARTUPINFOW,
};
use windows58::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, SW_HIDE};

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

/// 起主程序：新控制台 + 一开始就隐藏；参数、工作目录、环境原样带过去。
fn launch(main: &std::path::Path) -> Result<(), String> {
    let mut command_line = quote(&main.to_string_lossy());
    for arg in std::env::args().skip(1) {
        command_line.push(' ');
        command_line.push_str(&quote(&arg));
    }
    let mut command_line: Vec<u16> = command_line
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let startup = STARTUPINFOW {
        cb: u32::try_from(std::mem::size_of::<STARTUPINFOW>()).unwrap_or(u32::MAX),
        dwFlags: STARTF_USESHOWWINDOW,
        wShowWindow: SW_HIDE.0 as u16,
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    // SAFETY: 命令行以 0 结尾且在调用期间有效；`startup.cb` 已按约定填写；不传任何句柄。
    unsafe {
        CreateProcessW(
            PCWSTR::null(),
            windows58::core::PWSTR(command_line.as_mut_ptr()),
            None,
            None,
            false,
            CREATE_NEW_CONSOLE,
            None,
            PCWSTR::null(),
            &startup,
            &mut process,
        )
    }
    .map_err(|err| format!("CreateProcess 失败：{err}"))?;
    // SAFETY: 两个句柄都是 `CreateProcessW` 刚返回的有效句柄，各关闭一次。
    unsafe {
        let _ = CloseHandle(HANDLE(process.hProcess.0));
        let _ = CloseHandle(HANDLE(process.hThread.0));
    }
    Ok(())
}

/// 给命令行参数加引号（含空格、引号或制表符时才有必要，但一律加最稳妥）。
fn quote(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.push_str(&"\\".repeat(backslashes));
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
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

#[cfg(test)]
mod tests {
    use super::quote;

    #[test]
    fn arguments_are_quoted_the_windows_way() {
        assert_eq!(quote("plain"), "\"plain\"");
        assert_eq!(quote("with space"), "\"with space\"");
        assert_eq!(quote("a\"b"), "\"a\\\"b\"");
        assert_eq!(quote("C:\\dir\\"), "\"C:\\dir\\\\\"");
    }
}
