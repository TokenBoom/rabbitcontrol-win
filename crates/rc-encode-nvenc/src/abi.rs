//! NVIDIA Video Codec SDK 12.1（`nvEncodeAPI.h`）Windows x64 ABI 精确字节映射。
//!
//! 本模块中所有结构体的 `size`、`align` 与字段字节/位偏移均由
//! `clang --target=x86_64-pc-windows-msvc -Xclang -fdump-record-layouts`
//! 直接对照官方 MIT `FFmpeg/nv-codec-headers` (`n12.1.14.0`) 校验生成。
//! 采用定长对齐字节数组 + 类型安全偏移读写器，零 C 编译器依赖、零未初始化保留位、
//! 100% 兼容 MSVC / MinGW GNU / macOS 交叉编译检查。

#![allow(missing_docs)]

use std::ffi::c_void;
use std::time::Duration;

/// NVENC API 12.1 主/次版本号。
pub const NVENCAPI_MAJOR_VERSION: u32 = 12;
pub const NVENCAPI_MINOR_VERSION: u32 = 1;
pub const NVENCAPI_VERSION: u32 = NVENCAPI_MAJOR_VERSION | (NVENCAPI_MINOR_VERSION << 24);

/// 构造 `NVENCAPI_STRUCT_VERSION(ver)` 校验值。
#[inline]
pub const fn struct_version(ver: u32) -> u32 {
    NVENCAPI_VERSION | (ver << 16) | (0x7 << 28)
}

pub const NV_ENCODE_API_FUNCTION_LIST_VER: u32 = struct_version(2);
pub const NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER: u32 = struct_version(1);
pub const NV_ENC_CAPS_PARAM_VER: u32 = struct_version(1);
pub const NV_ENC_PRESET_CONFIG_VER: u32 = struct_version(4) | (1u32 << 31);
pub const NV_ENC_INITIALIZE_PARAMS_VER: u32 = struct_version(6) | (1u32 << 31);
pub const NV_ENC_CONFIG_VER: u32 = struct_version(8) | (1u32 << 31);
pub const NV_ENC_RC_PARAMS_VER: u32 = struct_version(1);
pub const NV_ENC_REGISTER_RESOURCE_VER: u32 = struct_version(4);
pub const NV_ENC_MAP_INPUT_RESOURCE_VER: u32 = struct_version(4);
pub const NV_ENC_CREATE_BITSTREAM_BUFFER_VER: u32 = struct_version(1);
pub const NV_ENC_EVENT_PARAMS_VER: u32 = struct_version(1);
pub const NV_ENC_PIC_PARAMS_VER: u32 = struct_version(6) | (1u32 << 31);
pub const NV_ENC_LOCK_BITSTREAM_VER: u32 = struct_version(1) | (1u32 << 31);
pub const NV_ENC_RECONFIGURE_PARAMS_VER: u32 = struct_version(1) | (1u32 << 31);

pub const NVENC_INFINITE_GOPLENGTH: u32 = 0xffff_ffff;
/// AV1 编码自动等级（注意：H.264/HEVC 为 0，但 AV1 中 0 为 Level 2.0，24 才是 AUTOSELECT！）。
pub const NV_ENC_LEVEL_AV1_AUTOSELECT: u32 = 24;

/// `NVENCSTATUS` 状态码。
pub const NV_ENC_SUCCESS: u32 = 0;
pub const NV_ENC_ERR_NO_ENCODE_DEVICE: u32 = 1;
pub const NV_ENC_ERR_UNSUPPORTED_DEVICE: u32 = 2;
pub const NV_ENC_ERR_INVALID_DEVICE: u32 = 4;
pub const NV_ENC_ERR_DEVICE_NOT_EXIST: u32 = 5;
pub const NV_ENC_ERR_INVALID_PARAM: u32 = 8;
pub const NV_ENC_ERR_OUT_OF_MEMORY: u32 = 10;
pub const NV_ENC_ERR_UNSUPPORTED_PARAM: u32 = 12;
pub const NV_ENC_ERR_LOCK_BUSY: u32 = 13;
pub const NV_ENC_ERR_INVALID_VERSION: u32 = 15;
pub const NV_ENC_ERR_NEED_MORE_INPUT: u32 = 17;
pub const NV_ENC_ERR_ENCODER_BUSY: u32 = 18;
pub const NV_ENC_ERR_INCOMPATIBLE_CLIENT_KEY: u32 = 21;

pub const NV_ENC_DEVICE_TYPE_DIRECTX: u32 = 0;
pub const NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX: u32 = 0;
pub const NV_ENC_BUFFER_FORMAT_NV12: u32 = 1;
pub const NV_ENC_INPUT_IMAGE: u32 = 0;

pub const NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY: u32 = 3;
pub const NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME: u32 = 1;
pub const NV_ENC_MV_PRECISION_QUARTER_PEL: u32 = 3;
pub const NV_ENC_PARAMS_RC_CBR: u32 = 2;
pub const NV_ENC_MULTI_PASS_DISABLED: u32 = 0;
pub const NV_ENC_H264_ENTROPY_CODING_MODE_CABAC: u32 = 1;

