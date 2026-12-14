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

#[test]
fn t7_queue_fifo_bounds_key_repeat_and_full_queue_switching() {
    let mut q = InputQueue::default();
    let t0 = Instant::now();

    // 移动合并 -> 像素滚轮过滤 -> 按钮重置 -> 空闲起手纯横首条放行
    assert!(q.enqueue_batch(
        &[
            InputEvent::MouseMove { x: 10, y: 10 },
            InputEvent::MouseMove { x: 20, y: 20 },
            InputEvent::MouseWheelPixel { dx: -5, dy: -40 },
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
            InputEvent::MouseWheelPixel { dx: 1, dy: 0 },
        ],
        Some(t0),
    ));

    assert!(matches!(
        q.pop_next(),
        Some(WorkerCmd::Inject(InputEvent::MouseMove { x: 20, y: 20 }))
    ));
    assert!(matches!(
        q.pop_next(),
        Some(WorkerCmd::Inject(InputEvent::MouseWheelPixel {
            dx: 0,
            dy: -40
        }))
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
        Some(WorkerCmd::Inject(InputEvent::MouseWheelPixel {
            dx: 1,
            dy: 0
        }))
    ));
    assert!(q.pop_next().is_none());

    // 重复相同边界、Sync 与普通移动不重置方向；变化边界与显式 reset_wheel_axis 重置方向
    let t1 = t0 + Duration::from_millis(8);
    assert!(q.push_screen_bounds(0.0, 0.0, 1920, 1080));
    let _ = q.pop_next(); // SetScreenBounds
    assert!(q.enqueue_batch(&[InputEvent::MouseWheelPixel { dx: 0, dy: -40 }], Some(t1)));
    let _ = q.pop_next();
    assert!(!q.push_screen_bounds(0.0, 0.0, 1920, 1080));
    assert!(!q.enqueue_batch(&[InputEvent::Sync], Some(t1)));
    assert!(q.enqueue_batch(&[InputEvent::MouseMove { x: 30, y: 40 }], Some(t1)));
    // 仍在 Vertical 态：孤立 (-1, 0) 被抑制且不唤醒（返回 false）
    assert!(!q.enqueue_batch(
        &[InputEvent::MouseWheelPixel { dx: -1, dy: 0 }],
        Some(t1 + Duration::from_millis(8))
    ));
    // 真实边界变化立即重置为空闲：随后 (1, 0) 首条放行
    assert!(q.push_screen_bounds(100.0, 0.0, 1920, 1080));
    let _ = q.pop_next(); // flushed MouseMove
    let _ = q.pop_next(); // SetScreenBounds
    assert!(q.enqueue_batch(
        &[InputEvent::MouseWheelPixel { dx: 1, dy: 0 }],
        Some(t1 + Duration::from_millis(16))
    ));
    assert!(matches!(
        q.pop_next(),
        Some(WorkerCmd::Inject(InputEvent::MouseWheelPixel {
            dx: 1,
            dy: 0
        }))
    ));

    // 同矩形不同窗口：显式 reset_wheel_axis() 隔离手势
    assert!(q.enqueue_batch(
        &[InputEvent::MouseWheelPixel { dx: 0, dy: -40 }],
        Some(t1 + Duration::from_millis(24))
    ));
    let _ = q.pop_next();
    q.reset_wheel_axis();
    assert!(q.enqueue_batch(
        &[InputEvent::MouseWheelPixel { dx: 1, dy: 0 }],
        Some(t1 + Duration::from_millis(32))
    ));
    assert!(matches!(
        q.pop_next(),
        Some(WorkerCmd::Inject(InputEvent::MouseWheelPixel {
            dx: 1,
            dy: 0
        }))
    ));

    // SyncLockState 不重置像素滚轮态；InjectUnicode 重置像素滚轮态
    q.reset_wheel_axis();
    let t_sync = t1 + Duration::from_millis(36);
    assert!(q.enqueue_batch(
        &[InputEvent::MouseWheelPixel { dx: 0, dy: -40 }],
        Some(t_sync),
    ));
    let _ = q.pop_next();
    let (lock_tx, _lock_rx) = mpsc::sync_channel(1);
    q.push_sync_lock_state(None, None, None, lock_tx);
    let _ = q.pop_next();
    // 仍在 Vertical 态：孤立 (-1, 0) 被抑制
    assert!(!q.enqueue_batch(
        &[InputEvent::MouseWheelPixel { dx: -1, dy: 0 }],
        Some(t_sync + Duration::from_millis(4)),
    ));
    let (uni_tx, _uni_rx) = mpsc::sync_channel(1);
    q.push_unicode("中".to_string(), uni_tx);
    let _ = q.pop_next();
    // InjectUnicode 已重置为空闲：随后 (1, 0) 首条立即放行
    assert!(q.enqueue_batch(
        &[InputEvent::MouseWheelPixel { dx: 1, dy: 0 }],
        Some(t_sync + Duration::from_millis(8)),
    ));
    assert!(matches!(
        q.pop_next(),
        Some(WorkerCmd::Inject(InputEvent::MouseWheelPixel {
            dx: 1,
            dy: 0
        }))
    ));

    // 按键自动连发与按键抬起不误重置主轴；新键按下才重置
    q.reset_wheel_axis();
    let t2 = t1 + Duration::from_millis(40);
    assert!(q.enqueue_batch(
        &[
            InputEvent::Key {
                scancode: 0x39, // Space 按下
                pressed: true,
                modifiers: 0,
            },
            InputEvent::MouseWheelPixel { dx: 0, dy: -40 },
            InputEvent::Key {
                scancode: 0x39, // OS 自动连发
                pressed: true,
                modifiers: 0,
            },
            InputEvent::MouseWheelPixel { dx: -1, dy: 0 }, // 仍在 Vertical -> 抑制
            InputEvent::Key {
                scancode: 0x39, // 抬起不重置
                pressed: false,
                modifiers: 0,
            },
            InputEvent::MouseWheelPixel { dx: -5, dy: -20 }, // 仍在 Vertical -> 过滤 X
        ],
        Some(t2),
    ));
    let mut drained = Vec::new();
    while let Some(cmd) = q.pop_next() {
        if let WorkerCmd::Inject(ev) = cmd {
            drained.push(ev);
        }
    }
    assert_eq!(
        drained,
        vec![
            InputEvent::Key {
                scancode: 0x39,
                pressed: true,
                modifiers: 0,
            },
            InputEvent::MouseWheelPixel { dx: 0, dy: -40 },
            InputEvent::Key {
                scancode: 0x39,
                pressed: true,
                modifiers: 0,
            },
            InputEvent::Key {
                scancode: 0x39,
                pressed: false,
                modifiers: 0,
            },
            InputEvent::MouseWheelPixel { dx: 0, dy: -20 },
        ]
    );

    // 满队列（64）背压下转向不得死锁
    q.reset_wheel_axis();
    let t3 = t2 + Duration::from_millis(40);
    for i in 0..70u64 {
        assert!(q.enqueue_batch(
            &[InputEvent::MouseWheelPixel { dx: -2, dy: -40 }],
            Some(t3 + Duration::from_millis(i)),
        ));
    }
    // 队列此时保持满载 64；连续注入 2 条中等横向转向 (9, -5)，第 2 条必须切到横向 (9, 0)
    assert!(q.enqueue_batch(
        &[InputEvent::MouseWheelPixel { dx: 9, dy: -5 }],
        Some(t3 + Duration::from_millis(71)),
    ));
    assert!(q.enqueue_batch(
        &[InputEvent::MouseWheelPixel { dx: 9, dy: -5 }],
        Some(t3 + Duration::from_millis(72)),
    ));
    let mut last_two = Vec::new();
    while let Some(cmd) = q.pop_next() {
        if let WorkerCmd::Inject(ev) = cmd {
            last_two.push(ev);
        }
    }
    assert_eq!(last_two.len(), QUEUE_CAPACITY);
    assert_eq!(
        &last_two[last_two.len() - 2..],
        &[
            InputEvent::MouseWheelPixel { dx: 0, dy: -5 },
            InputEvent::MouseWheelPixel { dx: 9, dy: 0 },
        ]
    );

    // 停机后拒绝入队
    q.request_shutdown();
    assert!(!q.enqueue_batch(
        &[InputEvent::MouseWheelPixel { dx: 0, dy: -10 }],
        Some(t3 + Duration::from_millis(80)),
    ));
    assert!(q.pop_next().is_none());
}

