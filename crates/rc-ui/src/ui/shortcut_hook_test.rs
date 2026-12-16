use windows58::Win32::UI::Input::KeyboardAndMouse::{
    VK_CAPITAL, VK_ESCAPE, VK_F4, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_RMENU, VK_RWIN,
    VK_TAB,
};

use crate::app::held_input::{EXC_ALT_F4, EXC_ALT_TAB, EXC_CTRL_SHIFT_ESC, EXC_WIN_L};

use super::{
    AsyncModifierSnapshot, HookAction, HookKeyEmit, HookKeyInput, HookTargetMode,
    ShortcutHookMachine, MAX_SWALLOWED_KEYS,
};

fn base_input(vk: u16, raw_scan: u16, pressed: bool) -> HookKeyInput {
    HookKeyInput {
        vk,
        raw_scan,
        is_extended: matches!(vk, x if x == VK_LWIN.0 || x == VK_RWIN.0 || x == VK_RMENU.0),
        pressed,
        injected: false,
        alt_down_flag: false,
        target_mode: Some(HookTargetMode::SessionWindow),
        send_system_shortcuts: true,
        exceptions_mask: 0,
        relative_lock_active: false,
        key_already_down_async: false,
        mods: AsyncModifierSnapshot::default(),
    }
}

#[test]
fn invariant1_llkhf_up_matches_before_all_focus_and_policy_gates() {
    let mut m = ShortcutHookMachine::default();

    // 按下 LWin：吞键并转发远端
    let down = m.process_key(base_input(VK_LWIN.0, 0x5B, true));
    assert!(down.swallow);
    assert_eq!(m.swallowed_len(), 1);
    assert!(m.has_swallowed_win());

    // 中途窗口失焦 + 关闭 send_system_shortcuts + 勾选例外：抬起仍必须优先配对吞净并补发 KeyUp
    let mut up_in = base_input(VK_LWIN.0, 0x5B, false);
    up_in.target_mode = None;
    up_in.send_system_shortcuts = false;
    up_in.exceptions_mask = EXC_WIN_L;
    let up = m.process_key(up_in);
    assert!(up.swallow);
    assert_eq!(m.swallowed_len(), 0);
    assert!(!m.has_swallowed_win());
    assert_eq!(
        up.actions,
        vec![HookAction::SendKeys {
            mode: HookTargetMode::SessionWindow,
            keys: vec![HookKeyEmit {
                vk: VK_LWIN.0,
                scancode: 0xE05B,
                pressed: false,
                was_key_down: false,
            }],
        }]
    );
}

#[test]
fn invariant1b_swallowed_key_repeat_never_leaks_to_os_when_modifier_or_focus_changes() {
    let mut m = ShortcutHookMachine::default();

    // Alt+Tab：按下 Tab 后先松开 Alt，再持续按住 Tab 触发自动连发
    let mut tab_down = base_input(VK_TAB.0, 0x0F, true);
    tab_down.alt_down_flag = true;
    tab_down.mods.lalt = true;
    assert!(m.process_key(tab_down).swallow);

    // 松开 Alt（放行给 OS + 远端兜底）
    let alt_up = m.process_key(base_input(VK_LMENU.0, 0x38, false));
    assert!(!alt_up.swallow);

    // 此时 alt_down == false，Tab 自动连发必须继续被吞（绝不能漏给 OS 后又在 Tab Up 时吞掉导致 OS 卡死 Tab）
    let tab_rep = m.process_key(base_input(VK_TAB.0, 0x0F, true));
    assert!(tab_rep.swallow);
    assert_eq!(tab_rep.actions.len(), 1);

    // 若中途失焦（target_mode = None），Tab 连发仍必须静默吞净且不再发给远端
    let mut tab_rep_unfocused = base_input(VK_TAB.0, 0x0F, true);
    tab_rep_unfocused.target_mode = None;
    let d = m.process_key(tab_rep_unfocused);
    assert!(d.swallow);
    assert!(d.actions.is_empty());

    // 最终松开 Tab：吞净并结清
    let mut tab_up = base_input(VK_TAB.0, 0x0F, false);
    tab_up.target_mode = None;
    assert!(m.process_key(tab_up).swallow);
    assert!(m.is_idle());
}

