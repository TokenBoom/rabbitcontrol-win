//! `DaemonAuthService` 远端凭据变更（改密、刷新设备码、续签证书）与后台维护线程。
//!
//! 并发不变量与主模块 `auth_service.rs` 完全一致：
//! - 严格遵循 `op_lock -> inner` 锁序；
//! - `op_lock` 绝不跨 `supervisor.stop_prelogin(...)` 持有；
//! - 后台维护循环获取 `op_lock` 后必重新读取最新 `(mgr, device_id)` 与临期状态，杜绝 TOCTOU。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rc_appcore::daemon_ipc::{
    ChangePasswordResult, DaemonAuthError, PublicDeviceCert, SanitizedAuthSession,
};
use rc_appcore::named_pipe::OwnedEvent;
use rc_client_core::app_prefs;
use rc_client_core::auth_client::{AuthHttpClient, BindDeviceRequest};
use rc_client_core::server_config::{self, generate_device_key, parse_device_id_input};

use crate::auth_storage::{now_unix_sec, save_binding_record, SupervisorControl};

use super::{
    DaemonAuthService, MAINT_HEALTHY_WAIT_SECS, MAINT_IDLE_WAIT_SECS,
    MAINT_TOKEN_REFRESH_LEAD_SECS, NETWORK_BACKOFF_SECS,
};

impl DaemonAuthService {
    /// 纳管态单点修改密码并立即续签全新设备证书（`change-password`）。
    pub fn change_password(
        &self,
        current_password: &str,
        new_password: &str,
        supervisor: &dyn SupervisorControl,
    ) -> Result<ChangePasswordResult, DaemonAuthError> {
        let outcome: Result<(ChangePasswordResult, bool), (DaemonAuthError, bool)> = (|| {
            let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
            if self.is_shutting_down() {
                return Err((DaemonAuthError::Stopping, false));
            }
            let (mgr, device_id) = {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if guard.is_handoff_active(Instant::now()) {
                    return Err((DaemonAuthError::HandoffInProgress, false));
                }
                let Some(ref b) = guard.binding else {
                    return Err((
                        DaemonAuthError::ReloginRequired("后台服务尚未绑定账号".to_string()),
                        false,
                    ));
                };
                let Some(ref mgr) = guard.manager else {
                    return Err((
                        DaemonAuthError::ReloginRequired("后台认证管理器未就绪".to_string()),
                        false,
                    ));
                };
                (Arc::clone(mgr), b.device_id.clone())
            };

            let updated = mgr
                .change_password(current_password, new_password)
                .map_err(|err| self.record_auth_client_error(err))?;

            let _ = mgr.cert_manager().clear_device_cert();
            let renew_res = mgr.ensure_device_cert(&device_id);
            let new_serial = mgr
                .cert_manager()
                .load_device_cert_metadata()
                .map(|m| m.serial_hex);
            if let Err(ref err) = renew_res {
                tracing::warn!(
                    "[rc-daemon/auth] 改密后立即续签设备证书失败（将由维护线程重试）：{err}"
                );
            }

            let next_epoch = {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let next_epoch = guard.auth_epoch.saturating_add(1);
                guard.auth_epoch = next_epoch;
                self.paths.save_persisted_epoch(next_epoch);
                if let Some(ref mut b) = guard.binding {
                    b.auth_epoch = next_epoch;
                    b.relogin_required = false;
                    b.last_error = None;
                    if let Some(ref serial) = new_serial {
                        b.last_cert_serial = Some(serial.clone());
                    }
                    let _ = save_binding_record(&self.paths.vault_binding_path(), b);
                }
                next_epoch
            };

            let renewed_ok = renew_res.is_ok();
            let public_cert = if renewed_ok {
                self.get_public_device_cert().ok()
            } else {
                None
            };
            Ok((
                ChangePasswordResult {
                    session: SanitizedAuthSession::from_stored(
                        &updated,
                        next_epoch,
                        new_serial,
                        Some(device_id),
                    ),
                    public_cert,
                },
                renewed_ok,
            ))
        })();

        match outcome {
            Ok((res, renewed_ok)) => {
                if renewed_ok {
                    supervisor.notify_prelogin_cert_renewed();
                } else {
                    self.wake_maintainer();
                }
                Ok(res)
            }
            Err(recorded) => self.finish_recorded_err(recorded, supervisor),
        }
    }

