use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use rc_appcore::agent_ipc::{AgentSnapshot, SignalEventsDrain};
use rc_appcore::daemon_ipc::{self, BindingState, DaemonAuthError, EnrollMode};
use rc_client_core::auth_client::{
    self, AuthClientError, AuthHttpClient, AuthMaintainerHandle, AuthSessionManager,
    BindDeviceRequest, MyDeviceInfo,
};
use rc_client_core::cert_manager::CertManager;
use rc_client_core::server_config::{self, ServerConfig};

use crate::biz::daemon_auth::DaemonAuthWatcher;
use crate::biz::{agent_proxy, daemon_auth, settings};

const MAINTAINER_INTERVAL: Duration = Duration::from_secs(30);

/// 登录或恢复会话后的账号与本机设备信息。
#[derive(Debug, Clone)]
pub struct AccountSession {
    pub email: String,
    pub device_id: Option<String>,
    pub devices: Vec<MyDeviceInfo>,
    /// 服务端标记需修改初始密码后再签发设备证书。
    pub must_change_password: bool,
    /// 当前会话是否由 `rc-daemon` 守护服务单点纳管（在工作线程判定，供 UI 线程零阻塞消费）。
    pub daemon_managed: bool,
    /// 代理模式下由后台工作线程预取的首帧代理快照与初始增量事件（消除 `open_main()` UI 线程阻塞 IPC）。
    pub initial_agent_snapshot: Option<(AgentSnapshot, Option<SignalEventsDrain>)>,
}

/// 进程内认证运行时，统一托管会话、设备证书与三模式后台续期/观察线程。
pub struct AuthRuntime {
    server_path: PathBuf,
    manager: Arc<AuthSessionManager>,
    maintainer: Option<AuthMaintainerHandle>,
    daemon_watcher: Option<DaemonAuthWatcher>,
    proxy_mode: bool,
    handoff_paused: Arc<AtomicBool>,
}

impl AuthRuntime {
    /// 初始化认证运行时与本地设备密钥存储。
    pub fn new(proxy_mode: bool, handoff_paused: Arc<AtomicBool>) -> Result<Self, String> {
        let server_path = server_config::default_config_path();
        let cfg = settings::load_config_from(&server_path);
        let cert_mgr = CertManager::default_dir()?;
        let manager = Arc::new(AuthSessionManager::new(
            cfg,
            auth_client::default_auth_path(),
            Arc::new(cert_mgr),
        ));
        Ok(Self {
            server_path,
            manager,
            maintainer: None,
            daemon_watcher: None,
            proxy_mode,
            handoff_paused,
        })
    }

    pub fn server_config(&self) -> ServerConfig {
        self.manager.server_config()
    }

    /// 检查本地（或启动期确认的守护纳管态）是否同时存在已配置服务器与持久化登录凭据（零阻塞 IPC）。
    pub fn has_saved_session(&self, startup_daemon_managed: bool) -> bool {
        if !self.manager.server_config().is_configured() {
            return false;
        }
        auth_client::load_auth_session(&self.manager.auth_path()).is_some()
            || startup_daemon_managed
            || daemon_auth::has_current_user_managed_marker_local()
    }

    pub fn is_logged_in(&self) -> bool {
        self.manager.current_session().is_some()
    }

    pub fn manager(&self) -> Arc<AuthSessionManager> {
        Arc::clone(&self.manager)
    }

    pub fn server_path(&self) -> PathBuf {
        self.server_path.clone()
    }

