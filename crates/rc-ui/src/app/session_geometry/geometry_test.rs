//! S2 UI 几何换算外置单元测试：验证 `normalize_pointer_with_geometry` 与 `normalize_panel_pointer` 及渲染器视口比特一致。

use rc_render_win::panel::{
    normalize_panel_pointer, LetterboxViewport, PanelGeometry, PanelSample,
};

use super::normalize_pointer_with_geometry;

#[test]
fn ui_pointer_normalization_matches_renderer_viewport_and_core_bit_for_bit() {
    let cases = [
        (
            (1534.0 / 1.25, 904.0 / 1.25),
            (1.25f32, 1.25f32),
            (1648u32, 1072u32),
        ),
        ((800.0, 480.0), (1.25, 1.25), (1648, 1072)),
        ((1280.0, 720.0), (1.0, 1.0), (1920, 1080)),
        ((983.5, 617.75), (1.5, 1.5), (1648, 1072)),
        ((720.0, 1280.0), (1.75, 1.75), (1080, 1920)),
        ((641.0, 361.0), (2.0, 2.0), (3840, 2160)),
        ((1416.8, 896.8), (1.25, 1.5), (1648, 1072)),
    ];
    for &((lw, lh), (sx, sy), video) in &cases {
        let geom = PanelGeometry::from_sample(PanelSample {
            logical_w: lw,
            logical_h: lh,
            scale_x: sx,
            scale_y: sy,
        })
        .expect("valid panel geometry");
        let vp = LetterboxViewport::compute(geom.physical_size, video);
        for &i in &[0.0f64, 0.1, 0.3, 0.5, 0.7, 1.0] {
            for &j in &[0.0f64, 0.1, 0.3, 0.5, 0.7, 1.0] {
                let dip_x = (f64::from(vp.top_left_x) + f64::from(vp.width) * i)
                    * f64::from(geom.matrix.m11);
                let dip_y = (f64::from(vp.top_left_y) + f64::from(vp.height) * j)
                    * f64::from(geom.matrix.m22);
                let ui_norm =
                    normalize_pointer_with_geometry(dip_x, dip_y, geom, Some(video)).unwrap();
                let render_norm = normalize_panel_pointer(dip_x, dip_y, geom, Some(video)).unwrap();
                assert_eq!(ui_norm, render_norm);
                let err_x = ((f64::from(ui_norm.0) / 65535.0) - i).abs() * f64::from(video.0);
                let err_y = ((f64::from(ui_norm.1) / 65535.0) - j).abs() * f64::from(video.1);
                assert!(err_x <= 1.0 && err_y <= 1.0, "err=({err_x}, {err_y})");
            }
        }
    }
}

#[test]
fn non_finite_pointer_coordinates_return_none() {
    let geom = PanelGeometry::from_sample(PanelSample {
        logical_w: 1280.0,
        logical_h: 720.0,
        scale_x: 1.25,
        scale_y: 1.25,
    })
    .unwrap();
    assert_eq!(
        normalize_pointer_with_geometry(f64::NAN, 100.0, geom, Some((1920, 1080))),
        None
    );
    assert_eq!(
        normalize_pointer_with_geometry(100.0, f64::INFINITY, geom, Some((1920, 1080))),
        None
    );
}

