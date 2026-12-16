use std::time::{Duration, Instant};

use rc_input::MouseButton;
use windows::Win32::UI::WindowsAndMessaging::{
    WS_CAPTION, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_MINIMIZEBOX,
    WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
};

use super::*;

fn base_probe_input() -> TopWindowProbeInput {
    TopWindowProbeInput {
        is_target_hwnd: false,
        root_hwnd_raw: 0x2000,
        target_pid: 1000,
        target_uwp_child_pid: None,
        root_pid: 2000,
        is_owned_by_target: false,
        is_last_active_popup: false,
        foreground_owned_by_target: false,
        root_style: WS_CAPTION.0 | WS_THICKFRAME.0,
        root_ex_style: 0,
        root_class_name: "CustomWindow".to_string(),
        root_exe_basename_lower: Some("taskmgr.exe".to_string()),
    }
}

#[test]
fn window_norm_to_physical_stays_inside_half_open_rect_including_negative_monitor() {
    // 主屏 [100, 1100) × [200, 800)
    assert_eq!(
        window_norm_to_physical(100.0, 200.0, 1000, 600, 0, 0),
        (100, 200)
    );
    assert_eq!(
        window_norm_to_physical(100.0, 200.0, 1000, 600, 65535, 65535),
        (1099, 799)
    );

    // 负坐标副屏 [-1920, -920) × [-100, 500)
    assert_eq!(
        window_norm_to_physical(-1920.0, -100.0, 1000, 600, 0, 0),
        (-1920, -100)
    );
    assert_eq!(
        window_norm_to_physical(-1920.0, -100.0, 1000, 600, 65535, 65535),
        (-921, 499)
    );

    // 退化 1x1 窗口严格落在原点，不越界到 +1
    assert_eq!(
        window_norm_to_physical(50.0, 60.0, 1, 1, 65535, 65535),
        (50, 60)
    );
}

#[test]
fn classify_top_window_covers_target_overlays_siblings_ime_uwp_and_elevated_occluders() {
    // 1) 目标窗自身
    let mut target = base_probe_input();
    target.is_target_hwnd = true;
    assert_eq!(classify_top_window(&target), PointOcclusion::TargetWindow);

    // 2) 跨进程提权置顶任务管理器 -> OccludedByOtherProcess(topmost=true)
    let mut taskmgr = base_probe_input();
    taskmgr.root_ex_style = WS_EX_TOPMOST.0;
    assert_eq!(
        classify_top_window(&taskmgr),
        PointOcclusion::OccludedByOtherProcess {
            occluder_hwnd_raw: 0x2000,
            occluder_pid: 2000,
            occluder_is_topmost: true,
        }
    );

    // 3) Owned 模态/文件框（即便跨进程）-> SameAppOverlay
    let mut owned = base_probe_input();
    owned.is_owned_by_target = true;
    assert_eq!(classify_top_window(&owned), PointOcclusion::SameAppOverlay);

    // 4) GetLastActivePopup 模态框 -> SameAppOverlay
    let mut modal = base_probe_input();
    modal.is_last_active_popup = true;
    assert_eq!(classify_top_window(&modal), PointOcclusion::SameAppOverlay);

    // 5) 同 PID 标准菜单 (#32768) / WS_EX_TOOLWINDOW -> SameAppOverlay
    let mut menu = base_probe_input();
    menu.root_pid = 1000;
    menu.root_class_name = "#32768".to_string();
    menu.root_style = WS_POPUP.0;
    assert_eq!(classify_top_window(&menu), PointOcclusion::SameAppOverlay);

    let mut tool = base_probe_input();
    tool.root_pid = 1000;
    tool.root_style = WS_POPUP.0;
    tool.root_ex_style = WS_EX_TOOLWINDOW.0;
    assert_eq!(classify_top_window(&tool), PointOcclusion::SameAppOverlay);

    // 6) 同 PID 无边框主窗（WS_POPUP && !WS_CAPTION 但带 WS_EX_APPWINDOW / WS_THICKFRAME / WS_MINIMIZEBOX / WS_SYSMENU）
    //    绝不能误判为 SameAppOverlay，必须判为 OccludedBySameAppSibling 触发抬窗！
    for (style, ex_style) in [
        (WS_POPUP.0, WS_EX_APPWINDOW.0),
        (WS_POPUP.0 | WS_THICKFRAME.0, 0),
        (WS_POPUP.0 | WS_MINIMIZEBOX.0, 0),
        (WS_POPUP.0 | WS_SYSMENU.0, 0),
    ] {
        let mut borderless_main = base_probe_input();
        borderless_main.root_pid = 1000;
        borderless_main.root_style = style;
        borderless_main.root_ex_style = ex_style;
        assert_eq!(
            classify_top_window(&borderless_main),
            PointOcclusion::OccludedBySameAppSibling {
                occluder_hwnd_raw: 0x2000,
                occluder_is_topmost: false,
            }
        );
    }

    // 7) Win10/11 现代 IME 候选框（TextInputHost.exe + WS_EX_NOACTIVATE）：
    //    仅当前景归属目标窗时放行，非前景时绝不误放行！
    let mut ime = base_probe_input();
    ime.root_ex_style = WS_EX_NOACTIVATE.0 | WS_EX_TOPMOST.0;
    ime.root_exe_basename_lower = Some("textinputhost.exe".to_string());
    ime.foreground_owned_by_target = true;
    assert_eq!(classify_top_window(&ime), PointOcclusion::SameAppOverlay);
    ime.foreground_owned_by_target = false;
    assert!(matches!(
        classify_top_window(&ime),
        PointOcclusion::OccludedByOtherProcess { .. }
    ));

    // 8) UWP ApplicationFrameHost 内嵌 CoreWindow 弹出的 Xaml_WindowedPopupClass -> SameAppOverlay
    let mut uwp_popup = base_probe_input();
    uwp_popup.target_uwp_child_pid = Some(3333);
    uwp_popup.root_pid = 3333;
    uwp_popup.root_class_name = "Xaml_WindowedPopupClass".to_string();
    uwp_popup.root_style = WS_POPUP.0;
    assert_eq!(
        classify_top_window(&uwp_popup),
        PointOcclusion::SameAppOverlay
    );
}

