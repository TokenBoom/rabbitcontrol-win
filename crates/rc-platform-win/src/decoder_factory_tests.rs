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

/// 默认 `Auto` 与 `Native` 均优先三厂原厂硬解，MF 恒在末尾兜底。
#[test]
fn auto_routes_native_first_for_all_three_vendors() {
    for pref in [DecoderPreference::Auto, DecoderPreference::Native] {
        assert!(pref.is_native_first());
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
    assert!(!DecoderPreference::Mf.is_native_first());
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
fn amd_routes_amf_first_and_falls_back_to_mf() {
    for codec in CODECS {
        // Auto 与 Native 均在 AMD 适配器上优先 AMF，MF 末尾兜底。
        for pref in [DecoderPreference::Auto, DecoderPreference::Native] {
            let routed = route_candidates(0x1002, codec, pref);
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

        // RC_DECODER=mf 严格仅 MF。
        assert_eq!(
            route_candidates(0x1002, codec, DecoderPreference::Mf),
            vec![MfHardware]
        );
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
fn route_candidates_for_attempt_routes_all_three_vendors_native_first() {
    for codec in CODECS {
        // allow_native == false 时严格仅 MF
        for v in [0x10DE, 0x8086, 0x1002] {
            assert_eq!(
                route_candidates_for_attempt(v, codec, DecoderPreference::Auto, false),
                vec![MfHardware]
            );
            assert_eq!(
                route_candidates_for_attempt(v, codec, DecoderPreference::Native, false),
                vec![MfHardware]
            );
        }
        // allow_native == true 且 Auto / Native：三厂均原厂优先、MF 末尾兜底
        for pref in [DecoderPreference::Auto, DecoderPreference::Native] {
            assert_eq!(
                route_candidates_for_attempt(0x10DE, codec, pref, true),
                vec![Nvdec, MfHardware]
            );
            assert_eq!(
                route_candidates_for_attempt(0x8086, codec, pref, true),
                vec![Vpl, MfHardware]
            );
            assert_eq!(
                route_candidates_for_attempt(0x1002, codec, pref, true),
                vec![Amf, MfHardware]
            );
            assert_eq!(
                route_candidates_for_attempt(0, codec, pref, true),
                vec![MfHardware]
            );
        }
        // RC_DECODER=mf 严格仅 MF
        for v in [0x10DE, 0x8086, 0x1002] {
            assert_eq!(
                route_candidates_for_attempt(v, codec, DecoderPreference::Mf, true),
                vec![MfHardware]
            );
        }
    }
}

mod runtime_fallback_tests {
    use super::*;
    use rc_capture::FrameTexture;
    use rc_decode::DecodedFrame;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;

    type InputLog = Arc<Mutex<Vec<(Vec<u8>, FrameKind)>>>;

    struct StubDecoder {
        decode_results: VecDeque<Result<DecodeOutput>>,
        flush_result: Option<Result<()>>,
        needs_kf: bool,
        dropped: Option<Arc<AtomicBool>>,
        seen_inputs: Option<InputLog>,
    }

    impl StubDecoder {
        fn new(results: Vec<Result<DecodeOutput>>, needs_kf: bool) -> Self {
            Self {
                decode_results: results.into(),
                flush_result: None,
                needs_kf,
                dropped: None,
                seen_inputs: None,
            }
        }
    }

    impl Drop for StubDecoder {
        fn drop(&mut self) {
            if let Some(flag) = &self.dropped {
                flag.store(true, Ordering::SeqCst);
            }
        }
    }

    impl Decoder for StubDecoder {
        fn decode(
            &mut self,
            data: &[u8],
            kind: FrameKind,
            deadline_ts: Timestamp,
        ) -> Result<DecodeOutput> {
            if let Some(log) = &self.seen_inputs {
                log.lock().unwrap().push((data.to_vec(), kind));
            }
            match self.decode_results.pop_front() {
                Some(Ok(DecodeOutput::Frame(mut f))) => {
                    self.needs_kf = false;
                    f.decode_done_ts = deadline_ts;
                    Ok(DecodeOutput::Frame(f))
                }
                Some(Ok(DecodeOutput::NeedKeyframe)) => {
                    self.needs_kf = true;
                    Ok(DecodeOutput::NeedKeyframe)
                }
                Some(other) => other,
                None => Ok(DecodeOutput::Nothing),
            }
        }

        fn needs_keyframe(&self) -> bool {
            self.needs_kf
        }

        fn flush(&mut self) -> Result<()> {
            self.needs_kf = true;
            self.flush_result.take().unwrap_or(Ok(()))
        }
    }

    fn fake_frame(width: u32, height: u32) -> DecodeOutput {
        DecodeOutput::Frame(DecodedFrame {
            texture: FrameTexture::D3D11(std::ptr::null_mut()),
            decode_done_ts: Timestamp(0),
            width,
            height,
        })
    }

    #[test]
    fn normal_outcomes_and_timeout_never_trigger_mf_fallback() {
        let mf_calls = Arc::new(AtomicUsize::new(0));
        let mf_calls_c = Arc::clone(&mf_calls);
        let native = StubDecoder::new(
            vec![
                Ok(DecodeOutput::NeedKeyframe),
                Ok(DecodeOutput::Nothing),
                Ok(fake_frame(1920, 1080)),
                Err(Error::Timeout(Duration::from_millis(50))),
            ],
            true,
        );
        let mut dec = NativeWithMfFallbackDecoder::new(Box::new(native), "amf", move || {
            mf_calls_c.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(StubDecoder::new(vec![], true)))
        });

        assert!(!dec.supports_pipelined_decode());
        assert!(matches!(
            dec.decode(&[1], FrameKind::P, Timestamp(10)).unwrap(),
            DecodeOutput::NeedKeyframe
        ));
        assert!(matches!(
            dec.decode(&[2], FrameKind::P, Timestamp(20)).unwrap(),
            DecodeOutput::Nothing
        ));
        assert!(matches!(
            dec.decode(&[3], FrameKind::Idr, Timestamp(30)).unwrap(),
            DecodeOutput::Frame(_)
        ));
        assert!(matches!(
            dec.decode(&[4], FrameKind::P, Timestamp(40)),
            Err(Error::Timeout(_))
        ));
        assert_eq!(mf_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn native_idr_failure_drops_native_first_and_replays_idr_on_mf() {
        let native_dropped = Arc::new(AtomicBool::new(false));
        let dropped_before_mf = Arc::new(AtomicBool::new(false));
        let mf_inputs = Arc::new(Mutex::new(Vec::new()));

        let mut native = StubDecoder::new(vec![Err(dec_err("deferred init failed"))], true);
        native.dropped = Some(Arc::clone(&native_dropped));

        let native_dropped_c = Arc::clone(&native_dropped);
        let dropped_before_mf_c = Arc::clone(&dropped_before_mf);
        let mf_inputs_c = Arc::clone(&mf_inputs);

        let mut dec = NativeWithMfFallbackDecoder::new(Box::new(native), "onevpl", move || {
            // 必须先释放失效原厂实例，再创建 MF 兜底。
            dropped_before_mf_c.store(native_dropped_c.load(Ordering::SeqCst), Ordering::SeqCst);
            let mut mf = StubDecoder::new(vec![Ok(fake_frame(1920, 1080))], true);
            mf.seen_inputs = Some(mf_inputs_c);
            Ok(Box::new(mf))
        });

        let out = dec
            .decode(&[0, 0, 0, 1, 0x65], FrameKind::Idr, Timestamp(1234))
            .expect("IDR 应由 MF 当场重放并成功出帧");
        assert!(matches!(out, DecodeOutput::Frame(f) if f.width == 1920 && f.height == 1080));
        assert!(native_dropped.load(Ordering::SeqCst));
        assert!(
            dropped_before_mf.load(Ordering::SeqCst),
            "原厂实例必须在构建 MF 之前先 drop 释放硬件资源"
        );
        assert!(!dec.needs_keyframe());
        assert_eq!(
            *mf_inputs.lock().unwrap(),
            vec![(vec![0, 0, 0, 1, 0x65], FrameKind::Idr)]
        );
    }

    #[test]
    fn native_p_frame_failure_switches_to_mf_and_requests_keyframe_once() {
        let mf_calls = Arc::new(AtomicUsize::new(0));
        let mf_inputs = Arc::new(Mutex::new(Vec::new()));

        let native = StubDecoder::new(vec![Err(dec_err("surface array unsupported"))], false);
        let mf_calls_c = Arc::clone(&mf_calls);
        let mf_inputs_c = Arc::clone(&mf_inputs);

        let mut dec = NativeWithMfFallbackDecoder::new(Box::new(native), "amf", move || {
            mf_calls_c.fetch_add(1, Ordering::SeqCst);
            let mut mf = StubDecoder::new(
                vec![Ok(fake_frame(2560, 1440)), Err(dec_err("mf later failed"))],
                true,
            );
            mf.seen_inputs = Some(mf_inputs_c);
            Ok(Box::new(mf))
        });

        // P 帧触发回退：绝不把残缺 P 帧喂给新 MF，而是返回 NeedKeyframe 且置位 needs_keyframe。
        let out = dec.decode(&[9, 9], FrameKind::P, Timestamp(100)).unwrap();
        assert!(matches!(out, DecodeOutput::NeedKeyframe));
        assert!(dec.needs_keyframe());
        assert!(mf_inputs.lock().unwrap().is_empty());

        // 随后的 IDR 由 MF 正常解码。
        let idr = dec.decode(&[7, 7], FrameKind::Idr, Timestamp(200)).unwrap();
        assert!(matches!(idr, DecodeOutput::Frame(f) if f.width == 2560));
        assert!(!dec.needs_keyframe());

        // 单向不可逆：MF 后续再次报错时直接透传，不再反复调用兜底工厂。
        assert!(dec.decode(&[8, 8], FrameKind::P, Timestamp(300)).is_err());
        assert_eq!(mf_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn double_failure_propagates_error_and_stays_safe() {
        let native = StubDecoder::new(vec![Err(dec_err("native broken"))], false);
        let mut dec = NativeWithMfFallbackDecoder::new(Box::new(native), "nvdec", || {
            Err(dec_err("mf also unavailable"))
        });

        let err = dec.decode(&[1], FrameKind::Idr, Timestamp(10)).unwrap_err();
        assert!(err.to_string().contains("native broken"));
        assert!(dec.needs_keyframe());
        // 失效后再次调用不会 panic，明确报错。
        assert!(dec.decode(&[2], FrameKind::Idr, Timestamp(20)).is_err());
        assert!(dec.flush().is_ok());
    }

    #[test]
    fn initial_frame_size_guards_zero_and_tiny_windows() {
        assert_eq!(
            initial_frame_size(Resolution::new(0, 0)),
            Resolution::new(1280, 720)
        );
        assert_eq!(
            initial_frame_size(Resolution::new(1, 1)),
            Resolution::new(1280, 720)
        );
        assert_eq!(
            initial_frame_size(Resolution::new(32, 720)),
            Resolution::new(1280, 720)
        );
        assert_eq!(
            initial_frame_size(Resolution::new(1921, 1081)),
            Resolution::new(1920, 1080)
        );
        assert_eq!(
            initial_frame_size(Resolution::new(64, 64)),
            Resolution::new(64, 64)
        );
    }

    #[test]
    fn mf_invalid_config_errors_normalize_to_recoverable_decoder_error_and_reset_keyframe() {
        let native = StubDecoder::new(vec![Err(dec_err("unsupported 10bit"))], true);
        let mut dec = NativeWithMfFallbackDecoder::new(Box::new(native), "nvdec", || {
            Ok(Box::new(StubDecoder::new(
                vec![
                    Err(Error::InvalidConfig("MF_E_INVALIDMEDIATYPE".into())),
                    Err(Error::InvalidConfig("MF_E_TRANSFORM_TYPE_NOT_SET".into())),
                ],
                false,
            )))
        });

        // 1) 首帧 IDR 重放失败：InvalidConfig 必须归一化为 Error::Decoder（便于 codec_choice_v1 平滑降级），
        //    同时对新 MF 执行 flush() 复位 needs_keyframe == true。
        let err1 = dec
            .decode(&[0, 0, 0, 1], FrameKind::Idr, Timestamp(10))
            .unwrap_err();
        assert!(matches!(err1, Error::Decoder(msg) if msg.contains("MF_E_INVALIDMEDIATYPE")));
        assert!(dec.needs_keyframe());

        // 2) 已切至 MF 后的后续失败同样归一化为 Error::Decoder。
        let err2 = dec
            .decode(&[0, 0, 0, 1], FrameKind::Idr, Timestamp(20))
            .unwrap_err();
        assert!(matches!(err2, Error::Decoder(msg) if msg.contains("MF_E_TRANSFORM_TYPE_NOT_SET")));
    }

    #[test]
    fn native_flush_failure_releases_native_lazily_and_builds_mf_only_on_next_idr() {
        let native_dropped = Arc::new(AtomicBool::new(false));
        let mf_calls = Arc::new(AtomicUsize::new(0));
        let mut native = StubDecoder::new(vec![], false);
        native.dropped = Some(Arc::clone(&native_dropped));
        native.flush_result = Some(Err(dec_err("device flush failed")));

        let mf_calls_c = Arc::clone(&mf_calls);
        let mut dec = NativeWithMfFallbackDecoder::new(Box::new(native), "amf", move || {
            mf_calls_c.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(StubDecoder::new(
                vec![Ok(fake_frame(1920, 1080))],
                true,
            )))
        });

        // flush 失败：立即释放失效原厂实例，但绝不急切构造 MF（防止关停 / codec_swap 阻塞）。
        dec.flush().expect("flush 失败应惰性释放原厂实例并返回 Ok");
        assert!(native_dropped.load(Ordering::SeqCst));
        assert_eq!(mf_calls.load(Ordering::SeqCst), 0);
        assert!(dec.needs_keyframe());

        // P 帧仍不构造 MF，直接请求关键帧。
        assert!(matches!(
            dec.decode(&[9], FrameKind::P, Timestamp(30)).unwrap(),
            DecodeOutput::NeedKeyframe
        ));
        assert_eq!(mf_calls.load(Ordering::SeqCst), 0);

        // 真正收到 IDR 时才按需构造 MF 并当场出帧。
        assert!(matches!(
            dec.decode(&[1], FrameKind::Idr, Timestamp(50)).unwrap(),
            DecodeOutput::Frame(_)
        ));
        assert_eq!(mf_calls.load(Ordering::SeqCst), 1);
    }

    struct PipelinedStubDecoder {
        in_flight: VecDeque<(u64, Result<DecodeOutput>)>,
        submit_error: Option<Error>,
        recv_decoder_error: Option<Error>,
        needs_kf: bool,
    }

    impl PipelinedStubDecoder {
        fn new() -> Self {
            Self {
                in_flight: VecDeque::new(),
                submit_error: None,
                recv_decoder_error: None,
                needs_kf: true,
            }
        }
    }

    impl Decoder for PipelinedStubDecoder {
        fn decode(
            &mut self,
            _data: &[u8],
            kind: FrameKind,
            _deadline_ts: Timestamp,
        ) -> Result<DecodeOutput> {
            if kind == FrameKind::Idr {
                self.needs_kf = false;
                Ok(fake_frame(1920, 1080))
            } else if self.needs_kf {
                Ok(DecodeOutput::NeedKeyframe)
            } else {
                Ok(fake_frame(1920, 1080))
            }
        }

        fn needs_keyframe(&self) -> bool {
            self.needs_kf
        }

        fn flush(&mut self) -> Result<()> {
            self.in_flight.clear();
            self.needs_kf = true;
            Ok(())
        }

        fn supports_pipelined_decode(&self) -> bool {
            true
        }

        fn submit_decode(
            &mut self,
            token: u64,
            _data: &[u8],
            kind: FrameKind,
            _deadline_ts: Timestamp,
        ) -> Result<rc_decode::DecodeSubmitStatus> {
            if let Some(err) = self.submit_error.take() {
                return Err(err);
            }
            if kind != FrameKind::Idr && self.needs_kf {
                return Ok(rc_decode::DecodeSubmitStatus::NeedKeyframe);
            }
            self.needs_kf = false;
            self.in_flight
                .push_back((token, Ok(fake_frame(1920, 1080))));
            Ok(rc_decode::DecodeSubmitStatus::Submitted)
        }

        fn recv_decoded(
            &mut self,
            _timeout: std::time::Duration,
        ) -> Result<Option<(u64, Result<DecodeOutput>)>> {
            if let Some(err) = self.recv_decoder_error.take() {
                return Err(err);
            }
            Ok(self.in_flight.pop_front())
        }

        fn in_flight_count(&self) -> usize {
            self.in_flight.len()
        }
    }

    #[test]
    fn fallback_to_pipelined_mf_forwards_all_pipelined_decode_methods() {
        let native = StubDecoder::new(vec![Err(dec_err("nvdec init failed"))], true);
        let mut dec = NativeWithMfFallbackDecoder::new(Box::new(native), "nvdec", || {
            Ok(Box::new(PipelinedStubDecoder::new()))
        });
        assert!(!dec.supports_pipelined_decode());
        assert_eq!(dec.in_flight_count(), 0);

        // 原厂首帧 IDR 失败后切至支持异步流水线的 MF
        assert!(matches!(
            dec.decode(&[1], FrameKind::Idr, Timestamp(10)).unwrap(),
            DecodeOutput::Frame(_)
        ));
        assert!(dec.supports_pipelined_decode());

        // 切至 MF 后完整透传 submit_decode / in_flight_count / recv_decoded
        assert_eq!(
            dec.submit_decode(101, &[2], FrameKind::P, Timestamp(20))
                .unwrap(),
            rc_decode::DecodeSubmitStatus::Submitted
        );
        assert_eq!(
            dec.submit_decode(102, &[3], FrameKind::P, Timestamp(30))
                .unwrap(),
            rc_decode::DecodeSubmitStatus::Submitted
        );
        assert_eq!(dec.in_flight_count(), 2);

        let (t1, out1) = dec
            .recv_decoded(std::time::Duration::from_millis(1))
            .unwrap()
            .expect("first pipelined frame");
        assert_eq!(t1, 101);
        assert!(matches!(out1.unwrap(), DecodeOutput::Frame(_)));
        assert_eq!(dec.in_flight_count(), 1);

        let (t2, out2) = dec
            .recv_decoded(std::time::Duration::from_millis(1))
            .unwrap()
            .expect("second pipelined frame");
        assert_eq!(t2, 102);
        assert!(matches!(out2.unwrap(), DecodeOutput::Frame(_)));
        assert_eq!(dec.in_flight_count(), 0);
    }

    #[test]
    fn pipelined_native_recv_error_falls_back_to_mf_without_orphan_tokens() {
        let mut native = PipelinedStubDecoder::new();
        native
            .in_flight
            .push_back((7, Err(dec_err("native pipelined decode failed"))));
        native.needs_kf = false;
        let mut dec = NativeWithMfFallbackDecoder::new(Box::new(native), "nvdec", || {
            Ok(Box::new(PipelinedStubDecoder::new()))
        });
        assert_eq!(dec.in_flight_count(), 1);

        let (tok, res) = dec
            .recv_decoded(std::time::Duration::from_millis(1))
            .unwrap()
            .expect("per-frame fallback yields NeedKeyframe");
        assert_eq!(tok, 7);
        assert!(matches!(res.unwrap(), DecodeOutput::NeedKeyframe));
        assert_eq!(dec.in_flight_count(), 0);
        assert!(dec.needs_keyframe());
        assert!(dec.supports_pipelined_decode());
    }

    #[test]
    fn sync_native_to_pipelined_mf_flushes_phantom_token_when_idr_decode_returns_nothing() {
        struct DelayedIdrPipelinedMf {
            in_flight: VecDeque<(u64, Result<DecodeOutput>)>,
            needs_kf: bool,
            delay_first_sync_decode: bool,
        }

        impl Decoder for DelayedIdrPipelinedMf {
            fn decode(
                &mut self,
                _data: &[u8],
                kind: FrameKind,
                _deadline_ts: Timestamp,
            ) -> Result<DecodeOutput> {
                if kind == FrameKind::Idr && self.delay_first_sync_decode {
                    self.delay_first_sync_decode = false;
                    self.needs_kf = false;
                    // 模拟 MfDecoder::decode 塞入占位 token 0 但首帧未立即可取而返回 Nothing
                    self.in_flight.push_back((0, Ok(fake_frame(1920, 1080))));
                    return Ok(DecodeOutput::Nothing);
                }
                Ok(fake_frame(1920, 1080))
            }

            fn needs_keyframe(&self) -> bool {
                self.needs_kf
            }

            fn flush(&mut self) -> Result<()> {
                self.in_flight.clear();
                self.needs_kf = true;
                Ok(())
            }

            fn supports_pipelined_decode(&self) -> bool {
                true
            }

            fn submit_decode(
                &mut self,
                token: u64,
                _data: &[u8],
                kind: FrameKind,
                _deadline_ts: Timestamp,
            ) -> Result<rc_decode::DecodeSubmitStatus> {
                if kind != FrameKind::Idr && self.needs_kf {
                    return Ok(rc_decode::DecodeSubmitStatus::NeedKeyframe);
                }
                self.needs_kf = false;
                self.in_flight
                    .push_back((token, Ok(fake_frame(1920, 1080))));
                Ok(rc_decode::DecodeSubmitStatus::Submitted)
            }

            fn recv_decoded(
                &mut self,
                _timeout: std::time::Duration,
            ) -> Result<Option<(u64, Result<DecodeOutput>)>> {
                Ok(self.in_flight.pop_front())
            }

            fn in_flight_count(&self) -> usize {
                self.in_flight.len()
            }
        }

        let native = StubDecoder::new(vec![Err(dec_err("nvdec idr failed"))], true);
        let mut dec = NativeWithMfFallbackDecoder::new(Box::new(native), "nvdec", || {
            Ok(Box::new(DelayedIdrPipelinedMf {
                in_flight: VecDeque::new(),
                needs_kf: true,
                delay_first_sync_decode: true,
            }))
        });

        // 回退至流水线 MF 且首帧滞留占位 token 0：必须立即 flush 清零并返回 NeedKeyframe
        assert!(matches!(
            dec.decode(&[1], FrameKind::Idr, Timestamp(10)).unwrap(),
            DecodeOutput::NeedKeyframe
        ));
        assert_eq!(dec.in_flight_count(), 0);
        assert!(dec.needs_keyframe());
        assert!(dec.supports_pipelined_decode());

        // 随后切入流水线提交 token 2 时，recv_decoded 精确返回 token 2（无幽灵 token 0 串位）
        assert_eq!(
            dec.submit_decode(2, &[1], FrameKind::Idr, Timestamp(20))
                .unwrap(),
            rc_decode::DecodeSubmitStatus::Submitted
        );
        let (tok, res) = dec
            .recv_decoded(std::time::Duration::from_millis(1))
            .unwrap()
            .expect("exact token 2");
        assert_eq!(tok, 2);
        assert!(matches!(res.unwrap(), DecodeOutput::Frame(_)));
    }

    #[test]
    fn pipelined_submit_fallback_with_in_flight_blocks_idr_until_orphan_drain() {
        let mut native = PipelinedStubDecoder::new();
        assert_eq!(
            native
                .submit_decode(1, &[1], FrameKind::Idr, Timestamp(10))
                .unwrap(),
            rc_decode::DecodeSubmitStatus::Submitted
        );
        native.submit_error = Some(dec_err("native submit failed mid-stream"));

        let mut dec = NativeWithMfFallbackDecoder::new(Box::new(native), "nvdec", || {
            Ok(Box::new(PipelinedStubDecoder::new()))
        });
        assert_eq!(dec.in_flight_count(), 1);

        // 1) Frame 2 触发回退：旧在途 token 1 被销毁，进入 pending_orphan_drain
        assert_eq!(
            dec.submit_decode(2, &[2], FrameKind::P, Timestamp(20))
                .unwrap(),
            rc_decode::DecodeSubmitStatus::NeedKeyframe
        );
        assert_eq!(dec.in_flight_count(), 0);

        // 2) 在 recv_decoded 收割旧 token 1 前，同轮排队的 IDR（Frame 3）不得抢先写入新 MF
        assert_eq!(
            dec.submit_decode(3, &[3], FrameKind::Idr, Timestamp(30))
                .unwrap(),
            rc_decode::DecodeSubmitStatus::NeedKeyframe
        );
        assert_eq!(dec.in_flight_count(), 0);
        assert!(dec.needs_keyframe());

        // 3) 下次 recv_decoded 返回 Ok(None) 且清除 pending_orphan_drain，上层据此收割旧 token 1
        assert!(dec
            .recv_decoded(std::time::Duration::from_millis(1))
            .unwrap()
            .is_none());

        // 4) 收割完成后新 IDR 正常提交并出帧
        assert_eq!(
            dec.submit_decode(4, &[4], FrameKind::Idr, Timestamp(40))
                .unwrap(),
            rc_decode::DecodeSubmitStatus::Submitted
        );
        assert_eq!(dec.in_flight_count(), 1);
        let (tok, res) = dec
            .recv_decoded(std::time::Duration::from_millis(1))
            .unwrap()
            .expect("fresh IDR on MF");
        assert_eq!(tok, 4);
        assert!(matches!(res.unwrap(), DecodeOutput::Frame(_)));
    }
}
