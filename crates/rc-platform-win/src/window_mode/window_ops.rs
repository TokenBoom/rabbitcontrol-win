//! 单应用窗口模式虚拟屏迁窗、紧急救窗、安全缩放与防失踪落盘日志（对齐 macOS `window_ops.rs`）。
//!
//! 关键工程与安全不变量：
//! - **P0-1 坐标闭环**：`resize_window` 接收逻辑尺寸（pt），按窗口所在显示器当前 DPI 换算为物理像素，
//!   当窗口位于隔离虚拟显示器时强制钳制在虚拟屏安全区内，绝不允许被远端缩放事件拖回物理屏；
//! - **P1-3 防阴影溢出**：迁窗目标工作区四周内缩 `>= 24px`（高于 Win10/11 7px DWM 隐形边框与阴影），
//!   迁入校验采用 `DwmGetWindowAttribute(DWMWA_EXTENDED_FRAME_BOUNDS)` 真实可视边框；
//! - **主窗优先守卫**：严格遵守「仅主窗迁入并验证落在虚拟屏后才迁子窗」；遇到高权限 UIPI 提权应用
//!   或自定位锁屏应用时返回 `Ok(0)` 交由 `core` 自动回退物理屏直采；
//! - **崩溃防失踪**：迁窗成功后原子落盘 `%LOCALAPPDATA%\RabbitControl\virtual_display_rescue.json`
//!   （拒绝符号链接 / Junction `FILE_ATTRIBUTE_REPARSE_POINT`），进程重启时校验 `IsWindow` + `PID` + `exe_path`
//!   三重防复用，将残留屏幕外窗口安全救回主物理屏；
//! - **零死锁**：内存台账 `MIGRATED_WINDOWS` 永远是纯内存叶子锁，绝不持锁调用任何 Win32 窗口 API 或文件 I/O。

#![allow(unsafe_code)] // Win32 窗口位置 / DWM / Monitor / 文件属性 FFI 边界

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use rc_client_core::display_ctrl::{
    WindowKind, WindowTopologyState, MIN_WINDOW_RESIZE_HEIGHT, MIN_WINDOW_RESIZE_WIDTH,
};
use serde::{Deserialize, Serialize};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, MonitorFromPoint, MonitorFromRect, MonitorFromWindow,
    HDC, HMONITOR, MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::Storage::FileSystem::{
    GetFileAttributesW, FILE_ATTRIBUTE_REPARSE_POINT, INVALID_FILE_ATTRIBUTES,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow, IsZoomed,
    SetWindowPos, ShowWindow, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SW_MAXIMIZE, SW_RESTORE,
};

use super::catalog::{is_shareable_top_level_window, process_exe_path};
use super::input_router::hwnd_from_id;
use super::topology::collect_app_windows_with_pids;

/// 虚拟显示器工作区四周安全内边距（物理像素，大于 Win10/11 7px DWM 阴影避免跨屏漏出，P1-3）。
pub(crate) const SAFE_AREA_INSET_PX: i32 = 24;
/// 多窗口级联偏移步长（物理像素）。
const CASCADE_STEP_PX: i32 = 28;
/// 迁入后二次验证前的短暂等待（让目标应用响应 `WM_DPICHANGED`）。
const POST_MOVE_DPI_SETTLE_MS: u64 = 20;

/// 纯整数矩形（跨平台纯逻辑与单测用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RectI32 {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl RectI32 {
    pub(crate) fn from_win(r: RECT) -> Self {
        Self {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }

    pub(crate) fn width(self) -> i32 {
        (self.right - self.left).max(0)
    }

    pub(crate) fn height(self) -> i32 {
        (self.bottom - self.top).max(0)
    }

    pub(crate) fn intersection_area(self, other: Self) -> i64 {
        let l = self.left.max(other.left);
        let t = self.top.max(other.top);
        let r = self.right.min(other.right);
        let b = self.bottom.min(other.bottom);
        if r <= l || b <= t {
            return 0;
        }
        i64::from(r - l) * i64::from(b - t)
    }
}

/// 单个已迁移至隔离虚拟显示器的窗口原始档案（内存台账与落盘防失踪日志共用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MigratedWindowRecord {
    pub window_id: u32,
    pub pid: u32,
    pub app_id: String,
    pub virtual_display_id: u32,
    pub orig_x: i32,
    pub orig_y: i32,
    pub orig_w: u32,
    pub orig_h: u32,
    pub was_maximized: bool,
}

static MIGRATED_WINDOWS: OnceLock<Mutex<HashMap<u32, MigratedWindowRecord>>> = OnceLock::new();
static JOURNAL_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn migrated_map() -> &'static Mutex<HashMap<u32, MigratedWindowRecord>> {
    MIGRATED_WINDOWS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn journal_lock() -> &'static Mutex<()> {
    JOURNAL_LOCK.get_or_init(|| Mutex::new(()))
}

