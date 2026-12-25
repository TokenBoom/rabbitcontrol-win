//! `rc-ui` 守护服务凭据纳管、启动交接自愈、统一 Token 路由与公开证书同步（GUI-free，零 `unsafe`）。
//!
//! 职责边界：
//! - 仅当 `config_paths::config_dir() == config_paths::user_config_dir()` 时启用守护纳管联动
//!   （自定义 `RC_CONFIG_DIR` 诊断模式严格隔离）；
//! - 永远不向本地磁盘回写从守护服务取回的短期 `access_token`（`refresh_token == ""`）；
//! - `HandoffInProgress` / `Stopping` 映射为瞬态网络退避，绝不触发 `ReloginRequired` 或踢回登录页；
//! - `DaemonAuthWatcher` 以可瞬时中断的 15 秒轮询同步公开设备证书与代次变化。

#[path = "daemon_auth_watcher.rs"]
mod watcher;

pub use watcher::DaemonAuthWatcher;

use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rc_appcore::agent_state::AgentState;
use rc_appcore::daemon_ipc::{
    self, BindingState, BindingStatus, DaemonAuthError, DaemonCertBundle, DaemonManagedMarker,
    EnrollBundle, EnrollMode, PublicDeviceCert, SanitizedAuthSession, ServicePrefs,
};
use rc_client_core::app_prefs::{self, AppPrefs};
use rc_client_core::auth_client::{self, AuthClientError, AuthSessionManager};
use rc_client_core::cert_manager::DeviceCertMetadata;
use rc_client_core::config_paths::{self, acquire_file_lock};
use rc_client_core::server_config::{self, parse_device_id_input};
use rc_win32core::session_probe::{
    current_user_sid_string, probe_windows_service_presence, ServicePresence,
};

/// 守护服务 SCM 名称（与 `rc-daemon` 保持一致）。
pub const DAEMON_SERVICE_NAME: &str = "RabbitControlDaemon";
/// 跨进程 `auth.json.lock` 获取超时（对齐 Core `AuthMaintainer` 20s 锁窗）。
const AUTH_LOCK_TIMEOUT: Duration = Duration::from_secs(20);
/// 出站建连前判定本地设备证书临期阈值（24 小时）。
const CERT_PRECONNECT_REFRESH_LEAD_SECS: u64 = 24 * 60 * 60;

/// 当前进程是否使用默认用户配置目录（自定义 `RC_CONFIG_DIR` 诊断模式返回 `false`）。
pub fn is_standard_user_config_dir() -> bool {
    config_paths::config_dir() == config_paths::user_config_dir()
}

/// 守护服务在当前环境下是否可达（仅标准用户目录生效）。
pub fn is_daemon_service_reachable() -> bool {
    is_standard_user_config_dir() && daemon_ipc::reachable_fast()
}

/// 启动前对崩溃残留 `auth.json.handoff` 与陈旧 `daemon-managed.json` 执行幂等自愈。
///
/// 必须在构造 `AuthRuntime` 之前调用，确保 `has_saved_session()` 与 `restore_session()` 读到一致磁盘态。
pub fn reconcile_startup_handoff() {
    if !is_standard_user_config_dir() {
        return;
    }
    let auth_path = auth_client::default_auth_path();
    let staging_path = DaemonManagedMarker::handoff_staging_path();
    let marker_path = DaemonManagedMarker::default_path();
    if !staging_path.exists() && !marker_path.exists() {
        return;
    }
    let Some(_lock) = acquire_file_lock(&auth_path, AUTH_LOCK_TIMEOUT) else {
        tracing::warn!("[daemon-auth] 启动自愈获取 auth.json.lock 超时，跳过本次自愈");
        return;
    };
    let had_staging = staging_path.exists();
    let status = daemon_ipc::binding_status();
    let presence = if matches!(status, Err(DaemonAuthError::NotRunning)) {
        Some(probe_windows_service_presence(DAEMON_SERVICE_NAME))
    } else {
        None
    };
    reconcile_startup_files(
        &auth_path,
        &staging_path,
        &marker_path,
        status.as_ref(),
        presence,
    );
    if had_staging
        && !staging_path.exists()
        && matches!(
            status,
            Ok(ref st) if matches!(st.state, BindingState::BoundSelf | BindingState::ReloginRequired)
        )
    {
        // 上次停服交还中途崩溃后守护可能仍处于 120s 冻结窗内：立即解除冻结窗恢复刷新
        let _ = daemon_ipc::abort_handoff_resume();
    }
}

