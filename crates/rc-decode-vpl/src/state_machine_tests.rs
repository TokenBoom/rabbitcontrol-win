use super::*;

#[test]
fn ok_with_and_without_output() {
    let mut s = DecodeLoopState::new();
    assert_eq!(
        s.on_decode_status(MFX_ERR_NONE, true),
        StepDecision::SyncAndCopy {
            param_changed: false
        }
    );
    assert_eq!(s.iters(), 1);
    assert!(matches!(
        s.on_decode_status(MFX_ERR_NONE, false),
        StepDecision::StreamFail {
            status: MFX_ERR_NONE,
            ..
        }
    ));
}

#[test]
fn more_data_and_more_surface_and_realloc() {
    let mut s = DecodeLoopState::new();
    assert_eq!(
        s.on_decode_status(MFX_ERR_MORE_SURFACE, false),
        StepDecision::RetryMoreSurface
    );
    assert_eq!(
        s.on_decode_status(MFX_ERR_REALLOC_SURFACE, false),
        StepDecision::RetryMoreSurface
    );
    assert_eq!(
        s.on_decode_status(MFX_ERR_MORE_DATA, false),
        StepDecision::NeedMoreData
    );
    assert_eq!(s.iters(), 3);
}

#[test]
fn param_changed_handles_with_and_without_output() {
    let mut s = DecodeLoopState::new();
    assert_eq!(
        s.on_decode_status(MFX_WRN_VIDEO_PARAM_CHANGED, false),
        StepDecision::ContinueParamChanged
    );
    assert_eq!(
        s.on_decode_status(MFX_WRN_VIDEO_PARAM_CHANGED, true),
        StepDecision::SyncAndCopy {
            param_changed: true
        }
    );
}

#[test]
fn busy_retries_are_bounded_and_independent_of_decode_iters() {
    let mut s = DecodeLoopState::new();
    for i in 0..MAX_BUSY_RETRIES {
        let status = if i % 2 == 0 {
            MFX_WRN_DEVICE_BUSY
        } else {
            MFX_WRN_ALLOC_TIMEOUT_EXPIRED
        };
        assert_eq!(
            s.on_decode_status(status, false),
            StepDecision::YieldRetryBusy
        );
    }
    assert_eq!(s.busy_retries(), MAX_BUSY_RETRIES);
    // Busy retries must not consume the decode iteration budget.
    assert_eq!(s.iters(), 0);
    // Next busy exceeds budget and fails as stream error.
    assert!(matches!(
        s.on_decode_status(MFX_WRN_DEVICE_BUSY, false),
        StepDecision::StreamFail {
            status: MFX_WRN_DEVICE_BUSY,
            ..
        }
    ));
    // A normal success after 200 busy retries (if we hadn't hit 201) still works.
    let mut s2 = DecodeLoopState::new();
    for _ in 0..50 {
        assert_eq!(
            s2.on_decode_status(MFX_WRN_DEVICE_BUSY, false),
            StepDecision::YieldRetryBusy
        );
    }
    assert_eq!(
        s2.on_decode_status(MFX_ERR_NONE, true),
        StepDecision::SyncAndCopy {
            param_changed: false
        }
    );
}

#[test]
fn decode_iters_are_bounded() {
    let mut s = DecodeLoopState::new();
    for _ in 0..MAX_DECODE_ITERS {
        assert_eq!(
            s.on_decode_status(MFX_ERR_MORE_SURFACE, false),
            StepDecision::RetryMoreSurface
        );
    }
    assert!(matches!(
        s.on_decode_status(MFX_ERR_MORE_SURFACE, false),
        StepDecision::StreamFail {
            status: MFX_ERR_MORE_SURFACE,
            ..
        }
    ));
}

#[test]
fn incompatible_video_param_reinits_are_bounded() {
    let mut s = DecodeLoopState::new();
    for _ in 0..MAX_REINITS_PER_PACKET {
        assert_eq!(
            s.on_decode_status(MFX_ERR_INCOMPATIBLE_VIDEO_PARAM, false),
            StepDecision::ReinitFromBitstream
        );
    }
    assert_eq!(s.reinits(), MAX_REINITS_PER_PACKET);
    assert!(matches!(
        s.on_decode_status(MFX_ERR_INCOMPATIBLE_VIDEO_PARAM, false),
        StepDecision::StreamFail {
            status: MFX_ERR_INCOMPATIBLE_VIDEO_PARAM,
            ..
        }
    ));
}

#[test]
fn device_fatal_overrides_budgets() {
    let mut s = DecodeLoopState::new();
    for _ in 0..MAX_DECODE_ITERS {
        let _ = s.on_decode_status(MFX_ERR_MORE_SURFACE, false);
    }
    for fatal in [MFX_ERR_DEVICE_LOST, MFX_ERR_DEVICE_FAILED, MFX_ERR_GPU_HANG] {
        assert_eq!(
            s.on_decode_status(fatal, false),
            StepDecision::DeviceFatal(fatal)
        );
    }
}

#[test]
fn sync_status_classification() {
    assert_eq!(classify_sync_status(MFX_ERR_NONE), SyncDecision::Ready);
    assert_eq!(
        classify_sync_status(MFX_WRN_IN_EXECUTION),
        SyncDecision::Timeout
    );
    assert_eq!(
        classify_sync_status(MFX_ERR_DEVICE_LOST),
        SyncDecision::DeviceFatal(MFX_ERR_DEVICE_LOST)
    );
    assert_eq!(
        classify_sync_status(MFX_ERR_GPU_HANG),
        SyncDecision::DeviceFatal(MFX_ERR_GPU_HANG)
    );
    assert_eq!(
        classify_sync_status(MFX_ERR_ABORTED),
        SyncDecision::Error(MFX_ERR_ABORTED)
    );
    assert_eq!(
        classify_sync_status(MFX_ERR_NONE_PARTIAL_OUTPUT),
        SyncDecision::Error(MFX_ERR_NONE_PARTIAL_OUTPUT)
    );
}

#[test]
fn bitstream_bounds_check() {
    assert!(bitstream_bounds_ok(0, 100, 100));
    assert!(bitstream_bounds_ok(40, 60, 100));
    assert!(bitstream_bounds_ok(100, 0, 100));
    assert!(!bitstream_bounds_ok(41, 60, 100));
    assert!(!bitstream_bounds_ok(u32::MAX, 1, u32::MAX));
}

#[test]
fn visible_size_crop_fallback_clamp_and_even_alignment() {
    // 1080p encoded as 1920x1088 with crop 1920x1080
    assert_eq!(
        visible_size(1920, 1080, 1920, 1088, 1920, 1088).unwrap(),
        (1920, 1080)
    );
    // CropW/CropH == 0 falls back to FrameInfo Width/Height
    assert_eq!(
        visible_size(0, 0, 1280, 720, 1280, 736).unwrap(),
        (1280, 720)
    );
    // Both crop and frame == 0 falls back to texture size
    assert_eq!(visible_size(0, 0, 0, 0, 1920, 1080).unwrap(), (1920, 1080));
    // Clamp to texture bounds
    assert_eq!(
        visible_size(2560, 1440, 2560, 1440, 1920, 1088).unwrap(),
        (1920, 1088)
    );
    // Odd crop rounds down to even (never exceeds texture)
    assert_eq!(
        visible_size(1919, 1079, 1920, 1088, 1920, 1088).unwrap(),
        (1918, 1078)
    );
    // Zero or 1px rejected
    assert!(visible_size(1, 1080, 1920, 1088, 1920, 1088).is_err());
    assert!(visible_size(0, 0, 0, 0, 0, 0).is_err());
}
