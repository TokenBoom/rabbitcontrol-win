use super::{
    capture_network_fingerprint, extract_isolated_physical_v6_fingerprints, format_fingerprint_ip,
    NetworkDebounce, NetworkFingerprint, DEFAULT_IPV4_FINGERPRINT_TARGETS,
    NETWORK_RECONNECT_COOLDOWN,
};
use rc_client_core::net_iface::{InterfaceKind, InterfaceSnapshot, NetworkInterface};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::{Duration, Instant};

#[test]
fn ipv6_fingerprint_collapses_rfc4941_privacy_suffixes_to_slash_64() {
    let first = NetworkFingerprint::from_addrs([
        "192.168.1.20".to_string(),
        format_fingerprint_ip(IpAddr::V6(
            "2409:8a00:1234:5678:1111:2222:3333:4444".parse().unwrap(),
        )),
    ]);
    let rotated = NetworkFingerprint::from_addrs([
        "192.168.1.20".to_string(),
        format_fingerprint_ip(IpAddr::V6(
            "2409:8a00:1234:5678:aaaa:bbbb:cccc:dddd".parse().unwrap(),
        )),
    ]);
    assert_eq!(first, rotated);
    assert_eq!(
        first.addrs,
        vec!["192.168.1.20", "2409:8a00:1234:5678::/64"]
    );

    let mut debounce = NetworkDebounce::new();
    let t0 = Instant::now();
    assert!(debounce.should_trigger_fingerprint(first, t0));
    // 即使超过冷却窗口，只要 /64 前缀未变就不得反复重连
    assert!(!debounce.should_trigger_fingerprint(rotated, t0 + Duration::from_secs(10)));

    let switched_prefix = NetworkFingerprint::from_addrs([
        "192.168.1.20".to_string(),
        format_fingerprint_ip(IpAddr::V6("2409:8a00:9999:0001::1".parse().unwrap())),
    ]);
    assert!(debounce.should_trigger_fingerprint(switched_prefix, t0 + Duration::from_secs(11)));
}

#[test]
fn offline_fallback_only_keeps_physical_interfaces_and_excludes_vpn() {
    let snapshot = InterfaceSnapshot {
        interfaces: vec![
            NetworkInterface {
                name: "Tailscale".to_string(),
                index: Some(20),
                kind: InterfaceKind::OverlayVpn,
                ipv4s: vec![],
                global_ipv6s: vec![],
                ula_ipv6s: vec!["fd7a:115c:a1e0::1".parse().unwrap()],
            },
            NetworkInterface {
                name: "vEthernet (WSL)".to_string(),
                index: Some(21),
                kind: InterfaceKind::ContainerBridge,
                ipv4s: vec![],
                global_ipv6s: vec![],
                ula_ipv6s: vec!["fd12:3456:789a::1".parse().unwrap()],
            },
            NetworkInterface {
                name: "Ethernet".to_string(),
                index: Some(4),
                kind: InterfaceKind::Physical,
                ipv4s: vec![Ipv4Addr::new(10, 0, 0, 2)],
                global_ipv6s: vec![],
                ula_ipv6s: vec!["fd99:8877:6655:4433::10".parse().unwrap()],
            },
        ],
        default_route_iface: None,
        default_route_kind: None,
        dropped_fake_tun_ips: Vec::new(),
        dropped_bridge_ifaces: Vec::new(),
    };
    let addrs = extract_isolated_physical_v6_fingerprints(&snapshot);
    assert_eq!(addrs, vec!["fd99:8877:6655:4433::/64"]);
}

#[test]
fn offline_fingerprint_suppresses_trigger_and_recovers_immediately() {
    let mut debounce = NetworkDebounce::new();
    let t0 = Instant::now();
    let online_v6 = NetworkFingerprint::from_addrs([format_fingerprint_ip(IpAddr::V6(
        Ipv6Addr::new(0x2001, 0xdb8, 1, 2, 0, 0, 0, 1),
    ))]);
    assert!(debounce.should_trigger_fingerprint(online_v6.clone(), t0));
    assert!(!debounce
        .should_trigger_fingerprint(NetworkFingerprint::default(), t0 + Duration::from_secs(1)));
    // 断网恢复即使仍在 3 秒冷却窗内也应立即放行
    assert!(debounce.should_trigger_fingerprint(online_v6, t0 + Duration::from_secs(2)));
}

