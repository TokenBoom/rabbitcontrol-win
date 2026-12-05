//! 系统网络信息（FFI 边界模块）：Windows 的系统代理设置、本机主网卡 MAC 地址，
//! 以及 core v0.2.28 Route C P2P 需要的出向网卡绑定与默认路由探测。
//!
//! 主界面与后台被控进程共用这一份实现：
//!
//! - [`system_proxy`]：「Internet 选项 → 连接 → 局域网设置」里的代理服务器
//!   （注册表 `HKCU\…\Internet Settings` 的 `ProxyEnable` / `ProxyServer`）。
//!   只认手动配置的代理服务器；自动配置脚本（PAC）要执行脚本才知道结果，
//!   这里不解析，返回 `None` 交给 core 回退到环境变量。
//! - [`primary_mac_address`]：本机主网卡（在用、有默认网关，有线优先于无线）的单播 MAC，
//!   供「远程开机」上报。
//! - [`interface_index_for_ip`] / [`bind_outbound_unicast_iface`]：把出向套接字绑到
//!   指定网卡（`IP_UNICAST_IF` / `IPV6_UNICAST_IF`）——TUN/VPN 虚拟接口劫持默认路由时，
//!   core 的打洞与探测套接字靠它绕回真实物理网卡（Route C 的 Track B 旁路）。
//! - [`default_route_interface`]：现在默认路由走哪块网卡（`GetBestInterface`，不发包、
//!   不开套接字）；没有路由是 `None`，网络变化的「断网不触发」靠它判断。
//!
//! 安全性：`unsafe` 仅限 windows-rs 投影调用点。`GetAdaptersAddresses` 的缓冲区用
//! `u64` 数组承载（结构体要求 8 字节对齐），只在同一次调用的作用域内读取，
//! 链表以空指针结尾，长度由系统刚刚写入的 `size` 保证。

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
use windows::Win32::NetworkManagement::IpHelper::{
    GetAdaptersAddresses, GetBestInterfaceEx, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
    GAA_FLAG_SKIP_MULTICAST, IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211, IF_TYPE_SOFTWARE_LOOPBACK,
    IF_TYPE_TUNNEL, IP_ADAPTER_ADDRESSES_LH, IP_ADAPTER_ADDRESS_TRANSIENT,
};
use windows::Win32::NetworkManagement::Ndis::{IfOperStatusUp, NET_IF_CONNECTION_DEDICATED};
use windows::Win32::Networking::WinSock::{
    setsockopt, IpDadStatePreferred, IpSuffixOriginRandom, AF_INET, AF_INET6, AF_UNSPEC, IN6_ADDR,
    IN6_ADDR_0, IN_ADDR, IN_ADDR_0, IPPROTO_IP, IPPROTO_IPV6, IPV6_UNICAST_IF, IP_UNICAST_IF,
    NL_SUFFIX_ORIGIN, SOCKADDR, SOCKADDR_IN, SOCKADDR_IN6, SOCKET, SOCKET_ERROR,
};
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

/// `02:00:00:00:00:00` 为部分虚拟网卡/隐私打码产生的无效占位 MAC，需精确拦截，
/// 同时放行其它合法 LAA 单播网卡地址。
fn is_placeholder_mac_bytes(mac: &[u8]) -> bool {
    mac == [0x02, 0x00, 0x00, 0x00, 0x00, 0x00]
}

/// 字符串形式的占位 MAC 判断（支持冒号与短横线分隔，大小写不敏感）。
pub fn is_placeholder_mac_str(mac: &str) -> bool {
    let trimmed = mac.trim();
    trimmed.eq_ignore_ascii_case("02:00:00:00:00:00")
        || trimmed.eq_ignore_ascii_case("02-00-00-00-00-00")
}

