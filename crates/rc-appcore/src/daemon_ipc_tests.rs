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
