//! 主界面顶层窗口查找与从托盘/管道原子拉起主界面。
//!
//! 并发不变量：
//! - [`open_main_gui`] 在同一把 `LAUNCHED` 互斥锁内原子完成「已有窗口激活 / 启动中去重 / spawn + current_dir」，
//!   彻底避免 8 并发管道与托盘左键双击同时拉起两个主界面进程；
//! - 已彻底移除历史自动让位所需的 `process_probe` / `window_probe` / `gui_pid`。

use std::os::windows::process::CommandExt;

use rc_appcore::agent_ipc::GUI_WINDOW_CLASS;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetForegroundWindow, IsIconic, SetForegroundWindow, ShowWindow,
    SW_RESTORE, SW_SHOW,
};

use crate::diag_log;
use crate::win::wide;

/// 主界面可执行文件名（与本进程同目录）。
pub const GUI_EXE: &str = "rabbitcontrol-win.exe";

/// 按类名找一个顶层窗口（本会话的桌面）。
///
/// 不用 `FindWindowW`：Windows 11 Insider 预览版（build 26300）上 `FindWindowW` 对近期创建的
/// 窗口可能返回空，改用 `EnumWindows` + `GetClassNameW` 在各版本上均可靠。
pub fn find_window(class: &str) -> Option<HWND> {
    let target = wide(class);
    let mut state = EnumState {
        class: &target[..target.len() - 1],
        hwnd: None,
    };
    unsafe {
        let _ = EnumWindows(
            Some(enum_class_window),
            LPARAM(&mut state as *mut EnumState as isize),
        );
    }
    state.hwnd
}

struct EnumState<'a> {
    class: &'a [u16],
    hwnd: Option<HWND>,
}

unsafe extern "system" fn enum_class_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = &mut *(lparam.0 as *mut EnumState);
    let mut name = [0u16; 64];
    let len = unsafe { GetClassNameW(hwnd, &mut name) }.max(0) as usize;
    if name.get(..len) == Some(state.class) {
        state.hwnd = Some(hwnd);
        return BOOL(0);
    }
    BOOL(1)
}

/// 找主界面的顶层窗口。
pub fn find_gui_window() -> Option<HWND> {
    find_window(GUI_WINDOW_CLASS)
}

/// 最近一次拉起的主界面进程句柄（同一把互斥锁保护判存与拉起，杜绝 8 并发双拉）。
static LAUNCHED: std::sync::Mutex<Option<std::process::Child>> = std::sync::Mutex::new(None);

/// 打开或激活主界面。`owner` 是后台进程自己的隐藏窗口，拉起主界面时要它配合前台。
pub fn open_main_gui(owner: HWND) -> Result<(), String> {
    let mut launched = LAUNCHED.lock().unwrap_or_else(|e| e.into_inner());

    if let Some(hwnd) = find_gui_window() {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let foreground = SetForegroundWindow(hwnd).as_bool();
            diag_log!("打开主界面：主界面已开着，激活（到前台={foreground}）");
        }
        return Ok(());
    }

    if let Some(child) = launched.as_mut() {
        match child.try_wait() {
            Ok(None) => {
                diag_log!("打开主界面：主界面正在启动（pid {}），不重复拉", child.id());
                return Ok(());
            }
            Ok(Some(_)) | Err(_) => {
                *launched = None;
            }
        }
    }

    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(GUI_EXE)))
        .ok_or_else(|| "定位主界面程序失败".to_string())?;
    if !exe.exists() {
        return Err(format!("主界面程序不存在：{}", exe.display()));
    }
    let exe_dir = exe
        .parent()
        .ok_or_else(|| "定位主界面目录失败".to_string())?;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    let mut command = std::process::Command::new(&exe);
    command
        .current_dir(exe_dir)
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);

    let mut previous_foreground = HWND(std::ptr::null_mut());
    if !owner.0.is_null() {
        previous_foreground = unsafe { GetForegroundWindow() };
        unsafe {
            let _ = SetForegroundWindow(owner);
        }
    }
    match command.spawn() {
        Ok(child) => {
            let pid = child.id();
            *launched = Some(child);
            diag_log!("打开主界面：已拉起主界面（pid {pid}）");
            Ok(())
        }
        Err(err) => {
            if !previous_foreground.0.is_null() {
                unsafe {
                    let _ = SetForegroundWindow(previous_foreground);
                }
            }
            Err(format!("启动主界面失败：{err}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enum_find_matches_class_names_and_misses_missing_ones() {
        assert!(find_window("Shell_TrayWnd").is_some());
        assert!(find_window("RabbitControlNoSuchWindowClass__").is_none());
    }
}
