//! Windows Display Config（CCD）与 GDI 虚拟屏拓扑扩展、模式切换、200% DPI 激活与实时查询。
//!
//! 硬性保护不变量（对应红队 P0-3 / P1-2）：
//! - **绝不调用裸 `SDC_TOPOLOGY_EXTEND` 或 `SDC_SAVE_TO_DATABASE`**：修改拓扑时严格
//!   Read-Modify-Write，原封不动保留现有活跃物理屏的位置/分辨率/刷新率，仅追加启用新虚拟屏；
//! - **两级 HiDPI 回退**：若请求 `hidpi == true` 但目标 2× 物理模式或 200% DPI 缩放激活失败，
//!   自动切回 `1×` 逻辑分辨率 @ 100%，绝不把用户留在 `3840×2160 @ 100%` 蚂蚁字体状态；
//! - **零持久化污染**：所有 `SetDisplayConfig` / `ChangeDisplaySettingsExW` 调用均不写入注册表或系统拓扑库。

#![allow(unsafe_code)] // GDI / DisplayConfig / HiDpi FFI 边界

use std::collections::HashSet;
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, DisplayConfigSetDeviceInfo, GetDisplayConfigBufferSizes,
    QueryDisplayConfig, SetDisplayConfig, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_DEVICE_INFO_TYPE, DISPLAYCONFIG_MODE_INFO,
    DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_PIXELFORMAT_32BPP,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, QDC_ALL_PATHS, QDC_ONLY_ACTIVE_PATHS, SDC_ALLOW_CHANGES,
    SDC_APPLY, SDC_USE_SUPPLIED_DISPLAY_CONFIG,
};
use windows::Win32::Foundation::{ERROR_SUCCESS, LUID, POINT, POINTL};
use windows::Win32::Graphics::Gdi::{
    ChangeDisplaySettingsExW, EnumDisplayDevicesW, EnumDisplaySettingsW, GetMonitorInfoW,
    MonitorFromPoint, CDS_SET_PRIMARY, CDS_TYPE, DEVMODEW, DISPLAY_DEVICEW,
    DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICE_PRIMARY_DEVICE, DISP_CHANGE_SUCCESSFUL,
    DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH, DM_POSITION, ENUM_CURRENT_SETTINGS,
    ENUM_DISPLAY_SETTINGS_MODE, MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};

use rc_win32core::wide_to_string;

use crate::topology_plan::{
    compute_extended_display_origin, compute_relative_dpi_scale, detect_newly_added_vdd_device,
    is_parsec_vdd_adapter, parse_display_number, select_virtual_display_mode, CandidateMode,
    DisplayDeviceSummary, SelectedVirtualMode,
};

/// 等待新插入的虚拟屏出现在 GDI/CCD 列表的轮询上限（25 × 50ms = 1250ms）。
const POLL_MAX_ATTEMPTS: usize = 25;
const POLL_STEP: Duration = Duration::from_millis(50);

/// `DISPLAYCONFIG_PATH_ACTIVE`（Win32 Wingdi.h 冻结 ABI 常量 `0x00000001`）。
const DISPLAYCONFIG_PATH_ACTIVE: u32 = 0x0000_0001;
/// Windows CCD 私有结构体：`DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE`（type = -3）。
const DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE: i32 = -3;
/// Windows CCD 私有结构体：`DISPLAYCONFIG_DEVICE_INFO_SET_DPI_SCALE`（type = -4）。
const DISPLAYCONFIG_DEVICE_INFO_SET_DPI_SCALE: i32 = -4;

#[repr(C)]
struct DisplayConfigSourceDpiScaleGet {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    min_scale_rel: i32,
    cur_scale_rel: i32,
    max_scale_rel: i32,
}

#[repr(C)]
struct DisplayConfigSourceDpiScaleSet {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    scale_rel: i32,
}

