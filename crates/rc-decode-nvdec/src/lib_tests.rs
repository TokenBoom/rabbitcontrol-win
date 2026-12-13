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

/// 真机：共享设备所在适配器必须是 NVIDIA，且 H.264 / HEVC 至少一种被 NVDEC 支持并给出合理上限。
#[test]
#[ignore = "需要 NVIDIA 真机（主 agent 在 Windows 测试机上运行）"]
#[cfg(target_os = "windows")]
fn probe_real_gpu_when_available() {
    assert!(is_available(), "本机 NVDEC 驱动库不可用");
    let shared = rc_d3d11::SharedDevice::get().expect("共享 D3D11 设备");
    let info = shared.adapter_info();
    assert_eq!(
        info.vendor_id, 0x10DE,
        "共享设备不在 NVIDIA 适配器上：{info:?}"
    );
    let h264 = probe_nvdec(Codec::H264, info.luid).expect("H.264 探测");
    let hevc = probe_nvdec(Codec::Hevc, info.luid).expect("HEVC 探测");
    assert!(h264.supported || hevc.supported, "H.264/HEVC 均不被支持");
    for caps in [h264, hevc].iter().filter(|c| c.supported) {
        assert!(
            caps.max_width >= 1920 && caps.max_height >= 1080,
            "{caps:?}"
        );
        assert!(caps.min_width > 0 && caps.min_width <= 256, "{caps:?}");
    }
}

#[test]
fn device_fatal_codes_are_split_from_stream_errors() {
    for fatal in [2, 3, 100, 101, 201, 700, 719, 999] {
        assert!(crate::is_device_fatal(fatal), "{fatal}");
    }
    for stream in [1, 200, 300, 400, 801] {
        assert!(!crate::is_device_fatal(stream), "{stream}");
    }
}

#[test]
fn oversized_payload_rejected_before_clearing_waiting_keyframe() {
    use rc_decode_sync::output_queue::{Admit, SyncGate};

    let mut gate = SyncGate::new();
    assert!(gate.waiting_keyframe());

    // 64 位平台上测试 > u32::MAX 的巨包：报错且不得提前清掉 waiting_keyframe。
    if let Ok(oversized) = usize::try_from(u64::from(u32::MAX) + 1) {
        let err = crate::diag::admit_payload(&mut gate, true, oversized).unwrap_err();
        assert!(matches!(err, rc_types::Error::InvalidFrame(_)));
        assert!(
            gate.waiting_keyframe(),
            "巨包报错不得提前清除 waiting_keyframe"
        );
    }

    // 等关键帧期间 P 帧仍被拒收，正常 IDR 才放行。
    assert_eq!(
        crate::diag::admit_payload(&mut gate, false, 64).unwrap(),
        (64, Admit::SkipNeedKeyframe)
    );
    assert_eq!(
        crate::diag::admit_payload(&mut gate, true, 128).unwrap(),
        (128, Admit::Feed)
    );
    assert!(!gate.waiting_keyframe());
}

#[test]
fn uninitialized_decoder_enforces_waiting_keyframe_and_need_keyframe() {
    use rc_decode_sync::output_queue::{Admit, OutputQueue, SyncGate, Verdict};

    // 场景 1：首个不完整/损坏的 IDR 通过 admit（waiting_keyframe 暂时被清），但 parser 未建出 decoder。
    let mut gate = SyncGate::new();
    let mut out: OutputQueue<u32> = OutputQueue::new();
    let mut dropped_in_cb = 0u64;

    assert_eq!(
        crate::diag::admit_payload(&mut gate, true, 16).unwrap(),
        (16, Admit::Feed)
    );
    assert!(!gate.waiting_keyframe());

    let (verdict, cleared) =
        crate::diag::finalize_parse_output(&mut gate, &mut out, false, &mut dropped_in_cb);
    assert_eq!(verdict, Verdict::NeedKeyframe);
    assert_eq!(cleared, 0);
    assert!(
        gate.waiting_keyframe(),
        "!initialized 必须置回 waiting_keyframe == true"
    );
    // 后续 P 帧必须被拦截，杜绝未初始化状态下放行 P 帧导致永久黑屏。
    assert_eq!(
        crate::diag::admit_payload(&mut gate, false, 32).unwrap(),
        (32, Admit::SkipNeedKeyframe)
    );
    // 只有新 IDR 才重新放行。
    assert_eq!(
        crate::diag::admit_payload(&mut gate, true, 64).unwrap(),
        (64, Admit::Feed)
    );

    // 场景 2：未初始化路径同时伴随队列残留与回调丢弃计数，均须清空并计入 dropped_total。
    out.push(99);
    dropped_in_cb = 2;
    let (verdict2, cleared2) =
        crate::diag::finalize_parse_output(&mut gate, &mut out, false, &mut dropped_in_cb);
    assert_eq!(verdict2, Verdict::NeedKeyframe);
    assert_eq!(cleared2, 1);
    assert!(out.is_empty());
    assert_eq!(dropped_in_cb, 0);
    assert!(gate.waiting_keyframe());
    assert_eq!(gate.dropped_total(), 3);
}

#[test]
fn callback_drops_and_decode_order_overwrite_are_counted_in_gate() {
    use crate::diag::{admit_payload, finalize_parse_output, record_pending, DisplayMode, Pending};
    use rc_decode_sync::output_queue::{Admit, OutputQueue, SyncGate, Verdict};

    let p = |idx| Pending {
        picture_index: idx,
        progressive: true,
        top_field_first: true,
    };

    // DecodeOrder 下单包两次 PictureDecode 覆写前一张：应计 1 次丢弃。
    let mut slot = None;
    let mut dropped_in_cb = 0u64;
    assert!(!record_pending(&mut slot, DisplayMode::DecodeOrder, p(0)));
    if record_pending(&mut slot, DisplayMode::DecodeOrder, p(1)) {
        dropped_in_cb += 1;
    }
    assert_eq!(slot, Some(p(1)));
    assert_eq!(dropped_in_cb, 1);

    // Parser 模式下 pending 不参与显示，覆写不计丢弃。
    let mut parser_slot = None;
    assert!(!record_pending(&mut parser_slot, DisplayMode::Parser, p(0)));
    assert!(!record_pending(&mut parser_slot, DisplayMode::Parser, p(1)));

    // 输出队列溢出（容量 4，推入 6 张 → 挤出 2 张）+ 覆写 1 张 + finish 丢弃队列旧帧 3 张 = 6 张。
    let mut gate = SyncGate::new();
    assert_eq!(
        admit_payload(&mut gate, true, 64).unwrap(),
        (64, Admit::Feed)
    );
    let mut out: OutputQueue<u32> = OutputQueue::new();
    for frame_id in 0..6u32 {
        dropped_in_cb += out.push(frame_id) as u64;
    }
    assert_eq!(dropped_in_cb, 3); // 1 overwrite + 2 evicted

    let (verdict, dropped_finish) =
        finalize_parse_output(&mut gate, &mut out, true, &mut dropped_in_cb);
    assert_eq!(verdict, Verdict::Frame(5));
    assert_eq!(dropped_finish, 3);
    assert_eq!(dropped_in_cb, 0);
    assert_eq!(gate.dropped_total(), 6);
    assert!(!gate.waiting_keyframe());
}
