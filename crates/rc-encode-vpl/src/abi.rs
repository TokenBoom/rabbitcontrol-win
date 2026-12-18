//! Intel oneVPL / Media SDK 2.13 Windows x64 C ABI 定义。
//!
//! 所有结构体尺寸、对齐与字段偏移均通过
//! `clang --target=x86_64-pc-windows-msvc -Xclang -fdump-record-layouts`
//! 针对 Intel 官方 MIT 许可 oneVPL `v2.13.0` 头文件实测验证。

#![allow(missing_docs, non_camel_case_types, non_snake_case, dead_code)]

use std::ffi::c_void;
use std::time::Duration;

// ---------------------------------------------------------------------------
// 基础类型与 FourCC 工具
// ---------------------------------------------------------------------------

pub type mfxU8 = u8;
pub type mfxI8 = i8;
pub type mfxU16 = u16;
pub type mfxI16 = i16;
pub type mfxU32 = u32;
pub type mfxI32 = i32;
pub type mfxU64 = u64;
pub type mfxI64 = i64;
pub type mfxStatus = i32;
pub type mfxIMPL = i32;
pub type mfxHDL = *mut c_void;
pub type mfxMemId = *mut c_void;
pub type mfxSession = *mut c_void;
pub type mfxSyncPoint = *mut c_void;
pub type mfxLoader = *mut c_void;
pub type mfxConfig = *mut c_void;

pub const fn mfx_make_fourcc(a: u8, b: u8, c: u8, d: u8) -> u32 {
    (a as u32) | ((b as u32) << 8) | ((c as u32) << 16) | ((d as u32) << 24)
}

pub const fn mfx_struct_version(major: u8, minor: u8) -> u16 {
    ((major as u16) << 8) | (minor as u16)
}

// ---------------------------------------------------------------------------
// 状态码（mfxdefs.h）
// ---------------------------------------------------------------------------

pub const MFX_ERR_NONE: mfxStatus = 0;
pub const MFX_ERR_UNKNOWN: mfxStatus = -1;
pub const MFX_ERR_NULL_PTR: mfxStatus = -2;
pub const MFX_ERR_UNSUPPORTED: mfxStatus = -3;
pub const MFX_ERR_MEMORY_ALLOC: mfxStatus = -4;
pub const MFX_ERR_NOT_ENOUGH_BUFFER: mfxStatus = -5;
pub const MFX_ERR_INVALID_HANDLE: mfxStatus = -6;
pub const MFX_ERR_LOCK_MEMORY: mfxStatus = -7;
pub const MFX_ERR_NOT_INITIALIZED: mfxStatus = -8;
pub const MFX_ERR_NOT_FOUND: mfxStatus = -9;
pub const MFX_ERR_MORE_DATA: mfxStatus = -10;
pub const MFX_ERR_MORE_SURFACE: mfxStatus = -11;
pub const MFX_ERR_ABORTED: mfxStatus = -12;
pub const MFX_ERR_DEVICE_LOST: mfxStatus = -13;
pub const MFX_ERR_INCOMPATIBLE_VIDEO_PARAM: mfxStatus = -14;
pub const MFX_ERR_INVALID_VIDEO_PARAM: mfxStatus = -15;
pub const MFX_ERR_UNDEFINED_BEHAVIOR: mfxStatus = -16;
pub const MFX_ERR_DEVICE_FAILED: mfxStatus = -17;
pub const MFX_ERR_MORE_BITSTREAM: mfxStatus = -18;
pub const MFX_ERR_GPU_HANG: mfxStatus = -21;

pub const MFX_WRN_IN_EXECUTION: mfxStatus = 1;
pub const MFX_WRN_DEVICE_BUSY: mfxStatus = 2;
pub const MFX_WRN_VIDEO_PARAM_CHANGED: mfxStatus = 3;
pub const MFX_WRN_PARTIAL_ACCELERATION: mfxStatus = 4;
pub const MFX_WRN_INCOMPATIBLE_VIDEO_PARAM: mfxStatus = 5;
pub const MFX_WRN_VALUE_NOT_CHANGED: mfxStatus = 6;
pub const MFX_WRN_OUT_OF_RANGE: mfxStatus = 7;

// ---------------------------------------------------------------------------
// 实现类型 / 句柄 / 内存 / 编码常量
// ---------------------------------------------------------------------------

pub const MFX_IMPL_HARDWARE: mfxIMPL = 0x0002;
pub const MFX_IMPL_HARDWARE_ANY: mfxIMPL = 0x0004;
pub const MFX_IMPL_VIA_D3D11: mfxIMPL = 0x0300;

pub const MFX_IMPL_TYPE_HARDWARE: u32 = 0x0002;
pub const MFX_ACCEL_MODE_VIA_D3D11: u32 = 0x0300;
pub const MFX_VARIANT_TYPE_U32: u32 = 5;
pub const MFX_VARIANT_TYPE_U64: u32 = 7;
pub const MFX_VARIANT_VERSION: u16 = mfx_struct_version(1, 1);

pub const MFX_HANDLE_D3D11_DEVICE: i32 = 3;

pub const MFX_MEMTYPE_INTERNAL_FRAME: u16 = 0x0001;
pub const MFX_MEMTYPE_EXTERNAL_FRAME: u16 = 0x0002;
pub const MFX_MEMTYPE_VIDEO_MEMORY_DECODER_TARGET: u16 = 0x0010;
pub const MFX_MEMTYPE_VIDEO_MEMORY_PROCESSOR_TARGET: u16 = 0x0020;
pub const MFX_MEMTYPE_SYSTEM_MEMORY: u16 = 0x0040;
pub const MFX_MEMTYPE_FROM_ENCODE: u16 = 0x0100;
pub const MFX_MEMTYPE_VIDEO_MEMORY_ENCODER_TARGET: u16 = 0x1000;

pub const MFX_IOPATTERN_IN_VIDEO_MEMORY: u16 = 0x01;

pub const MFX_CODINGOPTION_UNKNOWN: u16 = 0;
pub const MFX_CODINGOPTION_ON: u16 = 0x10;
pub const MFX_CODINGOPTION_OFF: u16 = 0x20;

