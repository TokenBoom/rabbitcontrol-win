//! 后台被控引擎：常驻代理（用户态）与登录前受限代理（`--prelogin`）的统一状态机。
//!
//! 并发与安全不变量：
//! - 用户态代理永久独占信令与被控（彻底移除 `GuiOnline`/`Suspended` 自动让位），打开/关闭/重启 `rc-ui` 0 断线 0 重连；
//! - 全部激活前认证/纳管/刷新均在 [`run_activation_preflight`] 中**无锁执行**，应用结果时按单调 `activation_gen` 校验，
//!   杜绝持 `Engine` 锁阻塞 `Ping`/`Snapshot` 与乱序覆盖；
//! - `IdleKind` 区分未登录 / 瞬态网络（`2s→4s→8s→15s→30s` + 联网立即唤醒）/ 认证终态受阻，消除开机断网 5 分钟盲等；
//! - 被控服务启动失败与运行中停止均走 `1s→2s→5s→15s` 自动重试梯队；证书续签自动热刷 `host.refresh_mtls`；
//! - 登录前模式绝不碰 `auth.json`、不启本地 `AuthMaintainer`、跳过 `set_wol_enabled` 与 `trigger_default_hardware_caps_probe`。

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rc_appcore::agent_ipc::{AgentSnapshot, PendingApproval, SignalEventsDrain};
use rc_appcore::agent_state::AgentState;
use rc_appcore::client_lock::LockStore;
use rc_appcore::host::{
    bridge_relay_incoming, parse_host_password_mode, HostOptions, HostPasswordMode, HostRuntime,
};
use rc_appcore::p2p_port_lease::P2pPortLeases;
use rc_appcore::signal_runtime::SignalRuntime;
use rc_client_core::app_prefs::{self, AppPrefs};
use rc_client_core::auth_client::{self, AuthMaintainerHandle, AuthSessionManager};
use rc_client_core::cert_manager::CertManager;
use rc_client_core::host_bridge::{HostApprovalPrompt, HostUpdate};
use rc_client_core::platform::{PowerActionCapability, PowerActionKind};
use rc_client_core::power_coordinator::{
    CoordinatorEffect, HostPowerCoordinator, HostPowerPhase, HostPowerPolicyContext,
    IncomingPowerRequest,
};
use rc_client_core::server_config::{self, ServerConnectionState};
use rc_client_core::signal_client::SignalClientHandle;
use rc_session::proto::ByeReason;

use crate::daemon_cert_watcher::{
    CertSyncTarget, DaemonCertSyncer, DaemonCertWatcher, WatcherContext,
};
use crate::diag_log;
use crate::engine_events::{
    auth_disk_stamps, file_stamp, sanitize_transfer_dir, sync_host_enabled_to_daemon_async,
    ActivationResult, AuthDiskStamps, LockStoreCache, SignalEventRing,
};
pub use crate::engine_events::{
    run_activation_preflight, ActivationInputs, ActivationOutcome, EngineMode,
};

/// 便携独立模式下本地维护登录令牌 / 设备证书的轮询间隔。
const MAINTAINER_INTERVAL: Duration = Duration::from_secs(30);
/// 未登录状态下检查磁盘/守护状态变化的间隔。
const AUTH_RECHECK_INTERVAL: Duration = Duration::from_secs(5);
/// 认证终态受阻后的兜底重试间隔（通常靠磁盘/代次变化或 `ReloadAuthAndCerts` 立即唤醒）。
const BLOCKED_RETRY: Duration = Duration::from_secs(5 * 60);
/// 未登录且使用守护模式时的慢速兜底探测周期（磁盘 `auth.json`/`daemon-managed.json` 变化 5s 内即唤醒，此为跨进程无标记兜底）。
const DAEMON_IDLE_FALLBACK_PROBE: Duration = Duration::from_secs(60);
/// `client-lock.json` 热路径 stat 缓存最小间隔（避免 20Hz 节拍下重复刷磁盘与 JSON 解析）。
const LOCK_CACHE_STAT_INTERVAL: Duration = Duration::from_millis(500);
/// 瞬态网络/交接失败的快速重试退避阶梯（秒）。
const TRANSIENT_BACKOFF_SECS: [u64; 5] = [2, 4, 8, 15, 30];
/// 被控服务启动失败/意外停止的重试阶梯（秒）。
const HOST_RETRY_LADDER_SECS: [u64; 4] = [1, 2, 5, 15];

/// 引擎推给界面层的事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineEvent {
    /// 状态变化（托盘提示需要刷新）。
    StateChanged,
    /// 有连接请求等待审批；`deadline` 之后 core 自动拒绝。
    ApprovalRequested {
        /// 审批代次。
        generation: u64,
        /// 请求方地址。
        remote_addr: String,
        /// 请求方是否已通过密码验证。
        password_verified: bool,
        /// 控制端请求分辨率（如有）。
        requested_res: Option<String>,
        /// 控制端请求帧率（如有）。
        requested_fps: Option<u32>,
        /// 自动拒绝时刻。
        deadline: Instant,
    },
    /// 审批请求已了结（放行、拒绝、取消或超时）。
    ApprovalResolved,
    /// 远端会话开始。
    SessionStarted {
        /// 对端描述。
        peer: String,
    },
    /// 远端会话结束。
    SessionEnded,
    /// 活跃桌面收到远程重启/关机指令，需要弹出本地置顶倒计时确认窗。
    PowerConfirmRequested {
        /// 请求唯一 ID。
        request_id: String,
        /// 发起方可读名称。
        requester_label: String,
        /// 电源动作类型（重启或关机）。
        action: PowerActionKind,
        /// 初始倒计时秒数。
        countdown_secs: u16,
    },
    /// 更新本地电源倒计时确认窗剩余秒数。
    PowerConfirmCountdown {
        /// 请求唯一 ID。
        request_id: String,
        /// 剩余秒数。
        remaining_secs: u16,
    },
    /// 关闭本地电源倒计时确认窗。
    PowerConfirmDismissed {
        /// 请求唯一 ID。
        request_id: String,
    },
}

/// 托盘展示状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayView {
    /// 未登录 RabbitControl 账号。
    NotLoggedIn,
    /// 已登录，但「允许被控」关闭。
    Idle,
    /// 在线，可被控。
    Online,
    /// 有连接请求等待审批。
    PendingApproval,
    /// 被控会话进行中。
    InSession,
    /// 登录态已失效，等待用户重新登录。
    Blocked,
}

impl TrayView {
    /// 托盘提示文本。
    pub fn tooltip(self) -> &'static str {
        match self {
            TrayView::NotLoggedIn => "RabbitControl · 未登录",
            TrayView::Idle => "RabbitControl · 被控已关闭",
            TrayView::Online => "RabbitControl · 在线，可被控",
            TrayView::PendingApproval => "RabbitControl · 有连接待审批",
            TrayView::InSession => "RabbitControl · 被控中",
            TrayView::Blocked => "RabbitControl · 登录已失效",
        }
    }
}

/// `tick()` 返回值：告知外层循环事件列表及是否需要无锁执行激活预检。
#[derive(Debug, Default)]
pub struct TickOutput {
    /// 本拍产生的界面事件。
    pub events: Vec<EngineEvent>,
    /// 为 `true` 时，调用方应先释放 `Engine` 锁，调用 [`run_activation_preflight`] 后再应用结果。
    pub needs_activate: bool,
    /// 为 `true` 时表示 `SignalRuntime::poll()` 本拍遇锁占用跳过，外层应短拍（20ms）补读一次。
    pub retry_soon: bool,
}

const LAN_CODES_SYNC_INTERVAL: Duration = Duration::from_secs(2);
type EngineEventWaker = Arc<dyn Fn() + Send + Sync>;

fn fire_waker_slot(slot: &Mutex<Option<EngineEventWaker>>) {
    let cb = slot.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(cb) = cb {
        cb();
    }
}

/// 信令被服务端踢掉后的处置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KickAction {
    /// 登录态被终止或被同设备顶号：停手并上报踢线序号，避免互踢风暴。
    Block,
    /// 服务端重启等瞬态原因：core 会自行重连。
    Transient,
}

