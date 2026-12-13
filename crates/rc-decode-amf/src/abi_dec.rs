//! AMD AMF（Advanced Media Framework）Windows x64 解码侧纯 C Vtable ABI 补充定义。
//!
//! - 通用基础类型、版本常量、GUID、Variant、Factory / Context / Component / Data / Buffer
//!   已有槽位直接复用 `rc_encode_amf::abi`，不修改编码侧代码；
//! - 本模块按 AMD 官方 MIT 许可 AMF 头文件逐字段核对并补充解码组件 ID、属性名、枚举值、
//!   结果码、IID 以及 `AMFSurface` / `AMFPlane` / `AMFCaps` / `AMFIOCaps` / `AMFComponent`
//!   / `AMFContext` / `AMFBuffer` 解码所需 Vtable 布局与函数指针原型；
//! - 所有结构体尺寸、字段偏移与 Vtable 槽位均经
//!   `clang --target=x86_64-pc-windows-msvc -Xclang -fdump-record-layouts`（C `AMF*Vtbl`）与
//!   `clang++ --target=x86_64-pc-windows-msvc -Xclang -fdump-vtable-layouts`（MSVC C++ VFTable）
//!   双重核对，并带编译期 `const` 断言。
//!
//! ## `AMFPlane::GetNative()` 在 `AMF_MEMORY_DX11` NV12 解码输出上的语义（供 D4b 参照）
//!
//! 1. **返回类型与引用计数**：依据官方 `amf/doc/AMF_API_Reference.md`（§AMFPlane::GetNative，
//!    L2758–L2761），当表面内存类型为 `AMF_MEMORY_DX11` 时，`AMFPlane::GetNative()` 直接返回
//!    底层 **`ID3D11Texture2D*`** 指针，且**不调用 `IUnknown::AddRef`**（指针生命周期归所属
//!    `AMFSurface` 管理；若外部需延长持有必须自行 `AddRef` 或在释放 `AMFSurface` 前完成拷贝）。
//! 2. **单纹理 / `Texture2DArray` 与 `TextureArrayIndex`**：
//!    - 在 DX11 NV12 硬件解码路径中，`AMFSurface::GetPlaneAt(0)->GetNative()` 返回承载 Y/UV 两平面的
//!      `DXGI_FORMAT_NV12` `ID3D11Texture2D*`（见官方示例 `SwapChainDXGIDecode.cpp` L196–L209）；
//!    - 当 `AMF_VIDEO_DECODER_SURFACE_COPY = false`（默认）时，该纹理通常来自解码器内部 D3D11VA DPB
//!      纹理池，是 **`Texture2DArray`（`D3D11_TEXTURE2D_DESC::ArraySize > 1`）**，且往往仅含
//!      `D3D11_BIND_DECODER`（无 `D3D11_BIND_SHADER_RESOURCE`，见 `VideoPresenterDX11.cpp` L85–L88）；
//!      当前帧所在 slice 索引通过 `AMFSurface::GetProperty(L"TextureArrayIndex", &idx)` 读取
//!      （`amf_int64`，见 `SwapChainDXGIDecode.cpp` L387–L390；若该属性不存在或 `ArraySize == 1`
//!      则为独立单张纹理，slice = 0）；
//!    - 因此 D4b 必须通过 `ID3D11DeviceContext::CopySubresourceRegion`（源 subresource =
//!      `D3D11CalcSubresource(0, slice_index, desc.MipLevels)`，裁剪框取自 `AMFPlane::GetOffsetX/Y`
//!      与 `GetWidth/GetHeight`）把解码输出拷入自有 `rc_d3d11::TextureRing`（`ArraySize == 1` +
//!      `BIND_SHADER_RESOURCE`），严禁将 AMF 运行时表面直接交给渲染器。

#![allow(
    missing_docs,
    non_camel_case_types,
    non_snake_case,
    dead_code,
    unsafe_code
)]

use std::ffi::c_void;
use std::mem::{align_of, offset_of, size_of};

use rc_encode::Codec;

// ---------------------------------------------------------------------------
// 复用编码侧已验证的通用 AMF ABI（零重复、不改动 rc-encode-amf）
// ---------------------------------------------------------------------------

pub use rc_encode_amf::abi::{
    amf_make_full_version, AMFGuid, AMFObject, AMFRate, AMFSize, AMFVariantStruct, FnAmfInit,
    FnAmfQueryVersion, FnBufferGetNative, FnBufferGetSize, FnCompInit, FnCompNoArg,
    FnCompQueryOutput, FnCompSubmitInput, FnContextCreateSurfaceFromDx11Native, FnContextInitDx11,
    FnContextTerminate, FnDataConvert, FnDataGetMemoryType, FnDataSetPts, FnFactoryCreateComponent,
    FnFactoryCreateContext, FnGetProperty, FnQueryInterface, FnRelease, FnSetProperty,
    AMF_ACCESS_DENIED, AMF_CODEC_NOT_SUPPORTED, AMF_DIRECTX_FAILED, AMF_DX11_0,
    AMF_ENCODER_NOT_PRESENT, AMF_EOF, AMF_FAIL, AMF_FULL_VERSION_1_4_24, AMF_FULL_VERSION_1_4_35,
    AMF_INPUT_FULL, AMF_INVALID_ARG, AMF_INVALID_RESOLUTION, AMF_MEMORY_DX11, AMF_MEMORY_HOST,
    AMF_MIN_SUPPORTED_VERSION, AMF_NEED_MORE_INPUT, AMF_NOT_SUPPORTED, AMF_NO_DEVICE, AMF_OK,
    AMF_OUT_OF_MEMORY, AMF_REPEAT, AMF_RESULT, AMF_SURFACE_FORMAT_NOT_SUPPORTED, AMF_SURFACE_NV12,
    AMF_VARIANT_BOOL, AMF_VARIANT_EMPTY, AMF_VARIANT_INT64, AMF_VARIANT_RATE, AMF_VARIANT_SIZE,
    IID_AMF_BUFFER, VTBL_BUFFER_GET_NATIVE, VTBL_BUFFER_GET_SIZE, VTBL_COMP_DRAIN, VTBL_COMP_FLUSH,
    VTBL_COMP_INIT, VTBL_COMP_QUERY_OUTPUT, VTBL_COMP_REINIT, VTBL_COMP_SUBMIT_INPUT,
    VTBL_COMP_TERMINATE, VTBL_CONTEXT_CREATE_SURFACE_FROM_DX11_NATIVE, VTBL_CONTEXT_INIT_DX11,
    VTBL_CONTEXT_TERMINATE, VTBL_DATA_CONVERT, VTBL_DATA_GET_MEMORY_TYPE, VTBL_DATA_GET_PTS,
    VTBL_DATA_SET_PTS, VTBL_FACTORY_CREATE_COMPONENT, VTBL_FACTORY_CREATE_CONTEXT,
    VTBL_IFACE_ACQUIRE, VTBL_IFACE_QUERY_INTERFACE, VTBL_IFACE_RELEASE, VTBL_PROP_GET_PROPERTY,
    VTBL_PROP_SET_PROPERTY,
};