#[test]
fn clear_remote_keys_downgrades_instead_of_deleting_preventing_start_menu_and_repress() {
    let mut m = ShortcutHookMachine::default();

    // 按住 LWin
    assert!(m.process_key(base_input(VK_LWIN.0, 0x5B, true)).swallow);
    assert!(m.has_swallowed_win());

    // 失焦或分辨率变化触发 clear_remote_keys()：降级为 forward_up=false，而非删除
    m.clear_remote_keys();
    assert!(!m.has_swallowed_win());
    assert!(m.has_any_swallowed());

    // 仍在物理按住 LWin 期间：连发必须静默吞净（不漏给 OS 弹开始菜单，也不误重发给远端）
    let rep_in_focus = m.process_key(base_input(VK_LWIN.0, 0x5B, true));
    assert!(rep_in_focus.swallow);
    assert!(rep_in_focus.actions.is_empty());

    let mut rep_unfocused = base_input(VK_LWIN.0, 0x5B, true);
    rep_unfocused.target_mode = None;
    let d2 = m.process_key(rep_unfocused);
    assert!(d2.swallow);
    assert!(d2.actions.is_empty());

    // 松开 LWin：静默吞净（不补发重复远端 KeyUp），清空状态机
    let mut up = base_input(VK_LWIN.0, 0x5B, false);
    up.target_mode = None;
    let d3 = m.process_key(up);
    assert!(d3.swallow);
    assert!(d3.actions.is_empty());
    assert!(m.is_idle());
}

#[test]
fn invariant2_try_swallow_down_rejects_preheld_async_key_and_enforces_cap_16() {
    let mut m = ShortcutHookMachine::default();

    // 切窗前 OS 已经按住的 LWin：绝不能吞，防本机 OS 永久卡键
    let mut preheld = base_input(VK_LWIN.0, 0x5B, true);
    preheld.key_already_down_async = true;
    let d = m.process_key(preheld);
    assert!(!d.swallow);
    assert!(d.actions.is_empty());
    assert_eq!(m.swallowed_len(), 0);

    // 正常按下 LWin（1），并在 Win 吞键期压入 15 个不同键填满 16 槽上限
    assert!(m.process_key(base_input(VK_LWIN.0, 0x5B, true)).swallow);
    for idx in 0..15u16 {
        let vk = 0x41 + idx; // 'A'..'O'
        let scan = 0x1E + idx;
        let d = m.process_key(base_input(vk, scan, true));
        assert!(d.swallow, "slot {} should be swallowed", idx + 2);
    }
    assert_eq!(m.swallowed_len(), MAX_SWALLOWED_KEYS);

    // 第 17 个键：拒绝吞键，防止超出容量丢失 KeyUp
    let overflow = m.process_key(base_input(0x50, 0x19, true));
    assert!(!overflow.swallow);
    assert!(overflow.actions.is_empty());
    assert_eq!(m.swallowed_len(), MAX_SWALLOWED_KEYS);

    // 已吞按键自动连发：继续吞（LWin 修饰键静默去重，普通键 'A' 转发连发）
    let win_rep = m.process_key(base_input(VK_LWIN.0, 0x5B, true));
    assert!(win_rep.swallow);
    assert!(win_rep.actions.is_empty());

    let a_rep = m.process_key(base_input(0x41, 0x1E, true));
    assert!(a_rep.swallow);
    assert_eq!(
        a_rep.actions,
        vec![HookAction::SendKeys {
            mode: HookTargetMode::SessionWindow,
            keys: vec![HookKeyEmit {
                vk: 0x41,
                scancode: 0x1E,
                pressed: true,
                was_key_down: true,
            }],
        }]
    );
}

