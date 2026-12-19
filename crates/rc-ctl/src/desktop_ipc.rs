//! Windows 桌面后台服务（`rc-daemon` / `rc-host-agent`）共存协同客户端。
//!
//! - 先经 `daemon_ipc::binding_status()` 判定守护纳管状态，仅在 `BoundSelf` 时走 `ensure_access_token`
//!   与 `get_public_device_cert()`（获取 7 天自动续签后的最新公开证书），未绑定/未运行安全回退只读 `auth.json`；
//! - 复用 `rc_appcore::agent_ipc` 代理信令连接，并识别前台 `rc-ui` 独占信令场景（`AgentSnapshot.suspended`
//!   或无后台代理但存在 `RabbitControlWindow` 顶层窗）安全返回 `CtlErrorCode::HostSignalOwnedByGui`，绝不顶掉桌面端。

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rc_appcore::agent_ipc::{
    self, AgentIpcError, AgentSnapshot, ConnectGrantReply, Request, GUI_WINDOW_CLASS,
};
use rc_appcore::daemon_ipc::{self, BindingState, DaemonAuthError};
use rc_client_core::auth_client::{
    load_auth_session, AuthClientError, AuthHttpClient, StoredAuthSession,
};
use rc_client_core::cert_manager::CertManager;
use rc_client_core::config_paths;
use rc_client_core::server_config::{self, ServerConfig};
use rc_client_core::session_bridge::SessionMtlsBundle;
use rc_ctl_core::error::{CtlError, CtlErrorCode};
use rc_ctl_core::hooks::{ConnectGrantRequest, DeviceSummary, ResolvedConnectTarget};
use rc_session::auth::OwnerTicketSigner;

static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

fn load_desktop_server_config() -> ServerConfig {
    let path = config_paths::config_dir().join("server.json");
    server_config::load_from_path(&path)
}

fn load_valid_auth_session(
    failed_token: Option<&str>,
) -> Result<(Option<StoredAuthSession>, bool), CtlError> {
    match daemon_ipc::binding_status() {
        Ok(status) => match status.state {
            BindingState::BoundSelf => match daemon_ipc::ensure_access_token(failed_token) {
                Ok(sanitized) => {
                    return Ok((Some(sanitized.into_memory_stored_session()), true));
                }
                Err(DaemonAuthError::ReloginRequired(msg)) | Err(DaemonAuthError::Denied(msg)) => {
                    return Err(CtlError::new(CtlErrorCode::AuthRequired, msg));
                }
                Err(DaemonAuthError::HandoffInProgress) | Err(DaemonAuthError::Stopping) => {
                    return Err(CtlError::new(
                        CtlErrorCode::NetworkError,
                        "Windows 后台守护服务正在停服交接登录态，请稍后重试",
                    ));
                }
                Err(DaemonAuthError::NotRunning) => {}
                Err(DaemonAuthError::Network(msg)) | Err(DaemonAuthError::Other(msg)) => {
                    return Err(CtlError::new(CtlErrorCode::NetworkError, msg));
                }
            },
            BindingState::ReloginRequired => {
                let msg = status
                    .last_error
                    .unwrap_or_else(|| "后台守护服务登录态已过期，请在桌面端重新登录".to_string());
                return Err(CtlError::new(CtlErrorCode::AuthRequired, msg));
            }
            BindingState::Unbound | BindingState::BoundOtherUser => {
                // 未绑定或绑定到其他 Windows 用户：只读回退到当前用户便携 auth.json。
            }
        },
        Err(DaemonAuthError::NotRunning) => {}
        Err(DaemonAuthError::HandoffInProgress) | Err(DaemonAuthError::Stopping) => {
            return Err(CtlError::new(
                CtlErrorCode::NetworkError,
                "Windows 后台守护服务正在停服交接登录态，请稍后重试",
            ));
        }
        Err(DaemonAuthError::ReloginRequired(msg)) | Err(DaemonAuthError::Denied(msg)) => {
            return Err(CtlError::new(CtlErrorCode::AuthRequired, msg));
        }
        Err(DaemonAuthError::Network(msg)) | Err(DaemonAuthError::Other(msg)) => {
            return Err(CtlError::new(CtlErrorCode::NetworkError, msg));
        }
    }

    // 守护未运行或未纳管时，只读回退到本地 auth.json（绝不自行轮换 Refresh Token 防与后台冲突）。
    let auth_path = config_paths::config_dir().join("auth.json");
    Ok((load_auth_session(&auth_path), false))
}

