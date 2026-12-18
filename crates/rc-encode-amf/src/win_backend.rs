//! Windows 原生 AMD AMF 零拷贝 D3D11 硬件编码后端。
//!
//! - 动态加载系统目录 `amfrt64.dll`（`LOAD_LIBRARY_SEARCH_SYSTEM32`），零第三方 DLL 打包；
//! - 全量通过纯 C Vtable 调用 `AMFFactory` / `AMFContext` / `AMFComponent` / `AMFSurface` / `AMFBuffer`；
//! - 零拷贝输入：`AMFContext::CreateSurfaceFromDX11Native` 直接封装采集侧 `ID3D11Texture2D(NV12)`；
//! - 内核阻塞等待：在 `Init()` 之前即设置 `QueryTimeout` / `HevcQueryTimeout` / `Av1QueryTimeout`
//!   （兼容静态只读的 `Av1QueryTimeout`），并用 `Instant` 真实截止循环兜底，彻底杜绝 0ms 忙等风暴与提前超时；
//! - 完整对齐 macOS `rc-decode-vt` 契约：分编解码器 ULL/CBR/Preset、零 B 帧、单 Slice、关闭 Filler/AUD、
//!   显式 BT.709 有限范围、H.264 每 IDR 同时注入 `InsertSPS + InsertPPS` + 周期 `HeaderInsertionSpacing`、
//!   HEVC `HevcInsertHeader` + `IDR_ALIGNED`、AV1 `Av1ForceInsertSequenceHeader` + `AlignmentMode = NO_RESTRICTIONS`。

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rc_capture::{CapturedFrame, FrameTexture};
use rc_d3d11::{InFlightTextureGuard, SharedDevice, VENDOR_AMD};
use rc_encode::{Codec, EncodedFrame, Encoder, EncoderCaps, EncoderConfig};
use rc_types::{Resolution, Result, Timestamp};
use windows::core::{Interface, PCSTR, PCWSTR};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::Graphics::Direct3D11::{ID3D11Texture2D, D3D11_TEXTURE2D_DESC};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};

use crate::abi::*;
use crate::engine::{
    AmfEngine, AmfErr, AmfOps, AmfProbeInfo, AmfQueryOutcome, MANUAL_QP_CLAMP_MAX_BPS,
};

/// AV1 静态 `Av1QueryTimeout` 初始值（ms）：保持 1ms 以免 `recv_encoded(Duration::ZERO)` 拖慢 2-deep 重叠提交，
/// 非零超时则由 `query_output` 内的 `Instant` 截止循环按实际超时预算等待。
const AV1_STATIC_QUERY_TIMEOUT_MS: i64 = 1;
/// H.264 / HEVC 初始 `QueryTimeout`（ms，运行期可按需动态调整）。
const DEFAULT_QUERY_TIMEOUT_MS: i64 = 10;

// ---------------------------------------------------------------------------
// 宽字符辅助与 Vtable 调用包装
// ---------------------------------------------------------------------------

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn vtbl_fn<T: Copy>(obj: *mut AMFObject, slot: usize) -> T {
    let fptr = *((*obj).vtbl.add(slot));
    std::mem::transmute_copy(&fptr)
}

unsafe fn amf_release(obj: *mut AMFObject) {
    if !obj.is_null() {
        let f: FnRelease = vtbl_fn(obj, VTBL_IFACE_RELEASE);
        let _ = f(obj);
    }
}

unsafe fn amf_set_prop(obj: *mut AMFObject, name: &str, val: AMFVariantStruct) -> AMF_RESULT {
    let w = wide_z(name);
    let f: FnSetProperty = vtbl_fn(obj, VTBL_PROP_SET_PROPERTY);
    f(obj, w.as_ptr(), val)
}

unsafe fn amf_set_prop_warn(obj: *mut AMFObject, name: &str, val: AMFVariantStruct) {
    let st = amf_set_prop(obj, name, val);
    if st != AMF_OK {
        tracing::debug!(prop = name, status = st, "AMF optional SetProperty ignored");
    }
}

unsafe fn amf_get_prop_i64(obj: *mut AMFObject, name: &str) -> Option<i64> {
    let w = wide_z(name);
    let f: FnGetProperty = vtbl_fn(obj, VTBL_PROP_GET_PROPERTY);
    let mut v = AMFVariantStruct::default();
    if f(obj, w.as_ptr(), &mut v) == AMF_OK {
        v.as_i64()
    } else {
        None
    }
}

fn map_runtime_prop_err(ctx: &str, res: AMF_RESULT) -> AmfErr {
    match res {
        AMF_ACCESS_DENIED | AMF_NOT_SUPPORTED | AMF_INVALID_ARG => {
            AmfErr::Unsupported(format!("{ctx} runtime update unsupported ({res})"))
        }
        other => map_amf_err(ctx, other),
    }
}

fn map_amf_err(ctx: &str, res: AMF_RESULT) -> AmfErr {
    match res {
        AMF_INPUT_FULL | AMF_REPEAT | AMF_NEED_MORE_INPUT => {
            AmfErr::Busy(format!("{ctx} busy/repeat ({res})"))
        }
        AMF_NO_DEVICE | AMF_DIRECTX_FAILED => {
            AmfErr::DeviceLost(format!("{ctx} D3D11 device lost/failed ({res})"))
        }
        AMF_OUT_OF_MEMORY | AMF_ACCESS_DENIED => {
            AmfErr::SessionLimit(format!("{ctx} session/resource limit ({res})"))
        }
        AMF_NOT_SUPPORTED
        | AMF_INVALID_ARG
        | AMF_INVALID_RESOLUTION
        | AMF_CODEC_NOT_SUPPORTED
        | AMF_SURFACE_FORMAT_NOT_SUPPORTED
        | AMF_ENCODER_NOT_PRESENT => {
            AmfErr::Unsupported(format!("{ctx} unsupported/invalid ({res})"))
        }
        _ => AmfErr::Fatal(format!("{ctx} failed with AMF_RESULT={res}")),
    }
}

// ---------------------------------------------------------------------------
// 动态加载 amfrt64.dll
// ---------------------------------------------------------------------------

struct AmfLibrary {
    hmodule: HMODULE,
    factory: *mut AMFObject,
}

unsafe impl Send for AmfLibrary {}

impl Drop for AmfLibrary {
    fn drop(&mut self) {
        if !self.hmodule.is_invalid() {
            unsafe {
                let _ = FreeLibrary(self.hmodule);
            }
        }
    }
}

