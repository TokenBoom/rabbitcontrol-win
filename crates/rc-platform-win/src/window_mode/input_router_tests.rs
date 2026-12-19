use rc_client_core::window_platform::WindowSilentInputRouter;
use rc_input::{InputEvent, MouseButton};

use super::super::cursor_restore::{
    clamp_window_bounds_to_virtual_display, cursor_distance_exceeds, is_point_in_any_rect,
};
use super::{
    resolve_window_bounds_with_inset_and_vd, WinWindowInputRouter, WindowHeldRouterState,
    WindowReleasePlan, WindowTargetTracker,
};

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

#[test]
fn held_router_state_forwards_closed_window_releases_and_isolates_shared_keys() {
    let mut st = WindowHeldRouterState::default();

    let alt_down = InputEvent::Key {
        scancode: 0x0038,
        pressed: true,
        modifiers: 0,
    };
    let alt_up = InputEvent::Key {
        scancode: 0x0038,
        pressed: false,
        modifiers: 0,
    };
    let f4_down = InputEvent::Key {
        scancode: 0x003E,
        pressed: true,
        modifiers: 0,
    };
    let f4_up = InputEvent::Key {
        scancode: 0x003E,
        pressed: false,
        modifiers: 0,
    };
    let left_down = InputEvent::MouseButton {
        button: MouseButton::Left,
        pressed: true,
    };
    let left_up = InputEvent::MouseButton {
        button: MouseButton::Left,
        pressed: false,
    };

    // 1) Alt+F4 关窗场景：窗口 10 在 F4 down 后关闭，随后的 F4 up / Alt up 必须放行一次，重复不再放行
    st.observe(10, &alt_down);
    st.observe(10, &f4_down);
    assert!(st.take_closed_window_release(10, &f4_up));
    assert!(!st.take_closed_window_release(10, &f4_up));
    assert!(st.take_closed_window_release(10, &alt_up));
    // 非空修剪不变量：窗口 10 已清空，再调 take_window_release 返回 NoOp（绝不触发冗余扫表）
    assert_eq!(st.take_window_release(10), WindowReleasePlan::NoOp);

    // 2) 多窗隔离：窗口 10 按住 Alt + F4 + Left，窗口 20 同时按住 Alt；关闭窗口 10 只释放 Left 与 F4，不误放窗口 20 的 Alt
    st.observe(10, &alt_down);
    st.observe(10, &f4_down);
    st.observe(10, &left_down);
    st.observe(20, &alt_down);
    assert_eq!(
        st.take_window_release(10),
        WindowReleasePlan::InjectEvents(vec![left_up, f4_up])
    );

    // 3) 关闭最后一个仍按住键的窗口 20 -> 直接走同步全清 ReleaseBridgeAll
    assert_eq!(
        st.take_window_release(20),
        WindowReleasePlan::ReleaseBridgeAll
    );
    // 停机再次移除任意窗口均为 NoOp
    assert_eq!(st.take_window_release(20), WindowReleasePlan::NoOp);
    assert_eq!(st.take_window_release(99), WindowReleasePlan::NoOp);

    // 4) 跨窗松键回归：窗口 10 按 Alt -> 焦点切至窗口 20 松 Alt（全局已释）-> 再按 Alt 并关窗口 20，绝不被窗口 10 幻影阻断
    st.observe(10, &alt_down);
    st.observe(20, &alt_up);
    assert_eq!(st.take_window_release(10), WindowReleasePlan::NoOp);
    st.observe(20, &alt_down);
    assert!(st.take_closed_window_release(20, &alt_up));
    assert_eq!(st.take_window_release(20), WindowReleasePlan::NoOp);
}

#[test]
fn virtual_display_bounds_clamp_insets_2px_and_prevents_bleed() {
    let vd = (3840, 0, 3840, 2160);
    // 窗口略微越过虚拟屏左边缘 -> 钳制在 3842..7678 内，避免 SendInput 落回物理屏
    let (bx, by, bw, bh) = clamp_window_bounds_to_virtual_display((3830, -10, 1200, 800), vd);
    assert_eq!(bx, 3842.0);
    assert_eq!(by, 2.0);
    assert_eq!(bw, 1188);
    assert_eq!(bh, 788);

    // 正常内部窗口不改变位置
    let (bx2, by2, bw2, bh2) = clamp_window_bounds_to_virtual_display((4000, 100, 1000, 700), vd);
    assert_eq!((bx2, by2, bw2, bh2), (4000.0, 100.0, 1000, 700));
}

#[test]
fn cursor_takeover_and_rect_checks_match_thresholds() {
    assert!(!cursor_distance_exceeds((100, 100), (108, 108), 8));
    assert!(cursor_distance_exceeds((100, 100), (109, 100), 8));
    let rects = [(3840, 0, 7680, 2160)];
    assert!(is_point_in_any_rect((3840, 0), &rects));
    assert!(!is_point_in_any_rect((3839, 100), &rects));
    assert!(!is_point_in_any_rect((7680, 100), &rects));
}

#[test]
fn held_router_state_reports_global_button_and_key_presence_for_suppression_guard() {
    let mut st = WindowHeldRouterState::default();
    assert!(!st.is_button_held_anywhere(MouseButton::Left));
    assert!(!st.is_key_held_anywhere(0x001E));

    st.observe(
        10,
        &InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        },
    );
    st.observe(
        20,
        &InputEvent::Key {
            scancode: 0x001E,
            pressed: true,
            modifiers: 0,
        },
    );
    assert!(st.is_button_held_anywhere(MouseButton::Left));
    assert!(!st.is_button_held_anywhere(MouseButton::Right));
    assert!(st.is_key_held_anywhere(0x001E));
    assert!(!st.is_key_held_anywhere(0x001F));

    st.observe(
        10,
        &InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: false,
        },
    );
    st.observe(
        20,
        &InputEvent::Key {
            scancode: 0x001E,
            pressed: false,
            modifiers: 0,
        },
    );
    assert!(!st.is_button_held_anywhere(MouseButton::Left));
    assert!(!st.is_key_held_anywhere(0x001E));
}

#[test]
fn virtual_display_maximized_window_with_dwm_inset_is_not_double_clipped() {
    // 虚拟屏位于 (1920, 0) 尺寸 1920x1080；最大化窗口因 DWM 8px 隐形边框外扩为 (1912, -8, 1936, 1096)
    let raw_win = (1912, -8, 1936, 1096);
    let dwm_inset = Some((8.0, 8.0, 8.0, 8.0));
    let vd = Some((1920, 0, 1920, 1080));
    let resolved = resolve_window_bounds_with_inset_and_vd(raw_win, dwm_inset, 1.0, vd);
    // 先剥离 8px 隐形边框得到 (1920, 0, 1920, 1080)，再经虚拟屏 2px 内缩钳制，仅缩一次不会偏移 10+px
    assert_eq!(resolved, (1922.0, 2.0, 1916, 1076));
}

#[test]
fn sync_lock_state_cache_only_updates_without_hardware_io() {
    if let Ok(mut router) = WinWindowInputRouter::new() {
        router
            .sync_lock_state(Some(true), Some(false), None, false)
            .expect("apply_hardware=false must only update local cache");
        assert_eq!(router.cached_lock_state(), (Some(true), Some(false), None));
    }
}
