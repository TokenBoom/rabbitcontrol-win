use rc_encode::Codec;
use rc_pipeline::{
    ChromaSubsampling, CodecAccelerationEvidence, CodecCapability, CodecDirection,
    CodecRestrictionReason, CodecSupportState, LatencyTier,
};
use rc_types::Resolution;

use super::*;

fn sw_cap(codec: Codec) -> CodecCapability {
    CodecCapability {
        codec,
        hardware: false,
        max_width: 1920,
        max_height: 1080,
        max_pixel_rate: 62_000_000,
        screen_content_tools: false,
        chroma: ChromaSubsampling::Yuv420,
        latency_tier: LatencyTier::Normal,
    }
}

#[test]
fn empty_unprobed_state_reports_probing_instead_of_unsupported() {
    let snap = build_codec_evidence_snapshot(None, &[], &[], 1);
    assert_eq!(snap.encode.len(), 3);
    assert_eq!(snap.decode.len(), 3);
    for ev in snap.encode.iter().chain(snap.decode.iter()) {
        assert_eq!(ev.support, CodecSupportState::Probing);
        assert_eq!(ev.reason, CodecRestrictionReason::Probing);
        assert!(ev.has_candidate);
    }
}

#[test]
fn native_decode_hit_surfaces_verified_hardware_even_when_mf_is_missing_or_software() {
    let media = MediaCaps {
        encode: Vec::new(),
        decode: vec![sw_cap(Codec::Hevc)],
        mf_hw_decode_codecs: Vec::new(),
        native_decode_hits: vec![
            NativeDecodeProbeHit {
                codec: Codec::Av1,
                backend: "nvdec",
                max_resolution: Resolution::new(4096, 2304),
            },
            NativeDecodeProbeHit {
                codec: Codec::Hevc,
                backend: "nvdec",
                max_resolution: Resolution::new(5120, 2880),
            },
        ],
        probed_evidence: None,
        notes: Vec::new(),
    };
    let snap = build_codec_evidence_snapshot(Some(&media), &media.encode, &media.decode, 2);

    let av1 = snap.decode_for(Codec::Av1).expect("av1 decode evidence");
    assert_eq!(av1.support, CodecSupportState::Supported);
    assert_eq!(
        av1.acceleration,
        CodecAccelerationEvidence::VerifiedHardware
    );
    assert_eq!(av1.max_width, Some(4096));

    // Even though MF only reported Software for HEVC, same-adapter NVDEC upgrades evidence to VerifiedHardware
    let hevc = snap.decode_for(Codec::Hevc).expect("hevc decode evidence");
    assert_eq!(hevc.support, CodecSupportState::Supported);
    assert_eq!(
        hevc.acceleration,
        CodecAccelerationEvidence::VerifiedHardware
    );
    assert_eq!(hevc.max_width, Some(5120));

    // Persisted evidence round-trip retains native decode hardware support after disk reload
    let reloaded = MediaCaps {
        encode: Vec::new(),
        decode: vec![sw_cap(Codec::Hevc)],
        mf_hw_decode_codecs: Vec::new(),
        native_decode_hits: Vec::new(),
        probed_evidence: Some(snap),
        notes: Vec::new(),
    };
    let snap2 =
        build_codec_evidence_snapshot(Some(&reloaded), &reloaded.encode, &reloaded.decode, 3);
    assert_eq!(
        snap2.decode_for(Codec::Av1).unwrap().acceleration,
        CodecAccelerationEvidence::VerifiedHardware
    );
    assert_eq!(
        snap2.decode_for(Codec::Hevc).unwrap().acceleration,
        CodecAccelerationEvidence::VerifiedHardware
    );
    assert_eq!(
        snap2.encode_for(Codec::Av1).unwrap().support,
        CodecSupportState::Unsupported
    );
    assert_eq!(
        snap2.encode_for(Codec::Av1).unwrap().direction,
        CodecDirection::Encode
    );
}
