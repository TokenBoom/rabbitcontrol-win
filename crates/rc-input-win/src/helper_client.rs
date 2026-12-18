//! 连接 Session N `desktop-helper` 的惰性持久化输入客户端。
//!
//! 关键不变量：
//! - **惰性建连**：不在 `InputBridge::for_main_display()` 构造时建连（零影响单测与 `rc-cli`）；
//! - **自动重放 `SetScreenBounds`**：每次新建或重连管道后，立即重放最近一次保存的目标显示器
//!   `(origin_x, origin_y, width, height)`，确保高 DPI 与多显示器绝对坐标永远与客户端一致；
//! - **断连退避冷却**：守护服务/辅助器未运行（便携模式）时，失败后施加 250 ms 连接冷却，
//!   避免每次键鼠事件反复 250 ms 重连拖慢普通桌面交互；
//! - [`wake_display_nudge_via_helper`] 供 `rc-platform-win` 注册亮屏微移唤醒钩子使用。

use std::time::{Duration, Instant};

use rc_appcore::desktop_ipc::{
    decode_response, desktop_pipe_name, encode_input_events, encode_request, DesktopRequest,
    DesktopResponse, HelperInputEvent, LockScreenGate,
};
use rc_appcore::named_pipe::{current_session_id, pipe_server_exists, PersistentPipeClient};
use rc_input::{InputEvent, MouseButton};
use zeroize::Zeroize;

/// 建连超时（毫秒）。
const CONNECT_TIMEOUT_MS: u32 = 250;
/// 单次输入指令往返超时（毫秒）。
const IO_TIMEOUT_MS: u32 = 400;
/// 紧急松键（`release_all_held`）建连超时（毫秒），保证一次重连往返落在同步等待窗内。
const URGENT_CONNECT_TIMEOUT_MS: u32 = 150;
/// 紧急松键与停机清理的单次往返超时（毫秒）。
const URGENT_IO_TIMEOUT_MS: u32 = 250;
/// 建连失败后的冷却间隔（便携模式防高频重试阻塞）。
const RECONNECT_COOLDOWN: Duration = Duration::from_millis(250);

/// 目标显示器物理边界（供辅助器映射虚拟桌面绝对坐标）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HelperScreenBounds {
    pub(crate) origin_x: i32,
    pub(crate) origin_y: i32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl Default for HelperScreenBounds {
    fn default() -> Self {
        Self {
            origin_x: 0,
            origin_y: 0,
            width: 1920,
            height: 1080,
        }
    }
}

/// 惰性建连的 Session N `desktop-helper` 输入客户端（由 `rc-win-input` 单线程独占）。
pub(crate) struct HelperInputClient {
    pipe: Option<PersistentPipeClient>,
    last_bounds: HelperScreenBounds,
    bounds_synced: bool,
    last_connect_fail: Option<Instant>,
}

impl HelperInputClient {
    /// 创建惰性客户端（不触发任何 I/O）。
    pub(crate) fn new() -> Self {
        Self {
            pipe: None,
            last_bounds: HelperScreenBounds::default(),
            bounds_synced: false,
            last_connect_fail: None,
        }
    }

    fn disconnect(&mut self) {
        self.pipe = None;
        self.bounds_synced = false;
    }

    /// 记录最新显示器物理边界；若边界未变且已同步则直接跳过零 IPC，否则在已连状态下同步下发。
    pub(crate) fn set_screen_bounds(&mut self, bounds: HelperScreenBounds) {
        if bounds.width == 0 || bounds.height == 0 {
            return;
        }
        if bounds == self.last_bounds && self.bounds_synced {
            return;
        }
        self.last_bounds = bounds;
        self.bounds_synced = false;
        if self.pipe.is_some() && self.send_bounds_on_existing(bounds).is_err() {
            self.disconnect();
        }
    }

    /// 校验 `SetScreenBounds` 响应（仅 `DesktopResponse::Ok` 视作同步成功）。
    pub(crate) fn validate_bounds_response(resp: DesktopResponse) -> Result<(), String> {
        match resp {
            DesktopResponse::Ok => Ok(()),
            DesktopResponse::Error { message } => Err(message),
            other => Err(format!(
                "desktop-helper SetScreenBounds 返回非预期响应：{other:?}"
            )),
        }
    }

    fn send_bounds_on_existing_with_timeout(
        &mut self,
        bounds: HelperScreenBounds,
        io_timeout_ms: u32,
    ) -> Result<(), String> {
        let req = DesktopRequest::SetScreenBounds {
            origin_x: bounds.origin_x,
            origin_y: bounds.origin_y,
            width: bounds.width,
            height: bounds.height,
        };
        let resp = self.send_on_existing_with_timeout(&req, io_timeout_ms)?;
        Self::validate_bounds_response(resp)?;
        self.bounds_synced = true;
        Ok(())
    }

