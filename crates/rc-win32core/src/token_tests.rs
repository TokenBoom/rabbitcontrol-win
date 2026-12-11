use super::*;

#[test]
fn split_native_path_extracts_parent_and_filename() {
    let (parent, file) =
        split_native_path(r"\Device\HarddiskVolume3\Program Files\RabbitControl\rc-host-agent.exe")
            .expect("valid native path");
    assert_eq!(
        parent,
        r"\Device\HarddiskVolume3\Program Files\RabbitControl"
    );
    assert_eq!(file, "rc-host-agent.exe");
    assert!(split_native_path("no-backslash.exe").is_none());
    assert!(split_native_path(r"\only-file.exe").is_none());
    assert!(split_native_path(r"\Device\HarddiskVolume3\").is_none());
}

#[test]
fn globalroot_prefix_requires_leading_backslash() {
    let wide =
        native_dir_to_globalroot_wide(r"\Device\HarddiskVolume3\Program Files").expect("prefixed");
    assert_eq!(
        crate::wide_to_string(&wide),
        r"\\?\GLOBALROOT\Device\HarddiskVolume3\Program Files\"
    );
    let dir_wide = native_dir_to_globalroot_wide(r"\Device\HarddiskVolume3").expect("volume root");
    assert_eq!(
        crate::wide_to_string(&dir_wide),
        r"\\?\GLOBALROOT\Device\HarddiskVolume3\"
    );
    let already_slashed =
        native_dir_to_globalroot_wide(r"\Device\HarddiskVolume3\").expect("trailing slash");
    assert_eq!(
        crate::wide_to_string(&already_slashed),
        r"\\?\GLOBALROOT\Device\HarddiskVolume3\"
    );
    assert!(native_dir_to_globalroot_wide(r"C:\Program Files").is_none());
}

#[test]
fn verify_current_process_against_own_filename_succeeds() {
    let pseudo = unsafe { GetCurrentProcess() };
    let path = query_process_native_image_path(pseudo).expect("query own native path");
    let (_, file_name) = split_native_path(&path).expect("split own path");
    assert!(
        !verify_client_process_same_dir(pseudo, &[file_name]),
        "伪句柄 GetCurrentProcess() (-1) 必须被 verify_client_process_same_dir 显式拒绝"
    );

    let real_handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            GetCurrentProcessId(),
        )
    }
    .expect("open real handle to current process");
    let real_guard = OwnedHandle(real_handle);
    assert!(
        verify_client_process_same_dir(real_guard.0, &[file_name]),
        "真实进程句柄与自身目录白名单校验必须通过（验证 \\\\?\\GLOBALROOT 与 FILE_FLAG_BACKUP_SEMANTICS）"
    );
    assert!(
        !verify_client_process_same_dir(real_guard.0, &["definitely-not-this-exe.exe"]),
        "不匹配的文件名必须被拒绝"
    );
}

#[test]
fn token_is_builtin_admin_accepts_token_query_only_handle() {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .expect("open own token with TOKEN_QUERY only");
    let guard = OwnedHandle(token);
    // 无论 CI 运行器是管理员还是普通用户，仅需 TOKEN_QUERY 即可安全判定而不崩溃
    let _ = token_is_builtin_admin(guard.0);
}

#[test]
fn current_process_integrity_is_at_least_medium() {
    assert!(current_process_integrity_rid() >= MANDATORY_MEDIUM_RID);
}

#[test]
fn elevated_window_checker_handles_null_hwnd_safely() {
    let mut checker = ElevatedWindowChecker::new();
    assert!(!checker.is_window_elevated(HWND(std::ptr::null_mut())));
    let _ = checker.foreground_is_elevated();
}
