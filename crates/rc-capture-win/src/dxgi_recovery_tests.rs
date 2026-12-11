use super::*;

#[test]
fn recovery_backoff_escalates_then_hands_over_and_resets_on_frame() {
    let mut b = RecoveryBackoff::new();
    // 正常首次重建无需等待
    assert_eq!(b.on_rebuild_enter(), RecoveryAction::Immediate);

    // 连续 0 帧失败：前 2 次短睡退避（25ms / 50ms），第 3 次交由 HostPipeline 500ms 退避
    b.mark_zero_frame_loss();
    assert_eq!(
        b.on_rebuild_enter(),
        RecoveryAction::SleepThenRetry(Duration::from_millis(25))
    );
    b.mark_zero_frame_loss();
    assert_eq!(
        b.on_rebuild_enter(),
        RecoveryAction::SleepThenRetry(Duration::from_millis(50))
    );
    b.mark_zero_frame_loss();
    assert_eq!(b.on_rebuild_enter(), RecoveryAction::HandoverToPipeline);

    // 成功交付 1 帧后清零退避
    b.record_frame_delivered();
    assert_eq!(b.on_rebuild_enter(), RecoveryAction::Immediate);
    b.mark_zero_frame_loss();
    assert_eq!(
        b.on_rebuild_enter(),
        RecoveryAction::SleepThenRetry(Duration::from_millis(25))
    );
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
