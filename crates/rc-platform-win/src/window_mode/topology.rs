//! 被控端共享窗口拓扑采集与变化监控。

#![allow(unsafe_code)] // EnumWindows / GetWindowRect / GetDpiForWindow FFI 边界

use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

use rc_client_core::display_ctrl::{
    WindowDisplaySchemeMode, WindowKind, WindowTopologyItem, WindowTopologyState,
    DEFAULT_WINDOW_SCALE_FACTOR,
};
use rc_client_core::window_platform::{WindowTopologyMonitor, WindowTopologySnapshot};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindow, GetWindowLongW, GetWindowRect, IsIconic, GWL_STYLE, GW_OWNER,
    WS_THICKFRAME,
};

use super::catalog::{is_shareable_top_level_window, window_title};

/// 将物理像素尺寸按窗口 DPI 缩放因子（如 `100` / `125` / `200`）归一化为逻辑点尺寸（P0-1）。
///
/// 对齐 macOS `CGWindow` 逻辑点上报口径，避免 `rabbitcontrol-core` 按 `rel_w * scale_factor`
/// 推流时发生 2× 虚拟屏双重放大（4K → 8K）。
pub(crate) fn physical_to_logical_size(phys_w: u32, phys_h: u32, scale_factor: u16) -> (u32, u32) {
    let scale = f64::from(scale_factor.max(100)) / 100.0;
    let lw = (f64::from(phys_w) / scale).round().max(1.0) as u32;
    let lh = (f64::from(phys_h) / scale).round().max(1.0) as u32;
    (lw, lh)
}

/// 将物理坐标原点按窗口 DPI 缩放因子归一化为逻辑点坐标（仅作控制端相对排布参考）。
pub(crate) fn physical_to_logical_origin(x: i32, y: i32, scale_factor: u16) -> (i32, i32) {
    let scale = f64::from(scale_factor.max(100)) / 100.0;
    (
        (f64::from(x) / scale).round() as i32,
        (f64::from(y) / scale).round() as i32,
    )
}

struct WindowCollector<'a> {
    self_pid: u32,
    tracked_apps: &'a [String],
    next_z: i32,
    items: Vec<(WindowTopologyItem, u32)>,
}

unsafe extern "system" fn enum_windows_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam.0 as *mut WindowCollector<'_>);
    if let Some((pid, exe_path)) = is_shareable_top_level_window(hwnd, ctx.self_pid) {
        let app_id = exe_path.to_lowercase();
        if ctx.tracked_apps.iter().any(|id| id == &app_id) {
            let mut rect = RECT::default();
            if GetWindowRect(hwnd, &mut rect).is_ok() {
                let w = (rect.right - rect.left).max(0) as u32;
                let h = (rect.bottom - rect.top).max(0) as u32;
                if w > 0 && h > 0 {
                    let window_id = hwnd.0 as usize as u32;
                    let state = if IsIconic(hwnd).as_bool() {
                        WindowTopologyState::Minimized
                    } else {
                        WindowTopologyState::Normal
                    };
                    let dpi = GetDpiForWindow(hwnd);
                    let scale_factor = if dpi == 0 {
                        DEFAULT_WINDOW_SCALE_FACTOR
                    } else {
                        ((dpi as f32 / 96.0) * 100.0).round() as u16
                    };
                    let (rel_x, rel_y) =
                        physical_to_logical_origin(rect.left, rect.top, scale_factor);
                    let (rel_w, rel_h) = physical_to_logical_size(w, h, scale_factor);
                    let owner = GetWindow(hwnd, GW_OWNER).ok().and_then(|o| {
                        let oid = o.0 as usize as u32;
                        (oid != 0).then_some(oid)
                    });
                    let kind = if owner.is_some() {
                        WindowKind::Secondary
                    } else {
                        WindowKind::Main
                    };
                    let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
                    let resizable = (style & WS_THICKFRAME.0) != 0;
                    let title = window_title(hwnd).unwrap_or_default();
                    let z_order = ctx.next_z;
                    ctx.next_z += 1;

                    ctx.items.push((
                        WindowTopologyItem {
                            window_id,
                            stream_id: 0,
                            app_id,
                            parent_window_id: owner,
                            kind,
                            state,
                            rel_x,
                            rel_y,
                            rel_w,
                            rel_h,
                            scale_factor,
                            title,
                            z_order,
                            resizable,
                            is_overlay_preview: false,
                            live_icon_hash: None,
                            content_inset: None,
                        },
                        pid,
                    ));
                }
            }
        }
    }
    BOOL(1)
}

/// 枚举属于目标应用列表的窗口及各自 PID。
pub(crate) fn collect_app_windows_with_pids(app_ids: &[String]) -> Vec<(WindowTopologyItem, u32)> {
    if app_ids.is_empty() {
        return Vec::new();
    }
    let normalized: Vec<String> = app_ids.iter().map(|s| s.to_lowercase()).collect();
    let mut ctx = WindowCollector {
        self_pid: unsafe { GetCurrentProcessId() },
        tracked_apps: &normalized,
        next_z: 0,
        items: Vec::new(),
    };
    let _ = unsafe { EnumWindows(Some(enum_windows_cb), LPARAM((&raw mut ctx) as isize)) };
    ctx.items
}

/// 枚举属于目标应用列表的窗口拓扑条目。
pub(crate) fn collect_app_windows(app_ids: &[String]) -> Vec<WindowTopologyItem> {
    collect_app_windows_with_pids(app_ids)
        .into_iter()
        .map(|(item, _)| item)
        .collect()
}

