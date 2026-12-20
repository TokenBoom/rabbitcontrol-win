//! 系统网络变化事件的合并窗口（macOS v0.2.26 同款语义，2026-12-02 对齐）。
//!
//! Windows 的网络接口通知一轮变化常连发好几条（地址、路由、MTU 各一条），不对着
//! 无网路由空耗重试，也要避免抖动风暴。规则与 macOS `rc-ui/src/network_monitor.rs`
//! 的 `should_trigger_network_reconnect` 一致——两边共用 core 的信令与会话协议，
//! 行为也该一致：
//!
//! - **断网绝不触发**（`online == false`）：没有路由时信令与打洞都注定失败，
//!   重试只会白耗电量并打乱自动重连的退避节奏；
//! - **恢复联网立即放行**（上一轮断网、这一轮有网）：用户最关心的就是恢复瞬间，
//!   不吃冷却窗，保证恢复后首轮零等待；
//! - **在线抖动按 3 秒冷却窗合并**（[`NETWORK_RECONNECT_COOLDOWN`]）：窗口内的事件
//!   直接丢弃，窗口外或首次触发时放行。
//!
//! 「现在几点」由调用方传入（时间注入，单测不用真等冷却窗过去）。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, UdpSocket};
use std::time::{Duration, Instant};

use rc_client_core::net_iface::{InterfaceKind, InterfaceSnapshot};

/// 在线状态抖动时的触发冷却窗（3 秒）。
pub const NETWORK_RECONNECT_COOLDOWN: Duration = Duration::from_secs(3);

/// IPv4 路由指纹探测目标（合并原 3 外网目标 + `192.0.2.1:9`，仅 UDP `connect` 查内核路由表、零发包，
/// 消除此前对 `1.1.1.1`/`8.8.8.8`/`223.5.5.5` 的重复建拆）。
const DEFAULT_IPV4_FINGERPRINT_TARGETS: [SocketAddr; 4] = [
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(1, 1, 1, 1), 53)),
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(8, 8, 8, 8), 53)),
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(223, 5, 5, 5), 53)),
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 9)),
];

/// IPv6 外网路由探测目标（仅 UDP `connect` 查内核路由表，零发包）。
const DEFAULT_IPV6_PROBE_TARGETS: [SocketAddr; 2] = [
    SocketAddr::V6(SocketAddrV6::new(
        Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111),
        53,
        0,
        0,
    )),
    SocketAddr::V6(SocketAddrV6::new(
        Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888),
        53,
        0,
        0,
    )),
];

/// 规范化后的双栈网络指纹（IPv4 原址与 IPv6 `/64` 前缀有序集合）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkFingerprint {
    /// 排序去重后的出站/局域网地址列表；为空表示无有效网络连通性。
    pub addrs: Vec<String>,
}

impl NetworkFingerprint {
    /// 从地址字符串序列构建去空白、排序并去重的指纹。
    pub fn from_addrs<I, S>(addrs: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut normalized: Vec<String> = addrs
            .into_iter()
            .map(Into::into)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        normalized.sort();
        normalized.dedup();
        Self { addrs: normalized }
    }

    /// 判断当前网络指纹是否具备有效连通性。
    pub fn has_connectivity(&self) -> bool {
        !self.addrs.is_empty()
    }
}

fn is_usable_outbound_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => rc_client_core::lan_discovery::is_usable_lan_ipv4(v4),
        IpAddr::V6(v6) => {
            rc_client_core::nat::is_global_unicast_ipv6(v6) || rc_client_core::nat::is_ula_ipv6(v6)
        }
    }
}

/// 将 IPv6 归并为 `/64` 网络前缀，屏蔽临时隐私地址后 64 位轮换引起的重连风暴。
fn format_fingerprint_ip(ip: IpAddr) -> String {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => {
            let s = v6.segments();
            let prefix = Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0);
            format!("{prefix}/64")
        }
    }
}

fn probe_outbound_local_ip(target: SocketAddr) -> Option<IpAddr> {
    let bind_addr = if target.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let sock = UdpSocket::bind(bind_addr).ok()?;
    sock.connect(target).ok()?;
    let ip = sock.local_addr().ok()?.ip();
    is_usable_outbound_ip(ip).then_some(ip)
}