// ---------------------------------------------------------------------------
// 基础标量与结构体补充（core/Platform.h、core/Variant.h）
// ---------------------------------------------------------------------------

/// `amf_bool`（`core/Platform.h:199-205`：C 下 `typedef amf_uint8 amf_bool`，C++ 下 `bool`，
/// Windows x64 下均为 1 字节；FFI 边界使用 `u8` 避免非 0/1 比特触发 Rust UB）。
pub type amf_bool = u8;
/// `amf_pts`（`core/Platform.h:212`：单位 100ns）。
pub type amf_pts = i64;
/// `AMF_SURFACE_FORMAT`（`core/Surface.h:50-82`）。
pub type AMF_SURFACE_FORMAT = i32;
/// `AMF_MEMORY_TYPE`（`core/Data.h:53-68`）。
pub type AMF_MEMORY_TYPE = i32;
/// `AMF_DATA_TYPE`（`core/Data.h:44-51`）。
pub type AMF_DATA_TYPE = i32;
/// `AMF_DX_VERSION`（`core/Data.h:71-78`）。
pub type AMF_DX_VERSION = i32;
/// `AMF_PLANE_TYPE`（`core/Plane.h:44-52`）。
pub type AMF_PLANE_TYPE = i32;
/// `AMF_FRAME_TYPE`（`core/Surface.h:112-144`）。
pub type AMF_FRAME_TYPE = i32;
/// `AMF_ACCELERATION_TYPE`（`components/ComponentCaps.h:46-52`）。
pub type AMF_ACCELERATION_TYPE = i32;

/// `AMFRect`（`core/Platform.h:234-244`，sizeof=16，align=4）。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AMFRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// 补充 `AMF_VARIANT_TYPE`（`core/Variant.h:55-79`）。
pub const AMF_VARIANT_DOUBLE: i32 = 3; // Variant.h:61
pub const AMF_VARIANT_RECT: i32 = 4; // Variant.h:63
pub const AMF_VARIANT_INTERFACE: i32 = 12; // Variant.h:72

// ---------------------------------------------------------------------------
// 补充结果码（core/Result.h:43-128，逐行核对枚举值）
// ---------------------------------------------------------------------------

pub const AMF_UNEXPECTED: AMF_RESULT = 2; // Result.h:49
pub const AMF_OUT_OF_RANGE: AMF_RESULT = 5; // Result.h:53
pub const AMF_INVALID_POINTER: AMF_RESULT = 7; // Result.h:56
pub const AMF_NO_INTERFACE: AMF_RESULT = 8; // Result.h:58
pub const AMF_NOT_IMPLEMENTED: AMF_RESULT = 9; // Result.h:59
pub const AMF_NOT_FOUND: AMF_RESULT = 11; // Result.h:61
pub const AMF_ALREADY_INITIALIZED: AMF_RESULT = 12; // Result.h:63
pub const AMF_NOT_INITIALIZED: AMF_RESULT = 13; // Result.h:64
pub const AMF_INVALID_FORMAT: AMF_RESULT = 14; // Result.h:66
pub const AMF_WRONG_STATE: AMF_RESULT = 15; // Result.h:68
pub const AMF_FILE_NOT_OPEN: AMF_RESULT = 16; // Result.h:69
pub const AMF_OPENCL_FAILED: AMF_RESULT = 19; // Result.h:77
pub const AMF_RESOLUTION_CHANGED: AMF_RESULT = 26; // Result.h:91（须 Drain/Terminate/Init）
pub const AMF_RESOLUTION_UPDATED: AMF_RESULT = 27; // Result.h:92（adaptive 模式新 ROI）
pub const AMF_INVALID_DATA_TYPE: AMF_RESULT = 28; // Result.h:95
pub const AMF_SURFACE_MUST_BE_SHARED: AMF_RESULT = 32; // Result.h:99
pub const AMF_DECODER_NOT_PRESENT: AMF_RESULT = 33; // Result.h:102
pub const AMF_DECODER_SURFACE_ALLOCATION_FAILED: AMF_RESULT = 34; // Result.h:103
/// 解码池无空闲表面（`core/Result.h:104`；官方头文件无 `AMF_DECODER_UVD_NO_FREE_SURFACES` 别名）。
pub const AMF_DECODER_NO_FREE_SURFACES: AMF_RESULT = 35; // Result.h:104
pub const AMF_VULKAN_FAILED: AMF_RESULT = 45; // Result.h:127

// ---------------------------------------------------------------------------
// 枚举常量（ComponentCaps.h、VideoDecoderUVD.h、Surface.h、Plane.h、Data.h）
// ---------------------------------------------------------------------------

/// `AMF_ACCELERATION_TYPE`（`components/ComponentCaps.h:46-52`）。
pub const AMF_ACCEL_NOT_SUPPORTED: AMF_ACCELERATION_TYPE = -1; // ComponentCaps.h:48
pub const AMF_ACCEL_HARDWARE: AMF_ACCELERATION_TYPE = 0; // ComponentCaps.h:49
pub const AMF_ACCEL_GPU: AMF_ACCELERATION_TYPE = 1; // ComponentCaps.h:50
pub const AMF_ACCEL_SOFTWARE: AMF_ACCELERATION_TYPE = 2; // ComponentCaps.h:51

/// `AMF_VIDEO_DECODER_MODE_ENUM`（`components/VideoDecoderUVD.h:58-63`），
/// 用于 `AMF_VIDEO_DECODER_REORDER_MODE`（`L"ReorderMode"`，`amf_int64`）。
pub const AMF_VIDEO_DECODER_MODE_REGULAR: i64 = 0; // VideoDecoderUVD.h:60 (DPB = ref + 1)
pub const AMF_VIDEO_DECODER_MODE_COMPLIANT: i64 = 1; // VideoDecoderUVD.h:61 (DPB up to 16)
pub const AMF_VIDEO_DECODER_MODE_LOW_LATENCY: i64 = 2; // VideoDecoderUVD.h:62 (DPB delay = 0)

/// `AMF_TIMESTAMP_MODE_ENUM`（`components/VideoDecoderUVD.h:64-69`），
/// 用于 `AMF_TIMESTAMP_MODE`（`L"TimestampMode"`，`amf_int64`）。
pub const AMF_TS_PRESENTATION: i64 = 0; // VideoDecoderUVD.h:66
pub const AMF_TS_SORT: i64 = 1; // VideoDecoderUVD.h:67
pub const AMF_TS_DECODE: i64 = 2; // VideoDecoderUVD.h:68