pub const MFX_RATECONTROL_CBR: u16 = 1;
pub const MFX_TARGETUSAGE_BALANCED: u16 = 4;
pub const MFX_TARGETUSAGE_6: u16 = 6;
pub const MFX_TARGETUSAGE_BEST_SPEED: u16 = 7;

pub const MFX_CHROMAFORMAT_YUV420: u16 = 1;
pub const MFX_PICSTRUCT_PROGRESSIVE: u16 = 0x01;
pub const MFX_GOP_CLOSED: u16 = 1;

pub const MFX_FRAMETYPE_UNKNOWN: u16 = 0x0000;
pub const MFX_FRAMETYPE_I: u16 = 0x0001;
pub const MFX_FRAMETYPE_P: u16 = 0x0002;
pub const MFX_FRAMETYPE_B: u16 = 0x0004;
pub const MFX_FRAMETYPE_REF: u16 = 0x0040;
pub const MFX_FRAMETYPE_IDR: u16 = 0x0080;

pub const MFX_CODEC_AVC: u32 = mfx_make_fourcc(b'A', b'V', b'C', b' ');
pub const MFX_CODEC_HEVC: u32 = mfx_make_fourcc(b'H', b'E', b'V', b'C');
pub const MFX_CODEC_AV1: u32 = mfx_make_fourcc(b'A', b'V', b'1', b' ');
pub const MFX_FOURCC_NV12: u32 = mfx_make_fourcc(b'N', b'V', b'1', b'2');
/// `mfxstructures.h:178`: `MFX_FOURCC_P8 = 41` (`D3DFMT_P8`, 1D buffer allocation).
pub const MFX_FOURCC_P8: u32 = 41;
/// `mfxstructures.h`: `MFX_FOURCC_P8_TEXTURE = MFX_MAKEFOURCC('P','8','M','B')`.
pub const MFX_FOURCC_P8_TEXTURE: u32 = mfx_make_fourcc(b'P', b'8', b'M', b'B');

/// `mfxExtCodingOption2::BRefType` 合法枚举值（非 `MFX_CODINGOPTION_*`）。
pub const MFX_B_REF_OFF: u16 = 1;
/// `mfxExtCodingOption2::BufferingPeriodSEI` 合法枚举值（非 `MFX_CODINGOPTION_*`）。
pub const MFX_BPSEI_DEFAULT: u16 = 0;
/// `mfxExtCodingOption3::PRefType` 合法枚举值（非 `MFX_CODINGOPTION_*`）。
pub const MFX_P_REF_DEFAULT: u16 = 0;
pub const MFX_P_REF_SIMPLE: u16 = 1;

pub const MFX_PROFILE_AVC_HIGH: u16 = 100;
pub const MFX_PROFILE_HEVC_MAIN: u16 = 1;
pub const MFX_PROFILE_AV1_MAIN: u16 = 1;

pub const MFX_EXTBUFF_CODING_OPTION: u32 = mfx_make_fourcc(b'C', b'D', b'O', b'P');
pub const MFX_EXTBUFF_CODING_OPTION2: u32 = mfx_make_fourcc(b'C', b'D', b'O', b'2');
pub const MFX_EXTBUFF_CODING_OPTION3: u32 = mfx_make_fourcc(b'C', b'D', b'O', b'3');
pub const MFX_EXTBUFF_VIDEO_SIGNAL_INFO: u32 = mfx_make_fourcc(b'V', b'S', b'I', b'N');

pub const MFX_SCENARIO_REMOTE_GAMING: u16 = 8;
pub const MFX_BITSTREAM_COMPLETE_FRAME: u16 = 0x0001;

// ---------------------------------------------------------------------------
// 核心结构体（对齐 Clang x86_64-pc-windows-msvc 布局）
// ---------------------------------------------------------------------------

#[repr(C, align(4))]
#[derive(Clone, Copy, Default)]
pub struct mfxVersion {
    pub Minor: mfxU16,
    pub Major: mfxU16,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct mfxVariant {
    pub Version: mfxU16,
    pub _pad: mfxU16,
    pub Type: mfxU32,
    pub Data: mfxU64,
}

impl mfxVariant {
    pub const fn from_u32(val: u32) -> Self {
        Self {
            Version: MFX_VARIANT_VERSION,
            _pad: 0,
            Type: MFX_VARIANT_TYPE_U32,
            Data: val as u64,
        }
    }

