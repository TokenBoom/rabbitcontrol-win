use std::net::{Ipv4Addr, Ipv6Addr};

use rc_client_core::net_iface::LocalInterface;
use serde_json::json;

use super::*;

#[test]
fn response_debug_redacts_payload_values() {
    let resp = Response::ok(json!({
        "relay_token": "super-secret-relay-token",
        "punch_secret": "super-secret-punch",
    }));
    let dbg = format!("{resp:?}");
    assert!(!dbg.contains("super-secret-relay-token"));
    assert!(!dbg.contains("super-secret-punch"));
    assert!(dbg.contains("relay_token"));
}

#[test]
fn local_interface_dto_roundtrips_all_four_fields() {
    let iface = LocalInterface {
        name: "Ethernet".to_string(),
        index: Some(12),
        ipv4: Some(Ipv4Addr::new(192, 168, 1, 50)),
        ipv6: Some(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)),
    };
    let dto = LocalInterfaceDto::from(&iface);
    let json = serde_json::to_string(&dto).expect("serialize");
    let back: LocalInterface = serde_json::from_str::<LocalInterfaceDto>(&json)
        .expect("deserialize")
        .into();
    assert_eq!(back, iface);
}

#[test]
fn new_proxy_requests_serialize_and_deserialize() {
    let reqs = [
        Request::DrainSignalEvents { since_seq: 42 },
        Request::RequestConnect {
            request_id: 9,
            target_id: "123456789".to_string(),
            timeout_ms: 10_000,
            takeover: false,
            connection_mode: "control".to_string(),
        },
        Request::CancelConnect { request_id: 9 },
        Request::SendConnectCancel {
            session_id: "s-1".to_string(),
            target_id: "123456789".to_string(),
        },
        Request::RequestWol {
            target_id: "123456789".to_string(),
            timeout_ms: 5_000,
        },
        Request::ForceDisconnectRemote {
            target_id: "123456789".to_string(),
            controller_device_id: Some("987654321".to_string()),
            session_id: None,
        },
        Request::LookupLanAddrs {
            device_id: "123456789".to_string(),
        },
        Request::RotateTempCode,
        Request::ReloadAuthAndCerts { logout: false },
        Request::RefreshDeviceCert,
        Request::PrepareUpdateRestart,
        Request::Shutdown {
            session_switching: true,
        },
    ];
    for req in reqs {
        let wire = serde_json::to_string(&req).expect("encode");
        let parsed: Request = serde_json::from_str(&wire).expect("decode");
        assert_eq!(parsed, req);
    }
}
