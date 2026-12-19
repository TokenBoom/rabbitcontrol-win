//! M5 被控端编排（GUI-free）：[`HostHandle`] 生命周期 + 事件归纳。
//!
//! v1 范围：LAN 直连 + 中继直入（relay incoming 经 `offer_relay_incoming`
//! 桥接）、临时 9 位码/自定义密码、机主审批（含同账号 OwnerTicket 免密）。
//! 信令侧主动推送连接预告的桥接（`SignalRuntime` 扩展）为下一批。

use std::net::SocketAddr;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use rc_client_core::auth_client::AuthSessionManager;
use rc_client_core::host_bridge::{
    default_host_listen_addr, format_display_addr, generate_temp_code, ActiveControllerSession,
    HostHandle, HostUpdate, UiHostConfig,
};
use rc_client_core::relay_transport::SessionMtlsBundle;
use rc_client_core::signal_client::SignalClientHandle;
use rc_session::auth::DEFAULT_AUTH_TIMEOUT_US;

pub use rc_client_core::host_bridge::default_host_listen_addr as default_listen_addr;
pub use rc_client_core::host_bridge::DEFAULT_HOST_PORT as HOST_PORT;

/// 启动成功的被控服务：句柄 + 当前访问密码（自定义密码，或刚生成的临时码）。
pub struct StartedHost {
    /// 被控服务句柄。
    pub handle: HostHandle,
    /// 当前访问密码（交给被控服务的那个；临时码在每次会话结束后由 core 轮换）。
    pub password: String,
    /// 启动时配置的是否允许他人远程协助（生效值）。
    pub allow_remote_assist: bool,
    /// 用户期望的「允许他人远程协助」配置（登录前受限模式下若尚未设置固定密码会暂缓生效，补设固定密码后自动恢复）。
    pub requested_allow_remote_assist: bool,
    /// 启动时是否要求密码校验。
    pub requires_password: bool,
    /// 启动时是否处于登录前受限模式。
    pub prelogin_mode: bool,
    /// 登录前受限模式钉死的受保护下载目录（禁止热更新重置为 `None`）。
    pub prelogin_file_transfer_dir: Option<std::path::PathBuf>,
}

/// 被控运行时状态（持有方为 `None` 时表示未启用）。
#[derive(Default)]
pub struct HostRuntime {
    /// 被控服务句柄（未启用时为 `None`）。
    pub handle: Option<HostHandle>,
    /// 临时码（Listening 后上报）。
    pub temp_code: String,
    /// 对端可展示与直连的本机地址。
    pub display_addr: Option<String>,
    /// 被控会话进行中（Banner 计时展示）。
    pub session_active: bool,
    /// 正在控制本机的远端描述。
    pub connected_peer: Option<String>,
    /// 正在控制本机的会话（core 的权威名单）。新控制端会顶掉旧的，所以同一时刻至多一个。
    controllers: Vec<ActiveControllerSession>,
    /// 实际绑定的监听端口。
    listen_port: Option<u16>,
    /// 是否允许他人远程协助（生效值）。
    allow_remote_assist: bool,
    /// 用户期望的「允许他人远程协助」配置（与 `prelogin_mode` + `requires_password` 组合计算生效值）。
    requested_allow_remote_assist: bool,
    /// 当前验证模式是否需要密码。
    requires_password: bool,
    /// 当前运行实例是否锁定在登录前受限模式（热更新也绝不放开临时码/无密码审批/用户下载目录）。
    prelogin_mode: bool,
    /// 登录前受限模式钉死的受保护下载目录。
    prelogin_file_transfer_dir: Option<std::path::PathBuf>,
    /// 本机「允许远程控制」远端策略覆盖（`None` 视为默认允许 `true`）。
    allow_owner_control_override: Option<bool>,
}