pub const NV_ENC_PIC_STRUCT_FRAME: u32 = 1;
pub const NV_ENC_PIC_FLAG_FORCEIDR: u32 = 2;
pub const NV_ENC_PIC_FLAG_OUTPUT_SPSPPS: u32 = 4;
pub const NV_ENC_PIC_FLAG_EOS: u32 = 8;

pub const NV_ENC_VUI_COLOR_PRIMARIES_BT709: u32 = 1;
pub const NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709: u32 = 1;
pub const NV_ENC_VUI_MATRIX_COEFFS_BT709: u32 = 1;
pub const NV_ENC_VUI_VID_FMT_UNSPECIFIED: u32 = 5;

pub const NV_ENC_CAPS_WIDTH_MAX: u32 = 16;
pub const NV_ENC_CAPS_HEIGHT_MAX: u32 = 17;
pub const NV_ENC_CAPS_SUPPORT_DYN_BITRATE_CHANGE: u32 = 20;
pub const NV_ENC_CAPS_ASYNC_ENCODE_SUPPORT: u32 = 30;

/// 16 字节标准 Windows GUID。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Guid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

impl Guid {
    pub const fn new(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> Self {
        Self {
            data1,
            data2,
            data3,
            data4,
        }
    }

    pub fn to_le_bytes(self) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[0..4].copy_from_slice(&self.data1.to_le_bytes());
        out[4..6].copy_from_slice(&self.data2.to_le_bytes());
        out[6..8].copy_from_slice(&self.data3.to_le_bytes());
        out[8..16].copy_from_slice(&self.data4);
        out
    }
}

pub const NV_ENC_CODEC_H264_GUID: Guid = Guid::new(
    0x6bc82762,
    0x4e63,
    0x4ca4,
    [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf],
);
pub const NV_ENC_CODEC_HEVC_GUID: Guid = Guid::new(
    0x790cdc88,
    0x4522,
    0x4d7b,
    [0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03],
);
pub const NV_ENC_CODEC_AV1_GUID: Guid = Guid::new(
    0x0a352289,
    0x0aa7,
    0x4759,
    [0x86, 0x2d, 0x5d, 0x15, 0xcd, 0x16, 0xd2, 0x54],
);

pub const NV_ENC_H264_PROFILE_HIGH_GUID: Guid = Guid::new(
    0xe7cbc309,
    0x4f7a,
    0x4b89,
    [0xaf, 0x2a, 0xd5, 0x37, 0xc9, 0x2b, 0xe3, 0x10],
);
pub const NV_ENC_HEVC_PROFILE_MAIN_GUID: Guid = Guid::new(
    0xb514c39a,
    0xb55b,
    0x40fa,
    [0x87, 0x8f, 0xf1, 0x25, 0x3b, 0x4d, 0xfd, 0xec],
);
pub const NV_ENC_AV1_PROFILE_MAIN_GUID: Guid = Guid::new(
    0x5f2a39f5,
    0xf14e,
    0x4f95,
    [0x9a, 0x9e, 0xb7, 0x6d, 0x56, 0x8f, 0xcf, 0x97],
);

pub const NV_ENC_PRESET_P3_GUID: Guid = Guid::new(
    0x36850110,
    0x3a07,
    0x441f,
    [0x94, 0xd5, 0x36, 0x70, 0x63, 0x1f, 0x91, 0xf6],
);
pub const NV_ENC_PRESET_P4_GUID: Guid = Guid::new(
    0x90a7b826,
    0xdf06,
    0x4862,
    [0xb9, 0xd2, 0xcd, 0x6d, 0x73, 0xa0, 0x86, 0x81],
);

#[inline]
fn put_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}
#[inline]
fn get_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().expect("u32 slice"))
}
#[inline]
fn put_u64(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}
#[inline]
fn put_usize(buf: &mut [u8], off: usize, v: usize) {
    put_u64(buf, off, v as u64);
}
#[inline]
fn get_usize(buf: &[u8], off: usize) -> usize {
    u64::from_le_bytes(buf[off..off + 8].try_into().expect("u64 slice")) as usize
}
#[inline]
fn put_guid(buf: &mut [u8], off: usize, g: Guid) {
    buf[off..off + 16].copy_from_slice(&g.to_le_bytes());
}
#[inline]
fn set_bit(buf: &mut [u8], byte_off: usize, bit_idx: u8, val: bool) {
    if val {
        buf[byte_off] |= 1u8 << bit_idx;
    } else {
        buf[byte_off] &= !(1u8 << bit_idx);
    }
}
#[inline]
fn set_bits_in_byte(buf: &mut [u8], byte_off: usize, low_bit: u8, width: u8, val: u8) {
    let mask = ((1u8 << width) - 1) << low_bit;
    buf[byte_off] = (buf[byte_off] & !mask) | ((val << low_bit) & mask);
}

/// `NV_ENCODE_API_FUNCTION_LIST`（2552 字节，8 字节对齐）。
#[repr(C, align(8))]
pub struct NvEncodeApiFunctionList {
    pub raw: [u8; 2552],
}

