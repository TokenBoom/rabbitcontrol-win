use super::*;

fn apply_set_bounds_for_test(
    conn_bounds: &mut ScreenBounds,
    origin_x: i32,
    origin_y: i32,
    width: u32,
    height: u32,
) -> (DesktopResponse, bool) {
    let (response, updated_bounds) = handle_input_request(
        *conn_bounds,
        DesktopRequest::SetScreenBounds {
            origin_x,
            origin_y,
            width,
            height,
        },
    );
    apply_input_reply(
        conn_bounds,
        InputReply {
            response,
            updated_bounds,
            should_close: false,
        },
    )
}

fn mouse_move_virtual_coords(input: &INPUT) -> (i32, i32) {
    assert_eq!(input.r#type, INPUT_MOUSE);
    let mi = unsafe { input.Anonymous.mi };
    assert_eq!(
        mi.dwFlags,
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK
    );
    (mi.dx, mi.dy)
}

#[test]
fn screen_bounds_maps_primary_and_negative_origin_multi_monitor_coords() {
    // 单屏 2560x1440
    let single = ScreenBounds {
        origin_x: 0,
        origin_y: 0,
        width: 2560,
        height: 1440,
    };
    assert_eq!(single.to_virtual_coords(0, 0, 0, 0, 2560, 1440), (0, 0));
    assert_eq!(
        single.to_virtual_coords(65535, 65535, 0, 0, 2560, 1440),
        (65535, 65535)
    );

    // 副屏位于主屏左侧 (-1920, 0, 1920x1080)，总虚拟屏 (-1920, 0, 3840x1080)
    let left_monitor = ScreenBounds {
        origin_x: -1920,
        origin_y: 0,
        width: 1920,
        height: 1080,
    };
    assert_eq!(
        left_monitor.to_virtual_coords(0, 0, -1920, 0, 3840, 1080),
        (0, 0)
    );
    assert_eq!(
        left_monitor.to_virtual_coords(65535, 65535, -1920, 0, 3840, 1080),
        (32768, 65535)
    );
}

#[test]
fn dual_connections_isolate_fullscreen_and_window_bounds_bidirectionally() {
    let vrect = (0, 0, 2560, 1440);
    let mut desktop_conn = ScreenBounds::default();
    let mut window_conn = ScreenBounds::default();

    // 全屏桌面连接同步 2560x1440，单应用窗口连接随后同步应用窗口矩形 (400, 200, 800x600)
    let (resp_a, close_a) = apply_set_bounds_for_test(&mut desktop_conn, 0, 0, 2560, 1440);
    assert!(matches!(resp_a, DesktopResponse::Ok));
    assert!(!close_a);

    let (resp_b, close_b) = apply_set_bounds_for_test(&mut window_conn, 400, 200, 800, 600);
    assert!(matches!(resp_b, DesktopResponse::Ok));
    assert!(!close_b);

    let corners = [
        HelperInputEvent::MouseMove { x: 0, y: 0 },
        HelperInputEvent::MouseMove { x: 65535, y: 65535 },
    ];

    // 切回远程桌面：桌面连接仍映射到整块 2560x1440，绝不被限制到应用窗口范围
    let desktop_inputs = build_injected_inputs(desktop_conn, &corners, vrect);
    assert_eq!(desktop_inputs.len(), 2);
    assert_eq!(mouse_move_virtual_coords(&desktop_inputs[0]), (0, 0));
    assert_eq!(
        mouse_move_virtual_coords(&desktop_inputs[1]),
        (65535, 65535)
    );

    // 窗口连接同步映射到应用窗口矩形 [400..1200] x [200..800]
    let window_inputs = build_injected_inputs(window_conn, &corners, vrect);
    assert_eq!(window_inputs.len(), 2);
    assert_eq!(mouse_move_virtual_coords(&window_inputs[0]), (10240, 9102));
    assert_eq!(mouse_move_virtual_coords(&window_inputs[1]), (30720, 36408));

    // 反向验证：桌面连接再变更分辨率，绝不反向污染单应用窗口连接边界
    let (resp_a2, close_a2) = apply_set_bounds_for_test(&mut desktop_conn, 0, 0, 1920, 1080);
    assert!(matches!(resp_a2, DesktopResponse::Ok));
    assert!(!close_a2);

    let window_inputs_after = build_injected_inputs(window_conn, &corners, vrect);
    assert_eq!(
        mouse_move_virtual_coords(&window_inputs_after[0]),
        (10240, 9102)
    );
    assert_eq!(
        mouse_move_virtual_coords(&window_inputs_after[1]),
        (30720, 36408)
    );
}

#[test]
fn invalid_set_screen_bounds_preserves_previous_connection_bounds() {
    let initial = ScreenBounds {
        origin_x: 0,
        origin_y: 0,
        width: 2560,
        height: 1440,
    };
    let mut conn = initial;

    let (resp_w, close_w) = apply_set_bounds_for_test(&mut conn, 100, 200, 0, 600);
    assert!(matches!(resp_w, DesktopResponse::Error { .. }));
    assert!(!close_w);
    assert_eq!(conn, initial);

    let (resp_h, close_h) = apply_set_bounds_for_test(&mut conn, 100, 200, 800, 0);
    assert!(matches!(resp_h, DesktopResponse::Error { .. }));
    assert!(!close_h);
    assert_eq!(conn, initial);
}

#[test]
fn prelogin_gate_close_never_mutates_connection_bounds() {
    let initial = ScreenBounds {
        origin_x: 0,
        origin_y: 0,
        width: 2560,
        height: 1440,
    };
    let mut conn = initial;
    let attempted = ScreenBounds {
        origin_x: 10,
        origin_y: 20,
        width: 300,
        height: 200,
    };

    let (resp, should_close) = apply_input_reply(
        &mut conn,
        InputReply {
            response: DesktopResponse::Error {
                message: "prelogin revoked".to_string(),
            },
            updated_bounds: Some(attempted),
            should_close: true,
        },
    );
    assert!(matches!(resp, DesktopResponse::Error { .. }));
    assert!(should_close);
    assert_eq!(conn, initial);
}

#[test]
fn multi_monitor_negative_origin_isolates_secondary_display_and_primary_window() {
    // 左侧副屏 (-1920, 0, 1920x1080) + 右侧主屏 (0, 0, 2560x1440) => 总虚拟屏 (-1920, 0, 4480x1440)
    let vrect = (-1920, 0, 4480, 1440);
    let mut secondary_conn = ScreenBounds::default();
    let mut window_conn = ScreenBounds::default();

    let (r1, c1) = apply_set_bounds_for_test(&mut secondary_conn, -1920, 0, 1920, 1080);
    assert!(matches!(r1, DesktopResponse::Ok));
    assert!(!c1);

    let (r2, c2) = apply_set_bounds_for_test(&mut window_conn, 320, 180, 1280, 720);
    assert!(matches!(r2, DesktopResponse::Ok));
    assert!(!c2);

    let corners = [
        HelperInputEvent::MouseMove { x: 0, y: 0 },
        HelperInputEvent::MouseMove { x: 65535, y: 65535 },
    ];

    let sec_inputs = build_injected_inputs(secondary_conn, &corners, vrect);
    assert_eq!(mouse_move_virtual_coords(&sec_inputs[0]), (0, 0));
    assert_eq!(mouse_move_virtual_coords(&sec_inputs[1]), (28086, 49151));

    let win_inputs = build_injected_inputs(window_conn, &corners, vrect);
    assert_eq!(mouse_move_virtual_coords(&win_inputs[0]), (32768, 8192));
    assert_eq!(mouse_move_virtual_coords(&win_inputs[1]), (51492, 40959));
}

#[test]
fn lock_screen_gate_blocks_password_leak_and_distinguishes_winlogon_not_ready() {
    // 普通输入不受锁屏门禁限制
    assert_eq!(
        evaluate_lock_screen_gate(LockScreenGate::None, false, "Default"),
        LockScreenGateVerdict::Allow
    );
    assert_eq!(
        evaluate_lock_screen_gate(LockScreenGate::None, true, "Winlogon"),
        LockScreenGateVerdict::Allow
    );

    // WtsLocked：仅需 WTS 仍处于锁屏态（兼容 Win11 LockApp.exe 幕布在 Default 桌面）
    assert_eq!(
        evaluate_lock_screen_gate(LockScreenGate::WtsLocked, true, "Default"),
        LockScreenGateVerdict::Allow
    );
    assert_eq!(
        evaluate_lock_screen_gate(LockScreenGate::WtsLocked, true, "Winlogon"),
        LockScreenGateVerdict::Allow
    );
    assert_eq!(
        evaluate_lock_screen_gate(LockScreenGate::WtsLocked, false, "Winlogon"),
        LockScreenGateVerdict::LockScreenCleared
    );

    // WinlogonLocked：仅当 WTS 已锁屏且桌面名精确匹配 Winlogon（大小写无关）才放行
    assert_eq!(
        evaluate_lock_screen_gate(LockScreenGate::WinlogonLocked, true, "Winlogon"),
        LockScreenGateVerdict::Allow
    );
    assert_eq!(
        evaluate_lock_screen_gate(LockScreenGate::WinlogonLocked, true, "winlogon"),
        LockScreenGateVerdict::Allow
    );
    // LockApp 幕布仍在 Default / SwitchDesktop(Default) 领先 WTS_SESSION_UNLOCK 时，返回 WinlogonNotReady（绝不误判为已解锁）
    assert_eq!(
        evaluate_lock_screen_gate(LockScreenGate::WinlogonLocked, true, "Default"),
        LockScreenGateVerdict::WinlogonNotReady
    );
    // UOI_NAME 失败返回空名或屏保桌面均必须 fail-closed 拒绝注入
    assert_eq!(
        evaluate_lock_screen_gate(LockScreenGate::WinlogonLocked, true, ""),
        LockScreenGateVerdict::WinlogonNotReady
    );
    assert_eq!(
        evaluate_lock_screen_gate(LockScreenGate::WinlogonLocked, true, "Screen-saver"),
        LockScreenGateVerdict::WinlogonNotReady
    );
    // WTS 已解锁时返回 LockScreenCleared
    assert_eq!(
        evaluate_lock_screen_gate(LockScreenGate::WinlogonLocked, false, "Winlogon"),
        LockScreenGateVerdict::LockScreenCleared
    );
    assert_eq!(
        evaluate_lock_screen_gate(LockScreenGate::WinlogonLocked, false, "Default"),
        LockScreenGateVerdict::LockScreenCleared
    );
}
