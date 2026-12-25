//! 后台代理增量信令事件缓冲（游标拉取）与 `rc-daemon` 凭据纳管/公开证书同步桥接。
//!
//! 并发与安全不变量：
//! - [`SignalEventRing`] 严格有界（每类上限 256 条），信令重连/重建时递增 `signal_epoch` 并清空旧增量，
//!   避免陈旧离线事件覆盖新 REST 快照；
//! - [`try_auto_migrate_to_daemon`] 严格在 `auth.json.lock` 下执行 `MigrateIfUnbound`，
//!   且**先原子写 `daemon-managed.json`、再删除本地 `auth.json`**，杜绝双份 RT 并发轮换与中途崩溃丢态；
//! - 全部公开证书同步仅写公开 `device_cert.pem` / `device_cert_meta.json` / `server.json`，绝不导出私钥。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use rc_appcore::agent_ipc::{
    ControlStateDelta, DeviceStatusDelta, PowerCapabilityDelta, PowerStatusDelta, SignalEventsDrain,
};
use rc_appcore::agent_state::AgentState;
use rc_appcore::auth_text::format_auth_error;
use rc_appcore::client_lock::LockStore;
use rc_appcore::daemon_ipc::{
    self, BindingState, DaemonAuthError, DaemonCertBundle, DaemonManagedMarker, EnrollBundle,
    EnrollMode, PublicDeviceCert, SanitizedAuthSession, ServicePrefs,
};
use rc_client_core::app_prefs;
use rc_client_core::auth_client::{self, AuthClientError, AuthSessionManager};
use rc_client_core::cert_manager::DeviceCertMetadata;
use rc_client_core::config_paths::acquire_file_lock;
use rc_client_core::server_config::{self, parse_device_id_input};
use rc_client_core::signal_client::{ActiveControllerSummary, PowerActionStatusEvent};

use crate::diag_log;

/// 引擎运行模式。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineMode {
    /// 登录用户会话内的常驻代理模式（默认）。
    User,
    /// Session S 登录界面受限代理模式（`LocalSystem` 剥离特权、无窗无托盘）。
    PreLogin {
        /// 钉死的受保护文件传输接收目录（`C:\ProgramData\RabbitControl\service-config\downloads`）。
        downloads_dir: PathBuf,
    },
}

/// 单文件 `(mtime, size)` 元数据指纹。
pub type FileStamp = (SystemTime, u64);
/// `(auth.json, daemon-managed.json)` 双文件元数据指纹。
pub type AuthDiskStamps = (Option<FileStamp>, Option<FileStamp>);

/// `client-lock.json` 热路径元数据缓存（避免 20Hz 节拍下重复读盘与 JSON 解析）。
#[derive(Default)]
pub(crate) struct LockStoreCache {
    pub(crate) last_stat_at: Option<Instant>,
    pub(crate) file_stamp: Option<FileStamp>,
    pub(crate) store: LockStore,
}

/// 读取单文件 `(mtime, len)` 指纹。
pub(crate) fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    Some((modified, meta.len()))
}

/// 读取 `(auth.json, daemon-managed.json)` 双文件指纹。
pub(crate) fn auth_disk_stamps(auth_path: &Path) -> AuthDiskStamps {
    let marker_path = auth_path.with_file_name(DaemonManagedMarker::FILENAME);
    (file_stamp(auth_path), file_stamp(&marker_path))
}

/// 无锁激活预检所需的只读输入快照（在短锁内克隆后离开 `Engine` 锁执行）。
#[derive(Clone)]
pub struct ActivationInputs {
    pub(crate) generation: u64,
    pub(crate) mode: EngineMode,
    pub(crate) use_daemon_auth: bool,
    pub(crate) server_path: PathBuf,
    pub(crate) auth_path: PathBuf,
    pub(crate) certs_dir: PathBuf,
    pub(crate) prefs_path: PathBuf,
    pub(crate) state_path: PathBuf,
    pub(crate) manager: std::sync::Arc<AuthSessionManager>,
}

/// 无锁激活预检产出（交给 `Engine::apply_activation_outcome` 短锁落地）。
pub struct ActivationOutcome {
    pub(crate) generation: u64,
    pub(crate) result: ActivationResult,
}