/// 启动被控服务的可调项（都来自用户设置；主界面与后台进程共用同一份偏好）。
#[derive(Debug, Clone, Default)]
pub struct HostOptions {
    /// 自定义访问密码；`None` = 用临时验证码（每次远控结束自动刷新）。
    pub password: Option<String>,
    /// 他人远程协助本机时是否允许文件互传。
    pub allow_file_transfer: bool,
    /// 是否允许非同账号的他人远程协助（`false` = 只允许同账号本人自控）。
    pub allow_remote_assist: bool,
    /// 移动端/对端上传文件的默认接收目录。
    pub file_transfer_dir: Option<std::path::PathBuf>,
    /// 信令客户端句柄（core v0.2.6+：中继 → P2P 复探用）。
    pub signal_client: Option<Arc<SignalClientHandle>>,
    /// 登录前受限模式（对齐 macOS `LoginWindow`：禁随机临时码、禁无密码审批、禁剪贴板/音频/窗口模式、强求 `owner_verifier`）。
    pub prelogin_mode: bool,
}

/// 被控端验证模式（与 `AppPrefs::custom_host_password` 及 macOS 三档对齐）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostPasswordMode {
    /// 每次远控结束自动刷新的 8 位临时验证码（`None`）。
    TempCode,
    /// 用户设置的固定访问密码（非空串）。
    Custom(String),
    /// 无密码，仅通过本机机主审批放行（空串 `""`）。
    ApprovalOnly,
}

/// 将偏好中的 `custom_host_password` 规范化为三档被控验证模式。
pub fn parse_host_password_mode(pref: Option<&str>) -> HostPasswordMode {
    match pref {
        None => HostPasswordMode::TempCode,
        Some(pw) if pw.trim().is_empty() => HostPasswordMode::ApprovalOnly,
        Some(pw) => HostPasswordMode::Custom(pw.to_string()),
    }
}

/// 按验证模式生成 `(交给 core 的密码, 是否自动轮换, 界面可展示的临时码)`。
fn resolve_host_password_config(password: Option<String>) -> (Option<String>, bool, String) {
    match parse_host_password_mode(password.as_deref()) {
        HostPasswordMode::TempCode => {
            let code = generate_temp_code();
            (Some(code.clone()), true, code)
        }
        HostPasswordMode::ApprovalOnly => (None, false, String::new()),
        HostPasswordMode::Custom(pw) => (Some(pw), false, String::new()),
    }
}

impl HostRuntime {
    /// 未启用状态下的被控运行时。
    pub fn new() -> Self {
        Self::default()
    }

    /// 正在控制本机的会话（core 的权威名单，当前至多一个）。
    pub fn controllers(&self) -> &[ActiveControllerSession] {
        &self.controllers
    }

    /// 实际绑定的监听端口（未就绪返回 `None`）。
    pub fn listen_port(&self) -> Option<u16> {
        self.listen_port
    }

    /// 当前生效的「允许他人远程协助」开关。
    pub fn allow_remote_assist(&self) -> bool {
        self.allow_remote_assist
    }

    /// 当前验证模式是否需要密码。
    pub fn requires_password(&self) -> bool {
        self.requires_password
    }

    /// 断开正在控制本机的远端：`session_id` 为 `None` 断开全部，否则只断开该会话。
    ///
    /// 返回 `true` 表示名单里有匹配的会话、已触发断开。会话真正结束仍以
    /// [`HostUpdate::ClientDisconnected`] 为准。
    pub fn disconnect_controller(&self, session_id: Option<&str>) -> bool {
        self.handle
            .as_ref()
            .is_some_and(|handle| handle.disconnect_controller(session_id.map(str::to_string)))
    }

    /// 启动被控服务（OwnerTicket 免密自控常开）。
    ///
    /// 没设自定义密码时先发一个临时码：core 只在一次会话结束后轮换临时码，
    /// 第一个要由应用生成并交给被控服务（与 macOS agent 的做法一致）。
    pub fn start(
        manager: &AuthSessionManager,
        options: HostOptions,
    ) -> Result<StartedHost, String> {
        Self::start_cancelable(manager, options, None)
    }

