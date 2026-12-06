//! Windows 单应用无缝窗口模式宿主钩子（`WindowPlatformHooks`）。

#![allow(unsafe_code)] // Win32 窗口控制、ShellExecuteW 与 DROPFILES 投递 FFI 边界

mod catalog;
mod input_router;
mod topology;

use std::mem::size_of;
use std::path::Path;
use std::time::{Duration, Instant};

use rc_client_core::display_ctrl::{
    RemoteAppIcon, RemoteAppInfo, WindowDisplaySchemeMode, WindowTopologyItem,
    MIN_WINDOW_RESIZE_HEIGHT, MIN_WINDOW_RESIZE_WIDTH,
};
use rc_client_core::window_platform::{
    WindowPlatformHooks, WindowSilentInputRouter, WindowTopologyMonitor,
};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{GlobalFree, HGLOBAL, LPARAM, POINT, WPARAM};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GHND};
use windows::Win32::UI::Shell::{ShellExecuteW, DROPFILES};
use windows::Win32::UI::WindowsAndMessaging::{
    IsIconic, IsWindow, PostMessageW, SetForegroundWindow, SetWindowPos, ShowWindow,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SW_RESTORE, SW_SHOWNORMAL, WM_CLOSE, WM_DROPFILES,
};

use input_router::{hwnd_from_id, WinWindowInputRouter};
use topology::{collect_app_windows, WinTopologyMonitor};

/// Windows 单应用窗口模式平台钩子实现。
pub(crate) struct WinWindowPlatformHooks;

impl WinWindowPlatformHooks {
    pub(crate) fn new() -> Self {
        Self
    }
}

impl WindowPlatformHooks for WinWindowPlatformHooks {
    fn supports_window_mode(&self) -> bool {
        true
    }

    fn max_window_streams(&self) -> u8 {
        4
    }

    fn supports_unicode_text_input(&self) -> bool {
        true
    }

    fn supports_app_audio(&self) -> bool {
        true
    }

    fn supports_window_notifications(&self) -> bool {
        false
    }

    fn supports_window_file_drop(&self) -> bool {
        true
    }

    fn list_apps(&self) -> Result<Vec<RemoteAppInfo>, String> {
        catalog::list_apps()
    }

    fn get_app_icons(&self, app_ids: &[String]) -> Result<Vec<RemoteAppIcon>, String> {
        catalog::get_app_icons(app_ids)
    }

