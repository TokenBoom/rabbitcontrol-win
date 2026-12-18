//! 用户态被控进程 ↔ Session N `LocalSystem` 桌面辅助器（`desktop-helper`）IPC 协议。
//!
//! 承载在 [`crate::named_pipe::ConcurrentPipeServer`] / [`crate::named_pipe::PersistentPipeClient`]
//! 的 4 字节小端长度前缀双工流上，覆盖两类极简受限能力：
//! - **Capture 会话**：仅在锁屏 / UAC 安全桌面期启用，通过 3 槽只读匿名 NT Shared Texture 句柄
//!   （或跨 GPU/FL10.0 匿名 `FILE_MAP_READ` 共享内存兜底）回传桌面帧与光标形状；
//! - **Input 会话**：仅在锁屏 / UAC / 提权管理员窗口（UIPI）期启用，转发绝对坐标鼠标、键盘、
//!   Unicode 文本、锁定键对齐与亮屏微移唤醒。

use serde::{Deserialize, Serialize};

/// 跨进程共享内存兜底允许的最大单边分辨率（防整数溢出与畸形大缓冲 OOM）。
pub const MAX_DESKTOP_DIMENSION: u32 = 8_192;

/// 随帧回传光标形状的最大单边像素数（256×256×4 = 256 KiB）。
pub const MAX_CURSOR_DIMENSION: u32 = 256;

/// 单批 `InjectEvents` 允许解码的最大输入事件条数（防恶意超长输入风暴）。
pub const MAX_INPUT_BATCH_EVENTS: usize = 256;

/// 生成指定 Windows 会话的桌面辅助器命名管道路径（`\\.\pipe\rabbitcontrol-desktop-s{S}`）。
pub fn desktop_pipe_name(session_id: u32) -> String {
    format!(r"\\.\pipe\rabbitcontrol-desktop-s{session_id}")
}

/// 跨进程帧共享传输形态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SurfaceMode {
    /// 3 槽只读匿名 D3D11 NT Shared Texture 句柄（已经 `DuplicateHandle` 复制至客户端进程）。
    NtHandles {
        /// 3 个槽位对应的目标进程 NT 句柄整数值（客户端 `OpenSharedResource1` 后立即 `CloseHandle`）。
        handles: [u64; 3],
    },
    /// 纯匿名只读 `FileMapping` 共享内存兜底（跨 GPU / FL10.0 / `OpenSharedResource1` 失败时使用）。
    CrossGpuShm {
        /// 目标进程内的只读 `FILE_MAP_READ` 映射句柄值（客户端 `MapViewOfFile` 后立即 `CloseHandle`）。
        mapping_handle: u64,
        /// 紧凑 BGRA 帧缓冲区总字节数（必须严格等于 `width * height * 4`）。
        size_bytes: u32,
    },
}

/// 屏幕脏矩形（物理像素坐标，供上层按需参考）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirtyRectWire {
    /// 左上角 X 坐标。
    pub x: u32,
    /// 左上角 Y 坐标。
    pub y: u32,
    /// 矩形宽度。
    pub width: u32,
    /// 矩形高度。
    pub height: u32,
}

/// 辅助器在当前活动输入桌面（含 `Winlogon`）采到的鼠标指针形状（仅 `shape_id` 变化时随帧发送）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorShapeWire {
    /// 形状内容哈希/单调 ID，用于客户端去重缓存。
    pub shape_id: u64,
    /// 光标位图宽度（`1..=256`）。
    pub width: u32,
    /// 光标位图高度（`1..=256`）。
    pub height: u32,
    /// 热点 X 偏移。
    pub hotspot_x: i32,
    /// 热点 Y 偏移。
    pub hotspot_y: i32,
    /// 预乘/直通 BGRA 32-bit 像素数据（长度必须等于 `width * height * 4`）。
    pub bgra: Vec<u8>,
}