/// 清洗设备上报的 MAC 地址展示值：空值或占位 MAC 统一视为空串。
pub fn sanitize_mac_address(mac: &str) -> &str {
    let trimmed = mac.trim();
    if trimmed.is_empty() || is_placeholder_mac_str(trimmed) {
        ""
    } else {
        trimmed
    }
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
                    && mac[0] & 0x01 == 0
                    && !is_placeholder_mac_bytes(mac);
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

/// 解析这个 IP 所在网卡的接口索引（Windows 的接口索引与 `route print` 的 ifindex 一致）。
///
/// core 的 `net_iface` 在 Windows 上靠解析 `ipconfig` 输出识别网卡，拿不到索引；
/// 这里按 IP 地址反查 `GetAdaptersAddresses`（core 给的 `LocalInterface.ipv4 / ipv6`
/// 就是从 ipconfig 读的，一定能对回去）。
pub fn interface_index_for_ip(ip: IpAddr) -> Option<u32> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let family = AF_UNSPEC.0 as u32;
    let mut size: u32 = 0;
    // SAFETY: 第一次调用只传 `size`，用来问缓冲区要多大（系统返回 ERROR_BUFFER_OVERFLOW）。
    unsafe {
        GetAdaptersAddresses(family, flags, None, None, &mut size);
    }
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
            return unsafe { find_index_for_ip(head, ip) };
        }
        if status != ERROR_BUFFER_OVERFLOW.0 {
            return None;
        }
    }
    None
}

/// 活跃非回环网络接口的原始采集描述。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredAdapter {
    /// 合法 UTF-8 接口名称（优先取友好名称）。
    pub name: String,
    /// 操作系统接口索引（非零有效）。
    pub index: Option<u32>,
    /// 接口上可用的有效单播 IPv4 地址（排除回环与链路本地）。
    pub ipv4s: Vec<Ipv4Addr>,
    /// 接口上可用的全球单播 IPv6 地址（仅保留 `2000::/3`）。
    pub global_ipv6s: Vec<Ipv6Addr>,
    /// 是否属于系统隧道接口。
    pub is_tunnel: bool,
    /// 是否属于专用有线或无线物理网卡。
    pub is_physical_candidate: bool,
}

/// 枚举当前所有处于启用状态的非回环网卡，供上层进行四层路由分类与出向绑定。
pub fn discover_active_adapters() -> Vec<DiscoveredAdapter> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let family = AF_UNSPEC.0 as u32;
    let mut size: u32 = 0;
    // 首次调用仅查询所需缓冲区长度
    unsafe {
        GetAdaptersAddresses(family, flags, None, None, &mut size);
    }
    for _ in 0..3 {
        if size == 0 {
            return Vec::new();
        }
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let head = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // 缓冲区按系统要求大小与 8 字节对齐分配
        let status = unsafe { GetAdaptersAddresses(family, flags, None, Some(head), &mut size) };
        if status == ERROR_SUCCESS.0 {
            return unsafe { collect_active_adapters(head) };
        }
        if status != ERROR_BUFFER_OVERFLOW.0 {
            return Vec::new();
        }
    }
    Vec::new()
}

/// 从以 NUL 结尾的 UTF-16 指针读取字符串。
///
/// # Safety
///
/// 当指针非空时，必须指向以 NUL 结尾的合法只读宽字符缓冲区。
unsafe fn pwstr_to_string(ptr: windows::core::PWSTR) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while len < 1024 && *ptr.0.add(len) != 0 {
        len += 1;
    }
    let slice = std::slice::from_raw_parts(ptr.0, len);
    String::from_utf16_lossy(slice).trim().to_string()
}