    fn open_or_launch_app(
        &self,
        app_id: &str,
        _display_scheme: WindowDisplaySchemeMode,
    ) -> Result<Vec<WindowTopologyItem>, String> {
        let key = app_id.to_lowercase();
        let existing = collect_app_windows(std::slice::from_ref(&key));
        if !existing.is_empty() {
            for item in &existing {
                let _ = self.focus_window(item.window_id);
            }
            return Ok(existing);
        }

        let wide: Vec<u16> = app_id.encode_utf16().chain(std::iter::once(0)).collect();
        let hinst =
            unsafe { ShellExecuteW(None, None, PCWSTR(wide.as_ptr()), None, None, SW_SHOWNORMAL) };
        if (hinst.0 as isize) <= 32 {
            return Err(format!("启动应用失败（ShellExecuteW 返回 {:?}）", hinst.0));
        }

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let launched = collect_app_windows(std::slice::from_ref(&key));
            if !launched.is_empty() {
                return Ok(launched);
            }
            std::thread::sleep(Duration::from_millis(120));
        }
        Ok(Vec::new())
    }

    fn close_app(&self, app_id: &str, _quit_app: bool) -> Result<(), String> {
        let key = app_id.to_lowercase();
        for item in collect_app_windows(&[key]) {
            let _ = self.close_window_safely(item.window_id);
        }
        Ok(())
    }

    fn create_topology_monitor(&self) -> Option<Box<dyn WindowTopologyMonitor>> {
        Some(Box::new(WinTopologyMonitor::new()))
    }

    fn resize_window(
        &self,
        window_id: u32,
        width: u32,
        height: u32,
        x: Option<i32>,
        y: Option<i32>,
    ) -> Result<(), String> {
        let hwnd = hwnd_from_id(window_id);
        if window_id == 0 || !unsafe { IsWindow(hwnd) }.as_bool() {
            return Ok(());
        }
        if unsafe { IsIconic(hwnd) }.as_bool() {
            let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
        }
        let w = width.max(MIN_WINDOW_RESIZE_WIDTH) as i32;
        let h = height.max(MIN_WINDOW_RESIZE_HEIGHT) as i32;
        let mut flags = SWP_NOZORDER | SWP_NOACTIVATE;
        let (px, py) = match (x, y) {
            (Some(px), Some(py)) => (px, py),
            _ => {
                flags |= SWP_NOMOVE;
                (0, 0)
            }
        };
        unsafe { SetWindowPos(hwnd, None, px, py, w, h, flags) }
            .map_err(|e| format!("SetWindowPos 失败：{e}"))
    }

    fn focus_window(&self, window_id: u32) -> Result<(), String> {
        let hwnd = hwnd_from_id(window_id);
        if window_id == 0 || !unsafe { IsWindow(hwnd) }.as_bool() {
            return Ok(());
        }
        if unsafe { IsIconic(hwnd) }.as_bool() {
            let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
        }
        let _ = unsafe { SetForegroundWindow(hwnd) };
        Ok(())
    }

    fn close_window_safely(&self, window_id: u32) -> Result<bool, String> {
        let hwnd = hwnd_from_id(window_id);
        if window_id == 0 || !unsafe { IsWindow(hwnd) }.as_bool() {
            return Ok(false);
        }
        unsafe { PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)) }
            .map_err(|e| format!("PostMessageW(WM_CLOSE) 失败：{e}"))?;
        Ok(true)
    }

    fn move_app_windows_to_virtual_display(
        &self,
        _app_id: &str,
        _display_id: u32,
    ) -> Result<usize, String> {
        Ok(0)
    }

    fn create_window_input_router(&self) -> Option<Box<dyn WindowSilentInputRouter>> {
        WinWindowInputRouter::new()
            .ok()
            .map(|r| Box::new(r) as Box<dyn WindowSilentInputRouter>)
    }

    fn deliver_dropped_file_to_window(
        &self,
        window_id: u32,
        x: i32,
        y: i32,
        file_path: &Path,
    ) -> Result<(), String> {
        let hwnd = hwnd_from_id(window_id);
        if window_id == 0 || !unsafe { IsWindow(hwnd) }.as_bool() {
            return Err("目标窗口已关闭".into());
        }
        let path_str = file_path
            .to_str()
            .ok_or_else(|| "拖放文件路径包含非 UTF-8 字符".to_string())?;
        // DROPFILES 的路径列表以双 `\0` 结尾
        let wide: Vec<u16> = path_str
            .encode_utf16()
            .chain(std::iter::once(0))
            .chain(std::iter::once(0))
            .collect();
        let header_size = size_of::<DROPFILES>();
        let total_bytes = header_size + wide.len() * size_of::<u16>();
        let hglobal: HGLOBAL = unsafe { GlobalAlloc(GHND, total_bytes) }
            .map_err(|e| format!("GlobalAlloc 分配 DROPFILES 失败：{e}"))?;

        let ptr = unsafe { GlobalLock(hglobal) };
        if ptr.is_null() {
            let _ = unsafe { GlobalFree(hglobal) };
            return Err("GlobalLock 失败".into());
        }
        unsafe {
            let header = ptr.cast::<DROPFILES>();
            *header = DROPFILES {
                pFiles: header_size as u32,
                pt: POINT { x, y },
                fNC: false.into(),
                fWide: true.into(),
            };
            let dst = ptr.cast::<u8>().add(header_size).cast::<u16>();
            std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
            let _ = GlobalUnlock(hglobal);
        }

        if let Err(err) =
            unsafe { PostMessageW(hwnd, WM_DROPFILES, WPARAM(hglobal.0 as usize), LPARAM(0)) }
        {
            let _ = unsafe { GlobalFree(hglobal) };
            return Err(format!("PostMessageW(WM_DROPFILES) 失败：{err}"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win_window_hooks_reports_expected_capabilities() {
        let hooks = WinWindowPlatformHooks::new();
        let caps = hooks.capabilities();
        assert!(caps.supports_window_mode);
        assert_eq!(caps.max_window_streams, 4);
        assert!(caps.supports_unicode_text_input);
        assert!(caps.supports_app_audio);
        assert!(!caps.supports_window_notifications);
        assert!(caps.supports_window_file_drop);
    }

    #[test]
    fn invalid_window_id_is_silent_on_close_and_input_router() {
        let hooks = WinWindowPlatformHooks::new();
        assert_eq!(hooks.close_window_safely(0), Ok(false));
        assert!(hooks.focus_window(0).is_ok());
        assert!(hooks.resize_window(0, 800, 600, None, None).is_ok());

        let mut router = hooks
            .create_window_input_router()
            .expect("input router should construct");
        assert!(router
            .inject_window_input(0, rc_input::InputEvent::Sync)
            .is_ok());
        assert!(router.inject_window_unicode_text(0, "你好").is_ok());
    }
}
