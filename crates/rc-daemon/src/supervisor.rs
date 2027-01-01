//! Session 0 事件驱动控制台状态机与双阶段子进程监管（登录前受限代理 ↔ 用户态常驻代理 + `desktop-helper`）。
//!
//! 并发与生命周期不变量：
//! - 互斥槽位 `AgentSlot`（`PreLogin` / `User`）保证全机任一时刻至多存在一个受管 `rc-host-agent`；
//! - `PreLogin → User` 交接严格执行：`SetEvent(PreloginRevoked)` → `begin_prelogin_stopping` →
//!   `GracefulStop(session_switching)` → 等待退出（<= 2.5s，超时强杀 + Drop Job）→ 清零 `agent_backoff` 立即拉起用户代理；
//! - 跨线程控制全部经有界 `SupervisorCmd` 通道 + `wake_event` 异步投递，`stop_event` 置位立即中止全部等待回执；
//! - 本模块绝不触碰 `DaemonAuthService::op_lock`，仅调用微秒级 `prelogin_binding_snapshot()` 与无锁 `begin_prelogin_stopping()`，
//!   彻底杜绝与控制管道线程的 AB-BA 死锁。

#![allow(unsafe_code)]

#[path = "supervisor_spawn.rs"]
mod spawn;

pub use spawn::{helper_mutex_name, helper_stop_event_name, AGENT_EXE};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rc_appcore::daemon_ipc::PreloginControlRequest;
use rc_appcore::named_pipe::OwnedEvent;
use rc_win32core::session_probe::{
    is_sid_logged_in_other_session, query_console_session_state, ConsoleSessionProbe,
};
use rc_win32core::token::active_console_session_id;
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::WaitForMultipleObjects;

use crate::auth_service::{DaemonAuthService, PreloginBindingSnapshot};
use crate::auth_storage::SupervisorControl;
use spawn::{
    call_prelogin_control_pipe, notify_user_agent_cert_renewed, process_is_alive,
    spawn_desktop_helper, spawn_prelogin_agent, spawn_user_agent, stop_helper_gracefully,
    stop_prelogin_agent_gracefully, stop_user_agent_gracefully, takeover_unmanaged_portable_agent,
    AgentSlot, HelperChild,
};

/// 稳态常规巡检周期（Event 唤醒为主，仅作兜底健康检查）。
const STEADY_POLL_INTERVAL: Duration = Duration::from_secs(5);
/// 开机 / 会话登录连接后快速重试窗口时长。
const FAST_RETRY_WINDOW: Duration = Duration::from_secs(30);
/// 快速重试窗口与 `TransientUnknown` 态的重试间隔。
const FAST_RETRY_INTERVAL: Duration = Duration::from_millis(500);
/// 子进程持续存活超过该阈值后，认为运行健康并清零崩溃退避阶梯。
const HEALTHY_UPTIME_RESET: Duration = Duration::from_secs(30);
/// 稳态崩溃退避阶梯（秒）。
const STEADY_BACKOFF_SECS: [u64; 4] = [1, 2, 5, 15];
/// `SupervisorCmd` 有界通道容量。
const CMD_CHANNEL_CAPACITY: usize = 16;
/// `stop_prelogin` 同步等待监管线程完成的最大时长（覆盖前置命令 + 2.5s 优雅停机 + 1s 强杀回收）。
const STOP_PRELOGIN_REPLY_TIMEOUT: Duration = Duration::from_millis(6_000);
/// 向登录前代理发送配置/证书热通知的短超时（毫秒）。
const NOTIFY_PRELOGIN_TIMEOUT_MS: u32 = 1_000;

/// 子进程重启退避状态机（纯逻辑，独立单测覆盖）。
#[derive(Debug, Clone)]
pub(crate) struct RestartBackoff {
    fast_retry_until: Instant,
    consecutive_failures: usize,
    next_retry_at: Option<Instant>,
}

