use super::*;

#[test]
fn should_reprobe_for_refresh_respects_positive_5s_and_negative_1s_bounds() {
    assert!(should_reprobe_for_refresh(None));

    // Ready 态 5 秒内复用正缓存，避免无谓 SetupAPI / 管道开销。
    assert!(!should_reprobe_for_refresh(Some((
        Duration::from_millis(0),
        STATUS_CACHE_TTL,
        true
    ))));
    assert!(!should_reprobe_for_refresh(Some((
        Duration::from_millis(4_999),
        STATUS_CACHE_TTL,
        true
    ))));
    assert!(should_reprobe_for_refresh(Some((
        Duration::from_secs(5),
        STATUS_CACHE_TTL,
        true
    ))));

    // 非 Ready 常规缓存（5s TTL）与守护瞬态/拒绝短缓存（1s TTL）均遵守 1 秒最小防风暴间隔。
    for ttl in [STATUS_CACHE_TTL, NEGATIVE_REFRESH_MIN_INTERVAL] {
        assert!(!should_reprobe_for_refresh(Some((
            Duration::from_millis(0),
            ttl,
            false
        ))));
        assert!(!should_reprobe_for_refresh(Some((
            Duration::from_millis(999),
            ttl,
            false
        ))));
        assert!(should_reprobe_for_refresh(Some((
            Duration::from_secs(1),
            ttl,
            false
        ))));
    }
}

#[test]
fn resolve_daemon_probe_outcome_caches_errors_for_1s_and_annotates_legacy_permission_denied() {
    let local_perm_denied = || VddStatusSnapshot {
        state: VddDriverState::PermissionDenied,
        backend: "parsec-vdd".to_string(),
        driver_version: None,
        via_daemon: false,
        driver_installed: true,
        active_count: 0,
        detail: Some("当前权限不足".to_string()),
    };

    // 守护瞬态/鉴权错误必须分配 1 秒短 TTL 防风暴，且不触发本地探测。
    let (err_snap, err_ttl) = resolve_daemon_probe_outcome(
        DaemonProbeResult::Error("拒绝：异目录".to_string()),
        0,
        || panic!("DaemonProbeResult::Error 不得回退本地探测"),
    );
    assert_eq!(err_snap.state, VddDriverState::Unavailable);
    assert_eq!(err_ttl, NEGATIVE_REFRESH_MIN_INTERVAL);
    assert!(err_snap.via_daemon);

    // 旧版守护回退且本地 PermissionDenied 时，明确提示升级或重启后台服务。
    let (legacy_snap, legacy_ttl) =
        resolve_daemon_probe_outcome(DaemonProbeResult::LegacyUnsupported, 0, local_perm_denied);
    assert_eq!(legacy_snap.state, VddDriverState::PermissionDenied);
    assert_eq!(legacy_ttl, STATUS_CACHE_TTL);
    assert!(legacy_snap
        .detail
        .as_deref()
        .is_some_and(|d| d.contains("升级或重启后台服务")));

    // 守护未运行回退本地时保持原始便携提示不变。
    let (not_running_snap, nr_ttl) =
        resolve_daemon_probe_outcome(DaemonProbeResult::NotRunning, 0, local_perm_denied);
    assert_eq!(not_running_snap.detail.as_deref(), Some("当前权限不足"));
    assert_eq!(nr_ttl, STATUS_CACHE_TTL);
}

#[test]
fn should_store_probe_result_blocks_stale_gen_and_out_of_order_slow_probe() {
    assert!(should_store_probe_result(5, 5, 10, None));
    assert!(should_store_probe_result(5, 5, 11, Some(10)));
    // 慢旧探测（seq=9）绝不能覆盖快新探测（seq=10）。
    assert!(!should_store_probe_result(5, 5, 9, Some(10)));
    assert!(!should_store_probe_result(5, 5, 10, Some(10)));
    // 发生 invalidate_status_cache()（gen 递进）后绝不回填。
    assert!(!should_store_probe_result(6, 5, 99, None));
}