pub(crate) enum ActivationResult {
    DaemonManaged { session: SanitizedAuthSession },
    PortableLocal,
    NotLoggedIn,
    Transient(String),
    AuthBlocked(String),
}

/// 在 **不持有 `Engine` 锁** 的上下文中执行认证/守护纳管/服务器配置预检。
pub fn run_activation_preflight(inputs: ActivationInputs) -> ActivationOutcome {
    let cfg = server_config::load_from_path(&inputs.server_path);
    inputs.manager.update_server_config(cfg);

    let result = match &inputs.mode {
        EngineMode::PreLogin { .. } => match daemon_ipc::ensure_access_token(None) {
            Ok(session) => {
                let fresh_cfg = server_config::load_from_path(&inputs.server_path);
                inputs.manager.update_server_config(fresh_cfg);
                if inputs.manager.server_config().is_configured() {
                    ActivationResult::DaemonManaged { session }
                } else {
                    ActivationResult::NotLoggedIn
                }
            }
            Err(DaemonAuthError::ReloginRequired(msg) | DaemonAuthError::Denied(msg)) => {
                ActivationResult::AuthBlocked(msg)
            }
            Err(err) => ActivationResult::Transient(err.to_string()),
        },
        EngineMode::User => {
            if inputs.use_daemon_auth {
                match attach_or_migrate_daemon_auth(
                    &inputs.server_path,
                    &inputs.auth_path,
                    &inputs.certs_dir,
                    &inputs.prefs_path,
                    &inputs.state_path,
                    &inputs.manager,
                ) {
                    DaemonAttachResult::Managed { session, .. } => {
                        let fresh_cfg = server_config::load_from_path(&inputs.server_path);
                        inputs.manager.update_server_config(fresh_cfg);
                        if inputs.manager.server_config().is_configured() {
                            ActivationResult::DaemonManaged { session }
                        } else {
                            ActivationResult::NotLoggedIn
                        }
                    }
                    DaemonAttachResult::DaemonUnboundNotLoggedIn => ActivationResult::NotLoggedIn,
                    DaemonAttachResult::Transient(msg) => ActivationResult::Transient(msg),
                    DaemonAttachResult::ReloginRequired(msg) => ActivationResult::AuthBlocked(msg),
                    DaemonAttachResult::DaemonNotRunning | DaemonAttachResult::BoundOtherUser => {
                        preflight_portable_local(&inputs.manager)
                    }
                }
            } else {
                preflight_portable_local(&inputs.manager)
            }
        }
    };

    ActivationOutcome {
        generation: inputs.generation,
        result,
    }
}

fn preflight_portable_local(manager: &AuthSessionManager) -> ActivationResult {
    match manager.reload_from_disk() {
        Ok(Some(_)) => {
            if manager.server_config().is_configured() {
                ActivationResult::PortableLocal
            } else {
                ActivationResult::NotLoggedIn
            }
        }
        Ok(None) => ActivationResult::NotLoggedIn,
        Err(AuthClientError::ReloginRequired(msg)) => ActivationResult::AuthBlocked(msg),
        Err(err) => {
            ActivationResult::Transient(format!("登录状态无法恢复：{}", format_auth_error(err)))
        }
    }
}

/// 单类增量事件环形缓冲上限。
pub const MAX_EVENT_RING_ITEMS: usize = 256;

/// `auth.json.lock` 获取超时。
const AUTH_LOCK_TIMEOUT: Duration = Duration::from_secs(3);

/// 有界增量信令事件缓冲（供 `DrainSignalEvents { since_seq }` 游标拉取）。
#[derive(Debug, Default)]
pub struct SignalEventRing {
    signal_epoch: u64,
    latest_seq: u64,
    device_deltas: VecDeque<DeviceStatusDelta>,
    control_state_deltas: VecDeque<ControlStateDelta>,
    wol_deltas: VecDeque<rc_appcore::agent_ipc::WolStatusDelta>,
    wol_capable_snapshot: std::collections::HashMap<String, bool>,
    power_deltas: VecDeque<PowerCapabilityDelta>,
    power_capable_snapshot: std::collections::HashMap<String, bool>,
    power_status_deltas: VecDeque<PowerStatusDelta>,
    lan_codes: Vec<String>,
}

