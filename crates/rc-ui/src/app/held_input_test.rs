use rc_input::batch::modifier_bits as wire_mod;
use rc_input::InputEvent;

use super::{
    modifier_bit8_for_scancode, normalize_win_scancode, shortcut_exceptions_to_mask,
    DesktopHeldInputState, EXC_ALT_F4, EXC_ALT_TAB, EXC_CTRL_SHIFT_ESC, EXC_WIN_D, EXC_WIN_L,
    EXC_WIN_R, EXC_WIN_SPACE, EXC_WIN_TAB, MOD_BIT_LALT, MOD_BIT_LCTRL, MOD_BIT_LGUI,
    MOD_BIT_LSHIFT, MOD_BIT_RALT, MOD_BIT_RCTRL, MOD_BIT_RGUI, MOD_BIT_RSHIFT,
};
use crate::app::held_input::is_paste_key_chord;

#[test]
fn modifier_bits_match_rc_input_wire_protocol_exactly() {
    assert_eq!(MOD_BIT_LCTRL, wire_mod::LEFT_CTRL);
    assert_eq!(MOD_BIT_LSHIFT, wire_mod::LEFT_SHIFT);
    assert_eq!(MOD_BIT_LALT, wire_mod::LEFT_ALT);
    assert_eq!(MOD_BIT_LGUI, wire_mod::LEFT_GUI);
    assert_eq!(MOD_BIT_RCTRL, wire_mod::RIGHT_CTRL);
    assert_eq!(MOD_BIT_RSHIFT, wire_mod::RIGHT_SHIFT);
    assert_eq!(MOD_BIT_RALT, wire_mod::RIGHT_ALT);
    assert_eq!(MOD_BIT_RGUI, wire_mod::RIGHT_GUI);

    assert_eq!(modifier_bit8_for_scancode(0x001D), wire_mod::LEFT_CTRL);
    assert_eq!(modifier_bit8_for_scancode(0x002A), wire_mod::LEFT_SHIFT);
    assert_eq!(modifier_bit8_for_scancode(0x0038), wire_mod::LEFT_ALT);
    assert_eq!(modifier_bit8_for_scancode(0xE05B), wire_mod::LEFT_GUI);
    assert_eq!(modifier_bit8_for_scancode(0xE01D), wire_mod::RIGHT_CTRL);
    assert_eq!(modifier_bit8_for_scancode(0x0036), wire_mod::RIGHT_SHIFT);
    assert_eq!(modifier_bit8_for_scancode(0xE038), wire_mod::RIGHT_ALT);
    assert_eq!(modifier_bit8_for_scancode(0xE05C), wire_mod::RIGHT_GUI);
}

#[test]
fn normalize_win_scancode_handles_numlock_pause_shift_numpad_and_lr_modifiers() {
    // NumLock 统一为 0x0045（即使 Windows 设了 extended=1）
    assert_eq!(normalize_win_scancode(0x90, 0x45, true), 0x0045);
    assert_eq!(normalize_win_scancode(0x90, 0x00, false), 0x0045);
    // Pause (0x13) 不会错变成 E045
    assert_eq!(normalize_win_scancode(0x13, 0x45, false), 0x0045);
    // Shift+Numpad 产生的伪扩展码 0xE02A 必须剥离 E0 归为 0x002A
    assert_eq!(normalize_win_scancode(0x10, 0x2A, true), 0x002A);
    assert_eq!(normalize_win_scancode(0xA0, 0x2A, true), 0x002A);
    // 右 Shift（不论 generic VK_SHIFT + 0x36 或合成 VK_RSHIFT + 0x00 或带 extended）统一 0x0036
    assert_eq!(normalize_win_scancode(0x10, 0x36, false), 0x0036);
    assert_eq!(normalize_win_scancode(0xA1, 0x00, false), 0x0036);
    assert_eq!(normalize_win_scancode(0xA1, 0x36, true), 0x0036);
    // 左右 Ctrl / Alt（兼顾 WM_KEYDOWN generic VK 与 WH_KEYBOARD_LL 左右 VK）
    assert_eq!(normalize_win_scancode(0x11, 0x1D, false), 0x001D);
    assert_eq!(normalize_win_scancode(0x11, 0x1D, true), 0xE01D);
    assert_eq!(normalize_win_scancode(0xA2, 0x1D, false), 0x001D);
    assert_eq!(normalize_win_scancode(0xA3, 0x1D, true), 0xE01D);
    assert_eq!(normalize_win_scancode(0x12, 0x38, false), 0x0038);
    assert_eq!(normalize_win_scancode(0x12, 0x38, true), 0xE038);
    assert_eq!(normalize_win_scancode(0xA4, 0x38, false), 0x0038);
    assert_eq!(normalize_win_scancode(0xA5, 0x38, true), 0xE038);
    // 左右 Win
    assert_eq!(normalize_win_scancode(0x5B, 0x5B, true), 0xE05B);
    assert_eq!(normalize_win_scancode(0x5C, 0x5C, true), 0xE05C);
    // 非 ANSI OEM 硬件扫描码直通保留
    assert_eq!(normalize_win_scancode(0xE2, 0x56, false), 0x0056);
    assert_eq!(normalize_win_scancode(0x00, 0x00, false), 0);
}