impl AmfLibrary {
    fn load() -> std::result::Result<Self, AmfErr> {
        let w = wide_z("amfrt64.dll");
        let hmodule =
            unsafe { LoadLibraryExW(PCWSTR(w.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
                .map_err(|e| {
                    AmfErr::Unsupported(format!("amfrt64.dll unavailable in System32: {e}"))
                })?;

        if hmodule.is_invalid() {
            return Err(AmfErr::Unsupported("amfrt64.dll handle invalid".into()));
        }

        let init_ptr = unsafe { GetProcAddress(hmodule, PCSTR(c"AMFInit".as_ptr().cast())) };
        let Some(init_raw) = init_ptr else {
            unsafe {
                let _ = FreeLibrary(hmodule);
            }
            return Err(AmfErr::Unsupported("AMFInit export missing".into()));
        };
        let amf_init: FnAmfInit = unsafe { std::mem::transmute_copy(&init_raw) };

        let mut req_version = AMF_FULL_VERSION_1_4_24;
        if let Some(qv_raw) =
            unsafe { GetProcAddress(hmodule, PCSTR(c"AMFQueryVersion".as_ptr().cast())) }
        {
            let query_ver: FnAmfQueryVersion = unsafe { std::mem::transmute_copy(&qv_raw) };
            let mut runtime_ver: u64 = 0;
            if unsafe { query_ver(&mut runtime_ver) } == AMF_OK {
                if runtime_ver < AMF_MIN_SUPPORTED_VERSION {
                    unsafe {
                        let _ = FreeLibrary(hmodule);
                    }
                    return Err(AmfErr::Unsupported(format!(
                        "AMF runtime version 0x{runtime_ver:x} < 1.4.20"
                    )));
                }
                req_version = runtime_ver.min(AMF_FULL_VERSION_1_4_35);
            }
        }

        let mut factory: *mut AMFObject = std::ptr::null_mut();
        let mut st = unsafe { amf_init(req_version, &mut factory) };
        if (st != AMF_OK || factory.is_null()) && req_version != AMF_FULL_VERSION_1_4_24 {
            st = unsafe { amf_init(AMF_FULL_VERSION_1_4_24, &mut factory) };
        }
        if st != AMF_OK || factory.is_null() {
            unsafe {
                let _ = FreeLibrary(hmodule);
            }
            return Err(map_amf_err("AMFInit", st));
        }

        Ok(Self { hmodule, factory })
    }

    fn create_context(&self) -> std::result::Result<*mut AMFObject, AmfErr> {
        let f: FnFactoryCreateContext =
            unsafe { vtbl_fn(self.factory, VTBL_FACTORY_CREATE_CONTEXT) };
        let mut ctx: *mut AMFObject = std::ptr::null_mut();
        let st = unsafe { f(self.factory, &mut ctx) };
        if st != AMF_OK || ctx.is_null() {
            return Err(map_amf_err("AMFFactory::CreateContext", st));
        }
        Ok(ctx)
    }

    fn create_component(
        &self,
        ctx: *mut AMFObject,
        component_id: &str,
    ) -> std::result::Result<*mut AMFObject, AmfErr> {
        let w = wide_z(component_id);
        let f: FnFactoryCreateComponent =
            unsafe { vtbl_fn(self.factory, VTBL_FACTORY_CREATE_COMPONENT) };
        let mut comp: *mut AMFObject = std::ptr::null_mut();
        let st = unsafe { f(self.factory, ctx, w.as_ptr(), &mut comp) };
        if st != AMF_OK || comp.is_null() {
            return Err(map_amf_err("AMFFactory::CreateComponent", st));
        }
        Ok(comp)
    }
}

fn component_id_for(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "AMFVideoEncoderVCE_AVC",
        Codec::Hevc => "AMFVideoEncoderHW_HEVC",
        Codec::Av1 => "AMFVideoEncoderHW_AV1",
    }
}

fn query_timeout_prop(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "QueryTimeout",
        Codec::Hevc => "HevcQueryTimeout",
        Codec::Av1 => "Av1QueryTimeout",
    }
}

fn output_type_prop(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "OutputDataType",
        Codec::Hevc => "HevcOutputDataType",
        Codec::Av1 => "Av1OutputFrameType",
    }
}

