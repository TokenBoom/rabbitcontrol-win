//! oneVPL 解码侧 Windows x64 C ABI。
//!
//! 公共类型/常量/函数指针复用 [`rc_encode_vpl::abi`]（编码侧已用 clang 记录布局核对）；
//! 本文件只新增解码需要而编码侧缺失的部分，并对照 oneVPL 权威头文件
//! （`mfxstructures.h` / `mfxvideo.h` / `mfxdefs.h` / `mfxcommon.h` / `mfxdispatcher.h` / `mfxmemory.h`）
//! 逐字段推算偏移，用 `const` 断言固化（仅 64 位目标）：
//!
//! - `mfxInfoMFX` 联合体的解码分支（偏移 110 起，总长仍为 136）；
//! - `mfxFrameSurfaceInterface` 函数表（`mfxstructures.h`，`MFX_PACK_BEGIN_STRUCT_W_PTR` = pack 8）；
//! - `mfxExtendedDeviceId`（pack 4）、`mfxImplDescription` 前缀至 `Dec`、`mfxDecoderDescription` 嵌套结构；
//! - 解码函数指针类型、状态码/资源类型/IOPattern 等补充常量。

#![allow(missing_docs, non_camel_case_types, non_snake_case, dead_code)]

use std::ffi::c_void;

pub use rc_encode_vpl::abi::{
    mfxBitstream, mfxConfig, mfxExtBuffer, mfxFrameAllocRequest, mfxFrameData, mfxFrameInfo,
    mfxFrameSurface1, mfxHDL, mfxHDLPair, mfxIMPL, mfxInitParam, mfxLoader, mfxMemId, mfxSession,
    mfxStatus, mfxSyncPoint, mfxVariant, mfxVersion, mfx_struct_version, FnMfxClose,
    FnMfxCreateConfig, FnMfxCreateSession, FnMfxInitEx, FnMfxLoad, FnMfxSetConfigFilterProperty,
    FnMfxUnload, FnMfxVideoCoreSetHandle, FnMfxVideoCoreSyncOperation, MFX_ACCEL_MODE_VIA_D3D11,
    MFX_BITSTREAM_COMPLETE_FRAME, MFX_CHROMAFORMAT_YUV420, MFX_CODEC_AV1, MFX_CODEC_AVC,
    MFX_CODEC_HEVC, MFX_ERR_ABORTED, MFX_ERR_DEVICE_FAILED, MFX_ERR_DEVICE_LOST, MFX_ERR_GPU_HANG,
    MFX_ERR_INCOMPATIBLE_VIDEO_PARAM, MFX_ERR_INVALID_HANDLE, MFX_ERR_INVALID_VIDEO_PARAM,
    MFX_ERR_LOCK_MEMORY, MFX_ERR_MEMORY_ALLOC, MFX_ERR_MORE_BITSTREAM, MFX_ERR_MORE_DATA,
    MFX_ERR_MORE_SURFACE, MFX_ERR_NONE, MFX_ERR_NOT_ENOUGH_BUFFER, MFX_ERR_NOT_FOUND,
    MFX_ERR_NOT_INITIALIZED, MFX_ERR_NULL_PTR, MFX_ERR_UNDEFINED_BEHAVIOR, MFX_ERR_UNKNOWN,
    MFX_ERR_UNSUPPORTED, MFX_FOURCC_NV12, MFX_HANDLE_D3D11_DEVICE, MFX_IMPL_TYPE_HARDWARE,
    MFX_PICSTRUCT_PROGRESSIVE, MFX_WRN_DEVICE_BUSY, MFX_WRN_INCOMPATIBLE_VIDEO_PARAM,
    MFX_WRN_IN_EXECUTION, MFX_WRN_OUT_OF_RANGE, MFX_WRN_PARTIAL_ACCELERATION,
    MFX_WRN_VALUE_NOT_CHANGED, MFX_WRN_VIDEO_PARAM_CHANGED,
};

/// 从 `mfxStructVersion` 打包值（`MFX_STRUCT_VERSION(MAJOR, MINOR) = (MAJOR << 8) | MINOR`）
/// 提取主版本号 `Major`（见 `mfxdefs.h`）。
#[inline]
pub const fn struct_version_major(version: u16) -> u8 {
    (version >> 8) as u8
}