/// 纯文件状态机版本的启动自愈逻辑（供单元测试直接覆盖全部分支）。
pub(crate) fn reconcile_startup_files(
    auth_path: &Path,
    staging_path: &Path,
    marker_path: &Path,
    status: Result<&BindingStatus, &DaemonAuthError>,
    service_presence: Option<ServicePresence>,
) {
    if staging_path.exists() {
        match status {
            Ok(st)
                if matches!(
                    st.state,
                    BindingState::BoundSelf | BindingState::ReloginRequired
                ) =>
            {
                // 守护服务仍持有绑定（例如上次停服前崩溃或 UAC 取消）：删除未转正的暂存文件
                let _ = std::fs::remove_file(staging_path);
                tracing::info!("[daemon-auth] 清理未转正的 auth.json.handoff（守护仍持有绑定）");
            }
            Ok(st) if st.state == BindingState::Unbound => {
                if promote_handoff_file(staging_path, auth_path).is_ok() {
                    let _ = std::fs::remove_file(marker_path);
                    tracing::info!("[daemon-auth] 启动自愈：守护已解绑，已转正 auth.json.handoff");
                }
            }
            Err(DaemonAuthError::NotRunning)
                if service_presence == Some(ServicePresence::NotInstalled) =>
            {
                if promote_handoff_file(staging_path, auth_path).is_ok() {
                    let _ = std::fs::remove_file(marker_path);
                    tracing::info!("[daemon-auth] 启动自愈：服务已卸载，已转正 auth.json.handoff");
                }
            }
            _ => {
                // 服务重启中或瞬态错误：保持原样等待下次恢复
                tracing::debug!("[daemon-auth] 保留 auth.json.handoff 等待守护态明确");
            }
        }
        return;
    }

    if marker_path.exists() {
        let should_clear_marker = match status {
            Ok(st) => matches!(
                st.state,
                BindingState::Unbound | BindingState::BoundOtherUser
            ),
            Err(DaemonAuthError::NotRunning) => {
                service_presence == Some(ServicePresence::NotInstalled)
            }
            _ => false,
        };
        if should_clear_marker {
            let _ = std::fs::remove_file(marker_path);
            tracing::info!("[daemon-auth] 已清理陈旧 daemon-managed.json");
        }
    }
}

