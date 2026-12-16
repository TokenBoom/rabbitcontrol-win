//! 被控端窗口输入路由器（含关窗竞态静默守卫与 Unicode 文本注入）。

#![allow(unsafe_code)] // IsWindow / GetWindowRect / SetForegroundWindow FFI 边界

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rc_client_core::window_platform::WindowSilentInputRouter;
use rc_input::{InputEvent, InputInjector, MouseButton};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetForegroundWindow, GetWindowRect, IsWindow, SetCursorPos, SetForegroundWindow,
};

const CURSOR_RESTORE_DELAY_CLICK_MOVE: Duration = Duration::from_millis(180);
const CURSOR_RESTORE_DELAY_WHEEL: Duration = Duration::from_millis(20);
const CURSOR_RESTORE_DELAY_DRAG_HOLD: Duration = Duration::from_millis(3_000);
const CURSOR_RESTORE_DELAY_DRAG_RELEASE: Duration = Duration::from_millis(120);
const PHYSICAL_TAKEOVER_DISTANCE_PX: i32 = 8;
const VIRTUAL_DISPLAY_EDGE_INSET_PX: i32 = 2;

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

    /// 是否存在任一窗口正按住鼠标按钮（用于虚拟屏拖拽期延长光标归还延迟）。
    pub(crate) fn has_any_mouse_button_held(&self) -> bool {
        self.held_by_window.values().any(|entry| entry.buttons != 0)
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

/// 将窗口注入矩形钳制在隔离虚拟显示器安全内缩边界内（四周内缩 2px 防指针溢回物理屏）。
pub(crate) fn clamp_window_bounds_to_virtual_display(
    win: (i32, i32, u32, u32),
    vd: (i32, i32, u32, u32),
) -> (f64, f64, u32, u32) {
    let vd_l = vd.0.saturating_add(VIRTUAL_DISPLAY_EDGE_INSET_PX);
    let vd_t = vd.1.saturating_add(VIRTUAL_DISPLAY_EDGE_INSET_PX);
    let vd_r =
        vd.0.saturating_add(vd.2 as i32)
            .saturating_sub(VIRTUAL_DISPLAY_EDGE_INSET_PX);
    let vd_b =
        vd.1.saturating_add(vd.3 as i32)
            .saturating_sub(VIRTUAL_DISPLAY_EDGE_INSET_PX);
    if vd_r <= vd_l || vd_b <= vd_t {
        return (win.0 as f64, win.1 as f64, win.2.max(1), win.3.max(1));
    }
    let w_l = win.0;
    let w_t = win.1;
    let w_r = win.0.saturating_add(win.2 as i32);
    let w_b = win.1.saturating_add(win.3 as i32);
    let cl = w_l.max(vd_l);
    let ct = w_t.max(vd_t);
    let cr = w_r.min(vd_r);
    let cb = w_b.min(vd_b);
    if cr > cl && cb > ct {
        (cl as f64, ct as f64, (cr - cl) as u32, (cb - ct) as u32)
    } else {
        (win.0 as f64, win.1 as f64, win.2.max(1), win.3.max(1))
    }
}

pub(crate) fn is_point_in_any_rect(pt: (i32, i32), rects: &[(i32, i32, i32, i32)]) -> bool {
    rects
        .iter()
        .any(|&(l, t, r, b)| pt.0 >= l && pt.0 < r && pt.1 >= t && pt.1 < b)
}

pub(crate) fn cursor_distance_exceeds(a: (i32, i32), b: (i32, i32), threshold: i32) -> bool {
    let dx = (a.0 - b.0).abs();
    let dy = (a.1 - b.1).abs();
    dx > threshold || dy > threshold
}

fn managed_vd_rects() -> Vec<(i32, i32, i32, i32)> {
    rc_vdd_win::list_managed_displays()
        .into_iter()
        .map(|d| {
            let l = d.origin_x.round() as i32;
            let t = d.origin_y.round() as i32;
            (
                l,
                t,
                l.saturating_add(d.physical_width as i32),
                t.saturating_add(d.physical_height as i32),
            )
        })
        .collect()
}

fn current_os_cursor_pos() -> Option<(i32, i32)> {
    let mut pt = POINT::default();
    unsafe { GetCursorPos(&mut pt) }.ok()?;
    Some((pt.x, pt.y))
}

#[derive(Default)]
struct CursorRestoreState {
    saved_physical_pos: Option<(i32, i32)>,
    last_injected_pos: Option<(i32, i32)>,
    generation: u64,
    deadline: Option<Instant>,
    stop: bool,
}

/// 异步防阻塞光标归还线程（对齐 macOS 静默输入路由）：
/// - 全部 `GetCursorPos` / `SetCursorPos` 均在锁外执行；
/// - 单调 `generation` 防止高频注入与定时归还之间的 TOCTOU/ABA；
/// - 物理屏移动超过 `8px` 自动识别本地用户接管，绝不抢回鼠标。
struct CursorRestoreWorker {
    shared: Arc<(Mutex<CursorRestoreState>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl CursorRestoreWorker {
    fn new() -> Self {
        Self {
            shared: Arc::new((Mutex::new(CursorRestoreState::default()), Condvar::new())),
            thread: None,
        }
    }

    fn ensure_started(&mut self) {
        if self.thread.is_some() {
            return;
        }
        let shared = Arc::clone(&self.shared);
        self.thread = thread::Builder::new()
            .name("rc-win-cursor-restore".to_string())
            .spawn(move || cursor_restore_loop(shared))
            .ok();
    }

    fn note_pre_inject_cursor(&self, cur_pt: (i32, i32), on_virtual_display: bool) {
        let (lock, _) = &*self.shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.generation = st.generation.wrapping_add(1);
        st.deadline = None;
        if !on_virtual_display {
            st.saved_physical_pos = Some(cur_pt);
        }
    }

    fn schedule_after_inject(&mut self, expected_target_pt: Option<(i32, i32)>, delay: Duration) {
        self.ensure_started();
        let (lock, cvar) = &*self.shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if st.saved_physical_pos.is_none() {
            return;
        }
        st.generation = st.generation.wrapping_add(1);
        if let Some(pt) = expected_target_pt {
            st.last_injected_pos = Some(pt);
        }
        st.deadline = Some(Instant::now() + delay);
        cvar.notify_one();
    }

    fn restore_immediately(&self, force_on_vd_teardown: bool) {
        let (saved, last_inj) = {
            let (lock, _) = &*self.shared;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.generation = st.generation.wrapping_add(1);
            st.deadline = None;
            (st.saved_physical_pos.take(), st.last_injected_pos.take())
        };
        let Some((sx, sy)) = saved else {
            return;
        };
        if force_on_vd_teardown {
            // 虚拟屏拔除瞬间 OS 会把指针挤回物理屏边缘且托管表已清空，此时直接安全归还已保存的物理屏原位。
            let _ = unsafe { SetCursorPos(sx, sy) };
            return;
        }
        let Some(cur) = current_os_cursor_pos() else {
            return;
        };
        let vds = managed_vd_rects();
        let on_vd = is_point_in_any_rect(cur, &vds);
        if on_vd
            || last_inj.is_some_and(|inj| {
                !cursor_distance_exceeds(cur, inj, PHYSICAL_TAKEOVER_DISTANCE_PX)
            })
        {
            let _ = unsafe { SetCursorPos(sx, sy) };
        }
    }
}

impl Drop for CursorRestoreWorker {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.shared;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.stop = true;
            st.deadline = None;
            cvar.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn cursor_restore_loop(shared: Arc<(Mutex<CursorRestoreState>, Condvar)>) {
    let (lock, cvar) = &*shared;
    loop {
        let (target_gen, saved_opt, last_inj_opt) = {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if st.stop {
                    return;
                }
                match st.deadline {
                    None => {
                        st = cvar.wait(st).unwrap_or_else(|e| e.into_inner());
                    }
                    Some(dl) => {
                        let now = Instant::now();
                        if now < dl {
                            let (next_st, _) = cvar
                                .wait_timeout(st, dl - now)
                                .unwrap_or_else(|e| e.into_inner());
                            st = next_st;
                        } else {
                            st.deadline = None;
                            break (st.generation, st.saved_physical_pos, st.last_injected_pos);
                        }
                    }
                }
            }
        };

        let Some((sx, sy)) = saved_opt else {
            continue;
        };
        let Some(cur) = current_os_cursor_pos() else {
            continue;
        };
        let vds = managed_vd_rects();
        let on_vd = is_point_in_any_rect(cur, &vds);

        // 指针不在虚拟屏上：若从未将指针移至虚拟屏（如纯滚轮事件）或本地用户已在物理屏移动超过 8px，
        // 绝不将用户物理屏鼠标拉回旧坐标。
        if !on_vd
            && last_inj_opt
                .is_none_or(|inj| cursor_distance_exceeds(cur, inj, PHYSICAL_TAKEOVER_DISTANCE_PX))
        {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            if st.generation == target_gen {
                st.saved_physical_pos = None;
                st.last_injected_pos = None;
            }
            continue;
        }

        // 复检 generation 消除 TOCTOU/ABA 竞态，确认期间无新远端输入再离锁归还
        let should_restore = {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            if st.stop || st.generation != target_gen {
                false
            } else {
                st.saved_physical_pos = None;
                st.last_injected_pos = None;
                true
            }
        };
        if should_restore {
            let _ = unsafe { SetCursorPos(sx, sy) };
        }
    }
}

/// 面向单应用窗口的静默输入路由器。
pub(crate) struct WinWindowInputRouter {
    bridge: rc_input_win::InputBridge,
    target_tracker: WindowTargetTracker,
    held: WindowHeldRouterState,
    virtual_display_id: Option<u32>,
    cursor_restore: CursorRestoreWorker,
}

impl WinWindowInputRouter {
    pub(crate) fn new() -> Result<Self, String> {
        let bridge = rc_input_win::InputBridge::for_main_display().map_err(|e| e.to_string())?;
        Ok(Self {
            bridge,
            target_tracker: WindowTargetTracker::default(),
            held: WindowHeldRouterState::default(),
            virtual_display_id: None,
            cursor_restore: CursorRestoreWorker::new(),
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
        let (bx, by, bw, bh) = if let Some(vd_id) = self.virtual_display_id {
            if let Some(rec) = rc_vdd_win::registry::get_by_display_id(vd_id) {
                clamp_window_bounds_to_virtual_display(
                    (rect.left, rect.top, w, h),
                    (
                        rec.origin_x.round() as i32,
                        rec.origin_y.round() as i32,
                        rec.physical_width,
                        rec.physical_height,
                    ),
                )
            } else {
                (rect.left as f64, rect.top as f64, w, h)
            }
        } else {
            (rect.left as f64, rect.top as f64, w, h)
        };
        self.bridge.set_screen_bounds(bx, by, bw, bh);

        let track_cursor = self.virtual_display_id.is_some() && Self::is_mouse_event(&event);
        if track_cursor {
            if let Some(cur) = current_os_cursor_pos() {
                let on_vd = is_point_in_any_rect(cur, &managed_vd_rects());
                self.cursor_restore.note_pre_inject_cursor(cur, on_vd);
            }
        }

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
                if track_cursor {
                    self.cursor_restore.restore_immediately(false);
                }
                return Ok(());
            }
            return Err(err.to_string());
        }
        self.held.observe(window_id, &event);
        if track_cursor {
            // `InputBridge::inject` 为异步入队执行：直接根据注入边界与归一化坐标计算预期落点，
            // 避免入队瞬间立刻调用 GetCursorPos 误采到注入前的旧坐标而破坏 8px 物理接管判定。
            let expected_pt = match event {
                InputEvent::MouseMove { x, y } => Some((
                    bx.round() as i32 + rc_input::denormalize_coord(x, bw) as i32,
                    by.round() as i32 + rc_input::denormalize_coord(y, bh) as i32,
                )),
                _ => None,
            };
            let delay = self.restore_delay_for(&event);
            self.cursor_restore
                .schedule_after_inject(expected_pt, delay);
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

    fn release_all_held_inputs(&mut self, window_id: Option<u32>) {
        match window_id {
            None => {
                self.held.clear_all();
                self.bridge.reset_wheel_axis();
                let _ = self.bridge.release_all_held();
                self.cursor_restore
                    .restore_immediately(self.virtual_display_id.is_some());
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

    fn set_virtual_display_id(&mut self, display_id: Option<u32>) {
        let was_some = self.virtual_display_id.is_some();
        self.virtual_display_id = display_id;
        if was_some && display_id.is_none() {
            self.cursor_restore.restore_immediately(true);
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
