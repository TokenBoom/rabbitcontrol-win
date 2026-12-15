use super::*;

#[test]
fn recovery_backoff_escalates_then_hands_over_and_resets_on_frame() {
    let mut b = RecoveryBackoff::new();
    let t0 = Instant::now();
    // 正常首次重建无需等待
    assert!(!b.has_zero_frame_failure());
    assert_eq!(b.on_rebuild_enter(t0), RecoveryAction::Immediate);

    // 连续 0 帧失败：前 2 次短睡退避（25ms / 50ms），第 3 次交由 HostPipeline 500ms 退避
    b.mark_loss(t0 + Duration::from_millis(10), true, 0);
    assert!(b.has_zero_frame_failure());
    assert_eq!(
        b.on_rebuild_enter(t0 + Duration::from_millis(10)),
        RecoveryAction::SleepThenRetry(Duration::from_millis(25))
    );
    assert!(!b.has_zero_frame_failure());
    b.mark_loss(t0 + Duration::from_millis(40), true, 0);
    assert!(b.has_zero_frame_failure());
    assert_eq!(
        b.on_rebuild_enter(t0 + Duration::from_millis(40)),
        RecoveryAction::SleepThenRetry(Duration::from_millis(50))
    );
    assert!(!b.has_zero_frame_failure());
    b.mark_loss(t0 + Duration::from_millis(100), true, 0);
    assert_eq!(
        b.on_rebuild_enter(t0 + Duration::from_millis(100)),
        RecoveryAction::HandoverToPipeline
    );
    assert!(!b.has_zero_frame_failure());

    // 稳定交付 >= 3 帧后清零退避与待处理不稳定标记
    b.mark_loss(t0 + Duration::from_millis(110), true, 0);
    assert!(b.has_zero_frame_failure());
    b.record_frame_delivered(t0 + Duration::from_millis(150), STABLE_FRAMES_TO_RESET);
    assert!(!b.has_zero_frame_failure());
    assert_eq!(
        b.on_rebuild_enter(t0 + Duration::from_millis(200)),
        RecoveryAction::Immediate
    );
    b.mark_loss(t0 + Duration::from_millis(210), true, 0);
    assert_eq!(
        b.on_rebuild_enter(t0 + Duration::from_millis(210)),
        RecoveryAction::SleepThenRetry(Duration::from_millis(25))
    );
}

#[test]
fn recovery_backoff_curbs_one_frame_flapping_and_preserves_log_fold() {
    let mut b = RecoveryBackoff::new();
    let t0 = Instant::now();

    // 模拟静默自愈后出现「每出 1 帧就 ACCESS_LOST」病态抖动（< 1s）
    b.record_rebuild_started(t0);
    assert_eq!(b.should_log("direct_access_lost", t0), Some(0));
    assert_eq!(
        b.should_log_recovery_first_frame(t0 + Duration::from_millis(20)),
        Some(0)
    );

    // 仅出 1 帧（< 3 帧且 < 1s）：不得清零退避，也不得重置日志折叠窗口
    b.record_frame_delivered(t0 + Duration::from_millis(20), 1);
    b.mark_loss(t0 + Duration::from_millis(30), false, 1);
    assert!(b.has_zero_frame_failure());
    assert_eq!(
        b.should_log("direct_access_lost", t0 + Duration::from_millis(30)),
        None
    );
    assert_eq!(
        b.on_rebuild_enter(t0 + Duration::from_millis(30)),
        RecoveryAction::SleepThenRetry(Duration::from_millis(25))
    );

    // 第 2 次 1 帧抖动 -> 50ms，且恢复首帧日志仍在 5s 窗内被折叠
    b.record_frame_delivered(t0 + Duration::from_millis(70), 1);
    assert_eq!(
        b.should_log_recovery_first_frame(t0 + Duration::from_millis(70)),
        None
    );
    b.mark_loss(t0 + Duration::from_millis(80), false, 1);
    assert_eq!(
        b.on_rebuild_enter(t0 + Duration::from_millis(80)),
        RecoveryAction::SleepThenRetry(Duration::from_millis(50))
    );

    // 第 3 次 1 帧抖动 -> 强制 HandoverToPipeline（500ms 可取消退避，彻底阻断重建与 IDR 风暴）
    b.record_frame_delivered(t0 + Duration::from_millis(140), 1);
    b.mark_loss(t0 + Duration::from_millis(150), false, 1);
    assert_eq!(
        b.on_rebuild_enter(t0 + Duration::from_millis(150)),
        RecoveryAction::HandoverToPipeline
    );

    // 静止桌面场景：重建后只出 1 帧，但稳定存活满 5 秒后才偶发失效 -> 应视为正常恢复（Immediate）
    let t_static = t0 + Duration::from_secs(6);
    b.mark_loss(t_static, false, 1);
    assert!(!b.has_zero_frame_failure());
    assert_eq!(b.on_rebuild_enter(t_static), RecoveryAction::Immediate);
    // 超过 5 秒后恢复首帧日志放行并汇报此前折叠次数
    assert_eq!(b.should_log_recovery_first_frame(t_static), Some(1));
}

