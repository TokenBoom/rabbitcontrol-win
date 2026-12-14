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
fn vendor_routing_native() {
    let pref = DecoderPreference::Native;
    for codec in CODECS {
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

/// D5 之前 Auto 保持只选 MF（默认行为不变）。
#[test]
fn auto_stays_mf_only_until_d5() {
    for codec in CODECS {
        for v in [0x10DE, 0x8086, 0x1002, 0, 0x1234] {
            assert_eq!(
                route_candidates(v, codec, DecoderPreference::Auto),
                vec![MfHardware]
            );
        }
    }
}

#[test]
fn parse_preference_values() {
    use DecoderPreference::*;
    assert_eq!(parse_preference(None), (Auto, false));
    assert_eq!(parse_preference(Some("auto")), (Auto, false));
    assert_eq!(parse_preference(Some("native")), (Native, false));
    assert_eq!(parse_preference(Some(" NATIVE ")), (Native, false));
    assert_eq!(parse_preference(Some("Mf")), (Mf, false));
    assert_eq!(parse_preference(Some("nvdec")), (Auto, true));
    assert_eq!(parse_preference(Some("")), (Auto, true));
}

fn dec_err(msg: &str) -> Error {
    Error::Decoder(msg.into())
}

#[test]
fn try_candidates_falls_back_to_next_on_failure() {
    let mut tried = Vec::new();
    let out = try_candidates(&[Nvdec, MfHardware], |k| {
        tried.push(k);
        match k {
            Nvdec => Err(dec_err("unsupported")),
            _ => Ok(7u32),
        }
    });
    assert_eq!(out.unwrap(), (7, "mediafoundation"));
    assert_eq!(tried, vec![Nvdec, MfHardware]);
}

#[test]
fn try_candidates_first_success_wins_and_stops() {
    let mut tried = Vec::new();
    let out = try_candidates(&[Nvdec, MfHardware], |k| {
        tried.push(k);
        Ok(1u32)
    });
    assert_eq!(out.unwrap().1, "nvdec");
    assert_eq!(tried, vec![Nvdec]);
}

#[test]
fn try_candidates_all_fail_returns_last_error() {
    let out: Result<(u32, &str)> = try_candidates(&[Nvdec, MfHardware], |k| match k {
        Nvdec => Err(dec_err("a")),
        _ => Err(dec_err("b")),
    });
    assert!(format!("{:?}", out.unwrap_err()).contains('b'));
    let empty: Result<(u32, &str)> = try_candidates(&[], |_| Ok(0));
    assert!(empty.is_err());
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
fn unavailable_backends_skipped() {
    // MF 恒可用；各原厂后端可用性取决于本机是否装有对应驱动/运行时。
    assert!(implemented(MfHardware));
    let routed = route_candidates(0x1002, rc_encode::Codec::H264, DecoderPreference::Native);
    assert_eq!(routed, vec![Amf, MfHardware]);
    assert_eq!(
        select_available(&routed, |k| k == MfHardware),
        vec![MfHardware]
    );
}

#[test]
fn amd_native_routes_amf_and_falls_back_to_mf() {
    for codec in CODECS {
        // 红线：Auto 即使在 AMD 适配器上也不得纳入 AMF。
        assert_eq!(
            route_candidates(0x1002, codec, DecoderPreference::Auto),
            vec![MfHardware]
        );

        let routed = route_candidates(0x1002, codec, DecoderPreference::Native);
        assert_eq!(routed, vec![Amf, MfHardware]);

        // AMF 可用时保持 [Amf, MfHardware] 顺序；创建成功返回标签 "amf" 且不调用 MF。
        let avail = select_available(&routed, |k| matches!(k, Amf | MfHardware));
        assert_eq!(avail, vec![Amf, MfHardware]);
        let mut tried = Vec::new();
        let ok = try_candidates(&avail, |k| {
            tried.push(k);
            Ok(77u32)
        });
        assert_eq!(ok.unwrap(), (77, "amf"));
        assert_eq!(tried, vec![Amf]);

        // AMF 创建失败（如运行时探测不支持 / 尺寸超限 / 初始化失败）降级到 MF。
        let mut fallback_tried = Vec::new();
        let fb = try_candidates(&avail, |k| {
            fallback_tried.push(k);
            match k {
                Amf => Err(dec_err("amf unsupported")),
                _ => Ok(88u32),
            }
        });
        assert_eq!(fb.unwrap(), (88, "mediafoundation"));
        assert_eq!(fallback_tried, vec![Amf, MfHardware]);

        // AMF 运行时不可用时跳过 Amf，仅剩 MF。
        let without_amf = select_available(&routed, |k| k == MfHardware);
        assert_eq!(without_amf, vec![MfHardware]);
    }
}

#[test]
fn intel_native_routes_vpl_and_falls_back_to_mf() {
    for codec in CODECS {
        let routed = route_candidates(0x8086, codec, DecoderPreference::Native);
        assert_eq!(routed, vec![Vpl, MfHardware]);

        // oneVPL 可用时保持 [Vpl, MfHardware] 顺序；创建成功返回标签 "onevpl" 且不调用 MF。
        let avail = select_available(&routed, |k| matches!(k, Vpl | MfHardware));
        assert_eq!(avail, vec![Vpl, MfHardware]);
        let mut tried = Vec::new();
        let ok = try_candidates(&avail, |k| {
            tried.push(k);
            Ok(42u32)
        });
        assert_eq!(ok.unwrap(), (42, "onevpl"));
        assert_eq!(tried, vec![Vpl]);

        // oneVPL 创建失败（如编解码器不支持或会话初始化失败）降级到 MF。
        let mut fallback_tried = Vec::new();
        let fb = try_candidates(&avail, |k| {
            fallback_tried.push(k);
            match k {
                Vpl => Err(dec_err("vpl unsupported")),
                _ => Ok(99u32),
            }
        });
        assert_eq!(fb.unwrap(), (99, "mediafoundation"));
        assert_eq!(fallback_tried, vec![Vpl, MfHardware]);

        // oneVPL 运行时不可用时跳过 Vpl，仅剩 MF。
        let without_vpl = select_available(&routed, |k| k == MfHardware);
        assert_eq!(without_vpl, vec![MfHardware]);
    }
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

#[test]
fn route_candidates_for_attempt_opens_same_vendor_native_only_on_manual_and_gates_amf() {
    for codec in CODECS {
        // 默认 Auto 非手动尝试：维持纯 MF 不变
        assert_eq!(
            route_candidates_for_attempt(0x10DE, codec, DecoderPreference::Auto, false),
            vec![MfHardware]
        );
        assert_eq!(
            route_candidates_for_attempt(0x8086, codec, DecoderPreference::Auto, false),
            vec![MfHardware]
        );
        // 显式手动尝试：MF 失败后可回退同卡 NVDEC / oneVPL
        assert_eq!(
            route_candidates_for_attempt(0x10DE, codec, DecoderPreference::Auto, true),
            vec![MfHardware, Nvdec]
        );
        assert_eq!(
            route_candidates_for_attempt(0x8086, codec, DecoderPreference::Auto, true),
            vec![MfHardware, Vpl]
        );
        // AMF 严守红线：Auto 下即使手动尝试也不引入 AMF，仅限 RC_DECODER=native
        assert_eq!(
            route_candidates_for_attempt(0x1002, codec, DecoderPreference::Auto, true),
            vec![MfHardware]
        );
        // RC_DECODER=mf 严格仅 MF
        assert_eq!(
            route_candidates_for_attempt(0x10DE, codec, DecoderPreference::Mf, true),
            vec![MfHardware]
        );
    }
}
