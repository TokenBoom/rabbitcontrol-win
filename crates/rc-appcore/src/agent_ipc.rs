//! 主界面 ↔ 后台被控进程（`rc-host-agent`）的命名管道协议。
//!
//! 单请求-单响应，行分隔 JSON（UTF-8）。管道由后台进程创建，Windows 默认
//! DACL 只允许创建它的用户以及 SYSTEM / 管理员读写——也就是只有同一用户的
//! 进程能下发指令。管道名带会话号：快速用户切换时每个会话各有一条，互不串扰。
//!
//! 服务端实现在 `rc-host-win`；这里只有协议类型与客户端调用（收发在 [`crate::named_pipe`]）。

#[path = "agent_ipc_types.rs"]
mod types;

pub use types::{
    AgentIpcError, ConnectGrantReply, ControlStateDelta, DeviceStatusDelta, LocalInterfaceDto,
    PowerCapabilityDelta, PowerStatusDelta, SignalEventsDrain, WolStatusDelta,
};

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::named_pipe::{
    current_session_id, round_trip, round_trip_cancellable_flag,
    round_trip_with_options_cancellable, PipeError, MAX_MESSAGE_FRAME_BYTES,
};

/// 管道名前缀；完整名为此前缀加当前会话号。
pub const PIPE_PREFIX: &str = r"\\.\pipe\rabbitcontrol-agent-s";
/// 单帧上限（字节，支持 `ERROR_MORE_DATA` 续读至 `512 KiB`）。
pub const MAX_FRAME_BYTES: usize = MAX_MESSAGE_FRAME_BYTES;
/// 主界面顶层窗口的类名：后台进程据此判断主界面是否在运行（与 `rc-ui` 共用）。
pub const GUI_WINDOW_CLASS: &str = "RabbitControlWindow";
/// 后台被控进程隐藏主窗口类名：单实例判定与主界面探测托盘存活共用。
pub const AGENT_WINDOW_CLASS: &str = "RabbitControlAgentWindow";
/// 后台进程向主界面窗口投递的「整应用退出」自定义消息（等于 `WM_APP + 0x77`）。
pub const GUI_QUIT_MSG: u32 = 0x8000 + 0x77;
/// 后台被控进程的可执行文件名（与主界面、守护服务同目录）。
pub const AGENT_EXE: &str = "rc-host-agent.exe";

/// 当前会话对应的管道名。
pub fn pipe_name() -> String {
    pipe_name_for_session(current_session_id())
}

/// 指定 Windows 会话号对应的后台代理管道名（供 Session 0 `rc-daemon` 跨会话调用）。
pub fn pipe_name_for_session(session_id: u32) -> String {
    format!("{PIPE_PREFIX}{session_id}")
}