    /// 纳管态权威刷新设备码（`refresh-device-id`，保持同一 TLS 私钥并签发新设备证书，含 401 刷新重试一次）。
    pub fn refresh_device_id(
        &self,
        supervisor: &dyn SupervisorControl,
    ) -> Result<PublicDeviceCert, DaemonAuthError> {
        let outcome: Result<PublicDeviceCert, (DaemonAuthError, bool)> = (|| {
            let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
            if self.is_shutting_down() {
                return Err((DaemonAuthError::Stopping, false));
            }
            let (mgr, mut server_cfg, user_id) = {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if guard.is_handoff_active(Instant::now()) {
                    return Err((DaemonAuthError::HandoffInProgress, false));
                }
                let Some(ref b) = guard.binding else {
                    return Err((
                        DaemonAuthError::ReloginRequired("后台服务尚未绑定账号".to_string()),
                        false,
                    ));
                };
                let Some(ref mgr) = guard.manager else {
                    return Err((
                        DaemonAuthError::ReloginRequired("后台认证管理器未就绪".to_string()),
                        false,
                    ));
                };
                let Some(ref cfg) = guard.server_config else {
                    return Err((DaemonAuthError::Other("服务端配置缺失".to_string()), false));
                };
                (Arc::clone(mgr), cfg.clone(), b.user_id.clone())
            };

            let token = mgr
                .ensure_valid_access_token()
                .map_err(|err| self.record_auth_client_error(err))?;
            let new_device_key = generate_device_key();
            let prefs = app_prefs::load_from_path(&self.paths.service_prefs_path());
            let hostname = std::env::var("COMPUTERNAME")
                .ok()
                .filter(|s| !s.trim().is_empty());
            let http = AuthHttpClient::from_server_config(&server_cfg)
                .map_err(|err| self.record_auth_client_error(err))?;
            let req = BindDeviceRequest {
                device_key: new_device_key.clone(),
                hostname,
                os: Some("windows".to_string()),
                app_version: Some(env!("CARGO_PKG_VERSION").to_string()),
                arch: Some(std::env::consts::ARCH.to_string()),
                alias: None,
                device_pubkey: Some(mgr.cert_manager().device_pubkey_hex()),
                allow_remote_assist: Some(prefs.allow_remote_assist),
            };
            let bound = match http.bind_device(&token, &req) {
                Ok(b) => b,
                Err(err) if err.is_unauthorized() => {
                    let refreshed = mgr
                        .refresh_after_unauthorized(&token)
                        .map_err(|e| self.record_auth_client_error(e))?;
                    http.bind_device(&refreshed, &req)
                        .map_err(|e| self.record_auth_client_error(e))?
                }
                Err(err) => return Err(self.record_auth_client_error(err)),
            };
            let new_device_id = parse_device_id_input(&bound.device_id).ok_or_else(|| {
                (
                    DaemonAuthError::Other(format!(
                        "服务端返回非法新设备码：{:?}",
                        bound.device_id
                    )),
                    false,
                )
            })?;

            server_cfg.device_key = new_device_key;
            server_cfg.cached_device_id = Some(new_device_id.clone());
            server_config::save_to_path(&self.paths.service_server_path(), &server_cfg)
                .map_err(|e| (DaemonAuthError::Other(e), false))?;
            mgr.update_server_config(server_cfg.clone());
            // 必须先清旧证（clear_device_cert 会清空 expected_binding），再设置新绑定，并立刻提交新 device_id，
            // 避免后续 ensure_device_cert 瞬态失败导致 server.json 与 binding.json 脑裂
            let _ = mgr.cert_manager().clear_device_cert();
            mgr.cert_manager()
                .set_expected_binding(&user_id, &new_device_id);
            {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                guard.server_config = Some(server_cfg);
                if let Some(ref mut b) = guard.binding {
                    b.device_id = new_device_id.clone();
                    b.last_cert_serial = None;
                    b.last_error = None;
                    let _ = save_binding_record(&self.paths.vault_binding_path(), b);
                }
            }

            if let Err(err) = mgr.ensure_device_cert(&new_device_id) {
                self.wake_maintainer();
                return Err(self.record_auth_client_error(err));
            }
            let new_serial = mgr
                .cert_manager()
                .load_device_cert_metadata()
                .map(|m| m.serial_hex);

            {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ref mut b) = guard.binding {
                    b.last_cert_serial = new_serial;
                    b.last_error = None;
                    let _ = save_binding_record(&self.paths.vault_binding_path(), b);
                }
            }
            self.get_public_device_cert().map_err(|e| (e, false))
        })();

