//! Windows Service 集成：SCM 分发、事件驱动 `SESSIONCHANGE` / `STOP` / `SHUTDOWN` 监管、幂等装卸。
//!
//! - `service_main` 注册 `SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE`；
//! - 日志直接通过 `app_log::init_in_dir(C:\ProgramData\RabbitControl\logs, "daemon", ...)` 落盘，
//!   绝不修改进程全局环境变量 `RC_CONFIG_DIR`；
//! - `install` / `setup` / `control(true)` / `teardown` 全部 100% 幂等，配合易失 `ManualStop` 与
//!   非易失 `ServiceOptOut` 及 `SoftwareSASGeneration = existing | 1`。

#![allow(unsafe_code)] // SCM / WTS FFI 边界

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_CALL_NOT_IMPLEMENTED, ERROR_SERVICE_ALREADY_RUNNING,
    ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_EXISTS, ERROR_SERVICE_NOT_ACTIVE, NO_ERROR,
};
use windows::Win32::Storage::FileSystem::DELETE;
use windows::Win32::System::Services::*;
use windows::Win32::System::Threading::{WaitForSingleObject, INFINITE};
use windows::Win32::UI::WindowsAndMessaging::{
    WTS_CONSOLE_CONNECT, WTS_CONSOLE_DISCONNECT, WTS_REMOTE_CONNECT, WTS_REMOTE_DISCONNECT,
    WTS_SESSION_LOCK, WTS_SESSION_LOGOFF, WTS_SESSION_LOGON, WTS_SESSION_UNLOCK,
};

use rc_appcore::app_log::{LogConfig, LogLevel, DEFAULT_RETENTION_DAYS};
use rc_appcore::daemon_ipc::{DaemonAuthError, DaemonStatusInfo};
use rc_appcore::named_pipe::{
    encode_wide, ConcurrentMessagePipeServer, MessagePipeConnection, OwnedEvent,
};
use rc_win32core::session_probe::sid_bytes_to_string;
use rc_win32core::token::{active_console_session_id, enable_service_privileges};

use crate::auth_service::{
    auth_error_code, run_auth_maintainer_loop, AuthStoragePaths, DaemonAuthService,
    SupervisorControl,
};
use crate::protocol::{
    authorize_with_owner, parse_request, render_response, Request, Response, MAX_FRAME_BYTES,
    PIPE_NAME,
};
use crate::registry;
use crate::security::{pipe_client_identity, session_user_sid, CallerIdentity, PIPE_SDDL};
use crate::supervisor::{
    create_supervisor_channel, run_supervisor_loop, SupervisorSignals, AGENT_EXE,
};
use crate::vdd::DaemonVddManager;

/// 服务注册名（SCM 键）。
pub const SERVICE_NAME: &str = "RabbitControlDaemon";
/// 服务显示名。
pub const SERVICE_DISPLAY: &str = "RabbitControl 后台服务";
/// 服务描述。
pub const SERVICE_DESC: &str = "RabbitControl 锁屏/UAC 桌面辅助与后台被控服务监管（LocalSystem）";

/// 全局停止标志（控制处理器 / 管道线程共享）。
static STOP: AtomicBool = AtomicBool::new(false);
/// 服务状态句柄（`SetServiceStatus` 用；服务生命周期内有效）。
static STATUS_HANDLE: OnceLock<isize> = OnceLock::new();
/// 监管与服务主线程共享内核事件信号（初始化一次，由 SCM `control_handler` 与 IPC 线程触发）。
static SIGNALS: OnceLock<Arc<SupervisorSignals>> = OnceLock::new();

/// SCM 服务主入口（子命令 `run`）。
pub fn run_service() -> Result<(), String> {
    let mut name = encode_wide(SERVICE_NAME);
    let mut table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    let ok = unsafe { StartServiceCtrlDispatcherW(table.as_mut_ptr()) };
    ok.map_err(|e| format!("服务分发失败（请以服务方式由 SCM 启动，勿直接运行）：{e}"))
}