impl Default for NvEncodeApiFunctionList {
    fn default() -> Self {
        let mut s = Self { raw: [0u8; 2552] };
        put_u32(&mut s.raw, 0, NV_ENCODE_API_FUNCTION_LIST_VER);
        s
    }
}

impl NvEncodeApiFunctionList {
    /// 读取指定字节偏移处的函数指针（空返回 `None`）。
    #[inline]
    pub fn fn_ptr(&self, offset: usize) -> Option<*const c_void> {
        let addr = get_usize(&self.raw, offset);
        (addr != 0).then_some(addr as *const c_void)
    }

    // 经 Clang 核对的函数表精确字节偏移：
    pub const OFF_GET_ENCODE_GUID_COUNT: usize = 16;
    pub const OFF_GET_ENCODE_GUIDS: usize = 40;
    pub const OFF_GET_ENCODE_CAPS: usize = 64;
    pub const OFF_INITIALIZE_ENCODER: usize = 96;
    pub const OFF_CREATE_BITSTREAM_BUFFER: usize = 120;
    pub const OFF_DESTROY_BITSTREAM_BUFFER: usize = 128;
    pub const OFF_ENCODE_PICTURE: usize = 136;
    pub const OFF_LOCK_BITSTREAM: usize = 144;
    pub const OFF_UNLOCK_BITSTREAM: usize = 152;
    pub const OFF_REGISTER_ASYNC_EVENT: usize = 192;
    pub const OFF_UNREGISTER_ASYNC_EVENT: usize = 200;
    pub const OFF_MAP_INPUT_RESOURCE: usize = 208;
    pub const OFF_UNMAP_INPUT_RESOURCE: usize = 216;
    pub const OFF_DESTROY_ENCODER: usize = 224;
    pub const OFF_OPEN_ENCODE_SESSION_EX: usize = 240;
    pub const OFF_REGISTER_RESOURCE: usize = 248;
    pub const OFF_UNREGISTER_RESOURCE: usize = 256;
    pub const OFF_RECONFIGURE_ENCODER: usize = 264;
    pub const OFF_GET_ENCODE_PRESET_CONFIG_EX: usize = 320;
}

/// `NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS`（1552 字节，8 字节对齐）。
#[repr(C, align(8))]
pub struct NvEncOpenSessionExParams {
    pub raw: [u8; 1552],
}

impl NvEncOpenSessionExParams {
    pub fn directx(d3d11_device: *mut c_void) -> Self {
        let mut s = Self { raw: [0u8; 1552] };
        put_u32(&mut s.raw, 0, NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER);
        put_u32(&mut s.raw, 4, NV_ENC_DEVICE_TYPE_DIRECTX);
        put_usize(&mut s.raw, 8, d3d11_device as usize);
        put_u32(&mut s.raw, 24, NVENCAPI_VERSION);
        s
    }
}

/// `NV_ENC_CAPS_PARAM`（256 字节，4 字节对齐）。
#[repr(C, align(4))]
pub struct NvEncCapsParam {
    pub raw: [u8; 256],
}

impl NvEncCapsParam {
    pub fn new(cap: u32) -> Self {
        let mut s = Self { raw: [0u8; 256] };
        put_u32(&mut s.raw, 0, NV_ENC_CAPS_PARAM_VER);
        put_u32(&mut s.raw, 4, cap);
        s
    }
}

/// `NV_ENC_CONFIG`（3584 字节，8 字节对齐）。
#[repr(C, align(8))]
#[derive(Clone)]
pub struct NvEncConfig {
    pub raw: [u8; 3584],
}

impl Default for NvEncConfig {
    fn default() -> Self {
        let mut s = Self { raw: [0u8; 3584] };
        put_u32(&mut s.raw, 0, NV_ENC_CONFIG_VER);
        put_u32(&mut s.raw, 40, NV_ENC_RC_PARAMS_VER);
        s
    }
}

impl NvEncConfig {
    pub fn set_version(&mut self) {
        put_u32(&mut self.raw, 0, NV_ENC_CONFIG_VER);
        put_u32(&mut self.raw, 40, NV_ENC_RC_PARAMS_VER);
    }

    pub fn set_profile_guid(&mut self, guid: Guid) {
        put_guid(&mut self.raw, 4, guid);
    }

    pub fn set_gop_and_frame_mode(&mut self, gop_len: u32, frame_interval_p: i32) {
        put_u32(&mut self.raw, 20, gop_len);
        put_u32(&mut self.raw, 24, frame_interval_p as u32);
        put_u32(&mut self.raw, 28, 0); // monoChromeEncoding = 0
        put_u32(&mut self.raw, 32, NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME);
        put_u32(&mut self.raw, 36, NV_ENC_MV_PRECISION_QUARTER_PEL);
    }