fn map_auth_api_error(context: &str, err: AuthClientError) -> CtlError {
    if err.is_unauthorized() || err.is_password_change_required() {
        CtlError::new(CtlErrorCode::AuthRequired, format!("{context}: {err}"))
    } else {
        CtlError::new(CtlErrorCode::NetworkError, format!("{context}: {err}"))
    }
}

/// 将服务端/后台代理连接拒绝文案归一化为结构化错误码（`TARGET_BUSY` = 14、`AUTH_REQUIRED` = 13）。
pub fn classify_connect_error(message: String) -> CtlError {
    let lower = message.to_ascii_lowercase();
    if lower.contains("target_in_session")
        || lower.contains("peer_busy")
        || message.contains("正在被控制")
        || message.contains("正被")
        || message.contains("占用")
        || lower.contains("busy")
        || lower.contains("already controlled")
    {
        return CtlError::new(CtlErrorCode::TargetBusy, message);
    }
    if lower.contains("remote_control_disabled")
        || lower.contains("assist_disabled")
        || message.contains("不允许远程控制")
        || message.contains("未开启远程协助")
    {
        return CtlError::new(CtlErrorCode::ControlDenied, message);
    }
    if message.contains("未登录")
        || message.contains("请先登录")
        || message.contains("重新登录")
        || message.contains("登录已失效")
        || message.contains("登录态已失效")
        || lower.contains("unauthorized")
        || lower.contains("not logged in")
    {
        return CtlError::new(CtlErrorCode::AuthRequired, message);
    }
    CtlError::new(CtlErrorCode::NetworkError, message)
}

