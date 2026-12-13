use std::collections::VecDeque;

use rc_decode_sync::output_queue::Admit;

use super::*;

#[test]
fn frame_timeouts_distinguish_normal_and_idr() {
    assert_eq!(frame_timeout(false), Duration::from_millis(50));
    assert_eq!(frame_timeout(true), Duration::from_millis(100));
    assert_eq!(AmfLoopState::new(false).timeout(), NORMAL_FRAME_TIMEOUT);
    assert_eq!(AmfLoopState::new(true).timeout(), IDR_FRAME_TIMEOUT);
}

#[test]
fn submit_ok_res_updated_and_need_more_input() {
    let mut s = AmfLoopState::new(false);
    assert_eq!(
        s.on_submit_result(AMF_OK, Duration::ZERO),
        SubmitDecision::Submitted { res_updated: false }
    );
    assert_eq!(
        s.on_submit_result(AMF_RESOLUTION_UPDATED, Duration::ZERO),
        SubmitDecision::Submitted { res_updated: true }
    );
    assert_eq!(
        s.on_submit_result(AMF_NEED_MORE_INPUT, Duration::ZERO),
        SubmitDecision::NeedMoreInput
    );
}

#[test]
fn submit_input_full_and_no_free_surfaces_are_bounded_by_count_and_time() {
    assert_eq!(MAX_SUBMIT_RETRIES, 250_000);
    let mut s = AmfLoopState::new(false);
    for i in 0..MAX_SUBMIT_RETRIES {
        let code = if i % 2 == 0 {
            AMF_INPUT_FULL
        } else {
            AMF_DECODER_NO_FREE_SURFACES
        };
        assert_eq!(
            s.on_submit_result(code, Duration::from_millis(1)),
            SubmitDecision::DrainAndRetrySubmit
        );
    }
    assert_eq!(s.submit_retries(), MAX_SUBMIT_RETRIES);
    assert_eq!(
        s.on_submit_result(AMF_INPUT_FULL, Duration::from_millis(1)),
        SubmitDecision::Timeout {
            code: AMF_INPUT_FULL
        }
    );

    // 未达次数上限，但墙钟时长到达 50 ms 时立刻超时
    let mut s2 = AmfLoopState::new(false);
    assert_eq!(
        s2.on_submit_result(AMF_DECODER_NO_FREE_SURFACES, Duration::from_millis(49)),
        SubmitDecision::DrainAndRetrySubmit
    );
    assert_eq!(
        s2.on_submit_result(AMF_DECODER_NO_FREE_SURFACES, NORMAL_FRAME_TIMEOUT),
        SubmitDecision::Timeout {
            code: AMF_DECODER_NO_FREE_SURFACES
        }
    );
}

#[test]
fn submit_repeat_submits_null_and_is_bounded() {
    let mut s = AmfLoopState::new(true);
    for _ in 0..MAX_REPEAT_SUBMISSIONS_PER_PACKET {
        assert_eq!(
            s.on_submit_result(AMF_REPEAT, Duration::from_millis(1)),
            SubmitDecision::DrainAndSubmitNull
        );
    }
    assert_eq!(s.repeat_submits(), MAX_REPEAT_SUBMISSIONS_PER_PACKET);
    assert_eq!(
        s.on_submit_result(AMF_REPEAT, Duration::from_millis(1)),
        SubmitDecision::Timeout { code: AMF_REPEAT }
    );

    let mut s_time = AmfLoopState::new(true);
    assert_eq!(
        s_time.on_submit_result(AMF_REPEAT, IDR_FRAME_TIMEOUT),
        SubmitDecision::Timeout { code: AMF_REPEAT }
    );
}

