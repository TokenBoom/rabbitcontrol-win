//! Session 0 守护服务凭据单点托管与设备证书维护核心（`DaemonAuthService`）。
//!
//! 并发与安全不变量：
//! - **严格无 AB-BA 死锁**：两把锁 `op_lock`（序列化远端网络/写盘）与 `inner`（微秒级内存状态锁），
//!   永远遵循 `op_lock -> inner` 顺序；`inner` 绝不跨 HTTP/管道/`SupervisorControl` 持有；
//!   **`op_lock` 绝不跨 `supervisor.stop_prelogin(...)` 或 `notify_remote_logout(...)` 持有**；
//! - **零启动阻塞 & 断网容错**：`load()` 零网络 I/O，直接从 `daemon-vault/auth.json` 载入 `StoredAuthSession`
//!   并经 `apply_external_session` 注入内存，避免冷启动断网被误标为 `relogin_required` 或阻塞 SCM 启动；
//! - **引用计数 RAII `PreloginStoppingGuard`**：并发 `PrepareUserTakeover` / `enroll` 绝不互相覆盖标志或 panic 泄漏；
//! - **全量 fail-closed 证书/密钥配对校验**：暂存目录校验未静默重建密钥 + DER SPKI 配对 + SAN URI + mTLS；
//! - **单调持久 `auth_epoch`**、**120s 两阶段交还冻结窗**、**改密立即续证** 与 **401 刷新重试**。

#[path = "auth_enroll.rs"]
mod enroll;
#[path = "auth_ops.rs"]
mod ops;

pub use ops::run_auth_maintainer_loop;

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rc_appcore::agent_state::AgentState;
use rc_appcore::daemon_ipc::{
    device_key_sha256_prefix, BindingState, BindingStatus, DaemonAuthError, PublicDeviceCert,
    SanitizedAuthSession, ServicePrefs,
};
use rc_appcore::named_pipe::OwnedEvent;
use rc_client_core::app_prefs;
use rc_client_core::auth_client::{
    delete_auth_session, load_auth_session, AuthClientError, AuthSessionManager, StoredAuthSession,
};
use rc_client_core::cert_manager::CertManager;
use rc_client_core::proxy;
use rc_client_core::server_config::{self, ServerConfig};

pub use crate::auth_storage::{
    auth_error_code, AuthStoragePaths, BindingRecord, PreloginBindingSnapshot, SupervisorControl,
};
use crate::auth_storage::{
    load_binding_record, now_unix_sec, save_binding_record, save_prefs_with_retry,
};

/// 两阶段停服交还冻结窗默认时长（120 秒，超时自动解除防止异常退出永久锁死）。
const HANDOFF_FREEZE_DURATION: Duration = Duration::from_secs(120);
/// 后台维护线程提前刷新 Access Token 的余量（秒，与 Core `TOKEN_REFRESH_LEAD_SECS = 180` 严格对齐）。
const MAINT_TOKEN_REFRESH_LEAD_SECS: u64 = 180;
/// `ensure-access-token` 无锁快速路径要求的最小剩余有效期（秒）。
const FAST_PATH_TOKEN_LEAD_SECS: u64 = 120;
/// 冻结窗内只读返回内存 `access_token` 要求的最小剩余有效期（秒）。
const HANDOFF_READONLY_TOKEN_LEAD_SECS: u64 = 60;
/// 后台维护线程断网快速重试退避阶梯（秒）。
const NETWORK_BACKOFF_SECS: [u64; 5] = [2, 4, 8, 15, 30];
/// 后台维护线程空转最大等待周期（秒）。
const MAINT_IDLE_WAIT_SECS: u64 = 30;
/// 后台维护线程活跃健康巡检周期（秒）。
const MAINT_HEALTHY_WAIT_SECS: u64 = 60;

/// 暂存目录唯一序号，避免并发 `enroll` 碰撞同一临时目录。
static STAGING_SEQ: AtomicU64 = AtomicU64::new(1);

/// 登录前停机引用计数 RAII 守卫（离开作用域自动减 1，免疫并发踩踏与 panic 泄漏）。
pub struct PreloginStoppingGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for PreloginStoppingGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

