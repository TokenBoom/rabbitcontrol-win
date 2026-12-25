//! `rc-daemon` 凭据单点托管与状态同步 IPC 数据结构（脱敏 `Debug`，零 `unsafe`）。

use std::fmt;

use rc_client_core::app_prefs::AppPrefs;
use rc_client_core::auth_client::StoredAuthSession;
use rc_client_core::cert_manager::DeviceCertMetadata;
use rc_client_core::proxy::{ProxyConfig, ProxyMode, ProxyProtocol};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 计算 `device_key` 的 SHA-256 十六进制前缀（16 位小写 hex，用于跨进程比对设备码是否变化而不泄露原值）。
pub fn device_key_sha256_prefix(device_key: &str) -> Option<String> {
    let trimmed = device_key.trim();
    if trimmed.is_empty() {
        return None;
    }
    let digest = Sha256::digest(trimmed.as_bytes());
    let mut out = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    Some(out)
}

/// 生成指定会话的登录前代理控制管道名（`SYSTEM + BA` 独占）。
pub fn prelogin_pipe_name(session_id: u32) -> String {
    format!(r"\\.\pipe\rabbitcontrol-prelogin-s{session_id}")
}

/// 生成指定会话的登录前吊销内核事件名（`SYSTEM + BA` 独占，由 `rc-daemon` 置位，`desktop-helper` 毫秒级熔断）。
pub fn prelogin_revoked_event_name(session_id: u32) -> String {
    format!(r"Global\RabbitControlPreloginRevoked-s{session_id}")
}

/// 生成指定会话的登录前代理单实例互斥量名（`SYSTEM + BA` 独占）。
pub fn prelogin_mutex_name(session_id: u32) -> String {
    format!(r"Global\RabbitControlPreloginAgent-s{session_id}")
}

/// `rc-daemon` 发往登录前代理控制管道（`\\.\pipe\rabbitcontrol-prelogin-s{S}`）的指令。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum PreloginControlRequest {
    /// 查询登录前代理就绪态（信令在线 / 被控监听）。
    Status,
    /// 通知重新加载 `service-config/prefs.json` 与全局代理。
    ReloadConfig,
    /// 通知设备证书已续签，热刷 mTLS。
    CertRenewed,
    /// 优雅停机（本人登录时 `session_switching = true` 发 `ByeReason::SessionSwitching`，否则 `Normal`）。
    GracefulStop {
        /// 是否发送 `ByeReason::SessionSwitching` 通知主控自动重连。
        #[serde(default)]
        session_switching: bool,
    },
}

/// 登录前代理控制管道响应。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PreloginControlResponse {
    /// 是否执行成功。
    pub ok: bool,
    /// 信令是否已在线。
    pub signal_online: bool,
    /// 被控服务是否已处于监听就绪态。
    pub host_listening: bool,
    /// 失败原因。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn default_true() -> bool {
    true
}

/// 同步给守护服务与登录前代理的 7 字段白名单偏好（稳定 `< 4 KiB`，绝不携带 `file_transfer_dir`、
/// `client_lock_*`、`device_snapshots` 或 `saved_portmaps`）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServicePrefs {
    /// 是否允许他人远程协助（登录前仅在配合非空固定自定义密码时生效）。
    pub allow_remote_assist: bool,
    /// 自定义固定密码（`None` 临时码、`Some("")` 无密码仅审批、`Some(nonempty)` 固定密码）。
    pub custom_host_password: Option<String>,
    /// 已解析的有效代理快照（若用户选择 `ProxyMode::System`，由用户态预先解析为具体代理快照同步）。
    pub effective_proxy: ProxyConfig,
    /// 是否启用 UPnP 端口映射。
    pub upnp_enabled: bool,
    /// 是否开启帧级调试日志。
    pub debug_log_enabled: bool,
    /// 他人远程协助时是否允许文件互传。
    pub allow_assist_file_transfer: bool,
    /// 是否允许同账号远程重启 / 关机本机（覆盖登录前无头代理，桌面端默认 `true`）。
    #[serde(default = "default_true")]
    pub allow_remote_power: bool,
}