    fn send_bounds_on_existing(&mut self, bounds: HelperScreenBounds) -> Result<(), String> {
        self.send_bounds_on_existing_with_timeout(bounds, IO_TIMEOUT_MS)
    }

    /// 经辅助器批量注入输入事件（断连时自动重连并重放 `SetScreenBounds` 后重试一次）。
    pub(crate) fn inject_events(&mut self, events: &[HelperInputEvent]) -> Result<(), String> {
        if events.is_empty() {
            return Ok(());
        }
        let req = DesktopRequest::InjectEvents {
            wire_bytes: encode_input_events(events),
            lock_gate: LockScreenGate::None,
        };
        match self.round_trip_with_reconnect(&req)? {
            DesktopResponse::Ok => Ok(()),
            DesktopResponse::Error { message } => Err(message),
            other => Err(format!("desktop-helper 返回非预期响应：{other:?}")),
        }
    }

    /// 紧急批量释放事件（用于 `release_all_held`）：使用更短超时，并可按需绕过一次重连冷却。
    pub(crate) fn inject_events_urgent(
        &mut self,
        events: &[HelperInputEvent],
        bypass_cooldown: bool,
    ) -> Result<(), String> {
        if events.is_empty() {
            return Ok(());
        }
        let req = DesktopRequest::InjectEvents {
            wire_bytes: encode_input_events(events),
            lock_gate: LockScreenGate::None,
        };
        match self.round_trip_with_timeouts(
            &req,
            URGENT_CONNECT_TIMEOUT_MS,
            URGENT_IO_TIMEOUT_MS,
            bypass_cooldown,
        )? {
            DesktopResponse::Ok => Ok(()),
            DesktopResponse::Error { message } => Err(message),
            other => Err(format!("desktop-helper 紧急释放返回非预期响应：{other:?}")),
        }
    }

    /// 仅在已存在管道连接时发送紧急释放（用于 `Drop` 停机兜底，绝不触发重连阻塞）。
    pub(crate) fn inject_events_on_existing_urgent(
        &mut self,
        events: &[HelperInputEvent],
    ) -> Result<(), String> {
        if events.is_empty() {
            return Ok(());
        }
        if self.pipe.is_none() {
            return Err("desktop-helper 未连接".to_string());
        }
        let req = DesktopRequest::InjectEvents {
            wire_bytes: encode_input_events(events),
            lock_gate: LockScreenGate::None,
        };
        match self.send_on_existing_with_timeout(&req, URGENT_IO_TIMEOUT_MS) {
            Ok(DesktopResponse::Ok) => Ok(()),
            Ok(DesktopResponse::Error { message }) => Err(message),
            Ok(other) => Err(format!("desktop-helper 停机释放返回非预期响应：{other:?}")),
            Err(err) => {
                self.disconnect();
                Err(err)
            }
        }
    }

    /// 经辅助器注入 UTF-8 Unicode 文本（用于锁屏/UAC 密码框或管理员窗口中文输入）。
    pub(crate) fn inject_unicode(&mut self, text: &str) -> Result<(), String> {
        if text.is_empty() {
            return Ok(());
        }
        let req = DesktopRequest::InjectUnicode {
            text: text.to_string(),
            lock_gate: LockScreenGate::None,
        };
        match self.round_trip_with_reconnect(&req)? {
            DesktopResponse::Ok => Ok(()),
            DesktopResponse::Error { message } => Err(message),
            other => Err(format!("desktop-helper Unicode 返回非预期响应：{other:?}")),
        }
    }

    /// 经辅助器同步 CapsLock / NumLock / ScrollLock 状态并返回同步后硬件快照。
    pub(crate) fn sync_lock_state(
        &mut self,
        caps: Option<bool>,
        num: Option<bool>,
        scroll: Option<bool>,
    ) -> Result<(bool, bool, bool), String> {
        let req = DesktopRequest::SyncLockState { caps, num, scroll };
        match self.round_trip_with_reconnect(&req)? {
            DesktopResponse::LockState { caps, num, scroll } => Ok((caps, num, scroll)),
            DesktopResponse::Error { message } => Err(message),
            other => Err(format!(
                "desktop-helper 锁定键同步返回非预期响应：{other:?}"
            )),
        }
    }