#[test]
fn query_repeat_is_bounded_by_count_and_wall_clock_and_distinguishes_need_more_input() {
    assert_eq!(MAX_QUERY_RETRIES, 500_000);
    let mut s = AmfLoopState::new(false);
    for _ in 0..MAX_QUERY_RETRIES {
        assert_eq!(
            s.on_query_result(AMF_REPEAT, false, Duration::from_millis(1)),
            QueryDecision::YieldRetryQuery { res_updated: false }
        );
    }
    assert_eq!(s.query_repeats(), MAX_QUERY_RETRIES);
    assert_eq!(
        s.on_query_result(AMF_REPEAT, false, Duration::from_millis(1)),
        QueryDecision::Timeout { code: AMF_REPEAT }
    );

    // 墙钟到达普通帧 50 ms 立即超时（IDR 50 ms 不超时，100 ms 才超时）
    let mut normal = AmfLoopState::new(false);
    assert_eq!(
        normal.on_query_result(AMF_REPEAT, false, Duration::from_millis(50)),
        QueryDecision::Timeout { code: AMF_REPEAT }
    );
    let mut idr = AmfLoopState::new(true);
    assert_eq!(
        idr.on_query_result(AMF_REPEAT, false, Duration::from_millis(50)),
        QueryDecision::YieldRetryQuery { res_updated: false }
    );
    assert_eq!(
        idr.on_query_result(AMF_REPEAT, false, Duration::from_millis(100)),
        QueryDecision::Timeout { code: AMF_REPEAT }
    );

    // AMF_OK 但 data == NULL 按 REPEAT 处理（对齐官方 Pipeline.cpp:722）
    let mut null_ok = AmfLoopState::new(false);
    assert_eq!(
        null_ok.on_query_result(AMF_OK, false, Duration::from_millis(1)),
        QueryDecision::YieldRetryQuery { res_updated: false }
    );
    assert_eq!(
        null_ok.on_query_result(AMF_OK, true, Duration::from_millis(2)),
        QueryDecision::OutputReady { res_updated: false }
    );

    // AMF_NEED_MORE_INPUT 与超时严格区分
    assert_eq!(
        null_ok.on_query_result(AMF_NEED_MORE_INPUT, false, Duration::from_millis(2)),
        QueryDecision::NeedMoreInput
    );
}

#[test]
fn resolution_changed_reinit_budget_is_shared_and_bounded() {
    let mut s = AmfLoopState::new(true);
    assert_eq!(
        s.on_submit_result(AMF_RESOLUTION_CHANGED, Duration::ZERO),
        SubmitDecision::ReinitAndRetrySubmit
    );
    assert_eq!(
        s.on_query_result(AMF_RESOLUTION_CHANGED, false, Duration::ZERO),
        QueryDecision::ReinitAndResubmit
    );
    assert_eq!(s.res_changes(), MAX_RES_CHANGES_PER_PACKET);
    assert!(matches!(
        s.on_query_result(AMF_RESOLUTION_CHANGED, false, Duration::ZERO),
        QueryDecision::StreamFail {
            code: AMF_RESOLUTION_CHANGED,
            ..
        }
    ));
    assert!(matches!(
        s.on_drain_query_result(AMF_RESOLUTION_CHANGED, false),
        DrainQueryDecision::StreamFail {
            code: AMF_RESOLUTION_CHANGED,
            ..
        }
    ));
}

#[test]
fn device_fatal_overrides_all_budgets() {
    let mut s = AmfLoopState::new(false);
    for fatal in [
        AMF_NO_DEVICE,
        AMF_DIRECTX_FAILED,
        AMF_OUT_OF_MEMORY,
        AMF_ACCESS_DENIED,
    ] {
        assert_eq!(
            s.on_submit_result(fatal, Duration::from_secs(99)),
            SubmitDecision::DeviceFatal(fatal)
        );
        assert_eq!(
            s.on_drain_query_result(fatal, false),
            DrainQueryDecision::DeviceFatal(fatal)
        );
        assert_eq!(
            s.on_query_result(fatal, false, Duration::from_secs(99)),
            QueryDecision::DeviceFatal(fatal)
        );
    }
}