/// 计算虚拟显示器内部安全工作区（四周内缩 `SAFE_AREA_INSET_PX`，防 DWM 阴影外溢到物理屏）。
pub(crate) fn compute_display_safe_area(work_area: RectI32) -> RectI32 {
    let inset_x = SAFE_AREA_INSET_PX.min((work_area.width() - MIN_WINDOW_RESIZE_WIDTH as i32) / 2);
    let inset_y =
        SAFE_AREA_INSET_PX.min((work_area.height() - MIN_WINDOW_RESIZE_HEIGHT as i32) / 2);
    let inset_x = inset_x.max(0);
    let inset_y = inset_y.max(0);
    RectI32 {
        left: work_area.left + inset_x,
        top: work_area.top + inset_y,
        right: work_area.right - inset_x,
        bottom: work_area.bottom - inset_y,
    }
}

/// 判定窗口（可视边框）是否有效落在目标显示器区域内（中心点落入或 >=50% 面积重叠）。
pub(crate) fn is_rect_on_display(win_rect: RectI32, display_rect: RectI32) -> bool {
    let w = win_rect.width();
    let h = win_rect.height();
    if w <= 0 || h <= 0 {
        return false;
    }
    let cx = win_rect.left + w / 2;
    let cy = win_rect.top + h / 2;
    if cx >= display_rect.left
        && cx < display_rect.right
        && cy >= display_rect.top
        && cy < display_rect.bottom
    {
        return true;
    }
    let win_area = i64::from(w) * i64::from(h);
    let overlap = win_rect.intersection_area(display_rect);
    overlap * 2 >= win_area
}

/// 规划窗口迁入虚拟屏安全区后的 `(x, y, width, height)`（钳制宽高并按序号级联）。
pub(crate) fn plan_migration_placement(
    win_w: i32,
    win_h: i32,
    safe_area: RectI32,
    cascade_idx: usize,
) -> (i32, i32, i32, i32) {
    let max_w = safe_area.width().max(MIN_WINDOW_RESIZE_WIDTH as i32);
    let max_h = safe_area.height().max(MIN_WINDOW_RESIZE_HEIGHT as i32);
    let target_w = win_w.clamp(MIN_WINDOW_RESIZE_WIDTH as i32, max_w);
    let target_h = win_h.clamp(MIN_WINDOW_RESIZE_HEIGHT as i32, max_h);
    let avail_x = (safe_area.width() - target_w).max(0);
    let avail_y = (safe_area.height() - target_h).max(0);
    let step = (cascade_idx as i32).saturating_mul(CASCADE_STEP_PX);
    let dx = if avail_x > 0 { step % (avail_x + 1) } else { 0 };
    let dy = if avail_y > 0 { step % (avail_y + 1) } else { 0 };
    (safe_area.left + dx, safe_area.top + dy, target_w, target_h)
}

/// 规划窗口救回主物理屏工作区的目标矩形 `(x, y, width, height)`。
pub(crate) fn plan_rescue_placement(
    orig: Option<&MigratedWindowRecord>,
    cur_w: i32,
    cur_h: i32,
    main_work: RectI32,
    cascade_idx: usize,
) -> (i32, i32, i32, i32) {
    if let Some(rec) = orig {
        let orig_rect = RectI32 {
            left: rec.orig_x,
            top: rec.orig_y,
            right: rec.orig_x.saturating_add(rec.orig_w as i32),
            bottom: rec.orig_y.saturating_add(rec.orig_h as i32),
        };
        // 若原始位置标题栏区域仍有效落在主屏工作区内，则精准恢复原位与原尺寸
        let title_strip = RectI32 {
            left: orig_rect.left,
            top: orig_rect.top,
            right: orig_rect.right,
            bottom: orig_rect.top.saturating_add(48).min(orig_rect.bottom),
        };
        if title_strip.intersection_area(main_work) >= 4_000 {
            let max_w = main_work.width().max(MIN_WINDOW_RESIZE_WIDTH as i32);
            let max_h = main_work.height().max(MIN_WINDOW_RESIZE_HEIGHT as i32);
            let w = (rec.orig_w as i32).clamp(MIN_WINDOW_RESIZE_WIDTH as i32, max_w);
            let h = (rec.orig_h as i32).clamp(MIN_WINDOW_RESIZE_HEIGHT as i32, max_h);
            return (rec.orig_x, rec.orig_y, w, h);
        }
    }
    let safe_main = compute_display_safe_area(main_work);
    plan_migration_placement(cur_w, cur_h, safe_main, cascade_idx)
}

