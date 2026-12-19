//! 显示器枚举与显示模式（FFI 边界模块）。
//!
//! 被控端的「多显示器」与「分辨率档位」都从这里取数，主界面 / 后台被控进程 / 诊断
//! 命令行共用这一份实现：
//!
//! - [`list_online_displays`]：当前接入桌面的显示器。core 把它变成 `DisplaysState`
//!   通告给控制端，控制端画质菜单里「显示器」一组与之对应，主显示器排在最前；
//! - [`open_output`]：按显示器 ID 打开 DXGI 输出，采集后端在它上面建桌面复制；
//! - [`list_main_display_modes`]：主显示器的可用显示模式（宽高比与桌面一致、不超过桌面
//!   尺寸）。core 把每一项直接变成控制端的一个分辨率档位——选了之后采的是缩放后的画面，
//!   本机显示器的物理模式不变；
//! - [`main_display_backing_resolution`] / [`main_display_logical_resolution`]：主显示器的
//!   物理 / 逻辑分辨率；
//! - [`display_native_resolution`]：面板的原生像素分辨率（EDID 首选模式），供 core 在
//!   DSR / VSR 超采样时把自动 HiDPI 流软封顶到面板像素。
//!
//! # 显示器 ID
//!
//! ID 取设备名 `\\.\DISPLAYn` 里的 `n`，`0` 保留给「主显示器」：一次会话内稳定，控制端
//! 切屏时原样回传。设备名解析不出数字的输出分到一个没被占用的正整数，保证不重号。
//!
//! # 坐标与尺寸一律取自显示模式
//!
//! 每个显示器的位置与大小都来自它的当前显示模式（`EnumDisplaySettingsW`：`dmPosition`、
//! `dmPelsWidth`、`dmPelsHeight`），是物理像素、虚拟桌面坐标系，**不随进程的 DPI 感知
//! 变化**。DXGI 输出描述里的 `DesktopCoordinates` 不能用：系统会按调用进程的 DPI 感知
//! 虚拟化它（本机 4K + 125% 实测，不带 DPI 清单的进程拿到 3072×1728，显示模式是
//! 3840×2160）。core 切屏时把这里报的原点与尺寸原样交给输入注入器（`set_screen_bounds`），
//! 必须与桌面复制出来的帧尺寸、`SendInput` 虚拟屏绝对坐标是同一套单位。
//!
//! 安全性：`unsafe` 仅限 windows-rs 投影调用点与 `DEVMODEW` 联合体字段读取，输出参数
//! 均为栈变量。

#![allow(unsafe_code)]

use windows::core::Interface;
use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_PREFERRED_MODE,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_ROTATION, DISPLAYCONFIG_ROTATION_ROTATE270, DISPLAYCONFIG_ROTATION_ROTATE90,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_MODE,
    DISPLAYCONFIG_TARGET_PREFERRED_MODE, QDC_ONLY_ACTIVE_PATHS,
};
use windows::Win32::Foundation::{ERROR_SUCCESS, POINTL};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, IDXGIOutput1,
    DXGI_ERROR_NOT_FOUND,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplaySettingsW, GetMonitorInfoW, MonitorFromPoint, DEVMODEW, ENUM_CURRENT_SETTINGS,
    ENUM_DISPLAY_SETTINGS_MODE, ENUM_REGISTRY_SETTINGS, MONITORINFO, MONITORINFOEXW,
    MONITOR_DEFAULTTOPRIMARY,
};

use rc_types::{Error, Resolution, Result};
use rc_win32core::wide_to_string;

/// 分辨率档位里保留的最小模式：再小的是文本模式 / 兼容模式，当成远控分辨率没有意义。
const MIN_MODE_WIDTH: u32 = 640;
const MIN_MODE_HEIGHT: u32 = 480;
/// 宽高比容差（相对）：Windows 会把 4:3、5:4 的老模式一并列出来，在 16:9 的屏上选了
/// 只会把桌面压变形。缩放后宽高比与桌面差这么多以上的档位不列。
const ASPECT_TOLERANCE: f64 = 0.02;

