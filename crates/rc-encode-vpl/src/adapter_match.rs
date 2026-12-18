//! Intel oneVPL 实现与 DXGI 适配器 LUID 精确匹配逻辑（100% 纯安全 Rust，供编解码双端共用）。
//!
//! Intel oneVPL 2.x dispatcher 的 `MFXSetConfigFilterProperty` 并不支持按 `DeviceLUID` 属性名过滤；
//! 本模块实现标准 `MFXEnumImplementations(IMPLDESCSTRUCTURE / DEVICE_ID_EXTENDED)` 枚举结果的纯逻辑判定：
//! - 优先精确匹配 `LUIDValid != 0 && DeviceLUID == adapter_luid`（[`AdapterMatch::ExactLuid`]）；
//! - 驱动明确返回另一张卡的有效 LUID 时立刻拒绝（[`AdapterMatch::Reject`]），绝不跨卡误连；
//! - 仅在旧驱动缺失有效 LUID 元数据且调用方提供了非零 PCI `adapter_device_id` 时，允许严格校验
//!   Intel VendorID (`0x8086`) 与兼容 PCI Device ID 后走 [`AdapterMatch::IntelFallback`]
//!   （上层仍会通过 `MFXVideoCORE_SetHandle(D3D11)` 强绑目标设备）。

use crate::abi::{
    mfxExtendedDeviceId, mfxImplDescriptionPrefix, struct_version_major, MFX_ACCEL_MODE_VIA_D3D11,
    MFX_IMPL_TYPE_HARDWARE,
};

/// Intel PCI Vendor ID（oneVPL 硬件实现校验与回退匹配用）。
pub const VENDOR_INTEL: u32 = 0x8086;

/// `mfxExtendedDeviceId::DeviceLUID`（Windows `LUID` 小端：`LowPart` + `HighPart`）打包为与
/// `rc_d3d11::AdapterInfo::luid` 同口径的 `(HighPart << 32) | LowPart`。
pub const fn luid_from_bytes(bytes: [u8; 8]) -> u64 {
    u64::from_le_bytes(bytes)
}

/// 解析 `mfxDeviceDescription::DeviceID`（如 `"4688/0"`、`"4688"`、`"0x4688"`）中的十六进制 PCI Device ID。
pub fn parse_device_id_hex(raw: &[u8]) -> Option<u32> {
    let nul = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    let text = std::str::from_utf8(&raw[..nul]).ok()?.trim();
    let head = text.split('/').next()?.trim();
    let hex = head
        .strip_prefix("0x")
        .or_else(|| head.strip_prefix("0X"))
        .unwrap_or(head);
    if hex.is_empty() {
        return None;
    }
    u32::from_str_radix(hex, 16).ok().filter(|&v| v != 0)
}

/// 适配器匹配结果分级：
/// - `ExactLuid`：驱动返回 `LUIDValid != 0` 且 `DeviceLUID` 与目标 `adapter_luid` 逐字节一致（最高优先级）；
/// - `IntelFallback`：驱动未提供有效 LUID（`DEVICE_ID_EXTENDED` 缺失或 `LUIDValid == 0`），
///   但确认为 Intel 硬件实现（`VendorID == 0x8086`）且 PCI Device ID 兼容；
/// - `Reject`：`adapter_luid == 0`、非 Intel 实现、Device ID 不匹配，或驱动明确给出了**另一个**有效 LUID。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdapterMatch {
    /// 精确匹配目标适配器 LUID。
    ExactLuid,
    /// 驱动缺失有效 LUID 元数据时的 Intel 硬件实现回退（上层仍会经 `MFXVideoCORE_SetHandle` 强绑目标 D3D11 设备）。
    IntelFallback,
    /// 明确拒绝（LUID 指向他卡 / 非 Intel / Device ID 不匹配 / `adapter_luid == 0`）。
    Reject,
}

/// 设备描述是否属于目标 LUID：必须 `LUIDValid != 0` 且 LUID 逐字节一致（`luid == 0` 恒不匹配）。
pub fn device_matches_luid(dev: &mfxExtendedDeviceId, luid: u64) -> bool {
    luid != 0 && dev.LUIDValid != 0 && luid_from_bytes(dev.DeviceLUID) == luid
}

