use super::*;

#[test]
fn preset_ids_align_with_macos_and_fallback_safely() {
    let black = preset_spec("black", "preset-1");
    assert_eq!(black.start_rgb, (0, 0, 0));
    assert_eq!(black.end_rgb, (0, 0, 0));
    assert!(black.title.is_empty());

    for (id, expect_prefix) in [
        ("preset-1", "守护深蓝"),
        ("preset-2", "深邃星空"),
        ("preset-3", "静谧森绿"),
        ("preset-4", "极光紫夜"),
        ("preset-5", "极简石墨"),
        ("preset-6", "纯黑防窥"),
    ] {
        let spec = preset_spec("privacy", id);
        assert_eq!(spec.id, id);
        assert!(
            spec.title.starts_with(expect_prefix),
            "{id} -> {}",
            spec.title
        );
    }

    // 旧版废弃名或非法值统一回退 preset-1，避免静默失效。
    let fallback = preset_spec("privacy", "default_dark");
    assert_eq!(fallback.id, "preset-1");
    assert_eq!(normalize_privacy_preset("custom"), "custom");
    assert_eq!(normalize_privacy_preset("guard"), "preset-1");
}

#[test]
fn os_version_gate_requires_win10_2004_or_newer() {
    assert!(!os_supports_exclude_from_capture(None));
    assert!(!os_supports_exclude_from_capture(Some((10, 18363))));
    assert!(!os_supports_exclude_from_capture(Some((10, 19040))));
    assert!(os_supports_exclude_from_capture(Some((10, 19041))));
    assert!(os_supports_exclude_from_capture(Some((10, 26300))));
    assert!(os_supports_exclude_from_capture(Some((11, 22000))));
}

#[test]
fn contain_rect_preserves_aspect_ratio_and_centers() {
    // 16:9 图片放入 16:9 屏幕：完全铺满
    assert_eq!(
        compute_contain_rect(1920, 1080, 1280, 720),
        Some((0, 0, 1920, 1080))
    );
    // 正方形图片放入 1920x1080：高占满 1080，水平居中留边 420
    assert_eq!(
        compute_contain_rect(1920, 1080, 500, 500),
        Some((420, 0, 1080, 1080))
    );
    // 超宽图放入竖屏 1080x1920：宽占满 1080，垂直居中
    assert_eq!(
        compute_contain_rect(1080, 1920, 1600, 800),
        Some((0, 690, 1080, 540))
    );
    assert_eq!(compute_contain_rect(0, 1080, 100, 100), None);
    assert_eq!(compute_contain_rect(1920, 1080, 0, 100), None);
}

#[test]
fn gradient_tile_endpoints_match_spec() {
    let tile = build_gradient_tile_bgra(8, (0x12, 0x24, 0x47), (0x1D, 0x3C, 0x78));
    assert_eq!(tile.len(), 8 * 8 * 4);
    // 左上角 (0, 0) = BGRA(0x47, 0x24, 0x12, 0xFF)
    assert_eq!(&tile[0..4], &[0x47, 0x24, 0x12, 0xFF]);
    // 右下角 (7, 7) = BGRA(0x78, 0x3C, 0x1D, 0xFF)
    let last = (8 * 8 - 1) * 4;
    assert_eq!(&tile[last..last + 4], &[0x78, 0x3C, 0x1D, 0xFF]);
}

#[test]
fn entry_action_checks_os_before_prelogin_and_allows_prelogin_no_window() {
    use crate::privacy_curtain_state::{decide_entry_action, CurtainEntryAction};

    assert_eq!(
        decide_entry_action("off", None, true),
        CurtainEntryAction::ClearAndOk
    );
    assert_eq!(
        decide_entry_action("   ", Some((10, 18363)), false),
        CurtainEntryAction::ClearAndOk
    );
    // 旧版系统即使处于 --prelogin 也必须 fail-closed 报不支持
    assert_eq!(
        decide_entry_action("privacy", Some((10, 19040)), true),
        CurtainEntryAction::UnsupportedOs
    );
    assert_eq!(
        decide_entry_action("black", None, true),
        CurtainEntryAction::UnsupportedOs
    );
    // Win10 2004+ 处于 --prelogin 时零窗口直通 Ok
    assert_eq!(
        decide_entry_action("privacy", Some((10, 19041)), true),
        CurtainEntryAction::PreloginNoWindowOk
    );
    assert_eq!(
        decide_entry_action("black", Some((10, 26300)), true),
        CurtainEntryAction::PreloginNoWindowOk
    );
    // 正常用户态会话派发至 UI 线程
    assert_eq!(
        decide_entry_action("privacy", Some((10, 26300)), false),
        CurtainEntryAction::DispatchToUiThread
    );
}