/// 编解码器初始化属性配置（在 `AMFComponent::Init()` 之前调用，返回初始生效的 `QueryTimeout` 毫秒数）。
unsafe fn configure_encoder_props(
    comp: *mut AMFObject,
    cfg: &EncoderConfig,
) -> std::result::Result<i64, AmfErr> {
    let w = cfg.resolution.width as i32;
    let h = cfg.resolution.height as i32;
    let fps = cfg.fps.max(1);
    let bitrate_u32 = cfg.bitrate_bps.max(100_000);
    let bitrate = i64::from(bitrate_u32);
    let vbv_bits = compute_vbv_bits(bitrate_u32, fps);
    let gop = if cfg.gop_len == 0 {
        0i64
    } else {
        i64::from(cfg.gop_len)
    };

    let init_timeout_ms = match cfg.codec {
        Codec::Av1 => AV1_STATIC_QUERY_TIMEOUT_MS,
        Codec::H264 | Codec::Hevc => DEFAULT_QUERY_TIMEOUT_MS,
    };

    match cfg.codec {
        Codec::H264 => {
            // Usage 必须在其他属性前设置（AMF 按 Usage 初始化默认配置模板）
            let st = amf_set_prop(
                comp,
                "Usage",
                AMFVariantStruct::from_i64(AMF_AVC_USAGE_ULTRA_LOW_LATENCY),
            );
            if st != AMF_OK {
                return Err(map_amf_err("AMF AVC SetProperty(Usage)", st));
            }
            amf_set_prop_warn(
                comp,
                "Profile",
                AMFVariantStruct::from_i64(AMF_AVC_PROFILE_HIGH),
            );
            amf_set_prop_warn(
                comp,
                "QualityPreset",
                AMFVariantStruct::from_i64(AMF_AVC_QUALITY_SPEED),
            );
            amf_set_prop_warn(
                comp,
                "LowLatencyInternal",
                AMFVariantStruct::from_bool(true),
            );
            amf_set_prop_warn(
                comp,
                "EnablePreAnalysis",
                AMFVariantStruct::from_bool(false),
            );
            amf_set_prop_warn(comp, "FrameSize", AMFVariantStruct::from_size(w, h));
            amf_set_prop_warn(comp, "FrameRate", AMFVariantStruct::from_rate(fps, 1));
            amf_set_prop_warn(
                comp,
                "RateControlMethod",
                AMFVariantStruct::from_i64(AMF_AVC_RC_CBR),
            );
            amf_set_prop_warn(comp, "TargetBitrate", AMFVariantStruct::from_i64(bitrate));
            amf_set_prop_warn(comp, "PeakBitrate", AMFVariantStruct::from_i64(bitrate));
            amf_set_prop_warn(comp, "VBVBufferSize", AMFVariantStruct::from_i64(vbv_bits));
            amf_set_prop_warn(comp, "EnforceHRD", AMFVariantStruct::from_bool(true));
            amf_set_prop_warn(comp, "FillerDataEnable", AMFVariantStruct::from_bool(false));
            amf_set_prop_warn(
                comp,
                "RateControlSkipFrameEnable",
                AMFVariantStruct::from_bool(false),
            );
            amf_set_prop_warn(comp, "EnableVBAQ", AMFVariantStruct::from_bool(true));
            amf_set_prop_warn(comp, "BPicturesPattern", AMFVariantStruct::from_i64(0));
            amf_set_prop_warn(comp, "MaxNumRefFrames", AMFVariantStruct::from_i64(1));
            amf_set_prop_warn(comp, "SlicesPerFrame", AMFVariantStruct::from_i64(1));
            amf_set_prop_warn(comp, "IDRPeriod", AMFVariantStruct::from_i64(gop));
            // 周期 IDR 对齐重插 SPS+PPS；强制 IDR 另在每帧表面同时置 InsertSPS + InsertPPS
            let hdr_spacing = if gop > 0 { gop.min(1000) } else { 0 };
            amf_set_prop_warn(
                comp,
                "HeaderInsertionSpacing",
                AMFVariantStruct::from_i64(hdr_spacing),
            );
            // InsertAUD 为逐帧表面属性，默认 false（无需在组件级设置）
            amf_set_prop_warn(
                comp,
                "InputFullRangeColor",
                AMFVariantStruct::from_bool(false),
            );
            amf_set_prop_warn(comp, "FullRangeColor", AMFVariantStruct::from_bool(false));
            amf_set_prop_warn(
                comp,
                "InColorProfile",
                AMFVariantStruct::from_i64(AMF_COLOR_PROFILE_709_STUDIO),
            );
            amf_set_prop_warn(
                comp,
                "OutColorProfile",
                AMFVariantStruct::from_i64(AMF_COLOR_PROFILE_709_STUDIO),
            );
            amf_set_prop_warn(
                comp,
                "InColorPrimaries",
                AMFVariantStruct::from_i64(AMF_COLOR_PRIMARIES_BT709),
            );
            amf_set_prop_warn(
                comp,
                "OutColorPrimaries",
                AMFVariantStruct::from_i64(AMF_COLOR_PRIMARIES_BT709),
            );
            amf_set_prop_warn(
                comp,
                "InColorTransferChar",
                AMFVariantStruct::from_i64(AMF_COLOR_TRANSFER_BT709),
            );
            amf_set_prop_warn(
                comp,
                "OutColorTransferChar",
                AMFVariantStruct::from_i64(AMF_COLOR_TRANSFER_BT709),
            );
            amf_set_prop_warn(
                comp,
                "InMatrixCoeff",
                AMFVariantStruct::from_i64(AMF_COLOR_MATRIX_BT709),
            );
            amf_set_prop_warn(
                comp,
                "OutMatrixCoeff",
                AMFVariantStruct::from_i64(AMF_COLOR_MATRIX_BT709),
            );
            amf_set_prop_warn(
                comp,
                "QueryTimeout",
                AMFVariantStruct::from_i64(init_timeout_ms),
            );
        }
        Codec::Hevc => {
            let st = amf_set_prop(
                comp,
                "HevcUsage",
                AMFVariantStruct::from_i64(AMF_HEVC_USAGE_ULTRA_LOW_LATENCY),
            );
            if st != AMF_OK {
                return Err(map_amf_err("AMF HEVC SetProperty(HevcUsage)", st));
            }
            amf_set_prop_warn(
                comp,
                "HevcProfile",
                AMFVariantStruct::from_i64(AMF_HEVC_PROFILE_MAIN),
            );
            amf_set_prop_warn(
                comp,
                "HevcQualityPreset",
                AMFVariantStruct::from_i64(AMF_HEVC_QUALITY_SPEED),
            );
            amf_set_prop_warn(
                comp,
                "LowLatencyInternal",
                AMFVariantStruct::from_bool(true),
            );
            amf_set_prop_warn(
                comp,
                "HevcEnablePreAnalysis",
                AMFVariantStruct::from_bool(false),
            );
            amf_set_prop_warn(comp, "HevcFrameSize", AMFVariantStruct::from_size(w, h));
            amf_set_prop_warn(comp, "HevcFrameRate", AMFVariantStruct::from_rate(fps, 1));
            amf_set_prop_warn(
                comp,
                "HevcRateControlMethod",
                AMFVariantStruct::from_i64(AMF_HEVC_RC_CBR),
            );
            amf_set_prop_warn(
                comp,
                "HevcTargetBitrate",
                AMFVariantStruct::from_i64(bitrate),
            );
            amf_set_prop_warn(comp, "HevcPeakBitrate", AMFVariantStruct::from_i64(bitrate));
            amf_set_prop_warn(
                comp,
                "HevcVBVBufferSize",
                AMFVariantStruct::from_i64(vbv_bits),
            );
            amf_set_prop_warn(comp, "HevcEnforceHRD", AMFVariantStruct::from_bool(true));
            amf_set_prop_warn(
                comp,
                "HevcFillerDataEnable",
                AMFVariantStruct::from_bool(false),
            );
            amf_set_prop_warn(
                comp,
                "HevcRateControlSkipFrameEnable",
                AMFVariantStruct::from_bool(false),
            );
            amf_set_prop_warn(comp, "HevcEnableVBAQ", AMFVariantStruct::from_bool(true));
            amf_set_prop_warn(comp, "HevcMaxNumRefFrames", AMFVariantStruct::from_i64(1));
            amf_set_prop_warn(comp, "HevcSlicesPerFrame", AMFVariantStruct::from_i64(1));
            amf_set_prop_warn(comp, "HevcGOPSize", AMFVariantStruct::from_i64(gop));
            let gops_per_idr = if gop == 0 { 0i64 } else { 1i64 };
            amf_set_prop_warn(
                comp,
                "HevcGOPSPerIDR",
                AMFVariantStruct::from_i64(gops_per_idr),
            );
            amf_set_prop_warn(
                comp,
                "HevcHeaderInsertionMode",
                AMFVariantStruct::from_i64(AMF_HEVC_HEADER_INSERTION_IDR_ALIGNED),
            );
            // HevcInsertAUD 为逐帧表面属性，默认 false
            amf_set_prop_warn(
                comp,
                "HevcInputFullRangeColor",
                AMFVariantStruct::from_bool(false),
            );
            amf_set_prop_warn(
                comp,
                "HevcNominalRange",
                AMFVariantStruct::from_i64(AMF_HEVC_NOMINAL_RANGE_STUDIO),
            );
            amf_set_prop_warn(
                comp,
                "HevcInColorProfile",
                AMFVariantStruct::from_i64(AMF_COLOR_PROFILE_709_STUDIO),
            );
            amf_set_prop_warn(
                comp,
                "HevcOutColorProfile",
                AMFVariantStruct::from_i64(AMF_COLOR_PROFILE_709_STUDIO),
            );
            amf_set_prop_warn(
                comp,
                "HevcInColorPrimaries",
                AMFVariantStruct::from_i64(AMF_COLOR_PRIMARIES_BT709),
            );
            amf_set_prop_warn(
                comp,
                "HevcOutColorPrimaries",
                AMFVariantStruct::from_i64(AMF_COLOR_PRIMARIES_BT709),
            );
            amf_set_prop_warn(
                comp,
                "HevcInColorTransferChar",
                AMFVariantStruct::from_i64(AMF_COLOR_TRANSFER_BT709),
            );
            amf_set_prop_warn(
                comp,
                "HevcOutColorTransferChar",
                AMFVariantStruct::from_i64(AMF_COLOR_TRANSFER_BT709),
            );
            amf_set_prop_warn(
                comp,
                "HevcInMatrixCoeff",
                AMFVariantStruct::from_i64(AMF_COLOR_MATRIX_BT709),
            );
            amf_set_prop_warn(
                comp,
                "HevcOutMatrixCoeff",
                AMFVariantStruct::from_i64(AMF_COLOR_MATRIX_BT709),
            );
            amf_set_prop_warn(
                comp,
                "HevcQueryTimeout",
                AMFVariantStruct::from_i64(init_timeout_ms),
            );
        }
        Codec::Av1 => {
            let st = amf_set_prop(
                comp,
                "Av1Usage",
                AMFVariantStruct::from_i64(AMF_AV1_USAGE_ULTRA_LOW_LATENCY),
            );
            if st != AMF_OK {
                return Err(map_amf_err("AMF AV1 SetProperty(Av1Usage)", st));
            }
            // Av1QueryTimeout 为静态属性，必须在 Init() 之前设置！
            amf_set_prop_warn(
                comp,
                "Av1QueryTimeout",
                AMFVariantStruct::from_i64(init_timeout_ms),
            );
            amf_set_prop_warn(
                comp,
                "Av1Profile",
                AMFVariantStruct::from_i64(AMF_AV1_PROFILE_MAIN),
            );
            amf_set_prop_warn(
                comp,
                "Av1QualityPreset",
                AMFVariantStruct::from_i64(AMF_AV1_QUALITY_SPEED),
            );
            amf_set_prop_warn(
                comp,
                "Av1EncodingLatencyMode",
                AMFVariantStruct::from_i64(AMF_AV1_LATENCY_LOWEST),
            );
            amf_set_prop_warn(
                comp,
                "Av1EnablePreAnalysis",
                AMFVariantStruct::from_bool(false),
            );
            amf_set_prop_warn(comp, "Av1FrameSize", AMFVariantStruct::from_size(w, h));
            amf_set_prop_warn(comp, "Av1FrameRate", AMFVariantStruct::from_rate(fps, 1));
            amf_set_prop_warn(
                comp,
                "Av1RateControlMethod",
                AMFVariantStruct::from_i64(AMF_AV1_RC_CBR),
            );
            amf_set_prop_warn(
                comp,
                "Av1TargetBitrate",
                AMFVariantStruct::from_i64(bitrate),
            );
            amf_set_prop_warn(comp, "Av1PeakBitrate", AMFVariantStruct::from_i64(bitrate));
            amf_set_prop_warn(
                comp,
                "Av1VBVBufferSize",
                AMFVariantStruct::from_i64(vbv_bits),
            );
            amf_set_prop_warn(comp, "Av1EnforceHRD", AMFVariantStruct::from_bool(true));
            amf_set_prop_warn(comp, "Av1FillerData", AMFVariantStruct::from_bool(false));
            amf_set_prop_warn(
                comp,
                "Av1RateControlSkipFrameEnable",
                AMFVariantStruct::from_bool(false),
            );
            amf_set_prop_warn(
                comp,
                "Av1AQMode",
                AMFVariantStruct::from_i64(AMF_AV1_AQ_MODE_CAQ),
            );
            amf_set_prop_warn(comp, "Av1MaxNumRefFrames", AMFVariantStruct::from_i64(1));
            amf_set_prop_warn(comp, "Av1BPicturesPattern", AMFVariantStruct::from_i64(0));
            amf_set_prop_warn(comp, "Av1GOPSize", AMFVariantStruct::from_i64(gop));
            amf_set_prop_warn(
                comp,
                "Av1HeaderInsertionMode",
                AMFVariantStruct::from_i64(AMF_AV1_HEADER_INSERTION_KEY_FRAME_ALIGNED),
            );
            amf_set_prop_warn(
                comp,
                "Av1AlignmentMode",
                AMFVariantStruct::from_i64(AMF_AV1_ALIGNMENT_NO_RESTRICTIONS),
            );
            amf_set_prop_warn(
                comp,
                "Av1InputFullRangeColor",
                AMFVariantStruct::from_bool(false),
            );
            amf_set_prop_warn(comp, "Av1NominalRange", AMFVariantStruct::from_bool(false));
            amf_set_prop_warn(
                comp,
                "Av1InputColorProfile",
                AMFVariantStruct::from_i64(AMF_COLOR_PROFILE_709_STUDIO),
            );
            amf_set_prop_warn(
                comp,
                "Av1OutputColorProfile",
                AMFVariantStruct::from_i64(AMF_COLOR_PROFILE_709_STUDIO),
            );
            amf_set_prop_warn(
                comp,
                "Av1InputColorPrimaries",
                AMFVariantStruct::from_i64(AMF_COLOR_PRIMARIES_BT709),
            );
            amf_set_prop_warn(
                comp,
                "Av1OutputColorPrimaries",
                AMFVariantStruct::from_i64(AMF_COLOR_PRIMARIES_BT709),
            );
            amf_set_prop_warn(
                comp,
                "Av1InputColorTransferChar",
                AMFVariantStruct::from_i64(AMF_COLOR_TRANSFER_BT709),
            );
            amf_set_prop_warn(
                comp,
                "Av1OutputColorTransferChar",
                AMFVariantStruct::from_i64(AMF_COLOR_TRANSFER_BT709),
            );
            amf_set_prop_warn(
                comp,
                "Av1InMatrixCoeff",
                AMFVariantStruct::from_i64(AMF_COLOR_MATRIX_BT709),
            );
            amf_set_prop_warn(
                comp,
                "Av1OutMatrixCoeff",
                AMFVariantStruct::from_i64(AMF_COLOR_MATRIX_BT709),
            );
        }
    }
    Ok(init_timeout_ms)
}