    pub const fn from_u64(val: u64) -> Self {
        Self {
            Version: MFX_VARIANT_VERSION,
            _pad: 0,
            Type: MFX_VARIANT_TYPE_U64,
            Data: val,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct mfxHDLPair {
    pub first: mfxHDL,
    pub second: mfxHDL,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct mfxExtBuffer {
    pub BufferId: mfxU32,
    pub BufferSz: mfxU32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct mfxInitParam {
    pub Implementation: mfxIMPL,
    pub Version: mfxVersion,
    pub ExternalThreads: mfxU16,
    pub _pad0: [mfxU16; 3],
    pub ExtParam: *mut *mut mfxExtBuffer,
    pub NumExtParam: mfxU16,
    pub _pad1: [mfxU16; 3],
    pub GPUCopy: mfxU16,
    pub reserved: [mfxU16; 21],
}

impl Default for mfxInitParam {
    fn default() -> Self {
        Self {
            Implementation: 0,
            Version: mfxVersion::default(),
            ExternalThreads: 0,
            _pad0: [0; 3],
            ExtParam: std::ptr::null_mut(),
            NumExtParam: 0,
            _pad1: [0; 3],
            GPUCopy: 0,
            reserved: [0; 21],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct mfxFrameId {
    pub TemporalId: mfxU16,
    pub PriorityId: mfxU16,
    pub DependencyId: mfxU16,
    pub QualityId: mfxU16,
}

/// `mfxFrameInfo`（sizeof=68, align=4）。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct mfxFrameInfo {
    pub reserved: [mfxU32; 4],
    pub ChannelId: mfxU16,
    pub BitDepthLuma: mfxU16,
    pub BitDepthChroma: mfxU16,
    pub Shift: mfxU16,
    pub FrameId: mfxFrameId,
    pub FourCC: mfxU32,
    pub Width: mfxU16,
    pub Height: mfxU16,
    pub CropX: mfxU16,
    pub CropY: mfxU16,
    pub CropW: mfxU16,
    pub CropH: mfxU16,
    pub FrameRateExtN: mfxU32,
    pub FrameRateExtD: mfxU32,
    pub reserved3: mfxU16,
    pub AspectRatioW: mfxU16,
    pub AspectRatioH: mfxU16,
    pub PicStruct: mfxU16,
    pub ChromaFormat: mfxU16,
    pub reserved2: mfxU16,
}

/// `mfxInfoMFX`（sizeof=136, align=4）。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct mfxInfoMFX {
    pub reserved: [mfxU32; 7],
    pub LowPower: mfxU16,
    pub BRCParamMultiplier: mfxU16,
    pub FrameInfo: mfxFrameInfo,
    pub CodecId: mfxU32,
    pub CodecProfile: mfxU16,
    pub CodecLevel: mfxU16,
    pub NumThread: mfxU16,
    pub TargetUsage: mfxU16,
    pub GopPicSize: mfxU16,
    pub GopRefDist: mfxU16,
    pub GopOptFlag: mfxU16,
    pub IdrInterval: mfxU16,
    pub RateControlMethod: mfxU16,
    pub InitialDelayInKB: mfxU16,
    pub BufferSizeInKB: mfxU16,
    pub TargetKbps: mfxU16,
    pub MaxKbps: mfxU16,
    pub NumSlice: mfxU16,
    pub NumRefFrame: mfxU16,
    pub EncodedOrder: mfxU16,
}

/// `mfxVideoParam`（sizeof=208, align=8）。
///
/// 内联 `mfxInfoMFX`（136B）+ `mfxInfoVPP` 尾差 32B 填充（总联合体 168B，offset 16..184）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct mfxVideoParam {
    pub AllocId: mfxU32,
    pub reserved: [mfxU32; 2],
    pub reserved3: mfxU16,
    pub AsyncDepth: mfxU16,
    pub mfx: mfxInfoMFX,
    pub _vpp_union_pad: [mfxU32; 8],
    pub Protected: mfxU16,
    pub IOPattern: mfxU16,
    pub _pad_ext: mfxU32,
    pub ExtParam: *mut *mut mfxExtBuffer,
    pub NumExtParam: mfxU16,
    pub reserved2: mfxU16,
    pub _pad_tail: mfxU32,
}

impl Default for mfxVideoParam {
    fn default() -> Self {
        Self {
            AllocId: 0,
            reserved: [0; 2],
            reserved3: 0,
            AsyncDepth: 0,
            mfx: mfxInfoMFX::default(),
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

/// `mfxFrameData`（sizeof=96, align=8）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct mfxFrameData {
    pub ExtParam: *mut *mut mfxExtBuffer,
    pub NumExtParam: mfxU16,
    pub reserved: [mfxU16; 9],
    pub MemType: mfxU16,
    pub PitchHigh: mfxU16,
    pub TimeStamp: mfxU64,
    pub FrameOrder: mfxU32,
    pub Locked: mfxU16,
    pub Pitch: mfxU16,
    pub Y: *mut mfxU8,
    pub UV: *mut mfxU8,
    pub V: *mut mfxU8,
    pub A: *mut mfxU8,
    pub MemId: mfxMemId,
    pub Corrupted: mfxU16,
    pub DataFlag: mfxU16,
    pub _pad_tail: mfxU32,
}

impl Default for mfxFrameData {
    fn default() -> Self {
        Self {
            ExtParam: std::ptr::null_mut(),
            NumExtParam: 0,
            reserved: [0; 9],
            MemType: 0,
            PitchHigh: 0,
            TimeStamp: 0,
            FrameOrder: 0,
            Locked: 0,
            Pitch: 0,
            Y: std::ptr::null_mut(),
            UV: std::ptr::null_mut(),
            V: std::ptr::null_mut(),
            A: std::ptr::null_mut(),
            MemId: std::ptr::null_mut(),
            Corrupted: 0,
            DataFlag: 0,
            _pad_tail: 0,
        }
    }
}

/// `mfxFrameSurface1`（sizeof=184, align=8）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct mfxFrameSurface1 {
    pub FrameInterface: *mut c_void,
    pub Version: mfxU16,
    pub reserved1: [mfxU16; 3],
    pub Info: mfxFrameInfo,
    pub _pad_data: mfxU32,
    pub Data: mfxFrameData,
}

impl Default for mfxFrameSurface1 {
    fn default() -> Self {
        Self {
            FrameInterface: std::ptr::null_mut(),
            Version: 0,
            reserved1: [0; 3],
            Info: mfxFrameInfo::default(),
            _pad_data: 0,
            Data: mfxFrameData::default(),
        }
    }
}

/// `mfxBitstream`（sizeof=72, align=8）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct mfxBitstream {
    pub EncryptedData: *mut c_void,
    pub ExtParam: *mut *mut mfxExtBuffer,
    pub NumExtParam: mfxU16,
    pub reserved1: mfxU16,
    pub CodecId: mfxU32,
    pub DecodeTimeStamp: mfxI64,
    pub TimeStamp: mfxU64,
    pub Data: *mut mfxU8,
    pub DataOffset: mfxU32,
    pub DataLength: mfxU32,
    pub MaxLength: mfxU32,
    pub PicStruct: mfxU16,
    pub FrameType: mfxU16,
    pub DataFlag: mfxU16,
    pub reserved2: mfxU16,
    pub _pad_tail: mfxU32,
}

impl Default for mfxBitstream {
    fn default() -> Self {
        Self {
            EncryptedData: std::ptr::null_mut(),
            ExtParam: std::ptr::null_mut(),
            NumExtParam: 0,
            reserved1: 0,
            CodecId: 0,
            DecodeTimeStamp: 0,
            TimeStamp: 0,
            Data: std::ptr::null_mut(),
            DataOffset: 0,
            DataLength: 0,
            MaxLength: 0,
            PicStruct: 0,
            FrameType: 0,
            DataFlag: 0,
            reserved2: 0,
            _pad_tail: 0,
        }
    }
}

/// `mfxEncodeCtrl`（sizeof=56, align=8）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct mfxEncodeCtrl {
    pub Header: mfxExtBuffer,
    pub reserved: [mfxU32; 4],
    pub reserved1: mfxU16,
    pub MfxNalUnitType: mfxU16,
    pub SkipFrame: mfxU16,
    pub QP: mfxU16,
    pub FrameType: mfxU16,
    pub NumExtParam: mfxU16,
    pub NumPayload: mfxU16,
    pub reserved2: mfxU16,
    pub ExtParam: *mut *mut mfxExtBuffer,
    pub Payload: *mut *mut c_void,
}

impl Default for mfxEncodeCtrl {
    fn default() -> Self {
        Self {
            Header: mfxExtBuffer {
                BufferId: 0,
                BufferSz: 0,
            },
            reserved: [0; 4],
            reserved1: 0,
            MfxNalUnitType: 0,
            SkipFrame: 0,
            QP: 0,
            FrameType: 0,
            NumExtParam: 0,
            NumPayload: 0,
            reserved2: 0,
            ExtParam: std::ptr::null_mut(),
            Payload: std::ptr::null_mut(),
        }
    }
}

/// `mfxExtCodingOption`（sizeof=64, align=4）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct mfxExtCodingOption {
    pub Header: mfxExtBuffer,
    pub reserved1: mfxU16,
    pub RateDistortionOpt: mfxU16,
    pub MECostType: mfxU16,
    pub MESearchType: mfxU16,
    pub MVSearchWindowX: mfxI16,
    pub MVSearchWindowY: mfxI16,
    pub EndOfSequence: mfxU16,
    pub FramePicture: mfxU16,
    pub CAVLC: mfxU16,
    pub reserved2: [mfxU16; 2],
    pub RecoveryPointSEI: mfxU16,
    pub ViewOutput: mfxU16,
    pub NalHrdConformance: mfxU16,
    pub SingleSeiNalUnit: mfxU16,
    pub VuiVclHrdParameters: mfxU16,
    pub RefPicListReordering: mfxU16,
    pub ResetRefList: mfxU16,
    pub RefPicMarkRep: mfxU16,
    pub FieldOutput: mfxU16,
    pub IntraPredBlockSize: mfxU16,
    pub InterPredBlockSize: mfxU16,
    pub MVPrecision: mfxU16,
    pub MaxDecFrameBuffering: mfxU16,
    pub AUDelimiter: mfxU16,
    pub EndOfStream: mfxU16,
    pub PicTimingSEI: mfxU16,
    pub VuiNalHrdParameters: mfxU16,
}

impl Default for mfxExtCodingOption {
    fn default() -> Self {
        Self {
            Header: mfxExtBuffer {
                BufferId: MFX_EXTBUFF_CODING_OPTION,
                BufferSz: std::mem::size_of::<Self>() as u32,
            },
            reserved1: 0,
            RateDistortionOpt: 0,
            MECostType: 0,
            MESearchType: 0,
            MVSearchWindowX: 0,
            MVSearchWindowY: 0,
            EndOfSequence: 0,
            FramePicture: 0,
            CAVLC: 0,
            reserved2: [0; 2],
            RecoveryPointSEI: 0,
            ViewOutput: 0,
            NalHrdConformance: 0,
            SingleSeiNalUnit: 0,
            VuiVclHrdParameters: 0,
            RefPicListReordering: 0,
            ResetRefList: 0,
            RefPicMarkRep: 0,
            FieldOutput: 0,
            IntraPredBlockSize: 0,
            InterPredBlockSize: 0,
            MVPrecision: 0,
            MaxDecFrameBuffering: 0,
            AUDelimiter: 0,
            EndOfStream: 0,
            PicTimingSEI: 0,
            VuiNalHrdParameters: 0,
        }
    }
}

/// `mfxExtCodingOption2`（sizeof=68, align=4）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct mfxExtCodingOption2 {
    pub Header: mfxExtBuffer,
    pub IntRefType: mfxU16,
    pub IntRefCycleSize: mfxU16,
    pub IntRefQPDelta: mfxI16,
    pub _pad0: mfxU16,
    pub MaxFrameSize: mfxU32,
    pub MaxSliceSize: mfxU32,
    pub BitrateLimit: mfxU16,
    pub MBBRC: mfxU16,
    pub ExtBRC: mfxU16,
    pub LookAheadDepth: mfxU16,
    pub Trellis: mfxU16,
    pub RepeatPPS: mfxU16,
    pub BRefType: mfxU16,
    pub AdaptiveI: mfxU16,
    pub AdaptiveB: mfxU16,
    pub LookAheadDS: mfxU16,
    pub NumMbPerSlice: mfxU16,
    pub SkipFrame: mfxU16,
    pub MinQPI: mfxU8,
    pub MaxQPI: mfxU8,
    pub MinQPP: mfxU8,
    pub MaxQPP: mfxU8,
    pub MinQPB: mfxU8,
    pub MaxQPB: mfxU8,
    pub FixedFrameRate: mfxU16,
    pub DisableDeblockingIdc: mfxU16,
    pub DisableVUI: mfxU16,
    pub BufferingPeriodSEI: mfxU16,
    pub EnableMAD: mfxU16,
    pub UseRawRef: mfxU16,
    pub _pad_tail: mfxU16,
}

impl Default for mfxExtCodingOption2 {
    fn default() -> Self {
        Self {
            Header: mfxExtBuffer {
                BufferId: MFX_EXTBUFF_CODING_OPTION2,
                BufferSz: std::mem::size_of::<Self>() as u32,
            },
            IntRefType: 0,
            IntRefCycleSize: 0,
            IntRefQPDelta: 0,
            _pad0: 0,
            MaxFrameSize: 0,
            MaxSliceSize: 0,
            BitrateLimit: 0,
            MBBRC: 0,
            ExtBRC: 0,
            LookAheadDepth: 0,
            Trellis: 0,
            RepeatPPS: 0,
            BRefType: 0,
            AdaptiveI: 0,
            AdaptiveB: 0,
            LookAheadDS: 0,
            NumMbPerSlice: 0,
            SkipFrame: 0,
            MinQPI: 0,
            MaxQPI: 0,
            MinQPP: 0,
            MaxQPP: 0,
            MinQPB: 0,
            MaxQPB: 0,
            FixedFrameRate: 0,
            DisableDeblockingIdc: 0,
            DisableVUI: 0,
            BufferingPeriodSEI: 0,
            EnableMAD: 0,
            UseRawRef: 0,
            _pad_tail: 0,
        }
    }
}

/// `mfxExtCodingOption3`（sizeof=512, align=4）。
///
/// 采用精准定长字节数组 + 偏移访问器（对齐 `vpl_layouts.txt`），防止长结构体字段拼写偏移风险。
#[repr(C, align(4))]
#[derive(Clone, Copy)]
pub struct mfxExtCodingOption3 {
    pub raw: [u8; 512],
}

impl Default for mfxExtCodingOption3 {
    fn default() -> Self {
        let mut s = Self { raw: [0u8; 512] };
        s.write_u32(0, MFX_EXTBUFF_CODING_OPTION3);
        s.write_u32(4, 512);
        s
    }
}

impl mfxExtCodingOption3 {
    #[inline]
    fn write_u16(&mut self, offset: usize, val: u16) {
        self.raw[offset..offset + 2].copy_from_slice(&val.to_le_bytes());
    }
    #[inline]
    fn write_u32(&mut self, offset: usize, val: u32) {
        self.raw[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
    }
    /// `ScenarioInfo`（offset 54）。
    pub fn set_scenario_info(&mut self, val: u16) {
        self.write_u16(54, val);
    }
    /// `PRefType`（offset 58）。
    pub fn set_p_ref_type(&mut self, val: u16) {
        self.write_u16(58, val);
    }
    /// `GPB`（offset 66）。
    pub fn set_gpb(&mut self, val: u16) {
        self.write_u16(66, val);
    }
    /// `LowDelayBRC`（offset 166）。
    pub fn set_low_delay_brc(&mut self, val: u16) {
        self.write_u16(166, val);
    }
    /// `AdaptiveCQM`（offset 186）：关闭自适应量化矩阵，杜绝 Intel H.264 输出多 PPS（pps_id=0..4）触发 macOS VT `-12909`。
    pub fn set_adaptive_cqm(&mut self, val: u16) {
        self.write_u16(186, val);
    }
    /// `AdaptiveRef`（offset 188）：关闭自适应参考帧重选，避免隐藏帧延迟。
    pub fn set_adaptive_ref(&mut self, val: u16) {
        self.write_u16(188, val);
    }
}

/// `mfxExtVideoSignalInfo`（sizeof=20, align=4）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct mfxExtVideoSignalInfo {
    pub Header: mfxExtBuffer,
    pub VideoFormat: mfxU16,
    pub VideoFullRange: mfxU16,
    pub ColourDescriptionPresent: mfxU16,
    pub ColourPrimaries: mfxU16,
    pub TransferCharacteristics: mfxU16,
    pub MatrixCoefficients: mfxU16,
}

impl Default for mfxExtVideoSignalInfo {
    fn default() -> Self {
        Self {
            Header: mfxExtBuffer {
                BufferId: MFX_EXTBUFF_VIDEO_SIGNAL_INFO,
                BufferSz: std::mem::size_of::<Self>() as u32,
            },
            VideoFormat: 5, // Unspecified
            VideoFullRange: 0,
            ColourDescriptionPresent: 1,
            ColourPrimaries: 1,         // BT.709
            TransferCharacteristics: 1, // BT.709
            MatrixCoefficients: 1,      // BT.709
        }
    }
}

/// `mfxFrameAllocRequest`（sizeof=92, align=4）。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct mfxFrameAllocRequest {
    pub AllocId: mfxU32,
    pub reserved3: [mfxU32; 3],
    pub Info: mfxFrameInfo,
    pub Type: mfxU16,
    pub NumFrameMin: mfxU16,
    pub NumFrameSuggested: mfxU16,
    pub reserved2: mfxU16,
}

/// `mfxFrameAllocResponse`（sizeof=32, align=8）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct mfxFrameAllocResponse {
    pub AllocId: mfxU32,
    pub reserved: [mfxU32; 3],
    pub mids: *mut mfxMemId,
    pub NumFrameActual: mfxU16,
    pub reserved2: mfxU16,
    pub _pad_tail: mfxU32,
}

impl Default for mfxFrameAllocResponse {
    fn default() -> Self {
        Self {
            AllocId: 0,
            reserved: [0; 3],
            mids: std::ptr::null_mut(),
            NumFrameActual: 0,
            reserved2: 0,
            _pad_tail: 0,
        }
    }
}

/// `mfxFrameAllocator`（sizeof=64, align=8）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct mfxFrameAllocator {
    pub reserved: [mfxU32; 4],
    pub pthis: mfxHDL,
    pub Alloc: Option<
        unsafe extern "C" fn(
            pthis: mfxHDL,
            request: *mut mfxFrameAllocRequest,
            response: *mut mfxFrameAllocResponse,
        ) -> mfxStatus,
    >,
    pub Lock: Option<
        unsafe extern "C" fn(pthis: mfxHDL, mid: mfxMemId, ptr: *mut mfxFrameData) -> mfxStatus,
    >,
    pub Unlock: Option<
        unsafe extern "C" fn(pthis: mfxHDL, mid: mfxMemId, ptr: *mut mfxFrameData) -> mfxStatus,
    >,
    pub GetHDL: Option<
        unsafe extern "C" fn(pthis: mfxHDL, mid: mfxMemId, handle: *mut mfxHDL) -> mfxStatus,
    >,
    pub Free: Option<
        unsafe extern "C" fn(pthis: mfxHDL, response: *mut mfxFrameAllocResponse) -> mfxStatus,
    >,
}

