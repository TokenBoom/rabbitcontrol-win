//! 系统网络信息（FFI 边界模块）：Windows 的系统代理设置与本机主网卡 MAC 地址。
//!
//! 主界面与后台被控进程共用这一份实现：
//!
//! - [`system_proxy`]：「Internet 选项 → 连接 → 局域网设置」里的代理服务器
//!   （注册表 `HKCU\…\Internet Settings` 的 `ProxyEnable` / `ProxyServer`）。
//!   只认手动配置的代理服务器；自动配置脚本（PAC）要执行脚本才知道结果，
//!   这里不解析，返回 `None` 交给 core 回退到环境变量。
//! - [`primary_mac_address`]：本机主网卡（在用、有默认网关，有线优先于无线）的单播 MAC，
//!   供「远程开机」上报。
//!
//! 安全性：`unsafe` 仅限 windows-rs 投影调用点。`GetAdaptersAddresses` 的缓冲区用
//! `u64` 数组承载（结构体要求 8 字节对齐），只在同一次调用的作用域内读取，
//! 链表以空指针结尾，长度由系统刚刚写入的 `size` 保证。

#![allow(unsafe_code)]

use std::ffi::c_void;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
use windows::Win32::NetworkManagement::IpHelper::{
    GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
    IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211, IP_ADAPTER_ADDRESSES_LH,
};
use windows::Win32::NetworkManagement::Ndis::{IfOperStatusUp, NET_IF_CONNECTION_DEDICATED};
use windows::Win32::Networking::WinSock::AF_UNSPEC;
use windows::Win32::System::Registry::{
    RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
};

/// 「系统代理」里读到的一条代理服务器。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemProxy {
    /// 是 SOCKS 代理；否则是 HTTP 代理。
    pub socks5: bool,
    /// 代理服务器主机名或 IP。
    pub host: String,
    /// 代理服务器端口。
    pub port: u16,
}

/// `HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings`。
const INTERNET_SETTINGS: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 读 Windows 的系统代理设置：没开、读不到、或格式认不出都返回 `None`。
pub fn system_proxy() -> Option<SystemProxy> {
    let subkey = wide(INTERNET_SETTINGS);
    let name_enable = wide("ProxyEnable");
    let name_server = wide("ProxyServer");

    let mut enabled: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: 参数按 Win32 约定给出：键名 / 值名都以 0 结尾，输出缓冲区可写且长度如实填写。
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(name_enable.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut enabled as *mut u32 as *mut c_void),
            Some(&mut size),
        )
    };
    if status != ERROR_SUCCESS || enabled == 0 {
        return None;
    }

    let mut buffer = [0u16; 1024];
    let mut size = (buffer.len() * std::mem::size_of::<u16>()) as u32;
    // SAFETY: 同上；字符串缓冲区以 0 结尾，长度足以放下任何合理的代理地址。
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(name_server.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast::<c_void>()),
            Some(&mut size),
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let length = (size as usize / std::mem::size_of::<u16>()).min(buffer.len());
    let text = String::from_utf16_lossy(&buffer[..length]);
    parse_proxy_server(text.trim_end_matches('\0'))
}

/// 解析注册表 `ProxyServer` 的两种写法。
///
/// - `主机:端口`：所有协议共用同一个代理；
/// - `http=主机:端口;https=主机:端口;socks=主机:端口`：按协议分开。
///
/// 配了 SOCKS 就用 SOCKS（不用区分 http / https），否则用 HTTP 那一条。
pub fn parse_proxy_server(text: &str) -> Option<SystemProxy> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if !text.contains('=') {
        return parse_endpoint(text, false);
    }
    let mut http = None;
    for part in text.split(';') {
        let Some((scheme, address)) = part.split_once('=') else {
            continue;
        };
        match scheme.trim().to_ascii_lowercase().as_str() {
            "socks" => return parse_endpoint(address, true),
            "http" => http = Some(address),
            _ => {}
        }
    }
    http.and_then(|address| parse_endpoint(address, false))
}

/// `主机:端口`（也认 `[IPv6]:端口`）；端口不在 1–65535、主机为空都算认不出。
fn parse_endpoint(address: &str, socks5: bool) -> Option<SystemProxy> {
    let address = address.trim();
    let (host, port) = match address.strip_prefix('[') {
        Some(rest) => {
            let (host, tail) = rest.split_once(']')?;
            (host, tail.strip_prefix(':')?)
        }
        None => address.rsplit_once(':')?,
    };
    let port: u16 = port.parse().ok()?;
    if host.is_empty() || port == 0 {
        return None;
    }
    Some(SystemProxy {
        socks5,
        host: host.to_string(),
        port,
    })
}