    /// 按三模式启动对应的后台凭据维护/观察线程（零阻塞 IPC，`daemon_managed` 由后台线程传入）：
    /// 1. 服务纳管模式：仅启 `DaemonAuthWatcher`（绝不启 Core `AuthMaintainer` 防双 RT 轮换）；
    /// 2. 便携代理模式（`proxy_mode == true` 且非服务纳管）：不启本地 `AuthMaintainer`（由 `rc-host-agent` 单点维护）；
    /// 3. 独立回退模式（`proxy_mode == false` 且非服务纳管）：启动 Core `AuthMaintainer` 并注入真实证书续签回调。
    pub fn start_maintainer(
        &mut self,
        daemon_managed: bool,
        on_cert_synced: impl Fn(Option<u64>) + Send + Sync + 'static,
        on_relogin: impl Fn(String) + Send + Sync + 'static,
    ) {
        self.stop_maintainer();
        if daemon_managed {
            tracing::info!("[auth] 服务纳管态：启动 DaemonAuthWatcher（不启本地 AuthMaintainer）");
            self.daemon_watcher = Some(DaemonAuthWatcher::spawn(
                Arc::clone(&self.manager),
                self.server_path.clone(),
                Arc::clone(&self.handoff_paused),
                on_cert_synced,
                on_relogin,
            ));
            return;
        }
        if self.proxy_mode {
            tracing::info!("[auth] 便携代理模式：由 rc-host-agent 单点维护登录态，rc-ui 不启重复 AuthMaintainer");
            return;
        }
        let mgr_for_id = Arc::clone(&self.manager);
        let handle = self.manager.spawn_background_maintainer_with_callbacks(
            MAINTAINER_INTERVAL,
            move || mgr_for_id.server_config().cached_device_id,
            move || on_cert_synced(None),
            on_relogin,
        );
        self.maintainer = Some(handle);
    }

    /// 停止并回收后台维护与观察线程。
    pub fn stop_maintainer(&mut self) {
        if let Some(mut handle) = self.maintainer.take() {
            handle.stop();
        }
        if let Some(mut watcher) = self.daemon_watcher.take() {
            watcher.stop();
        }
    }
}

impl Drop for AuthRuntime {
    fn drop(&mut self) {
        self.stop_maintainer();
    }
}

// 本机标识与认证错误文案下沉到共享 crate（后台被控进程同样需要）
pub use rc_appcore::auth_text::{format_auth_error, format_credentials_error, local_hostname};

/// 探测并保存新服务器配置；若端点变更则清理旧凭据（含守护纳管）并通知后台代理。
#[allow(dead_code)]
pub fn probe_and_save_server(
    manager: &AuthSessionManager,
    server_path: &Path,
    input: &str,
    signal_port: Option<u16>,
    relay_port: Option<u16>,
    proxy_mode: bool,
) -> Result<ServerConfig, String> {
    let (next, _) = probe_and_save_server_with_options(
        manager,
        server_path,
        input,
        None,
        signal_port,
        relay_port,
        None,
        proxy_mode,
    )?;
    Ok(next)
}

/// 探测并保存服务器配置（支持显式端口与期望 Root CA 指纹校验），返回新配置与允许注册标志。
#[allow(clippy::too_many_arguments)]
pub fn probe_and_save_server_with_options(
    manager: &AuthSessionManager,
    server_path: &Path,
    input: &str,
    api_port: Option<u16>,
    signal_port: Option<u16>,
    relay_port: Option<u16>,
    expected_ca_fingerprint_sha256: Option<&str>,
    proxy_mode: bool,
) -> Result<(ServerConfig, bool), String> {
    let current = manager.server_config();
    let (next, endpoint_changed, allow_registration) =
        settings::probe_and_save_server_with_options(
            &current,
            input,
            api_port,
            signal_port,
            relay_port,
            expected_ca_fingerprint_sha256,
            server_path,
        )?;
    if endpoint_changed {
        let daemon_managed = daemon_auth::is_daemon_managed_for_current_user();
        if daemon_managed {
            let _ = daemon_ipc::revoke_service_auth(true, None);
            daemon_auth::remove_managed_marker();
        }
        let (old_cfg, prev_sess) = manager.take_logout_context_and_wipe();
        if !daemon_managed && prev_sess.is_some() {
            let old_did = old_cfg.cached_device_id.clone();
            let _ = thread::Builder::new()
                .name("rc-win-old-logout".to_string())
                .spawn(move || {
                    let _ = AuthSessionManager::notify_remote_logout(
                        &old_cfg,
                        prev_sess.as_ref(),
                        old_did.as_deref(),
                    );
                });
        }
    }
    manager.update_server_config(next.clone());
    if proxy_mode {
        agent_proxy::proxy_reload_auth_and_certs(endpoint_changed);
    }
    Ok((next, allow_registration))
}