impl Default for ServicePrefs {
    fn default() -> Self {
        Self {
            allow_remote_assist: false,
            custom_host_password: None,
            effective_proxy: ProxyConfig::default(),
            upnp_enabled: false,
            debug_log_enabled: false,
            allow_assist_file_transfer: false,
            allow_remote_power: true,
        }
    }
}

impl fmt::Debug for ServicePrefs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServicePrefs")
            .field("allow_remote_assist", &self.allow_remote_assist)
            .field(
                "has_custom_host_password",
                &self
                    .custom_host_password
                    .as_deref()
                    .is_some_and(|p| !p.trim().is_empty()),
            )
            .field("effective_proxy", &self.effective_proxy)
            .field("upnp_enabled", &self.upnp_enabled)
            .field("debug_log_enabled", &self.debug_log_enabled)
            .field(
                "allow_assist_file_transfer",
                &self.allow_assist_file_transfer,
            )
            .field("allow_remote_power", &self.allow_remote_power)
            .finish()
    }
}

impl ServicePrefs {
    /// 读取当前登录 Windows 用户的系统代理并转换为可用于守护服务/登录前代理的具体 `Manual` 快照。
    pub fn resolve_system_proxy_snapshot() -> Option<ProxyConfig> {
        let sys = rc_win32core::net::system_proxy()?;
        if sys.host.trim().is_empty() || sys.port == 0 {
            return None;
        }
        Some(ProxyConfig {
            mode: ProxyMode::Manual,
            protocol: Some(if sys.socks5 {
                ProxyProtocol::Socks5
            } else {
                ProxyProtocol::Http
            }),
            host: sys.host,
            port: sys.port,
            username: None,
            password: None,
        })
    }

    /// 从用户态完整 `AppPrefs` 提取精简 7 字段白名单，并将 `ProxyMode::System` 解析为具体快照。
    pub fn from_app_prefs(prefs: &AppPrefs, resolved_system_proxy: Option<ProxyConfig>) -> Self {
        let effective_proxy = match prefs.proxy.mode {
            ProxyMode::System => resolved_system_proxy.unwrap_or_default(),
            _ => prefs.proxy.clone(),
        };
        Self {
            allow_remote_assist: prefs.allow_remote_assist,
            custom_host_password: prefs.custom_host_password.clone(),
            effective_proxy,
            upnp_enabled: prefs.upnp_enabled,
            debug_log_enabled: prefs.debug_log_enabled,
            allow_assist_file_transfer: prefs.allow_assist_file_transfer,
            allow_remote_power: prefs.allow_remote_power,
        }
    }

    /// 构造与 Core `camelCase` `AppPrefs` 100% 同构的干净实例（供 `rc-daemon` 写入 `service-config/prefs.json`）。
    pub fn to_clean_app_prefs(&self) -> AppPrefs {
        AppPrefs {
            allow_remote_assist: self.allow_remote_assist,
            custom_host_password: self.custom_host_password.clone(),
            proxy: self.effective_proxy.clone(),
            upnp_enabled: self.upnp_enabled,
            debug_log_enabled: self.debug_log_enabled,
            allow_assist_file_transfer: self.allow_assist_file_transfer,
            allow_remote_power: self.allow_remote_power,
            ..AppPrefs::default()
        }
    }
}

/// 纳管模式（CAS 防并发覆盖新 RT）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum EnrollMode {
    /// 仅当服务尚未绑定时纳管；若已 `bound-self` 则不覆写磁盘直接幂等返回当前最新会话。
    MigrateIfUnbound,
    /// 显式替换会话（新登录 / 注册 / 强制改密后调用）。
    ReplaceSession {
        /// 可选预期代次（用于并发防重放）。
        #[serde(default)]
        expected_epoch: Option<u64>,
    },
}

/// 设备密钥与证书打包载荷（仅在首次纳管由用户态单向上传给 `rc-daemon`，绝不反向导出私钥）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonCertBundle {
    /// Ed25519 设备 PoP PKCS#8 原始字节的 Base64/Hex 编码（此处采用小写 hex）。
    pub ed25519_pk8_hex: String,
    /// ECDSA P-256 TLS 私钥 PEM。
    pub tls_key_pem: String,
    /// 叶子设备证书 PEM。
    pub device_cert_pem: String,
    /// 设备证书元数据 JSON。
    pub device_cert_meta: DeviceCertMetadata,
}

