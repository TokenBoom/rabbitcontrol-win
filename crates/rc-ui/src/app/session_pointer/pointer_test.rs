//! S3 面板指针捕获、按键账本、代次隔离与 R10 静屏同尺寸快速恢复外置单元测试（覆盖 R02 / R06 / R10 / G04 / G07）。

use rc_render_win::panel::{
    CommittedPanelSnapshot, DesiredPanelConfig, PanelGeometry, PanelSample, PanelSurfaceState,
    RecoveryStage, RenderTargetKind, SurfaceFailure,
};

use super::ledger::{
    CaptureBeginAction, CaptureFinishAction, ConsumerAction, ConsumerInputLedger, InputStamp,
    InputTargetStamp, PointerCaptureLedger, SharedInputContext,
};

fn sample_geom(scale: f32) -> PanelGeometry {
    PanelGeometry::from_sample(PanelSample {
        logical_w: 1534.0 / f64::from(scale),
        logical_h: 904.0 / f64::from(scale),
        scale_x: scale,
        scale_y: scale,
    })
    .unwrap()
}

fn ready_context(
    target: InputTargetStamp,
    geom: PanelGeometry,
    version: u64,
    video: (u32, u32),
) -> (SharedInputContext, std::sync::Arc<PanelSurfaceState>) {
    let state = PanelSurfaceState::new(0x5000, geom.physical_size, Some(geom.matrix));
    let actual_target = InputTargetStamp {
        surface_gen: state.surface_gen(),
        ..target
    };
    let committed = CommittedPanelSnapshot {
        surface_gen: state.surface_gen(),
        window_gen: actual_target.window_gen,
        target_gen: actual_target.target_gen,
        version,
        renderer_id: 1,
        target_kind: RenderTargetKind::Panel,
        stream_gen: 1,
        physical_size: geom.physical_size,
        scale_x: geom.scale_x,
        scale_y: geom.scale_y,
        video_size: video,
        buffer_epoch: 1,
    };
    assert!(state.publish_desired(DesiredPanelConfig {
        window_gen: actual_target.window_gen,
        target_gen: actual_target.target_gen,
        version,
        geometry: geom,
    }));
    assert!(state.record_committed(committed));
    let ctx = SharedInputContext {
        target: actual_target,
        controlling: true,
        immersive_active: false,
        video: Some(video),
        desired_version: version,
        committed: Some(committed),
    };
    (ctx, state)
}

#[test]
fn r06_capture_failure_and_reentrant_cancel_emit_zero_press_and_zero_release() {
    let mut cap = PointerCaptureLedger::default();
    let CaptureBeginAction::NeedCapture { capture_seq } = cap.begin_capture(10) else {
        panic!("expected NeedCapture");
    };
    assert_eq!(
        cap.finish_capture(10, capture_seq, false),
        CaptureFinishAction::Abort
    );
    assert_eq!(
        cap.register_queued_press(10, 0, InputTargetStamp::default()),
        None
    );

    // CapturePointer 返回 true 前被同步 PointerCaptureLost 取消 → 释放脏捕获且零按下
    let CaptureBeginAction::NeedCapture { capture_seq: seq2 } = cap.begin_capture(10) else {
        panic!("expected NeedCapture");
    };
    assert!(cap.take_canceled_presses(Some(10)).is_empty());
    assert_eq!(
        cap.finish_capture(10, seq2, true),
        CaptureFinishAction::ReleaseStaleCapture
    );
}