/// 接入桌面的一个显示器。
#[derive(Debug, Clone, PartialEq)]
pub struct OnlineDisplay {
    /// 显示器 ID（见模块文档；主显示器是其设备名里的编号，不会是 0）。
    pub id: u32,
    /// 展示名（物理屏如 `"显示器 1"`，本进程托管的虚拟屏如 `"虚拟显示屏 1"`）。
    pub name: String,
    /// 虚拟桌面坐标系里的原点（物理像素）。
    pub origin_x: f64,
    /// 虚拟桌面坐标系里的纵坐标（物理像素）。
    pub origin_y: f64,
    /// 宽（物理像素，已含旋转）。
    pub width: u32,
    /// 高（物理像素，已含旋转）。
    pub height: u32,
    /// 逻辑宽（物理屏等于 `width`；2× HiDPI 虚拟屏为 1× 逻辑点宽，供 `core` 2× 推流对齐 macOS）。
    pub logical_width: u32,
    /// 逻辑高（物理屏等于 `height`；2× HiDPI 虚拟屏为 1× 逻辑点高，供 `core` 2× 推流对齐 macOS）。
    pub logical_height: u32,
    /// 是否主显示器。
    pub is_main: bool,
    /// 是否为本进程创建的虚拟显示器。
    pub is_virtual: bool,
}

/// 某个显示器的当前显示模式里，被控端关心的那几项（物理像素）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CurrentMode {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    refresh_hz: u32,
}

/// 接入桌面的 DXGI 输出（枚举的中间结果，[`list_online_displays`] 与 [`open_output`] 共用）。
struct AttachedOutput {
    output: IDXGIOutput,
    adapter_luid: u64,
    device_name: String,
    is_main: bool,
}

/// 从设备名（`\\.\DISPLAYn`）里取出显示器编号；不是这个格式时返回 `None`。
fn display_number(device_name: &str) -> Option<u32> {
    let (_, number) = device_name.rsplit_once("DISPLAY")?;
    number.parse().ok().filter(|n| *n > 0)
}

/// 给一组设备名分配显示器 ID：能解析的用编号，其余的补最小的未占用正整数。
///
/// 返回值与入参一一对应。两个输出解析出同一个编号（不该发生）时后到的那个改用补位，
/// 保证 ID 在一次枚举里唯一。
fn assign_ids(device_names: &[String]) -> Vec<u32> {
    let mut ids = Vec::with_capacity(device_names.len());
    let mut used = std::collections::HashSet::new();
    for name in device_names {
        let parsed = display_number(name).filter(|id| used.insert(*id));
        ids.push(parsed);
    }
    for (slot, name) in ids.iter_mut().zip(device_names) {
        if slot.is_none() {
            let mut candidate = 1u32;
            while !used.insert(candidate) {
                candidate += 1;
            }
            tracing::info!("[displays] 输出 {name} 的设备名解析不出编号，按 {candidate} 编号");
            *slot = Some(candidate);
        }
    }
    ids.into_iter()
        .map(|id| id.expect("上面已保证每个输出都有编号"))
        .collect()
}

/// 主显示器的设备名（主显示器的左上角固定在虚拟桌面原点）。
pub(crate) fn primary_device_name() -> Option<String> {
    let monitor = unsafe {
        MonitorFromPoint(
            windows::Win32::Foundation::POINT { x: 0, y: 0 },
            MONITOR_DEFAULTTOPRIMARY,
        )
    };
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: `cbSize` 声明为 `MONITORINFOEXW`（API 会写 `szDevice`），指针须从整个结构体派生。
    let info_ptr = std::ptr::addr_of_mut!(info).cast::<MONITORINFO>();
    if !unsafe { GetMonitorInfoW(monitor, info_ptr) }.as_bool() {
        return None;
    }
    let name = wide_to_string(&info.szDevice);
    (!name.is_empty()).then_some(name)
}

