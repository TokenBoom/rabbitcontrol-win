//! 被控端窗口输入路由器（含关窗竞态静默守卫与 Unicode 文本注入）。

#![allow(unsafe_code)] // IsWindow / GetWindowRect / SetForegroundWindow FFI 边界

use std::collections::{HashMap, HashSet, VecDeque};
use std::thread;
use std::time::{Duration, Instant};

use rc_client_core::window_platform::{WindowDragOutEvent, WindowSilentInputRouter};
use rc_input::{InputEvent, InputInjector, MouseButton};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowRect, IsIconic, IsWindow, ShowWindowAsync, SW_RESTORE,
};

use super::cursor_restore::{
    clamp_window_bounds_to_virtual_display, current_os_cursor_pos, cursor_distance_exceeds,
    is_point_in_any_rect, managed_vd_rects, CursorRestoreWorker, CURSOR_RESTORE_DELAY_CLICK_MOVE,
    CURSOR_RESTORE_DELAY_DRAG_HOLD, CURSOR_RESTORE_DELAY_DRAG_RELEASE, CURSOR_RESTORE_DELAY_WHEEL,
};
use super::focus_guard::{
    clamp_norm_for_window, effective_window_bridge_bounds, is_foreground_owned_by_target,
    is_window_topmost, probe_point_occlusion, raise_window_tier1, raise_window_tier2,
    raise_window_tier3_transient_topmost, window_norm_to_physical, FocusLiftTracker,
    PointOcclusion, WindowOcclusionInputState, ICONIC_RESTORE_SOURCE, KEY_FOCUS_RETRY_DELAYS_MS,
    MOUSE_RAISE_RETRY_DELAYS_MS, UNKNOWN_COOLDOWN_SOURCE,
};

pub(crate) fn hwnd_from_id(window_id: u32) -> HWND {
    HWND(window_id as usize as *mut core::ffi::c_void)
}

pub(super) fn is_lock_key_scancode(scancode: u16) -> bool {
    matches!(
        scancode,
        rc_input::KEY_SCANCODE_CAPS_LOCK | 0x0045 | 0xE045 | 0x0046
    )
}

pub(super) fn is_modifier_scancode(scancode: u16) -> bool {
    matches!(
        scancode,
        0x002A | 0x0036 | 0x001D | 0xE01D | 0x0038 | 0xE038 | 0xE05B | 0xE05C
    )
}