/// 向当前锚定的服务器拉取公开认证策略，返回是否开放自助注册。
pub fn fetch_allow_registration(manager: &AuthSessionManager) -> Result<bool, String> {
    let cfg = manager.server_config();
    if !cfg.is_configured() {
        return Ok(true);
    }
    let client = AuthHttpClient::from_server_config(&cfg).map_err(format_auth_error)?;
    client
        .fetch_auth_config()
        .map(|res| res.allow_registration)
        .map_err(format_auth_error)
}

/// 启动时静默恢复会话（支持服务纳管单点恢复、便携代理免竞争恢复与本地恢复）。
pub fn restore_session(
    manager: &AuthSessionManager,
    server_path: &Path,
    proxy_mode: bool,
) -> Result<Option<AccountSession>, String> {
    if !manager.server_config().is_configured() {
        return Ok(None);
    }

    if daemon_auth::is_daemon_managed_for_current_user() {
        match daemon_ipc::ensure_access_token(None) {
            Ok(sanitized) => {
                manager.apply_external_session(sanitized.into_memory_stored_session());
                if let Ok(pub_cert) = daemon_ipc::get_public_device_cert() {
                    let _ =
                        daemon_auth::sync_public_cert_to_user_disk(manager, server_path, &pub_cert);
                }
                if sanitized.must_change_password {
                    return Ok(Some(AccountSession {
                        email: sanitized.email,
                        device_id: None,
                        devices: Vec::new(),
                        must_change_password: true,
                        daemon_managed: true,
                        initial_agent_snapshot: None,
                    }));
                }
                let device_id = sanitized
                    .device_id
                    .or_else(|| manager.server_config().cached_device_id);
                let devices = list_my_devices(manager).unwrap_or_default();
                let initial_agent_snapshot = if proxy_mode {
                    agent_proxy::fetch_initial_snapshot()
                } else {
                    None
                };
                return Ok(Some(AccountSession {
                    email: sanitized.email,
                    device_id,
                    devices,
                    must_change_password: false,
                    daemon_managed: true,
                    initial_agent_snapshot,
                }));
            }
            Err(DaemonAuthError::ReloginRequired(msg)) => {
                manager.wipe_local_credentials();
                return Err(msg);
            }
            Err(DaemonAuthError::HandoffInProgress | DaemonAuthError::Stopping) => {
                return Err("后台服务正在交接登录态，请稍候重试".to_string());
            }
            Err(DaemonAuthError::NotRunning) => {
                // 仅当本地确有完整 auth.json 时回退本地恢复，否则如实报守护未运行
                if auth_client::load_auth_session(&manager.auth_path()).is_none() {
                    return Err("后台守护服务未运行，请启动服务或重新登录".to_string());
                }
            }
            Err(err) => return Err(err.to_string()),
        }
    }

    let restore_result = if proxy_mode {
        // 便携代理模式：避免与正在启动的 rc-host-agent 并发重复签发/写盘设备证书
        manager
            .reload_session_from_disk_without_cert_check()
            .and_then(|opt| match opt {
                Some(_) => {
                    let _ = manager.ensure_valid_access_token()?;
                    Ok(manager.current_session())
                }
                None => Ok(None),
            })
            .map_err(format_auth_error)
    } else {
        manager.restore_on_startup().map_err(format_auth_error)
    };

    let sess = match restore_result {
        Ok(Some(s)) => s,
        Err(err) if err.contains("completed successfully") => {
            tracing::warn!("[auth] restore_on_startup returned success-as-error, ignoring");
            return Ok(None);
        }
        Ok(None) => return Ok(None),
        Err(err) => return Err(err),
    };

    if sess.must_change_password {
        return Ok(Some(AccountSession {
            email: sess.email,
            device_id: None,
            devices: Vec::new(),
            must_change_password: true,
            daemon_managed: false,
            initial_agent_snapshot: None,
        }));
    }

    let device_id = match manager.server_config().cached_device_id {
        Some(did) => {
            if !proxy_mode && manager.cert_manager().load_device_cert().is_none() {
                let _ = manager.ensure_device_cert(&did);
            }
            did
        }
        None => match bind_device_and_ensure_cert(manager, server_path) {
            Ok(did) => did,
            Err(err) => {
                manager.wipe_local_credentials();
                return Err(err);
            }
        },
    };

    // 若后台服务正在运行且尚未纳管（例如 v0.2.22 覆盖升级），在 auth.json.lock 下幂等自动纳管
    let mut daemon_managed = false;
    if daemon_auth::is_daemon_service_reachable() {
        match daemon_auth::enroll_session_to_daemon(
            manager,
            server_path,
            EnrollMode::MigrateIfUnbound,
        ) {
            Ok(Some(_)) => daemon_managed = true,
            Ok(None) => {}
            Err(err) => {
                tracing::warn!("[auth] 启动恢复自动纳管至守护服务失败（保持本地继续）：{err}");
            }
        }
    }

    let devices = list_my_devices(manager).unwrap_or_default();
    let initial_agent_snapshot = if proxy_mode {
        agent_proxy::fetch_initial_snapshot()
    } else {
        None
    };
    Ok(Some(AccountSession {
        email: sess.email,
        device_id: Some(device_id),
        devices,
        must_change_password: false,
        daemon_managed,
        initial_agent_snapshot,
    }))
}