/// 将 `auth.json.handoff` 原子替换为正式 `auth.json`（含 Windows 共享冲突 3×10ms 短重试）。
pub fn promote_handoff_file(staging_path: &Path, auth_path: &Path) -> Result<(), String> {
    let mut last_err = None;
    for attempt in 0..3 {
        match std::fs::rename(staging_path, auth_path) {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if attempt < 2 {
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
    Err(format!(
        "转正交还凭据失败：{}",
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "未知错误".to_string())
    ))
}

/// 将 `StoredAuthSession` 原子写入暂存文件 `auth.json.handoff`（绝不覆写正式 `auth.json`）。
pub fn write_handoff_staging_file(
    session: &auth_client::StoredAuthSession,
) -> Result<PathBuf, String> {
    let staging = DaemonManagedMarker::handoff_staging_path();
    if let Some(parent) = staging.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败：{e}"))?;
    }
    let bytes =
        serde_json::to_vec_pretty(session).map_err(|e| format!("序列化暂存会话失败：{e}"))?;
    let tmp = staging.with_extension(format!("handoff.{}.tmp", std::process::id()));
    std::fs::write(&tmp, &bytes).map_err(|e| format!("写入交还临时文件失败：{e}"))?;
    let mut last_err = None;
    for attempt in 0..3 {
        match std::fs::rename(&tmp, &staging) {
            Ok(()) => return Ok(staging),
            Err(err) => {
                last_err = Some(err);
                if attempt < 2 {
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
    let _ = std::fs::remove_file(&tmp);
    Err(format!(
        "替换交还暂存文件失败：{}",
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "未知错误".to_string())
    ))
}

/// 当前登录 Windows 账号是否处于守护服务凭据纳管态。
pub fn is_daemon_managed_for_current_user() -> bool {
    if !is_standard_user_config_dir() {
        return false;
    }
    let has_marker = has_current_user_managed_marker();
    match daemon_ipc::binding_status() {
        Ok(st) => matches!(
            st.state,
            BindingState::BoundSelf | BindingState::ReloginRequired
        ),
        Err(DaemonAuthError::HandoffInProgress | DaemonAuthError::Stopping) => true,
        Err(DaemonAuthError::NotRunning) => {
            has_marker
                && probe_windows_service_presence(DAEMON_SERVICE_NAME)
                    != ServicePresence::NotInstalled
        }
        Err(_) => has_marker,
    }
}

/// 检查当前用户是否具备可通过守护服务恢复的持久化登录态。
pub fn has_daemon_saved_session() -> bool {
    if !is_standard_user_config_dir() {
        return false;
    }
    match daemon_ipc::binding_status() {
        Ok(st) => st.state == BindingState::BoundSelf,
        Err(DaemonAuthError::HandoffInProgress | DaemonAuthError::Stopping) => {
            has_current_user_managed_marker()
        }
        Err(DaemonAuthError::NotRunning) => {
            has_current_user_managed_marker()
                && probe_windows_service_presence(DAEMON_SERVICE_NAME)
                    != ServicePresence::NotInstalled
        }
        Err(_) => has_current_user_managed_marker(),
    }
}

/// 纯本地无 IPC 检查当前用户是否存在有效的 `daemon-managed.json` 标记（供 UI 线程零阻塞读取）。
pub fn has_current_user_managed_marker_local() -> bool {
    is_standard_user_config_dir() && has_current_user_managed_marker()
}

fn has_current_user_managed_marker() -> bool {
    let Some(marker) = DaemonManagedMarker::load_from(&DaemonManagedMarker::default_path()) else {
        return false;
    };
    match current_user_sid_string() {
        Some(sid) => marker.owner_sid == sid,
        None => true,
    }
}

/// 统一获取有效 `access_token`（纳管态单点走 `rc-daemon`，非纳管态走本地 `AuthSessionManager`）。
pub fn ensure_valid_token_unified(manager: &AuthSessionManager) -> Result<String, AuthClientError> {
    if !is_daemon_managed_for_current_user() {
        return manager.ensure_valid_access_token();
    }
    fetch_daemon_token(manager, None)
}

/// 统一在 REST 401 后刷新 `access_token`。
pub fn refresh_after_unauthorized_unified(
    manager: &AuthSessionManager,
    failed_access_token: &str,
) -> Result<String, AuthClientError> {
    if !is_daemon_managed_for_current_user() {
        return manager.refresh_after_unauthorized(failed_access_token);
    }
    fetch_daemon_token(manager, Some(failed_access_token))
}

fn fetch_daemon_token(
    manager: &AuthSessionManager,
    failed_access_token: Option<&str>,
) -> Result<String, AuthClientError> {
    match daemon_ipc::ensure_access_token(failed_access_token) {
        Ok(sanitized) => {
            let token = sanitized.access_token.clone();
            manager.apply_external_session(sanitized.into_memory_stored_session());
            Ok(token)
        }
        Err(DaemonAuthError::ReloginRequired(msg)) => {
            manager.wipe_local_credentials();
            Err(AuthClientError::ReloginRequired(msg))
        }
        Err(DaemonAuthError::HandoffInProgress | DaemonAuthError::Stopping) => Err(
            AuthClientError::Network("后台服务正在交接登录态，请稍候".to_string()),
        ),
        Err(DaemonAuthError::NotRunning) => {
            // 停服交还刚完成：若本地已有正式 auth.json，立即重载并回退本地单点刷新
            if auth_client::load_auth_session(&manager.auth_path()).is_some() {
                let _ = manager.reload_from_disk();
                if let Some(failed) = failed_access_token {
                    return manager.refresh_after_unauthorized(failed);
                }
                return manager.ensure_valid_access_token();
            }
            Err(AuthClientError::Network("后台守护服务未运行".to_string()))
        }
        Err(DaemonAuthError::Network(msg) | DaemonAuthError::Other(msg)) => {
            Err(AuthClientError::Network(msg))
        }
        Err(DaemonAuthError::Denied(msg)) => Err(AuthClientError::Config(msg)),
    }
}

/// 将守护服务的公开设备证书、CA 与设备标识同步到本地用户配置目录（绝不含私钥）。
pub fn sync_public_cert_to_user_disk(
    manager: &AuthSessionManager,
    server_path: &Path,
    pub_cert: &PublicDeviceCert,
) -> Result<bool, String> {
    let mut changed = false;
    let cert_mgr = manager.cert_manager();
    let current_serial = cert_mgr.load_device_cert().map(|(_, meta)| meta.serial_hex);
    if current_serial.as_deref() != Some(pub_cert.meta.serial_hex.as_str()) {
        cert_mgr.save_device_cert(&pub_cert.cert_pem, &pub_cert.meta)?;
        changed = true;
    }

    let mut cfg = server_config::load_from_path(server_path);
    let mut cfg_dirty = false;
    if let Some(ca) = pub_cert.ca_cert_pem.as_deref() {
        if !ca.trim().is_empty() && cfg.ca_cert_pem.as_deref() != Some(ca) {
            cfg.ca_cert_pem = Some(ca.to_string());
            cfg_dirty = true;
            changed = true;
        }
    }
    if let Some(pk) = pub_cert.server_auth_pubkey_hex.as_deref() {
        if !pk.trim().is_empty() && cfg.server_auth_pubkey_hex.as_deref() != Some(pk) {
            cfg.server_auth_pubkey_hex = Some(pk.to_string());
            cfg_dirty = true;
        }
    }
    if let Some(did) = pub_cert.device_id.as_deref() {
        if let Some(norm) = parse_device_id_input(did) {
            if cfg.cached_device_id.as_deref() != Some(norm.as_str()) {
                cfg.cached_device_id = Some(norm);
                cfg_dirty = true;
            }
        }
    }
    if let Some(dkey) = pub_cert.device_key.as_deref() {
        if !dkey.trim().is_empty() && cfg.device_key != dkey {
            cfg.device_key = dkey.to_string();
            cfg_dirty = true;
        }
    }
    if cfg_dirty {
        server_config::save_to_path(server_path, &cfg)?;
        manager.update_server_config(cfg);
    }
    if let (Some(sess), Some(did)) = (
        manager.current_session(),
        pub_cert
            .device_id
            .as_deref()
            .and_then(parse_device_id_input)
            .or_else(|| manager.server_config().cached_device_id),
    ) {
        cert_mgr.set_expected_binding(&sess.user_id, &did);
    }
    Ok(changed)
}

/// 出站建连 `build_mtls()` 前兜底自愈：若本地公开设备证书缺失或临期（≤24h）且处于守护纳管态，
/// 立即向守护拉取最新公开证书落盘，防第 7 天续签窗口出站建连失败。
pub fn ensure_mtls_certs_fresh_before_connect(manager: &AuthSessionManager, server_path: &Path) {
    if !is_daemon_managed_for_current_user() {
        return;
    }
    let now = now_unix_sec();
    let needs_sync = match manager.cert_manager().load_device_cert_metadata() {
        None => true,
        Some(meta) => {
            meta.expires_at_unix_sec <= now.saturating_add(CERT_PRECONNECT_REFRESH_LEAD_SECS)
        }
    };
    if !needs_sync {
        return;
    }
    match daemon_ipc::get_public_device_cert() {
        Ok(pub_cert) => {
            if let Err(err) = sync_public_cert_to_user_disk(manager, server_path, &pub_cert) {
                tracing::warn!("[daemon-auth] 建连前同步守护公开证书失败：{err}");
            }
        }
        Err(err) => {
            tracing::debug!("[daemon-auth] 建连前拉取守护公开证书失败（忽略并继续）：{err}");
        }
    }
}

/// 将本机当前登录会话原子纳管至 `rc-daemon`（在 `auth.json.lock` 下执行：先落盘 `daemon-managed.json` 再删 `auth.json`）。
///
/// 返回 `Ok(None)` 表示守护未运行、非标准目录或已绑定其他 Windows 账号（调用方保持便携态即可）。
pub fn enroll_session_to_daemon(
    manager: &AuthSessionManager,
    server_path: &Path,
    mode: EnrollMode,
) -> Result<Option<SanitizedAuthSession>, String> {
    if !is_daemon_service_reachable() {
        return Ok(None);
    }
    let auth_path = manager.auth_path();
    let Some(_lock) = acquire_file_lock(&auth_path, AUTH_LOCK_TIMEOUT) else {
        return Err("等待认证文件锁超时，无法同步登录态到后台服务".to_string());
    };
    let stored = auth_client::load_auth_session(&auth_path)
        .or_else(|| manager.current_session())
        .filter(|s| !s.refresh_token.trim().is_empty());
    let Some(stored) = stored else {
        return Ok(None);
    };
    if stored.must_change_password {
        return Ok(None);
    }
    let cfg = server_config::load_from_path(server_path);
    let Some(device_id) = cfg
        .cached_device_id
        .as_deref()
        .and_then(parse_device_id_input)
    else {
        return Ok(None);
    };
    let certs_dir = config_paths::config_dir().join("certs");
    let Some(certs) = read_local_cert_bundle(&certs_dir, &device_id) else {
        return Ok(None);
    };
    let server_json =
        std::fs::read_to_string(server_path).map_err(|e| format!("读取服务器配置失败：{e}"))?;
    let prefs = app_prefs::load_from_path(&app_prefs::default_prefs_path());
    let service_prefs =
        ServicePrefs::from_app_prefs(&prefs, ServicePrefs::resolve_system_proxy_snapshot());
    let host_enabled = AgentState::load().host_enabled;

    let bundle = EnrollBundle {
        mode,
        server_json,
        auth_session: stored,
        certs,
        prefs: service_prefs,
        host_enabled,
    };

    let sanitized = match daemon_ipc::enroll_service_auth(&bundle) {
        Ok(s) => s,
        Err(DaemonAuthError::NotRunning | DaemonAuthError::Denied(_)) => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };

    // 严格原子顺序：先落盘 daemon-managed.json，成功后再删本地 auth.json
    let marker_path = DaemonManagedMarker::default_path();
    if let Some(sid) = current_user_sid_string() {
        let marker = DaemonManagedMarker {
            owner_sid: sid,
            user_id: sanitized.user_id.clone(),
            device_id: sanitized.device_id.clone().unwrap_or(device_id),
            auth_epoch: sanitized.auth_epoch,
        };
        if let Err(err) = DaemonManagedMarker::save_to(&marker_path, &marker) {
            tracing::warn!("[daemon-auth] 写入 daemon-managed.json 失败（保留 auth.json）：{err}");
        } else if auth_path.exists() {
            if let Err(err) = std::fs::remove_file(&auth_path) {
                tracing::warn!("[daemon-auth] 纳管后清理本地 auth.json 失败：{err}");
            }
        }
    }
    drop(_lock);

    manager.apply_external_session(sanitized.into_memory_stored_session());
    if let Ok(pub_cert) = daemon_ipc::get_public_device_cert() {
        let _ = sync_public_cert_to_user_disk(manager, server_path, &pub_cert);
    }
    Ok(Some(sanitized))
}

/// 异步将 7 字段白名单偏好与 `host_enabled` 同步至 `rc-daemon`（仅当前用户 `BoundSelf` 时执行）。
pub fn sync_prefs_to_daemon_async(prefs: AppPrefs, host_enabled: bool) {
    if !is_standard_user_config_dir() {
        return;
    }
    let _ = thread::Builder::new()
        .name("rc-ui-sync-daemon-prefs".to_string())
        .spawn(move || {
            let Ok(st) = daemon_ipc::binding_status() else {
                return;
            };
            if st.state != BindingState::BoundSelf {
                return;
            }
            let service_prefs =
                ServicePrefs::from_app_prefs(&prefs, ServicePrefs::resolve_system_proxy_snapshot());
            if let Err(err) = daemon_ipc::sync_service_prefs(&service_prefs, host_enabled) {
                tracing::debug!("[daemon-auth] 同步偏好到守护服务失败：{err}");
            }
        });
}

/// 移除本地纳管标记（用于登出、换服或确认解绑时）。
pub fn remove_managed_marker() {
    let path = DaemonManagedMarker::default_path();
    if path.exists() {
        let _ = std::fs::remove_file(&path);
    }
}

fn read_local_cert_bundle(certs_dir: &Path, expected_device_id: &str) -> Option<DaemonCertBundle> {
    let ed_bytes = std::fs::read(certs_dir.join("device_ed25519.pk8")).ok()?;
    if ed_bytes.is_empty() {
        return None;
    }
    let tls_key_pem = std::fs::read_to_string(certs_dir.join("device_tls_key.pem")).ok()?;
    let device_cert_pem = std::fs::read_to_string(certs_dir.join("device_cert.pem")).ok()?;
    let meta_raw = std::fs::read_to_string(certs_dir.join("device_cert_meta.json")).ok()?;
    let device_cert_meta: DeviceCertMetadata = serde_json::from_str(&meta_raw).ok()?;
    if parse_device_id_input(&device_cert_meta.device_id).as_deref() != Some(expected_device_id) {
        return None;
    }
    if tls_key_pem.trim().is_empty() || device_cert_pem.trim().is_empty() {
        return None;
    }
    Some(DaemonCertBundle {
        ed25519_pk8_hex: encode_hex(&ed_bytes),
        tls_key_pem,
        device_cert_pem,
        device_cert_meta,
    })
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn now_unix_sec() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
#[path = "daemon_auth_tests.rs"]
mod tests;