/// 主界面（或其他本机进程）发给后台被控进程的请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum Request {
    /// 存活探针。
    Ping,
    /// 查询后台被控进程完整快照。
    Snapshot,
    /// 主界面已启动（携带主界面进程 PID）：后台让位，由主界面托管信令与被控；
    /// 后台盯着这个进程，它退出后自动接管。
    GuiOnline {
        /// 主界面进程 ID。
        pid: u32,
    },
    /// 开关「允许被控」。
    SetHostEnabled {
        /// 是否允许本机被控。
        enabled: bool,
    },
    /// 应答待审批的连接请求。
    RespondApproval {
        /// 审批代次（过期代次被静默丢弃）。
        generation: u64,
        /// `true` 放行，`false` 拒绝。
        accept: bool,
    },
    /// 断开当前正在控制本机的远端。
    DisconnectClient,
    /// 按会话断开指定控制端，或为空时断开全部活跃控制端。
    DisconnectControllers {
        /// 目标会话 ID；为空时断开所有活跃远控。
        #[serde(default)]
        session_id: Option<String>,
    },
    /// 通知后台进程热重载磁盘偏好（代理、日志、协助开关、目录与密码）。
    ReloadPrefs,
    /// 通知后台进程在空闲时非阻塞重载已落盘的硬件编解码能力缓存（不触发活跃会话期间 GPU 压测）。
    ReloadMediaCaps,
    /// 通知后台进程从磁盘热重载日志开关、级别与保留天数配置（不触发引擎锁与 GPU 重载）。
    ReloadLogConfig,
    /// 请求后台打开或激活主界面。
    OpenGui,
    /// 整体退出后台进程（并请求守护服务暂不再拉起）。
    Quit,
    /// 请对端临时让出某个 UDP 探测端口（P2P 打洞要独占同一个本地端口），返回租约号
    /// `lease_id`。对端没持有该端口的探测槽位时失败。见 [`crate::p2p_port_lease`]。
    AcquireP2pUdpPort {
        /// 本地 UDP 端口。
        port: u16,
        /// 租约时长（毫秒，0 = 默认 30 秒；夹到 5–60 秒）。
        lease_ttl_ms: u64,
    },
    /// 续租：租约到期后对端会恢复该端口的探测。
    RenewP2pUdpPort {
        /// 租约号。
        lease_id: u64,
        /// 新的租约时长（毫秒）。
        lease_ttl_ms: u64,
    },
    /// 归还租约：对端立即恢复该端口的探测。
    ReleaseP2pUdpPort {
        /// 租约号。
        lease_id: u64,
    },
    /// 按游标增量拉取设备在线态、被控名单增量与局域网已发现设备码。
    DrainSignalEvents {
        /// 上次已消费的事件序号（`0` 表示拉取缓冲中全部未消费增量）。
        since_seq: u64,
    },
    /// 代理 `rc-ui` 发起出站建连申请，返回 [`ConnectGrantReply`]（在锁外执行，限并发 ≤ 2）。
    RequestConnect {
        /// 本次建连请求 ID（供 [`Self::CancelConnect`] 定向打断）。
        request_id: u64,
        /// 目标设备 9 位码。
        target_id: String,
        /// 超时毫秒数（默认/封顶 10_000ms）。
        timeout_ms: u64,
        /// 是否强制接管（抢占他人会话）。
        takeover: bool,
        /// 连接路由模式（`"auto" | "p2p_only" | "tcp_relay"`）。
        connection_mode: String,
    },
    /// 取消在途的 [`Self::RequestConnect`]（不持引擎锁）。
    CancelConnect {
        /// 要取消的建连请求 ID。
        request_id: u64,
    },
    /// 拨号取消/失败后经后台信令向对端发送 `ConnectCancel`。
    SendConnectCancel {
        /// 授权会话 ID。
        session_id: String,
        /// 目标设备 9 位码。
        target_id: String,
    },
    /// 查询后台信令长连接当前是否经由显式代理建立（用于阻断物理网卡旁路）。
    GetSignalProxyActive,
    /// 通过后台信令凭证发起一次短连接 `TcpProbe` 外网地址探测（支持绑定物理出向网卡）。
    ProbeTcpExternalAddr {
        /// 可选物理出向网卡 DTO（`None` 表示跟随默认路由）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outbound_iface: Option<LocalInterfaceDto>,
        /// 超时毫秒数（服务端夹紧至 `200..=4_000`）。
        timeout_ms: u64,
    },
    /// 原子执行「发送 `tcp_punch_offer` + 等待匹配 `(session_id, nonce)` 的 `tcp_punch_coord`」。
    ExchangeTcpPunchCoord {
        /// 目标 9 位设备码。
        target_id: String,
        /// 会话标识。
        session_id: String,
        /// 本端外网 TCP 候选地址列表。
        public_tcp_addrs: Vec<String>,
        /// 本端局域网 TCP 候选地址列表。
        lan_tcp_addrs: Vec<String>,
        /// 本轮打洞尝试唯一标识。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        nonce: Option<String>,
        /// 超时毫秒数（服务端夹紧至 `200..=5_000`）。
        timeout_ms: u64,
    },
    /// 代理 `rc-ui` 发送 WoL 远程唤醒请求。
    RequestWol {
        /// 目标设备 9 位码。
        target_id: String,
        /// 超时毫秒数。
        timeout_ms: u64,
    },
    /// 代理 `rc-ui` 发送远程重启 / 关机指令。
    RequestPowerAction {
        /// 目标设备 9 位码。
        target_id: String,
        /// 动作类型（`"reboot"` 或 `"shutdown"`）。
        action: String,
        /// 期望延迟秒数（`0..=300`）。
        #[serde(default)]
        delay_secs: u16,
        /// 是否强制关闭应用。
        #[serde(default)]
        force: bool,
        /// 超时毫秒数。
        timeout_ms: u64,
    },
    /// 代理 `rc-ui` 取消在途远程重启 / 关机倒计时。
    CancelPowerAction {
        /// 目标设备 9 位码。
        target_id: String,
        /// 请求唯一 ID。
        request_id: String,
    },
    /// 代理 `rc-ui` 强制断开同账号其他设备的指定或全部活跃控制端。
    ForceDisconnectRemote {
        /// 目标被控设备 9 位码。
        target_id: String,
        /// 可选指定控制端设备码。
        #[serde(default)]
        controller_device_id: Option<String>,
        /// 可选指定会话 ID。
        #[serde(default)]
        session_id: Option<String>,
    },
    /// 查询目标设备码的局域网直连候选地址（供 `rc-ui` 在工作线程调用）。
    LookupLanAddrs {
        /// 目标设备 9 位码。
        device_id: String,
    },
    /// 立即刷新 8 位临时验证码（仅临时码模式生效）并返回新验证码。
    RotateTempCode,
    /// 通知后台代理立即重载认证/服务器/证书（`logout=true` 时停机回 `Idle`）。
    ReloadAuthAndCerts {
        /// 是否为退出登录。
        logout: bool,
    },
    /// 通知后台代理守护服务已续签设备证书，非阻塞唤醒热刷 mTLS（不断开会话、不重连信令）。
    RefreshDeviceCert,
    /// 卸载虚拟显示器驱动前请后台代理将所有虚拟屏窗口救援回主屏并立即释放驱动句柄（无锁快路径）。
    RescueAndCloseVirtualDisplays,
    /// 自更新安装程序启动前通知后台向在途被控会话发送 `ByeReason::SessionSwitching`。
    PrepareUpdateRestart,
    /// 优雅停机（发送指定 `ByeReason` 后退出，**不置 `USER_QUIT`、不调 `standdown()`**）。
    Shutdown {
        /// `true` 发送 `ByeReason::SessionSwitching`，`false` 发送 `ByeReason::Normal`。
        session_switching: bool,
    },
}