struct AuthState {
    binding: Option<BindingRecord>,
    auth_epoch: u64,
    manager: Option<Arc<AuthSessionManager>>,
    server_config: Option<ServerConfig>,
    handoff_until: Option<Instant>,
    last_error: Option<String>,
}

impl AuthState {
    fn is_handoff_active(&mut self, now: Instant) -> bool {
        if let Some(until) = self.handoff_until {
            if now < until {
                return true;
            }
            self.handoff_until = None;
        }
        false
    }
}

/// Session 0 守护服务凭据单点托管引擎。
pub struct DaemonAuthService {
    paths: AuthStoragePaths,
    op_lock: Mutex<()>,
    inner: Mutex<AuthState>,
    prelogin_stopping: Arc<AtomicUsize>,
    stop_event: Option<Arc<OwnedEvent>>,
    wake_event: Option<Arc<OwnedEvent>>,
}

impl DaemonAuthService {
    /// 启动时零网络 I/O 加载既有托管状态（未绑定时延迟不初始化 `CertManager`，并初始化全局代理快照）。
    pub fn load(
        paths: AuthStoragePaths,
        prelogin_stopping: Arc<AtomicUsize>,
        stop_event: Option<Arc<OwnedEvent>>,
        wake_event: Option<Arc<OwnedEvent>>,
    ) -> Self {
        let mut state = AuthState {
            binding: None,
            auth_epoch: paths.load_persisted_epoch(),
            manager: None,
            server_config: None,
            handoff_until: None,
            last_error: None,
        };

        // 生产路径启动前校验重解析点，遇篡改严格 fail-closed
        let paths_safe = paths.verify_safe_path(&paths.vault_dir).is_ok()
            && paths.verify_safe_path(&paths.service_config_dir).is_ok()
            && paths.verify_safe_path(&paths.service_certs_dir()).is_ok();
        if !paths_safe {
            let msg = "检测到受保护凭据目录含重解析点/符号链接，已拒绝加载托管凭据".to_string();
            tracing::error!("[rc-daemon/auth] {msg}");
            state.last_error = Some(msg);
            return Self {
                paths,
                op_lock: Mutex::new(()),
                inner: Mutex::new(state),
                prelogin_stopping,
                stop_event,
                wake_event,
            };
        }

        if paths.service_prefs_path().exists() {
            let prefs = app_prefs::load_from_path(&paths.service_prefs_path());
            proxy::set_global_proxy_config(prefs.proxy);
        }

        if let Some(binding) = load_binding_record(&paths.vault_binding_path()) {
            state.auth_epoch = state.auth_epoch.max(binding.auth_epoch);
            let server_cfg = server_config::load_from_path(&paths.service_server_path());
            if let Some(stored) = load_auth_session(&paths.vault_auth_path()) {
                if paths.service_certs_dir().exists() {
                    match CertManager::load_or_init(paths.service_certs_dir()) {
                        Ok(cm) => {
                            cm.set_expected_binding(&binding.user_id, &binding.device_id);
                            let cm = Arc::new(cm);
                            let mgr = Arc::new(AuthSessionManager::new(
                                server_cfg.clone(),
                                paths.vault_auth_path(),
                                cm,
                            ));
                            // 零网络 I/O 注入已落盘会话（即使 access_token 已过期也保留 refresh_token，
                            // 交由后台维护线程与 NetworkChangeMonitor 按 2s..30s 退避无缝刷新）
                            mgr.apply_external_session(stored);
                            state.manager = Some(mgr);
                            state.server_config = Some(server_cfg);
                        }
                        Err(err) => {
                            tracing::warn!("[rc-daemon/auth] 启动加载设备证书目录失败：{err}");
                            state.last_error = Some(err);
                        }
                    }
                }
            }
            state.binding = Some(binding);
        }

        Self {
            paths,
            op_lock: Mutex::new(()),
            inner: Mutex::new(state),
            prelogin_stopping,
            stop_event,
            wake_event,
        }
    }

    /// 递增登录前停机引用计数并返回 RAII 守卫（释放后自动递减，防并发踩踏与 panic 泄漏）。
    pub fn begin_prelogin_stopping(&self) -> PreloginStoppingGuard {
        self.prelogin_stopping.fetch_add(1, Ordering::AcqRel);
        PreloginStoppingGuard {
            counter: Arc::clone(&self.prelogin_stopping),
        }
    }

