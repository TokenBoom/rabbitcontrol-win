//! ABI 纯逻辑测试（结构尺寸/偏移断言在各 abi 文件内以 `const _` 编译期保证）。

use std::ffi::{c_void, CStr};

use crate::abi::*;

extern "system" fn dummy_symbol() {}

#[test]
fn parser_flags_pack_like_c_bitfield() {
    assert_eq!(pack_parser_flags(false, false), 0);
    assert_eq!(pack_parser_flags(true, false), 0b01);
    assert_eq!(pack_parser_flags(false, true), 0b10);
    assert_eq!(pack_parser_flags(true, true), 0b11);
}

#[test]
fn video_signal_bitfield_roundtrip() {
    for fmt in 0..8u8 {
        for full in [false, true] {
            let sig = CuvidVideoSignalDescription {
                flags: CuvidVideoSignalDescription::pack_flags(fmt, full),
                ..Default::default()
            };
            assert_eq!(sig.video_format(), fmt);
            assert_eq!(sig.full_range(), full);
            assert_eq!(sig.flags & 0xF0, 0, "保留位必须为 0");
        }
    }
    // 超出 3 位的 video_format 被截断，不污染 full_range 位。
    assert_eq!(
        CuvidVideoSignalDescription::pack_flags(0b1111, false),
        0b0111
    );
}

#[test]
fn cuvid_codec_enum_values_match_header() {
    assert_eq!(CUDA_VIDEO_CODEC_H264, 4);
    assert_eq!(CUDA_VIDEO_CODEC_HEVC, 8);
    assert_eq!(CUDA_VIDEO_CODEC_AV1, 11);
}

#[test]
fn resolve_reports_first_missing_required_symbol() {
    let err = CudaFns::resolve(|_| None).err().expect("全缺失必须失败");
    assert!(err.contains("cuInit"), "{err}");
    let err = CuvidFns::resolve(|_| None).err().expect("全缺失必须失败");
    assert!(err.contains("cuvidCreateVideoParser"), "{err}");
}

#[test]
fn resolve_rejects_null_and_allows_missing_optional() {
    // 空指针视作缺失。
    assert!(CudaFns::resolve(|_| Some(std::ptr::null())).is_err());
    // 仅缺可选符号 cuDeviceGetLuid 仍成功，且字段为 None。
    let fns = CudaFns::resolve(|sym: &'static CStr| {
        (sym != c"cuDeviceGetLuid").then_some(dummy_symbol as *const c_void)
    })
    .expect("可选符号缺失不应失败");
    assert!(fns.cu_device_get_luid.is_none());
    let with = CudaFns::resolve(|_| Some(dummy_symbol as *const c_void)).expect("全部存在");
    assert!(with.cu_device_get_luid.is_some());
}

#[test]
fn resolve_requests_every_documented_symbol() {
    let mut cuda = Vec::new();
    let _ = CudaFns::resolve(|s| {
        cuda.push(s.to_str().unwrap().to_string());
        Some(dummy_symbol as *const c_void)
    });
    for name in [
        "cuInit",
        "cuDeviceGet",
        "cuCtxCreate_v2",
        "cuCtxDestroy_v2",
        "cuCtxPushCurrent_v2",
        "cuCtxPopCurrent_v2",
        "cuD3D11GetDevice",
        "cuGraphicsD3D11RegisterResource",
        "cuGraphicsUnregisterResource",
        "cuGraphicsMapResources",
        "cuGraphicsUnmapResources",
        "cuGraphicsSubResourceGetMappedArray",
        "cuArrayGetDescriptor_v2",
        "cuMemcpy2DAsync_v2",
        "cuStreamCreate",
        "cuStreamSynchronize",
        "cuCtxSynchronize",
        "cuStreamDestroy_v2",
    ] {
        assert!(cuda.iter().any(|n| n == name), "缺少 {name}");
    }
    let mut cuvid = Vec::new();
    let _ = CuvidFns::resolve(|s| {
        cuvid.push(s.to_str().unwrap().to_string());
        Some(dummy_symbol as *const c_void)
    });
    for name in [
        "cuvidCreateVideoParser",
        "cuvidParseVideoData",
        "cuvidDestroyVideoParser",
        "cuvidCreateDecoder",
        "cuvidDecodePicture",
        "cuvidMapVideoFrame64",
        "cuvidUnmapVideoFrame64",
        "cuvidDestroyDecoder",
        "cuvidGetDecoderCaps",
        "cuvidCtxLockCreate",
        "cuvidCtxLockDestroy",
    ] {
        assert!(cuvid.iter().any(|n| n == name), "缺少 {name}");
    }
}