impl CursorShapeWire {
    /// 校验光标形状尺寸与像素字节数合法性（防畸形载荷越界）。
    pub fn validate(&self) -> Result<(), String> {
        if self.width == 0
            || self.height == 0
            || self.width > MAX_CURSOR_DIMENSION
            || self.height > MAX_CURSOR_DIMENSION
        {
            return Err(format!(
                "光标尺寸越界：{}x{}（允许 1..={MAX_CURSOR_DIMENSION}）",
                self.width, self.height
            ));
        }
        let expected = (self.width as usize)
            .checked_mul(self.height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| "光标像素字节数溢出".to_string())?;
        if self.bgra.len() != expected {
            return Err(format!(
                "光标像素长度不匹配：期望 {expected} 字节，收到 {}",
                self.bgra.len()
            ));
        }
        Ok(())
    }
}

/// 校验匿名共享内存帧尺寸与映射字节数（严格 `1..=8192` + `checked_mul(w, h, 4) == size_bytes`）。
pub fn validate_shm_dimensions(width: u32, height: u32, size_bytes: u32) -> Result<usize, String> {
    if width == 0 || height == 0 || width > MAX_DESKTOP_DIMENSION || height > MAX_DESKTOP_DIMENSION
    {
        return Err(format!(
            "共享内存帧尺寸越界：{width}x{height}（允许 1..={MAX_DESKTOP_DIMENSION}）"
        ));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| format!("共享内存帧字节数溢出：{width}x{height}"))?;
    if expected != size_bytes as usize {
        return Err(format!(
            "共享内存字节数不匹配：期望 {expected}，收到 {size_bytes}"
        ));
    }
    Ok(expected)
}

/// `desktop-helper` 服务端原子锁屏注入门禁级别（零 TOCTOU 防明文密码泄入已解锁 `Default` 桌面）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LockScreenGate {
    /// 普通输入路径（不附加锁屏门禁）。
    #[default]
    None,
    /// 仅要求 WTS 会话仍处于锁屏态（供锁屏唤醒 `Space`/释放修饰键使用，兼容 Win11 `LockApp` 幕布）。
    WtsLocked,
    /// 强制要求 WTS 会话处于锁屏态**且**当前活动输入桌面精确匹配 `"Winlogon"`（大小写无关），
    /// 供清框、逐字符密码与 `Enter` 使用，彻底阻断 `SwitchDesktop` 领先 `WTS_SESSION_UNLOCK`、
    /// `UOI_NAME` 返回空名或屏保桌面时的密码泄漏。
    WinlogonLocked,
}

/// 客户端发往 `desktop-helper` 的受限请求帧。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DesktopRequest {
    /// 启动或重建指定显示器的安全桌面采集会话。
    CaptureStart {
        /// 显示器序号（0 = 主屏）。
        display_id: u32,
        /// 客户端 `SharedDevice` 所绑定 GPU 的适配器 LUID（打包为 `(High << 32) | Low`）。
        client_adapter_luid: u64,
        /// 客户端是否启用了“使用被控端鼠标”（需要随帧上报光标位置与形状）。
        shows_cursor: bool,
        /// 是否强制启用纯匿名只读 `CrossGpuShm` 共享内存（如客户端 `OpenSharedResource1` 失败后的降级重试）。
        force_shm: bool,
    },
    /// 等待并采集下一帧写入共享槽位（阻塞上限 `timeout_ms`）。
    AcquireFrame {
        /// 本次等待新帧超时（毫秒，典型 16–50 ms）。
        timeout_ms: u32,
    },
    /// 主动停止采集会话并释放辅助器侧 GPU 纹理与 duplication 资源。
    CaptureStop,
    /// 更新输入映射目标显示器的虚拟屏逻辑原点与物理尺寸（每次输入连接建立/重连自动重放）。
    SetScreenBounds {
        /// 目标显示器在虚拟桌面中的 X 原点（物理像素）。
        origin_x: i32,
        /// 目标显示器在虚拟桌面中的 Y 原点（物理像素）。
        origin_y: i32,
        /// 目标显示器物理宽度。
        width: u32,
        /// 目标显示器物理高度。
        height: u32,
    },
    /// 在当前活动输入桌面批量注入编码后的键鼠事件（[`encode_input_events`] 产出的紧凑字节流）。
    InjectEvents {
        /// 紧凑二进制编码的 [`HelperInputEvent`] 序列。
        wire_bytes: Vec<u8>,
        /// 可选服务端原子锁屏门禁（默认 `LockScreenGate::None` 保持向后兼容）。
        #[serde(default)]
        lock_gate: LockScreenGate,
    },
    /// 在当前活动输入桌面通过 `KEYEVENTF_UNICODE` 注入 UTF-8 文本（支持密码框/中文）。
    InjectUnicode {
        /// 待注入文本。
        text: String,
        /// 可选服务端原子锁屏门禁（默认 `LockScreenGate::None` 保持向后兼容）。
        #[serde(default)]
        lock_gate: LockScreenGate,
    },
    /// 在当前活动输入桌面同步 CapsLock / NumLock / ScrollLock 状态，并返回同步后的硬件快照。
    SyncLockState {
        /// 目标 CapsLock 状态（`None` 表示不改动）。
        caps: Option<bool>,
        /// 目标 NumLock 状态（`None` 表示不改动）。
        num: Option<bool>,
        /// 目标 ScrollLock 状态（`None` 表示不改动）。
        scroll: Option<bool>,
    },
    /// 在当前活动输入桌面发送 `(+1, 0)` + `(-1, 0)` 相对鼠标微移唤醒熄屏显示器。
    WakeDisplayNudge,
}

