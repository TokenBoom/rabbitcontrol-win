//! `cuviddec.h`（解码器创建/解码/映射）类型，对照 `dynlink_cuviddec.h`。
//!
//! Windows LLP64：`tcu_ulong` = `unsigned long` = 32 位，故 [`CUVIDDECODECREATEINFO`] 内凡 `tcu_ulong` 均为 `u32`。

use std::ffi::c_void;

use super::cuda::{CUresult, CUstream};

/// `CUvideodecoder`。
pub type CUvideodecoder = *mut c_void;
/// `CUvideoctxlock`。
pub type CUvideoctxlock = *mut c_void;
/// `CUvideotimestamp`（`long long`）。
pub type CUvideotimestamp = i64;

// ---- 枚举（C 枚举按 `unsigned int` 宽度传递）----

/// `cudaVideoCodec_H264`。
pub const CUDA_VIDEO_CODEC_H264: u32 = 4;
/// `cudaVideoCodec_HEVC`。
pub const CUDA_VIDEO_CODEC_HEVC: u32 = 8;
/// `cudaVideoCodec_AV1`。
pub const CUDA_VIDEO_CODEC_AV1: u32 = 11;

/// `cudaVideoSurfaceFormat_NV12`。
pub const CUDA_VIDEO_SURFACE_FORMAT_NV12: u32 = 0;
/// `cudaVideoSurfaceFormat_P016`。
pub const CUDA_VIDEO_SURFACE_FORMAT_P016: u32 = 1;

/// `cudaVideoDeinterlaceMode_Weave`（逐行/不去隔行）。
pub const CUDA_VIDEO_DEINTERLACE_WEAVE: u32 = 0;

/// `cudaVideoChromaFormat_420`。
pub const CUDA_VIDEO_CHROMA_FORMAT_420: u32 = 1;

/// `cudaVideoCreate_Default`。
pub const CUDA_VIDEO_CREATE_DEFAULT: u32 = 0;
/// `cudaVideoCreate_PreferCUVID`（专用视频引擎）。
pub const CUDA_VIDEO_CREATE_PREFER_CUVID: u32 = 4;

/// `CUVIDDECODECAPS`。
///
/// 偏移推算：eCodecType 0, eChromaFormat 4, nBitDepthMinus8 8, reserved1[3] 12..24,
/// bIsSupported 24, nNumNVDECs 25, nOutputFormatMask(u16) 26, nMaxWidth 28, nMaxHeight 32,
/// nMaxMBCount 36, nMinWidth(u16) 40, nMinHeight(u16) 42, bIsHistogramSupported 44,
/// nCounterBitDepth 45, nMaxHistogramBins(u16) 46, bIsDecodeStatsSupported 48, reserved4[3] 49..52,
/// reserved3[9] 52..88 → 共 88（对齐 4）。
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CUVIDDECODECAPS {
    pub eCodecType: u32,
    pub eChromaFormat: u32,
    pub nBitDepthMinus8: u32,
    pub reserved1: [u32; 3],
    pub bIsSupported: u8,
    pub nNumNVDECs: u8,
    /// bit n 置位 = 支持 `cudaVideoSurfaceFormat` 值 n 的输出。
    pub nOutputFormatMask: u16,
    pub nMaxWidth: u32,
    pub nMaxHeight: u32,
    pub nMaxMBCount: u32,
    pub nMinWidth: u16,
    pub nMinHeight: u16,
    pub bIsHistogramSupported: u8,
    pub nCounterBitDepth: u8,
    pub nMaxHistogramBins: u16,
    pub bIsDecodeStatsSupported: u8,
    pub reserved4: [u8; 3],
    pub reserved3: [u32; 9],
}

/// `CUVIDDECODECREATEINFO` 内的匿名 `{short left, top, right, bottom}`（8 字节，对齐 2）。
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CuvidRect16 {
    pub left: i16,
    pub top: i16,
    pub right: i16,
    pub bottom: i16,
}

