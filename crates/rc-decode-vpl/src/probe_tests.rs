//! 能力探测纯逻辑测试：用合成的 `mfxImplDescription` 数据验证解析与 LUID/实现判定。

#![allow(unsafe_code)]

use std::mem::MaybeUninit;

use crate::abi_dec::*;
use crate::probe::*;

fn mem(handle: u32, w: u32, h: u32, fmts: &mut Vec<u32>) -> mfxDecMemDesc {
    mfxDecMemDesc {
        MemHandleType: handle,
        Width: mfxRange32U {
            Min: 16,
            Max: w,
            Step: 16,
        },
        Height: mfxRange32U {
            Min: 16,
            Max: h,
            Step: 16,
        },
        reserved: [0; 7],
        NumColorFormats: fmts.len() as u16,
        ColorFormats: if fmts.is_empty() {
            std::ptr::null_mut()
        } else {
            fmts.as_mut_ptr()
        },
    }
}

fn head_with(codecs: &mut Vec<mfxDecCodecDesc>) -> Box<mfxImplDescriptionHead> {
    // SAFETY: 全零对该前缀结构（整数/数组/可空指针）是合法值。
    let mut h: Box<mfxImplDescriptionHead> =
        Box::new(unsafe { MaybeUninit::zeroed().assume_init() });
    h.Version = mfx_struct_version(1, 0);
    h.Impl = MFX_IMPL_TYPE_HARDWARE;
    h.AccelerationMode = MFX_ACCEL_MODE_VIA_D3D11;
    h.Dec.Version = mfx_struct_version(1, 0);
    h.Dec.NumCodecs = codecs.len() as u16;
    h.Dec.Codecs = codecs.as_mut_ptr();
    h
}

fn codec_desc(id: u32, level: u16, profs: &mut Vec<mfxDecProfileDesc>) -> mfxDecCodecDesc {
    mfxDecCodecDesc {
        CodecID: id,
        reserved: [0; 8],
        MaxcodecLevel: level,
        NumProfiles: profs.len() as u16,
        Profiles: profs.as_mut_ptr(),
    }
}

fn prof(p: u32, mems: &mut Vec<mfxDecMemDesc>) -> mfxDecProfileDesc {
    mfxDecProfileDesc {
        Profile: p,
        reserved: [0; 7],
        NumMemTypes: mems.len() as u16,
        MemDesc: mems.as_mut_ptr(),
    }
}

#[test]
fn caps_take_max_over_d3d11_nv12_entries() {
    let mut f1 = vec![MFX_FOURCC_NV12, 0x1111];
    let mut f2 = vec![0x2222u32]; // 无 NV12：忽略
    let mut f3: Vec<u32> = vec![]; // 空列表：视为未限制
    let mut mems_a = vec![
        mem(MFX_RESOURCE_DX11_TEXTURE, 4096, 2304, &mut f1),
        mem(MFX_RESOURCE_SYSTEM_SURFACE, 16384, 16384, &mut f3), // 非 D3D11：忽略
        mem(MFX_RESOURCE_DX11_TEXTURE, 8192, 8192, &mut f2),     // 无 NV12：忽略
    ];
    let mut mems_b = vec![mem(MFX_RESOURCE_DX11_TEXTURE, 4096, 4096, &mut f3)];
    let mut profs = vec![
        prof(MFX_PROFILE_AVC_HIGH as u32, &mut mems_a),
        prof(MFX_PROFILE_AVC_MAIN as u32, &mut mems_b),
    ];
    let mut codecs = vec![codec_desc(MFX_CODEC_AVC, 52, &mut profs)];
    let head = head_with(&mut codecs);

    // SAFETY: 所有内部指针指向本函数内存活的 Vec。
    let caps = unsafe { caps_from_impl_desc(&*head, MFX_CODEC_AVC) };
    assert!(caps.supported);
    assert_eq!((caps.max_width, caps.max_height), (4096, 4096));
    assert_eq!(caps.max_level, 52);
    assert_eq!(caps.profiles, vec![100, 77]);

    // 未声明的编码 → 不支持。
    // SAFETY: 同上。
    let none = unsafe { caps_from_impl_desc(&*head, MFX_CODEC_AV1) };
    assert_eq!(none, VplCaps::default());
}

#[test]
fn caps_unsupported_when_no_d3d11_nv12_entry() {
    let mut f: Vec<u32> = vec![];
    let mut mems = vec![mem(MFX_RESOURCE_SYSTEM_SURFACE, 4096, 4096, &mut f)];
    let mut profs = vec![prof(1, &mut mems)];
    let mut codecs = vec![codec_desc(MFX_CODEC_HEVC, 183, &mut profs)];
    let head = head_with(&mut codecs);
    // SAFETY: 同上。
    let caps = unsafe { caps_from_impl_desc(&*head, MFX_CODEC_HEVC) };
    assert!(!caps.supported);
    assert_eq!(caps.max_width, 0);
    assert!(caps.profiles.is_empty());
}