/// 无公网默认路由时，仅采纳物理网卡上的 GUA/ULA IPv6 `/64` 前缀作为隔离局域网兜底。
fn extract_isolated_physical_v6_fingerprints(snapshot: &InterfaceSnapshot) -> Vec<String> {
    let mut out = Vec::new();
    for iface in snapshot
        .interfaces
        .iter()
        .filter(|i| i.kind == InterfaceKind::Physical)
    {
        for &v6 in iface.global_ipv6s.iter().chain(iface.ula_ipv6s.iter()) {
            let ip = IpAddr::V6(v6);
            if is_usable_outbound_ip(ip) {
                out.push(format_fingerprint_ip(ip));
            }
        }
    }
    out
}

/// 采集当前本机双栈网络指纹：LAN IPv4、IPv4/IPv6 出站路由 IP（IPv6 归一化为 `/64`），
/// 无默认路由时仅按物理网卡兜底。
pub fn capture_network_fingerprint() -> NetworkFingerprint {
    let mut addrs: Vec<String> = Vec::with_capacity(
        DEFAULT_IPV4_FINGERPRINT_TARGETS.len() + DEFAULT_IPV6_PROBE_TARGETS.len(),
    );

    for target in DEFAULT_IPV4_FINGERPRINT_TARGETS {
        if let Some(ip) = probe_outbound_local_ip(target) {
            addrs.push(format_fingerprint_ip(ip));
        }
    }

    for target in DEFAULT_IPV6_PROBE_TARGETS {
        if let Some(ip) = probe_outbound_local_ip(target) {
            addrs.push(format_fingerprint_ip(ip));
        }
    }

    if addrs.is_empty() {
        let snapshot = rc_client_core::net_iface::discover_interfaces();
        addrs.extend(extract_isolated_physical_v6_fingerprints(&snapshot));
    }

    NetworkFingerprint::from_addrs(addrs)
}

/// 网络变化事件的合并状态（每个进程一份，只在所属的循环线程里使用）。
#[derive(Debug, Default)]
pub struct NetworkDebounce {
    /// 上一次事件时有没有可出网的路由（`None` = 还没见过事件）。
    last_online: Option<bool>,
    /// 上一次放行的时刻。
    last_trigger: Option<Instant>,
    /// 上一次放行时的双栈网络指纹，用于拦截仅隐私后缀变化引发的噪声触发。
    last_fingerprint: Option<NetworkFingerprint>,
}

impl NetworkDebounce {
    /// 新建（冷启动：第一次在线事件视为「首次触发」，直接放行）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前是否已经处于「已记录断网」状态（用于区分首次断网边沿与持续断网重复抖动）。
    pub fn is_offline(&self) -> bool {
        self.last_online == Some(false)
    }

    /// 基于实时双栈网络指纹判定是否触发切网重连与 LAN 刷新。
    pub fn should_trigger_fingerprint(&mut self, next: NetworkFingerprint, now: Instant) -> bool {
        let online = next.has_connectivity();
        if !online {
            self.last_online = Some(false);
            self.last_fingerprint = Some(next);
            return false;
        }
        let recovered = self.last_online == Some(false);
        // 持续在线且 `/64` 前缀与 LAN IPv4 未实质改变，直接屏蔽临时地址轮换抖动
        if !recovered && self.last_fingerprint.as_ref() == Some(&next) {
            return false;
        }
        if !self.should_trigger(true, now) {
            return false;
        }
        self.last_fingerprint = Some(next);
        true
    }

    /// 判断这一轮网络变化要不要触发「信令快重连 + 会话复探」。放行时更新内部状态。
    ///
    /// - `online`：此刻是否仍有可用出网路由或物理局域网连通性；
    /// - `now`：当前时刻。
    pub fn should_trigger(&mut self, online: bool, now: Instant) -> bool {
        if !online {
            self.last_online = Some(false);
            return false;
        }
        // 上一轮断网、这一轮有网 = 真实恢复联网，绕过冷却窗
        let recovered = self.last_online == Some(false);
        self.last_online = Some(true);
        if !recovered
            && self.last_trigger.is_some_and(|prev| {
                now.saturating_duration_since(prev) < NETWORK_RECONNECT_COOLDOWN
            })
        {
            return false;
        }
        self.last_trigger = Some(now);
        true
    }
}

#[cfg(test)]
#[path = "net_debounce_tests.rs"]
mod tests;
