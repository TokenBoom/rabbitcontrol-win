use super::*;

#[test]
fn input_queue_coalesces_moves_without_reordering_clicks() {
    let mut q = InputQueue::default();
    q.push_move(10, 10);
    q.push_move(20, 20);
    q.push_move(30, 30);
    // 按下左键必须把最新的 (30, 30) 冲到自己前面，确保点击落点精准
    q.push_ordered(WorkerCmd::Inject(InputEvent::MouseButton {
        button: MouseButton::Left,
        pressed: true,
    }));
    q.push_move(40, 40);
    q.push_move(50, 50);

    assert!(matches!(
        q.pop_next(),
        Some(WorkerCmd::Inject(InputEvent::MouseMove { x: 30, y: 30 }))
    ));
    assert!(matches!(
        q.pop_next(),
        Some(WorkerCmd::Inject(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        }))
    ));
    assert!(matches!(
        q.pop_next(),
        Some(WorkerCmd::Inject(InputEvent::MouseMove { x: 50, y: 50 }))
    ));
    assert!(q.pop_next().is_none());
}

#[test]
fn sas_key_tracker_matches_left_right_ctrl_alt_del_and_releases_held_modifiers() {
    let mut tracker = SasKeyTracker::default();
    let t0 = Instant::now();

    // 左 Ctrl + 右 Alt + 扩展 Delete
    assert!(tracker.take_sas_trigger(SCAN_LCTRL, true, t0).is_none());
    assert!(tracker.take_sas_trigger(SCAN_RALT, true, t0).is_none());
    let (mods, trigger) = tracker
        .take_sas_trigger(SCAN_DELETE_EXT, true, t0)
        .expect("must intercept Ctrl+Alt+Del");
    assert_eq!(mods, vec![SCAN_LCTRL, SCAN_RALT]);
    assert!(trigger);

    // 触发后掩码已清零，单按 Delete 不再触发
    assert!(tracker
        .take_sas_trigger(SCAN_DELETE_EXT, true, t0)
        .is_none());

    // 冷却期内再次按右 Ctrl + 左 Alt + 小键盘 Delete：仍拦截并释放修饰键，但 trigger == false
    assert!(tracker
        .take_sas_trigger(SCAN_RCTRL, true, t0 + Duration::from_millis(500))
        .is_none());
    assert!(tracker
        .take_sas_trigger(SCAN_LALT, true, t0 + Duration::from_millis(500))
        .is_none());
    let (mods2, trigger2) = tracker
        .take_sas_trigger(SCAN_DELETE_NUMPAD, true, t0 + Duration::from_millis(500))
        .expect("must still intercept during cooldown");
    assert_eq!(mods2, vec![SCAN_RCTRL, SCAN_LALT]);
    assert!(!trigger2);

    // 超过 2 秒冷却后重新允许触发
    let t2 = t0 + Duration::from_secs(3);
    assert!(tracker.take_sas_trigger(SCAN_LCTRL, true, t2).is_none());
    assert!(tracker.take_sas_trigger(SCAN_LALT, true, t2).is_none());
    let (_, trigger3) = tracker
        .take_sas_trigger(SCAN_DELETE_EXT, true, t2)
        .expect("must trigger after cooldown");
    assert!(trigger3);
}

#[test]
fn duplicate_screen_bounds_does_not_break_move_coalescing_and_survives_eviction() {
    let mut q = InputQueue::default();
    q.push_screen_bounds(100.0, 200.0, 1280, 720);
    q.push_move(10, 10);
    // 窗口模式高频重复下发相同边界：不得打断 pending_move 合并或重复入队
    q.push_screen_bounds(100.0, 200.0, 1280, 720);
    q.push_move(20, 20);
    q.push_screen_bounds(100.0, 200.0, 1280, 720);
    q.push_move(30, 30);

    assert!(matches!(
        q.pop_next(),
        Some(WorkerCmd::SetScreenBounds {
            width: 1280,
            height: 720,
            ..
        })
    ));
    assert!(matches!(
        q.pop_next(),
        Some(WorkerCmd::Inject(InputEvent::MouseMove { x: 30, y: 30 }))
    ));
    assert!(q.pop_next().is_none());

    // 队列满载时驱逐普通事件，不得驱逐有效的 SetScreenBounds
    q.push_screen_bounds(0.0, 0.0, 1920, 1080);
    for i in 0..80u16 {
        q.push_ordered(WorkerCmd::Inject(InputEvent::Key {
            scancode: i,
            pressed: true,
            modifiers: 0,
        }));
    }
    assert!(matches!(
        q.pop_next(),
        Some(WorkerCmd::SetScreenBounds {
            width: 1920,
            height: 1080,
            ..
        })
    ));
}

#[test]
fn request_shutdown_clears_backlog_and_exits_immediately() {
    let mut q = InputQueue::default();
    q.push_ordered(WorkerCmd::Inject(InputEvent::Key {
        scancode: 0x1E,
        pressed: true,
        modifiers: 0,
    }));
    q.push_move(100, 200);
    q.request_shutdown();
    assert!(q.pop_next().is_none());
}

#[test]
fn explicit_bounds_recompute_last_mouse_physical_and_map_bottom_right() {
    let mut state = WorkerState::new();
    state.last_mouse = Some((65535, 65535, 0, 0));
    let explicit = Bounds {
        origin_x: 0.0,
        origin_y: 0.0,
        width: 2560,
        height: 1440,
    };
    state.bounds.set_explicit(explicit);
    state.apply_bounds_side_effects(explicit);
    assert_eq!(state.last_mouse, Some((65535, 65535, 2560, 1440)));
    assert_eq!(state.to_physical(65535, 65535), (2560, 1440));
    // 显式后 1 s 节流窗口外也不会被探测覆盖
    state.refresh_implicit_bounds();
    assert_eq!(state.bounds.current(), explicit);
}