// ---------------------------------------------------------------------------
// 动态导出 C 函数类型（全量 extern "C" / MFX_CDECL）
// ---------------------------------------------------------------------------

/// 从 `mfxStructVersion` 打包值（`MFX_STRUCT_VERSION(MAJOR, MINOR) = (MAJOR << 8) | MINOR`）
/// 提取主版本号 `Major`（见 `mfxdefs.h`）。
#[inline]
pub const fn struct_version_major(version: u16) -> u8 {
    (version >> 8) as u8
}

/// `mfxImplType`（`mfxcommon.h`）。
pub type mfxImplType = u32;

/// `mfxImplCapsDeliveryFormat`（`mfxcommon.h`）。
pub const MFX_IMPLCAPS_IMPLDESCSTRUCTURE: u32 = 1;
pub const MFX_IMPLCAPS_IMPLEMENTEDFUNCTIONS: u32 = 2;
pub const MFX_IMPLCAPS_IMPLPATH: u32 = 3;
pub const MFX_IMPLCAPS_DEVICE_ID_EXTENDED: u32 = 4;

/// `MFX_IMPL_NAME_LEN` / `MFX_STRFIELD_LEN`（`mfxcommon.h`）。
pub const MFX_IMPL_NAME_LEN: usize = 32;
pub const MFX_STRFIELD_LEN: usize = 128;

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

