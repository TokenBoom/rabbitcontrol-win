use super::WindowTargetTracker;

#[test]
fn target_tracker_resets_only_on_real_window_switch_and_tracks_close() {
    let mut tracker = WindowTargetTracker::default();

    // 首次绑定与无效 0 不触发多余重置
    assert!(!tracker.switch_to(0));
    assert!(!tracker.switch_to(100));
    // 同一窗口高频重复事件不触发重置（零额外锁开销）
    assert!(!tracker.switch_to(100));
    assert!(!tracker.switch_to(100));
    // 切换至另一窗口（即使矩形完全相同）必须触发重置
    assert!(tracker.switch_to(200));
    assert!(!tracker.switch_to(200));
    // 切回原窗口再次触发重置
    assert!(tracker.switch_to(100));

    // 无关失效窗口与 0 不清当前目标
    assert!(!tracker.clear_if_matches(0));
    assert!(!tracker.clear_if_matches(999));
    assert!(!tracker.switch_to(100));

    // 当前跟踪窗口关闭时清空状态；后续若 HWND 复用也不再视作同一次手势
    assert!(tracker.clear_if_matches(100));
    assert!(!tracker.clear_if_matches(100));
    assert!(!tracker.switch_to(100));
}