#[test]
fn rects_match_existing_never_short_circuits_empty_lists() {
    assert!(!rects_match_existing(&[], &[]));
    assert!(!all_windows_exclude_from_capture(&[]));
}

#[test]
fn exclude_from_capture_affinity_requires_exact_match() {
    use crate::privacy_curtain_state::is_exact_exclude_from_capture_affinity;

    let exclude = WDA_EXCLUDEFROMCAPTURE.0;
    assert!(is_exact_exclude_from_capture_affinity(exclude, exclude));
    // WDA_MONITOR = 0x1 绝不能被误判为 WDA_EXCLUDEFROMCAPTURE (0x11)
    assert!(!is_exact_exclude_from_capture_affinity(0x1, exclude));
    assert!(!is_exact_exclude_from_capture_affinity(0x0, exclude));
    assert!(!is_exact_exclude_from_capture_affinity(0x13, exclude));
    assert!(!is_exact_exclude_from_capture_affinity(0x0, 0x0));
}

#[test]
fn explicit_apply_defers_when_locked_or_no_monitors_and_fails_closed_when_unlocked_win32_error() {
    use crate::privacy_curtain_state::{
        should_defer_before_create, ApplyError, CurtainArmState, ExplicitApplyFailureAction,
    };

    assert!(should_defer_before_create(true, true));
    assert!(!should_defer_before_create(true, false));
    assert!(!should_defer_before_create(false, true));

    // 锁屏态 Win32 瞬态失败 -> Deferred Ok
    let mut arm = CurtainArmState::default();
    assert_eq!(
        arm.on_explicit_apply_failure(ApplyError::Win32("dwm busy".into()), true),
        ExplicitApplyFailureAction::DeferOk
    );
    assert!(arm.deferred_pending);

    // 已解锁但无物理显示器（如 DP 休眠或纯虚拟屏无头主机）-> Deferred Ok
    let mut arm2 = CurtainArmState::default();
    assert_eq!(
        arm2.on_explicit_apply_failure(ApplyError::NoPhysicalMonitors, false),
        ExplicitApplyFailureAction::DeferOk
    );
    assert!(arm2.deferred_pending);

    // 已解锁态真实 Win32 失败 -> 严格 FailClosed
    let mut arm3 = CurtainArmState::default();
    assert_eq!(
        arm3.on_explicit_apply_failure(ApplyError::Win32("affinity denied".into()), false),
        ExplicitApplyFailureAction::FailClosed("affinity denied".into())
    );
    assert!(!arm3.deferred_pending);
}

#[test]
fn deferred_timer_and_wts_fallback_transitions_stay_zero_hz_in_steady_state() {
    use crate::privacy_curtain_state::{CurtainArmState, CurtainTimerAction};

    let mut arm = CurtainArmState::default();
    // 锁屏态建窗成功但 WTS 注册失败 -> 置 needs_unlock_reinforce 并保活定时兜底
    assert!(arm.on_apply_success(true, false));
    assert!(arm.needs_unlock_reinforce);
    assert!(!arm.deferred_pending);
    assert_eq!(
        arm.on_deferred_timer_tick(true, true, true),
        CurtainTimerAction::WaitLocked
    );
    // 解锁后触发一次置顶重绘
    assert_eq!(
        arm.on_deferred_timer_tick(true, true, false),
        CurtainTimerAction::ReinforceUnlocked
    );
    // 重绘完成后停表归 0 Hz
    assert!(!arm.on_apply_success(false, false));
    assert_eq!(
        arm.on_deferred_timer_tick(true, true, false),
        CurtainTimerAction::StopTimer
    );

    // 锁屏态建窗成功且 WTS 已注册 -> 立即停表归 0 Hz
    let mut arm_wts = CurtainArmState::default();
    assert!(!arm_wts.on_apply_success(true, true));
    assert!(!arm_wts.needs_unlock_reinforce);
    assert_eq!(
        arm_wts.on_deferred_timer_tick(true, true, true),
        CurtainTimerAction::StopTimer
    );

    // visual 为空时无论如何停表
    let mut arm_empty = CurtainArmState::default();
    arm_empty.on_explicit_apply_deferred_asleep();
    assert_eq!(
        arm_empty.on_deferred_timer_tick(false, false, false),
        CurtainTimerAction::StopTimer
    );
}

