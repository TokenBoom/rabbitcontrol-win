use super::*;
use crate::auth_service::PreloginBindingSnapshot;
use rc_win32core::session_probe::ConsoleSessionProbe;
use std::path::Path;

fn sample_binding(owner_sid: &[u8], eligible: bool) -> PreloginBindingSnapshot {
    PreloginBindingSnapshot {
        owner_sid_bytes: owner_sid.to_vec(),
        owner_sid_str: "S-1-5-21-1001".to_string(),
        device_id: "123456789".to_string(),
        eligible,
    }
}

#[test]
fn restart_backoff_uses_fast_retry_then_steady_ladder_and_resets_after_healthy_uptime() {
    let t0 = Instant::now();
    let mut b = RestartBackoff::new(t0);
    assert!(b.can_spawn(t0));

    b.record_exit_or_failure(t0 + Duration::from_secs(1), Some(Duration::from_secs(1)));
    assert_eq!(
        b.wait_duration(t0 + Duration::from_secs(1)),
        Some(Duration::from_millis(500))
    );

    let t_steady = t0 + Duration::from_secs(35);
    for expected in [1u64, 2, 5, 15, 15] {
        b.record_exit_or_failure(t_steady, Some(Duration::from_secs(2)));
        assert_eq!(
            b.wait_duration(t_steady),
            Some(Duration::from_secs(expected))
        );
    }

    b.record_exit_or_failure(t_steady, Some(Duration::from_secs(30)));
    assert!(b.can_spawn(t_steady));
    assert_eq!(b.wait_duration(t_steady), None);

    b.record_exit_or_failure(t_steady, None);
    assert_eq!(b.wait_duration(t_steady), Some(Duration::from_secs(1)));

    b.trigger_fast_window(t_steady);
    assert!(b.can_spawn(t_steady));
}

#[test]
fn helper_kernel_object_names_include_session_id() {
    assert_eq!(
        helper_stop_event_name(1),
        r"Global\RabbitControlDesktopHelperStop-s1"
    );
    assert_eq!(
        helper_mutex_name(2),
        r"Global\RabbitControlDesktopHelper-s2"
    );
}

#[test]
fn console_state_truth_table_covers_all_transitions() {
    let owner = b"owner-sid";
    let other = b"other-sid";
    let eligible_binding = sample_binding(owner, true);
    let disabled_binding = sample_binding(owner, false);

    // 1. ManualStop 压倒一切
    assert_eq!(
        decide_supervisor_target(
            true,
            Some(1),
            &ConsoleSessionProbe::PreLogin { session_id: 1 },
            Some(&eligible_binding),
            false,
        ),
        SupervisorTarget::Standdown
    );

    // 2. 无控制台
    assert_eq!(
        decide_supervisor_target(
            false,
            None,
            &ConsoleSessionProbe::TransientUnknown,
            Some(&eligible_binding),
            false,
        ),
        SupervisorTarget::NoConsole
    );

    // 3. 瞬态查询未知：保持原状绝不误判为无人登录
    assert_eq!(
        decide_supervisor_target(
            false,
            Some(1),
            &ConsoleSessionProbe::TransientUnknown,
            Some(&eligible_binding),
            false,
        ),
        SupervisorTarget::TransientHold { session_id: 1 }
    );

    // 4. 登录前 + 绑定有效 + 机主未在其他 RDP 会话登录 -> 拉起登录前代理
    assert_eq!(
        decide_supervisor_target(
            false,
            Some(1),
            &ConsoleSessionProbe::PreLogin { session_id: 1 },
            Some(&eligible_binding),
            false,
        ),
        SupervisorTarget::PreLoginActive { session_id: 1 }
    );

    // 5. 登录前 + 机主已在 RDP 登录中 -> 被动待命（防止物理台登录前代理与 RDP 互踢）
    assert_eq!(
        decide_supervisor_target(
            false,
            Some(1),
            &ConsoleSessionProbe::PreLogin { session_id: 1 },
            Some(&eligible_binding),
            true,
        ),
        SupervisorTarget::PreLoginStandby
    );

    // 6. 登录前 + 未绑定或 host_enabled=false -> 待命
    assert_eq!(
        decide_supervisor_target(
            false,
            Some(1),
            &ConsoleSessionProbe::PreLogin { session_id: 1 },
            None,
            false,
        ),
        SupervisorTarget::PreLoginStandby
    );
    assert_eq!(
        decide_supervisor_target(
            false,
            Some(1),
            &ConsoleSessionProbe::PreLogin { session_id: 1 },
            Some(&disabled_binding),
            false,
        ),
        SupervisorTarget::PreLoginStandby
    );

    // 7. 已登录且为绑定机主 -> UserSession(is_owner_or_unbound=true)
    assert_eq!(
        decide_supervisor_target(
            false,
            Some(1),
            &ConsoleSessionProbe::LoggedIn {
                session_id: 1,
                user_sid: owner.to_vec(),
            },
            Some(&eligible_binding),
            false,
        ),
        SupervisorTarget::UserSession {
            session_id: 1,
            user_sid: owner.to_vec(),
            is_owner_or_unbound: true,
        }
    );

    // 8. 已登录且为未绑定态 -> UserSession(is_owner_or_unbound=true)
    assert_eq!(
        decide_supervisor_target(
            false,
            Some(1),
            &ConsoleSessionProbe::LoggedIn {
                session_id: 1,
                user_sid: other.to_vec(),
            },
            None,
            false,
        ),
        SupervisorTarget::UserSession {
            session_id: 1,
            user_sid: other.to_vec(),
            is_owner_or_unbound: true,
        }
    );

    // 9. 已登录但为非绑定他人 -> UserSession(is_owner_or_unbound=false)
    let other_target = decide_supervisor_target(
        false,
        Some(2),
        &ConsoleSessionProbe::LoggedIn {
            session_id: 2,
            user_sid: other.to_vec(),
        },
        Some(&eligible_binding),
        false,
    );
    assert_eq!(
        other_target,
        SupervisorTarget::UserSession {
            session_id: 2,
            user_sid: other.to_vec(),
            is_owner_or_unbound: false,
        }
    );
    assert_eq!(other_target.mode_str(), "other-user");
}