    /// 可取消版被控服务启动入口：`startup_cancel` 置位时立即中断初始端口绑定重试并返回错误。
    pub fn start_cancelable(
        manager: &AuthSessionManager,
        options: HostOptions,
        startup_cancel: Option<Arc<AtomicBool>>,
    ) -> Result<StartedHost, String> {
        let HostOptions {
            password,
            allow_file_transfer,
            allow_remote_assist,
            file_transfer_dir,
            signal_client,
            prelogin_mode,
        } = options;
        let mtls_config = build_mtls(manager)?;
        let owner_verifier = build_owner_verifier(manager);
        if prelogin_mode && owner_verifier.is_none() {
            return Err(
                "登录前模式缺少 OwnerTicket 验签公钥或设备绑定，已拒绝启动被控".to_string(),
            );
        }
        let (core_password, auto_rotate_password, temp_code, effective_allow_assist) =
            if prelogin_mode {
                let custom_pw = match parse_host_password_mode(password.as_deref()) {
                    HostPasswordMode::Custom(pw) => Some(pw),
                    HostPasswordMode::TempCode | HostPasswordMode::ApprovalOnly => None,
                };
                let assist = allow_remote_assist && custom_pw.is_some();
                (custom_pw, false, String::new(), assist)
            } else {
                let (pw, rotate, code) = resolve_host_password_config(password);
                (pw, rotate, code, allow_remote_assist)
            };
        let requires_password = core_password.is_some();
        let prelogin_dir = prelogin_mode.then(|| file_transfer_dir.clone()).flatten();
        let handle = HostHandle::spawn_cancelable(
            UiHostConfig {
                listen_addr: default_host_listen_addr(),
                password: core_password,
                approval_timeout_us: DEFAULT_AUTH_TIMEOUT_US,
                prefer_hardware: true,
                require_approval: !prelogin_mode,
                auto_accept_with_password: true,
                // 仅非登录前临时验证码模式在每次远控结束后自动轮换
                auto_rotate_password,
                clipboard_enabled: !prelogin_mode,
                audio_enabled: !prelogin_mode,
                allow_owner_control: true,
                allow_remote_assist: effective_allow_assist,
                allow_assist_file_transfer: allow_file_transfer,
                owner_verifier,
                mtls_config: Some(mtls_config),
                // 全路径强制 mTLS 1.3
                accept_mtls_lan: true,
                forbid_passwordless_auto_approve: prelogin_mode,
                file_transfer_dir,
                signal_client,
            },
            startup_cancel,
        )?;
        Ok(StartedHost {
            handle,
            password: temp_code,
            allow_remote_assist: effective_allow_assist,
            requested_allow_remote_assist: allow_remote_assist,
            requires_password,
            prelogin_mode,
            prelogin_file_transfer_dir: prelogin_dir,
        })
    }

    /// 信令客户端换了一个（重建 / 停止）后同步给被控服务（core v0.2.6+）。
    ///
    /// 被控服务留着它的句柄是为了会话运行期「中继 → P2P」复探时刷新 STUN 映射并复用
    /// UDP 端口；句柄过期不复探，所以信令一换就要跟着换，停了就交回 `None`。
    pub fn set_signal_client(&mut self, signal_client: Option<Arc<SignalClientHandle>>) {
        if let Some(handle) = self.handle.as_ref() {
            handle.set_signal_client(signal_client);
        }
    }

    fn recompute_effective_allow_remote_assist(&mut self) {
        let effective = if self.prelogin_mode {
            self.requested_allow_remote_assist && self.requires_password
        } else {
            self.requested_allow_remote_assist
        };
        if self.allow_remote_assist != effective {
            self.allow_remote_assist = effective;
            if let Some(handle) = self.handle.as_ref() {
                handle.set_allow_remote_assist(effective);
            }
        }
    }

