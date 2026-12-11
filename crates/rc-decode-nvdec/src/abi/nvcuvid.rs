//! `nvcuvid.h`（解析器）类型，对照 `dynlink_nvcuvid.h`。

use std::ffi::c_void;

use super::cuda::CUresult;
use super::cuviddec::{CUvideotimestamp, CUVIDPICPARAMS};

/// `CUvideoparser`。
pub type CUvideoparser = *mut c_void;

/// `CUvideopacketflags::CUVID_PKT_ENDOFSTREAM`。
pub const CUVID_PKT_ENDOFSTREAM: u32 = 0x01;
/// `CUVID_PKT_TIMESTAMP`（`timestamp` 字段有效）。
pub const CUVID_PKT_TIMESTAMP: u32 = 0x02;
/// `CUVID_PKT_DISCONTINUITY`。
pub const CUVID_PKT_DISCONTINUITY: u32 = 0x04;
/// `CUVID_PKT_ENDOFPICTURE`（包内恰含一幅完整画面，解析器可立即输出）。
pub const CUVID_PKT_ENDOFPICTURE: u32 = 0x08;
/// `CUVID_PKT_NOTIFY_EOS`。
pub const CUVID_PKT_NOTIFY_EOS: u32 = 0x10;

/// `CUVIDEOFORMAT.video_signal_description`：`{uchar video_format:3, video_full_range_flag:1,
/// reserved_zero_bits:4; uchar color_primaries, transfer_characteristics, matrix_coefficients}`。
///
/// 位域在 MSVC/GCC 上均从低位起分配：bit0..2 = video_format，bit3 = full_range，bit4..7 保留。
/// 后三个成员是非位域 `uchar`，各占独立字节 → 共 4 字节，对齐 1。
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CuvidVideoSignalDescription {
    /// 位域字节（见结构说明，用 [`Self::video_format`] 等访问）。
    pub flags: u8,
    pub color_primaries: u8,
    pub transfer_characteristics: u8,
    pub matrix_coefficients: u8,
}

impl CuvidVideoSignalDescription {
    /// 位域 `video_format`（3 位）。
    pub const fn video_format(&self) -> u8 {
        self.flags & 0b0000_0111
    }
    /// 位域 `video_full_range_flag`（1 位）。
    pub const fn full_range(&self) -> bool {
        self.flags & 0b0000_1000 != 0
    }
    /// 按 C 位域规则打包 `flags` 字节（`video_format` 仅取低 3 位）。
    pub const fn pack_flags(video_format: u8, full_range: bool) -> u8 {
        (video_format & 0b111) | ((full_range as u8) << 3)
    }
}

/// `CUVIDEOFORMAT.frame_rate`。
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CuvidFrameRate {
    pub numerator: u32,
    pub denominator: u32,
}

/// `CUVIDEOFORMAT.display_area`（`int` 四元组）。
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CuvidRect32 {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// `CUVIDEOFORMAT.display_aspect_ratio`。
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CuvidAspectRatio {
    pub x: i32,
    pub y: i32,
}

/// `CUVIDEOFORMAT`。
///
/// 偏移推算：codec 0, frame_rate 4..12, progressive_sequence 12, bit_depth_luma_minus8 13,
/// bit_depth_chroma_minus8 14, min_num_decode_surfaces 15, coded_width 16, coded_height 20,
/// display_area 24..40, chroma_format 40, bitrate 44, display_aspect_ratio 48..56,
/// video_signal_description 56..60, seqhdr_data_length 60 → 共 64（对齐 4）。
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CUVIDEOFORMAT {
    pub codec: u32,
    pub frame_rate: CuvidFrameRate,
    pub progressive_sequence: u8,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub min_num_decode_surfaces: u8,
    pub coded_width: u32,
    pub coded_height: u32,
    pub display_area: CuvidRect32,
    pub chroma_format: u32,
    pub bitrate: u32,
    pub display_aspect_ratio: CuvidAspectRatio,
    pub video_signal_description: CuvidVideoSignalDescription,
    pub seqhdr_data_length: u32,
}

/// `CUVIDEOFORMATEX`：`format`(64) + 1024 字节联合体（`CUVIDAV1SEQHDR` / `raw_seqhdr_data`）= 1088。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CUVIDEOFORMATEX {
    pub format: CUVIDEOFORMAT,
    pub raw_seqhdr_data: [u8; 1024],
}