    fn round_trip_with_reconnect(
        &mut self,
        req: &DesktopRequest,
    ) -> Result<DesktopResponse, String> {
        self.round_trip_with_timeouts(req, CONNECT_TIMEOUT_MS, IO_TIMEOUT_MS, false)
    }

    fn round_trip_with_timeouts(
        &mut self,
        req: &DesktopRequest,
        connect_timeout_ms: u32,
        io_timeout_ms: u32,
        bypass_cooldown: bool,
    ) -> Result<DesktopResponse, String> {
        // 先尝试既有连接；若刚断连则立即重连（含自动重放 SetScreenBounds）重试一次
        if self.pipe.is_some() {
            match self.send_on_existing_with_timeout(req, io_timeout_ms) {
                Ok(resp) => return Ok(resp),
                Err(_) => {
                    self.disconnect();
                }
            }
        }
        self.ensure_connected_with_timeouts(connect_timeout_ms, io_timeout_ms, bypass_cooldown)?;
        match self.send_on_existing_with_timeout(req, io_timeout_ms) {
            Ok(resp) => Ok(resp),
            Err(err) => {
                self.disconnect();
                Err(err)
            }
        }
    }

    fn ensure_connected_with_timeouts(
        &mut self,
        connect_timeout_ms: u32,
        io_timeout_ms: u32,
        bypass_cooldown: bool,
    ) -> Result<(), String> {
        if self.pipe.is_some() {
            return Ok(());
        }
        if !bypass_cooldown {
            if let Some(failed_at) = self.last_connect_fail {
                if failed_at.elapsed() < RECONNECT_COOLDOWN {
                    return Err("desktop-helper 重连冷却中".to_string());
                }
            }
        }
        let pipe_name = desktop_pipe_name(current_session_id());
        let client = match PersistentPipeClient::connect(&pipe_name, connect_timeout_ms) {
            Ok(c) => c,
            Err(err) => {
                self.last_connect_fail = Some(Instant::now());
                return Err(format!("连接 {pipe_name} 失败：{err}"));
            }
        };
        self.last_connect_fail = None;
        self.pipe = Some(client);
        self.bounds_synced = false;
        // 每次建连/重连后必须自动重放最近一次 SetScreenBounds，防止高 DPI / 副屏坐标错位
        if let Err(err) = self.send_bounds_on_existing_with_timeout(self.last_bounds, io_timeout_ms)
        {
            self.disconnect();
            self.last_connect_fail = Some(Instant::now());
            return Err(format!("重放 SetScreenBounds 失败：{err}"));
        }
        Ok(())
    }

    fn send_on_existing_with_timeout(
        &self,
        req: &DesktopRequest,
        io_timeout_ms: u32,
    ) -> Result<DesktopResponse, String> {
        let Some(pipe) = self.pipe.as_ref() else {
            return Err("desktop-helper 未连接".to_string());
        };
        let bytes = encode_request(req)?;
        let reply = pipe
            .round_trip(&bytes, io_timeout_ms)
            .map_err(|e| e.to_string())?;
        decode_response(&reply)
    }
}

/// 将 `rc_input::InputEvent` 映射为跨进程紧凑 [`HelperInputEvent`]。
pub(crate) fn to_helper_event(event: &InputEvent) -> Option<HelperInputEvent> {
    match *event {
        InputEvent::MouseMove { x, y } => Some(HelperInputEvent::MouseMove { x, y }),
        InputEvent::MouseButton { button, pressed } => Some(HelperInputEvent::MouseButton {
            button: mouse_button_code(button),
            pressed,
        }),
        InputEvent::MouseWheel { delta, horizontal } => {
            Some(HelperInputEvent::MouseWheel { delta, horizontal })
        }
        InputEvent::MouseWheelPixel { dx, dy } => {
            Some(HelperInputEvent::MouseWheelPixel { dx, dy })
        }
        InputEvent::Key {
            scancode,
            pressed,
            modifiers: _,
        } => Some(HelperInputEvent::Key { scancode, pressed }),
        InputEvent::Sync => None,
    }
}

/// 将 [`MouseButton`] 映射为紧凑线协议编码（`0..=4`）。
pub(crate) fn mouse_button_code(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::X1 => 3,
        MouseButton::X2 => 4,
    }
}

/// 鼠标按键对应的 5-bit 持键位掩码（追踪哪些键经辅助器按下，确保抬起也走辅助器不卡键）。
pub(crate) fn mouse_button_mask(button: MouseButton) -> u8 {
    1u8 << mouse_button_code(button)
}

