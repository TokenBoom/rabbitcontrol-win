use super::*;

#[test]
fn request_roundtrip_all_ops() {
    for (frame, expect) in [
        (r#"{"op":"ping"}"#, Request::Ping),
        (r#"{"op":"send-sas"}"#, Request::SendSas),
        (r#"{"op":"status"}"#, Request::Status),
        (r#"{"op":"stop-daemon"}"#, Request::StopDaemon),
        (r#"{"op":"standdown"}"#, Request::Standdown),
        (r#"{"op":"resume"}"#, Request::Resume),
        (
            r#"{"op":"install-update","package_path":"C:\\Temp\\a.exe","expected_sha256":"abcd","target_version":"0.2.20"}"#,
            Request::InstallUpdate {
                package_path: r"C:\Temp\a.exe".to_string(),
                expected_sha256: "abcd".to_string(),
                target_version: "0.2.20".to_string(),
            },
        ),
        (r#"{"op":"vdd-status"}"#, Request::VddStatus),
        (r#"{"op":"vdd-plug-slot"}"#, Request::VddPlugSlot),
        (
            r#"{"op":"vdd-unplug-slot","slot":2}"#,
            Request::VddUnplugSlot { slot: 2 },
        ),
        (
            r#"{"op":"vdd-unplug-all-owned"}"#,
            Request::VddUnplugAllOwned,
        ),
        (
            r#"{"op":"vdd-install-driver","installer_path":"C:\\Users\\Alice\\VddStage\\parsec.exe"}"#,
            Request::VddInstallDriver {
                installer_path: r"C:\Users\Alice\VddStage\parsec.exe".to_string(),
            },
        ),
        (
            r#"{"op":"vdd-uninstall-driver"}"#,
            Request::VddUninstallDriver,
        ),
    ] {
        assert_eq!(parse_request(frame).expect(frame), expect);
    }
    // 已废除的 Session 0 inject 必须被拒绝
    assert!(parse_request(r#"{"op":"inject","payload":"AA=="}"#).is_err());
}

#[test]
fn request_rejects_garbage() {
    assert!(parse_request("").is_err());
    assert!(parse_request("not json").is_err());
    assert!(parse_request(r#"{"op":"unknown"}"#).is_err());
}

fn caller(session_id: u32, sid: &[u8], elevated: bool, same_dir_allowed: bool) -> CallerIdentity {
    CallerIdentity {
        pid: 4242,
        session_id,
        sid: sid.to_vec(),
        elevated,
        is_system: false,
        is_admin: elevated,
        at_least_medium: true,
        same_dir_allowed,
        same_dir_gui: same_dir_allowed,
        same_dir_daemon: false,
        same_dir_ctl: false,
    }
}

#[test]
fn ctl_client_has_strict_least_privilege_on_daemon_ipc() {
    let owner_sid = b"S-1-5-21-owner";
    let mut ctl = caller(1, owner_sid, false, false);
    ctl.same_dir_ctl = true;

    // Allowed ONLY on BindingStatus + EnsureAccessToken + GetPublicDeviceCert (for owner).
    assert!(authorize_with_owner(
        &Request::BindingStatus,
        Some(&ctl),
        Some((1, owner_sid)),
        Some(owner_sid)
    )
    .is_ok());
    assert!(authorize_with_owner(
        &Request::EnsureAccessToken {
            failed_access_token: None
        },
        Some(&ctl),
        Some((1, owner_sid)),
        Some(owner_sid),
    )
    .is_ok());
    assert!(authorize_with_owner(
        &Request::GetPublicDeviceCert,
        Some(&ctl),
        Some((1, owner_sid)),
        Some(owner_sid),
    )
    .is_ok());

    // Non-owner ctl MUST be denied EnsureAccessToken / GetPublicDeviceCert.
    assert!(authorize_with_owner(
        &Request::EnsureAccessToken {
            failed_access_token: None
        },
        Some(&ctl),
        Some((1, owner_sid)),
        Some(b"S-1-5-21-other"),
    )
    .is_err());

    // High-privilege ops MUST be denied to rcctl.exe!
    assert!(authorize_with_owner(
        &Request::SendSas,
        Some(&ctl),
        Some((1, owner_sid)),
        Some(owner_sid)
    )
    .is_err());
    assert!(authorize_with_owner(
        &Request::VddStatus,
        Some(&ctl),
        Some((1, owner_sid)),
        Some(owner_sid)
    )
    .is_err());
    assert!(authorize_with_owner(
        &Request::VddPlugSlot,
        Some(&ctl),
        Some((1, owner_sid)),
        Some(owner_sid)
    )
    .is_err());
    assert!(authorize_with_owner(
        &Request::RevokeServiceAuth {
            notify_remote: false,
            expected_auth_epoch: None
        },
        Some(&ctl),
        Some((1, owner_sid)),
        Some(owner_sid),
    )
    .is_err());
}

#[test]
fn interactive_ops_need_an_identified_interactive_caller() {
    let user = caller(1, b"S-1-5-21-a", false, true);
    assert!(authorize(&Request::Ping, Some(&user), None).is_ok());
    assert!(authorize(&Request::Standdown, Some(&user), None).is_ok());
    assert!(authorize(&Request::Resume, Some(&user), None).is_ok());
    assert!(authorize(&Request::Ping, None, None).is_err());
    assert!(authorize(&Request::Standdown, None, None).is_err());

    let mut low = caller(1, b"S-1-5-21-a", false, true);
    low.at_least_medium = false;
    assert!(authorize(&Request::Ping, Some(&low), None).is_err());

    let service = caller(0, b"S-1-5-18", false, false);
    assert!(authorize(&Request::Ping, Some(&service), None).is_err());
    let mut system = caller(0, b"S-1-5-18", true, false);
    system.is_system = true;
    assert!(authorize(&Request::Ping, Some(&system), None).is_ok());
}

#[test]
fn send_sas_requires_same_dir_console_user_or_admin() {
    let console = (1u32, &b"S-1-5-21-a"[..]);
    let owner_allowed = caller(1, b"S-1-5-21-a", false, true);
    assert!(authorize(&Request::SendSas, Some(&owner_allowed), Some(console)).is_ok());

    // 同用户但非白名单进程（如 PowerShell / rc-cli.exe）必须被拒绝
    let owner_other_exe = caller(1, b"S-1-5-21-a", false, false);
    assert!(authorize(&Request::SendSas, Some(&owner_other_exe), Some(console)).is_err());

    // 管理员可放行
    let admin = caller(1, b"S-1-5-21-b", true, false);
    assert!(authorize(&Request::SendSas, Some(&admin), Some(console)).is_ok());

    // 其他会话或无活跃控制台被拒
    let other_session = caller(2, b"S-1-5-21-a", false, true);
    assert!(authorize(&Request::SendSas, Some(&other_session), Some(console)).is_err());
    assert!(authorize(&Request::SendSas, Some(&owner_allowed), None).is_err());

    let upd_req = Request::InstallUpdate {
        package_path: r"C:\Temp\setup.exe".to_string(),
        expected_sha256: "a".repeat(64),
        target_version: "0.2.20".to_string(),
    };
    assert!(authorize(&upd_req, Some(&owner_allowed), Some(console)).is_ok());
    assert!(authorize(&upd_req, Some(&owner_other_exe), Some(console)).is_err());
    assert!(authorize(&upd_req, Some(&admin), Some(console)).is_ok());
    assert!(authorize(&upd_req, Some(&other_session), Some(console)).is_err());
}

#[test]
fn stopping_the_service_needs_elevation() {
    let user = caller(1, b"S-1-5-21-a", false, true);
    assert!(authorize(&Request::StopDaemon, Some(&user), None).is_err());
    let admin = caller(1, b"S-1-5-21-a", true, false);
    assert!(authorize(&Request::StopDaemon, Some(&admin), None).is_ok());
}

#[test]
fn response_frame_roundtrip() {
    let response = Response::ok_json("{\"version\":\"0.1.0\"}".to_string());
    let frame = render_response(&response);
    let parsed: Response = serde_json::from_str(&frame).expect("回读");
    assert_eq!(parsed, response);

    let sas_ok = render_response(&Response::ok_sas(true));
    assert_eq!(
        rc_appcore::daemon_ipc::parse_send_sas_reply(&sas_ok),
        Ok(true)
    );
    let sas_throttled = render_response(&Response::ok_sas(false));
    assert_eq!(
        rc_appcore::daemon_ipc::parse_send_sas_reply(&sas_throttled),
        Ok(false)
    );

    let err = Response::err("boom");
    let frame = render_response(&err);
    assert!(frame.contains("\"error\":\"boom\""));
}

#[test]
fn new_auth_ops_redact_debug_and_enforce_owner_and_same_dir() {
    let pw_req = Request::ChangePassword {
        current_password: "old-secret-password".to_string(),
        new_password: "new-secret-password".to_string(),
    };
    let req_dbg = format!("{pw_req:?}");
    assert_eq!(req_dbg, "Request(change-password)");
    assert!(!req_dbg.contains("secret"));

    let resp = Response::ok_json(r#"{"access_token":"top-secret-jwt"}"#.to_string());
    let resp_dbg = format!("{resp:?}");
    assert!(!resp_dbg.contains("top-secret-jwt"));

    let console = (1u32, &b"S-1-5-21-a"[..]);
    let owner = caller(1, b"S-1-5-21-a", false, true);
    let other = caller(1, b"S-1-5-21-b", false, true);
    let non_allowed = caller(1, b"S-1-5-21-a", false, false);
    let mut system_agent = caller(1, b"S-1-5-18", true, true);
    system_agent.is_system = true;

    let ensure_req = Request::EnsureAccessToken {
        failed_access_token: None,
    };
    assert!(authorize_with_owner(
        &ensure_req,
        Some(&owner),
        Some(console),
        Some(b"S-1-5-21-a")
    )
    .is_ok());
    assert!(authorize_with_owner(
        &ensure_req,
        Some(&system_agent),
        Some(console),
        Some(b"S-1-5-21-a")
    )
    .is_ok());
    assert!(authorize_with_owner(
        &ensure_req,
        Some(&other),
        Some(console),
        Some(b"S-1-5-21-a")
    )
    .is_err());
    assert!(authorize_with_owner(
        &ensure_req,
        Some(&non_allowed),
        Some(console),
        Some(b"S-1-5-21-a")
    )
    .is_err());

    // BeginHandoffToUser 仅放行活跃控制台上的 owner 本人
    assert!(authorize_with_owner(
        &Request::BeginHandoffToUser,
        Some(&owner),
        Some(console),
        Some(b"S-1-5-21-a")
    )
    .is_ok());
    let rdp_owner = caller(2, b"S-1-5-21-a", false, true);
    assert!(authorize_with_owner(
        &Request::BeginHandoffToUser,
        Some(&rdp_owner),
        Some(console),
        Some(b"S-1-5-21-a")
    )
    .is_err());
    // PrepareUserTakeover 放行同用户 RDP
    assert!(authorize_with_owner(
        &Request::PrepareUserTakeover,
        Some(&rdp_owner),
        Some(console),
        Some(b"S-1-5-21-a")
    )
    .is_ok());

    // VDD 接口严格仅放行同目录受控进程的交互用户或 SYSTEM
    for vdd_req in [
        Request::VddStatus,
        Request::VddPlugSlot,
        Request::VddUnplugSlot { slot: 0 },
        Request::VddUnplugAllOwned,
    ] {
        assert!(authorize_with_owner(&vdd_req, Some(&owner), Some(console), None).is_ok());
        assert!(authorize_with_owner(&vdd_req, Some(&system_agent), Some(console), None).is_ok());
        assert!(authorize_with_owner(&vdd_req, Some(&non_allowed), Some(console), None).is_err());
    }

    // 驱动安装与卸载严格仅放行本机主界面 rabbitcontrol-win.exe（活跃控制台或提权管理员），
    // 明确拒绝面对网络的 rc-host-agent.exe（即使提权或 SYSTEM）、其他非白名单进程与非管理员 RDP 会话。
    let mut host_agent_console = caller(1, b"S-1-5-21-a", true, true);
    host_agent_console.same_dir_gui = false;
    let mut host_agent_system = system_agent.clone();
    host_agent_system.same_dir_gui = false;
    let gui_console = caller(1, b"S-1-5-21-a", false, true);
    let gui_rdp_non_admin = caller(2, b"S-1-5-21-a", false, true);
    let gui_rdp_admin = caller(2, b"S-1-5-21-a", true, true);

    for drv_req in [
        Request::VddInstallDriver {
            installer_path: r"C:\Users\a\AppData\Local\RabbitControl\VddStage\vdd.exe".to_string(),
        },
        Request::VddUninstallDriver,
    ] {
        assert!(authorize_with_owner(&drv_req, Some(&gui_console), Some(console), None).is_ok());
        assert!(authorize_with_owner(&drv_req, Some(&gui_rdp_admin), Some(console), None).is_ok());
        assert!(
            authorize_with_owner(&drv_req, Some(&host_agent_console), Some(console), None).is_err()
        );
        assert!(
            authorize_with_owner(&drv_req, Some(&host_agent_system), Some(console), None).is_err()
        );
        assert!(
            authorize_with_owner(&drv_req, Some(&gui_rdp_non_admin), Some(console), None).is_err()
        );
        assert!(authorize_with_owner(&drv_req, Some(&non_allowed), Some(console), None).is_err());
    }
}
