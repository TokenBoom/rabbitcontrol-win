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
