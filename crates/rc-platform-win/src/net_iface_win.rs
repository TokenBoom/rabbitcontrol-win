//! Windows 原生网络接口发现适配器。
//!
//! 直接复用系统的活跃接口枚举并向核心层提供带接口索引、UTF-8 名称与单播地址的原始列表，
//! 替代外部命令行解析，响应切网与 VPN/TUN 旁路。

use std::sync::Arc;

use rc_client_core::net_iface::{InterfaceKind, RawNetworkInterface};

/// 采集当前 Windows 上处于启用状态的非回环网卡，供核心层执行四层路由分类。
pub(crate) fn discover_windows_interfaces() -> Vec<RawNetworkInterface> {
    rc_win32core::net::discover_active_adapters()
        .into_iter()
        .map(|adapter| {
            let kind_hint = if adapter.is_tunnel {
                Some(InterfaceKind::OverlayVpn)
            } else if adapter.is_physical_candidate {
                Some(InterfaceKind::Physical)
            } else {
                None
            };
            RawNetworkInterface {
                name: adapter.name,
                index: adapter.index,
                ipv4s: adapter.ipv4s,
                global_ipv6s: adapter.global_ipv6s,
                kind_hint,
            }
        })
        .collect()
}

/// 幂等向核心层注册 Windows 原生网卡发现钩子。
pub(crate) fn register() {
    let _ = rc_client_core::platform::register_interface_discoverer(Arc::new(
        discover_windows_interfaces,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn windows_interface_discovery_normalizes_cleanly() {
        let raw = discover_windows_interfaces();
        for iface in &raw {
            assert!(!iface.name.trim().is_empty());
            assert!(!iface.ipv4s.contains(&Ipv4Addr::LOCALHOST));
        }
        let normalized = rc_client_core::net_iface::normalize_raw_interfaces(raw);
        for iface in &normalized {
            assert!(!iface.ipv4s.is_empty() || !iface.global_ipv6s.is_empty());
        }
    }
}