    /// 当前是否正处于登录前代理停机窗口内。
    pub fn is_prelogin_stopping(&self) -> bool {
        self.prelogin_stopping.load(Ordering::Acquire) > 0
    }

    fn is_shutting_down(&self) -> bool {
        self.stop_event.as_ref().is_some_and(|ev| ev.is_signaled())
    }

    /// 供 `supervisor` 微秒级读取当前是否满足登录前自动被控资格（绝不碰 `op_lock`）。
    pub fn prelogin_binding_snapshot(&self) -> Option<PreloginBindingSnapshot> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let handoff = guard.is_handoff_active(Instant::now());
        let b = guard.binding.as_ref()?;
        let has_manager = guard.manager.is_some();
        let eligible = has_manager
            && !b.relogin_required
            && b.host_enabled
            && !handoff
            && !self.is_prelogin_stopping();
        Some(PreloginBindingSnapshot {
            owner_sid_bytes: b.owner_sid_bytes.clone(),
            owner_sid_str: b.owner_sid_str.clone(),
            device_id: b.device_id.clone(),
            eligible,
        })
    }

    /// 查询调用方视角的绑定状态（`binding-status`）。
    pub fn binding_status(
        &self,
        caller_sid: &[u8],
        caller_is_system: bool,
        supervisor: &dyn SupervisorControl,
    ) -> BindingStatus {
        let (mode, prelogin_ready) = supervisor.status_snapshot();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let _ = guard.is_handoff_active(Instant::now());
        let Some(ref binding) = guard.binding else {
            return BindingStatus {
                state: BindingState::Unbound,
                auth_epoch: guard.auth_epoch,
                device_id: None,
                device_key_sha256_prefix: None,
                cert_serial_hex: None,
                mode,
                prelogin_ready: false,
                host_enabled: true,
                last_error: guard.last_error.clone(),
            };
        };

        let state = if binding.relogin_required {
            if caller_is_system || binding.owner_sid_bytes == caller_sid {
                BindingState::ReloginRequired
            } else {
                BindingState::BoundOtherUser
            }
        } else if caller_is_system || binding.owner_sid_bytes == caller_sid {
            BindingState::BoundSelf
        } else {
            BindingState::BoundOtherUser
        };

        let is_owner_view = !matches!(state, BindingState::BoundOtherUser);
        let device_key_prefix = if is_owner_view {
            guard
                .server_config
                .as_ref()
                .and_then(|cfg| device_key_sha256_prefix(&cfg.device_key))
        } else {
            None
        };
        let cert_serial = if is_owner_view {
            binding.last_cert_serial.clone().or_else(|| {
                guard
                    .manager
                    .as_ref()
                    .and_then(|m| m.cert_manager().load_device_cert_metadata())
                    .map(|meta| meta.serial_hex)
            })
        } else {
            None
        };

        BindingStatus {
            state,
            auth_epoch: binding.auth_epoch,
            device_id: is_owner_view.then(|| binding.device_id.clone()),
            device_key_sha256_prefix: device_key_prefix,
            cert_serial_hex: cert_serial,
            mode,
            prelogin_ready: is_owner_view && prelogin_ready && !binding.relogin_required,
            host_enabled: binding.host_enabled,
            last_error: is_owner_view
                .then(|| {
                    binding
                        .last_error
                        .clone()
                        .or_else(|| guard.last_error.clone())
                })
                .flatten(),
        }
    }

    /// 单点请求有效短期 `access_token`（`ensure-access-token`，绝不返回 `refresh_token`）。
    pub fn ensure_access_token(
        &self,
        caller_is_system: bool,
        failed_access_token: Option<&str>,
        supervisor: &dyn SupervisorControl,
    ) -> Result<SanitizedAuthSession, DaemonAuthError> {
        if caller_is_system && self.is_prelogin_stopping() {
            return Err(DaemonAuthError::Stopping);
        }

        let now_unix = now_unix_sec();
        if failed_access_token.is_none() {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let (Some(ref b), Some(ref mgr)) = (&guard.binding, &guard.manager) {
                if !b.relogin_required {
                    if let Some(sess) = mgr.current_session() {
                        if now_unix.saturating_add(FAST_PATH_TOKEN_LEAD_SECS)
                            < sess.access_expires_at_unix_sec
                        {
                            return Ok(SanitizedAuthSession::from_stored(
                                &sess,
                                b.auth_epoch,
                                b.last_cert_serial.clone(),
                                Some(b.device_id.clone()),
                            ));
                        }
                    }
                }
            }
        }

        let outcome = {
            let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
            if self.is_shutting_down() || (caller_is_system && self.is_prelogin_stopping()) {
                return Err(DaemonAuthError::Stopping);
            }

            let (mgr, epoch, device_id, cert_serial) = {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let handoff_active = guard.is_handoff_active(Instant::now());
                let Some(ref b) = guard.binding else {
                    return Err(DaemonAuthError::ReloginRequired(
                        "后台服务尚未绑定账号".to_string(),
                    ));
                };
                if b.relogin_required {
                    return Err(DaemonAuthError::ReloginRequired(
                        b.last_error
                            .clone()
                            .unwrap_or_else(|| "登录态已失效，请重新登录".to_string()),
                    ));
                }
                let Some(ref mgr) = guard.manager else {
                    return Err(DaemonAuthError::ReloginRequired(
                        "后台认证管理器未就绪".to_string(),
                    ));
                };
                let now_unix = now_unix_sec();
                if let Some(sess) = mgr.current_session() {
                    let rejected_same = failed_access_token.is_some_and(|f| f == sess.access_token);
                    if handoff_active {
                        if !rejected_same
                            && now_unix.saturating_add(HANDOFF_READONLY_TOKEN_LEAD_SECS)
                                < sess.access_expires_at_unix_sec
                        {
                            return Ok(SanitizedAuthSession::from_stored(
                                &sess,
                                b.auth_epoch,
                                b.last_cert_serial.clone(),
                                Some(b.device_id.clone()),
                            ));
                        }
                        return Err(DaemonAuthError::HandoffInProgress);
                    }
                    if !rejected_same
                        && now_unix.saturating_add(FAST_PATH_TOKEN_LEAD_SECS)
                            < sess.access_expires_at_unix_sec
                    {
                        return Ok(SanitizedAuthSession::from_stored(
                            &sess,
                            b.auth_epoch,
                            b.last_cert_serial.clone(),
                            Some(b.device_id.clone()),
                        ));
                    }
                } else if handoff_active {
                    return Err(DaemonAuthError::HandoffInProgress);
                }
                (
                    Arc::clone(mgr),
                    b.auth_epoch,
                    b.device_id.clone(),
                    b.last_cert_serial.clone(),
                )
            };

            let refresh_res = match failed_access_token {
                Some(failed) if !failed.is_empty() => mgr.refresh_after_unauthorized(failed),
                _ => mgr.ensure_valid_access_token(),
            };

            match refresh_res {
                Ok(_) => {
                    let stored = mgr.current_session().ok_or_else(|| {
                        DaemonAuthError::ReloginRequired("刷新后内存会话缺失".to_string())
                    })?;
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard.last_error = None;
                    if let Some(ref mut b) = guard.binding {
                        b.last_error = None;
                    }
                    Ok(SanitizedAuthSession::from_stored(
                        &stored,
                        epoch,
                        cert_serial,
                        Some(device_id),
                    ))
                }
                Err(err) => Err(self.record_auth_client_error(err)),
            }
        };

        match outcome {
            Ok(sanitized) => Ok(sanitized),
            Err((err, should_stop_prelogin)) => {
                if should_stop_prelogin {
                    supervisor.stop_prelogin(false);
                }
                Err(err)
            }
        }
    }

    /// 返回公开设备证书与设备标识（`get-public-device-cert`，绝不返回任何私钥）。
    pub fn get_public_device_cert(&self) -> Result<PublicDeviceCert, DaemonAuthError> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ref mgr) = guard.manager else {
            return Err(DaemonAuthError::ReloginRequired(
                "后台服务尚未绑定设备证书".to_string(),
            ));
        };
        let (cert_pem, meta) = mgr
            .cert_manager()
            .load_device_cert()
            .ok_or_else(|| DaemonAuthError::Other("后台服务尚未签发可用设备证书".to_string()))?;
        let server_cfg = guard.server_config.as_ref();
        let device_id = guard
            .binding
            .as_ref()
            .map(|b| b.device_id.clone())
            .or_else(|| server_cfg.and_then(|c| c.cached_device_id.clone()));
        Ok(PublicDeviceCert {
            cert_pem,
            meta,
            ca_cert_pem: server_cfg.and_then(|c| c.ca_cert_pem.clone()),
            server_auth_pubkey_hex: server_cfg.and_then(|c| c.server_auth_pubkey_hex.clone()),
            device_id,
            device_key: server_cfg
                .map(|c| c.device_key.clone())
                .filter(|k| !k.trim().is_empty()),
        })
    }

    /// 同步 6 字段白名单偏好与 `host_enabled` 至守护服务（`sync-service-prefs`）。
    pub fn sync_service_prefs(
        &self,
        prefs: ServicePrefs,
        host_enabled: bool,
        supervisor: &dyn SupervisorControl,
    ) -> Result<(), DaemonAuthError> {
        {
            let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
            self.paths
                .ensure_all_dirs()
                .map_err(DaemonAuthError::Other)?;
            let clean_prefs = prefs.to_clean_app_prefs();
            save_prefs_with_retry(&self.paths.service_prefs_path(), &clean_prefs)
                .map_err(DaemonAuthError::Other)?;
            let _ = AgentState::save_to(
                &self.paths.service_agent_state_path(),
                &AgentState { host_enabled },
            );
            proxy::set_global_proxy_config(prefs.effective_proxy);

            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref mut b) = guard.binding {
                b.host_enabled = host_enabled;
                save_binding_record(&self.paths.vault_binding_path(), b)
                    .map_err(DaemonAuthError::Other)?;
            }
        }
        // op_lock 已释放后再通知监管停止或重载登录前代理（杜绝 AB-BA 死锁）
        if !host_enabled {
            supervisor.stop_prelogin(false);
        } else {
            supervisor.notify_prelogin_reload_config();
        }
        Ok(())
    }

    /// 撤销守护托管凭据（`revoke-service-auth`，带 `expected_auth_epoch` 防止旧踢线误杀新会话）。
    pub fn revoke_service_auth(
        &self,
        notify_remote: bool,
        expected_auth_epoch: Option<u64>,
        supervisor: &dyn SupervisorControl,
    ) -> Result<(), DaemonAuthError> {
        let remote_ctx = {
            let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());

            {
                let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(expected) = expected_auth_epoch {
                    let current = guard
                        .binding
                        .as_ref()
                        .map(|b| b.auth_epoch)
                        .unwrap_or(guard.auth_epoch);
                    if current != expected {
                        tracing::info!(
                            "[rc-daemon/auth] 忽略过期 epoch 撤权请求（expected={expected}, current={current}）"
                        );
                        return Ok(());
                    }
                }
            }

            let remote_ctx = {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                guard.auth_epoch = guard.auth_epoch.saturating_add(1);
                self.paths.save_persisted_epoch(guard.auth_epoch);
                guard.handoff_until = None;
                guard.last_error = None;
                let device_id = guard.binding.take().map(|b| b.device_id);
                let server_cfg = guard.server_config.take();
                let session = guard
                    .manager
                    .take()
                    .and_then(|mgr| mgr.take_logout_context_and_wipe().1);
                (server_cfg, session, device_id)
            };

            // 清理受保护目录前校验无重解析点（防 Junction 删除 LPE）
            if self.paths.verify_safe_path(&self.paths.vault_dir).is_ok() {
                let _ = delete_auth_session(&self.paths.vault_auth_path());
                let _ = std::fs::remove_file(self.paths.vault_binding_path());
            }
            if self
                .paths
                .verify_safe_path(&self.paths.service_config_dir)
                .is_ok()
            {
                let _ = std::fs::remove_file(self.paths.service_server_path());
                if self
                    .paths
                    .verify_safe_path(&self.paths.service_certs_dir())
                    .is_ok()
                {
                    let _ = std::fs::remove_dir_all(self.paths.service_certs_dir());
                }
            }
            remote_ctx
        };

        // op_lock 已释放后再停登录前代理与通知远端登出，绝不阻塞新登录或造成 AB-BA 死锁
        supervisor.stop_prelogin(false);

        if notify_remote {
            if let (Some(cfg), Some(sess), device_id) = remote_ctx {
                if let Err(err) = AuthSessionManager::notify_remote_logout(
                    &cfg,
                    Some(&sess),
                    device_id.as_deref(),
                ) {
                    tracing::debug!("[rc-daemon/auth] 远端登出通知失败（已清理本地凭据）：{err}");
                }
            }
        }
        Ok(())
    }

    /// 两阶段停服交还 Phase 1（`begin-handoff-to-user`）：开启 120s 冻结窗并返回当前活跃 `StoredAuthSession`。
    pub fn begin_handoff_to_user(
        &self,
        supervisor: &dyn SupervisorControl,
    ) -> Result<StoredAuthSession, DaemonAuthError> {
        let stored = {
            let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(ref b) = guard.binding else {
                return Err(DaemonAuthError::ReloginRequired(
                    "后台服务尚未绑定账号，无需交还".to_string(),
                ));
            };
            if b.relogin_required {
                return Err(DaemonAuthError::ReloginRequired(
                    "登录态已失效，无法交还".to_string(),
                ));
            }
            let stored = guard
                .manager
                .as_ref()
                .and_then(|m| m.current_session())
                .or_else(|| load_auth_session(&self.paths.vault_auth_path()))
                .ok_or_else(|| {
                    DaemonAuthError::ReloginRequired("保险库中无可用登录会话".to_string())
                })?;
            guard.handoff_until = Some(Instant::now() + HANDOFF_FREEZE_DURATION);
            stored
        };

        // handoff_until 已置位（eligible == false）且 op_lock 已释放，安全停登录前代理
        supervisor.stop_prelogin(false);
        tracing::info!("[rc-daemon/auth] 已进入两阶段停服交还冻结窗（120s），暂停远端刷新");
        Ok(stored)
    }

    /// 两阶段停服交还回滚（`abort-handoff-resume`）：无网络阻塞即时解除冻结窗并恢复守护维护。
    pub fn abort_handoff_resume(&self) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.handoff_until = None;
        }
        tracing::info!("[rc-daemon/auth] 已解除停服交还冻结窗，恢复后台凭据维护");
        self.wake_maintainer();
    }

    /// 记录认证错误并更新 `binding.relogin_required`；返回值第二项指示调用方在**释放 `op_lock` 后**停止登录前代理。
    fn record_auth_client_error(&self, err: AuthClientError) -> (DaemonAuthError, bool) {
        let is_relogin = matches!(err, AuthClientError::ReloginRequired(_))
            || err.is_unauthorized()
            || err.is_token_reuse()
            || err.is_password_change_required();
        if is_relogin {
            let msg = err.to_string();
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.last_error = Some(msg.clone());
            if let Some(ref mut b) = guard.binding {
                b.relogin_required = true;
                b.last_error = Some(msg.clone());
                let _ = save_binding_record(&self.paths.vault_binding_path(), b);
            }
            (DaemonAuthError::ReloginRequired(msg), true)
        } else if matches!(err, AuthClientError::Network(_) | AuthClientError::Tls(_)) {
            let msg = err.to_string();
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.last_error = Some(msg.clone());
            (DaemonAuthError::Network(msg), false)
        } else {
            let msg = err.to_string();
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.last_error = Some(msg.clone());
            (DaemonAuthError::Other(msg), false)
        }
    }

    fn finish_recorded_err<T>(
        &self,
        recorded: (DaemonAuthError, bool),
        supervisor: &dyn SupervisorControl,
    ) -> Result<T, DaemonAuthError> {
        let (err, should_stop) = recorded;
        if should_stop {
            supervisor.stop_prelogin(false);
        }
        Err(err)
    }

    fn wake_maintainer(&self) {
        if let Some(ref ev) = self.wake_event {
            ev.set();
        }
    }
}

#[cfg(test)]
#[path = "auth_service_tests.rs"]
mod tests;
