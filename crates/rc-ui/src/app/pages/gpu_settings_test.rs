use rc_d3d11::HardwareAdapterDesc;
use rc_encode::Codec;
use rc_pipeline::{ChromaSubsampling, CodecCapability, LatencyTier};

use super::super::super::actions::Action;
use super::*;

fn sample_dual_gpus() -> Vec<HardwareAdapterDesc> {
    vec![
        HardwareAdapterDesc {
            vendor_id: 0x8086,
            device_id: 0xA7A0,
            sub_sys_id: 1,
            revision: 4,
            luid: 0x101,
            description: "Intel(R) Iris(R) Xe Graphics".to_string(),
            dedicated_video_memory_bytes: 128 * 1024 * 1024,
            has_outputs: true,
            is_primary: true,
            ordinal: 0,
        },
        HardwareAdapterDesc {
            vendor_id: 0x10DE,
            device_id: 0x28E0,
            sub_sys_id: 2,
            revision: 0xA1,
            luid: 0x202,
            description: "NVIDIA GeForce RTX 4060 Laptop GPU".to_string(),
            dedicated_video_memory_bytes: 8 * 1024 * 1024 * 1024,
            has_outputs: false,
            is_primary: false,
            ordinal: 0,
        },
    ]
}

fn hw_cap(codec: Codec, hardware: bool) -> CodecCapability {
    CodecCapability {
        codec,
        hardware,
        max_width: 3840,
        max_height: 2160,
        max_pixel_rate: 400_000_000,
        screen_content_tools: false,
        chroma: ChromaSubsampling::Yuv420,
        latency_tier: LatencyTier::UltraLow,
    }
}

#[test]
fn adapter_labels_never_include_auto_and_disambiguate_duplicates() {
    let mut gpus = sample_dual_gpus();
    let labels = build_adapter_labels(&gpus);
    assert_eq!(
        labels,
        vec![
            "Intel(R) Iris(R) Xe Graphics",
            "NVIDIA GeForce RTX 4060 Laptop GPU"
        ]
    );
    assert!(!labels.iter().any(|l| l.contains("自动")));

    let mut dup = gpus[1].clone();
    dup.ordinal = 1;
    dup.luid = 0x303;
    gpus.push(dup);
    let dup_labels = build_adapter_labels(&gpus);
    assert_eq!(dup_labels[1], "NVIDIA GeForce RTX 4060 Laptop GPU #1");
    assert_eq!(dup_labels[2], "NVIDIA GeForce RTX 4060 Laptop GPU #2");
}

#[test]
fn captions_surface_cross_gpu_bridge_and_offline_fallback() {
    let gpus = sample_dual_gpus();
    let cross = build_encode_gpu_caption(&gpus, Some(1), false, Some("AV1 / HEVC / H.264"), false);
    assert!(cross.contains("跨卡帧桥接"));
    assert!(cross.contains("Intel(R) Iris(R) Xe Graphics"));
    assert!(cross.contains("AV1 / HEVC / H.264"));

    let same_fallback = build_encode_gpu_caption(&gpus, Some(0), true, None, true);
    assert!(!same_fallback.contains("跨卡帧桥接"));
    assert!(same_fallback.contains("正在检测硬编能力"));
    assert!(same_fallback.contains("已离线"));

    let dec = build_decode_gpu_caption(&gpus, Some(1), false, Some("HEVC / H.264"), false);
    assert!(dec.contains("硬解支持：HEVC / H.264"));
}

#[test]
fn summarize_hw_codecs_ignores_software_only_entries() {
    assert_eq!(
        summarize_hw_codecs(&[hw_cap(Codec::H264, false), hw_cap(Codec::Hevc, false)]),
        None
    );
    assert_eq!(
        summarize_hw_codecs(&[
            hw_cap(Codec::H264, true),
            hw_cap(Codec::Hevc, false),
            hw_cap(Codec::Av1, true),
        ]),
        Some("AV1 / H.264".to_string())
    );
}

#[test]
fn gpu_change_actions_are_protected_by_client_lock() {
    assert!(Action::EncodeGpuChanged.is_protected_by_lock());
    assert!(Action::DecodeGpuChanged.is_protected_by_lock());
}
