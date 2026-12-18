use super::*;

#[test]
fn sas_rate_limiter_enforces_two_second_cooldown() {
    let slot = AtomicU64::new(0);
    // 首次调用即便是 0us 也必须放行
    assert!(try_acquire_sas_slot(&slot, 0, SAS_MIN_INTERVAL_US));
    assert!(!try_acquire_sas_slot(&slot, 500_000, SAS_MIN_INTERVAL_US));
    assert!(!try_acquire_sas_slot(
        &slot,
        SAS_MIN_INTERVAL_US - 1,
        SAS_MIN_INTERVAL_US
    ));
    assert!(try_acquire_sas_slot(
        &slot,
        SAS_MIN_INTERVAL_US,
        SAS_MIN_INTERVAL_US
    ));
    assert!(!try_acquire_sas_slot(
        &slot,
        SAS_MIN_INTERVAL_US + 1_000_000,
        SAS_MIN_INTERVAL_US
    ));
    assert!(try_acquire_sas_slot(
        &slot,
        SAS_MIN_INTERVAL_US * 2,
        SAS_MIN_INTERVAL_US
    ));
}

#[test]
fn resolve_cad_required_honors_policy_precedence_and_server_default() {
    // 组策略优先于 Winlogon 与系统默认值
    assert!(resolve_cad_required(Some(0), Some(1), false));
    assert!(!resolve_cad_required(Some(1), Some(0), true));
    // 组策略缺失时回退 Winlogon
    assert!(resolve_cad_required(None, Some(0), false));
    assert!(!resolve_cad_required(None, Some(1), true));
    // 两者均缺失时工作站默认不需要、Server/DC 默认需要
    assert!(!resolve_cad_required(None, None, false));
    assert!(resolve_cad_required(None, None, true));
}