/// `mfxImplDescription` 前缀（`Version` … `Dev`，不含解码/编码尾部字段，sizeof=472, align=8）。
///
/// **只能经指针读取，不得按值构造或复制整个结构**（故不派生 `Copy`/`Clone`）。
#[repr(C)]
pub struct mfxImplDescriptionPrefix {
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
}

pub type FnMfxLoad = unsafe extern "C" fn() -> mfxLoader;
pub type FnMfxUnload = unsafe extern "C" fn(loader: mfxLoader);
pub type FnMfxCreateConfig = unsafe extern "C" fn(loader: mfxLoader) -> mfxConfig;
pub type FnMfxSetConfigFilterProperty =
    unsafe extern "C" fn(config: mfxConfig, name: *const u8, value: mfxVariant) -> mfxStatus;
pub type FnMfxCreateSession =
    unsafe extern "C" fn(loader: mfxLoader, i: mfxU32, session: *mut mfxSession) -> mfxStatus;
pub type FnMfxEnumImplementations =
    unsafe extern "C" fn(loader: mfxLoader, i: u32, format: u32, idesc: *mut mfxHDL) -> mfxStatus;
pub type FnMfxDispReleaseImplDescription =
    unsafe extern "C" fn(loader: mfxLoader, hdl: mfxHDL) -> mfxStatus;
