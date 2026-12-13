//! S1 本地标题栏拖动状态机与 XAML 命中区外置单元测试（覆盖 G05 / G06 / R07 / R08）。

use std::sync::{Arc, Mutex};

use super::machine::{
    cancel_for_hwnd, cancel_for_window_gen, is_window_gen_active, next_window_gen,
    register_machine, unregister_hwnd, unregister_window_gen, CaptureOutcome, DragPhase,
    MaximizedRestoreOutcome, MaximizedRestorePlan, MoveDecision, ScreenPoint, TitleDragMachine,
    WindowRect, MAXIMIZED_DRAG_THRESHOLD_PX,
};

fn start_active(
    machine: &mut TitleDragMachine,
    pointer_id: u32,
    cursor: (i32, i32),
    win: (i32, i32),
) -> u64 {
    let seq = machine.begin_capture(pointer_id).expect("begin_capture");
    let outcome = machine.finish_capture(
        pointer_id,
        seq,
        true,
        true,
        Some(ScreenPoint {
            x: cursor.0,
            y: cursor.1,
        }),
        Some(win),
    );
    assert_eq!(outcome, CaptureOutcome::Activated);
    seq
}

#[test]
fn session_drag_region_xaml_is_hit_testable_transparent_grid() {
    let xaml = include_str!("../assets/session_window.xaml");
    let grid_line = xaml
        .lines()
        .find(|line| line.contains("x:Name=\"SessionDragRegion\""))
        .expect("SessionDragRegion 必须存在");
    assert!(
        grid_line.contains("Background=\"Transparent\""),
        "SessionDragRegion 缺少 Background=\"Transparent\"：{grid_line}"
    );
    assert!(
        !grid_line.contains("Margin=\"12,0,0,0\""),
        "左侧 12 DIP 留白应移至左侧内容容器而非 SessionDragRegion：{grid_line}"
    );
    assert!(
        xaml.contains(
            "<StackPanel Orientation=\"Horizontal\" Spacing=\"8\" VerticalAlignment=\"Center\" Margin=\"12,0,0,0\">"
        ),
        "左侧内容容器应保留 Margin=\"12,0,0,0\""
    );
}

#[test]
fn normal_drag_moves_and_stops_immediately_on_release() {
    let mut m = TitleDragMachine::new(1);
    assert_eq!(m.window_gen(), 1);
    let seq = start_active(&mut m, 7, (300, 100), (200, 80));

    let MoveDecision::Continue(st) = m.evaluate_move(7, true) else {
        panic!("expected Continue");
    };
    assert_eq!(st.press_seq, seq);
    assert_eq!(
        m.prepare_normal_move(7, seq, ScreenPoint { x: 350, y: 140 }),
        Some((250, 120))
    );
    assert_eq!(
        m.prepare_normal_move(7, seq, ScreenPoint { x: 350, y: 140 }),
        None
    );

    assert!(m.on_pointer_released(7));
    assert_eq!(m.phase(), DragPhase::Idle);
    assert_eq!(m.evaluate_move(7, true), MoveDecision::Ignore);
    assert_eq!(
        m.prepare_normal_move(7, seq, ScreenPoint { x: 400, y: 200 }),
        None
    );
}

#[test]
fn capture_failure_reentrant_cancel_and_same_pointer_supersede() {
    let mut m = TitleDragMachine::new(2);
    let seq1 = m.begin_capture(1).unwrap();
    assert_eq!(
        m.finish_capture(
            1,
            seq1,
            false,
            true,
            Some(ScreenPoint { x: 10, y: 10 }),
            Some((0, 0)),
        ),
        CaptureOutcome::Ignored
    );
    assert_eq!(m.phase(), DragPhase::Idle);

    // CapturePointer 返回 true 之前，同步重入取消（如 WA_INACTIVE / PointerCaptureLost）
    let seq2 = m.begin_capture(1).unwrap();
    assert!(m.cancel_all());
    assert_eq!(
        m.finish_capture(
            1,
            seq2,
            true,
            true,
            Some(ScreenPoint { x: 10, y: 10 }),
            Some((0, 0)),
        ),
        CaptureOutcome::ReleaseStaleCapture
    );
    assert_eq!(m.phase(), DragPhase::Idle);

    // CapturePointer 期间被同指针更新一次按压接管：旧 seq3 返回时绝不能释放新 seq4 的捕获
    let seq3 = m.begin_capture(1).unwrap();
    let seq4 = start_active(&mut m, 1, (20, 20), (10, 10));
    assert_ne!(seq3, seq4);
    assert_eq!(
        m.finish_capture(
            1,
            seq3,
            true,
            true,
            Some(ScreenPoint { x: 10, y: 10 }),
            Some((0, 0)),
        ),
        CaptureOutcome::Ignored
    );
    assert!(matches!(m.phase(), DragPhase::Active(a) if a.press_seq == seq4));
}