/// 已就绪并完成模式/DPI 配置的虚拟屏实时状态。
#[derive(Debug, Clone)]
pub struct ActivatedVirtualMonitor {
    /// 显示器 ID（取自 `\\.\DISPLAYn` 的 `n`）。
    pub display_id: u32,
    /// GDI 设备名（如 `\\.\DISPLAY2`）。
    pub device_name: String,
    /// 原点 X（物理像素）。
    pub origin_x: f64,
    /// 原点 Y（物理像素）。
    pub origin_y: f64,
    /// 实际物理宽度。
    pub physical_width: u32,
    /// 实际物理高度。
    pub physical_height: u32,
    /// 上报 `core` 的逻辑宽度。
    pub logical_width: u32,
    /// 上报 `core` 的逻辑高度。
    pub logical_height: u32,
    /// 是否真正激活了 2× HiDPI。
    pub hidpi_effective: bool,
    /// 实际生效缩放百分比（100 / 200 等）。
    pub scale_pct: u32,
    /// 实际刷新率（Hz）。
    pub refresh_hz: u32,
    /// 是否为主屏。
    pub is_main: bool,
}

/// 枚举当前全部 GDI 显示设备（含未接入桌面的设备），供插屏前后差集识别。
pub fn enumerate_display_devices() -> Vec<DisplayDeviceSummary> {
    let mut out = Vec::new();
    let mut idx = 0u32;
    loop {
        let mut dev = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: `dev.cb` 按结构体大小初始化，栈变量有效。
        if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), idx, &mut dev, 0) }.as_bool() {
            break;
        }
        idx += 1;
        let device_name = wide_to_string(&dev.DeviceName);
        if device_name.is_empty() {
            continue;
        }
        let adapter_string = wide_to_string(&dev.DeviceString);
        let attached = (dev.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP) != 0;
        let is_primary = (dev.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE) != 0;
        out.push(DisplayDeviceSummary {
            device_name,
            adapter_string,
            attached,
            is_primary,
        });
    }
    out
}

/// 查询指定 GDI 设备的当前物理几何 `(origin_x, origin_y, width, height, refresh_hz)`。
pub fn query_current_mode(device_name: &str) -> Option<(i32, i32, u32, u32, u32)> {
    let wide: Vec<u16> = device_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut dm = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: `wide` 以 NUL 结尾，`dm` 为栈变量。
    if !unsafe { EnumDisplaySettingsW(PCWSTR(wide.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm) }
        .as_bool()
    {
        return None;
    }
    if dm.dmPelsWidth == 0 || dm.dmPelsHeight == 0 {
        return None;
    }
    // SAFETY: `dmPosition` 是 `POINTL`，任何位模式合法。
    let POINTL { x, y } = unsafe { dm.Anonymous1.Anonymous2.dmPosition };
    Some((x, y, dm.dmPelsWidth, dm.dmPelsHeight, dm.dmDisplayFrequency))
}

/// 查询指定显示器中心点对应的有效缩放百分比（`96 DPI = 100%`，`192 DPI = 200%`）。
pub fn query_monitor_scale_pct(origin_x: i32, origin_y: i32, width: u32, height: u32) -> u32 {
    let cx = origin_x.saturating_add((width / 2) as i32);
    let cy = origin_y.saturating_add((height / 2) as i32);
    // SAFETY: 标准只读监视器句柄与 DPI 查询。
    let hmon = unsafe { MonitorFromPoint(POINT { x: cx, y: cy }, MONITOR_DEFAULTTONEAREST) };
    if hmon.is_invalid() {
        return 100;
    }
    let mut dpi_x = 96u32;
    let mut dpi_y = 96u32;
    if unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.is_ok()
        && dpi_x >= 96
    {
        ((f64::from(dpi_x) / 96.0) * 100.0).round() as u32
    } else {
        100
    }
}

/// 枚举指定 GDI 设备支持的全部 32bpp 候选显示模式。
fn enumerate_candidate_modes(device_name: &str) -> Vec<CandidateMode> {
    let wide: Vec<u16> = device_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut out = Vec::new();
    let mut idx = 0u32;
    loop {
        let mut dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: 标准只读显示模式枚举。
        if !unsafe {
            EnumDisplaySettingsW(
                PCWSTR(wide.as_ptr()),
                ENUM_DISPLAY_SETTINGS_MODE(idx),
                &mut dm,
            )
        }
        .as_bool()
        {
            break;
        }
        idx += 1;
        if dm.dmBitsPerPel != 32 || dm.dmPelsWidth == 0 || dm.dmPelsHeight == 0 {
            continue;
        }
        out.push(CandidateMode {
            width: dm.dmPelsWidth,
            height: dm.dmPelsHeight,
            refresh_hz: dm.dmDisplayFrequency,
        });
    }
    out
}

/// 枚举当前已接入桌面的全部其他显示器的矩形 `(x, y, w, h)`（排除 `exclude_device`）。
fn collect_other_attached_rects(exclude_device: &str) -> Vec<(i32, i32, u32, u32)> {
    let mut rects = Vec::new();
    for dev in enumerate_display_devices() {
        if !dev.attached || dev.device_name.eq_ignore_ascii_case(exclude_device) {
            continue;
        }
        if let Some((x, y, w, h, _)) = query_current_mode(&dev.device_name) {
            rects.push((x, y, w, h));
        }
    }
    rects
}

/// 读取指定 `device_name` 对应的活动 CCD `(adapterId, sourceId)`（供 `GET/SET_DPI_SCALE` 使用）。
fn find_active_ccd_source(device_name: &str) -> Option<(LUID, u32)> {
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    if unsafe {
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
    } != ERROR_SUCCESS
        || path_count == 0
    {
        return None;
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count.max(1) as usize];
    let mut p_len = path_count;
    let mut m_len = mode_count;
    if unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut p_len,
            paths.as_mut_ptr(),
            &mut m_len,
            modes.as_mut_ptr(),
            None,
        )
    } != ERROR_SUCCESS
    {
        return None;
    }
    paths.truncate(p_len as usize);
    for path in &paths {
        let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            viewGdiDeviceName: [0; 32],
        };
        if unsafe { DisplayConfigGetDeviceInfo(&mut src_name.header) } == 0
            && wide_to_string(&src_name.viewGdiDeviceName).eq_ignore_ascii_case(device_name)
        {
            return Some((path.sourceInfo.adapterId, path.sourceInfo.id));
        }
    }
    None
}

