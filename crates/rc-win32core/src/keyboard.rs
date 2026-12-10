//! 键盘锁定键状态（CapsLock / NumLock / ScrollLock）。
//!
//! 控制端在会话就绪、会话窗口获得焦点、退出只读观看时读取本机锁定态，
//! 经 core 的 `SetLockState` 控制面把被控端对齐到本机状态（core v0.2.76）。

#![allow(unsafe_code)] // GetKeyState FFI 边界（模块内仅此一处系统调用）

use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CAPITAL, VK_NUMLOCK, VK_SCROLL};

/// 本机键盘锁定键状态快照（`true` = 锁定开启）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeyboardLockSnapshot {
    /// 大写锁定（CapsLock）。
    pub caps_lock: bool,
    /// 数字小键盘锁定（NumLock）。
    pub num_lock: bool,
    /// 滚动锁定（ScrollLock）。
    pub scroll_lock: bool,
}

/// 读取本机键盘锁定键状态：`GetKeyState` 的低序位（bit 0）= 开关态。
///
/// 只读系统键态，不注入任何输入；线程安全（`GetKeyState` 按调用线程的
/// 键盘状态表返回，主界面在 UI 线程上调用）。
pub fn keyboard_lock_state() -> KeyboardLockSnapshot {
    let toggle = |vk: i32| unsafe { (GetKeyState(vk) & 1) != 0 };
    KeyboardLockSnapshot {
        caps_lock: toggle(VK_CAPITAL.0 as i32),
        num_lock: toggle(VK_NUMLOCK.0 as i32),
        scroll_lock: toggle(VK_SCROLL.0 as i32),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn keyboard_lock_state_reads_without_input() {
        // 只读键态：三种状态都取得到，且进程没有被注入任何按键
        let snap = super::keyboard_lock_state();
        let again = super::keyboard_lock_state();
        assert_eq!(snap, again, "两次连续读取应当一致（没有输入事件插入）");
    }
}