// ---------------------------------------------------------------------------
// WinAmfOps
// ---------------------------------------------------------------------------

/// 在途纹理守卫：持有采集环无锁占用标记与 `ID3D11Texture2D` COM 强引用。
pub struct WinAmfInFlightGuard {
    _in_flight: Option<InFlightTextureGuard>,
    _tex: ID3D11Texture2D,
}

unsafe impl Send for WinAmfInFlightGuard {}

/// Windows D3D11 零拷贝 AMD AMF 底层操作实现。
pub struct WinAmfOps {
    shared: Arc<SharedDevice>,
    // 严格声明顺序：`encoder` & `context` 在 `Drop` 中先于 `shared` 和 `_lib` 销毁释放！
    encoder: *mut AMFObject,
    context: *mut AMFObject,
    _lib: AmfLibrary,
    cfg: EncoderConfig,
    /// `Av1QueryTimeout` 为静态只读属性（不可在 `Init()` 后修改），H.264/HEVC 默认动态可调。
    dynamic_query_timeout: bool,
    last_query_timeout_ms: i64,
    max_res: Resolution,
}

unsafe impl Send for WinAmfOps {}

impl Drop for WinAmfOps {
    fn drop(&mut self) {
        unsafe {
            if !self.encoder.is_null() {
                let term: FnCompNoArg = vtbl_fn(self.encoder, VTBL_COMP_TERMINATE);
                let _ = term(self.encoder);
                amf_release(self.encoder);
                self.encoder = std::ptr::null_mut();
            }
            if !self.context.is_null() {
                let term: FnContextTerminate = vtbl_fn(self.context, VTBL_CONTEXT_TERMINATE);
                let _ = term(self.context);
                amf_release(self.context);
                self.context = std::ptr::null_mut();
            }
        }
    }
}

