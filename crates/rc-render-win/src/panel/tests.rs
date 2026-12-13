//! S2 面板纯几何、共享表面状态、重绑代次、资源移交、R10 快速恢复与单调重试外置测试（覆盖 G01 / R03 / R05 / R10）。

use std::time::Duration;

use super::{
    can_fast_resume_input, lookup_panel_surface, normalize_panel_pointer, register_panel_surface,
    unregister_panel_surface, CommittedPanelSnapshot, DesiredPanelConfig, FastResumeInput,
    InverseScaleMatrix, LetterboxViewport, PanelGeometry, PanelSample, PanelSurfaceState,
    RebindPhase, RecoveryStage, RenderTargetKind, StageRetryScheduler, SurfaceFailure,
    MAX_SURFACE_DIM, STAGE_RETRY_FINAL_GRACE_MS,
};

#[test]
fn g01_geometry_and_pointer_roundtrip_144_combinations_1296_points() {
    let panels = [
        (1227.2, 723.2),
        (1280.0, 720.0),
        (983.5, 617.75),
        (720.0, 1280.0),
        (641.0, 361.0),
        (1416.8, 896.8),
    ];
    let scales = [
        (1.0f32, 1.0f32),
        (1.25, 1.25),
        (1.5, 1.5),
        (1.75, 1.75),
        (2.0, 2.0),
        (1.25, 1.5),
    ];
    let videos = [(1648u32, 1072u32), (1920, 1080), (1080, 1920), (3840, 2160)];

    let mut combos = 0usize;
    let mut points = 0usize;

    for &(lw, lh) in &panels {
        for &(sx, sy) in &scales {
            let geom = PanelGeometry::from_sample(PanelSample {
                logical_w: lw,
                logical_h: lh,
                scale_x: sx,
                scale_y: sy,
            })
            .expect("valid sample");

            if sx == 1.0 && sy == 1.0 {
                assert!(geom.matrix.bits_eq(InverseScaleMatrix::IDENTITY));
            }

            let dxgi = geom.matrix.to_dxgi();
            assert_eq!(dxgi._12, 0.0);
            assert_eq!(dxgi._21, 0.0);
            assert_eq!(dxgi._31, 0.0);
            assert_eq!(dxgi._32, 0.0);

            for &(vw, vh) in &videos {
                let vp = LetterboxViewport::compute(geom.physical_size, (vw, vh));
                let left = f64::from(vp.top_left_x) * f64::from(geom.matrix.m11) * f64::from(sx);
                let top = f64::from(vp.top_left_y) * f64::from(geom.matrix.m22) * f64::from(sy);
                let right = lw * f64::from(sx)
                    - f64::from(vp.top_left_x + vp.width)
                        * f64::from(geom.matrix.m11)
                        * f64::from(sx);
                let bottom = lh * f64::from(sy)
                    - f64::from(vp.top_left_y + vp.height)
                        * f64::from(geom.matrix.m22)
                        * f64::from(sy);

                assert!(left >= -1.0 && top >= -1.0 && right >= -1.0 && bottom >= -1.0);
                assert!((left - right).abs() <= 1.0);
                assert!((top - bottom).abs() <= 1.0);

                for &i in &[0.0f64, 0.5, 1.0] {
                    for &j in &[0.0f64, 0.5, 1.0] {
                        let dip_x = (f64::from(vp.top_left_x) + f64::from(vp.width) * i)
                            * f64::from(geom.matrix.m11);
                        let dip_y = (f64::from(vp.top_left_y) + f64::from(vp.height) * j)
                            * f64::from(geom.matrix.m22);
                        let (nx, ny) =
                            normalize_panel_pointer(dip_x, dip_y, geom, Some((vw, vh))).unwrap();
                        let err_x = ((f64::from(nx) / 65535.0) - i).abs() * f64::from(vw);
                        let err_y = ((f64::from(ny) / 65535.0) - j).abs() * f64::from(vh);
                        assert!(err_x <= 1.0 && err_y <= 1.0, "err=({err_x}, {err_y})");
                        points += 1;
                    }
                }
                combos += 1;
            }
        }
    }
    assert_eq!(combos, 144);
    assert_eq!(points, 1296);
}

