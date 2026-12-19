//! Windows `rc-ctl` 外部测试：URL 护栏、NV12→BGRA8 色彩转换、错误分类、凭据键校验与管道名隔离。

use std::path::{Path, PathBuf};

use rc_ctl::browser::validate_viewer_url;
use rc_ctl::credman::{composite_key, cred_dir_for_config};
use rc_ctl::desktop_ipc::classify_connect_error;
use rc_ctl::pipe_ipc::pipe_name_for_config_dir;
use rc_ctl::readback::{nv12_bt709_to_bgra8, nv12_bt709_to_bgra8_with_range, Nv12ColorRange};
use rc_ctl::{resolve_cli_config_dir_from_args, WinCtlHooks};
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

    let not_logged_in = classify_connect_error("桌面端未登录账号，无法发起连接".to_string());
    assert_eq!(not_logged_in.code, CtlErrorCode::AuthRequired);
    assert_eq!(not_logged_in.exit_code(), 13);

    let expired = classify_connect_error("登录已失效，请重试".to_string());
    assert_eq!(expired.code, CtlErrorCode::AuthRequired);

    let session_expired = classify_connect_error("桌面端登录态已失效".to_string());
    assert_eq!(session_expired.code, CtlErrorCode::AuthRequired);

    // 优先级：TargetBusy / ControlDenied 不得被「未登录」等词抢占
    let busy_wins =
        classify_connect_error("target_in_session: 目标设备正在被控制（未登录提示）".to_string());
    assert_eq!(busy_wins.code, CtlErrorCode::TargetBusy);

    let denied_wins = classify_connect_error(
        "remote_control_disabled: 不允许远程控制（登录态已失效）".to_string(),
    );
    assert_eq!(denied_wins.code, CtlErrorCode::ControlDenied);
}

#[test]
fn config_dir_resolution_honors_flag_env_and_isolates_creds_dir() {
    let from_split = resolve_cli_config_dir_from_args(
        ["rcctl", "--config-dir", r"C:\custom\cli", "device", "list"],
        Some(PathBuf::from(r"C:\env\cli")),
    );
    assert_eq!(from_split, PathBuf::from(r"C:\custom\cli"));

    let from_eq = resolve_cli_config_dir_from_args(
        ["rcctl", "device", "list", r"--config-dir=D:\eq\cli"],
        Some(PathBuf::from(r"C:\env\cli")),
    );
    assert_eq!(from_eq, PathBuf::from(r"D:\eq\cli"));

    // `--` 后的位置参数不得被误解析为 `--config-dir`
    let from_env = resolve_cli_config_dir_from_args(
        ["rcctl", "exec", "--", "--config-dir", r"C:\ignored"],
        Some(PathBuf::from(r"C:\env\cli")),
    );
    assert_eq!(from_env, PathBuf::from(r"C:\env\cli"));

    // 非 UTF-8 路径（Windows 孤立 UTF-16 代理项 / Unix 任意非 UTF-8 字节）通过 `--config-dir=` 不得静默丢弃
    #[cfg(windows)]
    {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;
        let suffix = OsString::from_wide(&[b'C' as u16, b':' as u16, b'\\' as u16, 0xD800]);
        let mut eq_arg = OsString::from("--config-dir=");
        eq_arg.push(&suffix);
        let parsed = resolve_cli_config_dir_from_args(
            [OsString::from("rcctl"), eq_arg],
            Some(PathBuf::from(r"C:\env\cli")),
        );
        assert_eq!(parsed, PathBuf::from(suffix));
    }

    let hooks = WinCtlHooks::with_config_dir(PathBuf::from(r"C:\custom\cli"));
    assert_eq!(
        hooks.creds_dir(),
        cred_dir_for_config(Path::new(r"C:\custom\cli"))
    );

    // 空路径入参不得产出相对路径 "creds"
    let empty_hooks = WinCtlHooks::with_config_dir(PathBuf::new());
    assert_ne!(empty_hooks.creds_dir(), PathBuf::from("creds"));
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

    // Full range ('420f'): Y=0 -> black (0,0,0), Y=16 -> dark gray (16,16,16), Y=255 -> white (255,255,255).
    let full_black =
        nv12_bt709_to_bgra8_with_range(&[0, 0, 0, 0], &[128, 128], 2, 2, Nv12ColorRange::Full)
            .unwrap();
    assert_eq!(&full_black.data[0..4], &[0, 0, 0, 255]);

    let full_gray16 =
        nv12_bt709_to_bgra8_with_range(&[16, 16, 16, 16], &[128, 128], 2, 2, Nv12ColorRange::Full)
            .unwrap();
    assert_eq!(&full_gray16.data[0..4], &[16, 16, 16, 255]);

    let full_white = nv12_bt709_to_bgra8_with_range(
        &[255, 255, 255, 255],
        &[128, 128],
        2,
        2,
        Nv12ColorRange::Full,
    )
    .unwrap();
    assert_eq!(&full_white.data[0..4], &[255, 255, 255, 255]);

    // Video range 饱和色度 + footroom（Y=0, Cb=128, Cr=240）必须与 macOS Q10 标量/NEON bit-exact 一致：
    // yy = -16 * 1192 = -19072, cr = 112, R = ((-19072 + 112 * 1836 + 512) >> 10) = 182
    let footroom =
        nv12_bt709_to_bgra8_with_range(&[0, 0, 0, 0], &[128, 240], 2, 2, Nv12ColorRange::Video)
            .unwrap();
    assert_eq!(&footroom.data[0..4], &[0, 0, 182, 255]);

    // BT.709 Video range 纯红（Y=63, Cb=102, Cr=240）与纯蓝（Y=32, Cb=240, Cr=118）精度校验（<= 1 LSB）
    let red =
        nv12_bt709_to_bgra8_with_range(&[63, 63, 63, 63], &[102, 240], 2, 2, Nv12ColorRange::Video)
            .unwrap();
    assert!(
        red.data[2] >= 254 && red.data[1] <= 2 && red.data[0] <= 2,
        "{:?}",
        &red.data[0..4]
    );

    let blue =
        nv12_bt709_to_bgra8_with_range(&[32, 32, 32, 32], &[240, 118], 2, 2, Nv12ColorRange::Video)
            .unwrap();
    assert!(
        blue.data[0] >= 254 && blue.data[1] <= 2 && blue.data[2] <= 2,
        "{:?}",
        &blue.data[0..4]
    );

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