/// 收集成功写入的网卡链表中的活跃非回环接口。
///
/// # Safety
///
/// 调用前必须确保链表头指针指向刚刚成功的系统枚举缓冲区。
unsafe fn collect_active_adapters(head: *const IP_ADAPTER_ADDRESSES_LH) -> Vec<DiscoveredAdapter> {
    const IF_TYPE_PPP_VAL: u32 = 23;
    let mut out = Vec::new();
    let mut current = head;
    while !current.is_null() {
        let adapter = unsafe { &*current };
        current = adapter.Next;
        if adapter.OperStatus != IfOperStatusUp || adapter.IfType == IF_TYPE_SOFTWARE_LOOPBACK {
            continue;
        }
        let if_index = unsafe { adapter.Anonymous1.Anonymous.IfIndex };
        let index = (if_index != 0).then_some(if_index);
        let mut name = unsafe { pwstr_to_string(adapter.FriendlyName) };
        if name.is_empty() {
            name = unsafe { pwstr_to_string(adapter.Description) };
        }
        if name.is_empty() {
            name = match index {
                Some(idx) => format!("if-{idx}"),
                None => continue,
            };
        }

        let mut ipv4s = Vec::new();
        let mut ranked_v6s = Vec::new();
        let mut unicast = adapter.FirstUnicastAddress;
        while !unicast.is_null() {
            let address = unsafe { &*unicast };
            unicast = address.Next;
            // 仅采纳处于首选状态的单播地址，过滤未就绪或冲突地址
            if address.DadState != IpDadStatePreferred {
                continue;
            }
            let sockaddr = address.Address.lpSockaddr;
            if sockaddr.is_null() {
                continue;
            }
            let Some(ip) = (unsafe { sockaddr_ip(sockaddr) }) else {
                continue;
            };
            match ip {
                IpAddr::V4(v4) => {
                    if !v4.is_loopback() && !v4.is_link_local() && !ipv4s.contains(&v4) {
                        ipv4s.push(v4);
                    }
                }
                IpAddr::V6(v6) => {
                    // 过滤零有效期或已停止优选的 IPv6，避免临时隐私地址轮换残留失效候选
                    if address.PreferredLifetime == 0 || address.ValidLifetime == 0 {
                        continue;
                    }
                    if !is_usable_unicast_ipv6(v6) {
                        continue;
                    }
                    let flags = unsafe { address.Anonymous.Anonymous.Flags };
                    let rank = ipv6_stability_rank(address.SuffixOrigin, flags, v6);
                    ranked_v6s.push((rank, v6));
                }
            }
        }
        let global_ipv6s = sort_and_dedup_ranked_v6s(ranked_v6s);
        if ipv4s.is_empty() && global_ipv6s.is_empty() {
            continue;
        }
        let is_tunnel = adapter.IfType == IF_TYPE_TUNNEL || adapter.IfType == IF_TYPE_PPP_VAL;
        let is_physical_candidate = (adapter.IfType == IF_TYPE_ETHERNET_CSMACD
            || adapter.IfType == IF_TYPE_IEEE80211)
            && adapter.ConnectionType == NET_IF_CONNECTION_DEDICATED;
        out.push(DiscoveredAdapter {
            name,
            index,
            ipv4s,
            global_ipv6s,
            is_tunnel,
            is_physical_candidate,
        });
    }
    out
}

/// 在 `GetAdaptersAddresses` 刚写好的链表里找拥有这个 IP 的网卡索引。
///
/// # Safety
///
/// `head` 必须指向一次**成功**的 `GetAdaptersAddresses` 写入的缓冲区开头；
/// 链表节点都在这块缓冲区里、以空指针结尾。
unsafe fn find_index_for_ip(head: *const IP_ADAPTER_ADDRESSES_LH, ip: IpAddr) -> Option<u32> {
    let mut current = head;
    while !current.is_null() {
        // SAFETY: 见函数的安全约定：节点都在刚写入的缓冲区里；这里只读。
        let adapter = unsafe { &*current };
        current = adapter.Next;
        let mut unicast = adapter.FirstUnicastAddress;
        while !unicast.is_null() {
            // SAFETY: 同一缓冲区里的链表节点。
            let address = unsafe { &*unicast };
            unicast = address.Next;
            let sockaddr = address.Address.lpSockaddr;
            if sockaddr.is_null() {
                continue;
            }
            // SAFETY: `lpSockaddr` 指向缓冲区内的一个地址结构，按它的 family 读地址。
            let Some(found) = (unsafe { sockaddr_ip(sockaddr) }) else {
                continue;
            };
            if found == ip && adapter.OperStatus == IfOperStatusUp {
                // `Anonymous1` 是「新 / 旧结构体」的联合，两个成员的 IfIndex 同位同宽
                return Some(unsafe { adapter.Anonymous1.Anonymous.IfIndex });
            }
        }
    }
    None
}