/// `desktop-helper` 回传给客户端的响应帧。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DesktopResponse {
    /// 采集表面就绪（含新世代编号、物理分辨率及已复制至客户端的句柄）。
    SurfaceReady {
        /// 单调递增的表面世代号（重建后递增，客户端据此丢弃旧世代句柄）。
        generation: u64,
        /// 当前桌面物理宽度。
        width: u32,
        /// 当前桌面物理高度。
        height: u32,
        /// 共享传输形态（3 槽 NT 纹理或匿名共享内存）。
        mode: SurfaceMode,
    },
    /// 成功采集并完成 GPU 写入同步的一帧。
    Frame {
        /// 所属表面世代号。
        generation: u64,
        /// 本帧写入的槽位序号（`NtHandles` 下为 `0..3`，`CrossGpuShm` 下恒为 `0`）。
        slot_idx: u8,
        /// 帧物理宽度。
        width: u32,
        /// 帧物理高度。
        height: u32,
        /// 桌面像素内容是否相对上一帧有更新（仅指针移动时为 `false`）。
        desktop_updated: bool,
        /// 系统指针当前是否可见。
        pointer_visible: bool,
        /// 系统指针物理 X 坐标（相对当前显示器）。
        pointer_x: i32,
        /// 系统指针物理 Y 坐标（相对当前显示器）。
        pointer_y: i32,
        /// 光标形状（仅 `shows_cursor == true` 且形状相对上次发生变化时携带）。
        cursor_shape: Option<CursorShapeWire>,
        /// 当前活动输入桌面是否为标准 `"Default"` 桌面（供客户端 300 ms 稳定防抖切回直采）。
        desktop_is_default: bool,
        /// 脏矩形列表（空表示全屏更新或无法细拆）。
        dirty_rects: Vec<DirtyRectWire>,
    },
    /// 本次 `AcquireFrame` 超时（静止画面，无新帧）。
    Timeout {
        /// 当前活动输入桌面是否为标准 `"Default"` 桌面。
        desktop_is_default: bool,
    },
    /// DXGI duplication 访问丢失或分辨率/桌面切换，客户端须重新执行 `CaptureStart` 或切回 `Direct`。
    AccessLost,
    /// 控制或输入指令执行成功。
    Ok,
    /// 携带 [`LockScreenGate`] 的锁屏密码注入在 `desktop-helper` 侧检测到 WTS 会话已解锁，未执行 `SendInput`。
    LockScreenCleared,
    /// 携带 `LockScreenGate::WinlogonLocked` 时 WTS 仍处于锁屏态，但当前活动输入桌面并非 `"Winlogon"`
    /// （如 Win11 `LockApp.exe` 幕布仍在 `"Default"`、屏保桌面或桌面切换竞态），未执行 `SendInput`。
    WinlogonNotReady,
    /// 同步键盘锁定键后重读的实际硬件锁定状态。
    LockState {
        /// 当前 CapsLock 硬件状态。
        caps: bool,
        /// 当前 NumLock 硬件状态。
        num: bool,
        /// 当前 ScrollLock 硬件状态。
        scroll: bool,
    },
    /// 请求被拒绝或执行失败。
    Error {
        /// 可读错误原因。
        message: String,
    },
}