/// `CUVIDDECODECREATEINFO`（Windows x64，`tcu_ulong` = 4 字节）。
///
/// 偏移推算：ulWidth 0, ulHeight 4, ulNumDecodeSurfaces 8, CodecType 12, ChromaFormat 16,
/// ulCreationFlags 20, bitDepthMinus8 24, ulIntraDecodeOnly 28, ulMaxWidth 32, ulMaxHeight 36,
/// Reserved1 40, display_area 44..52, OutputFormat 52, DeinterlaceMode 56, ulTargetWidth 60,
/// ulTargetHeight 64, ulNumOutputSurfaces 68, vidLock(ptr, 8 对齐) 72..80, target_rect 80..88,
/// enableHistogram 88, enableDecodeFeatures 92, Reserved2[3] 96..108 → 尾部填充到 8 对齐 = 112。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CUVIDDECODECREATEINFO {
    pub ulWidth: u32,
    pub ulHeight: u32,
    pub ulNumDecodeSurfaces: u32,
    pub CodecType: u32,
    pub ChromaFormat: u32,
    pub ulCreationFlags: u32,
    pub bitDepthMinus8: u32,
    pub ulIntraDecodeOnly: u32,
    pub ulMaxWidth: u32,
    pub ulMaxHeight: u32,
    pub Reserved1: u32,
    pub display_area: CuvidRect16,
    pub OutputFormat: u32,
    pub DeinterlaceMode: u32,
    pub ulTargetWidth: u32,
    pub ulTargetHeight: u32,
    pub ulNumOutputSurfaces: u32,
    pub vidLock: CUvideoctxlock,
    pub target_rect: CuvidRect16,
    pub enableHistogram: u32,
    pub enableDecodeFeatures: u32,
    pub Reserved2: [u32; 3],
}

impl Default for CUVIDDECODECREATEINFO {
    fn default() -> Self {
        // SAFETY: 整数/裸指针/嵌套整数结构，全零合法。
        unsafe { std::mem::zeroed() }
    }
}

/// `CUVIDPICPARAMS` 头部到 `CodecSpecific` 之前的字段 + 4096 字节不透明联合体。
///
/// 解码路径里它只由 parser 的 `pfnDecodePicture` 回调交给我们、我们原样转交
/// `cuvidDecodePicture`，所以联合体（含 H264/HEVC/AV1 等全部编解码专属参数）按不透明字节处理，
/// 仅公开头部字段（`CurrPicIdx` 等）。
///
/// 偏移推算：PicWidthInMbs 0, FrameHeightInMbs 4, CurrPicIdx 8, field_pic_flag 12,
/// bottom_field_flag 16, second_field 20, nBitstreamDataLen 24, pBitstreamData(8 对齐) 32,
/// nNumSlices 40, pSliceDataOffsets 48, ref_pic_flag 56, intra_pic_flag 60, timestamp 64,
/// Reserved[28] 72..184, CodecSpecific（`unsigned int CodecReserved[1024]` = 4096 字节；
/// 其余成员含指针故联合体按 8 对齐，184 = 23×8 已对齐）184..4280 → 共 4280。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CUVIDPICPARAMS {
    pub PicWidthInMbs: i32,
    pub FrameHeightInMbs: i32,
    pub CurrPicIdx: i32,
    pub field_pic_flag: i32,
    pub bottom_field_flag: i32,
    pub second_field: i32,
    pub nBitstreamDataLen: u32,
    pub pBitstreamData: *const u8,
    pub nNumSlices: u32,
    pub pSliceDataOffsets: *const u32,
    pub ref_pic_flag: i32,
    pub intra_pic_flag: i32,
    pub timestamp: CUvideotimestamp,
    pub Reserved: [u32; 28],
    /// 编解码专属参数联合体（不透明，8 字节对齐，4096 字节）。
    pub CodecSpecific: [u64; 512],
}

/// `CUVIDPROCPARAMSEXT`（仅为 [`CUVIDPROCPARAMS::pCuvidProcExt`] 指向类型，我们总传空）。
///
/// decode_stats_size 0, reserved1[31] 4..128, decode_stats_dptr 128, reserved_ptr[15] 136..256 → 256。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CUVIDPROCPARAMSEXT {
    pub decode_stats_size: u32,
    pub reserved1: [u32; 31],
    pub decode_stats_dptr: *mut u64,
    pub reserved_ptr: [*mut c_void; 15],
}

/// `CUVIDPROCPARAMS`。
///
/// 偏移推算：progressive_frame 0, second_field 4, top_field_first 8, unpaired_field 12,
/// reserved_flags 16, reserved_zero 20, raw_input_dptr(u64) 24, raw_input_pitch 32,
/// raw_input_format 36, raw_output_dptr 40, raw_output_pitch 48, Reserved1 52,
/// output_stream(ptr) 56, Reserved[46] 64..248, histogram_dptr 248, pCuvidProcExt 256 → 共 264。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CUVIDPROCPARAMS {
    pub progressive_frame: i32,
    pub second_field: i32,
    pub top_field_first: i32,
    pub unpaired_field: i32,
    pub reserved_flags: u32,
    pub reserved_zero: u32,
    pub raw_input_dptr: u64,
    pub raw_input_pitch: u32,
    pub raw_input_format: u32,
    pub raw_output_dptr: u64,
    pub raw_output_pitch: u32,
    pub Reserved1: u32,
    pub output_stream: CUstream,
    pub Reserved: [u32; 46],
    pub histogram_dptr: *mut u64,
    pub pCuvidProcExt: *mut CUVIDPROCPARAMSEXT,
}