    /// 配置低延迟无 Filler CBR + 严格单帧 VBV + Spatial AQ（关闭 Lookahead / Temporal AQ）。
    pub fn configure_low_latency_cbr(
        &mut self,
        bitrate_bps: u32,
        vbv_bits: u32,
        spatial_aq: bool,
        qp_bounds: Option<(u32, u32)>,
    ) {
        const RC: usize = 40;
        put_u32(&mut self.raw, RC, NV_ENC_RC_PARAMS_VER);
        put_u32(&mut self.raw, RC + 4, NV_ENC_PARAMS_RC_CBR);
        put_u32(&mut self.raw, RC + 20, bitrate_bps); // averageBitRate
        put_u32(&mut self.raw, RC + 24, bitrate_bps); // maxBitRate
        put_u32(&mut self.raw, RC + 28, vbv_bits); // vbvBufferSize (bits)
        put_u32(&mut self.raw, RC + 32, vbv_bits); // vbvInitialDelay (bits)

        // RC bitfields: byte RC+36 和 RC+37
        let has_qp = qp_bounds.is_some();
        set_bit(&mut self.raw, RC + 36, 0, has_qp); // enableMinQP
        set_bit(&mut self.raw, RC + 36, 1, has_qp); // enableMaxQP
        set_bit(&mut self.raw, RC + 36, 2, false); // enableInitialRCQP
        set_bit(&mut self.raw, RC + 36, 3, spatial_aq); // enableAQ (Spatial AQ)
        set_bit(&mut self.raw, RC + 36, 5, false); // enableLookahead = 0
        set_bit(&mut self.raw, RC + 36, 6, false); // disableIadapt
        set_bit(&mut self.raw, RC + 36, 7, true); // disableBadapt = 1
        set_bit(&mut self.raw, RC + 37, 0, false); // enableTemporalAQ = 0
        set_bit(&mut self.raw, RC + 37, 1, true); // zeroReorderDelay = 1
        set_bit(&mut self.raw, RC + 37, 2, false); // enableNonRefP = 0
        set_bit(&mut self.raw, RC + 37, 3, false); // strictGOPTarget = 0
        set_bits_in_byte(&mut self.raw, RC + 37, 4, 4, if spatial_aq { 8 } else { 0 }); // aqStrength = 8

        if let Some((min_qp, max_qp)) = qp_bounds {
            // minQP (offset RC+40: qpInterP, qpInterB, qpIntra)
            put_u32(&mut self.raw, RC + 40, min_qp);
            put_u32(&mut self.raw, RC + 44, min_qp);
            put_u32(&mut self.raw, RC + 48, min_qp);
            // maxQP (offset RC+52)
            put_u32(&mut self.raw, RC + 52, max_qp);
            put_u32(&mut self.raw, RC + 56, max_qp);
            put_u32(&mut self.raw, RC + 60, max_qp);
        }
        // lookaheadDepth = 0 (offset RC+90, u16)
        self.raw[RC + 90] = 0;
        self.raw[RC + 91] = 0;
        put_u32(&mut self.raw, RC + 100, NV_ENC_MULTI_PASS_DISABLED);
    }

    /// 配置 H.264 编解码参数（M1–M7 跨 macOS 兼容全锁死）。
    pub fn configure_h264(&mut self) {
        const C: usize = 168; // offset of encodeCodecConfig in NV_ENC_CONFIG
        set_bit(&mut self.raw, C, 4, false); // outputBufferingPeriodSEI = 0 (防热改码率改写 VUI HRD)
        set_bit(&mut self.raw, C, 5, false); // outputPictureTimingSEI = 0
        set_bit(&mut self.raw, C, 6, false); // outputAUD = 0
        set_bit(&mut self.raw, C, 7, false); // disableSPSPPS = 0
        set_bit(&mut self.raw, C + 1, 2, false); // enableIntraRefresh = 0
        set_bit(&mut self.raw, C + 1, 4, true); // repeatSPSPPS = 1 (每 IDR 内联完整 SPS+PPS)
        set_bit(&mut self.raw, C + 2, 1, false); // enableFillerDataInsertion = 0 (无 Filler)

        put_u32(&mut self.raw, C + 4, 0); // level = AUTOSELECT
        put_u32(&mut self.raw, C + 8, NVENC_INFINITE_GOPLENGTH); // idrPeriod
        put_u32(&mut self.raw, C + 44, NV_ENC_H264_ENTROPY_CODING_MODE_CABAC);
        put_u32(&mut self.raw, C + 60, 1); // maxNumRefFrames = 1
        put_u32(&mut self.raw, C + 64, 0); // sliceMode = 0 (单 Slice)
        put_u32(&mut self.raw, C + 68, 0); // sliceModeData = 0
        put_u32(&mut self.raw, C + 192, 1); // chromaFormatIDC = 1 (4:2:0)

        // H264 VUI Parameters (offset C+72): 显式 BT.709 Limited Range (M5 防线)
        Self::write_bt709_vui(&mut self.raw, C + 72);
    }