// ---------------------------------------------------------------------------
// 补充常量（mfxdefs.h / mfxstructures.h / mfxcommon.h）
// ---------------------------------------------------------------------------

pub const MFX_ERR_REALLOC_SURFACE: mfxStatus = -22;
pub const MFX_ERR_RESOURCE_MAPPED: mfxStatus = -23;
pub const MFX_ERR_NOT_IMPLEMENTED: mfxStatus = -24;
pub const MFX_ERR_MORE_EXTBUFFER: mfxStatus = -25;
pub const MFX_WRN_FILTER_SKIPPED: mfxStatus = 10;
pub const MFX_ERR_NONE_PARTIAL_OUTPUT: mfxStatus = 12;
pub const MFX_WRN_ALLOC_TIMEOUT_EXPIRED: mfxStatus = 13;

/// `MFX_IOPATTERN_OUT_VIDEO_MEMORY`（`mfxstructures.h`）。
pub const MFX_IOPATTERN_OUT_VIDEO_MEMORY: u16 = 0x10;
/// `MFX_BITSTREAM_EOS`。
pub const MFX_BITSTREAM_EOS: u16 = 0x0002;

/// `mfxResourceType`（`mfxcommon.h`）。
pub type mfxResourceType = u32;
pub const MFX_RESOURCE_SYSTEM_SURFACE: mfxResourceType = 1;
pub const MFX_RESOURCE_DX11_TEXTURE: mfxResourceType = 5;

/// `mfxImplType`（`mfxcommon.h`）值为 `MFX_IMPL_TYPE_HARDWARE`（复用的 `u32` 常量）。
pub type mfxImplType = u32;

/// `mfxImplCapsDeliveryFormat`（`mfxcommon.h`）。
pub const MFX_IMPLCAPS_IMPLDESCSTRUCTURE: u32 = 1;
pub const MFX_IMPLCAPS_IMPLEMENTEDFUNCTIONS: u32 = 2;
pub const MFX_IMPLCAPS_IMPLPATH: u32 = 3;
pub const MFX_IMPLCAPS_DEVICE_ID_EXTENDED: u32 = 4;

/// `mfxMemoryFlags`（`mfxstructures.h`）。
pub const MFX_MAP_READ: u32 = 0x1;
pub const MFX_MAP_WRITE: u32 = 0x2;
pub const MFX_MAP_NOWAIT: u32 = 0x10;

/// `mfxHandleType` 在 C 中为 enum（`int`）。
pub type mfxHandleType = i32;

/// `MFX_PROFILE_*`（`mfxstructures.h`）。
pub const MFX_PROFILE_AVC_BASELINE: u16 = 66;
pub const MFX_PROFILE_AVC_MAIN: u16 = 77;
pub const MFX_PROFILE_AVC_HIGH: u16 = 100;
pub const MFX_PROFILE_HEVC_MAIN: u16 = 1;
pub const MFX_PROFILE_HEVC_MAIN10: u16 = 2;
pub const MFX_PROFILE_AV1_MAIN: u16 = 1;

/// `MFX_IMPL_NAME_LEN` / `MFX_STRFIELD_LEN`（`mfxcommon.h`）。
pub const MFX_IMPL_NAME_LEN: usize = 32;
pub const MFX_STRFIELD_LEN: usize = 128;

// ---------------------------------------------------------------------------
// 解码视图的 mfxVideoParam / mfxInfoMFX
// ---------------------------------------------------------------------------

/// `mfxInfoMFX` 解码分支（sizeof=136, align=4）。联合体自偏移 110 起，与编码分支共用存储。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct mfxInfoMFXDec {
    pub reserved: [u32; 7],
    pub LowPower: u16,
    pub BRCParamMultiplier: u16,
    pub FrameInfo: mfxFrameInfo,
    pub CodecId: u32,
    pub CodecProfile: u16,
    pub CodecLevel: u16,
    pub NumThread: u16,
    /// 仅 AVC/HEVC：按解码序输出。
    pub DecodedOrder: u16,
    pub ExtendedPicStruct: u16,
    pub TimeStampCalc: u16,
    pub SliceGroupsPresent: u16,
    pub MaxDecFrameBuffering: u16,
    pub EnableReallocRequest: u16,
    pub FilmGrain: u16,
    pub IgnoreLevelConstrain: u16,
    pub SkipOutput: u16,
    pub reserved2: [u16; 4],
}