        match outcome {
            Ok(cert) => {
                supervisor.notify_prelogin_reload_config();
                supervisor.notify_prelogin_cert_renewed();
                Ok(cert)
            }
            Err(recorded) => {
                supervisor.notify_prelogin_reload_config();
                self.finish_recorded_err(recorded, supervisor)
            }
        }
    }

    /// 纳管态权威手动续签设备证书（`renew-device-cert`）。
    pub fn renew_device_cert(
        &self,
        supervisor: &dyn SupervisorControl,
    ) -> Result<PublicDeviceCert, DaemonAuthError> {
        let outcome: Result<PublicDeviceCert, (DaemonAuthError, bool)> = (|| {
            let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
            if self.is_shutting_down() {
                return Err((DaemonAuthError::Stopping, false));
            }
            let (mgr, device_id) = {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if guard.is_handoff_active(Instant::now()) {
                    return Err((DaemonAuthError::HandoffInProgress, false));
                }
                let Some(ref b) = guard.binding else {
                    return Err((
                        DaemonAuthError::ReloginRequired("后台服务尚未绑定账号".to_string()),
                        false,
                    ));
                };
                let Some(ref mgr) = guard.manager else {
                    return Err((
                        DaemonAuthError::ReloginRequired("后台认证管理器未就绪".to_string()),
                        false,
                    ));
                };
                (Arc::clone(mgr), b.device_id.clone())
            };

            let _ = mgr.cert_manager().clear_device_cert();
            mgr.ensure_device_cert(&device_id)
                .map_err(|err| self.record_auth_client_error(err))?;
            let new_serial = mgr
                .cert_manager()
                .load_device_cert_metadata()
                .map(|m| m.serial_hex);

            {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ref mut b) = guard.binding {
                    b.last_cert_serial = new_serial;
                    b.last_error = None;
                    let _ = save_binding_record(&self.paths.vault_binding_path(), b);
                }
            }
            self.get_public_device_cert().map_err(|e| (e, false))
        })();

        match outcome {
            Ok(cert) => {
                supervisor.notify_prelogin_cert_renewed();
                Ok(cert)
            }
            Err(recorded) => self.finish_recorded_err(recorded, supervisor),
        }
    }

    /// 供后台维护线程执行单拍维护（token 临期刷新 + 设备证书 48h 临期续签），返回下次建议等待时长。
    pub fn maintenance_tick(
        &self,
        supervisor: &dyn SupervisorControl,
        backoff_step: &mut usize,
    ) -> Duration {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_handoff_active(Instant::now()) {
                return Duration::from_secs(MAINT_IDLE_WAIT_SECS);
            }
            let Some(ref b) = guard.binding else {
                *backoff_step = 0;
                return Duration::from_secs(MAINT_IDLE_WAIT_SECS);
            };
            if b.relogin_required {
                *backoff_step = 0;
                return Duration::from_secs(MAINT_IDLE_WAIT_SECS);
            }
            let Some(ref mgr) = guard.manager else {
                return Duration::from_secs(MAINT_IDLE_WAIT_SECS);
            };
            let now_unix = now_unix_sec();
            let need_token = mgr.current_session().is_some_and(|s| {
                now_unix.saturating_add(MAINT_TOKEN_REFRESH_LEAD_SECS)
                    >= s.access_expires_at_unix_sec
            });
            let need_cert = mgr.cert_manager().needs_renewal(now_unix);
            if !need_token && !need_cert {
                *backoff_step = 0;
                return Duration::from_secs(MAINT_HEALTHY_WAIT_SECS);
            }
        }

        // 获取 op_lock 后重新读取最新 (mgr, device_id) 与 need_token/need_cert，彻底消除 TOCTOU
        let mut notify_cert_renewed = false;
        let mut stop_prelogin = false;
        let next_wait = {
            let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
            if self.is_shutting_down() {
                return Duration::from_secs(MAINT_IDLE_WAIT_SECS);
            }
            let (mgr, device_id) = {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if guard.is_handoff_active(Instant::now()) {
                    return Duration::from_secs(MAINT_IDLE_WAIT_SECS);
                }
                let Some(ref b) = guard.binding else {
                    *backoff_step = 0;
                    return Duration::from_secs(MAINT_IDLE_WAIT_SECS);
                };
                if b.relogin_required {
                    *backoff_step = 0;
                    return Duration::from_secs(MAINT_IDLE_WAIT_SECS);
                }
                let Some(ref mgr) = guard.manager else {
                    return Duration::from_secs(MAINT_IDLE_WAIT_SECS);
                };
                (Arc::clone(mgr), b.device_id.clone())
            };

            let now_unix = now_unix_sec();
            let need_token = mgr.current_session().is_some_and(|s| {
                now_unix.saturating_add(MAINT_TOKEN_REFRESH_LEAD_SECS)
                    >= s.access_expires_at_unix_sec
            });
            let need_cert = mgr.cert_manager().needs_renewal(now_unix);
            if !need_token && !need_cert {
                *backoff_step = 0;
                return Duration::from_secs(MAINT_HEALTHY_WAIT_SECS);
            }

            let mut outcome_wait = None;
            if need_token {
                if let Err(err) = mgr.ensure_valid_access_token() {
                    let (mapped, should_stop) = self.record_auth_client_error(err);
                    stop_prelogin = should_stop;
                    outcome_wait = Some(self.backoff_for_error(&mapped, backoff_step));
                }
            }

            if outcome_wait.is_none() && need_cert && !self.is_shutting_down() {
                match mgr.ensure_device_cert(&device_id) {
                    Ok(renewed) => {
                        if renewed {
                            let new_serial = mgr
                                .cert_manager()
                                .load_device_cert_metadata()
                                .map(|m| m.serial_hex);
                            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(ref mut b) = guard.binding {
                                b.last_cert_serial = new_serial;
                                b.last_error = None;
                                let _ = save_binding_record(&self.paths.vault_binding_path(), b);
                            }
                            notify_cert_renewed = true;
                        }
                    }
                    Err(err) => {
                        let (mapped, should_stop) = self.record_auth_client_error(err);
                        stop_prelogin = should_stop;
                        outcome_wait = Some(self.backoff_for_error(&mapped, backoff_step));
                    }
                }
            }

            if let Some(wait) = outcome_wait {
                wait
            } else {
                *backoff_step = 0;
                Duration::from_secs(MAINT_HEALTHY_WAIT_SECS)
            }
        };

        if stop_prelogin {
            supervisor.stop_prelogin(false);
        } else if notify_cert_renewed {
            supervisor.notify_prelogin_cert_renewed();
        }
        next_wait
    }

    fn backoff_for_error(&self, err: &DaemonAuthError, step: &mut usize) -> Duration {
        match err {
            DaemonAuthError::Network(_) => {
                let idx = (*step).min(NETWORK_BACKOFF_SECS.len() - 1);
                *step = (*step).saturating_add(1);
                Duration::from_secs(NETWORK_BACKOFF_SECS[idx])
            }
            _ => {
                *step = 0;
                Duration::from_secs(MAINT_IDLE_WAIT_SECS)
            }
        }
    }
}