#[test]
fn invariant3_win_swallowed_forwards_all_chord_keys_in_total_order_and_folds_swallowed_mods() {
    let mut m = ShortcutHookMachine::default();

    // 沉浸全屏下按 LWin → 再按 Esc（Win+Esc 绝不能被当成裸 Esc 退全屏！）
    let mut win_down = base_input(VK_LWIN.0, 0x5B, true);
    win_down.target_mode = Some(HookTargetMode::ImmersiveWindow);
    assert!(m.process_key(win_down).swallow);

    let mut esc_down = base_input(VK_ESCAPE.0, 0x01, true);
    esc_down.target_mode = Some(HookTargetMode::ImmersiveWindow);
    let esc_dec = m.process_key(esc_down);
    assert!(esc_dec.swallow);
    assert_eq!(
        esc_dec.actions,
        vec![HookAction::SendKeys {
            mode: HookTargetMode::ImmersiveWindow,
            keys: vec![HookKeyEmit {
                vk: VK_ESCAPE.0,
                scancode: 0x0001,
                pressed: true,
                was_key_down: false,
            }],
        }]
    );
    assert!(m.process_key(base_input(VK_ESCAPE.0, 0x01, false)).swallow);

    // LWin 吞键期按下 LShift（被吞，OS 异步态为 0）→ 先松 LWin → 再按 LCtrl+Esc（且勾选 EXC_CTRL_SHIFT_ESC）：
    // 已吞的 LShift 必须折入 mods，不能误判为 Ctrl+Esc 绕过 EXC_CTRL_SHIFT_ESC，也不能在沉浸下误判为裸 Esc！
    let mut lshift_down = base_input(VK_LSHIFT.0, 0x2A, true);
    lshift_down.target_mode = Some(HookTargetMode::ImmersiveWindow);
    assert!(m.process_key(lshift_down).swallow);
    assert!(m.process_key(base_input(VK_LWIN.0, 0x5B, false)).swallow);

    let mut esc_with_swallowed_shift = base_input(VK_ESCAPE.0, 0x01, true);
    esc_with_swallowed_shift.target_mode = Some(HookTargetMode::ImmersiveWindow);
    esc_with_swallowed_shift.mods.lctrl = true;
    esc_with_swallowed_shift.exceptions_mask = EXC_CTRL_SHIFT_ESC;
    let blocked = m.process_key(esc_with_swallowed_shift);
    assert!(
        !blocked.swallow,
        "已吞 LShift 折入后应匹配 Ctrl+Shift+Esc 例外放行，绝不能误判 Ctrl+Esc 或裸 Esc"
    );

    // 释放 LShift 后恢复空闲
    assert!(m.process_key(base_input(VK_LSHIFT.0, 0x2A, false)).swallow);
    assert!(m.is_idle());

    // Win 吞键期间 CapsLock 自动重复不连发
    assert!(m.process_key(base_input(VK_LWIN.0, 0x5B, true)).swallow);
    let caps_down = base_input(VK_CAPITAL.0, 0x3A, true);
    assert_eq!(m.process_key(caps_down).actions.len(), 1);
    let caps_rep = m.process_key(caps_down);
    assert!(caps_rep.swallow);
    assert!(caps_rep.actions.is_empty());
}

#[test]
fn fast_ralt_tab_fallback_releases_seeded_alt_cleanly_without_sticking_lalt() {
    let mut m = ShortcutHookMachine::default();

    // 场景 A：窗口内曾按下 RAlt，极速按 Tab 时 GetAsyncKeyState(VK_RMENU) 已回 0 但 LLKHF_ALTDOWN=1
    assert!(!m.process_key(base_input(VK_RMENU.0, 0x38, true)).swallow);
    let mut tab_down = base_input(VK_TAB.0, 0x0F, true);
    tab_down.alt_down_flag = true;
    let d = m.process_key(tab_down);
    assert!(d.swallow);
    assert_eq!(
        d.actions,
        vec![HookAction::SendKeys {
            mode: HookTargetMode::SessionWindow,
            keys: vec![
                HookKeyEmit {
                    vk: VK_RMENU.0,
                    scancode: 0xE038,
                    pressed: true,
                    was_key_down: false,
                },
                HookKeyEmit {
                    vk: VK_TAB.0,
                    scancode: 0x000F,
                    pressed: true,
                    was_key_down: false,
                },
            ],
        }]
    );
    assert!(m.process_key(base_input(VK_TAB.0, 0x0F, false)).swallow);
    let ralt_up = m.process_key(base_input(VK_RMENU.0, 0x38, false));
    assert!(!ralt_up.swallow);
    assert_eq!(
        ralt_up.actions,
        vec![HookAction::SendKeys {
            mode: HookTargetMode::SessionWindow,
            keys: vec![HookKeyEmit {
                vk: VK_RMENU.0,
                scancode: 0xE038,
                pressed: false,
                was_key_down: false,
            }],
        }]
    );
    assert!(m.is_idle());

    // 场景 B：未曾见过 RAlt Down（如切窗前按下），兜底补种 LAlt；收到 RAlt Up 时也必须配对释放 LAlt
    let mut tab_down_b = base_input(VK_TAB.0, 0x0F, true);
    tab_down_b.alt_down_flag = true;
    let db = m.process_key(tab_down_b);
    assert!(db.swallow);
    assert_eq!(
        db.actions,
        vec![HookAction::SendKeys {
            mode: HookTargetMode::SessionWindow,
            keys: vec![
                HookKeyEmit {
                    vk: VK_LMENU.0,
                    scancode: 0x0038,
                    pressed: true,
                    was_key_down: false,
                },
                HookKeyEmit {
                    vk: VK_TAB.0,
                    scancode: 0x000F,
                    pressed: true,
                    was_key_down: false,
                },
            ],
        }]
    );
    assert!(m.process_key(base_input(VK_TAB.0, 0x0F, false)).swallow);
    let ralt_up_b = m.process_key(base_input(VK_RMENU.0, 0x38, false));
    assert!(!ralt_up_b.swallow);
    assert_eq!(
        ralt_up_b.actions,
        vec![HookAction::SendKeys {
            mode: HookTargetMode::SessionWindow,
            keys: vec![HookKeyEmit {
                vk: VK_LMENU.0,
                scancode: 0x0038,
                pressed: false,
                was_key_down: false,
            }],
        }]
    );
    assert!(m.is_idle());
}