/// 后台被控进程的精简高频状态快照（恒 `< 12 KiB`，重列表走 `DrainSignalEvents`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentSnapshot {
    /// 本机是否已登录 RabbitControl 账号。
    pub logged_in: bool,
    /// 信令服务是否在线。
    pub signal_online: bool,
    /// 信令详细状态（`"disabled" | "connecting" | "connected" | "error"`）。
    pub signal_state: String,
    /// 信令状态快照单调修订号（供控制端防旧快照倒退覆盖）。
    #[serde(default)]
    pub signal_revision: u64,
    /// 信令错误说明（如有）。
    pub signal_error: Option<String>,
    /// 信令结构化错误模型（保留 `ServerStatusSnapshot.ui_error`）。
    #[serde(default)]
    pub signal_ui_error: Option<rc_client_core::ui_error::UiError>,
    /// UPnP / PCP v2 / NAT-PMP 自动端口映射实时状态（未启信令时为 `None`）。
    #[serde(default)]
    pub upnp_status: Option<rc_client_core::upnp::UpnpStatus>,
    /// 本机 9 位设备码（未分配时为 `None`）。
    pub device_id: Option<String>,
    /// 「允许被控」开关。
    pub host_enabled: bool,
    /// 当前是否允许他人远程协助。
    pub allow_remote_assist: bool,
    /// 当前被控模式是否要求密码。
    pub requires_password: bool,
    /// 当前临时验证码（被控服务运行且使用临时码时）。
    pub temp_code: Option<String>,
    /// 本机局域网可展示监听地址（如 `"192.168.1.10:9901"`）。
    pub display_addr: Option<String>,
    /// 实际绑定的监听端口。
    pub listen_port: Option<u16>,
    /// 被控会话进行中。
    pub session_active: bool,
    /// 正在控制本机的远端描述。
    pub connected_peer: Option<String>,
    /// 当前正在控制本机的活跃会话详细列表。
    #[serde(default)]
    pub active_controllers: Vec<rc_client_core::host_bridge::ActiveControllerSession>,
    /// 有连接请求等待审批。
    pub pending_approval: Option<PendingApproval>,
    /// 兼容旧字段（代理模式下恒为 `false`）。
    pub suspended: bool,
    /// 最近一次错误说明（无则为 `None`）。
    pub last_error: Option<String>,
    /// 单调递增服务端踢线序号（`rc-ui` 与基线比对感知踢线）。
    pub kick_seq: u64,
    /// 最近一次踢线原因。
    pub kicked_reason: Option<String>,
    /// 单调递增需重新登录序号（覆盖便携模式 `AuthMaintainer` 401/重放清空凭据）。
    pub auth_relogin_seq: u64,
    /// 最近一次需重新登录原因。
    pub auth_relogin_reason: Option<String>,
    /// 当前感知到的守护认证代次。
    pub auth_epoch: u64,
    /// 当前增量事件最新序号（`rc-ui` 据此判断是否需要调 `DrainSignalEvents`）。
    pub events_seq: u64,
}