    /// 切换被控验证模式：`None` 换新的临时码、`Some("")` 设为无密码（仅机主审批）、
    /// 非空串设为自定义固定密码。对下一次新握手生效。
    ///
    /// 登录前受限模式下严格禁止生成临时码或开启自动轮换，仅放行非空固定自定义密码。
    pub fn set_password_mode(&mut self, password: Option<String>) {
        if self.prelogin_mode {
            let custom_pw = match parse_host_password_mode(password.as_deref()) {
                HostPasswordMode::Custom(pw) => Some(pw),
                HostPasswordMode::TempCode | HostPasswordMode::ApprovalOnly => None,
            };
            self.requires_password = custom_pw.is_some();
            if let Some(handle) = self.handle.as_ref() {
                handle.set_password_mode(custom_pw, false);
            }
            self.temp_code.clear();
            self.recompute_effective_allow_remote_assist();
            return;
        }
        let Some(handle) = self.handle.as_ref() else {
            return;
        };
        let (core_password, auto_rotate, temp_code) = resolve_host_password_config(password);
        self.requires_password = core_password.is_some();
        handle.set_password_mode(core_password, auto_rotate);
        self.temp_code = temp_code;
    }

    /// 实时切换「允许他人远程协助」门控（被控服务未运行时什么都不做；登录前须有固定密码才放行）。
    pub fn set_allow_remote_assist(&mut self, allow: bool) {
        self.requested_allow_remote_assist = allow;
        let effective = if self.prelogin_mode {
            allow && self.requires_password
        } else {
            allow
        };
        self.allow_remote_assist = effective;
        if let Some(handle) = self.handle.as_ref() {
            handle.set_allow_remote_assist(effective);
        }
    }

    /// 实时热更新他人远程协助时的文件互传门控。
    pub fn set_allow_assist_file_transfer(&mut self, allow: bool) {
        if let Some(handle) = self.handle.as_ref() {
            handle.set_allow_assist_file_transfer(allow);
        }
    }

    /// 实时更新远端文件传输接收目录（登录前受限模式永久钉死受保护目录，拒绝覆写为 `None` 或用户目录）。
    pub fn set_file_transfer_dir(&mut self, dir: Option<std::path::PathBuf>) {
        if self.prelogin_mode {
            if let Some(handle) = self.handle.as_ref() {
                handle.set_file_transfer_dir(self.prelogin_file_transfer_dir.clone());
            }
            return;
        }
        if let Some(handle) = self.handle.as_ref() {
            handle.set_file_transfer_dir(dir);
        }
    }

    /// 实时切换是否允许本机被远程控制（含本人自控与协助），并在后续启动/接管被控句柄时保持生效。
    pub fn set_allow_owner_control(&mut self, allow: bool) {
        self.allow_owner_control_override = Some(allow);
        if let Some(handle) = self.handle.as_ref() {
            handle.set_allow_owner_control(allow);
        }
    }

    /// 返回当前生效的本地「允许远程控制」门控值（默认 `true`）。
    pub fn allow_owner_control(&self) -> bool {
        self.allow_owner_control_override.unwrap_or(true)
    }

    /// 设备证书续签后把新的 mTLS 束与最新 `OwnerTicket` 验签器交给被控服务（会话中途热刷，不必重启）。
    pub fn refresh_mtls(&mut self, manager: &AuthSessionManager) -> Result<(), String> {
        let Some(handle) = self.handle.as_ref() else {
            return Ok(());
        };
        let next_verifier = build_owner_verifier(manager);
        if self.prelogin_mode && next_verifier.is_none() {
            return Err(
                "登录前模式热刷证书失败：缺少有效的 OwnerTicket 验签器，已保留现有配置".to_string(),
            );
        }
        let mtls_config = build_mtls(manager)?;
        handle.set_mtls_config(Some(mtls_config), true);
        if let Some(verifier) = next_verifier {
            handle.set_owner_verifier(Some(verifier));
        }
        Ok(())
    }