#[test]
fn occlusion_input_state_prevents_stuck_keys_half_combos_and_enforces_cooldown() {
    let mut st = WindowOcclusionInputState::default();
    let t0 = Instant::now();

    // 1) 卡键铁律：按键已在 OS 按下（already_held_anywhere = true）时遭遇连发拦截，绝不记入抑制表，
    //    保证后续松键放行（take_suppressed_key_up 返回 false）。
    st.note_suppressed_key_down(10, 0x001E, true);
    assert!(!st.take_suppressed_key_up(0x001E, true));
    assert!(!st.take_suppressed_key_up(0x001E, false));

    // 未在 OS 按下时被拦截 -> 配对松键应被抑制，且重复压入自动去重不挤爆 128 上限。
    for _ in 0..200 {
        st.note_suppressed_key_down(10, 0x001E, false);
    }
    assert!(st.take_suppressed_key_up(0x001E, false));
    assert!(!st.take_suppressed_key_up(0x001E, false));

    // 2) 半截组合键防护 + 跨窗释放不锁死：
    //    在窗 10 被抑制的 Ctrl(0x001D) 即使在用户切到窗 20 后松开，也必须跨窗清除并恢复窗 10 可打字。
    st.note_suppressed_key_down(10, 0x001D, false);
    assert!(st.has_suppressed_modifier(10));
    assert!(st.take_suppressed_key_up(0x001D, false));
    assert!(!st.has_suppressed_modifier(10));

    // 3) 鼠标卡键铁律与跨窗配对抑制
    st.note_suppressed_mouse_down(10, MouseButton::Left, true);
    assert!(!st.take_suppressed_mouse_up(MouseButton::Left, true));
    st.note_suppressed_mouse_down(10, MouseButton::Right, false);
    assert!(st.take_suppressed_mouse_up(MouseButton::Right, false));
    assert!(!st.take_suppressed_mouse_up(MouseButton::Right, false));

    // 4) 鼠标与键盘独立 250ms 冷却槽互不覆写：同遮挡源在 250ms 内命中，换源或超 250ms 立即打破。
    st.record_mouse_cooldown(10, 0xABCD, t0);
    st.record_key_cooldown(10, 0xBBBB, t0);
    assert!(st.is_mouse_in_cooldown(10, 0xABCD, t0 + Duration::from_millis(100)));
    assert!(st.is_key_in_cooldown(10, 0xBBBB, t0 + Duration::from_millis(100)));
    assert!(!st.is_mouse_in_cooldown(10, 0x9999, t0 + Duration::from_millis(100)));
    assert!(!st.is_mouse_in_cooldown(10, 0xABCD, t0 + Duration::from_millis(250)));

    // 未知/最小化非零哨兵同样受 250ms 冷却保护。
    st.record_mouse_cooldown(10, ICONIC_RESTORE_SOURCE, t0);
    st.record_key_cooldown(10, UNKNOWN_COOLDOWN_SOURCE, t0);
    assert!(st.is_mouse_in_cooldown(10, ICONIC_RESTORE_SOURCE, t0 + Duration::from_millis(50)));
    assert!(st.is_key_in_cooldown(10, UNKNOWN_COOLDOWN_SOURCE, t0 + Duration::from_millis(50)));

    // 5) clear_window_transient 清理抑制/双冷却槽但保留 last_norm_pos；remove_window 连同 last_norm_pos 一起清。
    st.record_norm_pos(10, 1000, 2000);
    st.note_suppressed_mouse_down(10, MouseButton::Left, false);
    st.clear_window_transient(10);
    assert_eq!(st.last_norm_pos(10), Some((1000, 2000)));
    assert!(!st.take_suppressed_mouse_up(MouseButton::Left, false));
    assert!(!st.is_mouse_in_cooldown(10, ICONIC_RESTORE_SOURCE, t0 + Duration::from_millis(10)));
    assert!(!st.is_key_in_cooldown(10, UNKNOWN_COOLDOWN_SOURCE, t0 + Duration::from_millis(10)));

    st.remove_window(10);
    assert_eq!(st.last_norm_pos(10), None);
}