impl SignalEventRing {
    /// 当前最新增量事件序号。
    pub fn latest_seq(&self) -> u64 {
        self.latest_seq
    }

    /// 当前信令连接代际。
    pub fn signal_epoch(&self) -> u64 {
        self.signal_epoch
    }

    /// 信令断连/重建/停止时调用：递增代际并清空历史增量，防止旧离线事件覆盖新快照。
    pub fn reset_for_new_signal_epoch(&mut self) {
        self.signal_epoch = self.signal_epoch.saturating_add(1);
        self.device_deltas.clear();
        self.control_state_deltas.clear();
        self.wol_deltas.clear();
        self.wol_capable_snapshot.clear();
        self.power_deltas.clear();
        self.power_capable_snapshot.clear();
        self.power_status_deltas.clear();
        self.lan_codes.clear();
    }

    /// 记入一条设备在线态与允许远程控制增量。
    pub fn push_device_event(
        &mut self,
        device_id: String,
        online: bool,
        allow_remote_control: Option<bool>,
    ) {
        self.latest_seq = self.latest_seq.saturating_add(1);
        if self.device_deltas.len() >= MAX_EVENT_RING_ITEMS {
            self.device_deltas.pop_front();
        }
        self.device_deltas.push_back(DeviceStatusDelta {
            seq: self.latest_seq,
            device_id,
            online,
            allow_remote_control,
        });
    }

    /// 记入一条设备 WoL 远程唤醒能力增量并更新本地快照。
    pub fn push_wol_event(&mut self, device_id: String, wol_capable: bool) {
        self.latest_seq = self.latest_seq.saturating_add(1);
        if self.wol_deltas.len() >= MAX_EVENT_RING_ITEMS {
            self.wol_deltas.pop_front();
        }
        self.wol_capable_snapshot
            .insert(device_id.clone(), wol_capable);
        self.wol_deltas
            .push_back(rc_appcore::agent_ipc::WolStatusDelta {
                seq: self.latest_seq,
                device_id,
                wol_capable,
            });
    }

    /// 同步全量设备 WoL 能力快照（覆盖更新）。
    pub fn set_wol_capable_snapshot(&mut self, snapshot: std::collections::HashMap<String, bool>) {
        self.wol_capable_snapshot = snapshot;
    }

    /// 记入一条设备远程电源控制能力增量并更新本地快照。
    pub fn push_power_event(&mut self, device_id: String, power_control_capable: bool) {
        self.latest_seq = self.latest_seq.saturating_add(1);
        if self.power_deltas.len() >= MAX_EVENT_RING_ITEMS {
            self.power_deltas.pop_front();
        }
        self.power_capable_snapshot
            .insert(device_id.clone(), power_control_capable);
        self.power_deltas.push_back(PowerCapabilityDelta {
            seq: self.latest_seq,
            device_id,
            power_control_capable,
        });
    }

    /// 记入一条远程电源指令后续状态增量（`executing` / `cancelled_*` / `failed`）。
    pub fn push_power_status_event(&mut self, event: PowerActionStatusEvent) {
        self.latest_seq = self.latest_seq.saturating_add(1);
        if self.power_status_deltas.len() >= MAX_EVENT_RING_ITEMS {
            self.power_status_deltas.pop_front();
        }
        self.power_status_deltas.push_back(PowerStatusDelta {
            seq: self.latest_seq,
            event,
        });
    }

    /// 记入一条同账号设备被控名单增量。
    pub fn push_control_state(
        &mut self,
        device_id: String,
        controllers: Vec<ActiveControllerSummary>,
    ) {
        self.latest_seq = self.latest_seq.saturating_add(1);
        if self.control_state_deltas.len() >= MAX_EVENT_RING_ITEMS {
            self.control_state_deltas.pop_front();
        }
        self.control_state_deltas.push_back(ControlStateDelta {
            seq: self.latest_seq,
            device_id,
            controllers,
        });
    }