impl WinAmfOps {
    /// 创建并初始化原生 AMD AMF D3D11 零拷贝编码会话。
    pub fn new(shared: Arc<SharedDevice>, cfg: EncoderConfig) -> std::result::Result<Self, AmfErr> {
        cfg.validate()
            .map_err(|e| AmfErr::Unsupported(format!("invalid encoder config: {e}")))?;

        let adapter = shared.adapter_info();
        if adapter.vendor_id != VENDOR_AMD {
            return Err(AmfErr::Unsupported(format!(
                "SharedDevice adapter '{}' (vendor=0x{:04x}) is not AMD (0x1002)",
                adapter.description, adapter.vendor_id
            )));
        }

        let lib = AmfLibrary::load()?;
        let context = lib.create_context()?;

        let cleanup_ctx = |ctx: *mut AMFObject| unsafe {
            let term: FnContextTerminate = vtbl_fn(ctx, VTBL_CONTEXT_TERMINATE);
            let _ = term(ctx);
            amf_release(ctx);
        };

        let init_dx11: FnContextInitDx11 = unsafe { vtbl_fn(context, VTBL_CONTEXT_INIT_DX11) };
        let st_dx = unsafe { init_dx11(context, shared.device().as_raw(), AMF_DX11_0) };
        if st_dx != AMF_OK {
            cleanup_ctx(context);
            return Err(map_amf_err("AMFContext::InitDX11", st_dx));
        }

        let encoder = match lib.create_component(context, component_id_for(cfg.codec)) {
            Ok(c) => c,
            Err(e) => {
                cleanup_ctx(context);
                return Err(e);
            }
        };

        let cleanup_all = |enc: *mut AMFObject, ctx: *mut AMFObject| unsafe {
            let term: FnCompNoArg = vtbl_fn(enc, VTBL_COMP_TERMINATE);
            let _ = term(enc);
            amf_release(enc);
            cleanup_ctx(ctx);
        };

        let init_timeout_ms = match unsafe { configure_encoder_props(encoder, &cfg) } {
            Ok(ms) => ms,
            Err(e) => {
                cleanup_all(encoder, context);
                return Err(e);
            }
        };

        let init_fn: FnCompInit = unsafe { vtbl_fn(encoder, VTBL_COMP_INIT) };
        let st_init = unsafe {
            init_fn(
                encoder,
                AMF_SURFACE_NV12,
                cfg.resolution.width as i32,
                cfg.resolution.height as i32,
            )
        };
        if st_init != AMF_OK {
            cleanup_all(encoder, context);
            return Err(map_amf_err("AMFComponent::Init", st_init));
        }

        let dynamic_query_timeout = !matches!(cfg.codec, Codec::Av1);

        tracing::info!(
            codec = ?cfg.codec,
            width = cfg.resolution.width,
            height = cfg.resolution.height,
            fps = cfg.fps,
            bitrate_bps = cfg.bitrate_bps,
            init_timeout_ms,
            dynamic_query_timeout,
            "AMD AMF 2-deep D3D11 zero-copy encoder initialized"
        );

        Ok(Self {
            shared,
            encoder,
            context,
            _lib: lib,
            cfg,
            dynamic_query_timeout,
            last_query_timeout_ms: init_timeout_ms,
            max_res: Resolution::new(4096, 2160),
        })
    }
}

impl AmfOps for WinAmfOps {
    type InFlightGuard = WinAmfInFlightGuard;

    fn max_resolution(&self) -> Resolution {
        self.max_res
    }