fn luid_key(luid: LUID) -> u64 {
    ((luid.HighPart as u32 as u64) << 32) | (luid.LowPart as u64)
}

/// 快照当前 CCD `QDC_ALL_PATHS` 中 `targetAvailable == true` 的 GDI 设备名集合（供插屏后差分定位）。
pub fn snapshot_available_ccd_devices() -> HashSet<String> {
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    if unsafe { GetDisplayConfigBufferSizes(QDC_ALL_PATHS, &mut path_count, &mut mode_count) }
        != ERROR_SUCCESS
        || path_count == 0
    {
        return HashSet::new();
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count.max(1) as usize];
    let mut p_len = path_count;
    let mut m_len = mode_count;
    if unsafe {
        QueryDisplayConfig(
            QDC_ALL_PATHS,
            &mut p_len,
            paths.as_mut_ptr(),
            &mut m_len,
            modes.as_mut_ptr(),
            None,
        )
    } != ERROR_SUCCESS
    {
        return HashSet::new();
    }
    paths.truncate(p_len as usize);
    let mut active_targets: HashSet<(u64, u32)> = HashSet::new();
    for p in &paths {
        if (p.flags & DISPLAYCONFIG_PATH_ACTIVE) != 0 {
            active_targets.insert((luid_key(p.targetInfo.adapterId), p.targetInfo.id));
        }
    }
    let mut out = HashSet::new();
    for path in &paths {
        if !path.targetInfo.targetAvailable.as_bool() {
            continue;
        }
        let is_active = (path.flags & DISPLAYCONFIG_PATH_ACTIVE) != 0;
        let tgt_busy = !is_active
            && active_targets.contains(&(luid_key(path.targetInfo.adapterId), path.targetInfo.id));
        if tgt_busy {
            continue;
        }
        let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            viewGdiDeviceName: [0; 32],
        };
        if unsafe { DisplayConfigGetDeviceInfo(&mut src_name.header) } == 0 {
            let name = wide_to_string(&src_name.viewGdiDeviceName);
            if !name.is_empty() {
                out.insert(name.to_ascii_uppercase());
            }
        }
    }
    out
}

