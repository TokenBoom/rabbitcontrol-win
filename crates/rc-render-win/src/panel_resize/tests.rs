//! S4 受管面板调整、逆矩阵应用、UI 重绑、持有者移交与 G10 全阶段故障注入外置单元测试（无真实 GPU 依赖）。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET};

use crate::panel::{
    DesiredPanelConfig, InverseScaleMatrix, PanelGeometry, PanelSample, PanelSurfaceState,
    RebindPhase, RecoveryStage, RenderTargetKind,
};
use crate::panel_resize::{
    is_fatal_dxgi_hresult, sync_panel_target, CompositeOutcome, PanelSyncStatus, SwapchainOps,
};
use crate::SurfaceTarget;

const E_FAIL_HR: i32 = 0x8000_4005u32 as i32;

struct FakeSwapchainOps {
    actual_size: (u32, u32),
    cached_size: (u32, u32),
    has_rtv: bool,
    has_last_frame: bool,
    video_size: (u32, u32),
    resize_calls: usize,
    create_rtv_calls: usize,
    matrix_calls: Vec<InverseScaleMatrix>,
    redraw_calls: usize,
    recover_rtv_calls: usize,
    fail_resize: Option<i32>,
    fail_create_rtv: Option<i32>,
    fail_set_matrix: Option<i32>,
    redraw_outcome: CompositeOutcome,
}

impl FakeSwapchainOps {
    fn new(size: (u32, u32), video_size: (u32, u32)) -> Self {
        Self {
            actual_size: size,
            cached_size: size,
            has_rtv: true,
            has_last_frame: true,
            video_size,
            resize_calls: 0,
            create_rtv_calls: 0,
            matrix_calls: Vec::new(),
            redraw_calls: 0,
            recover_rtv_calls: 0,
            fail_resize: None,
            fail_create_rtv: None,
            fail_set_matrix: None,
            redraw_outcome: CompositeOutcome::Presented,
        }
    }
}

impl SwapchainOps for FakeSwapchainOps {
    fn resize_buffers(&mut self, width: u32, height: u32) -> Result<(u32, u32), i32> {
        self.resize_calls += 1;
        self.has_rtv = false;
        if let Some(hr) = self.fail_resize.take() {
            return Err(hr);
        }
        self.actual_size = (width, height);
        Ok(self.actual_size)
    }

    fn query_actual_size(&self) -> (u32, u32) {
        self.actual_size
    }

    fn sync_cached_size(&mut self, actual: (u32, u32)) {
        self.cached_size = actual;
    }

    fn has_rtv(&self) -> bool {
        self.has_rtv
    }

    fn create_rtv(&mut self) -> Result<(), i32> {
        self.create_rtv_calls += 1;
        if let Some(hr) = self.fail_create_rtv.take() {
            return Err(hr);
        }
        self.has_rtv = true;
        Ok(())
    }

    fn recover_rtv_after_present_failure(&mut self) -> Result<(), i32> {
        self.recover_rtv_calls += 1;
        self.has_rtv = false;
        self.create_rtv()
    }

    fn set_matrix(&mut self, matrix: InverseScaleMatrix) -> Result<(), i32> {
        self.matrix_calls.push(matrix);
        if let Some(hr) = self.fail_set_matrix.take() {
            return Err(hr);
        }
        Ok(())
    }

    fn has_last_frame(&self) -> bool {
        self.has_last_frame
    }

    fn video_size(&self) -> (u32, u32) {
        self.video_size
    }

    fn redraw_last_frame_clear(&mut self) -> CompositeOutcome {
        self.redraw_calls += 1;
        self.redraw_outcome
    }
}

fn geom(lw: f64, lh: f64, scale: f32) -> PanelGeometry {
    PanelGeometry::from_sample(PanelSample {
        logical_w: lw,
        logical_h: lh,
        scale_x: scale,
        scale_y: scale,
    })
    .expect("valid panel sample")
}

