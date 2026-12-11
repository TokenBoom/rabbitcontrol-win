//! 注入目标屏幕边界：主显示器物理探测 + 边界跟踪器 + 虚拟桌面坐标映射纯函数。
//!
//! 背景：core 只在「切换显示器 / 切换分辨率 / 会话 detach」时才下发真实边界；首次连接主屏且
//! 未切换过分辨率时注入器从未收到边界，若沿用写死的 `1920×1080` 会让落点按比例缩小
//! （例如 2560×1440 主屏只能到 75%，右下角够不到）。本模块让注入器在 core 未显式下发前
//! 自行读取主显示器当前物理边界，并在显示模式变化时节流刷新；core 一旦显式下发即以 core 为准。
//!
//! 并发：[`BoundsTracker`] 为 `rc-win-input` 工作线程私有状态，无锁、无共享。
//!
//! 安全性：`unsafe` 仅限 `EnumDisplaySettingsW` / `GetMonitorInfoW` 调用与 `DEVMODEW` 联合体字段读取。

#![allow(unsafe_code)]

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{POINT, POINTL};
use windows::Win32::Graphics::Gdi::{
    EnumDisplaySettingsW, GetMonitorInfoW, MonitorFromPoint, DEVMODEW, ENUM_CURRENT_SETTINGS,
    MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTOPRIMARY,
};

/// 隐式（未被 core 显式下发）边界的最小重新探测间隔。
pub(crate) const PROBE_INTERVAL: Duration = Duration::from_secs(1);
/// 探测失败且 core 未下发时的最后兜底（与历史默认一致）。
const FALLBACK_WIDTH: u32 = 1920;
const FALLBACK_HEIGHT: u32 = 1080;

/// 目标屏幕在虚拟桌面中的物理边界。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Bounds {
    pub(crate) origin_x: f64,
    pub(crate) origin_y: f64,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl Bounds {
    /// 历史兜底边界（`0,0,1920×1080`）。
    pub(crate) const FALLBACK: Bounds = Bounds {
        origin_x: 0.0,
        origin_y: 0.0,
        width: FALLBACK_WIDTH,
        height: FALLBACK_HEIGHT,
    };

    /// 尺寸合法（非零）。
    pub(crate) fn is_valid(self) -> bool {
        self.width > 0 && self.height > 0
    }
}

/// 查询主显示器当前物理边界（`EnumDisplaySettingsW(ENUM_CURRENT_SETTINGS)`，与进程 DPI 感知无关）。
///
/// 先按主显示器设备名查询；失败（锁屏冷启动 / 无设备名）回退到 `EnumDisplaySettingsW(NULL, ..)`。
pub(crate) fn query_primary_bounds() -> Option<Bounds> {
    if let Some(name) = primary_device_name() {
        if let Some(bounds) = current_bounds(windows::core::PCWSTR(name.as_ptr())) {
            return Some(bounds);
        }
    }
    current_bounds(windows::core::PCWSTR::null())
}

fn primary_device_name() -> Option<Vec<u16>> {
    let monitor = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: `cbSize` 声明为 `MONITORINFOEXW`，API 会写入 `szDevice`；指针必须从整个结构体派生，
    // 而不是仅派生自 `monitorInfo` 字段，避免越界写入超出引用的来源范围。
    let info_ptr = std::ptr::addr_of_mut!(info).cast::<MONITORINFO>();
    if !unsafe { GetMonitorInfoW(monitor, info_ptr) }.as_bool() {
        return None;
    }
    let len = info
        .szDevice
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(info.szDevice.len());
    if len == 0 {
        return None;
    }
    let mut name = info.szDevice[..len].to_vec();
    name.push(0);
    Some(name)
}