pub type FnMfxInitEx =
    unsafe extern "C" fn(par: mfxInitParam, session: *mut mfxSession) -> mfxStatus;
pub type FnMfxClose = unsafe extern "C" fn(session: mfxSession) -> mfxStatus;
pub type FnMfxVideoCoreSetHandle =
    unsafe extern "C" fn(session: mfxSession, handle_type: i32, hdl: mfxHDL) -> mfxStatus;
pub type FnMfxVideoCoreSetFrameAllocator =
    unsafe extern "C" fn(session: mfxSession, allocator: *mut mfxFrameAllocator) -> mfxStatus;
pub type FnMfxVideoCoreSyncOperation =
    unsafe extern "C" fn(session: mfxSession, syncp: mfxSyncPoint, wait: mfxU32) -> mfxStatus;
pub type FnMfxVideoEncodeQuery = unsafe extern "C" fn(
    session: mfxSession,
    in_par: *mut mfxVideoParam,
    out_par: *mut mfxVideoParam,
) -> mfxStatus;
pub type FnMfxVideoEncodeInit =
    unsafe extern "C" fn(session: mfxSession, par: *mut mfxVideoParam) -> mfxStatus;
pub type FnMfxVideoEncodeReset =
    unsafe extern "C" fn(session: mfxSession, par: *mut mfxVideoParam) -> mfxStatus;
pub type FnMfxVideoEncodeClose = unsafe extern "C" fn(session: mfxSession) -> mfxStatus;
pub type FnMfxVideoEncodeGetVideoParam =
    unsafe extern "C" fn(session: mfxSession, par: *mut mfxVideoParam) -> mfxStatus;
pub type FnMfxVideoEncodeEncodeFrameAsync = unsafe extern "C" fn(
    session: mfxSession,
    ctrl: *mut mfxEncodeCtrl,
    surface: *mut mfxFrameSurface1,
    bs: *mut mfxBitstream,
    syncp: *mut mfxSyncPoint,
) -> mfxStatus;

// ---------------------------------------------------------------------------
// 参数换算辅助函数
// ---------------------------------------------------------------------------

/// 16 字节对齐（VPL `mfxFrameInfo.Width / Height` 强制要求 16 的倍数）。
#[inline]
pub const fn align16(v: u32) -> u16 {
    ((v + 15) & !15) as u16
}

/// 将 `Duration` 换算为 `MFXVideoCORE_SyncOperation` 的毫秒超时：
/// - `Duration::ZERO` → `0`（纯非阻塞探测）；
/// - 任意非零亚毫秒（如 `250µs`）→ 向上取整至 `>= 1ms`，防止 0ms 忙等风暴。
#[inline]
pub fn timeout_to_wait_ms(timeout: Duration) -> u32 {
    if timeout.is_zero() {
        0
    } else {
        let ms = timeout.as_millis();
        if ms == 0 {
            1
        } else {
            ms.min(u32::MAX as u128) as u32
        }
    }
}