#[test]
fn physical_resize_waits_for_ui_rebind_then_redraws_and_commits_without_extra_resize() {
    let g1 = geom(1227.2, 723.2, 1.25); // 1534x904
    let g2 = geom(1400.0, 800.0, 1.25); // 1750x1000
    let state = PanelSurfaceState::new(0x7001, g1.physical_size, Some(g1.matrix));
    let wakes = Arc::new(AtomicUsize::new(0));
    let w2 = Arc::clone(&wakes);
    state.set_ui_waker(Some(Arc::new(move || {
        w2.fetch_add(1, Ordering::Relaxed);
    })));
    assert!(state.publish_desired(DesiredPanelConfig {
        window_gen: 1,
        target_gen: 1,
        version: 2,
        geometry: g2,
    }));

    let mut ops = FakeSwapchainOps::new(g1.physical_size, (1648, 1072));
    // 第一拍：执行 ResizeBuffers、建 RTV、重设矩阵、推进 buffer_epoch 并延迟标记唤醒（锁外 flush_ui_wake 才真正唤醒）
    let s1 = sync_panel_target(&state, 1, 1, true, &mut ops).unwrap();
    assert_eq!(s1, PanelSyncStatus::WaitingForRebind);
    assert_eq!(ops.resize_calls, 1);
    assert_eq!(ops.create_rtv_calls, 1);
    assert_eq!(ops.matrix_calls.len(), 1);
    assert_eq!(ops.redraw_calls, 0);
    assert!(state.needs_rebind());
    assert!(state.committed().is_none());
    assert_eq!(
        wakes.load(Ordering::Relaxed),
        0,
        "持锁路径不得在锁内调用 wake_ui"
    );
    state.flush_ui_wake();
    assert_eq!(wakes.load(Ordering::Relaxed), 1);

    // UI 线程正在 SetSwapChain（InFlight）期间，即使又有新尺寸请求也不得并发 ResizeBuffers
    let epoch = state.begin_ui_rebind().unwrap();
    assert!(state.is_rebind_in_flight());
    let g3 = geom(1500.0, 900.0, 1.25);
    assert!(state.publish_desired(DesiredPanelConfig {
        window_gen: 1,
        target_gen: 1,
        version: 3,
        geometry: g3,
    }));
    let s_inflight = sync_panel_target(&state, 1, 1, true, &mut ops).unwrap();
    assert_eq!(s_inflight, PanelSyncStatus::WaitingForRebind);
    assert_eq!(ops.resize_calls, 1, "重绑在途期间严禁并发 ResizeBuffers");

    // 切回期望 g2 并完成 UI 重绑回执：第二拍零 ResizeBuffers、零矩阵重复调用，直接清黑边重画并提交
    let state2 = PanelSurfaceState::new(0x7002, g1.physical_size, Some(g1.matrix));
    assert!(state2.publish_desired(DesiredPanelConfig {
        window_gen: 1,
        target_gen: 1,
        version: 2,
        geometry: g2,
    }));
    let mut ops2 = FakeSwapchainOps::new(g1.physical_size, (1648, 1072));
    assert_eq!(
        sync_panel_target(&state2, 1, 1, true, &mut ops2).unwrap(),
        PanelSyncStatus::WaitingForRebind
    );
    let ep2 = state2.begin_ui_rebind().unwrap();
    assert!(state2.complete_ui_rebind(state2.surface_gen(), ep2, true));
    assert_eq!(
        sync_panel_target(&state2, 1, 1, true, &mut ops2).unwrap(),
        PanelSyncStatus::RedrawnAndCommitted
    );
    assert_eq!(ops2.resize_calls, 1);
    assert_eq!(ops2.matrix_calls.len(), 1);
    assert_eq!(ops2.redraw_calls, 1);
    assert_eq!(state2.committed().unwrap().version, 2);
    assert_eq!(
        state2.committed().unwrap().target_kind,
        RenderTargetKind::Panel
    );

    // 稳态重复调用：零 ResizeBuffers、零 CreateRtv、零 SetMatrixTransform、零重画，返回精确 Ready 快照（B1）
    assert!(matches!(
        sync_panel_target(&state2, 1, 1, true, &mut ops2).unwrap(),
        PanelSyncStatus::Ready {
            desired: Some(d),
            buf_epoch: 2,
        } if d.version == 2
    ));
    assert_eq!(ops2.resize_calls, 1);
    assert_eq!(ops2.create_rtv_calls, 1);
    assert_eq!(ops2.matrix_calls.len(), 1);
    assert_eq!(ops2.redraw_calls, 1);
    assert_eq!(epoch, 2);
}