impl RestartBackoff {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            fast_retry_until: now + FAST_RETRY_WINDOW,
            consecutive_failures: 0,
            next_retry_at: None,
        }
    }

    pub(crate) fn trigger_fast_window(&mut self, now: Instant) {
        self.fast_retry_until = now + FAST_RETRY_WINDOW;
        self.consecutive_failures = 0;
        self.next_retry_at = None;
    }

    pub(crate) fn can_spawn(&self, now: Instant) -> bool {
        self.next_retry_at.is_none_or(|t| now >= t)
    }

    pub(crate) fn wait_duration(&self, now: Instant) -> Option<Duration> {
        self.next_retry_at
            .and_then(|t| t.checked_duration_since(now))
            .filter(|d| !d.is_zero())
    }

    pub(crate) fn record_exit_or_failure(&mut self, now: Instant, ran_for: Option<Duration>) {
        if ran_for.is_some_and(|d| d >= HEALTHY_UPTIME_RESET) {
            self.consecutive_failures = 0;
            self.next_retry_at = None;
            return;
        }
        let delay = if now < self.fast_retry_until {
            FAST_RETRY_INTERVAL
        } else {
            let idx = self.consecutive_failures.min(STEADY_BACKOFF_SECS.len() - 1);
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
            Duration::from_secs(STEADY_BACKOFF_SECS[idx])
        };
        self.next_retry_at = Some(now + delay);
    }

    pub(crate) fn record_spawned(&mut self) {
        self.next_retry_at = None;
    }
}

/// 发往监管线程的有界命令。
pub enum SupervisorCmd {
    /// 立即优雅停止登录前代理并等待其彻底退出（完成或停服时回执）。
    StopPrelogin {
        /// 是否向在途控制端发送 `ByeReason::SessionSwitching`。
        session_switching: bool,
        /// 完成回执（监管退出时自动丢弃解除调用方阻塞）。
        reply: SyncSender<()>,
    },
    /// 催促监管立即巡检并清零退避拉起用户态代理。
    EnsureUserAgent,
    /// 通知运行中的登录前代理重载 `service-config/prefs.json`。
    NotifyPreloginReloadConfig,
    /// 通知运行中的登录前代理或绑定机主用户态代理热刷设备证书 mTLS。
    NotifyCertRenewed,
}

/// 跨线程监管唤醒控制（供 SCM `control_handler` 与 IPC `Standdown`/`Resume` 共享）。
pub struct SupervisorSignals {
    /// 服务停机事件（置位后监管循环立即回收双子进程并退出）。
    pub stop_event: Arc<OwnedEvent>,
    /// 立即巡检唤醒事件（`SESSIONCHANGE` / `Standdown` / `Resume` / `SupervisorCmd` 时置位）。
    pub wake_event: Arc<OwnedEvent>,
    /// 是否处于用户主动「整体退出」挂起态。
    pub standdown: Arc<AtomicBool>,
    /// 是否刚刚收到登录/连接/恢复事件（指示开启 30 秒快速重试窗口）。
    pub fast_retry_hint: Arc<AtomicBool>,
}

impl SupervisorSignals {
    /// 立即唤醒监管循环。
    pub fn wake(&self) {
        self.wake_event.set();
    }

    /// 标记 30 秒快速重试窗口并立即唤醒监管循环。
    pub fn wake_with_fast_retry(&self) {
        self.fast_retry_hint.store(true, Ordering::Release);
        self.wake_event.set();
    }
}

#[derive(Debug, Clone)]
struct SupervisorSharedStatus {
    mode: String,
    prelogin_running_healthy: bool,
}

impl Default for SupervisorSharedStatus {
    fn default() -> Self {
        Self {
            mode: "waiting-console".to_string(),
            prelogin_running_healthy: false,
        }
    }
}

/// 线程安全监管控制句柄（实现 [`SupervisorControl`]，供 `service.rs` 与 `DaemonAuthService` 使用）。
pub struct SupervisorHandle {
    signals: Arc<SupervisorSignals>,
    auth: Arc<DaemonAuthService>,
    cmd_tx: Mutex<SyncSender<SupervisorCmd>>,
    status: Arc<Mutex<SupervisorSharedStatus>>,
}

