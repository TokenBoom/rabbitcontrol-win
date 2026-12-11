use super::*;

#[test]
fn own_process_has_a_usable_identity() {
    let identity = process_identity(std::process::id()).expect("查询自身身份");
    assert!(identity.session_id > 0, "测试进程应运行在交互会话");
    assert!(identity.sid.len() >= 8, "SID 至少包含 8 字节头");
    assert!(identity.at_least_medium, "测试进程完整性应 >= Medium");
    assert_eq!(
        process_identity(std::process::id()).as_ref(),
        Some(&identity)
    );
}

#[test]
fn an_unknown_pid_has_no_identity() {
    assert!(process_identity(0).is_none());
}

#[test]
fn the_pipe_dacl_is_the_expected_sddl() {
    assert_eq!(PIPE_SDDL, "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)");
    let security = PipeSecurity::interactive_only().expect("解析 SDDL");
    assert!(!security.attributes().is_null());
}
