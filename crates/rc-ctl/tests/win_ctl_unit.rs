//! Windows `rc-ctl` 外部测试：URL 护栏、NV12→BGRA8 色彩转换、错误分类、凭据键校验与管道名隔离。

use std::path::Path;

use rc_ctl::browser::validate_viewer_url;
use rc_ctl::credman::composite_key;
use rc_ctl::desktop_ipc::classify_connect_error;
use rc_ctl::pipe_ipc::pipe_name_for_config_dir;
use rc_ctl::readback::nv12_bt709_to_bgra8;
use rc_ctl_core::error::CtlErrorCode;
use rc_ctl_core::hooks::CredentialSlot;

#[test]
fn viewer_url_validator_accepts_only_strict_loopback_hex_launch_urls() {
    assert!(validate_viewer_url("http://127.0.0.1:54321/launch/0123456789abcdef").is_ok());
    assert!(validate_viewer_url("http://localhost:54321/launch/abc").is_err());
    assert!(validate_viewer_url("https://127.0.0.1:54321/launch/abc").is_err());
    assert!(validate_viewer_url("http://127.0.0.1:0/launch/abc").is_err());
    assert!(validate_viewer_url("http://127.0.0.1:+8080/launch/abc").is_err());
    assert!(validate_viewer_url("http://127.0.0.1:54321/launch/").is_err());
    assert!(validate_viewer_url("http://127.0.0.1:54321/launch/../view/s1").is_err());
    assert!(validate_viewer_url("http://127.0.0.1:54321/launch/abc?x=1").is_err());
    assert!(validate_viewer_url("http://127.0.0.1:54321/launch/abc\0def").is_err());
    assert!(validate_viewer_url("file:///C:/Windows/win.ini").is_err());
}

#[test]
fn connect_error_classifier_maps_busy_and_disabled() {
    let busy = classify_connect_error(
        "服务器拒绝请求 (target_in_session)：目标设备正在被控制中，需要确认接管".to_string(),
    );
    assert_eq!(busy.code, CtlErrorCode::TargetBusy);
    assert_eq!(busy.exit_code(), 14);

    let denied = classify_connect_error("服务器拒绝请求 (remote_control_disabled)".to_string());
    assert_eq!(denied.code, CtlErrorCode::ControlDenied);
    assert!(!denied.retryable);

    let auth = classify_connect_error("信令未运行，请先登录".to_string());
    assert_eq!(auth.code, CtlErrorCode::AuthRequired);
    assert_eq!(auth.exit_code(), 13);
}

#[test]
fn credman_key_rejects_control_characters_and_isolates_slots() {
    assert_eq!(
        composite_key("win-box", CredentialSlot::AccessPassword).unwrap(),
        "rcctl:win-box:access"
    );
    assert_eq!(
        composite_key("win-box", CredentialSlot::UnlockPassword).unwrap(),
        "rcctl:win-box:unlock"
    );
    assert_eq!(
        composite_key("bad\nkey", CredentialSlot::AccessPassword)
            .unwrap_err()
            .code,
        CtlErrorCode::InvalidArgs
    );
}

#[test]
fn nv12_bt709_conversion_handles_neutral_white_black_and_guards_bounds() {
    // Video range black: Y=16, Cb=128, Cr=128 -> B=0, G=0, R=0, A=255.
    let black = nv12_bt709_to_bgra8(&[16, 16, 16, 16], &[128, 128], 2, 2).unwrap();
    assert_eq!(black.width, 2);
    assert_eq!(black.height, 2);
    assert_eq!(&black.data[0..4], &[0, 0, 0, 255]);

    // Video range white: Y=235, Cb=128, Cr=128 -> B=255, G=255, R=255, A=255.
    let white = nv12_bt709_to_bgra8(&[235, 235, 235, 235], &[128, 128], 2, 2).unwrap();
    assert_eq!(&white.data[0..4], &[255, 255, 255, 255]);

    // Zero dimensions & truncated buffers return Err without panicking.
    assert!(nv12_bt709_to_bgra8(&[], &[], 0, 2).is_err());
    assert!(nv12_bt709_to_bgra8(&[16, 16], &[128, 128], 2, 2).is_err());
}