/// 一条等待审批的连接请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingApproval {
    /// 审批代次。
    pub generation: u64,
    /// 请求方地址。
    pub remote_addr: String,
    /// 请求方是否已通过密码验证。
    pub password_verified: bool,
    /// 控制端请求分辨率（如有）。
    #[serde(default)]
    pub requested_res: Option<String>,
    /// 控制端请求帧率（如有）。
    #[serde(default)]
    pub requested_fps: Option<u32>,
}

/// 后台对请求的响应：`ok` + 附加字段，或 `ok:false` + `error`（自定义脱敏 `Debug`，防密钥打日志）。
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Response {
    /// 请求是否成功。
    pub ok: bool,
    /// 失败原因。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// 附加结果字段。
    #[serde(flatten)]
    pub data: serde_json::Map<String, serde_json::Value>,
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let keys: Vec<&str> = self.data.keys().map(String::as_str).collect();
        f.debug_struct("Response")
            .field("ok", &self.ok)
            .field("error", &self.error)
            .field("data_keys", &keys)
            .finish()
    }
}

impl Response {
    /// 成功响应。
    pub fn ok(data: serde_json::Value) -> Self {
        Self {
            ok: true,
            error: None,
            data: match data {
                serde_json::Value::Object(map) => map,
                serde_json::Value::Null => serde_json::Map::new(),
                other => serde_json::Map::from_iter([("value".to_string(), other)]),
            },
        }
    }

    /// 失败响应。
    pub fn err(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(message.into()),
            data: serde_json::Map::new(),
        }
    }

    /// 读取一个附加字段的值。
    pub fn get<T: serde::de::DeserializeOwned>(&self, key: &str) -> Option<T> {
        self.data
            .get(key)
            .and_then(|v| serde_json::from_value(v.clone()).ok())
    }
}

/// 发送一次请求并等待响应（≤ `timeout_ms` 毫秒），保留强类型错误分类（供同步线程仅以 `NotFound` 判离线）。
pub fn call_typed(request: &Request, timeout_ms: u32) -> Result<Response, AgentIpcError> {
    call_pipe_typed(&pipe_name(), request, timeout_ms)
}