/// 跨进程传输的精简输入事件（用于 `DesktopRequest::InjectEvents` 的二进制线协议）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperInputEvent {
    /// 归一化绝对坐标鼠标移动（`0..=65535` 相对目标显示器）。
    MouseMove {
        /// 归一化 X（`0..=65535`）。
        x: u16,
        /// 归一化 Y（`0..=65535`）。
        y: u16,
    },
    /// 鼠标按键（`button`: `0=Left, 1=Right, 2=Middle, 3=X1, 4=X2`）。
    MouseButton {
        /// 按键编号（`0..=4`）。
        button: u8,
        /// `true` 按下，`false` 抬起。
        pressed: bool,
    },
    /// 离散格滚轮。
    MouseWheel {
        /// 滚轮格数增量。
        delta: i16,
        /// `true` 水平滚轮，`false` 垂直滚轮。
        horizontal: bool,
    },
    /// 像素级平滑滚轮（精密触控板）。
    MouseWheelPixel {
        /// 水平像素增量。
        dx: i16,
        /// 垂直像素增量。
        dy: i16,
    },
    /// Set-1 扫描码键盘事件（扩展键带 `0xE000` 前缀）。
    Key {
        /// Set-1 扫描码。
        scancode: u16,
        /// `true` 按下，`false` 抬起。
        pressed: bool,
    },
}

const TAG_MOUSE_MOVE: u8 = 1;
const TAG_MOUSE_BUTTON: u8 = 2;
const TAG_MOUSE_WHEEL: u8 = 3;
const TAG_MOUSE_WHEEL_PIXEL: u8 = 4;
const TAG_KEY: u8 = 5;

/// 将 [`HelperInputEvent`] 切片编码为紧凑小端字节流（零 JSON 键名开销）。
pub fn encode_input_events(events: &[HelperInputEvent]) -> Vec<u8> {
    let mut out = Vec::with_capacity(events.len().min(MAX_INPUT_BATCH_EVENTS) * 5);
    for ev in events.iter().take(MAX_INPUT_BATCH_EVENTS) {
        match *ev {
            HelperInputEvent::MouseMove { x, y } => {
                out.push(TAG_MOUSE_MOVE);
                out.extend_from_slice(&x.to_le_bytes());
                out.extend_from_slice(&y.to_le_bytes());
            }
            HelperInputEvent::MouseButton { button, pressed } => {
                out.push(TAG_MOUSE_BUTTON);
                out.push(button);
                out.push(u8::from(pressed));
            }
            HelperInputEvent::MouseWheel { delta, horizontal } => {
                out.push(TAG_MOUSE_WHEEL);
                out.extend_from_slice(&delta.to_le_bytes());
                out.push(u8::from(horizontal));
            }
            HelperInputEvent::MouseWheelPixel { dx, dy } => {
                out.push(TAG_MOUSE_WHEEL_PIXEL);
                out.extend_from_slice(&dx.to_le_bytes());
                out.extend_from_slice(&dy.to_le_bytes());
            }
            HelperInputEvent::Key { scancode, pressed } => {
                out.push(TAG_KEY);
                out.extend_from_slice(&scancode.to_le_bytes());
                out.push(u8::from(pressed));
            }
        }
    }
    out
}