impl fmt::Debug for DaemonCertBundle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DaemonCertBundle")
            .field("ed25519_pk8_len", &self.ed25519_pk8_hex.len())
            .field("tls_key_pem", &"[REDACTED]")
            .field("device_cert_pem_len", &self.device_cert_pem.len())
            .field("serial_hex", &self.device_cert_meta.serial_hex)
            .field("device_id", &self.device_cert_meta.device_id)
            .finish()
    }
}

/// 首次纳管完整请求载荷（含 `server.json`、`auth.json`、证书束、白名单偏好与被控开关）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollBundle {
    /// 纳管模式（自动迁移用 `MigrateIfUnbound`，显式新登录用 `ReplaceSession`）。
    pub mode: EnrollMode,
    /// 序列化的 `ServerConfig` JSON 文本。
    pub server_json: String,
    /// 当前登录态（含活跃 `refresh_token`）。
    pub auth_session: StoredAuthSession,
    /// 设备密钥与证书束。
    pub certs: DaemonCertBundle,
    /// 7 字段白名单服务偏好。
    pub prefs: ServicePrefs,
    /// 「允许本机被控」开关。
    pub host_enabled: bool,
}

impl fmt::Debug for EnrollBundle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnrollBundle")
            .field("mode", &self.mode)
            .field("server_json_len", &self.server_json.len())
            .field("user_id", &self.auth_session.user_id)
            .field("certs", &self.certs)
            .field("prefs", &self.prefs)
            .field("host_enabled", &self.host_enabled)
            .finish()
    }
}

/// 守护服务绑定状态分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BindingState {
    /// 尚未绑定任何 Windows 账号。
    Unbound,
    /// 已绑定到当前调用方 Windows 账号（`caller.sid == owner_sid`）。
    BoundSelf,
    /// 已绑定到本机其他 Windows 账号（拒绝当前调用方读取凭据）。
    BoundOtherUser,
    /// 已绑定到当前账号，但凭据已吊销/过期需要本机重新登录。
    ReloginRequired,
}

/// `binding-status` 响应载荷（无敏感字段）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BindingStatus {
    /// 绑定状态。
    pub state: BindingState,
    /// 单调递增认证代次。
    pub auth_epoch: u64,
    /// 绑定设备 9 位码。
    pub device_id: Option<String>,
    /// 当前 `device_key` 的 SHA-256 前缀（16 hex，用于快速检测设备码是否变更）。
    pub device_key_sha256_prefix: Option<String>,
    /// 当前生效设备证书序列号（用于触发用户态公开证书同步）。
    pub cert_serial_hex: Option<String>,
    /// 当前监管模式（`"standdown" | "waiting-console" | "prelogin" | "user-session" | "other-user"`）。
    pub mode: String,
    /// 重启登录前自动被控是否已就绪。
    pub prelogin_ready: bool,
    /// 是否允许被控。
    pub host_enabled: bool,
    /// 最近一次守护认证/交接错误说明。
    pub last_error: Option<String>,
}

impl Default for BindingStatus {
    fn default() -> Self {
        Self {
            state: BindingState::Unbound,
            auth_epoch: 0,
            device_id: None,
            device_key_sha256_prefix: None,
            cert_serial_hex: None,
            mode: "waiting-console".to_string(),
            prelogin_ready: false,
            host_enabled: true,
            last_error: None,
        }
    }
}