/// `mfxVideoParam`（解码视图，sizeof=208, align=8；与编码侧 `mfxVideoParam` 同布局，仅 `mfx` 分支不同）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct mfxVideoParamDec {
    pub AllocId: u32,
    pub reserved: [u32; 2],
    pub reserved3: u16,
    pub AsyncDepth: u16,
    pub mfx: mfxInfoMFXDec,
    /// `mfxInfoVPP` 比 `mfxInfoMFX` 长出的 32 字节联合体尾部。
    pub _vpp_union_pad: [u32; 8],
    pub Protected: u16,
    pub IOPattern: u16,
    pub _pad_ext: u32,
    pub ExtParam: *mut *mut mfxExtBuffer,
    pub NumExtParam: u16,
    pub reserved2: u16,
    pub _pad_tail: u32,
}

impl Default for mfxVideoParamDec {
    fn default() -> Self {
        Self {
            AllocId: 0,
            reserved: [0; 2],
            reserved3: 0,
            AsyncDepth: 0,
            mfx: mfxInfoMFXDec::default(),
            _vpp_union_pad: [0; 8],
            Protected: 0,
            IOPattern: 0,
            _pad_ext: 0,
            ExtParam: std::ptr::null_mut(),
            NumExtParam: 0,
            reserved2: 0,
            _pad_tail: 0,
        }
    }
}

impl mfxVideoParamDec {
    /// 能力探测用的最小合法解码参数：NV12 / 4:2:0 / 8bit / 渐进 / 视频内存输出。
    pub fn probe_params(codec_id: u32, width: u16, height: u16) -> Self {
        let mut p = Self {
            AsyncDepth: 1,
            IOPattern: MFX_IOPATTERN_OUT_VIDEO_MEMORY,
            ..Self::default()
        };
        p.mfx.CodecId = codec_id;
        let fi = &mut p.mfx.FrameInfo;
        fi.FourCC = MFX_FOURCC_NV12;
        fi.ChromaFormat = MFX_CHROMAFORMAT_YUV420;
        fi.BitDepthLuma = 8;
        fi.BitDepthChroma = 8;
        fi.Width = width;
        fi.Height = height;
        fi.CropW = width;
        fi.CropH = height;
        fi.PicStruct = MFX_PICSTRUCT_PROGRESSIVE;
        fi.FrameRateExtN = 60;
        fi.FrameRateExtD = 1;
        p
    }
}

// ---------------------------------------------------------------------------
// mfxFrameSurfaceInterface（mfxstructures.h，pack 8）
// ---------------------------------------------------------------------------

/// `mfxGUID`（16 字节）。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct mfxGUID {
    pub Data: [u8; 16],
}

pub type FnSurfAddRef = unsafe extern "C" fn(surface: *mut mfxFrameSurface1) -> mfxStatus;
pub type FnSurfRelease = unsafe extern "C" fn(surface: *mut mfxFrameSurface1) -> mfxStatus;
pub type FnSurfGetRefCounter =
    unsafe extern "C" fn(surface: *mut mfxFrameSurface1, counter: *mut u32) -> mfxStatus;
pub type FnSurfMap = unsafe extern "C" fn(surface: *mut mfxFrameSurface1, flags: u32) -> mfxStatus;
pub type FnSurfUnmap = unsafe extern "C" fn(surface: *mut mfxFrameSurface1) -> mfxStatus;
pub type FnSurfGetNativeHandle = unsafe extern "C" fn(
    surface: *mut mfxFrameSurface1,
    resource: *mut mfxHDL,
    resource_type: *mut mfxResourceType,
) -> mfxStatus;
pub type FnSurfGetDeviceHandle = unsafe extern "C" fn(
    surface: *mut mfxFrameSurface1,
    device_handle: *mut mfxHDL,
    device_type: *mut mfxHandleType,
) -> mfxStatus;
pub type FnSurfSynchronize =
    unsafe extern "C" fn(surface: *mut mfxFrameSurface1, wait: u32) -> mfxStatus;