pub(super) fn button_mask(button: MouseButton) -> u8 {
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

    /// 是否存在任一窗口正按住鼠标按钮（用于虚拟屏拖拽期延长光标归还延迟与物理屏拖拽保护）。
    pub(crate) fn has_any_mouse_button_held(&self) -> bool {
        self.held_by_window.values().any(|entry| entry.buttons != 0)
    }

    /// 检查指定鼠标按键当前是否在任意窗口中处于已按下态（卡键铁律：已按下则绝不记入抑制表）。
    pub(crate) fn is_button_held_anywhere(&self, button: MouseButton) -> bool {
        let bit = button_mask(button);
        self.held_by_window
            .values()
            .any(|entry| (entry.buttons & bit) != 0)
    }

    /// 检查指定扫描码当前是否在任意窗口中处于已按下态（卡键铁律：Auto-Repeat 被拦绝不吞掉松键）。
    pub(crate) fn is_key_held_anywhere(&self, scancode: u16) -> bool {
        scancode != 0
            && self
                .held_by_window
                .values()
                .any(|entry| entry.keys.contains(&scancode))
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
    occlusion: WindowOcclusionInputState,
    lift_tracker: FocusLiftTracker,
    virtual_display_id: Option<u32>,
    cursor_restore: CursorRestoreWorker,
    /// 按窗口缓存的透明阴影四边逻辑内边距 `(left, top, right, bottom)`（单位：逻辑点 pt）。
    content_insets: HashMap<u32, (f64, f64, f64, f64)>,
    /// 当前允许接收静默输入与拖出监控的共享窗口 ID 集合。
    watched_windows: HashSet<u32>,
    /// 键盘锁定态本地缓存 `(caps_lock, num_lock, scroll_lock)`。
    lock_state_cache: (Option<bool>, Option<bool>, Option<bool>),
    /// 待上层拉取的远端文件拖出事件队列（按 `watched_windows` 过滤并有界裁剪）。
    pending_drag_out: VecDeque<WindowDragOutEvent>,
}

/// 点击前遮挡检测与抬窗放行后解析出的落点信息。
#[derive(Debug, Clone, Copy)]
struct ClickTargetReady {
    px: i32,
    py: i32,
    norm_opt: Option<(u16, u16)>,
    bounds_or_raised: bool,
}

impl WinWindowInputRouter {
    pub(crate) fn new() -> Result<Self, String> {
        let bridge = rc_input_win::InputBridge::for_main_display().map_err(|e| e.to_string())?;
        Ok(Self {
            bridge,
            target_tracker: WindowTargetTracker::default(),
            held: WindowHeldRouterState::default(),
            occlusion: WindowOcclusionInputState::default(),
            lift_tracker: FocusLiftTracker::default(),
            virtual_display_id: None,
            cursor_restore: CursorRestoreWorker::new(),
            content_insets: HashMap::new(),
            watched_windows: HashSet::new(),
            lock_state_cache: (None, None, None),
            pending_drag_out: VecDeque::new(),
        })
    }

    fn is_mouse_event(event: &InputEvent) -> bool {
        matches!(
            event,
            InputEvent::MouseMove { .. }
                | InputEvent::MouseButton { .. }
                | InputEvent::MouseWheel { .. }
                | InputEvent::MouseWheelPixel { .. }
        )
    }

    fn restore_delay_for(&self, event: &InputEvent) -> Duration {
        match event {
            InputEvent::MouseWheel { .. } | InputEvent::MouseWheelPixel { .. } => {
                CURSOR_RESTORE_DELAY_WHEEL
            }
            InputEvent::MouseButton { pressed: false, .. } => {
                if self.held.has_any_mouse_button_held() {
                    CURSOR_RESTORE_DELAY_DRAG_HOLD
                } else {
                    CURSOR_RESTORE_DELAY_DRAG_RELEASE
                }
            }
            _ => {
                if self.held.has_any_mouse_button_held() {
                    CURSOR_RESTORE_DELAY_DRAG_HOLD
                } else {
                    CURSOR_RESTORE_DELAY_CLICK_MOVE
                }
            }
        }
    }

    /// 读取路由器当前缓存的键盘锁定态（供测试及上层状态检查）。
    #[cfg(test)]
    pub(crate) fn cached_lock_state(&self) -> (Option<bool>, Option<bool>, Option<bool>) {
        self.lock_state_cache
    }

    fn compute_window_bounds(&self, hwnd: HWND) -> Option<(f64, f64, u32, u32)> {
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            return None;
        }
        let w = (rect.right - rect.left).max(1) as u32;
        let h = (rect.bottom - rect.top).max(1) as u32;
        let wid = hwnd.0 as usize as u32;
        let inset = self.content_insets.get(&wid).copied();
        let dpi_scale = if inset.is_some() {
            let dpi = unsafe { GetDpiForWindow(hwnd) };
            if dpi == 0 {
                1.0
            } else {
                f64::from(dpi) / 96.0
            }
        } else {
            1.0
        };
        let vd_rect = self.virtual_display_id.and_then(|vd_id| {
            rc_vdd_win::registry::get_by_display_id(vd_id).map(|rec| {
                (
                    rec.origin_x.round() as i32,
                    rec.origin_y.round() as i32,
                    rec.physical_width,
                    rec.physical_height,
                )
            })
        });
        Some(resolve_window_bounds_with_inset_and_vd(
            (rect.left, rect.top, w, h),
            inset,
            dpi_scale,
            vd_rect,
        ))
    }

    fn resolve_target_point(
        &self,
        window_id: u32,
        bx: f64,
        by: f64,
        bw: u32,
        bh: u32,
    ) -> (i32, i32, Option<(u16, u16)>) {
        if let Some((nx, ny)) = self.occlusion.last_norm_pos(window_id) {
            let (px, py) = window_norm_to_physical(bx, by, bw, bh, nx, ny);
            return (px, py, Some(clamp_norm_for_window(nx, ny, bw, bh)));
        }
        let l = bx.round() as i32;
        let t = by.round() as i32;
        let r = l.saturating_add(bw as i32);
        let b = t.saturating_add(bh as i32);
        if let Some((cx, cy)) = current_os_cursor_pos() {
            if cx >= l && cx < r && cy >= t && cy < b {
                return (cx, cy, None);
            }
        }
        let (cnx, cny) = clamp_norm_for_window(32768, 32768, bw, bh);
        let (px, py) = window_norm_to_physical(bx, by, bw, bh, cnx, cny);
        (px, py, Some((cnx, cny)))
    }

    fn needs_prefix_mouse_move(&self, px: i32, py: i32, bounds_or_raised: bool) -> bool {
        if self.virtual_display_id.is_some() || bounds_or_raised {
            return true;
        }
        current_os_cursor_pos().is_none_or(|cur| cursor_distance_exceeds(cur, (px, py), 1))
    }

    /// 点击前执行最小化恢复、遮挡检测、三层分级抬窗与有界复核；
    /// 返回 `Some(ClickTargetReady)` 表示允许放行注入，`None` 表示拦截。
    fn ensure_point_uncovered_for_click(
        &mut self,
        window_id: u32,
        hwnd: HWND,
        bounds: &mut (f64, f64, u32, u32),
    ) -> Option<ClickTargetReady> {
        let mut raised_or_restored = false;
        let was_iconic = unsafe { IsIconic(hwnd) }.as_bool();
        if was_iconic {
            if self
                .occlusion
                .is_mouse_in_cooldown(window_id, ICONIC_RESTORE_SOURCE, Instant::now())
            {
                return None;
            }
            let _ = unsafe { ShowWindowAsync(hwnd, SW_RESTORE) };
            raised_or_restored = true;
        }

        let (mut px, mut py, mut norm_opt) =
            self.resolve_target_point(window_id, bounds.0, bounds.1, bounds.2, bounds.3);
        let initial = if was_iconic {
            PointOcclusion::OffScreen
        } else {
            probe_point_occlusion(px, py, hwnd)
        };

        match initial {
            PointOcclusion::TargetWindow => {
                self.occlusion.clear_mouse_cooldown(window_id);
                if unsafe { GetForegroundWindow() } != hwnd {
                    raise_window_tier1(hwnd);
                }
                Some(ClickTargetReady {
                    px,
                    py,
                    norm_opt,
                    bounds_or_raised: raised_or_restored,
                })
            }
            PointOcclusion::SameAppOverlay => {
                // 同应用合法浮层（菜单/下拉/模态框/前景 IME）：绝不抬主窗压掉浮层，直接放行！
                self.occlusion.clear_mouse_cooldown(window_id);
                Some(ClickTargetReady {
                    px,
                    py,
                    norm_opt,
                    bounds_or_raised: raised_or_restored,
                })
            }
            PointOcclusion::OffScreen if !was_iconic => {
                if self.occlusion.should_emit_warn(Instant::now()) {
                    tracing::warn!(
                        window_id,
                        px,
                        py,
                        "[window-input] 拦截越屏/裁切点击，防止 SendInput 钳制误击屏幕边缘其他应用"
                    );
                }
                None
            }
            PointOcclusion::OccludedBySameAppSibling {
                occluder_hwnd_raw,
                occluder_is_topmost,
            } => {
                let src = if occluder_hwnd_raw != 0 {
                    occluder_hwnd_raw
                } else {
                    UNKNOWN_COOLDOWN_SOURCE
                };
                let now = Instant::now();
                if self.occlusion.is_mouse_in_cooldown(window_id, src, now) {
                    return None;
                }
                // Win32 Z 序分层数学约束：非置顶目标窗无法被抬到 WS_EX_TOPMOST 之上，0ms 快速拦截杜绝白睡 20ms。
                if occluder_is_topmost && !is_window_topmost(hwnd) {
                    self.occlusion.record_mouse_cooldown(window_id, src, now);
                    if self.occlusion.should_emit_warn(now) {
                        tracing::warn!(
                            window_id,
                            px,
                            py,
                            occluder_hwnd_raw,
                            occluder_is_topmost,
                            "[window-input] 目标窗口被同应用置顶窗遮挡，0ms 快速拦截本次点击"
                        );
                    }
                    return None;
                }
                if !self.lift_and_verify_click_target(
                    window_id,
                    hwnd,
                    bounds,
                    &mut px,
                    &mut py,
                    &mut norm_opt,
                    occluder_is_topmost,
                ) {
                    self.occlusion
                        .record_mouse_cooldown(window_id, src, Instant::now());
                    if self.occlusion.should_emit_warn(Instant::now()) {
                        tracing::warn!(
                            window_id,
                            px,
                            py,
                            occluder_hwnd_raw,
                            occluder_is_topmost,
                            "[window-input] 目标窗口仍被同应用另一主窗遮挡，已拦截本次点击"
                        );
                    }
                    return None;
                }
                self.occlusion.clear_mouse_cooldown(window_id);
                Some(ClickTargetReady {
                    px,
                    py,
                    norm_opt,
                    bounds_or_raised: true,
                })
            }
            PointOcclusion::OccludedByOtherProcess {
                occluder_hwnd_raw,
                occluder_pid,
                occluder_is_topmost,
            } => {
                let src = if occluder_hwnd_raw != 0 {
                    occluder_hwnd_raw
                } else {
                    UNKNOWN_COOLDOWN_SOURCE
                };
                let now = Instant::now();
                if self.occlusion.is_mouse_in_cooldown(window_id, src, now) {
                    return None;
                }
                if occluder_is_topmost && !is_window_topmost(hwnd) {
                    self.occlusion.record_mouse_cooldown(window_id, src, now);
                    if self.occlusion.should_emit_warn(now) {
                        tracing::warn!(
                            window_id,
                            px,
                            py,
                            occluder_hwnd_raw,
                            occluder_pid,
                            occluder_is_topmost,
                            "[window-input] 目标窗口被其他进程置顶窗（如始终置顶任务管理器）遮挡，0ms 快速拦截防误击"
                        );
                    }
                    return None;
                }
                if !self.lift_and_verify_click_target(
                    window_id,
                    hwnd,
                    bounds,
                    &mut px,
                    &mut py,
                    &mut norm_opt,
                    occluder_is_topmost,
                ) {
                    self.occlusion
                        .record_mouse_cooldown(window_id, src, Instant::now());
                    if self.occlusion.should_emit_warn(Instant::now()) {
                        tracing::warn!(
                            window_id,
                            px,
                            py,
                            occluder_hwnd_raw,
                            occluder_pid,
                            occluder_is_topmost,
                            "[window-input] 目标窗口仍被其他进程窗口遮挡（如置顶/提权窗口），已拦截本次点击防误击"
                        );
                    }
                    return None;
                }
                self.occlusion.clear_mouse_cooldown(window_id);
                Some(ClickTargetReady {
                    px,
                    py,
                    norm_opt,
                    bounds_or_raised: true,
                })
            }
            PointOcclusion::OffScreen => {
                // 最小化刚触发 SW_RESTORE：按有界复核循环等待脱离 Iconic 并重算新矩形再校验遮挡。
                if !self.lift_and_verify_click_target(
                    window_id,
                    hwnd,
                    bounds,
                    &mut px,
                    &mut py,
                    &mut norm_opt,
                    false,
                ) {
                    self.occlusion.record_mouse_cooldown(
                        window_id,
                        ICONIC_RESTORE_SOURCE,
                        Instant::now(),
                    );
                    if self.occlusion.should_emit_warn(Instant::now()) {
                        tracing::warn!(
                            window_id,
                            px,
                            py,
                            "[window-input] 最小化窗口恢复后仍未露出，已拦截本次点击"
                        );
                    }
                    return None;
                }
                self.occlusion.clear_mouse_cooldown(window_id);
                Some(ClickTargetReady {
                    px,
                    py,
                    norm_opt,
                    bounds_or_raised: true,
                })
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn lift_and_verify_click_target(
        &mut self,
        window_id: u32,
        hwnd: HWND,
        bounds: &mut (f64, f64, u32, u32),
        px: &mut i32,
        py: &mut i32,
        norm_opt: &mut Option<(u16, u16)>,
        mut occluder_is_topmost: bool,
    ) -> bool {
        // Tier 1：无侵入快速置前 + yield 立即首轮复核（绝大多数普通遮挡 0ms 完成，零 TOPMOST）。
        raise_window_tier1(hwnd);
        thread::yield_now();
        if let Some(uncovered) = self.recheck_click_occlusion(
            window_id,
            hwnd,
            bounds,
            px,
            py,
            norm_opt,
            &mut occluder_is_topmost,
        ) {
            return uncovered;
        }

        // Tier 2：10ms 实时活性校验 + RAII AttachThreadInput + 异步 HWND_TOP。
        raise_window_tier2(hwnd);
        let mut tier3_attempted = false;
        for (idx, delay_ms) in MOUSE_RAISE_RETRY_DELAYS_MS.iter().copied().enumerate() {
            thread::sleep(Duration::from_millis(delay_ms));
            if let Some(uncovered) = self.recheck_click_occlusion(
                window_id,
                hwnd,
                bounds,
                px,
                py,
                norm_opt,
                &mut occluder_is_topmost,
            ) {
                return uncovered;
            }
            // Tier 2 首次 4ms 复核仍被非置顶窗口（如默认未置顶提权任务管理器）压住时，才启用 Tier 3 瞬切上浮。
            if idx == 0 && !tier3_attempted && !occluder_is_topmost {
                tier3_attempted = true;
                raise_window_tier3_transient_topmost(hwnd, false, &mut self.lift_tracker);
                if let Some(uncovered) = self.recheck_click_occlusion(
                    window_id,
                    hwnd,
                    bounds,
                    px,
                    py,
                    norm_opt,
                    &mut occluder_is_topmost,
                ) {
                    return uncovered;
                }
            }
        }
        false
    }

    /// 复核当前窗口点击落点是否已露出：`Some(true)` 已露出，`Some(false)` 窗口已关闭，`None` 仍被遮挡需继续重试。
    #[allow(clippy::too_many_arguments)]
    fn recheck_click_occlusion(
        &self,
        window_id: u32,
        hwnd: HWND,
        bounds: &mut (f64, f64, u32, u32),
        px: &mut i32,
        py: &mut i32,
        norm_opt: &mut Option<(u16, u16)>,
        occluder_is_topmost: &mut bool,
    ) -> Option<bool> {
        if !unsafe { IsWindow(hwnd) }.as_bool() {
            return Some(false);
        }
        if unsafe { IsIconic(hwnd) }.as_bool() {
            return None;
        }
        let Some(fresh) = self.compute_window_bounds(hwnd) else {
            return Some(false);
        };
        *bounds = fresh;
        let (npx, npy, nnorm) =
            self.resolve_target_point(window_id, fresh.0, fresh.1, fresh.2, fresh.3);
        *px = npx;
        *py = npy;
        *norm_opt = nnorm;
        match probe_point_occlusion(npx, npy, hwnd) {
            PointOcclusion::TargetWindow | PointOcclusion::SameAppOverlay => Some(true),
            PointOcclusion::OccludedByOtherProcess {
                occluder_is_topmost: tm,
                ..
            }
            | PointOcclusion::OccludedBySameAppSibling {
                occluder_is_topmost: tm,
                ..
            } => {
                *occluder_is_topmost = tm;
                None
            }
            PointOcclusion::OffScreen => None,
        }
    }

    /// 键盘按下 / Unicode 文本注入前确保前台焦点归属目标应用（含 250ms 冷却快拦与 15ms 有界复核）。
    fn ensure_foreground_for_key_or_text(&mut self, window_id: u32, hwnd: HWND) -> bool {
        if is_foreground_owned_by_target(hwnd) {
            self.occlusion.clear_key_cooldown(window_id);
            return true;
        }
        let raw_fg = unsafe { GetForegroundWindow() }.0 as usize;
        let fg_src = if raw_fg != 0 {
            raw_fg
        } else {
            UNKNOWN_COOLDOWN_SOURCE
        };
        let now = Instant::now();
        if self.occlusion.is_key_in_cooldown(window_id, fg_src, now) {
            return false;
        }

        raise_window_tier1(hwnd);
        thread::yield_now();
        if is_foreground_owned_by_target(hwnd) {
            self.occlusion.clear_key_cooldown(window_id);
            return true;
        }

        raise_window_tier2(hwnd);
        for delay_ms in KEY_FOCUS_RETRY_DELAYS_MS {
            thread::sleep(Duration::from_millis(delay_ms));
            if !unsafe { IsWindow(hwnd) }.as_bool() {
                return false;
            }
            if is_foreground_owned_by_target(hwnd) {
                self.occlusion.clear_key_cooldown(window_id);
                return true;
            }
        }

        let latest_fg_raw = unsafe { GetForegroundWindow() }.0 as usize;
        let latest_src = if latest_fg_raw != 0 {
            latest_fg_raw
        } else {
            fg_src
        };
        self.occlusion
            .record_key_cooldown(window_id, latest_src, Instant::now());
        if self.occlusion.should_emit_warn(Instant::now()) {
            tracing::warn!(
                window_id,
                fg_hwnd_raw = latest_fg_raw,
                "[window-input] 无法将前台焦点切回目标窗口，已拦截键盘/文本输入防误入其他应用"
            );
        }
        false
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
            self.occlusion.remove_window(window_id);
            if self.target_tracker.clear_if_matches(window_id) {
                self.bridge.reset_wheel_axis();
            }
            return Ok(());
        }
        let Some(mut bounds) = self.compute_window_bounds(hwnd) else {
            if self.held.take_closed_window_release(window_id, &event) {
                let _ = self.bridge.inject(&[event]);
            }
            if !unsafe { IsWindow(hwnd) }.as_bool() {
                self.occlusion.remove_window(window_id);
                if self.target_tracker.clear_if_matches(window_id) {
                    self.bridge.reset_wheel_axis();
                }
            }
            return Ok(());
        };
        if self.target_tracker.switch_to(window_id) {
            self.bridge.reset_wheel_axis();
        }

        // 先按事件类型执行遮挡/焦点校验与配对松键抑制；严禁在校验前调用 `note_pre_inject_cursor`（防取消虚拟屏归还定时）。
        let mut prefix_move: Option<(u16, u16)> = None;
        let mut expected_cursor_pt: Option<(i32, i32)> = None;
        let mut final_event = event;

        match event {
            InputEvent::MouseMove { x, y } => {
                self.occlusion.record_norm_pos(window_id, x, y);
                let (cx, cy) = clamp_norm_for_window(x, y, bounds.2, bounds.3);
                final_event = InputEvent::MouseMove { x: cx, y: cy };
                let (px, py) =
                    window_norm_to_physical(bounds.0, bounds.1, bounds.2, bounds.3, cx, cy);
                expected_cursor_pt = Some((px, py));
                // 物理屏模式且未按住拖拽时，若目标点被遮挡或越屏则直接跳过移动注入，不挪动宿主机鼠标也零无效 helper IPC。
                if self.virtual_display_id.is_none()
                    && !self.held.has_any_mouse_button_held()
                    && !matches!(
                        probe_point_occlusion(px, py, hwnd),
                        PointOcclusion::TargetWindow | PointOcclusion::SameAppOverlay
                    )
                {
                    return Ok(());
                }
            }
            InputEvent::MouseButton {
                button,
                pressed: true,
            } => {
                let Some(ClickTargetReady {
                    px,
                    py,
                    norm_opt,
                    bounds_or_raised,
                }) = self.ensure_point_uncovered_for_click(window_id, hwnd, &mut bounds)
                else {
                    self.occlusion.note_suppressed_mouse_down(
                        window_id,
                        button,
                        self.held.is_button_held_anywhere(button),
                    );
                    return Ok(());
                };
                self.occlusion
                    .clear_suppressed_mouse_down(window_id, button);
                if let Some((nx, ny)) = norm_opt {
                    if self.needs_prefix_mouse_move(px, py, bounds_or_raised) {
                        prefix_move = Some((nx, ny));
                        expected_cursor_pt = Some((px, py));
                    }
                }
            }
            InputEvent::MouseButton {
                button,
                pressed: false,
            } => {
                if self
                    .occlusion
                    .take_suppressed_mouse_up(button, self.held.is_button_held_anywhere(button))
                {
                    return Ok(());
                }
            }
            InputEvent::MouseWheel { .. } | InputEvent::MouseWheelPixel { .. } => {
                if unsafe { IsIconic(hwnd) }.as_bool() {
                    return Ok(());
                }
                let (px, py, norm_opt) =
                    self.resolve_target_point(window_id, bounds.0, bounds.1, bounds.2, bounds.3);
                if !matches!(
                    probe_point_occlusion(px, py, hwnd),
                    PointOcclusion::TargetWindow | PointOcclusion::SameAppOverlay
                ) {
                    return Ok(());
                }
                if let Some((nx, ny)) = norm_opt {
                    if self.needs_prefix_mouse_move(px, py, false) {
                        prefix_move = Some((nx, ny));
                        expected_cursor_pt = Some((px, py));
                    }
                }
            }
            InputEvent::Key {
                scancode,
                pressed: true,
                ..
            } => {
                // 防半截组合键：若当前窗有被抑制的修饰键，同步抑制非修饰键直至修饰键松开，杜绝放出裸字符。
                if !is_modifier_scancode(scancode)
                    && self.occlusion.has_suppressed_modifier(window_id)
                {
                    self.occlusion.note_suppressed_key_down(
                        window_id,
                        scancode,
                        self.held.is_key_held_anywhere(scancode),
                    );
                    return Ok(());
                }
                if !self.ensure_foreground_for_key_or_text(window_id, hwnd) {
                    self.occlusion.note_suppressed_key_down(
                        window_id,
                        scancode,
                        self.held.is_key_held_anywhere(scancode),
                    );
                    return Ok(());
                }
                self.occlusion
                    .clear_suppressed_key_down(window_id, scancode);
            }
            InputEvent::Key {
                scancode,
                pressed: false,
                ..
            } => {
                if self
                    .occlusion
                    .take_suppressed_key_up(scancode, self.held.is_key_held_anywhere(scancode))
                {
                    return Ok(());
                }
            }
            InputEvent::Sync => {}
        }

        let (ex, ey, ew, eh) =
            effective_window_bridge_bounds(bounds.0, bounds.1, bounds.2, bounds.3);
        self.bridge.set_screen_bounds(ex, ey, ew, eh);

        // 所有校验通过即将真正注入前，再记录物理屏光标基线，杜绝拦截路径取消 `CursorRestoreWorker` 定时器。
        let track_cursor = self.virtual_display_id.is_some() && Self::is_mouse_event(&final_event);
        if track_cursor {
            if let Some(cur) = current_os_cursor_pos() {
                let on_vd = is_point_in_any_rect(cur, &managed_vd_rects());
                self.cursor_restore.note_pre_inject_cursor(cur, on_vd);
            }
        }

        let inject_res = if let Some((mx, my)) = prefix_move {
            self.bridge
                .inject(&[InputEvent::MouseMove { x: mx, y: my }, final_event])
        } else {
            self.bridge.inject(&[final_event])
        };

        if let Err(err) = inject_res {
            if !unsafe { IsWindow(hwnd) }.as_bool() {
                if self
                    .held
                    .take_closed_window_release(window_id, &final_event)
                {
                    let _ = self.bridge.inject(&[final_event]);
                }
                self.occlusion.remove_window(window_id);
                if self.target_tracker.clear_if_matches(window_id) {
                    self.bridge.reset_wheel_axis();
                }
                if track_cursor {
                    self.cursor_restore.restore_immediately(false);
                }
                return Ok(());
            }
            return Err(err.to_string());
        }
        self.held.observe(window_id, &final_event);
        if track_cursor {
            let delay = self.restore_delay_for(&final_event);
            self.cursor_restore
                .schedule_after_inject(expected_cursor_pt, delay);
        }
        Ok(())
    }

    fn inject_window_unicode_text(&mut self, window_id: u32, text: &str) -> Result<(), String> {
        if text.is_empty() {
            return Ok(());
        }
        let hwnd = hwnd_from_id(window_id);
        if window_id == 0 || !unsafe { IsWindow(hwnd) }.as_bool() {
            self.occlusion.remove_window(window_id);
            if self.target_tracker.clear_if_matches(window_id) {
                self.bridge.reset_wheel_axis();
            }
            return Ok(());
        }
        if self.target_tracker.switch_to(window_id) {
            self.bridge.reset_wheel_axis();
        }
        if !self.ensure_foreground_for_key_or_text(window_id, hwnd) {
            return Ok(());
        }
        if let Err(err) = self.bridge.inject_unicode_text(text) {
            if !unsafe { IsWindow(hwnd) }.as_bool() {
                self.occlusion.remove_window(window_id);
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
                self.occlusion.clear_all();
                self.lift_tracker.clear();
                self.bridge.reset_wheel_axis();
                let _ = self.bridge.release_all_held();
                self.cursor_restore
                    .restore_immediately(self.virtual_display_id.is_some());
            }
            Some(wid) => {
                self.occlusion.clear_window_transient(wid);
                match self.held.take_window_release(wid) {
                    WindowReleasePlan::NoOp => {}
                    WindowReleasePlan::ReleaseBridgeAll => {
                        let _ = self.bridge.release_all_held();
                    }
                    WindowReleasePlan::InjectEvents(events) => {
                        let _ = self.bridge.inject(&events);
                    }
                }
            }
        }
    }

    fn poll_drag_out_events(&mut self) -> Vec<WindowDragOutEvent> {
        if self.pending_drag_out.is_empty() || self.watched_windows.is_empty() {
            self.pending_drag_out.clear();
            return Vec::new();
        }
        self.pending_drag_out
            .drain(..)
            .filter(|ev| self.watched_windows.contains(&ev.window_id))
            .collect()
    }

    fn set_content_inset(&mut self, window_id: u32, left: f64, top: f64, right: f64, bottom: f64) {
        if window_id == 0 {
            return;
        }
        let sanitize = |v: f64| if v.is_finite() && v > 0.0 { v } else { 0.0 };
        let inset = (
            sanitize(left),
            sanitize(top),
            sanitize(right),
            sanitize(bottom),
        );
        if inset == (0.0, 0.0, 0.0, 0.0) {
            self.content_insets.remove(&window_id);
        } else {
            self.content_insets.insert(window_id, inset);
        }
    }

    fn set_virtual_display_id(&mut self, display_id: Option<u32>) {
        let was_some = self.virtual_display_id.is_some();
        self.virtual_display_id = display_id;
        if was_some && display_id.is_none() {
            self.cursor_restore.restore_immediately(true);
        }
    }

    fn remove_window_state(&mut self, window_id: u32) {
        self.release_all_held_inputs(Some(window_id));
        self.occlusion.remove_window(window_id);
        self.content_insets.remove(&window_id);
        self.watched_windows.remove(&window_id);
        self.pending_drag_out.retain(|ev| ev.window_id != window_id);
        if self.target_tracker.clear_if_matches(window_id) {
            self.bridge.reset_wheel_axis();
        }
    }

    fn set_watched_windows(&mut self, window_ids: &[u32]) {
        self.watched_windows = window_ids.iter().copied().filter(|&id| id != 0).collect();
        // 注意：绝不在此清理 `content_insets`（对齐 macOS 与 core `last_router_content_insets` 去重契约；
        // `content_insets` 仅由 `set_content_inset(0,0,0,0)` 与 `remove_window_state` 生命周期管理）。
        self.pending_drag_out
            .retain(|ev| self.watched_windows.contains(&ev.window_id));
    }

    fn sync_lock_state(
        &mut self,
        caps_lock: Option<bool>,
        num_lock: Option<bool>,
        scroll_lock: Option<bool>,
        apply_hardware: bool,
    ) -> Result<(), String> {
        if let Some(v) = caps_lock {
            self.lock_state_cache.0 = Some(v);
        }
        if let Some(v) = num_lock {
            self.lock_state_cache.1 = Some(v);
        }
        if let Some(v) = scroll_lock {
            self.lock_state_cache.2 = Some(v);
        }
        if apply_hardware {
            self.bridge
                .sync_lock_state(caps_lock, num_lock, scroll_lock)
                .map(|_| ())
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

/// 按正确顺序合成最终窗口输入矩形：先在原始窗口外框上剥离 DWM 逻辑内边距还原真实可见内容区，
/// 再按需交由虚拟屏边界钳制，杜绝虚拟屏最大化/贴边窗口被双重裁剪导致四角点击偏移。
pub(crate) fn resolve_window_bounds_with_inset_and_vd(
    raw_rect: (i32, i32, u32, u32),
    content_inset: Option<(f64, f64, f64, f64)>,
    dpi_scale: f64,
    vd_rect: Option<(i32, i32, u32, u32)>,
) -> (f64, f64, u32, u32) {
    let base = (raw_rect.0 as f64, raw_rect.1 as f64, raw_rect.2, raw_rect.3);
    let content = match content_inset {
        Some(inset) => apply_logical_content_inset(base, inset, dpi_scale),
        None => base,
    };
    if let Some(vd) = vd_rect {
        clamp_window_bounds_to_virtual_display(
            (
                content.0.round() as i32,
                content.1.round() as i32,
                content.2,
                content.3,
            ),
            vd,
        )
    } else {
        content
    }
}

/// 将四边逻辑点内边距 `(left, top, right, bottom)` 按 DPI 缩放裁剪到物理窗口矩形内，
/// 保持剩余宽高至少 2px 以防除零或坐标反转。
pub(crate) fn apply_logical_content_inset(
    bounds: (f64, f64, u32, u32),
    inset: (f64, f64, f64, f64),
    dpi_scale: f64,
) -> (f64, f64, u32, u32) {
    let scale = if dpi_scale.is_finite() && dpi_scale > 0.0 {
        dpi_scale
    } else {
        1.0
    };
    let (x, y, w, h) = bounds;
    let l = (inset.0 * scale).max(0.0);
    let t = (inset.1 * scale).max(0.0);
    let r = (inset.2 * scale).max(0.0);
    let b = (inset.3 * scale).max(0.0);
    let wf = f64::from(w);
    let hf = f64::from(h);
    if l + r + 2.0 > wf || t + b + 2.0 > hf {
        return bounds;
    }
    let nw = (wf - l - r).round().max(2.0) as u32;
    let nh = (hf - t - b).round().max(2.0) as u32;
    (x + l, y + t, nw, nh)
}

#[cfg(test)]
#[path = "input_router_tests.rs"]
mod tests;
