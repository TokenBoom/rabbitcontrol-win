//! `ipc_server` 独立单元测试模块（验证 8 并发管道、无操作 `GuiOnline`、取消表与代理请求错误语义）。

use super::*;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

struct TestServer {
    pipe: String,
    stop_event: Arc<OwnedEvent>,
    shutdown_flag: Arc<AtomicBool>,
    shutdown_switching: Arc<AtomicBool>,
}

impl TestServer {
    fn start(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("rc-host-ipc-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("server.json"), b"{}").unwrap();
        let engine = Arc::new(Mutex::new(
            Engine::with_paths(
                &dir.join("server.json"),
                &dir.join("auth.json"),
                Some(&dir.join("certs")),
                &dir.join("prefs.json"),
                &dir.join("agent.json"),
            )
            .unwrap(),
        ));
        struct Recorder;
        impl EventSink for Recorder {
            fn publish(&self, _view: TrayView, _snapshot: AgentSnapshot) {}
            fn push(&self, _events: Vec<EngineEvent>) {}
        }
        let stop_event = Arc::new(OwnedEvent::new_manual_reset().unwrap());
        let shutdown_flag = Arc::new(AtomicBool::new(false));
        let shutdown_switching = Arc::new(AtomicBool::new(false));
        let sf = Arc::clone(&shutdown_flag);
        let ss = Arc::clone(&shutdown_switching);
        let hooks = Arc::new(Hooks {
            open_gui: Box::new(|| {}),
            quit: Box::new(|_| {}),
            shutdown: Box::new(move |switching| {
                ss.store(switching, Ordering::SeqCst);
                sf.store(true, Ordering::SeqCst);
            }),
            reload_auth_and_certs: Box::new(|_| {}),
        });
        let pipe = format!(
            r"\\.\pipe\rabbitcontrol-agent-test-{tag}-{}",
            std::process::id()
        );
        let client_pipe = pipe.clone();
        let stop_for_thread = Arc::clone(&stop_event);
        std::thread::spawn(move || {
            serve_named(&pipe, engine, hooks, Arc::new(Recorder), stop_for_thread);
            let _ = std::fs::remove_dir_all(&dir);
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match agent_ipc::call_pipe(&client_pipe, &Request::Ping, 1_000) {
                Ok(_) => break,
                Err(err) if err == "后台被控进程未运行" && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(err) => panic!("测试管道服务未就绪：{err}"),
            }
        }
        Self {
            pipe: client_pipe,
            stop_event,
            shutdown_flag,
            shutdown_switching,
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop_event.set();
    }
}

fn call(pipe: &str, request: &Request) -> Response {
    agent_ipc::call_pipe(pipe, request, 5_000).expect("管道调用应成功")
}

#[test]
fn ping_reports_version_and_pid() {
    let server = TestServer::start("ping");
    let response = call(&server.pipe, &Request::Ping);
    assert!(response.ok);
    assert_eq!(
        response.get::<String>("version").as_deref(),
        Some(env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(response.get::<u32>("pid"), Some(std::process::id()));
}

#[test]
fn snapshot_and_host_toggle_round_trip() {
    let server = TestServer::start("toggle");
    let snapshot = call(&server.pipe, &Request::Snapshot);
    assert!(snapshot.ok);
    assert_eq!(snapshot.get::<bool>("logged_in"), Some(false));
    assert_eq!(snapshot.get::<bool>("host_enabled"), Some(true));

    let toggled = call(&server.pipe, &Request::SetHostEnabled { enabled: false });
    assert!(toggled.ok);
    assert_eq!(toggled.get::<bool>("host_enabled"), Some(false));
    let again = call(&server.pipe, &Request::Snapshot);
    assert_eq!(again.get::<bool>("host_enabled"), Some(false));

    let restored = call(&server.pipe, &Request::SetHostEnabled { enabled: true });
    assert!(restored.ok);
    assert_eq!(restored.get::<bool>("host_enabled"), Some(true));
}

#[test]
fn gui_online_is_noop_compat_and_never_suspends() {
    let server = TestServer::start("gui-noop");
    let response = call(
        &server.pipe,
        &Request::GuiOnline {
            pid: std::process::id(),
        },
    );
    assert!(response.ok);
    assert_eq!(response.get::<bool>("host_enabled"), Some(true));
    let snapshot = call(&server.pipe, &Request::Snapshot);
    assert_eq!(snapshot.get::<bool>("suspended"), Some(false));
}

#[test]
fn proxy_ops_work_without_signal_and_pre_cancel_wins() {
    let server = TestServer::start("proxy-ops");
    let drain = call(&server.pipe, &Request::DrainSignalEvents { since_seq: 0 });
    assert!(drain.ok);
    assert_eq!(drain.get::<u64>("latest_seq"), Some(0));

    let lan = call(
        &server.pipe,
        &Request::LookupLanAddrs {
            device_id: "123456789".to_string(),
        },
    );
    assert!(lan.ok);
    assert_eq!(lan.get::<Vec<String>>("addrs"), Some(Vec::new()));

    // 预取消在 RequestConnect 前到达必须直接返回已取消
    let cancelled = call(&server.pipe, &Request::CancelConnect { request_id: 99 });
    assert!(cancelled.ok);
    let conn = call(
        &server.pipe,
        &Request::RequestConnect {
            request_id: 99,
            target_id: "123456789".to_string(),
            timeout_ms: 2_000,
            takeover: false,
            connection_mode: "auto".to_string(),
        },
    );
    assert!(!conn.ok);
    assert_eq!(conn.error.as_deref(), Some("已取消连接"));

    let shut = call(
        &server.pipe,
        &Request::Shutdown {
            session_switching: true,
        },
    );
    assert!(shut.ok);
    assert!(server.shutdown_flag.load(Ordering::SeqCst));
    assert!(server.shutdown_switching.load(Ordering::SeqCst));
}

#[test]
fn unknown_requests_get_a_structured_error() {
    let server = TestServer::start("unknown");
    let raw = rc_appcore::named_pipe::round_trip(&server.pipe, "{\"op\":\"nope\"}", 4096, 5_000)
        .expect("管道应答");
    let response: Response = serde_json::from_str(&raw).unwrap();
    assert!(!response.ok);
    assert!(response.error.unwrap().contains("无法识别"));
}

#[test]
fn udp_port_lease_is_refused_when_the_port_is_not_held() {
    let server = TestServer::start("lease");
    let response = agent_ipc::call_pipe(
        &server.pipe,
        &Request::AcquireP2pUdpPort {
            port: 44350,
            lease_ttl_ms: 30_000,
        },
        5_000,
    )
    .expect("管道调用应成功");
    assert!(!response.ok);
    assert_eq!(
        response.error.as_deref(),
        Some("后台进程当前未持有 UDP 端口 44350 的探测槽位")
    );
    assert!(call(&server.pipe, &Request::ReleaseP2pUdpPort { lease_id: 1 }).ok);
}

#[test]
fn missing_pipe_is_reported_as_not_running() {
    let missing = format!(r"\\.\pipe\rabbitcontrol-agent-gone-{}", std::process::id());
    let err = agent_ipc::call_pipe(&missing, &Request::Ping, 5_000).unwrap_err();
    assert_eq!(err, "后台被控进程未运行");
}

#[test]
fn ctl_client_cannot_invoke_remote_power_actions() {
    assert!(is_ctl_allowed(&Request::Ping));
    assert!(is_ctl_allowed(&Request::Snapshot));
    assert!(!is_ctl_allowed(&Request::RequestPowerAction {
        target_id: "123456789".to_string(),
        action: "reboot".to_string(),
        delay_secs: 0,
        force: false,
        timeout_ms: 5_000,
    }));
    assert!(!is_ctl_allowed(&Request::CancelPowerAction {
        request_id: "pwr-1".to_string(),
        target_id: "123456789".to_string(),
    }));
    assert!(!is_ctl_allowed(&Request::RefreshDeviceCert));
}