fn current_bounds(device: windows::core::PCWSTR) -> Option<Bounds> {
    let mut mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    if !unsafe { EnumDisplaySettingsW(device, ENUM_CURRENT_SETTINGS, &mut mode) }.as_bool() {
        return None;
    }
    if mode.dmPelsWidth == 0 || mode.dmPelsHeight == 0 {
        return None;
    }
    // SAFETY: `dmPosition` 是 `POINTL`（两个 i32），任何位模式都有效；当前模式一定带位置。
    let POINTL { x, y } = unsafe { mode.Anonymous1.Anonymous2.dmPosition };
    Some(Bounds {
        origin_x: f64::from(x),
        origin_y: f64::from(y),
        width: mode.dmPelsWidth,
        height: mode.dmPelsHeight,
    })
}

/// 注入目标边界跟踪器（`rc-win-input` 工作线程私有；探测函数与时间由调用方注入，便于单测）。
#[derive(Debug)]
pub(crate) struct BoundsTracker {
    current: Bounds,
    explicit: bool,
    last_probe: Instant,
}

impl BoundsTracker {
    /// 以首次探测结果创建（探测失败回退 [`Bounds::FALLBACK`]；下一次事件 1 s 后重试）。
    pub(crate) fn new(initial_probe: Option<Bounds>, now: Instant) -> Self {
        Self {
            current: initial_probe
                .filter(|b| b.is_valid())
                .unwrap_or(Bounds::FALLBACK),
            explicit: false,
            last_probe: now,
        }
    }

    /// 当前边界。
    pub(crate) fn current(&self) -> Bounds {
        self.current
    }

    /// core / 窗口路由器显式下发边界：此后永不再探测，一律以显式值为准。
    pub(crate) fn set_explicit(&mut self, bounds: Bounds) {
        self.explicit = true;
        self.current = bounds;
    }

    /// 隐式边界的节流刷新：显式后恒返回 `None`；距上次探测不足 [`PROBE_INTERVAL`] 返回 `None`；
    /// 到期调用 `probe`，仅当结果合法且与当前不同才更新并返回 `Some(新边界)`。
    pub(crate) fn maybe_refresh(
        &mut self,
        now: Instant,
        probe: impl FnOnce() -> Option<Bounds>,
    ) -> Option<Bounds> {
        if self.explicit {
            return None;
        }
        if now.saturating_duration_since(self.last_probe) < PROBE_INTERVAL {
            return None;
        }
        self.last_probe = now;
        let probed = probe().filter(|b| b.is_valid())?;
        if probed == self.current {
            return None;
        }
        self.current = probed;
        Some(probed)
    }
}

/// 归一化坐标 `(0..=65535)`（相对目标屏）→ 目标屏物理像素。
pub(crate) fn map_to_physical(bounds: Bounds, x: u16, y: u16) -> (i32, i32) {
    let px = bounds.origin_x + (f64::from(x) / 65535.0) * f64::from(bounds.width.max(1));
    let py = bounds.origin_y + (f64::from(y) / 65535.0) * f64::from(bounds.height.max(1));
    (px.round() as i32, py.round() as i32)
}

/// 归一化坐标 → 虚拟桌面绝对坐标 `(0..=65535)`（`MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`）。
///
/// `vrect = (SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN)`。
pub(crate) fn map_to_virtual(
    bounds: Bounds,
    x: u16,
    y: u16,
    vrect: (i32, i32, i32, i32),
) -> (i32, i32) {
    let (vx, vy, vw, vh) = vrect;
    let vw = f64::from(vw.max(1));
    let vh = f64::from(vh.max(1));
    let px = bounds.origin_x + (f64::from(x) / 65535.0) * f64::from(bounds.width.max(1));
    let py = bounds.origin_y + (f64::from(y) / 65535.0) * f64::from(bounds.height.max(1));
    let nx = ((px - f64::from(vx)) * 65535.0 / vw).round() as i32;
    let ny = ((py - f64::from(vy)) * 65535.0 / vh).round() as i32;
    (nx.clamp(0, 65535), ny.clamp(0, 65535))
}

#[cfg(test)]
#[path = "display_probe_tests.rs"]
mod tests;
