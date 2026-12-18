//! `desktop-helper` 唯一常驻无窗输入线程（`rc-helper-input`）。
//!
//! 核心不变量：
//! - 全进程仅有一条 `rc-helper-input` 线程持有 `!Send` 的 [`InputDesktopGuard`]，通过有界
//!   `mpsc::sync_channel(64)`（带回执 oneshot）安全复用多条已鉴权连接（`rc-win-input`、
//!   `WakeDisplayNudge`、GUI↔Agent 交接期零顶替断连、零跨线程 `SetThreadDesktop` 冲突）；
//! - 结合 `PerMonitorV2` 清单与 `SetProcessDpiAwarenessContext`，`GetSystemMetrics(SM_*VIRTUALSCREEN)`
//!   返回真实物理像素虚拟桌面，确保 125%/150%/200% DPI 缩放下锁屏与 UAC 鼠标坐标 100% 精准。

#![allow(unsafe_code)] // SendInput / GetSystemMetrics / GetKeyState FFI 边界

use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;

use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
    KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY, VK_CAPITAL,
    VK_NUMLOCK, VK_SCROLL,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use rc_appcore::desktop_ipc::{
    decode_input_events, DesktopRequest, DesktopResponse, HelperInputEvent, LockScreenGate,
};
use rc_win32core::desktop::{DesktopSwitch, InputDesktopGuard};
use zeroize::Zeroize;

use super::prelogin_gate::PreloginGate;

/// Windows 滚轮单格单位（`WHEEL_DELTA`）。
const WHEEL_DELTA: i32 = 120;
/// 输入分发队列容量（防异常客户端无界堆积内存）。
const INPUT_QUEUE_CAPACITY: usize = 64;
/// 单次 `InjectUnicode` 允许的最大 UTF-16 码元数量（防恶意超大字符串阻塞线程）。
const MAX_UNICODE_UNITS: usize = 4_096;

/// 单条输入管道连接的坐标映射边界（按连接隔离，避免全屏桥与单应用窗口桥互相覆盖）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenBounds {
    pub(crate) origin_x: i32,
    pub(crate) origin_y: i32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl Default for ScreenBounds {
    fn default() -> Self {
        Self {
            origin_x: 0,
            origin_y: 0,
            width: 1920,
            height: 1080,
        }
    }
}

impl ScreenBounds {
    /// 将相对目标显示器的归一化坐标 `(0..=65535)` 映射至虚拟桌面绝对坐标 `(0..=65535)`。
    pub(crate) fn to_virtual_coords(
        self,
        x: u16,
        y: u16,
        vx: i32,
        vy: i32,
        vw: i32,
        vh: i32,
    ) -> (i32, i32) {
        let vw = vw.max(1) as f64;
        let vh = vh.max(1) as f64;
        let px = f64::from(self.origin_x) + (f64::from(x) / 65535.0) * f64::from(self.width.max(1));
        let py =
            f64::from(self.origin_y) + (f64::from(y) / 65535.0) * f64::from(self.height.max(1));
        let nx = ((px - f64::from(vx)) * 65535.0 / vw).round() as i32;
        let ny = ((py - f64::from(vy)) * 65535.0 / vh).round() as i32;
        (nx.clamp(0, 65535), ny.clamp(0, 65535))
    }
}

struct InputReply {
    response: DesktopResponse,
    updated_bounds: Option<ScreenBounds>,
    should_close: bool,
}

enum InputCmd {
    Request {
        bounds: ScreenBounds,
        request: DesktopRequest,
        is_prelogin_client: bool,
        reply: mpsc::SyncSender<InputReply>,
    },
    Shutdown,
}

/// 唯一输入工作线程的线程安全派发句柄（多条连接共享复用，零冲突）。
pub struct HelperInputDispatcher {
    tx: mpsc::SyncSender<InputCmd>,
    worker: Option<JoinHandle<()>>,
}

impl HelperInputDispatcher {
    /// 启动唯一常驻无窗输入线程 `rc-helper-input`。
    pub fn start(prelogin_gate: Arc<PreloginGate>) -> Result<Self, String> {
        let (tx, rx) = mpsc::sync_channel::<InputCmd>(INPUT_QUEUE_CAPACITY);
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let worker = std::thread::Builder::new()
            .name("rc-helper-input".to_string())
            .spawn(move || input_worker_loop(rx, init_tx, prelogin_gate))
            .map_err(|e| format!("启动 rc-helper-input 线程失败：{e}"))?;
        init_rx
            .recv()
            .map_err(|_| "rc-helper-input 初始化意外中断".to_string())??;
        Ok(Self {
            tx,
            worker: Some(worker),
        })
    }