/// 计算低延迟 VPL CBR BRC 参数：`(brc_multiplier, target_kbps, buffer_size_kb, initial_delay_kb)`。
///
/// - VBV 缓冲保持单帧码量的 `1.5×`（兼顾单帧突发质量与低延迟防积压）；
/// - 默认预留 `BRCParamMultiplier >= 2`（支持运行期热改码率最高至 131 Mbps 而无需修改
///   `BRCParamMultiplier` / `BufferSizeInKB`，规避 `MFXVideoENCODE_Reset` 返回 `INCOMPATIBLE_VIDEO_PARAM`）。
pub fn compute_brc_params(bitrate_bps: u32, fps: u32) -> (u16, u16, u16, u16) {
    let fps = fps.max(1) as u64;
    let total_kbps = (bitrate_bps as u64).div_ceil(1_000).max(100);
    // 1.5x single-frame budget in kilobytes (1 KB = 8000 bits in MFX HRD).
    let frame_bits = (bitrate_bps as u64) / fps;
    let vbv_bits = (frame_bits * 3 / 2).max(frame_bits).max(16_384);
    let total_buf_kb = vbv_bits.div_ceil(8_000).max(8);
    let total_init_kb = (total_buf_kb / 2).max(4);

    let max_val = total_kbps.max(total_buf_kb);
    let mult = max_val.div_ceil(u16::MAX as u64).max(2) as u16;
    let m = mult as u64;

    let target = total_kbps.div_ceil(m).clamp(1, u16::MAX as u64) as u16;
    let buf_kb = total_buf_kb.div_ceil(m).clamp(2, u16::MAX as u64) as u16;
    let init_kb = total_init_kb
        .div_ceil(m)
        .clamp(1, buf_kb.saturating_sub(1).max(1) as u64) as u16;

    (mult, target, buf_kb, init_kb)
}

/// 在保持初始化期 `BRCParamMultiplier` 不变的前提下换算 `MFXVideoENCODE_Reset` 目标 `TargetKbps`。
#[inline]
pub fn compute_reset_target_kbps(bitrate_bps: u32, brc_mult: u16) -> u16 {
    let m = u64::from(brc_mult.max(1));
    let total_kbps = (bitrate_bps as u64).div_ceil(1_000).max(100);
    total_kbps.div_ceil(m).clamp(1, u16::MAX as u64) as u16
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{align_of, offset_of, size_of};

    #[test]
    fn vpl_x64_abi_sizes_and_offsets_match_clang() {
        assert_eq!(size_of::<mfxVersion>(), 4);
        assert_eq!(align_of::<mfxVersion>(), 4);
        assert_eq!(size_of::<mfxVariant>(), 16);
        assert_eq!(align_of::<mfxVariant>(), 8);
        assert_eq!(offset_of!(mfxVariant, Type), 4);
        assert_eq!(offset_of!(mfxVariant, Data), 8);

        assert_eq!(size_of::<mfxHDLPair>(), 16);
        assert_eq!(size_of::<mfxExtBuffer>(), 8);

        assert_eq!(size_of::<mfxInitParam>(), 80);
        assert_eq!(align_of::<mfxInitParam>(), 8);
        assert_eq!(offset_of!(mfxInitParam, ExtParam), 16);
        assert_eq!(offset_of!(mfxInitParam, NumExtParam), 24);
        assert_eq!(offset_of!(mfxInitParam, GPUCopy), 32);

        assert_eq!(size_of::<mfxFrameInfo>(), 68);
        assert_eq!(align_of::<mfxFrameInfo>(), 4);
        assert_eq!(offset_of!(mfxFrameInfo, FourCC), 32);
        assert_eq!(offset_of!(mfxFrameInfo, Width), 36);
        assert_eq!(offset_of!(mfxFrameInfo, CropW), 44);
        assert_eq!(offset_of!(mfxFrameInfo, FrameRateExtN), 48);
        assert_eq!(offset_of!(mfxFrameInfo, PicStruct), 62);
        assert_eq!(offset_of!(mfxFrameInfo, ChromaFormat), 64);

        assert_eq!(size_of::<mfxInfoMFX>(), 136);
        assert_eq!(align_of::<mfxInfoMFX>(), 4);
        assert_eq!(offset_of!(mfxInfoMFX, LowPower), 28);
        assert_eq!(offset_of!(mfxInfoMFX, BRCParamMultiplier), 30);
        assert_eq!(offset_of!(mfxInfoMFX, FrameInfo), 32);
        assert_eq!(offset_of!(mfxInfoMFX, CodecId), 100);
        assert_eq!(offset_of!(mfxInfoMFX, TargetUsage), 110);
        assert_eq!(offset_of!(mfxInfoMFX, RateControlMethod), 120);
        assert_eq!(offset_of!(mfxInfoMFX, BufferSizeInKB), 124);
        assert_eq!(offset_of!(mfxInfoMFX, TargetKbps), 126);
        assert_eq!(offset_of!(mfxInfoMFX, MaxKbps), 128);

        assert_eq!(size_of::<mfxVideoParam>(), 208);
        assert_eq!(align_of::<mfxVideoParam>(), 8);
        assert_eq!(offset_of!(mfxVideoParam, AsyncDepth), 14);
        assert_eq!(offset_of!(mfxVideoParam, mfx), 16);
        assert_eq!(offset_of!(mfxVideoParam, Protected), 184);
        assert_eq!(offset_of!(mfxVideoParam, IOPattern), 186);
        assert_eq!(offset_of!(mfxVideoParam, ExtParam), 192);
        assert_eq!(offset_of!(mfxVideoParam, NumExtParam), 200);

        assert_eq!(size_of::<mfxFrameData>(), 96);
        assert_eq!(align_of::<mfxFrameData>(), 8);
        assert_eq!(offset_of!(mfxFrameData, MemType), 28);
        assert_eq!(offset_of!(mfxFrameData, TimeStamp), 32);
        assert_eq!(offset_of!(mfxFrameData, Locked), 44);
        assert_eq!(offset_of!(mfxFrameData, MemId), 80);

        assert_eq!(size_of::<mfxFrameSurface1>(), 184);
        assert_eq!(align_of::<mfxFrameSurface1>(), 8);
        assert_eq!(offset_of!(mfxFrameSurface1, Info), 16);
        assert_eq!(offset_of!(mfxFrameSurface1, Data), 88);

        assert_eq!(size_of::<mfxBitstream>(), 72);
        assert_eq!(align_of::<mfxBitstream>(), 8);
        assert_eq!(offset_of!(mfxBitstream, TimeStamp), 32);
        assert_eq!(offset_of!(mfxBitstream, Data), 40);
        assert_eq!(offset_of!(mfxBitstream, DataOffset), 48);
        assert_eq!(offset_of!(mfxBitstream, DataLength), 52);
        assert_eq!(offset_of!(mfxBitstream, MaxLength), 56);
        assert_eq!(offset_of!(mfxBitstream, FrameType), 62);

        assert_eq!(size_of::<mfxEncodeCtrl>(), 56);
        assert_eq!(align_of::<mfxEncodeCtrl>(), 8);
        assert_eq!(offset_of!(mfxEncodeCtrl, FrameType), 32);
        assert_eq!(offset_of!(mfxEncodeCtrl, ExtParam), 40);

        assert_eq!(size_of::<mfxExtCodingOption>(), 64);
        assert_eq!(offset_of!(mfxExtCodingOption, MaxDecFrameBuffering), 54);
        assert_eq!(offset_of!(mfxExtCodingOption, AUDelimiter), 56);
        assert_eq!(offset_of!(mfxExtCodingOption, PicTimingSEI), 60);

        assert_eq!(size_of::<mfxExtCodingOption2>(), 68);
        assert_eq!(offset_of!(mfxExtCodingOption2, MBBRC), 26);
        assert_eq!(offset_of!(mfxExtCodingOption2, RepeatPPS), 34);
        assert_eq!(offset_of!(mfxExtCodingOption2, MinQPI), 48);
        assert_eq!(offset_of!(mfxExtCodingOption2, DisableVUI), 58);
        assert_eq!(offset_of!(mfxExtCodingOption2, BufferingPeriodSEI), 60);

        assert_eq!(size_of::<mfxExtCodingOption3>(), 512);
        assert_eq!(size_of::<mfxExtVideoSignalInfo>(), 20);
        assert_eq!(size_of::<mfxFrameAllocRequest>(), 92);
        assert_eq!(size_of::<mfxFrameAllocResponse>(), 32);
        assert_eq!(size_of::<mfxFrameAllocator>(), 64);
        assert_eq!(offset_of!(mfxFrameAllocator, pthis), 16);
        assert_eq!(offset_of!(mfxFrameAllocator, Alloc), 24);
        assert_eq!(offset_of!(mfxFrameAllocator, GetHDL), 48);
        assert_eq!(offset_of!(mfxFrameAllocator, Free), 56);
    }

    #[test]
    fn brc_params_handle_normal_and_high_bitrates() {
        let (mult, target, buf, init) = compute_brc_params(8_000_000, 60);
        assert_eq!(mult, 2);
        assert_eq!(target, 4_000);
        assert!(buf >= 4 && init < buf);
        assert_eq!(compute_reset_target_kbps(12_000_000, mult), 6_000);

        // 120 Mbps fits within mult=2 without overflow.
        let (mult_hi, target_hi, buf_hi, init_hi) = compute_brc_params(120_000_000, 60);
        assert!(mult_hi >= 2);
        assert!((target_hi as u64) * (mult_hi as u64) >= 120_000);
        assert!(init_hi < buf_hi);
    }

    #[test]
    fn timeout_to_wait_ms_avoids_sub_ms_zero_spin() {
        assert_eq!(timeout_to_wait_ms(Duration::ZERO), 0);
        assert_eq!(timeout_to_wait_ms(Duration::from_micros(250)), 1);
        assert_eq!(timeout_to_wait_ms(Duration::from_millis(12)), 12);
    }
}

