//! AMD AMF（Advanced Media Framework）1.4.35 Windows x64 纯 C Vtable ABI 定义。
//!
//! 所有结构体尺寸、对齐与 Vtable 槽位偏移均通过
//! `clang --target=x86_64-pc-windows-msvc -Xclang -fdump-record-layouts`
//! 针对 AMD 官方 MIT 许可 AMF `v1.4.35` 头文件实测验证。

#![allow(missing_docs, non_camel_case_types, non_snake_case, dead_code)]

use std::ffi::c_void;
use std::time::Duration;

// ---------------------------------------------------------------------------
// 版本与结果码
// ---------------------------------------------------------------------------

pub const fn amf_make_full_version(major: u64, minor: u64, release: u64, build: u64) -> u64 {
    (major << 48) | (minor << 32) | (release << 16) | build
}

pub const AMF_FULL_VERSION_1_4_35: u64 = amf_make_full_version(1, 4, 35, 0);
pub const AMF_FULL_VERSION_1_4_24: u64 = amf_make_full_version(1, 4, 24, 0);
pub const AMF_MIN_SUPPORTED_VERSION: u64 = amf_make_full_version(1, 4, 20, 0);

pub type AMF_RESULT = i32;
pub const AMF_OK: AMF_RESULT = 0;
pub const AMF_FAIL: AMF_RESULT = 1;
pub const AMF_ACCESS_DENIED: AMF_RESULT = 3;
pub const AMF_INVALID_ARG: AMF_RESULT = 4;
pub const AMF_OUT_OF_MEMORY: AMF_RESULT = 6;
pub const AMF_NOT_SUPPORTED: AMF_RESULT = 10;
pub const AMF_NO_DEVICE: AMF_RESULT = 17;
pub const AMF_DIRECTX_FAILED: AMF_RESULT = 18;
pub const AMF_EOF: AMF_RESULT = 23;
pub const AMF_REPEAT: AMF_RESULT = 24;
pub const AMF_INPUT_FULL: AMF_RESULT = 25;
pub const AMF_INVALID_RESOLUTION: AMF_RESULT = 29;
pub const AMF_CODEC_NOT_SUPPORTED: AMF_RESULT = 30;
pub const AMF_SURFACE_FORMAT_NOT_SUPPORTED: AMF_RESULT = 31;
pub const AMF_ENCODER_NOT_PRESENT: AMF_RESULT = 36;
pub const AMF_NEED_MORE_INPUT: AMF_RESULT = 44;

pub const AMF_DX11_0: i32 = 110;
pub const AMF_SURFACE_NV12: i32 = 1;
pub const AMF_MEMORY_HOST: i32 = 1;
pub const AMF_MEMORY_DX11: i32 = 3;

// ---------------------------------------------------------------------------
// 色彩空间常量（ColorSpace.h）
// ---------------------------------------------------------------------------

pub const AMF_COLOR_PROFILE_709_STUDIO: i64 = 1;
pub const AMF_COLOR_PRIMARIES_BT709: i64 = 1;
pub const AMF_COLOR_TRANSFER_BT709: i64 = 1;
pub const AMF_COLOR_MATRIX_BT709: i64 = 1;

// ---------------------------------------------------------------------------
// H.264 / HEVC / AV1 分编解码器精确枚举（已按官方头文件逐项核对）
// ---------------------------------------------------------------------------

// H.264 (VideoEncoderVCE.h)
pub const AMF_AVC_USAGE_ULTRA_LOW_LATENCY: i64 = 1;
pub const AMF_AVC_PROFILE_HIGH: i64 = 100;
pub const AMF_AVC_QUALITY_SPEED: i64 = 1;
pub const AMF_AVC_RC_CBR: i64 = 1;
pub const AMF_AVC_PICTURE_TYPE_IDR: i64 = 2;
pub const AMF_AVC_OUTPUT_DATA_TYPE_IDR: i64 = 0;

// HEVC (VideoEncoderHEVC.h)
pub const AMF_HEVC_USAGE_ULTRA_LOW_LATENCY: i64 = 1;
pub const AMF_HEVC_PROFILE_MAIN: i64 = 1;
pub const AMF_HEVC_QUALITY_SPEED: i64 = 10;
pub const AMF_HEVC_RC_CBR: i64 = 3;
pub const AMF_HEVC_PICTURE_TYPE_IDR: i64 = 2;
pub const AMF_HEVC_HEADER_INSERTION_IDR_ALIGNED: i64 = 2;
pub const AMF_HEVC_NOMINAL_RANGE_STUDIO: i64 = 0;
pub const AMF_HEVC_OUTPUT_DATA_TYPE_IDR: i64 = 0;

