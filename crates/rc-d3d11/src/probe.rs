//! D3D11 / DXGI 硬件适配器轻量枚举与能力探测。
//!
//! 关键约束：
//! - [`list_hardware_adapters`] 仅调用 DXGI `CreateDXGIFactory1` / `EnumAdapters1` / `GetDesc1` / `EnumOutputs(0)`
//!   与内核只读元数据查询 `D3DKMTQueryAdapterInfo(KMTQAITYPE_ADAPTERTYPE)`（过滤 IddCx 间接虚拟显示适配器与无渲染能力设备），
//!   **绝不调用 `D3D11CreateDevice`，也绝不遍历调用 `CheckInterfaceSupport`**，避免在双显卡笔记本打开设置页时意外唤醒休眠独显；
//! - [`probe_adapter_info_for_selector`] 仅对最终选中的那一张目标显卡调用一次 `CheckInterfaceSupport` 取 UMD 驱动版本；
//! - 安全性：`unsafe` 仅限 windows-rs 投影调用点，输出参数均为栈变量。

#![allow(unsafe_code)]

use std::collections::HashMap;

use crate::adapter_filter::{
    is_hardware_render_adapter, query_adapter_type_bits, should_include_hardware_adapter,
};
use crate::{AdapterInfo, DeviceKind};
use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL,
    D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, DXGI_ADAPTER_DESC1,
    DXGI_ADAPTER_FLAG_SOFTWARE,
};

/// 跨重启持久化的物理 GPU 适配器选择条件（不含开机随机生成的 `AdapterLuid`）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AdapterSelector {
    /// PCI Vendor ID（如 NVIDIA `0x10DE` / Intel `0x8086` / AMD `0x1002`）。
    pub vendor_id: u32,
    /// PCI Device ID。
    pub device_id: u32,
    /// PCI Subsystem ID。
    pub sub_sys_id: u32,
    /// PCI Revision。
    pub revision: u32,
    /// 适配器描述名称（UTF-8）。
    pub description: String,
    /// 同型号多卡下的稳定枚举序号（从 0 起）。
    pub ordinal: u32,
}

/// 纯 DXGI 枚举得到的单个物理硬件 GPU 描述（不加载 UMD、不唤醒休眠独显）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HardwareAdapterDesc {
    /// PCI Vendor ID。
    pub vendor_id: u32,
    /// PCI Device ID。
    pub device_id: u32,
    /// PCI Subsystem ID。
    pub sub_sys_id: u32,
    /// PCI Revision。
    pub revision: u32,
    /// 本次启动周期内有效的适配器 `LUID`（打包为 `(HighPart << 32) | LowPart`）。
    pub luid: u64,
    /// 适配器描述名称（UTF-8）。
    pub description: String,
    /// 专用显存大小（字节）。
    pub dedicated_video_memory_bytes: u64,
    /// 当前是否挂载了至少一个显示输出。
    pub has_outputs: bool,
    /// 是否为默认主显示硬件适配器（首个挂载显示输出的硬件卡，若均无输出则为首张硬件卡）。
    pub is_primary: bool,
    /// 同一 `(vendor_id, device_id, sub_sys_id, revision, description)` 组合下的稳定序号（从 0 起）。
    pub ordinal: u32,
}

impl HardwareAdapterDesc {
    /// 提取可跨重启持久化的选择器。
    pub fn selector(&self) -> AdapterSelector {
        AdapterSelector {
            vendor_id: self.vendor_id,
            device_id: self.device_id,
            sub_sys_id: self.sub_sys_id,
            revision: self.revision,
            description: self.description.clone(),
            ordinal: self.ordinal,
        }
    }

    /// 供设置页下拉框展示的人类可读名称（同型号多卡自动追加 `#1` / `#2`）。
    pub fn display_label(&self, duplicate_name: bool) -> String {
        let base = if self.description.trim().is_empty() {
            format!("GPU {:04X}:{:04X}", self.vendor_id, self.device_id)
        } else {
            self.description.trim().to_string()
        };
        if duplicate_name {
            format!("{base} #{}", self.ordinal + 1)
        } else {
            base
        }
    }
}