pub type FnSurfOnComplete = unsafe extern "C" fn(sts: mfxStatus);
pub type FnSurfQueryInterface = unsafe extern "C" fn(
    surface: *mut mfxFrameSurface1,
    guid: mfxGUID,
    iface: *mut mfxHDL,
) -> mfxStatus;

/// `mfxFrameSurfaceInterface`（sizeof=112, align=8；非 `ONEVPL_EXPERIMENTAL` 布局，尾部 `reserved2[2]`）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct mfxFrameSurfaceInterface {
    pub Context: mfxHDL,
    pub Version: u16,
    pub reserved1: [u16; 3],
    pub AddRef: Option<FnSurfAddRef>,
    pub Release: Option<FnSurfRelease>,
    pub GetRefCounter: Option<FnSurfGetRefCounter>,
    pub Map: Option<FnSurfMap>,
    pub Unmap: Option<FnSurfUnmap>,
    pub GetNativeHandle: Option<FnSurfGetNativeHandle>,
    pub GetDeviceHandle: Option<FnSurfGetDeviceHandle>,
    pub Synchronize: Option<FnSurfSynchronize>,
    pub OnComplete: Option<FnSurfOnComplete>,
    pub QueryInterface: Option<FnSurfQueryInterface>,
    pub reserved2: [mfxHDL; 2],
}

/// 把 `mfxFrameSurface1::FrameInterface`（编码侧声明为 `*mut c_void`）按解码视图转型。
///
/// 仅做指针转型，不解引用；调用方解引用前须保证 `surface` 有效且来自 oneVPL。
#[inline]
pub fn frame_interface_of(surface: &mfxFrameSurface1) -> *mut mfxFrameSurfaceInterface {
    surface.FrameInterface.cast()
}

// ---------------------------------------------------------------------------
// 设备 / 实现描述（mfxcommon.h，仅到 `Dec` 为止的前缀）
// ---------------------------------------------------------------------------

/// `mfxExtendedDeviceId`（sizeof=196, align=4；pack 4）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct mfxExtendedDeviceId {
    pub Version: u16,
    pub VendorID: u16,
    pub DeviceID: u16,
    pub PCIDomain: u32,
    pub PCIBus: u32,
    pub PCIDevice: u32,
    pub PCIFunction: u32,
    pub DeviceLUID: [u8; 8],
    pub LUIDDeviceNodeMask: u32,
    pub LUIDValid: u32,
    pub DRMRenderNodeNum: u32,
    pub DRMPrimaryNodeNum: u32,
    pub RevisionID: u16,
    pub reserved1: [u8; 18],
    pub DeviceName: [u8; MFX_STRFIELD_LEN],
}

/// `mfxDeviceDescription`（sizeof=160, align=8）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct mfxDeviceDescription {
    pub Version: u16,
    pub reserved: [u16; 6],
    pub MediaAdapterType: u16,
    pub DeviceID: [u8; MFX_STRFIELD_LEN],
    pub NumSubDevices: u16,
    pub SubDevices: *mut c_void,
}

/// `mfxDecoderDescription::decoder::decprofile::decmemdesc`（sizeof=56, align=8）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct mfxDecMemDesc {
    pub MemHandleType: mfxResourceType,
    pub Width: mfxRange32U,
    pub Height: mfxRange32U,
    pub reserved: [u16; 7],
    pub NumColorFormats: u16,
    pub ColorFormats: *mut u32,
}

/// `mfxDecoderDescription::decoder::decprofile`（sizeof=32, align=8）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct mfxDecProfileDesc {
    pub Profile: u32,
    pub reserved: [u16; 7],
    pub NumMemTypes: u16,
    pub MemDesc: *mut mfxDecMemDesc,
}

/// `mfxDecoderDescription::decoder`（sizeof=32, align=8；非 `ONEVPL_EXPERIMENTAL` 布局）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct mfxDecCodecDesc {
    pub CodecID: u32,
    pub reserved: [u16; 8],
    pub MaxcodecLevel: u16,
    pub NumProfiles: u16,
    pub Profiles: *mut mfxDecProfileDesc,
}