#[test]
fn caps_handles_null_pointers() {
    // SAFETY: 空指针按契约返回默认值。
    assert_eq!(
        unsafe { caps_from_impl_desc(std::ptr::null(), MFX_CODEC_AVC) },
        VplCaps::default()
    );
    let mut codecs: Vec<mfxDecCodecDesc> = vec![];
    let head = head_with(&mut codecs);
    // SAFETY: `Codecs` 为空指针/0 个。
    let caps = unsafe { caps_from_impl_desc(&*head, MFX_CODEC_AVC) };
    assert!(!caps.supported);
}

fn ext_dev(luid: u64, valid: u32) -> mfxExtendedDeviceId {
    // SAFETY: 全零对该整数/数组结构合法。
    let mut d: mfxExtendedDeviceId = unsafe { MaybeUninit::zeroed().assume_init() };
    d.DeviceLUID = luid.to_le_bytes();
    d.LUIDValid = valid;
    d
}

#[test]
fn luid_matching_rules() {
    let luid = (0x1u64 << 32) | 0xABCD;
    assert!(device_matches_luid(&ext_dev(luid, 1), luid));
    assert!(
        !device_matches_luid(&ext_dev(luid, 0), luid),
        "LUIDValid=0 不可信"
    );
    assert!(!device_matches_luid(&ext_dev(luid + 1, 1), luid));
    assert!(!device_matches_luid(&ext_dev(0, 1), 0), "luid==0 恒不匹配");
    assert_eq!(luid_from_bytes(luid.to_le_bytes()), luid);
    // Windows LUID：LowPart 小端在前，HighPart 在后。
    assert_eq!(
        luid_from_bytes([0xCD, 0xAB, 0, 0, 1, 0, 0, 0]),
        (1u64 << 32) | 0xABCD
    );
}

#[test]
fn impl_must_be_hardware_d3d11_and_valid_version() {
    let mut codecs = vec![];
    let mut head = head_with(&mut codecs);
    assert!(impl_is_hw_d3d11(&head));
    head.Version = mfx_struct_version(0, 9);
    assert!(!impl_is_hw_d3d11(&head), "Impl Version.Major < 1 必须拒绝");
    head.Version = mfx_struct_version(1, 0);
    head.Impl = 1; // MFX_IMPL_TYPE_SOFTWARE
    assert!(!impl_is_hw_d3d11(&head));
    head.Impl = MFX_IMPL_TYPE_HARDWARE;
    head.AccelerationMode = 0x0200; // D3D9
    assert!(!impl_is_hw_d3d11(&head));
}

#[test]
fn caps_reject_zero_major_version_on_impl_or_dec() {
    let mut f: Vec<u32> = vec![MFX_FOURCC_NV12];
    let mut mems = vec![mem(MFX_RESOURCE_DX11_TEXTURE, 4096, 4096, &mut f)];
    let mut profs = vec![prof(1, &mut mems)];
    let mut codecs = vec![codec_desc(MFX_CODEC_HEVC, 183, &mut profs)];
    let mut head = head_with(&mut codecs);

    head.Version = mfx_struct_version(0, 1);
    // SAFETY: `head` 与内部指针有效。
    assert_eq!(
        unsafe { caps_from_impl_desc(&*head, MFX_CODEC_HEVC) },
        VplCaps::default()
    );

    head.Version = mfx_struct_version(1, 0);
    head.Dec.Version = mfx_struct_version(0, 1);
    // SAFETY: 同上。
    assert_eq!(
        unsafe { caps_from_impl_desc(&*head, MFX_CODEC_HEVC) },
        VplCaps::default()
    );

    head.Dec.Version = mfx_struct_version(1, 0);
    // SAFETY: 同上。
    assert!(unsafe { caps_from_impl_desc(&*head, MFX_CODEC_HEVC) }.supported);
}

#[test]
fn select_impl_index_prefers_codec_coverage_with_fallback() {
    assert_eq!(select_impl_index(&[]), None);
    // 第二个实现覆盖目标 codec：优先选第二个
    assert_eq!(
        select_impl_index(&[(0, false), (2, true), (3, true)]),
        Some(2)
    );
    // 均未覆盖时回退取首个 LUID 匹配的 HW 实现
    assert_eq!(select_impl_index(&[(1, false), (4, false)]), Some(1));
    // 首个即覆盖
    assert_eq!(select_impl_index(&[(0, true), (1, false)]), Some(0));
}

#[test]
fn codec_mapping() {
    use rc_encode::Codec;
    assert_eq!(codec_to_mfx(Codec::H264), MFX_CODEC_AVC);
    assert_eq!(codec_to_mfx(Codec::Hevc), MFX_CODEC_HEVC);
    assert_eq!(codec_to_mfx(Codec::Av1), MFX_CODEC_AV1);
}

