use rc_encode::Codec;
use rc_types::Resolution;

use super::*;

#[test]
fn correctness_rejection_blocks_auto_and_hardware_while_transient_only_blocks_auto() {
    let key_corr = (Codec::Hevc, "test-adapter-corr|FakeHW-MFT".to_string());
    let key_tran = (Codec::Hevc, "test-adapter-tran|FakeHW-MFT".to_string());
    let r1080 = Resolution::new(1920, 1080);

    record_fail_with_key(key_corr.clone(), r1080, MftRejectKind::Correctness);
    record_fail_with_key(key_tran.clone(), r1080, MftRejectKind::TransientOrPerf);

    // Correctness blocks both Auto (true, true) and Hardware (true, false)
    assert!(is_rejected_for_key(&key_corr, r1080, true, true));
    assert!(is_rejected_for_key(&key_corr, r1080, true, false));

    // Transient blocks Auto (true, true) but does NOT block explicit Hardware (true, false)
    assert!(is_rejected_for_key(&key_tran, r1080, true, true));
    assert!(!is_rejected_for_key(&key_tran, r1080, true, false));

    // Clearing transient rejections restores Auto for transient while keeping correctness blocked
    clear_transient_mft_rejections();
    assert!(!is_rejected_for_key(&key_tran, r1080, true, true));
    assert!(is_rejected_for_key(&key_corr, r1080, true, false));
}

#[test]
fn correctness_rejections_roundtrip_export_and_import_without_leaking_transient() {
    let r4k = Resolution::new(3840, 2160);
    let r1080 = Resolution::new(1920, 1080);
    let key_corr = (Codec::H264, "test-roundtrip-corr|BrokenGopMft".to_string());
    let key_tran = (Codec::H264, "test-roundtrip-tran|BusyMft".to_string());

    record_pass_with_key(key_corr.clone(), r1080);
    record_fail_with_key(key_corr.clone(), r4k, MftRejectKind::Correctness);
    record_fail_with_key(key_tran.clone(), r1080, MftRejectKind::TransientOrPerf);

    let exported = export_correctness_rejections();
    assert!(exported
        .iter()
        .any(|e| e.mft_key == key_corr.1 && e.min_failed_pixels == resolution_pixels(r4k)));
    assert!(!exported.iter().any(|e| e.mft_key == key_tran.1));

    let imported_key = (Codec::Av1, "test-imported-corr|BadAv1Mft".to_string());
    import_correctness_rejections(&[PersistedCorrectnessRejection {
        codec: "av1".to_string(),
        mft_key: imported_key.1.clone(),
        max_passed_pixels: 0,
        min_failed_pixels: 0,
    }]);
    assert!(is_rejected_for_key(&imported_key, r1080, true, false));
}