/// 使用邮箱与密码登录，并在成功后绑定本机设备、签发 mTLS 证书、按需纳管至守护服务并通知代理。
pub fn login(
    manager: &AuthSessionManager,
    server_path: &Path,
    email: &str,
    password: &str,
    proxy_mode: bool,
) -> Result<AccountSession, String> {
    if !manager.server_config().is_configured() {
        return Err("请先配置并校验 RabbitControl 服务器地址。".to_string());
    }

    let hostname = local_hostname();
    let sess = manager
        .login(email, password, Some(&hostname), Some(std::env::consts::OS))
        .map_err(format_credentials_error)?;

    if sess.must_change_password {
        return Ok(AccountSession {
            email: sess.email,
            device_id: None,
            devices: Vec::new(),
            must_change_password: true,
            daemon_managed: false,
            initial_agent_snapshot: None,
        });
    }

    let device_id = match bind_device_and_ensure_cert(manager, server_path) {
        Ok(did) => did,
        Err(err) => {
            let _ = manager.logout(None);
            return Err(err);
        }
    };
    let daemon_managed = post_auth_enroll_and_notify(manager, server_path, proxy_mode);
    let devices = list_my_devices(manager).unwrap_or_default();
    let initial_agent_snapshot = if proxy_mode {
        agent_proxy::fetch_initial_snapshot()
    } else {
        None
    };
    Ok(AccountSession {
        email: sess.email,
        device_id: Some(device_id),
        devices,
        must_change_password: false,
        daemon_managed,
        initial_agent_snapshot,
    })
}

/// 自助注册新账号并完成设备绑定、证书签发、守护纳管与代理同步。
pub fn register(
    manager: &AuthSessionManager,
    server_path: &Path,
    email: &str,
    display_name: Option<&str>,
    password: &str,
    proxy_mode: bool,
) -> Result<AccountSession, String> {
    if !manager.server_config().is_configured() {
        return Err("请先配置并校验 RabbitControl 服务器地址。".to_string());
    }
    let hostname = local_hostname();
    let clean_name = display_name.map(str::trim).filter(|name| !name.is_empty());
    let sess = manager
        .register(
            email,
            password,
            clean_name,
            Some(&hostname),
            Some(std::env::consts::OS),
        )
        .map_err(format_auth_error)?;

    if sess.must_change_password {
        return Ok(AccountSession {
            email: sess.email,
            device_id: None,
            devices: Vec::new(),
            must_change_password: true,
            daemon_managed: false,
            initial_agent_snapshot: None,
        });
    }

    let device_id = match bind_device_and_ensure_cert(manager, server_path) {
        Ok(did) => did,
        Err(err) => {
            let _ = manager.logout(None);
            return Err(err);
        }
    };
    let daemon_managed = post_auth_enroll_and_notify(manager, server_path, proxy_mode);
    let devices = list_my_devices(manager).unwrap_or_default();
    let initial_agent_snapshot = if proxy_mode {
        agent_proxy::fetch_initial_snapshot()
    } else {
        None
    };
    Ok(AccountSession {
        email: sess.email,
        device_id: Some(device_id),
        devices,
        must_change_password: false,
        daemon_managed,
        initial_agent_snapshot,
    })
}