/// `AMF_PLANE_TYPE`（`core/Plane.h:44-52`）。
pub const AMF_PLANE_UNKNOWN: AMF_PLANE_TYPE = 0; // Plane.h:46
pub const AMF_PLANE_PACKED: AMF_PLANE_TYPE = 1; // Plane.h:47
pub const AMF_PLANE_Y: AMF_PLANE_TYPE = 2; // Plane.h:48
pub const AMF_PLANE_UV: AMF_PLANE_TYPE = 3; // Plane.h:49
pub const AMF_PLANE_U: AMF_PLANE_TYPE = 4; // Plane.h:50
pub const AMF_PLANE_V: AMF_PLANE_TYPE = 5; // Plane.h:51

/// `AMF_DATA_TYPE`（`core/Data.h:44-51`）。
pub const AMF_DATA_BUFFER: AMF_DATA_TYPE = 0; // Data.h:46
pub const AMF_DATA_SURFACE: AMF_DATA_TYPE = 1; // Data.h:47
pub const AMF_DATA_AUDIO_BUFFER: AMF_DATA_TYPE = 2; // Data.h:48

/// `AMF_MEMORY_TYPE` 补充（`core/Data.h:53-68`）。
pub const AMF_MEMORY_UNKNOWN: AMF_MEMORY_TYPE = 0; // Data.h:55
pub const AMF_MEMORY_DX9: AMF_MEMORY_TYPE = 2; // Data.h:57
pub const AMF_MEMORY_VULKAN: AMF_MEMORY_TYPE = 10; // Data.h:65
pub const AMF_MEMORY_DX12: AMF_MEMORY_TYPE = 11; // Data.h:66

/// `AMF_DX_VERSION` 补充（`core/Data.h:71-78`）。
pub const AMF_DX11_1: AMF_DX_VERSION = 111; // Data.h:76

/// `AMF_SURFACE_FORMAT` 补充（`core/Surface.h:50-82`）。
pub const AMF_SURFACE_UNKNOWN: AMF_SURFACE_FORMAT = 0; // Surface.h:52
pub const AMF_SURFACE_BGRA: AMF_SURFACE_FORMAT = 3; // Surface.h:55
pub const AMF_SURFACE_RGBA: AMF_SURFACE_FORMAT = 5; // Surface.h:57
pub const AMF_SURFACE_P010: AMF_SURFACE_FORMAT = 10; // Surface.h:62

/// `AMF_FRAME_TYPE` 常用值（`core/Surface.h:112-144`）。
pub const AMF_FRAME_UNKNOWN: AMF_FRAME_TYPE = -1; // Surface.h:125
pub const AMF_FRAME_PROGRESSIVE: AMF_FRAME_TYPE = 0; // Surface.h:126

// ---------------------------------------------------------------------------
// 编译期 ASCII → UTF-16 NUL 结尾宽字符串常量
// ---------------------------------------------------------------------------

/// 编译期把纯 ASCII 字面量编码为带末尾 `\0` 的 `[u16; N]`。
pub const fn ascii_to_wide_nul<const N: usize>(bytes: &[u8]) -> [u16; N] {
    assert!(bytes.len() + 1 == N, "wide buffer length must be len + 1");
    let mut out = [0u16; N];
    let mut i = 0;
    while i < bytes.len() {
        assert!(bytes[i] < 0x80, "only ASCII literals supported");
        out[i] = bytes[i] as u16;
        i += 1;
    }
    out[bytes.len()] = 0;
    out
}