    /// 同步执行一条输入请求并等待回执；返回值第二项为 `true` 表示触发登录前零泄露门禁需立即断连。
    ///
    /// 每条输入管道连接在各自线程栈上持有独立的 `bounds`，仅在通过门禁且收到有效
    /// `SetScreenBounds` 回执后就地更新，杜绝全屏桌面桥与单应用窗口桥跨连接互相覆写坐标映射范围。
    pub fn execute(
        &self,
        bounds: &mut ScreenBounds,
        request: DesktopRequest,
        is_prelogin_client: bool,
    ) -> (DesktopResponse, bool) {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if let Err(mpsc::SendError(InputCmd::Request { mut request, .. })) =
            self.tx.send(InputCmd::Request {
                bounds: *bounds,
                request,
                is_prelogin_client,
                reply: reply_tx,
            })
        {
            zeroize_sensitive_request(&mut request);
            return (
                DesktopResponse::Error {
                    message: "输入工作线程已退出".to_string(),
                },
                true,
            );
        }
        match reply_rx.recv() {
            Ok(reply) => apply_input_reply(bounds, reply),
            Err(_) => (
                DesktopResponse::Error {
                    message: "输入工作线程未返回响应".to_string(),
                },
                true,
            ),
        }
    }
}

fn apply_input_reply(bounds: &mut ScreenBounds, reply: InputReply) -> (DesktopResponse, bool) {
    if !reply.should_close {
        if let Some(next) = reply.updated_bounds {
            *bounds = next;
        }
    }
    (reply.response, reply.should_close)
}