/// 服务主函数（SCM 线程调用）。
unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let Ok(handler) = RegisterServiceCtrlHandlerExW(
        PCWSTR(encode_wide(SERVICE_NAME).as_ptr()),
        Some(control_handler),
        None,
    ) else {
        return;
    };
    STATUS_HANDLE.set(handler.0 as isize).ok();
    report_status(SERVICE_START_PENDING, 3_000);

    match registry::ensure_programdata_logs_dir() {
        Ok(logs_dir) => {
            let log_cfg = LogConfig {
                enabled: true,
                level: LogLevel::Info,
                retention_days: DEFAULT_RETENTION_DAYS,
            };
            if let Err(err) = rc_appcore::app_log::init_in_dir(&logs_dir, "daemon", &log_cfg) {
                eprintln!("[rc-daemon] 初始化文件日志失败：{err}");
            }
            let enabled_privs = enable_service_privileges();
            crate::updater::cleanup_stale_staged_updates();
            tracing::info!(
                "rc-daemon 服务启动（pid={}，已启用服务特权 {} 项，日志目录 {}）",
                std::process::id(),
                enabled_privs,
                logs_dir.display()
            );
        }
        Err(err) => {
            eprintln!("[rc-daemon] 受保护日志目录校验失败（fail-closed 跳过文件日志）：{err}");
            let _ = enable_service_privileges();
            crate::updater::cleanup_stale_staged_updates();
        }
    }

    let Ok(stop_event) = OwnedEvent::new_manual_reset() else {
        tracing::error!("[rc-daemon] 创建停机事件失败");
        report_status(SERVICE_STOPPED, 0);
        return;
    };
    let Ok(wake_event) = OwnedEvent::new_manual_reset() else {
        tracing::error!("[rc-daemon] 创建监管唤醒事件失败");
        report_status(SERVICE_STOPPED, 0);
        return;
    };
    let Ok(auth_wake_event) = OwnedEvent::new_manual_reset() else {
        tracing::error!("[rc-daemon] 创建认证维护唤醒事件失败");
        report_status(SERVICE_STOPPED, 0);
        return;
    };
    let auth_wake_event = Arc::new(auth_wake_event);

    // 继承易失 ManualStop（服务崩溃重启保留用户退出态，系统重启内核自动清零）
    let initial_standdown = registry::is_manual_stop();
    let signals = Arc::new(SupervisorSignals {
        stop_event: Arc::new(stop_event),
        wake_event: Arc::new(wake_event),
        standdown: Arc::new(AtomicBool::new(initial_standdown)),
        fast_retry_hint: Arc::new(AtomicBool::new(true)),
    });
    let _ = SIGNALS.set(Arc::clone(&signals));

    let prelogin_stopping = Arc::new(AtomicUsize::new(0));
    let auth_service = Arc::new(DaemonAuthService::load(
        AuthStoragePaths::production(),
        Arc::clone(&prelogin_stopping),
        Some(Arc::clone(&signals.stop_event)),
        Some(Arc::clone(&auth_wake_event)),
    ));
    let (supervisor_handle, supervisor_cmd_rx) =
        create_supervisor_channel(Arc::clone(&signals), Arc::clone(&auth_service));
    let supervisor_ctl: Arc<dyn SupervisorControl> = supervisor_handle.clone();
    let vdd_manager = Arc::new(DaemonVddManager::start(Arc::clone(&signals.stop_event)));

    let pipe_thread = std::thread::Builder::new()
        .name("rc-daemon-pipe".into())
        .spawn({
            let signals = Arc::clone(&signals);
            let auth = Arc::clone(&auth_service);
            let sup_ctl = Arc::clone(&supervisor_ctl);
            let vdd = Arc::clone(&vdd_manager);
            move || pipe_serve_loop(signals, auth, sup_ctl, vdd)
        });
    let auth_maint_thread = std::thread::Builder::new()
        .name("rc-daemon-auth-maint".into())
        .spawn({
            let auth = Arc::clone(&auth_service);
            let sup_ctl = Arc::clone(&supervisor_ctl);
            let stop_ev = Arc::clone(&signals.stop_event);
            let wake_ev = Arc::clone(&auth_wake_event);
            move || run_auth_maintainer_loop(auth, sup_ctl, stop_ev, wake_ev)
        });
    let supervisor_thread = std::thread::Builder::new()
        .name("rc-daemon-supervisor".into())
        .spawn({
            let signals = Arc::clone(&signals);
            let auth = Arc::clone(&auth_service);
            let handle = Arc::clone(&supervisor_handle);
            move || run_supervisor_loop(signals, auth, handle, supervisor_cmd_rx)
        });

    report_status(SERVICE_RUNNING, 0);

    // 零轮询阻塞等待停机内核事件
    let _ = WaitForSingleObject(signals.stop_event.raw(), INFINITE);

    report_status(SERVICE_STOP_PENDING, 6_500);
    if let Ok(t) = pipe_thread {
        let _ = t.join();
    }
    vdd_manager.shutdown();
    if let Ok(t) = auth_maint_thread {
        let _ = t.join();
    }
    if let Ok(t) = supervisor_thread {
        let _ = t.join();
    }
    report_status(SERVICE_STOPPED, 0);
}

/// SCM 控制处理器：实时响应 `STOP` / `SHUTDOWN` / `SESSIONCHANGE`。
unsafe extern "system" fn control_handler(
    control: u32,
    event_type: u32,
    _event_data: *mut core::ffi::c_void,
    _context: *mut core::ffi::c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            STOP.store(true, Ordering::SeqCst);
            if let Some(signals) = SIGNALS.get() {
                signals.stop_event.set();
                signals.wake();
            }
            NO_ERROR.0
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            if let Some(signals) = SIGNALS.get() {
                match event_type {
                    WTS_CONSOLE_CONNECT | WTS_SESSION_LOGON => signals.wake_with_fast_retry(),
                    WTS_CONSOLE_DISCONNECT
                    | WTS_REMOTE_CONNECT
                    | WTS_REMOTE_DISCONNECT
                    | WTS_SESSION_LOGOFF
                    | WTS_SESSION_LOCK
                    | WTS_SESSION_UNLOCK => signals.wake(),
                    _ => {}
                }
            }
            NO_ERROR.0
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR.0,
        _ => ERROR_CALL_NOT_IMPLEMENTED.0,
    }
}

