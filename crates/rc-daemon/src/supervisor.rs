//! Session 0 事件驱动双子进程监管（`rc-host-agent.exe` 普通用户态 + Session N `desktop-helper` LocalSystem）。
//!
//! 关键并发与生命周期不变量：
//! - 通过 `stop_event` + `wake_event` 内核 Event 实时响应 `STOP` / `SHUTDOWN` / `SESSIONCHANGE` /
//!   `Standdown` / `Resume`，零 5 秒盲等；
//! - `rc-host-agent.exe` 强制在 `CreateEnvironmentBlock` 成功时才启动，**绝不传 `None` 继承 `SYSTEM` 环境**，
//!   并在快速用户切换时先回收旧会话进程；
//! - `desktop-helper` 使用 `DuplicateTokenEx(TokenPrimary)` + `SetTokenInformation(TokenSessionId, S)` +
//!   `CREATE_SUSPENDED` → `AssignProcessToJobObject(KILL_ON_JOB_CLOSE)` → `ResumeThread` 启动，
//!   退出时通过 `SYSTEM+BA` 专用 DACL 的具名停止 Event 实现 `< 50 ms` 优雅停机；
//! - 开机或 `WTS_CONSOLE_CONNECT` / `WTS_SESSION_LOGON` 后 30 秒内使用 500 ms 短重试，
//!   稳态崩溃采用 `1 → 2 → 5 → 15 s` 退避（存活 `>= 30 s` 清零退避）。

#![allow(unsafe_code)] // Win32 进程 / 令牌 / JobObject / WTS FFI 边界

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, STILL_ACTIVE, WAIT_OBJECT_0};
use windows::Win32::Security::{
    DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TokenPrimary, TokenSessionId,
    TOKEN_ALL_ACCESS,
};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::RemoteDesktop::WTSQueryUserToken;
use windows::Win32::System::Threading::{
    CreateEventW, CreateProcessAsUserW, GetCurrentProcess, GetExitCodeProcess, OpenProcessToken,
    ResumeThread, TerminateProcess, WaitForMultipleObjects, WaitForSingleObject, CREATE_NO_WINDOW,
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, PROCESS_INFORMATION, STARTUPINFOW,
};

use rc_appcore::named_pipe::{encode_wide, OwnedEvent, PipeSecurity};
use rc_win32core::token::active_console_session_id;

use crate::security::SYSTEM_ADMIN_ONLY_SDDL;

/// 稳态常规巡检周期（Event 唤醒为主，仅作兜底健康检查）。
const STEADY_POLL_INTERVAL: Duration = Duration::from_secs(5);
/// 开机 / 会话登录连接后快速重试窗口时长。
const FAST_RETRY_WINDOW: Duration = Duration::from_secs(30);
/// 快速重试窗口内的重试间隔。
const FAST_RETRY_INTERVAL: Duration = Duration::from_millis(500);
/// 子进程持续存活超过该阈值后，认为运行健康并清零崩溃退避阶梯。
const HEALTHY_UPTIME_RESET: Duration = Duration::from_secs(30);
/// 优雅停止 `desktop-helper` 的最长等待时间，超时后强杀。
const HELPER_GRACEFUL_STOP_MS: u32 = 1_500;
/// 稳态崩溃退避阶梯（秒）。
const STEADY_BACKOFF_SECS: [u64; 4] = [1, 2, 5, 15];

/// 与 `rc-daemon.exe` 同目录的普通用户后台被控进程名。
pub const AGENT_EXE: &str = rc_appcore::agent_ipc::AGENT_EXE;

/// 生成指定会话的 `desktop-helper` 具名停止 Event 路径（`SYSTEM+BA` DACL）。
pub fn helper_stop_event_name(session_id: u32) -> String {
    format!(r"Global\RabbitControlDesktopHelperStop-s{session_id}")
}

/// 生成指定会话的 `desktop-helper` 单实例具名互斥量路径（`SYSTEM+BA` DACL）。
pub fn helper_mutex_name(session_id: u32) -> String {
    format!(r"Global\RabbitControlDesktopHelper-s{session_id}")
}