fn classify_kick(reason: &str) -> KickAction {
    match reason.trim().to_ascii_lowercase().as_str() {
        "replaced_by_new_connection"
        | "user_logout"
        | "password_changed"
        | "account_updated"
        | "token_revoked"
        | "account_disabled"
        | "account_deleted"
        | "user_deleted"
        | "device_unbound"
        | "cert_revoked"
        | "disabled_by_admin" => KickAction::Block,
        _ => KickAction::Transient,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum IdleKind {
    NotLoggedIn {
        daemon_probe_at: Instant,
    },
    TransientNetwork {
        reason: String,
        backoff_step: usize,
        next_retry: Instant,
    },
    AuthBlocked {
        reason: String,
        since: Instant,
    },
}

enum RunState {
    Idle {
        kind: IdleKind,
        auth_stamps: AuthDiskStamps,
        last_check: Instant,
    },
    Active,
}

/// 将 `keep_awake_mode` 枚举值转换为持续时长，`never` 或未知值返回 `None`。
fn keep_awake_duration(mode: &str) -> Option<Duration> {
    match mode {
        "10m" => Some(Duration::from_secs(10 * 60)),
        "30m" => Some(Duration::from_secs(30 * 60)),
        "1h" => Some(Duration::from_secs(60 * 60)),
        _ => None,
    }
}

type PowerExecOutcomeQueue = Arc<Mutex<VecDeque<(String, Result<(), String>)>>>;

/// 后台被控引擎（支持用户态常驻代理与登录前受限代理）。
pub struct Engine {
    mode: EngineMode,
    use_daemon_auth: bool,
    state_path: PathBuf,
    prefs_path: PathBuf,
    server_path: PathBuf,
    lock_store_path: PathBuf,
    lock_cache: Mutex<LockStoreCache>,
    certs_dir: PathBuf,
    manager: Arc<AuthSessionManager>,
    relogin: Arc<Mutex<Option<String>>>,
    cert_renewed: Arc<AtomicBool>,
    daemon_epoch: Arc<AtomicU64>,
    last_synced_cert_serial: Arc<Mutex<Option<String>>>,
    daemon_cert_syncer: Arc<DaemonCertSyncer>,
    daemon_cert_watcher: Option<DaemonCertWatcher>,
    maintainer: Option<AuthMaintainerHandle>,
    runtime: SignalRuntime,
    host: HostRuntime,
    prefs: AppPrefs,
    host_enabled: bool,
    state: RunState,
    not_logged_in_announced: bool,
    activation_gen: Arc<AtomicU64>,
    signal_gen: u64,
    signal_revision: u64,
    signal_status_seen: bool,
    signal_online: bool,
    signal_state: String,
    signal_error: Option<String>,
    signal_ui_error: Option<rc_client_core::ui_error::UiError>,
    device_id: Option<String>,
    temp_code: Option<String>,
    connected_peer: Option<String>,
    pending_approval: Option<HostApprovalPrompt>,
    last_error: Option<String>,
    kick_seq: u64,
    kicked_reason: Option<String>,
    auth_relogin_seq: u64,
    auth_relogin_reason: Option<String>,
    host_restart_at: Option<Instant>,
    host_retry_step: usize,
    host_start_cancel: Arc<AtomicBool>,
    keep_awake_guard: Option<rc_win32core::PowerRequest>,
    keep_awake_until: Option<Instant>,
    event_ring: SignalEventRing,
    p2p_port_leases: P2pPortLeases,
    net_changed: Arc<AtomicBool>,
    net_debounce: rc_appcore::net_debounce::NetworkDebounce,
    net_monitor: Option<rc_win32core::net_monitor::NetworkChangeMonitor>,
    event_waker: Arc<Mutex<Option<EngineEventWaker>>>,
    last_lan_codes_sync: Option<Instant>,
    hw_caps_probe_triggered: bool,
    power_coordinator: HostPowerCoordinator,
    power_exec_outcomes: PowerExecOutcomeQueue,
}

impl Engine {
    /// 用默认路径创建用户态常驻代理引擎。
    pub fn new() -> Result<Self, String> {
        let mut engine = Self::with_options(
            EngineMode::User,
            true,
            &server_config::default_config_path(),
            &auth_client::default_auth_path(),
            None,
            &app_prefs::default_prefs_path(),
            &AgentState::path(),
            &LockStore::path(),
        )?;
        engine.spawn_net_monitor();
        Ok(engine)
    }

    /// 创建登录前受限代理引擎（`RC_CONFIG_DIR` 已由 `prelogin` 入口校验为 `service-config`）。
    pub fn new_prelogin(service_config_dir: &Path) -> Result<Self, String> {
        let downloads_dir = service_config_dir.join("downloads");
        let _ = std::fs::create_dir_all(&downloads_dir);
        let mut engine = Self::with_options(
            EngineMode::PreLogin { downloads_dir },
            true,
            &service_config_dir.join("server.json"),
            // 仅作占位路径：PreLogin 模式下绝不读写任何 auth.json
            &service_config_dir.join(".unused-prelogin-auth.json"),
            Some(&service_config_dir.join("certs")),
            &service_config_dir.join("prefs.json"),
            &service_config_dir.join("agent.json"),
            &service_config_dir.join(".unused-prelogin-lock.json"),
        )?;
        engine.spawn_net_monitor();
        Ok(engine)
    }

    /// 用指定路径创建离线可单测引擎（关闭守护进程探测与系统网络监听，不碰真实配置）。
    pub fn with_paths(
        server_path: &Path,
        auth_path: &Path,
        certs_dir: Option<&Path>,
        prefs_path: &Path,
        state_path: &Path,
    ) -> Result<Self, String> {
        let lock_path = prefs_path.with_file_name("client-lock.json");
        Self::with_options(
            EngineMode::User,
            false,
            server_path,
            auth_path,
            certs_dir,
            prefs_path,
            state_path,
            &lock_path,
        )
    }

    /// 指定模式与路径构造引擎（供生产入口与单测共用）。
    #[allow(clippy::too_many_arguments)]
    pub fn with_options(
        mode: EngineMode,
        use_daemon_auth: bool,
        server_path: &Path,
        auth_path: &Path,
        certs_dir: Option<&Path>,
        prefs_path: &Path,
        state_path: &Path,
        lock_store_path: &Path,
    ) -> Result<Self, String> {
        let cert = match certs_dir {
            Some(dir) => CertManager::load_or_init(dir.to_path_buf())
                .map_err(|e| format!("证书初始化失败：{e}"))?,
            None => CertManager::default_dir().map_err(|e| format!("证书初始化失败：{e}"))?,
        };
        let resolved_certs_dir = cert.certs_dir().to_path_buf();
        let initial_serial = cert.load_device_cert().map(|(_, m)| m.serial_hex);
        let cfg = server_config::load_from_path(server_path);
        let manager = Arc::new(AuthSessionManager::new(
            cfg,
            auth_path.to_path_buf(),
            Arc::new(cert),
        ));
        let prefs = app_prefs::load_from_path(prefs_path);
        rc_client_core::proxy::set_global_proxy_config(prefs.proxy.clone());
        rc_client_core::debug_log::set_debug_log_enabled(prefs.debug_log_enabled);
        let now = Instant::now();
        Ok(Self {
            mode,
            use_daemon_auth,
            state_path: state_path.to_path_buf(),
            prefs_path: prefs_path.to_path_buf(),
            server_path: server_path.to_path_buf(),
            lock_store_path: lock_store_path.to_path_buf(),
            lock_cache: Mutex::new(LockStoreCache::default()),
            certs_dir: resolved_certs_dir,
            manager: Arc::clone(&manager),
            relogin: Arc::new(Mutex::new(None)),
            cert_renewed: Arc::new(AtomicBool::new(false)),
            daemon_epoch: Arc::new(AtomicU64::new(0)),
            last_synced_cert_serial: Arc::new(Mutex::new(initial_serial)),
            daemon_cert_syncer: Arc::new(DaemonCertSyncer::new()),
            daemon_cert_watcher: None,
            maintainer: None,
            runtime: SignalRuntime::new(manager),
            host: HostRuntime::new(),
            prefs,
            host_enabled: AgentState::load_from(state_path).host_enabled,
            state: RunState::Idle {
                kind: IdleKind::NotLoggedIn {
                    daemon_probe_at: now,
                },
                auth_stamps: (None, None),
                last_check: now,
            },
            not_logged_in_announced: false,
            activation_gen: Arc::new(AtomicU64::new(1)),
            signal_gen: 0,
            signal_revision: 0,
            signal_status_seen: false,
            signal_online: false,
            signal_state: "disabled".to_string(),
            signal_error: None,
            signal_ui_error: None,
            device_id: None,
            temp_code: None,
            connected_peer: None,
            pending_approval: None,
            last_error: None,
            kick_seq: 0,
            kicked_reason: None,
            auth_relogin_seq: 0,
            auth_relogin_reason: None,
            host_restart_at: None,
            host_retry_step: 0,
            host_start_cancel: Arc::new(AtomicBool::new(false)),
            keep_awake_guard: None,
            keep_awake_until: None,
            event_ring: SignalEventRing::default(),
            p2p_port_leases: P2pPortLeases::default(),
            net_changed: Arc::new(AtomicBool::new(false)),
            net_debounce: rc_appcore::net_debounce::NetworkDebounce::new(),
            net_monitor: None,
            event_waker: Arc::new(Mutex::new(None)),
            last_lan_codes_sync: None,
            hw_caps_probe_triggered: false,
            power_coordinator: HostPowerCoordinator::new(),
            power_exec_outcomes: Arc::new(Mutex::new(VecDeque::new())),
        })
    }

    /// 挂载或清除主循环事件驱动唤醒器，透传给 `SignalRuntime`/`HostRuntime` 并补偿唤醒已置位标志。
    pub fn set_event_waker(&mut self, waker: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.event_waker.lock().unwrap_or_else(|e| e.into_inner()) = waker.clone();
        self.runtime.set_event_waker(waker.clone());
        self.host.set_event_waker(waker.clone());
        if let Some(cb) = waker {
            let pending = self.net_changed.load(Ordering::Acquire)
                || self.cert_renewed.load(Ordering::Acquire)
                || self
                    .relogin
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some();
            if pending {
                cb();
            }
        }
    }

    fn spawn_net_monitor(&mut self) {
        let flag = Arc::clone(&self.net_changed);
        let waker = Arc::clone(&self.event_waker);
        self.net_monitor = rc_win32core::net_monitor::NetworkChangeMonitor::spawn(move || {
            flag.store(true, Ordering::Release);
            fire_waker_slot(&waker);
        })
        .ok();
    }

    /// 是否处于登录前受限模式。
    pub fn is_prelogin(&self) -> bool {
        matches!(self.mode, EngineMode::PreLogin { .. })
    }

    /// 「允许被控」开关当前值。
    pub fn host_enabled(&self) -> bool {
        self.host_enabled
    }

    /// 被控服务是否已处于监听就绪态。
    pub fn host_listening(&self) -> bool {
        self.host.handle.is_some()
    }

    /// 是否正持有信令与被控（即处于 `Active`）。
    pub fn is_active(&self) -> bool {
        matches!(self.state, RunState::Active)
    }

    /// 克隆当前信令客户端句柄（供管道工作线程在**释放引擎锁后**无锁执行联网转发）。
    pub fn signal_client(&self) -> Option<Arc<SignalClientHandle>> {
        self.runtime.signal_client()
    }

    /// 获取可取消被控端启动的原子中断标志（停机/会话结束前可在不持引擎锁的情况下置位）。
    pub fn host_start_cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.host_start_cancel)
    }

    /// 绑定外部停机原子标志用于中断被控端初始端口绑定重试（如登录前模式 `stop_flag`）。
    pub fn set_host_start_cancel_flag(&mut self, flag: Arc<AtomicBool>) {
        self.host_start_cancel = flag;
    }

    /// 按 9 位设备码查询局域网直连候选地址（不绑第二个 UDP 端口）。
    pub fn lookup_lan_addrs(&self, device_id: &str) -> Vec<SocketAddr> {
        self.runtime.lookup_lan_addrs(device_id)
    }

    /// 按游标拉取增量信令事件（设备在线增量、被控名单增量与当前局域网发现码）。
    pub fn drain_signal_events(&self, since_seq: u64) -> SignalEventsDrain {
        self.event_ring.drain_since(since_seq)
    }

    /// 计算当前账号的有效客户端安全锁定态（20Hz 节拍热路径复用 500ms stat 缓存，零重复磁盘 JSON 解析）。
    pub fn effective_client_locked(&self) -> bool {
        self.effective_client_locked_inner(false)
    }

    /// 强制即时核对 `client-lock.json` 元数据并计算有效安全锁定态（用于退出/开关/审批安全门禁）。
    pub fn effective_client_locked_fresh(&self) -> bool {
        self.effective_client_locked_inner(true)
    }

    fn effective_client_locked_inner(&self, force_stat: bool) -> bool {
        if self.is_prelogin()
            || matches!(
                self.state,
                RunState::Idle {
                    kind: IdleKind::NotLoggedIn { .. },
                    ..
                }
            )
        {
            return false;
        }
        let Some(user_id) = self.manager.current_session().map(|s| s.user_id) else {
            return false;
        };
        let mut cache = self.lock_cache.lock().unwrap_or_else(|e| e.into_inner());
        let should_stat = force_stat
            || cache
                .last_stat_at
                .is_none_or(|t| t.elapsed() >= LOCK_CACHE_STAT_INTERVAL);
        if should_stat {
            cache.last_stat_at = Some(Instant::now());
            let stamp = file_stamp(&self.lock_store_path);
            if stamp != cache.file_stamp {
                cache.file_stamp = stamp;
                cache.store = if stamp.is_some() {
                    LockStore::load_from(&self.lock_store_path)
                } else {
                    LockStore::default()
                };
            }
        }
        let acct = cache.store.account(&user_id);
        acct.verifier.is_some()
            && (acct.locked || (acct.auto_lock_on_assist && self.host.session_active))
    }

    /// 采集当前无锁激活预检所需的只读输入（持锁时间 `< 1ms`）。
    pub fn preflight_inputs(&self) -> ActivationInputs {
        ActivationInputs {
            generation: self.activation_gen.load(Ordering::Acquire),
            mode: self.mode.clone(),
            use_daemon_auth: self.use_daemon_auth,
            server_path: self.server_path.clone(),
            auth_path: self.manager.auth_path().to_path_buf(),
            certs_dir: self.certs_dir.clone(),
            prefs_path: self.prefs_path.clone(),
            state_path: self.state_path.clone(),
            manager: Arc::clone(&self.manager),
        }
    }

    /// 同步激活便捷方法（单测直接调用；生产循环应先锁外跑 [`run_activation_preflight`] 再调 [`Self::apply_activation_outcome`]）。
    pub fn activate(&mut self) -> Vec<EngineEvent> {
        let inputs = self.preflight_inputs();
        let outcome = run_activation_preflight(inputs);
        self.apply_activation_outcome(outcome)
    }

    /// 将无锁激活预检结果落地到引擎状态机（单调代次校验防乱序覆盖，现读 `prefs`/`agent.json` 防 TOCTOU 覆盖）。
    pub fn apply_activation_outcome(&mut self, outcome: ActivationOutcome) -> Vec<EngineEvent> {
        let cur_gen = self.activation_gen.load(Ordering::Acquire);
        if outcome.generation != cur_gen {
            return Vec::new();
        }
        // 已处于 NotLoggedIn 且新预检仍为 NotLoggedIn：仅更新时间戳，零重复停服/日志/托盘刷新
        if matches!(outcome.result, ActivationResult::NotLoggedIn)
            && matches!(
                self.state,
                RunState::Idle {
                    kind: IdleKind::NotLoggedIn { .. },
                    ..
                }
            )
            && self.not_logged_in_announced
        {
            let now = Instant::now();
            let stamps = auth_disk_stamps(&self.manager.auth_path());
            self.state = RunState::Idle {
                kind: IdleKind::NotLoggedIn {
                    daemon_probe_at: now,
                },
                auth_stamps: stamps,
                last_check: now,
            };
            return Vec::new();
        }

        // 递增代次使之前可能仍在排队的旧回调失效，并清空陈旧 relogin/cert 标志
        let next_gen = self.activation_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let dismissed_power_id = self.stop_services();
        let with_dismissed = |mut events: Vec<EngineEvent>| -> Vec<EngineEvent> {
            if let Some(request_id) = dismissed_power_id.clone() {
                events.push(EngineEvent::PowerConfirmDismissed { request_id });
            }
            events
        };
        *self.relogin.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.cert_renewed.store(false, Ordering::Release);
        self.last_error = None;
        self.host_restart_at = None;
        self.host_retry_step = 0;

        // 现读磁盘最新 prefs 与 host_enabled，杜绝预检期间并发 SetHostEnabled/ReloadPrefs 被旧副本覆盖
        self.prefs = app_prefs::load_from_path(&self.prefs_path);
        rc_client_core::proxy::set_global_proxy_config(self.prefs.proxy.clone());
        rc_client_core::debug_log::set_debug_log_enabled(self.prefs.debug_log_enabled);
        self.host_enabled = AgentState::load_from(&self.state_path).host_enabled;

        match outcome.result {
            ActivationResult::NotLoggedIn => return with_dismissed(self.go_idle_not_logged_in()),
            ActivationResult::Transient(reason) => {
                return with_dismissed(self.go_idle_transient(reason))
            }
            ActivationResult::AuthBlocked(reason) => {
                return with_dismissed(self.go_idle_auth_blocked(reason, true))
            }
            ActivationResult::DaemonManaged { session } => {
                self.daemon_epoch
                    .store(session.auth_epoch, Ordering::Release);
                *self
                    .last_synced_cert_serial
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = session.cert_serial_hex.clone();
                self.manager
                    .apply_external_session(session.into_memory_stored_session());
                self.install_daemon_token_hooks(next_gen);
                if !self.is_prelogin() {
                    self.spawn_daemon_cert_watcher(next_gen);
                }
            }
            ActivationResult::PortableLocal => {
                self.daemon_epoch.store(0, Ordering::Release);
                self.runtime.set_token_hooks(None);
                self.spawn_local_maintainer(next_gen);
            }
        }

        let effective_signal_assist = self.effective_allow_remote_assist();
        let effective_wol = !self.is_prelogin() && self.prefs.allow_wol;
        if let Err(err) = self.runtime.sync_with_full_options(
            effective_signal_assist,
            self.host_enabled,
            self.prefs.upnp_enabled,
            effective_wol,
        ) {
            return with_dismissed(self.go_idle_transient(format!("信令启动失败：{err}")));
        }
        let _ = self
            .runtime
            .set_power_control_capable(self.compute_power_control_capable());

        self.host.set_signal_client(self.runtime.signal_client());
        self.runtime
            .set_lan_local_device_id(self.manager.server_config().cached_device_id);
        self.state = RunState::Active;
        self.not_logged_in_announced = false;
        self.signal_gen = self.runtime.generation();
        self.signal_revision = 0;
        self.signal_status_seen = false;
        self.signal_state = "connecting".to_string();
        self.signal_error = None;
        self.signal_ui_error = None;

        if !self.is_prelogin() {
            let mode = self.prefs.keep_awake_mode.clone();
            self.apply_keep_awake_mode(&mode);
        }

        // 登录前受限模式绝不触发 `rc-cli probe-caps` 或进程内写盘探测
        if !self.is_prelogin() && !self.hw_caps_probe_triggered {
            self.hw_caps_probe_triggered = true;
            let _ = rc_client_core::codec_selector::trigger_default_hardware_caps_probe();
        }

        if self.host_enabled {
            if self.start_host() {
                diag_log!("已激活：信令已启动，被控服务已开启");
            } else {
                diag_log!("已激活：信令已启动，被控服务首次启动失败，已排入退避重试");
            }
        } else {
            self.sync_lan_advertising();
            diag_log!("已激活：信令已启动，被控服务关闭");
        }
        with_dismissed(vec![EngineEvent::StateChanged])
    }

    fn effective_allow_remote_assist(&self) -> bool {
        if self.is_prelogin() {
            let has_custom = matches!(
                parse_host_password_mode(self.prefs.custom_host_password.as_deref()),
                HostPasswordMode::Custom(_)
            );
            self.prefs.allow_remote_assist && has_custom
        } else {
            self.prefs.allow_remote_assist
        }
    }

    fn install_daemon_token_hooks(&self, expected_gen: u64) {
        let manager = Arc::clone(&self.manager);
        let relogin = Arc::clone(&self.relogin);
        let gen_relogin = Arc::clone(&self.activation_gen);
        let gen_meta = Arc::clone(&self.activation_gen);
        let epoch_atomic = Arc::clone(&self.daemon_epoch);
        let cert_flag = Arc::clone(&self.cert_renewed);
        let last_serial = Arc::clone(&self.last_synced_cert_serial);
        let is_prelogin = self.is_prelogin();
        let server_path = self.server_path.clone();
        let mgr_for_meta = Arc::clone(&self.manager);
        let syncer_for_meta = Arc::clone(&self.daemon_cert_syncer);
        let waker_relogin = Arc::clone(&self.event_waker);
        let waker_meta = Arc::clone(&self.event_waker);

        let hooks = SignalRuntime::build_daemon_token_hooks(
            manager,
            Arc::new(move |reason| {
                if gen_relogin.load(Ordering::Acquire) != expected_gen {
                    return;
                }
                *relogin.lock().unwrap_or_else(|e| e.into_inner()) = Some(reason);
                fire_waker_slot(&waker_relogin);
            }),
            Arc::new(move |serial_opt, epoch| {
                let target = CertSyncTarget {
                    manager: &mgr_for_meta,
                    server_path: &server_path,
                    activation_gen: &gen_meta,
                    expected_gen,
                    daemon_epoch: &epoch_atomic,
                    last_synced_cert_serial: &last_serial,
                    cert_renewed: &cert_flag,
                    event_waker: &waker_meta,
                };
                syncer_for_meta.handle_token_meta_update(is_prelogin, &target, serial_opt, epoch);
            }),
        );
        self.runtime.set_token_hooks(Some(hooks));
    }

    fn spawn_daemon_cert_watcher(&mut self, expected_gen: u64) {
        if let Some(old) = self.daemon_cert_watcher.take() {
            old.stop_nonblocking();
        }
        self.daemon_cert_watcher = Some(DaemonCertWatcher::spawn(WatcherContext {
            syncer: Arc::clone(&self.daemon_cert_syncer),
            manager: Arc::clone(&self.manager),
            server_path: self.server_path.clone(),
            activation_gen: Arc::clone(&self.activation_gen),
            expected_gen,
            daemon_epoch: Arc::clone(&self.daemon_epoch),
            last_synced_cert_serial: Arc::clone(&self.last_synced_cert_serial),
            cert_renewed: Arc::clone(&self.cert_renewed),
            relogin: Arc::clone(&self.relogin),
            event_waker: Arc::clone(&self.event_waker),
        }));
    }

    /// 非阻塞触发一次守护证书同步核对与 mTLS 热刷（仅用户态活跃守护纳管模式下生效，`< 1ms` 返回）。
    pub fn trigger_daemon_cert_sync(&self) -> bool {
        let active = self.mode == EngineMode::User
            && matches!(self.state, RunState::Active)
            && self.daemon_epoch.load(Ordering::Acquire) != 0;
        active
            && self.daemon_cert_watcher.as_ref().is_some_and(|w| {
                w.trigger_now();
                true
            })
    }

    fn spawn_local_maintainer(&mut self, expected_gen: u64) {
        if self.maintainer.is_some() {
            return;
        }
        let manager = Arc::clone(&self.manager);
        let relogin = Arc::clone(&self.relogin);
        let cert_flag = Arc::clone(&self.cert_renewed);
        let gen_cert = Arc::clone(&self.activation_gen);
        let gen_relogin = Arc::clone(&self.activation_gen);
        let waker_cert = Arc::clone(&self.event_waker);
        let waker_relogin = Arc::clone(&self.event_waker);
        self.maintainer = Some(self.manager.spawn_background_maintainer_with_callbacks(
            MAINTAINER_INTERVAL,
            move || manager.server_config().cached_device_id,
            move || {
                if gen_cert.load(Ordering::Acquire) == expected_gen {
                    cert_flag.store(true, Ordering::Release);
                    fire_waker_slot(&waker_cert);
                }
            },
            move |reason| {
                if gen_relogin.load(Ordering::Acquire) == expected_gen {
                    *relogin.lock().unwrap_or_else(|e| e.into_inner()) = Some(reason);
                    fire_waker_slot(&waker_relogin);
                }
            },
        ));
    }

    /// 周期驱动（500ms 兜底 + 异步事件立即唤醒）：绝不阻塞联网；若需重新激活，返回 `needs_activate = true` 交外层无锁预检。
    pub fn tick(&mut self) -> TickOutput {
        let mut out = TickOutput::default();
        if self.net_changed.swap(false, Ordering::AcqRel) {
            self.on_network_changed();
        }
        for (id, port) in self.p2p_port_leases.prune_expired() {
            diag_log!("跨进程 P2P UDP 端口租约已过期释放：lease_id={id}，端口 {port}");
        }

        let is_prelogin = self.is_prelogin();
        let use_daemon_auth = self.use_daemon_auth;
        let auth_path = self.manager.auth_path().to_path_buf();
        match &mut self.state {
            RunState::Idle {
                kind,
                auth_stamps,
                last_check,
            } => {
                let flagged = self
                    .relogin
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                if let Some(flag) = flagged {
                    out.events = self.go_idle_auth_blocked(flag, true);
                    return out;
                }
                let now = Instant::now();
                match kind {
                    IdleKind::TransientNetwork { next_retry, .. } => {
                        if now >= *next_retry {
                            out.needs_activate = true;
                        }
                    }
                    IdleKind::NotLoggedIn { daemon_probe_at } => {
                        if last_check.elapsed() >= AUTH_RECHECK_INTERVAL {
                            *last_check = now;
                            if is_prelogin {
                                out.needs_activate = true;
                            } else {
                                let cur_stamps = auth_disk_stamps(&auth_path);
                                let disk_changed = cur_stamps != *auth_stamps;
                                let fallback_due = use_daemon_auth
                                    && daemon_probe_at.elapsed() >= DAEMON_IDLE_FALLBACK_PROBE;
                                if disk_changed || fallback_due {
                                    *auth_stamps = cur_stamps;
                                    *daemon_probe_at = now;
                                    out.needs_activate = true;
                                }
                            }
                        }
                    }
                    IdleKind::AuthBlocked { since, .. } => {
                        if last_check.elapsed() >= AUTH_RECHECK_INTERVAL {
                            *last_check = now;
                            let cur_stamps = auth_disk_stamps(&auth_path);
                            if cur_stamps != *auth_stamps || since.elapsed() >= BLOCKED_RETRY {
                                *auth_stamps = cur_stamps;
                                out.needs_activate = true;
                            }
                        }
                    }
                }
            }
            RunState::Active => {
                out.retry_soon = self.tick_active(&mut out.events);
            }
        }
        out
    }

    fn on_network_changed(&mut self) {
        self.last_lan_codes_sync = None;
        let fingerprint = rc_appcore::net_debounce::capture_network_fingerprint();
        let has_connectivity = fingerprint.has_connectivity();
        let triggered = self
            .net_debounce
            .should_trigger_fingerprint(fingerprint, Instant::now());
        if !has_connectivity {
            self.runtime.clear_and_refresh_lan();
            return;
        }
        if !triggered {
            return;
        }
        diag_log!("系统网络变化：信令快重连与 LAN 刷新");
        self.runtime.clear_and_refresh_lan();
        if let Some(client) = self.runtime.signal_client() {
            client.trigger_reconnect("network_route_changed");
        }
        // 关键：开机断网处于 TransientNetwork 退避时，联网瞬间清零等待立即重连
        if let RunState::Idle {
            kind: IdleKind::TransientNetwork { next_retry, .. },
            ..
        } = &mut self.state
        {
            *next_retry = Instant::now();
        }
    }

    fn tick_active(&mut self, events: &mut Vec<EngineEvent>) -> bool {
        let flagged = self
            .relogin
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(reason) = flagged {
            events.append(&mut self.go_idle_auth_blocked(reason, true));
            return false;
        }
        if self.cert_renewed.swap(false, Ordering::AcqRel) {
            if let Err(err) = self.refresh_mtls_now() {
                diag_log!("设备证书续签后热刷 mTLS 失败：{err}");
            } else {
                diag_log!("设备证书已热刷至被控服务 mTLS");
            }
        }

        if !self.is_prelogin() {
            self.tick_keep_awake();
        }

        let rt = self.runtime.poll();
        let poll_busy = rt.busy;
        if let Some(reason) = rt.kicked_reason {
            self.handle_kick(reason, events);
            if !self.is_active() {
                return false;
            }
        }
        if let Some(status) = rt.status {
            let cur_gen = self.runtime.generation();
            if cur_gen != self.signal_gen {
                self.signal_gen = cur_gen;
                self.signal_revision = 0;
                self.signal_status_seen = false;
                self.signal_ui_error = None;
            }
            if !self.signal_status_seen || status.revision >= self.signal_revision {
                self.signal_status_seen = true;
                self.signal_revision = status.revision;
                let online = status.state == ServerConnectionState::Connected
                    && status.error_message.is_none()
                    && status.ui_error.is_none();
                self.signal_state = match status.state {
                    ServerConnectionState::Disabled => "disabled",
                    ServerConnectionState::Connecting => "connecting",
                    ServerConnectionState::Connected => "connected",
                    ServerConnectionState::Error => "error",
                }
                .to_string();
                self.signal_error = status.error_message.clone();
                self.signal_ui_error = status.ui_error.clone();
                if online && !self.signal_online {
                    // 必须在消费同批首帧事件前重置旧代际，避免误清本批 device/wol 增量。
                    self.event_ring.reset_for_new_signal_epoch();
                    self.last_lan_codes_sync = None;
                    if !self.is_prelogin() {
                        self.runtime.refresh_wol_address_async();
                    }
                }
                self.signal_online = online;
                if status.device_id.is_some() {
                    self.device_id = status.device_id;
                    self.runtime.set_lan_local_device_id(self.device_id.clone());
                }
                if status.state == ServerConnectionState::Error {
                    self.last_error = status.error_message;
                }
            }
        }

        for incoming in rt.host_incoming {
            bridge_relay_incoming(self.host.handle.as_ref(), incoming, &self.manager);
        }
        let local_norm = self
            .device_id
            .as_deref()
            .and_then(rc_client_core::server_config::parse_device_id_input);
        for dev_ev in rt.device_events {
            let ev_norm = rc_client_core::server_config::parse_device_id_input(&dev_ev.device_id);
            if local_norm.is_some() && local_norm == ev_norm {
                self.host
                    .set_allow_owner_control(dev_ev.allow_remote_control);
            }
            self.event_ring.push_device_event(
                dev_ev.device_id,
                dev_ev.online,
                Some(dev_ev.allow_remote_control),
            );
        }
        for (dev_id, ctrls) in rt.control_states {
            self.event_ring.push_control_state(dev_id, ctrls);
        }
        for wol_ev in rt.wol_events {
            self.event_ring
                .push_wol_event(wol_ev.device_id, wol_ev.wol_capable);
        }
        for pwr_ev in rt.power_events {
            self.event_ring
                .push_power_event(pwr_ev.device_id, pwr_ev.power_control_capable);
        }
        for st_ev in rt.power_statuses {
            self.event_ring.push_power_status_event(st_ev);
        }

        // 处理后台线程返回的本地电源执行结果
        let finished_outcomes: Vec<(String, Result<(), String>)> = {
            let mut q = self
                .power_exec_outcomes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            q.drain(..).collect()
        };
        for (req_id, res) in finished_outcomes {
            match res {
                Ok(()) => {
                    diag_log!("系统电源操作已提交至操作系统（request_id={req_id}）");
                    self.power_coordinator.mark_execution_dispatched(&req_id);
                }
                Err(err) => {
                    diag_log!("系统电源操作执行失败（request_id={req_id}）：{err}");
                    let effects = self.power_coordinator.mark_execution_failed(&req_id, &err);
                    self.apply_power_effects(effects, events);
                }
            }
        }

        // 处理入站远程重启/关机请求与取消帧
        let now = Instant::now();
        let allow_power_now = self.prefs.allow_remote_power && self.host_enabled;
        if !rt.power_actions.is_empty() {
            let policy = HostPowerPolicyContext {
                allow_remote_power: allow_power_now,
                confirm_remote_power_when_active: self.prefs.confirm_remote_power_when_active,
                is_locked_or_prelogin: self.is_prelogin() || rc_win32core::screen_is_locked(),
                capability: rc_client_core::platform::power_action_capability(),
            };
            for req in rt.power_actions {
                let Some(action) = PowerActionKind::parse(&req.action) else {
                    if let Some(sig) = self.runtime.signal_client() {
                        let target_id = self.local_device_id_for_power();
                        let _ = sig.send_power_action_ack(
                            &req.request_id,
                            &target_id,
                            false,
                            "rejected",
                            0,
                            Some("invalid_input"),
                            "不支持的电源动作类型",
                        );
                    }
                    continue;
                };
                let effects = self.power_coordinator.on_incoming_request(
                    IncomingPowerRequest {
                        request_id: req.request_id,
                        requester_device_id: req.requester_device_id,
                        requester_hostname: req.requester_hostname,
                        action,
                        delay_secs: req.delay_secs,
                        force: req.force,
                    },
                    &policy,
                    now,
                );
                self.apply_power_effects(effects, events);
            }
        }
        for cancel in rt.power_cancels {
            let effects = self
                .power_coordinator
                .cancel_by_controller(&cancel.request_id);
            self.apply_power_effects(effects, events);
        }
        let tick_effects = self.power_coordinator.tick(now, allow_power_now);
        self.apply_power_effects(tick_effects, events);
        if self
            .last_lan_codes_sync
            .is_none_or(|t| t.elapsed() >= LAN_CODES_SYNC_INTERVAL)
        {
            let lan_codes: Vec<String> = self
                .runtime
                .lan_peers()
                .into_iter()
                .filter_map(|p| p.device_id)
                .collect();
            self.event_ring.set_lan_codes(lan_codes);
            self.last_lan_codes_sync = Some(Instant::now());
        }

        let mut host_stopped = false;
        for update in self.host.poll() {
            match update {
                HostUpdate::Listening { .. } => self.sync_lan_advertising(),
                HostUpdate::PasswordRotated { password } => {
                    self.temp_code =
                        (!self.is_prelogin() && !password.is_empty()).then_some(password);
                    self.sync_lan_advertising();
                }
                HostUpdate::ApprovalRequested(prompt) => {
                    let deadline = Instant::now()
                        + Duration::from_micros(rc_session::auth::DEFAULT_AUTH_TIMEOUT_US);
                    let requested_res =
                        (!prompt.requested_res.is_empty()).then(|| prompt.requested_res.clone());
                    let requested_fps = (prompt.requested_fps != 0).then_some(prompt.requested_fps);
                    let ev = EngineEvent::ApprovalRequested {
                        generation: prompt.generation,
                        remote_addr: prompt.remote_addr.clone(),
                        password_verified: prompt.password_verified,
                        requested_res,
                        requested_fps,
                        deadline,
                    };
                    self.pending_approval = Some(prompt);
                    events.push(ev);
                }
                HostUpdate::ApprovalCancelled { generation } => {
                    if self.clear_approval(generation) {
                        events.push(EngineEvent::ApprovalResolved);
                    }
                }
                HostUpdate::ClientConnected { remote_addr }
                | HostUpdate::OwnerConnected { remote_addr, .. } => {
                    self.pending_approval = None;
                    self.connected_peer = Some(remote_addr.clone());
                    events.push(EngineEvent::ApprovalResolved);
                    diag_log!("远端已连接：{remote_addr}");
                    events.push(EngineEvent::SessionStarted { peer: remote_addr });
                }
                HostUpdate::ClientDisconnected { .. } => {
                    if let Some(peer) = self.connected_peer.take() {
                        diag_log!("远端已断开：{peer}");
                        events.push(EngineEvent::SessionEnded);
                    }
                }
                HostUpdate::ActiveControllersChanged { controllers } => match controllers.first() {
                    None => {
                        if self.connected_peer.take().is_some() {
                            diag_log!("远端已断开：活跃控制端名单已清空");
                            events.push(EngineEvent::SessionEnded);
                        }
                    }
                    Some(controller) => {
                        let peer = rc_appcore::host::controller_label(controller);
                        let unchanged = self.connected_peer.as_deref() == Some(peer.as_str());
                        if !unchanged {
                            let first_seen = self.connected_peer.is_none();
                            self.pending_approval = None;
                            self.connected_peer = Some(peer.clone());
                            if first_seen {
                                events.push(EngineEvent::ApprovalResolved);
                                diag_log!("远端已连接：{peer}");
                                events.push(EngineEvent::SessionStarted { peer });
                            } else {
                                events.push(EngineEvent::StateChanged);
                            }
                        }
                    }
                },
                HostUpdate::Stopped => {
                    host_stopped = true;
                    self.sync_lan_advertising();
                }
                HostUpdate::Error { message, .. } => self.last_error = Some(message),
            }
        }
        if host_stopped {
            self.connected_peer = None;
            self.temp_code = None;
            if self.host_enabled {
                self.schedule_host_retry();
            }
        }
        if let Some(at) = self.host_restart_at {
            if Instant::now() >= at {
                self.host_restart_at = None;
                if self.host_enabled && self.host.handle.is_none() && self.start_host() {
                    diag_log!("被控服务退避重试成功并已开启");
                    events.push(EngineEvent::StateChanged);
                }
            }
        }
        poll_busy
    }

    fn handle_kick(&mut self, reason: String, events: &mut Vec<EngineEvent>) {
        diag_log!("信令连接被服务端断开：{reason}");
        match classify_kick(&reason) {
            KickAction::Block => {
                self.kick_seq = self.kick_seq.saturating_add(1);
                self.kicked_reason = Some(reason.clone());
                self.last_error = Some(reason.clone());
                events.append(&mut self.go_idle_auth_blocked(reason, false));
            }
            KickAction::Transient => {
                self.last_error = Some(reason);
            }
        }
    }

    /// 开关「允许被控」（持久化；运行中立即生效）。
    pub fn set_host_enabled(&mut self, on: bool) -> Result<Vec<EngineEvent>, String> {
        let state = AgentState { host_enabled: on };
        AgentState::save_to(&self.state_path, &state)?;
        self.host_enabled = on;
        if !self.is_prelogin() && self.use_daemon_auth {
            sync_host_enabled_to_daemon_async(self.prefs_path.clone(), self.state_path.clone());
        }
        self.host_restart_at = None;
        self.host_retry_step = 0;
        let mut events = vec![EngineEvent::StateChanged];
        if self.is_active() {
            let _ = self.runtime.set_allow_remote_control(on);
            let _ = self
                .runtime
                .set_power_control_capable(self.compute_power_control_capable());
            self.host.set_allow_owner_control(on);
            if on {
                let _ = self.start_host();
            } else {
                self.host.stop();
                self.sync_lan_advertising();
                self.connected_peer = None;
                self.pending_approval = None;
                self.temp_code = None;
                events.push(EngineEvent::SessionEnded);
                events.push(EngineEvent::ApprovalResolved);
            }
        }
        Ok(events)
    }

    /// 响应本地电源倒计时确认窗的「取消」或「立即执行」按钮。
    pub fn respond_power_prompt(
        &mut self,
        request_id: &str,
        confirm_now: bool,
    ) -> Vec<EngineEvent> {
        let mut events = Vec::new();
        let allow_now = self.prefs.allow_remote_power && self.host_enabled;
        let effects = if confirm_now {
            self.power_coordinator
                .confirm_now_by_host(request_id, allow_now)
        } else {
            self.power_coordinator.cancel_by_host(request_id)
        };
        self.apply_power_effects(effects, &mut events);
        events
    }

    fn compute_power_control_capable(&self) -> bool {
        self.prefs.allow_remote_power
            && self.host_enabled
            && matches!(
                rc_client_core::platform::power_action_capability(),
                PowerActionCapability::Supported
            )
    }

    fn local_device_id_for_power(&self) -> String {
        self.device_id
            .clone()
            .or_else(|| self.manager.server_config().cached_device_id)
            .unwrap_or_default()
    }

    fn apply_power_effects(
        &mut self,
        effects: Vec<CoordinatorEffect>,
        events: &mut Vec<EngineEvent>,
    ) {
        if effects.is_empty() {
            return;
        }
        let target_id = self.local_device_id_for_power();
        let sig = self.runtime.signal_client();
        for effect in effects {
            match effect {
                CoordinatorEffect::SendAck {
                    request_id,
                    ok,
                    status,
                    effective_delay_secs,
                    code,
                    message,
                } => {
                    if let Some(ref client) = sig {
                        let _ = client.send_power_action_ack(
                            &request_id,
                            &target_id,
                            ok,
                            status,
                            effective_delay_secs,
                            code,
                            &message,
                        );
                    }
                }
                CoordinatorEffect::SendStatus {
                    request_id,
                    status,
                    code,
                    message,
                } => {
                    if let Some(ref client) = sig {
                        let _ = client.send_power_action_status(
                            &request_id,
                            &target_id,
                            status,
                            code,
                            &message,
                        );
                    }
                }
                CoordinatorEffect::ShowConfirmDialog {
                    request_id,
                    requester_label,
                    action,
                    countdown_secs,
                } => {
                    if !self.is_prelogin() {
                        events.push(EngineEvent::PowerConfirmRequested {
                            request_id,
                            requester_label,
                            action,
                            countdown_secs,
                        });
                    }
                }
                CoordinatorEffect::UpdateConfirmCountdown {
                    request_id,
                    remaining_secs,
                } => {
                    if !self.is_prelogin() {
                        events.push(EngineEvent::PowerConfirmCountdown {
                            request_id,
                            remaining_secs,
                        });
                    }
                }
                CoordinatorEffect::DismissConfirmDialog { request_id } => {
                    if !self.is_prelogin() {
                        events.push(EngineEvent::PowerConfirmDismissed { request_id });
                    }
                }
                CoordinatorEffect::CommitExecute {
                    request_id,
                    action,
                    force,
                } => {
                    let bye = match action {
                        PowerActionKind::Reboot => ByeReason::SessionSwitching,
                        PowerActionKind::Shutdown => ByeReason::Normal,
                    };
                    diag_log!(
                        "远程电源指令开始提交执行（request_id={request_id}, action={}, force={force}），先刷出 Bye={bye:?}",
                        action.as_str()
                    );
                    self.host.stop_with_reason(bye);
                    let outcomes = Arc::clone(&self.power_exec_outcomes);
                    let waker = Arc::clone(&self.event_waker);
                    let req_for_thread = request_id.clone();
                    if std::thread::Builder::new()
                        .name("rc-host-power-exec".to_string())
                        .spawn(move || {
                            // 留出 120ms 让已入队的 `power_action_status(executing)` 与 `Bye` 帧刷出网络套接字。
                            std::thread::sleep(Duration::from_millis(120));
                            let res = rc_client_core::platform::execute_power_action(action, force);
                            outcomes
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push_back((req_for_thread, res));
                            fire_waker_slot(&waker);
                        })
                        .is_err()
                    {
                        let fail_effects = self
                            .power_coordinator
                            .mark_execution_failed(&request_id, "无法启动电源执行线程");
                        for fe in fail_effects {
                            if let CoordinatorEffect::SendStatus {
                                request_id,
                                status,
                                code,
                                message,
                            } = fe
                            {
                                if let Some(ref client) = sig {
                                    let _ = client.send_power_action_status(
                                        &request_id,
                                        &target_id,
                                        status,
                                        code,
                                        &message,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fn reset_power_coordinator(&mut self) -> Option<String> {
        let active_id = match self.power_coordinator.phase(Instant::now()) {
            HostPowerPhase::PendingConfirm { request_id, .. }
            | HostPowerPhase::PendingGrace { request_id, .. }
            | HostPowerPhase::Committing { request_id, .. } => Some(request_id),
            HostPowerPhase::Idle => None,
        };
        self.power_coordinator = HostPowerCoordinator::new();
        self.power_exec_outcomes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        active_id
    }

    /// 应答待审批的连接请求（代次不符则忽略）。
    pub fn respond_approval(&mut self, generation: u64, accept: bool) -> Vec<EngineEvent> {
        let mut events = Vec::new();
        if let Some(handle) = self.host.handle.as_ref() {
            let _ = handle.respond_approval(generation, accept);
        }
        if self.clear_approval(generation) {
            events.push(EngineEvent::ApprovalResolved);
        }
        events
    }

    /// 断开当前正在控制本机的远端。
    pub fn disconnect_client(&mut self) {
        if let Some(handle) = self.host.handle.as_ref() {
            handle.disconnect_client();
        }
    }

    /// 断开指定或全部活跃控制端，返回是否命中活跃会话。
    pub fn disconnect_controllers(&mut self, session_id: Option<&str>) -> bool {
        self.host.disconnect_controller(session_id)
    }

    /// 立即刷新 8 位临时验证码（仅非登录前临时码模式生效）。
    pub fn rotate_temp_code(&mut self) -> Result<String, String> {
        if self.is_prelogin() {
            return Err("登录前模式不支持临时验证码".to_string());
        }
        if self.host.handle.is_none() {
            return Err("被控服务未运行".to_string());
        }
        if !matches!(
            parse_host_password_mode(self.prefs.custom_host_password.as_deref()),
            HostPasswordMode::TempCode
        ) {
            return Err("当前为自定义密码或仅审批模式，无需刷新临时码".to_string());
        }
        self.host.set_password_mode(None);
        let code = self.host.temp_code.clone();
        self.temp_code = (!code.is_empty()).then(|| code.clone());
        self.sync_lan_advertising();
        Ok(code)
    }

    /// 热重载磁盘偏好并同步到当前运行的信令、被控服务及全局代理/日志。
    pub fn reload_prefs(&mut self) -> Vec<EngineEvent> {
        let _ = self.effective_client_locked_fresh();
        let next = app_prefs::load_from_path(&self.prefs_path);
        let proxy_changed = next.proxy != self.prefs.proxy;
        let upnp_changed = next.upnp_enabled != self.prefs.upnp_enabled;
        let assist_changed = next.allow_remote_assist != self.prefs.allow_remote_assist;
        let wol_changed = next.allow_wol != self.prefs.allow_wol;
        let power_changed = next.allow_remote_power != self.prefs.allow_remote_power;
        let file_transfer_changed =
            next.allow_assist_file_transfer != self.prefs.allow_assist_file_transfer;
        let transfer_dir_changed = next.file_transfer_dir != self.prefs.file_transfer_dir;
        let password_changed = next.custom_host_password != self.prefs.custom_host_password;
        let keep_awake_changed = next.keep_awake_mode != self.prefs.keep_awake_mode;
        self.prefs = next;

        rc_client_core::debug_log::set_debug_log_enabled(self.prefs.debug_log_enabled);
        rc_client_core::proxy::set_global_proxy_config(self.prefs.proxy.clone());

        if self.is_active() {
            if proxy_changed {
                let _ = self.runtime.set_proxy(self.prefs.proxy.clone());
            }
            if upnp_changed {
                self.runtime.set_upnp_enabled(self.prefs.upnp_enabled);
            }
            if password_changed && self.host.handle.is_some() {
                self.host
                    .set_password_mode(self.prefs.custom_host_password.clone());
                self.temp_code = (!self.is_prelogin() && !self.host.temp_code.is_empty())
                    .then(|| self.host.temp_code.clone());
            }
            if assist_changed || (self.is_prelogin() && password_changed) {
                let effective = self.effective_allow_remote_assist();
                let _ = self.runtime.set_allow_remote_assist(effective);
                self.host
                    .set_allow_remote_assist(self.prefs.allow_remote_assist);
                self.sync_lan_advertising();
            } else if password_changed {
                self.sync_lan_advertising();
            }
            if !self.is_prelogin() && keep_awake_changed {
                let mode = self.prefs.keep_awake_mode.clone();
                self.apply_keep_awake_mode(&mode);
            }
            if !self.is_prelogin() && wol_changed {
                let _ = self.runtime.set_wol_enabled(self.prefs.allow_wol);
            }
            if power_changed {
                let _ = self
                    .runtime
                    .set_power_control_capable(self.compute_power_control_capable());
            }
            if file_transfer_changed {
                self.host
                    .set_allow_assist_file_transfer(self.prefs.allow_assist_file_transfer);
            }
            if transfer_dir_changed {
                let next_dir = match &self.mode {
                    EngineMode::PreLogin { downloads_dir } => Some(downloads_dir.clone()),
                    EngineMode::User => {
                        sanitize_transfer_dir(self.prefs.file_transfer_dir.as_deref())
                    }
                };
                self.host.set_file_transfer_dir(next_dir);
            }
        }
        vec![EngineEvent::StateChanged]
    }

    /// 证书续签后从磁盘重读 `server.json` 与 `certs/` 并热刷被控服务 mTLS。
    pub fn refresh_mtls_now(&mut self) -> Result<(), String> {
        let cfg = server_config::load_from_path(&self.server_path);
        self.manager.update_server_config(cfg);
        self.host.refresh_mtls(&self.manager)
    }

    /// 处理 `ReloadAuthAndCerts { logout }`：`logout=true` 立刻登出停服；否则递增代次返回 `true` 通知外层重跑激活预检。
    pub fn begin_reload_auth_and_certs(&mut self, logout: bool) -> (bool, Vec<EngineEvent>) {
        self.activation_gen.fetch_add(1, Ordering::AcqRel);
        *self.relogin.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.cert_renewed.store(false, Ordering::Release);
        if logout {
            self.host.stop_for_logout();
            let dismissed_power_id = self.stop_services();
            let _ = self.manager.take_logout_context_and_wipe();
            self.kicked_reason = None;
            self.auth_relogin_reason = None;
            self.not_logged_in_announced = false;
            let mut events = self.go_idle_not_logged_in();
            if let Some(request_id) = dismissed_power_id {
                events.push(EngineEvent::PowerConfirmDismissed { request_id });
            }
            return (false, events);
        }
        (true, Vec::new())
    }

    /// 远程更新即将重启前优雅停掉被控会话（发送 `ByeReason::SessionSwitching`）。
    pub fn prepare_for_update_restart(&mut self) {
        self.host.stop_with_reason(ByeReason::SessionSwitching);
    }

    /// 按指定告别原因优雅停机（`Shutdown { session_switching }` 与 `GracefulStop` 使用）。
    pub fn shutdown_with_reason(&mut self, session_switching: bool) {
        self.activation_gen.fetch_add(1, Ordering::AcqRel);
        self.set_event_waker(None);
        *self.relogin.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.cert_renewed.store(false, Ordering::Release);
        let reason = if session_switching {
            ByeReason::SessionSwitching
        } else {
            ByeReason::Normal
        };
        self.host.stop_with_reason(reason);
        self.stop_services();
        let now = Instant::now();
        self.state = RunState::Idle {
            kind: IdleKind::NotLoggedIn {
                daemon_probe_at: now,
            },
            auth_stamps: (None, None),
            last_check: now,
        };
        self.not_logged_in_announced = false;
    }

    /// 停止全部后台服务（默认发送 `ByeReason::Normal`）。
    pub fn shutdown(&mut self) {
        self.shutdown_with_reason(false);
    }

    /// Windows `WM_ENDSESSION` 极速非阻塞收尾：不阻塞等待远端网络超时，避免被系统强杀或误判 `ManualStop`。
    pub fn fast_stop_for_os_session_end(&mut self, is_logoff: bool) {
        self.activation_gen.fetch_add(1, Ordering::AcqRel);
        if let Some(watcher) = self.daemon_cert_watcher.take() {
            watcher.stop_nonblocking();
        }
        let reason = if is_logoff {
            ByeReason::SessionSwitching
        } else {
            ByeReason::Normal
        };
        self.host.stop_with_reason(reason);
        if let Some(signal) = self.runtime.signal_client() {
            signal.request_stop();
        }
        self.clear_keep_awake();
        self.p2p_port_leases.clear();
        self.signal_online = false;
        self.signal_state = "disabled".to_string();
        self.signal_revision = 0;
        self.signal_status_seen = false;
        self.signal_ui_error = None;
    }

    /// 签发一条跨进程 P2P UDP 端口租约。
    pub fn acquire_p2p_port_lease(&mut self, port: u16, lease_ttl_ms: u64) -> Result<u64, String> {
        let lease_id = self.p2p_port_leases.acquire(port, lease_ttl_ms)?;
        diag_log!("跨进程 P2P UDP 端口租约已签发：lease_id={lease_id}，端口 {port}");
        Ok(lease_id)
    }

    /// 续租。
    pub fn renew_p2p_port_lease(&mut self, lease_id: u64, lease_ttl_ms: u64) -> Result<(), String> {
        self.p2p_port_leases.renew(lease_id, lease_ttl_ms)
    }

    /// 归还租约。
    pub fn release_p2p_port_lease(&mut self, lease_id: u64) {
        self.p2p_port_leases.release(lease_id);
    }

    /// 托盘展示状态。
    pub fn tray_view(&self) -> TrayView {
        match &self.state {
            RunState::Idle { kind, .. } => match kind {
                IdleKind::NotLoggedIn { .. } => TrayView::NotLoggedIn,
                IdleKind::TransientNetwork { .. } => TrayView::Idle,
                IdleKind::AuthBlocked { .. } => TrayView::Blocked,
            },
            RunState::Active => {
                if self.host.session_active {
                    TrayView::InSession
                } else if self.pending_approval.is_some() {
                    TrayView::PendingApproval
                } else if self.host_enabled {
                    TrayView::Online
                } else {
                    TrayView::Idle
                }
            }
        }
    }

    /// 当前轻量状态快照（恒 `< 12 KiB`）。
    pub fn snapshot(&self) -> AgentSnapshot {
        let in_not_logged_in = matches!(
            self.state,
            RunState::Idle {
                kind: IdleKind::NotLoggedIn { .. },
                ..
            }
        );
        AgentSnapshot {
            logged_in: !in_not_logged_in && self.manager.current_session().is_some(),
            signal_online: self.signal_online,
            signal_state: self.signal_state.clone(),
            signal_revision: self.signal_revision,
            signal_error: self.signal_error.clone(),
            signal_ui_error: self.signal_ui_error.clone(),
            upnp_status: self.runtime.upnp_status(),
            device_id: self.device_id.clone(),
            host_enabled: self.host_enabled,
            allow_remote_assist: self.host.allow_remote_assist(),
            requires_password: self.host.requires_password(),
            temp_code: self.temp_code.clone(),
            display_addr: self.host.display_addr.clone(),
            listen_port: self.host.listen_port(),
            session_active: self.host.session_active,
            connected_peer: self.connected_peer.clone(),
            active_controllers: self.host.controllers().to_vec(),
            pending_approval: self.pending_approval.as_ref().map(|p| PendingApproval {
                generation: p.generation,
                remote_addr: p.remote_addr.clone(),
                password_verified: p.password_verified,
                requested_res: (!p.requested_res.is_empty()).then(|| p.requested_res.clone()),
                requested_fps: (p.requested_fps != 0).then_some(p.requested_fps),
            }),
            suspended: false,
            last_error: self.last_error.clone(),
            kick_seq: self.kick_seq,
            kicked_reason: self.kicked_reason.clone(),
            auth_relogin_seq: self.auth_relogin_seq,
            auth_relogin_reason: self.auth_relogin_reason.clone(),
            auth_epoch: self.daemon_epoch.load(Ordering::Acquire),
            events_seq: self.event_ring.latest_seq(),
        }
    }

    fn sync_lan_advertising(&self) {
        self.runtime
            .set_lan_advertising(self.host.advertising_target());
    }

    fn start_host(&mut self) -> bool {
        let prelogin_mode = self.is_prelogin();
        let file_transfer_dir = match &self.mode {
            EngineMode::PreLogin { downloads_dir } => Some(downloads_dir.clone()),
            EngineMode::User => sanitize_transfer_dir(self.prefs.file_transfer_dir.as_deref()),
        };
        match HostRuntime::start_cancelable(
            &self.manager,
            HostOptions {
                password: self.prefs.custom_host_password.clone(),
                allow_file_transfer: self.prefs.allow_assist_file_transfer,
                allow_remote_assist: self.prefs.allow_remote_assist,
                file_transfer_dir,
                signal_client: self.runtime.signal_client(),
                prelogin_mode,
            },
            Some(Arc::clone(&self.host_start_cancel)),
        ) {
            Ok(started) => {
                self.temp_code = (!prelogin_mode && !started.password.is_empty())
                    .then(|| started.password.clone());
                self.host.install(started);
                self.sync_lan_advertising();
                self.host_restart_at = None;
                self.host_retry_step = 0;
                true
            }
            Err(err) => {
                diag_log!("被控服务启动失败：{err}");
                self.last_error = Some(format!("被控服务启动失败：{err}"));
                self.schedule_host_retry();
                false
            }
        }
    }

    fn schedule_host_retry(&mut self) {
        let idx = self.host_retry_step.min(HOST_RETRY_LADDER_SECS.len() - 1);
        let delay = Duration::from_secs(HOST_RETRY_LADDER_SECS[idx]);
        self.host_retry_step = self.host_retry_step.saturating_add(1);
        self.host_restart_at = Some(Instant::now() + delay);
    }

    fn clear_approval(&mut self, generation: u64) -> bool {
        match self.pending_approval.as_ref() {
            Some(p) if p.generation == generation => {
                self.pending_approval = None;
                true
            }
            _ => false,
        }
    }

    fn apply_keep_awake_mode(&mut self, mode: &str) {
        let Some(duration) = keep_awake_duration(mode) else {
            self.clear_keep_awake();
            return;
        };
        match rc_win32core::PowerRequest::begin("RabbitControl 后台定时保持系统唤醒", false)
        {
            Ok(guard) => {
                self.keep_awake_guard = Some(guard);
                self.keep_awake_until = Some(Instant::now() + duration);
                diag_log!("后台代理已启用定时保持唤醒：{mode}");
            }
            Err(err) => {
                self.clear_keep_awake();
                diag_log!("后台代理申请系统保持唤醒失败：{err}");
            }
        }
    }

    fn clear_keep_awake(&mut self) {
        self.keep_awake_guard = None;
        self.keep_awake_until = None;
    }

    fn tick_keep_awake(&mut self) {
        let expired = self
            .keep_awake_until
            .is_some_and(|due| Instant::now() >= due);
        if !expired {
            return;
        }
        let expired_mode = self.prefs.keep_awake_mode.clone();
        self.clear_keep_awake();
        let _ = self.prefs.apply_keep_awake_mode("never");
        if expired_mode != "never" {
            // 跨进程文件锁串行化 prefs.json RMW，且仅当磁盘仍停留在刚到期的模式时才回写 `"never"`，
            // 防止竞态覆写用户刚切好的新时长（如从 10m 切到 1h）。
            let _lock = rc_client_core::config_paths::acquire_file_lock(
                &self.prefs_path,
                Duration::from_millis(500),
            );
            let mut disk = app_prefs::load_from_path(&self.prefs_path);
            if disk.keep_awake_mode == expired_mode {
                let _ = disk.apply_keep_awake_mode("never");
                let _ = app_prefs::save_to_path(&self.prefs_path, &disk);
            }
        }
        diag_log!("后台代理定时保持唤醒已到期，已恢复默认电源策略");
    }

    fn stop_services(&mut self) -> Option<String> {
        self.clear_keep_awake();
        let dismissed_power_id = self.reset_power_coordinator();
        self.host.clear_allow_owner_control_override();
        self.host.stop();
        self.sync_lan_advertising();
        self.runtime.stop();
        if let Some(mut handle) = self.maintainer.take() {
            handle.stop();
        }
        if let Some(watcher) = self.daemon_cert_watcher.take() {
            watcher.stop_nonblocking();
        }
        self.daemon_epoch.store(0, Ordering::Release);
        *self
            .last_synced_cert_serial
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.p2p_port_leases.clear();
        self.event_ring.reset_for_new_signal_epoch();
        self.last_lan_codes_sync = None;
        self.signal_online = false;
        self.signal_state = "disabled".to_string();
        self.signal_revision = 0;
        self.signal_status_seen = false;
        self.signal_error = None;
        self.signal_ui_error = None;
        self.device_id = None;
        self.temp_code = None;
        self.connected_peer = None;
        self.pending_approval = None;
        dismissed_power_id
    }

    fn go_idle_not_logged_in(&mut self) -> Vec<EngineEvent> {
        let now = Instant::now();
        let stamps = auth_disk_stamps(&self.manager.auth_path());
        if self.not_logged_in_announced
            && matches!(
                self.state,
                RunState::Idle {
                    kind: IdleKind::NotLoggedIn { .. },
                    ..
                }
            )
        {
            self.state = RunState::Idle {
                kind: IdleKind::NotLoggedIn {
                    daemon_probe_at: now,
                },
                auth_stamps: stamps,
                last_check: now,
            };
            return Vec::new();
        }
        diag_log!("进入等待：未登录或未配置服务器");
        let dismissed_power_id = self.stop_services();
        if !self.is_prelogin() {
            // 同步清理守护模式/外部注销后可能残留在内存的会话（绝不写盘、零网络 I/O）
            let _ = self.manager.sync_external_wipe_from_disk();
        }
        self.state = RunState::Idle {
            kind: IdleKind::NotLoggedIn {
                daemon_probe_at: now,
            },
            auth_stamps: stamps,
            last_check: now,
        };
        self.not_logged_in_announced = true;
        let mut events = vec![EngineEvent::StateChanged];
        if let Some(request_id) = dismissed_power_id {
            events.push(EngineEvent::PowerConfirmDismissed { request_id });
        }
        events
    }

    fn go_idle_transient(&mut self, reason: String) -> Vec<EngineEvent> {
        let prev_step = match &self.state {
            RunState::Idle {
                kind: IdleKind::TransientNetwork { backoff_step, .. },
                ..
            } => *backoff_step,
            _ => 0,
        };
        let idx = prev_step.min(TRANSIENT_BACKOFF_SECS.len() - 1);
        let delay = Duration::from_secs(TRANSIENT_BACKOFF_SECS[idx]);
        diag_log!("瞬态受阻（{}s 后重试）：{reason}", delay.as_secs());
        let dismissed_power_id = self.stop_services();
        self.last_error = Some(reason.clone());
        self.signal_state = "error".to_string();
        self.signal_error = Some(reason.clone());
        self.not_logged_in_announced = false;
        let now = Instant::now();
        self.state = RunState::Idle {
            kind: IdleKind::TransientNetwork {
                reason,
                backoff_step: prev_step.saturating_add(1),
                next_retry: now + delay,
            },
            auth_stamps: auth_disk_stamps(&self.manager.auth_path()),
            last_check: now,
        };
        let mut events = vec![EngineEvent::StateChanged];
        if let Some(request_id) = dismissed_power_id {
            events.push(EngineEvent::PowerConfirmDismissed { request_id });
        }
        events
    }

    fn go_idle_auth_blocked(&mut self, reason: String, bump_relogin: bool) -> Vec<EngineEvent> {
        diag_log!("认证受阻，等待重新登录：{reason}");
        let dismissed_power_id = self.stop_services();
        // 递增代次并清空残留回调标志，防止已退役信令线程的晚到 on_relogin/on_meta 二次触发 AuthBlocked
        self.activation_gen.fetch_add(1, Ordering::AcqRel);
        *self.relogin.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.cert_renewed.store(false, Ordering::Release);
        self.last_error = Some(reason.clone());
        self.not_logged_in_announced = false;
        if bump_relogin {
            self.auth_relogin_seq = self.auth_relogin_seq.saturating_add(1);
            self.auth_relogin_reason = Some(reason.clone());
        }
        let now = Instant::now();
        self.state = RunState::Idle {
            kind: IdleKind::AuthBlocked { reason, since: now },
            auth_stamps: auth_disk_stamps(&self.manager.auth_path()),
            last_check: now,
        };
        let mut events = vec![EngineEvent::StateChanged];
        if let Some(request_id) = dismissed_power_id {
            events.push(EngineEvent::PowerConfirmDismissed { request_id });
        }
        events
    }
}

/// 专用于串行化 `reload_gpu_prefs_and_caps()` 的独立叶级外锁：
/// 与 `ctx.engine` 锁完全解耦（仅在释放 `ctx.engine` 锁后获取，内部绝不回拿 `ctx.engine` 锁），
/// 确保 8 线程 IPC 池在快速连续切卡（A → B → C）时严格按序收敛到磁盘最新 `ui-prefs.json`，杜绝乱序回滚。
static GPU_PREFS_RELOAD_LOCK: Mutex<()> = Mutex::new(());

/// 在不持有 `Engine` 互斥锁的前提下串行热重载本地显卡偏好并同步 Windows / Core 能力缓存。
///
/// 当目标显卡发生实质变更时：
/// - 命中多卡磁盘仓（`cache_hit == true`）：经 `sync_core_caps_after_win_cache_hit()` 立即同步 Core 快照（含旧卡在途写盘竞态自愈）；
/// - 未命中（`cache_hit == false`）：仍调 `reload_default_hardware_caps_from_disk()` 清掉 Core 内存里的旧卡陈旧缓存，
///   防止 UI 处于 `RC_DECODER=mf` 诊断覆盖未发 `ReloadMediaCaps` 时后台代理继续误报旧卡能力。
pub fn reload_gpu_prefs_and_caps() {
    if rc_win32core::is_prelogin_mode() {
        return;
    }
    let _serial = GPU_PREFS_RELOAD_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let local = rc_appcore::local_prefs::LocalPrefs::load_from(
        &rc_appcore::local_prefs::LocalPrefs::path(),
    );
    let to_sel = |sel: Option<&rc_appcore::local_prefs::GpuSelector>| {
        sel.map(|s| rc_platform_win::AdapterSelector {
            vendor_id: s.vendor_id,
            device_id: s.device_id,
            sub_sys_id: s.sub_sys_id,
            revision: s.revision,
            description: s.description.clone(),
            ordinal: s.ordinal,
        })
    };
    let (enc_chg, dec_chg, cache_hit) = rc_platform_win::apply_gpu_preferences(
        to_sel(local.encode_gpu.as_ref()),
        to_sel(local.decode_gpu.as_ref()),
    );
    if enc_chg.effective_gpu_changed() || dec_chg.effective_gpu_changed() {
        diag_log!(
            "热重载显卡偏好：encode 0x{:016x}→0x{:016x}，decode 0x{:016x}→0x{:016x}（cache_hit={}）",
            enc_chg.previous_luid,
            enc_chg.resolved_luid,
            dec_chg.previous_luid,
            dec_chg.resolved_luid,
            cache_hit
        );
        if cache_hit {
            let _ = rc_platform_win::media_caps::sync_core_caps_after_win_cache_hit();
        } else {
            let _ = rc_client_core::codec_selector::reload_default_hardware_caps_from_disk();
            rc_platform_win::media_caps::clear_forced_reprobe_pending();
        }
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