/// 读一个 Win32 地址结构里的 IP 地址（只认 IPv4 / IPv6）。
///
/// 通用的 `SOCKADDR` 只有 14 字节数据（装得下 IPv4），IPv6 的地址要按 `SOCKADDR_IN6`
/// 读——不能拿 `SOCKADDR` 的数据段去切。
///
/// # Safety
///
/// `sa` 必须指向一个完整的地址结构，且它的长度与 `sa_family` 相符
/// （`AF_INET` → `SOCKADDR_IN`，`AF_INET6` → `SOCKADDR_IN6`）。
unsafe fn sockaddr_ip(sa: *const SOCKADDR) -> Option<IpAddr> {
    if (*sa).sa_family == AF_INET {
        // SAFETY: 调用方保证 family 为 AF_INET 时它是一个完整的 SOCKADDR_IN。
        let v4 = &*(sa.cast::<SOCKADDR_IN>());
        let bytes = &v4.sin_addr.S_un.S_un_b;
        return Some(IpAddr::V4(Ipv4Addr::new(
            bytes.s_b1, bytes.s_b2, bytes.s_b3, bytes.s_b4,
        )));
    }
    if (*sa).sa_family == AF_INET6 {
        // SAFETY: 调用方保证 family 为 AF_INET6 时它是一个完整的 SOCKADDR_IN6。
        let v6 = &*(sa.cast::<SOCKADDR_IN6>());
        return Some(IpAddr::V6(Ipv6Addr::from(v6.sin6_addr.u.Byte)));
    }
    None
}

/// 判断 IPv6 地址是否属于可用全球单播（GUA）或唯一本地地址（ULA）。
fn is_usable_unicast_ipv6(v6: Ipv6Addr) -> bool {
    let seg0 = v6.segments()[0];
    let is_gua = (seg0 & 0xE000) == 0x2000;
    let is_ula = (seg0 & 0xFE00) == 0xFC00;
    (is_gua || is_ula)
        && !v6.is_loopback()
        && !v6.is_unspecified()
        && !v6.is_multicast()
        && v6.to_ipv4_mapped().is_none()
}

/// 按稳定性与作用域为 IPv6 候选分级：稳定地址优先于随机临时地址，同级时 GUA 优先于 ULA。
fn ipv6_stability_rank(suffix_origin: NL_SUFFIX_ORIGIN, flags: u32, v6: Ipv6Addr) -> u8 {
    let is_temporary =
        suffix_origin == IpSuffixOriginRandom || (flags & IP_ADAPTER_ADDRESS_TRANSIENT) != 0;
    let is_ula = (v6.segments()[0] & 0xFE00) == 0xFC00;
    match (is_temporary, is_ula) {
        (false, false) => 0,
        (false, true) => 1,
        (true, false) => 2,
        (true, true) => 3,
    }
}

/// 合并并按优先级稳定排序 IPv6 列表；重复地址保留最高优先级。
fn sort_and_dedup_ranked_v6s(candidates: Vec<(u8, Ipv6Addr)>) -> Vec<Ipv6Addr> {
    let mut best: Vec<(u8, Ipv6Addr)> = Vec::with_capacity(candidates.len());
    for (rank, ip) in candidates {
        if let Some(existing) = best.iter_mut().find(|(_, item)| *item == ip) {
            if rank < existing.0 {
                existing.0 = rank;
            }
        } else {
            best.push((rank, ip));
        }
    }
    best.sort_by_key(|(rank, _)| *rank);
    best.into_iter().map(|(_, ip)| ip).collect()
}