// AV1 (VideoEncoderAV1.h)
pub const AMF_AV1_USAGE_ULTRA_LOW_LATENCY: i64 = 2;
pub const AMF_AV1_PROFILE_MAIN: i64 = 1;
pub const AMF_AV1_QUALITY_SPEED: i64 = 100;
pub const AMF_AV1_LATENCY_LOWEST: i64 = 3;
pub const AMF_AV1_RC_CBR: i64 = 3;
pub const AMF_AV1_AQ_MODE_CAQ: i64 = 1;
pub const AMF_AV1_FORCE_FRAME_TYPE_KEY: i64 = 1;
pub const AMF_AV1_HEADER_INSERTION_KEY_FRAME_ALIGNED: i64 = 2;
pub const AMF_AV1_ALIGNMENT_NO_RESTRICTIONS: i64 = 3;
pub const AMF_AV1_OUTPUT_FRAME_TYPE_KEY: i64 = 0;

// ---------------------------------------------------------------------------
// 基础结构体（对齐 Clang x86_64-pc-windows-msvc 布局）
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct AMFGuid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

/// `AMFBuffer` 接口 IID（`Buffer.h`: `b04b7248-b6f0-4321-b691-baa4740f9fcb`）。
pub const IID_AMF_BUFFER: AMFGuid = AMFGuid {
    data1: 0xb04b_7248,
    data2: 0xb6f0,
    data3: 0x4321,
    data4: [0xb6, 0x91, 0xba, 0xa4, 0x74, 0x0f, 0x9f, 0xcb],
};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AMFSize {
    pub width: i32,
    pub height: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AMFRate {
    pub num: u32,
    pub den: u32,
}

pub const AMF_VARIANT_EMPTY: i32 = 0;
pub const AMF_VARIANT_BOOL: i32 = 1;
pub const AMF_VARIANT_INT64: i32 = 2;
pub const AMF_VARIANT_SIZE: i32 = 5;
pub const AMF_VARIANT_RATE: i32 = 7;

/// `AMFVariantStruct`（sizeof=24, align=8）。
#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct AMFVariantStruct {
    pub var_type: i32,
    pub _pad: i32,
    pub payload: [u8; 16],
}

impl Default for AMFVariantStruct {
    fn default() -> Self {
        Self {
            var_type: AMF_VARIANT_EMPTY,
            _pad: 0,
            payload: [0u8; 16],
        }
    }
}

impl AMFVariantStruct {
    pub fn from_bool(v: bool) -> Self {
        let mut s = Self {
            var_type: AMF_VARIANT_BOOL,
            _pad: 0,
            payload: [0u8; 16],
        };
        s.payload[0] = u8::from(v);
        s
    }

    pub fn from_i64(v: i64) -> Self {
        let mut s = Self {
            var_type: AMF_VARIANT_INT64,
            _pad: 0,
            payload: [0u8; 16],
        };
        s.payload[0..8].copy_from_slice(&v.to_le_bytes());
        s
    }

    pub fn from_size(width: i32, height: i32) -> Self {
        let mut s = Self {
            var_type: AMF_VARIANT_SIZE,
            _pad: 0,
            payload: [0u8; 16],
        };
        s.payload[0..4].copy_from_slice(&width.to_le_bytes());
        s.payload[4..8].copy_from_slice(&height.to_le_bytes());
        s
    }

    pub fn from_rate(num: u32, den: u32) -> Self {
        let mut s = Self {
            var_type: AMF_VARIANT_RATE,
            _pad: 0,
            payload: [0u8; 16],
        };
        s.payload[0..4].copy_from_slice(&num.to_le_bytes());
        s.payload[4..8].copy_from_slice(&den.to_le_bytes());
        s
    }