/// 脱敏后的短期访问会话（`refresh_token` 永远不经普通 IPC 返回，注入 Core 时为空串 `""`）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SanitizedAuthSession {
    /// 用户唯一 ID。
    pub user_id: String,
    /// 邮箱。
    pub email: String,
    /// 显示昵称。
    #[serde(default)]
    pub display_name: String,
    /// 角色。
    #[serde(default)]
    pub role: String,
    /// 短期 JWT Access Token。
    pub access_token: String,
    /// Access Token 过期 Unix 时间戳（秒）。
    pub access_expires_at_unix_sec: u64,
    /// 是否强制改密。
    #[serde(default)]
    pub must_change_password: bool,
    /// 所属服务器主机名或 IP。
    #[serde(default)]
    pub server_host: String,
    /// 所属服务器 API 端口。
    #[serde(default)]
    pub api_port: u16,
    /// 服务端下发会话代次。
    pub auth_epoch: u64,
    /// 当前权威设备证书序列号（如有）。
    #[serde(default)]
    pub cert_serial_hex: Option<String>,
    /// 当前权威设备 9 位码（如有）。
    #[serde(default)]
    pub device_id: Option<String>,
}

impl fmt::Debug for SanitizedAuthSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SanitizedAuthSession")
            .field("user_id", &self.user_id)
            .field("email", &self.email)
            .field("access_token", &"[REDACTED]")
            .field(
                "access_expires_at_unix_sec",
                &self.access_expires_at_unix_sec,
            )
            .field("must_change_password", &self.must_change_password)
            .field("auth_epoch", &self.auth_epoch)
            .field("cert_serial_hex", &self.cert_serial_hex)
            .field("device_id", &self.device_id)
            .finish()
    }
}

impl SanitizedAuthSession {
    /// 从权威 [`StoredAuthSession`] 脱敏构造（强制剥离 `refresh_token`）。
    pub fn from_stored(
        stored: &StoredAuthSession,
        auth_epoch: u64,
        cert_serial_hex: Option<String>,
        device_id: Option<String>,
    ) -> Self {
        Self {
            user_id: stored.user_id.clone(),
            email: stored.email.clone(),
            display_name: stored.display_name.clone(),
            role: stored.role.clone(),
            access_token: stored.access_token.clone(),
            access_expires_at_unix_sec: stored.access_expires_at_unix_sec,
            must_change_password: stored.must_change_password,
            server_host: stored.server_host.clone(),
            api_port: stored.api_port,
            auth_epoch,
            cert_serial_hex,
            device_id,
        }
    }

    /// 转换为可注入 Core `AuthSessionManager::apply_external_session` 的内存会话（`refresh_token` 为空串）。
    pub fn into_memory_stored_session(&self) -> StoredAuthSession {
        StoredAuthSession {
            user_id: self.user_id.clone(),
            email: self.email.clone(),
            display_name: self.display_name.clone(),
            role: self.role.clone(),
            access_token: self.access_token.clone(),
            access_expires_at_unix_sec: self.access_expires_at_unix_sec,
            refresh_token: String::new(),
            must_change_password: self.must_change_password,
            server_host: self.server_host.clone(),
            api_port: self.api_port,
        }
    }
}

/// 公开设备证书与设备标识同步载荷（**绝不含任何私钥**）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicDeviceCert {
    /// 叶子设备证书 PEM（公开）。
    pub cert_pem: String,
    /// 设备证书元数据。
    pub meta: DeviceCertMetadata,
    /// 服务端 CA 证书 PEM（公开）。
    #[serde(default)]
    pub ca_cert_pem: Option<String>,
    /// 服务端 Ed25519 公钥 hex（公开，供 `OwnerTicketVerifier`）。
    #[serde(default)]
    pub server_auth_pubkey_hex: Option<String>,
    /// 设备 9 位码。
    #[serde(default)]
    pub device_id: Option<String>,
    /// 设备永久密钥标识（非私钥，用于保持同机同设备码）。
    #[serde(default)]
    pub device_key: Option<String>,
}

impl fmt::Debug for PublicDeviceCert {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PublicDeviceCert")
            .field("serial_hex", &self.meta.serial_hex)
            .field("device_id", &self.device_id)
            .field("has_ca", &self.ca_cert_pem.is_some())
            .finish()
    }
}

/// 改密成功返回载荷（新脱敏会话 + 立即续签后的公开设备证书）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangePasswordResult {
    /// 最新脱敏会话。
    pub session: SanitizedAuthSession,
    /// 改密后立即续签的新设备公开证书（若续签因瞬态网络延后可为 `None`）。
    #[serde(default)]
    pub public_cert: Option<PublicDeviceCert>,
}