#[test]
fn prelogin_env_block_is_sorted_minimal_and_has_no_userprofile() {
    let block = spawn::build_prelogin_env_block(
        Path::new(r"C:\ProgramData\RabbitControl\service-config"),
        Path::new(r"C:\ProgramData\RabbitControl\service-cache"),
        r"C:\ProgramData",
        r"C:\Windows",
        "C:",
        "TEST-PC",
    );
    assert!(block.ends_with(&[0, 0]), "Unicode 环境块必须以双 NUL 结尾");
    let decoded = String::from_utf16(&block[..block.len() - 2]).unwrap();
    let entries: Vec<&str> = decoded.split('\0').collect();
    assert_eq!(entries.len(), 12);

    let keys: Vec<String> = entries
        .iter()
        .map(|e| e.split_once('=').unwrap().0.to_ascii_uppercase())
        .collect();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(keys, sorted, "Win32 要求环境块按键名不区分大小写升序排列");
    assert!(
        !keys.iter().any(|k| k == "USERPROFILE" || k == "APPDATA"),
        "登录前最小环境块绝不得包含 USERPROFILE / APPDATA"
    );
    assert!(entries.contains(&r"RC_CONFIG_DIR=C:\ProgramData\RabbitControl\service-config"));
    assert!(entries.contains(&"COMPUTERNAME=TEST-PC"));
}

#[test]
fn notify_user_agent_cert_renewed_enforces_owner_sid_isolation() {
    let owner_binding = PreloginBindingSnapshot {
        owner_sid_bytes: b"sid-owner".to_vec(),
        owner_sid_str: "S-1-5-21-owner".to_string(),
        device_id: "123456789".to_string(),
        eligible: true,
    };
    assert!(should_notify_user_agent_cert_renewed(
        Some(&owner_binding),
        b"sid-owner"
    ));
    assert!(!should_notify_user_agent_cert_renewed(
        Some(&owner_binding),
        b"sid-other-user"
    ));
    assert!(!should_notify_user_agent_cert_renewed(
        Some(&owner_binding),
        b""
    ));
    assert!(!should_notify_user_agent_cert_renewed(None, b"sid-owner"));
}