/// 规划 `resize_window` 的物理目标位置与尺寸（P0-1）：
/// - 当窗口位于隔离虚拟显示器时，强制将宽高与左上角钳制在虚拟屏安全区内，
///   忽略任何试图把窗口拉回物理屏坐标的 `req_pos`；
/// - 当窗口位于物理屏时，保留既有行为（仅传入 `Some` 位置才移动）。
pub(crate) fn plan_window_resize_clamped(
    cur_rect: RectI32,
    target_phys_w: i32,
    target_phys_h: i32,
    req_pos: Option<(i32, i32)>,
    on_virtual_display: bool,
    monitor_work: RectI32,
) -> (Option<(i32, i32)>, i32, i32) {
    let min_w = MIN_WINDOW_RESIZE_WIDTH as i32;
    let min_h = MIN_WINDOW_RESIZE_HEIGHT as i32;
    if !on_virtual_display {
        return (req_pos, target_phys_w.max(min_w), target_phys_h.max(min_h));
    }
    let safe = compute_display_safe_area(monitor_work);
    let max_w = safe.width().max(min_w);
    let max_h = safe.height().max(min_h);
    let w = target_phys_w.clamp(min_w, max_w);
    let h = target_phys_h.clamp(min_h, max_h);
    let max_x = (safe.right - w).max(safe.left);
    let max_y = (safe.bottom - h).max(safe.top);
    let nx = cur_rect.left.clamp(safe.left, max_x);
    let ny = cur_rect.top.clamp(safe.top, max_y);
    (Some((nx, ny)), w, h)
}

/// 将控制端传来的逻辑尺寸按目标窗口实时 DPI 换算为 Win32 物理像素尺寸。
pub(crate) fn logical_to_physical_size(logical_w: u32, logical_h: u32, dpi: u32) -> (i32, i32) {
    let scale = if dpi == 0 {
        1.0
    } else {
        (f64::from(dpi) / 96.0).max(1.0)
    };
    let pw = (f64::from(logical_w.max(MIN_WINDOW_RESIZE_WIDTH)) * scale)
        .round()
        .max(f64::from(MIN_WINDOW_RESIZE_WIDTH)) as i32;
    let ph = (f64::from(logical_h.max(MIN_WINDOW_RESIZE_HEIGHT)) * scale)
        .round()
        .max(f64::from(MIN_WINDOW_RESIZE_HEIGHT)) as i32;
    (pw, ph)
}

fn rescue_journal_path() -> PathBuf {
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        let trimmed = local_app_data.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed)
                .join("RabbitControl")
                .join("virtual_display_rescue.json");
        }
    }
    std::env::temp_dir()
        .join("RabbitControl")
        .join("virtual_display_rescue.json")
}

fn is_reparse_point(path: &Path) -> bool {
    let wide: Vec<u16> = path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
}

fn sync_rescue_journal_from_map() {
    // 严格遵守单一锁序 `JOURNAL_LOCK -> MIGRATED_WINDOWS`，消除并发迁窗与救窗之间的陈旧快照覆写竞态。
    let _guard = journal_lock().lock().unwrap_or_else(|e| e.into_inner());
    let records: Vec<MigratedWindowRecord> = {
        let map = migrated_map().lock().unwrap_or_else(|e| e.into_inner());
        map.values().cloned().collect()
    };
    let path = rescue_journal_path();
    let Some(parent) = path.parent() else {
        return;
    };
    if is_reparse_point(parent) || is_reparse_point(&path) {
        tracing::warn!(
            path = %path.display(),
            "[window-ops] 检测到救援日志路径为符号链接/挂载点，拒绝写入"
        );
        return;
    }
    if records.is_empty() {
        let _ = std::fs::remove_file(&path);
        return;
    }
    if let Err(err) = std::fs::create_dir_all(parent) {
        tracing::warn!("[window-ops] 创建救援日志目录失败：{err}");
        return;
    }
    if is_reparse_point(parent) {
        return;
    }
    let Ok(payload) = serde_json::to_vec_pretty(&records) else {
        return;
    };
    let tmp = parent.join(format!("virtual_display_rescue.tmp.{}", std::process::id()));
    if is_reparse_point(&tmp) {
        return;
    }
    if let Err(err) = std::fs::write(&tmp, payload) {
        tracing::warn!("[window-ops] 写入临时救援日志失败：{err}");
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    if let Err(err) = std::fs::rename(&tmp, &path) {
        tracing::warn!("[window-ops] 原子替换救援日志失败：{err}");
        let _ = std::fs::remove_file(&tmp);
    }
}

fn load_rescue_journal() -> Vec<MigratedWindowRecord> {
    let _guard = journal_lock().lock().unwrap_or_else(|e| e.into_inner());
    let path = rescue_journal_path();
    if let Some(parent) = path.parent() {
        if is_reparse_point(parent) {
            return Vec::new();
        }
    }
    if is_reparse_point(&path) || !path.exists() {
        return Vec::new();
    }
    let Ok(bytes) = std::fs::read(&path) else {
        return Vec::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn remove_rescue_journal() {
    let _guard = journal_lock().lock().unwrap_or_else(|e| e.into_inner());
    let path = rescue_journal_path();
    if !is_reparse_point(&path) {
        let _ = std::fs::remove_file(&path);
    }
}

/// 读取窗口的 DWM 真实可视边框（P1-3），失败时回退 `GetWindowRect`。
pub(crate) fn window_extended_bounds(hwnd: HWND) -> Option<RectI32> {
    let mut rect = RECT::default();
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast::<c_void>(),
            size_of::<RECT>() as u32,
        )
    };
    if hr.is_ok() && rect.right > rect.left && rect.bottom > rect.top {
        return Some(RectI32::from_win(rect));
    }
    if unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok()
        && rect.right > rect.left
        && rect.bottom > rect.top
    {
        return Some(RectI32::from_win(rect));
    }
    None
}

fn primary_monitor_work_area() -> RectI32 {
    let monitor = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        let w = RectI32::from_win(info.rcWork);
        if w.width() > 0 && w.height() > 0 {
            return w;
        }
        return RectI32::from_win(info.rcMonitor);
    }
    RectI32 {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    }
}