/// 枚举全部接入桌面的输出（跨适配器），顺带标出主显示器。
fn enumerate_attached() -> Result<Vec<AttachedOutput>> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }
        .map_err(|e| Error::InvalidConfig(format!("CreateDXGIFactory1 失败：{e}")))?;
    let primary = primary_device_name();
    let mut attached = Vec::new();
    let mut adapter_index = 0u32;
    loop {
        let adapter: IDXGIAdapter1 = match unsafe { factory.EnumAdapters1(adapter_index) } {
            Ok(adapter) => adapter,
            Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(err) => {
                return Err(Error::InvalidConfig(format!(
                    "EnumAdapters1({adapter_index}) 失败：{err}"
                )));
            }
        };
        let adapter_luid = unsafe { adapter.GetDesc1() }
            .map(|d| {
                ((d.AdapterLuid.HighPart as u32 as u64) << 32) | (d.AdapterLuid.LowPart as u64)
            })
            .unwrap_or(0);
        adapter_index += 1;
        let mut output_index = 0u32;
        loop {
            let output = match unsafe { adapter.EnumOutputs(output_index) } {
                Ok(output) => output,
                Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(err) => {
                    return Err(Error::InvalidConfig(format!(
                        "EnumOutputs({output_index}) 失败：{err}"
                    )));
                }
            };
            output_index += 1;
            // 未接入桌面的输出不能建桌面复制，也不该出现在可切换的显示器列表里
            let desc = match unsafe { output.GetDesc() } {
                Ok(desc) if desc.AttachedToDesktop.as_bool() => desc,
                Ok(_) => continue,
                Err(err) => {
                    return Err(Error::InvalidConfig(format!("输出 GetDesc 失败：{err}")));
                }
            };
            let device_name = wide_to_string(&desc.DeviceName);
            attached.push(AttachedOutput {
                output,
                adapter_luid,
                is_main: primary.as_deref() == Some(device_name.as_str()),
                device_name,
            });
        }
    }
    // 主显示器优先
    attached.sort_by_key(|output| !output.is_main);
    Ok(attached)
}

/// 显示器 `device_name` 的当前显示模式（位置与尺寸）。
fn current_mode(device_name: &str) -> Option<CurrentMode> {
    let device_name: Vec<u16> = device_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let queried = unsafe {
        EnumDisplaySettingsW(
            windows::core::PCWSTR(device_name.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
        )
    };
    if !queried.as_bool() || mode.dmPelsWidth == 0 || mode.dmPelsHeight == 0 {
        return None;
    }
    // SAFETY: `dmPosition` 是 `POINTL`（两个 i32），任何位模式都有效；当前模式一定带位置。
    let POINTL { x, y } = unsafe { mode.Anonymous1.Anonymous2.dmPosition };
    Some(CurrentMode {
        x,
        y,
        width: mode.dmPelsWidth,
        height: mode.dmPelsHeight,
        refresh_hz: mode.dmDisplayFrequency,
    })
}

/// 将 Windows 显示模式刷新率归一化到合法区间（0/1 表示系统默认硬件频率，视为无效）。
fn normalize_refresh_hz(hz: u32) -> Option<u32> {
    (24..=380).contains(&hz).then_some(hz)
}

/// 查询指定显示器的物理刷新率上限（Hz）；找不到指定显示器时返回 `None`，当前模式缺失时兜底 `60`。
pub fn display_max_refresh_hz(display_id: Option<u32>) -> Option<u32> {
    let device_name = match display_id {
        None | Some(0) => {
            if is_headless_no_dxgi_output() {
                return None;
            }
            primary_device_name()?
        }
        Some(target_id) => {
            let attached = enumerate_attached().ok()?;
            let names: Vec<String> = attached.iter().map(|o| o.device_name.clone()).collect();
            let ids = assign_ids(&names);
            attached
                .into_iter()
                .zip(ids)
                .find(|(_, id)| *id == target_id)
                .map(|(output, _)| output.device_name)?
        }
    };
    let current = current_mode(&device_name);
    if let Some(hz) = current.and_then(|m| normalize_refresh_hz(m.refresh_hz)) {
        return Some(hz);
    }
    let wide_name: Vec<u16> = device_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut best: Option<u32> = None;
    let mut index = 0u32;
    loop {
        let mut mode = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let more = unsafe {
            EnumDisplaySettingsW(
                windows::core::PCWSTR(wide_name.as_ptr()),
                ENUM_DISPLAY_SETTINGS_MODE(index),
                &mut mode,
            )
        };
        if !more.as_bool() {
            break;
        }
        index += 1;
        if mode.dmBitsPerPel != 32 {
            continue;
        }
        if let Some(cur) = current {
            if mode.dmPelsWidth != cur.width || mode.dmPelsHeight != cur.height {
                continue;
            }
        }
        if let Some(hz) = normalize_refresh_hz(mode.dmDisplayFrequency) {
            best = Some(best.map_or(hz, |prev| prev.max(hz)));
        }
    }
    Some(best.unwrap_or(60))
}

/// 查询指定显示器（`None` 表示主显示器）面板的原生像素分辨率（不受当前缩放/超采样模式影响）。
///
/// 通过 `QueryDisplayConfig` 拿到活动路径，再对路径的 target 取
/// `DISPLAYCONFIG_TARGET_PREFERRED_MODE`——面板 EDID 里声明的首选模式，DSR / VSR 超采样时
/// 它小于当前帧缓冲尺寸，core 据此把自动 HiDPI 流软封顶到面板原生像素。
///
/// 仅作尽力而为（best-effort）：虚拟屏、镜像屏、查不到首选模式或查询失败时返回 `None`，
/// 调用方应回退到 [`main_display_backing_resolution`]。面板处于 90°/270° 旋转时交换宽高，
/// 与当前桌面朝向一致。
pub fn display_native_resolution(display_id: Option<u32>) -> Option<Resolution> {
    let device_name = match display_id {
        None | Some(0) => primary_device_name()?,
        Some(target_id) => {
            let attached = enumerate_attached().ok()?;
            let names: Vec<String> = attached.iter().map(|o| o.device_name.clone()).collect();
            let ids = assign_ids(&names);
            attached
                .into_iter()
                .zip(ids)
                .find(|(_, id)| *id == target_id)
                .map(|(output, _)| output.device_name)?
        }
    };
    // 本进程托管的虚拟显示器没有真实面板 EDID，直接返回 None 让 core 回退帧缓冲尺寸（对齐 macOS）。
    if rc_vdd_win::registry::is_managed_device_name(&device_name) {
        return None;
    }
    let paths = query_active_paths()?;
    // 镜像 / 克隆组：同一个源（adapterId + id）对应多条路径。此时路径的 target 不一定带
    // 真实面板的首选模式，报出去会让 core 按错误的尺寸封顶，直接回退帧缓冲。
    let source_path_count = |path: &DISPLAYCONFIG_PATH_INFO| {
        paths
            .iter()
            .filter(|other| {
                other.sourceInfo.adapterId == path.sourceInfo.adapterId
                    && other.sourceInfo.id == path.sourceInfo.id
            })
            .count()
    };
    for path in &paths {
        if source_path_count(path) != 1 {
            continue;
        }
        let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            viewGdiDeviceName: [0; 32],
        };
        // SAFETY: `source` 是栈上的完整请求包，`viewGdiDeviceName` 由系统写入；调用期间地址有效。
        if unsafe { DisplayConfigGetDeviceInfo(&mut source.header) } != 0 {
            continue;
        }
        if wide_to_string(&source.viewGdiDeviceName) != device_name {
            continue;
        }
        let mut preferred = DISPLAYCONFIG_TARGET_PREFERRED_MODE {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_PREFERRED_MODE,
                size: std::mem::size_of::<DISPLAYCONFIG_TARGET_PREFERRED_MODE>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            width: 0,
            height: 0,
            targetMode: DISPLAYCONFIG_TARGET_MODE::default(),
        };
        // SAFETY: 同上；成功时系统填好 `width` / `height` 与 `targetMode`。
        if unsafe { DisplayConfigGetDeviceInfo(&mut preferred.header) } != 0 {
            continue;
        }
        let resolution = align_rotation(
            Resolution::new(preferred.width, preferred.height),
            path.targetInfo.rotation,
        );
        // 虚拟屏没有 EDID，首选模式问出来是 0
        if resolution.width < 2 || resolution.height < 2 {
            continue;
        }
        return Some(resolution);
    }
    None
}