/// 通过 Read-Modify-Write `SetDisplayConfig` 启用尚未接入桌面的虚拟屏路径（不修改现有物理屏、不写持久化库）。
fn ensure_vdd_path_attached_extend(
    device_name: &str,
    target_origin: (i32, i32),
    w: u32,
    h: u32,
) -> bool {
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    if unsafe { GetDisplayConfigBufferSizes(QDC_ALL_PATHS, &mut path_count, &mut mode_count) }
        != ERROR_SUCCESS
        || path_count == 0
    {
        return false;
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count.max(1) as usize];
    let mut p_len = path_count;
    let mut m_len = mode_count;
    if unsafe {
        QueryDisplayConfig(
            QDC_ALL_PATHS,
            &mut p_len,
            paths.as_mut_ptr(),
            &mut m_len,
            modes.as_mut_ptr(),
            None,
        )
    } != ERROR_SUCCESS
    {
        return false;
    }
    paths.truncate(p_len as usize);
    modes.truncate(m_len as usize);

    // 先收集所有已活跃路径占用的 (adapterId, sourceId) 与 (adapterId, targetId)，
    // 防止多虚拟屏场景下误选已绑定其他活跃路径的 target 导致 ERROR_INVALID_PARAMETER。
    let mut active_sources: HashSet<(u64, u32)> = HashSet::new();
    let mut active_targets: HashSet<(u64, u32)> = HashSet::new();
    for p in &paths {
        if (p.flags & DISPLAYCONFIG_PATH_ACTIVE) != 0 {
            active_sources.insert((luid_key(p.sourceInfo.adapterId), p.sourceInfo.id));
            active_targets.insert((luid_key(p.targetInfo.adapterId), p.targetInfo.id));
        }
    }

    let mut target_idx: Option<usize> = None;
    for (idx, path) in paths.iter().enumerate() {
        if (path.flags & DISPLAYCONFIG_PATH_ACTIVE) != 0
            || !path.targetInfo.targetAvailable.as_bool()
        {
            continue;
        }
        if active_sources.contains(&(luid_key(path.sourceInfo.adapterId), path.sourceInfo.id))
            || active_targets.contains(&(luid_key(path.targetInfo.adapterId), path.targetInfo.id))
        {
            continue;
        }
        let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            viewGdiDeviceName: [0; 32],
        };
        if unsafe { DisplayConfigGetDeviceInfo(&mut src_name.header) } == 0
            && wide_to_string(&src_name.viewGdiDeviceName).eq_ignore_ascii_case(device_name)
        {
            target_idx = Some(idx);
            break;
        }
    }
    let Some(tidx) = target_idx else {
        return false;
    };

    // 保留所有已活跃物理路径，仅追加激活目标虚拟屏路径，绝不覆盖物理屏配置。
    let mut next_paths: Vec<DISPLAYCONFIG_PATH_INFO> = paths
        .iter()
        .enumerate()
        .filter(|&(i, p)| i != tidx && (p.flags & DISPLAYCONFIG_PATH_ACTIVE) != 0)
        .map(|(_, p)| *p)
        .collect();

    let mut vpath = paths[tidx];
    vpath.flags |= DISPLAYCONFIG_PATH_ACTIVE;
    vpath.targetInfo.Anonymous.modeInfoIdx = u32::MAX;
    let new_src_mode_idx = modes.len() as u32;
    let mut src_mode = DISPLAYCONFIG_MODE_INFO {
        infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
        id: vpath.sourceInfo.id,
        adapterId: vpath.sourceInfo.adapterId,
        ..Default::default()
    };
    src_mode.Anonymous.sourceMode.width = w;
    src_mode.Anonymous.sourceMode.height = h;
    src_mode.Anonymous.sourceMode.pixelFormat = DISPLAYCONFIG_PIXELFORMAT_32BPP;
    src_mode.Anonymous.sourceMode.position = POINTL {
        x: target_origin.0,
        y: target_origin.1,
    };
    modes.push(src_mode);
    vpath.sourceInfo.Anonymous.modeInfoIdx = new_src_mode_idx;
    next_paths.push(vpath);

    // SAFETY: `next_paths` 与 `modes` 长度准确；刻意不加 `SDC_SAVE_TO_DATABASE` 防止污染持久化拓扑。
    let status = unsafe {
        SetDisplayConfig(
            Some(&next_paths),
            Some(&modes),
            SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
        )
    };
    status == 0
}