#[test]
fn background_recovery_bounds_no_monitor_and_win32_retries_and_never_drops_visual_while_locked() {
    use crate::privacy_curtain_state::{
        ApplyError, BackgroundRecoveryFailureAction, BackgroundRecoverySource, CurtainArmState,
        MAX_UNLOCK_NO_MONITOR_TICKS, MAX_UNLOCK_WIN32_RETRY_TICKS,
    };

    // 1. 仍在锁屏态（如 WTS_CONSOLE_CONNECT 早于解锁到达）：绝不消耗重试次数、绝不清 visual
    let mut arm = CurtainArmState::default();
    for _ in 0..50 {
        assert_eq!(
            arm.on_background_recovery_failure(
                &ApplyError::Win32("locked".into()),
                true,
                BackgroundRecoverySource::UnlockEvent,
            ),
            BackgroundRecoveryFailureAction::DeferKeepTimer
        );
    }
    assert_eq!(arm.unlock_win32_retry_ticks, 0);
    assert!(arm.deferred_pending);

    // 2. 已解锁遇 Win32 瞬态错误：UnlockEvent 开新窗口，随后定时重试 8 次（2s）耗尽后 fail-closed
    assert_eq!(
        arm.on_background_recovery_failure(
            &ApplyError::Win32("dwm switching".into()),
            false,
            BackgroundRecoverySource::UnlockEvent,
        ),
        BackgroundRecoveryFailureAction::DeferKeepTimer
    );
    for tick in 1..MAX_UNLOCK_WIN32_RETRY_TICKS {
        assert_eq!(
            arm.on_background_recovery_failure(
                &ApplyError::Win32("dwm switching".into()),
                false,
                BackgroundRecoverySource::DeferredTimer,
            ),
            BackgroundRecoveryFailureAction::DeferKeepTimer,
            "tick {tick} should still retry"
        );
    }
    assert_eq!(
        arm.on_background_recovery_failure(
            &ApplyError::Win32("dwm switching".into()),
            false,
            BackgroundRecoverySource::DeferredTimer,
        ),
        BackgroundRecoveryFailureAction::FailClosedClearVisual
    );
    assert!(!arm.deferred_pending);

    // 3. 已解锁无物理屏：重试 20 次（5s）后停表回归 0 Hz，但保留 visual 交由 WM_DISPLAYCHANGE
    let mut arm_headless = CurtainArmState::default();
    arm_headless.on_explicit_apply_failure(ApplyError::NoPhysicalMonitors, false);
    for tick in 1..MAX_UNLOCK_NO_MONITOR_TICKS {
        assert_eq!(
            arm_headless.on_background_recovery_failure(
                &ApplyError::NoPhysicalMonitors,
                false,
                BackgroundRecoverySource::DeferredTimer,
            ),
            BackgroundRecoveryFailureAction::DeferKeepTimer,
            "no-monitor tick {tick} should still retry"
        );
    }
    assert_eq!(
        arm_headless.on_background_recovery_failure(
            &ApplyError::NoPhysicalMonitors,
            false,
            BackgroundRecoverySource::DeferredTimer,
        ),
        BackgroundRecoveryFailureAction::StopTimerKeepVisual
    );

    // 4. 5s 停表保 visual 后，物理屏热插拔触发 DisplayChange：
    //    4a) 若热插拔过早仍无物理屏，重置计数重开 5s 重试窗口；
    assert_eq!(
        arm_headless.on_background_recovery_failure(
            &ApplyError::NoPhysicalMonitors,
            false,
            BackgroundRecoverySource::DisplayChange,
        ),
        BackgroundRecoveryFailureAction::DeferKeepTimer
    );
    assert_eq!(arm_headless.unlock_no_monitor_ticks, 0);
    //    4b) 物理屏就绪后建窗成功 -> 清 deferred_pending 并停表归 0 Hz
    assert!(!arm_headless.on_apply_success(false, true));
    assert!(!arm_headless.deferred_pending);

    // 5. DisplayChange 连续遇已解锁 Win32 错误亦受 8 拍上限约束，绝不无限循环
    let mut arm_disp = CurtainArmState::default();
    for tick in 1..MAX_UNLOCK_WIN32_RETRY_TICKS {
        assert_eq!(
            arm_disp.on_background_recovery_failure(
                &ApplyError::Win32("dwm error".into()),
                false,
                BackgroundRecoverySource::DisplayChange,
            ),
            BackgroundRecoveryFailureAction::DeferKeepTimer,
            "display-change win32 tick {tick} should still retry"
        );
    }
    assert_eq!(
        arm_disp.on_background_recovery_failure(
            &ApplyError::Win32("dwm error".into()),
            false,
            BackgroundRecoverySource::DisplayChange,
        ),
        BackgroundRecoveryFailureAction::FailClosedClearVisual
    );

    // 6. on_session_unlock_event() 清零两类重试计数，为新一轮解锁恢复提供完整预算
    let mut arm_reset = CurtainArmState {
        deferred_pending: true,
        needs_unlock_reinforce: false,
        unlock_no_monitor_ticks: 15,
        unlock_win32_retry_ticks: 5,
    };
    arm_reset.on_session_unlock_event();
    assert_eq!(arm_reset.unlock_no_monitor_ticks, 0);
    assert_eq!(arm_reset.unlock_win32_retry_ticks, 0);
    assert!(arm_reset.deferred_pending);
}
