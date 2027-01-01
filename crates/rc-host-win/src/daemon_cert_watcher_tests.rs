use super::*;

use std::sync::atomic::AtomicUsize;
use std::sync::mpsc;

use rc_client_core::cert_manager::{CertManager, DeviceCertMetadata};
use rc_client_core::server_config::ServerConfig;

fn make_test_context(tag: &str, initial_serial: Option<&str>) -> (WatcherContext, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "rc-host-win-cert-watcher-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create temp dir");
    let certs_dir = root.join("certs");
    let auth_path = root.join("auth.json");
    let server_path = root.join("server.json");
    let cert_mgr = Arc::new(CertManager::load_or_init(certs_dir).expect("init cert manager"));
    let manager = Arc::new(AuthSessionManager::new(
        ServerConfig::default(),
        auth_path,
        cert_mgr,
    ));
    let ctx = WatcherContext {
        syncer: Arc::new(DaemonCertSyncer::new()),
        manager,
        server_path,
        activation_gen: Arc::new(AtomicU64::new(7)),
        expected_gen: 7,
        daemon_epoch: Arc::new(AtomicU64::new(1)),
        last_synced_cert_serial: Arc::new(Mutex::new(initial_serial.map(str::to_string))),
        cert_renewed: Arc::new(AtomicBool::new(false)),
        relogin: Arc::new(Mutex::new(None)),
        event_waker: Arc::new(Mutex::new(None)),
    };
    (ctx, root)
}

fn sample_public_cert(serial: &str) -> PublicDeviceCert {
    PublicDeviceCert {
        cert_pem: "-----BEGIN CERTIFICATE-----\nTEST\n-----END CERTIFICATE-----\n".to_string(),
        meta: DeviceCertMetadata {
            serial_hex: serial.to_string(),
            user_id: "usr-1".to_string(),
            device_id: "123456789".to_string(),
            expires_at_unix_sec: 1_900_000_000,
            fingerprint_sha256: "fp-1".to_string(),
            issued_at_unix_sec: 1_899_000_000,
        },
        ca_cert_pem: None,
        server_auth_pubkey_hex: None,
        device_id: Some("123456789".to_string()),
        device_key: None,
    }
}

