use super::*;

#[test]
fn default_desktop_name_matching_is_case_insensitive() {
    assert!(is_default_desktop_name("Default"));
    assert!(is_default_desktop_name("default"));
    assert!(is_default_desktop_name("DEFAULT"));
    assert!(!is_default_desktop_name("Winlogon"));
    assert!(!is_default_desktop_name("Screen-saver"));
    assert!(!is_default_desktop_name(""));
}

#[test]
fn input_desktop_guard_can_initialize_and_drop_cleanly_on_worker_thread() {
    let handle = std::thread::Builder::new()
        .name("rc-desktop-guard-test".to_string())
        .spawn(|| {
            let mut guard = InputDesktopGuard::new().expect("无窗口工作线程应能读取初始桌面");
            assert!(!guard.current_name().is_empty());
            // 若当前会话存在可只读访问的交互输入桌面，attach_input_desktop 使用 0x0002_01FF 也必须成功
            if let Ok(raw) =
                unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) }
            {
                let _probe = OwnedDesktop::from_raw(raw);
                let outcome = guard
                    .attach_input_desktop()
                    .expect("非 SYSTEM 进程使用 DESKTOP_SWITCH_ACCESS_MASK 应能附着输入桌面");
                assert!(!outcome.name().is_empty());
            }
            drop(guard);
        })
        .expect("spawn test thread");
    handle.join().expect("test thread join");
}

#[test]
fn input_desktop_probe_returns_promptly_without_panicking() {
    let _ = input_desktop_is_not_default();
}