/// 向指定管道发送一次可按 [`std::sync::atomic::AtomicBool`] 中断的请求（零额外线程，25ms 切片 + `CancelIoEx`）。
pub fn call_pipe_typed_cancellable(
    pipe: &str,
    request: &Request,
    timeout_ms: u32,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<Response, AgentIpcError> {
    let frame = serde_json::to_string(request)
        .map_err(|e| AgentIpcError::Protocol(format!("请求编码失败：{e}")))?;
    let reply = round_trip_cancellable_flag(pipe, &frame, MAX_FRAME_BYTES, timeout_ms, cancel)
        .map_err(|err| match err {
            PipeError::NotFound => AgentIpcError::NotFound,
            PipeError::TimedOut(what) => AgentIpcError::TimedOut(format!("{what}超时")),
            PipeError::Cancelled => AgentIpcError::Io("操作已取消".to_string()),
            other => AgentIpcError::Io(other.to_string()),
        })?;
    serde_json::from_str(&reply)
        .map_err(|e| AgentIpcError::Protocol(format!("后台响应无法解析：{e}")))
}

/// 向指定管道发送一次请求并保留强类型错误分类。
pub fn call_pipe_typed(
    pipe: &str,
    request: &Request,
    timeout_ms: u32,
) -> Result<Response, AgentIpcError> {
    let frame = serde_json::to_string(request)
        .map_err(|e| AgentIpcError::Protocol(format!("请求编码失败：{e}")))?;
    let reply = round_trip(pipe, &frame, MAX_FRAME_BYTES, timeout_ms).map_err(|err| match err {
        PipeError::NotFound => AgentIpcError::NotFound,
        PipeError::TimedOut(what) => AgentIpcError::TimedOut(format!("{what}超时")),
        other => AgentIpcError::Io(other.to_string()),
    })?;
    serde_json::from_str(&reply)
        .map_err(|e| AgentIpcError::Protocol(format!("后台响应无法解析：{e}")))
}

/// 供 `LocalSystem`（`rc-daemon`）跨权限安全调用用户态代理管道：
/// 强制携带 `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION`（防 Named Pipe Impersonation LPE），
/// 并在写入任何字节前通过 `GetNamedPipeServerProcessId` + 同目录白名单校验服务端真实身份。
pub fn call_pipe_from_system(
    pipe: &str,
    request: &Request,
    timeout_ms: u32,
    allowed_server_exes: &[&str],
) -> Result<Response, AgentIpcError> {
    call_pipe_from_system_cancellable(pipe, request, timeout_ms, allowed_server_exes, &[])
}

/// [`call_pipe_from_system`] 的可取消版本：整段连接+读写受单一总超时与 `cancel_events` 约束。
pub fn call_pipe_from_system_cancellable(
    pipe: &str,
    request: &Request,
    timeout_ms: u32,
    allowed_server_exes: &[&str],
    cancel_events: &[windows::Win32::Foundation::HANDLE],
) -> Result<Response, AgentIpcError> {
    let frame = serde_json::to_string(request)
        .map_err(|e| AgentIpcError::Protocol(format!("请求编码失败：{e}")))?;
    let verify = |pipe_handle: windows::Win32::Foundation::HANDLE| {
        rc_win32core::session_probe::verify_pipe_server_same_dir(pipe_handle, allowed_server_exes)
    };
    let reply = round_trip_with_options_cancellable(
        pipe,
        &frame,
        MAX_FRAME_BYTES,
        timeout_ms,
        true,
        Some(&verify),
        cancel_events,
    )
    .map_err(|err| match err {
        PipeError::NotFound => AgentIpcError::NotFound,
        PipeError::TimedOut(what) => AgentIpcError::TimedOut(format!("{what}超时")),
        other => AgentIpcError::Io(other.to_string()),
    })?;
    serde_json::from_str(&reply)
        .map_err(|e| AgentIpcError::Protocol(format!("后台响应无法解析：{e}")))
}

/// 发送一次请求并等待响应（≤ `timeout_ms` 毫秒）。
///
/// 后台进程未运行、管道不可达或超时都返回 `Err`（可直接展示的中文原因）。
pub fn call(request: &Request, timeout_ms: u32) -> Result<Response, String> {
    call_pipe(&pipe_name(), request, timeout_ms)
}

/// 向指定管道名发送一次请求（[`call`] 的底层形式；测试与诊断用）。
pub fn call_pipe(pipe: &str, request: &Request, timeout_ms: u32) -> Result<Response, String> {
    call_pipe_typed(pipe, request, timeout_ms).map_err(|err| match err {
        AgentIpcError::NotFound => NOT_RUNNING.to_string(),
        other => other.to_string(),
    })
}

/// 对端没在运行时的提示（主界面据此决定要不要拉起后台进程）。
const NOT_RUNNING: &str = "后台被控进程未运行";

#[cfg(test)]
#[path = "agent_ipc_tests.rs"]
mod extra_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn request_wire_format_matches_documented_ops() {
        let cases = [
            (Request::Ping, r#"{"op":"ping"}"#),
            (Request::Snapshot, r#"{"op":"snapshot"}"#),
            (
                Request::GuiOnline { pid: 4242 },
                r#"{"op":"gui-online","pid":4242}"#,
            ),
            (
                Request::SetHostEnabled { enabled: true },
                r#"{"op":"set-host-enabled","enabled":true}"#,
            ),
            (
                Request::RespondApproval {
                    generation: 7,
                    accept: false,
                },
                r#"{"op":"respond-approval","generation":7,"accept":false}"#,
            ),
            (Request::DisconnectClient, r#"{"op":"disconnect-client"}"#),
            (
                Request::DisconnectControllers {
                    session_id: Some("s-1".into()),
                },
                r#"{"op":"disconnect-controllers","session_id":"s-1"}"#,
            ),
            (Request::ReloadPrefs, r#"{"op":"reload-prefs"}"#),
            (Request::ReloadMediaCaps, r#"{"op":"reload-media-caps"}"#),
            (Request::ReloadLogConfig, r#"{"op":"reload-log-config"}"#),
            (Request::OpenGui, r#"{"op":"open-gui"}"#),
            (Request::Quit, r#"{"op":"quit"}"#),
            (
                Request::AcquireP2pUdpPort {
                    port: 44350,
                    lease_ttl_ms: 30_000,
                },
                r#"{"op":"acquire-p2p-udp-port","port":44350,"lease_ttl_ms":30000}"#,
            ),
            (
                Request::RenewP2pUdpPort {
                    lease_id: 7,
                    lease_ttl_ms: 30_000,
                },
                r#"{"op":"renew-p2p-udp-port","lease_id":7,"lease_ttl_ms":30000}"#,
            ),
            (
                Request::ReleaseP2pUdpPort { lease_id: 7 },
                r#"{"op":"release-p2p-udp-port","lease_id":7}"#,
            ),
            (
                Request::RescueAndCloseVirtualDisplays,
                r#"{"op":"rescue-and-close-virtual-displays"}"#,
            ),
        ];
        for (request, wire) in cases {
            assert_eq!(serde_json::to_string(&request).unwrap(), wire);
            assert_eq!(&serde_json::from_str::<Request>(wire).unwrap(), &request);
        }
    }

    #[test]
    fn response_carries_data_and_errors() {
        let ok = Response::ok(json!({"host_enabled": true, "pid": 9}));
        let text = serde_json::to_string(&ok).unwrap();
        let parsed: Response = serde_json::from_str(&text).unwrap();
        assert!(parsed.ok);
        assert_eq!(parsed.get::<bool>("host_enabled"), Some(true));
        assert_eq!(parsed.get::<u32>("pid"), Some(9));
        assert_eq!(parsed.get::<bool>("missing"), None);

        let err: Response = serde_json::from_str(r#"{"ok":false,"error":"信令未运行"}"#).unwrap();
        assert!(!err.ok);
        assert_eq!(err.error.as_deref(), Some("信令未运行"));
        assert_eq!(Response::ok(serde_json::Value::Null).data.len(), 0);
        assert_eq!(
            Response::ok(json!("x")).get::<String>("value").as_deref(),
            Some("x")
        );
    }

    #[test]
    fn snapshot_defaults_and_roundtrip() {
        let text = serde_json::to_string(&AgentSnapshot::default()).unwrap();
        let parsed: AgentSnapshot = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed, AgentSnapshot::default());
        // 旧版后台缺字段：按默认值补齐
        let partial: AgentSnapshot = serde_json::from_str(r#"{"logged_in":true}"#).unwrap();
        assert!(partial.logged_in && !partial.signal_online);
    }

    #[test]
    fn pipe_name_is_session_scoped() {
        let name = pipe_name();
        assert!(
            name.starts_with(r"\\.\pipe\rabbitcontrol-agent-s"),
            "{name}"
        );
        assert!(name[r"\\.\pipe\rabbitcontrol-agent-s".len()..]
            .chars()
            .all(|c| c.is_ascii_digit()));
    }

    #[test]
    fn calling_a_missing_pipe_fails_fast() {
        // 不依赖本机是否恰有后台进程在跑：用一个绝不存在的管道名
        let missing = format!(
            r"\\.\pipe\rabbitcontrol-agent-missing-{}",
            std::process::id()
        );
        let started = std::time::Instant::now();
        let result = call_pipe(&missing, &Request::Ping, 5_000);
        assert_eq!(result.unwrap_err(), "后台被控进程未运行");
        // 管道不存在时立即失败，而不是等满超时
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
    }
}
