use super::*;
use rc_appcore::daemon_ipc::{EnrollBundle, EnrollMode};
use rc_client_core::auth_client::save_auth_session;
use std::sync::atomic::AtomicUsize;

use rc_appcore::daemon_ipc::DaemonCertBundle;
use rc_client_core::cert_manager::DeviceCertMetadata;

use crate::auth_storage::{decode_pem_first_der, extract_csr_spki};

struct MockSupervisor {
    stop_calls: AtomicUsize,
    reload_calls: AtomicUsize,
}

impl MockSupervisor {
    fn new() -> Self {
        Self {
            stop_calls: AtomicUsize::new(0),
            reload_calls: AtomicUsize::new(0),
        }
    }
}

impl SupervisorControl for MockSupervisor {
    fn stop_prelogin(&self, _session_switching: bool) {
        self.stop_calls.fetch_add(1, Ordering::SeqCst);
    }
    fn ensure_user_agent(&self) {}
    fn notify_prelogin_reload_config(&self) {
        self.reload_calls.fetch_add(1, Ordering::SeqCst);
    }
    fn notify_prelogin_cert_renewed(&self) {}
    fn status_snapshot(&self) -> (String, bool) {
        ("prelogin".to_string(), true)
    }
}

fn temp_paths(tag: &str) -> AuthStoragePaths {
    let root = std::env::temp_dir().join(format!("rc-daemon-auth-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    AuthStoragePaths {
        vault_dir: root.join("daemon-vault"),
        service_config_dir: root.join("service-config"),
        service_cache_dir: root.join("service-cache"),
        enforce_protected_acl: false,
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0F) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(tag);
    if body.len() < 128 {
        out.push(body.len() as u8);
    } else if body.len() <= 0xFF {
        out.push(0x81);
        out.push(body.len() as u8);
    } else {
        out.push(0x82);
        out.push((body.len() >> 8) as u8);
        out.push((body.len() & 0xFF) as u8);
    }
    out.extend_from_slice(body);
    out
}

/// 构造含真实 `SubjectPublicKeyInfo` 与合法 RabbitControl SAN URI 的 X.509 v3 PEM 证书。
fn synthetic_x509_pem(spki_der: &[u8], user_id: &str, device_id: &str) -> String {
    // OID 2.5.29.17 (subjectAltName)
    const OID_SAN: &[u8] = &[0x55, 0x1D, 0x11];
    let uri = format!("urn:rabbitcontrol:user:{user_id}:device:{device_id}");
    let gn_seq = der_tlv(0x30, &der_tlv(0x86, uri.as_bytes()));
    let san_ext = [
        der_tlv(0x06, OID_SAN),
        der_tlv(0x01, &[0x00]),
        der_tlv(0x04, &gn_seq),
    ]
    .concat();
    let exts = der_tlv(0x30, &der_tlv(0x30, &san_ext));
    let mut tbs = Vec::new();
    tbs.extend_from_slice(&der_tlv(0xA0, &der_tlv(0x02, &[0x02]))); // v3
    tbs.extend_from_slice(&der_tlv(0x02, &[0x01])); // serial
    tbs.extend_from_slice(&der_tlv(0x30, &[])); // sig alg
    tbs.extend_from_slice(&der_tlv(0x30, &[])); // issuer
    tbs.extend_from_slice(&der_tlv(0x30, &[])); // validity
    tbs.extend_from_slice(&der_tlv(0x30, &[])); // subject
    tbs.extend_from_slice(spki_der); // matching SubjectPublicKeyInfo
    tbs.extend_from_slice(&der_tlv(0xA3, &exts)); // extensions [3]
    let cert_body = [
        der_tlv(0x30, &tbs),
        der_tlv(0x30, &[]),
        der_tlv(0x03, &[0x00]),
    ]
    .concat();
    let der = der_tlv(0x30, &cert_body);
    format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
        encode_base64(&der)
    )
}