#[test]
fn r06_normal_release_followed_by_sync_capture_lost_emits_exactly_one_release() {
    let geom = sample_geom(1.25);
    let base_target = InputTargetStamp {
        session_gen: 1,
        window_gen: 1,
        surface_gen: 1,
        target_gen: 1,
        stream_gen: 1,
    };
    let (ctx, _surface) = ready_context(base_target, geom, 1, (1648, 1072));
    let stamp = ctx.committed_input_stamp().unwrap();

    let mut cap = PointerCaptureLedger::default();
    let mut consumer = ConsumerInputLedger::default();

    let CaptureBeginAction::NeedCapture { capture_seq } = cap.begin_capture(7) else {
        panic!("expected NeedCapture");
    };
    assert_eq!(
        cap.finish_capture(7, capture_seq, true),
        CaptureFinishAction::Ready
    );
    let press_seq = cap.register_queued_press(7, 0, ctx.target).unwrap();

    let down_out = consumer.handle_button_down(Some(stamp), press_seq, 400.0, 300.0, 0, &ctx);
    assert_eq!(down_out.len(), 2);
    assert!(matches!(
        down_out[1],
        ConsumerAction::MouseButton {
            button: 0,
            pressed: true
        }
    ));

    // 正常松开：先记账、入队，再归还捕获
    let plan = cap.begin_release(7, 0, false);
    assert_eq!(plan.press_seq, Some(press_seq));
    assert!(plan.release_capture);

    // 模拟 ReleasePointerCapture 同步触发 PointerCaptureLost：账本已空，绝不产出重复取消
    let sync_lost = cap.take_canceled_presses(Some(7));
    assert!(sync_lost.is_empty());

    let up_out = consumer.handle_button_up(Some(stamp), plan.press_seq, 405.0, 305.0, 0, &ctx);
    assert_eq!(up_out.len(), 2);
    assert!(matches!(
        up_out[1],
        ConsumerAction::MouseButton {
            button: 0,
            pressed: false
        }
    ));

    // 重复到达同一 press_seq 的迟到松开或取消：幂等丢弃
    assert!(consumer
        .handle_button_up(Some(stamp), plan.press_seq, 405.0, 305.0, 0, &ctx)
        .is_empty());
}

#[test]
fn r06_same_pointer_rapid_second_press_immune_to_late_cancel_of_first_press() {
    let geom = sample_geom(1.25);
    let (ctx, _surface) = ready_context(
        InputTargetStamp {
            session_gen: 1,
            window_gen: 1,
            surface_gen: 1,
            target_gen: 1,
            stream_gen: 1,
        },
        geom,
        1,
        (1648, 1072),
    );
    let stamp = ctx.committed_input_stamp().unwrap();

    let mut cap = PointerCaptureLedger::default();
    let mut consumer = ConsumerInputLedger::default();

    // 第 1 次按下并取消
    let CaptureBeginAction::NeedCapture { capture_seq } = cap.begin_capture(3) else {
        panic!();
    };
    assert_eq!(
        cap.finish_capture(3, capture_seq, true),
        CaptureFinishAction::Ready
    );
    let seq1 = cap.register_queued_press(3, 0, ctx.target).unwrap();
    let _ = consumer.handle_button_down(Some(stamp), seq1, 200.0, 200.0, 0, &ctx);
    let late_cancel_1 = cap.take_canceled_presses(Some(3));
    assert_eq!(late_cancel_1.len(), 1);
    assert_eq!(late_cancel_1[0].press_seq, seq1);

    // 同一指针立即发起第 2 次按下
    let CaptureBeginAction::NeedCapture { capture_seq: c2 } = cap.begin_capture(3) else {
        panic!();
    };
    assert_eq!(cap.finish_capture(3, c2, true), CaptureFinishAction::Ready);
    let seq2 = cap.register_queued_press(3, 0, ctx.target).unwrap();
    assert_ne!(seq1, seq2);
    let _ = consumer.handle_button_down(Some(stamp), seq2, 220.0, 220.0, 0, &ctx);

    // 迟到的第 1 次取消只释放 seq1，绝不误放 seq2
    let cancel_out = consumer.handle_cancel_presses(&late_cancel_1, &ctx);
    assert_eq!(
        cancel_out,
        vec![ConsumerAction::MouseButton {
            button: 0,
            pressed: false
        }]
    );

    // 第 2 次按下仍可正常成对释放
    let plan2 = cap.begin_release(3, 0, false);
    assert_eq!(plan2.press_seq, Some(seq2));
    let up2 = consumer.handle_button_up(Some(stamp), plan2.press_seq, 220.0, 220.0, 0, &ctx);
    assert_eq!(up2.len(), 2);
}

