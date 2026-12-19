//! 主控端共享扫描码归一化、桌面在按输入账本与无锁快捷键策略快照（纯逻辑、零 Win32/XAML 依赖）。
//!
//! - 供 XAML `SessionStage`、`ImmersiveWindow` 与 `RemoteWindow` 共用同一份 `normalize_win_scancode`，
//!   彻底消除 `NumLock`/`Pause`/`Shift+Numpad` 伪扩展码与左右修饰键折叠差异；
//! - [`DesktopHeldInputState`] 维护去重非锁存扫描码、8-bit 左右修饰位（与 `rc_input::batch::modifier_bits` 对齐）
//!   及严格 LIFO 释放序列（按释放进度逐键递减剩余修饰位）；
//! - 原子快照 `SYNC_SEND_SYSTEM_SHORTCUTS` / `SYNC_SHORTCUT_EXCEPTIONS_MASK` 供 `WM_SYSKEYDOWN`、
//!   XAML `KeyDown` 与 `WH_KEYBOARD_LL` 零锁读取，绝不在消息回调中争抢 `App.prefs`。

use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};

use rc_input::InputEvent;

/// 桌面主控端在按普通键 + 修饰键总上限。
pub(crate) const MAX_DESKTOP_HELD_KEYS: usize = 128;

/// `SHORTCUT_CATALOG` 8 项例外的紧凑位掩码常量。
pub(crate) const EXC_ALT_TAB: u16 = 1 << 0;
pub(crate) const EXC_WIN_TAB: u16 = 1 << 1;
pub(crate) const EXC_WIN_D: u16 = 1 << 2;
pub(crate) const EXC_WIN_L: u16 = 1 << 3;
pub(crate) const EXC_ALT_F4: u16 = 1 << 4;
pub(crate) const EXC_WIN_R: u16 = 1 << 5;
pub(crate) const EXC_CTRL_SHIFT_ESC: u16 = 1 << 6;
pub(crate) const EXC_WIN_SPACE: u16 = 1 << 7;

/// 任意一项 `Win+*` 例外被勾选的组合掩码。
pub(crate) const EXC_WIN_ANY_MASK: u16 =
    EXC_WIN_TAB | EXC_WIN_D | EXC_WIN_L | EXC_WIN_R | EXC_WIN_SPACE;

/// 8-bit 左右修饰键位（直接复用 `rc_input::batch::modifier_bits`，与线协议位序 100% 一致）。
pub(crate) const MOD_BIT_LCTRL: u8 = rc_input::batch::modifier_bits::LEFT_CTRL;
pub(crate) const MOD_BIT_LSHIFT: u8 = rc_input::batch::modifier_bits::LEFT_SHIFT;
pub(crate) const MOD_BIT_LALT: u8 = rc_input::batch::modifier_bits::LEFT_ALT;
pub(crate) const MOD_BIT_LGUI: u8 = rc_input::batch::modifier_bits::LEFT_GUI;
pub(crate) const MOD_BIT_RCTRL: u8 = rc_input::batch::modifier_bits::RIGHT_CTRL;
pub(crate) const MOD_BIT_RSHIFT: u8 = rc_input::batch::modifier_bits::RIGHT_SHIFT;
pub(crate) const MOD_BIT_RALT: u8 = rc_input::batch::modifier_bits::RIGHT_ALT;
pub(crate) const MOD_BIT_RGUI: u8 = rc_input::batch::modifier_bits::RIGHT_GUI;

/// 会话窗口全部 8 个会接管本地键盘焦点的浮层/模态框名称。
pub(crate) const SESSION_OVERLAY_NAMES: [&str; 8] = [
    "PrivacyPreviewOverlay",
    "ShortcutsModalOverlay",
    "PrivacyModalOverlay",
    "SecurityPopoverOverlay",
    "NetDetailPopoverOverlay",
    "ControlCenterPopoverOverlay",
    "AppPickerModalOverlay",
    "PromptOverlay",
];

static SYNC_SEND_SYSTEM_SHORTCUTS: AtomicBool = AtomicBool::new(true);
static SYNC_SHORTCUT_EXCEPTIONS_MASK: AtomicU16 = AtomicU16::new(0);