#[test]
fn scale_only_change_skips_resize_and_updates_matrix_including_return_to_100_percent() {
    // 1000x600 物理像素在 125% (800x480 逻辑) 切到 100% (1000x600 逻辑)：物理尺寸不变，仅比例变回 1.0
    let g125 = geom(800.0, 480.0, 1.25);
    let g100 = geom(1000.0, 600.0, 1.0);
    assert_eq!(g125.physical_size, g100.physical_size);

    let state = PanelSurfaceState::new(0x7003, g125.physical_size, Some(g125.matrix));
    assert!(state.publish_desired(DesiredPanelConfig {
        window_gen: 1,
        target_gen: 1,
        version: 2,
        geometry: g100,
    }));
    let mut ops = FakeSwapchainOps::new(g125.physical_size, (1648, 1072));
    assert_eq!(
        sync_panel_target(&state, 1, 1, true, &mut ops).unwrap(),
        PanelSyncStatus::RedrawnAndCommitted
    );
    assert_eq!(ops.resize_calls, 0, "仅比例变化不得触发 ResizeBuffers");
    assert_eq!(ops.matrix_calls, vec![InverseScaleMatrix::IDENTITY]);
    assert_eq!(ops.redraw_calls, 1);
    assert_eq!(state.applied_matrix(), Some(InverseScaleMatrix::IDENTITY));
    assert_eq!(state.committed().unwrap().scale_x, 1.0);
}

#[test]
fn g10_fault_injection_covers_resize_rtv_matrix_wait_timeout_present_and_device_lost() {
    let g1 = geom(800.0, 480.0, 1.25);
    let g2 = geom(960.0, 540.0, 1.25);
    let state = PanelSurfaceState::new(0x7004, g1.physical_size, Some(g1.matrix));
    assert!(state.publish_desired(DesiredPanelConfig {
        window_gen: 1,
        target_gen: 1,
        version: 2,
        geometry: g2,
    }));
    let mut ops = FakeSwapchainOps::new(g1.physical_size, (1648, 1072));

    // 1. ResizeBuffers 瞬时失败：实际尺寸不被污染为期望值，且尽力恢复原缓冲 RTV
    ops.fail_resize = Some(E_FAIL_HR);
    let err = sync_panel_target(&state, 1, 1, true, &mut ops).unwrap_err();
    assert_eq!(err.stage, RecoveryStage::ResizeBuffers);
    assert!(!err.fatal);
    assert_eq!(ops.cached_size, g1.physical_size);
    assert!(
        ops.has_rtv,
        "非致命 ResizeBuffers 失败后应按真实尺寸恢复 RTV"
    );
    assert_eq!(
        state.rebind_epochs(),
        (1, 1),
        "未成功调整缓冲不得推进 buffer_epoch"
    );

    // 2. 下次 ResizeBuffers 成功但 CreateRtv 失败：buffer_epoch 必须已推进，且后续只重试 CreateRtv
    ops.fail_create_rtv = Some(E_FAIL_HR);
    let err = sync_panel_target(&state, 1, 1, true, &mut ops).unwrap_err();
    assert_eq!(err.stage, RecoveryStage::CreateRtv);
    assert_eq!(state.rebind_epochs(), (2, 1));
    assert_eq!(state.rebind_phase(), RebindPhase::Pending);

    // 3. CreateRtv 成功但 SetMatrixTransform 失败：零重复 ResizeBuffers，applied_matrix 保持 None
    ops.fail_set_matrix = Some(E_FAIL_HR);
    let err = sync_panel_target(&state, 1, 1, true, &mut ops).unwrap_err();
    assert_eq!(err.stage, RecoveryStage::SetMatrix);
    assert_eq!(ops.resize_calls, 2);
    assert!(ops.has_rtv);
    assert_eq!(state.applied_matrix(), None);

    // 4. SetMatrixTransform 成功，等 UI 重绑对齐
    assert_eq!(
        sync_panel_target(&state, 1, 1, true, &mut ops).unwrap(),
        PanelSyncStatus::WaitingForRebind
    );
    let ep = state.begin_ui_rebind().unwrap();
    assert!(state.complete_ui_rebind(state.surface_gen(), ep, true));

    // 5. 重画时等待句柄超时：不得伪造已提交快照
    ops.redraw_outcome = CompositeOutcome::WaitTimeout;
    assert_eq!(
        sync_panel_target(&state, 1, 1, true, &mut ops).unwrap(),
        PanelSyncStatus::WaitTimeout
    );
    assert!(state.committed().is_none());

    // 6. Present 非致命失败：不丢 last_frame、重建 RTV，下一次恢复成功呈现并提交
    ops.redraw_outcome = CompositeOutcome::Failed(E_FAIL_HR);
    let err = sync_panel_target(&state, 1, 1, true, &mut ops).unwrap_err();
    assert_eq!(err.stage, RecoveryStage::Present);
    assert!(!err.fatal);
    assert_eq!(ops.recover_rtv_calls, 1);
    assert!(ops.has_last_frame);
    ops.redraw_outcome = CompositeOutcome::Presented;
    assert_eq!(
        sync_panel_target(&state, 1, 1, true, &mut ops).unwrap(),
        PanelSyncStatus::RedrawnAndCommitted
    );
    assert_eq!(state.committed().unwrap().version, 2);

    // 7. DXGI_ERROR_DEVICE_REMOVED / DEVICE_RESET 标为致命并彻底阻断后续 GPU 调用
    assert!(is_fatal_dxgi_hresult(DXGI_ERROR_DEVICE_REMOVED.0));
    assert!(is_fatal_dxgi_hresult(DXGI_ERROR_DEVICE_RESET.0));
    let g3 = geom(1000.0, 640.0, 1.25);
    assert!(state.publish_desired(DesiredPanelConfig {
        window_gen: 1,
        target_gen: 1,
        version: 3,
        geometry: g3,
    }));
    ops.fail_resize = Some(DXGI_ERROR_DEVICE_REMOVED.0);
    let err = sync_panel_target(&state, 1, 1, true, &mut ops).unwrap_err();
    assert_eq!(err.stage, RecoveryStage::DeviceLost);
    assert!(err.fatal);
    let resize_before = ops.resize_calls;
    let err2 = sync_panel_target(&state, 1, 1, true, &mut ops).unwrap_err();
    assert!(err2.fatal);
    assert_eq!(ops.resize_calls, resize_before, "致命故障后不得继续碰 GPU");
}