/// 综合评估一条硬件 D3D11 oneVPL 实现是否匹配目标适配器 `(adapter_luid, adapter_device_id)`。
///
/// 纪律：
/// - `adapter_luid == 0` 恒返回 [`AdapterMatch::Reject`]；
/// - 若 `ext` 返回了 `LUIDValid != 0`：与目标 LUID 一致则 [`AdapterMatch::ExactLuid`]，否则立即 [`AdapterMatch::Reject`]
///   （绝不误落到另一张有效 LUID 的显卡）；
/// - 仅当 `ext` 不可用或 `LUIDValid == 0`、且调用方提供了非零 `adapter_device_id` 时，
///   才对严格 Intel 硬件实现（任一非零 vendor 均为 `0x8086` 且至少一方声明 `0x8086`）允许 [`AdapterMatch::IntelFallback`]：
///   若实现报告了非零 PCI Device ID，则必须与 `adapter_device_id` 一致。
pub fn classify_adapter_match(
    head_vendor_id: u32,
    head_device_id_str: &[u8],
    ext: Option<&mfxExtendedDeviceId>,
    adapter_luid: u64,
    adapter_device_id: u32,
) -> AdapterMatch {
    if adapter_luid == 0 {
        return AdapterMatch::Reject;
    }
    if let Some(dev) = ext {
        if dev.LUIDValid != 0 {
            return if luid_from_bytes(dev.DeviceLUID) == adapter_luid {
                AdapterMatch::ExactLuid
            } else {
                AdapterMatch::Reject
            };
        }
    }
    // 未知目标 PCI Device ID（旧 `(luid)` 单参入口）时禁止回退，避免混合显卡上把非 Intel 或不存在的 LUID 误配到 Intel 实现。
    if adapter_device_id == 0 {
        return AdapterMatch::Reject;
    }
    let head_vendor = (head_vendor_id != 0).then_some(head_vendor_id);
    let ext_vendor = ext.map(|d| u32::from(d.VendorID)).filter(|&v| v != 0);
    if head_vendor.is_some_and(|v| v != VENDOR_INTEL)
        || ext_vendor.is_some_and(|v| v != VENDOR_INTEL)
        || (head_vendor != Some(VENDOR_INTEL) && ext_vendor != Some(VENDOR_INTEL))
    {
        return AdapterMatch::Reject;
    }
    let reported_did = ext
        .map(|d| u32::from(d.DeviceID))
        .filter(|&v| v != 0)
        .or_else(|| parse_device_id_hex(head_device_id_str));
    if let Some(did) = reported_did {
        if did != adapter_device_id {
            return AdapterMatch::Reject;
        }
    }
    AdapterMatch::IntelFallback
}

/// 实现描述前缀是否为硬件 + D3D11 加速（拒绝软件实现、其它加速模式及主版本号 < 1 的未知描述）。
pub fn impl_prefix_is_hw_d3d11(desc: &mfxImplDescriptionPrefix) -> bool {
    struct_version_major(desc.Version) >= 1
        && desc.Impl == MFX_IMPL_TYPE_HARDWARE
        && desc.AccelerationMode == MFX_ACCEL_MODE_VIA_D3D11
}