/// 将 `AppPrefs` 的系统快捷键策略同步到无锁原子快照（供 `KeyDown` / `WM_SYSKEYDOWN` / 钩子零锁读取）。
pub(crate) fn update_shortcut_policy_snapshot(send_system_shortcuts: bool, exceptions: &[String]) {
    SYNC_SEND_SYSTEM_SHORTCUTS.store(send_system_shortcuts, Ordering::Release);
    SYNC_SHORTCUT_EXCEPTIONS_MASK.store(shortcut_exceptions_to_mask(exceptions), Ordering::Release);
}

/// 读取无锁快照 `(send_system_shortcuts, exceptions_mask)`。
pub(crate) fn shortcut_policy_snapshot() -> (bool, u16) {
    (
        SYNC_SEND_SYSTEM_SHORTCUTS.load(Ordering::Acquire),
        SYNC_SHORTCUT_EXCEPTIONS_MASK.load(Ordering::Acquire),
    )
}

/// 当前配置下 `Alt+F4` 是否应保留给本机 Windows 处理（未开启转发，或显式勾选了 `alt+f4` 例外）。
pub(crate) fn is_alt_f4_local_by_policy() -> bool {
    let (send_sys, mask) = shortcut_policy_snapshot();
    !send_sys || (mask & EXC_ALT_F4) != 0
}

/// 判断按下事件是否为常见粘贴快捷键（`Ctrl+V` / `Cmd+V` / `Shift+Insert`），用于按下前即时唤醒剪贴板同步。
pub(crate) const fn is_paste_key_chord(scancode: u16, modifiers: u8) -> bool {
    let has_ctrl = (modifiers & (MOD_BIT_LCTRL | MOD_BIT_RCTRL)) != 0;
    let has_gui = (modifiers & (MOD_BIT_LGUI | MOD_BIT_RGUI)) != 0;
    let has_shift = (modifiers & (MOD_BIT_LSHIFT | MOD_BIT_RSHIFT)) != 0;
    let has_alt = (modifiers & (MOD_BIT_LALT | MOD_BIT_RALT)) != 0;
    // PS/2 Set 1: V = 0x002F, Extended Insert = 0xE052
    (scancode == 0x002F && (has_ctrl || has_gui) && !has_alt)
        || (scancode == 0xE052 && has_shift && !has_ctrl && !has_alt && !has_gui)
}

/// 将 `prefs.shortcut_exceptions` 列表编码为 8-bit 目录掩码（兼容 `id` 与 `normalized_match` 两种写法）。
pub(crate) fn shortcut_exceptions_to_mask(exceptions: &[String]) -> u16 {
    let mut mask = 0u16;
    for raw in exceptions {
        match raw.trim().to_ascii_lowercase().as_str() {
            "alt+tab" => mask |= EXC_ALT_TAB,
            "win+tab" | "meta+tab" => mask |= EXC_WIN_TAB,
            "win+d" | "meta+keyd" => mask |= EXC_WIN_D,
            "win+l" | "meta+keyl" => mask |= EXC_WIN_L,
            "alt+f4" => mask |= EXC_ALT_F4,
            "win+r" | "meta+keyr" => mask |= EXC_WIN_R,
            "ctrl+shift+escape" => mask |= EXC_CTRL_SHIFT_ESC,
            "win+space" | "meta+space" => mask |= EXC_WIN_SPACE,
            _ => {}
        }
    }
    mask
}

/// 判断 Set-1 扫描码是否为锁存键（CapsLock / NumLock / ScrollLock）。
pub(crate) fn is_lock_key_scancode(scancode: u16) -> bool {
    matches!(
        scancode,
        rc_input::KEY_SCANCODE_CAPS_LOCK | 0x0045 | 0xE045 | 0x0046
    )
}