macro_rules! wide_consts {
    ($($(#[$meta:meta])* $vis:vis $name:ident = $lit:literal;)*) => {
        $(
            $(#[$meta])*
            $vis const $name: &[u16] = &ascii_to_wide_nul::<{ $lit.len() + 1 }>($lit.as_bytes());
        )*
    };
}

wide_consts! {
    /// `AMF_DLL_NAME`（`core/Factory.h:111`：`L"amfrt64.dll"`）。
    pub AMF_DLL_NAME_W = "amfrt64.dll";
    /// H.264/AVC 解码组件 ID（`components/VideoDecoderUVD.h:47`）。
    pub AMF_VIDEO_DECODER_UVD_H264_AVC_W = "AMFVideoDecoderUVD_H264_AVC";
    /// H.265/HEVC 解码组件 ID（`components/VideoDecoderUVD.h:51`）。
    pub AMF_VIDEO_DECODER_HW_H265_HEVC_W = "AMFVideoDecoderHW_H265_HEVC";
    /// AV1 解码组件 ID（`components/VideoDecoderUVD.h:55`）。
    pub AMF_VIDEO_DECODER_HW_AV1_W = "AMFVideoDecoderHW_AV1";
}

/// 返回 `codec` 对应的官方 AMF 解码组件 ID（UTF-16 NUL 结尾，可直接传入 `CreateComponent`）。
pub const fn decoder_component_id_w(codec: Codec) -> &'static [u16] {
    match codec {
        Codec::H264 => AMF_VIDEO_DECODER_UVD_H264_AVC_W,
        Codec::Hevc => AMF_VIDEO_DECODER_HW_H265_HEVC_W,
        Codec::Av1 => AMF_VIDEO_DECODER_HW_AV1_W,
    }
}

/// 返回 `codec` 对应的官方 AMF 解码组件 ID（UTF-8 诊断字符串）。
pub const fn decoder_component_id_str(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "AMFVideoDecoderUVD_H264_AVC",
        Codec::Hevc => "AMFVideoDecoderHW_H265_HEVC",
        Codec::Av1 => "AMFVideoDecoderHW_AV1",
    }
}

// 解码器属性名（components/VideoDecoderUVD.h:71-135）
// 注：官方 `VideoDecoderUVD.h` **不定义** `AMF_VIDEO_DECODER_CAP_MAX_WIDTH` / `MAX_HEIGHT`，
// 最大宽高通过 `AMFCaps::GetOutputCaps` → `AMFIOCaps::GetWidthRange` / `GetHeightRange` 获取。
wide_consts! {
    pub AMF_VIDEO_DECODER_SURFACE_COPY_W = "SurfaceCopy"; // VideoDecoderUVD.h:71 (amf_bool)
    pub AMF_VIDEO_DECODER_EXTRADATA_W = "ExtraData"; // VideoDecoderUVD.h:72 (AMFBuffer*)
    pub AMF_VIDEO_DECODER_FRAME_RATE_W = "FrameRate"; // VideoDecoderUVD.h:73 (amf_double)
    pub AMF_TIMESTAMP_MODE_W = "TimestampMode"; // VideoDecoderUVD.h:74 (AMF_TIMESTAMP_MODE_ENUM)
    pub AMF_VIDEO_DECODER_ADAPTIVE_RESOLUTION_CHANGE_W = "AdaptiveResolutionChange"; // VideoDecoderUVD.h:77
    pub AMF_VIDEO_DECODER_ALLOC_SIZE_W = "AllocSize"; // VideoDecoderUVD.h:78 (AMFSize)
    pub AMF_VIDEO_DECODER_CURRENT_SIZE_W = "CurrentSize"; // VideoDecoderUVD.h:79 (AMFSize)
    pub AMF_VIDEO_DECODER_REORDER_MODE_W = "ReorderMode"; // VideoDecoderUVD.h:82 (AMF_VIDEO_DECODER_MODE_ENUM)
    pub AMF_VIDEO_DECODER_SURFACE_POOL_SIZE_W = "SurfacePoolSize"; // VideoDecoderUVD.h:83 (amf_int64)
    pub AMF_VIDEO_DECODER_DPB_SIZE_W = "DPBSize"; // VideoDecoderUVD.h:84 (amf_int64)
    pub AMF_VIDEO_DECODER_CAP_NUM_OF_STREAMS_W = "NumOfStreams"; // VideoDecoderUVD.h:89 (deprecated)
    pub AMF_VIDEO_DECODER_COLOR_TRANSFER_CHARACTERISTIC_W = "ColorTransferChar"; // VideoDecoderUVD.h:95
    pub AMF_VIDEO_DECODER_COLOR_PRIMARIES_W = "ColorPrimaries"; // VideoDecoderUVD.h:96
    pub AMF_VIDEO_DECODER_COLOR_MATRIX_COEFF_W = "ColorMatrixCoeff"; // VideoDecoderUVD.h:97
    pub AMF_VIDEO_DECODER_COLOR_RANGE_W = "ColorRange"; // VideoDecoderUVD.h:103
    pub AMF_VIDEO_DECODER_OUTPUT_TRANSFER_CHARACTERISTIC_W = "OutColorTransferChar"; // VideoDecoderUVD.h:109
    pub AMF_VIDEO_DECODER_OUTPUT_COLOR_PRIMARIES_W = "OutputColorPrimaries"; // VideoDecoderUVD.h:110
    pub AMF_VIDEO_DECODER_OUTPUT_COLOR_MATRIX_COEFF_W = "OutputColorMatrixCoeff"; // VideoDecoderUVD.h:111
    pub AMF_VIDEO_DECODER_LOW_LATENCY_W = "LowLatencyDecode"; // VideoDecoderUVD.h:114 (amf_bool)
    pub AMF_VIDEO_DECODER_OUTPUT_FORMAT_W = "OutputDecodeFormat"; // VideoDecoderUVD.h:127
    pub AMF_VIDEO_DECODER_CAP_SUPPORT_SMART_ACCESS_VIDEO_W = "SupportSmartAccessVideo"; // VideoDecoderUVD.h:129
    pub AMF_VIDEO_DECODER_CAP_NUM_OF_HW_INSTANCES_W = "NumOfHwDecoderInstances"; // VideoDecoderUVD.h:134
    pub AMF_SURFACE_TEXTURE_ARRAY_INDEX_W = "TextureArrayIndex"; // SwapChainDXGIDecode.cpp:388 (amf_int64)
}

// ---------------------------------------------------------------------------
// 接口 IID（AMFGuid）
// 注：官方 `components/ComponentCaps.h` 中 `AMFCaps` 与 `AMFIOCaps` 不声明 IID，
// 它们直接由 `AMFComponent::GetCaps` / `AMFCaps::GetInputCaps` / `AMFCaps::GetOutputCaps` 返回。
// ---------------------------------------------------------------------------

/// `AMFData` IID（`core/Data.h:101,126`：`a1159bf6-9104-4107-8eaa-c53d5dbac511`）。
pub const IID_AMF_DATA: AMFGuid = AMFGuid {
    data1: 0xa115_9bf6,
    data2: 0x9104,
    data3: 0x4107,
    data4: [0x8e, 0xaa, 0xc5, 0x3d, 0x5d, 0xba, 0xc5, 0x11],
};

/// `AMFSurface` IID（`core/Surface.h:189,249`：`3075dbe3-8718-4cfa-86fb-2114c0a5a451`）。
pub const IID_AMF_SURFACE: AMFGuid = AMFGuid {
    data1: 0x3075_dbe3,
    data2: 0x8718,
    data3: 0x4cfa,
    data4: [0x86, 0xfb, 0x21, 0x14, 0xc0, 0xa5, 0xa4, 0x51],
};

/// `AMFPlane` IID（`core/Plane.h:60,79`：`bede1aa6-d8fa-4625-9465-6c82c437712e`）。
pub const IID_AMF_PLANE: AMFGuid = AMFGuid {
    data1: 0xbede_1aa6,
    data2: 0xd8fa,
    data3: 0x4625,
    data4: [0x94, 0x65, 0x6c, 0x82, 0xc4, 0x37, 0x71, 0x2e],
};

/// `AMFComponent` IID（`components/Component.h:120,141`：`8b51e5e4-455d-4034-a746-de1bedc3c406`）。
pub const IID_AMF_COMPONENT: AMFGuid = AMFGuid {
    data1: 0x8b51_e5e4,
    data2: 0x455d,
    data3: 0x4034,
    data4: [0xa7, 0x46, 0xde, 0x1b, 0xed, 0xc3, 0xc4, 0x06],
};

/// `AMFContext` IID（`core/Context.h:57,263`：`a76a13f0-d80e-4fcc-b508-65d0b52ed9ee`）。
pub const IID_AMF_CONTEXT: AMFGuid = AMFGuid {
    data1: 0xa76a_13f0,
    data2: 0xd80e,
    data3: 0x4fcc,
    data4: [0xb5, 0x08, 0x65, 0xd0, 0xb5, 0x2e, 0xd9, 0xee],
};

// ---------------------------------------------------------------------------
// Vtable 槽位索引（x64 字节偏移 / 8，均经 clang C Vtbl + C++ MSVC VFTable 双重核对）
// ---------------------------------------------------------------------------

// AMFContextVtbl（core/Context.h:265-349，共 55 槽 / sizeof=440）
pub const VTBL_CONTEXT_GET_DX11_DEVICE: usize = 19; // offset 152 (Context.h:297)
pub const VTBL_CONTEXT_LOCK_DX11: usize = 20; // offset 160 (Context.h:298)
pub const VTBL_CONTEXT_UNLOCK_DX11: usize = 21; // offset 168 (Context.h:299)
pub const VTBL_CONTEXT_ALLOC_BUFFER: usize = 43; // offset 344 (Context.h:329)
pub const VTBL_CONTEXT_ALLOC_SURFACE: usize = 44; // offset 352 (Context.h:330)
pub const VTBL_CONTEXT_CREATE_BUFFER_FROM_HOST_NATIVE: usize = 46; // offset 368 (Context.h:335)

// AMFComponentVtbl（components/Component.h:144-192，共 28 槽 / sizeof=224）
// 槽 17..=23（Init/ReInit/Terminate/Drain/Flush/SubmitInput/QueryOutput）已从 rc_encode_amf::abi 复用。
pub const VTBL_COMP_GET_CONTEXT: usize = 24; // offset 192 (Component.h:187)
pub const VTBL_COMP_SET_OUTPUT_DATA_ALLOCATOR_CB: usize = 25; // offset 200 (Component.h:188)
pub const VTBL_COMP_GET_CAPS: usize = 26; // offset 208 (Component.h:190)
pub const VTBL_COMP_OPTIMIZE: usize = 27; // offset 216 (Component.h:191)

// AMFDataVtbl（core/Data.h:128-164，共 23 槽 / sizeof=184）
pub const VTBL_DATA_DUPLICATE: usize = 14; // offset 112 (Data.h:151)
pub const VTBL_DATA_INTEROP: usize = 16; // offset 128 (Data.h:153)
pub const VTBL_DATA_GET_DATA_TYPE: usize = 17; // offset 136 (Data.h:155)
pub const VTBL_DATA_IS_REUSABLE: usize = 18; // offset 144 (Data.h:157)
pub const VTBL_DATA_SET_DURATION: usize = 21; // offset 168 (Data.h:161)
pub const VTBL_DATA_GET_DURATION: usize = 22; // offset 176 (Data.h:162)

// AMFBufferVtbl（core/Buffer.h:160-206，共 28 槽 / sizeof=224）
// 槽 24（GetSize）与 25（GetNative）已从 rc_encode_amf::abi 复用。
pub const VTBL_BUFFER_SET_SIZE: usize = 23; // offset 184 (Buffer.h:198)

// AMFSurfaceVtbl（core/Surface.h:251-307，共 33 槽 / sizeof=264）
pub const VTBL_SURFACE_GET_FORMAT: usize = 23; // offset 184 (Surface.h:289)
pub const VTBL_SURFACE_GET_PLANES_COUNT: usize = 24; // offset 192 (Surface.h:292)
pub const VTBL_SURFACE_GET_PLANE_AT: usize = 25; // offset 200 (Surface.h:293)
pub const VTBL_SURFACE_GET_PLANE: usize = 26; // offset 208 (Surface.h:294)
pub const VTBL_SURFACE_GET_FRAME_TYPE: usize = 27; // offset 216 (Surface.h:296)
pub const VTBL_SURFACE_SET_FRAME_TYPE: usize = 28; // offset 224 (Surface.h:297)
pub const VTBL_SURFACE_SET_CROP: usize = 29; // offset 232 (Surface.h:299)
pub const VTBL_SURFACE_COPY_SURFACE_REGION: usize = 30; // offset 240 (Surface.h:300)
pub const VTBL_SURFACE_ADD_OBSERVER: usize = 31; // offset 248 (Surface.h:304)
pub const VTBL_SURFACE_REMOVE_OBSERVER: usize = 32; // offset 256 (Surface.h:305)

// AMFPlaneVtbl（core/Plane.h:81-100，共 13 槽 / sizeof=104）
pub const VTBL_PLANE_GET_TYPE: usize = 3; // offset 24 (Plane.h:89)
pub const VTBL_PLANE_GET_NATIVE: usize = 4; // offset 32 (Plane.h:90)
pub const VTBL_PLANE_GET_PIXEL_SIZE_IN_BYTES: usize = 5; // offset 40 (Plane.h:91)
pub const VTBL_PLANE_GET_OFFSET_X: usize = 6; // offset 48 (Plane.h:92)
pub const VTBL_PLANE_GET_OFFSET_Y: usize = 7; // offset 56 (Plane.h:93)
pub const VTBL_PLANE_GET_WIDTH: usize = 8; // offset 64 (Plane.h:94)
pub const VTBL_PLANE_GET_HEIGHT: usize = 9; // offset 72 (Plane.h:95)
pub const VTBL_PLANE_GET_HPITCH: usize = 10; // offset 80 (Plane.h:96)
pub const VTBL_PLANE_GET_VPITCH: usize = 11; // offset 88 (Plane.h:97)
pub const VTBL_PLANE_IS_TILED: usize = 12; // offset 96 (Plane.h:98)

// AMFCapsVtbl（components/ComponentCaps.h:135-159，共 16 槽 / sizeof=128）
pub const VTBL_CAPS_GET_ACCELERATION_TYPE: usize = 13; // offset 104 (ComponentCaps.h:156)
pub const VTBL_CAPS_GET_INPUT_CAPS: usize = 14; // offset 112 (ComponentCaps.h:157)
pub const VTBL_CAPS_GET_OUTPUT_CAPS: usize = 15; // offset 120 (ComponentCaps.h:158)

// AMFIOCapsVtbl（components/ComponentCaps.h:84-108，共 11 槽 / sizeof=88）
pub const VTBL_IOCAPS_GET_WIDTH_RANGE: usize = 3; // offset 24 (ComponentCaps.h:93)
pub const VTBL_IOCAPS_GET_HEIGHT_RANGE: usize = 4; // offset 32 (ComponentCaps.h:94)
pub const VTBL_IOCAPS_GET_VERT_ALIGN: usize = 5; // offset 40 (ComponentCaps.h:97)
pub const VTBL_IOCAPS_GET_NUM_OF_FORMATS: usize = 6; // offset 48 (ComponentCaps.h:100)
pub const VTBL_IOCAPS_GET_FORMAT_AT: usize = 7; // offset 56 (ComponentCaps.h:101)
pub const VTBL_IOCAPS_GET_NUM_OF_MEMORY_TYPES: usize = 8; // offset 64 (ComponentCaps.h:104)
pub const VTBL_IOCAPS_GET_MEMORY_TYPE_AT: usize = 9; // offset 72 (ComponentCaps.h:105)
pub const VTBL_IOCAPS_IS_INTERLACED_SUPPORTED: usize = 10; // offset 80 (ComponentCaps.h:107)

// ---------------------------------------------------------------------------
// 方法函数指针原型（全部 `AMF_STD_CALL` = `extern "system"`）
// ---------------------------------------------------------------------------

pub type FnAcquire = unsafe extern "system" fn(this: *mut AMFObject) -> i32;
pub type FnContextLock = unsafe extern "system" fn(this: *mut AMFObject) -> AMF_RESULT;

/// 从 `AMFVariantStruct` 读取 `AMF_VARIANT_SIZE`（不修改 `rc-encode-amf`）。
#[inline]
pub fn variant_as_size(var: &AMFVariantStruct) -> Option<AMFSize> {
    if var.var_type == AMF_VARIANT_SIZE {
        let width = i32::from_le_bytes(var.payload[0..4].try_into().ok()?);
        let height = i32::from_le_bytes(var.payload[4..8].try_into().ok()?);
        Some(AMFSize { width, height })
    } else {
        None
    }
}

pub type FnContextAllocBuffer = unsafe extern "system" fn(
    this: *mut AMFObject,
    mem_type: AMF_MEMORY_TYPE,
    size: usize,
    out_buffer: *mut *mut AMFObject,
) -> AMF_RESULT;

pub type FnContextAllocSurface = unsafe extern "system" fn(
    this: *mut AMFObject,
    mem_type: AMF_MEMORY_TYPE,
    format: AMF_SURFACE_FORMAT,
    width: i32,
    height: i32,
    out_surface: *mut *mut AMFObject,
) -> AMF_RESULT;

pub type FnCompReInit =
    unsafe extern "system" fn(this: *mut AMFObject, width: i32, height: i32) -> AMF_RESULT;
pub type FnCompGetContext = unsafe extern "system" fn(this: *mut AMFObject) -> *mut AMFObject;
pub type FnCompGetCaps =
    unsafe extern "system" fn(this: *mut AMFObject, out_caps: *mut *mut AMFObject) -> AMF_RESULT;

pub type FnDataGetDataType = unsafe extern "system" fn(this: *mut AMFObject) -> AMF_DATA_TYPE;
pub type FnDataIsReusable = unsafe extern "system" fn(this: *mut AMFObject) -> amf_bool;
pub type FnDataGetPts = unsafe extern "system" fn(this: *mut AMFObject) -> amf_pts;
pub type FnDataSetDuration = unsafe extern "system" fn(this: *mut AMFObject, duration: amf_pts);
pub type FnDataGetDuration = unsafe extern "system" fn(this: *mut AMFObject) -> amf_pts;

pub type FnBufferSetSize =
    unsafe extern "system" fn(this: *mut AMFObject, new_size: usize) -> AMF_RESULT;

pub type FnSurfaceGetFormat = unsafe extern "system" fn(this: *mut AMFObject) -> AMF_SURFACE_FORMAT;
pub type FnSurfaceGetPlanesCount = unsafe extern "system" fn(this: *mut AMFObject) -> usize;
pub type FnSurfaceGetPlaneAt =
    unsafe extern "system" fn(this: *mut AMFObject, index: usize) -> *mut AMFObject;
pub type FnSurfaceGetPlane =
    unsafe extern "system" fn(this: *mut AMFObject, plane_type: AMF_PLANE_TYPE) -> *mut AMFObject;
pub type FnSurfaceGetFrameType = unsafe extern "system" fn(this: *mut AMFObject) -> AMF_FRAME_TYPE;
pub type FnSurfaceSetFrameType =
    unsafe extern "system" fn(this: *mut AMFObject, frame_type: AMF_FRAME_TYPE);
pub type FnSurfaceSetCrop = unsafe extern "system" fn(
    this: *mut AMFObject,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> AMF_RESULT;
pub type FnSurfaceCopySurfaceRegion = unsafe extern "system" fn(
    this: *mut AMFObject,
    dest: *mut AMFObject,
    dst_x: i32,
    dst_y: i32,
    src_x: i32,
    src_y: i32,
    width: i32,
    height: i32,
) -> AMF_RESULT;

pub type FnPlaneGetType = unsafe extern "system" fn(this: *mut AMFObject) -> AMF_PLANE_TYPE;
pub type FnPlaneGetNative = unsafe extern "system" fn(this: *mut AMFObject) -> *mut c_void;
pub type FnPlaneGetI32 = unsafe extern "system" fn(this: *mut AMFObject) -> i32;
pub type FnPlaneIsTiled = unsafe extern "system" fn(this: *mut AMFObject) -> amf_bool;

pub type FnCapsGetAccelerationType =
    unsafe extern "system" fn(this: *mut AMFObject) -> AMF_ACCELERATION_TYPE;
pub type FnCapsGetIoCaps =
    unsafe extern "system" fn(this: *mut AMFObject, out_io_caps: *mut *mut AMFObject) -> AMF_RESULT;

pub type FnIoCapsGetRange =
    unsafe extern "system" fn(this: *mut AMFObject, min: *mut i32, max: *mut i32);
pub type FnIoCapsGetI32 = unsafe extern "system" fn(this: *mut AMFObject) -> i32;
pub type FnIoCapsGetFormatAt = unsafe extern "system" fn(
    this: *mut AMFObject,
    index: i32,
    format: *mut AMF_SURFACE_FORMAT,
    native: *mut amf_bool,
) -> AMF_RESULT;
pub type FnIoCapsGetMemoryTypeAt = unsafe extern "system" fn(
    this: *mut AMFObject,
    index: i32,
    mem_type: *mut AMF_MEMORY_TYPE,
    native: *mut amf_bool,
) -> AMF_RESULT;
pub type FnIoCapsIsInterlaced = unsafe extern "system" fn(this: *mut AMFObject) -> amf_bool;

// ---------------------------------------------------------------------------
// 完整 `#[repr(C)]` Vtable 结构镜像（按 AMF 接口继承链分层，编译期 `offset_of!` 锁定槽位）
// ---------------------------------------------------------------------------

/// `AMFInterface` 基类 Vtable 前缀（3 槽，`core/Interface.h`）。
#[repr(C)]
pub struct AMFInterfaceVtblBase {
    pub acquire: *const c_void,
    pub release: *const c_void,
    pub query_interface: *const c_void,
}

/// `AMFPropertyStorage` 基类 Vtable 前缀（13 槽，`core/PropertyStorage.h`）。
#[repr(C)]
pub struct AMFPropertyStorageVtblBase {
    pub iface: AMFInterfaceVtblBase,
    pub set_property: *const c_void,
    pub get_property: *const c_void,
    pub has_property: *const c_void,
    pub get_property_count: *const c_void,
    pub get_property_at: *const c_void,
    pub clear: *const c_void,
    pub add_to: *const c_void,
    pub copy_to: *const c_void,
    pub add_observer: *const c_void,
    pub remove_observer: *const c_void,
}

/// `AMFPropertyStorageEx` 基类 Vtable 前缀（17 槽，Win32 MSVC 顺序，`core/PropertyStorageEx.h`）。
#[repr(C)]
pub struct AMFPropertyStorageExVtblBase {
    pub prop: AMFPropertyStorageVtblBase,
    pub get_properties_info_count: *const c_void,
    pub get_property_info: *const c_void,
    pub get_property_info_at: *const c_void,
    pub validate_property: *const c_void,
}

/// `AMFData` 基类 Vtable 前缀（23 槽，`core/Data.h:128-164`）。
#[repr(C)]
pub struct AMFDataVtblBase {
    pub prop: AMFPropertyStorageVtblBase,
    pub get_memory_type: *const c_void,
    pub duplicate: *const c_void,
    pub convert: *const c_void,
    pub interop: *const c_void,
    pub get_data_type: *const c_void,
    pub is_reusable: *const c_void,
    pub set_pts: *const c_void,
    pub get_pts: *const c_void,
    pub set_duration: *const c_void,
    pub get_duration: *const c_void,
}

/// `AMFComponentVtbl` 精确 C 布局镜像（`components/Component.h:144-192`，28 槽）。
#[repr(C)]
pub struct AMFComponentVtblLayout {
    pub base: AMFPropertyStorageExVtblBase,
    pub init: *const c_void,
    pub re_init: *const c_void,
    pub terminate: *const c_void,
    pub drain: *const c_void,
    pub flush: *const c_void,
    pub submit_input: *const c_void,
    pub query_output: *const c_void,
    pub get_context: *const c_void,
    pub set_output_data_allocator_cb: *const c_void,
    pub get_caps: *const c_void,
    pub optimize: *const c_void,
}

/// `AMFSurfaceVtbl` 精确 C 布局镜像（`core/Surface.h:251-307`，33 槽）。
#[repr(C)]
pub struct AMFSurfaceVtblLayout {
    pub base: AMFDataVtblBase,
    pub get_format: *const c_void,
    pub get_planes_count: *const c_void,
    pub get_plane_at: *const c_void,
    pub get_plane: *const c_void,
    pub get_frame_type: *const c_void,
    pub set_frame_type: *const c_void,
    pub set_crop: *const c_void,
    pub copy_surface_region: *const c_void,
    pub add_observer_surface: *const c_void,
    pub remove_observer_surface: *const c_void,
}

/// `AMFPlaneVtbl` 精确 C 布局镜像（`core/Plane.h:81-100`，13 槽）。
#[repr(C)]
pub struct AMFPlaneVtblLayout {
    pub base: AMFInterfaceVtblBase,
    pub get_type: *const c_void,
    pub get_native: *const c_void,
    pub get_pixel_size_in_bytes: *const c_void,
    pub get_offset_x: *const c_void,
    pub get_offset_y: *const c_void,
    pub get_width: *const c_void,
    pub get_height: *const c_void,
    pub get_hpitch: *const c_void,
    pub get_vpitch: *const c_void,
    pub is_tiled: *const c_void,
}

/// `AMFCapsVtbl` 精确 C 布局镜像（`components/ComponentCaps.h:135-159`，16 槽）。
#[repr(C)]
pub struct AMFCapsVtblLayout {
    pub base: AMFPropertyStorageVtblBase,
    pub get_acceleration_type: *const c_void,
    pub get_input_caps: *const c_void,
    pub get_output_caps: *const c_void,
}

/// `AMFIOCapsVtbl` 精确 C 布局镜像（`components/ComponentCaps.h:84-108`，11 槽）。
#[repr(C)]
pub struct AMFIOCapsVtblLayout {
    pub base: AMFInterfaceVtblBase,
    pub get_width_range: *const c_void,
    pub get_height_range: *const c_void,
    pub get_vert_align: *const c_void,
    pub get_num_of_formats: *const c_void,
    pub get_format_at: *const c_void,
    pub get_num_of_memory_types: *const c_void,
    pub get_memory_type_at: *const c_void,
    pub is_interlaced_supported: *const c_void,
}

/// `AMFBufferVtbl` 精确 C 布局镜像（`core/Buffer.h:160-206`，28 槽）。
#[repr(C)]
pub struct AMFBufferVtblLayout {
    pub base: AMFDataVtblBase,
    pub set_size: *const c_void,
    pub get_size: *const c_void,
    pub get_native: *const c_void,
    pub add_observer_buffer: *const c_void,
    pub remove_observer_buffer: *const c_void,
}

/// `AMFContextVtbl` 精确 C 布局镜像（`core/Context.h:265-349`，55 槽）。
#[repr(C)]
pub struct AMFContextVtblLayout {
    pub base: AMFPropertyStorageVtblBase,
    pub terminate: *const c_void,
    pub dx9: [*const c_void; 4],
    pub init_dx11: *const c_void,
    pub get_dx11_device: *const c_void,
    pub lock_dx11: *const c_void,
    pub unlock_dx11: *const c_void,
    pub opencl_gl_xv_gralloc: [*const c_void; 21],
    pub alloc_buffer: *const c_void,
    pub alloc_surface: *const c_void,
    pub alloc_audio_buffer: *const c_void,
    pub create_buffer_from_host_native: *const c_void,
    pub create_surface_from_host_native: *const c_void,
    pub create_surface_from_dx9_native: *const c_void,
    pub create_surface_from_dx11_native: *const c_void,
    pub other_native_and_compute: [*const c_void; 5],
}

// ---------------------------------------------------------------------------
// Vtable 调用辅助
// ---------------------------------------------------------------------------

/// 从 `AMFObject` 的 Vtable 取出指定槽位的函数指针。
///
/// # Safety
/// - `obj` 必须是非空、有效的 AMF COM-style 接口对象；
/// - `slot` 必须在该对象接口 Vtable 合法范围内；
/// - `T` 必须与该槽位实际函数签名（含 `extern "system"` 调用约定）严格一致。
#[inline]
pub unsafe fn vtbl_fn<T: Copy>(obj: *mut AMFObject, slot: usize) -> T {
    debug_assert_eq!(size_of::<T>(), size_of::<*const c_void>());
    // SAFETY: 调用方保证 `obj` 与 `(*obj).vtbl.add(slot)` 均有效。
    let fptr = unsafe { *((*obj).vtbl.add(slot)) };
    // SAFETY: 调用方保证 `T` 是与 `*const c_void` 同尺寸的函数指针类型。
    unsafe { std::mem::transmute_copy(&fptr) }
}

/// 调用 `AMFInterface::Release`（空指针静默跳过）。
///
/// # Safety
/// 若 `obj` 非空，必须是合法的 `AMFInterface` 派生对象指针且本次释放合法。
#[inline]
pub unsafe fn amf_release(obj: *mut AMFObject) {
    if !obj.is_null() {
        // SAFETY: 所有 `AMFInterface` 派生对象槽位 1 均为 `Release`。
        let f: FnRelease = unsafe { vtbl_fn(obj, VTBL_IFACE_RELEASE) };
        let _ = unsafe { f(obj) };
    }
}

/// 调用 `AMFComponent::GetCaps`。
/// # Safety
/// `comp` 必须为有效 `AMFComponent*`，`out_caps` 为有效输出槽。
#[inline]
pub unsafe fn amf_comp_get_caps(comp: *mut AMFObject, out_caps: *mut *mut AMFObject) -> AMF_RESULT {
    // SAFETY: `comp` 为 `AMFComponent*`，槽 26 为 `GetCaps`。
    let f: FnCompGetCaps = unsafe { vtbl_fn(comp, VTBL_COMP_GET_CAPS) };
    unsafe { f(comp, out_caps) }
}

/// 调用 `AMFComponent::Flush`。
/// # Safety
/// `comp` 必须为有效 `AMFComponent*`。
#[inline]
pub unsafe fn amf_comp_flush(comp: *mut AMFObject) -> AMF_RESULT {
    // SAFETY: `comp` 为 `AMFComponent*`，槽 21 为 `Flush`。
    let f: FnCompNoArg = unsafe { vtbl_fn(comp, VTBL_COMP_FLUSH) };
    unsafe { f(comp) }
}

/// 调用 `AMFComponent::Drain`。
/// # Safety
/// `comp` 必须为有效 `AMFComponent*`。
#[inline]
pub unsafe fn amf_comp_drain(comp: *mut AMFObject) -> AMF_RESULT {
    // SAFETY: `comp` 为 `AMFComponent*`，槽 20 为 `Drain`。
    let f: FnCompNoArg = unsafe { vtbl_fn(comp, VTBL_COMP_DRAIN) };
    unsafe { f(comp) }
}

/// 调用 `AMFComponent::ReInit`。
/// # Safety
/// `comp` 必须为有效 `AMFComponent*`。
#[inline]
pub unsafe fn amf_comp_reinit(comp: *mut AMFObject, width: i32, height: i32) -> AMF_RESULT {
    // SAFETY: `comp` 为 `AMFComponent*`，槽 18 为 `ReInit`。
    let f: FnCompReInit = unsafe { vtbl_fn(comp, VTBL_COMP_REINIT) };
    unsafe { f(comp, width, height) }
}

/// 调用 `AMFComponent::Terminate`。
/// # Safety
/// `comp` 必须为有效 `AMFComponent*`。
#[inline]
pub unsafe fn amf_comp_terminate(comp: *mut AMFObject) -> AMF_RESULT {
    // SAFETY: `comp` 为 `AMFComponent*`，槽 19 为 `Terminate`。
    let f: FnCompNoArg = unsafe { vtbl_fn(comp, VTBL_COMP_TERMINATE) };
    unsafe { f(comp) }
}

// ---------------------------------------------------------------------------
// 编译期 ABI 尺寸 / 对齐 / 槽位偏移断言
// ---------------------------------------------------------------------------

const PTR_SIZE: usize = size_of::<*const c_void>();

macro_rules! assert_vtbl_slots {
    ($ty:ty, $total:expr, $( $field:ident => $slot:expr ),* $(,)?) => {
        assert!(size_of::<$ty>() == $total * PTR_SIZE);
        $( assert!(offset_of!($ty, $field) == $slot * PTR_SIZE); )*
    };
}

const _: () = {
    assert!(size_of::<AMFGuid>() == 16 && align_of::<AMFGuid>() == 4);
    assert!(size_of::<AMFSize>() == 8 && size_of::<AMFRate>() == 8);
    assert!(size_of::<AMFRect>() == 16 && align_of::<AMFRect>() == 4);
    assert!(offset_of!(AMFRect, left) == 0 && offset_of!(AMFRect, top) == 4);
    assert!(offset_of!(AMFRect, right) == 8 && offset_of!(AMFRect, bottom) == 12);
    assert!(size_of::<AMFVariantStruct>() == 24 && align_of::<AMFVariantStruct>() == 8);
    assert!(size_of::<amf_bool>() == 1);

    assert_vtbl_slots!(AMFComponentVtblLayout, 28,
        init => VTBL_COMP_INIT, re_init => VTBL_COMP_REINIT,
        terminate => VTBL_COMP_TERMINATE, drain => VTBL_COMP_DRAIN,
        flush => VTBL_COMP_FLUSH, submit_input => VTBL_COMP_SUBMIT_INPUT,
        query_output => VTBL_COMP_QUERY_OUTPUT, get_context => VTBL_COMP_GET_CONTEXT,
        get_caps => VTBL_COMP_GET_CAPS, optimize => VTBL_COMP_OPTIMIZE);
    assert_vtbl_slots!(AMFDataVtblBase, 23,
        get_memory_type => VTBL_DATA_GET_MEMORY_TYPE,
        get_data_type => VTBL_DATA_GET_DATA_TYPE,
        set_pts => VTBL_DATA_SET_PTS,
        get_pts => VTBL_DATA_GET_PTS);
    assert_vtbl_slots!(AMFSurfaceVtblLayout, 33,
        get_format => VTBL_SURFACE_GET_FORMAT, get_planes_count => VTBL_SURFACE_GET_PLANES_COUNT,
        get_plane_at => VTBL_SURFACE_GET_PLANE_AT, get_plane => VTBL_SURFACE_GET_PLANE,
        set_crop => VTBL_SURFACE_SET_CROP, copy_surface_region => VTBL_SURFACE_COPY_SURFACE_REGION);
    assert_vtbl_slots!(AMFPlaneVtblLayout, 13,
        get_type => VTBL_PLANE_GET_TYPE, get_native => VTBL_PLANE_GET_NATIVE,
        get_offset_x => VTBL_PLANE_GET_OFFSET_X, get_offset_y => VTBL_PLANE_GET_OFFSET_Y,
        get_width => VTBL_PLANE_GET_WIDTH, get_height => VTBL_PLANE_GET_HEIGHT,
        get_hpitch => VTBL_PLANE_GET_HPITCH, get_vpitch => VTBL_PLANE_GET_VPITCH,
        is_tiled => VTBL_PLANE_IS_TILED);
    assert_vtbl_slots!(AMFCapsVtblLayout, 16,
        get_acceleration_type => VTBL_CAPS_GET_ACCELERATION_TYPE,
        get_input_caps => VTBL_CAPS_GET_INPUT_CAPS,
        get_output_caps => VTBL_CAPS_GET_OUTPUT_CAPS);
    assert_vtbl_slots!(AMFIOCapsVtblLayout, 11,
        get_width_range => VTBL_IOCAPS_GET_WIDTH_RANGE,
        get_height_range => VTBL_IOCAPS_GET_HEIGHT_RANGE,
        get_vert_align => VTBL_IOCAPS_GET_VERT_ALIGN,
        get_num_of_formats => VTBL_IOCAPS_GET_NUM_OF_FORMATS,
        get_format_at => VTBL_IOCAPS_GET_FORMAT_AT,
        get_num_of_memory_types => VTBL_IOCAPS_GET_NUM_OF_MEMORY_TYPES,
        get_memory_type_at => VTBL_IOCAPS_GET_MEMORY_TYPE_AT,
        is_interlaced_supported => VTBL_IOCAPS_IS_INTERLACED_SUPPORTED);
    assert_vtbl_slots!(AMFBufferVtblLayout, 28,
        set_size => VTBL_BUFFER_SET_SIZE, get_size => VTBL_BUFFER_GET_SIZE,
        get_native => VTBL_BUFFER_GET_NATIVE);
    assert_vtbl_slots!(AMFContextVtblLayout, 55,
        terminate => VTBL_CONTEXT_TERMINATE, init_dx11 => VTBL_CONTEXT_INIT_DX11,
        get_dx11_device => VTBL_CONTEXT_GET_DX11_DEVICE,
        alloc_buffer => VTBL_CONTEXT_ALLOC_BUFFER, alloc_surface => VTBL_CONTEXT_ALLOC_SURFACE,
        create_surface_from_dx11_native => VTBL_CONTEXT_CREATE_SURFACE_FROM_DX11_NATIVE);
};