/// `CUVIDOPERATINGPOINTINFO`：`codec`(4) + 1024 字节联合体 = 1028（对齐 4）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CUVIDOPERATINGPOINTINFO {
    pub codec: u32,
    pub CodecReserved: [u8; 1024],
}

/// `CUVIDSEIMESSAGEINFO`：pSEIData 0, pSEIMessage 8, sei_message_count 16, picIdx 20 → 24。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CUVIDSEIMESSAGEINFO {
    pub pSEIData: *mut c_void,
    pub pSEIMessage: *mut c_void,
    pub sei_message_count: u32,
    pub picIdx: u32,
}

/// `CUVIDSOURCEDATAPACKET`（Windows：`tcu_ulong` = 4 字节）。
///
/// flags 0, payload_size 4, payload(ptr) 8, timestamp(i64) 16 → 24。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CUVIDSOURCEDATAPACKET {
    pub flags: u32,
    pub payload_size: u32,
    pub payload: *const u8,
    pub timestamp: CUvideotimestamp,
}

impl Default for CUVIDSOURCEDATAPACKET {
    fn default() -> Self {
        Self {
            flags: 0,
            payload_size: 0,
            payload: std::ptr::null(),
            timestamp: 0,
        }
    }
}

/// `CUVIDPARSERDISPINFO`：4 个 `int` 共 16 字节 + `timestamp`(8) = 24。
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CUVIDPARSERDISPINFO {
    pub picture_index: i32,
    pub progressive_frame: i32,
    pub top_field_first: i32,
    pub repeat_first_field: i32,
    pub timestamp: CUvideotimestamp,
}

/// `PFNVIDSEQUENCECALLBACK`（返回 ≤0 失败，>1 表示解码表面数覆盖）。
pub type PFNVIDSEQUENCECALLBACK =
    Option<unsafe extern "system" fn(user: *mut c_void, fmt: *mut CUVIDEOFORMAT) -> i32>;
/// `PFNVIDDECODECALLBACK`（返回 0 失败）。
pub type PFNVIDDECODECALLBACK =
    Option<unsafe extern "system" fn(user: *mut c_void, pic: *mut CUVIDPICPARAMS) -> i32>;
/// `PFNVIDDISPLAYCALLBACK`（返回 0 失败）。
pub type PFNVIDDISPLAYCALLBACK =
    Option<unsafe extern "system" fn(user: *mut c_void, info: *mut CUVIDPARSERDISPINFO) -> i32>;
/// `PFNVIDOPPOINTCALLBACK`（AV1 operating point）。
pub type PFNVIDOPPOINTCALLBACK =
    Option<unsafe extern "system" fn(user: *mut c_void, info: *mut CUVIDOPERATINGPOINTINFO) -> i32>;
/// `PFNVIDSEIMSGCALLBACK`。
pub type PFNVIDSEIMSGCALLBACK =
    Option<unsafe extern "system" fn(user: *mut c_void, info: *mut CUVIDSEIMESSAGEINFO) -> i32>;

/// `CUVIDPARSERPARAMS.bAnnexb`（位 0）。
pub const PARSER_FLAG_ANNEXB: u32 = 1 << 0;
/// `CUVIDPARSERPARAMS.bMemoryOptimize`（位 1）。
pub const PARSER_FLAG_MEMORY_OPTIMIZE: u32 = 1 << 1;

/// 按 C 位域规则打包 `CUVIDPARSERPARAMS` 的 `{uint bAnnexb:1, bMemoryOptimize:1, uReserved:30}`
/// （从最低位起分配，保留位恒 0）。
pub const fn pack_parser_flags(annexb: bool, memory_optimize: bool) -> u32 {
    ((annexb as u32) * PARSER_FLAG_ANNEXB)
        | ((memory_optimize as u32) * PARSER_FLAG_MEMORY_OPTIMIZE)
}

