use super::*;

#[test]
fn restart_backoff_uses_fast_retry_then_steady_ladder_and_resets_after_healthy_uptime() {
    let t0 = Instant::now();
    let mut b = RestartBackoff::new(t0);
    assert!(b.can_spawn(t0));

    // 开机 30s 快速窗口内退避固定 500 ms
    b.record_exit_or_failure(t0 + Duration::from_secs(1), Some(Duration::from_secs(1)));
    assert_eq!(
        b.wait_duration(t0 + Duration::from_secs(1)),
        Some(Duration::from_millis(500))
    );

    // 超过 30s 快速窗口后按 1 -> 2 -> 5 -> 15 -> 15 秒阶梯退避
    let t_steady = t0 + Duration::from_secs(35);
    for expected in [1u64, 2, 5, 15, 15] {
        b.record_exit_or_failure(t_steady, Some(Duration::from_secs(2)));
        assert_eq!(
            b.wait_duration(t_steady),
            Some(Duration::from_secs(expected))
        );
    }

    // 存活 >= 30s 退出时清零退避，立即可重启
    b.record_exit_or_failure(t_steady, Some(Duration::from_secs(30)));
    assert!(b.can_spawn(t_steady));
    assert_eq!(b.wait_duration(t_steady), None);

    // 再次短命退出从 1s 重新开始
    b.record_exit_or_failure(t_steady, None);
    assert_eq!(b.wait_duration(t_steady), Some(Duration::from_secs(1)));

    // 登录/连接触发快速窗口立即清空等待
    b.trigger_fast_window(t_steady);
    assert!(b.can_spawn(t_steady));
}

#[test]
fn helper_kernel_object_names_include_session_id() {
    assert_eq!(
        helper_stop_event_name(1),
        r"Global\RabbitControlDesktopHelperStop-s1"
    );
    assert_eq!(
        helper_mutex_name(2),
        r"Global\RabbitControlDesktopHelper-s2"
    );
}
