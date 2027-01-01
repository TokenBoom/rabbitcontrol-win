//! Session 0 监管子进程拉起与优雅停机 Win32 FFI 边界模块。
//!
//! 安全性与并发不变量：
//! - `spawn_user_agent` 强制在 `CreateEnvironmentBlock` 成功时才启动，绝不继承 `SYSTEM` 环境；
//! - `spawn_prelogin_agent` 复制 `LocalSystem` 令牌后先设 `TokenSessionId = S`，再经
//!   `strip_token_privileges_except_change_notify` 逐项移除除 `SeChangeNotifyPrivilege` 外的全部特权，
//!   使用纯最小化安全环境块（绝不引用 `%USERPROFILE%`）、`lpDesktop = winsta0\default`、
//!   `CREATE_SUSPENDED` → `AssignProcessToJobObject(KILL_ON_JOB_CLOSE)` → `ResumeThread`；
//! - 跨权限连接用户态管道（`takeover_unmanaged_portable_agent` / `stop_user_agent_gracefully`）统一经
//!   `agent_ipc::call_pipe_from_system`（`SQOS=IDENTIFICATION` + `GetNamedPipeServerProcessId` 同目录校验）；
//! - 全部等待均支持 `stop_event` 毫秒级打断，绝不卡死 SCM 停服。

#![allow(unsafe_code)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use rc_appcore::agent_ipc::{self, AgentIpcError, Request as AgentRequest};
use rc_appcore::daemon_ipc::{
    prelogin_pipe_name, prelogin_revoked_event_name, PreloginControlRequest,
    PreloginControlResponse,
};
use rc_appcore::named_pipe::{
    encode_wide, round_trip_with_options_cancellable, OwnedEvent, PipeSecurity,
    MAX_MESSAGE_FRAME_BYTES,
};
use rc_win32core::session_probe::{
    strip_token_privileges_except_change_notify, verify_pipe_server_same_dir,
};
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

use crate::auth_service::DaemonAuthService;
use crate::registry;
use crate::security::SYSTEM_ADMIN_ONLY_SDDL;

/// 与 `rc-daemon.exe` 同目录的后台被控进程名。
pub const AGENT_EXE: &str = rc_appcore::agent_ipc::AGENT_EXE;
/// 优雅停止 `desktop-helper` 的最长等待时间（毫秒）。
const HELPER_GRACEFUL_STOP_MS: u32 = 1_500;
/// 优雅停止登录前/用户态代理的最长等待时间（毫秒）。
const AGENT_GRACEFUL_STOP_MS: u32 = 2_500;
/// 跨管道发送优雅停机/配置刷新指令的 I/O 超时（毫秒）。
const CTRL_IPC_TIMEOUT_MS: u32 = 1_000;
/// 强制结束进程后等待内核完成句柄/互斥量回收的最长时间（毫秒）。
const POST_TERMINATE_WAIT_MS: u32 = 1_000;
/// 便携代理优雅接管等待旧管道消失的最大时长（毫秒）。
const PORTABLE_TAKEOVER_WAIT_MS: u64 = 2_000;

/// 生成指定会话的 `desktop-helper` 具名停止 Event 路径（`SYSTEM+BA` DACL）。
pub fn helper_stop_event_name(session_id: u32) -> String {
    format!(r"Global\RabbitControlDesktopHelperStop-s{session_id}")
}

/// 生成指定会话的 `desktop-helper` 单实例具名互斥量路径（`SYSTEM+BA` DACL）。
pub fn helper_mutex_name(session_id: u32) -> String {
    format!(r"Global\RabbitControlDesktopHelper-s{session_id}")
}