#[test]
fn serial_change_triggers_immediate_sync_on_trigger_now_and_wakes_engine() {
    let (ctx, root) = make_test_context("serial-change", Some("old-serial"));
    let (wake_tx, wake_rx) = mpsc::channel();
    *ctx.event_waker.lock().unwrap() = Some(Arc::new(move || {
        let _ = wake_tx.send(());
    }));
    let cert_renewed = Arc::clone(&ctx.cert_renewed);
    let last_serial = Arc::clone(&ctx.last_synced_cert_serial);
    let daemon_epoch = Arc::clone(&ctx.daemon_epoch);
    let write_count = Arc::new(AtomicUsize::new(0));
    let write_count_bg = Arc::clone(&write_count);

    let mut watcher = DaemonCertWatcher::spawn_with_backend(
        ctx,
        Duration::from_secs(3_600),
        || {
            Ok(BindingStatus {
                state: BindingState::BoundSelf,
                auth_epoch: 2,
                cert_serial_hex: Some("new-serial-99".to_string()),
                ..BindingStatus::default()
            })
        },
        || Ok(sample_public_cert("new-serial-99")),
        move |_, _, cert| {
            assert_eq!(cert.meta.serial_hex, "new-serial-99");
            write_count_bg.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        },
    );

    watcher.trigger_now();
    wake_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("watcher should wake engine immediately on trigger_now");
    assert!(cert_renewed.load(Ordering::Acquire));
    assert_eq!(
        last_serial.lock().unwrap().as_deref(),
        Some("new-serial-99")
    );
    assert_eq!(daemon_epoch.load(Ordering::Acquire), 2);
    assert_eq!(write_count.load(Ordering::SeqCst), 1);

    watcher.stop_and_join_for_test();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn missing_or_unchanged_serial_skips_cert_fetch() {
    let (ctx, root) = make_test_context("skip-unchanged", Some("same-serial"));
    let target = CertSyncTarget {
        manager: &ctx.manager,
        server_path: &ctx.server_path,
        activation_gen: &ctx.activation_gen,
        expected_gen: ctx.expected_gen,
        daemon_epoch: &ctx.daemon_epoch,
        last_synced_cert_serial: &ctx.last_synced_cert_serial,
        cert_renewed: &ctx.cert_renewed,
        event_waker: &ctx.event_waker,
    };
    let fetches = AtomicUsize::new(0);
    // 1) None 序列号直接跳过
    assert!(!ctx
        .syncer
        .sync_if_changed_with(
            &target,
            None,
            1,
            || {
                fetches.fetch_add(1, Ordering::SeqCst);
                Ok(sample_public_cert("x"))
            },
            |_| Ok(true),
        )
        .unwrap());
    // 2) 未变化序列号 + 同 epoch 直接跳过
    assert!(!ctx
        .syncer
        .sync_if_changed_with(
            &target,
            Some("same-serial"),
            1,
            || {
                fetches.fetch_add(1, Ordering::SeqCst);
                Ok(sample_public_cert("same-serial"))
            },
            |_| Ok(true),
        )
        .unwrap());
    assert_eq!(fetches.load(Ordering::SeqCst), 0);
    assert!(!ctx.cert_renewed.load(Ordering::Acquire));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn transient_fetch_failure_preserves_serial_and_retries_next_wake() {
    let (ctx, root) = make_test_context("retry-transient", Some("serial-v1"));
    let (wake_tx, wake_rx) = mpsc::channel();
    *ctx.event_waker.lock().unwrap() = Some(Arc::new(move || {
        let _ = wake_tx.send(());
    }));
    let (poll_tx, poll_rx) = mpsc::channel();
    let (fail_tx, fail_rx) = mpsc::channel();
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_bg = Arc::clone(&attempts);
    let last_serial = Arc::clone(&ctx.last_synced_cert_serial);

    let mut watcher = DaemonCertWatcher::spawn_with_backend(
        ctx,
        Duration::from_secs(3_600),
        move || {
            let _ = poll_tx.send(());
            Ok(BindingStatus {
                state: BindingState::BoundSelf,
                auth_epoch: 1,
                cert_serial_hex: Some("serial-v2".to_string()),
                ..BindingStatus::default()
            })
        },
        move || {
            if attempts_bg.fetch_add(1, Ordering::SeqCst) == 0 {
                let _ = fail_tx.send(());
                Err("transient pipe busy".to_string())
            } else {
                Ok(sample_public_cert("serial-v2"))
            }
        },
        |_, _, _| Ok(true),
    );

    // 首次拉证失败：显式等待首次拉证失败执行后断言序列号未推进
    watcher.trigger_now();
    poll_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    fail_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    // 短暂让出调度，确认 sync_if_changed_with 的 Err 返回分支已完成且未推进 serial
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(last_serial.lock().unwrap().as_deref(), Some("serial-v1"));

    // 再触发一次：二次拉证成功并推进序列号、唤醒引擎
    watcher.trigger_now();
    wake_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(last_serial.lock().unwrap().as_deref(), Some("serial-v2"));
    assert!(attempts.load(Ordering::SeqCst) >= 2);

    watcher.stop_and_join_for_test();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn stale_activation_gen_discards_commit_without_updating_serial_or_flag() {
    let (ctx, root) = make_test_context("stale-gen", Some("serial-old"));
    let target = CertSyncTarget {
        manager: &ctx.manager,
        server_path: &ctx.server_path,
        activation_gen: &ctx.activation_gen,
        expected_gen: ctx.expected_gen,
        daemon_epoch: &ctx.daemon_epoch,
        last_synced_cert_serial: &ctx.last_synced_cert_serial,
        cert_renewed: &ctx.cert_renewed,
        event_waker: &ctx.event_waker,
    };
    let gen_ref = Arc::clone(&ctx.activation_gen);
    let committed = ctx
        .syncer
        .sync_if_changed_with(
            &target,
            Some("serial-new"),
            2,
            move || {
                // 模拟 IPC 拉证途中发生登出/重新激活，代次递增
                gen_ref.fetch_add(1, Ordering::AcqRel);
                Ok(sample_public_cert("serial-new"))
            },
            |_| panic!("write_cert must not run after activation_gen drifted"),
        )
        .unwrap();
    assert!(!committed);
    assert_eq!(
        ctx.last_synced_cert_serial.lock().unwrap().as_deref(),
        Some("serial-old")
    );
    assert!(!ctx.cert_renewed.load(Ordering::Acquire));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn relogin_required_records_reason_and_wakes_engine() {
    let (ctx, root) = make_test_context("relogin", Some("serial-1"));
    let (wake_tx, wake_rx) = mpsc::channel();
    *ctx.event_waker.lock().unwrap() = Some(Arc::new(move || {
        let _ = wake_tx.send(());
    }));
    let relogin = Arc::clone(&ctx.relogin);

    let mut watcher = DaemonCertWatcher::spawn_with_backend(
        ctx,
        Duration::from_secs(3_600),
        || {
            Ok(BindingStatus {
                state: BindingState::ReloginRequired,
                last_error: Some("Refresh Token 已被吊销".to_string()),
                ..BindingStatus::default()
            })
        },
        || unreachable!("fetch_cert must not be called on ReloginRequired"),
        |_, _, _| Ok(false),
    );

    watcher.trigger_now();
    wake_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        relogin.lock().unwrap().as_deref(),
        Some("Refresh Token 已被吊销")
    );

    watcher.stop_and_join_for_test();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn concurrent_syncer_calls_serialize_disk_writes_without_overlap() {
    let (ctx, root) = make_test_context("concurrent-syncer", Some("s-0"));
    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_overlap = Arc::new(AtomicUsize::new(0));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();

    let syncer_a = Arc::clone(&ctx.syncer);
    let mgr_a = Arc::clone(&ctx.manager);
    let srv_a = ctx.server_path.clone();
    let gen_a = Arc::clone(&ctx.activation_gen);
    let ep_a = Arc::clone(&ctx.daemon_epoch);
    let ser_a = Arc::clone(&ctx.last_synced_cert_serial);
    let flag_a = Arc::clone(&ctx.cert_renewed);
    let wake_a = Arc::clone(&ctx.event_waker);
    let inf_a = Arc::clone(&in_flight);
    let max_a = Arc::clone(&max_overlap);

    let t1 = thread::spawn(move || {
        let target = CertSyncTarget {
            manager: &mgr_a,
            server_path: &srv_a,
            activation_gen: &gen_a,
            expected_gen: 7,
            daemon_epoch: &ep_a,
            last_synced_cert_serial: &ser_a,
            cert_renewed: &flag_a,
            event_waker: &wake_a,
        };
        syncer_a
            .sync_if_changed_with(
                &target,
                Some("s-1"),
                2,
                || Ok(sample_public_cert("s-1")),
                |_| {
                    let cur = inf_a.fetch_add(1, Ordering::SeqCst) + 1;
                    max_a.fetch_max(cur, Ordering::SeqCst);
                    let _ = entered_tx.send(());
                    release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                    inf_a.fetch_sub(1, Ordering::SeqCst);
                    Ok(true)
                },
            )
            .unwrap()
    });

    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    let syncer_b = Arc::clone(&ctx.syncer);
    let mgr_b = Arc::clone(&ctx.manager);
    let srv_b = ctx.server_path.clone();
    let gen_b = Arc::clone(&ctx.activation_gen);
    let ep_b = Arc::clone(&ctx.daemon_epoch);
    let ser_b = Arc::clone(&ctx.last_synced_cert_serial);
    let flag_b = Arc::clone(&ctx.cert_renewed);
    let wake_b = Arc::clone(&ctx.event_waker);
    let inf_b = Arc::clone(&in_flight);
    let max_b = Arc::clone(&max_overlap);

    let t2 = thread::spawn(move || {
        let target = CertSyncTarget {
            manager: &mgr_b,
            server_path: &srv_b,
            activation_gen: &gen_b,
            expected_gen: 7,
            daemon_epoch: &ep_b,
            last_synced_cert_serial: &ser_b,
            cert_renewed: &flag_b,
            event_waker: &wake_b,
        };
        syncer_b
            .sync_if_changed_with(
                &target,
                Some("s-1"),
                2,
                || Ok(sample_public_cert("s-1")),
                |_| {
                    let cur = inf_b.fetch_add(1, Ordering::SeqCst) + 1;
                    max_b.fetch_max(cur, Ordering::SeqCst);
                    inf_b.fetch_sub(1, Ordering::SeqCst);
                    Ok(true)
                },
            )
            .unwrap()
    });

    let _ = release_tx.send(());
    assert!(t1.join().unwrap());
    // 第二个并发调用拿锁后发现 serial 已更新为 s-1，应直接跳过零重复写盘
    assert!(!t2.join().unwrap());
    assert_eq!(max_overlap.load(Ordering::SeqCst), 1);
    let _ = std::fs::remove_dir_all(&root);
}
