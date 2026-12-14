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

/// 记录最近一次有效目标窗口 ID：仅在目标 ID 真正切换时返回 `true`（触发像素滚轮方向重置）。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WindowTargetTracker {
    last_window_id: Option<u32>,
}

impl WindowTargetTracker {
    /// 观察一个**已校验有效**的非零 `window_id`；若与上次有效目标不同（不含首次绑定）返回 `true`。
    pub(crate) fn switch_to(&mut self, window_id: u32) -> bool {
        if window_id == 0 {
            return false;
        }
        let changed = self.last_window_id.is_some_and(|prev| prev != window_id);
        self.last_window_id = Some(window_id);
        changed
    }

    /// 目标窗口失效（关闭）时若恰好是当前跟踪目标则清空记录，防极端 HWND 复用串态。
    pub(crate) fn clear_if_matches(&mut self, window_id: u32) -> bool {
        if window_id != 0 && self.last_window_id == Some(window_id) {
            self.last_window_id = None;
            return true;
        }
        false
    }
}

/// 面向单应用窗口的静默输入路由器。
pub(crate) struct WinWindowInputRouter {
    bridge: rc_input_win::InputBridge,
    target_tracker: WindowTargetTracker,
}

impl WinWindowInputRouter {
    pub(crate) fn new() -> Result<Self, String> {
        let bridge = rc_input_win::InputBridge::for_main_display().map_err(|e| e.to_string())?;
        Ok(Self {
            bridge,
            target_tracker: WindowTargetTracker::default(),
        })
    }
}

impl WindowSilentInputRouter for WinWindowInputRouter {
    fn inject_window_input(&mut self, window_id: u32, event: InputEvent) -> Result<(), String> {
        let hwnd = hwnd_from_id(window_id);
        if window_id == 0 || !unsafe { IsWindow(hwnd) }.as_bool() {
            // 关窗竞态契约：目标窗口已关闭时静默忽略，绝不返回 Err 误断会话
            if self.target_tracker.clear_if_matches(window_id) {
                self.bridge.reset_wheel_axis();
            }
            return Ok(());
        }
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            return Ok(());
        }
        if self.target_tracker.switch_to(window_id) {
            self.bridge.reset_wheel_axis();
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
                if self.target_tracker.clear_if_matches(window_id) {
                    self.bridge.reset_wheel_axis();
                }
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
            if self.target_tracker.clear_if_matches(window_id) {
                self.bridge.reset_wheel_axis();
            }
            return Ok(());
        }
        if self.target_tracker.switch_to(window_id) {
            self.bridge.reset_wheel_axis();
        }
        let _ = unsafe { SetForegroundWindow(hwnd) };
        if let Err(err) = self.bridge.inject_unicode_text(text) {
            if !unsafe { IsWindow(hwnd) }.as_bool() {
                if self.target_tracker.clear_if_matches(window_id) {
                    self.bridge.reset_wheel_axis();
                }
                return Ok(());
            }
            return Err(err.to_string());
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "input_router_tests.rs"]
mod tests;
