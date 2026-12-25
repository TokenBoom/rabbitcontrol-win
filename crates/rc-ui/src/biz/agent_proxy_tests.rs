use super::*;

#[test]
fn proxy_view_records_deltas_and_filters_by_base_seq() {
    let mut view = AgentProxyView::default();
    view.record_drain(&SignalEventsDrain {
        signal_epoch: 1,
        latest_seq: 3,
        device_deltas: vec![
            DeviceStatusDelta {
                seq: 1,
                device_id: "111111111".to_string(),
                online: false,
                allow_remote_control: Some(false),
            },
            DeviceStatusDelta {
                seq: 3,
                device_id: "222222222".to_string(),
                online: true,
                allow_remote_control: Some(true),
            },
        ],
        control_state_deltas: vec![ControlStateDelta {
            seq: 2,
            device_id: "222222222".to_string(),
            controllers: Vec::new(),
        }],
        wol_deltas: vec![agent_ipc::WolStatusDelta {
            seq: 3,
            device_id: "222222222".to_string(),
            wol_capable: true,
        }],
        wol_capable_snapshot: std::collections::HashMap::from([("222222222".to_string(), true)]),
        power_deltas: vec![PowerCapabilityDelta {
            seq: 3,
            device_id: "222222222".to_string(),
            power_control_capable: true,
        }],
        power_capable_snapshot: std::collections::HashMap::from([("222222222".to_string(), true)]),
        power_status_deltas: Vec::new(),
        lan_codes: vec!["222222222".to_string()],
    });

    assert_eq!(view.events_seq, 3);
    let (dev, ctrl) = view.deltas_after(1);
    assert_eq!(dev.len(), 1);
    assert_eq!(dev[0].device_id, "222222222");
    assert_eq!(ctrl.len(), 1);
    assert_eq!(ctrl[0].seq, 2);
    let pwr = view.power_deltas_after(1);
    assert_eq!(pwr.len(), 1);
    assert!(pwr[0].power_control_capable);

    // 新信令代际必须清空旧增量缓存
    view.record_drain(&SignalEventsDrain {
        signal_epoch: 2,
        latest_seq: 1,
        device_deltas: vec![DeviceStatusDelta {
            seq: 1,
            device_id: "333333333".to_string(),
            online: true,
            allow_remote_control: None,
        }],
        control_state_deltas: Vec::new(),
        wol_deltas: Vec::new(),
        wol_capable_snapshot: std::collections::HashMap::new(),
        power_deltas: Vec::new(),
        power_capable_snapshot: std::collections::HashMap::new(),
        power_status_deltas: Vec::new(),
        lan_codes: Vec::new(),
    });
    assert_eq!(view.signal_epoch, 2);
    let (dev2, ctrl2) = view.deltas_after(0);
    assert_eq!(dev2.len(), 1);
    assert_eq!(dev2[0].device_id, "333333333");
    assert!(ctrl2.is_empty());
    assert!(view.power_deltas_after(0).is_empty());
}

#[test]
fn allocate_connect_request_id_is_nonzero_and_monotonic() {
    let mut view = AgentProxyView::default();
    let a = view.allocate_connect_request_id();
    let b = view.allocate_connect_request_id();
    assert_eq!(a, 1);
    assert_eq!(b, 2);
    assert_eq!(view.active_connect_request_id, Some(2));
}

#[test]
fn connection_mode_wire_matches_ipc_contract() {
    assert_eq!(connection_mode_wire(ConnectionMode::Auto), "auto");
    assert_eq!(connection_mode_wire(ConnectionMode::P2pOnly), "p2p_only");
    assert_eq!(connection_mode_wire(ConnectionMode::TcpRelay), "tcp_relay");
}

#[test]
fn parse_flattened_snapshot_and_drain_matches_ipc_server_wire_format() {
    let snap = AgentSnapshot {
        logged_in: true,
        signal_online: true,
        device_id: Some("123456789".to_string()),
        events_seq: 7,
        ..Default::default()
    };
    let resp = agent_ipc::Response::ok(serde_json::to_value(&snap).unwrap());
    let parsed = parse_snapshot_response(resp).expect("flattened snapshot should parse");
    assert_eq!(parsed.device_id.as_deref(), Some("123456789"));
    assert_eq!(parsed.events_seq, 7);

    let drain = SignalEventsDrain {
        signal_epoch: 3,
        latest_seq: 7,
        lan_codes: vec!["987654321".to_string()],
        ..Default::default()
    };
    let dresp = agent_ipc::Response::ok(serde_json::to_value(&drain).unwrap());
    let parsed_drain = parse_drain_response(dresp).expect("flattened drain should parse");
    assert_eq!(parsed_drain.signal_epoch, 3);
    assert_eq!(parsed_drain.lan_codes, vec!["987654321".to_string()]);
}