    /// 更新当前局域网发现的设备码集合（排序去重）。
    pub fn set_lan_codes(&mut self, mut codes: Vec<String>) {
        codes.retain(|c| !c.trim().is_empty());
        codes.sort();
        codes.dedup();
        self.lan_codes = codes;
    }

    /// 按游标 `since_seq` 拉取未消费增量（不破坏缓冲，支持多读取方或重读）。
    pub fn drain_since(&self, since_seq: u64) -> SignalEventsDrain {
        let device_deltas = self
            .device_deltas
            .iter()
            .filter(|item| item.seq > since_seq)
            .cloned()
            .collect();
        let control_state_deltas = self
            .control_state_deltas
            .iter()
            .filter(|item| item.seq > since_seq)
            .cloned()
            .collect();
        let wol_deltas = self
            .wol_deltas
            .iter()
            .filter(|item| item.seq > since_seq)
            .cloned()
            .collect();
        let power_deltas = self
            .power_deltas
            .iter()
            .filter(|item| item.seq > since_seq)
            .cloned()
            .collect();
        let power_status_deltas = self
            .power_status_deltas
            .iter()
            .filter(|item| item.seq > since_seq)
            .cloned()
            .collect();
        SignalEventsDrain {
            signal_epoch: self.signal_epoch,
            latest_seq: self.latest_seq,
            device_deltas,
            control_state_deltas,
            wol_deltas,
            wol_capable_snapshot: self.wol_capable_snapshot.clone(),
            power_deltas,
            power_capable_snapshot: self.power_capable_snapshot.clone(),
            power_status_deltas,
            lan_codes: self.lan_codes.clone(),
        }
    }
}

/// 过滤空串/纯空白的 `file_transfer_dir`，防止将空白路径传入 `HostRuntime`。
pub fn sanitize_transfer_dir(raw: Option<&str>) -> Option<PathBuf> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// 将从 `rc-daemon` 拉取的公开设备证书与设备标识同步到本地用户配置目录（绝不涉及私钥）。
///
/// 返回 `Ok(true)` 表示证书或 CA 发生了变化（调用方应调用 `host.refresh_mtls`）。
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
    Ok(changed)
}

/// 守护服务纳管探测结果（供用户态 `Engine` 决定走守护单点托管还是便携/多用户独立模式）。
#[derive(Debug, Clone)]
pub enum DaemonAttachResult {
    /// 守护服务已纳管当前登录 Windows 账号，返回最新脱敏会话、证书序列号与是否发生证书变更。
    Managed {
        /// 脱敏会话（无 `refresh_token`）。
        session: SanitizedAuthSession,
        /// 本次同步是否更新了设备证书或 CA。
        cert_changed: bool,
    },
    /// 守护服务正在运行且未绑定任何账号，且本机也没有可直接自动迁移的完整旧凭据（未登录态）。
    DaemonUnboundNotLoggedIn,
    /// 守护服务已绑定到本机其他 Windows 账号：当前用户须使用自己用户目录的便携独立模式。
    BoundOtherUser,
    /// 守护服务未安装或未运行：使用便携独立模式（本地 `auth.json` + 单点本地 `AuthMaintainer`）。
    DaemonNotRunning,
    /// 瞬态网络不可达 / 交接冻结窗 / 停机中（应快速退避 + 联网唤醒，绝不退回本地双维护）。
    Transient(String),
    /// 凭据已吊销/需重新登录。
    ReloginRequired(String),
}