/// 门禁 2b 提交强制改密并完成首次设备绑定、证书签发、守护纳管与代理同步。
pub fn complete_forced_password_change(
    manager: &AuthSessionManager,
    server_path: &Path,
    current_password: &str,
    new_password: &str,
    proxy_mode: bool,
) -> Result<AccountSession, String> {
    let sess = manager
        .change_password(current_password, new_password)
        .map_err(format_credentials_error)?;
    let device_id = bind_device_and_ensure_cert(manager, server_path)?;
    let daemon_managed = post_auth_enroll_and_notify(manager, server_path, proxy_mode);
    let devices = list_my_devices(manager).unwrap_or_default();
    let initial_agent_snapshot = if proxy_mode {
        agent_proxy::fetch_initial_snapshot()
    } else {
        None
    };
    Ok(AccountSession {
        email: sess.email,
        device_id: Some(device_id),
        devices,
        must_change_password: false,
        daemon_managed,
        initial_agent_snapshot,
    })
}

fn post_auth_enroll_and_notify(
    manager: &AuthSessionManager,
    server_path: &Path,
    proxy_mode: bool,
) -> bool {
    let mut enrolled = false;
    if daemon_auth::is_daemon_service_reachable() {
        match daemon_auth::enroll_session_to_daemon(
            manager,
            server_path,
            EnrollMode::ReplaceSession {
                expected_epoch: None,
            },
        ) {
            Ok(Some(_)) => enrolled = true,
            Ok(None) => {}
            Err(err) => {
                tracing::warn!("[auth] 登录成功后纳管至守护服务失败（保持本地继续）：{err}");
            }
        }
    }
    if proxy_mode {
        agent_proxy::proxy_reload_auth_and_certs(false);
    }
    enrolled
}

/// 统一修改密码（返回纳管态最新 `auth_epoch`，用于屏蔽改密瞬间旧连接的自踢线）：
/// - 服务纳管态：走 `daemon_ipc::change_password`，由守护单点改密并立即续签新设备证书再同步用户目录；
/// - 非纳管态：本地改密后立即清理并重新签发设备证书（应对服务端改密吊销全部设备证书），并通知后台代理。
pub fn change_password_unified(
    manager: &AuthSessionManager,
    server_path: &Path,
    current_password: &str,
    new_password: &str,
    proxy_mode: bool,
) -> Result<Option<u64>, String> {
    if daemon_auth::is_daemon_managed_for_current_user() {
        let res =
            daemon_ipc::change_password(current_password, new_password).map_err(
                |err| match err {
                    DaemonAuthError::HandoffInProgress => {
                        "后台服务正在交还登录态，请稍候再试".to_string()
                    }
                    other => other.to_string(),
                },
            )?;
        let new_epoch = res.session.auth_epoch;
        manager.apply_external_session(res.session.into_memory_stored_session());
        if let Some(pub_cert) = res.public_cert {
            let _ = daemon_auth::sync_public_cert_to_user_disk(manager, server_path, &pub_cert);
        } else if let Ok(pub_cert) = daemon_ipc::get_public_device_cert() {
            let _ = daemon_auth::sync_public_cert_to_user_disk(manager, server_path, &pub_cert);
        }
        if proxy_mode {
            agent_proxy::proxy_reload_auth_and_certs(false);
        }
        return Ok(Some(new_epoch));
    }

    manager
        .change_password(current_password, new_password)
        .map_err(format_credentials_error)?;
    // 服务端改密会吊销该账号全部设备证书：立即清旧证并重签，防止后续 mTLS 连接全部失败
    let _ = manager.cert_manager().clear_device_cert();
    if let Err(err) = bind_device_and_ensure_cert(manager, server_path) {
        tracing::warn!("[auth] 改密后立即续签设备证书失败（将由后台重试）：{err}");
    }
    if proxy_mode {
        agent_proxy::proxy_reload_auth_and_certs(false);
    }
    Ok(None)
}