/// 进程/Job 句柄 RAII。
struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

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

    /// 收到登录/连接/恢复提示：开启 30 秒快速重试窗口并立即允许重试。
    pub(crate) fn trigger_fast_window(&mut self, now: Instant) {
        self.fast_retry_until = now + FAST_RETRY_WINDOW;
        self.consecutive_failures = 0;
        self.next_retry_at = None;
    }

    /// 当前时刻是否允许拉起子进程。
    pub(crate) fn can_spawn(&self, now: Instant) -> bool {
        self.next_retry_at.is_none_or(|t| now >= t)
    }

    /// 距离下次允许拉起还需等待的时间（`None` 表示可立即尝试）。
    pub(crate) fn wait_duration(&self, now: Instant) -> Option<Duration> {
        self.next_retry_at
            .and_then(|t| t.checked_duration_since(now))
            .filter(|d| !d.is_zero())
    }

    /// 子进程刚退出或拉起失败：按存活时长与快速窗口计算下次重试时刻。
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

    /// 拉起成功：清除等待时刻（连续失败次数待存活 `>= 30 s` 后清零）。
    pub(crate) fn record_spawned(&mut self) {
        self.next_retry_at = None;
    }
}

/// 受管的普通用户态 `rc-host-agent.exe` 子进程。
struct AgentChild {
    session_id: u32,
    process: OwnedHandle,
    started_at: Instant,
}

/// 受管的 Session N `LocalSystem` `rc-daemon.exe desktop-helper` 子进程。
struct HelperChild {
    session_id: u32,
    process: OwnedHandle,
    _job: OwnedHandle,
    stop_event: OwnedEvent,
    started_at: Instant,
}