/// 通过 `ChangeDisplaySettingsExW(CDS_TYPE(0))` 动态修改目标虚拟屏的分辨率、刷新率与扩展位置
/// （不带 `CDS_NORESET`、绝不写 `CDS_UPDATEREGISTRY`，不触碰物理屏；失败时回退 CCD Read-Modify-Write）。
fn apply_mode_for_virtual_device(
    device_name: &str,
    origin: (i32, i32),
    width: u32,
    height: u32,
    refresh_hz: u32,
    set_primary: bool,
) -> bool {
    let wide: Vec<u16> = device_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut dm = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        dmFields: DM_POSITION | DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY,
        dmPelsWidth: width,
        dmPelsHeight: height,
        dmDisplayFrequency: refresh_hz,
        ..Default::default()
    };
    dm.Anonymous1.Anonymous2.dmPosition = POINTL {
        x: origin.0,
        y: origin.1,
    };

    // Win32 规范：`CDS_NORESET` 必须与 `CDS_UPDATEREGISTRY` 同用，单独传入必然返回 DISP_CHANGE_BADFLAGS(-4)。
    // 绝不写 `CDS_UPDATEREGISTRY`，保证虚拟屏拔除后零注册表残留；
    // 仅无头单屏且原点在 `(0, 0)` 时先尝试 `CDS_SET_PRIMARY`，失败则回退 `CDS_TYPE(0)`（所有回退绝不带 `CDS_SET_PRIMARY`）。
    if set_primary && origin == (0, 0) {
        let primary_res = unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(wide.as_ptr()),
                Some(&dm),
                None,
                CDS_SET_PRIMARY,
                None,
            )
        };
        if primary_res == DISP_CHANGE_SUCCESSFUL {
            return true;
        }
    }

    let direct = unsafe {
        ChangeDisplaySettingsExW(PCWSTR(wide.as_ptr()), Some(&dm), None, CDS_TYPE(0), None)
    };
    if direct == DISP_CHANGE_SUCCESSFUL {
        return true;
    }

    // 兜底：若携带 DM_POSITION 遭到驱动拒绝，先动态切分辨率/刷新率，再经 CCD 校验位置。
    dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
    let mode_only = unsafe {
        ChangeDisplaySettingsExW(PCWSTR(wide.as_ptr()), Some(&dm), None, CDS_TYPE(0), None)
    };
    if mode_only == DISP_CHANGE_SUCCESSFUL {
        return true;
    }

    // 二次兜底：Read-Modify-Write CCD 更新该活跃虚拟屏的 sourceMode（不写持久化库）。
    update_active_vdd_source_mode_ccd(device_name, origin, width, height)
}