#[test]
fn t8_and_t9_legacy_wheel_ctrl_scroll_and_helper_ipc_parity() {
    let mut q = InputQueue::default();
    let t0 = Instant::now();

    // 传统整格滚轮原样透传且清空像素滚轮状态
    assert!(q.enqueue_batch(
        &[
            InputEvent::MouseWheelPixel { dx: 0, dy: -40 },
            InputEvent::MouseWheel {
                delta: -2,
                horizontal: false,
            },
            InputEvent::MouseWheel {
                delta: 3,
                horizontal: true,
            },
            // 传统滚轮已重置像素状态：随后 (1, 0) 首条立刻放行
            InputEvent::MouseWheelPixel { dx: 1, dy: 0 },
        ],
        Some(t0),
    ));
    let mut out = Vec::new();
    while let Some(cmd) = q.pop_next() {
        if let WorkerCmd::Inject(ev) = cmd {
            out.push(ev);
        }
    }
    assert_eq!(
        out,
        vec![
            InputEvent::MouseWheelPixel { dx: 0, dy: -40 },
            InputEvent::MouseWheel {
                delta: -2,
                horizontal: false,
            },
            InputEvent::MouseWheel {
                delta: 3,
                horizontal: true,
            },
            InputEvent::MouseWheelPixel { dx: 1, dy: 0 },
        ]
    );

    // Ctrl + 纵向触控板缩放，松开 Ctrl 时惯性尾部 (-1, -1) 不泄漏横向
    q.reset_wheel_axis();
    let t1 = t0 + Duration::from_millis(200);
    assert!(q.enqueue_batch(
        &[
            InputEvent::Key {
                scancode: SCAN_LCTRL,
                pressed: true,
                modifiers: 0,
            },
            InputEvent::MouseWheelPixel { dx: -2, dy: -30 },
            InputEvent::Key {
                scancode: SCAN_LCTRL,
                pressed: false,
                modifiers: 0,
            },
            InputEvent::MouseWheelPixel { dx: -1, dy: -1 },
        ],
        Some(t1),
    ));
    let mut ctrl_out = Vec::new();
    while let Some(cmd) = q.pop_next() {
        if let WorkerCmd::Inject(ev) = cmd {
            ctrl_out.push(ev);
        }
    }
    assert_eq!(
        ctrl_out,
        vec![
            InputEvent::Key {
                scancode: SCAN_LCTRL,
                pressed: true,
                modifiers: 0,
            },
            InputEvent::MouseWheelPixel { dx: 0, dy: -30 },
            InputEvent::Key {
                scancode: SCAN_LCTRL,
                pressed: false,
                modifiers: 0,
            },
            InputEvent::MouseWheelPixel { dx: 0, dy: -1 },
        ]
    );

    // 普通路径与辅助进程路径消费同一份过滤结果，IPC 往返与水平符号仅转换一次
    let filtered = InputEvent::MouseWheelPixel {
        dx: i16::MIN,
        dy: 0,
    };
    let helper_ev = to_helper_event(&filtered).expect("helper event");
    let wire = rc_appcore::desktop_ipc::encode_input_events(&[helper_ev]);
    let decoded = rc_appcore::desktop_ipc::decode_input_events(&wire).expect("decode");
    assert_eq!(
        decoded,
        vec![HelperInputEvent::MouseWheelPixel {
            dx: i16::MIN,
            dy: 0
        }]
    );
    let hwheel = mouse_input(MOUSEEVENTF_HWHEEL.0, -i32::from(i16::MIN), 0, 0);
    assert_eq!(unsafe { hwheel.Anonymous.mi.mouseData }, 32768u32);
}