/// `status` 扩展状态快照。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DaemonStatusInfo {
    /// 守护服务版本号。
    pub version: String,
    /// 受管代理文件名。
    pub agent: String,
    /// 是否处于用户手动整体退出暂停态。
    pub standdown: bool,
    /// 运行时长（秒）。
    pub uptime_sec: u64,
    /// 当前监管模式。
    pub mode: String,
    /// 重启登录前自动被控是否已就绪。
    pub prelogin_ready: bool,
}

/// 守护认证调用的细粒度错误分类（供 `TokenSource` / `DaemonAuthWatcher` / `Engine` 精确区分瞬态与终态）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonAuthError {
    /// 守护服务未运行（`PipeError::NotFound`）。
    NotRunning,
    /// 正在两阶段停服交还冻结窗内（静默退避，绝不触发重登或 `AuthBlocked`）。
    HandoffInProgress,
    /// 登录前代理正在停机交接（静默退避，防 AB-BA 死锁）。
    Stopping,
    /// 账号凭据已吊销/失效，需要本机重新登录。
    ReloginRequired(String),
    /// 瞬态网络不可达/超时（应走快速退避与网络恢复唤醒）。
    Network(String),
    /// 鉴权拒绝（如绑定归属其他 Windows 账号）。
    Denied(String),
    /// 其他错误。
    Other(String),
}

impl fmt::Display for DaemonAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DaemonAuthError::NotRunning => write!(f, "后台守护服务未运行"),
            // 使用「网络暂不可达」风格前缀，防止 Core `connect_error.rs` 将其误分类为 `AUTH_RELOGIN_REQUIRED`
            DaemonAuthError::HandoffInProgress => {
                write!(f, "网络暂不可达：后台服务正在交还登录态，请稍候")
            }
            DaemonAuthError::Stopping => write!(f, "网络暂不可达：后台登录前代理正在交接退出"),
            DaemonAuthError::ReloginRequired(msg) => write!(f, "{msg}"),
            DaemonAuthError::Network(msg) => write!(f, "{msg}"),
            DaemonAuthError::Denied(msg) => write!(f, "{msg}"),
            DaemonAuthError::Other(msg) => write!(f, "{msg}"),
        }
    }
}

impl DaemonAuthError {
    /// 按守护服务返回的标准错误码与错误消息归类。
    pub fn from_wire(code: Option<&str>, message: &str) -> Self {
        match code {
            Some("handoff_in_progress") => DaemonAuthError::HandoffInProgress,
            Some("stopping") => DaemonAuthError::Stopping,
            Some("relogin_required") => DaemonAuthError::ReloginRequired(message.to_string()),
            Some("network") => DaemonAuthError::Network(message.to_string()),
            Some("denied") => DaemonAuthError::Denied(message.to_string()),
            _ => {
                let lower = message.to_ascii_lowercase();
                if lower.contains("handoff_in_progress") {
                    DaemonAuthError::HandoffInProgress
                } else if lower.contains("stopping") {
                    DaemonAuthError::Stopping
                } else if lower.contains("拒绝") || lower.contains("denied") {
                    DaemonAuthError::Denied(message.to_string())
                } else if lower.contains("网络")
                    || lower.contains("超时")
                    || lower.contains("timeout")
                    || lower.contains("unreachable")
                {
                    DaemonAuthError::Network(message.to_string())
                } else {
                    DaemonAuthError::Other(message.to_string())
                }
            }
        }
    }
}

/// 存储在 `%USERPROFILE%\.config\rabbitcontrol\daemon-managed.json` 的无敏感字段纳管标记。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonManagedMarker {
    /// 绑定归属的 Windows 用户 SID 字符串（用于防跨用户误读）。
    pub owner_sid: String,
    /// RabbitControl 账号用户 ID。
    pub user_id: String,
    /// 绑定设备 9 位码。
    pub device_id: String,
    /// 最近一次同步确认的守护认证代次。
    pub auth_epoch: u64,
}

impl DaemonManagedMarker {
    /// 标记文件名。
    pub const FILENAME: &'static str = "daemon-managed.json";

