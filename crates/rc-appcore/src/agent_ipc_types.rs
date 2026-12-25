//! `rc-host-agent` 代理模式扩展 IPC 类型与错误分类（脱敏 `Debug`，零 `unsafe`）。

use std::collections::HashMap;
use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};

use rc_client_core::net_iface::LocalInterface;
use rc_client_core::signal_client::{
    ActiveControllerSummary, ConnectGrant, PowerActionStatusEvent,
};
use serde::{Deserialize, Serialize};

/// 跨 IPC 透传 `ConnectGrant::local_udp_outbound_interface`（Core 中带 `#[serde(skip)]`）的 4 字段 DTO。
///
/// 还原后保留 Fake-IP TUN 代理环境下的物理网卡旁路 UDP P2P 能力。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalInterfaceDto {
    /// 接口名称。
    pub name: String,
    /// 接口索引。
    #[serde(default)]
    pub index: Option<u32>,
    /// 首选 IPv4 地址。
    #[serde(default)]
    pub ipv4: Option<Ipv4Addr>,
    /// 首选全球单播 IPv6 地址。
    #[serde(default)]
    pub ipv6: Option<Ipv6Addr>,
}

impl From<&LocalInterface> for LocalInterfaceDto {
    fn from(iface: &LocalInterface) -> Self {
        Self {
            name: iface.name.clone(),
            index: iface.index,
            ipv4: iface.ipv4,
            ipv6: iface.ipv6,
        }
    }
}

impl From<LocalInterfaceDto> for LocalInterface {
    fn from(dto: LocalInterfaceDto) -> Self {
        Self {
            name: dto.name,
            index: dto.index,
            ipv4: dto.ipv4,
            ipv6: dto.ipv6,
        }
    }
}

/// `RequestConnect` 返回载荷（含 `ConnectGrant` 与伴随透传的物理出向网卡 DTO）。
#[derive(Clone, Serialize, Deserialize)]
pub struct ConnectGrantReply {
    /// Core 原始连接授权（含中继票据、对端候选、打洞密钥与 `OwnerGrant`）。
    pub grant: ConnectGrant,
    /// 伴随透传的物理出向网卡（在 `rc-ui` 还原赋回 `grant.local_udp_outbound_interface`）。
    #[serde(default)]
    pub local_udp_outbound_interface: Option<LocalInterfaceDto>,
}

impl fmt::Debug for ConnectGrantReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectGrantReply")
            .field("grant", &self.grant)
            .field(
                "local_udp_outbound_interface",
                &self.local_udp_outbound_interface,
            )
            .finish()
    }
}

impl ConnectGrantReply {
    /// 从 `ConnectGrant` 构造可跨 IPC 完整透传的响应载荷。
    pub fn from_grant(grant: ConnectGrant) -> Self {
        let local_udp_outbound_interface = grant
            .local_udp_outbound_interface
            .as_ref()
            .map(LocalInterfaceDto::from);
        Self {
            grant,
            local_udp_outbound_interface,
        }
    }

    /// 在 `rc-ui` 侧还原带 `local_udp_outbound_interface` 的完整 `ConnectGrant`。
    pub fn into_grant(mut self) -> ConnectGrant {
        self.grant.local_udp_outbound_interface =
            self.local_udp_outbound_interface.map(LocalInterface::from);
        self.grant
    }
}

/// 一条带单调序号的设备在线态增量事件（供游标拉取，严禁全量静态 Map 覆盖 REST）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceStatusDelta {
    /// 单调递增事件序号。
    pub seq: u64,
    /// 目标设备 9 位码。
    pub device_id: String,
    /// 在线状态。
    pub online: bool,
    /// 目标设备「允许远程控制」开关（旧版本代理缺省为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_remote_control: Option<bool>,
}

/// 一条带单调序号的同账号设备 WoL 远程唤醒能力增量事件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WolStatusDelta {
    /// 单调递增事件序号。
    pub seq: u64,
    /// 目标设备 9 位码。
    pub device_id: String,
    /// 当前是否具备有效 WoL 唤醒能力。
    pub wol_capable: bool,
}

/// 一条带单调序号的同账号设备远程电源能力增量事件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerCapabilityDelta {
    /// 单调递增事件序号。
    pub seq: u64,
    /// 目标设备 9 位码。
    pub device_id: String,
    /// 当前是否支持并允许远程重启 / 关机。
    pub power_control_capable: bool,
}

/// 一条带单调序号的在途远程电源请求状态更新增量事件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerStatusDelta {
    /// 单调递增事件序号。
    pub seq: u64,
    /// 信令回传的远程电源状态事件。
    pub event: PowerActionStatusEvent,
}

/// 一条带单调序号的同账号设备被控名单增量事件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlStateDelta {
    /// 单调递增事件序号。
    pub seq: u64,
    /// 目标设备 9 位码。
    pub device_id: String,
    /// 该设备当前活跃控制端名单（空名单 = 已无人控制）。
    pub controllers: Vec<ActiveControllerSummary>,
}

/// `DrainSignalEvents { since_seq }` 响应载荷。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SignalEventsDrain {
    /// 当前信令连接代际（断连/重连递增，前端据此识别增量缓冲重置）。
    pub signal_epoch: u64,
    /// 当前最新事件序号。
    pub latest_seq: u64,
    /// `since_seq` 之后的设备在线增量。
    pub device_deltas: Vec<DeviceStatusDelta>,
    /// `since_seq` 之后的被控名单增量。
    pub control_state_deltas: Vec<ControlStateDelta>,
    /// `since_seq` 之后的设备 WoL 能力增量。
    #[serde(default)]
    pub wol_deltas: Vec<WolStatusDelta>,
    /// 后台信令当前缓存的全量设备 WoL 能力快照（用于 REST 刷新或代际切换时补齐）。
    #[serde(default)]
    pub wol_capable_snapshot: HashMap<String, bool>,
    /// `since_seq` 之后的设备远程电源能力增量。
    #[serde(default)]
    pub power_deltas: Vec<PowerCapabilityDelta>,
    /// 后台信令当前缓存的全量设备远程电源能力快照。
    #[serde(default)]
    pub power_capable_snapshot: HashMap<String, bool>,
    /// `since_seq` 之后的在途远程电源状态更新增量。
    #[serde(default)]
    pub power_status_deltas: Vec<PowerStatusDelta>,
    /// 当前局域网已发现的设备码列表（供 UI 展示 LAN 徽标）。
    pub lan_codes: Vec<String>,
}

/// `agent_ipc` 强类型错误分类（供 `rc-ui-agent-sync` 仅以 `NotFound` 判代理离线，绝不因 `Io`/`TimedOut` 误回退）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentIpcError {
    /// 管道不存在（`PipeError::NotFound`）：后台代理未运行。
    NotFound,
    /// 管道读写超时。
    TimedOut(String),
    /// 管道 I/O 或对端断连错误（可能是瞬态繁忙或大帧读写异常，非进程死亡）。
    Io(String),
    /// JSON 编解码失败或协议错误。
    Protocol(String),
}

impl fmt::Display for AgentIpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AgentIpcError::NotFound => write!(f, "后台被控进程未运行"),
            AgentIpcError::TimedOut(msg)
            | AgentIpcError::Io(msg)
            | AgentIpcError::Protocol(msg) => write!(f, "{msg}"),
        }
    }
}
