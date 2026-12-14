//! `DaemonAuthService` 纳管前置校验与原子写盘入库实现（拆自 `auth_service.rs` 控文件体积）。

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use rc_appcore::agent_state::AgentState;
use rc_appcore::daemon_ipc::{DaemonAuthError, EnrollBundle, EnrollMode, SanitizedAuthSession};
use rc_client_core::auth_client::{save_auth_session, AuthSessionManager};
use rc_client_core::cert_manager::CertManager;
use rc_client_core::proxy;
use rc_client_core::server_config::{self, parse_device_id_input, ServerConfig};

use super::{AuthState, DaemonAuthService, STAGING_SEQ};
use crate::auth_storage::{
    save_binding_record, save_prefs_with_retry, validate_cert_bundle_basic,
    verify_staged_cert_bundle, write_cert_bundle_files, BindingRecord, SupervisorControl,
};

impl DaemonAuthService {
    fn check_enroll_preconditions(
        guard: &mut AuthState,
        caller_sid_bytes: &[u8],
        caller_is_admin: bool,
        mode: &EnrollMode,
    ) -> Result<Option<SanitizedAuthSession>, DaemonAuthError> {
        if guard.is_handoff_active(Instant::now()) {
            return Err(DaemonAuthError::HandoffInProgress);
        }
        if let Some(ref existing) = guard.binding {
            let same_owner = existing.owner_sid_bytes == caller_sid_bytes;
            match mode {
                EnrollMode::MigrateIfUnbound => {
                    if !same_owner {
                        return Err(DaemonAuthError::Denied(
                            "后台服务已绑定其他 Windows 用户，禁止自动迁移".to_string(),
                        ));
                    }
                    if !existing.relogin_required {
                        if let Some(ref mgr) = guard.manager {
                            if let Some(stored) = mgr.current_session() {
                                let serial = existing.last_cert_serial.clone().or_else(|| {
                                    mgr.cert_manager()
                                        .load_device_cert_metadata()
                                        .map(|m| m.serial_hex)
                                });
                                return Ok(Some(SanitizedAuthSession::from_stored(
                                    &stored,
                                    existing.auth_epoch,
                                    serial,
                                    Some(existing.device_id.clone()),
                                )));
                            }
                        }
                    }
                }
                EnrollMode::ReplaceSession { expected_epoch } => {
                    if !same_owner && !caller_is_admin {
                        return Err(DaemonAuthError::Denied(
                            "覆盖其他 Windows 用户的后台绑定需要管理员权限".to_string(),
                        ));
                    }
                    if let Some(exp) = expected_epoch {
                        if *exp != existing.auth_epoch {
                            return Err(DaemonAuthError::Other(format!(
                                "auth_epoch 冲突：expected={exp}, current={}",
                                existing.auth_epoch
                            )));
                        }
                    }
                }
            }
        } else if let EnrollMode::ReplaceSession {
            expected_epoch: Some(exp),
        } = mode
        {
            if *exp != guard.auth_epoch {
                return Err(DaemonAuthError::Other(format!(
                    "auth_epoch 冲突：expected={exp}, current={}",
                    guard.auth_epoch
                )));
            }
        }
        Ok(None)
    }