#[test]
fn pipe_name_is_deterministic_and_isolated_per_config_dir() {
    let a = pipe_name_for_config_dir(Path::new(r"C:\Users\A\cli"));
    let b = pipe_name_for_config_dir(Path::new(r"C:\Users\B\cli"));
    assert!(a.starts_with(r"\\.\pipe\rabbitcontrol-cli-s"));
    assert_ne!(a, b);
    assert_eq!(
        a,
        pipe_name_for_config_dir(Path::new(r"c:\users\a\cli\")),
        "Windows paths should normalize case-insensitively and strip trailing slashes"
    );
    assert_eq!(
        a,
        pipe_name_for_config_dir(Path::new("C:/Users/A/./cli")),
        "Windows forward slashes and dot segments should normalize identically"
    );
}

#[cfg(windows)]
#[test]
fn windows_named_pipe_ipc_roundtrip_and_single_instance() {
    use std::sync::Arc;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use rc_ctl::pipe_ipc::WinNamedPipeIpc;
    use rc_ctl_core::daemon::DaemonRuntime;
    use rc_ctl_core::hooks::StubPlatformHooks;
    use rc_ctl_core::ipc::{DaemonRequest, IpcEnvelope, IpcResponse, LocalIpcTransport};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("rcctl-win-pipe-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    // Pre-start returns DaemonNotRunning with side_effect_possible == false.
    let pre = WinNamedPipeIpc
        .round_trip(&dir, "{}", Duration::from_millis(200))
        .unwrap_err();
    assert_eq!(pre.code, CtlErrorCode::DaemonNotRunning);
    assert!(!pre.side_effect_possible);

    let rt = DaemonRuntime::start(
        dir.clone(),
        Arc::new(StubPlatformHooks),
        Duration::from_secs(60),
    )
    .expect("start daemon runtime");
    let secret = rt.secret().to_string();

    let rt_bg = Arc::clone(&rt);
    let srv_thread = std::thread::spawn(move || {
        rt_bg
            .serve_until_stopped(&WinNamedPipeIpc)
            .expect("pipe serve loop");
    });

    let mut ready = false;
    for _ in 0..40 {
        let ping = serde_json::to_string(&IpcEnvelope {
            secret: secret.clone(),
            request: DaemonRequest::Ping,
        })
        .unwrap();
        if let Ok(reply) = WinNamedPipeIpc.round_trip(&dir, &ping, Duration::from_millis(300)) {
            let parsed: IpcResponse = serde_json::from_str(&reply).unwrap();
            if parsed.ok {
                ready = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(ready, "Windows Named Pipe should accept authenticated Ping");

    // Duplicate server on same config_dir MUST fail with DeviceAlreadyConnected.
    let dup_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let dup_err = WinNamedPipeIpc
        .serve_loop(&dir, dup_stop, Arc::new(|_| String::new()))
        .unwrap_err();
    assert_eq!(dup_err.code, CtlErrorCode::DeviceAlreadyConnected);

    // Stop exits promptly.
    let started = Instant::now();
    let stop_req = serde_json::to_string(&IpcEnvelope {
        secret,
        request: DaemonRequest::Stop,
    })
    .unwrap();
    let stop_reply = WinNamedPipeIpc
        .round_trip(&dir, &stop_req, Duration::from_secs(2))
        .unwrap();
    assert!(serde_json::from_str::<IpcResponse>(&stop_reply).unwrap().ok);
    srv_thread.join().expect("pipe server stopped");
    assert!(started.elapsed() < Duration::from_millis(1_500));

    let _ = std::fs::remove_dir_all(&dir);
}