/// `CUVIDPARSERPARAMS`。
///
/// 偏移推算：CodecType 0, ulMaxNumDecodeSurfaces 4, ulClockRate 8, ulErrorThreshold 12,
/// ulMaxDisplayDelay 16, 位域 u32 20, uReserved1[4] 24..40, pUserData 40, 5 个回调指针 48..88,
/// pvReserved2[5] 88..128, pExtVideoInfo 128 → 共 136。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CUVIDPARSERPARAMS {
    pub CodecType: u32,
    pub ulMaxNumDecodeSurfaces: u32,
    pub ulClockRate: u32,
    pub ulErrorThreshold: u32,
    pub ulMaxDisplayDelay: u32,
    /// `bAnnexb:1 | bMemoryOptimize:1 | uReserved:30`，用 [`pack_parser_flags`] 生成。
    pub flags: u32,
    pub uReserved1: [u32; 4],
    pub pUserData: *mut c_void,
    pub pfnSequenceCallback: PFNVIDSEQUENCECALLBACK,
    pub pfnDecodePicture: PFNVIDDECODECALLBACK,
    pub pfnDisplayPicture: PFNVIDDISPLAYCALLBACK,
    pub pfnGetOperatingPoint: PFNVIDOPPOINTCALLBACK,
    pub pfnGetSEIMsg: PFNVIDSEIMSGCALLBACK,
    pub pvReserved2: [*mut c_void; 5],
    pub pExtVideoInfo: *mut CUVIDEOFORMATEX,
}

impl Default for CUVIDPARSERPARAMS {
    fn default() -> Self {
        // SAFETY: 整数/裸指针/`Option<extern fn>`（None=全零），全零合法。
        unsafe { std::mem::zeroed() }
    }
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    use std::mem::{align_of, offset_of, size_of};
    assert!(size_of::<CuvidVideoSignalDescription>() == 4);
    assert!(size_of::<CUVIDEOFORMAT>() == 64);
    assert!(align_of::<CUVIDEOFORMAT>() == 4);
    assert!(offset_of!(CUVIDEOFORMAT, coded_width) == 16);
    assert!(offset_of!(CUVIDEOFORMAT, display_area) == 24);
    assert!(offset_of!(CUVIDEOFORMAT, chroma_format) == 40);
    assert!(offset_of!(CUVIDEOFORMAT, display_aspect_ratio) == 48);
    assert!(offset_of!(CUVIDEOFORMAT, video_signal_description) == 56);
    assert!(offset_of!(CUVIDEOFORMAT, seqhdr_data_length) == 60);
    assert!(size_of::<CUVIDEOFORMATEX>() == 1088);
    assert!(size_of::<CUVIDOPERATINGPOINTINFO>() == 1028);
    assert!(size_of::<CUVIDSEIMESSAGEINFO>() == 24);
    assert!(size_of::<CUVIDSOURCEDATAPACKET>() == 24);
    assert!(offset_of!(CUVIDSOURCEDATAPACKET, payload) == 8);
    assert!(offset_of!(CUVIDSOURCEDATAPACKET, timestamp) == 16);
    assert!(size_of::<CUVIDPARSERDISPINFO>() == 24);
    assert!(size_of::<CUVIDPARSERPARAMS>() == 136);
    assert!(offset_of!(CUVIDPARSERPARAMS, flags) == 20);
    assert!(offset_of!(CUVIDPARSERPARAMS, pUserData) == 40);
    assert!(offset_of!(CUVIDPARSERPARAMS, pfnSequenceCallback) == 48);
    assert!(offset_of!(CUVIDPARSERPARAMS, pfnGetSEIMsg) == 80);
    assert!(offset_of!(CUVIDPARSERPARAMS, pExtVideoInfo) == 128);
};

// ---- 函数指针类型 ----

/// `cuvidCreateVideoParser`。
pub type FnCuvidCreateVideoParser = unsafe extern "system" fn(
    parser: *mut CUvideoparser,
    params: *mut CUVIDPARSERPARAMS,
) -> CUresult;
/// `cuvidParseVideoData`。
pub type FnCuvidParseVideoData = unsafe extern "system" fn(
    parser: CUvideoparser,
    packet: *mut CUVIDSOURCEDATAPACKET,
) -> CUresult;
/// `cuvidDestroyVideoParser`。
pub type FnCuvidDestroyVideoParser = unsafe extern "system" fn(parser: CUvideoparser) -> CUresult;