/// 上报服务状态。
fn report_status(state: SERVICE_STATUS_CURRENT_STATE, wait_hint_ms: u32) {
    let Some(raw) = STATUS_HANDLE.get() else {
        return;
    };
    let handle = SERVICE_STATUS_HANDLE(*raw as *mut core::ffi::c_void);
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
        } else {
            0
        },
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: wait_hint_ms,
    };
    unsafe {
        let _ = SetServiceStatus(handle, &status);
    }
}

/// 并发消息管道服务端工作线程数（匹配 8 实例管道池）。
const PIPE_WORKER_COUNT: usize = 8;
/// 最多允许同时进入远端/持 `op_lock` 认证操作的并发工作槽位数（永久预留 >= 4 个槽给 Ping/Status/SendSas/StopDaemon/Takeover）。
const MAX_CONCURRENT_AUTH_NET_OPS: usize = 4;
/// 服务端单帧读/写超时（毫秒；客户端请求/响应在连接后立即发送，5s 足够且防慢客户端占槽）。
const PIPE_SERVER_IO_TIMEOUT_MS: u32 = 5_000;

/// RAII 认证网络并发配额守卫（防慢网络下认证请求占满 8 线程池饿死 Ping/SendSas/StopDaemon）。
struct AuthNetSlotGuard {
    counter: Arc<AtomicUsize>,
}

impl AuthNetSlotGuard {
    fn try_acquire(counter: &Arc<AtomicUsize>) -> Option<Self> {
        let mut cur = counter.load(Ordering::Acquire);
        loop {
            if cur >= MAX_CONCURRENT_AUTH_NET_OPS {
                return None;
            }
            match counter.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    return Some(Self {
                        counter: Arc::clone(counter),
                    });
                }
                Err(next) => cur = next,
            }
        }
    }
}

impl Drop for AuthNetSlotGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

fn requires_auth_net_slot(req: &Request) -> bool {
    matches!(
        req,
        Request::EnrollServiceAuth { .. }
            | Request::EnsureAccessToken { .. }
            | Request::SyncServicePrefs { .. }
            | Request::ChangePassword { .. }
            | Request::RefreshDeviceId
            | Request::RenewDeviceCert
            | Request::RevokeServiceAuth { .. }
            | Request::BeginHandoffToUser
    )
}

/// 停机可中断的有界连接分发队列（防无界建线程与停机阻塞死锁）。
struct BoundedConnQueue {
    buf: Mutex<VecDeque<MessagePipeConnection>>,
    not_empty: Condvar,
    not_full: Condvar,
    closed: AtomicBool,
    capacity: usize,
}

impl BoundedConnQueue {
    fn new(capacity: usize) -> Self {
        Self {
            buf: Mutex::new(VecDeque::with_capacity(capacity)),
            not_empty: Condvar::new(),
            not_full: Condvar::new(),
            closed: AtomicBool::new(false),
            capacity,
        }
    }