/// 查询虚拟显示器当前物理矩形 `(monitor_rect, work_area)`。
fn query_virtual_display_rects(display_id: u32) -> Option<(RectI32, RectI32)> {
    let rec = rc_vdd_win::registry::get_by_display_id(display_id)?;
    let (ox, oy, pw, ph) = match rc_vdd_win::win_display::query_current_mode(&rec.device_name) {
        Some((x, y, w, h, _)) => (x, y, w as i32, h as i32),
        None => (
            rec.origin_x.round() as i32,
            rec.origin_y.round() as i32,
            rec.physical_width as i32,
            rec.physical_height as i32,
        ),
    };
    let mon_rect = RECT {
        left: ox,
        top: oy,
        right: ox.saturating_add(pw),
        bottom: oy.saturating_add(ph),
    };
    let hmon = unsafe { MonitorFromRect(&mon_rect, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(hmon, &mut info) }.as_bool() {
        let m = RectI32::from_win(info.rcMonitor);
        let w = RectI32::from_win(info.rcWork);
        if is_rect_on_display(RectI32::from_win(mon_rect), m) {
            return Some((
                m,
                if w.width() > 0 && w.height() > 0 {
                    w
                } else {
                    m
                },
            ));
        }
    }
    let fallback = RectI32::from_win(mon_rect);
    Some((fallback, fallback))
}

/// 判断窗口当前所在显示器是否为本进程托管的虚拟显示器，并返回 `(is_virtual, monitor_work_area)`。
fn hwnd_monitor_status(hwnd: HWND) -> (bool, RectI32) {
    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let info_ptr = std::ptr::addr_of_mut!(info).cast::<MONITORINFO>();
    if unsafe { GetMonitorInfoW(hmon, info_ptr) }.as_bool() {
        let dev_name = rc_win32core::wide_to_string(&info.szDevice);
        let is_vd = rc_vdd_win::registry::is_managed_device_name(&dev_name);
        let work = RectI32::from_win(info.monitorInfo.rcWork);
        let mon = RectI32::from_win(info.monitorInfo.rcMonitor);
        return (
            is_vd,
            if work.width() > 0 && work.height() > 0 {
                work
            } else {
                mon
            },
        );
    }
    (false, primary_monitor_work_area())
}

/// 枚举当前全部在线显示器的工作区（供启动防失踪恢复判断窗口是否掉出全部屏幕）。
fn all_active_monitor_work_areas() -> Vec<RectI32> {
    unsafe extern "system" fn cb(
        hmon: HMONITOR,
        _hdc: HDC,
        _rc: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let out = &mut *(lparam.0 as *mut Vec<RectI32>);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut info).as_bool() {
            let r = RectI32::from_win(info.rcWork);
            if r.width() > 0 && r.height() > 0 {
                out.push(r);
            }
        }
        BOOL(1)
    }
    let mut out = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            HDC::default(),
            None,
            Some(cb),
            LPARAM((&raw mut out) as isize),
        );
    }
    out
}