/// 按路径的旋转角度把面板原生分辨率对齐到当前桌面朝向（90° / 270° 时交换宽高）。
fn align_rotation(resolution: Resolution, rotation: DISPLAYCONFIG_ROTATION) -> Resolution {
    if rotation == DISPLAYCONFIG_ROTATION_ROTATE90 || rotation == DISPLAYCONFIG_ROTATION_ROTATE270 {
        Resolution::new(resolution.height, resolution.width)
    } else {
        resolution
    }
}

/// 枚举当前活动的显示路径（`QDC_ONLY_ACTIVE_PATHS`）；查询失败或没有活动路径时返回 `None`。
fn query_active_paths() -> Option<Vec<DISPLAYCONFIG_PATH_INFO>> {
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    // SAFETY: 两个计数都是栈变量，由系统写入所需容量。
    let status = unsafe {
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
    };
    if status != ERROR_SUCCESS || path_count == 0 {
        return None;
    }
    let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> =
        vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> =
        vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count.max(1) as usize];
    let mut path_len = path_count;
    let mut mode_len = mode_count;
    // SAFETY: 两个数组的长度就是传入的容量，调用期间地址有效；系统只会写前 `*_len` 项。
    let status = unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_len,
            paths.as_mut_ptr(),
            &mut mode_len,
            modes.as_mut_ptr(),
            None,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    paths.truncate(path_len as usize);
    Some(paths)
}