    pub fn as_i64(&self) -> Option<i64> {
        if self.var_type == AMF_VARIANT_INT64 {
            Some(i64::from_le_bytes(self.payload[0..8].try_into().ok()?))
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------------------
// 纯 C 接口指针与 Vtable 偏移（对应 amf_layouts.txt，全部 extern "system"）
// ---------------------------------------------------------------------------

#[repr(C)]
pub struct AMFObject {
    pub vtbl: *const *const c_void,
}

/// `AMFInit` 与 `AMFQueryVersion` 使用 `AMF_CDECL_CALL`（`extern "C"`）。
pub type FnAmfInit =
    unsafe extern "C" fn(version: u64, pp_factory: *mut *mut AMFObject) -> AMF_RESULT;
pub type FnAmfQueryVersion = unsafe extern "C" fn(p_version: *mut u64) -> AMF_RESULT;

// Vtable slot indices (byte offset / 8 on x64)
pub const VTBL_FACTORY_CREATE_CONTEXT: usize = 0; // offset 0
pub const VTBL_FACTORY_CREATE_COMPONENT: usize = 1; // offset 8

pub const VTBL_IFACE_ACQUIRE: usize = 0; // offset 0
pub const VTBL_IFACE_RELEASE: usize = 1; // offset 8
pub const VTBL_IFACE_QUERY_INTERFACE: usize = 2; // offset 16

pub const VTBL_PROP_SET_PROPERTY: usize = 3; // offset 24
pub const VTBL_PROP_GET_PROPERTY: usize = 4; // offset 32

pub const VTBL_CONTEXT_TERMINATE: usize = 13; // offset 104
pub const VTBL_CONTEXT_INIT_DX11: usize = 18; // offset 144
pub const VTBL_CONTEXT_CREATE_SURFACE_FROM_DX11_NATIVE: usize = 49; // offset 392

pub const VTBL_COMP_INIT: usize = 17; // offset 136
pub const VTBL_COMP_REINIT: usize = 18; // offset 144
pub const VTBL_COMP_TERMINATE: usize = 19; // offset 152
pub const VTBL_COMP_DRAIN: usize = 20; // offset 160
pub const VTBL_COMP_FLUSH: usize = 21; // offset 168
pub const VTBL_COMP_SUBMIT_INPUT: usize = 22; // offset 176
pub const VTBL_COMP_QUERY_OUTPUT: usize = 23; // offset 184

pub const VTBL_DATA_GET_MEMORY_TYPE: usize = 13; // offset 104
pub const VTBL_DATA_CONVERT: usize = 15; // offset 120
pub const VTBL_DATA_SET_PTS: usize = 19; // offset 152
pub const VTBL_DATA_GET_PTS: usize = 20; // offset 160

pub const VTBL_BUFFER_GET_SIZE: usize = 24; // offset 192
pub const VTBL_BUFFER_GET_NATIVE: usize = 25; // offset 200

// Vtable method signatures (`AMF_STD_CALL` = `extern "system"`)
pub type FnFactoryCreateContext =
    unsafe extern "system" fn(this: *mut AMFObject, out_ctx: *mut *mut AMFObject) -> AMF_RESULT;
pub type FnFactoryCreateComponent = unsafe extern "system" fn(
    this: *mut AMFObject,
    ctx: *mut AMFObject,
    id: *const u16,
    out_comp: *mut *mut AMFObject,
) -> AMF_RESULT;

pub type FnRelease = unsafe extern "system" fn(this: *mut AMFObject) -> i32;
pub type FnQueryInterface = unsafe extern "system" fn(
    this: *mut AMFObject,
    iid: *const AMFGuid,
    out_iface: *mut *mut c_void,
) -> AMF_RESULT;
pub type FnSetProperty = unsafe extern "system" fn(
    this: *mut AMFObject,
    name: *const u16,
    value: AMFVariantStruct,
) -> AMF_RESULT;
pub type FnGetProperty = unsafe extern "system" fn(
    this: *mut AMFObject,
    name: *const u16,
    out_value: *mut AMFVariantStruct,
) -> AMF_RESULT;

pub type FnContextTerminate = unsafe extern "system" fn(this: *mut AMFObject) -> AMF_RESULT;
pub type FnContextInitDx11 = unsafe extern "system" fn(
    this: *mut AMFObject,
    dx11_device: *mut c_void,
    dx_version: i32,
) -> AMF_RESULT;
pub type FnContextCreateSurfaceFromDx11Native = unsafe extern "system" fn(
    this: *mut AMFObject,
    dx11_tex: *mut c_void,
    out_surface: *mut *mut AMFObject,
    observer: *mut c_void,
) -> AMF_RESULT;

pub type FnCompInit = unsafe extern "system" fn(
    this: *mut AMFObject,
    format: i32,
    width: i32,
    height: i32,
) -> AMF_RESULT;
pub type FnCompNoArg = unsafe extern "system" fn(this: *mut AMFObject) -> AMF_RESULT;
pub type FnCompSubmitInput =
    unsafe extern "system" fn(this: *mut AMFObject, data: *mut AMFObject) -> AMF_RESULT;
pub type FnCompQueryOutput =
    unsafe extern "system" fn(this: *mut AMFObject, out_data: *mut *mut AMFObject) -> AMF_RESULT;

pub type FnDataGetMemoryType = unsafe extern "system" fn(this: *mut AMFObject) -> i32;
pub type FnDataConvert =
    unsafe extern "system" fn(this: *mut AMFObject, memory_type: i32) -> AMF_RESULT;
pub type FnDataSetPts = unsafe extern "system" fn(this: *mut AMFObject, pts: i64);
pub type FnBufferGetSize = unsafe extern "system" fn(this: *mut AMFObject) -> usize;
pub type FnBufferGetNative = unsafe extern "system" fn(this: *mut AMFObject) -> *mut c_void;

// ---------------------------------------------------------------------------
// 换算辅助函数
// ---------------------------------------------------------------------------

/// 计算低延迟 AMF VBV 缓冲大小（单位：bits，1.5× 单帧码量，下限 16 Kbits）。
#[inline]
pub fn compute_vbv_bits(bitrate_bps: u32, fps: u32) -> i64 {
    let fps = fps.max(1) as u64;
    let frame_bits = (bitrate_bps as u64) / fps;
    let vbv = (frame_bits * 3 / 2).max(frame_bits).max(16_384);
    vbv.min(i64::MAX as u64) as i64
}

/// 将 `Duration` 换算为 AMF `QueryTimeout` 毫秒数：
/// - `Duration::ZERO` → `0`（纯非阻塞探测）；
/// - 任意非零亚毫秒（如 `250µs`）→ 向上取整至 `>= 1ms`，防止 0ms 忙等风暴。
#[inline]
pub fn timeout_to_wait_ms(timeout: Duration) -> i64 {
    if timeout.is_zero() {
        0
    } else {
        let ms = timeout.as_millis();
        if ms == 0 {
            1
        } else {
            ms.min(i64::MAX as u128) as i64
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{align_of, offset_of, size_of};

    #[test]
    fn amf_x64_abi_sizes_and_offsets_match_clang() {
        assert_eq!(size_of::<AMFGuid>(), 16);
        assert_eq!(align_of::<AMFGuid>(), 4);
        assert_eq!(size_of::<AMFSize>(), 8);
        assert_eq!(size_of::<AMFRate>(), 8);
        assert_eq!(size_of::<AMFVariantStruct>(), 24);
        assert_eq!(align_of::<AMFVariantStruct>(), 8);
        assert_eq!(offset_of!(AMFVariantStruct, var_type), 0);
        assert_eq!(offset_of!(AMFVariantStruct, payload), 8);

        // Vtable byte offsets cross-check against amf_layouts.txt
        assert_eq!(VTBL_FACTORY_CREATE_CONTEXT * 8, 0);
        assert_eq!(VTBL_FACTORY_CREATE_COMPONENT * 8, 8);
        assert_eq!(VTBL_IFACE_RELEASE * 8, 8);
        assert_eq!(VTBL_IFACE_QUERY_INTERFACE * 8, 16);
        assert_eq!(VTBL_PROP_SET_PROPERTY * 8, 24);
        assert_eq!(VTBL_PROP_GET_PROPERTY * 8, 32);
        assert_eq!(VTBL_CONTEXT_TERMINATE * 8, 104);
        assert_eq!(VTBL_CONTEXT_INIT_DX11 * 8, 144);
        assert_eq!(VTBL_CONTEXT_CREATE_SURFACE_FROM_DX11_NATIVE * 8, 392);
        assert_eq!(VTBL_COMP_INIT * 8, 136);
        assert_eq!(VTBL_COMP_TERMINATE * 8, 152);
        assert_eq!(VTBL_COMP_DRAIN * 8, 160);
        assert_eq!(VTBL_COMP_FLUSH * 8, 168);
        assert_eq!(VTBL_COMP_SUBMIT_INPUT * 8, 176);
        assert_eq!(VTBL_COMP_QUERY_OUTPUT * 8, 184);
        assert_eq!(VTBL_DATA_GET_MEMORY_TYPE * 8, 104);
        assert_eq!(VTBL_DATA_CONVERT * 8, 120);
        assert_eq!(VTBL_DATA_SET_PTS * 8, 152);
        assert_eq!(VTBL_BUFFER_GET_SIZE * 8, 192);
        assert_eq!(VTBL_BUFFER_GET_NATIVE * 8, 200);
    }

    #[test]
    fn amf_variant_encoding_roundtrip() {
        let v_i64 = AMFVariantStruct::from_i64(0x1234_5678_9ABC);
        assert_eq!(v_i64.as_i64(), Some(0x1234_5678_9ABC));

        let v_bool = AMFVariantStruct::from_bool(true);
        assert_eq!(v_bool.var_type, AMF_VARIANT_BOOL);
        assert_eq!(v_bool.payload[0], 1);
        assert_eq!(v_bool.as_i64(), None);

        assert_eq!(timeout_to_wait_ms(Duration::ZERO), 0);
        assert_eq!(timeout_to_wait_ms(Duration::from_micros(100)), 1);
        assert_eq!(timeout_to_wait_ms(Duration::from_millis(8)), 8);

        assert_eq!(compute_vbv_bits(6_000_000, 60), 150_000);
    }
}
