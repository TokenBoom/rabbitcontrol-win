//! RabbitControl Windows 输入注入与捕获。
//!
//! # 注入（被控侧）
//!
//! [`InputBridge`] 由专用无窗线程 `rc-win-input`（见 `worker`）驱动：
//! - 普通桌面非拖动场景直调本进程 `SendInput`（0.00 ms 额外开销）；
//! - 锁屏 / UAC 安全桌面 / 管理员提权窗口（含非前台提权窗 `WindowFromPoint` 首击穿透与拖动松键）
//!   经惰性持久化 `helper_client` 转发至 Session N `desktop-helper` 穿透 UIPI；
//! - 捕获 `Ctrl+Alt+Del` 后先向当前活跃路径释放已按修饰键再通知 Session 0 `rc-daemon` 执行 `SendSAS`。
//!
//! # 捕获（主控侧）
//!
//! 低级钩子捕获（`WH_KEYBOARD_LL`/`WH_MOUSE_LL`）暂未启用：win 客户端
//! 的会话输入走 XAML Island 指针/键盘事件（见 `rc-ui`）。

#![deny(missing_docs)]
#![allow(unsafe_code)] // SendInput / UTF-16 INPUT FFI 边界

mod display_probe;
mod held_state;
mod helper_client;
mod lock_screen_unlock;
mod wheel_axis;
mod worker;

use std::time::Duration;

use rc_input::{InputCapture, InputEvent, InputInjector, KeyboardLockState};
use rc_types::{Error, Result};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, VIRTUAL_KEY,
};

pub use helper_client::{is_desktop_helper_available, wake_display_nudge_via_helper};
pub use lock_screen_unlock::{type_password_into_lock_screen, LockScreenTypeOutcome};

/// Windows 输入注入桥（对应 macOS `InputBridge`；`Drop` 自动停机并 `join` 专用工作线程）。
pub struct InputBridge {
    worker: worker::InputWorkerHandle,
}

impl InputBridge {
    /// 创建面向主显示器的注入桥（惰性建连辅助器，零影响单测与 `rc-cli`）。
    pub fn for_main_display() -> Result<Self> {
        Ok(Self {
            worker: worker::InputWorkerHandle::spawn()?,
        })
    }

    /// 重置像素滚轮动态主轴判定状态（单应用窗口模式切换至不同窗口时隔离手势，不触发 I/O）。
    pub fn reset_wheel_axis(&self) {
        self.worker.reset_wheel_axis();
    }
}

/// 将 UTF-8 文本编码为 `KEYEVENTF_UNICODE` 键盘输入序列（含代理对）。
pub fn build_unicode_inputs(text: &str) -> Vec<INPUT> {
    let mut inputs = Vec::with_capacity(text.len() * 2);
    for unit in text.encode_utf16() {
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    inputs
}

impl InputInjector for InputBridge {
    fn inject(&mut self, events: &[InputEvent]) -> Result<()> {
        self.worker.enqueue_events(events);
        Ok(())
    }

    fn set_screen_size(&mut self, w: u32, h: u32) {
        self.worker.set_screen_bounds(0.0, 0.0, w, h);
    }

    fn set_screen_bounds(&mut self, origin_x: f64, origin_y: f64, w: u32, h: u32) {
        self.worker.set_screen_bounds(origin_x, origin_y, w, h);
    }

    fn sync_lock_state(
        &mut self,
        caps_lock: Option<bool>,
        num_lock: Option<bool>,
        scroll_lock: Option<bool>,
    ) -> Result<Option<KeyboardLockState>> {
        self.worker
            .sync_lock_state(caps_lock, num_lock, scroll_lock)
    }

    fn inject_unicode_text(&mut self, text: &str) -> Result<()> {
        self.worker.inject_unicode_text(text)
    }

    fn release_all_held(&mut self) -> Result<()> {
        self.worker.release_all_held()
    }
}

/// Windows 输入捕获（低级钩子，暂未启用——win 主控走 XAML 事件）。
pub struct HookInputCapture;

impl HookInputCapture {
    /// 安装低级键鼠钩子。
    pub fn new() -> Result<Self> {
        Err(Error::InvalidConfig(
            "low-level hook capture not yet implemented".into(),
        ))
    }
}

impl InputCapture for HookInputCapture {
    fn next_events(&mut self, _timeout: Duration) -> Result<Vec<InputEvent>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
#[path = "lib_tests.rs"]
mod tests;
