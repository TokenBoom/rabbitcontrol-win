//! 纯逻辑：codec 映射、能力结果换算、LUID 字节解包（与平台无关，可在任意主机单测）。

use rc_encode::Codec;

use crate::abi::*;

/// `probe_nvdec` 的返回：某 codec 在指定适配器上的 NVDEC 能力（NV12 / 8bit / 4:2:0）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NvdecCaps {
    /// 被探测的 codec。
    pub codec: Codec,
    /// 是否支持（`bIsSupported` 且输出掩码含 NV12）。
    pub supported: bool,
    /// 最大宽度（不支持时为 0）。
    pub max_width: u32,
    /// 最大高度（不支持时为 0）。
    pub max_height: u32,
    /// 最小宽度。
    pub min_width: u32,
    /// 最小高度。
    pub min_height: u32,
    /// NVDEC 引擎个数（`nNumNVDECs`）。
    pub num_nvdecs: u32,
}

/// `Codec` → `cudaVideoCodec`。
pub const fn codec_to_cuvid(codec: Codec) -> u32 {
    match codec {
        Codec::H264 => CUDA_VIDEO_CODEC_H264,
        Codec::Hevc => CUDA_VIDEO_CODEC_HEVC,
        Codec::Av1 => CUDA_VIDEO_CODEC_AV1,
    }
}

/// 构造 NV12 / 8bit / 4:2:0 的能力查询入参。
pub fn caps_query(codec: Codec) -> CUVIDDECODECAPS {
    CUVIDDECODECAPS {
        eCodecType: codec_to_cuvid(codec),
        eChromaFormat: CUDA_VIDEO_CHROMA_FORMAT_420,
        nBitDepthMinus8: 0,
        ..Default::default()
    }
}

/// 把 `cuvidGetDecoderCaps` 的输出换算成 [`NvdecCaps`]。
pub fn caps_from_raw(codec: Codec, raw: &CUVIDDECODECAPS) -> NvdecCaps {
    let nv12 = raw.nOutputFormatMask & (1u16 << CUDA_VIDEO_SURFACE_FORMAT_NV12) != 0;
    let supported = raw.bIsSupported != 0 && nv12;
    NvdecCaps {
        codec,
        supported,
        max_width: if supported { raw.nMaxWidth } else { 0 },
        max_height: if supported { raw.nMaxHeight } else { 0 },
        min_width: if supported { raw.nMinWidth as u32 } else { 0 },
        min_height: if supported { raw.nMinHeight as u32 } else { 0 },
        num_nvdecs: raw.nNumNVDECs as u32,
    }
}

/// `cuDeviceGetLuid` 输出的 8 字节（Windows `LUID`：`LowPart: u32` LE + `HighPart: i32` LE）
/// 打包为与 `rc_d3d11::AdapterInfo::luid` 同口径的 `(HighPart << 32) | LowPart`。
pub const fn luid_from_bytes(bytes: [u8; 8]) -> u64 {
    u64::from_le_bytes(bytes)
}