/// 常态拓扑轮询周期（750ms，对齐 macOS 拓扑监控器，防止 60Hz `EnumWindows` 风暴）。
const NORMAL_TOPOLOGY_POLL_INTERVAL: Duration = Duration::from_millis(750);
/// 用户交互后的短周期快速补扫时间表（捕获右键菜单、弹出面板与对话框）。
const INTERACTION_BURST_OFFSETS_MS: [u64; 3] = [45, 140, 260];

/// Win32 窗口拓扑变化监控器。
pub(crate) struct WinTopologyMonitor {
    tracked_apps: Vec<String>,
    display_scheme: WindowDisplaySchemeMode,
    revision: u64,
    last_windows: Vec<WindowTopologyItem>,
    last_pids: Vec<u32>,
    last_poll_at: Option<Instant>,
    burst_deadlines: VecDeque<Instant>,
    dirty: bool,
    stopped: bool,
}

impl WinTopologyMonitor {
    pub(crate) fn new() -> Self {
        Self {
            tracked_apps: Vec::new(),
            display_scheme: WindowDisplaySchemeMode::PhysicalScreen,
            revision: 0,
            last_windows: Vec::new(),
            last_pids: Vec::new(),
            last_poll_at: None,
            burst_deadlines: VecDeque::new(),
            dirty: false,
            stopped: false,
        }
    }

    fn should_scan_now(&mut self, now: Instant) -> bool {
        if self.dirty || self.last_poll_at.is_none() {
            return true;
        }
        let mut burst_due = false;
        while self.burst_deadlines.front().is_some_and(|&due| now >= due) {
            self.burst_deadlines.pop_front();
            burst_due = true;
        }
        if burst_due {
            return true;
        }
        self.last_poll_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= NORMAL_TOPOLOGY_POLL_INTERVAL)
    }

    /// 排入交互后快速补扫时间点：若队列已有更早待到期项则保留不后推，避免 60–240Hz `MouseMove` 饿死 45ms 补扫。
    fn schedule_interaction_burst_at(&mut self, now: Instant) {
        if self.burst_deadlines.is_empty() {
            for offset_ms in INTERACTION_BURST_OFFSETS_MS {
                self.burst_deadlines
                    .push_back(now + Duration::from_millis(offset_ms));
            }
            return;
        }
        let tail = now + Duration::from_millis(*INTERACTION_BURST_OFFSETS_MS.last().unwrap());
        if self.burst_deadlines.back().is_none_or(|&prev| tail > prev) {
            if self.burst_deadlines.len() > INTERACTION_BURST_OFFSETS_MS.len() {
                let _ = self.burst_deadlines.pop_back();
            }
            self.burst_deadlines.push_back(tail);
        }
    }
}

impl WindowTopologyMonitor for WinTopologyMonitor {
    fn set_tracked_apps(&mut self, app_ids: &[String]) {
        if self.stopped {
            return;
        }
        let next: Vec<String> = app_ids.iter().map(|s| s.to_lowercase()).collect();
        if next != self.tracked_apps {
            self.tracked_apps = next;
            self.dirty = true;
        }
    }

    fn set_display_scheme(&mut self, scheme: WindowDisplaySchemeMode) -> Result<(), String> {
        if self.stopped {
            return Ok(());
        }
        if self.display_scheme != scheme {
            self.display_scheme = scheme;
            self.dirty = true;
        }
        Ok(())
    }

    fn notify_user_interaction(&mut self) {
        if self.stopped {
            return;
        }
        self.schedule_interaction_burst_at(Instant::now());
    }

    fn poll_topology(&mut self) -> Option<WindowTopologySnapshot> {
        if self.stopped {
            return None;
        }
        let now = Instant::now();
        if !self.should_scan_now(now) {
            return None;
        }
        self.last_poll_at = Some(now);

        let pairs = collect_app_windows_with_pids(&self.tracked_apps);
        let mut pids_set = HashSet::new();
        let mut windows = Vec::with_capacity(pairs.len());
        for (item, pid) in pairs {
            pids_set.insert(pid);
            windows.push(item);
        }
        let mut pids: Vec<u32> = pids_set.into_iter().collect();
        pids.sort_unstable();
        self.last_pids = pids;

        if !self.dirty && windows == self.last_windows {
            return None;
        }
        self.dirty = false;
        self.revision = self.revision.saturating_add(1);
        self.last_windows = windows.clone();
        Some(WindowTopologySnapshot {
            revision: self.revision,
            windows,
        })
    }

    fn tracked_app_pids(&self) -> Vec<u32> {
        self.last_pids.clone()
    }

    fn stop(&mut self) {
        self.stopped = true;
        self.tracked_apps.clear();
        self.last_windows.clear();
        self.last_pids.clear();
        self.burst_deadlines.clear();
        self.last_poll_at = None;
        self.dirty = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_frequency_mouse_move_does_not_starve_45ms_burst_scan() {
        let mut mon = WinTopologyMonitor::new();
        let t0 = Instant::now();
        mon.last_poll_at = Some(t0);
        mon.dirty = false;

        // 模拟每 10ms 连续 MouseMove 调用 notify_user_interaction
        for step in 0..5 {
            mon.schedule_interaction_burst_at(t0 + Duration::from_millis(step * 10));
        }
        // 到 45ms 时队首补扫必须按期触发，绝不可被后续交互推迟到 750ms
        assert!(mon.should_scan_now(t0 + Duration::from_millis(45)));
    }
}