    fn prepare_input(
        &mut self,
        frame: &CapturedFrame,
        expected: Resolution,
    ) -> std::result::Result<(usize, Self::InFlightGuard), AmfErr> {
        let FrameTexture::D3D11(raw) = frame.texture else {
            return Err(AmfErr::Fatal(
                "AMF zero-copy encoder requires FrameTexture::D3D11(NV12)".into(),
            ));
        };
        if raw.is_null() {
            return Err(AmfErr::Fatal("AMF input D3D11 texture is null".into()));
        }

        // SAFETY: `frame` 持有 `resource_guard` 保活该 `ID3D11Texture2D`；借用后立即 clone 增加 COM 引用。
        let borrowed: std::mem::ManuallyDrop<ID3D11Texture2D> =
            unsafe { std::mem::ManuallyDrop::new(ID3D11Texture2D::from_raw(raw)) };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { borrowed.GetDesc(&mut desc) };
        if desc.Width != expected.width || desc.Height != expected.height {
            return Err(AmfErr::Fatal(format!(
                "AMF resolution mismatch: expected {}x{}, got {}x{}",
                expected.width, expected.height, desc.Width, desc.Height
            )));
        }
        if desc.Format != DXGI_FORMAT_NV12 {
            return Err(AmfErr::Fatal(format!(
                "AMF expected DXGI_FORMAT_NV12 texture, got format {:?}",
                desc.Format
            )));
        }

        let held_tex = (*borrowed).clone();
        let raw_ptr = raw as usize;
        let in_flight = self.shared.in_flight_textures().acquire(raw_ptr);
        Ok((
            raw_ptr,
            WinAmfInFlightGuard {
                _in_flight: in_flight,
                _tex: held_tex,
            },
        ))
    }

    fn submit_input(
        &mut self,
        tex_key: usize,
        timestamp_us: u64,
        force_idr: bool,
    ) -> std::result::Result<(), AmfErr> {
        let create_surf: FnContextCreateSurfaceFromDx11Native =
            unsafe { vtbl_fn(self.context, VTBL_CONTEXT_CREATE_SURFACE_FROM_DX11_NATIVE) };
        let mut surface: *mut AMFObject = std::ptr::null_mut();
        let st = unsafe {
            create_surf(
                self.context,
                tex_key as *mut c_void,
                &mut surface,
                std::ptr::null_mut(),
            )
        };
        if st != AMF_OK || surface.is_null() {
            return Err(map_amf_err("AMFContext::CreateSurfaceFromDX11Native", st));
        }

        unsafe {
            // 100ns 单位（AMF PTS 规范）
            let set_pts: FnDataSetPts = vtbl_fn(surface, VTBL_DATA_SET_PTS);
            set_pts(surface, (timestamp_us as i64).saturating_mul(10));

            if force_idr {
                match self.cfg.codec {
                    Codec::H264 => {
                        let _ = amf_set_prop(
                            surface,
                            "ForcePictureType",
                            AMFVariantStruct::from_i64(AMF_AVC_PICTURE_TYPE_IDR),
                        );
                        // H.264 InsertSPS 与 InsertPPS 为独立属性，必须成对下发以确保 macOS VT 秒恢复
                        let _ =
                            amf_set_prop(surface, "InsertSPS", AMFVariantStruct::from_bool(true));
                        let _ =
                            amf_set_prop(surface, "InsertPPS", AMFVariantStruct::from_bool(true));
                    }
                    Codec::Hevc => {
                        let _ = amf_set_prop(
                            surface,
                            "HevcForcePictureType",
                            AMFVariantStruct::from_i64(AMF_HEVC_PICTURE_TYPE_IDR),
                        );
                        let _ = amf_set_prop(
                            surface,
                            "HevcInsertHeader",
                            AMFVariantStruct::from_bool(true),
                        );
                    }
                    Codec::Av1 => {
                        let _ = amf_set_prop(
                            surface,
                            "Av1ForceFrameType",
                            AMFVariantStruct::from_i64(AMF_AV1_FORCE_FRAME_TYPE_KEY),
                        );
                        let _ = amf_set_prop(
                            surface,
                            "Av1ForceInsertSequenceHeader",
                            AMFVariantStruct::from_bool(true),
                        );
                    }
                }
            }

            let submit: FnCompSubmitInput = vtbl_fn(self.encoder, VTBL_COMP_SUBMIT_INPUT);
            let st_sub = submit(self.encoder, surface);
            // 无论成功或失败均立刻释放本地 surface 引用（成功时 AMF 编码队列已内部 Acquire）
            amf_release(surface);

            if st_sub != AMF_OK && st_sub != AMF_NEED_MORE_INPUT {
                return Err(map_amf_err("AMFComponent::SubmitInput", st_sub));
            }
        }
        Ok(())
    }