/// 清空本地会话与设备证书（及当前用户的守护纳管凭据），并尽量通知服务端吊销当前会话与代理停机。
pub fn logout(manager: &AuthSessionManager, proxy_mode: bool) -> Result<(), String> {
    let daemon_bound = daemon_auth::is_standard_user_config_dir()
        && daemon_ipc::binding_status().ok().is_some_and(|st| {
            matches!(
                st.state,
                BindingState::BoundSelf | BindingState::ReloginRequired
            )
        });

    let remote_res = if daemon_bound {
        let res = daemon_ipc::revoke_service_auth(true, None)
            .map_err(|_| "本地已退出。服务器未确认会话注销。".to_string());
        daemon_auth::remove_managed_marker();
        let _ = manager.take_logout_context_and_wipe();
        res
    } else {
        daemon_auth::remove_managed_marker();
        let (old_cfg, prev_sess) = manager.take_logout_context_and_wipe();
        let device_id = old_cfg.cached_device_id.clone();
        if prev_sess.is_some() {
            AuthSessionManager::notify_remote_logout(
                &old_cfg,
                prev_sess.as_ref(),
                device_id.as_deref(),
            )
            .map_err(|_| "本地已退出。服务器未确认会话注销。".to_string())
        } else {
            Ok(())
        }
    };

    if proxy_mode {
        agent_proxy::proxy_reload_auth_and_certs(true);
    }
    remote_res
}

/// 查询当前账号绑定的所有设备列表，遇未授权时自动轮换 Token 重试一次。
/// 携带本机 9 位设备码（`X-RC-Device-Id`）供服务端精确计算同局域网 WoL 可达性。
pub fn list_my_devices(manager: &AuthSessionManager) -> Result<Vec<MyDeviceInfo>, String> {
    let local_device_id = manager.server_config().cached_device_id;
    with_valid_token(manager, |client, token| {
        client.list_my_devices_for_device(token, local_device_id.as_deref())
    })
    .map_err(format_auth_error)
}

/// 重命名设备（对齐 iOS `renameDevice`）。
pub fn rename_device(
    manager: &AuthSessionManager,
    device_id: &str,
    alias: &str,
) -> Result<(), String> {
    with_valid_token(manager, |client, token| {
        client.rename_device(token, device_id, alias)
    })
    .map(|_| ())
    .map_err(format_auth_error)
}

/// 解绑设备（对齐 iOS `removeDevice`）。
pub fn remove_device(manager: &AuthSessionManager, device_id: &str) -> Result<(), String> {
    with_valid_token(manager, |client, token| {
        client.remove_device(token, device_id)
    })
    .map_err(format_auth_error)
}

fn bind_device_and_ensure_cert(
    manager: &AuthSessionManager,
    server_path: &Path,
) -> Result<String, String> {
    let cfg = manager.server_config();
    let pubkey_hex = manager.cert_manager().device_pubkey_hex();
    let hostname = local_hostname();
    let os_name = std::env::consts::OS.to_string();
    // 与「允许他人远程协助」开关同一个值：关着的时候服务端不该把本机列给别人
    let allow_remote_assist =
        rc_client_core::app_prefs::load_from_path(&rc_client_core::app_prefs::default_prefs_path())
            .allow_remote_assist;

    let bound = with_valid_token(manager, |client, token| {
        client.bind_device(
            token,
            &BindDeviceRequest {
                device_key: cfg.device_key.clone(),
                hostname: Some(hostname.clone()),
                os: Some(os_name.clone()),
                app_version: Some(env!("CARGO_PKG_VERSION").to_string()),
                arch: Some(std::env::consts::ARCH.to_string()),
                alias: None,
                device_pubkey: Some(pubkey_hex.clone()),
                // 与「允许他人远程协助」开关同一个值：关着的时候服务端不该把本机列给别人
                allow_remote_assist: Some(allow_remote_assist),
            },
        )
    })
    .map_err(format_auth_error)?;

    let mut updated_cfg = manager.server_config();
    updated_cfg.cached_device_id = Some(bound.device_id.clone());
    server_config::save_to_path(server_path, &updated_cfg)?;
    manager.update_server_config(updated_cfg);

    if let Some(sess) = manager.current_session() {
        manager
            .cert_manager()
            .set_expected_binding(&sess.user_id, &bound.device_id);
    }
    manager
        .ensure_device_cert(&bound.device_id)
        .map_err(format_auth_error)?;
    Ok(bound.device_id)
}