/// 冷却窗刚过去一点点的时刻（`Duration` 的加法在常量里用不了，写成函数）。
fn after_cooldown(now: Instant) -> Instant {
    now + NETWORK_RECONNECT_COOLDOWN + Duration::from_secs(1)
}

#[test]
fn offline_never_triggers_and_first_online_does() {
    let now = Instant::now();
    let mut debounce = NetworkDebounce::new();
    assert!(debounce.should_trigger(true, now), "首次在线事件直接放行");
    assert!(
        !debounce.should_trigger(false, after_cooldown(now)),
        "断网绝不触发"
    );
}

#[test]
fn online_bursts_are_merged_within_the_cooldown() {
    let now = Instant::now();
    let mut debounce = NetworkDebounce::new();
    assert!(debounce.should_trigger(true, now), "第一次放行");
    // 同一轮的连发事件（冷却窗内）合并掉
    assert!(!debounce.should_trigger(true, now + Duration::from_millis(10)));
    assert!(!debounce.should_trigger(true, now + Duration::from_millis(2_999)));
    // 窗口过了才再放行
    assert!(
        debounce.should_trigger(true, after_cooldown(now)),
        "冷却窗过后放行"
    );
}

#[test]
fn recovering_from_offline_bypasses_the_cooldown() {
    let now = Instant::now();
    let mut debounce = NetworkDebounce::new();
    assert!(debounce.should_trigger(true, now));
    assert!(!debounce.should_trigger(true, now + Duration::from_millis(100)));
    // 掉线再恢复：哪怕冷却窗还没过也立刻放行（恢复联网首轮零等待）
    assert!(!debounce.should_trigger(false, now + Duration::from_millis(200)));
    assert!(
        debounce.should_trigger(true, now + Duration::from_millis(300)),
        "断网后恢复要绕过冷却窗"
    );
    // 恢复之后回到正常的冷却窗
    assert!(!debounce.should_trigger(true, now + Duration::from_millis(400)));
}

#[test]
fn cooldown_window_matches_macos() {
    assert_eq!(NETWORK_RECONNECT_COOLDOWN, Duration::from_secs(3));
}

#[test]
fn is_offline_tracks_offline_edge_without_storm() {
    let now = Instant::now();
    let mut debounce = NetworkDebounce::new();
    assert!(!debounce.is_offline());
    assert!(!debounce.should_trigger_fingerprint(NetworkFingerprint::default(), now));
    assert!(debounce.is_offline());
    // 再次离线保持 true（调用方可据此抑制 ProbeNow 风暴）
    assert!(!debounce.should_trigger_fingerprint(
        NetworkFingerprint::default(),
        now + Duration::from_millis(50)
    ));
    assert!(debounce.is_offline());
    // 恢复联网后清零
    assert!(debounce.should_trigger_fingerprint(
        NetworkFingerprint::from_addrs(["192.168.1.10"]),
        now + Duration::from_millis(100)
    ));
    assert!(!debounce.is_offline());
}

#[test]
fn ipv4_fingerprint_targets_are_deduplicated_and_equivalent() {
    assert_eq!(DEFAULT_IPV4_FINGERPRINT_TARGETS.len(), 4);
    let mut uniq = DEFAULT_IPV4_FINGERPRINT_TARGETS.to_vec();
    uniq.sort();
    uniq.dedup();
    assert_eq!(uniq.len(), DEFAULT_IPV4_FINGERPRINT_TARGETS.len());
    assert!(DEFAULT_IPV4_FINGERPRINT_TARGETS.contains(&"1.1.1.1:53".parse().unwrap()));
    assert!(DEFAULT_IPV4_FINGERPRINT_TARGETS.contains(&"8.8.8.8:53".parse().unwrap()));
    assert!(DEFAULT_IPV4_FINGERPRINT_TARGETS.contains(&"223.5.5.5:53".parse().unwrap()));
    assert!(DEFAULT_IPV4_FINGERPRINT_TARGETS.contains(&"192.0.2.1:9".parse().unwrap()));

    let fp = capture_network_fingerprint();
    let mut sorted = fp.addrs.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(fp.addrs, sorted);
}