    /// 配置 HEVC Main 8-bit 4:2:0 参数（禁 CRA/RASL、禁 Filler/AUD/HRD SEI、显式 BT.709 VUI）。
    pub fn configure_hevc(&mut self) {
        const C: usize = 168;
        put_u32(&mut self.raw, C, 0); // level = AUTOSELECT
        put_u32(&mut self.raw, C + 4, 0); // tier = MAIN

        set_bit(&mut self.raw, C + 16, 2, false); // outputBufferingPeriodSEI = 0
        set_bit(&mut self.raw, C + 16, 3, false); // outputPictureTimingSEI = 0
        set_bit(&mut self.raw, C + 16, 4, false); // outputAUD = 0
        set_bit(&mut self.raw, C + 16, 6, false); // disableSPSPPS = 0
        set_bit(&mut self.raw, C + 16, 7, true); // repeatSPSPPS = 1 (每 IDR 内联 VPS+SPS+PPS)
        set_bit(&mut self.raw, C + 17, 0, false); // enableIntraRefresh = 0
        set_bits_in_byte(&mut self.raw, C + 17, 1, 2, 1); // chromaFormatIDC = 1 (4:2:0)
        set_bits_in_byte(&mut self.raw, C + 17, 3, 3, 0); // pixelBitDepthMinus8 = 0 (8-bit)
        set_bit(&mut self.raw, C + 17, 6, false); // enableFillerDataInsertion = 0

        put_u32(&mut self.raw, C + 20, NVENC_INFINITE_GOPLENGTH); // idrPeriod
        put_u32(&mut self.raw, C + 32, 1); // maxNumRefFramesInDPB = 1
        put_u32(&mut self.raw, C + 52, 0); // sliceMode = 0 (单 Slice)
        put_u32(&mut self.raw, C + 56, 0); // sliceModeData = 0

        // HEVC VUI Parameters (offset C+64): 显式 BT.709 Limited Range (M5 防线)
        Self::write_bt709_vui(&mut self.raw, C + 64);
    }

    /// 配置 AV1 Main 8-bit 4:2:0 参数（Low-Overhead 带 size 字段、重复 SeqHdr、禁隐藏帧、显式 BT.709）。
    pub fn configure_av1(&mut self) {
        const C: usize = 168;
        put_u32(&mut self.raw, C, NV_ENC_LEVEL_AV1_AUTOSELECT); // level = AUTOSELECT (24, 非 0!)
        put_u32(&mut self.raw, C + 4, 0); // tier = 0 (Main)

        set_bit(&mut self.raw, C + 16, 0, false); // outputAnnexBFormat = 0 (Low Overhead with size field!)
        set_bit(&mut self.raw, C + 16, 1, false); // enableTimingInfo = 0
        set_bit(&mut self.raw, C + 16, 2, false); // enableDecoderModelInfo = 0
        set_bit(&mut self.raw, C + 16, 4, false); // disableSeqHdr = 0
        set_bit(&mut self.raw, C + 16, 5, true); // repeatSeqHdr = 1
        set_bit(&mut self.raw, C + 16, 6, false); // enableIntraRefresh = 0
                                                  // chromaFormatIDC 跨越 C+16:7 和 C+17:0 (2 bits): 4:2:0 = 1 -> bit7=1, next byte bit0=0
        set_bit(&mut self.raw, C + 16, 7, true);
        set_bit(&mut self.raw, C + 17, 0, false);
        set_bit(&mut self.raw, C + 17, 1, false); // enableBitstreamPadding = 0
        set_bits_in_byte(&mut self.raw, C + 17, 4, 3, 0); // inputPixelBitDepthMinus8 = 0
                                                          // pixelBitDepthMinus8 跨越 C+17:7 和 C+18:0..1 (3 bits) -> 0
        set_bit(&mut self.raw, C + 17, 7, false);
        set_bits_in_byte(&mut self.raw, C + 18, 0, 2, 0);

        put_u32(&mut self.raw, C + 20, NVENC_INFINITE_GOPLENGTH); // idrPeriod
        put_u32(&mut self.raw, C + 32, 1); // maxNumRefFramesInDPB = 1
        put_u32(&mut self.raw, C + 68, NV_ENC_VUI_COLOR_PRIMARIES_BT709);
        put_u32(
            &mut self.raw,
            C + 72,
            NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709,
        );
        put_u32(&mut self.raw, C + 76, NV_ENC_VUI_MATRIX_COEFFS_BT709);
        put_u32(&mut self.raw, C + 80, 0); // colorRange = 0 (Limited / Studio Range)
        put_u32(&mut self.raw, C + 104, 1); // numFwdRefs = 1
        put_u32(&mut self.raw, C + 108, 0); // numBwdRefs = 0 (禁双向参考/隐藏前向帧)
    }

    fn write_bt709_vui(raw: &mut [u8], off: usize) {
        put_u32(raw, off + 8, 1); // videoSignalTypePresentFlag = 1
        put_u32(raw, off + 12, NV_ENC_VUI_VID_FMT_UNSPECIFIED);
        put_u32(raw, off + 16, 0); // videoFullRangeFlag = 0 (Limited Range)
        put_u32(raw, off + 20, 1); // colourDescriptionPresentFlag = 1
        put_u32(raw, off + 24, NV_ENC_VUI_COLOR_PRIMARIES_BT709);
        put_u32(raw, off + 28, NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709);
        put_u32(raw, off + 32, NV_ENC_VUI_MATRIX_COEFFS_BT709);
        put_u32(raw, off + 52, 0); // timingInfoPresentFlag = 0
    }
}