/// 创建一对 `(SupervisorHandle, Receiver<SupervisorCmd>)` 供 `service_main` 装配。
pub fn create_supervisor_channel(
    signals: Arc<SupervisorSignals>,
    auth: Arc<DaemonAuthService>,
) -> (Arc<SupervisorHandle>, Receiver<SupervisorCmd>) {
    let (tx, rx) = mpsc::sync_channel(CMD_CHANNEL_CAPACITY);
    let handle = Arc::new(SupervisorHandle {
        signals,
        auth,
        cmd_tx: Mutex::new(tx),
        status: Arc::new(Mutex::new(SupervisorSharedStatus::default())),
    });
    (handle, rx)
}

impl SupervisorHandle {
    fn try_send_cmd(&self, cmd: SupervisorCmd) -> bool {
        let tx = self.cmd_tx.lock().unwrap_or_else(|e| e.into_inner());
        let ok = tx.try_send(cmd).is_ok();
        drop(tx);
        if ok {
            self.signals.wake();
        }
        ok
    }

    fn update_status(&self, mode: &str, prelogin_running_healthy: bool) {
        let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
        if st.mode != mode {
            st.mode.clear();
            st.mode.push_str(mode);
        }
        st.prelogin_running_healthy = prelogin_running_healthy;
    }
}