/// 将指定窗口按控制端下发的逻辑尺寸（与可选逻辑位置）安全缩放（P0-1）。
pub(crate) fn resize_window(
    window_id: u32,
    logical_width: u32,
    logical_height: u32,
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
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let (target_pw, target_ph) = logical_to_physical_size(logical_width, logical_height, dpi);
    // 必须使用与 `SetWindowPos` 同坐标系的外框 `GetWindowRect`（避免混用 DWM 扩展边框导致每次缩放右漂 7~14px）。
    let mut raw_rect = RECT::default();
    let cur_rect = if unsafe { GetWindowRect(hwnd, &mut raw_rect) }.is_ok()
        && raw_rect.right > raw_rect.left
        && raw_rect.bottom > raw_rect.top
    {
        RectI32::from_win(raw_rect)
    } else {
        window_extended_bounds(hwnd).unwrap_or(RectI32 {
            left: 0,
            top: 0,
            right: target_pw,
            bottom: target_ph,
        })
    };
    let (on_vd, mon_work) = hwnd_monitor_status(hwnd);
    let scale = if dpi == 0 {
        1.0
    } else {
        (f64::from(dpi) / 96.0).max(1.0)
    };
    let req_pos_phys = match (x, y) {
        (Some(lx), Some(ly)) => Some((
            (f64::from(lx) * scale).round() as i32,
            (f64::from(ly) * scale).round() as i32,
        )),
        _ => None,
    };
    let (pos_opt, final_w, final_h) = plan_window_resize_clamped(
        cur_rect,
        target_pw,
        target_ph,
        req_pos_phys,
        on_vd,
        mon_work,
    );
    let mut flags = SWP_NOZORDER | SWP_NOACTIVATE;
    let (px, py) = match pos_opt {
        Some((px, py)) => (px, py),
        None => {
            flags |= SWP_NOMOVE;
            (0, 0)
        }
    };
    unsafe { SetWindowPos(hwnd, None, px, py, final_w, final_h, flags) }
        .map_err(|e| format!("SetWindowPos 失败：{e}"))
}

/// 将指定共享应用的窗口迁移至隔离虚拟显示器 `display_id`（严守主窗优先守卫与 P1-3 阴影内缩）。
pub(crate) fn move_app_windows_to_virtual_display(
    app_id: &str,
    display_id: u32,
) -> Result<usize, String> {
    let Some((vd_mon, vd_work)) = query_virtual_display_rects(display_id) else {
        return Err(format!("找不到目标虚拟显示器（display_id={display_id}）"));
    };
    let safe_area = compute_display_safe_area(vd_work);
    let key = app_id.to_lowercase();
    let mut candidates = collect_app_windows_with_pids(std::slice::from_ref(&key));
    if candidates.is_empty() {
        return Ok(0);
    }
    // 主窗排在最前，子窗排在后面
    candidates.sort_by_key(|(item, _)| {
        if item.kind == WindowKind::Main {
            0u8
        } else {
            1u8
        }
    });

    let mut migrated_records: Vec<MigratedWindowRecord> = Vec::new();
    let mut main_migrated = false;
    let mut on_vd_count = 0usize;

    for (idx, (item, pid)) in candidates.into_iter().enumerate() {
        if item.kind != WindowKind::Main && !main_migrated {
            // 严格遵守「仅主窗迁入成功才迁子窗」不变量
            break;
        }
        let hwnd = hwnd_from_id(item.window_id);
        if !unsafe { IsWindow(hwnd) }.as_bool() {
            continue;
        }
        // 最小化窗口由 core 留待恢复 Normal 后自动补迁，避免主动拉起或记录 (-32000, -32000) 假原位
        if item.state == WindowTopologyState::Minimized || unsafe { IsIconic(hwnd) }.as_bool() {
            continue;
        }
        let Some(orig_bounds) = window_extended_bounds(hwnd) else {
            continue;
        };
        let was_maximized = unsafe { IsZoomed(hwnd) }.as_bool();
        let mut raw_rect = RECT::default();
        let (orig_x, orig_y, orig_w, orig_h) =
            if unsafe { GetWindowRect(hwnd, &mut raw_rect) }.is_ok() {
                (
                    raw_rect.left,
                    raw_rect.top,
                    (raw_rect.right - raw_rect.left).max(1) as u32,
                    (raw_rect.bottom - raw_rect.top).max(1) as u32,
                )
            } else {
                (
                    orig_bounds.left,
                    orig_bounds.top,
                    orig_bounds.width().max(1) as u32,
                    orig_bounds.height().max(1) as u32,
                )
            };

        // 已位于该虚拟屏时计入有效在屏数并补记台账，无需重复挪动
        if is_rect_on_display(orig_bounds, vd_mon) {
            if item.kind == WindowKind::Main {
                main_migrated = true;
            }
            on_vd_count += 1;
            let already_tracked = migrated_map()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&item.window_id);
            if !already_tracked {
                migrated_records.push(MigratedWindowRecord {
                    window_id: item.window_id,
                    pid,
                    app_id: key.clone(),
                    virtual_display_id: display_id,
                    orig_x,
                    orig_y,
                    orig_w,
                    orig_h,
                    was_maximized,
                });
            }
            continue;
        }

        if was_maximized {
            let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
        }
        let (tx, ty, tw, th) =
            plan_migration_placement(orig_w as i32, orig_h as i32, safe_area, idx);
        let moved =
            unsafe { SetWindowPos(hwnd, None, tx, ty, tw, th, SWP_NOZORDER | SWP_NOACTIVATE) };
        if let Err(err) = moved {
            tracing::debug!(
                window_id = item.window_id,
                app_id = %key,
                "[window-ops] SetWindowPos 迁窗被拒（可能为 UIPI 提权应用）：{err}"
            );
            continue;
        }

        // 等待窗口响应跨屏 WM_DPICHANGED 后以 DWM 可视边框复核真实位置，若越界则做一次安全钳制
        std::thread::sleep(Duration::from_millis(POST_MOVE_DPI_SETTLE_MS));
        let Some(after) = window_extended_bounds(hwnd) else {
            continue;
        };
        if !is_rect_on_display(after, vd_mon) {
            tracing::debug!(
                window_id = item.window_id,
                app_id = %key,
                "[window-ops] 迁窗复核未落在虚拟屏上，跳过该窗口"
            );
            continue;
        }
        if after.left < safe_area.left
            || after.top < safe_area.top
            || after.right > safe_area.right
            || after.bottom > safe_area.bottom
        {
            let (cx, cy, cw, ch) =
                plan_migration_placement(after.width(), after.height(), safe_area, idx);
            let _ =
                unsafe { SetWindowPos(hwnd, None, cx, cy, cw, ch, SWP_NOZORDER | SWP_NOACTIVATE) };
        }

        if item.kind == WindowKind::Main {
            main_migrated = true;
        }
        on_vd_count += 1;
        migrated_records.push(MigratedWindowRecord {
            window_id: item.window_id,
            pid,
            app_id: key.clone(),
            virtual_display_id: display_id,
            orig_x,
            orig_y,
            orig_w,
            orig_h,
            was_maximized,
        });
    }

    if !main_migrated {
        return Ok(0);
    }

    if !migrated_records.is_empty() {
        {
            let mut map = migrated_map().lock().unwrap_or_else(|e| e.into_inner());
            for rec in migrated_records {
                map.entry(rec.window_id).or_insert(rec);
            }
        }
        sync_rescue_journal_from_map();
    }
    tracing::info!(
        app_id = %key,
        display_id,
        migrated = on_vd_count,
        "[window-ops] 已将共享应用窗口迁入隔离虚拟显示器"
    );
    Ok(on_vd_count)
}