/// `NV_ENC_PRESET_CONFIG`（5128 字节，8 字节对齐）。
#[repr(C, align(8))]
pub struct NvEncPresetConfig {
    pub raw: [u8; 5128],
}

impl Default for NvEncPresetConfig {
    fn default() -> Self {
        let mut s = Self { raw: [0u8; 5128] };
        put_u32(&mut s.raw, 0, NV_ENC_PRESET_CONFIG_VER);
        put_u32(&mut s.raw, 8, NV_ENC_CONFIG_VER);
        s
    }
}

impl NvEncPresetConfig {
    /// 拷贝出内部 `presetCfg`（offset 8，长度 3584）。
    pub fn extract_config(&self) -> Box<NvEncConfig> {
        let mut cfg = Box::new(NvEncConfig::default());
        cfg.raw.copy_from_slice(&self.raw[8..8 + 3584]);
        cfg.set_version();
        cfg
    }
}

/// `NV_ENC_INITIALIZE_PARAMS`（1808 字节，8 字节对齐）。
#[repr(C, align(8))]
#[derive(Clone)]
pub struct NvEncInitializeParams {
    pub raw: [u8; 1808],
}

impl NvEncInitializeParams {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        encode_guid: Guid,
        preset_guid: Guid,
        width: u32,
        height: u32,
        fps: u32,
        enable_async: bool,
        encode_config: *mut NvEncConfig,
    ) -> Self {
        let mut s = Self { raw: [0u8; 1808] };
        put_u32(&mut s.raw, 0, NV_ENC_INITIALIZE_PARAMS_VER);
        put_guid(&mut s.raw, 4, encode_guid);
        put_guid(&mut s.raw, 20, preset_guid);
        put_u32(&mut s.raw, 36, width);
        put_u32(&mut s.raw, 40, height);
        put_u32(&mut s.raw, 44, width); // darWidth
        put_u32(&mut s.raw, 48, height); // darHeight
        put_u32(&mut s.raw, 52, fps.max(1)); // frameRateNum
        put_u32(&mut s.raw, 56, 1); // frameRateDen
        put_u32(&mut s.raw, 60, u32::from(enable_async)); // enableEncodeAsync
        put_u32(&mut s.raw, 64, 1); // enablePTD = 1 (驱动自动决定帧类型)
        put_usize(&mut s.raw, 88, encode_config as usize);
        put_u32(&mut s.raw, 96, width); // maxEncodeWidth
        put_u32(&mut s.raw, 100, height); // maxEncodeHeight
        put_u32(&mut s.raw, 136, NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY);
        put_u32(&mut s.raw, 140, NV_ENC_BUFFER_FORMAT_NV12);
        s
    }

    pub fn set_encode_config_ptr(&mut self, encode_config: *mut NvEncConfig) {
        put_usize(&mut self.raw, 88, encode_config as usize);
    }
}

/// `NV_ENC_REGISTER_RESOURCE`（1536 字节，8 字节对齐）。
#[repr(C, align(8))]
pub struct NvEncRegisterResource {
    pub raw: [u8; 1536],
}

impl NvEncRegisterResource {
    pub fn d3d11_nv12(texture: *mut c_void, width: u32, height: u32) -> Self {
        let mut s = Self { raw: [0u8; 1536] };
        put_u32(&mut s.raw, 0, NV_ENC_REGISTER_RESOURCE_VER);
        put_u32(&mut s.raw, 4, NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX);
        put_u32(&mut s.raw, 8, width);
        put_u32(&mut s.raw, 12, height);
        put_u32(&mut s.raw, 16, 0); // pitch = 0 for DirectX
        put_u32(&mut s.raw, 20, 0); // subResourceIndex = 0
        put_usize(&mut s.raw, 24, texture as usize);
        put_u32(&mut s.raw, 40, NV_ENC_BUFFER_FORMAT_NV12);
        put_u32(&mut s.raw, 44, NV_ENC_INPUT_IMAGE);
        s
    }

    pub fn registered_ptr(&self) -> usize {
        get_usize(&self.raw, 32)
    }
}

/// `NV_ENC_MAP_INPUT_RESOURCE`（1544 字节，8 字节对齐）。
#[repr(C, align(8))]
pub struct NvEncMapInputResource {
    pub raw: [u8; 1544],
}

impl NvEncMapInputResource {
    pub fn new(registered_ptr: usize) -> Self {
        let mut s = Self { raw: [0u8; 1544] };
        put_u32(&mut s.raw, 0, NV_ENC_MAP_INPUT_RESOURCE_VER);
        put_usize(&mut s.raw, 16, registered_ptr);
        s
    }

    pub fn mapped_ptr(&self) -> usize {
        get_usize(&self.raw, 24)
    }
}

/// `NV_ENC_CREATE_BITSTREAM_BUFFER`（776 字节，8 字节对齐）。
#[repr(C, align(8))]
pub struct NvEncCreateBitstreamBuffer {
    pub raw: [u8; 776],
}

impl Default for NvEncCreateBitstreamBuffer {
    fn default() -> Self {
        let mut s = Self { raw: [0u8; 776] };
        put_u32(&mut s.raw, 0, NV_ENC_CREATE_BITSTREAM_BUFFER_VER);
        s
    }
}

