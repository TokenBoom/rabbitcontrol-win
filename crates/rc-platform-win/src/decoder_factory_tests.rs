use super::*;
use DecoderBackendKind::*;

const CODECS: [rc_encode::Codec; 3] = [
    rc_encode::Codec::H264,
    rc_encode::Codec::Hevc,
    rc_encode::Codec::Av1,
];

fn assert_mf_last_once(v: &[DecoderBackendKind]) {
    assert_eq!(v.last(), Some(&MfHardware));
    assert_eq!(v.iter().filter(|k| **k == MfHardware).count(), 1);
}

#[test]
fn vendor_routing_auto_and_native() {
    for codec in CODECS {
        for pref in [DecoderPreference::Auto, DecoderPreference::Native] {
            assert_eq!(
                route_candidates(0x10DE, codec, pref),
                vec![Nvdec, MfHardware]
            );
            assert_eq!(route_candidates(0x8086, codec, pref), vec![Vpl, MfHardware]);
            assert_eq!(route_candidates(0x1002, codec, pref), vec![Amf, MfHardware]);
            assert_eq!(route_candidates(0x1414, codec, pref), vec![MfHardware]);
            assert_eq!(route_candidates(0, codec, pref), vec![MfHardware]);
        }
    }
}

#[test]
fn pref_mf_only_mf() {
    for codec in CODECS {
        for v in [0x10DE, 0x8086, 0x1002, 0, 0x1234] {
            assert_eq!(
                route_candidates(v, codec, DecoderPreference::Mf),
                vec![MfHardware]
            );
        }
    }
}

#[test]
fn mf_always_last_exactly_once() {
    for codec in CODECS {
        for pref in [
            DecoderPreference::Auto,
            DecoderPreference::Native,
            DecoderPreference::Mf,
        ] {
            for v in [0x10DE, 0x8086, 0x1002, 0, 0xFFFF_FFFF] {
                assert_mf_last_once(&route_candidates(v, codec, pref));
            }
        }
    }
}

#[test]
fn default_pref_is_auto() {
    assert_eq!(DecoderPreference::default(), DecoderPreference::Auto);
}

#[test]
fn reentrant_no_shared_state() {
    let first = route_candidates(0x10DE, rc_encode::Codec::H264, DecoderPreference::Auto);
    for _ in 0..100 {
        assert_eq!(
            route_candidates(0x10DE, rc_encode::Codec::H264, DecoderPreference::Auto),
            first
        );
        // 交错调用不同参数不影响后续结果
        let _ = route_candidates(0x8086, rc_encode::Codec::Av1, DecoderPreference::Mf);
    }
}

#[test]
fn unimplemented_backends_skipped() {
    let routed = route_candidates(0x10DE, rc_encode::Codec::H264, DecoderPreference::Auto);
    assert_eq!(select_available(&routed, implemented), vec![MfHardware]);
    assert!(!implemented(Nvdec) && !implemented(Vpl) && !implemented(Amf));
    assert!(implemented(MfHardware));
}

#[test]
fn select_available_keeps_order_with_custom_predicate() {
    let all = [Nvdec, Vpl, Amf, MfHardware];
    assert_eq!(select_available(&all, |_| true), all.to_vec());
    assert_eq!(
        select_available(&all, |k| k == Vpl || k == MfHardware),
        vec![Vpl, MfHardware]
    );
    assert!(select_available(&all, |_| false).is_empty());
}
