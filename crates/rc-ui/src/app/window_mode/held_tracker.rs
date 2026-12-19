//! 单应用无缝窗口控制端按窗口粒度的键鼠按压账本（纯逻辑、零 Win32 依赖）。
//!
//! - 复用 [`DesktopHeldInputState`] 维护每扇远端镜像窗口的去重非锁存扫描码与真实 8-bit
//!   `rc_input::batch::modifier_bits` 修饰位（彻底消除 `modifiers: 0`）；
//! - 维护 5 键鼠标按压账本（`Left` / `Right` / `Middle` / `X1` / `X2`），支持 `WM_CAPTURECHANGED`
//!   只释放鼠标键（零 `(0,0)` 光标瞬移、零键盘误释）与失焦/切只读/脱离/锁屏时的严格 LIFO 全释放；
//! - 严格空条目裁剪不变量：窗口空表即刻从 `HashMap` 移除，杜绝长会话关闭窗口后残留幽灵键。

use std::collections::HashMap;

use rc_input::{InputEvent, MouseButton};

use crate::app::held_input::{is_lock_key_scancode, DesktopHeldInputState};

#[derive(Debug, Default)]
struct WindowHeldEntry {
    keys: DesktopHeldInputState,
    buttons: Vec<MouseButton>,
}

impl WindowHeldEntry {
    fn is_empty(&self) -> bool {
        self.buttons.is_empty() && !self.keys.has_any_held()
    }
}

/// 单应用模式全部本地宿主窗口的按压状态账本。
#[derive(Debug, Default)]
pub(crate) struct WindowHeldTracker {
    windows: HashMap<u32, WindowHeldEntry>,
}

impl WindowHeldTracker {
    #[cfg(test)]
    pub(crate) fn tracked_window_count(&self) -> usize {
        self.windows.len()
    }

    fn prune_if_empty(&mut self, window_id: u32) {
        if self
            .windows
            .get(&window_id)
            .is_some_and(WindowHeldEntry::is_empty)
        {
            self.windows.remove(&window_id);
        }
    }

    /// 查询指定窗口当前是否已登记该按键处于按住状态（用于区分首次按下与自动连发）。
    pub(crate) fn contains_key(&self, window_id: u32, scancode: u16) -> bool {
        scancode != 0
            && self
                .windows
                .get(&window_id)
                .is_some_and(|entry| entry.keys.contains(scancode))
    }

    /// 记录窗口内按键按下，返回应发送的 `InputEvent::Key`（携带实时 8-bit 左右修饰位）；
    /// 修饰键重复按下或无效扫描码返回 `None`。
    pub(crate) fn record_key_down(&mut self, window_id: u32, scancode: u16) -> Option<InputEvent> {
        if scancode == 0 {
            return None;
        }
        let entry = self.windows.entry(window_id).or_default();
        let should_send = entry.keys.record_down(scancode);
        let modifiers = entry.keys.modifier_bits_8();
        self.prune_if_empty(window_id);
        should_send.then_some(InputEvent::Key {
            scancode,
            pressed: true,
            modifiers,
        })
    }

    /// 结清窗口内按键松开：
    /// - 在按的非锁存键正常释放并返回更新后的 8-bit 剩余修饰位；
    /// - 锁存键不入表，仅在 `controlling == true` 时放行配对 `KeyUp`；
    /// - 未登记的非锁存键孤立 `KeyUp` 静默忽略（返回 `None`）。
    pub(crate) fn record_key_up(
        &mut self,
        window_id: u32,
        scancode: u16,
        controlling: bool,
    ) -> Option<InputEvent> {
        if scancode == 0 {
            return None;
        }
        if let Some(entry) = self.windows.get_mut(&window_id) {
            if entry.keys.contains(scancode) {
                entry.keys.record_up(scancode);
                let modifiers = entry.keys.modifier_bits_8();
                self.prune_if_empty(window_id);
                return Some(InputEvent::Key {
                    scancode,
                    pressed: false,
                    modifiers,
                });
            }
            if controlling && is_lock_key_scancode(scancode) {
                return Some(InputEvent::Key {
                    scancode,
                    pressed: false,
                    modifiers: entry.keys.modifier_bits_8(),
                });
            }
            return None;
        }
        if controlling && is_lock_key_scancode(scancode) {
            return Some(InputEvent::Key {
                scancode,
                pressed: false,
                modifiers: 0,
            });
        }
        None
    }

    /// 记录窗口内鼠标按键按下（支持 5 键去重）。
    pub(crate) fn record_button_down(&mut self, window_id: u32, button: MouseButton) -> InputEvent {
        let entry = self.windows.entry(window_id).or_default();
        if !entry.buttons.contains(&button) {
            entry.buttons.push(button);
        }
        InputEvent::MouseButton {
            button,
            pressed: true,
        }
    }

    /// 结清窗口内鼠标按键松开；若该键此前未按住（如失焦已排空），返回 `None` 避免孤立松键与多余移动。
    pub(crate) fn record_button_up(
        &mut self,
        window_id: u32,
        button: MouseButton,
    ) -> Option<InputEvent> {
        let entry = self.windows.get_mut(&window_id)?;
        let pos = entry.buttons.iter().position(|b| *b == button)?;
        entry.buttons.remove(pos);
        self.prune_if_empty(window_id);
        Some(InputEvent::MouseButton {
            button,
            pressed: false,
        })
    }

    /// 仅排空单扇窗口当前按住的鼠标键（`WM_CAPTURECHANGED` 专用：LIFO，不碰键盘与光标坐标）。
    pub(crate) fn drain_window_buttons(&mut self, window_id: u32) -> Vec<InputEvent> {
        let Some(entry) = self.windows.get_mut(&window_id) else {
            return Vec::new();
        };
        let out: Vec<InputEvent> = entry
            .buttons
            .drain(..)
            .rev()
            .map(|button| InputEvent::MouseButton {
                button,
                pressed: false,
            })
            .collect();
        self.prune_if_empty(window_id);
        out
    }

    /// 排空单扇窗口的全部在按鼠标键与键盘键（先鼠标 LIFO，再普通键 LIFO，最后左右修饰键 LIFO）。
    pub(crate) fn drain_window_all(&mut self, window_id: u32) -> Vec<InputEvent> {
        let Some(mut entry) = self.windows.remove(&window_id) else {
            return Vec::new();
        };
        let mut out: Vec<InputEvent> = entry
            .buttons
            .drain(..)
            .rev()
            .map(|button| InputEvent::MouseButton {
                button,
                pressed: false,
            })
            .collect();
        out.extend(entry.keys.drain_release_events());
        out
    }

    /// 排空全部窗口的在按输入（按 `window_id` 升序保证确定性顺序）。
    pub(crate) fn drain_all(&mut self) -> Vec<(u32, Vec<InputEvent>)> {
        let mut ids: Vec<u32> = self.windows.keys().copied().collect();
        ids.sort_unstable();
        let mut out = Vec::with_capacity(ids.len());
        for wid in ids {
            let events = self.drain_window_all(wid);
            if !events.is_empty() {
                out.push((wid, events));
            }
        }
        out
    }

    /// 无活跃会话时直接清空本地账本。
    pub(crate) fn clear(&mut self) {
        self.windows.clear();
    }
}

#[cfg(test)]
#[path = "held_tracker_test.rs"]
mod tests;