impl SupervisorControl for SupervisorHandle {
    fn stop_prelogin(&self, session_switching: bool) {
        if self.signals.stop_event.is_signaled() {
            return;
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let deadline = Instant::now() + STOP_PRELOGIN_REPLY_TIMEOUT;

        // 有界通道短暂满载时短退避重试入队，绝不因突发命令丢弃 StopPrelogin
        let mut pending = Some(SupervisorCmd::StopPrelogin {
            session_switching,
            reply: reply_tx,
        });
        while let Some(cmd) = pending.take() {
            if self.signals.stop_event.is_signaled() || Instant::now() >= deadline {
                return;
            }
            let send_res = {
                let tx = self.cmd_tx.lock().unwrap_or_else(|e| e.into_inner());
                tx.try_send(cmd)
            };
            match send_res {
                Ok(()) => {
                    self.signals.wake();
                    break;
                }
                Err(TrySendError::Full(returned)) => {
                    pending = Some(returned);
                    self.signals.wake();
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(TrySendError::Disconnected(_)) => return,
            }
        }

        // 周期检查 stop_event，SCM 停服时 <= 50ms 退出等待
        while Instant::now() < deadline && !self.signals.stop_event.is_signaled() {
            match reply_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }

    fn ensure_user_agent(&self) {
        self.signals.wake_with_fast_retry();
        let _ = self.try_send_cmd(SupervisorCmd::EnsureUserAgent);
    }

    fn notify_prelogin_reload_config(&self) {
        let _ = self.try_send_cmd(SupervisorCmd::NotifyPreloginReloadConfig);
    }

    fn notify_cert_renewed(&self) {
        let _ = self.try_send_cmd(SupervisorCmd::NotifyCertRenewed);
    }

    fn status_snapshot(&self) -> (String, bool) {
        let (mode, prelogin_running_healthy) = {
            let st = self.status.lock().unwrap_or_else(|e| e.into_inner());
            (st.mode.clone(), st.prelogin_running_healthy)
        };
        let standdown = self.signals.standdown.load(Ordering::Acquire);
        let eligible = self
            .auth
            .prelogin_binding_snapshot()
            .is_some_and(|b| b.eligible);
        let prelogin_ready = if standdown || !eligible {
            false
        } else if mode == "prelogin" {
            prelogin_running_healthy
        } else {
            true
        };
        (mode, prelogin_ready)
    }
}

/// 控制台状态机纯决策输出（与 Win32 API 解耦，100% 离线单测覆盖）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SupervisorTarget {
    /// 用户主动整体退出（`ManualStop == true`）：停机全部子进程。
    Standdown,
    /// 当前无活跃控制台会话：停机全部子进程。
    NoConsole,
    /// 控制台状态瞬态未知：保持同会话既有子进程，不新建子进程，开启 500ms 快速重试。
    TransientHold { session_id: u32 },
    /// 活动控制台停在登录界面且满足登录前资格：运行 `desktop-helper` + `--prelogin`。
    PreLoginActive { session_id: u32 },
    /// 活动控制台停在登录界面但不满足登录前资格（未绑定/关闭/机主在 RDP）：停机待命。
    PreLoginStandby,
    /// 活动控制台已有交互用户登录：运行 `desktop-helper` + 用户态常驻代理。
    UserSession {
        session_id: u32,
        user_sid: Vec<u8>,
        is_owner_or_unbound: bool,
    },
}

impl SupervisorTarget {
    pub(crate) fn mode_str(&self) -> &'static str {
        match self {
            SupervisorTarget::Standdown => "standdown",
            SupervisorTarget::NoConsole | SupervisorTarget::PreLoginStandby => "waiting-console",
            SupervisorTarget::TransientHold { .. } => "waiting-console",
            SupervisorTarget::PreLoginActive { .. } => "prelogin",
            SupervisorTarget::UserSession {
                is_owner_or_unbound,
                ..
            } => {
                if *is_owner_or_unbound {
                    "user-session"
                } else {
                    "other-user"
                }
            }
        }
    }
}

/// 确定性监管真值表决策函数（严格对应方案 §4.1.3）。
pub(crate) fn decide_supervisor_target(
    manual_stop: bool,
    active_console: Option<u32>,
    probe: &ConsoleSessionProbe,
    binding: Option<&PreloginBindingSnapshot>,
    owner_logged_in_other_session: bool,
) -> SupervisorTarget {
    if manual_stop {
        return SupervisorTarget::Standdown;
    }
    let Some(console_sid) = active_console else {
        return SupervisorTarget::NoConsole;
    };
    match probe {
        ConsoleSessionProbe::TransientUnknown => SupervisorTarget::TransientHold {
            session_id: console_sid,
        },
        ConsoleSessionProbe::PreLogin { session_id } => {
            let can_prelogin =
                binding.is_some_and(|b| b.eligible) && !owner_logged_in_other_session;
            if can_prelogin {
                SupervisorTarget::PreLoginActive {
                    session_id: *session_id,
                }
            } else {
                SupervisorTarget::PreLoginStandby
            }
        }
        ConsoleSessionProbe::LoggedIn {
            session_id,
            user_sid,
        } => {
            let is_owner_or_unbound = match binding {
                None => true,
                Some(b) => b.owner_sid_bytes == *user_sid,
            };
            SupervisorTarget::UserSession {
                session_id: *session_id,
                user_sid: user_sid.clone(),
                is_owner_or_unbound,
            }
        }
    }
}

/// 事件驱动会话监管主循环（运行在 `rc-daemon-supervisor` 专用线程）。
pub fn run_supervisor_loop(
    signals: Arc<SupervisorSignals>,
    auth: Arc<DaemonAuthService>,
    handle: Arc<SupervisorHandle>,
    cmd_rx: Receiver<SupervisorCmd>,
) {
    let mut agent: Option<AgentSlot> = None;
    let mut helper: Option<HelperChild> = None;
    let now = Instant::now();
    let mut agent_backoff = RestartBackoff::new(now);
    let mut helper_backoff = RestartBackoff::new(now);

    loop {
        if signals.stop_event.is_signaled() {
            drain_commands_on_shutdown(&cmd_rx);
            // 服务退场：cancel_event 传 None，确保子进程获得完整有界优雅停机窗口，避免 0ms 强杀
            shutdown_all(&mut helper, &mut agent, &auth, None);
            return;
        }
        // 先 reset 再评估，避免漏唤醒竞态
        signals.wake_event.reset();
        let now = Instant::now();
        if signals.fast_retry_hint.swap(false, Ordering::AcqRel) {
            agent_backoff.trigger_fast_window(now);
            helper_backoff.trigger_fast_window(now);
        }

        // 1. 优先排空跨线程命令（StopPrelogin / EnsureUserAgent / ReloadConfig / CertRenewed）
        drain_pending_commands(
            &cmd_rx,
            &mut agent,
            &mut agent_backoff,
            &auth,
            &signals.stop_event,
        );
        if signals.stop_event.is_signaled() {
            drain_commands_on_shutdown(&cmd_rx);
            shutdown_all(&mut helper, &mut agent, &auth, None);
            return;
        }

        // 2. 回收已退出子进程并更新退避
        reap_dead_children(
            &mut helper,
            &mut agent,
            &mut helper_backoff,
            &mut agent_backoff,
            now,
        );

        // 3. 采集控制台与绑定状态并按真值表做确定性决策
        let manual_stop = signals.standdown.load(Ordering::SeqCst);
        let active_console = active_console_session_id();
        let probe = match active_console {
            Some(sid) if !manual_stop => query_console_session_state(sid),
            _ => ConsoleSessionProbe::TransientUnknown,
        };
        let binding = auth.prelogin_binding_snapshot();
        let owner_in_other = match (&probe, binding.as_ref()) {
            (ConsoleSessionProbe::PreLogin { session_id }, Some(b)) if b.eligible => {
                is_sid_logged_in_other_session(&b.owner_sid_bytes, *session_id)
            }
            _ => false,
        };
        let target = decide_supervisor_target(
            manual_stop,
            active_console,
            &probe,
            binding.as_ref(),
            owner_in_other,
        );

        let mut transient_fast_wait = false;
        let cancel_ev = Some(signals.stop_event.as_ref());
        match &target {
            SupervisorTarget::Standdown => {
                shutdown_all(&mut helper, &mut agent, &auth, cancel_ev);
            }
            SupervisorTarget::NoConsole | SupervisorTarget::PreLoginStandby => {
                // 停掉 desktop-helper 与任何登录前代理；但若受管用户态代理所属用户仍在某会话登录（如控制台→RDP 接管），
                // 严禁误杀其活跃 RDP 代理，改为解绑句柄保持原代理在线。
                stop_helper_gracefully(&mut helper, cancel_ev);
                stop_or_detach_agent_for_session_loss(&mut agent, &auth, cancel_ev);
            }
            SupervisorTarget::TransientHold { session_id } => {
                // 保持同会话既有子进程，跨会话遗留按相同 RDP 保护规则清理/解绑，500ms 后重查
                if helper.as_ref().is_some_and(|h| h.session_id != *session_id) {
                    stop_helper_gracefully(&mut helper, cancel_ev);
                }
                if agent
                    .as_ref()
                    .is_some_and(|a| a.session_id() != *session_id)
                {
                    stop_or_detach_agent_for_session_loss(&mut agent, &auth, cancel_ev);
                }
                transient_fast_wait = true;
            }
            SupervisorTarget::PreLoginActive { session_id } => {
                let sid = *session_id;
                if helper.as_ref().is_some_and(|h| h.session_id != sid) {
                    stop_helper_gracefully(&mut helper, cancel_ev);
                    helper_backoff.trigger_fast_window(now);
                }
                // 若当前槽位是旧会话或用户态代理（注销回登录界面），先优雅停妥再启登录前代理
                let need_stop_agent = match agent.as_ref() {
                    Some(AgentSlot::PreLogin(c)) => c.session_id != sid,
                    Some(AgentSlot::User(_)) => true,
                    None => false,
                };
                if need_stop_agent {
                    // 绑定机主从控制台注销回登录界面：发 SessionSwitching 让主控自动重连回登录页；他人注销发 Normal
                    let switching = match (&agent, binding.as_ref()) {
                        (Some(AgentSlot::User(u)), Some(b)) => u.user_sid == b.owner_sid_bytes,
                        _ => false,
                    };
                    stop_agent_slot(&mut agent, switching, &auth, cancel_ev);
                    agent_backoff.trigger_fast_window(now);
                }

                ensure_helper_running(
                    sid,
                    &mut helper,
                    &mut helper_backoff,
                    &signals.stop_event,
                    now,
                );
                if agent.is_none()
                    && agent_backoff.can_spawn(now)
                    && !signals.stop_event.is_signaled()
                {
                    match spawn_prelogin_agent(sid) {
                        Ok(child) => {
                            tracing::info!(
                                "[rc-daemon] 已在 Session {sid} 拉起登录前受限代理 {AGENT_EXE}"
                            );
                            agent = Some(AgentSlot::PreLogin(child));
                            agent_backoff.record_spawned();
                        }
                        Err(err) => {
                            tracing::warn!(
                                "[rc-daemon] 拉起 Session {sid} 登录前受限代理失败：{err}"
                            );
                            agent_backoff.record_exit_or_failure(now, None);
                        }
                    }
                }
            }
            SupervisorTarget::UserSession {
                session_id,
                user_sid,
                is_owner_or_unbound,
            } => {
                let sid = *session_id;
                if helper.as_ref().is_some_and(|h| h.session_id != sid) {
                    stop_helper_gracefully(&mut helper, cancel_ev);
                    helper_backoff.trigger_fast_window(now);
                }
                let need_stop_agent = match agent.as_ref() {
                    Some(AgentSlot::PreLogin(_)) => true,
                    Some(AgentSlot::User(u)) => u.session_id != sid || u.user_sid != *user_sid,
                    None => false,
                };
                if need_stop_agent {
                    let switching = match agent.as_ref() {
                        // PreLogin -> 机主登录/未绑定：SessionSwitching 无缝自动重连；异用户登录：Normal 严禁自动重连他人桌面
                        Some(AgentSlot::PreLogin(_)) => *is_owner_or_unbound,
                        // 快速用户切换：仅同用户跨会话发 SessionSwitching，异用户发 Normal
                        Some(AgentSlot::User(u)) => u.user_sid == *user_sid,
                        None => false,
                    };
                    stop_agent_slot(&mut agent, switching, &auth, cancel_ev);
                    // 关键：阶段交接立即清零退避，0 延迟拉起用户态代理
                    agent_backoff.trigger_fast_window(now);
                }

                ensure_helper_running(
                    sid,
                    &mut helper,
                    &mut helper_backoff,
                    &signals.stop_event,
                    now,
                );
                if agent.is_none()
                    && agent_backoff.can_spawn(now)
                    && !signals.stop_event.is_signaled()
                {
                    // 先安全探测并优雅切换同会话已运行的非受管便携版代理，防撞互斥量秒退死循环
                    takeover_unmanaged_portable_agent(sid, &signals.stop_event);
                    if !signals.stop_event.is_signaled() {
                        match spawn_user_agent(sid, user_sid.clone()) {
                            Ok(child) => {
                                tracing::info!(
                                    "[rc-daemon] 已在 Session {sid} 拉起用户态常驻代理 {AGENT_EXE}"
                                );
                                agent = Some(AgentSlot::User(child));
                                agent_backoff.record_spawned();
                            }
                            Err(err) => {
                                tracing::debug!(
                                    "[rc-daemon] 拉起 Session {sid} {AGENT_EXE} 暂缓：{err}"
                                );
                                agent_backoff.record_exit_or_failure(now, None);
                            }
                        }
                    }
                }
            }
        }

        // 4. 更新共享状态快照（< 1us）
        let prelogin_healthy = matches!(agent.as_ref(), Some(AgentSlot::PreLogin(c)) if process_is_alive(c.process.0))
            && helper
                .as_ref()
                .is_some_and(|h| process_is_alive(h.process.0));
        handle.update_status(target.mode_str(), prelogin_healthy);

        // 5. 事件驱动等待（stop_event / wake_event / helper / agent 任一触发立即醒来）
        let mut wait_dur = if transient_fast_wait {
            FAST_RETRY_INTERVAL
        } else {
            STEADY_POLL_INTERVAL
        };
        let after = Instant::now();
        if let Some(d) = helper_backoff.wait_duration(after) {
            wait_dur = wait_dur.min(d);
        }
        if let Some(d) = agent_backoff.wait_duration(after) {
            wait_dur = wait_dur.min(d);
        }
        let wait_ms = (wait_dur.as_millis().min(u128::from(u32::MAX - 1)) as u32).max(50);

        let mut wait_handles = [HANDLE::default(); 4];
        wait_handles[0] = signals.stop_event.raw();
        wait_handles[1] = signals.wake_event.raw();
        let mut count = 2usize;
        if let Some(h) = helper.as_ref() {
            wait_handles[count] = h.process.0;
            count += 1;
        }
        if let Some(a) = agent.as_ref() {
            wait_handles[count] = a.process_handle();
            count += 1;
        }
        let waited = unsafe { WaitForMultipleObjects(&wait_handles[..count], false, wait_ms) };
        if waited == WAIT_OBJECT_0 {
            drain_commands_on_shutdown(&cmd_rx);
            shutdown_all(&mut helper, &mut agent, &auth, None);
            return;
        }
    }
}

fn drain_pending_commands(
    cmd_rx: &Receiver<SupervisorCmd>,
    agent: &mut Option<AgentSlot>,
    agent_backoff: &mut RestartBackoff,
    auth: &DaemonAuthService,
    stop_event: &OwnedEvent,
) {
    loop {
        if stop_event.is_signaled() {
            break;
        }
        match cmd_rx.try_recv() {
            Ok(SupervisorCmd::StopPrelogin {
                session_switching,
                reply,
            }) => {
                if matches!(agent.as_ref(), Some(AgentSlot::PreLogin(_))) {
                    stop_agent_slot(agent, session_switching, auth, Some(stop_event));
                    agent_backoff.trigger_fast_window(Instant::now());
                }
                let _ = reply.try_send(());
            }
            Ok(SupervisorCmd::EnsureUserAgent) => {
                agent_backoff.trigger_fast_window(Instant::now());
            }
            Ok(SupervisorCmd::NotifyPreloginReloadConfig) => {
                if let Some(AgentSlot::PreLogin(c)) = agent.as_ref() {
                    if let Err(err) = call_prelogin_control_pipe(
                        c.session_id,
                        &PreloginControlRequest::ReloadConfig,
                        NOTIFY_PRELOGIN_TIMEOUT_MS,
                        Some(stop_event),
                    ) {
                        tracing::debug!("[rc-daemon] 通知登录前代理重载偏好失败：{err}");
                    }
                }
            }
            Ok(SupervisorCmd::NotifyCertRenewed) => match agent.as_ref() {
                Some(AgentSlot::PreLogin(c)) => {
                    if let Err(err) = call_prelogin_control_pipe(
                        c.session_id,
                        &PreloginControlRequest::CertRenewed,
                        NOTIFY_PRELOGIN_TIMEOUT_MS,
                        Some(stop_event),
                    ) {
                        tracing::debug!("[rc-daemon] 通知登录前代理热刷证书失败：{err}");
                    }
                }
                Some(AgentSlot::User(c)) => {
                    let binding = auth.prelogin_binding_snapshot();
                    if should_notify_user_agent_cert_renewed(binding.as_ref(), &c.user_sid) {
                        if let Err(err) =
                            notify_user_agent_cert_renewed(c.session_id, Some(stop_event))
                        {
                            tracing::debug!(
                                "[rc-daemon] 通知用户态代理(session={})热刷证书失败：{err}",
                                c.session_id
                            );
                        }
                    }
                }
                None => {}
            },
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
        }
    }
}

/// 判定是否应向当前受管用户态代理推送证书续签热刷通知：
/// 仅当守护服务已绑定且活动用户会话 SID 与绑定机主 SID 精确一致时放行，
/// 严禁向多用户场景下的非绑定用户（`BoundOtherUser` 独立模式代理）误推。
pub(crate) fn should_notify_user_agent_cert_renewed(
    binding: Option<&PreloginBindingSnapshot>,
    session_user_sid: &[u8],
) -> bool {
    !session_user_sid.is_empty()
        && binding.is_some_and(|b| b.owner_sid_bytes.as_slice() == session_user_sid)
}

fn drain_commands_on_shutdown(cmd_rx: &Receiver<SupervisorCmd>) {
    while let Ok(cmd) = cmd_rx.try_recv() {
        if let SupervisorCmd::StopPrelogin { reply, .. } = cmd {
            drop(reply);
        }
    }
}

fn reap_dead_children(
    helper: &mut Option<HelperChild>,
    agent: &mut Option<AgentSlot>,
    helper_backoff: &mut RestartBackoff,
    agent_backoff: &mut RestartBackoff,
    now: Instant,
) {
    if let Some(slot) = agent.as_ref() {
        if !process_is_alive(slot.process_handle()) {
            let uptime = slot.started_at().elapsed();
            let sid = slot.session_id();
            let kind = match slot {
                AgentSlot::PreLogin(_) => "登录前代理",
                AgentSlot::User(_) => "用户态代理",
            };
            tracing::warn!(
                "[rc-daemon] {kind}(session={sid}) 已退出（存活 {} s）",
                uptime.as_secs()
            );
            *agent = None;
            agent_backoff.record_exit_or_failure(now, Some(uptime));
        }
    }
    if let Some(child) = helper.as_ref() {
        if !process_is_alive(child.process.0) {
            let uptime = child.started_at.elapsed();
            let sid = child.session_id;
            tracing::warn!(
                "[rc-daemon] desktop-helper(session={sid}) 已退出（存活 {} s）",
                uptime.as_secs()
            );
            *helper = None;
            helper_backoff.record_exit_or_failure(now, Some(uptime));
        }
    }
}

fn ensure_helper_running(
    session_id: u32,
    helper: &mut Option<HelperChild>,
    helper_backoff: &mut RestartBackoff,
    stop_event: &OwnedEvent,
    now: Instant,
) {
    if stop_event.is_signaled() {
        return;
    }
    if helper.is_none() && helper_backoff.can_spawn(now) {
        match spawn_desktop_helper(session_id) {
            Ok(child) => {
                tracing::info!("[rc-daemon] 已在 Session {session_id} 拉起 desktop-helper");
                *helper = Some(child);
                helper_backoff.record_spawned();
            }
            Err(err) => {
                tracing::warn!("[rc-daemon] 拉起 Session {session_id} desktop-helper 失败：{err}");
                helper_backoff.record_exit_or_failure(now, None);
            }
        }
    }
}

fn stop_or_detach_agent_for_session_loss(
    agent: &mut Option<AgentSlot>,
    auth: &DaemonAuthService,
    cancel_event: Option<&OwnedEvent>,
) {
    match agent.as_ref() {
        Some(AgentSlot::PreLogin(_)) => {
            stop_agent_slot(agent, false, auth, cancel_event);
        }
        Some(AgentSlot::User(u)) => {
            if is_sid_logged_in_other_session(&u.user_sid, u32::MAX) {
                tracing::info!(
                    "[rc-daemon] 会话 {} 用户仍在其他/RDP 会话登录中，保留其用户态代理不强停",
                    u.session_id
                );
                // 仅解绑监管跟踪句柄，不杀进程；待切回物理控制台时由 takeover_unmanaged_portable_agent 平滑接管
                *agent = None;
            } else {
                stop_agent_slot(agent, false, auth, cancel_event);
            }
        }
        None => {}
    }
}

fn stop_agent_slot(
    slot: &mut Option<AgentSlot>,
    session_switching: bool,
    auth: &DaemonAuthService,
    cancel_event: Option<&OwnedEvent>,
) {
    let Some(child) = slot.take() else {
        return;
    };
    match child {
        AgentSlot::PreLogin(c) => {
            stop_prelogin_agent_gracefully(c, session_switching, auth, cancel_event);
        }
        AgentSlot::User(c) => {
            stop_user_agent_gracefully(c, session_switching, cancel_event);
        }
    }
}

fn shutdown_all(
    helper: &mut Option<HelperChild>,
    agent: &mut Option<AgentSlot>,
    auth: &DaemonAuthService,
    cancel_event: Option<&OwnedEvent>,
) {
    // 先停代理（对 PreLogin 先置 PreloginRevoked 再停），再优雅回收 desktop-helper
    stop_agent_slot(agent, false, auth, cancel_event);
    stop_helper_gracefully(helper, cancel_event);
}

#[cfg(test)]
#[path = "supervisor_tests.rs"]
mod tests;
