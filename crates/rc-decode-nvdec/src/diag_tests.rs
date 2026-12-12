use super::*;

#[test]
fn log_due_policy() {
    assert_eq!(log_due(0), LogDue::No);
    for n in 1..=10 {
        assert_eq!(log_due(n), LogDue::Info);
    }
    assert_eq!(log_due(11), LogDue::No);
    assert_eq!(log_due(99), LogDue::No);
    assert_eq!(log_due(100), LogDue::Debug);
    assert_eq!(log_due(101), LogDue::No);
    assert_eq!(log_due(300), LogDue::Debug);
}

#[test]
fn summary_format_is_stable() {
    let c = Counters {
        packets: 3,
        sequence_cb: 1,
        decode_cb: 3,
        display_cb: 2,
        parse_nonzero: 0,
        display_negative: 1,
        display_ignored: 2,
        copy_ok: 3,
        copy_err: 0,
        empty_packets: 0,
    };
    assert_eq!(
        c.summary(),
        "NVDEC诊断 packets=3 seq_cb=1 decode_cb=3 display_cb=2 display_neg=1 \
         display_ignored=2 parse_nonzero=0 copy_ok=3 copy_err=0 empty_packets=0"
    );
}

#[test]
fn packet_clock_is_monotonic_and_nonzero() {
    let mut c = PacketClock::default();
    let a = c.advance();
    let b = c.advance();
    assert_eq!(a, 1);
    assert!(b > a);
    let mut w = PacketClock(i64::MAX);
    let x = w.advance();
    assert!(x > 0, "回绕后仍为正");
}

#[test]
fn tuning_defaults_and_overrides() {
    assert_eq!(Tuning::from_lookup(|_| None), Tuning::default());
    let t = Tuning::from_lookup(|k| match k {
        "RC_NVDEC_DISPLAY_MODE" => Some("Parser".into()),
        "RC_NVDEC_EOP" => Some("0".into()),
        "RC_NVDEC_CTX_SYNC" => Some("off".into()),
        "RC_NVDEC_DISPLAY_DELAY" => Some("2".into()),
        _ => None,
    });
    assert_eq!(t.display_mode, DisplayMode::Parser);
    assert!(!t.end_of_picture);
    assert!(!t.ctx_sync);
    assert_eq!(t.max_display_delay, 2);
    let bad = Tuning::from_lookup(|_| Some("garbage".into()));
    assert_eq!(bad, Tuning::default());
}