/// 通过 Read-Modify-Write CCD 更新已活跃虚拟屏的分辨率与位置（不写 `SDC_SAVE_TO_DATABASE`）。
fn update_active_vdd_source_mode_ccd(
    device_name: &str,
    origin: (i32, i32),
    width: u32,
    height: u32,
) -> bool {
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    if unsafe {
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
    } != ERROR_SUCCESS
        || path_count == 0
    {
        return false;
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count.max(1) as usize];
    let mut p_len = path_count;
    let mut m_len = mode_count;
    if unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut p_len,
            paths.as_mut_ptr(),
            &mut m_len,
            modes.as_mut_ptr(),
            None,
        )
    } != ERROR_SUCCESS
    {
        return false;
    }
    paths.truncate(p_len as usize);
    modes.truncate(m_len as usize);

    let mut updated = false;
    for path in &mut paths {
        let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            viewGdiDeviceName: [0; 32],
        };
        if unsafe { DisplayConfigGetDeviceInfo(&mut src_name.header) } == 0
            && wide_to_string(&src_name.viewGdiDeviceName).eq_ignore_ascii_case(device_name)
        {
            let src_idx = unsafe { path.sourceInfo.Anonymous.modeInfoIdx } as usize;
            if let Some(m) = modes.get_mut(src_idx) {
                if m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
                    m.Anonymous.sourceMode.width = width;
                    m.Anonymous.sourceMode.height = height;
                    m.Anonymous.sourceMode.pixelFormat = DISPLAYCONFIG_PIXELFORMAT_32BPP;
                    m.Anonymous.sourceMode.position = POINTL {
                        x: origin.0,
                        y: origin.1,
                    };
                    path.targetInfo.Anonymous.modeInfoIdx = u32::MAX;
                    updated = true;
                    break;
                }
            }
        }
    }
    if !updated {
        return false;
    }
    let status = unsafe {
        SetDisplayConfig(
            Some(&paths),
            Some(&modes),
            SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
        )
    };
    status == 0
}

/// 通过 CCD `GET/SET_DPI_SCALE` 将指定虚拟屏精确设置为目标缩放百分比（如 `200` 或 `100`）。
fn set_display_dpi_scale(device_name: &str, target_pct: u32) -> bool {
    let Some((adapter_id, source_id)) = find_active_ccd_source(device_name) else {
        return false;
    };
    let mut get_req = DisplayConfigSourceDpiScaleGet {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE),
            size: std::mem::size_of::<DisplayConfigSourceDpiScaleGet>() as u32,
            adapterId: adapter_id,
            id: source_id,
        },
        min_scale_rel: 0,
        cur_scale_rel: 0,
        max_scale_rel: 0,
    };
    // SAFETY: `get_req.header.size` 严格等于结构字节数，栈内存有效。
    if unsafe { DisplayConfigGetDeviceInfo(&mut get_req.header) } != 0 {
        return false;
    }
    let Some(target_rel) =
        compute_relative_dpi_scale(get_req.min_scale_rel, get_req.max_scale_rel, target_pct)
    else {
        return false;
    };
    if get_req.cur_scale_rel == target_rel {
        return true;
    }
    let set_req = DisplayConfigSourceDpiScaleSet {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(DISPLAYCONFIG_DEVICE_INFO_SET_DPI_SCALE),
            size: std::mem::size_of::<DisplayConfigSourceDpiScaleSet>() as u32,
            adapterId: adapter_id,
            id: source_id,
        },
        scale_rel: target_rel,
    };
    // SAFETY: `set_req.header.size` 严格等于结构字节数，栈内存有效。
    let status = unsafe { DisplayConfigSetDeviceInfo(&set_req.header) };
    status == 0
}

fn fallback_to_logical_1x(
    device_name: &str,
    modes: &[CandidateMode],
    req_logical_w: u32,
    req_logical_h: u32,
    target_origin: (i32, i32),
    headless: bool,
) {
    if let Some(SelectedVirtualMode::Logical1x {
        width,
        height,
        refresh_hz: hz_1x,
    }) = select_virtual_display_mode(modes, req_logical_w, req_logical_h, false)
    {
        let _ = apply_mode_for_virtual_device(
            device_name,
            target_origin,
            width,
            height,
            hz_1x,
            headless,
        );
        let _ = set_display_dpi_scale(device_name, 100);
        std::thread::sleep(Duration::from_millis(60));
    }
}