    fn push(&self, conn: MessagePipeConnection) -> bool {
        let mut guard = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        while guard.len() >= self.capacity && !self.closed.load(Ordering::Acquire) {
            guard = self.not_full.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        guard.push_back(conn);
        self.not_empty.notify_one();
        true
    }

    fn pop(&self) -> Option<MessagePipeConnection> {
        let mut guard = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(conn) = guard.pop_front() {
                self.not_full.notify_one();
                return Some(conn);
            }
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            guard = self
                .not_empty
                .wait(guard)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let _guard = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        self.not_empty.notify_all();
        self.not_full.notify_all();
    }
}

/// 8 实例并发管道 IPC 服务循环：应答本机进程的生命周期、`send-sas` 与凭据单点托管请求。
fn pipe_serve_loop(
    signals: Arc<SupervisorSignals>,
    auth: Arc<DaemonAuthService>,
    supervisor_ctl: Arc<dyn SupervisorControl>,
    vdd: Arc<DaemonVddManager>,
) {
    let mut server = match ConcurrentMessagePipeServer::create(
        PIPE_NAME,
        Some(PIPE_SDDL),
        PIPE_WORKER_COUNT as u32,
        MAX_FRAME_BYTES,
    ) {
        Ok(server) => server,
        Err(err) => {
            tracing::error!("[rc-daemon] 并发控制管道创建失败：{err}");
            return;
        }
    };

    let queue = Arc::new(BoundedConnQueue::new(PIPE_WORKER_COUNT));
    let active_auth_net_ops = Arc::new(AtomicUsize::new(0));
    let mut workers = Vec::with_capacity(PIPE_WORKER_COUNT);
    for idx in 0..PIPE_WORKER_COUNT {
        let q = Arc::clone(&queue);
        let sig = Arc::clone(&signals);
        let auth = Arc::clone(&auth);
        let sup = Arc::clone(&supervisor_ctl);
        let vdd = Arc::clone(&vdd);
        let net_ops = Arc::clone(&active_auth_net_ops);
        if let Ok(handle) = std::thread::Builder::new()
            .name(format!("rc-daemon-ipc-{idx}"))
            .spawn(move || {
                while let Some(conn) = q.pop() {
                    handle_pipe_connection(conn, &sig, &auth, sup.as_ref(), &vdd, &net_ops);
                }
            })
        {
            workers.push(handle);
        }
    }

    while !signals.stop_event.is_signaled() && !STOP.load(Ordering::SeqCst) {
        match server.accept(&signals.stop_event) {
            Ok(Some(conn)) => {
                if !queue.push(conn) {
                    break;
                }
            }
            Ok(None) => break,
            Err(err) => {
                tracing::warn!("[rc-daemon] 控制管道 accept 异常：{err}");
                if signals.stop_event.is_signaled() || STOP.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    queue.close();
    for worker in workers {
        let _ = worker.join();
    }
}

fn handle_pipe_connection(
    conn: MessagePipeConnection,
    signals: &SupervisorSignals,
    auth: &DaemonAuthService,
    supervisor_ctl: &dyn SupervisorControl,
    vdd: &DaemonVddManager,
    active_auth_net_ops: &Arc<AtomicUsize>,
) {
    let cancels = [signals.stop_event.raw()];
    let frame = match conn.read_frame(&cancels, PIPE_SERVER_IO_TIMEOUT_MS) {
        Ok(frame) => frame,
        Err(_) => {
            conn.finish_session(&cancels);
            return;
        }
    };
    let mut stop_daemon_after_reply = false;
    let response = match parse_request(frame.trim_end_matches(['\n', '\r'])) {
        Ok(request) => {
            let caller = pipe_client_identity(conn.raw_handle());
            let console = console_identity();
            let console_ref = console
                .as_ref()
                .map(|(session_id, sid)| (*session_id, sid.as_slice()));
            let owner_snap = auth.prelogin_binding_snapshot();
            let owner_sid = owner_snap.as_ref().map(|s| s.owner_sid_bytes.as_slice());
            match authorize_with_owner(&request, caller.as_ref(), console_ref, owner_sid) {
                Ok(()) => {
                    let _slot = if requires_auth_net_slot(&request) {
                        match AuthNetSlotGuard::try_acquire(active_auth_net_ops) {
                            Some(g) => Some(g),
                            None => {
                                let busy = Response::err_coded(
                                    Some("network"),
                                    "后台认证网络队列繁忙，请稍候重试",
                                );
                                let _ = conn.write_frame(
                                    &render_response(&busy),
                                    &cancels,
                                    PIPE_SERVER_IO_TIMEOUT_MS,
                                );
                                conn.finish_session(&cancels);
                                return;
                            }
                        }
                    } else {
                        None
                    };
                    let (resp, stop_after) =
                        execute(request, caller.as_ref(), signals, auth, supervisor_ctl, vdd);
                    stop_daemon_after_reply = stop_after;
                    resp
                }
                Err(reason) => {
                    tracing::warn!("[rc-daemon] 拒绝请求 op={}：{reason}", request.op_name());
                    Response::err_coded(Some("denied"), format!("拒绝：{reason}"))
                }
            }
        }
        Err(err) => Response::err(err),
    };
    if stop_daemon_after_reply {
        // 先写完 StopDaemon 响应帧再置位 stop_event，避免自取消导致客户端收到 BrokenPipe
        let _ = conn.write_frame(&render_response(&response), &[], PIPE_SERVER_IO_TIMEOUT_MS);
        conn.finish_session(&[]);
        STOP.store(true, Ordering::SeqCst);
        signals.stop_event.set();
        signals.wake();
    } else {
        let _ = conn.write_frame(
            &render_response(&response),
            &cancels,
            PIPE_SERVER_IO_TIMEOUT_MS,
        );
        conn.finish_session(&cancels);
    }
}

/// 当前活动控制台会话及其登录用户 `(会话号, 用户 SID)`；没有登录桌面时为 `None`。
fn console_identity() -> Option<(u32, Vec<u8>)> {
    let session_id = active_console_session_id()?;
    Some((session_id, session_user_sid(session_id)?))
}

fn auth_err_response(err: DaemonAuthError) -> Response {
    Response::err_coded(auth_error_code(&err), err.to_string())
}

/// 执行一条已通过鉴权的请求；返回 `(Response, 是否在回包后触发服务停机)`。
fn execute(
    request: Request,
    caller: Option<&CallerIdentity>,
    signals: &SupervisorSignals,
    auth: &DaemonAuthService,
    supervisor_ctl: &dyn SupervisorControl,
    vdd: &DaemonVddManager,
) -> (Response, bool) {
    if matches!(request, Request::StopDaemon) {
        return (Response::ok_json("{}".to_string()), true);
    }
    let resp = match request {
        Request::Ping => {
            Response::ok_json(format!("{{\"version\":\"{}\"}}", env!("CARGO_PKG_VERSION")))
        }
        Request::SendSas => match rc_win32core::sas::send_sas_from_service() {
            Ok(triggered) => {
                tracing::info!("[rc-daemon] send-sas 执行完成（triggered={triggered}）");
                Response::ok_sas(triggered)
            }
            Err(err) => {
                tracing::warn!("[rc-daemon] send-sas 失败：{err}");
                Response::err(err)
            }
        },
        Request::Status => {
            let (mode, prelogin_ready) = supervisor_ctl.status_snapshot();
            let info = DaemonStatusInfo {
                version: env!("CARGO_PKG_VERSION").to_string(),
                agent: AGENT_EXE.to_string(),
                standdown: signals.standdown.load(Ordering::SeqCst),
                uptime_sec: uptime_sec(),
                mode,
                prelogin_ready,
            };
            Response::ok_value(&info)
        }
        Request::Standdown => {
            signals.standdown.store(true, Ordering::SeqCst);
            if let Err(err) = registry::set_manual_stop(true) {
                tracing::warn!("[rc-daemon] 写入易失 ManualStop=1 失败：{err}");
            }
            signals.wake();
            Response::ok_json("{}".to_string())
        }
        Request::Resume => {
            signals.standdown.store(false, Ordering::SeqCst);
            if let Err(err) = registry::set_manual_stop(false) {
                tracing::warn!("[rc-daemon] 清除易失 ManualStop=0 失败：{err}");
            }
            signals.wake_with_fast_retry();
            Response::ok_json("{}".to_string())
        }
        Request::InstallUpdate {
            package_path,
            expected_sha256,
            target_version,
        } => match crate::updater::handle_install_update(
            &package_path,
            &expected_sha256,
            &target_version,
        ) {
            Ok(()) => {
                tracing::info!(
                    "[rc-daemon] 远程更新校验通过并已排程静默安装（目标 v{target_version}）"
                );
                Response::ok_json("{}".to_string())
            }
            Err(err) => {
                tracing::warn!("[rc-daemon] 远程更新请求失败：{err}");
                Response::err(err)
            }
        },
        Request::StopDaemon => unreachable!(),
        Request::BindingStatus => {
            let caller_sid = caller.map(|c| c.sid.as_slice()).unwrap_or(&[]);
            let caller_is_system = caller.is_some_and(|c| c.is_system);
            let status = auth.binding_status(caller_sid, caller_is_system, supervisor_ctl);
            Response::ok_value(&status)
        }
        Request::EnrollServiceAuth { bundle } => {
            let Some(caller) = caller else {
                return (Response::err_coded(Some("denied"), "无法识别调用方"), false);
            };
            let Some(sid_str) = sid_bytes_to_string(&caller.sid) else {
                return (Response::err("无法转换调用方用户 SID"), false);
            };
            match auth.enroll_service_auth(
                &caller.sid,
                &sid_str,
                caller.is_admin,
                *bundle,
                supervisor_ctl,
            ) {
                Ok(sanitized) => {
                    signals.wake();
                    Response::ok_value(&sanitized)
                }
                Err(err) => auth_err_response(err),
            }
        }
        Request::EnsureAccessToken {
            failed_access_token,
        } => {
            let caller_is_system = caller.is_some_and(|c| c.is_system);
            match auth.ensure_access_token(
                caller_is_system,
                failed_access_token.as_deref(),
                supervisor_ctl,
            ) {
                Ok(sanitized) => Response::ok_value(&sanitized),
                Err(err) => auth_err_response(err),
            }
        }
        Request::GetPublicDeviceCert => match auth.get_public_device_cert() {
            Ok(cert) => Response::ok_value(&cert),
            Err(err) => auth_err_response(err),
        },
        Request::SyncServicePrefs {
            prefs,
            host_enabled,
        } => match auth.sync_service_prefs(prefs, host_enabled, supervisor_ctl) {
            Ok(()) => {
                signals.wake();
                Response::ok_json("{}".to_string())
            }
            Err(err) => auth_err_response(err),
        },
        Request::ChangePassword {
            current_password,
            new_password,
        } => match auth.change_password(&current_password, &new_password, supervisor_ctl) {
            Ok(res) => Response::ok_value(&res),
            Err(err) => auth_err_response(err),
        },
        Request::RefreshDeviceId => match auth.refresh_device_id(supervisor_ctl) {
            Ok(cert) => Response::ok_value(&cert),
            Err(err) => auth_err_response(err),
        },
        Request::RenewDeviceCert => match auth.renew_device_cert(supervisor_ctl) {
            Ok(cert) => Response::ok_value(&cert),
            Err(err) => auth_err_response(err),
        },
        Request::RevokeServiceAuth {
            notify_remote,
            expected_auth_epoch,
        } => match auth.revoke_service_auth(notify_remote, expected_auth_epoch, supervisor_ctl) {
            Ok(()) => {
                signals.wake();
                Response::ok_json("{}".to_string())
            }
            Err(err) => auth_err_response(err),
        },
        Request::BeginHandoffToUser => match auth.begin_handoff_to_user(supervisor_ctl) {
            Ok(stored) => Response::ok_value(&stored),
            Err(err) => auth_err_response(err),
        },
        Request::AbortHandoffResume => {
            auth.abort_handoff_resume();
            signals.wake();
            Response::ok_json("{}".to_string())
        }
        Request::PrepareUserTakeover => {
            let _guard = auth.begin_prelogin_stopping();
            supervisor_ctl.stop_prelogin(true);
            supervisor_ctl.ensure_user_agent();
            Response::ok_json("{}".to_string())
        }
        Request::VddStatus => Response::ok_value(&vdd.status()),
        Request::VddPlugSlot => {
            let pid = caller.map(|c| c.pid).unwrap_or(0);
            match vdd.plug_slot(pid) {
                Ok(slot) => Response::ok_value(&slot),
                Err(err) => Response::err(err),
            }
        }
        Request::VddUnplugSlot { slot } => {
            let pid = caller.map(|c| c.pid).unwrap_or(0);
            let admin_or_sys = caller.is_some_and(|c| c.is_admin || c.is_system);
            match vdd.unplug_slot(pid, slot, admin_or_sys) {
                Ok(()) => Response::ok_json("{}".to_string()),
                Err(err) => Response::err(err),
            }
        }
        Request::VddUnplugAllOwned => {
            let pid = caller.map(|c| c.pid).unwrap_or(0);
            match vdd.unplug_all_owned(pid) {
                Ok(()) => Response::ok_json("{}".to_string()),
                Err(err) => Response::err(err),
            }
        }
        Request::VddInstallDriver { installer_path } => {
            match crate::vdd_setup::handle_vdd_install_driver(
                &installer_path,
                vdd,
                signals.stop_event.raw(),
            ) {
                Ok(result) => Response::ok_value(&result),
                Err(err) => Response::err(err),
            }
        }
        Request::VddUninstallDriver => {
            match crate::vdd_setup::handle_vdd_uninstall_driver(vdd, signals.stop_event.raw()) {
                Ok(result) => Response::ok_value(&result),
                Err(err) => Response::err(err),
            }
        }
    };
    (resp, false)
}

/// 进程启动时刻（服务运行时长基准）。
fn start_instant() -> std::time::Instant {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    *START.get_or_init(std::time::Instant::now)
}

fn uptime_sec() -> u64 {
    start_instant().elapsed().as_secs()
}

// ── SCM CLI（100% 幂等 install / uninstall / start / stop / setup / teardown）──

/// 为服务配置描述与崩溃自动重启策略（5s / 10s / 30s，重置周期 24h）。
unsafe fn configure_service_metadata(service: SC_HANDLE) {
    let mut desc = encode_wide(SERVICE_DESC);
    let desc_union = SERVICE_DESCRIPTIONW {
        lpDescription: PWSTR(desc.as_mut_ptr()),
    };
    let _ = ChangeServiceConfig2W(
        service,
        SERVICE_CONFIG_DESCRIPTION,
        Some((&desc_union as *const SERVICE_DESCRIPTIONW).cast()),
    );

    let mut actions = [
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 5_000,
        },
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 10_000,
        },
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 30_000,
        },
    ];
    let failure_actions = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: 86_400,
        lpRebootMsg: PWSTR::null(),
        lpCommand: PWSTR::null(),
        cActions: actions.len() as u32,
        lpsaActions: actions.as_mut_ptr(),
    };
    let _ = ChangeServiceConfig2W(
        service,
        SERVICE_CONFIG_FAILURE_ACTIONS,
        Some((&failure_actions as *const SERVICE_FAILURE_ACTIONSW).cast()),
    );
}