    fn query_output(&mut self, timeout: Duration) -> std::result::Result<AmfQueryOutcome, AmfErr> {
        let deadline = Instant::now() + timeout;
        let query: FnCompQueryOutput = unsafe { vtbl_fn(self.encoder, VTBL_COMP_QUERY_OUTPUT) };

        loop {
            let remaining = if timeout.is_zero() {
                Duration::ZERO
            } else {
                deadline.saturating_duration_since(Instant::now())
            };
            let wait_ms = timeout_to_wait_ms(remaining);

            if self.dynamic_query_timeout && wait_ms != self.last_query_timeout_ms {
                let st_prop = unsafe {
                    amf_set_prop(
                        self.encoder,
                        query_timeout_prop(self.cfg.codec),
                        AMFVariantStruct::from_i64(wait_ms),
                    )
                };
                if st_prop == AMF_OK {
                    self.last_query_timeout_ms = wait_ms;
                } else {
                    tracing::debug!(
                        status = st_prop,
                        "AMF dynamic QueryTimeout rejected; latching static/deadline fallback"
                    );
                    self.dynamic_query_timeout = false;
                }
            }

            let call_start = Instant::now();
            let mut data: *mut AMFObject = std::ptr::null_mut();
            let st = unsafe { query(self.encoder, &mut data) };

            if st == AMF_EOF {
                if !data.is_null() {
                    unsafe { amf_release(data) };
                }
                return Ok(AmfQueryOutcome::Eof);
            }
            if st == AMF_REPEAT || st == AMF_NEED_MORE_INPUT {
                if !data.is_null() {
                    unsafe { amf_release(data) };
                }
                if timeout.is_zero() || Instant::now() >= deadline {
                    return Ok(AmfQueryOutcome::Pending);
                }
                // 仅当驱动非阻塞立即返回（< 500µs，说明驱动不支持 QueryTimeout 或配置为 0）时小休 1ms，防止 100% CPU 忙等。
                if call_start.elapsed() < Duration::from_micros(500) {
                    let rem_now = deadline.saturating_duration_since(Instant::now());
                    if !rem_now.is_zero() {
                        std::thread::sleep(rem_now.min(Duration::from_millis(1)));
                    }
                }
                continue;
            }
            if st != AMF_OK {
                if !data.is_null() {
                    unsafe { amf_release(data) };
                }
                return Err(map_amf_err("AMFComponent::QueryOutput", st));
            }
            if data.is_null() {
                return Err(AmfErr::Fatal(
                    "AMFComponent::QueryOutput returned AMF_OK with null data".into(),
                ));
            }

            unsafe {
                let out_type = amf_get_prop_i64(data, output_type_prop(self.cfg.codec));
                let is_key = match self.cfg.codec {
                    Codec::H264 => out_type == Some(AMF_AVC_OUTPUT_DATA_TYPE_IDR),
                    Codec::Hevc => out_type == Some(AMF_HEVC_OUTPUT_DATA_TYPE_IDR),
                    Codec::Av1 => out_type == Some(AMF_AV1_OUTPUT_FRAME_TYPE_KEY),
                };

                let qi: FnQueryInterface = vtbl_fn(data, VTBL_IFACE_QUERY_INTERFACE);
                let mut buf_raw: *mut c_void = std::ptr::null_mut();
                let st_qi = qi(data, &IID_AMF_BUFFER, &mut buf_raw);
                if st_qi != AMF_OK || buf_raw.is_null() {
                    amf_release(data);
                    return Err(map_amf_err("AMFData::QueryInterface(AMFBuffer)", st_qi));
                }
                let buf = buf_raw as *mut AMFObject;
                // 若驱动返回非 HOST 内存缓冲，先转换为 HOST 再解引用 GetNative()（已在 HOST 时零开销）。
                let get_mem: FnDataGetMemoryType = vtbl_fn(buf, VTBL_DATA_GET_MEMORY_TYPE);
                if get_mem(buf) != AMF_MEMORY_HOST {
                    let conv: FnDataConvert = vtbl_fn(buf, VTBL_DATA_CONVERT);
                    let st_conv = conv(buf, AMF_MEMORY_HOST);
                    if st_conv != AMF_OK {
                        amf_release(buf);
                        amf_release(data);
                        return Err(map_amf_err("AMFBuffer::Convert(HOST)", st_conv));
                    }
                }
                let get_size: FnBufferGetSize = vtbl_fn(buf, VTBL_BUFFER_GET_SIZE);
                let get_native: FnBufferGetNative = vtbl_fn(buf, VTBL_BUFFER_GET_NATIVE);
                let len = get_size(buf);
                let native = get_native(buf);
                let bytes = if len > 0 && !native.is_null() {
                    std::slice::from_raw_parts(native as *const u8, len).to_vec()
                } else {
                    Vec::new()
                };
                amf_release(buf);
                amf_release(data);
                return Ok(AmfQueryOutcome::Frame(bytes, is_key));
            }
        }
    }

    fn update_bitrate(
        &mut self,
        bitrate_bps: u32,
        manual: bool,
    ) -> std::result::Result<(), AmfErr> {
        let bitrate_u32 = bitrate_bps.max(100_000);
        let bitrate = i64::from(bitrate_u32);
        let vbv = compute_vbv_bits(bitrate_u32, self.cfg.fps);
        let tighten_qp = manual && bitrate_u32 <= MANUAL_QP_CLAMP_MAX_BPS;

        unsafe {
            match self.cfg.codec {
                Codec::H264 => {
                    let st = amf_set_prop(
                        self.encoder,
                        "TargetBitrate",
                        AMFVariantStruct::from_i64(bitrate),
                    );
                    if st != AMF_OK {
                        return Err(map_runtime_prop_err(
                            "AMF AVC SetProperty(TargetBitrate)",
                            st,
                        ));
                    }
                    let st_p = amf_set_prop(
                        self.encoder,
                        "PeakBitrate",
                        AMFVariantStruct::from_i64(bitrate),
                    );
                    if st_p != AMF_OK {
                        return Err(map_runtime_prop_err(
                            "AMF AVC SetProperty(PeakBitrate)",
                            st_p,
                        ));
                    }
                    // VBVBufferSize 运行期尽力更新（不阻断已生效的 Target/PeakBitrate）。
                    amf_set_prop_warn(
                        self.encoder,
                        "VBVBufferSize",
                        AMFVariantStruct::from_i64(vbv),
                    );
                    let (min_qp, max_qp) = if tighten_qp { (20, 44) } else { (0, 51) };
                    amf_set_prop_warn(self.encoder, "MinQP", AMFVariantStruct::from_i64(min_qp));
                    amf_set_prop_warn(self.encoder, "MaxQP", AMFVariantStruct::from_i64(max_qp));
                }
                Codec::Hevc => {
                    let st = amf_set_prop(
                        self.encoder,
                        "HevcTargetBitrate",
                        AMFVariantStruct::from_i64(bitrate),
                    );
                    if st != AMF_OK {
                        return Err(map_runtime_prop_err(
                            "AMF HEVC SetProperty(HevcTargetBitrate)",
                            st,
                        ));
                    }
                    let st_p = amf_set_prop(
                        self.encoder,
                        "HevcPeakBitrate",
                        AMFVariantStruct::from_i64(bitrate),
                    );
                    if st_p != AMF_OK {
                        return Err(map_runtime_prop_err(
                            "AMF HEVC SetProperty(HevcPeakBitrate)",
                            st_p,
                        ));
                    }
                    // 注意：`HevcVBVBufferSize` 在 `VideoEncoderHEVC.h:184` 为静态属性（仅 Init() 前可写），
                    // 运行期不得再次下发，否则必返 `AMF_ACCESS_DENIED`。
                    let (min_qp, max_qp) = if tighten_qp { (20, 44) } else { (0, 51) };
                    amf_set_prop_warn(
                        self.encoder,
                        "HevcMinQP_I",
                        AMFVariantStruct::from_i64(min_qp),
                    );
                    amf_set_prop_warn(
                        self.encoder,
                        "HevcMaxQP_I",
                        AMFVariantStruct::from_i64(max_qp),
                    );
                    amf_set_prop_warn(
                        self.encoder,
                        "HevcMinQP_P",
                        AMFVariantStruct::from_i64(min_qp),
                    );
                    amf_set_prop_warn(
                        self.encoder,
                        "HevcMaxQP_P",
                        AMFVariantStruct::from_i64(max_qp),
                    );
                }
                Codec::Av1 => {
                    let st = amf_set_prop(
                        self.encoder,
                        "Av1TargetBitrate",
                        AMFVariantStruct::from_i64(bitrate),
                    );
                    if st != AMF_OK {
                        return Err(map_runtime_prop_err(
                            "AMF AV1 SetProperty(Av1TargetBitrate)",
                            st,
                        ));
                    }
                    let st_p = amf_set_prop(
                        self.encoder,
                        "Av1PeakBitrate",
                        AMFVariantStruct::from_i64(bitrate),
                    );
                    if st_p != AMF_OK {
                        return Err(map_runtime_prop_err(
                            "AMF AV1 SetProperty(Av1PeakBitrate)",
                            st_p,
                        ));
                    }
                    // Av1VBVBufferSize 运行期尽力更新（不阻断已生效的 Target/PeakBitrate）。
                    amf_set_prop_warn(
                        self.encoder,
                        "Av1VBVBufferSize",
                        AMFVariantStruct::from_i64(vbv),
                    );
                    let (min_q, max_q) = if tighten_qp { (80, 210) } else { (1, 255) };
                    amf_set_prop_warn(
                        self.encoder,
                        "Av1MinQIndex_Intra",
                        AMFVariantStruct::from_i64(min_q),
                    );
                    amf_set_prop_warn(
                        self.encoder,
                        "Av1MaxQIndex_Intra",
                        AMFVariantStruct::from_i64(max_q),
                    );
                    amf_set_prop_warn(
                        self.encoder,
                        "Av1MinQIndex_Inter",
                        AMFVariantStruct::from_i64(min_q),
                    );
                    amf_set_prop_warn(
                        self.encoder,
                        "Av1MaxQIndex_Inter",
                        AMFVariantStruct::from_i64(max_q),
                    );
                }
            }
        }
        self.cfg.bitrate_bps = bitrate_u32;
        Ok(())
    }