    /// 运行期热更新 `OwnerTicket` 验签器（服务器认证公钥或设备绑定刷新时生效，无需重启被控）。
    pub fn refresh_owner_verifier(&mut self, manager: &AuthSessionManager) {
        if let Some(handle) = self.handle.as_ref() {
            handle.set_owner_verifier(build_owner_verifier(manager));
        }
    }

    /// 安放刚启动的被控服务（句柄 + 当前访问密码）。
    /// 返回当前局域网发现广播目标 `(监听端口, 是否需要密码)`；未就绪或已停止返回 `None`。
    pub fn advertising_target(&self) -> Option<(u16, bool)> {
        self.handle.as_ref()?;
        let port = self.listen_port.filter(|&port| port != 0)?;
        Some((port, self.allow_remote_assist && self.requires_password))
    }

    /// 接管后台启动完成的被控句柄。
    pub fn install(&mut self, started: StartedHost) {
        self.temp_code = started.password;
        self.allow_remote_assist = started.allow_remote_assist;
        self.requested_allow_remote_assist = started.requested_allow_remote_assist;
        self.requires_password = started.requires_password;
        self.prelogin_mode = started.prelogin_mode;
        self.prelogin_file_transfer_dir = started.prelogin_file_transfer_dir;
        let actual = started.handle.listen_addr();
        self.listen_port = (actual.port() != 0).then_some(actual.port());
        self.display_addr = Some(format_display_addr(actual));
        if let Some(allow) = self.allow_owner_control_override {
            started.handle.set_allow_owner_control(allow);
        }
        self.handle = Some(started.handle);
    }

    /// 排空事件并归纳状态；返回审批请求（0 或 1 条，排队竞态时取最新）。
    pub fn poll(&mut self) -> Vec<HostUpdate> {
        let mut updates = Vec::new();
        {
            let Some(handle) = self.handle.as_ref() else {
                return updates;
            };
            while let Some(update) = handle.try_recv_update() {
                updates.push(update);
            }
        }
        for update in &updates {
            self.absorb(update);
        }
        updates
    }

    /// 按一条被控端更新修正本地状态（纯逻辑）。
    ///
    /// 「是否有人在控制」只认 core 的活跃控制端名单：core 标明它是权威的（空名单一定没有
    /// 在途会话，非空一定有），而且 core 的断开接口本来就按会话区分（`disconnect_controller`
    /// 可以只断其中一个）。连接 / 断开通知只用来收起审批窗、显示对方地址——断开通知说的是
    /// 「某个会话结束了」，名单空了才是「没人在控制」。core 收尾时先清名单、后报断开。
    fn absorb(&mut self, update: &HostUpdate) {
        match update {
            HostUpdate::Listening {
                listen_addr,
                display_addr,
                ..
            } => {
                if let Ok(parsed) = listen_addr.parse::<SocketAddr>() {
                    if parsed.port() != 0 {
                        self.listen_port = Some(parsed.port());
                    }
                }
                self.display_addr = Some(display_addr.clone());
            }
            HostUpdate::PasswordRotated { password } => {
                self.temp_code = password.clone();
            }
            HostUpdate::ClientConnected { remote_addr }
            | HostUpdate::OwnerConnected { remote_addr, .. } => {
                // 名单事件紧随其后，到之前先按地址显示是谁
                self.session_active = true;
                self.connected_peer = Some(remote_addr.clone());
            }
            HostUpdate::ClientDisconnected { .. } => {
                if self.controllers.is_empty() {
                    self.session_active = false;
                    self.connected_peer = None;
                }
            }
            HostUpdate::ActiveControllersChanged { controllers } => {
                self.controllers = controllers.clone();
                self.session_active = !controllers.is_empty();
                self.connected_peer = controllers.first().map(controller_label);
            }
            HostUpdate::Stopped => {
                // 清空已失效句柄与会话状态，使上层 `host.handle.is_none()` 自动重启恢复逻辑真正生效
                self.handle = None;
                self.session_active = false;
                self.connected_peer = None;
                self.controllers.clear();
                self.temp_code.clear();
                self.listen_port = None;
                self.display_addr = None;
            }
            _ => {}
        }
    }