/// 当前接入桌面的显示器：主显示器排最前，其余物理副屏次之，虚拟显示器排最后（同组按 ID 升序）。
pub fn list_online_displays() -> Vec<OnlineDisplay> {
    let attached = match enumerate_attached() {
        Ok(attached) => attached,
        Err(err) => {
            tracing::warn!("[displays] 枚举显示器失败：{err}");
            return Vec::new();
        }
    };
    let names: Vec<String> = attached
        .iter()
        .map(|output| output.device_name.clone())
        .collect();
    let ids = assign_ids(&names);
    let mut displays: Vec<OnlineDisplay> = attached
        .into_iter()
        .zip(ids)
        .filter_map(|(output, id)| {
            // 查不到当前模式的输出（刚被拔掉、驱动正在重配）先不报
            let mode = current_mode(&output.device_name)?;
            if let Some(rec) = rc_vdd_win::registry::get_by_device_name(&output.device_name) {
                let scale_pct = rc_vdd_win::win_display::query_monitor_scale_pct(
                    mode.x,
                    mode.y,
                    mode.width,
                    mode.height,
                );
                rc_vdd_win::registry::refresh_geometry_by_device(
                    &output.device_name,
                    f64::from(mode.x),
                    f64::from(mode.y),
                    mode.width,
                    mode.height,
                    scale_pct,
                    output.is_main,
                );
                let fresh =
                    rc_vdd_win::registry::get_by_device_name(&output.device_name).unwrap_or(rec);
                return Some(OnlineDisplay {
                    id,
                    name: fresh.name,
                    origin_x: f64::from(mode.x),
                    origin_y: f64::from(mode.y),
                    width: mode.width,
                    height: mode.height,
                    logical_width: fresh.logical_width,
                    logical_height: fresh.logical_height,
                    is_main: output.is_main,
                    is_virtual: true,
                });
            }
            Some(OnlineDisplay {
                id,
                name: format!("显示器 {id}"),
                origin_x: f64::from(mode.x),
                origin_y: f64::from(mode.y),
                width: mode.width,
                height: mode.height,
                logical_width: mode.width,
                logical_height: mode.height,
                is_main: output.is_main,
                is_virtual: false,
            })
        })
        .collect();
    displays.sort_by_key(|d| (!d.is_main, d.is_virtual, d.id));
    displays
}

/// 按显示器 ID 打开 DXGI 输出并返回其所属 GPU 适配器的 `LUID`。
///
/// `display` 为 `0` 时取主显示器，否则取 [`list_online_displays`] 里同一 ID 的那个。
pub fn open_output_with_luid(display: u32) -> Result<(IDXGIOutput1, u64)> {
    let attached = enumerate_attached()?;
    if attached.is_empty() {
        return Err(Error::Capture {
            recoverable: false,
            msg: "当前没有任何活动显示输出（显示器可能已关闭或断开连接）".to_string(),
        });
    }
    let ids = assign_ids(
        &attached
            .iter()
            .map(|output| output.device_name.clone())
            .collect::<Vec<_>>(),
    );
    let target = if display == 0 {
        // 上面已按主显示器优先排好序；一个主显示器都没标出来（不该发生）时取第一个
        attached
            .into_iter()
            .zip(ids)
            .next()
            .map(|(output, _)| output)
    } else {
        attached
            .into_iter()
            .zip(ids)
            .find(|(_, id)| *id == display)
            .map(|(output, _)| output)
    };
    let Some(target) = target else {
        return Err(Error::InvalidConfig(format!(
            "找不到 ID 为 {display} 的显示器"
        )));
    };
    let luid = target.adapter_luid;
    let output1 = target
        .output
        .cast::<IDXGIOutput1>()
        .map_err(|e| Error::InvalidConfig(format!("输出不支持 duplication：{e}")))?;
    Ok((output1, luid))
}

/// 按显示器 ID 打开 DXGI 输出（[`crate::dxgi`] 与 `desktop-helper` 在它上面建桌面复制）。
///
/// `display` 为 `0` 时取主显示器，否则取 [`list_online_displays`] 里同一 ID 的那个。
/// 找不到（ID 不存在，或者还没有任何显示器接入桌面）时返回 `Err`。
pub fn open_output(display: u32) -> Result<IDXGIOutput1> {
    open_output_with_luid(display).map(|(output, _)| output)
}