    fn drain_component(&mut self) {
        if !self.encoder.is_null() {
            unsafe {
                let drain_fn: FnCompNoArg = vtbl_fn(self.encoder, VTBL_COMP_DRAIN);
                let _ = drain_fn(self.encoder);
            }
        }
    }

    fn flush_component(&mut self) {
        if !self.encoder.is_null() {
            unsafe {
                let flush_fn: FnCompNoArg = vtbl_fn(self.encoder, VTBL_COMP_FLUSH);
                let _ = flush_fn(self.encoder);
            }
        }
    }
}

/// 对外暴露的 Windows 原生 AMD AMF 编码器（封装 [`AmfEngine`]）。
pub struct AmfEncoder {
    engine: AmfEngine<WinAmfOps>,
}

impl AmfEncoder {
    /// 创建原生 AMD AMF 2-deep D3D11 零拷贝编码器。
    pub fn new(shared: Arc<SharedDevice>, cfg: EncoderConfig) -> std::result::Result<Self, AmfErr> {
        let ops = WinAmfOps::new(shared, cfg)?;
        Ok(Self {
            engine: AmfEngine::new(ops, cfg),
        })
    }
}

impl Encoder for AmfEncoder {
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
        deadline_ts: Timestamp,
    ) -> Result<EncodedFrame> {
        self.engine.encode(frame, force_idr, deadline_ts)
    }

    fn capabilities(&self) -> EncoderCaps {
        self.engine.capabilities()
    }

    fn set_bitrate(&mut self, bps: u32) -> Result<()> {
        self.engine.set_bitrate(bps)
    }

    fn set_bitrate_manual(&mut self, bps: u32) -> Result<()> {
        self.engine.set_bitrate_manual(bps)
    }

    fn request_idr(&mut self) {
        self.engine.request_idr();
    }

    fn flush(&mut self) -> Result<Vec<EncodedFrame>> {
        self.engine.flush()
    }

    fn supports_pipelined_encode(&self) -> bool {
        self.engine.supports_pipelined_encode()
    }

    fn max_in_flight(&self) -> Option<usize> {
        self.engine.max_in_flight()
    }

    fn submit_encode(
        &mut self,
        token: u64,
        frame: &CapturedFrame,
        force_idr: bool,
        deadline_ts: Timestamp,
    ) -> Result<()> {
        self.engine
            .submit_encode(token, frame, force_idr, deadline_ts)
    }

    fn recv_encoded(&mut self, timeout: Duration) -> Result<Option<(u64, Result<EncodedFrame>)>> {
        self.engine.recv_encoded(timeout)
    }

    fn in_flight_count(&self) -> usize {
        self.engine.in_flight_count()
    }

    fn wants_idle_drain_for_pending_update(&self) -> bool {
        self.engine.wants_idle_drain_for_pending_update()
    }
}

/// 探测本机 AMD AMF 对指定 codec 的硬件编码能力（零残留会话）。
pub fn probe_amf(shared: &SharedDevice, codec: Codec) -> Option<AmfProbeInfo> {
    if shared.adapter_info().vendor_id != VENDOR_AMD {
        return None;
    }
    let lib = AmfLibrary::load().ok()?;
    let context = lib.create_context().ok()?;

    let mut out = None;
    unsafe {
        let init_dx11: FnContextInitDx11 = vtbl_fn(context, VTBL_CONTEXT_INIT_DX11);
        if init_dx11(context, shared.device().as_raw(), AMF_DX11_0) == AMF_OK {
            let try_init_res = |w: u32, h: u32| -> bool {
                let Ok(comp) = lib.create_component(context, component_id_for(codec)) else {
                    return false;
                };
                let probe_cfg = EncoderConfig {
                    codec,
                    resolution: Resolution::new(w, h),
                    fps: 60,
                    bitrate_bps: 8_000_000,
                    gop_len: 120,
                    ..EncoderConfig::default()
                };
                let ok = configure_encoder_props(comp, &probe_cfg).is_ok() && {
                    let init_fn: FnCompInit = vtbl_fn(comp, VTBL_COMP_INIT);
                    init_fn(comp, AMF_SURFACE_NV12, w as i32, h as i32) == AMF_OK
                };
                let term: FnCompNoArg = vtbl_fn(comp, VTBL_COMP_TERMINATE);
                let _ = term(comp);
                amf_release(comp);
                ok
            };

            if try_init_res(1920, 1080) {
                let (max_w, max_h) = if try_init_res(3840, 2160) {
                    (3840, 2160)
                } else if try_init_res(2560, 1440) {
                    (2560, 1440)
                } else {
                    (1920, 1080)
                };
                out = Some(AmfProbeInfo {
                    codec,
                    max_width: max_w,
                    max_height: max_h,
                    dynamic_bitrate: true,
                });
            }
        }
        let term: FnContextTerminate = vtbl_fn(context, VTBL_CONTEXT_TERMINATE);
        let _ = term(context);
        amf_release(context);
    }
    out
}