/// 端到端纯逻辑契约模拟：验证超时必触发 `Flush` + `NeedKeyframe` 且不留任何孤儿输出到下一次 `decode()`。
#[test]
fn timeout_always_flushes_and_leaves_zero_orphans_for_next_decode() {
    struct MockComponent {
        submit_seq: VecDeque<AMF_RESULT>,
        query_seq: VecDeque<(AMF_RESULT, Option<u32>)>,
        flushes: u32,
        reinits: u32,
    }

    fn simulate_packet(
        comp: &mut MockComponent,
        gate: &mut SyncGate,
        out: &mut OutputQueue<u32>,
        is_idr: bool,
        step_ms: u64,
    ) -> Verdict<u32> {
        let orphans = out.clear();
        assert_eq!(orphans, 0, "上一次调用不得留下任何孤儿输出");
        match gate.admit(is_idr, false) {
            Admit::Feed => {}
            Admit::SkipNeedKeyframe => return Verdict::NeedKeyframe,
            Admit::SkipNothing => return Verdict::Nothing,
        }
        let mut loop_state = AmfLoopState::new(is_idr);
        let mut elapsed = Duration::ZERO;
        'packet: loop {
            // Submit 阶段
            loop {
                let code = comp.submit_seq.pop_front().unwrap_or(AMF_OK);
                match loop_state.on_submit_result(code, elapsed) {
                    SubmitDecision::Submitted { .. } => break,
                    SubmitDecision::NeedMoreInput => return gate.finish(out).0,
                    SubmitDecision::DrainAndRetrySubmit | SubmitDecision::DrainAndSubmitNull => {
                        let (qcode, qdata) =
                            comp.query_seq.pop_front().unwrap_or((AMF_REPEAT, None));
                        match loop_state.on_drain_query_result(qcode, qdata.is_some()) {
                            DrainQueryDecision::OutputReady { .. } => {
                                if let Some(v) = qdata {
                                    out.push(v);
                                }
                            }
                            DrainQueryDecision::NoOutputYet => {}
                            DrainQueryDecision::ReinitAndResubmit => {
                                comp.flushes += 1;
                                comp.reinits += 1;
                                out.clear();
                                continue 'packet;
                            }
                            DrainQueryDecision::DeviceFatal(_)
                            | DrainQueryDecision::StreamFail { .. } => {
                                let (v, plan) = on_timeout_or_error(gate, out);
                                if plan.must_flush_component {
                                    comp.flushes += 1;
                                }
                                return v;
                            }
                        }
                        elapsed += Duration::from_millis(step_ms);
                    }
                    SubmitDecision::ReinitAndRetrySubmit => {
                        comp.flushes += 1;
                        comp.reinits += 1;
                        out.clear();
                    }
                    SubmitDecision::Timeout { .. }
                    | SubmitDecision::StreamFail { .. }
                    | SubmitDecision::DeviceFatal(_) => {
                        let (v, plan) = on_timeout_or_error(gate, out);
                        if plan.must_flush_component {
                            comp.flushes += 1;
                        }
                        return v;
                    }
                }
            }
            // Query 阶段
            loop {
                let (qcode, qdata) = comp.query_seq.pop_front().unwrap_or((AMF_REPEAT, None));
                match loop_state.on_query_result(qcode, qdata.is_some(), elapsed) {
                    QueryDecision::OutputReady { .. } => {
                        out.push(qdata.unwrap());
                        return gate.finish(out).0;
                    }
                    QueryDecision::YieldRetryQuery { .. } => {
                        elapsed += Duration::from_millis(step_ms);
                    }
                    QueryDecision::NeedMoreInput => return gate.finish(out).0,
                    QueryDecision::ReinitAndResubmit => {
                        comp.flushes += 1;
                        comp.reinits += 1;
                        out.clear();
                        continue 'packet;
                    }
                    QueryDecision::Timeout { .. }
                    | QueryDecision::StreamFail { .. }
                    | QueryDecision::DeviceFatal(_) => {
                        let (v, plan) = on_timeout_or_error(gate, out);
                        if plan.must_flush_component {
                            comp.flushes += 1;
                        }
                        return v;
                    }
                }
            }
        }
    }

    let mut gate = SyncGate::new();
    let mut out = OutputQueue::new();

    // 1. 正常 IDR：SubmitInput=OK，QueryOutput 先 REPEAT 两次再出帧 100
    let mut comp = MockComponent {
        submit_seq: VecDeque::from([AMF_OK]),
        query_seq: VecDeque::from([(AMF_REPEAT, None), (AMF_REPEAT, None), (AMF_OK, Some(100))]),
        flushes: 0,
        reinits: 0,
    };
    assert_eq!(
        simulate_packet(&mut comp, &mut gate, &mut out, true, 1),
        Verdict::Frame(100)
    );
    assert_eq!(comp.flushes, 0);
    assert!(!gate.waiting_keyframe());
    assert!(out.is_empty());

    // 2. INPUT_FULL 背压先抽出一张旧帧 200，再提交成功并产出 201 → SyncGate 取最新 201、丢 1 张
    comp.submit_seq = VecDeque::from([AMF_INPUT_FULL, AMF_OK]);
    comp.query_seq = VecDeque::from([(AMF_OK, Some(200)), (AMF_OK, Some(201))]);
    assert_eq!(
        simulate_packet(&mut comp, &mut gate, &mut out, false, 1),
        Verdict::Frame(201)
    );
    assert_eq!(gate.dropped_total(), 1);
    assert!(out.is_empty());

    // 3. QueryOutput 超时（持续 AMF_REPEAT）：必 Flush、必清队列、必置 waiting_keyframe、必返回 NeedKeyframe
    comp.submit_seq = VecDeque::from([AMF_INPUT_FULL, AMF_OK]);
    // 抽帧时拿到 300 进队，随后 QueryOutput 持续 REPEAT 直到超时 → 300 也必须被清空不得成为孤儿！
    comp.query_seq = VecDeque::from([(AMF_OK, Some(300))]);
    assert_eq!(
        simulate_packet(&mut comp, &mut gate, &mut out, false, 20),
        Verdict::NeedKeyframe
    );
    assert_eq!(comp.flushes, 1, "超时必须调用 AMFComponent::Flush()");
    assert!(gate.waiting_keyframe(), "超时必须置 waiting_keyframe=true");
    assert!(out.is_empty(), "超时必须清空 OutputQueue，不留孤儿");
    assert_eq!(gate.dropped_total(), 2);

    // 4. 超时后的 P 帧被门控拒绝，直到新 IDR 到达才恢复
    assert_eq!(
        simulate_packet(&mut comp, &mut gate, &mut out, false, 1),
        Verdict::NeedKeyframe
    );

    // 5. 新 IDR 触发 AMF_RESOLUTION_CHANGED → Flush + ReInit + 重交成功出帧 400
    comp.submit_seq = VecDeque::from([AMF_RESOLUTION_CHANGED, AMF_OK]);
    comp.query_seq = VecDeque::from([(AMF_OK, Some(400))]);
    assert_eq!(
        simulate_packet(&mut comp, &mut gate, &mut out, true, 1),
        Verdict::Frame(400)
    );
    assert_eq!(comp.flushes, 2);
    assert_eq!(comp.reinits, 1);
    assert!(!gate.waiting_keyframe());
    assert!(out.is_empty());
}