/// 幂等安装或更新服务（`AUTO_START` + `SERVICE_CONFIG_FAILURE_ACTIONS`；需管理员）。
pub fn install() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("定位自身失败：{e}"))?;
    let bin = encode_wide(&format!("\"{}\" run", exe.display()));
    let name = encode_wide(SERVICE_NAME);
    let display = encode_wide(SERVICE_DISPLAY);
    unsafe {
        let scm = OpenSCManagerW(None, None, SC_MANAGER_CREATE_SERVICE | SC_MANAGER_CONNECT)
            .map_err(|e| format!("打开 SCM 失败（需要管理员权限）：{e}"))?;
        let created = CreateServiceW(
            scm,
            PCWSTR(name.as_ptr()),
            PCWSTR(display.as_ptr()),
            SERVICE_CHANGE_CONFIG | SERVICE_QUERY_STATUS | SERVICE_START | SERVICE_STOP | DELETE.0,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            PCWSTR(bin.as_ptr()),
            None,
            None,
            None,
            None,
            None,
        );
        let service = match created {
            Ok(svc) => svc,
            Err(err) if err.code() == ERROR_SERVICE_EXISTS.to_hresult() => {
                // 覆盖升级 / 幂等重装：打开既有服务并同步最新二进制路径与自启配置
                let existing = match OpenServiceW(
                    scm,
                    PCWSTR(name.as_ptr()),
                    SERVICE_CHANGE_CONFIG | SERVICE_QUERY_STATUS | SERVICE_START | SERVICE_STOP,
                ) {
                    Ok(svc) => svc,
                    Err(e) => {
                        let _ = CloseServiceHandle(scm);
                        return Err(format!("打开既有服务失败：{e}"));
                    }
                };
                if let Err(e) = ChangeServiceConfigW(
                    existing,
                    ENUM_SERVICE_TYPE(SERVICE_NO_CHANGE),
                    SERVICE_AUTO_START,
                    SERVICE_ERROR(SERVICE_NO_CHANGE),
                    PCWSTR(bin.as_ptr()),
                    PCWSTR::null(),
                    None,
                    PCWSTR::null(),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    PCWSTR(display.as_ptr()),
                ) {
                    let _ = CloseServiceHandle(existing);
                    let _ = CloseServiceHandle(scm);
                    return Err(format!("更新既有服务配置失败：{e}"));
                }
                existing
            }
            Err(err) if err.code() == ERROR_ACCESS_DENIED.to_hresult() => {
                let _ = CloseServiceHandle(scm);
                return Err("拒绝访问：请以管理员身份运行".to_string());
            }
            Err(err) => {
                let _ = CloseServiceHandle(scm);
                return Err(format!("创建服务失败：{err}"));
            }
        };
        configure_service_metadata(service);
        let _ = CloseServiceHandle(service);
        let _ = CloseServiceHandle(scm);
    }
    if let Err(err) = crate::firewall::register() {
        tracing::warn!("[rc-daemon] 防火墙规则注册失败：{err}");
    }
    Ok(())
}