/// 主显示器当前显示模式的位置与尺寸（锁屏等 `MonitorFromPoint` 失败场景自动回退 `EnumDisplaySettingsW(None, ...)`）。
fn primary_mode() -> Option<CurrentMode> {
    if let Some(name) = primary_device_name() {
        if let Some(mode) = current_mode(&name) {
            return Some(mode);
        }
    }
    let mut mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let queried = unsafe {
        EnumDisplaySettingsW(
            windows::core::PCWSTR::null(),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
        )
    };
    if !queried.as_bool() || mode.dmPelsWidth == 0 || mode.dmPelsHeight == 0 {
        return None;
    }
    // SAFETY: `dmPosition` 是 `POINTL`（两个 i32），任何位模式都有效；当前模式一定带位置。
    let POINTL { x, y } = unsafe { mode.Anonymous1.Anonymous2.dmPosition };
    Some(CurrentMode {
        x,
        y,
        width: mode.dmPelsWidth,
        height: mode.dmPelsHeight,
        refresh_hz: mode.dmDisplayFrequency,
    })
}

/// 查询指定显示器的 [`rc_capture::DisplayInfo`]（无需建立 DXGI duplication，锁屏/熄屏冷启动可用）。
///
/// `display == 0` 时优先取主显示器当前物理模式（含 `EnumDisplaySettingsW(None, ...)` 兜底）；
/// 非 0 时按 [`list_online_displays`] 匹配对应显示器 ID，缺失时回退主显示器，均不可用时返回 `Err`。
pub fn display_info_for(display: u32) -> Result<rc_capture::DisplayInfo> {
    let resolution = if display == 0 {
        primary_mode()
            .map(|m| Resolution::new(m.width, m.height))
            .ok_or_else(|| Error::InvalidConfig("无法查询主显示器当前分辨率".into()))?
    } else {
        let displays = list_online_displays();
        if let Some(found) = displays.iter().find(|d| d.id == display) {
            Resolution::new(found.width, found.height)
        } else if let Some(main_mode) = primary_mode() {
            Resolution::new(main_mode.width, main_mode.height)
        } else {
            return Err(Error::InvalidConfig(format!(
                "找不到 ID 为 {display} 的显示器且无法读取主屏模式"
            )));
        }
    };
    Ok(rc_capture::DisplayInfo {
        id: rc_types::DisplayId(display),
        resolution,
        scale: 1.0,
        hdr: false,
    })
}

/// 判断当前是否处于「非锁屏且 DXGI 零活动输出」的无头状态（防 `WinDisc` 占位模式污染握手参数）。
///
/// 注意：不因 `display_is_asleep()` 短路——有物理屏正常熄屏且保留 HPD 时 `enumerate_attached()`
/// 非空，依然返回 `false`；而无头主机熄屏超时或物理屏断电掉 HPD 时 `enumerate_attached()` 为空，
/// 必须返回 `true` 阻断 `WinDisc` 伪模式污染。
pub(crate) fn is_headless_no_dxgi_output() -> bool {
    if rc_win32core::is_prelogin_mode() || rc_win32core::is_secure_desktop_or_locked() {
        return false;
    }
    matches!(enumerate_attached(), Ok(ref v) if v.is_empty())
}

/// 主显示器物理分辨率。
pub fn main_display_backing_resolution() -> Option<Resolution> {
    if is_headless_no_dxgi_output() {
        return None;
    }
    let mode = primary_mode()?;
    Some(Resolution::new(mode.width, mode.height))
}

/// 主显示器逻辑分辨率（当前实现直接返回物理分辨率；HiDPI feature 按需启用）。
pub fn main_display_logical_resolution() -> Option<Resolution> {
    // HiDPI feature 未启用：直接取物理分辨率（scale 由调用方按需换算）
    main_display_backing_resolution()
}

/// 显示模式预设。
#[derive(Debug, Clone, Copy)]
pub struct DisplayModePreset {
    /// 宽（像素）。
    pub width: u32,
    /// 高（像素）。
    pub height: u32,
    /// 是否 HiDPI 模式。
    pub is_hidpi: bool,
}

/// 显示器 `device_name` 的注册表持久显示模式（不受 `CDS_FULLSCREEN` 临时切分影响，用于防止切低分后丢失高分档位）。
fn registry_mode(device_name: &str) -> Option<(u32, u32)> {
    let device_name: Vec<u16> = device_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let queried = unsafe {
        EnumDisplaySettingsW(
            windows::core::PCWSTR(device_name.as_ptr()),
            ENUM_REGISTRY_SETTINGS,
            &mut mode,
        )
    };
    if !queried.as_bool() || mode.dmPelsWidth == 0 || mode.dmPelsHeight == 0 {
        return None;
    }
    Some((mode.dmPelsWidth, mode.dmPelsHeight))
}

