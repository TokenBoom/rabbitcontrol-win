use super::*;

#[test]
fn notification_byte_maps_to_display_power() {
    assert_eq!(state_from_notification(0), DisplayPower::Off);
    assert_eq!(state_from_notification(1), DisplayPower::On);
    assert_eq!(state_from_notification(2), DisplayPower::Dimmed);
    assert_eq!(state_from_notification(9), DisplayPower::Unknown);
}

#[test]
fn power_request_is_created_and_revoked_without_error() {
    let request = PowerRequest::begin("RabbitControl unit test", true).expect("创建电源请求");
    assert!(request.keeps_display_on());
    drop(request);
    let request = PowerRequest::begin("RabbitControl unit test", false).expect("创建电源请求");
    assert!(!request.keeps_display_on());
}

#[test]
fn display_and_lock_queries_return_promptly() {
    // 不关心具体值（CI 机器上是哪种状态都有可能），只保证查询都不会卡住、不 panic。
    let started = Instant::now();
    let _ = display_is_asleep();
    let _ = screen_is_locked();
    let _ = is_secure_desktop_or_locked_fresh();
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn power_throttling_guard_supports_nested_sessions() {
    let g1 = PowerThrottlingGuard::opt_out();
    let g2 = PowerThrottlingGuard::opt_out();
    assert_eq!(*THROTTLING_OPT_OUT_REFS.lock().expect("锁未被污染"), 2);
    drop(g1);
    assert_eq!(*THROTTLING_OPT_OUT_REFS.lock().expect("锁未被污染"), 1);
    drop(g2);
    assert_eq!(*THROTTLING_OPT_OUT_REFS.lock().expect("锁未被污染"), 0);
}

#[test]
fn secure_desktop_cache_rejects_stale_and_same_us_overwrites_and_expires_at_50ms() {
    let cache = AtomicU64::new(0);
    assert_eq!(read_secure_desktop_cache(&cache, 100_000), None);

    // 首次写入成功，50ms 窗口内可读
    assert!(try_update_secure_desktop_cache(&cache, 100_000, false));
    assert_eq!(read_secure_desktop_cache(&cache, 100_000), Some(false));
    assert_eq!(read_secure_desktop_cache(&cache, 149_999), Some(false));
    // 满 50_000 us 过期
    assert_eq!(read_secure_desktop_cache(&cache, 150_000), None);

    // 同一毫秒内的更新鲜微秒样本（如 _fresh 在 +200us 查到 locked=true）覆盖旧缓存
    assert!(try_update_secure_desktop_cache(&cache, 100_200, true));
    assert_eq!(read_secure_desktop_cache(&cache, 100_500), Some(true));

    // 被抢占的慢线程携更早或相同微秒时间戳试图回写 false：必须被拒绝，不污染缓存
    assert!(!try_update_secure_desktop_cache(&cache, 100_050, false));
    assert!(!try_update_secure_desktop_cache(&cache, 100_200, false));
    assert_eq!(read_secure_desktop_cache(&cache, 100_500), Some(true));

    // 更新的微秒样本成功刷新为解锁态
    assert!(try_update_secure_desktop_cache(&cache, 100_201, false));
    assert_eq!(read_secure_desktop_cache(&cache, 100_500), Some(false));
}

#[test]
fn wts_session_locked_and_cancellable_wake_behave_safely() {
    let _ = is_wts_session_locked();
    let cancel = std::sync::atomic::AtomicBool::new(true);
    match wake_display_if_asleep_cancellable("unit test", Duration::from_secs(1), &cancel) {
        Err(err) => assert!(err.contains("取消")),
        Ok(_) => panic!("pre-cancelled wake must return Err immediately"),
    }
}
