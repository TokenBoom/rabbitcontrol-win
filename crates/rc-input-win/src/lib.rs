//! RabbitControl Windows 输入注入与捕获。
//!
//! # 注入（被控侧）
//!
//! `SendInput` 注入键鼠事件。坐标经 core 的归一化协议还原后按
//! 虚拟屏映射（`MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` 覆盖
//! 多显示器）；对 UAC 安全桌面/锁屏等高完整性上下文，普通用户进程
//! 的 SendInput 会被 UIPI 拦截——这些场景由 rc-daemon（LocalSystem
//! 服务）代理注入，用户会话代理经命名管道转发事件。
//!
//! # 捕获（主控侧）
//!
//! 低级钩子捕获（`WH_KEYBOARD_LL`/`WH_MOUSE_LL`）暂未启用：win 客户端
//! 的会话输入走 XAML Island 指针/键盘事件（见 rc-ui session_view），
//! 全局重定向属后续体验项。

#![deny(missing_docs)]
#![allow(unsafe_code)] // SendInput / GetSystemMetrics FFI 边界

use std::time::Duration;

use rc_input::{InputCapture, InputEvent, InputInjector, KeyboardLockState, MouseButton};
use rc_types::{Error, Result};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, VK_CAPITAL, VK_NUMLOCK, VK_SCROLL,
};
pub mod proxy;
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

/// 滚轮一格的 Windows 单位（WHEEL_DELTA）。
const WHEEL_DELTA: i32 = 120;

/// Windows 输入注入桥（对应 macOS `InputBridge`）。
pub struct InputBridge {
    origin_x: f64,
    origin_y: f64,
    screen_w: u32,
    screen_h: u32,
}

impl InputBridge {
    /// 创建面向主显示器的注入桥。
    pub fn for_main_display() -> Result<Self> {
        Ok(Self {
            origin_x: 0.0,
            origin_y: 0.0,
            screen_w: 1920,
            screen_h: 1080,
        })
    }

