use super::*;
use rc_encode::Codec;

fn decode(
    codec: Codec,
    decoder: Option<(u32, u32)>,
    gpu: Option<(u32, u32)>,
) -> Option<CodecCapability> {
    let size = |pair: Option<(u32, u32)>| pair.map(|(w, h)| Resolution::new(w, h));
    decide_decode(codec, size(decoder), size(gpu))
}

#[test]
fn decode_is_hardware_only_when_the_gpu_can_do_it_at_a_size_the_decoder_accepts() {
    // GTX 970 的样子：解码器配到 5K，显卡硬解只到 4K → 硬件档、上限 4K
    let cap = decode(Codec::Hevc, Some((5120, 2880)), Some((4096, 2304))).unwrap();
    assert!(cap.hardware);
    assert_eq!((cap.max_width, cap.max_height), (4096, 2304));
    // HEVC 硬件解码档 750M：和 core 的默认能力表一致（core v0.2.15 的高刷预算）
    assert_eq!(cap.max_pixel_rate, 750_000_000);
    assert_eq!(cap.latency_tier, LatencyTier::UltraLow);
    // 显卡能到 5K，解码器只配得起 4K → 上限取低的那个
    let cap = decode(Codec::Hevc, Some((4096, 2304)), Some((5120, 2880))).unwrap();
    assert!(cap.hardware);
    assert_eq!((cap.max_width, cap.max_height), (4096, 2304));
    // AV1 硬解的延迟档
    let cap = decode(Codec::Av1, Some((4096, 2304)), Some((3840, 2160))).unwrap();
    assert!(cap.hardware);
    assert_eq!(cap.latency_tier, LatencyTier::Low);
    assert_eq!(cap.max_pixel_rate, 400_000_000);
}

#[test]
fn decode_falls_back_to_software_capped_at_1080p() {
    // 没有 AV1 解码档的显卡 + 装了 AV1 解码扩展：软件档
    let cap = decode(Codec::Av1, Some((4096, 2304)), None).unwrap();
    assert!(!cap.hardware);
    assert_eq!((cap.max_width, cap.max_height), (1920, 1080));
    assert_eq!(cap.max_pixel_rate, DECODE_SW_PIXEL_RATE);
    assert_eq!(cap.latency_tier, LatencyTier::Normal);
    // 解码器本身只配得起 720p：按 720p，不往上抬
    let cap = decode(Codec::H264, Some((1280, 720)), None).unwrap();
    assert_eq!((cap.max_width, cap.max_height), (1280, 720));
    // 显卡能硬解 4K，但解码器只认 1080p：硬解按 1080p 算
    let cap = decode(Codec::H264, Some((1920, 1080)), Some((4096, 2304))).unwrap();
    assert!(cap.hardware);
    assert_eq!((cap.max_width, cap.max_height), (1920, 1080));
    // 解码器根本没有：不列
    assert!(decode(Codec::H264, None, Some((1920, 1080))).is_none());
    assert!(decode(Codec::H264, None, None).is_none());
}

#[test]
fn ladders_start_high_and_av1_encode_is_capped_below_4k() {
    assert_eq!(encode_ladder(Codec::H264)[0], Resolution::new(4096, 2304));
    assert_eq!(encode_ladder(Codec::Av1)[0], Resolution::new(3840, 2160));
    // H.264 规范上到不了 5K，解码阶梯不探 5K；HEVC / AV1 探
    assert_eq!(decode_ladder(Codec::H264)[0], Resolution::new(4096, 2304));
    assert_eq!(decode_ladder(Codec::Hevc)[0], Resolution::new(5120, 2880));
    assert_eq!(decode_ladder(Codec::Av1).len(), 4);
}

/// 拼一条能力项（硬件档、4K，像素率无所谓）。
fn tier(codec: Codec, hardware: bool) -> CodecCapability {
    let mut cap = decode(codec, Some((4096, 2304)), None).unwrap();
    cap.hardware = hardware;
    cap
}

#[test]
fn hevc_role_separated_and_legacy_symmetric_checks() {
    let mut caps = MediaCaps::default();
    assert!(!has_hardware_hevc_encode(&caps));
    assert!(!has_hardware_hevc_decode(&caps));
    assert!(!has_hardware_hevc(&caps));

    // 只有软件档：两端都不算硬件支持
    caps.encode.push(tier(Codec::Hevc, false));
    caps.decode.push(tier(Codec::Hevc, false));
    assert!(!has_hardware_hevc_encode(&caps));
    assert!(!has_hardware_hevc_decode(&caps));
    assert!(!has_hardware_hevc(&caps));

    // 能硬编、不能硬解：被控端支持 HEVC 硬编，控制端不支持 HEVC 硬解，兼容对称口为 false
    caps.encode.push(tier(Codec::Hevc, true));
    assert!(has_hardware_hevc_encode(&caps));
    assert!(!has_hardware_hevc_decode(&caps));
    assert!(!has_hardware_hevc(&caps));

    // 只有解码一头是硬件档：控制端支持 HEVC 硬解，被控端不支持 HEVC 硬编
    caps.encode.pop();
    caps.decode.push(tier(Codec::Hevc, true));
    assert!(!has_hardware_hevc_encode(&caps));
    assert!(has_hardware_hevc_decode(&caps));
    assert!(!has_hardware_hevc(&caps));

    // 两头都有硬件档：全部为 true
    caps.encode.push(tier(Codec::Hevc, true));
    assert!(has_hardware_hevc_encode(&caps));
    assert!(has_hardware_hevc_decode(&caps));
    assert!(has_hardware_hevc(&caps));

    // 别的 codec 的硬件档不掺和
    caps.encode.retain(|cap| cap.codec == Codec::H264);
    caps.decode.push(tier(Codec::Av1, true));
    caps.decode.push(tier(Codec::H264, true));
    assert!(!has_hardware_hevc_encode(&caps));
    assert!(has_hardware_hevc_decode(&caps));
    assert!(!has_hardware_hevc(&caps));
}

#[test]
fn dual_gpu_fingerprint_distinguishes_same_and_split_adapters() {
    let intel = rc_d3d11::AdapterInfo {
        vendor_id: 0x8086,
        device_id: 0xA7A0,
        description: "Intel Iris Xe".to_string(),
        driver_version: Some((31u64 << 48) | (101u64 << 16) | 5000),
        ..Default::default()
    };
    let nvidia = rc_d3d11::AdapterInfo {
        vendor_id: 0x10DE,
        device_id: 0x28E0,
        description: "RTX 4060".to_string(),
        driver_version: Some((32u64 << 48) | (15u64 << 16) | 5550),
        ..Default::default()
    };
    let same = compose_dual_gpu_fingerprint(Some(&intel), Some(&intel));
    assert_eq!(same.0, "8086:a7a0:Intel Iris Xe");
    assert!(same.1.ends_with(WIN_ENCODER_CACHE_EPOCH));

    let split_a = compose_dual_gpu_fingerprint(Some(&nvidia), Some(&intel));
    let split_b = compose_dual_gpu_fingerprint(Some(&intel), Some(&nvidia));
    assert_ne!(split_a, split_b, "编码卡与解码卡互换必须产生不同缓存指纹");
    assert!(split_a
        .0
        .starts_with("enc=10de:28e0:RTX 4060|dec=8086:a7a0:Intel Iris Xe"));
    assert!(split_a.1.ends_with(WIN_ENCODER_CACHE_EPOCH));
}
