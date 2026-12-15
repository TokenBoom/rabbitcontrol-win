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
fn decode_excludes_software_when_gpu_cannot_hardware_decode() {
    // 显卡不支持 AV1 硬解（即使装了扩展）：不纳入硬解能力表（返回 None）
    assert!(decode(Codec::Av1, Some((4096, 2304)), None).is_none());
    assert!(decode(Codec::H264, Some((1280, 720)), None).is_none());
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
    let mut cap = decode(codec, Some((4096, 2304)), Some((4096, 2304))).unwrap();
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

#[test]
fn probe_decode_short_circuits_mf_when_native_hits_and_clamps_to_ladder() {
    use crate::codec_evidence::NativeDecodeProbeHit;

    let mut caps = MediaCaps::default();
    let mut mf_called = false;
    probe_decode_with(
        Codec::Hevc,
        &mut caps,
        || {
            Some(NativeDecodeProbeHit {
                codec: Codec::Hevc,
                backend: "amf",
                max_resolution: Resolution::new(8192, 4320),
            })
        },
        |_| {
            mf_called = true;
            None
        },
    );
    assert!(!mf_called, "原厂硬解命中时必须跳过 MF 探测");
    assert!(caps.mf_hw_decode_codecs.is_empty());
    assert_eq!(caps.native_decode_hits.len(), 1);
    assert_eq!(caps.decode.len(), 1);
    assert!(caps.decode[0].hardware);
    // HEVC 解码阶梯封顶 5120×2880
    assert_eq!(
        (caps.decode[0].max_width, caps.decode[0].max_height),
        (5120, 2880)
    );
    assert_eq!(caps.decode[0].latency_tier, LatencyTier::UltraLow);

    // H.264 封顶 4096×2304，且若原厂自身上限更低（如 3840×2160）则保留原厂上限
    let mut caps_h264 = MediaCaps::default();
    probe_decode_with(
        Codec::H264,
        &mut caps_h264,
        || {
            Some(NativeDecodeProbeHit {
                codec: Codec::H264,
                backend: "nvdec",
                max_resolution: Resolution::new(3840, 2160),
            })
        },
        |_| panic!("不应在原厂命中后调用 MF 探测"),
    );
    assert_eq!(
        (
            caps_h264.decode[0].max_width,
            caps_h264.decode[0].max_height
        ),
        (3840, 2160)
    );
}

#[test]
fn probe_decode_falls_back_to_mf_when_native_misses_and_stays_empty_if_both_miss() {
    let mut caps = MediaCaps::default();
    let mut mf_calls = 0usize;
    probe_decode_with(
        Codec::Av1,
        &mut caps,
        || None,
        |_| {
            mf_calls += 1;
            let cap = decode(Codec::Av1, Some((4096, 2304)), Some((3840, 2160)))?;
            Some((cap, "AV1VideoExtension".to_string()))
        },
    );
    assert_eq!(mf_calls, 1);
    assert_eq!(caps.mf_hw_decode_codecs, vec![Codec::Av1]);
    assert!(caps.native_decode_hits.is_empty());
    assert_eq!(caps.decode.len(), 1);
    assert_eq!(
        (caps.decode[0].max_width, caps.decode[0].max_height),
        (3840, 2160)
    );

    // 原厂与 MF 均不支持时，不把软件解码纳入硬解能力表
    let mut caps_none = MediaCaps::default();
    probe_decode_with(Codec::Av1, &mut caps_none, || None, |_| None);
    assert!(caps_none.decode.is_empty());
    assert!(caps_none.mf_hw_decode_codecs.is_empty());
    assert!(caps_none.native_decode_hits.is_empty());

    // 零宽高非法原厂命中不得短路 MF，也不得污染硬解能力表
    use crate::codec_evidence::NativeDecodeProbeHit;
    let mut caps_zero = MediaCaps::default();
    let mut mf_fallback_called = false;
    probe_decode_with(
        Codec::Hevc,
        &mut caps_zero,
        || {
            Some(NativeDecodeProbeHit {
                codec: Codec::Hevc,
                backend: "amf",
                max_resolution: Resolution::new(0, 0),
            })
        },
        |_| {
            mf_fallback_called = true;
            let cap = decode(Codec::Hevc, Some((1920, 1080)), Some((1920, 1080)))?;
            Some((cap, "HEVCVideoExtension".to_string()))
        },
    );
    assert!(mf_fallback_called, "0×0 原厂命中必须回退至 MF 探测");
    assert!(caps_zero.native_decode_hits.is_empty());
    assert_eq!(caps_zero.mf_hw_decode_codecs, vec![Codec::Hevc]);

    // 低于 1080p 的原厂真实上限必须如实保留，绝不虚报拉高
    let mut caps_small = MediaCaps::default();
    probe_decode_with(
        Codec::H264,
        &mut caps_small,
        || {
            Some(NativeDecodeProbeHit {
                codec: Codec::H264,
                backend: "onevpl",
                max_resolution: Resolution::new(1280, 720),
            })
        },
        |_| panic!("有效原厂命中应跳过 MF 探测"),
    );
    assert_eq!(
        (
            caps_small.decode[0].max_width,
            caps_small.decode[0].max_height
        ),
        (1280, 720)
    );
}

#[test]
fn fingerprint_shares_canonical_key_for_auto_and_native_and_isolates_diagnostic_overrides() {
    use crate::decoder_factory::DecoderPreference;

    let amd = rc_d3d11::AdapterInfo {
        vendor_id: 0x1002,
        device_id: 0x744C,
        description: "AMD Radeon RX 7900 XTX".to_string(),
        driver_version: Some((32u64 << 48) | (101u64 << 16) | 1234),
        ..Default::default()
    };
    let nvidia = rc_d3d11::AdapterInfo {
        vendor_id: 0x10DE,
        device_id: 0x28E0,
        description: "RTX 4060".to_string(),
        driver_version: Some((32u64 << 48) | (15u64 << 16) | 5550),
        ..Default::default()
    };

    let auto_key = compose_dual_gpu_fingerprint_with_routing(
        Some(&amd),
        Some(&amd),
        EncoderBackendChoice::Auto,
        DecoderPreference::Auto,
    );
    let native_key = compose_dual_gpu_fingerprint_with_routing(
        Some(&amd),
        Some(&amd),
        EncoderBackendChoice::Auto,
        DecoderPreference::Native,
    );
    assert_eq!(
        auto_key, native_key,
        "Auto 与 Native 必须共享同一规范缓存键"
    );
    assert_eq!(WIN_ENCODER_CACHE_EPOCH, "win-caps-v6");
    assert!(auto_key.1.ends_with("win-caps-v6"));

    // RC_DECODER=mf 必须与正式规范键隔离，防诊断模式污染 Core 缓存
    let mf_dec_key = compose_dual_gpu_fingerprint_with_routing(
        Some(&amd),
        Some(&amd),
        EncoderBackendChoice::Auto,
        DecoderPreference::Mf,
    );
    assert_ne!(mf_dec_key, auto_key);
    assert!(mf_dec_key.1.contains("win-caps-v6"));
    assert!(mf_dec_key.1.ends_with("|enc=auto|dec=mf"));

    // RC_ENCODER=mf 同样与正式规范键隔离，且 Auto/Native 解码归一化为同一 dec=native 标签
    let mf_enc_auto = compose_dual_gpu_fingerprint_with_routing(
        Some(&amd),
        Some(&amd),
        EncoderBackendChoice::Mf,
        DecoderPreference::Auto,
    );
    let mf_enc_native = compose_dual_gpu_fingerprint_with_routing(
        Some(&amd),
        Some(&amd),
        EncoderBackendChoice::Mf,
        DecoderPreference::Native,
    );
    assert_eq!(mf_enc_auto, mf_enc_native);
    assert_ne!(mf_enc_auto, auto_key);
    assert!(mf_enc_auto.1.ends_with("|enc=mf|dec=native"));

    // 双显卡组合 + 诊断覆盖同时保留双卡身份与策略后缀
    let split_diag = compose_dual_gpu_fingerprint_with_routing(
        Some(&nvidia),
        Some(&amd),
        EncoderBackendChoice::Nvenc,
        DecoderPreference::Mf,
    );
    assert!(split_diag.0.starts_with("enc=10de:28e0:"));
    assert!(split_diag.0.contains("|dec=1002:744c:"));
    assert!(split_diag.1.ends_with("|win-caps-v6|enc=nvenc|dec=mf"));
}

#[test]
fn valid_current_epoch_cache_recognizes_any_v6_gpu_and_rejects_v5_or_corrupt() {
    let dir = std::env::temp_dir().join(format!("rc-media-caps-epoch-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("caps.json");

    // 1) 不存在 → false
    let _ = std::fs::remove_file(&path);
    assert!(!has_valid_current_epoch_cache(&path));

    // 2) 合法 v6 条目（即使是副卡/不同显卡指纹）→ true（防止 `rc-cli` 误删共享缓存）
    let mut v6_key = HardwareCapsCacheKey::current_default();
    v6_key.gpu_id = "1002:744c:Secondary AMD GPU".to_string();
    v6_key.driver_version = format!("32.0.101.1|{WIN_ENCODER_CACHE_EPOCH}");
    let v6_entry = HardwareCapsCacheEntry::new(
        v6_key,
        Vec::new(),
        Vec::new(),
        rc_pipeline::RefinementCapability::default(),
    );
    std::fs::write(&path, serde_json::to_vec(&v6_entry).unwrap()).unwrap();
    assert!(has_valid_current_epoch_cache(&path));

    // 3) 旧代次 v5 条目 → false（允许迁移清理）
    let mut v5_key = HardwareCapsCacheKey::current_default();
    v5_key.driver_version = "32.0.101.1|win-caps-v5".to_string();
    let v5_entry = HardwareCapsCacheEntry::new(
        v5_key,
        Vec::new(),
        Vec::new(),
        rc_pipeline::RefinementCapability::default(),
    );
    std::fs::write(&path, serde_json::to_vec(&v5_entry).unwrap()).unwrap();
    assert!(!has_valid_current_epoch_cache(&path));

    // 4) 损坏 JSON → false
    std::fs::write(&path, b"{not json").unwrap();
    assert!(!has_valid_current_epoch_cache(&path));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stale_generation_cannot_overwrite_caps_or_poison_failed_probe_timestamp() {
    let old_gen = CAPS_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    let fresh_caps = Arc::new(MediaCaps {
        notes: vec!["gpu-b-fresh".to_string()],
        ..MediaCaps::default()
    });
    assert!(commit_caps_if_current_gen(Arc::clone(&fresh_caps), old_gen));
    assert_eq!(probed().unwrap().notes, vec!["gpu-b-fresh".to_string()]);

    // 模拟并发切卡推进世代号
    let new_gen = CAPS_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    let newer_caps = Arc::new(MediaCaps {
        notes: vec!["gpu-c-newer".to_string()],
        ..MediaCaps::default()
    });
    assert!(commit_caps_if_current_gen(Arc::clone(&newer_caps), new_gen));
    LAST_FAILED_PROBE_US.store(0, Ordering::Release);

    // 旧世代结果不得覆写新世代 `CAPS`，也不得污染 `LAST_FAILED_PROBE_US`
    let stale_caps = Arc::new(MediaCaps {
        notes: vec!["gpu-a-stale".to_string()],
        ..MediaCaps::default()
    });
    assert!(!commit_caps_if_current_gen(stale_caps, old_gen));
    assert_eq!(probed().unwrap().notes, vec!["gpu-c-newer".to_string()]);

    assert!(!record_failed_probe_if_current_gen(999_999, old_gen));
    assert_eq!(LAST_FAILED_PROBE_US.load(Ordering::Acquire), 0);

    // 当前世代可以正常记录失败时间戳
    assert!(record_failed_probe_if_current_gen(123_456, new_gen));
    assert_eq!(LAST_FAILED_PROBE_US.load(Ordering::Acquire), 123_456);
    LAST_FAILED_PROBE_US.store(0, Ordering::Release);
}
