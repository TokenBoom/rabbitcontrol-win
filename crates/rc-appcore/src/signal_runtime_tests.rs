use super::*;
use rc_client_core::cert_manager::CertManager;
use rc_client_core::server_config::ServerConfig;

// 约定：这里的单测不得打开任何监听套接字。`cargo test` 的测试程序放在
// 带哈希的路径下，依赖一变路径就变，而 Windows 防火墙对每个新路径的程序
// 第一次监听端口都会弹一次「允许入站连接」确认——一个绑定 UDP 的单测
// 等于让每次改动都弹一次窗。

/// 在临时目录构造认证运行时（服务器未配置），保证单测不触碰真实用户配置。
fn test_runtime(tag: &str) -> (SignalRuntime, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("rc-win-runtime-{tag}-{}", std::process::id()));
    let cert = CertManager::load_or_init(dir.clone()).expect("证书初始化失败");
    let cfg = ServerConfig {
        enabled: false,
        server_host: String::new(),
        signal_port: 21116,
        relay_port: 21117,
        api_port: 21118,
        use_https: true,
        ca_fingerprint_sha256: None,
        ca_cert_pem: None,
        server_auth_pubkey_hex: None,
        device_key: String::new(),
        cached_device_id: None,
    };
    let manager = Arc::new(AuthSessionManager::new(
        cfg,
        dir.join("auth.json"),
        Arc::new(cert),
    ));
    (SignalRuntime::new(manager), dir)
}

#[test]
fn sync_and_stop_advance_generation() {
    let (runtime, dir) = test_runtime("gen");
    let gen0 = runtime.generation();
    let gen1 = runtime.sync(true).expect("sync 失败");
    assert_eq!(gen1, gen0 + 1);
    assert!(runtime.snapshot().is_some());
    // 服务器未配置：信令已建但保持 Disabled，且不得启动局域网发现
    // （它会绑定 UDP 监听，见 `sync` 的说明）
    {
        let inner = runtime.inner.lock().expect("信令运行时锁");
        assert!(inner.signal.is_some());
        assert!(inner.lan.is_none(), "服务器未配置时不应启动局域网发现");
    }
    assert!(runtime.lan_peers().is_empty());
    runtime.stop();
    assert_eq!(runtime.generation(), gen1 + 1);
    assert!(runtime.snapshot().is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stop_between_sync_phases_leaves_no_signal_running() {
    let (runtime, dir) = test_runtime("stop-race");
    // 复现竞态窗口：sync 已取出旧句柄、新句柄尚未装回时 stop() 插进来
    runtime.sync(true).expect("sync 失败");
    {
        let mut inner = runtime.inner.lock().expect("信令运行时锁");
        let _ = inner.signal.take();
    }
    runtime.stop();
    assert!(
        runtime.snapshot().is_none(),
        "stop 之后不得留下仍在运行的信令"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn poll_returns_empty_before_signal_run() {
    let (runtime, dir) = test_runtime("poll");
    let events = runtime.poll();
    assert!(!events.busy);
    assert!(events.status.is_none());
    assert!(events.device_events.is_empty());
    assert!(events.kicked_reason.is_none());
    assert!(events.host_incoming.is_empty());
    assert!(events.control_states.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn poll_reports_busy_when_inner_lock_is_contended() {
    let (runtime, dir) = test_runtime("poll-busy");
    let _held = runtime.inner.lock().expect("信令运行时锁");
    let events = runtime.poll();
    assert!(events.busy, "inner 锁被占用时 poll() 必须置 busy=true");
    drop(_held);
    assert!(!runtime.poll().busy);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn event_waker_persists_across_stop_and_allows_reentrant_poll() {
    let (runtime, dir) = test_runtime("waker-persist");
    let runtime = Arc::new(runtime);
    let rt_cb = Arc::clone(&runtime);
    runtime.set_event_waker(Some(Arc::new(move || {
        // 确认回调在 `self.inner` 锁外执行，重入 `poll()` / `snapshot()` 绝不死锁
        let _ = rt_cb.poll();
        let _ = rt_cb.snapshot();
    })));
    runtime.sync(true).expect("sync 失败");
    // stop() 不得清空 event_waker 槽位（断线重连须自动延续）
    runtime.stop();
    assert!(
        runtime
            .inner
            .lock()
            .expect("信令运行时锁")
            .event_waker
            .is_some(),
        "stop() 不得清空 event_waker 槽"
    );
    runtime.set_event_waker(None);
    assert!(runtime
        .inner
        .lock()
        .expect("信令运行时锁")
        .event_waker
        .is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn force_disconnect_requires_running_signal() {
    let (runtime, dir) = test_runtime("force-disconnect");
    assert!(runtime.force_disconnect("123456789", None, None).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn assist_gate_requires_running_signal() {
    let (runtime, dir) = test_runtime("assist");
    assert!(runtime.set_allow_remote_assist(false).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wol_gate_is_a_noop_without_a_running_signal() {
    let (runtime, dir) = test_runtime("wol");
    // 信令没起（登录前 / 登出后）：不该报错
    assert!(runtime.set_wol_enabled(true).is_ok());
    assert!(runtime.set_wol_enabled(false).is_ok());
    assert!(runtime.refresh_wol_address().is_ok());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wol_gate_before_the_signal_connects_fails_to_send_but_stores() {
    let (runtime, dir) = test_runtime("wol-offline");
    runtime.sync(true).expect("sync 失败");
    // 服务器未配置：发送一定失败——这是「还没连上」的正常情况，值已经记下，
    // 调用方据此忽略错误（与「允许他人远程协助」门控同一口径）
    assert!(runtime.set_wol_enabled(true).is_err());
    assert!(runtime.set_wol_enabled(false).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lan_peers_empty_when_stopped() {
    let (runtime, dir) = test_runtime("lan");
    assert!(runtime.lan_peers().is_empty());
    assert!(runtime.lookup_lan_addrs("419450905").is_empty());
    runtime.set_lan_local_device_id(Some("419450905".to_string()));
    runtime.set_lan_advertising(Some((9901, true)));
    runtime.clear_and_refresh_lan();
    assert!(runtime.lookup_lan_addrs("419450905").is_empty());
    runtime.stop();
    let inner = runtime.inner.lock().expect("信令运行时锁");
    assert!(inner.lan_advertising.is_none());
    assert!(inner.lan_device_id.is_none());
    drop(inner);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cancelled_connect_aborts_immediately_before_signaling() {
    let (runtime, dir) = test_runtime("cancel-connect");
    let cancel = super::AtomicBool::new(true);
    let err = runtime
        .request_connect_with_mode_cancellable(
            "419450905",
            Duration::from_secs(1),
            false,
            rc_client_core::app_prefs::ConnectionMode::Auto,
            &cancel,
        )
        .expect_err("预取消令牌应立即中止请求");
    assert!(err.contains("已取消连接"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wol_success_text_follows_method() {
    assert_eq!(wol_success_text("already_online"), "设备已在线，无需唤醒");
    assert!(wol_success_text("lan_peer").starts_with("已通过局域网"));
    assert!(wol_success_text("self_lan").contains("同局域网直接发送唤醒包"));
    assert!(wol_success_text("server").contains("服务端"));
    assert_eq!(wol_success_text(""), "唤醒请求已发送，等待设备上线…");
}