/// 枚举当前所有可视顶层用户窗口中落在 `target_rects` 任一矩形内的窗口 ID。
fn scan_windows_on_rects(target_rects: &[RectI32], filter_app: Option<&str>) -> Vec<u32> {
    if target_rects.is_empty() {
        return Vec::new();
    }
    struct ScanCtx<'a> {
        self_pid: u32,
        target_rects: &'a [RectI32],
        filter_app: Option<&'a str>,
        found: Vec<u32>,
    }
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut ScanCtx<'_>);
        if let Some((_, exe_path)) = is_shareable_top_level_window(hwnd, ctx.self_pid) {
            if let Some(app) = ctx.filter_app {
                if exe_path.to_lowercase() != app {
                    return BOOL(1);
                }
            }
            if let Some(bounds) = window_extended_bounds(hwnd) {
                if ctx
                    .target_rects
                    .iter()
                    .any(|&mon| is_rect_on_display(bounds, mon))
                {
                    ctx.found.push(hwnd.0 as usize as u32);
                }
            }
        }
        BOOL(1)
    }
    let mut ctx = ScanCtx {
        self_pid: unsafe { GetCurrentProcessId() },
        target_rects,
        filter_app,
        found: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM((&raw mut ctx) as isize));
    }
    ctx.found
}