#[test]
fn visible_crop_box_handles_offsets_clamping_and_even_alignment() {
    // 常规 1080p（纹理 1920x1088，无偏移）
    assert_eq!(
        visible_crop_box(0, 0, 1920, 1080, 1920, 1088).unwrap(),
        CropBox {
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
        }
    );
    // 非零偶数偏移
    assert_eq!(
        visible_crop_box(16, 8, 1280, 720, 1920, 1088).unwrap(),
        CropBox {
            left: 16,
            top: 8,
            width: 1280,
            height: 720,
        }
    );
    // 奇数偏移与奇数尺寸向下对齐偶数，并夹紧到源纹理剩余范围
    assert_eq!(
        visible_crop_box(3, 5, 2000, 1085, 1920, 1088).unwrap(),
        CropBox {
            left: 2,
            top: 4,
            width: 1918,
            height: 1084,
        }
    );
    // plane 尺寸为 0 时回退至源纹理剩余尺寸
    assert_eq!(
        visible_crop_box(0, 0, 0, 0, 1280, 720).unwrap(),
        CropBox {
            left: 0,
            top: 0,
            width: 1280,
            height: 720,
        }
    );
    // 负偏移、越界偏移、0/1px 均拒绝
    assert!(visible_crop_box(-2, 0, 1920, 1080, 1920, 1088).is_err());
    assert!(visible_crop_box(1920, 0, 1920, 1080, 1920, 1088).is_err());
    assert!(visible_crop_box(0, 0, 1, 1080, 1920, 1088).is_err());
    assert!(visible_crop_box(0, 0, 0, 0, 0, 0).is_err());
}

