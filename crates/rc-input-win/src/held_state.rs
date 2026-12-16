//! 被控端输入注入器按压状态机（纯逻辑、零 Win32 依赖、独立单测覆盖）。
//!
//! 关键不变量：
//! - 仅在实际注入成功后记录按住态（支持自动重复按压去重并单调 OR 升级 `via_helper`）；
//! - 严格排除锁存键（CapsLock / NumLock / ScrollLock），`release_all_held` 永不翻转锁定态；
//! - `drain_release_plan` 产出单一有序批（鼠标键 `Up` → 普通键 LIFO → 修饰键 LIFO），
//!   只要任一项经 `desktop-helper` 注入，整批标记 `needs_helper = true` 避免拆批破坏 LIFO 序；
//! - `MAX_HELD_KEYS = 128` 保证单次释放批 `<= 5 + 128 = 133 <= MAX_INPUT_BATCH_EVENTS (256)`。

use rc_input::{InputEvent, MouseButton};

use crate::helper_client::mouse_button_mask;

/// 按住普通键 + 修饰键总上限（防止异常输入无限增长，且保证单批释放不超 IPC 256 上限）。
pub(crate) const MAX_HELD_KEYS: usize = 128;

/// 判断 Set-1 扫描码是否为锁存键（CapsLock / NumLock / ScrollLock）。
pub(crate) fn is_lock_key_scancode(scancode: u16) -> bool {
    matches!(
        scancode,
        rc_input::KEY_SCANCODE_CAPS_LOCK | 0x0045 | 0xE045 | 0x0046
    )
}

/// 判断 Set-1 扫描码是否为左右修饰键（Ctrl / Shift / Alt / Win）。
pub(crate) fn is_modifier_scancode(scancode: u16) -> bool {
    matches!(
        scancode,
        0x002A | 0x0036 | 0x001D | 0xE01D | 0x0038 | 0xE038 | 0xE05B | 0xE05C
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HeldKey {
    scancode: u16,
    via_helper: bool,
}

/// `drain_release_plan` 产出的单一有序释放计划。
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ReleasePlan {
    /// 严格按「鼠标键 Up → 普通键 LIFO → 修饰键 LIFO」排列的释放事件。
    pub(crate) events: Vec<InputEvent>,
    /// 只要释放前任一按住键鼠经 `desktop-helper` 注入则为 `true`，整批必须优先走 helper 穿透 UIPI。
    pub(crate) needs_helper: bool,
}

/// 被控端工作线程私有的在按鼠标键与键盘扫描码账本。
#[derive(Debug, Default)]
pub(crate) struct HeldInputState {
    held_buttons: u8,
    helper_held_buttons: u8,
    held_keys: Vec<HeldKey>,
}

impl HeldInputState {
    /// 当前是否无任何待释放的按住键鼠。
    pub(crate) fn is_empty(&self) -> bool {
        self.held_buttons == 0 && self.held_keys.is_empty()
    }

    /// 是否存在经 `desktop-helper` 按下的鼠标键（用于提权窗拖拽移动持续走 helper）。
    pub(crate) fn has_helper_held_buttons(&self) -> bool {
        self.helper_held_buttons != 0
    }

    /// 记录鼠标按键按下（仅在本地或辅助器实际注入成功后调用）。
    pub(crate) fn record_button_down(&mut self, button: MouseButton, via_helper: bool) {
        let bit = mouse_button_mask(button);
        self.held_buttons |= bit;
        if via_helper {
            self.helper_held_buttons |= bit;
        }
    }

    /// 结清鼠标按键松开，返回该键此前是否经 `desktop-helper` 按下。
    pub(crate) fn take_button_up(&mut self, button: MouseButton) -> bool {
        let bit = mouse_button_mask(button);
        let was_helper = (self.helper_held_buttons & bit) != 0;
        self.held_buttons &= !bit;
        self.helper_held_buttons &= !bit;
        was_helper
    }

    /// 记录键盘扫描码按下（仅在实际注入成功后调用；忽略 `0` 与锁存键，重复按下仅 OR 升级 `via_helper`）。
    pub(crate) fn record_key_down(&mut self, scancode: u16, via_helper: bool) {
        if scancode == 0 || is_lock_key_scancode(scancode) {
            return;
        }
        if let Some(entry) = self.held_keys.iter_mut().find(|k| k.scancode == scancode) {
            entry.via_helper |= via_helper;
            return;
        }
        if self.held_keys.len() >= MAX_HELD_KEYS {
            self.held_keys.remove(0);
        }
        self.held_keys.push(HeldKey {
            scancode,
            via_helper,
        });
    }

    /// 结清键盘扫描码松开，返回该键此前是否经 `desktop-helper` 按下。
    pub(crate) fn take_key_up(&mut self, scancode: u16) -> bool {
        if let Some(pos) = self.held_keys.iter().position(|k| k.scancode == scancode) {
            self.held_keys.remove(pos).via_helper
        } else {
            false
        }
    }

    /// 批量移除指定扫描码（供 `Ctrl+Alt+Del` SAS 释放修饰键同步账本用），返回其中是否有任一键经 helper 按下。
    pub(crate) fn remove_keys_returning_any_helper(&mut self, scancodes: &[u16]) -> bool {
        let mut any_helper = false;
        self.held_keys.retain(|k| {
            if scancodes.contains(&k.scancode) {
                any_helper |= k.via_helper;
                false
            } else {
                true
            }
        });
        any_helper
    }

    /// 排空全部按住键鼠并生成单一有序释放批：
    /// 1. 鼠标按键（Left..X2 `pressed = false`）；
    /// 2. 普通键按按下逆序（LIFO）；
    /// 3. 左右修饰键按按下逆序（LIFO）。
    pub(crate) fn drain_release_plan(&mut self) -> ReleasePlan {
        if self.is_empty() {
            return ReleasePlan::default();
        }
        let mut events = Vec::with_capacity(self.held_keys.len() + 5);
        let needs_helper =
            self.helper_held_buttons != 0 || self.held_keys.iter().any(|k| k.via_helper);

        let buttons = [
            MouseButton::Left,
            MouseButton::Right,
            MouseButton::Middle,
            MouseButton::X1,
            MouseButton::X2,
        ];
        for button in buttons {
            if (self.held_buttons & mouse_button_mask(button)) != 0 {
                events.push(InputEvent::MouseButton {
                    button,
                    pressed: false,
                });
            }
        }
        self.held_buttons = 0;
        self.helper_held_buttons = 0;

        for key in self.held_keys.iter().rev() {
            if !is_modifier_scancode(key.scancode) {
                events.push(InputEvent::Key {
                    scancode: key.scancode,
                    pressed: false,
                    modifiers: 0,
                });
            }
        }
        for key in self.held_keys.iter().rev() {
            if is_modifier_scancode(key.scancode) {
                events.push(InputEvent::Key {
                    scancode: key.scancode,
                    pressed: false,
                    modifiers: 0,
                });
            }
        }
        self.held_keys.clear();

        ReleasePlan {
            events,
            needs_helper,
        }
    }
}