#[test]
fn maximized_jitter_within_threshold_never_restores_or_falls_through() {
    let mut m = TitleDragMachine::new(3);
    let seq = start_active(&mut m, 5, (500, 20), (0, 0));
    let max_rect = WindowRect {
        left: 0,
        top: 0,
        right: 1920,
    };

    for (dx, dy) in [(0i32, 0i32), (1, 0), (2, 2), (-2, 2), (4, 0), (0, -4)] {
        assert!(dx.abs() + dy.abs() <= MAXIMIZED_DRAG_THRESHOLD_PX);
        let plan = m.begin_maximized_restore(
            5,
            seq,
            ScreenPoint {
                x: 500 + dx,
                y: 20 + dy,
            },
            max_rect,
        );
        assert_eq!(plan, MaximizedRestorePlan::BelowThreshold);
        assert!(matches!(m.phase(), DragPhase::Active(a) if !a.restoring_maximized));
    }

    let plan = m.begin_maximized_restore(5, seq, ScreenPoint { x: 503, y: 22 }, max_rect);
    let MaximizedRestorePlan::PerformRestore { ratio, offset_y } = plan else {
        panic!("expected PerformRestore");
    };
    assert!((ratio - (503.0 / 1920.0)).abs() < 1e-6);
    assert_eq!(offset_y, 22);

    // 还原期间重入 PointerMoved 必须忽略
    assert_eq!(m.evaluate_move(5, true), MoveDecision::Ignore);
    assert_eq!(
        m.prepare_normal_move(5, seq, ScreenPoint { x: 600, y: 100 }),
        None
    );

    let outcome = m.finish_maximized_restore(
        5,
        seq,
        true,
        false,
        true,
        Some(WindowRect {
            left: 100,
            top: 100,
            right: 1100,
        }),
        ScreenPoint { x: 503, y: 22 },
        ratio,
        offset_y,
    );
    let expected_x = 503 - (1000.0 * ratio).round() as i32;
    assert_eq!(outcome, MaximizedRestoreOutcome::MoveTo(expected_x, 0));

    assert!(matches!(
        m.evaluate_move(5, true),
        MoveDecision::Continue(_)
    ));
    assert_eq!(
        m.prepare_normal_move(5, seq, ScreenPoint { x: 523, y: 42 }),
        Some((expected_x + 20, 20))
    );
}

#[test]
fn cancel_or_abort_during_maximized_restore_releases_capture_without_moving() {
    let max_rect = WindowRect {
        left: 0,
        top: 0,
        right: 1600,
    };

    // 情况 A：还原期间触发 PointerCaptureLost（捕获已丢失 → Ignored，不写回旧状态）
    let mut m1 = TitleDragMachine::new(4);
    let seq1 = start_active(&mut m1, 9, (400, 15), (0, 0));
    let MaximizedRestorePlan::PerformRestore { ratio, offset_y } =
        m1.begin_maximized_restore(9, seq1, ScreenPoint { x: 410, y: 15 }, max_rect)
    else {
        panic!("expected PerformRestore");
    };
    assert!(m1.on_pointer_canceled(Some(9)));
    assert_eq!(
        m1.finish_maximized_restore(
            9,
            seq1,
            true,
            false,
            true,
            Some(WindowRect {
                left: 50,
                top: 50,
                right: 1050,
            }),
            ScreenPoint { x: 410, y: 15 },
            ratio,
            offset_y,
        ),
        MaximizedRestoreOutcome::Ignored
    );
    assert_eq!(m1.phase(), DragPhase::Idle);

    // 情况 B：还原期间触发 WM_ACTIVATE(WA_INACTIVE)（cancel_all → 立刻要求释放残留捕获）
    let mut m2 = TitleDragMachine::new(5);
    let seq2 = start_active(&mut m2, 9, (400, 15), (0, 0));
    let MaximizedRestorePlan::PerformRestore { ratio, offset_y } =
        m2.begin_maximized_restore(9, seq2, ScreenPoint { x: 410, y: 15 }, max_rect)
    else {
        panic!("expected PerformRestore");
    };
    assert!(m2.cancel_all());
    assert_eq!(
        m2.finish_maximized_restore(
            9,
            seq2,
            true,
            false,
            true,
            Some(WindowRect {
                left: 50,
                top: 50,
                right: 1050,
            }),
            ScreenPoint { x: 410, y: 15 },
            ratio,
            offset_y,
        ),
        MaximizedRestoreOutcome::ReleaseCapture
    );
    assert_eq!(m2.phase(), DragPhase::Idle);

    // 情况 C：ShowWindow 返回后窗口仍最大化或左键已释放 → 要求释放捕获，绝不泄漏
    let mut m3 = TitleDragMachine::new(6);
    let seq3 = start_active(&mut m3, 3, (400, 15), (0, 0));
    let MaximizedRestorePlan::PerformRestore { ratio, offset_y } =
        m3.begin_maximized_restore(3, seq3, ScreenPoint { x: 410, y: 15 }, max_rect)
    else {
        panic!("expected PerformRestore");
    };
    assert_eq!(
        m3.finish_maximized_restore(
            3,
            seq3,
            true,
            true,
            true,
            Some(max_rect),
            ScreenPoint { x: 410, y: 15 },
            ratio,
            offset_y,
        ),
        MaximizedRestoreOutcome::ReleaseCapture
    );
    assert_eq!(m3.phase(), DragPhase::Idle);
    // 再次按下可干净重新拖动
    let seq4 = start_active(&mut m3, 3, (420, 30), (100, 100));
    assert_eq!(
        m3.prepare_normal_move(3, seq4, ScreenPoint { x: 430, y: 40 }),
        Some((110, 110))
    );
}