impl Drop for HelperInputDispatcher {
    fn drop(&mut self) {
        let _ = self.tx.send(InputCmd::Shutdown);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// 服务端原子锁屏注入门禁判定结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LockScreenGateVerdict {
    /// 放行本次 `SendInput`。
    Allow,
    /// WTS 会话已解除锁屏（严禁再向普通桌面投递密码）。
    LockScreenCleared,
    /// WTS 仍处于锁屏态，但当前活动输入桌面并非 `"Winlogon"`（fail-closed：拒绝空名、`Default`、`Screen-saver`）。
    WinlogonNotReady,
}

/// 判定服务端原子锁屏注入门禁是否放行（纯逻辑，供单测覆盖 `SwitchDesktop` 领先 `WTS_SESSION_UNLOCK`
/// 与 `UOI_NAME` 失败返回空名等 fail-closed 场景）。
pub(crate) fn evaluate_lock_screen_gate(
    gate: LockScreenGate,
    wts_locked: bool,
    desktop_name: &str,
) -> LockScreenGateVerdict {
    match gate {
        LockScreenGate::None => LockScreenGateVerdict::Allow,
        LockScreenGate::WtsLocked => {
            if wts_locked {
                LockScreenGateVerdict::Allow
            } else {
                LockScreenGateVerdict::LockScreenCleared
            }
        }
        LockScreenGate::WinlogonLocked => {
            if !wts_locked {
                LockScreenGateVerdict::LockScreenCleared
            } else if desktop_name.eq_ignore_ascii_case("winlogon") {
                LockScreenGateVerdict::Allow
            } else {
                LockScreenGateVerdict::WinlogonNotReady
            }
        }
    }
}

fn request_lock_gate(req: &DesktopRequest) -> LockScreenGate {
    match req {
        DesktopRequest::InjectEvents { lock_gate, .. }
        | DesktopRequest::InjectUnicode { lock_gate, .. } => *lock_gate,
        _ => LockScreenGate::None,
    }
}

fn zeroize_sensitive_request(req: &mut DesktopRequest) {
    if let DesktopRequest::InjectUnicode { text, .. } = req {
        text.zeroize();
    }
}

fn input_worker_loop(
    rx: mpsc::Receiver<InputCmd>,
    init_tx: mpsc::SyncSender<Result<(), String>>,
    prelogin_gate: Arc<PreloginGate>,
) {
    let mut desktop_guard = match InputDesktopGuard::new() {
        Ok(guard) => {
            let _ = init_tx.send(Ok(()));
            guard
        }
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };
    while let Ok(cmd) = rx.recv() {
        match cmd {
            InputCmd::Shutdown => break,
            InputCmd::Request {
                bounds,
                mut request,
                is_prelogin_client,
                reply,
            } => {
                // 每次执行输入前切到当前活动输入桌面（锁屏 Winlogon / UAC / Default）；失败严格 fail-closed
                let switch_res = desktop_guard.attach_input_desktop();
                let switched = match switch_res {
                    Ok(DesktopSwitch::Switched { .. }) => true,
                    Ok(DesktopSwitch::Unchanged { .. }) => false,
                    Err(err) => {
                        zeroize_sensitive_request(&mut request);
                        let _ = reply.send(InputReply {
                            response: DesktopResponse::Error {
                                message: format!("活动输入桌面不可用：{err}"),
                            },
                            updated_bounds: None,
                            should_close: is_prelogin_client,
                        });
                        continue;
                    }
                };
                if is_prelogin_client {
                    if let Err(reason) = prelogin_gate.check_allowed(&desktop_guard, switched) {
                        zeroize_sensitive_request(&mut request);
                        // 严禁向已登录 Default 桌面注入任何输入或修饰键抬起事件
                        let _ = reply.send(InputReply {
                            response: DesktopResponse::Error {
                                message: reason.to_string(),
                            },
                            updated_bounds: None,
                            should_close: true,
                        });
                        continue;
                    }
                }
                // 锁屏密码注入原子门禁：在 attach_input_desktop 之后、SendInput 之前当场复核 WTS 与桌面名
                let gate = request_lock_gate(&request);
                if gate != LockScreenGate::None {
                    let wts_locked = rc_win32core::is_wts_session_locked();
                    match evaluate_lock_screen_gate(gate, wts_locked, desktop_guard.current_name())
                    {
                        LockScreenGateVerdict::Allow => {}
                        LockScreenGateVerdict::LockScreenCleared => {
                            zeroize_sensitive_request(&mut request);
                            let _ = reply.send(InputReply {
                                response: DesktopResponse::LockScreenCleared,
                                updated_bounds: None,
                                should_close: false,
                            });
                            continue;
                        }
                        LockScreenGateVerdict::WinlogonNotReady => {
                            zeroize_sensitive_request(&mut request);
                            let _ = reply.send(InputReply {
                                response: DesktopResponse::WinlogonNotReady,
                                updated_bounds: None,
                                should_close: false,
                            });
                            continue;
                        }
                    }
                }
                let (response, updated_bounds) = handle_input_request(bounds, request);
                let _ = reply.send(InputReply {
                    response,
                    updated_bounds,
                    should_close: false,
                });
            }
        }
    }
    drop(desktop_guard);
}

fn build_injected_inputs(
    bounds: ScreenBounds,
    events: &[HelperInputEvent],
    vrect: (i32, i32, i32, i32),
) -> Vec<INPUT> {
    let (vx, vy, vw, vh) = vrect;
    let mut inputs = Vec::with_capacity(events.len() * 2);
    for &ev in events {
        match ev {
            HelperInputEvent::MouseMove { x, y } => {
                let (nx, ny) = bounds.to_virtual_coords(x, y, vx, vy, vw, vh);
                inputs.push(mouse_input(
                    (MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK).0,
                    0,
                    nx,
                    ny,
                ));
            }
            HelperInputEvent::MouseButton { button, pressed } => {
                let (down, up, data) = match button {
                    0 => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
                    1 => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
                    2 => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
                    3 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 1),
                    _ => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 2),
                };
                let flag = if pressed { down.0 } else { up.0 };
                inputs.push(mouse_input(flag, data, 0, 0));
            }
            HelperInputEvent::MouseWheel { delta, horizontal } => {
                let data = i32::from(delta) * WHEEL_DELTA;
                let flag = if horizontal {
                    MOUSEEVENTF_HWHEEL.0
                } else {
                    MOUSEEVENTF_WHEEL.0
                };
                inputs.push(mouse_input(flag, data, 0, 0));
            }
            HelperInputEvent::MouseWheelPixel { dx, dy } => {
                if dy != 0 {
                    inputs.push(mouse_input(MOUSEEVENTF_WHEEL.0, i32::from(dy), 0, 0));
                }
                if dx != 0 {
                    inputs.push(mouse_input(MOUSEEVENTF_HWHEEL.0, -i32::from(dx), 0, 0));
                }
            }
            HelperInputEvent::Key { scancode, pressed } => {
                inputs.push(key_input(scancode, pressed));
            }
        }
    }
    inputs
}