#[test]
fn g01_screenshot_evidence_replay_1534x904_at_125_percent() {
    let geom = PanelGeometry::from_sample(PanelSample {
        logical_w: 1534.0 / 1.25,
        logical_h: 904.0 / 1.25,
        scale_x: 1.25,
        scale_y: 1.25,
    })
    .unwrap();
    assert_eq!(geom.physical_size, (1534, 904));
    assert!((geom.matrix.m11 - 0.8).abs() < 1e-6);
    assert!((geom.matrix.m22 - 0.8).abs() < 1e-6);

    let vp = LetterboxViewport::compute(geom.physical_size, (1648, 1072));
    assert!(vp.has_letterbox);
    assert!((vp.top_left_x - 72.134).abs() < 0.1);
    assert!(vp.top_left_y.abs() < 0.1);
}

#[test]
fn invalid_and_subnormal_panel_samples_are_rejected() {
    let bad_samples = [
        PanelSample {
            logical_w: 0.0,
            logical_h: 720.0,
            scale_x: 1.25,
            scale_y: 1.25,
        },
        PanelSample {
            logical_w: 1280.0,
            logical_h: -10.0,
            scale_x: 1.25,
            scale_y: 1.25,
        },
        PanelSample {
            logical_w: f64::NAN,
            logical_h: 720.0,
            scale_x: 1.0,
            scale_y: 1.0,
        },
        PanelSample {
            logical_w: f64::INFINITY,
            logical_h: 720.0,
            scale_x: 1.0,
            scale_y: 1.0,
        },
        PanelSample {
            logical_w: 1280.0,
            logical_h: 720.0,
            scale_x: 0.0,
            scale_y: 1.0,
        },
        PanelSample {
            logical_w: 1280.0,
            logical_h: 720.0,
            scale_x: f32::NAN,
            scale_y: 1.0,
        },
        PanelSample {
            logical_w: 1280.0,
            logical_h: 720.0,
            scale_x: f32::MIN_POSITIVE * 0.5,
            scale_y: 1.0,
        },
        // 极大 scale 导致 1/scale 落入次正规数（GPU FTZ 会冲成 0）：必须拒绝
        PanelSample {
            logical_w: 1e-36,
            logical_h: 720.0,
            scale_x: f32::MAX,
            scale_y: 1.0,
        },
        PanelSample {
            logical_w: f64::from(MAX_SURFACE_DIM) + 1.0,
            logical_h: 720.0,
            scale_x: 1.0,
            scale_y: 1.0,
        },
        PanelSample {
            logical_w: 0.1,
            logical_h: 720.0,
            scale_x: 1.0,
            scale_y: 1.0,
        },
    ];
    for sample in bad_samples {
        assert_eq!(
            PanelGeometry::from_sample(sample),
            None,
            "sample={sample:?}"
        );
    }
}

#[test]
fn r03_rebind_epochs_all_receipts_stale_fail_preserves_inflight_and_clears_matrix() {
    let mut checked = 0usize;
    for same_surface in [false, true] {
        for received in [1u64, 2, 3] {
            for current_steps in [1u64, 2] {
                for ok in [false, true] {
                    let state = PanelSurfaceState::new(
                        0x1000,
                        (1280, 720),
                        Some(InverseScaleMatrix::IDENTITY),
                    );
                    for _ in 0..current_steps {
                        state.record_buffer_resized((1500, 900));
                    }
                    // ResizeBuffers 后必须清掉已应用矩阵缓存，迫使重设
                    assert_eq!(state.applied_matrix(), None);
                    let current = state.rebind_epochs().0;
                    assert_eq!(current, 1 + current_steps);
                    let _ = state.begin_ui_rebind();
                    assert!(state.is_rebind_in_flight());

                    let ack_gen = if same_surface {
                        state.surface_gen()
                    } else {
                        state.surface_gen() + 99
                    };
                    let aligned = state.complete_ui_rebind(ack_gen, received, ok);
                    let expected = same_surface && ok && received == current;
                    assert_eq!(aligned, expected);
                    assert_eq!(!state.needs_rebind(), expected);
                    checked += 1;
                }
            }
        }
    }
    assert_eq!(checked, 24);

    // 迟到的旧代次失败回执（epoch=2）绝不能破坏当前 epoch=3 的 InFlight 互斥
    let state = PanelSurfaceState::new(0x2000, (1280, 720), None);
    let e2 = state.record_buffer_resized((1500, 900));
    let e3 = state.record_buffer_resized((1600, 900));
    assert_eq!(state.begin_ui_rebind(), Some(e3));
    assert!(!state.complete_ui_rebind(state.surface_gen(), e2, false));
    assert_eq!(state.rebind_phase(), RebindPhase::InFlight { epoch: e3 });

    // 同代次失败才退回 Pending；丢失回执时 redrive_pending_rebind 重新驱动差额
    assert!(!state.complete_ui_rebind(state.surface_gen(), e3, false));
    assert_eq!(state.rebind_phase(), RebindPhase::Pending);
    assert_eq!(state.begin_ui_rebind(), Some(e3));
    assert!(state.redrive_pending_rebind());
    assert_eq!(state.begin_ui_rebind(), Some(e3));
    assert!(state.complete_ui_rebind(state.surface_gen(), e3, true));
    assert_eq!(state.rebind_phase(), RebindPhase::Idle);
}