#[test]
fn other_pointer_cannot_hijack_or_cancel_active_drag() {
    let mut m = TitleDragMachine::new(7);
    let seq = start_active(&mut m, 11, (200, 50), (100, 40));

    assert_eq!(m.begin_capture(22), None);
    assert_eq!(m.evaluate_move(22, true), MoveDecision::Ignore);
    assert!(!m.on_pointer_released(22));
    assert!(!m.on_pointer_canceled(Some(22)));

    assert!(matches!(
        m.evaluate_move(11, true),
        MoveDecision::Continue(_)
    ));
    assert_eq!(
        m.prepare_normal_move(11, seq, ScreenPoint { x: 240, y: 70 }),
        Some((140, 60))
    );
}

#[test]
fn destroyed_window_gen_permanently_rejects_old_callbacks_even_if_hwnd_reused() {
    let hwnd_a = 0x2001_isize;
    let hwnd_b = 0x2002_isize;
    let gen_a1 = next_window_gen();
    let gen_b1 = next_window_gen();

    let ma1 = Arc::new(Mutex::new(TitleDragMachine::new(gen_a1)));
    let mb1 = Arc::new(Mutex::new(TitleDragMachine::new(gen_b1)));
    register_machine(hwnd_a, &ma1);
    register_machine(hwnd_b, &mb1);
    assert!(is_window_gen_active(hwnd_a, gen_a1));

    start_active(&mut ma1.lock().unwrap(), 1, (100, 100), (10, 10));
    start_active(&mut mb1.lock().unwrap(), 2, (200, 200), (20, 20));

    // 仅失活 hwnd_a：hwnd_b 不受影响
    cancel_for_hwnd(hwnd_a);
    assert_eq!(ma1.lock().unwrap().phase(), DragPhase::Idle);
    assert!(matches!(mb1.lock().unwrap().phase(), DragPhase::Active(_)));

    // 销毁 gen_a1 并用同一 HWND 数值重建 gen_a2
    unregister_window_gen(hwnd_a, gen_a1);
    assert!(!is_window_gen_active(hwnd_a, gen_a1));
    assert!(ma1.lock().unwrap().is_destroyed());
    // 旧代次机器永久拒绝新拖动
    assert_eq!(ma1.lock().unwrap().begin_capture(1), None);

    let gen_a2 = next_window_gen();
    let ma2 = Arc::new(Mutex::new(TitleDragMachine::new(gen_a2)));
    register_machine(hwnd_a, &ma2);
    assert!(is_window_gen_active(hwnd_a, gen_a2));
    start_active(&mut ma2.lock().unwrap(), 3, (150, 150), (30, 30));

    // 旧代次的 cancel / unregister 绝不能误伤同 HWND 的新代次
    cancel_for_window_gen(hwnd_a, gen_a1);
    unregister_window_gen(hwnd_a, gen_a1);
    assert!(is_window_gen_active(hwnd_a, gen_a2));
    assert!(matches!(ma2.lock().unwrap().phase(), DragPhase::Active(_)));

    unregister_hwnd(hwnd_a);
    unregister_hwnd(hwnd_b);
    assert!(!is_window_gen_active(hwnd_a, gen_a2));
    assert!(ma2.lock().unwrap().is_destroyed());
}