/// 立即续签本机 mTLS 设备证书（设置页「立即续签」）：纳管态走守护权威续签并同步公开证书与代理。
pub fn renew_device_cert(
    manager: &AuthSessionManager,
    server_path: &Path,
    proxy_mode: bool,
) -> Result<String, String> {
    if manager.current_session().is_none() {
        return Err("请先登录".to_string());
    }
    if daemon_auth::is_daemon_managed_for_current_user() {
        let pub_cert = daemon_ipc::renew_device_cert().map_err(|err| err.to_string())?;
        daemon_auth::sync_public_cert_to_user_disk(manager, server_path, &pub_cert)?;
        if proxy_mode {
            agent_proxy::proxy_reload_auth_and_certs(false);
        }
        return pub_cert
            .device_id
            .or_else(|| manager.server_config().cached_device_id)
            .ok_or_else(|| "续签成功但未获取到设备码".to_string());
    }
    manager.cert_manager().clear_device_cert()?;
    let device_id = bind_device_and_ensure_cert(manager, server_path)?;
    if proxy_mode {
        agent_proxy::proxy_reload_auth_and_certs(false);
    }
    Ok(device_id)
}

/// 权威刷新本机 9 位设备 ID（P2「更换设备 ID」）：单点在工作线程裁决纳管/非纳管，消除 UI 线程阻塞与 TOCTOU。
pub fn refresh_device_id_unified(
    manager: &AuthSessionManager,
    server_path: &Path,
    proxy_mode: bool,
) -> Result<(String, Vec<MyDeviceInfo>), String> {
    if daemon_auth::is_daemon_managed_for_current_user() {
        let pub_cert = daemon_ipc::refresh_device_id().map_err(|err| err.to_string())?;
        daemon_auth::sync_public_cert_to_user_disk(manager, server_path, &pub_cert)?;
        if proxy_mode {
            agent_proxy::proxy_reload_auth_and_certs(false);
        }
        let device_id = pub_cert
            .device_id
            .or_else(|| manager.server_config().cached_device_id)
            .ok_or_else(|| "更换设备 ID 成功但未返回新设备码".to_string())?;
        let devices = list_my_devices(manager).unwrap_or_default();
        return Ok((device_id, devices));
    }

    // 非纳管态：在工作线程内原地重置 device_key 并清旧证再续签
    let mut cfg = manager.server_config();
    cfg.device_key = server_config::generate_device_key();
    cfg.cached_device_id = None;
    server_config::save_to_path(server_path, &cfg)
        .map_err(|err| format!("保存新设备配置失败：{err}"))?;
    let _ = manager.cert_manager().clear_device_cert();
    manager.update_server_config(cfg);

    let id = renew_device_cert(manager, server_path, proxy_mode)?;
    let devices = list_my_devices(manager).unwrap_or_default();
    Ok((id, devices))
}

fn with_valid_token<T>(
    manager: &AuthSessionManager,
    op: impl Fn(&AuthHttpClient, &str) -> Result<T, AuthClientError>,
) -> Result<T, AuthClientError> {
    let cfg = manager.server_config();
    let client = AuthHttpClient::from_server_config(&cfg)?;
    let token = daemon_auth::ensure_valid_token_unified(manager)?;
    match op(&client, &token) {
        Ok(res) => Ok(res),
        Err(err) if err.is_unauthorized() => {
            let fresh = daemon_auth::refresh_after_unauthorized_unified(manager, &token)?;
            op(&client, &fresh)
        }
        Err(err) => Err(err),
    }
}