#[test]
fn r05_resource_holder_handoff_and_intermediate_candidate_superseded() {
    let state = PanelSurfaceState::new(0x3000, (1280, 720), None);

    let (h1, ok1) = state.claim_holder();
    assert!(ok1);
    assert!(state.is_active_holder(h1));
    assert!(!state.is_superseded(h1));

    let (h2, ok2) = state.claim_holder();
    assert!(!ok2);
    assert!(state.is_superseded(h1));
    assert!(!state.is_superseded(h2));

    // h3 覆盖中间候选 h2：h2 必须立刻感知被替代，析构时绝不释放 h1
    let (h3, ok3) = state.claim_holder();
    assert!(!ok3);
    assert!(state.is_superseded(h2));
    assert!(!state.is_superseded(h3));

    assert!(!state.release_holder(h2));
    assert!(state.is_active_holder(h1));
    assert!(!state.is_active_holder(h3));

    // h1 释放 RTV 后移交最终意图 h3
    assert!(state.release_holder(h1));
    assert!(state.is_superseded(h1));
    assert!(state.is_active_holder(h3));
    assert!(!state.is_superseded(h3));

    assert!(state.release_holder(h3));
    assert!(!state.is_active_holder(h3));
}

#[test]
fn g09_weak_registry_protects_against_zero_ptr_and_address_reuse() {
    let zero = PanelSurfaceState::new(0, (1280, 720), None);
    register_panel_surface(&zero);
    assert!(lookup_panel_surface(0).is_none());

    let addr = 0x7777_8888usize;
    let s1 = PanelSurfaceState::new(addr, (1280, 720), None);
    let gen1 = s1.surface_gen();
    register_panel_surface(&s1);
    assert_eq!(lookup_panel_surface(addr).unwrap().surface_gen(), gen1);

    let s2 = PanelSurfaceState::new(addr, (1600, 900), None);
    let gen2 = s2.surface_gen();
    register_panel_surface(&s2);
    assert_eq!(lookup_panel_surface(addr).unwrap().surface_gen(), gen2);

    unregister_panel_surface(addr, gen1);
    assert_eq!(lookup_panel_surface(addr).unwrap().surface_gen(), gen2);

    unregister_panel_surface(addr, gen2);
    assert!(lookup_panel_surface(addr).is_none());
}

#[test]
fn committed_snapshot_enforces_rebind_monotonic_keys_and_fatal_failure() {
    let state = PanelSurfaceState::new(0x4000, (1280, 720), None);
    let geom = PanelGeometry::from_sample(PanelSample {
        logical_w: 1000.0,
        logical_h: 600.0,
        scale_x: 1.25,
        scale_y: 1.25,
    })
    .unwrap();
    assert!(state.publish_desired(DesiredPanelConfig {
        window_gen: 2,
        target_gen: 1,
        version: 2,
        geometry: geom,
    }));
    // 旧 window_gen / 旧 version 均被拒
    assert!(!state.publish_desired(DesiredPanelConfig {
        window_gen: 1,
        target_gen: 9,
        version: 9,
        geometry: geom,
    }));
    assert!(!state.publish_desired(DesiredPanelConfig {
        window_gen: 2,
        target_gen: 1,
        version: 1,
        geometry: geom,
    }));

    let epoch = state.record_buffer_resized(geom.physical_size);
    let snap = CommittedPanelSnapshot {
        surface_gen: state.surface_gen(),
        window_gen: 2,
        target_gen: 1,
        version: 2,
        renderer_id: 1,
        target_kind: RenderTargetKind::Panel,
        stream_gen: 2,
        physical_size: geom.physical_size,
        scale_x: 1.25,
        scale_y: 1.25,
        video_size: (1648, 1072),
        buffer_epoch: epoch,
    };
    assert!(!state.record_committed(snap));

    assert_eq!(state.begin_ui_rebind(), Some(epoch));
    assert!(state.complete_ui_rebind(state.surface_gen(), epoch, true));
    assert!(state.record_committed(snap));

    // 旧 stream_gen 或非法 scale 均被拒绝
    assert!(!state.record_committed(CommittedPanelSnapshot {
        stream_gen: 1,
        ..snap
    }));
    assert!(!state.record_committed(CommittedPanelSnapshot {
        scale_x: f32::NAN,
        ..snap
    }));

    // 致命故障不会被 clear_recoverable_failure 或后续 record_committed 清除
    state.record_failure(SurfaceFailure {
        stage: RecoveryStage::DeviceLost,
        hresult: -1,
        fatal: true,
    });
    state.clear_recoverable_failure();
    assert!(state.failure().unwrap().fatal);
    assert!(!state.record_committed(CommittedPanelSnapshot { version: 3, ..snap }));
}