/// 将 Set-1 修饰键扫描码映射到 8-bit 左右修饰位；非修饰键返回 `0`。
pub(crate) fn modifier_bit8_for_scancode(scancode: u16) -> u8 {
    match scancode {
        0x001D => MOD_BIT_LCTRL,
        0xE01D => MOD_BIT_RCTRL,
        0x002A => MOD_BIT_LSHIFT,
        0x0036 => MOD_BIT_RSHIFT,
        0x0038 => MOD_BIT_LALT,
        0xE038 => MOD_BIT_RALT,
        0xE05B => MOD_BIT_LGUI,
        0xE05C => MOD_BIT_RGUI,
        _ => 0,
    }
}

/// 判断 Set-1 扫描码是否为左右修饰键。
pub(crate) fn is_modifier_scancode(scancode: u16) -> bool {
    modifier_bit8_for_scancode(scancode) != 0
}

/// 将 Win32 `(vk, raw_scan, is_extended)` 归一化为跨平台 Set-1 扫描码：
/// - `VK_NUMLOCK (0x90)` 统一为 `0x0045`（对齐 `rc-client-core/src/input_bridge.rs`），不误伤 `VK_PAUSE (0x13)`；
/// - `VK_SHIFT/LSHIFT/RSHIFT` 按 `vk == VK_RSHIFT || raw_scan == 0x36` 归为 `0x0036`/`0x002A`，剥离 `Shift+Numpad` 伪扩展码 `0xE02A`；
/// - `VK_CONTROL/LCONTROL/RCONTROL` 与 `VK_MENU/LMENU/RMENU` 同时兼容通用 VK（`WM_KEYDOWN`/XAML）与左右 VK（`WH_KEYBOARD_LL`）；
/// - `VK_LWIN (0x5B)` / `VK_RWIN (0x5C)` 固定为 `0xE05B` / `0xE05C`；
/// - 其余按键当 `raw_scan != 0` 时保留硬件扫描码（含非 ANSI OEM 键），仅 `raw_scan == 0` 时交由调用方回落 `vkey_to_dom`。
pub(crate) fn normalize_win_scancode(vk: u16, raw_scan: u16, is_extended: bool) -> u16 {
    let raw = raw_scan & 0x00FF;
    match vk {
        // VK_SHIFT (0x10), VK_LSHIFT (0xA0), VK_RSHIFT (0xA1)
        0x10 | 0xA0 | 0xA1 => {
            if vk == 0xA1 || raw == 0x36 {
                0x0036
            } else {
                0x002A
            }
        }
        // VK_CONTROL (0x11), VK_LCONTROL (0xA2), VK_RCONTROL (0xA3)
        0xA2 => 0x001D,
        0xA3 => 0xE01D,
        0x11 => {
            if is_extended {
                0xE01D
            } else {
                0x001D
            }
        }
        // VK_MENU (0x12), VK_LMENU (0xA4), VK_RMENU (0xA5)
        0xA4 => 0x0038,
        0xA5 => 0xE038,
        0x12 => {
            if is_extended {
                0xE038
            } else {
                0x0038
            }
        }
        // VK_LWIN (0x5B), VK_RWIN (0x5C)
        0x5B => 0xE05B,
        0x5C => 0xE05C,
        // VK_CAPITAL (0x14)
        0x14 => rc_input::KEY_SCANCODE_CAPS_LOCK,
        // VK_NUMLOCK (0x90) — 统一为 0x0045（与 input_bridge 一致），不影响 VK_PAUSE (0x13)
        0x90 => 0x0045,
        // VK_SCROLL (0x91)
        0x91 => 0x0046,
        // VK_PAUSE (0x13)
        0x13 => 0x0045,
        _ => {
            if raw == 0 {
                0
            } else if is_extended {
                0xE000 | raw
            } else {
                raw
            }
        }
    }
}

/// 桌面主控端统一按压状态机（同时覆盖 XAML 键盘、沉浸全屏与 `WH_KEYBOARD_LL` 注入）。
#[derive(Debug, Default)]
pub(crate) struct DesktopHeldInputState {
    held_keys: Vec<u16>,
}

impl DesktopHeldInputState {
    /// 当前是否仍有已转发在按键盘扫描码。
    pub(crate) fn has_any_held(&self) -> bool {
        !self.held_keys.is_empty()
    }