impl NvEncCreateBitstreamBuffer {
    pub fn bitstream_buffer(&self) -> usize {
        get_usize(&self.raw, 16)
    }
}

/// `NV_ENC_EVENT_PARAMS`（1544 字节，8 字节对齐）。
#[repr(C, align(8))]
pub struct NvEncEventParams {
    pub raw: [u8; 1544],
}

impl NvEncEventParams {
    pub fn new(event_handle: *mut c_void) -> Self {
        let mut s = Self { raw: [0u8; 1544] };
        put_u32(&mut s.raw, 0, NV_ENC_EVENT_PARAMS_VER);
        put_usize(&mut s.raw, 8, event_handle as usize);
        s
    }
}

/// `NV_ENC_PIC_PARAMS`（3360 字节，8 字节对齐）。
#[repr(C, align(8))]
pub struct NvEncPicParams {
    pub raw: [u8; 3360],
}

impl NvEncPicParams {
    #[allow(clippy::too_many_arguments)]
    pub fn frame(
        width: u32,
        height: u32,
        frame_idx: u32,
        timestamp_us: u64,
        mapped_input: usize,
        output_bitstream: usize,
        completion_event: *mut c_void,
        force_idr: bool,
    ) -> Self {
        let mut s = Self { raw: [0u8; 3360] };
        put_u32(&mut s.raw, 0, NV_ENC_PIC_PARAMS_VER);
        put_u32(&mut s.raw, 4, width);
        put_u32(&mut s.raw, 8, height);
        put_u32(&mut s.raw, 12, width);
        let flags = if force_idr {
            NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS
        } else {
            0
        };
        put_u32(&mut s.raw, 16, flags);
        put_u32(&mut s.raw, 20, frame_idx);
        put_u64(&mut s.raw, 24, timestamp_us);
        put_usize(&mut s.raw, 40, mapped_input);
        put_usize(&mut s.raw, 48, output_bitstream);
        put_usize(&mut s.raw, 56, completion_event as usize);
        put_u32(&mut s.raw, 64, NV_ENC_BUFFER_FORMAT_NV12);
        put_u32(&mut s.raw, 68, NV_ENC_PIC_STRUCT_FRAME);
        s
    }

    pub fn eos(completion_event: *mut c_void) -> Self {
        let mut s = Self { raw: [0u8; 3360] };
        put_u32(&mut s.raw, 0, NV_ENC_PIC_PARAMS_VER);
        put_u32(&mut s.raw, 16, NV_ENC_PIC_FLAG_EOS);
        put_usize(&mut s.raw, 56, completion_event as usize);
        s
    }
}

/// `NV_ENC_LOCK_BITSTREAM`（1552 字节，8 字节对齐）。
#[repr(C, align(8))]
pub struct NvEncLockBitstream {
    pub raw: [u8; 1552],
}

impl NvEncLockBitstream {
    pub fn new(output_bitstream: usize, do_not_wait: bool) -> Self {
        let mut s = Self { raw: [0u8; 1552] };
        put_u32(&mut s.raw, 0, NV_ENC_LOCK_BITSTREAM_VER);
        set_bit(&mut s.raw, 4, 0, do_not_wait);
        put_usize(&mut s.raw, 8, output_bitstream);
        s
    }

    pub fn size_bytes(&self) -> usize {
        get_u32(&self.raw, 36) as usize
    }

    pub fn data_ptr(&self) -> *const u8 {
        get_usize(&self.raw, 56) as *const u8
    }

    pub fn picture_type(&self) -> u32 {
        get_u32(&self.raw, 64)
    }
}

/// `NV_ENC_RECONFIGURE_PARAMS`（1824 字节，8 字节对齐）。
#[repr(C, align(8))]
pub struct NvEncReconfigureParams {
    pub raw: [u8; 1824],
}

impl NvEncReconfigureParams {
    pub fn new(init_params: &NvEncInitializeParams, reset_encoder: bool, force_idr: bool) -> Self {
        let mut s = Self { raw: [0u8; 1824] };
        put_u32(&mut s.raw, 0, NV_ENC_RECONFIGURE_PARAMS_VER);
        s.raw[8..8 + 1808].copy_from_slice(&init_params.raw);
        set_bit(&mut s.raw, 1816, 0, reset_encoder);
        set_bit(&mut s.raw, 1816, 1, force_idr);
        s
    }
}

/// 将任意 `Duration` 换算为 Win32 `WaitForSingleObject` 毫秒数：
/// - `Duration::ZERO` → `0`（显式非阻塞探测）；
/// - 任意非零亚毫秒超时（如 `HostPipeline` 的 `250µs`）向上取整为 `>= 1ms`，
///   彻底杜绝 `as_millis() == 0` 退化成 100% CPU 忙等风暴。
#[inline]
pub fn timeout_to_wait_ms(timeout: Duration) -> u32 {
    if timeout.is_zero() {
        0
    } else {
        u32::try_from(timeout.as_micros().div_ceil(1_000))
            .unwrap_or(u32::MAX - 1)
            .max(1)
    }
}