impl Default for CUVIDPROCPARAMS {
    fn default() -> Self {
        // SAFETY: 整数/裸指针，全零合法。
        unsafe { std::mem::zeroed() }
    }
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    use std::mem::{offset_of, size_of};
    assert!(size_of::<CUVIDDECODECAPS>() == 88);
    assert!(offset_of!(CUVIDDECODECAPS, nMaxWidth) == 28);
    assert!(offset_of!(CUVIDDECODECAPS, nMinWidth) == 40);
    assert!(offset_of!(CUVIDDECODECAPS, reserved3) == 52);

    assert!(size_of::<CuvidRect16>() == 8);
    assert!(size_of::<CUVIDDECODECREATEINFO>() == 112);
    assert!(offset_of!(CUVIDDECODECREATEINFO, display_area) == 44);
    assert!(offset_of!(CUVIDDECODECREATEINFO, OutputFormat) == 52);
    assert!(offset_of!(CUVIDDECODECREATEINFO, vidLock) == 72);
    assert!(offset_of!(CUVIDDECODECREATEINFO, target_rect) == 80);
    assert!(offset_of!(CUVIDDECODECREATEINFO, Reserved2) == 96);

    assert!(size_of::<CUVIDPICPARAMS>() == 4280);
    assert!(offset_of!(CUVIDPICPARAMS, CurrPicIdx) == 8);
    assert!(offset_of!(CUVIDPICPARAMS, pBitstreamData) == 32);
    assert!(offset_of!(CUVIDPICPARAMS, pSliceDataOffsets) == 48);
    assert!(offset_of!(CUVIDPICPARAMS, timestamp) == 64);
    assert!(offset_of!(CUVIDPICPARAMS, CodecSpecific) == 184);

    assert!(size_of::<CUVIDPROCPARAMSEXT>() == 256);
    assert!(size_of::<CUVIDPROCPARAMS>() == 264);
    assert!(offset_of!(CUVIDPROCPARAMS, raw_input_dptr) == 24);
    assert!(offset_of!(CUVIDPROCPARAMS, output_stream) == 56);
    assert!(offset_of!(CUVIDPROCPARAMS, Reserved) == 64);
    assert!(offset_of!(CUVIDPROCPARAMS, pCuvidProcExt) == 256);
};

// ---- 函数指针类型 ----

/// `cuvidGetDecoderCaps`。
pub type FnCuvidGetDecoderCaps = unsafe extern "system" fn(pdc: *mut CUVIDDECODECAPS) -> CUresult;
/// `cuvidCreateDecoder`。
pub type FnCuvidCreateDecoder = unsafe extern "system" fn(
    decoder: *mut CUvideodecoder,
    info: *mut CUVIDDECODECREATEINFO,
) -> CUresult;
/// `cuvidDestroyDecoder`。
pub type FnCuvidDestroyDecoder = unsafe extern "system" fn(decoder: CUvideodecoder) -> CUresult;
/// `cuvidDecodePicture`。
pub type FnCuvidDecodePicture =
    unsafe extern "system" fn(decoder: CUvideodecoder, pic: *mut CUVIDPICPARAMS) -> CUresult;
/// `cuvidMapVideoFrame64`（`__CUVID_DEVPTR64` 下 `cuvidMapVideoFrame` 的实际导出名）。
pub type FnCuvidMapVideoFrame64 = unsafe extern "system" fn(
    decoder: CUvideodecoder,
    pic_idx: i32,
    dev_ptr: *mut u64,
    pitch: *mut u32,
    vpp: *mut CUVIDPROCPARAMS,
) -> CUresult;
/// `cuvidUnmapVideoFrame64`。
pub type FnCuvidUnmapVideoFrame64 =
    unsafe extern "system" fn(decoder: CUvideodecoder, dev_ptr: u64) -> CUresult;
/// `cuvidCtxLockCreate`。
pub type FnCuvidCtxLockCreate =
    unsafe extern "system" fn(lock: *mut CUvideoctxlock, ctx: super::cuda::CUcontext) -> CUresult;
/// `cuvidCtxLockDestroy`。
pub type FnCuvidCtxLockDestroy = unsafe extern "system" fn(lock: CUvideoctxlock) -> CUresult;