    /// 判断指定扫描码当前是否处于已转发按下态。
    pub(crate) fn contains(&self, scancode: u16) -> bool {
        self.held_keys.contains(&scancode)
    }

    /// 计算当前 8-bit 左右修饰位（供 `InputEvent::Key.modifiers` 使用）。
    pub(crate) fn modifier_bits_8(&self) -> u8 {
        let mut bits = 0u8;
        for &sc in &self.held_keys {
            bits |= modifier_bit8_for_scancode(sc);
        }
        bits
    }

    /// 计算 4-bit 折叠修饰位（供 `sess::normalize_shortcut_signature` 目录匹配用：Ctrl=1, Shift=2, Alt=4, Meta=8）。
    pub(crate) fn shortcut_mod_bits_4(&self) -> u8 {
        let m8 = self.modifier_bits_8();
        let mut m4 = 0u8;
        if (m8 & (MOD_BIT_LCTRL | MOD_BIT_RCTRL)) != 0 {
            m4 |= 1;
        }
        if (m8 & (MOD_BIT_LSHIFT | MOD_BIT_RSHIFT)) != 0 {
            m4 |= 2;
        }
        if (m8 & (MOD_BIT_LALT | MOD_BIT_RALT)) != 0 {
            m4 |= 4;
        }
        if (m8 & (MOD_BIT_LGUI | MOD_BIT_RGUI)) != 0 {
            m4 |= 8;
        }
        m4
    }

    /// 记录一次按键按下：
    /// - 修饰键若已在按，返回 `false`（去重钩子前置合成修饰键与迟到 `WM_SYSKEYDOWN` 重复发送）；
    /// - 普通键自动连发返回 `true`（允许长按出字符，但不重复入表）；
    /// - 锁存键不入表，返回 `true`（交由调用方发单次边沿脉冲）。
    pub(crate) fn record_down(&mut self, scancode: u16) -> bool {
        if scancode == 0 {
            return false;
        }
        if is_lock_key_scancode(scancode) {
            return true;
        }
        if self.held_keys.contains(&scancode) {
            return !is_modifier_scancode(scancode);
        }
        if self.held_keys.len() >= MAX_DESKTOP_HELD_KEYS {
            self.held_keys.remove(0);
        }
        self.held_keys.push(scancode);
        true
    }

    /// 结清一次按键松开。
    pub(crate) fn record_up(&mut self, scancode: u16) {
        self.held_keys.retain(|&k| k != scancode);
    }

    /// 排空全部按住键盘扫描码并产出严格 LIFO 释放序列：
    /// 先逆序释放普通键（携带当前剩余修饰位），再逆序释放左右修饰键（每释一修饰键即时重算剩余修饰位）。
    pub(crate) fn drain_release_events(&mut self) -> Vec<InputEvent> {
        if self.held_keys.is_empty() {
            return Vec::new();
        }
        let mut normal = Vec::new();
        let mut mods = Vec::new();
        for sc in self.held_keys.drain(..) {
            if is_lock_key_scancode(sc) {
                continue;
            }
            if is_modifier_scancode(sc) {
                mods.push(sc);
            } else {
                normal.push(sc);
            }
        }
        let mut out = Vec::with_capacity(normal.len() + mods.len());
        let mut remaining_mods_mask = 0u8;
        for &m in &mods {
            remaining_mods_mask |= modifier_bit8_for_scancode(m);
        }
        for sc in normal.into_iter().rev() {
            out.push(InputEvent::Key {
                scancode: sc,
                pressed: false,
                modifiers: remaining_mods_mask,
            });
        }
        for sc in mods.into_iter().rev() {
            remaining_mods_mask &= !modifier_bit8_for_scancode(sc);
            out.push(InputEvent::Key {
                scancode: sc,
                pressed: false,
                modifiers: remaining_mods_mask,
            });
        }
        out
    }

    /// 无会话时直接清空本地记录。
    pub(crate) fn clear(&mut self) {
        self.held_keys.clear();
    }
}

#[cfg(test)]
#[path = "held_input_test.rs"]
mod tests;