/// 在用户态启动或重试激活时，检查 `rc-daemon` 绑定态并按需幂等执行首次 `MigrateIfUnbound` 纳管。
///
/// **并发约束**：本函数会发起本机管道 IPC（且可能触发单点刷新/纳管），严禁在持有 `Engine` 锁时调用！
pub fn attach_or_migrate_daemon_auth(
    server_path: &Path,
    auth_path: &Path,
    certs_dir: &Path,
    prefs_path: &Path,
    state_path: &Path,
    manager: &AuthSessionManager,
) -> DaemonAttachResult {
    let status = match daemon_ipc::binding_status() {
        Ok(s) => s,
        Err(DaemonAuthError::NotRunning) => return DaemonAttachResult::DaemonNotRunning,
        Err(DaemonAuthError::HandoffInProgress | DaemonAuthError::Stopping) => {
            return DaemonAttachResult::Transient("后台服务正在交接登录态，请稍候".to_string());
        }
        Err(DaemonAuthError::Network(msg)) => return DaemonAttachResult::Transient(msg),
        Err(DaemonAuthError::ReloginRequired(msg)) => {
            return DaemonAttachResult::ReloginRequired(msg);
        }
        Err(DaemonAuthError::Denied(_)) => return DaemonAttachResult::BoundOtherUser,
        Err(DaemonAuthError::Other(msg)) => return DaemonAttachResult::Transient(msg),
    };

    match status.state {
        BindingState::BoundOtherUser => DaemonAttachResult::BoundOtherUser,
        BindingState::ReloginRequired => {
            let reason = status
                .last_error
                .unwrap_or_else(|| "登录状态已失效，请重新登录".to_string());
            DaemonAttachResult::ReloginRequired(reason)
        }
        BindingState::BoundSelf => {
            adopt_bound_self(server_path, auth_path, manager, status.auth_epoch)
        }
        BindingState::Unbound => try_auto_migrate_to_daemon(
            server_path,
            auth_path,
            certs_dir,
            prefs_path,
            state_path,
            manager,
        ),
    }
}

fn adopt_bound_self(
    server_path: &Path,
    auth_path: &Path,
    manager: &AuthSessionManager,
    hint_epoch: u64,
) -> DaemonAttachResult {
    let session = match daemon_ipc::ensure_access_token(None) {
        Ok(s) => s,
        Err(DaemonAuthError::NotRunning) => return DaemonAttachResult::DaemonNotRunning,
        Err(DaemonAuthError::HandoffInProgress | DaemonAuthError::Stopping) => {
            return DaemonAttachResult::Transient("后台服务正在交接登录态，请稍候".to_string());
        }
        Err(DaemonAuthError::Network(msg)) => return DaemonAttachResult::Transient(msg),
        Err(DaemonAuthError::ReloginRequired(msg)) => {
            return DaemonAttachResult::ReloginRequired(msg);
        }
        Err(DaemonAuthError::Denied(_)) => return DaemonAttachResult::BoundOtherUser,
        Err(DaemonAuthError::Other(msg)) => return DaemonAttachResult::Transient(msg),
    };

    // 同步纳管标记并清理可能残留的旧用户态 auth.json（严格要求先拿到 auth.json.lock，防并发停服交还误删新 RT）
    let Some(_lock) = acquire_file_lock(auth_path, AUTH_LOCK_TIMEOUT) else {
        return DaemonAttachResult::Transient("等待认证文件锁超时，稍后重试".to_string());
    };
    let staging_path = auth_path.with_file_name("auth.json.handoff");
    if staging_path.exists() {
        return DaemonAttachResult::Transient("后台服务正在交还登录态，请稍候".to_string());
    }
    if auth_path.exists() {
        // 持锁后复查守护仍处于 BoundSelf，彻底杜绝 teardown 期间 ensure_access_token 缓存命中后误删交还后的 auth.json
        match daemon_ipc::binding_status() {
            Ok(fresh) if fresh.state == BindingState::BoundSelf => {}
            Ok(fresh) if fresh.state == BindingState::BoundOtherUser => {
                return DaemonAttachResult::BoundOtherUser;
            }
            Ok(fresh) if fresh.state == BindingState::ReloginRequired => {
                return DaemonAttachResult::ReloginRequired(
                    fresh
                        .last_error
                        .unwrap_or_else(|| "登录状态已失效，请重新登录".to_string()),
                );
            }
            Ok(_) => {
                return DaemonAttachResult::Transient("守护绑定态已变化，稍后重试".to_string());
            }
            Err(DaemonAuthError::NotRunning) => return DaemonAttachResult::DaemonNotRunning,
            Err(err) => return DaemonAttachResult::Transient(err.to_string()),
        }
    }
    let marker_path = auth_path.with_file_name(DaemonManagedMarker::FILENAME);
    let marker_saved = if let Some(sid) = rc_win32core::session_probe::current_user_sid_string() {
        let marker = DaemonManagedMarker {
            owner_sid: sid,
            user_id: session.user_id.clone(),
            device_id: session.device_id.clone().unwrap_or_default(),
            auth_epoch: session.auth_epoch.max(hint_epoch),
        };
        DaemonManagedMarker::save_to(&marker_path, &marker).is_ok()
    } else {
        marker_path.exists()
    };
    if marker_saved && auth_path.exists() {
        if let Err(err) = std::fs::remove_file(auth_path) {
            diag_log!("清理已纳管旧 auth.json 失败：{err}");
        }
    }
    drop(_lock);

    let cert_changed = match daemon_ipc::get_public_device_cert() {
        Ok(pub_cert) => match sync_public_cert_to_user_disk(manager, server_path, &pub_cert) {
            Ok(changed) => changed,
            Err(err) => {
                diag_log!("同步守护公开证书到用户目录失败：{err}");
                false
            }
        },
        Err(err) => {
            diag_log!("拉取守护公开设备证书失败：{err}");
            false
        }
    };

    DaemonAttachResult::Managed {
        session,
        cert_changed,
    }
}

