use crate::abi_dec::{AMF_VIDEO_DECODER_MODE_LOW_LATENCY, AMF_VIDEO_DECODER_MODE_REGULAR};

use super::*;

#[test]
fn summary_format_is_stable() {
    let c = AmfCounters {
        packets: 12,
        submit_calls: 15,
        input_full_retries: 2,
        query_repeats: 7,
        sync_timeouts: 1,
        res_changes: 3,
        copy_ok: 10,
        copy_err: 1,
    };
    let s = c.summary();
    assert!(s.starts_with("AMF诊断 packets=12"));
    assert_eq!(
        s,
        "AMF诊断 packets=12 submit_calls=15 input_full_retries=2 query_repeats=7 \
         sync_timeouts=1 res_changes=3 copy_ok=10 copy_err=1"
    );
}

#[test]
fn tuning_defaults_and_env_overrides() {
    assert_eq!(AmfTuning::from_lookup(|_| None), AmfTuning::default());
    assert!(AmfTuning::default().low_latency);
    assert_eq!(
        AmfTuning::default().reorder_mode(),
        AMF_VIDEO_DECODER_MODE_LOW_LATENCY
    );

    for falsy in ["0", "false", "FALSE", "off", "no", " 0 "] {
        let t = AmfTuning::from_lookup(|k| (k == "RC_AMF_LOW_LATENCY").then(|| falsy.to_string()));
        assert!(!t.low_latency, "expected false for {falsy:?}");
        assert_eq!(t.reorder_mode(), AMF_VIDEO_DECODER_MODE_REGULAR);
    }
    for truthy in ["1", "true", "ON", "yes"] {
        let t = AmfTuning::from_lookup(|k| (k == "RC_AMF_LOW_LATENCY").then(|| truthy.to_string()));
        assert!(t.low_latency, "expected true for {truthy:?}");
        assert_eq!(t.reorder_mode(), AMF_VIDEO_DECODER_MODE_LOW_LATENCY);
    }
    let garbage = AmfTuning::from_lookup(|_| Some("maybe".into()));
    assert_eq!(garbage, AmfTuning::default());
}

#[test]
fn log_due_reexported_matches_sync_contract() {
    assert_eq!(log_due(0), LogDue::No);
    assert_eq!(log_due(1), LogDue::Info);
    assert_eq!(log_due(10), LogDue::Info);
    assert_eq!(log_due(11), LogDue::No);
    assert_eq!(log_due(100), LogDue::Debug);
}