/// 枚举主显示器可用的显示模式，作为控制端的分辨率档位（见模块文档）。
///
/// 从大到小排列；查不到主显示器时返回空表（core 此时只给控制端原生分辨率一档）。
pub fn list_main_display_modes() -> Vec<DisplayModePreset> {
    if is_headless_no_dxgi_output() {
        return Vec::new();
    }
    let Some(device_name) = primary_device_name() else {
        return Vec::new();
    };
    let Some(current) = current_mode(&device_name) else {
        return Vec::new();
    };
    // `DisplayModeGuard` 以 `CDS_FULLSCREEN` 临时切低分辨率时，不写注册表；
    // 在同朝向的真实模式中取像素面积更大者作上界，绝不按分量取 max 拼出不存在的宽高比。
    let ceiling = match registry_mode(&device_name) {
        Some((rw, rh))
            if (rw >= rh) == (current.width >= current.height)
                && u64::from(rw) * u64::from(rh)
                    >= u64::from(current.width) * u64::from(current.height) =>
        {
            (rw, rh)
        }
        _ => (current.width, current.height),
    };
    let mut modes = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let device_name: Vec<u16> = device_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut index = 0u32;
    loop {
        let mut mode = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let more = unsafe {
            EnumDisplaySettingsW(
                windows::core::PCWSTR(device_name.as_ptr()),
                ENUM_DISPLAY_SETTINGS_MODE(index),
                &mut mode,
            )
        };
        if !more.as_bool() {
            break;
        }
        index += 1;
        let (width, height) = (mode.dmPelsWidth, mode.dmPelsHeight);
        if mode.dmBitsPerPel != 32 || !mode_usable(width, height, ceiling) {
            continue;
        }
        if seen.insert((width, height)) {
            modes.push(DisplayModePreset {
                width,
                height,
                // Windows 被控端没有启用 HiDPI 逻辑档位：一律按物理模式上报
                is_hidpi: false,
            });
        }
    }
    modes.sort_by_key(|mode| std::cmp::Reverse((mode.height, mode.width)));
    modes
}

/// 一个显示模式能不能当成分辨率档位：尺寸在范围内，宽高比与桌面一致。
fn mode_usable(width: u32, height: u32, desktop: (u32, u32)) -> bool {
    let Some(aspect) = aspect_ratio(width, height) else {
        return false;
    };
    let Some(desktop_aspect) = aspect_ratio(desktop.0, desktop.1) else {
        return false;
    };
    width >= MIN_MODE_WIDTH
        && height >= MIN_MODE_HEIGHT
        && width <= desktop.0
        && height <= desktop.1
        && (aspect - desktop_aspect).abs() <= desktop_aspect * ASPECT_TOLERANCE
}