#[test]
fn exceptions_and_altgr_pass_through_cleanly() {
    let mut m = ShortcutHookMachine::default();

    // 勾选 win+l 例外 → LWin 整体放行给 Windows，绝不吞键
    let mut win_in = base_input(VK_LWIN.0, 0x5B, true);
    win_in.exceptions_mask = EXC_WIN_L;
    assert!(!m.process_key(win_in).swallow);

    // 勾选 alt+tab / alt+f4 / ctrl+shift+escape → 对应热键均放行本机
    let mut alt_tab = base_input(VK_TAB.0, 0x0F, true);
    alt_tab.mods.lalt = true;
    alt_tab.exceptions_mask = EXC_ALT_TAB;
    assert!(!m.process_key(alt_tab).swallow);

    let mut alt_f4 = base_input(VK_F4.0, 0x3E, true);
    alt_f4.mods.lalt = true;
    alt_f4.exceptions_mask = EXC_ALT_F4;
    assert!(!m.process_key(alt_f4).swallow);

    let mut cse = base_input(VK_ESCAPE.0, 0x01, true);
    cse.mods.lctrl = true;
    cse.mods.lshift = true;
    cse.exceptions_mask = EXC_CTRL_SHIFT_ESC;
    assert!(!m.process_key(cse).swallow);

    // 欧洲键盘 AltGr（LCtrl + RAlt）+ Tab：放行不误拦
    let mut altgr_tab = base_input(VK_TAB.0, 0x0F, true);
    altgr_tab.mods.lctrl = true;
    altgr_tab.mods.ralt = true;
    assert!(!m.process_key(altgr_tab).swallow);

    // 未勾选例外时 Ctrl+Shift+Esc 与 Alt+F4 正常吞键转发并补种修饰键
    let mut cse_fwd = base_input(VK_ESCAPE.0, 0x01, true);
    cse_fwd.mods.lctrl = true;
    cse_fwd.mods.lshift = true;
    let d = m.process_key(cse_fwd);
    assert!(d.swallow);
    assert_eq!(
        d.actions,
        vec![HookAction::SendKeys {
            mode: HookTargetMode::SessionWindow,
            keys: vec![
                HookKeyEmit {
                    vk: VK_LCONTROL.0,
                    scancode: 0x001D,
                    pressed: true,
                    was_key_down: false,
                },
                HookKeyEmit {
                    vk: VK_LSHIFT.0,
                    scancode: 0x002A,
                    pressed: true,
                    was_key_down: false,
                },
                HookKeyEmit {
                    vk: VK_ESCAPE.0,
                    scancode: 0x0001,
                    pressed: true,
                    was_key_down: false,
                },
            ],
        }]
    );

    let mut alt_f4_fwd = base_input(VK_F4.0, 0x3E, true);
    alt_f4_fwd.mods.lalt = true;
    let d2 = m.process_key(alt_f4_fwd);
    assert!(d2.swallow);
    assert_eq!(
        d2.actions,
        vec![HookAction::SendKeys {
            mode: HookTargetMode::SessionWindow,
            keys: vec![
                HookKeyEmit {
                    vk: VK_LMENU.0,
                    scancode: 0x0038,
                    pressed: true,
                    was_key_down: false,
                },
                HookKeyEmit {
                    vk: VK_F4.0,
                    scancode: 0x003E,
                    pressed: true,
                    was_key_down: false,
                },
            ],
        }]
    );
}