/// 查询到达指定目标 IP 的系统默认出站网卡索引（零发包、仅查内核路由表）。
pub fn best_route_interface(dest: IpAddr) -> Option<u32> {
    let mut ifindex: u32 = 0;
    let rc = match dest {
        IpAddr::V4(v4) => {
            let sa = SOCKADDR_IN {
                sin_family: AF_INET,
                sin_addr: IN_ADDR {
                    S_un: IN_ADDR_0 {
                        S_addr: u32::from_ne_bytes(v4.octets()),
                    },
                },
                ..Default::default()
            };
            // SAFETY: sa 为完整有效的 SOCKADDR_IN，不创建套接字也不发包。
            unsafe {
                GetBestInterfaceEx(&sa as *const SOCKADDR_IN as *const SOCKADDR, &mut ifindex)
            }
        }
        IpAddr::V6(v6) => {
            let sa = SOCKADDR_IN6 {
                sin6_family: AF_INET6,
                sin6_addr: IN6_ADDR {
                    u: IN6_ADDR_0 { Byte: v6.octets() },
                },
                ..Default::default()
            };
            // SAFETY: sa 为完整有效的 SOCKADDR_IN6，不创建套接字也不发包。
            unsafe {
                GetBestInterfaceEx(&sa as *const SOCKADDR_IN6 as *const SOCKADDR, &mut ifindex)
            }
        }
    };
    (rc == ERROR_SUCCESS.0 && ifindex != 0).then_some(ifindex)
}

/// 现在默认路由走哪块网卡（双栈探测 IPv4 与 IPv6 默认路由，不发包也不开套接字）；没有路由是 `None`。
pub fn default_route_interface() -> Option<u32> {
    const PROBE_TARGETS: [IpAddr; 3] = [
        IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)),
        IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111)),
        IpAddr::V6(Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888)),
    ];
    PROBE_TARGETS.into_iter().find_map(best_route_interface)
}