/// 解码由 [`encode_input_events`] 生成的二进制字节流，严格校验长度、按钮范围与布尔字节。
pub fn decode_input_events(bytes: &[u8]) -> Result<Vec<HelperInputEvent>, String> {
    let mut events = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if events.len() >= MAX_INPUT_BATCH_EVENTS {
            return Err(format!("单批输入事件超过上限 {MAX_INPUT_BATCH_EVENTS} 条"));
        }
        let tag = bytes[i];
        i += 1;
        match tag {
            TAG_MOUSE_MOVE => {
                if i + 4 > bytes.len() {
                    return Err("MouseMove 字节流截断".to_string());
                }
                let x = u16::from_le_bytes([bytes[i], bytes[i + 1]]);
                let y = u16::from_le_bytes([bytes[i + 2], bytes[i + 3]]);
                i += 4;
                events.push(HelperInputEvent::MouseMove { x, y });
            }
            TAG_MOUSE_BUTTON => {
                if i + 2 > bytes.len() {
                    return Err("MouseButton 字节流截断".to_string());
                }
                let button = bytes[i];
                let pressed = parse_wire_bool(bytes[i + 1])?;
                if button > 4 {
                    return Err(format!("非法的鼠标按钮编号：{button}"));
                }
                i += 2;
                events.push(HelperInputEvent::MouseButton { button, pressed });
            }
            TAG_MOUSE_WHEEL => {
                if i + 3 > bytes.len() {
                    return Err("MouseWheel 字节流截断".to_string());
                }
                let delta = i16::from_le_bytes([bytes[i], bytes[i + 1]]);
                let horizontal = parse_wire_bool(bytes[i + 2])?;
                i += 3;
                events.push(HelperInputEvent::MouseWheel { delta, horizontal });
            }
            TAG_MOUSE_WHEEL_PIXEL => {
                if i + 4 > bytes.len() {
                    return Err("MouseWheelPixel 字节流截断".to_string());
                }
                let dx = i16::from_le_bytes([bytes[i], bytes[i + 1]]);
                let dy = i16::from_le_bytes([bytes[i + 2], bytes[i + 3]]);
                i += 4;
                events.push(HelperInputEvent::MouseWheelPixel { dx, dy });
            }
            TAG_KEY => {
                if i + 3 > bytes.len() {
                    return Err("Key 字节流截断".to_string());
                }
                let scancode = u16::from_le_bytes([bytes[i], bytes[i + 1]]);
                let pressed = parse_wire_bool(bytes[i + 2])?;
                i += 3;
                events.push(HelperInputEvent::Key { scancode, pressed });
            }
            other => return Err(format!("未知的输入事件标签：0x{other:02x}")),
        }
    }
    Ok(events)
}

fn parse_wire_bool(byte: u8) -> Result<bool, String> {
    match byte {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(format!("非法的布尔字节值：{other}")),
    }
}

/// 序列化 [`DesktopRequest`] 为 UTF-8 JSON 字节载荷。
pub fn encode_request(req: &DesktopRequest) -> Result<Vec<u8>, String> {
    serde_json::to_vec(req).map_err(|e| format!("编码 DesktopRequest 失败：{e}"))
}

/// 反序列化 [`DesktopRequest`]。
pub fn decode_request(bytes: &[u8]) -> Result<DesktopRequest, String> {
    serde_json::from_slice(bytes).map_err(|e| format!("解析 DesktopRequest 失败：{e}"))
}

/// 序列化 [`DesktopResponse`] 为 UTF-8 JSON 字节载荷。
pub fn encode_response(resp: &DesktopResponse) -> Result<Vec<u8>, String> {
    serde_json::to_vec(resp).map_err(|e| format!("编码 DesktopResponse 失败：{e}"))
}

/// 反序列化 [`DesktopResponse`]。
pub fn decode_response(bytes: &[u8]) -> Result<DesktopResponse, String> {
    serde_json::from_slice(bytes).map_err(|e| format!("解析 DesktopResponse 失败：{e}"))
}

#[cfg(test)]
#[path = "desktop_ipc_tests.rs"]
mod tests;