#[test]
fn r02_stale_events_after_session_or_display_switch_are_rejected_and_geometry_pending_still_releases(
) {
    let geom = sample_geom(1.25);
    let (mut ctx, _surface) = ready_context(
        InputTargetStamp {
            session_gen: 1,
            window_gen: 1,
            surface_gen: 1,
            target_gen: 1,
            stream_gen: 1,
        },
        geom,
        1,
        (1648, 1072),
    );
    let old_stamp = ctx.committed_input_stamp().unwrap();
    let old_target = ctx.target;
    let mut consumer = ConsumerInputLedger::default();

    // 按下左键，随后窗口尺寸变更进入待定态（desired_version = 2 > committed version = 1）
    assert_eq!(
        consumer
            .handle_button_down(Some(old_stamp), 1, 300.0, 300.0, 0, &ctx)
            .len(),
        2
    );
    ctx.desired_version = 2;

    // 几何待定期间：旧移动、滚轮、新按下全部丢弃；已发出的按压松开时不补错位 MouseMove，仅发 MouseButton(false)
    assert!(consumer
        .handle_move(Some(old_stamp), 310.0, 310.0, &ctx)
        .is_empty());
    assert!(consumer.handle_wheel(Some(old_stamp), 120, &ctx).is_empty());
    assert!(consumer
        .handle_button_down(Some(old_stamp), 2, 310.0, 310.0, 1, &ctx)
        .is_empty());
    let up_pending = consumer.handle_button_up(Some(old_stamp), Some(1), 320.0, 320.0, 0, &ctx);
    assert_eq!(
        up_pending,
        vec![ConsumerAction::MouseButton {
            button: 0,
            pressed: false
        }]
    );

    // 切换新会话（session_gen = 2）后，旧会话的迟到 LostFocus（ReleaseAll）与按钮事件全拒收
    let (new_ctx, _surface2) = ready_context(
        InputTargetStamp {
            session_gen: 2,
            window_gen: 1,
            surface_gen: 2,
            target_gen: 2,
            stream_gen: 1,
        },
        geom,
        1,
        (1648, 1072),
    );
    let new_stamp = new_ctx.committed_input_stamp().unwrap();
    assert_eq!(
        consumer
            .handle_button_down(Some(new_stamp), 10, 300.0, 300.0, 0, &new_ctx)
            .len(),
        2
    );
    assert!(consumer.handle_release_all(old_target, &new_ctx).is_empty());
    // 新会话里的按压 10 完好无损
    assert_eq!(consumer.drain_sent_buttons(), vec![0]);
}

#[test]
fn r10_fast_resume_accepts_same_geometry_on_static_screen_and_blocks_on_pending_rebind_or_failure()
{
    let geom = sample_geom(1.25);
    let (ctx, surface) = ready_context(
        InputTargetStamp {
            session_gen: 1,
            window_gen: 1,
            surface_gen: 1,
            target_gen: 1,
            stream_gen: 1,
        },
        geom,
        3,
        (1648, 1072),
    );

    // 全部 10 项成立 → 立即复用已提交版本，不丢静屏首次点击/滚轮
    let resumed: InputStamp = ctx
        .evaluate_fast_resume(Some(geom), Some(surface.as_ref()), true)
        .expect("R10 should fast-resume on identical stable geometry");
    assert_eq!(resumed.geom_version, 3);

    // 取样期间失效序号变化 → 拒绝快速恢复
    assert!(ctx
        .evaluate_fast_resume(Some(geom), Some(surface.as_ref()), false)
        .is_none());

    // 存在待重绑差额（即使物理尺寸相同）→ 必须拒绝快速恢复
    let _ = surface.record_buffer_resized(geom.physical_size);
    assert!(ctx
        .evaluate_fast_resume(Some(geom), Some(surface.as_ref()), true)
        .is_none());
    let epoch = surface.begin_ui_rebind().unwrap();
    assert!(surface.complete_ui_rebind(surface.surface_gen(), epoch, true));

    // 存在恢复失败状态 → 必须拒绝快速恢复
    surface.record_failure(SurfaceFailure {
        stage: RecoveryStage::SetMatrix,
        hresult: -1,
        fatal: false,
    });
    assert!(ctx
        .evaluate_fast_resume(Some(geom), Some(surface.as_ref()), true)
        .is_none());
}