/// 把出向套接字绑到指定网卡（core v0.2.28 Route C 的 Track B 旁路）。
///
/// TUN / VPN 虚拟接口劫持默认路由时，core 会把打洞与探测套接字重新指回真实物理网卡：
/// IPv4 用 `IP_UNICAST_IF`、IPv6 用 `IPV6_UNICAST_IF`。
///
/// **两个选项的字节序正相反（2026-12-02 在本机实测，不是照抄文档）**：
///
/// - IPv4 的 `IP_UNICAST_IF`：写**网络**字节序。写成主机序时系统把它当成一个不存在的
///   索引，`setsockopt` 直接报 `WSAEADDRNOTAVAIL`（本机回环索引 1 被当成 16777216）。
///   选对了是真的生效：把出口钉在回环网卡上之后，往公网地址 `connect` 报「网络不可达」。
/// - IPv6 的 `IPV6_UNICAST_IF`：写**主机**字节序。写成网络序报 `WSAEINVAL`。
/// - 两个选项 `getsockopt` 读回来都是主机字节序。
///
/// 只影响出向流量，不改变套接字的本地绑定地址。写错了不会「悄悄不生效」，而是直接报错，
/// 所以调用方看到 `Err` 就是没绑上，由 core 退回默认路由。
pub fn bind_outbound_unicast_iface(
    raw_socket: u64,
    iface_index: u32,
    is_ipv6: bool,
) -> std::io::Result<()> {
    let socket = SOCKET(raw_socket as usize);
    let (level, optname, value) = if is_ipv6 {
        (IPPROTO_IPV6.0, IPV6_UNICAST_IF, iface_index.to_ne_bytes())
    } else {
        (IPPROTO_IP.0, IP_UNICAST_IF, iface_index.to_be_bytes())
    };
    // SAFETY: 套接字有效，optval 是 4 字节的接口索引。
    let rc = unsafe { setsockopt(socket, level, optname, Some(&value)) };
    if rc == SOCKET_ERROR {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        bind_outbound_unicast_iface, default_route_interface, interface_index_for_ip,
        ipv6_stability_rank, is_usable_unicast_ipv6, parse_proxy_server, primary_mac_address,
        sort_and_dedup_ranked_v6s, system_proxy, SOCKET,
    };
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use windows::Win32::NetworkManagement::IpHelper::IP_ADAPTER_ADDRESS_TRANSIENT;
    use windows::Win32::Networking::WinSock::{
        IpSuffixOriginLinkLayerAddress, IpSuffixOriginManual, IpSuffixOriginRandom, ADDRESS_FAMILY,
    };

    #[test]
    fn usable_ipv6_accepts_gua_and_ula_and_rejects_link_local() {
        assert!(is_usable_unicast_ipv6("2001:db8::1".parse().unwrap()));
        assert!(is_usable_unicast_ipv6("fd12:3456:789a::1".parse().unwrap()));
        assert!(is_usable_unicast_ipv6("fc00::1".parse().unwrap()));
        assert!(!is_usable_unicast_ipv6("fe80::1".parse().unwrap()));
        assert!(!is_usable_unicast_ipv6("::1".parse().unwrap()));
        assert!(!is_usable_unicast_ipv6("::ffff:192.0.2.1".parse().unwrap()));
    }

    #[test]
    fn stable_ipv6_addresses_outrank_temporary_privacy_and_dedup_keeps_best() {
        let temp_gua: Ipv6Addr = "2001:db8::99".parse().unwrap();
        let stable_ula: Ipv6Addr = "fd00::1".parse().unwrap();
        let stable_gua: Ipv6Addr = "2001:db8::10".parse().unwrap();
        let transient_ula: Ipv6Addr = "fd00::99".parse().unwrap();

        let ranked = vec![
            (
                ipv6_stability_rank(IpSuffixOriginRandom, 0, temp_gua),
                temp_gua,
            ),
            (
                ipv6_stability_rank(
                    IpSuffixOriginManual,
                    IP_ADAPTER_ADDRESS_TRANSIENT,
                    transient_ula,
                ),
                transient_ula,
            ),
            (
                ipv6_stability_rank(IpSuffixOriginManual, 0, stable_ula),
                stable_ula,
            ),
            (
                ipv6_stability_rank(IpSuffixOriginLinkLayerAddress, 0, stable_gua),
                stable_gua,
            ),
        ];
        assert_eq!(
            sort_and_dedup_ranked_v6s(ranked),
            vec![stable_gua, stable_ula, temp_gua, transient_ula]
        );

        let deduped = vec![
            (
                ipv6_stability_rank(IpSuffixOriginRandom, 0, stable_gua),
                stable_gua,
            ),
            (
                ipv6_stability_rank(IpSuffixOriginManual, 0, stable_ula),
                stable_ula,
            ),
            (
                ipv6_stability_rank(IpSuffixOriginLinkLayerAddress, 0, stable_gua),
                stable_gua,
            ),
        ];
        assert_eq!(
            sort_and_dedup_ranked_v6s(deduped),
            vec![stable_gua, stable_ula]
        );
    }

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

    #[test]
    fn loopback_addresses_resolve_to_a_real_interface_index() {
        // 回环网卡在任何 Windows 上都在、都是「在用」：不用联网就能核对 IPv4 / IPv6 两种地址的解析
        let v4 = interface_index_for_ip(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let v6 = interface_index_for_ip(IpAddr::V6(Ipv6Addr::LOCALHOST));
        let v4 = v4.expect("127.0.0.1 所在的网卡应该找得到");
        if let Some(v6) = v6 {
            assert_eq!(v4, v6, "两个回环地址在同一块回环网卡上");
        }
        // 不属于任何网卡的地址：找不到
        assert_eq!(
            interface_index_for_ip(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 250))),
            None
        );
    }

    /// 起一个**不绑定、不监听**的 UDP 套接字（不碰任何端口，不会触发防火墙确认），顺带初始化 WinSock。
    fn unbound_udp(family: ADDRESS_FAMILY) -> std::io::Result<SOCKET> {
        use windows::Win32::Networking::WinSock::{
            socket, WSAStartup, IPPROTO_UDP, SOCK_DGRAM, WSADATA,
        };
        let mut wsa = WSADATA::default();
        // SAFETY: 按 WinSock 约定先初始化（测试进程不配对清理，退出时系统收）。
        assert_eq!(
            unsafe { WSAStartup(0x0202, &mut wsa) },
            0,
            "WinSock 初始化失败"
        );
        // SAFETY: 参数是三个常量；建出来的是一个没有绑定任何地址的 UDP 套接字。
        unsafe { socket(i32::from(family.0), SOCK_DGRAM, IPPROTO_UDP.0) }
            .map_err(std::io::Error::other)
    }

    /// `connect` 一个地址，回报系统为它挑的出口。UDP 的 `connect` 只选路、不发包；
    /// 套接字的所有权交进来，用完就关。
    fn outbound_after_connect(sock: SOCKET, target: &str) -> std::io::Result<std::net::SocketAddr> {
        use std::os::windows::io::FromRawSocket;
        // SAFETY: 调用方把刚建的套接字交进来，所有权转给 std，drop 时关闭。
        let udp = unsafe { std::net::UdpSocket::from_raw_socket(sock.0 as u64) };
        udp.connect(target)?;
        udp.local_addr()
    }

    /// 实机：IPv4 的 `IP_UNICAST_IF`——写网络字节序、读回主机字节序、而且真的生效。
    ///
    /// 生效的证据：把出口钉在回环网卡上之后，往公网地址 `connect` 报「网络不可达」
    /// （对照组：不设选项时同一个 `connect` 是通的）。写主机序系统不认，直接报错。
    #[test]
    fn ipv4_outbound_interface_binding_takes_network_order_and_takes_effect() {
        use windows::core::PSTR;
        use windows::Win32::Networking::WinSock::{
            getsockopt, setsockopt, AF_INET, IPPROTO_IP, IP_UNICAST_IF, SOCKET_ERROR,
        };
        const PUBLIC: &str = "192.0.2.1:9";
        let Some(loopback) = interface_index_for_ip(IpAddr::V4(Ipv4Addr::LOCALHOST)) else {
            return; // 连回环网卡都找不到的机器上没什么可验的
        };
        // 有默认路由的机器上才做对照（没路由时 connect 本来就不通，证明不了是选项的功劳）
        let has_route = default_route_interface().is_some();

        let sock = unbound_udp(AF_INET).expect("建 IPv4 UDP 套接字");
        bind_outbound_unicast_iface(sock.0 as u64, loopback, false)
            .expect("IP_UNICAST_IF 应当设得上");
        let mut value = [0u8; 4];
        let mut len = 4i32;
        // SAFETY: 套接字有效，缓冲区 4 字节且长度如实。
        let rc = unsafe {
            getsockopt(
                sock,
                IPPROTO_IP.0,
                IP_UNICAST_IF,
                PSTR(value.as_mut_ptr()),
                &mut len,
            )
        };
        assert_eq!(rc, 0, "getsockopt(IP_UNICAST_IF) 失败");
        assert_eq!(
            u32::from_ne_bytes(value),
            loopback,
            "读回来是主机字节序，应当正是写进去的索引"
        );
        let pinned =
            outbound_after_connect(sock, PUBLIC).expect_err("出口钉在回环网卡上，connect 不该成功");
        if has_route {
            assert_eq!(
                pinned.kind(),
                std::io::ErrorKind::NetworkUnreachable,
                "{pinned}"
            );
            let plain = unbound_udp(AF_INET).expect("建 IPv4 UDP 套接字");
            outbound_after_connect(plain, PUBLIC)
                .expect("对照组：不设选项时有默认路由就应当连得上");
        }

        // 写主机序：系统当成一个不存在的索引，不认
        let sock = unbound_udp(AF_INET).expect("建 IPv4 UDP 套接字");
        // SAFETY: 套接字有效，optval 是 4 字节。
        let rc = unsafe {
            setsockopt(
                sock,
                IPPROTO_IP.0,
                IP_UNICAST_IF,
                Some(&loopback.to_ne_bytes()),
            )
        };
        assert_eq!(rc, SOCKET_ERROR, "IPv4 的 IP_UNICAST_IF 只认网络字节序");
    }

    /// 实机：IPv6 的 `IPV6_UNICAST_IF` 和 IPv4 正相反——**写**也是主机字节序
    /// （写网络序报 `WSAEINVAL`）；读回同样是主机字节序。关了 IPv6 的机器自动跳过。
    #[test]
    fn ipv6_outbound_interface_binding_takes_host_order() {
        use windows::core::PSTR;
        use windows::Win32::Networking::WinSock::{
            getsockopt, setsockopt, AF_INET6, IPPROTO_IPV6, IPV6_UNICAST_IF, SOCKET_ERROR,
        };
        let Some(loopback) = interface_index_for_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)) else {
            return; // 这台机器的回环网卡上没有 ::1（IPv6 关着）
        };
        let Ok(sock) = unbound_udp(AF_INET6) else {
            return; // 建不了 IPv6 套接字
        };
        bind_outbound_unicast_iface(sock.0 as u64, loopback, true)
            .expect("IPV6_UNICAST_IF 应当设得上");
        let mut value = [0u8; 4];
        let mut len = 4i32;
        // SAFETY: 套接字有效，缓冲区 4 字节且长度如实。
        let rc = unsafe {
            getsockopt(
                sock,
                IPPROTO_IPV6.0,
                IPV6_UNICAST_IF,
                PSTR(value.as_mut_ptr()),
                &mut len,
            )
        };
        assert_eq!(rc, 0, "getsockopt(IPV6_UNICAST_IF) 失败");
        assert_eq!(u32::from_ne_bytes(value), loopback, "读回来是主机字节序");

        // 写网络序：系统不认
        let Ok(sock) = unbound_udp(AF_INET6) else {
            return;
        };
        // SAFETY: 套接字有效，optval 是 4 字节。
        let rc = unsafe {
            setsockopt(
                sock,
                IPPROTO_IPV6.0,
                IPV6_UNICAST_IF,
                Some(&loopback.to_be_bytes()),
            )
        };
        assert_eq!(
            rc, SOCKET_ERROR,
            "IPv6 的 IPV6_UNICAST_IF 只认主机字节序（和 IPv4 相反）"
        );
    }

    #[test]
    fn active_adapter_discovery_excludes_loopback_and_malformed_ips() {
        let adapters = super::discover_active_adapters();
        for adapter in adapters {
            assert!(!adapter.name.trim().is_empty());
            assert!(!adapter.ipv4s.is_empty() || !adapter.global_ipv6s.is_empty());
            for v4 in adapter.ipv4s {
                assert!(!v4.is_loopback() && !v4.is_link_local());
            }
            for v6 in adapter.global_ipv6s {
                let seg0 = v6.segments()[0];
                assert!(
                    (seg0 & 0xe000) == 0x2000 || (seg0 & 0xfe00) == 0xfc00,
                    "期望仅包含 GUA 或 ULA：{v6}"
                );
            }
        }
    }

    #[test]
    fn placeholder_mac_is_filtered_while_other_laa_unicast_is_kept() {
        assert!(super::is_placeholder_mac_bytes(&[0x02, 0, 0, 0, 0, 0]));
        assert!(!super::is_placeholder_mac_bytes(&[
            0x02, 0x11, 0x22, 0x33, 0x44, 0x55
        ]));
        assert_eq!(super::sanitize_mac_address("02:00:00:00:00:00"), "");
        assert_eq!(super::sanitize_mac_address("02-00-00-00-00-00"), "");
        assert_eq!(
            super::sanitize_mac_address("02:11:22:33:44:55"),
            "02:11:22:33:44:55"
        );
    }
}