/// 快速零阻塞探测当前会话的 `desktop-helper` 管道是否在线（供 `supports_desktop_unlock` 热路径判定）。
///
/// Session 0（Windows 服务会话）直接返回 `false`。
pub fn is_desktop_helper_available() -> bool {
    let sid = current_session_id();
    if sid == 0 {
        return false;
    }
    pipe_server_exists(&desktop_pipe_name(sid))
}

/// 附带 [`LockScreenGate`] 的锁屏注入回执分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GatedInjectResult {
    /// 服务端原子门禁放行并已完成 `SendInput`。
    Injected,
    /// 服务端原子门禁检测到 WTS 会话已解除锁屏（未执行 `SendInput`）。
    LockScreenCleared,
    /// WTS 仍处于锁屏态，但活动输入桌面尚非 `"Winlogon"`（未执行 `SendInput`）。
    WinlogonNotReady,
}

/// 供锁屏密码解锁工作线程独占使用的一次性 `desktop-helper` 输入通道（独立连接，零竞争热输入线程）。
pub(crate) struct OneShotHelperClient {
    pipe: PersistentPipeClient,
}

impl OneShotHelperClient {
    /// 连接到当前会话的 `desktop-helper` 命名管道。
    pub(crate) fn connect() -> Result<Self, String> {
        let sid = current_session_id();
        if sid == 0 {
            return Err("当前运行在 Session 0，无法连接交互会话 desktop-helper".to_string());
        }
        let pipe_name = desktop_pipe_name(sid);
        let pipe = PersistentPipeClient::connect(&pipe_name, 400)
            .map_err(|err| format!("连接 desktop-helper（{pipe_name}）失败：{err}"))?;
        Ok(Self { pipe })
    }

    /// 经辅助器在当前活动输入桌面批量注入键鼠事件，附带服务端原子锁屏门禁。
    pub(crate) fn inject_events_gated(
        &self,
        events: &[HelperInputEvent],
        lock_gate: LockScreenGate,
    ) -> Result<GatedInjectResult, String> {
        if events.is_empty() {
            return Ok(GatedInjectResult::Injected);
        }
        let req = DesktopRequest::InjectEvents {
            wire_bytes: encode_input_events(events),
            lock_gate,
        };
        self.send_gated(&req)
    }

    /// 经辅助器在当前活动输入桌面注入 Unicode 文本，附带服务端原子锁屏门禁并立即擦除临时缓冲。
    pub(crate) fn inject_unicode_gated(
        &self,
        text: &str,
        lock_gate: LockScreenGate,
    ) -> Result<GatedInjectResult, String> {
        if text.is_empty() {
            return Ok(GatedInjectResult::Injected);
        }
        let mut req = DesktopRequest::InjectUnicode {
            text: text.to_string(),
            lock_gate,
        };
        let res = self.send_gated(&req);
        if let DesktopRequest::InjectUnicode {
            text: ref mut s, ..
        } = req
        {
            s.zeroize();
        }
        res
    }

    fn send_gated(&self, req: &DesktopRequest) -> Result<GatedInjectResult, String> {
        let mut bytes = encode_request(req)?;
        let raw_res = self.pipe.round_trip(&bytes, IO_TIMEOUT_MS);
        bytes.zeroize();
        let raw = raw_res.map_err(|e| format!("desktop-helper 通信失败：{e}"))?;
        match decode_response(&raw)? {
            DesktopResponse::Ok => Ok(GatedInjectResult::Injected),
            DesktopResponse::LockScreenCleared => Ok(GatedInjectResult::LockScreenCleared),
            DesktopResponse::WinlogonNotReady => Ok(GatedInjectResult::WinlogonNotReady),
            DesktopResponse::Error { message } => Err(message),
            other => Err(format!("desktop-helper 返回非预期响应：{other:?}")),
        }
    }
}

/// 经 Session N `desktop-helper` 在当前活动输入桌面执行一次亮屏微移唤醒（供 `rc-platform-win` 注册）。
///
/// 返回 `true` 表示辅助器已成功注入唤醒微移；返回 `false` 表示辅助器不可达（便携模式回退本进程微移）。
pub fn wake_display_nudge_via_helper() -> bool {
    let pipe_name = desktop_pipe_name(current_session_id());
    let Ok(client) = PersistentPipeClient::connect(&pipe_name, CONNECT_TIMEOUT_MS) else {
        return false;
    };
    let Ok(req) = encode_request(&DesktopRequest::WakeDisplayNudge) else {
        return false;
    };
    let Ok(raw) = client.round_trip(&req, IO_TIMEOUT_MS) else {
        return false;
    };
    matches!(decode_response(&raw), Ok(DesktopResponse::Ok))
}

#[cfg(test)]
#[path = "helper_client_tests.rs"]
mod tests;
