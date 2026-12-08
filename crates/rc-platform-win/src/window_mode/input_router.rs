//! 被控端窗口输入路由器（含关窗竞态静默守卫与 Unicode 文本注入）。

#![allow(unsafe_code)] // IsWindow / GetWindowRect / SetForegroundWindow FFI 边界

use rc_client_core::window_platform::WindowSilentInputRouter;
use rc_input::{InputEvent, InputInjector};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowRect, IsWindow, SetForegroundWindow,
};

pub(crate) fn hwnd_from_id(window_id: u32) -> HWND {
    HWND(window_id as usize as *mut core::ffi::c_void)
}

/// 面向单应用窗口的静默输入路由器。
pub(crate) struct WinWindowInputRouter {
    bridge: rc_input_win::InputBridge,
}

impl WinWindowInputRouter {
    pub(crate) fn new() -> Result<Self, String> {
        let bridge = rc_input_win::InputBridge::for_main_display().map_err(|e| e.to_string())?;
        Ok(Self { bridge })
    }
}

impl WindowSilentInputRouter for WinWindowInputRouter {
    fn inject_window_input(&mut self, window_id: u32, event: InputEvent) -> Result<(), String> {
        let hwnd = hwnd_from_id(window_id);
        if window_id == 0 || !unsafe { IsWindow(hwnd) }.as_bool() {
            // 关窗竞态契约：目标窗口已关闭时静默忽略，绝不返回 Err 误断会话
            return Ok(());
        }
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            return Ok(());
        }
        let w = (rect.right - rect.left).max(1) as u32;
        let h = (rect.bottom - rect.top).max(1) as u32;
        self.bridge
            .set_screen_bounds(rect.left as f64, rect.top as f64, w, h);

        if matches!(
            event,
            InputEvent::MouseButton { pressed: true, .. } | InputEvent::Key { pressed: true, .. }
        ) && unsafe { GetForegroundWindow() } != hwnd
        {
            let _ = unsafe { SetForegroundWindow(hwnd) };
        }
        if let Err(err) = self.bridge.inject(&[event]) {
            if !unsafe { IsWindow(hwnd) }.as_bool() {
                return Ok(());
            }
            return Err(err.to_string());
        }
        Ok(())
    }

    fn inject_window_unicode_text(&mut self, window_id: u32, text: &str) -> Result<(), String> {
        if text.is_empty() {
            return Ok(());
        }
        let hwnd = hwnd_from_id(window_id);
        if window_id == 0 || !unsafe { IsWindow(hwnd) }.as_bool() {
            return Ok(());
        }
        let _ = unsafe { SetForegroundWindow(hwnd) };
        if let Err(err) = self.bridge.inject_unicode_text(text) {
            if !unsafe { IsWindow(hwnd) }.as_bool() {
                return Ok(());
            }
            return Err(err.to_string());
        }
        Ok(())
    }
}