    /// 停止被控服务。
    pub fn stop(&mut self) {
        if let Some(mut handle) = self.handle.take() {
            handle.stop();
        }
        self.reset();
    }

    /// 停止被控服务，并向在途控制端发送指定的告别原因
    /// （`ByeReason::SessionSwitching` 可让控制端自动重连到接管方）。
    pub fn stop_with_reason(&mut self, reason: rc_session::proto::ByeReason) {
        if let Some(mut handle) = self.handle.take() {
            handle.stop_with_reason(reason);
        }
        self.reset();
    }

    /// 清除远端「允许远程控制」覆盖标记（登出、切换账号或更换设备 ID 时调用）。
    pub fn clear_allow_owner_control_override(&mut self) {
        self.allow_owner_control_override = None;
    }

    /// 退出登录时停掉被控服务：没有账号就没有 mTLS 身份，不该再对外服务；
    /// 在途控制端收到「正常结束」的告别。
    pub fn stop_for_logout(&mut self) {
        self.allow_owner_control_override = None;
        self.stop_with_reason(rc_session::proto::ByeReason::Normal);
    }

    fn reset(&mut self) {
        self.session_active = false;
        self.temp_code.clear();
        self.connected_peer = None;
        self.controllers.clear();
        self.display_addr = None;
        self.listen_port = None;
        self.allow_remote_assist = false;
        self.requested_allow_remote_assist = false;
        self.requires_password = false;
        self.prelogin_mode = false;
        self.prelogin_file_transfer_dir = None;
    }
}

/// 活跃控制端在界面上显示的名字：设备名 → 设备码 → 会话 ID。
///
/// 本机被控横幅、托盘状态、后台日志共用这一份。
pub fn controller_label(controller: &ActiveControllerSession) -> String {
    let by_name = controller.controller_device_name.trim();
    let by_id = controller.controller_device_id.trim();
    if !by_name.is_empty() {
        by_name.to_string()
    } else if !by_id.is_empty() {
        by_id.to_string()
    } else {
        controller.session_id.clone()
    }
}

/// 控制端的会话模式在界面上的说法。
pub fn controller_mode_label(mode: &str) -> &'static str {
    match mode {
        "watch_only" => "仅观看",
        "tools" => "仅工具",
        _ => "远程控制",
    }
}

/// mTLS 束（与主控连接共用一套设备证书链）。
pub fn build_mtls(manager: &AuthSessionManager) -> Result<SessionMtlsBundle, String> {
    let missing_err = |raw: &str| {
        crate::auth_text::ui_error_text(&crate::auth_text::pki_cert_missing_ui_error(raw))
    };
    let cfg = manager.server_config();
    let session = manager.current_session();
    let ca_cert_pem = cfg
        .ca_cert_pem
        .clone()
        .ok_or_else(|| missing_err("服务器 CA 尚未锚定"))?;
    let cert_manager = manager.cert_manager();
    let (cert_pem, _) = cert_manager
        .load_device_cert()
        .ok_or_else(|| missing_err("本机设备证书缺失"))?;
    let key_pem = cert_manager
        .tls_key_pem()
        .map_err(|err| missing_err(&err))?;
    let local_user_id = session
        .as_ref()
        .map(|s| s.user_id.clone())
        .ok_or_else(|| missing_err("登录会话缺失"))?;
    Ok(SessionMtlsBundle {
        ca_cert_pem,
        cert_pem,
        key_pem,
        local_user_id,
        expected_peer_device_id: None,
        expected_peer_user_id: None,
    })
}

