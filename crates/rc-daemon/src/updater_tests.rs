use super::*;

#[test]
fn validate_install_request_inputs_checks_ext_sha_and_control_chars() {
    let sha = "a".repeat(64);
    assert!(validate_install_request_inputs(r"C:\Temp\setup.exe", &sha, "0.2.20").is_ok());
    assert!(validate_install_request_inputs("", &sha, "0.2.20").is_err());
    assert!(validate_install_request_inputs(r"C:\Temp\pkg.zip", &sha, "0.2.20").is_err());
    assert!(validate_install_request_inputs("C:\\Temp\\bad\n.exe", &sha, "0.2.20").is_err());
    assert!(validate_install_request_inputs(r"C:\Temp\setup.exe", "short", "0.2.20").is_err());
    assert!(validate_install_request_inputs(r"C:\Temp\setup.exe", &sha, "").is_err());
}

#[test]
fn build_remote_installer_args_enforces_headless_silent_and_remote_flag() {
    let args = build_remote_installer_args(Path::new(
        r"C:\ProgramData\RabbitControl\logs\update-install.log",
    ));
    assert!(args.contains("/SP-"));
    assert!(args.contains("/VERYSILENT"));
    assert!(args.contains("/SUPPRESSMSGBOXES"));
    assert!(args.contains("/NORESTART"));
    assert!(args.contains("/RC_REMOTE_UPDATE"));
    assert!(
        !args.contains("/RC_AUTOUPDATE"),
        "Session 0 守护服务绝不能携带会拉起 GUI 的 /RC_AUTOUPDATE"
    );
}

#[test]
fn cleanup_stale_staged_in_removes_only_exe_files() {
    let dir = std::env::temp_dir().join(format!("rc-daemon-stage-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("old.exe");
    let keep = dir.join("keep.txt");
    fs::write(&exe, b"x").unwrap();
    fs::write(&keep, b"y").unwrap();

    cleanup_stale_staged_in(&dir);
    assert!(!exe.exists());
    assert!(keep.exists());

    let _ = fs::remove_dir_all(&dir);
}
