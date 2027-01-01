//! `engine` 与 `engine_events` 独立单元测试模块（零联网、零系统回调）。

use super::*;

fn temp_engine(tag: &str) -> (Engine, PathBuf) {
    let dir = std::env::temp_dir().join(format!("rc-host-agent-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("server.json"), b"{}").unwrap();
    let engine = engine_at(&dir).expect("引擎创建（不联网）");
    (engine, dir)
}

fn engine_at(dir: &Path) -> Result<Engine, String> {
    Engine::with_paths(
        &dir.join("server.json"),
        &dir.join("auth.json"),
        Some(&dir.join("certs")),
        &dir.join("prefs.json"),
        &dir.join("agent.json"),
    )
}

fn cleanup(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn not_logged_in_means_idle_and_nothing_runs() {
    let (mut engine, dir) = temp_engine("idle");
    assert_eq!(engine.activate(), vec![EngineEvent::StateChanged]);
    assert!(!engine.is_active());
    assert_eq!(engine.tray_view(), TrayView::NotLoggedIn);
    assert!(engine.host.handle.is_none());
    let out = engine.tick();
    assert!(out.events.is_empty());
    assert!(!out.needs_activate);
    cleanup(&dir);
}

#[test]
fn host_toggle_persists_and_survives_restart() {
    let (mut engine, dir) = temp_engine("toggle");
    assert!(engine.host_enabled());
    engine.set_host_enabled(false).expect("保存开关");
    assert!(!engine.host_enabled());
    assert!(!engine_at(&dir).unwrap().host_enabled());
    engine.set_host_enabled(true).expect("保存开关");
    assert!(engine_at(&dir).unwrap().host_enabled());
    cleanup(&dir);
}

#[test]
fn kick_reasons_map_to_block_or_transient_without_yield() {
    for reason in [
        "replaced_by_new_connection",
        " Replaced_By_New_Connection ",
        "user_logout",
        "password_changed",
        "token_revoked",
        "device_unbound",
        "cert_revoked",
        "account_disabled",
        "disabled_by_admin",
    ] {
        assert_eq!(classify_kick(reason), KickAction::Block, "{reason}");
    }
    assert_eq!(classify_kick("server_shutdown"), KickAction::Transient);
    assert_eq!(classify_kick(""), KickAction::Transient);
}

#[test]
fn stale_approval_generation_is_ignored() {
    let (mut engine, dir) = temp_engine("approval");
    engine.pending_approval = Some(HostApprovalPrompt {
        generation: 7,
        session_id: 1,
        remote_addr: "1.2.3.4:5".into(),
        requested_res: "1920x1080".into(),
        requested_fps: 60,
        password_verified: false,
    });
    assert!(engine.respond_approval(6, true).is_empty());
    assert!(engine.pending_approval.is_some());
    assert_eq!(
        engine.respond_approval(7, false),
        vec![EngineEvent::ApprovalResolved]
    );
    assert!(engine.pending_approval.is_none());
    cleanup(&dir);
}

#[test]
fn auth_file_change_requests_reactivation_after_recheck_interval() {
    let (mut engine, dir) = temp_engine("wakeup");
    engine.activate();
    assert_eq!(engine.tray_view(), TrayView::NotLoggedIn);
    if let RunState::Idle { last_check, .. } = &mut engine.state {
        *last_check = Instant::now();
    }
    std::fs::write(dir.join("auth.json"), b"{}").unwrap();
    assert!(!engine.tick().needs_activate, "检查间隔内不重复尝试");
    if let RunState::Idle { last_check, .. } = &mut engine.state {
        *last_check = Instant::now() - AUTH_RECHECK_INTERVAL - Duration::from_secs(1);
    }
    assert!(engine.tick().needs_activate, "auth.json 出现应触发重新激活");
    cleanup(&dir);
}

#[test]
fn transient_network_backoff_wakes_immediately_when_reset_and_escalates() {
    let (mut engine, dir) = temp_engine("transient");
    engine.go_idle_transient("无网络连接".to_string());
    assert_eq!(engine.tray_view(), TrayView::Idle);
    assert_eq!(engine.snapshot().auth_relogin_seq, 0);
    if let RunState::Idle {
        kind: IdleKind::TransientNetwork { next_retry, .. },
        ..
    } = &mut engine.state
    {
        *next_retry = Instant::now();
    }
    assert!(engine.tick().needs_activate);
    cleanup(&dir);
}

#[test]
fn stale_activation_outcome_is_discarded_after_reload_or_logout() {
    let (mut engine, dir) = temp_engine("stale-gen");
    let inputs = engine.preflight_inputs();
    let outcome = run_activation_preflight(inputs);
    let (should_reactivate, _) = engine.begin_reload_auth_and_certs(true);
    assert!(!should_reactivate);
    // 过期代次的预检结果必须被丢弃，不发任何事件
    assert!(engine.apply_activation_outcome(outcome).is_empty());
    cleanup(&dir);
}

#[test]
fn kick_increments_kick_seq_and_blocks_without_yielding() {
    let (mut engine, dir) = temp_engine("kick-seq");
    let mut events = Vec::new();
    engine.handle_kick("replaced_by_new_connection".to_string(), &mut events);
    assert_eq!(engine.tray_view(), TrayView::Blocked);
    let snap = engine.snapshot();
    assert_eq!(snap.kick_seq, 1);
    assert_eq!(
        snap.kicked_reason.as_deref(),
        Some("replaced_by_new_connection")
    );
    assert!(!snap.suspended);
    cleanup(&dir);
}

#[test]
fn signal_event_ring_tracks_cursor_and_resets_on_new_epoch() {
    let mut ring = SignalEventRing::default();
    ring.push_device_event("123456789".to_string(), true, Some(true));
    ring.push_device_event("987654321".to_string(), false, Some(false));
    ring.push_wol_event("123456789".to_string(), true);
    ring.set_lan_codes(vec!["123456789".to_string(), "123456789".to_string()]);
    let drain1 = ring.drain_since(0);
    assert_eq!(drain1.latest_seq, 3);
    assert_eq!(drain1.device_deltas.len(), 2);
    assert_eq!(drain1.device_deltas[1].allow_remote_control, Some(false));
    assert_eq!(drain1.wol_deltas.len(), 1);
    assert_eq!(drain1.wol_capable_snapshot.get("123456789"), Some(&true));
    assert_eq!(drain1.lan_codes, vec!["123456789".to_string()]);

    let drain2 = ring.drain_since(1);
    assert_eq!(drain2.device_deltas.len(), 1);
    assert_eq!(drain2.device_deltas[0].device_id, "987654321");
    assert_eq!(drain2.wol_deltas.len(), 1);

    ring.reset_for_new_signal_epoch();
    let drain3 = ring.drain_since(0);
    assert_eq!(drain3.signal_epoch, 1);
    assert!(drain3.device_deltas.is_empty());
    assert!(drain3.wol_deltas.is_empty());
    assert!(drain3.wol_capable_snapshot.is_empty());
    assert!(drain3.lan_codes.is_empty());
}

#[test]
fn sanitize_transfer_dir_filters_empty_and_whitespace() {
    assert_eq!(sanitize_transfer_dir(None), None);
    assert_eq!(sanitize_transfer_dir(Some("")), None);
    assert_eq!(sanitize_transfer_dir(Some("   \t ")), None);
    assert_eq!(
        sanitize_transfer_dir(Some("  C:\\Users\\Demo\\Downloads ")),
        Some(PathBuf::from("C:\\Users\\Demo\\Downloads"))
    );
}

#[test]
fn engine_event_waker_compensates_pending_flags_and_clears_on_shutdown() {
    let (mut engine, dir) = temp_engine("waker-compensate");

    // 1) net_changed 已先置位再挂载 event_waker：必须立即补偿触发 1 次唤醒。
    engine.net_changed.store(true, Ordering::Release);
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let c = Arc::clone(&count);
    engine.set_event_waker(Some(Arc::new(move || {
        c.fetch_add(1, Ordering::SeqCst);
    })));
    assert_eq!(
        count.load(Ordering::SeqCst),
        1,
        "先置位 net_changed 再挂载 waker 必须补偿触发"
    );

    // 2) 非终态路径（重载配置 / 登出 / 认证受阻）绝不得清空 event_waker 槽位（重登后须自动延续）。
    let _ = engine.begin_reload_auth_and_certs(false);
    assert!(
        engine.event_waker.lock().unwrap().is_some(),
        "begin_reload_auth_and_certs(false) 不得清空 event_waker"
    );
    let _ = engine.begin_reload_auth_and_certs(true);
    assert!(
        engine.event_waker.lock().unwrap().is_some(),
        "begin_reload_auth_and_certs(true) 不得清空 event_waker"
    );
    let _ = engine.go_idle_auth_blocked("token_revoked".to_string(), true);
    assert!(
        engine.event_waker.lock().unwrap().is_some(),
        "go_idle_auth_blocked 不得清空 event_waker"
    );

    // 3) 仅终态 shutdown_with_reason 必须清空 event_waker 槽位（释放 mpsc::Sender 防孤儿挂死）。
    engine.shutdown_with_reason(false);
    assert!(
        engine.event_waker.lock().unwrap().is_none(),
        "shutdown_with_reason 必须清空 event_waker 槽位"
    );
    cleanup(&dir);
}

#[test]
fn lan_codes_sync_timestamp_resets_on_network_change_and_stop_services() {
    let (mut engine, dir) = temp_engine("lan-codes-reset");

    engine.last_lan_codes_sync = Some(Instant::now());
    engine.on_network_changed();
    assert!(
        engine.last_lan_codes_sync.is_none(),
        "on_network_changed 必须重置 last_lan_codes_sync"
    );

    engine.last_lan_codes_sync = Some(Instant::now());
    engine.stop_services();
    assert!(
        engine.last_lan_codes_sync.is_none(),
        "stop_services 必须重置 last_lan_codes_sync"
    );
    cleanup(&dir);
}

#[test]
fn signal_event_ring_tracks_power_deltas_and_clears_on_epoch_reset() {
    let mut ring = SignalEventRing::default();
    ring.push_power_event("123456789".to_string(), true);
    ring.push_power_status_event(rc_client_core::signal_client::PowerActionStatusEvent {
        request_id: "pwr-1".to_string(),
        target_device_id: "123456789".to_string(),
        status: "cancelled_by_host".to_string(),
        code: Some("power_cancelled".to_string()),
        message: "已取消".to_string(),
        ui_error: None,
    });
    let drained = ring.drain_since(0);
    assert_eq!(drained.power_deltas.len(), 1);
    assert!(drained.power_deltas[0].power_control_capable);
    assert_eq!(drained.power_capable_snapshot.get("123456789"), Some(&true));
    assert_eq!(drained.power_status_deltas.len(), 1);
    assert_eq!(drained.power_status_deltas[0].event.request_id, "pwr-1");

    ring.reset_for_new_signal_epoch();
    let after = ring.drain_since(0);
    assert!(after.power_deltas.is_empty());
    assert!(after.power_capable_snapshot.is_empty());
    assert!(after.power_status_deltas.is_empty());
}

#[test]
fn trigger_daemon_cert_sync_gates_mode_state_and_resets_on_stop() {
    use std::sync::mpsc;

    use rc_appcore::daemon_ipc::{BindingState, BindingStatus};

    let (mut engine, dir) = temp_engine("cert-sync-gate");
    // 1) Idle 态拒绝触发
    assert!(!engine.trigger_daemon_cert_sync());

    // 2) PortableLocal（daemon_epoch == 0）或无 watcher 时拒绝触发
    engine.state = RunState::Active;
    engine.daemon_epoch.store(0, Ordering::Release);
    assert!(!engine.trigger_daemon_cert_sync());

    // 3) User + Active + DaemonManaged 时非阻塞唤醒 watcher，且不改变 activation_gen
    let (poll_tx, poll_rx) = mpsc::channel();
    let gen_before = engine.activation_gen.load(Ordering::Acquire);
    engine.daemon_epoch.store(3, Ordering::Release);
    *engine.last_synced_cert_serial.lock().unwrap() = Some("s-1".to_string());
    engine.daemon_cert_watcher = Some(DaemonCertWatcher::spawn_with_backend(
        WatcherContext {
            syncer: Arc::clone(&engine.daemon_cert_syncer),
            manager: Arc::clone(&engine.manager),
            server_path: engine.server_path.clone(),
            activation_gen: Arc::clone(&engine.activation_gen),
            expected_gen: gen_before,
            daemon_epoch: Arc::clone(&engine.daemon_epoch),
            last_synced_cert_serial: Arc::clone(&engine.last_synced_cert_serial),
            cert_renewed: Arc::clone(&engine.cert_renewed),
            relogin: Arc::clone(&engine.relogin),
            event_waker: Arc::clone(&engine.event_waker),
        },
        Duration::from_secs(3_600),
        move || {
            let _ = poll_tx.send(());
            Ok(BindingStatus {
                state: BindingState::BoundSelf,
                auth_epoch: 3,
                cert_serial_hex: Some("s-1".to_string()),
                ..BindingStatus::default()
            })
        },
        || unreachable!("unchanged serial must not fetch cert"),
        |_, _, _| Ok(false),
    ));

    assert!(engine.trigger_daemon_cert_sync());
    poll_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("trigger_daemon_cert_sync must wake watcher promptly");
    assert_eq!(
        engine.activation_gen.load(Ordering::Acquire),
        gen_before,
        "热刷触发绝不得递增 activation_gen 或重启信令"
    );

    // 4) PreLogin 模式下严禁走 User watcher 路径
    engine.mode = EngineMode::PreLogin {
        downloads_dir: dir.join("downloads"),
    };
    assert!(!engine.trigger_daemon_cert_sync());
    engine.mode = EngineMode::User;

    // 5) stop_services 必须非阻塞停 watcher 并清零 daemon_epoch / last_synced_cert_serial
    engine.stop_services();
    assert!(engine.daemon_cert_watcher.is_none());
    assert_eq!(engine.daemon_epoch.load(Ordering::Acquire), 0);
    assert!(engine.last_synced_cert_serial.lock().unwrap().is_none());
    cleanup(&dir);
}