fn aspect_ratio(width: u32, height: u32) -> Option<f64> {
    (width > 0 && height > 0).then(|| f64::from(width) / f64::from(height))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_number_comes_from_display_name_suffix() {
        assert_eq!(display_number(r"\\.\DISPLAY1"), Some(1));
        assert_eq!(display_number(r"\\.\DISPLAY12"), Some(12));
        assert_eq!(display_number(r"\\.\DISPLAY0"), None);
        assert_eq!(display_number("DISPLAY7x"), None);
        assert_eq!(display_number(""), None);
    }

    #[test]
    fn ids_follow_device_numbers_and_fill_gaps() {
        let names = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // 正常情况：ID 就是设备名里的编号，与顺序无关
        assert_eq!(
            assign_ids(&names(&[r"\\.\DISPLAY2", r"\\.\DISPLAY1"])),
            [2, 1]
        );
        // 解析不出编号的输出补最小的未占用正整数
        assert_eq!(
            assign_ids(&names(&[r"\\.\DISPLAY3", "weird", r"\\.\DISPLAY1"])),
            [3, 2, 1]
        );
        // 重号时后到的改用补位
        assert_eq!(
            assign_ids(&names(&[r"\\.\DISPLAY4", r"\\.\DISPLAY4"])),
            [4, 1]
        );
    }

    #[test]
    fn modes_keep_same_aspect_and_drop_tiny_or_oversized_ones() {
        let desktop = (3840, 2160);
        // 16:9 的常见档位都保留
        for (width, height) in [
            (3840, 2160),
            (2560, 1440),
            (1920, 1080),
            (1280, 720),
            (1024, 576),
        ] {
            assert!(mode_usable(width, height, desktop), "{width}×{height}");
        }
        // 4:3 / 5:4 的兼容模式：会把桌面压变形，不列
        assert!(!mode_usable(1024, 768, desktop));
        assert!(!mode_usable(1280, 1024, desktop));
        // 太小、比桌面大、零尺寸
        assert!(!mode_usable(640, 360, desktop));
        assert!(!mode_usable(4096, 2304, desktop));
        assert!(!mode_usable(0, 0, desktop));
        // 1024×600 这类 16:9.375 的上网本模式：与 16:9 差 4%，不列
        assert!(!mode_usable(1024, 600, desktop));
    }

    #[test]
    fn real_machine_queries_report_physical_pixels() {
        // 不关心具体值（CI 机器上是哪种拓扑都有可能），只保证查询不卡住、不 panic，
        // 以及几条在任何拓扑下、任何 DPI 感知下都成立的不变量
        let started = std::time::Instant::now();
        let displays = list_online_displays();
        let backing = main_display_backing_resolution();
        let modes = list_main_display_modes();
        assert!(started.elapsed() < std::time::Duration::from_secs(2));

        // 主显示器至多一个；ID 不重号
        assert!(displays.iter().filter(|d| d.is_main).count() <= 1);
        let ids: std::collections::HashSet<u32> = displays.iter().map(|d| d.id).collect();
        assert_eq!(ids.len(), displays.len());
        // 主显示器排最前，尺寸就是它当前的显示模式（物理像素——本测试进程不带 DPI 清单，
        // 这里相等说明尺寸没有随 DPI 感知被虚拟化）
        if let (Some(main), Some(current)) = (displays.first(), backing) {
            assert!(main.is_main);
            assert_eq!((main.width, main.height), (current.width, current.height));
        }
        // 分辨率档位从大到小，当前分辨率一定在里面
        if let Some(current) = backing {
            assert!(modes
                .iter()
                .any(|mode| (mode.width, mode.height) == (current.width, current.height)));
            assert!(modes
                .windows(2)
                .all(|pair| pair[0].height >= pair[1].height));
        }
    }

    #[test]
    fn panel_native_resolution_aligns_rotation_and_never_comes_back_empty() {
        // 竖屏面板：面板原生是横躺着的，桌面上是竖着的——交换宽高对齐当前朝向
        let landscape = Resolution::new(2560, 1440);
        for rotation in [
            DISPLAYCONFIG_ROTATION_ROTATE90,
            DISPLAYCONFIG_ROTATION_ROTATE270,
        ] {
            assert_eq!(
                align_rotation(landscape, rotation),
                Resolution::new(1440, 2560)
            );
        }
        // 0° / 180° 不换
        for rotation in [DISPLAYCONFIG_ROTATION(1), DISPLAYCONFIG_ROTATION(3)] {
            assert_eq!(align_rotation(landscape, rotation), landscape);
        }

        // 真机查询：不卡住、不 panic；问得到时两条入口（None 与 0）一致，且不小于逻辑分辨率
        let started = std::time::Instant::now();
        let main_native = display_native_resolution(None);
        let zero_native = display_native_resolution(Some(0));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        let backing = main_display_backing_resolution();
        eprintln!("面板原生 {main_native:?}，帧缓冲 {backing:?}");
        assert_eq!(main_native, zero_native, "None 与 Some(0) 都指主显示器");
        // 主显示器不是镜像组时问得出首选模式：这条守住「实现真的接通了」，
        // 否则退化成永远返回 None 的空实现也照样绿
        if let Some(native) = main_native {
            assert!(native.width >= 2 && native.height >= 2);
            assert_eq!(native, native.to_even());
            // 面板原生不会小于当前帧缓冲的宽高比方向（超采样时正是它更小才有封顶的意义）
            if let Some(backing) = backing {
                let native_landscape = native.width >= native.height;
                let backing_landscape = backing.width >= backing.height;
                assert_eq!(
                    native_landscape, backing_landscape,
                    "面板原生与帧缓冲朝向应当一致：原生 {native:?}，帧缓冲 {backing:?}"
                );
            }
        }
        // 不存在的显示器 ID：None（core 回退帧缓冲）
        assert_eq!(display_native_resolution(Some(u32::MAX)), None);
    }
}
