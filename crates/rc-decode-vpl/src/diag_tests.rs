use super::*;

#[test]
fn summary_format_is_stable() {
    let c = VplCounters {
        packets: 12,
        header_more_data: 1,
        decode_calls: 15,
        more_surface: 2,
        device_busy_retries: 4,
        sync_timeouts: 1,
        copy_ok: 10,
        copy_err: 1,
        params_changed: 3,
    };
    let s = c.summary();
    assert!(s.starts_with("VPL诊断 packets=12"));
    assert_eq!(
        s,
        "VPL诊断 packets=12 header_more_data=1 decode_calls=15 more_surface=2 \
         device_busy_retries=4 sync_timeouts=1 copy_ok=10 copy_err=1 params_changed=3"
    );
}

#[test]
fn tuning_defaults_and_env_overrides() {
    assert_eq!(VplTuning::from_lookup(|_| None), VplTuning::default());
    assert!(VplTuning::default().decoded_order);

    for falsy in ["0", "false", "FALSE", "off", "no", " 0 "] {
        let t =
            VplTuning::from_lookup(|k| (k == "RC_VPL_DECODED_ORDER").then(|| falsy.to_string()));
        assert!(!t.decoded_order, "expected false for {falsy:?}");
    }
    for truthy in ["1", "true", "ON", "yes"] {
        let t =
            VplTuning::from_lookup(|k| (k == "RC_VPL_DECODED_ORDER").then(|| truthy.to_string()));
        assert!(t.decoded_order, "expected true for {truthy:?}");
    }
    let garbage = VplTuning::from_lookup(|_| Some("maybe".into()));
    assert_eq!(garbage, VplTuning::default());
}

#[test]
fn log_due_reexported_matches_sync_contract() {
    assert_eq!(log_due(0), LogDue::No);
    assert_eq!(log_due(1), LogDue::Info);
    assert_eq!(log_due(10), LogDue::Info);
    assert_eq!(log_due(11), LogDue::No);
    assert_eq!(log_due(100), LogDue::Debug);
}