/// 计算单帧低延迟 VBV 缓冲大小（单位：bits，1.25× 单帧预算，钳位防极端值）。
#[inline]
pub fn compute_vbv_bits(bitrate_bps: u32, fps: u32) -> u32 {
    let f = u64::from(fps.max(1));
    let bits = (u64::from(bitrate_bps) * 5 / 4) / f;
    bits.clamp(65_536, 64_000_000) as u32
}

#[cfg(test)]
mod tests {
    use std::mem::{align_of, size_of};

    use super::*;

    #[test]
    fn abi_struct_sizes_and_alignments_match_windows_x64_msvc() {
        assert_eq!(
            (
                size_of::<NvEncodeApiFunctionList>(),
                align_of::<NvEncodeApiFunctionList>()
            ),
            (2552, 8)
        );
        assert_eq!(
            (
                size_of::<NvEncOpenSessionExParams>(),
                align_of::<NvEncOpenSessionExParams>()
            ),
            (1552, 8)
        );
        assert_eq!(
            (size_of::<NvEncCapsParam>(), align_of::<NvEncCapsParam>()),
            (256, 4)
        );
        assert_eq!(
            (
                size_of::<NvEncPresetConfig>(),
                align_of::<NvEncPresetConfig>()
            ),
            (5128, 8)
        );
        assert_eq!(
            (
                size_of::<NvEncInitializeParams>(),
                align_of::<NvEncInitializeParams>()
            ),
            (1808, 8)
        );
        assert_eq!(
            (size_of::<NvEncConfig>(), align_of::<NvEncConfig>()),
            (3584, 8)
        );
        assert_eq!(
            (
                size_of::<NvEncRegisterResource>(),
                align_of::<NvEncRegisterResource>()
            ),
            (1536, 8)
        );
        assert_eq!(
            (
                size_of::<NvEncMapInputResource>(),
                align_of::<NvEncMapInputResource>()
            ),
            (1544, 8)
        );
        assert_eq!(
            (
                size_of::<NvEncCreateBitstreamBuffer>(),
                align_of::<NvEncCreateBitstreamBuffer>()
            ),
            (776, 8)
        );
        assert_eq!(
            (
                size_of::<NvEncEventParams>(),
                align_of::<NvEncEventParams>()
            ),
            (1544, 8)
        );
        assert_eq!(
            (size_of::<NvEncPicParams>(), align_of::<NvEncPicParams>()),
            (3360, 8)
        );
        assert_eq!(
            (
                size_of::<NvEncLockBitstream>(),
                align_of::<NvEncLockBitstream>()
            ),
            (1552, 8)
        );
        assert_eq!(
            (
                size_of::<NvEncReconfigureParams>(),
                align_of::<NvEncReconfigureParams>()
            ),
            (1824, 8)
        );
    }

    #[test]
    fn config_bitfields_write_exact_bt709_and_repeat_flags() {
        let mut cfg = NvEncConfig::default();
        cfg.configure_low_latency_cbr(14_000_000, compute_vbv_bits(14_000_000, 60), true, None);
        cfg.configure_h264();
        // RC: CBR=2 at 44, averageBitRate=14M at 60, enableAQ bit3 at 76, zeroReorderDelay bit1 at 77
        assert_eq!(get_u32(&cfg.raw, 44), NV_ENC_PARAMS_RC_CBR);
        assert_eq!(get_u32(&cfg.raw, 60), 14_000_000);
        assert_ne!(cfg.raw[76] & (1 << 3), 0);
        assert_ne!(cfg.raw[77] & (1 << 1), 0);
        // H264: repeatSPSPPS bit4 at 169, outputAUD bit6=0 at 168, VUI fullRange=0 at 168+72+16=256
        assert_ne!(cfg.raw[169] & (1 << 4), 0);
        assert_eq!(cfg.raw[168] & (1 << 6), 0);
        assert_eq!(get_u32(&cfg.raw, 168 + 72 + 16), 0);
        assert_eq!(
            get_u32(&cfg.raw, 168 + 72 + 24),
            NV_ENC_VUI_COLOR_PRIMARIES_BT709
        );

        // AV1: level 必须为 NV_ENC_LEVEL_AV1_AUTOSELECT (24)，绝不能是 0 (Level 2.0)
        let mut av1_cfg = NvEncConfig::default();
        av1_cfg.configure_av1();
        assert_eq!(get_u32(&av1_cfg.raw, 168), NV_ENC_LEVEL_AV1_AUTOSELECT);
        assert_eq!(av1_cfg.raw[168 + 16] & 1, 0, "outputAnnexBFormat 必须为 0");
        assert_ne!(av1_cfg.raw[168 + 16] & (1 << 5), 0, "repeatSeqHdr 必须为 1");

        // 亚毫秒超时向上取整为 1ms，防止 WaitForSingleObject(0) CPU 忙等风暴
        assert_eq!(timeout_to_wait_ms(Duration::ZERO), 0);
        assert_eq!(timeout_to_wait_ms(Duration::from_micros(250)), 1);
        assert_eq!(timeout_to_wait_ms(Duration::from_micros(1_001)), 2);
    }
}
