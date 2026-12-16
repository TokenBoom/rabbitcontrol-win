//! 被控端窗口输入路由器（含关窗竞态静默守卫与 Unicode 文本注入）。

#![allow(unsafe_code)] // IsWindow / GetWindowRect / SetForegroundWindow FFI 边界

use std::collections::HashMap;

use rc_client_core::window_platform::WindowSilentInputRouter;
use rc_input::{InputEvent, InputInjector, MouseButton};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowRect, IsWindow, SetForegroundWindow,
};

pub(crate) fn hwnd_from_id(window_id: u32) -> HWND {
    HWND(window_id as usize as *mut core::ffi::c_void)
}

fn is_lock_key_scancode(scancode: u16) -> bool {
    matches!(
        scancode,
        rc_input::KEY_SCANCODE_CAPS_LOCK | 0x0045 | 0xE045 | 0x0046
    )
}

fn is_modifier_scancode(scancode: u16) -> bool {
    matches!(
        scancode,
        0x002A | 0x0036 | 0x001D | 0xE01D | 0x0038 | 0xE038 | 0xE05B | 0xE05C
    )
}

fn button_mask(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 1 << 0,
        MouseButton::Right => 1 << 1,
        MouseButton::Middle => 1 << 2,
        MouseButton::X1 => 1 << 3,
        MouseButton::X2 => 1 << 4,
    }
}

/// 单个被控窗口当前按住的鼠标键与非锁存键盘扫描码。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct WindowHeldInputs {
    buttons: u8,
    keys: Vec<u16>,
}

impl WindowHeldInputs {
    fn is_empty(&self) -> bool {
        self.buttons == 0 && self.keys.is_empty()
    }
}

/// 多窗口共享同一全局 `InputBridge` 时的按窗按压账本（纯逻辑，零 Win32 依赖）。
///
/// 严格维护非空不变量：任一窗口归零后立即从 `held_by_window` 移除，
/// 避免关闭最后窗口时误走异步单发或停机时触发冗余扫表。
#[derive(Debug, Default)]
pub(crate) struct WindowHeldRouterState {
    held_by_window: HashMap<u32, WindowHeldInputs>,
}

/// 按窗释放结果：区分无需动作、可同步全量清空 `bridge.release_all_held()` 与增量释放非共享键鼠。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WindowReleasePlan {
    NoOp,
    ReleaseBridgeAll,
    InjectEvents(Vec<InputEvent>),
}

impl WindowHeldRouterState {
    /// 观察一次成功交付给有效窗口的输入事件，维护按窗按压账本。
    pub(crate) fn observe(&mut self, window_id: u32, event: &InputEvent) {
        if window_id == 0 {
            return;
        }
        match *event {
            InputEvent::MouseButton { button, pressed } => {
                let bit = button_mask(button);
                if pressed {
                    self.held_by_window.entry(window_id).or_default().buttons |= bit;
                } else {
                    // 真实松键已全局注入 OS InputBridge：跨全部窗口清除该键并修剪空槽，防跨窗幻影残留。
                    self.held_by_window.retain(|_, entry| {
                        entry.buttons &= !bit;
                        !entry.is_empty()
                    });
                }
            }
            InputEvent::Key {
                scancode, pressed, ..
            } => {
                if scancode == 0 || is_lock_key_scancode(scancode) {
                    return;
                }
                if pressed {
                    let entry = self.held_by_window.entry(window_id).or_default();
                    if !entry.keys.contains(&scancode) && entry.keys.len() < 128 {
                        entry.keys.push(scancode);
                    }
                } else {
                    // 真实松键已全局注入 OS InputBridge：跨全部窗口清除该扫描码并修剪空槽。
                    self.held_by_window.retain(|_, entry| {
                        entry.keys.retain(|&s| s != scancode);
                        !entry.is_empty()
                    });
                }
            }
            _ => {}
        }
    }

    /// 窗口刚关闭（`!IsWindow` 或 `GetWindowRect` 失败）后收到松开事件：
    /// 仅当该键鼠确实由 `window_id` 持有且无其他剩余窗口仍持有该键鼠时，返回 `true` 允许转发松开。
    pub(crate) fn take_closed_window_release(
        &mut self,
        window_id: u32,
        event: &InputEvent,
    ) -> bool {
        if window_id == 0 {
            return false;
        }
        match *event {
            InputEvent::MouseButton {
                button,
                pressed: false,
            } => {
                let bit = button_mask(button);
                let removed = match self.held_by_window.get_mut(&window_id) {
                    Some(entry) if (entry.buttons & bit) != 0 => {
                        entry.buttons &= !bit;
                        if entry.is_empty() {
                            self.held_by_window.remove(&window_id);
                        }
                        true
                    }
                    _ => false,
                };
                removed
                    && !self
                        .held_by_window
                        .values()
                        .any(|other| (other.buttons & bit) != 0)
            }
            InputEvent::Key {
                scancode,
                pressed: false,
                ..
            } => {
                if scancode == 0 || is_lock_key_scancode(scancode) {
                    return false;
                }
                let removed = match self.held_by_window.get_mut(&window_id) {
                    Some(entry) => {
                        let before = entry.keys.len();
                        entry.keys.retain(|&s| s != scancode);
                        let changed = entry.keys.len() != before;
                        if entry.is_empty() {
                            self.held_by_window.remove(&window_id);
                        }
                        changed
                    }
                    None => false,
                };
                removed
                    && !self
                        .held_by_window
                        .values()
                        .any(|other| other.keys.contains(&scancode))
            }
            _ => false,
        }
    }