/// 跨线程监管唤醒控制（供 SCM `control_handler` 与 IPC `Standdown`/`Resume` 共享）。
pub struct SupervisorSignals {
    /// 服务停机事件（置位后监管循环立即回收双子进程并退出）。
    pub stop_event: Arc<OwnedEvent>,
    /// 立即巡检唤醒事件（`SESSIONCHANGE` / `Standdown` / `Resume` 时置位）。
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

/// 事件驱动会话监管主循环（运行在 `rc-daemon-supervisor` 专用线程）。
pub fn run_supervisor_loop(signals: Arc<SupervisorSignals>) {
    let mut agent: Option<AgentChild> = None;
    let mut helper: Option<HelperChild> = None;
    let now = Instant::now();
    let mut agent_backoff = RestartBackoff::new(now);
    let mut helper_backoff = RestartBackoff::new(now);

    loop {
        if signals.stop_event.is_signaled() {
            shutdown_children(&mut helper, &mut agent);
            return;
        }
        // 消费唤醒信号（先 reset 再评估，避免漏唤醒竞态）
        signals.wake_event.reset();
        let now = Instant::now();
        if signals.fast_retry_hint.swap(false, Ordering::AcqRel) {
            agent_backoff.trigger_fast_window(now);
            helper_backoff.trigger_fast_window(now);
        }

        let manual_stop = signals.standdown.load(Ordering::SeqCst);
        let active_session = active_console_session_id();

        if manual_stop || active_session.is_none() {
            // 用户主动「整体退出」或当前无活跃控制台会话：立即回收全部受管子进程
            shutdown_children(&mut helper, &mut agent);
        } else if let Some(session_id) = active_session {
            // 快速用户切换：会话号变化时先清理旧会话子进程
            if agent.as_ref().is_some_and(|c| c.session_id != session_id) {
                terminate_agent(&mut agent);
                agent_backoff.trigger_fast_window(now);
            }
            if helper.as_ref().is_some_and(|c| c.session_id != session_id) {
                stop_helper_gracefully(&mut helper);
                helper_backoff.trigger_fast_window(now);
            }

            // 回收已退出的子进程并更新退避
            if let Some(child) = agent.as_ref() {
                if !process_is_alive(child.process.0) {
                    let uptime = child.started_at.elapsed();
                    agent = None;
                    agent_backoff.record_exit_or_failure(now, Some(uptime));
                }
            }
            if let Some(child) = helper.as_ref() {
                if !process_is_alive(child.process.0) {
                    let uptime = child.started_at.elapsed();
                    tracing::warn!(
                        "[rc-daemon] desktop-helper(session={session_id}) 已退出（存活 {} s）",
                        uptime.as_secs()
                    );
                    helper = None;
                    helper_backoff.record_exit_or_failure(now, Some(uptime));
                }
            }

            // 仅在活动控制台会话已有交互登录用户（WTSQueryUserToken 成功）时拉起两个子进程
            if has_logged_in_user_token(session_id) {
                if helper.is_none() && helper_backoff.can_spawn(now) {
                    match spawn_desktop_helper(session_id) {
                        Ok(child) => {
                            tracing::info!(
                                "[rc-daemon] 已在 Session {session_id} 拉起 desktop-helper"
                            );
                            helper = Some(child);
                            helper_backoff.record_spawned();
                        }
                        Err(err) => {
                            tracing::warn!(
                                "[rc-daemon] 拉起 Session {session_id} desktop-helper 失败：{err}"
                            );
                            helper_backoff.record_exit_or_failure(now, None);
                        }
                    }
                }
                if agent.is_none() && agent_backoff.can_spawn(now) {
                    match spawn_user_agent(session_id) {
                        Ok(child) => {
                            tracing::info!(
                                "[rc-daemon] 已在 Session {session_id} 拉起 {AGENT_EXE}"
                            );
                            agent = Some(child);
                            agent_backoff.record_spawned();
                        }
                        Err(err) => {
                            tracing::debug!(
                                "[rc-daemon] 拉起 Session {session_id} {AGENT_EXE} 暂缓：{err}"
                            );
                            agent_backoff.record_exit_or_failure(now, None);
                        }
                    }
                }
            }
        }

        // 计算下一次唤醒超时：优先取退避到期时间，并监听子进程退出句柄以毫秒级感知崩溃
        let mut wait_dur = STEADY_POLL_INTERVAL;
        if let Some(d) = helper_backoff.wait_duration(Instant::now()) {
            wait_dur = wait_dur.min(d);
        }
        if let Some(d) = agent_backoff.wait_duration(Instant::now()) {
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
            wait_handles[count] = a.process.0;
            count += 1;
        }
        let waited = unsafe { WaitForMultipleObjects(&wait_handles[..count], false, wait_ms) };
        if waited == WAIT_OBJECT_0 {
            shutdown_children(&mut helper, &mut agent);
            return;
        }
    }
}

fn shutdown_children(helper: &mut Option<HelperChild>, agent: &mut Option<AgentChild>) {
    stop_helper_gracefully(helper);
    terminate_agent(agent);
}

fn process_is_alive(handle: HANDLE) -> bool {
    let mut code = 0u32;
    unsafe { GetExitCodeProcess(handle, &mut code).is_ok() && code == STILL_ACTIVE.0 as u32 }
}

fn has_logged_in_user_token(session_id: u32) -> bool {
    let mut token = HANDLE::default();
    if unsafe { WTSQueryUserToken(session_id, &mut token) }.is_ok() {
        let _guard = OwnedHandle(token);
        true
    } else {
        false
    }
}

fn terminate_agent(slot: &mut Option<AgentChild>) {
    if let Some(child) = slot.take() {
        if process_is_alive(child.process.0) {
            unsafe {
                let _ = TerminateProcess(child.process.0, 0);
            }
        }
    }
}

fn stop_helper_gracefully(slot: &mut Option<HelperChild>) {
    if let Some(child) = slot.take() {
        child.stop_event.set();
        if process_is_alive(child.process.0) {
            let waited = unsafe { WaitForSingleObject(child.process.0, HELPER_GRACEFUL_STOP_MS) };
            if waited != WAIT_OBJECT_0 && process_is_alive(child.process.0) {
                tracing::warn!(
                    "[rc-daemon] desktop-helper(session={}) 优雅退出超时，执行强杀",
                    child.session_id
                );
                unsafe {
                    let _ = TerminateProcess(child.process.0, 0);
                }
            }
        }
        // drop(child) 自动关闭 _job（KILL_ON_JOB_CLOSE）与 process / stop_event 句柄
    }
}

/// 以当前登录用户的标准权限拉起 `rc-host-agent.exe`（`CreateEnvironmentBlock` 失败则绝不启动）。
fn spawn_user_agent(session_id: u32) -> Result<AgentChild, String> {
    let exe_path = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(AGENT_EXE)))
        .filter(|p| p.exists())
        .ok_or_else(|| format!("未找到同目录 {AGENT_EXE}"))?;

    let mut token_raw = HANDLE::default();
    unsafe { WTSQueryUserToken(session_id, &mut token_raw) }
        .map_err(|e| format!("WTSQueryUserToken({session_id}) 失败：{e}"))?;
    let token = OwnedHandle(token_raw);

    let mut env = std::ptr::null_mut();
    // 硬性安全门禁：CreateEnvironmentBlock 失败时严禁传 None 继承 LocalSystem 环境！
    unsafe { CreateEnvironmentBlock(&mut env, token.0, false) }
        .map_err(|e| format!("CreateEnvironmentBlock 失败，拒绝继承 SYSTEM 环境：{e}"))?;

    let mut command = encode_wide(&format!("\"{}\"", exe_path.display()));
    let mut desktop = encode_wide(r"winsta0\default");
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop.as_mut_ptr()),
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    let created = unsafe {
        CreateProcessAsUserW(
            token.0,
            PCWSTR::null(),
            PWSTR(command.as_mut_ptr()),
            None,
            None,
            false,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            Some(env),
            None,
            &startup,
            &mut pi,
        )
    };
    unsafe {
        let _ = DestroyEnvironmentBlock(env);
    }
    created.map_err(|e| format!("CreateProcessAsUserW({AGENT_EXE}) 失败：{e}"))?;
    unsafe {
        let _ = CloseHandle(pi.hThread);
    }
    Ok(AgentChild {
        session_id,
        process: OwnedHandle(pi.hProcess),
        started_at: Instant::now(),
    })
}