    /// 默认路径（位于当前生效 `config_dir()` 下）。
    pub fn default_path() -> std::path::PathBuf {
        rc_client_core::config_paths::config_dir().join(Self::FILENAME)
    }

    /// 暂存交还文件名（两阶段停服期间写盘，绝不写正式 `auth.json`）。
    pub fn handoff_staging_path() -> std::path::PathBuf {
        rc_client_core::config_paths::config_dir().join("auth.json.handoff")
    }

    /// 读取标记（缺失或损坏返回 `None`）。
    pub fn load_from(path: &std::path::Path) -> Option<Self> {
        let bytes = std::fs::read(path).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// 原子保存标记文件（同目录临时文件 + 替换，含防 Windows 共享冲突短重试）。
    pub fn save_to(path: &std::path::Path, marker: &Self) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建纳管标记目录失败：{e}"))?;
        }
        let mut content =
            serde_json::to_string_pretty(marker).map_err(|e| format!("序列化纳管标记失败：{e}"))?;
        content.push('\n');
        let pid = std::process::id();
        let tmp = path.with_extension(format!("json.{pid}.tmp"));
        std::fs::write(&tmp, content.as_bytes())
            .map_err(|e| format!("写入纳管标记临时文件失败：{e}"))?;
        let mut last_err = None;
        for attempt in 0..3 {
            match std::fs::rename(&tmp, path) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    last_err = Some(e);
                    if attempt < 2 {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                }
            }
        }
        let _ = std::fs::remove_file(&tmp);
        Err(format!(
            "替换纳管标记文件失败：{}",
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "未知错误".to_string())
        ))
    }
}

/// 守护服务上报的虚拟显示器驱动状态载荷（`op = "vdd-status"`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonVddStatus {
    /// 状态字符串（`"ready" | "not_installed" | "permission_denied" | "busy_by_other_app" | "unavailable"`）。
    pub state: String,
    /// 驱动后端标签（如 `"parsec-vdd"`）。
    pub backend: String,
    /// 可选驱动版本字符串（如 `"0.45"`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver_version: Option<String>,
    /// 守护服务侧探测本机是否已安装虚拟显示器驱动（与临时异常区分）。
    #[serde(default)]
    pub driver_installed: bool,
    /// 当前由守护服务托管的活跃虚拟屏数量。
    #[serde(default)]
    pub active_count: usize,
    /// 可选诊断/引导文案。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// 守护服务执行虚拟显示器驱动安装或卸载的返回载荷（`op = "vdd-install-driver" | "vdd-uninstall-driver"`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DaemonVddOpResult {
    /// 是否需要重启电脑才能完全生效（例如驱动卸载触发 `3010`）。
    pub reboot_required: bool,
    /// 可选可读说明。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// 守护服务单点插入虚拟显示器槽位后的返回载荷（`op = "vdd-plug-slot"`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonVddSlot {
    /// 底层驱动分配的槽位索引（`0..=15`）。
    pub slot: u32,
    /// 守护服务分配的单调递增显示序号（`1..`）。
    pub serial: u32,
}

#[cfg(test)]
mod service_prefs_tests {
    use super::*;

    #[test]
    fn service_prefs_defaults_allow_remote_power_to_true() {
        assert!(ServicePrefs::default().allow_remote_power);
        // 兼容旧版未含 allow_remote_power 字段的 JSON
        let legacy: ServicePrefs = serde_json::from_str(
            r#"{"allow_remote_assist":true,"upnp_enabled":true,"debug_log_enabled":false,"allow_assist_file_transfer":true}"#,
        )
        .expect("legacy ServicePrefs JSON should deserialize");
        assert!(legacy.allow_remote_power);
    }

    #[test]
    fn service_prefs_roundtrips_allow_remote_power_with_app_prefs() {
        let app = AppPrefs {
            allow_remote_power: false,
            ..AppPrefs::default()
        };
        let sp = ServicePrefs::from_app_prefs(&app, None);
        assert!(!sp.allow_remote_power);
        let clean = sp.to_clean_app_prefs();
        assert!(!clean.allow_remote_power);
    }
}