#[test]
fn ui_stream_gen_bump_does_not_deadlock_input_and_rejects_stale_display_lost_focus() {
    let geom = sample_geom(1.25);
    let (mut ctx, surface) = ready_context(
        InputTargetStamp {
            session_gen: 2,
            window_gen: 1,
            surface_gen: 1,
            target_gen: 2,
            stream_gen: 5,
        },
        geom,
        1,
        (1648, 1072),
    );
    // 即使 UI stream_gen (=5) 与渲染端 committed.stream_gen (=1) 独立计数，仍正常放行输入（#3）
    let stamp = ctx
        .committed_input_stamp()
        .expect("UI stream_gen must not deadlock input");
    assert_eq!(stamp.committed_stream_gen, 1);
    assert!(ctx
        .evaluate_fast_resume(Some(geom), Some(surface.as_ref()), true)
        .is_some());

    // 切屏/切观看权限后 stream_gen 推进到 6：旧屏迟到的 LostFocus / Cancel / ButtonUp 全被拒收（#4）
    let old_target = ctx.target;
    let mut consumer = ConsumerInputLedger::default();
    ctx.target.stream_gen = 6;
    let new_stamp = ctx.committed_input_stamp().unwrap();
    assert_eq!(
        consumer
            .handle_button_down(Some(new_stamp), 99, 300.0, 300.0, 0, &ctx)
            .len(),
        2
    );
    assert!(consumer.handle_release_all(old_target, &ctx).is_empty());
    assert!(consumer
        .handle_cancel_presses(
            &[super::ledger::CanceledPress {
                press_seq: 99,
                button: 0,
                target: old_target,
            }],
            &ctx,
        )
        .is_empty());

    // 同指针重复按下同一按钮不会覆盖原有 press_seq（#9）
    let mut cap = PointerCaptureLedger::default();
    let CaptureBeginAction::NeedCapture { capture_seq } = cap.begin_capture(1) else {
        panic!();
    };
    assert_eq!(
        cap.finish_capture(1, capture_seq, true),
        CaptureFinishAction::Ready
    );
    let first = cap.register_queued_press(1, 0, ctx.target).unwrap();
    assert_eq!(cap.register_queued_press(1, 0, ctx.target), None);
    let rel = cap.begin_release(1, 0, false);
    assert_eq!(rel.press_seq, Some(first));
}

#[test]
fn lost_focus_release_all_emits_mouse_up_for_held_panel_buttons() {
    let geom = sample_geom(1.25);
    let (ctx, _surface) = ready_context(
        InputTargetStamp {
            session_gen: 3,
            window_gen: 1,
            surface_gen: 1,
            target_gen: 3,
            stream_gen: 1,
        },
        geom,
        1,
        (1648, 1072),
    );
    let stamp = ctx.committed_input_stamp().unwrap();
    let mut consumer = ConsumerInputLedger::default();
    assert_eq!(
        consumer
            .handle_button_down(Some(stamp), 11, 400.0, 300.0, 0, &ctx)
            .len(),
        2
    );
    assert_eq!(
        consumer
            .handle_button_down(Some(stamp), 12, 410.0, 300.0, 1, &ctx)
            .len(),
        2
    );
    // 失焦触发同代次 ReleaseAll：必须先把远端按住的面板鼠标键显式松开，再触发全量释放
    let acts = consumer.handle_release_all(ctx.target, &ctx);
    assert_eq!(
        acts,
        vec![
            ConsumerAction::MouseButton {
                button: 0,
                pressed: false
            },
            ConsumerAction::MouseButton {
                button: 1,
                pressed: false
            },
            ConsumerAction::ReleaseAllCurrentSession,
        ]
    );
    // 二次重放不能重复发松开鼠标键（账本已清空），只保留会话级键盘兜底
    assert_eq!(
        consumer.handle_release_all(ctx.target, &ctx),
        vec![ConsumerAction::ReleaseAllCurrentSession]
    );
}