#[allow(unsafe_code)]
fn is_gui_window_present() -> bool {
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetClassNameW};

    struct State<'a> {
        target: &'a [u16],
        found: bool,
    }
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` 指向栈上存活于 `EnumWindows` 同步调用期间的 `State`。
        let st = unsafe { &mut *(lparam.0 as *mut State<'_>) };
        let mut buf = [0u16; 64];
        let len = unsafe { GetClassNameW(hwnd, &mut buf) }.max(0) as usize;
        if buf.get(..len) == Some(st.target) {
            st.found = true;
            return BOOL(0);
        }
        BOOL(1)
    }

    let wide: Vec<u16> = GUI_WINDOW_CLASS.encode_utf16().collect();
    let mut state = State {
        target: &wide,
        found: false,
    };
    // SAFETY: `EnumWindows` 为同步枚举调用，回调执行期间 `state` 始终存活在当前栈帧。
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut state as *mut State<'_> as isize));
    }
    state.found
}

fn fetch_agent_snapshot(timeout_ms: u32) -> Result<AgentSnapshot, AgentIpcError> {
    let resp = agent_ipc::call_typed(&Request::Snapshot, timeout_ms)?;
    if !resp.ok {
        return Err(AgentIpcError::Protocol(
            resp.error
                .unwrap_or_else(|| "后台代理拒绝快照请求".to_string()),
        ));
    }
    serde_json::from_value(serde_json::Value::Object(resp.data))
        .map_err(|e| AgentIpcError::Protocol(format!("解析 AgentSnapshot 失败: {e}")))
}

/// 返回本机 Windows 桌面服务与后台代理的协同诊断信息（供 `rcctl doctor` 输出）。
#[must_use]
pub fn desktop_service_status() -> serde_json::Value {
    let daemon_running = daemon_ipc::reachable_fast();
    let binding = daemon_ipc::binding_status().ok();
    let agent_snap = fetch_agent_snapshot(400).ok();
    let gui_running = is_gui_window_present();
    let connected = daemon_running || agent_snap.is_some();

    serde_json::json!({
        "connected": connected,
        "mode": if connected { "windows_service" } else { "standalone" },
        "daemon_running": daemon_running,
        "daemon_binding_state": binding.as_ref().map(|b| format!("{:?}", b.state)),
        "agent_running": agent_snap.is_some(),
        "agent_suspended_by_gui": agent_snap.as_ref().is_some_and(|s| s.suspended),
        "gui_running": gui_running,
        "signal_state": agent_snap.as_ref().map(|s| s.signal_state.clone()),
        "device_id": agent_snap
            .as_ref()
            .and_then(|s| s.device_id.clone())
            .or_else(|| binding.and_then(|b| b.device_id)),
    })
}

/// 列出同账号下的所有设备（含 401 单次刷新重试与活跃控制端摘要）。
pub fn list_account_devices() -> Result<Vec<DeviceSummary>, CtlError> {
    let cfg = load_desktop_server_config();
    if !cfg.is_configured() {
        return Ok(Vec::new());
    }
    let (Some(auth), via_daemon) = load_valid_auth_session(None)? else {
        return Ok(Vec::new());
    };
    let client = AuthHttpClient::from_server_config(&cfg).map_err(|e| {
        CtlError::new(
            CtlErrorCode::NetworkError,
            format!("初始化认证客户端失败: {e}"),
        )
    })?;

    let devices = match client.list_my_devices(&auth.access_token) {
        Ok(list) => list,
        Err(err) if err.is_unauthorized() && via_daemon => {
            let (Some(refreshed), _) = load_valid_auth_session(Some(&auth.access_token))? else {
                return Err(CtlError::new(
                    CtlErrorCode::AuthRequired,
                    "登录态已失效，请在桌面端重新登录",
                ));
            };
            client
                .list_my_devices(&refreshed.access_token)
                .map_err(|e| map_auth_api_error("拉取同账号设备列表失败", e))?
        }
        Err(err) => return Err(map_auth_api_error("拉取同账号设备列表失败", err)),
    };

    Ok(devices
        .into_iter()
        .filter(|d| !d.disabled)
        .map(|d| {
            let display_name = if !d.alias.trim().is_empty() {
                d.alias.clone()
            } else if !d.hostname.trim().is_empty() {
                d.hostname.clone()
            } else {
                d.formatted_id.clone()
            };
            DeviceSummary {
                device_id: d.device_id,
                alias: (!d.alias.trim().is_empty()).then_some(d.alias),
                name: display_name,
                os: d.os,
                online: d.online,
                source: "account".to_string(),
                allow_remote_control: d.allow_remote_control,
                active_controllers: d.active_controllers,
            }
        })
        .collect())
}

/// 通过本机 `rc-host-agent` 申请 9 位设备码建连坐标、`SessionMtlsBundle` 与 `OwnerTicket`。
///
/// 关键保护：当后台代理因前台 `rc-ui` 发来 `GuiOnline` 而让位（`suspended == true`），
/// 或无后台代理但检测到 `RabbitControlWindow` 顶层窗时，返回 `HostSignalOwnedByGui`，绝不自建第二条信令连接顶掉前台 GUI。
pub fn request_connect_grant(
    req: &ConnectGrantRequest,
) -> Result<Option<ResolvedConnectTarget>, CtlError> {
    let initial_snap = match fetch_agent_snapshot(400) {
        Ok(s) => s,
        Err(AgentIpcError::NotFound) => {
            if is_gui_window_present() {
                return Err(CtlError::new(
                    CtlErrorCode::HostSignalOwnedByGui,
                    "RabbitControl 前台桌面 GUI 正在独立占用信令连接；请启用系统后台托盘服务或关闭前台 GUI 后重试",
                ));
            }
            return Ok(None);
        }
        Err(err) => {
            return Err(CtlError::new(
                CtlErrorCode::NetworkError,
                format!("查询 Windows 后台代理状态失败: {err}"),
            ));
        }
    };

    if initial_snap.suspended {
        return Err(CtlError::new(
            CtlErrorCode::HostSignalOwnedByGui,
            "后台代理当前已让位给前台 RabbitControl GUI；请关闭前台 GUI 使后台接管信令后再试",
        ));
    }
    if !initial_snap.logged_in {
        return Err(CtlError::new(
            CtlErrorCode::AuthRequired,
            "后台代理尚未登录 RabbitControl 账号，请先在桌面端完成登录",
        ));
    }

    // 若后台信令正处于切网重连 `connecting` 窗口，短等最多 3 秒待其就绪。
    if initial_snap.signal_state == "connecting" {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(150));
            if let Ok(snap) = fetch_agent_snapshot(300) {
                if snap.suspended {
                    return Err(CtlError::new(
                        CtlErrorCode::HostSignalOwnedByGui,
                        "后台代理已让位给前台 RabbitControl GUI",
                    ));
                }
                if snap.signal_state != "connecting" {
                    break;
                }
            } else {
                break;
            }
        }
    }

    // `req.mode`（"control" / "watch_only"）在会话握手层通过 `UiSessionConfig.watch_only` 强制执行，
    // 此处 `connection_mode` 传信令路由模式 `"auto"`（避免与控制/观看模式语义错位）。
    let request_id = NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
    let timeout_ms = req.timeout_ms.clamp(2_000, 10_000);
    let ipc_timeout_ms = (timeout_ms as u32).saturating_add(4_000);
    let resp = agent_ipc::call_typed(
        &Request::RequestConnect {
            request_id,
            target_id: req.target_device_id.clone(),
            timeout_ms,
            takeover: req.takeover,
            connection_mode: "auto".to_string(),
        },
        ipc_timeout_ms,
    )
    .map_err(|e| {
        CtlError::new(
            CtlErrorCode::NetworkError,
            format!("向 Windows 后台代理申请连接失败: {e}"),
        )
    })?;

    if !resp.ok {
        let msg = resp
            .error
            .unwrap_or_else(|| "Windows 后台代理拒绝连接请求".to_string());
        return Err(classify_connect_error(msg));
    }
    let grant = resp
        .get::<ConnectGrantReply>("reply")
        .ok_or_else(|| {
            CtlError::new(
                CtlErrorCode::NetworkError,
                "Windows 后台代理返回的连接授权格式异常",
            )
        })?
        .into_grant();

    let cfg = load_desktop_server_config();
    let (Some(auth_session), via_daemon) = load_valid_auth_session(None)? else {
        return Err(CtlError::new(
            CtlErrorCode::AuthRequired,
            "未检测到有效登录态，请先在 RabbitControl 中完成账号登录",
        ));
    };

    let certs_dir = config_paths::config_dir().join("certs");
    let cert_mgr = CertManager::load_or_init(certs_dir).map_err(|e| {
        CtlError::new(
            CtlErrorCode::CredentialUnavailable,
            format!("加载本机设备证书管理器失败: {e}"),
        )
    })?;

    // 守护纳管模式下优先从 `rc-daemon` 内存中读取最新 7 天自动续签的公开设备证书与 CA，避免用户盘陈旧证书过期。
    let daemon_pub_cert = if via_daemon {
        daemon_ipc::get_public_device_cert().ok()
    } else {
        None
    };

    let ca_cert_pem = daemon_pub_cert
        .as_ref()
        .and_then(|p| p.ca_cert_pem.as_deref())
        .or(cfg.ca_cert_pem.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            CtlError::new(
                CtlErrorCode::AuthRequired,
                "缺少服务器 Root CA 证书配置，请先在 RabbitControl 中登录配置服务器",
            )
        })?
        .to_string();

    let (cert_pem, cert_meta) = if let Some(ref pub_cert) = daemon_pub_cert {
        (pub_cert.cert_pem.clone(), pub_cert.meta.clone())
    } else {
        cert_mgr.load_device_cert().ok_or_else(|| {
            CtlError::new(
                CtlErrorCode::AuthRequired,
                "未找到本机设备 mTLS 证书，请先在 RabbitControl 中完成账号登录",
            )
        })?
    };

    if !cert_meta
        .user_id
        .eq_ignore_ascii_case(auth_session.user_id.trim())
    {
        return Err(CtlError::new(
            CtlErrorCode::AuthRequired,
            "设备证书与当前登录账号不一致，请在桌面端刷新登录状态",
        ));
    }
    let expected_did = daemon_pub_cert
        .as_ref()
        .and_then(|p| p.device_id.as_deref())
        .or(cfg.cached_device_id.as_deref());
    if let Some(did) = expected_did {
        if cert_meta.device_id != did {
            return Err(CtlError::new(
                CtlErrorCode::AuthRequired,
                "设备证书与当前设备码不匹配，请在桌面端刷新设备证书",
            ));
        }
    }
    let key_pem = cert_mgr.tls_key_pem().map_err(|e| {
        CtlError::new(
            CtlErrorCode::CredentialUnavailable,
            format!("读取设备 TLS 私钥失败: {e}"),
        )
    })?;

    let expected_peer_user_id = if grant.is_owner_connection {
        Some(cert_meta.user_id.clone())
    } else {
        None
    };

    let mtls_config = SessionMtlsBundle {
        ca_cert_pem,
        cert_pem,
        key_pem,
        local_user_id: cert_meta.user_id.clone(),
        expected_peer_device_id: Some(grant.target_id.clone()),
        expected_peer_user_id,
    };

    let owner_grant = grant.owner_grant.clone();
    let owner_signer: Option<Arc<dyn OwnerTicketSigner>> = match &owner_grant {
        Some(og) if grant.is_owner_connection => {
            let signer = cert_mgr
                .create_owner_ticket_signer(og.clone())
                .map_err(|e| {
                    CtlError::new(
                        CtlErrorCode::AuthRequired,
                        format!("构造同账号自控 Ed25519 签名器失败: {e}"),
                    )
                })?;
            Some(Arc::new(signer) as Arc<dyn OwnerTicketSigner>)
        }
        _ => None,
    };

    // 同步查询后台代理缓存的局域网直连候选地址并合并对端上报地址。
    let mut lan_direct_addrs: Vec<SocketAddr> = grant
        .peer_lan_addrs
        .iter()
        .filter_map(|s| s.parse::<SocketAddr>().ok())
        .collect();
    if let Ok(lan_resp) = agent_ipc::call_typed(
        &Request::LookupLanAddrs {
            device_id: grant.target_id.clone(),
        },
        500,
    ) {
        if lan_resp.ok {
            if let Some(addrs) = lan_resp.get::<Vec<String>>("addrs") {
                for addr in addrs
                    .into_iter()
                    .filter_map(|s| s.parse::<SocketAddr>().ok())
                {
                    if !lan_direct_addrs.contains(&addr) {
                        lan_direct_addrs.push(addr);
                    }
                }
            }
        }
    }

    Ok(Some(ResolvedConnectTarget {
        connect_addr: SocketAddr::from(([0, 0, 0, 0], 0)),
        relay_grant: Some(grant),
        mtls_config,
        owner_grant,
        owner_signer,
        lan_direct_addrs,
        self_device_id: Some(cert_meta.device_id),
        self_device_name: Some("rcctl-win".to_string()),
        udp_port_lease_id: None,
    }))
}