/// OwnerTicket 免密自控校验器（服务端公钥就绪时构造；否则 None 走密码/审批）。
fn build_owner_verifier(
    manager: &AuthSessionManager,
) -> Option<Arc<dyn rc_session::auth::OwnerTicketVerifier>> {
    let cfg = manager.server_config();
    let pubkey_hex = cfg.server_auth_pubkey_hex.clone()?;
    let session = manager.current_session()?;
    // 绑定设备 ID 从 server 配置缓存取（登录会话未存 device_id）
    let device_id = manager
        .server_config()
        .cached_device_id
        .clone()
        .filter(|d| !d.is_empty())?;
    let verifier = rc_client_core::cert_manager::RcOwnerTicketVerifier::new(
        &pubkey_hex,
        session.user_id.clone(),
        device_id,
    )
    .ok()?;
    Some(Arc::new(verifier))
}

/// 中继连入桥接：host 在运行时移交，否则用本端证书快速拒绝（H10：避免对端空等超时）。
pub fn bridge_relay_incoming(
    handle: Option<&HostHandle>,
    incoming: rc_client_core::signal_client::RelayIncoming,
    manager: &AuthSessionManager,
) {
    if let Some(handle) = handle {
        handle.offer_relay_incoming(incoming);
        return;
    }
    let mtls = build_mtls(manager)
        .ok()
        .map(|b| rc_client_core::relay_transport::RelayMtlsConfig {
            ca_cert_pem: b.ca_cert_pem,
            client_cert_pem: b.cert_pem,
            client_key_pem: b.key_pem,
            server_name: None,
        });
    rc_client_core::relay_transport::reject_relay_incoming_fast(incoming, mtls);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn controller(name: &str, id: &str, is_owner: bool, mode: &str) -> ActiveControllerSession {
        ActiveControllerSession {
            session_id: "s-1".into(),
            controller_device_id: id.into(),
            controller_device_name: name.into(),
            controller_os: "windows".into(),
            is_owner,
            mode: mode.into(),
            connected_at_ms: 0,
        }
    }

    #[test]
    fn host_runtime_starts_idle() {
        let mut rt = HostRuntime::new();
        assert!(rt.handle.is_none());
        assert!(rt.poll().is_empty());
        // 没有被控服务时断开是空操作，不 panic
        assert!(!rt.disconnect_controller(None));
        rt.stop(); // 幂等
        assert!(!rt.session_active);
        assert!(rt.temp_code.is_empty());
        assert!(rt.controllers().is_empty());
    }

    #[test]
    fn session_follows_the_authoritative_controller_list() {
        let mut rt = HostRuntime::new();
        // 连上：名单事件还没到，先按地址显示是谁
        rt.absorb(&HostUpdate::ClientConnected {
            remote_addr: "10.0.0.9:5000".into(),
        });
        assert!(rt.session_active);
        assert_eq!(rt.connected_peer.as_deref(), Some("10.0.0.9:5000"));
        // core 的名单：以控制端自己报的身份为准
        rt.absorb(&HostUpdate::ActiveControllersChanged {
            controllers: vec![controller("LUOXIAO-LT", "766745052", false, "watch_only")],
        });
        assert!(rt.session_active);
        assert_eq!(rt.controllers().len(), 1);
        assert_eq!(rt.connected_peer.as_deref(), Some("LUOXIAO-LT"));
        // 名单里只剩别的会话（按会话断开之后）：还在被控，显示换成剩下的那个
        rt.absorb(&HostUpdate::ActiveControllersChanged {
            controllers: vec![controller("OFFICE-PC", "123456789", true, "remote_control")],
        });
        assert_eq!(rt.connected_peer.as_deref(), Some("OFFICE-PC"));
        // core 收尾：先清名单，后报断开
        rt.absorb(&HostUpdate::ActiveControllersChanged {
            controllers: Vec::new(),
        });
        assert!(!rt.session_active);
        assert!(rt.connected_peer.is_none());
        rt.absorb(&HostUpdate::ClientDisconnected {
            reason: "控制端已断开".into(),
        });
        assert!(!rt.session_active);
    }

    #[test]
    fn disconnect_notice_does_not_end_a_listed_session() {
        let mut rt = HostRuntime::new();
        rt.absorb(&HostUpdate::ActiveControllersChanged {
            controllers: vec![controller("OFFICE-PC", "123456789", true, "remote_control")],
        });
        // 名单没清就来了断开通知：说明结束的是别的会话，还在被控
        rt.absorb(&HostUpdate::ClientDisconnected {
            reason: "某个会话结束了".into(),
        });
        assert!(rt.session_active);
        assert_eq!(rt.connected_peer.as_deref(), Some("OFFICE-PC"));
        // 停止被控服务：名单一并清掉
        rt.absorb(&HostUpdate::Stopped);
        assert!(!rt.session_active);
        rt.reset();
        assert!(rt.controllers().is_empty());
    }

    #[test]
    fn controller_labels_prefer_name_then_id() {
        let named = controller("  LUOXIAO-LT ", "766745052", true, "remote_control");
        assert_eq!(controller_label(&named), "LUOXIAO-LT");
        assert_eq!(controller_mode_label(&named.mode), "远程控制");
        // 没报设备名：退到设备码
        let unnamed = controller("", "766745052", false, "watch_only");
        assert_eq!(controller_label(&unnamed), "766745052");
        assert_eq!(controller_mode_label(&unnamed.mode), "仅观看");
        // 都没有：退到会话 ID
        let anonymous = controller("  ", "", false, "tools");
        assert_eq!(controller_label(&anonymous), "s-1");
        assert_eq!(controller_mode_label(&anonymous.mode), "仅工具");
    }

    #[test]
    fn password_mode_distinguishes_temp_custom_and_approval_only() {
        assert_eq!(
            super::parse_host_password_mode(None),
            super::HostPasswordMode::TempCode
        );
        assert_eq!(
            super::parse_host_password_mode(Some("")),
            super::HostPasswordMode::ApprovalOnly
        );
        assert_eq!(
            super::parse_host_password_mode(Some("  ")),
            super::HostPasswordMode::ApprovalOnly
        );
        assert_eq!(
            super::parse_host_password_mode(Some("123456")),
            super::HostPasswordMode::Custom("123456".to_string())
        );

        let (temp_pw, temp_rotate, temp_display) = super::resolve_host_password_config(None);
        assert!(temp_pw.is_some() && !temp_pw.as_deref().unwrap().is_empty());
        assert!(temp_rotate);
        assert_eq!(temp_pw.as_deref(), Some(temp_display.as_str()));

        let (no_pw, no_rotate, no_display) =
            super::resolve_host_password_config(Some(String::new()));
        assert_eq!(no_pw, None);
        assert!(!no_rotate);
        assert!(no_display.is_empty());

        let (custom_pw, custom_rotate, custom_display) =
            super::resolve_host_password_config(Some("secret".to_string()));
        assert_eq!(custom_pw.as_deref(), Some("secret"));
        assert!(!custom_rotate);
        assert!(custom_display.is_empty());
    }

    #[test]
    fn host_listen_addr_defaults_to_dual_stack_and_listening_updates_display_addr() {
        let addr = super::default_listen_addr();
        assert_eq!(addr.port(), super::HOST_PORT);

        let mut rt = HostRuntime::new();
        assert!(rt.advertising_target().is_none());
        rt.absorb(&HostUpdate::Listening {
            listen_addr: "[::]:19901".to_string(),
            display_addr: "[fd00::10]:19901".to_string(),
            backend: "dxgi".to_string(),
        });
        assert_eq!(rt.listen_port, Some(19901));
        assert_eq!(rt.display_addr.as_deref(), Some("[fd00::10]:19901"));
        rt.absorb(&HostUpdate::Stopped);
        assert!(rt.listen_port.is_none());
        assert!(rt.display_addr.is_none());
    }
}