fn handle_input_request(
    bounds: ScreenBounds,
    req: DesktopRequest,
) -> (DesktopResponse, Option<ScreenBounds>) {
    match req {
        DesktopRequest::SetScreenBounds {
            origin_x,
            origin_y,
            width,
            height,
        } => {
            if width == 0 || height == 0 {
                return (
                    DesktopResponse::Error {
                        message: format!("非法的屏幕尺寸：{width}x{height}"),
                    },
                    None,
                );
            }
            let updated = ScreenBounds {
                origin_x,
                origin_y,
                width,
                height,
            };
            (DesktopResponse::Ok, Some(updated))
        }
        DesktopRequest::InjectEvents { wire_bytes, .. } => {
            let events = match decode_input_events(&wire_bytes) {
                Ok(e) => e,
                Err(err) => return (DesktopResponse::Error { message: err }, None),
            };
            if events.is_empty() {
                return (DesktopResponse::Ok, None);
            }
            let vrect = unsafe {
                (
                    GetSystemMetrics(SM_XVIRTUALSCREEN),
                    GetSystemMetrics(SM_YVIRTUALSCREEN),
                    GetSystemMetrics(SM_CXVIRTUALSCREEN),
                    GetSystemMetrics(SM_CYVIRTUALSCREEN),
                )
            };
            let inputs = build_injected_inputs(bounds, &events, vrect);
            (send_inputs(&inputs), None)
        }
        DesktopRequest::InjectUnicode { mut text, .. } => {
            let mut units: Vec<u16> = text.encode_utf16().take(MAX_UNICODE_UNITS).collect();
            text.zeroize();
            if units.is_empty() {
                return (DesktopResponse::Ok, None);
            }
            let mut inputs = Vec::with_capacity(units.len() * 2);
            for &unit in &units {
                inputs.push(unicode_input(unit, false));
                inputs.push(unicode_input(unit, true));
            }
            units.zeroize();
            let resp = send_inputs(&inputs);
            for inp in &mut inputs {
                unsafe {
                    std::ptr::write_volatile(inp, INPUT::default());
                }
            }
            (resp, None)
        }
        DesktopRequest::SyncLockState { caps, num, scroll } => {
            let keys = [
                (VK_CAPITAL.0, 0x3A, false, caps),
                (VK_NUMLOCK.0, 0x45, true, num),
                (VK_SCROLL.0, 0x46, false, scroll),
            ];
            let mut flips = Vec::new();
            for (vk, scancode, extended, desired) in keys {
                let Some(want) = desired else {
                    continue;
                };
                if want != lock_toggle_state(vk) {
                    flips.push(lock_flip_input(vk, scancode, extended, true));
                    flips.push(lock_flip_input(vk, scancode, extended, false));
                }
            }
            if !flips.is_empty() {
                if let DesktopResponse::Error { message } = send_inputs(&flips) {
                    return (DesktopResponse::Error { message }, None);
                }
            }
            (
                DesktopResponse::LockState {
                    caps: lock_toggle_state(VK_CAPITAL.0),
                    num: lock_toggle_state(VK_NUMLOCK.0),
                    scroll: lock_toggle_state(VK_SCROLL.0),
                },
                None,
            )
        }
        DesktopRequest::WakeDisplayNudge => {
            let inputs = [
                mouse_input(MOUSEEVENTF_MOVE.0, 0, 1, 0),
                mouse_input(MOUSEEVENTF_MOVE.0, 0, -1, 0),
            ];
            (send_inputs(&inputs), None)
        }
        _ => (
            DesktopResponse::Error {
                message: "输入会话不接受采集指令".to_string(),
            },
            None,
        ),
    }
}

fn send_inputs(inputs: &[INPUT]) -> DesktopResponse {
    if inputs.is_empty() {
        return DesktopResponse::Ok;
    }
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent as usize == inputs.len() {
        DesktopResponse::Ok
    } else {
        DesktopResponse::Error {
            message: format!("SendInput 仅注入 {sent}/{} 条", inputs.len()),
        }
    }
}

fn mouse_input(flags: u32, mouse_data: i32, dx: i32, dy: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data as u32,
                dwFlags: MOUSE_EVENT_FLAGS(flags),
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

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
                wVk: VIRTUAL_KEY(0),
                wScan: code,
                dwFlags: KEYBD_EVENT_FLAGS(flags),
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn unicode_input(unit: u16, keyup: bool) -> INPUT {
    let flags = if keyup {
        KEYEVENTF_UNICODE | KEYEVENTF_KEYUP
    } else {
        KEYEVENTF_UNICODE
    };
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: unit,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn lock_flip_input(vk: u16, scancode: u16, extended: bool, pressed: bool) -> INPUT {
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
                wVk: VIRTUAL_KEY(vk),
                wScan: scancode,
                dwFlags: KEYBD_EVENT_FLAGS(flags),
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn lock_toggle_state(vk: u16) -> bool {
    unsafe { (GetKeyState(i32::from(vk)) & 1) != 0 }
}

#[cfg(test)]
#[path = "input_tests.rs"]
mod tests;