#[test]
fn desktop_held_state_tracks_lr_modifiers_independently_and_drains_lifo() {
    let mut st = DesktopHeldInputState::default();

    // 左右 Shift 同按，松左 Shift 后右 Shift 必须保持置位
    assert!(st.record_down(0x002A)); // LShift
    assert!(!st.record_down(0x002A)); // 修饰键重复按下必须去重
    assert!(st.record_down(0x0036)); // RShift
    assert_eq!(st.modifier_bits_8(), MOD_BIT_LSHIFT | MOD_BIT_RSHIFT);
    assert_eq!(st.shortcut_mod_bits_4(), 2);

    st.record_up(0x002A);
    assert_eq!(st.modifier_bits_8(), MOD_BIT_RSHIFT);
    assert_eq!(st.shortcut_mod_bits_4(), 2);

    // 按 LCtrl + KeyA + KeyB（普通键自动重复允许转发且不重复入表）
    assert!(st.record_down(0x001D)); // LCtrl
    assert!(st.record_down(0x001E)); // A
    assert!(st.record_down(0x001E)); // A auto-repeat allowed
    assert!(st.record_down(0x0030)); // B
    assert!(st.record_down(rc_input::KEY_SCANCODE_CAPS_LOCK)); // CapsLock 不入表

    let drained = st.drain_release_events();
    assert_eq!(
        drained,
        vec![
            InputEvent::Key {
                scancode: 0x0030,
                pressed: false,
                modifiers: MOD_BIT_RSHIFT | MOD_BIT_LCTRL,
            },
            InputEvent::Key {
                scancode: 0x001E,
                pressed: false,
                modifiers: MOD_BIT_RSHIFT | MOD_BIT_LCTRL,
            },
            InputEvent::Key {
                scancode: 0x001D,
                pressed: false,
                modifiers: MOD_BIT_RSHIFT,
            },
            InputEvent::Key {
                scancode: 0x0036,
                pressed: false,
                modifiers: 0,
            },
        ]
    );
    assert_eq!(st.modifier_bits_8(), 0);
    assert!(st.drain_release_events().is_empty());
}

#[test]
fn shortcut_exceptions_mask_maps_all_eight_catalog_entries() {
    let all: Vec<String> = [
        "alt+tab",
        "win+tab",
        "win+d",
        "win+l",
        "alt+f4",
        "win+r",
        "ctrl+shift+escape",
        "win+space",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let mask = shortcut_exceptions_to_mask(&all);
    assert_eq!(
        mask,
        EXC_ALT_TAB
            | EXC_WIN_TAB
            | EXC_WIN_D
            | EXC_WIN_L
            | EXC_ALT_F4
            | EXC_WIN_R
            | EXC_CTRL_SHIFT_ESC
            | EXC_WIN_SPACE
    );
    assert_eq!(
        shortcut_exceptions_to_mask(&["meta+keyd".into(), "META+SPACE".into()]),
        EXC_WIN_D | EXC_WIN_SPACE
    );
}

#[test]
fn paste_key_chord_matches_ctrl_v_cmd_v_and_shift_insert_only() {
    assert!(is_paste_key_chord(0x002F, MOD_BIT_LCTRL));
    assert!(is_paste_key_chord(0x002F, MOD_BIT_RCTRL));
    assert!(is_paste_key_chord(0x002F, MOD_BIT_LGUI));
    assert!(is_paste_key_chord(0x002F, MOD_BIT_LCTRL | MOD_BIT_LSHIFT));
    assert!(is_paste_key_chord(0xE052, MOD_BIT_LSHIFT));
    assert!(is_paste_key_chord(0xE052, MOD_BIT_RSHIFT));

    assert!(!is_paste_key_chord(0x002F, 0));
    assert!(!is_paste_key_chord(0x002F, MOD_BIT_LCTRL | MOD_BIT_LALT));
    assert!(!is_paste_key_chord(0xE052, MOD_BIT_LCTRL | MOD_BIT_LSHIFT));
    assert!(!is_paste_key_chord(0x002E, MOD_BIT_LCTRL)); // Ctrl+C
}
