use super::*;

#[test]
fn schedule_covers_8_attempts_totaling_25_seconds() {
    let total_ms: u64 = SESSION_SWITCHING_DELAYS_MS.iter().sum();
    assert_eq!(SESSION_SWITCHING_DELAYS_MS.len(), 8);
    assert_eq!(total_ms, 25_000);

    let mut sw = SessionSwitchReconnect::begin(
        "123456789".to_string(),
        "远端正在切换桌面".to_string(),
        false,
        false,
    );
    let mut sum_ticks = 0u64;
    for expected in 1..=8 {
        let (attempt, total, ticks) = sw.schedule_next().expect("attempt within 8");
        assert_eq!(attempt, expected);
        assert_eq!(total, 8);
        sum_ticks += ticks;
    }
    assert_eq!(sum_ticks * UI_TICK_MS, 25_000);
    assert!(sw.schedule_next().is_none(), "9th attempt must stop");
}

#[test]
fn transient_launch_error_distinguishes_handoff_from_terminal_failures() {
    // 桌面交接期常见瞬态错误（含 TCP 拒绝连接与中继 pair_rejected）：必须允许继续重试
    assert!(SessionSwitchReconnect::is_transient_launch_error(
        "目标设备离线"
    ));
    assert!(SessionSwitchReconnect::is_transient_launch_error(
        "连接超时，请稍后重试"
    ));
    assert!(SessionSwitchReconnect::is_transient_launch_error(
        "target offline or unreachable"
    ));
    assert!(SessionSwitchReconnect::is_transient_launch_error(
        "目标计算机积极拒绝连接（WSAECONNREFUSED）"
    ));
    assert!(SessionSwitchReconnect::is_transient_launch_error(
        "relay pair_rejected"
    ));
    assert!(SessionSwitchReconnect::is_transient_launch_error(
        "向后台代理发起连接请求失败：读取超时"
    ));

    // 明确终态错误：不得盲目重试
    assert!(!SessionSwitchReconnect::is_transient_launch_error(
        "已取消连接"
    ));
    assert!(!SessionSwitchReconnect::is_transient_launch_error(
        "访问密码错误"
    ));
    assert!(!SessionSwitchReconnect::is_transient_launch_error(
        "密码不正确"
    ));
    assert!(!SessionSwitchReconnect::is_transient_launch_error(
        "机主拒绝了本次远程连接"
    ));
    assert!(!SessionSwitchReconnect::is_transient_launch_error(
        "审批拒绝"
    ));
    assert!(!SessionSwitchReconnect::is_transient_launch_error(
        "认证失败"
    ));
    assert!(!SessionSwitchReconnect::is_transient_launch_error(
        "对方已拒绝本次连接"
    ));
    assert!(!SessionSwitchReconnect::is_transient_launch_error(
        "目标设备正在被其他设备控制"
    ));
    assert!(!SessionSwitchReconnect::is_transient_launch_error(
        "登录已失效，请重新登录"
    ));
}

#[test]
fn non_retryable_end_blocks_preempted_and_busy() {
    assert!(SessionSwitchReconnect::is_non_retryable_session_end(
        true,
        false,
        "连接断开"
    ));
    assert!(SessionSwitchReconnect::is_non_retryable_session_end(
        false,
        true,
        "连接断开"
    ));
    assert!(!SessionSwitchReconnect::is_non_retryable_session_end(
        false,
        false,
        "对端正在切换桌面"
    ));
}

#[test]
fn auto_reconnect_backoff_covers_8_attempts_totaling_49_seconds() {
    let total_secs: u64 = AUTO_RECONNECT_BACKOFFS_SECS.iter().sum();
    assert_eq!(AUTO_RECONNECT_BACKOFFS_SECS.len(), 8);
    assert_eq!(total_secs, 49);

    let mut sum_secs = 0u64;
    let mut sum_ticks = 0u64;
    for done in 0..8u32 {
        let (attempt, total, secs, ticks) =
            next_auto_reconnect_step(done).expect("attempt within 8");
        assert_eq!(attempt, done + 1);
        assert_eq!(total, 8);
        assert_eq!(ticks * UI_TICK_MS, secs * 1_000);
        sum_secs += secs;
        sum_ticks += ticks;
    }
    assert_eq!(sum_secs, 49);
    assert_eq!(sum_ticks * UI_TICK_MS, 49_000);
    assert!(next_auto_reconnect_step(8).is_none());
}
