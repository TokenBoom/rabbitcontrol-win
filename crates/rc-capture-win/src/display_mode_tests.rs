use super::*;

#[test]
fn display_mode_guard_is_send() {
    fn assert_send<T: Send>() {}
    assert_send::<DisplayModeGuard>();
}

#[test]
fn select_best_mode_prefers_original_refresh_rate_and_matching_bpp_orientation() {
    let candidates = [
        ModeCandidate {
            width: 1920,
            height: 1080,
            bpp: 16,
            refresh_hz: 144,
            orientation: 0,
            fixed_output: 0,
        },
        ModeCandidate {
            width: 1920,
            height: 1080,
            bpp: 32,
            refresh_hz: 60,
            orientation: 0,
            fixed_output: 0,
        },
        ModeCandidate {
            width: 1920,
            height: 1080,
            bpp: 32,
            refresh_hz: 144,
            orientation: 1, // 旋转方向不匹配，必须跳过
            fixed_output: 0,
        },
        ModeCandidate {
            width: 1920,
            height: 1080,
            bpp: 32,
            refresh_hz: 120,
            orientation: 0,
            fixed_output: 1,
        },
        ModeCandidate {
            width: 1920,
            height: 1080,
            bpp: 32,
            refresh_hz: 120,
            orientation: 0,
            fixed_output: 0, // 同刷新率偏好原 fixed_output
        },
    ];
    // 用户原本用 120Hz：选中 120Hz 且同 fixed_output 的索引 4
    assert_eq!(
        select_best_mode_candidate(&candidates, 1920, 1080, 32, 0, 120, 0),
        Some(4)
    );
    // 用户原本用 60Hz：不得强行拉升到 120Hz，应精准选中 60Hz（索引 1）
    assert_eq!(
        select_best_mode_candidate(&candidates, 1920, 1080, 32, 0, 60, 0),
        Some(1)
    );
    assert_eq!(
        select_best_mode_candidate(&candidates, 2560, 1440, 32, 0, 60, 0),
        None
    );
    assert_eq!(
        select_best_mode_candidate(&candidates, 0, 1080, 32, 0, 60, 0),
        None
    );
}

#[test]
fn is_target_resolution_already_active_short_circuits_regardless_of_max_hz() {
    let cur = ModeCandidate {
        width: 3840,
        height: 2160,
        bpp: 32,
        refresh_hz: 60,
        orientation: 0,
        fixed_output: 0,
    };
    assert!(is_target_resolution_already_active(cur, 3840, 2160, 32, 0));
    assert!(!is_target_resolution_already_active(cur, 1920, 1080, 32, 0));
    assert!(!is_target_resolution_already_active(cur, 3840, 2160, 32, 1));
}