/// 轮询等待服务彻底进入已停止状态，避免进程尚未退出导致文件仍被占用。
unsafe fn wait_service_stopped(service: SC_HANDLE, timeout: Duration) {
    let start = std::time::Instant::now();
    let mut status = SERVICE_STATUS::default();
    loop {
        if QueryServiceStatus(service, &mut status).is_err()
            || status.dwCurrentState == SERVICE_STOPPED
            || start.elapsed() >= timeout
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// 卸载服务（先停后删；服务本就不存在时返回 `Ok(())` 保持幂等）。
pub fn uninstall() -> Result<(), String> {
    unsafe {
        let scm = OpenSCManagerW(None, None, SC_MANAGER_ALL_ACCESS)
            .map_err(|e| format!("打开 SCM 失败（需要管理员权限）：{e}"))?;
        let name = encode_wide(SERVICE_NAME);
        let service = match OpenServiceW(
            scm,
            PCWSTR(name.as_ptr()),
            SERVICE_QUERY_STATUS | SERVICE_START | SERVICE_STOP | DELETE.0,
        ) {
            Ok(svc) => svc,
            Err(e) if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => {
                let _ = CloseServiceHandle(scm);
                return Ok(());
            }
            Err(e) => {
                let _ = CloseServiceHandle(scm);
                return Err(format!("打开服务失败：{e}"));
            }
        };
        let _ = CloseServiceHandle(scm);
        let mut status = SERVICE_STATUS::default();
        let _ = ControlService(service, SERVICE_CONTROL_STOP, &mut status);
        wait_service_stopped(service, Duration::from_secs(10));
        let deleted = DeleteService(service).is_ok();
        let _ = CloseServiceHandle(service);
        if deleted {
            Ok(())
        } else {
            Err("删除服务失败（可能仍在停止中，稍后重试）".into())
        }
    }
}

/// 启动 / 停止服务（幂等：`ERROR_SERVICE_ALREADY_RUNNING` / `ERROR_SERVICE_NOT_ACTIVE` 均视为成功）。
pub fn control(start: bool) -> Result<(), String> {
    unsafe {
        let scm = OpenSCManagerW(None, None, SC_MANAGER_ALL_ACCESS)
            .map_err(|e| format!("打开 SCM 失败（需要管理员权限）：{e}"))?;
        let name = encode_wide(SERVICE_NAME);
        let opened = OpenServiceW(
            scm,
            PCWSTR(name.as_ptr()),
            SERVICE_QUERY_STATUS | SERVICE_START | SERVICE_STOP,
        );
        let _ = CloseServiceHandle(scm);
        let service = opened.map_err(|e| format!("打开服务失败（未安装？）：{e}"))?;
        let outcome = if start {
            match StartServiceW(service, None) {
                Ok(()) => Ok(()),
                Err(e) if e.code() == ERROR_SERVICE_ALREADY_RUNNING.to_hresult() => Ok(()),
                Err(e) => Err(e.to_string()),
            }
        } else {
            let mut status = SERVICE_STATUS::default();
            match ControlService(service, SERVICE_CONTROL_STOP, &mut status) {
                Ok(()) => {
                    wait_service_stopped(service, Duration::from_secs(10));
                    Ok(())
                }
                Err(e) if e.code() == ERROR_SERVICE_NOT_ACTIVE.to_hresult() => Ok(()),
                Err(e) => Err(e.to_string()),
            }
        };
        let _ = CloseServiceHandle(service);
        outcome
    }
}

/// 一键幂等安装、启用 `SoftwareSASGeneration` 并启动（安装器与 GUI UAC 提权单次入口）。
pub fn setup() -> Result<(), String> {
    let _ = registry::set_service_opt_out(false);
    let _ = registry::set_manual_stop(false);
    if let Err(err) = registry::enable_software_sas_generation() {
        tracing::warn!("[rc-daemon] 写入 SoftwareSASGeneration 位掩码失败：{err}");
    }
    install()?;
    control(true)?;
    // 就绪探测：管道可达即成功（最长 ~5s），并发送 resume 确保原本处于 standdown 态的运行中服务立即恢复双子进程
    for _ in 0..10 {
        if rc_appcore::daemon_ipc::call(r#"{"op":"ping"}"#, 3_000).is_ok() {
            let _ = rc_appcore::daemon_ipc::resume();
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err("服务已启动但管道未就绪".into())
}

/// 一键停止并卸载：
/// - 无论是否 `--purge`，停服后**无条件校验并清理 `daemon-vault\` 与 `service-config\`**（防陈旧 RT 残留在系统区引发后续竞态）；
/// - `purge == false`（设置页主动关闭服务）：记录 `ServiceOptOut=1`，后续自动更新尊重用户意愿；
/// - `purge == true`（卸载器 `teardown --purge`）：一并清理 `service-cache\`、`logs\` 与 `HKLM\SOFTWARE\RabbitControl` 子树零残余。
pub fn teardown(purge: bool) -> Result<(), String> {
    uninstall()?;
    if let Err(err) = registry::remove_protected_dir_if_exists(&registry::programdata_vault_dir()) {
        tracing::warn!("[rc-daemon] 清理 daemon-vault 目录失败：{err}");
    }
    if let Err(err) =
        registry::remove_protected_dir_if_exists(&registry::programdata_service_config_dir())
    {
        tracing::warn!("[rc-daemon] 清理 service-config 目录失败：{err}");
    }
    if purge {
        if let Err(err) =
            registry::remove_protected_dir_if_exists(&registry::programdata_service_cache_dir())
        {
            tracing::warn!("[rc-daemon] 清理 service-cache 目录失败：{err}");
        }
        if let Err(err) =
            registry::remove_protected_dir_if_exists(&registry::programdata_logs_dir())
        {
            tracing::warn!("[rc-daemon] 清理 logs 目录失败：{err}");
        }
        let _ = std::fs::remove_dir(registry::programdata_root_dir());
        registry::purge_registry_tree()?;
    } else if let Err(err) = registry::set_service_opt_out(true) {
        tracing::warn!("[rc-daemon] 写入 ServiceOptOut=1 失败：{err}");
    }
    Ok(())
}

/// CLI status：优先查 SCM；SCM 不可用时尝试管道 Ping（区分服务未装 vs 停止）。
pub fn status() -> Result<(), String> {
    unsafe {
        let scm = OpenSCManagerW(None, None, SC_MANAGER_CONNECT);
        if let Ok(scm) = scm {
            let name = encode_wide(SERVICE_NAME);
            let service = OpenServiceW(scm, PCWSTR(name.as_ptr()), SERVICE_QUERY_STATUS);
            let _ = CloseServiceHandle(scm);
            if let Ok(service) = service {
                let mut status = SERVICE_STATUS::default();
                let ok = QueryServiceStatus(service, &mut status);
                let _ = CloseServiceHandle(service);
                if ok.is_ok() {
                    let state = match status.dwCurrentState {
                        SERVICE_RUNNING => "运行中",
                        SERVICE_STOPPED => "已停止",
                        SERVICE_START_PENDING => "启动中",
                        SERVICE_STOP_PENDING => "停止中",
                        _ => "未知",
                    };
                    println!("服务 {SERVICE_NAME}：{state}");
                    return Ok(());
                }
            }
        }
    }
    match rc_appcore::daemon_ipc::call(r#"{"op":"ping"}"#, 3_000) {
        Ok(reply) => println!("管道探测成功：{reply}"),
        Err(err) => println!("服务未运行：{err}"),
    }
    Ok(())
}
