//! codec 映射 / 能力换算 / 错误映射 / 可用性（无 NVIDIA 环境不得 panic）。

use rc_encode::Codec;

use crate::abi::*;
use crate::*;

#[test]
fn codec_maps_to_cuda_video_codec() {
    assert_eq!(codec_to_cuvid(Codec::H264), CUDA_VIDEO_CODEC_H264);
    assert_eq!(codec_to_cuvid(Codec::Hevc), CUDA_VIDEO_CODEC_HEVC);
    assert_eq!(codec_to_cuvid(Codec::Av1), CUDA_VIDEO_CODEC_AV1);
}

#[test]
fn caps_query_is_nv12_8bit_420() {
    let q = caps_query(Codec::Hevc);
    assert_eq!(q.eCodecType, CUDA_VIDEO_CODEC_HEVC);
    assert_eq!(q.eChromaFormat, CUDA_VIDEO_CHROMA_FORMAT_420);
    assert_eq!(q.nBitDepthMinus8, 0);
}

fn raw_caps(supported: u8, mask: u16) -> CUVIDDECODECAPS {
    CUVIDDECODECAPS {
        bIsSupported: supported,
        nOutputFormatMask: mask,
        nMaxWidth: 8192,
        nMaxHeight: 8192,
        nMinWidth: 48,
        nMinHeight: 16,
        nNumNVDECs: 2,
        ..Default::default()
    }
}

#[test]
fn caps_from_raw_requires_supported_and_nv12_output() {
    let ok = caps_from_raw(Codec::H264, &raw_caps(1, 0b11));
    assert!(ok.supported);
    assert_eq!((ok.max_width, ok.max_height), (8192, 8192));
    assert_eq!((ok.min_width, ok.min_height), (48, 16));
    assert_eq!(ok.num_nvdecs, 2);

    // 支持但输出掩码不含 NV12（bit0）→ 不支持，尺寸清零。
    let no_nv12 = caps_from_raw(Codec::H264, &raw_caps(1, 0b10));
    assert!(!no_nv12.supported);
    assert_eq!((no_nv12.max_width, no_nv12.max_height), (0, 0));

    let unsupported = caps_from_raw(Codec::Av1, &raw_caps(0, 0b11));
    assert!(!unsupported.supported);
    assert_eq!(unsupported.codec, Codec::Av1);
}

#[test]
fn luid_bytes_use_high_low_packing() {
    // LowPart = 0x1122_3344, HighPart = 0x0000_0001（小端）。
    let bytes = [0x44, 0x33, 0x22, 0x11, 0x01, 0, 0, 0];
    assert_eq!(luid_from_bytes(bytes), 0x0000_0001_1122_3344);
}

#[test]
fn error_mapping() {
    assert!(check("cuInit", CUDA_SUCCESS).is_ok());
    assert_eq!(
        check("cuInit", CUDA_ERROR_NO_DEVICE),
        Err(NvdecError::Cuda {
            call: "cuInit",
            code: CUDA_ERROR_NO_DEVICE
        })
    );
    assert!(matches!(
        classify_device_error("cuD3D11GetDevice", CUDA_ERROR_NO_DEVICE),
        NvdecError::Unsupported(_)
    ));
    assert!(matches!(
        classify_device_error("cuD3D11GetDevice", CUDA_ERROR_OUT_OF_MEMORY),
        NvdecError::Cuda { .. }
    ));
    assert_eq!(
        cuda_result_name(CUDA_ERROR_NO_DEVICE),
        "CUDA_ERROR_NO_DEVICE"
    );
    assert_eq!(cuda_result_name(123456), "CUDA_ERROR_?");

    let msg = NvdecError::Cuda {
        call: "cuCtxCreate_v2",
        code: CUDA_ERROR_OUT_OF_MEMORY,
    }
    .to_string();
    assert!(
        msg.contains("cuCtxCreate_v2") && msg.contains("OUT_OF_MEMORY"),
        "{msg}"
    );

    let core_err: rc_types::Error = NvdecError::Load("x".into()).into();
    assert!(matches!(core_err, rc_types::Error::Decoder(m) if m.contains('x')));
}

#[test]
fn is_available_never_panics_and_probe_fails_cleanly_without_gpu() {
    let available = is_available();
    if !available {
        // 无 NVIDIA 环境：probe 返回错误而非 panic。
        assert!(probe_nvdec(Codec::H264, 0x1234).is_err());
    }
    #[cfg(not(target_os = "windows"))]
    assert!(!available);
}

#[test]
fn probe_rejects_zero_and_unknown_luid() {
    // 零 LUID 在任何环境下都是 Unsupported/Load 类错误（非 Windows 恒 Unsupported）。
    assert!(probe_nvdec(Codec::H264, 0).is_err());
    if !is_available() {
        eprintln!("skip: 本机无可用 NVDEC，跳过需 GPU 的未知 LUID 用例");
        return;
    }
    assert!(matches!(
        probe_nvdec(Codec::H264, 0xDEAD_BEEF_CAFE_BABE),
        Err(NvdecError::Unsupported(_))
    ));
}

#[test]
fn probe_real_gpu_when_available() {
    if !is_available() {
        eprintln!("skip: 本机无可用 NVDEC");
    }
    // 真机探测需要已知 LUID（rc_d3d11 SharedDevice 提供）；本 crate 不依赖 rc-d3d11，
    // 联调在 D2b 的集成用例中完成。
}