/// 本机主网卡的 MAC（`aa:bb:cc:dd:ee:ff`）。
///
/// 候选 = 在用的物理网卡（以太网 / Wi-Fi，点到点连接）；其中有默认网关的优先——
/// 虚拟网卡（Hyper-v 虚拟交换机、VPN 虚拟网卡）常常也「在用」，但唤醒包要走的是
/// 真正连着局域网的那一块。同一档里有线优先于无线。
pub fn primary_mac_address() -> Option<String> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let family = AF_UNSPEC.0 as u32;
    let mut size: u32 = 0;
    // SAFETY: 第一次调用只传 `size`，用来问缓冲区要多大（系统返回 ERROR_BUFFER_OVERFLOW）。
    unsafe {
        GetAdaptersAddresses(family, flags, None, None, &mut size);
    }
    // 网卡列表可能在两次调用之间变了（系统又返回 ERROR_BUFFER_OVERFLOW）：按新的大小重来。
    // 只有调用成功（ERROR_SUCCESS）缓冲区才算有效，才敢读。
    for _ in 0..3 {
        if size == 0 {
            return None;
        }
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let head = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: 缓冲区按系统刚才报的大小分配，且 `u64` 数组保证 8 字节对齐。
        let status = unsafe { GetAdaptersAddresses(family, flags, None, Some(head), &mut size) };
        if status == ERROR_SUCCESS.0 {
            // SAFETY: 上一次 `GetAdaptersAddresses` 刚以 ERROR_SUCCESS 写满 `buffer`。
            return unsafe { pick_mac(head) };
        }
        if status != ERROR_BUFFER_OVERFLOW.0 {
            return None;
        }
    }
    None
}

/// 在 `GetAdaptersAddresses` 刚写好的链表里挑主网卡的 MAC。
///
/// # Safety
///
/// `head` 必须指向一次**成功**的 `GetAdaptersAddresses` 写入的缓冲区开头；
/// 链表节点都在这块缓冲区里、以空指针结尾。
unsafe fn pick_mac(head: *const IP_ADAPTER_ADDRESSES_LH) -> Option<String> {
    for require_gateway in [true, false] {
        for kind in [IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211] {
            let mut current = head;
            while !current.is_null() {
                // SAFETY: 见函数的安全约定：节点都在刚写入的缓冲区里；这里只读。
                let adapter = unsafe { &*current };
                current = adapter.Next;
                let mac = &adapter.PhysicalAddress[..6];
                let usable = adapter.IfType == kind
                    && adapter.OperStatus == IfOperStatusUp
                    && adapter.ConnectionType == NET_IF_CONNECTION_DEDICATED
                    && adapter.PhysicalAddressLength == 6
                    && (!require_gateway || !adapter.FirstGatewayAddress.is_null())
                    && mac.iter().any(|byte| *byte != 0)
                    && mac[0] & 0x01 == 0;
                if usable {
                    return Some(
                        mac.iter()
                            .map(|byte| format!("{byte:02x}"))
                            .collect::<Vec<_>>()
                            .join(":"),
                    );
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{parse_proxy_server, primary_mac_address, system_proxy};

    fn proxy(text: &str) -> Option<(bool, String, u16)> {
        parse_proxy_server(text).map(|p| (p.socks5, p.host, p.port))
    }

    #[test]
    fn single_endpoint_applies_to_every_protocol() {
        assert_eq!(
            proxy("proxy.corp:8080"),
            Some((false, "proxy.corp".to_string(), 8080))
        );
        assert_eq!(
            proxy("  10.0.0.2:3128  "),
            Some((false, "10.0.0.2".to_string(), 3128)),
            "首尾空白不算"
        );
    }

    #[test]
    fn per_protocol_list_prefers_socks_then_http() {
        assert_eq!(
            proxy("http=a:1;https=b:2;ftp=c:3"),
            Some((false, "a".to_string(), 1)),
            "没有 SOCKS 就用 HTTP 那条"
        );
        assert_eq!(
            proxy("http=a:1;socks=s:1080;https=b:2"),
            Some((true, "s".to_string(), 1080)),
            "配了 SOCKS 就用 SOCKS"
        );
        assert_eq!(proxy("https=b:2;ftp=c:3"), None, "只有 https / ftp 用不上");
        assert_eq!(
            proxy("http=a:1;=x:9"),
            Some((false, "a".to_string(), 1)),
            "残缺的一段跳过"
        );
    }

    #[test]
    fn malformed_values_are_rejected() {
        assert_eq!(proxy(""), None);
        assert_eq!(proxy("a:0"), None, "端口 0 不算");
        assert_eq!(proxy("a:99999"), None);
        assert_eq!(proxy(":8080"), None, "没有主机");
        assert_eq!(proxy("noport"), None);
    }

    #[test]
    fn ipv6_endpoint_is_accepted() {
        assert_eq!(proxy("[::1]:8080"), Some((false, "::1".to_string(), 8080)));
        assert_eq!(proxy("[::1]"), None, "IPv6 必须带端口");
    }

    #[test]
    fn local_machine_answers_without_panicking() {
        // 这台机器上真实读一遍：结果取决于本机设置，但无论有没有都必须干净地返回
        let _ = system_proxy();
        if let Some(mac) = primary_mac_address() {
            assert_eq!(mac.len(), 17, "aa:bb:cc:dd:ee:ff：{mac}");
            let hex_pair = |part: &str| {
                part.len() == 2
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            };
            assert!(
                mac.split(':').all(hex_pair),
                "MAC 只能是冒号分隔的十六进制：{mac}"
            );
        }
    }
}
