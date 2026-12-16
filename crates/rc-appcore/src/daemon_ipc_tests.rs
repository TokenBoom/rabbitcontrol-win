use super::*;

#[test]
fn parse_send_sas_reply_handles_triggered_throttled_and_errors() {
    assert_eq!(
        parse_send_sas_reply(r#"{"ok":true,"triggered":true}"#),
        Ok(true)
    );
    assert_eq!(
        parse_send_sas_reply(r#"{"ok":true,"triggered":false}"#),
        Ok(false)
    );
    assert_eq!(parse_send_sas_reply(r#"{"ok":true}"#), Ok(true));
    assert_eq!(
        parse_send_sas_reply(r#"{"ok":false,"error":"unauthorized"}"#),
        Err("unauthorized".to_string())
    );
    assert!(parse_send_sas_reply("not-json").is_err());
}

#[test]
fn parse_install_update_reply_handles_ok_and_errors() {
    assert_eq!(
        parse_install_update_reply(r#"{"ok":true,"data":"{}"}"#),
        Ok(())
    );
    assert_eq!(
        parse_install_update_reply(r#"{"ok":false,"error":"pe version downgrade"}"#),
        Err("pe version downgrade".to_string())
    );
    assert!(parse_install_update_reply("not-json").is_err());
    assert!(parse_install_update_reply("[]").is_err());
}

#[test]
fn service_prefs_maps_to_clean_app_prefs_without_user_paths_or_lock_hashes() {
    let mut prefs = rc_client_core::app_prefs::AppPrefs {
        allow_remote_assist: true,
        custom_host_password: Some("fixed-secret".to_string()),
        file_transfer_dir: Some(r"C:\Users\Alice\Downloads".to_string()),
        upnp_enabled: false,
        debug_log_enabled: true,
        allow_assist_file_transfer: true,
        allow_wol: true,
        ..Default::default()
    };
    prefs.proxy.mode = rc_client_core::proxy::ProxyMode::System;

    let resolved = rc_client_core::proxy::ProxyConfig {
        mode: rc_client_core::proxy::ProxyMode::Manual,
        protocol: Some(rc_client_core::proxy::ProxyProtocol::Http),
        host: "127.0.0.1".to_string(),
        port: 7890,
        username: None,
        password: None,
    };
    let sp = ServicePrefs::from_app_prefs(&prefs, Some(resolved.clone()));
    let debug_str = format!("{sp:?}");
    assert!(!debug_str.contains("fixed-secret"));

    let clean = sp.to_clean_app_prefs();
    assert!(clean.allow_remote_assist);
    assert_eq!(clean.custom_host_password.as_deref(), Some("fixed-secret"));
    assert_eq!(clean.proxy, resolved);
    assert!(!clean.upnp_enabled);
    assert!(clean.debug_log_enabled);
    assert!(clean.allow_assist_file_transfer);
    assert_eq!(clean.file_transfer_dir, None);
    assert!(!clean.allow_wol);
}

#[test]
fn sanitized_auth_session_strips_refresh_token_and_redacts_debug() {
    let stored = rc_client_core::auth_client::StoredAuthSession {
        user_id: "u1".to_string(),
        email: "a@b.com".to_string(),
        display_name: "Alice".to_string(),
        role: "user".to_string(),
        access_token: "secret-access-token".to_string(),
        access_expires_at_unix_sec: 123456,
        refresh_token: "secret-refresh-token".to_string(),
        must_change_password: false,
        server_host: "ctrl.example.com".to_string(),
        api_port: 21118,
    };
    let sanitized =
        SanitizedAuthSession::from_stored(&stored, 3, Some("aa".into()), Some("123456789".into()));
    let dbg = format!("{sanitized:?}");
    assert!(!dbg.contains("secret-access-token"));
    assert!(!dbg.contains("secret-refresh-token"));

    let mem = sanitized.into_memory_stored_session();
    assert!(mem.refresh_token.is_empty());
    assert_eq!(mem.access_token, "secret-access-token");
}

#[test]
fn daemon_auth_error_handoff_and_stopping_use_network_transient_display() {
    let h = DaemonAuthError::from_wire(Some("handoff_in_progress"), "handoff");
    assert_eq!(h, DaemonAuthError::HandoffInProgress);
    assert!(h.to_string().contains("网络暂不可达"));

    let s = DaemonAuthError::from_wire(Some("stopping"), "stopping");
    assert_eq!(s, DaemonAuthError::Stopping);
    assert!(s.to_string().contains("网络暂不可达"));
}

#[test]
fn unsupported_vdd_op_error_matches_only_exact_unknown_variant() {
    let legacy_status = DaemonAuthError::Other(
        "请求解析失败：unknown variant `vdd-status`, expected one of `ping`, `status`".to_string(),
    );
    assert!(is_unsupported_vdd_op_error(&legacy_status, "vdd-status"));
    assert!(!is_unsupported_vdd_op_error(
        &legacy_status,
        "vdd-plug-slot"
    ));

    let legacy_install = DaemonAuthError::Other(
        "请求解析失败：unknown variant `vdd-install-driver`, expected one of ...".to_string(),
    );
    assert!(is_unsupported_vdd_op_error(
        &legacy_install,
        "vdd-install-driver"
    ));

    // 异目录鉴权拒绝、管道超时、未运行与普通业务错误绝不可误判为旧版 daemon 回退。
    let denied = DaemonAuthError::Denied("仅限同目录受控进程访问守护认证接口".to_string());
    assert!(!is_unsupported_vdd_op_error(&denied, "vdd-status"));
    let timeout = DaemonAuthError::Network("守护服务读取超时".to_string());
    assert!(!is_unsupported_vdd_op_error(&timeout, "vdd-status"));
    assert!(!is_unsupported_vdd_op_error(
        &DaemonAuthError::NotRunning,
        "vdd-status"
    ));
    let generic = DaemonAuthError::Other("未知驱动错误".to_string());
    assert!(!is_unsupported_vdd_op_error(&generic, "vdd-status"));
}

#[test]
fn map_vdd_helpers_preserve_single_point_arbitration_and_block_legacy_setup_fallback() {
    let legacy_status = DaemonAuthError::Other(
        "请求解析失败：unknown variant `vdd-status`, expected one of `ping`".to_string(),
    );
    assert_eq!(
        map_vdd_status_outcome(Err(legacy_status)),
        VddProbeOutcome::LegacyUnsupported
    );
    assert_eq!(
        map_vdd_status_outcome(Err(DaemonAuthError::NotRunning)),
        VddProbeOutcome::NotRunning
    );

    let legacy_plug = DaemonAuthError::Other(
        "请求解析失败：unknown variant `vdd-plug-slot`, expected one of `ping`".to_string(),
    );
    assert!(map_vdd_slot_op_result::<()>("vdd-plug-slot", Err(legacy_plug)).is_none());

    // v0.2.30 守护进程不支持 vdd-install-driver / vdd-uninstall-driver 时严禁回退 None，必须显式报错。
    let legacy_install = DaemonAuthError::Other(
        "请求解析失败：unknown variant `vdd-install-driver`, expected one of `vdd-status`"
            .to_string(),
    );
    let install_res = map_vdd_driver_setup_result::<()>("vdd-install-driver", Err(legacy_install));
    assert!(matches!(install_res, Some(Err(ref msg)) if msg.contains("升级或重启后台服务")));
    assert!(map_vdd_driver_setup_result::<()>(
        "vdd-uninstall-driver",
        Err(DaemonAuthError::NotRunning)
    )
    .is_none());

    // Denied 与 Network 严禁回退本地（返回 Error / Some(Err(..))）。
    let denied = DaemonAuthError::Denied("异目录拒绝".to_string());
    assert!(matches!(
        map_vdd_slot_op_result::<()>("vdd-plug-slot", Err(denied.clone())),
        Some(Err(_))
    ));
    assert!(matches!(
        map_vdd_status_outcome(Err(denied)),
        VddProbeOutcome::Error(_)
    ));
    let timeout = DaemonAuthError::Network("超时".to_string());
    assert!(matches!(
        map_vdd_status_outcome(Err(timeout)),
        VddProbeOutcome::Error(_)
    ));
}
