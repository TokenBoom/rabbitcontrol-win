use windows::Win32::UI::Input::KeyboardAndMouse::{
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_WHEEL, VK_CAPITAL, VK_NUMLOCK,
};

use super::*;
use crate::worker::{key_input, lock_flip_inputs, mouse_input, WHEEL_DELTA};

#[test]
fn key_input_encodes_extended_and_up_flags() {
    let down = key_input(0x1D, true);
    let ki = unsafe { &down.Anonymous.ki };
    assert_eq!(ki.wScan, 0x1D);
    assert_eq!(ki.dwFlags.0, KEYEVENTF_SCANCODE.0);

    let ext_down = key_input(0xE01D, true);
    let ki = unsafe { &ext_down.Anonymous.ki };
    assert_eq!(ki.wScan, 0x1D);
    assert_eq!(ki.dwFlags.0, KEYEVENTF_SCANCODE.0 | KEYEVENTF_EXTENDEDKEY.0);

    let up = key_input(0x2A, false);
    let ki = unsafe { &up.Anonymous.ki };
    assert_eq!(ki.dwFlags.0, KEYEVENTF_SCANCODE.0 | KEYEVENTF_KEYUP.0);
}

#[test]
fn wheel_multiplies_wheel_delta() {
    let flag = MOUSEEVENTF_WHEEL.0;
    let inputs = vec![mouse_input(flag, 2 * WHEEL_DELTA, 0, 0)];
    let mi = unsafe { &inputs[0].Anonymous.mi };
    assert_eq!(mi.mouseData, 2 * WHEEL_DELTA as u32);
    assert_eq!(mi.dwFlags.0, MOUSEEVENTF_WHEEL.0);
    let h = mouse_input(MOUSEEVENTF_HWHEEL.0, -WHEEL_DELTA, 0, 0);
    assert_eq!(unsafe { h.Anonymous.mi.dwFlags.0 }, MOUSEEVENTF_HWHEEL.0);
}

#[test]
fn lock_flip_inputs_encodes_vk_scan_and_extended_flags() {
    let caps = lock_flip_inputs(VK_CAPITAL.0, 0x3A, false);
    assert_eq!(caps.len(), 2);
    let (down, up) = (unsafe { &caps[0].Anonymous.ki }, unsafe {
        &caps[1].Anonymous.ki
    });
    assert_eq!(down.wVk.0, VK_CAPITAL.0);
    assert_eq!(down.wScan, 0x3A);
    assert_eq!(down.dwFlags.0, 0);
    assert_eq!(up.dwFlags.0, KEYEVENTF_KEYUP.0);

    let num = lock_flip_inputs(VK_NUMLOCK.0, 0x45, true);
    let down = unsafe { &num[0].Anonymous.ki };
    assert_eq!(down.dwFlags.0, KEYEVENTF_EXTENDEDKEY.0);
}

#[test]
fn sync_lock_state_without_requests_only_reports_state_and_drops_worker_cleanly() {
    let mut bridge = InputBridge::for_main_display().expect("注入桥");
    let state = bridge
        .sync_lock_state(None, None, None)
        .expect("只读同步不应失败")
        .expect("应返回状态快照");
    let snap = rc_win32core::keyboard::keyboard_lock_state();
    assert_eq!(state.caps_lock, snap.caps_lock);
    assert_eq!(state.num_lock, snap.num_lock);
    assert_eq!(state.scroll_lock, snap.scroll_lock);
    drop(bridge);
}

#[test]
fn build_unicode_inputs_encodes_ascii_cjk_and_surrogate_pair() {
    let inputs = build_unicode_inputs("A中😀");
    assert_eq!(inputs.len(), 8);
    let units: Vec<(u16, u32)> = inputs
        .iter()
        .map(|inp| unsafe { (inp.Anonymous.ki.wScan, inp.Anonymous.ki.dwFlags.0) })
        .collect();
    let down = KEYEVENTF_UNICODE.0;
    let up = KEYEVENTF_UNICODE.0 | KEYEVENTF_KEYUP.0;
    assert_eq!(
        units,
        vec![
            ('A' as u16, down),
            ('A' as u16, up),
            ('中' as u16, down),
            ('中' as u16, up),
            (0xD83D, down),
            (0xD83D, up),
            (0xDE00, down),
            (0xDE00, up),
        ]
    );
}