/// 在 `auth.json.lock` 下将完整旧用户会话自动纳管至 `rc-daemon`（`MigrateIfUnbound`）。
fn try_auto_migrate_to_daemon(
    server_path: &Path,
    auth_path: &Path,
    certs_dir: &Path,
    prefs_path: &Path,
    state_path: &Path,
    manager: &AuthSessionManager,
) -> DaemonAttachResult {
    let Some(_lock) = acquire_file_lock(auth_path, AUTH_LOCK_TIMEOUT) else {
        return DaemonAttachResult::Transient("等待认证文件锁超时，稍后重试".to_string());
    };

    // 若磁盘上根本没有本地 auth.json，说明尚未登录
    let Some(stored) = auth_client::load_auth_session(auth_path) else {
        return DaemonAttachResult::DaemonUnboundNotLoggedIn;
    };
    if stored.must_change_password {
        return DaemonAttachResult::DaemonUnboundNotLoggedIn;
    }

    let cfg = server_config::load_from_path(server_path);
    if !cfg.is_configured() {
        return DaemonAttachResult::DaemonUnboundNotLoggedIn;
    }
    let Some(device_id) = cfg
        .cached_device_id
        .as_deref()
        .and_then(parse_device_id_input)
    else {
        return DaemonAttachResult::DaemonUnboundNotLoggedIn;
    };

    let Some(certs) = read_local_cert_bundle(certs_dir, &device_id) else {
        return DaemonAttachResult::DaemonUnboundNotLoggedIn;
    };
    let server_json = match std::fs::read_to_string(server_path) {
        Ok(s) if !s.trim().is_empty() => s,
        _ => return DaemonAttachResult::DaemonUnboundNotLoggedIn,
    };
    let prefs = app_prefs::load_from_path(prefs_path);
    let service_prefs =
        ServicePrefs::from_app_prefs(&prefs, ServicePrefs::resolve_system_proxy_snapshot());
    let host_enabled = AgentState::load_from(state_path).host_enabled;

    let bundle = EnrollBundle {
        mode: EnrollMode::MigrateIfUnbound,
        server_json,
        auth_session: stored,
        certs,
        prefs: service_prefs,
        host_enabled,
    };

    let sanitized = match daemon_ipc::enroll_service_auth(&bundle) {
        Ok(s) => s,
        Err(DaemonAuthError::NotRunning) => return DaemonAttachResult::DaemonNotRunning,
        Err(DaemonAuthError::HandoffInProgress | DaemonAuthError::Stopping) => {
            return DaemonAttachResult::Transient("后台服务正在交接登录态，请稍候".to_string());
        }
        Err(DaemonAuthError::Network(msg)) => return DaemonAttachResult::Transient(msg),
        Err(DaemonAuthError::ReloginRequired(msg)) => {
            return DaemonAttachResult::ReloginRequired(msg);
        }
        Err(DaemonAuthError::Denied(_)) => return DaemonAttachResult::BoundOtherUser,
        Err(DaemonAuthError::Other(msg)) => {
            diag_log!("自动纳管本地登录态至守护服务失败（保持本地原样待重试）：{msg}");
            return DaemonAttachResult::Transient(msg);
        }
    };

    // 关键原子顺序：先落盘 daemon-managed.json，确认成功后再删本地 auth.json
    let marker_path = auth_path.with_file_name(DaemonManagedMarker::FILENAME);
    if let Some(sid) = rc_win32core::session_probe::current_user_sid_string() {
        let marker = DaemonManagedMarker {
            owner_sid: sid,
            user_id: sanitized.user_id.clone(),
            device_id: sanitized
                .device_id
                .clone()
                .unwrap_or_else(|| device_id.clone()),
            auth_epoch: sanitized.auth_epoch,
        };
        if let Err(err) = DaemonManagedMarker::save_to(&marker_path, &marker) {
            diag_log!("写入 daemon-managed.json 失败（保留 auth.json 以便重入）：{err}");
        } else if let Err(err) = std::fs::remove_file(auth_path) {
            diag_log!("纳管后删除本地 auth.json 失败：{err}");
        }
    }
    drop(_lock);

    let cert_changed = match daemon_ipc::get_public_device_cert() {
        Ok(pub_cert) => {
            sync_public_cert_to_user_disk(manager, server_path, &pub_cert).unwrap_or(false)
        }
        Err(_) => false,
    };

    diag_log!(
        "已自动将用户登录态纳管至守护服务（epoch={}）",
        sanitized.auth_epoch
    );
    DaemonAttachResult::Managed {
        session: sanitized,
        cert_changed,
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

/// 异步合并同步用户态 `host_enabled` 与 7 字段白名单偏好至 `rc-daemon`（零 `Engine` 锁阻塞、单工人防风暴）。
///
/// 并发不变量：
/// - 仅在标准用户配置目录生效（隔离自定义 `RC_CONFIG_DIR` 诊断模式）；
/// - 使用静态 `(running, dirty)` 合并高频切换：同一时刻最多 1 个后台线程运行，每轮从磁盘重读最新
///   `agent.json` 与 `prefs.json`，确保快速连点后最终态与守护端 `binding.json` 严格一致。
pub(crate) fn sync_host_enabled_to_daemon_async(prefs_path: PathBuf, state_path: PathBuf) {
    if rc_client_core::config_paths::config_dir() != rc_client_core::config_paths::user_config_dir()
    {
        return;
    }
    type PrefsSyncState = std::sync::Mutex<(bool, Option<(PathBuf, PathBuf)>)>;
    static SYNC_STATE: std::sync::OnceLock<PrefsSyncState> = std::sync::OnceLock::new();
    let state = SYNC_STATE.get_or_init(|| std::sync::Mutex::new((false, None)));
    let should_spawn = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        guard.1 = Some((prefs_path, state_path));
        if guard.0 {
            false
        } else {
            guard.0 = true;
            true
        }
    };
    if !should_spawn {
        return;
    }
    struct RunningGuard(&'static PrefsSyncState);
    impl Drop for RunningGuard {
        fn drop(&mut self) {
            self.0.lock().unwrap_or_else(|e| e.into_inner()).0 = false;
        }
    }
    if std::thread::Builder::new()
        .name("rc-host-sync-prefs".to_string())
        .spawn(move || {
            let running_guard = RunningGuard(state);
            loop {
                let next = {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    match guard.1.take() {
                        Some(paths) => paths,
                        None => {
                            guard.0 = false;
                            std::mem::forget(running_guard);
                            return;
                        }
                    }
                };
                let Ok(st) = daemon_ipc::binding_status() else {
                    continue;
                };
                if st.state != BindingState::BoundSelf {
                    continue;
                }
                let latest_host_enabled = AgentState::load_from(&next.1).host_enabled;
                let prefs = app_prefs::load_from_path(&next.0);
                let service_prefs = ServicePrefs::from_app_prefs(
                    &prefs,
                    ServicePrefs::resolve_system_proxy_snapshot(),
                );
                if let Err(err) =
                    daemon_ipc::sync_service_prefs(&service_prefs, latest_host_enabled)
                {
                    diag_log!("同步允许被控开关至守护服务失败：{err}");
                }
            }
        })
        .is_err()
    {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        guard.0 = false;
    }
}