#[test]
fn r10_fast_resume_exhaustive_1024_boolean_truth_table() {
    let mut total = 0usize;
    let mut allowed = 0usize;
    for mask in 0u32..1024 {
        let bit = |n: u32| (mask & (1u32 << n)) != 0;
        let input = FastResumeInput {
            panel_visible_and_valid: bit(0),
            identity_matches: bit(1),
            video_matches: bit(2),
            scale_matches: bit(3),
            size_matches: bit(4),
            has_presented: bit(5),
            no_inflight_update: bit(6),
            no_pending_rebind: bit(7),
            no_recovery_task: bit(8),
            no_newer_invalidation: bit(9),
        };
        let ok = can_fast_resume_input(input);
        assert_eq!(ok, mask == 0x3FF);
        if ok {
            allowed += 1;
        }
        total += 1;
    }
    assert_eq!(total, 1024);
    assert_eq!(allowed, 1);
}

#[test]
fn monotonic_retry_scheduler_rejects_stale_keys_and_respects_final_grace() {
    let mut sched = StageRetryScheduler::new();
    let t0 = Duration::from_secs(10);
    sched.arm_or_advance(2, 1, t0);

    // 首次立即触发，随后 50 / 100 / 200 / 400 ms
    assert!(sched.poll_due(t0));
    assert!(!sched.is_exhausted());

    // 相同、旧版本、回退阶段均不得重置预算
    sched.arm_or_advance(2, 1, t0 + Duration::from_millis(10));
    sched.arm_or_advance(1, 9, t0 + Duration::from_millis(15));
    sched.arm_or_advance(2, 0, t0 + Duration::from_millis(20));
    sched.wake_immediately(1, 0, t0 + Duration::from_millis(25));

    assert!(!sched.poll_due(t0 + Duration::from_millis(49)));
    assert!(sched.poll_due(t0 + Duration::from_millis(50)));
    assert!(sched.poll_due(t0 + Duration::from_millis(150)));
    assert!(sched.poll_due(t0 + Duration::from_millis(350)));
    // 第 5 次发出后进入宽限窗口，不立刻标 exhausted
    assert!(sched.poll_due(t0 + Duration::from_millis(750)));
    assert!(!sched.is_exhausted());
    assert!(!sched.poll_due(t0 + Duration::from_millis(750 + STAGE_RETRY_FINAL_GRACE_MS - 1)));
    assert!(!sched.is_exhausted());
    assert!(!sched.poll_due(t0 + Duration::from_millis(750 + STAGE_RETRY_FINAL_GRACE_MS)));
    assert!(sched.is_exhausted());

    // 耗尽后相同/旧 key 仍不重发
    sched.arm_or_advance(2, 1, t0 + Duration::from_secs(3));
    assert!(!sched.poll_due(t0 + Duration::from_secs(5)));

    // 阶段实质进展才推进预算
    sched.arm_or_advance(2, 2, t0 + Duration::from_secs(6));
    assert!(!sched.is_exhausted());
    assert!(sched.poll_due(t0 + Duration::from_secs(6)));

    // 最小化暂停与显式恢复
    sched.set_paused(true);
    assert!(!sched.poll_due(t0 + Duration::from_secs(10)));
    sched.wake_immediately(2, 2, t0 + Duration::from_secs(11));
    assert!(sched.poll_due(t0 + Duration::from_secs(11)));
}
