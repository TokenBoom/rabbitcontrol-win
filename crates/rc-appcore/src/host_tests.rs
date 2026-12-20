use super::*;

fn controller(name: &str, id: &str, is_owner: bool, mode: &str) -> ActiveControllerSession {
    ActiveControllerSession {
        session_id: "s-1".into(),
        controller_device_id: id.into(),
        controller_device_name: name.into(),
        controller_os: "windows".into(),
        is_owner,
        mode: mode.into(),
        connected_at_ms: 0,
    }
}

#[test]
fn host_runtime_starts_idle() {
    let mut rt = HostRuntime::new();
    assert!(rt.handle.is_none());
    assert!(rt.poll().is_empty());
    // 没有被控服务时断开是空操作，不 panic
    assert!(!rt.disconnect_controller(None));
    rt.stop(); // 幂等
    assert!(!rt.session_active);
    assert!(rt.temp_code.is_empty());
    assert!(rt.controllers().is_empty());
}

#[test]
fn host_runtime_preserves_event_waker_across_reset_until_explicitly_cleared() {
    let mut rt = HostRuntime::new();
    rt.set_event_waker(Some(Arc::new(|| {})));
    rt.reset();
    assert!(rt.event_waker.is_some(), "reset() 不得清空 event_waker 槽");
    rt.set_event_waker(None);
    assert!(rt.event_waker.is_none());
}

#[test]
fn session_follows_the_authoritative_controller_list() {
    let mut rt = HostRuntime::new();
    // 连上：名单事件还没到，先按地址显示是谁
    rt.absorb(&HostUpdate::ClientConnected {
        remote_addr: "10.0.0.9:5000".into(),
    });
    assert!(rt.session_active);
    assert_eq!(rt.connected_peer.as_deref(), Some("10.0.0.9:5000"));
    // core 的名单：以控制端自己报的身份为准
    rt.absorb(&HostUpdate::ActiveControllersChanged {
        controllers: vec![controller("LUOXIAO-LT", "766745052", false, "watch_only")],
    });
    assert!(rt.session_active);
    assert_eq!(rt.controllers().len(), 1);
    assert_eq!(rt.connected_peer.as_deref(), Some("LUOXIAO-LT"));
    // 名单里只剩别的会话（按会话断开之后）：还在被控，显示换成剩下的那个
    rt.absorb(&HostUpdate::ActiveControllersChanged {
        controllers: vec![controller("OFFICE-PC", "123456789", true, "remote_control")],
    });
    assert_eq!(rt.connected_peer.as_deref(), Some("OFFICE-PC"));
    // core 收尾：先清名单，后报断开
    rt.absorb(&HostUpdate::ActiveControllersChanged {
        controllers: Vec::new(),
    });
    assert!(!rt.session_active);
    assert!(rt.connected_peer.is_none());
    rt.absorb(&HostUpdate::ClientDisconnected {
        reason: "控制端已断开".into(),
    });
    assert!(!rt.session_active);
}

#[test]
fn disconnect_notice_does_not_end_a_listed_session() {
    let mut rt = HostRuntime::new();
    rt.absorb(&HostUpdate::ActiveControllersChanged {
        controllers: vec![controller("OFFICE-PC", "123456789", true, "remote_control")],
    });
    // 名单没清就来了断开通知：说明结束的是别的会话，还在被控
    rt.absorb(&HostUpdate::ClientDisconnected {
        reason: "某个会话结束了".into(),
    });
    assert!(rt.session_active);
    assert_eq!(rt.connected_peer.as_deref(), Some("OFFICE-PC"));
    // 停止被控服务：名单一并清掉
    rt.absorb(&HostUpdate::Stopped);
    assert!(!rt.session_active);
    rt.reset();
    assert!(rt.controllers().is_empty());
}

#[test]
fn controller_labels_prefer_name_then_id() {
    let named = controller("  LUOXIAO-LT ", "766745052", true, "remote_control");
    assert_eq!(controller_label(&named), "LUOXIAO-LT");
    assert_eq!(controller_mode_label(&named.mode), "远程控制");
    // 没报设备名：退到设备码
    let unnamed = controller("", "766745052", false, "watch_only");
    assert_eq!(controller_label(&unnamed), "766745052");
    assert_eq!(controller_mode_label(&unnamed.mode), "仅观看");
    // 都没有：退到会话 ID
    let anonymous = controller("  ", "", false, "tools");
    assert_eq!(controller_label(&anonymous), "s-1");
    assert_eq!(controller_mode_label(&anonymous.mode), "仅工具");
}

#[test]
fn password_mode_distinguishes_temp_custom_and_approval_only() {
    assert_eq!(
        super::parse_host_password_mode(None),
        super::HostPasswordMode::TempCode
    );
    assert_eq!(
        super::parse_host_password_mode(Some("")),
        super::HostPasswordMode::ApprovalOnly
    );
    assert_eq!(
        super::parse_host_password_mode(Some("  ")),
        super::HostPasswordMode::ApprovalOnly
    );
    assert_eq!(
        super::parse_host_password_mode(Some("123456")),
        super::HostPasswordMode::Custom("123456".to_string())
    );

    let (temp_pw, temp_rotate, temp_display) = super::resolve_host_password_config(None);
    assert!(temp_pw.is_some() && !temp_pw.as_deref().unwrap().is_empty());
    assert!(temp_rotate);
    assert_eq!(temp_pw.as_deref(), Some(temp_display.as_str()));

    let (no_pw, no_rotate, no_display) = super::resolve_host_password_config(Some(String::new()));
    assert_eq!(no_pw, None);
    assert!(!no_rotate);
    assert!(no_display.is_empty());

    let (custom_pw, custom_rotate, custom_display) =
        super::resolve_host_password_config(Some("secret".to_string()));
    assert_eq!(custom_pw.as_deref(), Some("secret"));
    assert!(!custom_rotate);
    assert!(custom_display.is_empty());
}

#[test]
fn host_listen_addr_defaults_to_dual_stack_and_listening_updates_display_addr() {
    let addr = super::default_listen_addr();
    assert_eq!(addr.port(), super::HOST_PORT);

    let mut rt = HostRuntime::new();
    assert!(rt.advertising_target().is_none());
    rt.absorb(&HostUpdate::Listening {
        listen_addr: "[::]:19901".to_string(),
        display_addr: "[fd00::10]:19901".to_string(),
        backend: "dxgi".to_string(),
    });
    assert_eq!(rt.listen_port, Some(19901));
    assert_eq!(rt.display_addr.as_deref(), Some("[fd00::10]:19901"));
    rt.absorb(&HostUpdate::Stopped);
    assert!(rt.listen_port.is_none());
    assert!(rt.display_addr.is_none());
}