/// `mfxDecoderDescription`（sizeof=32, align=8）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct mfxDecoderDescription {
    pub Version: u16,
    pub reserved: [u16; 7],
    pub NumCodecs: u16,
    pub Codecs: *mut mfxDecCodecDesc,
}

/// `mfxRange32U`（12 字节）。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct mfxRange32U {
    pub Min: u32,
    pub Max: u32,
    pub Step: u32,
}

/// `mfxImplDescription` 前缀（`Version` … `Dec`）。`Enc`/`VPP`/尾部字段不需要，**只能经指针读取，
/// 不得按值构造或复制整个结构**（故不派生 `Copy`/`Clone`）。
#[repr(C)]
pub struct mfxImplDescriptionHead {
    pub Version: u16,
    pub Impl: mfxImplType,
    pub AccelerationMode: u32,
    pub ApiVersion: mfxVersion,
    pub ImplName: [u8; MFX_IMPL_NAME_LEN],
    pub License: [u8; MFX_STRFIELD_LEN],
    pub Keywords: [u8; MFX_STRFIELD_LEN],
    pub VendorID: u32,
    pub VendorImplID: u32,
    pub Dev: mfxDeviceDescription,
    pub Dec: mfxDecoderDescription,
}

// ---------------------------------------------------------------------------
// 动态导出函数类型（解码 / dispatcher 补充）
// ---------------------------------------------------------------------------

pub type FnMfxVideoDecodeQuery = unsafe extern "C" fn(
    session: mfxSession,
    in_par: *mut mfxVideoParamDec,
    out_par: *mut mfxVideoParamDec,
) -> mfxStatus;
pub type FnMfxVideoDecodeDecodeHeader = unsafe extern "C" fn(
    session: mfxSession,
    bs: *mut mfxBitstream,
    par: *mut mfxVideoParamDec,
) -> mfxStatus;
pub type FnMfxVideoDecodeQueryIOSurf = unsafe extern "C" fn(
    session: mfxSession,
    par: *mut mfxVideoParamDec,
    request: *mut mfxFrameAllocRequest,
) -> mfxStatus;
pub type FnMfxVideoDecodeInit =
    unsafe extern "C" fn(session: mfxSession, par: *mut mfxVideoParamDec) -> mfxStatus;
pub type FnMfxVideoDecodeReset =
    unsafe extern "C" fn(session: mfxSession, par: *mut mfxVideoParamDec) -> mfxStatus;
pub type FnMfxVideoDecodeClose = unsafe extern "C" fn(session: mfxSession) -> mfxStatus;
pub type FnMfxVideoDecodeGetVideoParam =
    unsafe extern "C" fn(session: mfxSession, par: *mut mfxVideoParamDec) -> mfxStatus;
pub type FnMfxVideoDecodeDecodeFrameAsync = unsafe extern "C" fn(
    session: mfxSession,
    bs: *mut mfxBitstream,
    surface_work: *mut mfxFrameSurface1,
    surface_out: *mut *mut mfxFrameSurface1,
    syncp: *mut mfxSyncPoint,
) -> mfxStatus;
pub type FnMfxMemoryGetSurfaceForDecode =
    unsafe extern "C" fn(session: mfxSession, surface: *mut *mut mfxFrameSurface1) -> mfxStatus;
pub type FnMfxEnumImplementations =
    unsafe extern "C" fn(loader: mfxLoader, i: u32, format: u32, idesc: *mut mfxHDL) -> mfxStatus;
pub type FnMfxDispReleaseImplDescription =
    unsafe extern "C" fn(loader: mfxLoader, hdl: mfxHDL) -> mfxStatus;

// ---------------------------------------------------------------------------
// 编译期尺寸/偏移断言（Windows x64 / 任意 LP64 目标布局一致；仅 64 位）
// ---------------------------------------------------------------------------

#[cfg(target_pointer_width = "64")]
mod layout_asserts {
    use super::*;
    use std::mem::{align_of, offset_of, size_of};