fn make_valid_cert_bundle(tag: &str, user_id: &str, device_id: &str) -> DaemonCertBundle {
    let dir = std::env::temp_dir().join(format!("rc-daemon-certsrc-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cm = CertManager::load_or_init(dir.clone()).expect("生成测试设备密钥");
    let ed25519_pk8 = std::fs::read(dir.join("device_ed25519.pk8")).expect("读取 ed25519");
    let tls_key_pem = cm.tls_key_pem().expect("读取 tls key");
    let csr_pem = cm.generate_csr_pem(None).expect("生成 CSR 提取 SPKI");
    let csr_der = decode_pem_first_der(&csr_pem, "CERTIFICATE REQUEST").expect("解 CSR DER");
    let spki_der = extract_csr_spki(&csr_der).expect("提取 SPKI");
    let cert_pem = synthetic_x509_pem(&spki_der, user_id, device_id);
    let meta = DeviceCertMetadata {
        serial_hex: "01020304".to_string(),
        fingerprint_sha256: "00".repeat(32),
        user_id: user_id.to_string(),
        device_id: device_id.to_string(),
        issued_at_unix_sec: now_unix_sec().saturating_sub(60),
        expires_at_unix_sec: now_unix_sec() + 7 * 86400,
    };
    let _ = std::fs::remove_dir_all(&dir);
    DaemonCertBundle {
        ed25519_pk8_hex: encode_hex(&ed25519_pk8),
        tls_key_pem,
        device_cert_pem: cert_pem,
        device_cert_meta: meta,
    }
}

fn make_enroll_bundle(tag: &str, mode: EnrollMode, must_change_pw: bool) -> EnrollBundle {
    let server_cfg = ServerConfig {
        server_host: "ctrl.example.com".to_string(),
        device_key: "a".repeat(64),
        cached_device_id: Some("123456789".to_string()),
        ..Default::default()
    };
    EnrollBundle {
        mode,
        server_json: serde_json::to_string(&server_cfg).expect("序列化 server.json"),
        auth_session: StoredAuthSession {
            user_id: "user-1".to_string(),
            email: "alice@example.com".to_string(),
            display_name: "Alice".to_string(),
            role: "user".to_string(),
            must_change_password: must_change_pw,
            access_token: "access-token-1".to_string(),
            refresh_token: "refresh-token-1".to_string(),
            access_expires_at_unix_sec: now_unix_sec() + 900,
            server_host: "ctrl.example.com".to_string(),
            api_port: 21118,
        },
        certs: make_valid_cert_bundle(tag, "user-1", "123456789"),
        prefs: ServicePrefs::default(),
        host_enabled: true,
    }
}

#[test]
fn enroll_rejects_must_change_password_and_corrupt_or_mismatched_keys() {
    let paths = temp_paths("reject-cases");
    let sup = MockSupervisor::new();
    let svc = DaemonAuthService::load(paths.clone(), Arc::new(AtomicUsize::new(0)), None, None);

    // 1. 强制改密态被拒
    let bad_pw = make_enroll_bundle("reject-pw", EnrollMode::MigrateIfUnbound, true);
    let err = svc
        .enroll_service_auth(b"sid-a", "S-1-5-21-a", false, bad_pw, &sup)
        .unwrap_err();
    assert!(matches!(err, DaemonAuthError::Denied(_)));

    // 2. 损坏的 Ed25519 密钥（防止 load_or_init 静默重建放行）
    let mut bad_ed = make_enroll_bundle("reject-ed", EnrollMode::MigrateIfUnbound, false);
    bad_ed.certs.ed25519_pk8_hex = "deadbeef".to_string();
    assert!(svc
        .enroll_service_auth(b"sid-a", "S-1-5-21-a", false, bad_ed, &sup)
        .is_err());

    // 3. 证书与 TLS 私钥不配对（来自另一对密钥的证书）
    let mut mismatch = make_enroll_bundle("reject-mm1", EnrollMode::MigrateIfUnbound, false);
    let other_certs = make_valid_cert_bundle("reject-mm2", "user-1", "123456789");
    mismatch.certs.device_cert_pem = other_certs.device_cert_pem;
    assert!(svc
        .enroll_service_auth(b"sid-a", "S-1-5-21-a", false, mismatch, &sup)
        .is_err());

    assert!(!paths.vault_auth_path().exists());
    assert!(!paths.service_config_dir.join("auth.json").exists());
    let _ = std::fs::remove_dir_all(paths.vault_dir.parent().unwrap());
}

#[test]
fn enroll_idempotent_migrate_handoff_freeze_epoch_monotonic_and_cold_reload() {
    let paths = temp_paths("lifecycle");
    let sup = MockSupervisor::new();
    let stopping = Arc::new(AtomicUsize::new(0));
    let svc = DaemonAuthService::load(paths.clone(), Arc::clone(&stopping), None, None);

    // 1. 首次纳管
    let bundle = make_enroll_bundle("lifecycle1", EnrollMode::MigrateIfUnbound, false);
    let sess1 = svc
        .enroll_service_auth(b"sid-a", "S-1-5-21-a", false, bundle, &sup)
        .expect("首次纳管成功");
    assert_eq!(sess1.auth_epoch, 1);
    assert!(paths.vault_auth_path().exists());
    assert!(!paths.service_config_dir.join("auth.json").exists());

    // 2. 冷启动重启离线重载（模拟过期 access_token，load() 零网络 I/O 仍保留会话供维护线程刷新）
    let mut expired = load_auth_session(&paths.vault_auth_path()).expect("读取已存会话");
    expired.access_expires_at_unix_sec = 1;
    save_auth_session(&paths.vault_auth_path(), &expired).expect("写入过期 token");
    let reloaded =
        DaemonAuthService::load(paths.clone(), Arc::new(AtomicUsize::new(0)), None, None);
    assert_eq!(
        reloaded.binding_status(b"sid-a", false, &sup).state,
        BindingState::BoundSelf
    );
    assert!(reloaded
        .prelogin_binding_snapshot()
        .is_some_and(|snap| snap.eligible));

    // 3. 其他用户视角为 BoundOtherUser，不能读取 owner 信息
    let other_status = svc.binding_status(b"sid-b", false, &sup);
    assert_eq!(other_status.state, BindingState::BoundOtherUser);
    assert!(other_status.device_id.is_none());

    // 4. 同用户再次 MigrateIfUnbound 幂等返回现有 epoch 不覆盖
    let bundle2 = make_enroll_bundle("lifecycle2", EnrollMode::MigrateIfUnbound, false);
    let sess2 = svc
        .enroll_service_auth(b"sid-a", "S-1-5-21-a", false, bundle2, &sup)
        .expect("幂等迁移");
    assert_eq!(sess2.auth_epoch, 1);

    // 5. RAII PreloginStoppingGuard 激活期间，SYSTEM ensure_access_token 立即返回 Stopping 且支持嵌套并发
    {
        let g1 = svc.begin_prelogin_stopping();
        let g2 = svc.begin_prelogin_stopping();
        assert_eq!(
            svc.ensure_access_token(true, None, &sup).unwrap_err(),
            DaemonAuthError::Stopping
        );
        drop(g1);
        assert!(svc.is_prelogin_stopping());
        drop(g2);
    }
    assert!(!svc.is_prelogin_stopping());

    // 6. 两阶段停服冻结窗：有效内存 token 可只读返回，强刷返回 HandoffInProgress
    let handed = svc.begin_handoff_to_user(&sup).expect("开启交还冻结窗");
    assert_eq!(handed.refresh_token, "refresh-token-1");
    assert!(svc.ensure_access_token(false, None, &sup).is_ok());
    assert_eq!(
        svc.ensure_access_token(false, Some("access-token-1"), &sup)
            .unwrap_err(),
        DaemonAuthError::HandoffInProgress
    );
    assert!(svc
        .prelogin_binding_snapshot()
        .is_some_and(|snap| !snap.eligible));

    // 7. 回滚解除冻结窗
    svc.abort_handoff_resume();
    assert!(svc
        .prelogin_binding_snapshot()
        .is_some_and(|snap| snap.eligible));

    // 8. expected_auth_epoch 不匹配时忽略撤权；匹配时彻底撤销，重启后 auth_epoch 单调递增不归零
    svc.revoke_service_auth(false, Some(999), &sup)
        .expect("忽略旧 epoch");
    assert_eq!(
        svc.binding_status(b"sid-a", false, &sup).state,
        BindingState::BoundSelf
    );
    svc.revoke_service_auth(false, Some(1), &sup)
        .expect("匹配 epoch 撤权");
    assert_eq!(
        svc.binding_status(b"sid-a", false, &sup).state,
        BindingState::Unbound
    );
    assert!(!paths.vault_auth_path().exists());

    let after_restart =
        DaemonAuthService::load(paths.clone(), Arc::new(AtomicUsize::new(0)), None, None);
    let re_enrolled = after_restart
        .enroll_service_auth(
            b"sid-a",
            "S-1-5-21-a",
            false,
            make_enroll_bundle("lifecycle3", EnrollMode::MigrateIfUnbound, false),
            &sup,
        )
        .expect("撤销重启后重新纳管");
    assert!(
        re_enrolled.auth_epoch > sess1.auth_epoch,
        "auth_epoch 跨撤销与重启必须单调严格递增"
    );

    let _ = std::fs::remove_dir_all(paths.vault_dir.parent().unwrap());
}