#[test]
fn immersive_bare_escape_swallows_repeats_and_up_even_after_clear_remote_keys() {
    let mut m = ShortcutHookMachine::default();

    let mut esc_down = base_input(VK_ESCAPE.0, 0x01, true);
    esc_down.target_mode = Some(HookTargetMode::ImmersiveWindow);
    esc_down.send_system_shortcuts = false; // 即使关掉系统快捷键转发，裸 Esc 退全屏仍工作
    let d1 = m.process_key(esc_down);
    assert!(d1.swallow);
    assert_eq!(d1.actions, vec![HookAction::ExitFullscreen]);

    // 退全屏触发 release_pressed_input → clear_remote_keys()，Esc 仍保留在 swallowed 中
    m.clear_remote_keys();

    // 手指尚未抬起时的连发与抬起（此时沉浸窗口已关闭 target_mode = None）仍被静默吞净
    let mut esc_rep = base_input(VK_ESCAPE.0, 0x01, true);
    esc_rep.target_mode = None;
    let d2 = m.process_key(esc_rep);
    assert!(d2.swallow);
    assert!(d2.actions.is_empty());

    let mut esc_up = base_input(VK_ESCAPE.0, 0x01, false);
    esc_up.target_mode = None;
    let d3 = m.process_key(esc_up);
    assert!(d3.swallow);
    assert!(d3.actions.is_empty());
    assert!(m.is_idle());
}

#[test]
fn last_alt_vk_keeps_machine_non_idle_until_released_and_exact_vk_matches_before_fallback() {
    let mut m = ShortcutHookMachine::default();

    // 单独按下 RAlt（未吞键）：is_idle 必须为 false，确保 ll_keyboard_proc 的 !pressed 路径能进入清空 last_alt_vk
    assert!(!m.process_key(base_input(VK_RMENU.0, 0x38, true)).swallow);
    assert!(!m.is_idle());
    assert!(!m.process_key(base_input(VK_RMENU.0, 0x38, false)).swallow);
    assert!(m.is_idle());

    // 先由兜底补种 LAlt (any_alt_release=true)，再由异步态观测补种 RAlt (exact VK)
    let mut tab_fallback = base_input(VK_TAB.0, 0x0F, true);
    tab_fallback.alt_down_flag = true;
    assert!(m.process_key(tab_fallback).swallow);
    assert!(m.process_key(base_input(VK_TAB.0, 0x0F, false)).swallow);

    let mut f4_exact_ralt = base_input(VK_F4.0, 0x3E, true);
    f4_exact_ralt.mods.ralt = true;
    assert!(m.process_key(f4_exact_ralt).swallow);
    assert!(m.process_key(base_input(VK_F4.0, 0x3E, false)).swallow);

    // 先松 RAlt：必须优先精确匹配 RAlt (0xE038)，不能误消费兜底的 LAlt
    let ralt_up = m.process_key(base_input(VK_RMENU.0, 0x38, false));
    assert!(!ralt_up.swallow);
    assert_eq!(
        ralt_up.actions,
        vec![HookAction::SendKeys {
            mode: HookTargetMode::SessionWindow,
            keys: vec![HookKeyEmit {
                vk: VK_RMENU.0,
                scancode: 0xE038,
                pressed: false,
                was_key_down: false,
            }],
        }]
    );

    // 再松 LAlt：匹配剩余的 LAlt (0x0038)，状态机彻底归零
    let lalt_up = m.process_key(base_input(VK_LMENU.0, 0x38, false));
    assert!(!lalt_up.swallow);
    assert_eq!(
        lalt_up.actions,
        vec![HookAction::SendKeys {
            mode: HookTargetMode::SessionWindow,
            keys: vec![HookKeyEmit {
                vk: VK_LMENU.0,
                scancode: 0x0038,
                pressed: false,
                was_key_down: false,
            }],
        }]
    );
    assert!(m.is_idle());
}