/// 进程/Job 句柄 RAII。
pub(crate) struct OwnedHandle(pub(crate) HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// 受管的普通用户态 `rc-host-agent.exe` 子进程。
pub(crate) struct UserAgentChild {
    pub(crate) session_id: u32,
    pub(crate) user_sid: Vec<u8>,
    pub(crate) process: OwnedHandle,
    pub(crate) started_at: Instant,
}

/// 受管的登录前受限 `rc-host-agent.exe --prelogin --session S` 子进程。
pub(crate) struct PreLoginAgentChild {
    pub(crate) session_id: u32,
    pub(crate) process: OwnedHandle,
    pub(crate) _job: OwnedHandle,
    pub(crate) revoked_event: OwnedEvent,
    pub(crate) started_at: Instant,
}

/// 互斥的代理子进程槽位（任何时刻至多存在一个：登录前或用户态）。
pub(crate) enum AgentSlot {
    PreLogin(PreLoginAgentChild),
    User(UserAgentChild),
}

impl AgentSlot {
    pub(crate) fn session_id(&self) -> u32 {
        match self {
            AgentSlot::PreLogin(c) => c.session_id,
            AgentSlot::User(c) => c.session_id,
        }
    }

    pub(crate) fn process_handle(&self) -> HANDLE {
        match self {
            AgentSlot::PreLogin(c) => c.process.0,
            AgentSlot::User(c) => c.process.0,
        }
    }

    pub(crate) fn started_at(&self) -> Instant {
        match self {
            AgentSlot::PreLogin(c) => c.started_at,
            AgentSlot::User(c) => c.started_at,
        }
    }
}

/// 受管的 Session N `LocalSystem` `rc-daemon.exe desktop-helper` 子进程。
pub(crate) struct HelperChild {
    pub(crate) session_id: u32,
    pub(crate) process: OwnedHandle,
    pub(crate) _job: OwnedHandle,
    pub(crate) stop_event: OwnedEvent,
    pub(crate) started_at: Instant,
}

pub(crate) fn process_is_alive(handle: HANDLE) -> bool {
    let mut code = 0u32;
    unsafe { GetExitCodeProcess(handle, &mut code).is_ok() && code == STILL_ACTIVE.0 as u32 }
}

/// 等待进程退出；`cancel_event` 为 `Some` 时支持即时打断，`None` 时（如服务退场 `shutdown_all`）完整给予有界优雅退出窗。
fn wait_process_exit_interruptible(
    proc_handle: HANDLE,
    cancel_event: Option<&OwnedEvent>,
    timeout_ms: u32,
) -> bool {
    if !process_is_alive(proc_handle) {
        return true;
    }
    if timeout_ms == 0 {
        return false;
    }
    let waited = match cancel_event {
        Some(ev) => {
            let handles = [proc_handle, ev.raw()];
            unsafe { WaitForMultipleObjects(&handles, false, timeout_ms) }
        }
        None => unsafe { WaitForSingleObject(proc_handle, timeout_ms) },
    };
    waited == WAIT_OBJECT_0 || !process_is_alive(proc_handle)
}

/// 强杀进程并同步等待内核完成句柄/互斥量/文件锁回收（防异步 `TerminateProcess` 遗留锁冲突）。
fn terminate_and_reap(proc_handle: HANDLE) {
    if process_is_alive(proc_handle) {
        unsafe {
            let _ = TerminateProcess(proc_handle, 0);
            let _ = WaitForSingleObject(proc_handle, POST_TERMINATE_WAIT_MS);
        }
    }
}

/// 向登录前代理控制管道发送指令（强制 `SQOS=IDENTIFICATION` + 服务端同目录 `rc-host-agent.exe` 校验 + 可取消总超时）。
pub(crate) fn call_prelogin_control_pipe(
    session_id: u32,
    req: &PreloginControlRequest,
    timeout_ms: u32,
    cancel_event: Option<&OwnedEvent>,
) -> Result<PreloginControlResponse, String> {
    let pipe = prelogin_pipe_name(session_id);
    let frame = serde_json::to_string(req).map_err(|e| format!("序列化登录前控制请求失败：{e}"))?;
    let verify = |h: HANDLE| verify_pipe_server_same_dir(h, &[AGENT_EXE]);
    let cancel_slice = cancel_event.map(|ev| [ev.raw()]);
    let cancel = cancel_slice.as_ref().map_or(&[][..], |a| &a[..]);
    let reply = round_trip_with_options_cancellable(
        &pipe,
        &frame,
        MAX_MESSAGE_FRAME_BYTES,
        timeout_ms,
        true,
        Some(&verify),
        cancel,
    )
    .map_err(|e| e.to_string())?;
    serde_json::from_str(&reply).map_err(|e| format!("解析登录前控制响应失败：{e}"))
}

/// 通知受管用户态代理非阻塞唤醒热刷 mTLS 设备证书（`SQOS=IDENTIFICATION` + 同目录服务端 PID 校验，不阻塞停服）。
pub(crate) fn notify_user_agent_cert_renewed(
    session_id: u32,
    cancel_event: Option<&OwnedEvent>,
) -> Result<(), String> {
    let pipe = agent_ipc::pipe_name_for_session(session_id);
    let cancel_slice = cancel_event.map(|ev| [ev.raw()]);
    let cancel = cancel_slice.as_ref().map_or(&[][..], |a| &a[..]);
    agent_ipc::call_pipe_from_system_cancellable(
        &pipe,
        &AgentRequest::RefreshDeviceCert,
        CTRL_IPC_TIMEOUT_MS,
        &[AGENT_EXE],
        cancel,
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// 优雅停止登录前代理（`GracefulStop` IPC 与进程等待共享单一 2.5s 总截止时间，超时强杀并等待句柄回收）：
/// 1) 置位 `Global\RabbitControlPreloginRevoked-s{S}`（令 `desktop-helper` 毫秒级熔断）；
/// 2) 持有 `PreloginStoppingGuard`（令在途 `ensure-access-token` 毫秒级返 `Stopping`）；
/// 3) 发送 `GracefulStop { session_switching }`；
/// 4) 在剩余总预算内等待退出，超时强杀 + `WaitForSingleObject` + Drop JobObject。
pub(crate) fn stop_prelogin_agent_gracefully(
    child: PreLoginAgentChild,
    session_switching: bool,
    auth: &DaemonAuthService,
    cancel_event: Option<&OwnedEvent>,
) {
    let sid = child.session_id;
    child.revoked_event.set();
    let _stopping_guard = auth.begin_prelogin_stopping();

    if process_is_alive(child.process.0) {
        let deadline = Instant::now() + Duration::from_millis(u64::from(AGENT_GRACEFUL_STOP_MS));
        let _ = call_prelogin_control_pipe(
            sid,
            &PreloginControlRequest::GracefulStop { session_switching },
            CTRL_IPC_TIMEOUT_MS,
            cancel_event,
        );
        let remaining_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(u128::from(AGENT_GRACEFUL_STOP_MS)) as u32;
        if !wait_process_exit_interruptible(child.process.0, cancel_event, remaining_ms)
            && process_is_alive(child.process.0)
        {
            tracing::warn!("[rc-daemon] 登录前代理(session={sid})优雅停机超时，执行强杀并回收 Job");
            terminate_and_reap(child.process.0);
        }
    }
    // drop(child) 关闭 _job（KILL_ON_JOB_CLOSE）、process 与 revoked_event
}

/// 优雅停止受管用户态代理（共享单一 2.5s 总截止时间，通过 `SQOS=IDENTIFICATION` + 服务端 PID 校验发送 `Shutdown`）。
pub(crate) fn stop_user_agent_gracefully(
    child: UserAgentChild,
    session_switching: bool,
    cancel_event: Option<&OwnedEvent>,
) {
    let sid = child.session_id;
    if process_is_alive(child.process.0) {
        let deadline = Instant::now() + Duration::from_millis(u64::from(AGENT_GRACEFUL_STOP_MS));
        let pipe = agent_ipc::pipe_name_for_session(sid);
        let cancel_slice = cancel_event.map(|ev| [ev.raw()]);
        let cancel = cancel_slice.as_ref().map_or(&[][..], |a| &a[..]);
        let _ = agent_ipc::call_pipe_from_system_cancellable(
            &pipe,
            &AgentRequest::Shutdown { session_switching },
            CTRL_IPC_TIMEOUT_MS,
            &[AGENT_EXE],
            cancel,
        );
        let remaining_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(u128::from(AGENT_GRACEFUL_STOP_MS)) as u32;
        if !wait_process_exit_interruptible(child.process.0, cancel_event, remaining_ms)
            && process_is_alive(child.process.0)
        {
            tracing::warn!("[rc-daemon] 用户态代理(session={sid})优雅停机超时，执行强杀");
            terminate_and_reap(child.process.0);
        }
    }
}

/// 优雅停止受管 `desktop-helper`。
pub(crate) fn stop_helper_gracefully(
    slot: &mut Option<HelperChild>,
    cancel_event: Option<&OwnedEvent>,
) {
    if let Some(child) = slot.take() {
        child.stop_event.set();
        if process_is_alive(child.process.0)
            && !wait_process_exit_interruptible(
                child.process.0,
                cancel_event,
                HELPER_GRACEFUL_STOP_MS,
            )
            && process_is_alive(child.process.0)
        {
            tracing::warn!(
                "[rc-daemon] desktop-helper(session={}) 优雅退出超时，执行强杀",
                child.session_id
            );
            terminate_and_reap(child.process.0);
        }
    }
}

/// 安全接管同会话已运行的非受管便携版 `rc-host-agent.exe`（防撞互斥量秒退形成 15s 重启循环）。
///
/// 全程使用 `call_pipe_from_system_cancellable`（`SQOS=IDENTIFICATION` + 服务端同目录白名单校验 +
/// 单一总超时 + `stop_event` 即时取消），彻底杜绝 Named Pipe Impersonation LPE、占槽 tarpit DoS 与停服卡死。
pub(crate) fn takeover_unmanaged_portable_agent(session_id: u32, stop_event: &OwnedEvent) {
    if stop_event.is_signaled() {
        return;
    }
    let cancel = [stop_event.raw()];
    let pipe = agent_ipc::pipe_name_for_session(session_id);
    match agent_ipc::call_pipe_from_system_cancellable(
        &pipe,
        &AgentRequest::Ping,
        CTRL_IPC_TIMEOUT_MS,
        &[AGENT_EXE],
        &cancel,
    ) {
        Ok(resp) if resp.ok => {
            if stop_event.is_signaled() {
                return;
            }
            tracing::info!(
                "[rc-daemon] 检测到 Session {session_id} 存在非受管便携版 {AGENT_EXE}，发送优雅切换指令"
            );
            let _ = agent_ipc::call_pipe_from_system_cancellable(
                &pipe,
                &AgentRequest::Shutdown {
                    session_switching: true,
                },
                CTRL_IPC_TIMEOUT_MS,
                &[AGENT_EXE],
                &cancel,
            );
            let deadline = Instant::now() + Duration::from_millis(PORTABLE_TAKEOVER_WAIT_MS);
            while Instant::now() < deadline && !stop_event.is_signaled() {
                match agent_ipc::call_pipe_from_system_cancellable(
                    &pipe,
                    &AgentRequest::Ping,
                    300,
                    &[AGENT_EXE],
                    &cancel,
                ) {
                    Err(AgentIpcError::NotFound) => break,
                    _ => {
                        let waited = unsafe { WaitForSingleObject(stop_event.raw(), 100) };
                        if waited == WAIT_OBJECT_0 {
                            break;
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

/// 以当前登录用户的标准权限拉起 `rc-host-agent.exe`（`CreateEnvironmentBlock` 失败则绝不启动）。
pub(crate) fn spawn_user_agent(
    session_id: u32,
    user_sid: Vec<u8>,
) -> Result<UserAgentChild, String> {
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
    Ok(UserAgentChild {
        session_id,
        user_sid,
        process: OwnedHandle(pi.hProcess),
        started_at: Instant::now(),
    })
}

/// 构造登录前代理的最小安全 Unicode 环境块（按 Win32 要求以不区分大小写键名排序，以双 NUL 结尾）。
pub(crate) fn build_prelogin_env_block(
    service_config_dir: &std::path::Path,
    service_cache_dir: &std::path::Path,
    program_data: &str,
    system_root: &str,
    system_drive: &str,
    computer_name: &str,
) -> Vec<u16> {
    let sys_root = system_root.trim_end_matches('\\');
    let path_val = format!(r"{sys_root}\system32;{sys_root};{sys_root}\System32\Wbem");
    let comspec_val = format!(r"{sys_root}\system32\cmd.exe");
    let cfg_str = service_config_dir.to_string_lossy().into_owned();
    let cache_str = service_cache_dir.to_string_lossy().into_owned();

    let mut pairs: Vec<(&str, String)> = vec![
        ("COMPUTERNAME", computer_name.to_string()),
        ("ComSpec", comspec_val),
        ("LOCALAPPDATA", cache_str.clone()),
        ("PATH", path_val),
        ("PATHEXT", ".COM;.EXE;.BAT;.CMD".to_string()),
        ("ProgramData", program_data.to_string()),
        ("RC_CONFIG_DIR", cfg_str),
        ("SystemDrive", system_drive.to_string()),
        ("SystemRoot", sys_root.to_string()),
        ("TEMP", cache_str.clone()),
        ("TMP", cache_str),
        ("WINDIR", sys_root.to_string()),
    ];
    pairs.sort_by_key(|a| a.0.to_ascii_uppercase());

    let mut out = Vec::new();
    for (k, v) in pairs {
        out.extend(k.encode_utf16());
        out.push(b'=' as u16);
        out.extend(v.encode_utf16());
        out.push(0);
    }
    out.push(0);
    out
}

/// 在 Session S 中以剥离特权的 `LocalSystem` 拉起登录前受限代理（`--prelogin --session S`）。
pub(crate) fn spawn_prelogin_agent(session_id: u32) -> Result<PreLoginAgentChild, String> {
    let exe_path = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(AGENT_EXE)))
        .filter(|p| p.exists())
        .ok_or_else(|| format!("未找到同目录 {AGENT_EXE}"))?;

    // 1. 确保受保护目录已通过 SYSTEM+BA DACL 与无重解析点校验
    let service_config_dir = registry::programdata_service_config_dir();
    let service_cache_dir = registry::programdata_service_cache_dir();
    let logs_dir = registry::programdata_logs_dir();
    registry::ensure_protected_dir(&service_config_dir)?;
    registry::ensure_protected_dir(&service_cache_dir)?;
    registry::ensure_protected_dir(&logs_dir)?;

    // 2. 创建/打开 SYSTEM+BA 独占的吊销内核事件并重置为无信号态（先清零再拉起）
    let sec = PipeSecurity::from_sddl(SYSTEM_ADMIN_ONLY_SDDL)
        .map_err(|e| format!("构造登录前吊销事件 SDDL 失败：{e}"))?;
    let sa = sec.attributes();
    let revoked_name = encode_wide(&prelogin_revoked_event_name(session_id));
    let revoked_raw =
        unsafe { CreateEventW(Some(&sa), true, false, PCWSTR(revoked_name.as_ptr())) }
            .map_err(|e| format!("创建登录前吊销事件失败：{e}"))?;
    let revoked_event = OwnedEvent::from_raw(revoked_raw)
        .ok_or_else(|| "CreateEventW(PreloginRevoked) 返回无效句柄".to_string())?;
    revoked_event.reset();

    // 3. 创建 KILL_ON_JOB_CLOSE Job Object
    let job = create_kill_on_close_job()?;

    // 4. 复制 LocalSystem 主令牌 -> 绑定到 Session S -> 逐项剥离除 SeChangeNotifyPrivilege 外全部特权
    let dup_tok = duplicate_system_token_for_session(session_id)?;
    strip_token_privileges_except_change_notify(dup_tok.0)?;

    // 5. 构造最小安全环境块并以 CREATE_SUSPENDED 启动 -> 绑 Job -> ResumeThread
    let program_data = std::env::var("ProgramData")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| r"C:\ProgramData".to_string());
    let system_root = std::env::var("SystemRoot")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| r"C:\Windows".to_string());
    let system_drive = std::env::var("SystemDrive")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "C:".to_string());
    let computer_name = std::env::var("COMPUTERNAME")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(rc_appcore::auth_text::local_hostname);

    let mut env_block = build_prelogin_env_block(
        &service_config_dir,
        &service_cache_dir,
        &program_data,
        &system_root,
        &system_drive,
        &computer_name,
    );
    let mut command = encode_wide(&format!(
        "\"{}\" --prelogin --session {session_id}",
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
            Some(env_block.as_mut_ptr().cast()),
            None,
            &startup,
            &mut pi,
        )
    };
    created.map_err(|e| format!("CreateProcessAsUserW(prelogin-agent) 失败：{e}"))?;

    let proc_guard = OwnedHandle(pi.hProcess);
    let thread_guard = OwnedHandle(pi.hThread);
    if let Err(err) = unsafe { AssignProcessToJobObject(job.0, proc_guard.0) } {
        unsafe {
            let _ = TerminateProcess(proc_guard.0, 1);
        }
        return Err(format!("AssignProcessToJobObject(prelogin) 失败：{err}"));
    }
    if unsafe { ResumeThread(thread_guard.0) } == u32::MAX {
        unsafe {
            let _ = TerminateProcess(proc_guard.0, 1);
        }
        return Err("ResumeThread(prelogin-agent) 失败".to_string());
    }
    drop(thread_guard);

    Ok(PreLoginAgentChild {
        session_id,
        process: proc_guard,
        _job: job,
        revoked_event,
        started_at: Instant::now(),
    })
}

/// 在 Session S 中以 `LocalSystem` 启动受 Job Object 约束的极简无状态 `desktop-helper`。
pub(crate) fn spawn_desktop_helper(session_id: u32) -> Result<HelperChild, String> {
    let exe_path: PathBuf =
        std::env::current_exe().map_err(|e| format!("定位 rc-daemon.exe 失败：{e}"))?;

    let sec = PipeSecurity::from_sddl(SYSTEM_ADMIN_ONLY_SDDL)
        .map_err(|e| format!("构造停止事件 SDDL 失败：{e}"))?;
    let sa = sec.attributes();
    let stop_name = encode_wide(&helper_stop_event_name(session_id));
    let stop_raw = unsafe { CreateEventW(Some(&sa), true, false, PCWSTR(stop_name.as_ptr())) }
        .map_err(|e| format!("创建停止事件失败：{e}"))?;
    let stop_event =
        OwnedEvent::from_raw(stop_raw).ok_or_else(|| "CreateEventW 返回无效句柄".to_string())?;
    stop_event.reset();

    let job = create_kill_on_close_job()?;
    let dup_tok = duplicate_system_token_for_session(session_id)?;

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

fn create_kill_on_close_job() -> Result<OwnedHandle, String> {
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
    Ok(job)
}

fn duplicate_system_token_for_session(session_id: u32) -> Result<OwnedHandle, String> {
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
    Ok(dup_tok)
}