/// 等待刚通过 `VDD_IOCTL_ADD` 插入的新虚拟屏就绪，并完成扩展排布、目标分辨率与 200% DPI 激活（含两级回退）。
pub fn wait_and_configure_new_virtual_display(
    before_devices: &[DisplayDeviceSummary],
    before_available_ccd: &HashSet<String>,
    req_logical_w: u32,
    req_logical_h: u32,
    req_hidpi: bool,
) -> Result<ActivatedVirtualMonitor, String> {
    let mut detected_name: Option<String> = None;
    let deadline = Instant::now() + POLL_STEP * (POLL_MAX_ATTEMPTS as u32);

    for attempt in 0..POLL_MAX_ATTEMPTS {
        let after = enumerate_display_devices();
        if let Some(found) = detect_newly_added_vdd_device(before_devices, &after) {
            detected_name = Some(found.device_name.clone());
            if found.attached && query_current_mode(&found.device_name).is_some() {
                break;
            }
            if !found.attached && attempt >= 4 {
                let others = collect_other_attached_rects(&found.device_name);
                let origin = compute_extended_display_origin(&others);
                let _ = ensure_vdd_path_attached_extend(
                    &found.device_name,
                    origin,
                    req_logical_w,
                    req_logical_h,
                );
            }
        } else if attempt >= 4 {
            // 处理“仅电脑屏幕”场景：新 Parsec 虚拟屏设备名早已存在（attached=false），
            // 但其 CCD `targetAvailable` 从 false 翻转为 true。
            let now_avail = snapshot_available_ccd_devices();
            if let Some(cand) = after.iter().find(|d| {
                is_parsec_vdd_adapter(&d.adapter_string)
                    && !d.attached
                    && now_avail.contains(&d.device_name.to_ascii_uppercase())
                    && !before_available_ccd.contains(&d.device_name.to_ascii_uppercase())
            }) {
                detected_name = Some(cand.device_name.clone());
                let others = collect_other_attached_rects(&cand.device_name);
                let origin = compute_extended_display_origin(&others);
                let _ = ensure_vdd_path_attached_extend(
                    &cand.device_name,
                    origin,
                    req_logical_w,
                    req_logical_h,
                );
            }
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(POLL_STEP);
    }

    let device_name = detected_name.ok_or_else(|| {
        "虚拟显示器驱动已插入槽位，但超时未在 Windows 显示子系统中上线".to_string()
    })?;

    // 确保该虚拟屏已接入桌面（处理系统默认禁用新屏幕的场景）
    let other_rects = collect_other_attached_rects(&device_name);
    let headless = other_rects.is_empty();
    let target_origin = compute_extended_display_origin(&other_rects);

    if query_current_mode(&device_name).is_none() {
        let _ = ensure_vdd_path_attached_extend(
            &device_name,
            target_origin,
            req_logical_w,
            req_logical_h,
        );
        std::thread::sleep(Duration::from_millis(120));
    }

    let modes = enumerate_candidate_modes(&device_name);
    let selected = select_virtual_display_mode(&modes, req_logical_w, req_logical_h, req_hidpi);
    let mut hidpi_applied = false;

    match selected {
        Some(SelectedVirtualMode::HiDpi2x {
            physical_w,
            physical_h,
            refresh_hz,
        }) => {
            if apply_mode_for_virtual_device(
                &device_name,
                target_origin,
                physical_w,
                physical_h,
                refresh_hz,
                headless,
            ) {
                std::thread::sleep(Duration::from_millis(80));
                let mut dpi_confirmed = false;
                if set_display_dpi_scale(&device_name, 200) {
                    // DisplayConfigSetDeviceInfo(SET_DPI_SCALE) 异步广播至 DWM：
                    // Windows 4K 屏默认 150%，必须明确等到 `>= 190%`（200% 目标生效）才确认，
                    // 防止在 150% 过渡态提前退出导致逻辑尺寸 2560×1440 与实际 200% 失配。
                    for _ in 0..8 {
                        if let Some((ox, oy, pw, ph, _)) = query_current_mode(&device_name) {
                            if query_monitor_scale_pct(ox, oy, pw, ph) >= 190 {
                                dpi_confirmed = true;
                                break;
                            }
                        }
                        std::thread::sleep(Duration::from_millis(40));
                    }
                }
                if dpi_confirmed {
                    hidpi_applied = true;
                } else {
                    // 回退梯队 2：200% DPI 设置失败或 DWM 未生效时必须回退 1× 逻辑模式，严防卡在 4K@100% 蚂蚁界面。
                    tracing::warn!(
                        device = %device_name,
                        "[rc-vdd-win] 虚拟屏 200% DPI 未确认生效，自动回退 1× 逻辑模式"
                    );
                    fallback_to_logical_1x(
                        &device_name,
                        &modes,
                        req_logical_w,
                        req_logical_h,
                        target_origin,
                        headless,
                    );
                }
            } else {
                // 回退梯队 1：2× 物理分辨率切换失败时立即回退 1× 逻辑模式。
                tracing::warn!(
                    device = %device_name,
                    physical_w,
                    physical_h,
                    "[rc-vdd-win] 虚拟屏 2× 物理模式切换失败，自动回退 1× 逻辑模式"
                );
                fallback_to_logical_1x(
                    &device_name,
                    &modes,
                    req_logical_w,
                    req_logical_h,
                    target_origin,
                    headless,
                );
            }
        }
        Some(SelectedVirtualMode::Logical1x {
            width,
            height,
            refresh_hz,
        }) => {
            let _ = apply_mode_for_virtual_device(
                &device_name,
                target_origin,
                width,
                height,
                refresh_hz,
                headless,
            );
            let _ = set_display_dpi_scale(&device_name, 100);
        }
        None => {
            tracing::warn!(
                device = %device_name,
                "[rc-vdd-win] 未枚举到匹配的候选模式，沿用驱动默认模式"
            );
        }
    }

    // 读取最终生效的真实物理几何与 DPI，确保返回给 core/输入器的坐标 100% 准确
    let (ox, oy, phys_w, phys_h, hz) = query_current_mode(&device_name)
        .ok_or_else(|| format!("虚拟显示器 {device_name} 配置后无法读取当前生效模式"))?;
    let scale_pct = query_monitor_scale_pct(ox, oy, phys_w, phys_h);
    let hidpi_effective = hidpi_applied && scale_pct >= 190;
    let (logical_w, logical_h) = if hidpi_effective {
        let scale = f64::from(scale_pct) / 100.0;
        (
            ((f64::from(phys_w) / scale).round() as u32).max(2) & !1,
            ((f64::from(phys_h) / scale).round() as u32).max(2) & !1,
        )
    } else {
        (phys_w & !1, phys_h & !1)
    };

    let display_id = parse_display_number(&device_name).unwrap_or(1);
    let is_main = is_device_primary(&device_name);

    Ok(ActivatedVirtualMonitor {
        display_id,
        device_name,
        origin_x: f64::from(ox),
        origin_y: f64::from(oy),
        physical_width: phys_w & !1,
        physical_height: phys_h & !1,
        logical_width: logical_w,
        logical_height: logical_h,
        hidpi_effective,
        scale_pct,
        refresh_hz: if (24..=380).contains(&hz) { hz } else { 60 },
        is_main,
    })
}

/// 判断给定 GDI 设备名当前是否为 Windows 主显示器。
pub fn is_device_primary(device_name: &str) -> bool {
    let hmon = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTONEAREST) };
    if hmon.is_invalid() {
        return false;
    }
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    let ptr = std::ptr::addr_of_mut!(info).cast::<MONITORINFO>();
    if !unsafe { GetMonitorInfoW(hmon, ptr) }.as_bool() {
        return false;
    }
    wide_to_string(&info.szDevice).eq_ignore_ascii_case(device_name)
}

/// 检查给定 GDI 设备名对应的适配器是否为 Parsec VDD 虚拟适配器。
pub fn is_device_parsec_adapter(device_name: &str) -> bool {
    enumerate_display_devices().into_iter().any(|d| {
        d.device_name.eq_ignore_ascii_case(device_name) && is_parsec_vdd_adapter(&d.adapter_string)
    })
}

/// 拔除虚拟屏槽位后有界等待指定 GDI 设备脱离 `attached` 态（防紧接重插时设备名复用竞态）。
pub fn wait_devices_detached(device_names: &[String], timeout: Duration) {
    if device_names.is_empty() || timeout.is_zero() {
        return;
    }
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let devices = enumerate_display_devices();
        let any_attached = device_names.iter().any(|name| {
            devices
                .iter()
                .any(|d| d.attached && d.device_name.eq_ignore_ascii_case(name))
        });
        if !any_attached {
            return;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}