/// 在硬件适配器列表中按选择条件匹配目标卡下标；返回 `(命中的下标, 是否发生了离线回退)`。
///
/// 匹配降级顺序：
/// 1. `selector == None`：直接返回主显示卡（`fallback = false`）；
/// 2. 精确匹配 `(vendor_id, device_id, sub_sys_id, revision, description, ordinal)`；
/// 3. 次优匹配 `(vendor_id, device_id, description, ordinal)`；
/// 4. 宽松匹配 `(vendor_id, device_id, description)`；
/// 5. 目标卡已拔出/禁用：回落主显示卡并置 `fallback = true`（调用方不得覆写磁盘配置）。
pub fn match_adapter_index(
    adapters: &[HardwareAdapterDesc],
    selector: Option<&AdapterSelector>,
) -> (Option<usize>, bool) {
    if adapters.is_empty() {
        return (None, false);
    }
    let primary_idx = adapters.iter().position(|a| a.is_primary).unwrap_or(0);
    let Some(sel) = selector else {
        return (Some(primary_idx), false);
    };
    if let Some(idx) = adapters.iter().position(|a| {
        a.vendor_id == sel.vendor_id
            && a.device_id == sel.device_id
            && a.sub_sys_id == sel.sub_sys_id
            && a.revision == sel.revision
            && a.description == sel.description
            && a.ordinal == sel.ordinal
    }) {
        return (Some(idx), false);
    }
    if let Some(idx) = adapters.iter().position(|a| {
        a.vendor_id == sel.vendor_id
            && a.device_id == sel.device_id
            && a.description == sel.description
            && a.ordinal == sel.ordinal
    }) {
        return (Some(idx), false);
    }
    if let Some(idx) = adapters.iter().position(|a| {
        a.vendor_id == sel.vendor_id
            && a.device_id == sel.device_id
            && a.description == sel.description
    }) {
        return (Some(idx), false);
    }
    (Some(primary_idx), true)
}

/// DXGI 原始枚举条目（纯数据结构，用于把过滤、非零 LUID 去重、主卡判定与同型号序号计算抽离为可离线单测的纯逻辑）。
#[derive(Debug, Clone)]
pub(crate) struct RawAdapterCandidate {
    pub(crate) vendor_id: u32,
    pub(crate) device_id: u32,
    pub(crate) sub_sys_id: u32,
    pub(crate) revision: u32,
    pub(crate) luid: u64,
    pub(crate) description: String,
    pub(crate) dedicated_video_memory_bytes: u64,
    pub(crate) has_outputs: bool,
    pub(crate) dxgi_flags: u32,
    pub(crate) d3dkmt_adapter_type: Option<u32>,
}

/// 纯逻辑：过滤软件与 IddCx/无渲染能力适配器、对非零 LUID 去重（保留同型号不同 LUID 的多张物理卡）、
/// 标出主显示硬件卡并分配稳定的同型号 `ordinal`。
pub(crate) fn build_hardware_adapter_descs(
    candidates: Vec<RawAdapterCandidate>,
) -> Vec<HardwareAdapterDesc> {
    let mut deduped: Vec<RawAdapterCandidate> = Vec::with_capacity(candidates.len());
    let mut luid_to_idx: HashMap<u64, usize> = HashMap::new();
    for item in candidates {
        if !should_include_hardware_adapter(item.dxgi_flags, item.d3dkmt_adapter_type) {
            continue;
        }
        if item.luid != 0 {
            if let Some(&existing_idx) = luid_to_idx.get(&item.luid) {
                deduped[existing_idx].has_outputs |= item.has_outputs;
                continue;
            }
            luid_to_idx.insert(item.luid, deduped.len());
        }
        deduped.push(item);
    }
    if deduped.is_empty() {
        return Vec::new();
    }
    let primary_idx = deduped.iter().position(|a| a.has_outputs).unwrap_or(0);
    let mut counts: HashMap<(u32, u32, u32, u32, String), u32> = HashMap::new();
    let mut out = Vec::with_capacity(deduped.len());
    for (i, item) in deduped.into_iter().enumerate() {
        let key = (
            item.vendor_id,
            item.device_id,
            item.sub_sys_id,
            item.revision,
            item.description.clone(),
        );
        let entry = counts.entry(key).or_insert(0);
        let ordinal = *entry;
        *entry += 1;
        out.push(HardwareAdapterDesc {
            vendor_id: item.vendor_id,
            device_id: item.device_id,
            sub_sys_id: item.sub_sys_id,
            revision: item.revision,
            luid: item.luid,
            description: item.description,
            dedicated_video_memory_bytes: item.dedicated_video_memory_bytes,
            has_outputs: item.has_outputs,
            is_primary: i == primary_idx,
            ordinal,
        });
    }
    out
}