    /// 原子纳管用户账号、设备证书与白名单偏好（`enroll-service-auth`）。
    pub fn enroll_service_auth(
        &self,
        caller_sid_bytes: &[u8],
        caller_sid_str: &str,
        caller_is_admin: bool,
        bundle: EnrollBundle,
        supervisor: &dyn SupervisorControl,
    ) -> Result<SanitizedAuthSession, DaemonAuthError> {
        // 1. 无锁 fail-closed 静态校验
        if bundle.auth_session.must_change_password {
            return Err(DaemonAuthError::Denied(
                "账号尚处于强制改密状态，禁止纳管至后台服务".to_string(),
            ));
        }
        if bundle.auth_session.access_token.trim().is_empty()
            || bundle.auth_session.refresh_token.trim().is_empty()
        {
            return Err(DaemonAuthError::Other(
                "纳管载荷缺少完整的 access_token 或 refresh_token".to_string(),
            ));
        }
        let parsed_server_cfg: ServerConfig = serde_json::from_str(&bundle.server_json)
            .map_err(|e| DaemonAuthError::Other(format!("解析纳管 server.json 失败：{e}")))?;
        let raw_device_id = bundle.certs.device_cert_meta.device_id.clone();
        let norm_device_id = parse_device_id_input(&raw_device_id).ok_or_else(|| {
            DaemonAuthError::Other(format!("纳管设备码格式非法：{raw_device_id:?}"))
        })?;
        let ed25519_pk8 = validate_cert_bundle_basic(
            &bundle.certs,
            &bundle.auth_session.user_id,
            &norm_device_id,
        )?;

        // 2. 快速预判幂等 MigrateIfUnbound / 权限 / 冻结窗（无需停登录前代理）
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing_sanitized) = Self::check_enroll_preconditions(
                &mut guard,
                caller_sid_bytes,
                caller_is_admin,
                &bundle.mode,
            )? {
                return Ok(existing_sanitized);
            }
        }

        // 3. 在独立暂存目录完成密钥完整性、DER SPKI 配对、SAN URI 与 mTLS 校验
        self.paths
            .ensure_all_dirs()
            .map_err(DaemonAuthError::Other)?;
        let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
        let staging_dir = self
            .paths
            .service_config_dir
            .join(format!(".enroll-staging-{}-{seq}", std::process::id()));
        self.paths
            .verify_safe_path(&staging_dir)
            .map_err(DaemonAuthError::Other)?;
        let _ = std::fs::remove_dir_all(&staging_dir);
        let stage_res = verify_staged_cert_bundle(
            &staging_dir,
            &bundle.certs,
            &ed25519_pk8,
            &bundle.auth_session.user_id,
            &norm_device_id,
            parsed_server_cfg.ca_cert_pem.as_deref(),
        );
        let _ = std::fs::remove_dir_all(&staging_dir);
        let clean_meta = stage_res.map_err(DaemonAuthError::Other)?;
        let cert_serial = clean_meta.serial_hex.clone();

        // 4. 先置位 RAII prelogin_stopping 并在 **不持 op_lock** 状态下停止登录前代理（根绝 AB-BA 死锁）
        let _stopping_guard = self.begin_prelogin_stopping();
        supervisor.stop_prelogin(false);

        // 5. 获取 op_lock 再次核对前置条件并原子落盘重建 CertManager + AuthSessionManager
        let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_shutting_down() {
            return Err(DaemonAuthError::Stopping);
        }
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing_sanitized) = Self::check_enroll_preconditions(
                &mut guard,
                caller_sid_bytes,
                caller_is_admin,
                &bundle.mode,
            )? {
                return Ok(existing_sanitized);
            }
        }

        self.paths
            .verify_safe_path(&self.paths.service_certs_dir())
            .map_err(DaemonAuthError::Other)?;
        write_cert_bundle_files(
            &self.paths.service_certs_dir(),
            &bundle.certs,
            &ed25519_pk8,
            &clean_meta,
        )
        .map_err(DaemonAuthError::Other)?;

        let mut clean_server_cfg = parsed_server_cfg;
        clean_server_cfg.cached_device_id = Some(norm_device_id.clone());
        server_config::save_to_path(&self.paths.service_server_path(), &clean_server_cfg)
            .map_err(DaemonAuthError::Other)?;

        let clean_prefs = bundle.prefs.to_clean_app_prefs();
        save_prefs_with_retry(&self.paths.service_prefs_path(), &clean_prefs)
            .map_err(DaemonAuthError::Other)?;
        let _ = AgentState::save_to(
            &self.paths.service_agent_state_path(),
            &AgentState {
                host_enabled: bundle.host_enabled,
            },
        );
        proxy::set_global_proxy_config(bundle.prefs.effective_proxy.clone());

        let fresh_cm = Arc::new(
            CertManager::load_or_init(self.paths.service_certs_dir())
                .map_err(DaemonAuthError::Other)?,
        );
        fresh_cm.set_expected_binding(&bundle.auth_session.user_id, &norm_device_id);
        save_auth_session(&self.paths.vault_auth_path(), &bundle.auth_session)
            .map_err(DaemonAuthError::Other)?;

        let fresh_mgr = Arc::new(AuthSessionManager::new(
            clean_server_cfg.clone(),
            self.paths.vault_auth_path(),
            fresh_cm,
        ));
        fresh_mgr.apply_external_session(bundle.auth_session.clone());

        let (next_epoch, sanitized) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let next_epoch = guard.auth_epoch.saturating_add(1);
            let record = BindingRecord {
                owner_sid_str: caller_sid_str.to_string(),
                owner_sid_bytes: caller_sid_bytes.to_vec(),
                user_id: bundle.auth_session.user_id.clone(),
                device_id: norm_device_id.clone(),
                auth_epoch: next_epoch,
                host_enabled: bundle.host_enabled,
                relogin_required: false,
                last_cert_serial: Some(cert_serial.clone()),
                last_error: None,
            };
            save_binding_record(&self.paths.vault_binding_path(), &record)
                .map_err(DaemonAuthError::Other)?;
            self.paths.save_persisted_epoch(next_epoch);
            guard.auth_epoch = next_epoch;
            guard.binding = Some(record);
            guard.manager = Some(fresh_mgr);
            guard.server_config = Some(clean_server_cfg);
            guard.last_error = None;
            let sanitized = SanitizedAuthSession::from_stored(
                &bundle.auth_session,
                next_epoch,
                Some(cert_serial),
                Some(norm_device_id),
            );
            (next_epoch, sanitized)
        };

        tracing::info!(
            "[rc-daemon/auth] 凭据纳管完成（epoch={next_epoch}，device_id={:?}）",
            sanitized.device_id
        );
        self.wake_maintainer();
        Ok(sanitized)
    }
}