#[test]
fn recovery_backoff_folds_identical_logs_within_window() {
    let mut b = RecoveryBackoff::new();
    let t0 = Instant::now();
    assert_eq!(b.should_log("access_lost", t0), Some(0));
    assert_eq!(
        b.should_log("access_lost", t0 + Duration::from_secs(1)),
        None
    );
    assert_eq!(
        b.should_log("access_lost", t0 + Duration::from_secs(2)),
        None
    );
    // 超过 5 秒折叠窗后放行并汇报此前折叠次数
    assert_eq!(
        b.should_log("access_lost", t0 + Duration::from_secs(6)),
        Some(2)
    );
    // 换了新错误键立即放行
    assert_eq!(
        b.should_log("helper_down", t0 + Duration::from_secs(6)),
        Some(0)
    );
}

#[test]
fn helper_return_debounce_requires_300ms_continuous_default_desktop() {
    let mut d = HelperReturnDebounce::new();
    let t0 = Instant::now();

    assert!(!d.observe(false, true, t0));
    assert!(!d.observe(true, false, t0 + Duration::from_millis(10)));
    assert!(!d.observe(true, false, t0 + Duration::from_millis(250)));
    // 中途闪回锁屏/UAC 必须重置计时器
    assert!(!d.observe(false, true, t0 + Duration::from_millis(260)));
    assert!(!d.observe(true, false, t0 + Duration::from_millis(300)));
    assert!(!d.observe(true, false, t0 + Duration::from_millis(550)));
    // 连续稳定满 300 ms 才允许切回 Direct
    assert!(d.observe(true, false, t0 + Duration::from_millis(600)));
}

#[test]
fn silent_heal_gate_enforces_preconditions_cooldown_and_log_folding() {
    let mut gate = SilentHealGate::new();
    let t0 = Instant::now();
    let normal = SilentHealPreconditions {
        awaiting_first_frame: false,
        display_asleep: false,
        prelogin_mode: false,
        locked_or_secure: false,
        desktop_not_default: false,
    };

    // 任一异常前置条件都必须拒绝静默自愈（且不消耗冷却）
    assert!(!gate.try_acquire(
        SilentHealPreconditions {
            awaiting_first_frame: true,
            ..normal
        },
        t0,
    ));
    assert!(!gate.try_acquire(
        SilentHealPreconditions {
            display_asleep: true,
            ..normal
        },
        t0,
    ));
    assert!(!gate.try_acquire(
        SilentHealPreconditions {
            prelogin_mode: true,
            ..normal
        },
        t0,
    ));
    assert!(!gate.try_acquire(
        SilentHealPreconditions {
            locked_or_secure: true,
            ..normal
        },
        t0,
    ));
    assert!(!gate.try_acquire(
        SilentHealPreconditions {
            desktop_not_default: true,
            ..normal
        },
        t0,
    ));

    // 正常桌面首次放行
    assert!(gate.try_acquire(normal, t0));
    // 2 秒冷却期内拒绝（防高频抖动风暴）
    assert!(!gate.try_acquire(normal, t0 + Duration::from_millis(1999)));
    // 满 2 秒后重新放行
    assert!(gate.try_acquire(normal, t0 + SILENT_HEAL_COOLDOWN));

    // 独立 5 秒日志折叠窗口
    assert_eq!(gate.should_log(t0), Some(0));
    assert_eq!(gate.should_log(t0 + Duration::from_secs(2)), None);
    assert_eq!(gate.should_log(t0 + Duration::from_secs(4)), None);
    assert_eq!(gate.should_log(t0 + Duration::from_secs(5)), Some(2));
}