    /// 归一化坐标（0..=65535 相对目标屏）→ 虚拟屏绝对坐标（0..=65535）。
    fn to_virtual(&self, x: u16, y: u16) -> (i32, i32) {
        let (vx, vy, vw, vh) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        let vw = vw.max(1) as f64;
        let vh = vh.max(1) as f64;
        // 目标屏内物理坐标
        let px = self.origin_x + (x as f64 / 65535.0) * self.screen_w as f64;
        let py = self.origin_y + (y as f64 / 65535.0) * self.screen_h as f64;
        // 映射到虚拟屏归一化
        let nx = ((px - vx as f64) * 65535.0 / vw).round() as i32;
        let ny = ((py - vy as f64) * 65535.0 / vh).round() as i32;
        (nx.clamp(0, 65535), ny.clamp(0, 65535))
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
                    wVk: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY(0),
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
                    wVk: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY(0),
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

/// 构造锁定键的 down + up 翻转脉冲（与真实按键同一形态）。
///
/// `wVk` 与 `wScan` 都给（部分应用只认扫描码、部分只认虚拟键）；NumLock
/// 是扩展键，要带 `KEYEVENTF_EXTENDEDKEY`（否则数字小键盘态可能不翻转）。
fn lock_flip_inputs(vk: u16, scancode: u16, extended: bool) -> Vec<INPUT> {
    let make = |pressed: bool| {
        let mut flags = 0u32;
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY.0;
        }
        if !pressed {
            flags |= KEYEVENTF_KEYUP.0;
        }
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY(vk),
                    wScan: scancode,
                    dwFlags: windows::Win32::UI::Input::KeyboardAndMouse::KEYBD_EVENT_FLAGS(flags),
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    };
    vec![make(true), make(false)]
}

fn lock_toggle_state(vk: u16) -> bool {
    unsafe { (GetKeyState(vk as i32) & 1) != 0 }
}

/// 构造鼠标 INPUT。
fn mouse_input(flags: u32, mouse_data: i32, dx: i32, dy: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: windows::Win32::UI::Input::KeyboardAndMouse::MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data as u32,
                dwFlags: windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS(flags),
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// 构造键盘 INPUT（Set-1 扫描码注入；E0 前缀键加 EXTENDEDKEY 标志）。
fn key_input(scancode: u16, pressed: bool) -> INPUT {
    let extended = (scancode & 0xE000) == 0xE000;
    let code = scancode & 0xFF;
    let mut flags = KEYEVENTF_SCANCODE.0;
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY.0;
    }
    if !pressed {
        flags |= KEYEVENTF_KEYUP.0;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY(0),
                wScan: code,
                dwFlags: windows::Win32::UI::Input::KeyboardAndMouse::KEYBD_EVENT_FLAGS(flags),
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

impl InputInjector for InputBridge {
    fn inject(&mut self, events: &[InputEvent]) -> Result<()> {
        for event in events {
            let inputs: Vec<INPUT> = match event {
                InputEvent::MouseMove { x, y } => {
                    let (nx, ny) = self.to_virtual(*x, *y);
                    vec![mouse_input(
                        (MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK).0,
                        0,
                        nx,
                        ny,
                    )]
                }
                InputEvent::MouseButton { button, pressed } => {
                    let (down, up, data) = match button {
                        MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
                        MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
                        MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
                        MouseButton::X1 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 1),
                        MouseButton::X2 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 2),
                    };
                    let flag = if *pressed { down.0 } else { up.0 };
                    vec![mouse_input(flag, data, 0, 0)]
                }
                InputEvent::MouseWheel { delta, horizontal } => {
                    let data = (*delta as i32) * WHEEL_DELTA;
                    let flag = if *horizontal {
                        MOUSEEVENTF_HWHEEL.0
                    } else {
                        MOUSEEVENTF_WHEEL.0
                    };
                    vec![mouse_input(flag, data, 0, 0)]
                }
                // 像素级平滑滚轮（触控板）：Windows 的滚轮增量本来就是 1/120 格为单位的整数，
                // 精密触控板在本机大约就是 1 像素对 1 个单位——现代应用按比例平滑滚动，
                // 老应用自己攒满 120 才滚一格。方向按 core 的约定换算：dy 向上为正（与
                // Windows 垂直滚轮一致），dx 向左为正（Windows 水平滚轮向右为正，要取反）。
                InputEvent::MouseWheelPixel { dx, dy } => {
                    let mut inputs = Vec::with_capacity(2);
                    if *dy != 0 {
                        inputs.push(mouse_input(MOUSEEVENTF_WHEEL.0, i32::from(*dy), 0, 0));
                    }
                    if *dx != 0 {
                        inputs.push(mouse_input(MOUSEEVENTF_HWHEEL.0, -i32::from(*dx), 0, 0));
                    }
                    inputs
                }
                // CapsLock（0x3A）按 core v0.2.76 的边沿脉冲协议：pressed == true
                // 时本条 down 让被控端翻转一次，pressed == false 的 up 是幂等抬起、
                // 绝不二次翻转（桥是无状态的，没有「按住」概念，也就没有 Drop 误放）。
                InputEvent::Key {
                    scancode,
                    pressed,
                    modifiers: _,
                } => vec![key_input(*scancode, *pressed)],
                InputEvent::Sync => Vec::new(),
            };
            if inputs.is_empty() {
                continue;
            }
            let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
            if sent as usize != inputs.len() {
                // UIPI 拦截（锁屏/UAC/提权窗口）：降级到 daemon（LocalSystem）代理注入
                if proxy::proxy_inject(std::slice::from_ref(event)).map_err(Error::InvalidConfig)? {
                    continue;
                }
                return Err(Error::InvalidConfig(format!(
                    "SendInput 只注入 {sent}/{} 条且守护代理不可达（目标上下文拒注入）",
                    inputs.len()
                )));
            }
        }
        Ok(())
    }

    fn set_screen_size(&mut self, w: u32, h: u32) {
        self.screen_w = w;
        self.screen_h = h;
    }

    fn set_screen_bounds(&mut self, origin_x: f64, origin_y: f64, w: u32, h: u32) {
        self.origin_x = origin_x;
        self.origin_y = origin_y;
        self.screen_w = w;
        self.screen_h = h;
    }

    /// 把被控端键盘锁定键对齐到请求状态（core v0.2.76 的 `SetLockState`）。
    ///
    /// 只翻「请求了且与当前硬件态不同」的键；返回对齐后的实际状态快照
    /// （`host_bridge` 据此自动回发 `HostLockState`，并向单窗模式透传
    /// `apply_hardware = false` 防止双写）。
    fn sync_lock_state(
        &mut self,
        caps_lock: Option<bool>,
        num_lock: Option<bool>,
        scroll_lock: Option<bool>,
    ) -> Result<Option<KeyboardLockState>> {
        // (vk, scancode, extended)：NumLock 的扫描码是扩展键 0xE045，按桥内
        // key_input 的约定拆成 (0xE045, extended=true)
        let keys = [
            (VK_CAPITAL.0, 0x3A, false),
            (VK_NUMLOCK.0, 0x45, true),
            (VK_SCROLL.0, 0x46, false),
        ];
        let desired = [caps_lock, num_lock, scroll_lock];
        let mut flips = Vec::new();
        for ((vk, scan, extended), want) in keys.iter().zip(desired.iter()) {
            let Some(want) = want else {
                continue;
            };
            if *want != lock_toggle_state(*vk) {
                flips.push((*vk, *scan, *extended));
            }
        }
        for (vk, scan, extended) in flips {
            let inputs = lock_flip_inputs(vk, scan, extended);
            let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
            if sent as usize != inputs.len() {
                return Err(Error::InvalidConfig(format!(
                    "锁定键翻转只注入 {sent}/{} 条（目标上下文拒注入）",
                    inputs.len()
                )));
            }
        }
        // 翻转后重读实际硬件态回传（不是回显请求值：UIPI 拦截等失败场景
        // 如实上报，控制端下一轮时机再对齐）
        Ok(Some(KeyboardLockState {
            caps_lock: lock_toggle_state(VK_CAPITAL.0),
            num_lock: lock_toggle_state(VK_NUMLOCK.0),
            scroll_lock: lock_toggle_state(VK_SCROLL.0),
        }))
    }

    fn inject_unicode_text(&mut self, text: &str) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let inputs = build_unicode_inputs(text);
        if inputs.is_empty() {
            return Ok(());
        }
        let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
        if sent as usize != inputs.len() {
            return Err(Error::InvalidConfig(format!(
                "SendInput Unicode 只注入 {sent}/{} 条",
                inputs.len()
            )));
        }
        Ok(())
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
mod tests {
    use super::*;

    #[test]
    fn key_input_encodes_extended_and_up_flags() {
        // union 不可模式匹配，直接字段访问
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
        let inputs = wheel_inputs(2, false);
        let mi = unsafe { &inputs[0].Anonymous.mi };
        assert_eq!(mi.mouseData, 2 * WHEEL_DELTA as u32);
        assert_eq!(mi.dwFlags.0, MOUSEEVENTF_WHEEL.0);
    }

    fn wheel_inputs(delta: i16, horizontal: bool) -> Vec<INPUT> {
        let data = delta as i32 * WHEEL_DELTA;
        let flag = if horizontal {
            MOUSEEVENTF_HWHEEL.0
        } else {
            MOUSEEVENTF_WHEEL.0
        };
        vec![mouse_input(flag, data, 0, 0)]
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
    fn sync_lock_state_without_requests_only_reports_state() {
        // 全 None = 三键都保持：不发任何输入，只读回当前硬件态
        let mut bridge = InputBridge::for_main_display().expect("注入桥");
        let state = bridge
            .sync_lock_state(None, None, None)
            .expect("只读同步不应失败")
            .expect("应返回状态快照");
        let snap = rc_win32core::keyboard::keyboard_lock_state();
        assert_eq!(state.caps_lock, snap.caps_lock);
        assert_eq!(state.num_lock, snap.num_lock);
        assert_eq!(state.scroll_lock, snap.scroll_lock);
    }

    #[test]
    fn build_unicode_inputs_encodes_ascii_cjk_and_surrogate_pair() {
        // ASCII + 中文 + Emoji（代理对 U+1F600 = 0xD83D, 0xDE00）共 4 个 UTF-16 码元 = 8 条键鼠事件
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
}