fn rescue_window_set(
    tracked_records: Vec<MigratedWindowRecord>,
    extra_hwnd_ids: Vec<u32>,
) -> usize {
    let main_work = primary_monitor_work_area();
    let mut handled: HashSet<u32> = HashSet::new();
    let mut rescued = 0usize;

    for (idx, rec) in tracked_records.iter().enumerate() {
        let hwnd = hwnd_from_id(rec.window_id);
        if !unsafe { IsWindow(hwnd) }.as_bool() {
            continue;
        }
        // 防 HWND / PID 复用：同时核验非零 PID 与可执行文件路径，通过后再标记 handled，
        // 避免误跳过被其他停留在虚拟屏上的新窗复用的同号 HWND。
        let mut cur_pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut cur_pid)) };
        if cur_pid == 0 || cur_pid != rec.pid {
            continue;
        }
        let Some(exe) = process_exe_path(cur_pid) else {
            continue;
        };
        if exe.to_lowercase() != rec.app_id {
            continue;
        }
        handled.insert(rec.window_id);
        let cur_bounds = window_extended_bounds(hwnd);
        let (cw, ch) = cur_bounds
            .map(|b| (b.width(), b.height()))
            .unwrap_or((rec.orig_w as i32, rec.orig_h as i32));
        let (rx, ry, rw, rh) = plan_rescue_placement(Some(rec), cw, ch, main_work, idx);
        if unsafe { IsIconic(hwnd) }.as_bool() || unsafe { IsZoomed(hwnd) }.as_bool() {
            let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
        }
        if unsafe { SetWindowPos(hwnd, None, rx, ry, rw, rh, SWP_NOZORDER | SWP_NOACTIVATE) }
            .is_ok()
        {
            if rec.was_maximized {
                let _ = unsafe { ShowWindow(hwnd, SW_MAXIMIZE) };
            }
            rescued += 1;
        }
    }

    for (offset, wid) in extra_hwnd_ids.into_iter().enumerate() {
        if !handled.insert(wid) {
            continue;
        }
        let hwnd = hwnd_from_id(wid);
        if !unsafe { IsWindow(hwnd) }.as_bool() {
            continue;
        }
        let Some(bounds) = window_extended_bounds(hwnd) else {
            continue;
        };
        let (rx, ry, rw, rh) = plan_rescue_placement(
            None,
            bounds.width(),
            bounds.height(),
            main_work,
            tracked_records.len() + offset,
        );
        if unsafe { IsIconic(hwnd) }.as_bool() || unsafe { IsZoomed(hwnd) }.as_bool() {
            let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
        }
        if unsafe { SetWindowPos(hwnd, None, rx, ry, rw, rh, SWP_NOZORDER | SWP_NOACTIVATE) }
            .is_ok()
        {
            rescued += 1;
        }
    }
    rescued
}

/// 将指定应用位于虚拟屏的窗口救回主物理显示器。
pub(crate) fn rescue_app_windows_to_main(app_id: &str) -> Result<usize, String> {
    let key = app_id.to_lowercase();
    let to_rescue = {
        let mut map = migrated_map().lock().unwrap_or_else(|e| e.into_inner());
        let mut matching = Vec::new();
        map.retain(|_, rec| {
            if rec.app_id == key {
                matching.push(rec.clone());
                false
            } else {
                true
            }
        });
        matching
    };
    let vd_rects: Vec<RectI32> = rc_vdd_win::list_managed_displays()
        .into_iter()
        .filter_map(|d| query_virtual_display_rects(d.display_id).map(|(mon, _)| mon))
        .collect();
    let extra = scan_windows_on_rects(&vd_rects, Some(&key));
    let rescued = rescue_window_set(to_rescue, extra);
    sync_rescue_journal_from_map();
    Ok(rescued)
}

/// 仅将位于指定虚拟显示器 `display_id` 的窗口救回主物理显示器（避免影响并发独立全屏虚拟屏）。
pub(crate) fn rescue_windows_from_virtual_display(display_id: u32) -> Result<usize, String> {
    let to_rescue = {
        let mut map = migrated_map().lock().unwrap_or_else(|e| e.into_inner());
        let mut matching = Vec::new();
        map.retain(|_, rec| {
            if rec.virtual_display_id == display_id {
                matching.push(rec.clone());
                false
            } else {
                true
            }
        });
        matching
    };
    let extra = query_virtual_display_rects(display_id)
        .map(|(mon, _)| scan_windows_on_rects(&[mon], None))
        .unwrap_or_default();
    let rescued = rescue_window_set(to_rescue, extra);
    sync_rescue_journal_from_map();
    if rescued > 0 {
        tracing::info!(
            display_id,
            rescued,
            "[window-ops] 已从隔离虚拟屏救回窗口至主物理显示器"
        );
    }
    Ok(rescued)
}

/// 无条件将全部被迁移或停留在托管虚拟屏上的窗口救回主物理显示器（幂等，拔屏前与托盘应急按钮调用）。
pub(crate) fn rescue_all_windows_to_main() -> Result<usize, String> {
    let to_rescue: Vec<MigratedWindowRecord> = {
        let mut map = migrated_map().lock().unwrap_or_else(|e| e.into_inner());
        map.drain().map(|(_, rec)| rec).collect()
    };
    let vd_rects: Vec<RectI32> = rc_vdd_win::list_managed_displays()
        .into_iter()
        .filter_map(|d| query_virtual_display_rects(d.display_id).map(|(mon, _)| mon))
        .collect();
    let extra = scan_windows_on_rects(&vd_rects, None);
    let rescued = rescue_window_set(to_rescue, extra);
    sync_rescue_journal_from_map();
    if rescued > 0 {
        tracing::info!(rescued, "[window-ops] 已将全部虚拟屏窗口救回主物理显示器");
    }
    Ok(rescued)
}