/// 后台凭据维护循环（挂载 `NetworkChangeMonitor`，断网恢复瞬间唤醒并清零退避）。
pub fn run_auth_maintainer_loop(
    auth: Arc<DaemonAuthService>,
    supervisor: Arc<dyn SupervisorControl>,
    stop_event: Arc<OwnedEvent>,
    wake_event: Arc<OwnedEvent>,
) {
    let net_woke = Arc::new(AtomicBool::new(false));
    let _net_monitor = rc_win32core::net_monitor::NetworkChangeMonitor::spawn({
        let wake = Arc::clone(&wake_event);
        let net_woke = Arc::clone(&net_woke);
        move || {
            net_woke.store(true, Ordering::Release);
            wake.set();
        }
    });

    let mut backoff_step = 0usize;
    while !stop_event.is_signaled() {
        if net_woke.swap(false, Ordering::AcqRel) {
            backoff_step = 0;
        }
        let wait = auth.maintenance_tick(supervisor.as_ref(), &mut backoff_step);
        wait_event_or_stop(&stop_event, &wake_event, wait);
    }
}

#[allow(unsafe_code)]
fn wait_event_or_stop(stop_event: &OwnedEvent, wake_event: &OwnedEvent, timeout: Duration) {
    use windows::Win32::Foundation::WAIT_OBJECT_0;
    use windows::Win32::System::Threading::{ResetEvent, WaitForMultipleObjects};

    let handles = [stop_event.raw(), wake_event.raw()];
    let ms = timeout.as_millis().min(u128::from(u32::MAX - 1)) as u32;
    let waited = unsafe { WaitForMultipleObjects(&handles, false, ms) };
    if waited == windows::Win32::Foundation::WAIT_EVENT(WAIT_OBJECT_0.0 + 1) {
        unsafe {
            let _ = ResetEvent(wake_event.raw());
        }
    }
}