/// 纯 DXGI + D3DKMT 元数据枚举本机所有物理硬件显卡（自动跳过软件渲染器、IddCx 虚拟显示适配器与无渲染能力设备，
/// 绝不加载 UMD、不唤醒休眠独显）。
pub fn list_hardware_adapters() -> Vec<HardwareAdapterDesc> {
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return Vec::new();
    };
    let mut candidates: Vec<RawAdapterCandidate> = Vec::new();
    let mut idx = 0u32;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
        idx += 1;
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        if (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0 {
            continue;
        }
        let d3dkmt_adapter_type = query_adapter_type_bits(desc.AdapterLuid);
        if !should_include_hardware_adapter(desc.Flags, d3dkmt_adapter_type) {
            continue;
        }
        let has_outputs = unsafe { adapter.EnumOutputs(0) }.is_ok();
        let luid =
            ((desc.AdapterLuid.HighPart as u32 as u64) << 32) | (desc.AdapterLuid.LowPart as u64);
        candidates.push(RawAdapterCandidate {
            vendor_id: desc.VendorId,
            device_id: desc.DeviceId,
            sub_sys_id: desc.SubSysId,
            revision: desc.Revision,
            luid,
            description: rc_win32core::wide_to_string(&desc.Description),
            dedicated_video_memory_bytes: desc.DedicatedVideoMemory as u64,
            has_outputs,
            dxgi_flags: desc.Flags,
            d3dkmt_adapter_type,
        });
    }
    build_hardware_adapter_descs(candidates)
}

/// D3D11 设备探测结果。
#[derive(Debug, Clone)]
pub struct DeviceProbe {
    /// 设备类别（硬件 / WARP 兜底）。
    pub kind: DeviceKind,
    /// 适配器描述。
    pub adapter_description: String,
    /// 厂商 PCI ID。
    pub vendor_id: u32,
    /// 设备 PCI ID。
    pub device_id: u32,
    /// 专用显存（字节）。
    pub dedicated_video_memory_bytes: u64,
    /// 生效特性级别原始值（如 0xB000 = FL 11.0）。
    pub feature_level: u32,
}

/// 按 `LUID` 查询单张硬件适配器的完整 [`AdapterInfo`]（含真实 UMD 驱动版本，绝不触碰其它休眠卡）。
pub fn probe_adapter_info_by_luid(target_luid: u64) -> Option<AdapterInfo> {
    if target_luid == 0 {
        return probe_primary_adapter_info();
    }
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
    let mut idx = 0u32;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
        idx += 1;
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        let luid =
            ((desc.AdapterLuid.HighPart as u32 as u64) << 32) | (desc.AdapterLuid.LowPart as u64);
        if luid != target_luid {
            continue;
        }
        if !is_hardware_render_adapter(&desc) {
            continue;
        }
        return Some(adapter_info_from_dxgi(&adapter, &desc));
    }
    None
}

/// 按持久化选择器轻量解析目标硬件适配器的 [`AdapterInfo`]（仅对最终命中的单张卡查一次驱动版本）。
pub fn probe_adapter_info_for_selector(selector: Option<&AdapterSelector>) -> Option<AdapterInfo> {
    let adapters = list_hardware_adapters();
    let (idx, _) = match_adapter_index(&adapters, selector);
    let target = adapters.get(idx?)?;
    probe_adapter_info_by_luid(target.luid)
}

/// 轻量枚举主显示硬件适配器身份（纯 DXGI 枚举，绝不调用 `D3D11CreateDevice`，不加载 GPU UMD）。
///
/// 选卡规则与 `SharedDevice::find_primary_hardware_adapter` 严格一致：优先挂载显示输出的硬件卡，
/// 否则退回第一块非软件硬件卡；供 `media_caps` 在主进程构造能力缓存键时使用。
pub fn probe_primary_adapter_info() -> Option<AdapterInfo> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
    let mut chosen: Option<(IDXGIAdapter1, DXGI_ADAPTER_DESC1)> = None;
    let mut idx = 0u32;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
        idx += 1;
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        if !is_hardware_render_adapter(&desc) {
            continue;
        }
        if unsafe { adapter.EnumOutputs(0) }.is_ok() {
            chosen = Some((adapter, desc));
            break;
        }
        if chosen.is_none() {
            chosen = Some((adapter, desc));
        }
    }
    let (adapter, desc) = chosen?;
    Some(adapter_info_from_dxgi(&adapter, &desc))
}

