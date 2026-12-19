#![deny(unsafe_code)]

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use rc_appcore::agent_ipc::{LocalInterfaceDto, Request, Response};
use rc_appcore::signaling_proxy::WinAgentIpcSignalingProxy;
use rc_client_core::debug_log::P2pFailCause;
use rc_client_core::net_iface::LocalInterface;
use rc_client_core::session_bridge::SessionSignalingProxy;
use rc_client_core::signal_client::TcpPunchCoordIncoming;
use rc_client_core::tcp_p2p::{TcpProbeError, TcpProbeOutcome};
use serde_json::json;

#[test]
fn signaling_proxy_ipc_wire_types_round_trip_without_response_field_collision() {
    let iface = LocalInterface {
        name: "Ethernet0".to_string(),
        index: Some(7),
        ipv4: Some(Ipv4Addr::new(192, 168, 10, 5)),
        ipv6: None,
    };

    // 1. Request 序列化往返
    let probe_req = Request::ProbeTcpExternalAddr {
        outbound_iface: Some(LocalInterfaceDto::from(&iface)),
        timeout_ms: 2_500,
    };
    let wire = serde_json::to_string(&probe_req).expect("serialize probe req");
    let decoded: Request = serde_json::from_str(&wire).expect("deserialize probe req");
    assert_eq!(decoded, probe_req);

    let coord_req = Request::ExchangeTcpPunchCoord {
        target_id: "123456789".to_string(),
        session_id: "sess-win-1".to_string(),
        public_tcp_addrs: vec!["203.0.113.8:50000".to_string()],
        lan_tcp_addrs: vec!["192.168.10.5:50000".to_string()],
        nonce: Some("nonce-1".to_string()),
        timeout_ms: 4_000,
    };
    let wire = serde_json::to_string(&coord_req).expect("serialize coord req");
    let decoded: Request = serde_json::from_str(&wire).expect("deserialize coord req");
    assert_eq!(decoded, coord_req);

    // 2. Response::ok({ "probe_error": ... }) 绝不与顶层 Response.error: Option<String> 冲突
    let probe_err = TcpProbeError {
        cause: P2pFailCause::TcpProbeFailed,
        message: "probe timeout".to_string(),
    };
    let err_resp_wire =
        serde_json::to_string(&Response::ok(json!({ "probe_error": probe_err }))).unwrap();
    let err_resp: Response = serde_json::from_str(&err_resp_wire).expect("deserialize probe_error");
    assert!(err_resp.ok);
    assert!(err_resp.error.is_none());
    let parsed_err: TcpProbeError = err_resp
        .get("probe_error")
        .expect("probe_error must deserialize cleanly");
    assert_eq!(parsed_err.cause, P2pFailCause::TcpProbeFailed);
    assert_eq!(parsed_err.message, "probe timeout");

    // 3. TcpProbeOutcome 与 TcpPunchCoordIncoming 往返
    let outcome = TcpProbeOutcome {
        local_tcp_port: 50123,
        observed_tcp_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9)), 50123),
        secondary_observed_tcp_addr: None,
        rtt_ms: 14,
    };
    let out_wire = serde_json::to_string(&Response::ok(json!({ "outcome": outcome }))).unwrap();
    let out_resp: Response = serde_json::from_str(&out_wire).unwrap();
    let parsed_out: TcpProbeOutcome = out_resp.get("outcome").expect("outcome");
    assert_eq!(parsed_out.local_tcp_port, 50123);
    assert_eq!(parsed_out.rtt_ms, 14);

    let coord = TcpPunchCoordIncoming {
        session_id: "sess-win-1".to_string(),
        role: "client".to_string(),
        peer_id: "123456789".to_string(),
        peer_public_tcp_addrs: vec!["198.51.100.2:40000".to_string()],
        peer_lan_tcp_addrs: vec![],
        punch_secret: "0123456789abcdef0123456789abcdef".to_string(),
        start_after_ms: Some(20),
        nonce: Some("nonce-1".to_string()),
        received_at: Instant::now(),
    };
    let coord_wire = serde_json::to_string(&Response::ok(json!({ "coord": coord }))).unwrap();
    let coord_resp: Response = serde_json::from_str(&coord_wire).unwrap();
    let parsed_coord: TcpPunchCoordIncoming = coord_resp.get("coord").expect("coord");
    assert_eq!(parsed_coord.session_id, "sess-win-1");
    assert_eq!(parsed_coord.nonce.as_deref(), Some("nonce-1"));
}

#[test]
fn signaling_proxy_short_circuits_on_cancel_and_zero_timeout() {
    let proxy = WinAgentIpcSignalingProxy::with_pipe(r"\\.\pipe\rc-nonexistent-test-pipe");
    let cancel = AtomicBool::new(true);

    let err = proxy
        .probe_tcp_external_addr(None, Duration::from_secs(1), &cancel)
        .expect_err("cancelled probe must short-circuit");
    assert_eq!(err.cause, P2pFailCause::CancelledByUser);

    assert!(proxy
        .exchange_tcp_punch_coord(
            "123456789",
            "s-1",
            vec![],
            vec![],
            None,
            Duration::from_secs(1),
            &cancel,
        )
        .is_err());

    let not_cancelled = AtomicBool::new(false);
    let err = proxy
        .probe_tcp_external_addr(None, Duration::ZERO, &not_cancelled)
        .expect_err("zero timeout probe must short-circuit");
    assert_eq!(err.cause, P2pFailCause::TcpProbeFailed);

    assert!(proxy.request_relay("123456789", Duration::ZERO).is_err());
}