#[test]
fn unconsumed_hwnd_retarget_displacement_marks_hwnd_released() {
    let g = geom(800.0, 480.0, 1.25);
    let state = PanelSurfaceState::new(0x7005, g.physical_size, Some(g.matrix));
    state.request_retarget(SurfaceTarget::Hwnd {
        hwnd: 0x1234,
        width: 1920,
        height: 1080,
        target_gen: 9,
    });
    assert!(!state.is_hwnd_released(9));
    // 尚未被渲染端消费就被切回 Panel：必须立刻补发 target_gen=9 的释放确认（§5.4.2）
    state.request_retarget(SurfaceTarget::Panel(0x7005));
    assert!(state.is_hwnd_released(9));
    // 清空未消费请求同样补发释放确认
    state.request_retarget(SurfaceTarget::Hwnd {
        hwnd: 0x5678,
        width: 1920,
        height: 1080,
        target_gen: 10,
    });
    assert!(!state.is_hwnd_released(10));
    state.clear_pending_retarget();
    assert!(state.is_hwnd_released(10));
}

#[test]
fn b2_buffer_resize_and_ui_rebind_are_mutually_exclusive_and_b3_renderer_replacement_commits() {
    let g1 = geom(800.0, 480.0, 1.25);
    let state = PanelSurfaceState::new(0x7006, g1.physical_size, Some(g1.matrix));
    // 推进到待重绑态：buffer_epoch=2, bound_epoch=1
    state.record_buffer_resized(g1.physical_size);

    // B2：渲染端占用 resizing 互斥期间，UI begin_ui_rebind 必须返回 None；释放后立即允许重绑并置待唤醒
    assert!(state.try_begin_buffer_resize());
    assert!(!state.try_begin_buffer_resize());
    assert_eq!(state.begin_ui_rebind(), None);
    state.finish_buffer_resize_deferred();
    let ep = state
        .begin_ui_rebind()
        .expect("释放 resizing 后应可开始重绑");
    assert!(
        !state.try_begin_buffer_resize(),
        "InFlight 期间严禁并发 ResizeBuffers"
    );
    assert!(state.complete_ui_rebind(state.surface_gen(), ep, true));

    // B3：旧渲染器 renderer_id=1 以 stream_gen=3 提交后，新渲染器 renderer_id=2 以较低 stream_gen=2 仍可提交
    let snap_r1 = crate::panel::CommittedPanelSnapshot {
        surface_gen: state.surface_gen(),
        window_gen: 2,
        target_gen: 1,
        version: 3,
        renderer_id: 1,
        target_kind: RenderTargetKind::Panel,
        stream_gen: 3,
        physical_size: g1.physical_size,
        scale_x: 1.25,
        scale_y: 1.25,
        video_size: (2560, 1440),
        buffer_epoch: ep,
    };
    assert!(state.record_committed(snap_r1));
    let snap_r2 = crate::panel::CommittedPanelSnapshot {
        renderer_id: 2,
        stream_gen: 2,
        video_size: (1920, 1080),
        ..snap_r1
    };
    assert!(
        state.record_committed(snap_r2),
        "同链新渲染器 renderer_id=2 不得被旧渲染器更高 stream_gen 永久拒收"
    );
    assert_eq!(state.committed().unwrap().renderer_id, 2);
    assert_eq!(state.committed().unwrap().video_size, (1920, 1080));
}