/// 在 Session S 中以 `LocalSystem` 启动受 Job Object 约束的极简无状态 `desktop-helper`。
fn spawn_desktop_helper(session_id: u32) -> Result<HelperChild, String> {
    let exe_path = std::env::current_exe().map_err(|e| format!("定位 rc-daemon.exe 失败：{e}"))?;

    // 1. 创建/打开 SYSTEM+BA 专用 DACL 具名停止 Event，并重置为无信号态
    let sec = PipeSecurity::from_sddl(SYSTEM_ADMIN_ONLY_SDDL)
        .map_err(|e| format!("构造停止事件 SDDL 失败：{e}"))?;
    let sa = sec.attributes();
    let stop_name = encode_wide(&helper_stop_event_name(session_id));
    let stop_raw = unsafe { CreateEventW(Some(&sa), true, false, PCWSTR(stop_name.as_ptr())) }
        .map_err(|e| format!("创建停止事件失败：{e}"))?;
    let stop_event =
        OwnedEvent::from_raw(stop_raw).ok_or_else(|| "CreateEventW 返回无效句柄".to_string())?;
    stop_event.reset();

    // 2. 创建 KILL_ON_JOB_CLOSE Job Object，确保 daemon 意外退出时子进程自动回收
    let job_raw = unsafe { CreateJobObjectW(None, PCWSTR::null()) }
        .map_err(|e| format!("CreateJobObjectW 失败：{e}"))?;
    let job = OwnedHandle(job_raw);
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    }
    .map_err(|e| format!("SetInformationJobObject 失败：{e}"))?;

    // 3. 复制本服务 LocalSystem 主令牌并设置 TokenSessionId = session_id
    let mut self_tok_raw = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut self_tok_raw) }
        .map_err(|e| format!("OpenProcessToken(self) 失败：{e}"))?;
    let self_tok = OwnedHandle(self_tok_raw);

    let mut dup_tok_raw = HANDLE::default();
    unsafe {
        DuplicateTokenEx(
            self_tok.0,
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut dup_tok_raw,
        )
    }
    .map_err(|e| format!("DuplicateTokenEx 失败：{e}"))?;
    let dup_tok = OwnedHandle(dup_tok_raw);

    unsafe {
        SetTokenInformation(
            dup_tok.0,
            TokenSessionId,
            (&session_id as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    }
    .map_err(|e| format!("SetTokenInformation(TokenSessionId={session_id}) 失败：{e}"))?;

    // 4. 创建环境块并以 CREATE_SUSPENDED 启动，绑定 Job 后再 ResumeThread（消除未绑定窗口）
    let mut env = std::ptr::null_mut();
    unsafe { CreateEnvironmentBlock(&mut env, dup_tok.0, false) }
        .map_err(|e| format!("CreateEnvironmentBlock(helper) 失败：{e}"))?;

    let mut command = encode_wide(&format!(
        "\"{}\" desktop-helper --session {session_id}",
        exe_path.display()
    ));
    let mut desktop = encode_wide(r"winsta0\default");
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop.as_mut_ptr()),
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    let created = unsafe {
        CreateProcessAsUserW(
            dup_tok.0,
            PCWSTR::null(),
            PWSTR(command.as_mut_ptr()),
            None,
            None,
            false,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED,
            Some(env),
            None,
            &startup,
            &mut pi,
        )
    };
    unsafe {
        let _ = DestroyEnvironmentBlock(env);
    }
    created.map_err(|e| format!("CreateProcessAsUserW(desktop-helper) 失败：{e}"))?;

    let proc_guard = OwnedHandle(pi.hProcess);
    let thread_guard = OwnedHandle(pi.hThread);
    if let Err(err) = unsafe { AssignProcessToJobObject(job.0, proc_guard.0) } {
        unsafe {
            let _ = TerminateProcess(proc_guard.0, 1);
        }
        return Err(format!("AssignProcessToJobObject 失败：{err}"));
    }
    if unsafe { ResumeThread(thread_guard.0) } == u32::MAX {
        unsafe {
            let _ = TerminateProcess(proc_guard.0, 1);
        }
        return Err("ResumeThread(desktop-helper) 失败".to_string());
    }
    drop(thread_guard);

    Ok(HelperChild {
        session_id,
        process: proc_guard,
        _job: job,
        stop_event,
        started_at: Instant::now(),
    })
}

#[cfg(test)]
#[path = "supervisor_tests.rs"]
mod tests;