#[test]
fn parse_device_id_hex_handles_intel_formats() {
    assert_eq!(parse_device_id_hex(b"4688/0\0"), Some(0x4688));
    assert_eq!(parse_device_id_hex(b"4688\0"), Some(0x4688));
    assert_eq!(parse_device_id_hex(b"0x4688/1\0"), Some(0x4688));
    assert_eq!(parse_device_id_hex(b"0000/0\0"), None);
    assert_eq!(parse_device_id_hex(b"\0"), None);
    assert_eq!(parse_device_id_hex(b"not-hex\0"), None);
}

#[test]
fn classify_adapter_match_prefers_exact_luid_rejects_other_valid_luid_and_allows_intel_fallback() {
    let target_luid = 0x0000_0000_0001_ac7f;
    let other_luid = 0x0000_0000_0002_beef;

    // 1) luid == 0 恒拒绝
    assert_eq!(
        classify_adapter_match(VENDOR_INTEL, b"4688/0\0", None, 0, 0x4688),
        AdapterMatch::Reject
    );

    // 2) LUIDValid != 0 且匹配 → ExactLuid
    let exact = ext_dev(target_luid, 1);
    assert_eq!(
        classify_adapter_match(VENDOR_INTEL, b"4688/0\0", Some(&exact), target_luid, 0x4688),
        AdapterMatch::ExactLuid
    );

    // 3) LUIDValid != 0 但指向另一张卡 → 明确 Reject（绝不因 VendorID/DeviceID 误回退）
    let mut wrong_valid = ext_dev(other_luid, 1);
    wrong_valid.VendorID = VENDOR_INTEL as u16;
    wrong_valid.DeviceID = 0x4688;
    assert_eq!(
        classify_adapter_match(
            VENDOR_INTEL,
            b"4688/0\0",
            Some(&wrong_valid),
            target_luid,
            0x4688
        ),
        AdapterMatch::Reject
    );

    // 4) LUIDValid == 0 且 Intel + DeviceID 一致 → IntelFallback
    let mut no_luid = ext_dev(0, 0);
    no_luid.VendorID = VENDOR_INTEL as u16;
    no_luid.DeviceID = 0x4688;
    assert_eq!(
        classify_adapter_match(
            VENDOR_INTEL,
            b"4688/0\0",
            Some(&no_luid),
            target_luid,
            0x4688
        ),
        AdapterMatch::IntelFallback
    );

    // 5) LUIDValid == 0 但 DeviceID 不匹配（多张 Intel 核显/独显）→ Reject
    no_luid.DeviceID = 0x56A0;
    assert_eq!(
        classify_adapter_match(
            VENDOR_INTEL,
            b"56a0/0\0",
            Some(&no_luid),
            target_luid,
            0x4688
        ),
        AdapterMatch::Reject
    );

    // 6) DEVICE_ID_EXTENDED 不可用（None）但 head 报 Intel + 匹配 DeviceID → IntelFallback
    assert_eq!(
        classify_adapter_match(VENDOR_INTEL, b"4688/0\0", None, target_luid, 0x4688),
        AdapterMatch::IntelFallback
    );

    // 7) 非 Intel 厂商 → Reject
    assert_eq!(
        classify_adapter_match(0x10DE, b"249c/0\0", None, target_luid, 0x249c),
        AdapterMatch::Reject
    );

    // 8) 双 vendor 字段冲突（head=Intel 但 ext=NVIDIA）→ Reject
    let mut conflict = ext_dev(0, 0);
    conflict.VendorID = 0x10DE;
    conflict.DeviceID = 0x4688;
    assert_eq!(
        classify_adapter_match(
            VENDOR_INTEL,
            b"4688/0\0",
            Some(&conflict),
            target_luid,
            0x4688
        ),
        AdapterMatch::Reject
    );

    // 9) 双 vendor 均为空（0 / None）→ Reject
    assert_eq!(
        classify_adapter_match(0, b"4688/0\0", None, target_luid, 0x4688),
        AdapterMatch::Reject
    );

    // 10) ext.DeviceID == 0 时回退解析 head.Dev.DeviceID，不匹配 → Reject
    let mut zero_ext_did = ext_dev(0, 0);
    zero_ext_did.VendorID = VENDOR_INTEL as u16;
    zero_ext_did.DeviceID = 0;
    assert_eq!(
        classify_adapter_match(
            VENDOR_INTEL,
            b"56a0/0\0",
            Some(&zero_ext_did),
            target_luid,
            0x4688
        ),
        AdapterMatch::Reject
    );

    // 11) adapter_device_id == 0（旧单参 LUID 入口）禁止进入 IntelFallback → Reject（仍允许 ExactLuid）
    assert_eq!(
        classify_adapter_match(VENDOR_INTEL, b"4688/0\0", None, target_luid, 0),
        AdapterMatch::Reject
    );
    assert_eq!(
        classify_adapter_match(VENDOR_INTEL, b"4688/0\0", Some(&exact), target_luid, 0),
        AdapterMatch::ExactLuid
    );
}
