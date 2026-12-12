//! `planar_srv` 的纯逻辑测试。

use super::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

#[test]
fn nv12_does_not_touch_registry() {
    let plan = classify::<u8>(DXGI_FORMAT_NV12, || panic!("NV12 不应查私有数据"));
    assert!(matches!(plan, SrvPlan::Nv12));
}

#[test]
fn r8_with_companion_is_planar() {
    let plan = classify(DXGI_FORMAT_R8_UNORM, || Some(7u8));
    assert!(matches!(plan, SrvPlan::Planar(7)));
}

#[test]
fn r8_without_companion_is_stale() {
    let plan = classify::<u8>(DXGI_FORMAT_R8_UNORM, || None);
    assert!(matches!(plan, SrvPlan::Stale));
}

#[test]
fn other_formats_unsupported_without_lookup() {
    let plan = classify::<u8>(DXGI_FORMAT_B8G8R8A8_UNORM, || panic!("不应查私有数据"));
    assert!(matches!(plan, SrvPlan::Unsupported));
}

#[test]
fn epoch_tracker_detects_change_once() {
    let mut t = EpochTracker::new(3);
    assert!(!t.changed(3));
    assert!(t.changed(4));
    assert!(!t.changed(4));
    assert!(t.changed(6));
}

#[test]
fn warn_limiter_one_per_window() {
    let t0 = Instant::now();
    let mut l = WarnLimiter::new(Duration::from_secs(1));
    assert!(l.allow(t0));
    assert!(!l.allow(t0 + Duration::from_millis(999)));
    assert!(l.allow(t0 + Duration::from_secs(1)));
    assert!(!l.allow(t0 + Duration::from_millis(1500)));
    // 时钟回拨不放行
    assert!(!l.allow(t0));
}

#[test]
fn cache_clear_decision_is_independent_of_stale() {
    assert!(!needs_cache_clear(false, false));
    assert!(needs_cache_clear(true, false));
    assert!(needs_cache_clear(false, true));
    assert!(needs_cache_clear(true, true));
}

/// 状态提交顺序（Stale 时不得改 video_size / still）的纯逻辑模型：与 `present` 同序。
#[test]
fn stale_frame_leaves_committed_state_untouched() {
    struct S {
        video_size: (u32, u32),
        still: bool,
    }
    let mut st = S {
        video_size: (1920, 1080),
        still: true,
    };
    let frame = |plan: SrvPlan<u8>, st: &mut S, size: (u32, u32)| -> bool {
        let size_changed = st.video_size != size;
        if matches!(plan, SrvPlan::Stale | SrvPlan::Unsupported) {
            return false; // 先解析视图，失败即返回，不提交
        }
        if size_changed {
            st.still = false;
            st.video_size = size;
        }
        true
    };
    assert!(!frame(SrvPlan::Stale, &mut st, (1280, 720)));
    assert_eq!(st.video_size, (1920, 1080));
    assert!(st.still);
    assert!(frame(SrvPlan::Planar(1), &mut st, (1280, 720)));
    assert_eq!(st.video_size, (1280, 720));
    assert!(!st.still);
}