    // 与编码侧 `mfxVideoParam` / `mfxInfoMFX` 同尺寸，且解码分支字段落在联合体内。
    const _: () = assert!(size_of::<mfxInfoMFXDec>() == 136);
    const _: () = assert!(align_of::<mfxInfoMFXDec>() == 4);
    const _: () = assert!(offset_of!(mfxInfoMFXDec, FrameInfo) == 32);
    const _: () = assert!(offset_of!(mfxInfoMFXDec, CodecId) == 100);
    const _: () = assert!(offset_of!(mfxInfoMFXDec, CodecProfile) == 104);
    const _: () = assert!(offset_of!(mfxInfoMFXDec, CodecLevel) == 106);
    const _: () = assert!(offset_of!(mfxInfoMFXDec, NumThread) == 108);
    const _: () = assert!(offset_of!(mfxInfoMFXDec, DecodedOrder) == 110);
    const _: () = assert!(offset_of!(mfxInfoMFXDec, ExtendedPicStruct) == 112);
    const _: () = assert!(offset_of!(mfxInfoMFXDec, TimeStampCalc) == 114);
    const _: () = assert!(offset_of!(mfxInfoMFXDec, SliceGroupsPresent) == 116);
    const _: () = assert!(offset_of!(mfxInfoMFXDec, MaxDecFrameBuffering) == 118);
    const _: () = assert!(offset_of!(mfxInfoMFXDec, EnableReallocRequest) == 120);
    const _: () = assert!(offset_of!(mfxInfoMFXDec, FilmGrain) == 122);
    const _: () = assert!(offset_of!(mfxInfoMFXDec, IgnoreLevelConstrain) == 124);
    const _: () = assert!(offset_of!(mfxInfoMFXDec, SkipOutput) == 126);
    const _: () = assert!(offset_of!(mfxInfoMFXDec, reserved2) == 128);

    const _: () = assert!(size_of::<mfxVideoParamDec>() == 208);
    const _: () = assert!(align_of::<mfxVideoParamDec>() == 8);
    const _: () = assert!(offset_of!(mfxVideoParamDec, mfx) == 16);
    const _: () = assert!(offset_of!(mfxVideoParamDec, AsyncDepth) == 14);
    const _: () = assert!(offset_of!(mfxVideoParamDec, Protected) == 184);
    const _: () = assert!(offset_of!(mfxVideoParamDec, IOPattern) == 186);
    const _: () = assert!(offset_of!(mfxVideoParamDec, ExtParam) == 192);
    const _: () = assert!(offset_of!(mfxVideoParamDec, NumExtParam) == 200);

    const _: () = assert!(size_of::<mfxGUID>() == 16);
    const _: () = assert!(size_of::<mfxFrameSurfaceInterface>() == 112);
    const _: () = assert!(align_of::<mfxFrameSurfaceInterface>() == 8);
    const _: () = assert!(offset_of!(mfxFrameSurfaceInterface, Context) == 0);
    const _: () = assert!(offset_of!(mfxFrameSurfaceInterface, Version) == 8);
    const _: () = assert!(offset_of!(mfxFrameSurfaceInterface, AddRef) == 16);
    const _: () = assert!(offset_of!(mfxFrameSurfaceInterface, Release) == 24);
    const _: () = assert!(offset_of!(mfxFrameSurfaceInterface, GetRefCounter) == 32);
    const _: () = assert!(offset_of!(mfxFrameSurfaceInterface, Map) == 40);
    const _: () = assert!(offset_of!(mfxFrameSurfaceInterface, Unmap) == 48);
    const _: () = assert!(offset_of!(mfxFrameSurfaceInterface, GetNativeHandle) == 56);
    const _: () = assert!(offset_of!(mfxFrameSurfaceInterface, GetDeviceHandle) == 64);
    const _: () = assert!(offset_of!(mfxFrameSurfaceInterface, Synchronize) == 72);
    const _: () = assert!(offset_of!(mfxFrameSurfaceInterface, OnComplete) == 80);
    const _: () = assert!(offset_of!(mfxFrameSurfaceInterface, QueryInterface) == 88);
    const _: () = assert!(offset_of!(mfxFrameSurfaceInterface, reserved2) == 96);