/// 在同一 LUID 下的多个 HW D3D11 实现候选中择优：
/// 每项为 `(impl_index, covers_preferred_codec)`；优先取首个覆盖目标 codec 的实现，
/// 若均未覆盖则回退取首个匹配项。
pub fn select_impl_index(candidates: &[(u32, bool)]) -> Option<u32> {
    candidates
        .iter()
        .find(|(_, covers)| *covers)
        .or_else(|| candidates.first())
        .map(|(idx, _)| *idx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::{
        mfxDeviceDescription, mfxVersion, mfx_struct_version, MFX_IMPL_NAME_LEN, MFX_STRFIELD_LEN,
    };

    fn make_ext(vendor: u16, device: u16, luid: u64, luid_valid: u32) -> mfxExtendedDeviceId {
        mfxExtendedDeviceId {
            Version: mfx_struct_version(1, 0),
            VendorID: vendor,
            DeviceID: device,
            PCIDomain: 0,
            PCIBus: 0,
            PCIDevice: 2,
            PCIFunction: 0,
            DeviceLUID: luid.to_le_bytes(),
            LUIDDeviceNodeMask: 1,
            LUIDValid: luid_valid,
            DRMRenderNodeNum: 0,
            DRMPrimaryNodeNum: 0,
            RevisionID: 0,
            reserved1: [0; 18],
            DeviceName: [0; MFX_STRFIELD_LEN],
        }
    }

    fn make_prefix(version: u16, impl_type: u32, accel: u32) -> mfxImplDescriptionPrefix {
        mfxImplDescriptionPrefix {
            Version: version,
            Impl: impl_type,
            AccelerationMode: accel,
            ApiVersion: mfxVersion {
                Minor: 13,
                Major: 2,
            },
            ImplName: [0; MFX_IMPL_NAME_LEN],
            License: [0; MFX_STRFIELD_LEN],
            Keywords: [0; MFX_STRFIELD_LEN],
            VendorID: VENDOR_INTEL,
            VendorImplID: 0,
            Dev: mfxDeviceDescription {
                Version: mfx_struct_version(1, 0),
                reserved: [0; 6],
                MediaAdapterType: 0,
                DeviceID: [0; MFX_STRFIELD_LEN],
                NumSubDevices: 0,
                SubDevices: std::ptr::null_mut(),
            },
        }
    }

    #[test]
    fn parse_device_id_hex_handles_common_vpl_formats() {
        assert_eq!(parse_device_id_hex(b"4688/0\0"), Some(0x4688));
        assert_eq!(parse_device_id_hex(b"0x56a0\0"), Some(0x56a0));
        assert_eq!(parse_device_id_hex(b"0X7D55/1"), Some(0x7d55));
        assert_eq!(parse_device_id_hex(b"0000/0\0"), None);
        assert_eq!(parse_device_id_hex(b"\0"), None);
        assert_eq!(parse_device_id_hex(b"not-hex"), None);
    }

    #[test]
    fn classify_adapter_match_prefers_exact_luid_and_rejects_cross_card() {
        let target_luid = 0x0000_0001_0002_3456u64;
        let other_luid = 0x0000_0001_0009_9999u64;

        // 1) Exact LUID match
        let ext_ok = make_ext(0x8086, 0x4688, target_luid, 1);
        assert_eq!(
            classify_adapter_match(0x8086, b"4688/0", Some(&ext_ok), target_luid, 0x4688),
            AdapterMatch::ExactLuid
        );
        assert!(device_matches_luid(&ext_ok, target_luid));
        assert!(!device_matches_luid(&ext_ok, 0));

        // 2) Different valid LUID -> Reject even if same Intel vendor & device ID!
        let ext_other = make_ext(0x8086, 0x4688, other_luid, 1);
        assert_eq!(
            classify_adapter_match(0x8086, b"4688/0", Some(&ext_other), target_luid, 0x4688),
            AdapterMatch::Reject
        );

        // 3) LUIDValid == 0 + matching Intel device ID -> IntelFallback
        let ext_no_luid = make_ext(0x8086, 0x4688, 0, 0);
        assert_eq!(
            classify_adapter_match(0x8086, b"4688/0", Some(&ext_no_luid), target_luid, 0x4688),
            AdapterMatch::IntelFallback
        );
        // Missing ext + matching head DeviceID -> IntelFallback
        assert_eq!(
            classify_adapter_match(0x8086, b"4688/0", None, target_luid, 0x4688),
            AdapterMatch::IntelFallback
        );

        // 4) Missing LUID + mismatched DeviceID -> Reject
        assert_eq!(
            classify_adapter_match(0x8086, b"56a0/0", Some(&ext_no_luid), target_luid, 0x56a0),
            AdapterMatch::Reject
        );
        // Missing LUID + unknown adapter_device_id (0) -> Reject
        assert_eq!(
            classify_adapter_match(0x8086, b"4688/0", None, target_luid, 0),
            AdapterMatch::Reject
        );
        // Zero target LUID -> Reject
        assert_eq!(
            classify_adapter_match(0x8086, b"4688/0", Some(&ext_ok), 0, 0x4688),
            AdapterMatch::Reject
        );
        // Non-Intel vendor -> Reject
        assert_eq!(
            classify_adapter_match(0x10de, b"2684/0", None, target_luid, 0x2684),
            AdapterMatch::Reject
        );
    }

    #[test]
    fn impl_prefix_is_hw_d3d11_rejects_sw_and_invalid_versions() {
        let ok = make_prefix(
            mfx_struct_version(1, 2),
            MFX_IMPL_TYPE_HARDWARE,
            MFX_ACCEL_MODE_VIA_D3D11,
        );
        assert!(impl_prefix_is_hw_d3d11(&ok));

        let bad_ver = make_prefix(
            mfx_struct_version(0, 9),
            MFX_IMPL_TYPE_HARDWARE,
            MFX_ACCEL_MODE_VIA_D3D11,
        );
        assert!(!impl_prefix_is_hw_d3d11(&bad_ver));

        let sw = make_prefix(
            mfx_struct_version(1, 0),
            1, // MFX_IMPL_TYPE_SOFTWARE
            MFX_ACCEL_MODE_VIA_D3D11,
        );
        assert!(!impl_prefix_is_hw_d3d11(&sw));

        let d3d9 = make_prefix(mfx_struct_version(1, 0), MFX_IMPL_TYPE_HARDWARE, 0x0200);
        assert!(!impl_prefix_is_hw_d3d11(&d3d9));
    }
}
