//! 主界面是否在运行的探测，以及从托盘打开主界面。
//!
//! 「主界面在运行」以它的顶层窗口为准（类名 [`GUI_WINDOW_CLASS`]，与 `rc-ui`
//! 共用同一个常量）。显式拿到主界面 PID 时再叠加进程句柄等待，启动早期窗口
//! 还没建出来也能正确判定。

use std::os::windows::process::CommandExt;
use std::time::{Duration, Instant};

use rc_appcore::agent_ipc::GUI_WINDOW_CLASS;
use windows::Win32::Foundation::{BOOL, HANDLE, HWND, LPARAM, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetForegroundWindow, GetWindowThreadProcessId, IsIconic,
    SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
};

use crate::diag_log;
use crate::engine::GuiProbe;
use crate::win::wide;

/// 主界面可执行文件名（与本进程同目录）。
pub const GUI_EXE: &str = "rabbitcontrol-win.exe";

/// 主界面进程刚启动时窗口可能还没建出来：这段时间只看进程是否存活。
const WINDOW_GRACE: Duration = Duration::from_secs(15);

/// 按类名找一个顶层窗口（本会话的桌面）。
///
/// 不用 `FindWindowW`：这台 Insider 预览版（build 26300）上它对部分近期创建的窗口
/// 失灵——`EnumWindows` + `GetClassNameW` 找得到同一个窗口，`FindWindowW` /
/// `FindWindowExW` 却返回空（实测 explorer 后开的文件夹窗口、Qt 应用、本应用主窗口
/// 都查不到，开机早期注册的 `Shell_TrayWnd` 等正常）。托盘的「退出」「打开主界面」
/// 因此会静默失效。枚举比对与它在语义上等价，各版本上都可靠。
pub fn find_window(class: &str) -> Option<HWND> {
    // wide() 带结尾的 0，比对时按返回长度截断，不需要它。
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

/// [`find_window`] 传给枚举回调的上下文。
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
        return BOOL(0); // 找到即停
    }
    BOOL(1)
}

/// 找主界面的顶层窗口。
pub fn find_gui_window() -> Option<HWND> {
    find_window(GUI_WINDOW_CLASS)
}

/// 主界面进程 PID（以窗口为准；没开则为 `None`）。
pub fn gui_pid() -> Option<u32> {
    let hwnd = find_gui_window()?;
    let mut pid = 0u32;
    let thread = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    (thread != 0 && pid != 0).then_some(pid)
}

/// 通用探测：每次调用按窗口类名找一遍（主界面可能随时启动或退出）。
pub fn window_probe() -> GuiProbe {
    Box::new(|| find_gui_window().is_some())
}

/// 盯住给定进程：它退出后返回 `false`。
///
/// 启动后的 [`WINDOW_GRACE`] 内只看进程是否存活（窗口可能还没建出来）；之后
/// 还要求窗口存在——万一 PID 被别的进程复用，也不会误以为主界面还在。
pub fn process_probe(pid: u32) -> GuiProbe {
    // HANDLE 不是 Send：以裸值持有，进程存续期间有效
    let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }
        .ok()
        .map(|h| h.0 as isize);
    let started = Instant::now();
    Box::new(move || {
        let Some(raw) = raw else {
            return false;
        };
        let alive = unsafe { WaitForSingleObject(HANDLE(raw as *mut core::ffi::c_void), 0) }
            != WAIT_OBJECT_0;
        alive && (started.elapsed() < WINDOW_GRACE || find_gui_window().is_some())
    })
}

/// 最近一次拉起的主界面进程。它还在——启动中，或者已经开着但窗口还没建出来——就不重复拉：
/// 左键双击是「单击 + 双击」两条通知，主界面的单实例检查看的又是窗口，不拦会开出两个。
static LAUNCHED: std::sync::Mutex<Option<std::process::Child>> = std::sync::Mutex::new(None);

/// 正在启动 / 运行中的那一个主界面进程（上一条通知拉起的）；没有返回 `None`。
fn launch_in_flight() -> Option<u32> {
    let mut launched = LAUNCHED.lock().unwrap_or_else(|e| e.into_inner());
    let child = launched.as_mut()?;
    match child.try_wait() {
        Ok(None) => Some(child.id()),
        // 已经退出了（用户关掉了，或者它自己没起来）：下一次可以重新拉
        Ok(Some(_)) | Err(_) => {
            *launched = None;
            None
        }
    }
}

/// 打开或激活主界面。`owner` 是后台进程自己的隐藏窗口，拉起主界面时要它配合前台（见下）。
pub fn open_main_gui(owner: HWND) -> Result<(), String> {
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
    if let Some(pid) = launch_in_flight() {
        diag_log!("打开主界面：主界面正在启动（pid {pid}），不重复拉");
        return Ok(());
    }
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(GUI_EXE)))
        .ok_or_else(|| "定位主界面程序失败".to_string())?;
    if !exe.exists() {
        return Err(format!("主界面程序不存在：{}", exe.display()));
    }
    // 后台进程没有控制台：让主界面独立于本进程的生存期与标准句柄。主界面是图形程序，
    // 两种写法都不带出控制台窗口。
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    let mut command = std::process::Command::new(&exe);
    command.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    // 先把前台让给自己的隐藏窗口：紧接着被拉起的主界面才算「前台进程启动的」，窗口才能
    // 直接到最前面，而不是只在任务栏闪。没拉起来就把前台还回去。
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
            *LAUNCHED.lock().unwrap_or_else(|e| e.into_inner()) = Some(child);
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
    fn probes_never_panic_when_no_gui_is_running() {
        // 测试环境下不假设主界面在或不在：只验证探测函数可反复调用且返回 bool
        let mut probe = window_probe();
        let _ = probe();
        let _ = probe();
    }

    #[test]
    fn a_dead_process_pid_makes_the_probe_false() {
        // PID 0（System Idle Process）打不开同步句柄：视为「不在运行」
        let mut probe = process_probe(0);
        assert!(!probe());
    }

    #[test]
    fn enum_find_matches_class_names_and_misses_missing_ones() {
        // Shell_TrayWnd 由 explorer 在会话建立时创建，桌面会话里跑测试必然存在；
        // 它是 FindWindowW 失灵的窗口之一（见 find_window 的文档），枚举实现必须找得到它。
        assert!(find_window("Shell_TrayWnd").is_some());
        assert!(find_window("RabbitControlNoSuchWindowClass__").is_none());
    }
}