/// 进程启动时扫描残留救援日志，核验 `IsWindow` + `PID` + `exe_path` 三重防复用后将掉出屏幕的孤儿窗口救回主屏。
pub(crate) fn recover_window_mode_on_startup() -> usize {
    let records = load_rescue_journal();
    if records.is_empty() {
        return 0;
    }
    let active_monitors = all_active_monitor_work_areas();
    let main_work = primary_monitor_work_area();
    let mut rescued = 0usize;

    for (idx, rec) in records.iter().enumerate() {
        let hwnd = hwnd_from_id(rec.window_id);
        if !unsafe { IsWindow(hwnd) }.as_bool() {
            continue;
        }
        let mut cur_pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut cur_pid)) };
        if cur_pid == 0 || cur_pid != rec.pid {
            continue;
        }
        let Some(exe) = process_exe_path(cur_pid) else {
            continue;
        };
        if exe.to_lowercase() != rec.app_id {
            continue;
        }
        let Some(bounds) = window_extended_bounds(hwnd) else {
            continue;
        };
        let on_any_active = active_monitors
            .iter()
            .any(|&mon| is_rect_on_display(bounds, mon));
        let (on_vd, _) = hwnd_monitor_status(hwnd);
        if on_any_active && !on_vd {
            continue;
        }
        let (rx, ry, rw, rh) =
            plan_rescue_placement(Some(rec), bounds.width(), bounds.height(), main_work, idx);
        if unsafe { IsIconic(hwnd) }.as_bool() || unsafe { IsZoomed(hwnd) }.as_bool() {
            let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
        }
        if unsafe { SetWindowPos(hwnd, None, rx, ry, rw, rh, SWP_NOZORDER | SWP_NOACTIVATE) }
            .is_ok()
        {
            rescued += 1;
        }
    }

    remove_rescue_journal();
    if rescued > 0 {
        tracing::info!(
            rescued,
            "[window-ops] 启动防失踪恢复：已救回上次异常退出残留的虚拟屏窗口"
        );
    }
    rescued
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_area_insets_24px_for_dwm_shadow() {
        let work = RectI32 {
            left: 3840,
            top: 0,
            right: 7680,
            bottom: 2160,
        };
        let safe = compute_display_safe_area(work);
        assert_eq!(safe.left, 3864);
        assert_eq!(safe.top, 24);
        assert_eq!(safe.right, 7656);
        assert_eq!(safe.bottom, 2136);
    }

    #[test]
    fn resize_on_virtual_display_clamps_and_never_drags_back_to_physical() {
        let vd_work = RectI32 {
            left: 3840,
            top: 0,
            right: 7680,
            bottom: 2160,
        };
        let cur = RectI32 {
            left: 3900,
            top: 100,
            right: 5500,
            bottom: 1100,
        };
        // 即使远端误传物理屏坐标 (50, 50)，在虚拟屏上也绝不能被拉回物理屏
        let (pos, w, h) =
            plan_window_resize_clamped(cur, 2000, 1200, Some((50, 50)), true, vd_work);
        let (nx, ny) = pos.expect("virtual display resize keeps clamped position");
        assert!(nx >= 3864 && nx + w <= 7656, "nx={nx}, w={w}");
        assert!(ny >= 24 && ny + h <= 2136, "ny={ny}, h={h}");
        assert_eq!((w, h), (2000, 1200));

        // 超过虚拟屏安全区宽度时自动钳制在安全区内
        let (pos2, w2, h2) = plan_window_resize_clamped(cur, 5000, 3000, None, true, vd_work);
        let (nx2, ny2) = pos2.expect("clamped");
        assert_eq!(w2, 7656 - 3864);
        assert_eq!(h2, 2136 - 24);
        assert_eq!((nx2, ny2), (3864, 24));
    }

    #[test]
    fn rescue_restores_valid_original_or_falls_back_to_main_work_area() {
        let main = RectI32 {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        let valid_orig = MigratedWindowRecord {
            window_id: 1,
            pid: 100,
            app_id: "notepad.exe".into(),
            virtual_display_id: 2,
            orig_x: 120,
            orig_y: 80,
            orig_w: 900,
            orig_h: 600,
            was_maximized: false,
        };
        assert_eq!(
            plan_rescue_placement(Some(&valid_orig), 1800, 1200, main, 0),
            (120, 80, 900, 600)
        );

        let offscreen_orig = MigratedWindowRecord {
            orig_x: 5000,
            orig_y: 100,
            ..valid_orig
        };
        let (rx, ry, rw, rh) = plan_rescue_placement(Some(&offscreen_orig), 1800, 1200, main, 0);
        assert!(rx >= 24 && rx + rw <= 1920 - 24);
        assert!(ry >= 24 && ry + rh <= 1040 - 24);
    }

    #[test]
    fn logical_to_physical_respects_window_dpi() {
        assert_eq!(logical_to_physical_size(1200, 800, 96), (1200, 800));
        assert_eq!(logical_to_physical_size(1200, 800, 192), (2400, 1600));
        assert_eq!(logical_to_physical_size(1000, 600, 120), (1250, 750));
    }
}
