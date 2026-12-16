use rc_input::batch::modifier_bits as wire_mod;
use rc_input::{InputEvent, MouseButton};

use super::WindowHeldTracker;

#[test]
fn window_held_tracker_emits_real_8bit_modifiers_and_drains_lifo_per_window() {
    let mut tracker = WindowHeldTracker::default();

    // 窗口 10：LCtrl + RShift + KeyC + Left + X1
    assert_eq!(
        tracker.record_key_down(10, 0x001D),
        Some(InputEvent::Key {
            scancode: 0x001D,
            pressed: true,
            modifiers: wire_mod::LEFT_CTRL,
        })
    );
    // 修饰键重复按下必须去重
    assert_eq!(tracker.record_key_down(10, 0x001D), None);
    assert_eq!(
        tracker.record_key_down(10, 0x0036),
        Some(InputEvent::Key {
            scancode: 0x0036,
            pressed: true,
            modifiers: wire_mod::LEFT_CTRL | wire_mod::RIGHT_SHIFT,
        })
    );
    assert_eq!(
        tracker.record_key_down(10, 0x002E), // C
        Some(InputEvent::Key {
            scancode: 0x002E,
            pressed: true,
            modifiers: wire_mod::LEFT_CTRL | wire_mod::RIGHT_SHIFT,
        })
    );
    assert_eq!(
        tracker.record_button_down(10, MouseButton::Left),
        InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        }
    );
    assert_eq!(
        tracker.record_button_down(10, MouseButton::X1),
        InputEvent::MouseButton {
            button: MouseButton::X1,
            pressed: true,
        }
    );

    // 窗口 20 独立状态
    assert!(tracker.record_key_down(20, 0x001E).is_some()); // A
    assert_eq!(tracker.tracked_window_count(), 2);

    // WM_CAPTURECHANGED 仅排空窗口 10 的鼠标键（LIFO），键盘完整保留
    assert_eq!(
        tracker.drain_window_buttons(10),
        vec![
            InputEvent::MouseButton {
                button: MouseButton::X1,
                pressed: false,
            },
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            },
        ]
    );
    // 孤立鼠标松键被拦截
    assert_eq!(tracker.record_button_up(10, MouseButton::Left), None);

    // 窗口 10 失焦全释放：普通键 C → RShift → LCtrl，修饰位逐键递减
    assert_eq!(
        tracker.drain_window_all(10),
        vec![
            InputEvent::Key {
                scancode: 0x002E,
                pressed: false,
                modifiers: wire_mod::LEFT_CTRL | wire_mod::RIGHT_SHIFT,
            },
            InputEvent::Key {
                scancode: 0x0036,
                pressed: false,
                modifiers: wire_mod::LEFT_CTRL,
            },
            InputEvent::Key {
                scancode: 0x001D,
                pressed: false,
                modifiers: 0,
            },
        ]
    );
    // 窗口 10 空条目必须已裁剪，不影响窗口 20
    assert_eq!(tracker.tracked_window_count(), 1);
    assert_eq!(
        tracker.drain_all(),
        vec![(
            20,
            vec![InputEvent::Key {
                scancode: 0x001E,
                pressed: false,
                modifiers: 0,
            }]
        )]
    );
    assert_eq!(tracker.tracked_window_count(), 0);
}

#[test]
fn window_held_tracker_handles_lock_keys_and_orphan_keyups_without_leaking_entries() {
    let mut tracker = WindowHeldTracker::default();

    // CapsLock 不入表，按完后 tracked_window_count 保持 0
    assert_eq!(
        tracker.record_key_down(7, rc_input::KEY_SCANCODE_CAPS_LOCK),
        Some(InputEvent::Key {
            scancode: rc_input::KEY_SCANCODE_CAPS_LOCK,
            pressed: true,
            modifiers: 0,
        })
    );
    assert_eq!(tracker.tracked_window_count(), 0);
    // 可控时放行锁存键 KeyUp，不可控时拦下
    assert!(tracker
        .record_key_up(7, rc_input::KEY_SCANCODE_CAPS_LOCK, true)
        .is_some());
    assert!(tracker
        .record_key_up(7, rc_input::KEY_SCANCODE_CAPS_LOCK, false)
        .is_none());

    // 未按过的普通键 KeyUp 必须忽略
    assert_eq!(tracker.record_key_up(7, 0x001E, true), None);
    assert_eq!(tracker.tracked_window_count(), 0);
}
