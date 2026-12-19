use super::{create_sw_mf_guarded, register_all};
use rc_client_core::net_iface::{apply_outbound_interface, LocalInterface};
use rc_encode::{Codec, EncoderConfig};
use socket2::{Domain, Protocol, Type};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// 整条链路：core 的 `apply_outbound_interface` → 本平台注册的钩子 → 套接字选项。
///
/// 没注册钩子时 core 在 Windows 上返回 `Unsupported`，所以这一条通了就说明钩子挂上了、
/// IP 反查也对了。`register_all` 只登记、不探测显卡，没有 GPU 的 CI 上也能跑；
/// 套接字不绑定、不监听。
#[test]
fn core_reaches_the_windows_interface_binder() {
    register_all();
    let loopback = LocalInterface {
        name: "Software Loopback Interface 1".into(),
        // core 在 Windows 上拿不到索引（它解析 ipconfig 的输出，里面没有 ifindex），靠钩子按 IP 反查
        index: None,
        ipv4: Some(Ipv4Addr::LOCALHOST),
        ipv6: Some(Ipv6Addr::LOCALHOST),
    };
    for (is_ipv6, family) in [(false, Domain::IPV4), (true, Domain::IPV6)] {
        let known = rc_win32core::net::interface_index_for_ip(if is_ipv6 {
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        } else {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        });
        let (Some(_), Ok(socket)) = (
            known,
            socket2::Socket::new(family, Type::DGRAM, Some(Protocol::UDP)),
        ) else {
            continue; // IPv6 关着的机器跳过 v6 这一半
        };
        apply_outbound_interface(&socket, &loopback, is_ipv6)
            .expect("core 应当经钩子把套接字绑到回环网卡");
    }

    // 不属于任何网卡的地址：钩子报错，core 退回默认路由
    let nowhere = LocalInterface {
        name: "没有这块网卡".into(),
        index: None,
        ipv4: Some(Ipv4Addr::new(203, 0, 113, 250)),
        ipv6: None,
    };
    let socket =
        socket2::Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).expect("建套接字");
    let err = apply_outbound_interface(&socket, &nowhere, false)
        .expect_err("不存在的网卡应当报错，而不是悄悄成功");
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "{err}");
}

#[test]
fn sw_mf_fallback_rejects_non_h264_codecs() {
    for codec in [Codec::Hevc, Codec::Av1] {
        let cfg = EncoderConfig {
            codec,
            ..EncoderConfig::default()
        };
        let err = create_sw_mf_guarded(cfg, None)
            .err()
            .expect("non-H264 software MF fallback must be rejected");
        assert!(
            err.to_string().contains("仅允许 H.264"),
            "unexpected error for {codec:?}: {err}"
        );
    }
}