#[cfg(target_pointer_width = "64")]
mod impl_desc_layout_asserts {
    use super::*;
    use std::mem::{align_of, offset_of, size_of};

    const _: () = assert!(size_of::<mfxExtendedDeviceId>() == 196);
    const _: () = assert!(align_of::<mfxExtendedDeviceId>() == 4);
    const _: () = assert!(offset_of!(mfxExtendedDeviceId, PCIDomain) == 8);
    const _: () = assert!(offset_of!(mfxExtendedDeviceId, DeviceLUID) == 24);
    const _: () = assert!(offset_of!(mfxExtendedDeviceId, LUIDDeviceNodeMask) == 32);
    const _: () = assert!(offset_of!(mfxExtendedDeviceId, LUIDValid) == 36);
    const _: () = assert!(offset_of!(mfxExtendedDeviceId, RevisionID) == 48);
    const _: () = assert!(offset_of!(mfxExtendedDeviceId, DeviceName) == 68);

    const _: () = assert!(size_of::<mfxDeviceDescription>() == 160);
    const _: () = assert!(align_of::<mfxDeviceDescription>() == 8);
    const _: () = assert!(offset_of!(mfxDeviceDescription, DeviceID) == 16);
    const _: () = assert!(offset_of!(mfxDeviceDescription, NumSubDevices) == 144);
    const _: () = assert!(offset_of!(mfxDeviceDescription, SubDevices) == 152);

    const _: () = assert!(size_of::<mfxImplDescriptionPrefix>() == 472);
    const _: () = assert!(align_of::<mfxImplDescriptionPrefix>() == 8);
    const _: () = assert!(offset_of!(mfxImplDescriptionPrefix, Impl) == 4);
    const _: () = assert!(offset_of!(mfxImplDescriptionPrefix, AccelerationMode) == 8);
    const _: () = assert!(offset_of!(mfxImplDescriptionPrefix, ApiVersion) == 12);
    const _: () = assert!(offset_of!(mfxImplDescriptionPrefix, ImplName) == 16);
    const _: () = assert!(offset_of!(mfxImplDescriptionPrefix, License) == 48);
    const _: () = assert!(offset_of!(mfxImplDescriptionPrefix, Keywords) == 176);
    const _: () = assert!(offset_of!(mfxImplDescriptionPrefix, VendorID) == 304);
    const _: () = assert!(offset_of!(mfxImplDescriptionPrefix, VendorImplID) == 308);
    const _: () = assert!(offset_of!(mfxImplDescriptionPrefix, Dev) == 312);
}