    /// 清空全部窗口账本（对应 `release_all_held_inputs(None)`）。
    pub(crate) fn clear_all(&mut self) {
        self.held_by_window.clear();
    }

    /// 释放指定窗口的全部残留按压态（保留仍被其他窗口按住的共享键鼠）。
    pub(crate) fn take_window_release(&mut self, window_id: u32) -> WindowReleasePlan {
        let Some(removed) = self.held_by_window.remove(&window_id) else {
            return WindowReleasePlan::NoOp;
        };
        if removed.is_empty() {
            return WindowReleasePlan::NoOp;
        }
        if self.held_by_window.is_empty() {
            return WindowReleasePlan::ReleaseBridgeAll;
        }
        let mut events = Vec::with_capacity(removed.keys.len() + 5);
        for button in [
            MouseButton::Left,
            MouseButton::Right,
            MouseButton::Middle,
            MouseButton::X1,
            MouseButton::X2,
        ] {
            let bit = button_mask(button);
            if (removed.buttons & bit) != 0
                && !self
                    .held_by_window
                    .values()
                    .any(|other| (other.buttons & bit) != 0)
            {
                events.push(InputEvent::MouseButton {
                    button,
                    pressed: false,
                });
            }
        }
        for &sc in removed.keys.iter().rev() {
            if !is_modifier_scancode(sc)
                && !self
                    .held_by_window
                    .values()
                    .any(|other| other.keys.contains(&sc))
            {
                events.push(InputEvent::Key {
                    scancode: sc,
                    pressed: false,
                    modifiers: 0,
                });
            }
        }
        for &sc in removed.keys.iter().rev() {
            if is_modifier_scancode(sc)
                && !self
                    .held_by_window
                    .values()
                    .any(|other| other.keys.contains(&sc))
            {
                events.push(InputEvent::Key {
                    scancode: sc,
                    pressed: false,
                    modifiers: 0,
                });
            }
        }
        if events.is_empty() {
            WindowReleasePlan::NoOp
        } else {
            WindowReleasePlan::InjectEvents(events)
        }
    }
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
    held: WindowHeldRouterState,
}

impl WinWindowInputRouter {
    pub(crate) fn new() -> Result<Self, String> {
        let bridge = rc_input_win::InputBridge::for_main_display().map_err(|e| e.to_string())?;
        Ok(Self {
            bridge,
            target_tracker: WindowTargetTracker::default(),
            held: WindowHeldRouterState::default(),
        })
    }
}

impl WindowSilentInputRouter for WinWindowInputRouter {
    fn inject_window_input(&mut self, window_id: u32, event: InputEvent) -> Result<(), String> {
        let hwnd = hwnd_from_id(window_id);
        if window_id == 0 || !unsafe { IsWindow(hwnd) }.as_bool() {
            // 关窗竞态契约：目标窗口已关闭时绝不返回 Err 误断会话；
            // 但对仍由本窗口持有的 KeyUp / MouseButton Up 必须放行到全局注入器，杜绝 Alt+F4/Ctrl+W 卡键。
            if self.held.take_closed_window_release(window_id, &event) {
                let _ = self.bridge.inject(&[event]);
            }
            if self.target_tracker.clear_if_matches(window_id) {
                self.bridge.reset_wheel_axis();
            }
            return Ok(());
        }
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            if self.held.take_closed_window_release(window_id, &event) {
                let _ = self.bridge.inject(&[event]);
            }
            if !unsafe { IsWindow(hwnd) }.as_bool()
                && self.target_tracker.clear_if_matches(window_id)
            {
                self.bridge.reset_wheel_axis();
            }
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
                if self.held.take_closed_window_release(window_id, &event) {
                    let _ = self.bridge.inject(&[event]);
                }
                if self.target_tracker.clear_if_matches(window_id) {
                    self.bridge.reset_wheel_axis();
                }
                return Ok(());
            }
            return Err(err.to_string());
        }
        self.held.observe(window_id, &event);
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

    fn release_all_held_inputs(&mut self, window_id: Option<u32>) {
        match window_id {
            None => {
                self.held.clear_all();
                self.bridge.reset_wheel_axis();
                let _ = self.bridge.release_all_held();
            }
            Some(wid) => match self.held.take_window_release(wid) {
                WindowReleasePlan::NoOp => {}
                WindowReleasePlan::ReleaseBridgeAll => {
                    let _ = self.bridge.release_all_held();
                }
                WindowReleasePlan::InjectEvents(events) => {
                    let _ = self.bridge.inject(&events);
                }
            },
        }
    }

    fn remove_window_state(&mut self, window_id: u32) {
        self.release_all_held_inputs(Some(window_id));
        if self.target_tracker.clear_if_matches(window_id) {
            self.bridge.reset_wheel_axis();
        }
    }
}

#[cfg(test)]
#[path = "input_router_tests.rs"]
mod tests;