fn adapter_info_from_dxgi(adapter: &IDXGIAdapter1, desc: &DXGI_ADAPTER_DESC1) -> AdapterInfo {
    // 仅对最终选中的单个适配器调用一次 CheckInterfaceSupport，避免在双显卡笔记本上唤醒休眠独显。
    let driver_version = unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID) }
        .ok()
        .map(|v| v as u64);
    AdapterInfo {
        vendor_id: desc.VendorId,
        device_id: desc.DeviceId,
        sub_sys_id: desc.SubSysId,
        revision: desc.Revision,
        luid: ((desc.AdapterLuid.HighPart as u32 as u64) << 32) | (desc.AdapterLuid.LowPart as u64),
        description: rc_win32core::wide_to_string(&desc.Description),
        driver_version,
        dedicated_video_memory_bytes: desc.DedicatedVideoMemory as u64,
    }
}

/// 生成任意适配器的跨重启持久指纹（不含每次开机随机生成的 LUID）。
pub fn adapter_persistent_fingerprint(adapter: &AdapterInfo) -> String {
    let drv = adapter
        .driver_version_string()
        .unwrap_or_else(|| "drv-unknown".to_string());
    format!(
        "{:04x}:{:04x}:{}:{drv}",
        adapter.vendor_id, adapter.device_id, adapter.description
    )
}

/// 生成主显示硬件适配器的跨重启持久指纹（不含每次开机随机生成的 LUID，纯 DXGI 零 UMD 加载）。
pub fn primary_adapter_persistent_fingerprint() -> Option<String> {
    let adapter = probe_primary_adapter_info()?;
    Some(adapter_persistent_fingerprint(&adapter))
}

/// 生成主显示硬件适配器的进程内隔离指纹（含 Vendor/Device/LUID 与真实 UMD 驱动版本，纯 DXGI 零 UMD 加载）。
pub fn primary_adapter_fingerprint() -> Option<String> {
    let adapter = probe_primary_adapter_info()?;
    let drv = adapter
        .driver_version_string()
        .unwrap_or_else(|| "drv-unknown".to_string());
    Some(format!(
        "{:04x}:{:04x}:{:016x}:{drv}",
        adapter.vendor_id, adapter.device_id, adapter.luid
    ))
}

/// 探测设备创建能力：优先硬件设备，失败回落 WARP；两者皆失败上抛末次错误。
pub fn probe_device() -> std::result::Result<DeviceProbe, String> {
    let attempts = [
        (DeviceKind::Hardware, D3D_DRIVER_TYPE_HARDWARE),
        (DeviceKind::Warp, D3D_DRIVER_TYPE_WARP),
    ];
    let mut last_err = String::from("未执行任何创建尝试");
    for (kind, driver_type) in attempts {
        match try_create(driver_type) {
            Ok((device, feature_level)) => return describe(kind, &device, feature_level),
            Err(err) => last_err = format!("{kind:?} 设备创建失败：{err}"),
        }
    }
    Err(last_err)
}

fn try_create(
    driver_type: D3D_DRIVER_TYPE,
) -> std::result::Result<(ID3D11Device, D3D_FEATURE_LEVEL), String> {
    let mut device = None;
    let mut context = None;
    let mut feature_level = D3D_FEATURE_LEVEL(0);
    let hr = unsafe {
        D3D11CreateDevice(
            None,
            driver_type,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            Some(&mut feature_level),
            Some(&mut context),
        )
    };
    hr.map_err(|err| format!("{err:?}"))?;
    let device = device.ok_or_else(|| "D3D11CreateDevice 未返回设备".to_string())?;
    Ok((device, feature_level))
}

fn describe(
    kind: DeviceKind,
    device: &ID3D11Device,
    feature_level: D3D_FEATURE_LEVEL,
) -> std::result::Result<DeviceProbe, String> {
    let dxgi: IDXGIDevice = device
        .cast()
        .map_err(|err| format!("设备未暴露 IDXGIDevice：{err:?}"))?;
    let adapter =
        unsafe { dxgi.GetAdapter() }.map_err(|err| format!("GetAdapter 失败：{err:?}"))?;
    let adapter: IDXGIAdapter1 = adapter
        .cast()
        .map_err(|err| format!("适配器未暴露 IDXGIAdapter1：{err:?}"))?;
    let desc = unsafe { adapter.GetDesc1() }.map_err(|err| format!("GetDesc1 失败：{err:?}"))?;
    Ok(DeviceProbe {
        kind,
        adapter_description: rc_win32core::wide_to_string(&desc.Description),
        vendor_id: desc.VendorId,
        device_id: desc.DeviceId,
        dedicated_video_memory_bytes: desc.DedicatedVideoMemory as u64,
        feature_level: feature_level.0 as u32,
    })
}

#[cfg(test)]
#[path = "probe_tests.rs"]
mod tests;