#[test]
fn stage_sync_controller_dedups_committed_geometry_and_drives_rebind_wakeup() {
    use super::sync::{StageSyncAction, StageSyncController};
    use rc_render_win::panel::{
        CommittedPanelSnapshot, PanelSurfaceState, RecoveryStage, RenderTargetKind, SurfaceFailure,
    };

    let geom = PanelGeometry::from_sample(PanelSample {
        logical_w: 1000.0,
        logical_h: 600.0,
        scale_x: 1.25,
        scale_y: 1.25,
    })
    .unwrap();
    let surface = PanelSurfaceState::new(0x6000, geom.physical_size, Some(geom.matrix));
    let mut ctrl = StageSyncController::new();
    ctrl.attach_window(10);
    assert!(
        !ctrl
            .layout_dirty()
            .load(std::sync::atomic::Ordering::Acquire),
        "attach_window 不得预先置脏位，避免吞掉首次 Loaded/SizeChanged 合并通知"
    );
    ctrl.begin_new_session();

    // 会话尚未就绪时只发布期望，不发 StageRect
    assert_eq!(
        ctrl.sync_panel_geometry(Some(geom), Some(&surface), false, false),
        StageSyncAction::None
    );
    assert_eq!(ctrl.desired_version(), 1);
    assert_eq!(surface.desired().unwrap().version, 1);

    // 会话就绪后补发同版本 StageRect，不重复递增版本
    assert_eq!(
        ctrl.sync_panel_geometry(Some(geom), Some(&surface), true, true),
        StageSyncAction::SendStageRect {
            width: 1250,
            height: 750,
        }
    );
    assert_eq!(ctrl.desired_version(), 1);

    // 模拟渲染端真实呈现提交
    assert!(surface.record_committed(CommittedPanelSnapshot {
        surface_gen: surface.surface_gen(),
        window_gen: ctrl.window_gen(),
        target_gen: ctrl.target_gen(),
        version: ctrl.desired_version(),
        renderer_id: 1,
        target_kind: RenderTargetKind::Panel,
        stream_gen: ctrl.stream_gen(),
        physical_size: geom.physical_size,
        scale_x: geom.scale_x,
        scale_y: geom.scale_y,
        video_size: (1648, 1072),
        buffer_epoch: 1,
    }));

    // 已稳定且收到相同布局通知：不新建版本、不重发
    assert_eq!(
        ctrl.sync_panel_geometry(Some(geom), Some(&surface), true, false),
        StageSyncAction::None
    );
    assert_eq!(ctrl.desired_version(), 1);

    // UI 重绑完成后立即唤醒一次渲染
    assert_eq!(
        ctrl.on_ui_rebind_completed(true),
        StageSyncAction::SendStageRect {
            width: 1250,
            height: 750,
        }
    );

    // 最小化暂停、恢复时指示重新采样
    assert_eq!(
        ctrl.poll_tick(true, true, Some(&surface)),
        (StageSyncAction::None, false)
    );
    assert_eq!(
        ctrl.poll_tick(false, true, Some(&surface)),
        (StageSyncAction::None, true)
    );

    // 致命设备故障立即停止发送
    surface.record_failure(SurfaceFailure {
        stage: RecoveryStage::DeviceLost,
        hresult: -1,
        fatal: true,
    });
    assert_eq!(
        ctrl.sync_panel_geometry(Some(geom), Some(&surface), true, true),
        StageSyncAction::None
    );

    // 无图像但后台缓冲与矩阵已就绪：安静等待首帧，绝不触发重试或耗尽提示（#7）
    let fresh_surface = PanelSurfaceState::new(0x6001, geom.physical_size, Some(geom.matrix));
    let mut wait_ctrl = StageSyncController::new();
    wait_ctrl.attach_window(11);
    wait_ctrl.begin_new_session();
    let _ = wait_ctrl.sync_panel_geometry(Some(geom), Some(&fresh_surface), true, false);
    assert_eq!(
        wait_ctrl.poll_tick(false, true, Some(&fresh_surface)),
        (StageSyncAction::None, false)
    );

    // 持续 UI 重绑失败：走有界退避并在耗尽后仅告警一次，杜绝 20 Hz 风暴（#6）
    let mut rebind_ctrl = StageSyncController::new();
    let t0 = std::time::Duration::from_secs(1);
    assert_eq!(
        rebind_ctrl.poll_rebind_attempt(1, 2, true, t0),
        (true, false)
    );
    assert_eq!(
        rebind_ctrl.poll_rebind_attempt(1, 2, true, t0 + std::time::Duration::from_millis(50)),
        (true, false)
    );
    assert_eq!(
        rebind_ctrl.poll_rebind_attempt(1, 2, true, t0 + std::time::Duration::from_millis(150)),
        (true, false)
    );
    assert_eq!(
        rebind_ctrl.poll_rebind_attempt(1, 2, true, t0 + std::time::Duration::from_millis(350)),
        (true, false)
    );
    assert_eq!(
        rebind_ctrl.poll_rebind_attempt(1, 2, true, t0 + std::time::Duration::from_millis(750)),
        (true, false)
    );
    assert_eq!(
        rebind_ctrl.poll_rebind_attempt(1, 2, true, t0 + std::time::Duration::from_millis(1150)),
        (false, true)
    );
    assert_eq!(
        rebind_ctrl.poll_rebind_attempt(1, 2, true, t0 + std::time::Duration::from_millis(2000)),
        (false, false)
    );
    assert!(rebind_ctrl.should_log_rebind_failure(1, 2));
    assert!(!rebind_ctrl.should_log_rebind_failure(1, 2));
}