    const _: () = assert!(size_of::<mfxRange32U>() == 12);
    const _: () = assert!(size_of::<mfxExtendedDeviceId>() == 196);
    const _: () = assert!(align_of::<mfxExtendedDeviceId>() == 4);
    const _: () = assert!(offset_of!(mfxExtendedDeviceId, PCIDomain) == 8);
    const _: () = assert!(offset_of!(mfxExtendedDeviceId, DeviceLUID) == 24);
    const _: () = assert!(offset_of!(mfxExtendedDeviceId, LUIDDeviceNodeMask) == 32);
    const _: () = assert!(offset_of!(mfxExtendedDeviceId, LUIDValid) == 36);
    const _: () = assert!(offset_of!(mfxExtendedDeviceId, RevisionID) == 48);
    const _: () = assert!(offset_of!(mfxExtendedDeviceId, DeviceName) == 68);

    const _: () = assert!(size_of::<mfxDeviceDescription>() == 160);
    const _: () = assert!(offset_of!(mfxDeviceDescription, DeviceID) == 16);
    const _: () = assert!(offset_of!(mfxDeviceDescription, NumSubDevices) == 144);
    const _: () = assert!(offset_of!(mfxDeviceDescription, SubDevices) == 152);

    const _: () = assert!(size_of::<mfxDecMemDesc>() == 56);
    const _: () = assert!(offset_of!(mfxDecMemDesc, Width) == 4);
    const _: () = assert!(offset_of!(mfxDecMemDesc, Height) == 16);
    const _: () = assert!(offset_of!(mfxDecMemDesc, NumColorFormats) == 42);
    const _: () = assert!(offset_of!(mfxDecMemDesc, ColorFormats) == 48);
    const _: () = assert!(size_of::<mfxDecProfileDesc>() == 32);
    const _: () = assert!(offset_of!(mfxDecProfileDesc, NumMemTypes) == 18);
    const _: () = assert!(offset_of!(mfxDecProfileDesc, MemDesc) == 24);
    const _: () = assert!(size_of::<mfxDecCodecDesc>() == 32);
    const _: () = assert!(offset_of!(mfxDecCodecDesc, MaxcodecLevel) == 20);
    const _: () = assert!(offset_of!(mfxDecCodecDesc, NumProfiles) == 22);
    const _: () = assert!(offset_of!(mfxDecCodecDesc, Profiles) == 24);
    const _: () = assert!(size_of::<mfxDecoderDescription>() == 32);
    const _: () = assert!(offset_of!(mfxDecoderDescription, NumCodecs) == 16);
    const _: () = assert!(offset_of!(mfxDecoderDescription, Codecs) == 24);

    const _: () = assert!(offset_of!(mfxImplDescriptionHead, Impl) == 4);
    const _: () = assert!(offset_of!(mfxImplDescriptionHead, AccelerationMode) == 8);
    const _: () = assert!(offset_of!(mfxImplDescriptionHead, ApiVersion) == 12);
    const _: () = assert!(offset_of!(mfxImplDescriptionHead, ImplName) == 16);
    const _: () = assert!(offset_of!(mfxImplDescriptionHead, License) == 48);
    const _: () = assert!(offset_of!(mfxImplDescriptionHead, Keywords) == 176);
    const _: () = assert!(offset_of!(mfxImplDescriptionHead, VendorID) == 304);
    const _: () = assert!(offset_of!(mfxImplDescriptionHead, VendorImplID) == 308);
    const _: () = assert!(offset_of!(mfxImplDescriptionHead, Dev) == 312);
    const _: () = assert!(offset_of!(mfxImplDescriptionHead, Dec) == 472);
    const _: () = assert!(size_of::<mfxImplDescriptionHead>() == 504);

    // 复用的编码侧类型：确认解码路径依赖的字段偏移与权威头一致。
    const _: () = assert!(size_of::<mfxFrameSurface1>() == 184);
    const _: () = assert!(offset_of!(mfxFrameSurface1, FrameInterface) == 0);
    const _: () = assert!(offset_of!(mfxFrameSurface1, Info) == 16);
    const _: () = assert!(offset_of!(mfxFrameSurface1, Data) == 88);
    const _: () = assert!(size_of::<mfxHDLPair>() == 16);
    const _: () = assert!(size_of::<mfxBitstream>() == 72);
}