#[test]
fn resolve_subresource_validates_array_bounds_and_mip_levels() {
    // 仅单张纹理（ArraySize == 1）允许缺省 TextureArrayIndex 返回 0
    assert_eq!(resolve_subresource(None, 1, 1), Ok(0));
    // 纹理数组（ArraySize > 1）缺少 TextureArrayIndex 必须 fail-fast 报错
    assert!(resolve_subresource(None, 16, 1).is_err());
    assert!(resolve_subresource(None, 2, 1).is_err());
    assert_eq!(resolve_subresource(Some(5), 16, 1), Ok(5));
    assert_eq!(resolve_subresource(Some(3), 8, 2), Ok(6));
    assert!(resolve_subresource(Some(16), 16, 1).is_err());
    assert!(resolve_subresource(Some(17), 16, 1).is_err());
    assert!(resolve_subresource(Some(-1), 16, 1).is_err());
    assert!(resolve_subresource(None, 0, 1).is_err());
    assert!(resolve_subresource(None, 1, 0).is_err());
}

#[test]
fn resolve_reinit_size_validates_caps_and_allows_adaptive_zero() {
    assert_eq!(
        resolve_reinit_size(None, 64, 64, 4096, 2160).unwrap(),
        (0, 0)
    );
    assert_eq!(
        resolve_reinit_size(
            Some(AMFSize {
                width: 0,
                height: 0
            }),
            64,
            64,
            4096,
            2160
        )
        .unwrap(),
        (0, 0)
    );
    assert_eq!(
        resolve_reinit_size(
            Some(AMFSize {
                width: 1280,
                height: 720
            }),
            64,
            64,
            4096,
            2160
        )
        .unwrap(),
        (1280, 720)
    );
    // 低于 min_width 或 min_height 均拒绝
    assert!(resolve_reinit_size(
        Some(AMFSize {
            width: 32,
            height: 720
        }),
        64,
        64,
        4096,
        2160
    )
    .is_err());
    assert!(resolve_reinit_size(
        Some(AMFSize {
            width: 1280,
            height: 32
        }),
        64,
        64,
        4096,
        2160
    )
    .is_err());
    // min == 0 表示无下限约束，不拒收小尺寸
    assert_eq!(
        resolve_reinit_size(
            Some(AMFSize {
                width: 32,
                height: 32
            }),
            0,
            0,
            4096,
            2160
        )
        .unwrap(),
        (32, 32)
    );
    // 超出 max_width / max_height 拒绝
    assert!(resolve_reinit_size(
        Some(AMFSize {
            width: 7680,
            height: 4320
        }),
        64,
        64,
        4096,
        2160
    )
    .is_err());
}
