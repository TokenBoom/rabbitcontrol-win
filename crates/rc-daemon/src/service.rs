//! Windows Service 集成：SCM 分发、事件驱动 `SESSIONCHANGE` / `STOP` / `SHUTDOWN` 监管、幂等装卸。
//!
//! - `service_main` 注册 `SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE`；
//! - 日志直接通过 `app_log::init_in_dir(C:\ProgramData\RabbitControl\logs, "daemon", ...)` 落盘，
//!   绝不修改进程全局环境变量 `RC_CONFIG_DIR`；
//! - `install` / `setup` / `control(true)` / `teardown` 全部 100% 幂等，配合易失 `ManualStop` 与
//!   非易失 `ServiceOptOut` 及 `SoftwareSASGeneration = existing | 1`。

#![allow(unsafe_code)] // SCM / WTS FFI 边界

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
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
    WTS_CONSOLE_CONNECT, WTS_CONSOLE_DISCONNECT, WTS_SESSION_LOCK, WTS_SESSION_LOGOFF,
    WTS_SESSION_LOGON, WTS_SESSION_UNLOCK,
};

use rc_appcore::app_log::{LogConfig, LogLevel, DEFAULT_RETENTION_DAYS};
use rc_appcore::named_pipe::{encode_wide, OwnedEvent, PipeServer};
use rc_win32core::token::{active_console_session_id, enable_service_privileges};

use crate::protocol::{
    authorize, parse_request, render_response, Request, Response, MAX_FRAME_BYTES, PIPE_NAME,
};
use crate::registry;
use crate::security::{pipe_client_identity, session_user_sid, PipeSecurity};
use crate::supervisor::{run_supervisor_loop, SupervisorSignals, AGENT_EXE};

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

    let logs_dir = registry::ensure_programdata_logs_dir();
    let log_cfg = LogConfig {
        enabled: true,
        level: LogLevel::Info,
        retention_days: DEFAULT_RETENTION_DAYS,
    };
    if let Err(err) = rc_appcore::app_log::init_in_dir(&logs_dir, "daemon", &log_cfg) {
        tracing::error!("{err}");
    }
    let enabled_privs = enable_service_privileges();
    crate::updater::cleanup_stale_staged_updates();
    tracing::info!(
        "rc-daemon 服务启动（pid={}，已启用服务特权 {} 项，日志目录 {}）",
        std::process::id(),
        enabled_privs,
        logs_dir.display()
    );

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

    // 继承易失 ManualStop（服务崩溃重启保留用户退出态，系统重启内核自动清零）
    let initial_standdown = registry::is_manual_stop();
    let signals = Arc::new(SupervisorSignals {
        stop_event: Arc::new(stop_event),
        wake_event: Arc::new(wake_event),
        standdown: Arc::new(AtomicBool::new(initial_standdown)),
        fast_retry_hint: Arc::new(AtomicBool::new(true)),
    });
    let _ = SIGNALS.set(Arc::clone(&signals));

    let stop_flag = Arc::new(AtomicBool::new(false));
    let pipe_thread = std::thread::Builder::new()
        .name("rc-daemon-pipe".into())
        .spawn({
            let stop_flag = Arc::clone(&stop_flag);
            let signals = Arc::clone(&signals);
            move || pipe_serve_loop(&stop_flag, &signals)
        });
    let supervisor_thread = std::thread::Builder::new()
        .name("rc-daemon-supervisor".into())
        .spawn({
            let signals = Arc::clone(&signals);
            move || run_supervisor_loop(signals)
        });

    report_status(SERVICE_RUNNING, 0);

    // 零轮询阻塞等待停机内核事件
    let _ = WaitForSingleObject(signals.stop_event.raw(), INFINITE);
    stop_flag.store(true, Ordering::SeqCst);

    report_status(SERVICE_STOP_PENDING, 5_000);
    if let Ok(t) = pipe_thread {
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

/// 管道 IPC 服务循环：应答本机进程的生命周期与 `send-sas` 请求。
fn pipe_serve_loop(stop: &AtomicBool, signals: &SupervisorSignals) {
    let security = match PipeSecurity::interactive_only() {
        Ok(security) => security,
        Err(err) => {
            tracing::error!("[rc-daemon] 管道安全描述符创建失败：{err}");
            return;
        }
    };
    let server = match PipeServer::create(PIPE_NAME, MAX_FRAME_BYTES, Some(security.attributes())) {
        Ok(server) => server,
        Err(err) => {
            tracing::error!("[rc-daemon] 管道创建失败：{err}");
            return;
        }
    };
    while !stop.load(Ordering::SeqCst) && !STOP.load(Ordering::SeqCst) {
        if !server.wait_client(stop) {
            break;
        }
        let frame = match server.read_frame() {
            Ok(frame) => frame,
            Err(_) => {
                server.finish_session();
                continue;
            }
        };
        let response = match parse_request(frame.trim_end_matches(['\n', '\r'])) {
            Ok(request) => {
                let caller = pipe_client_identity(server.raw_handle());
                let console = console_identity();
                let console = console
                    .as_ref()
                    .map(|(session_id, sid)| (*session_id, sid.as_slice()));
                match authorize(&request, caller.as_ref(), console) {
                    Ok(()) => execute(request, signals),
                    Err(reason) => {
                        tracing::warn!("[rc-daemon] 拒绝请求 {request:?}：{reason}");
                        Response::err(format!("拒绝：{reason}"))
                    }
                }
            }
            Err(err) => Response::err(err),
        };
        let _ = server.write_frame(&render_response(&response));
        server.finish_session();
    }
}

/// 当前活动控制台会话及其登录用户 `(会话号, 用户 SID)`；没有登录桌面时为 `None`。
fn console_identity() -> Option<(u32, Vec<u8>)> {
    let session_id = active_console_session_id()?;
    Some((session_id, session_user_sid(session_id)?))
}

/// 执行一条已通过鉴权的请求。
fn execute(request: Request, signals: &SupervisorSignals) -> Response {
    match request {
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
        Request::Status => Response::ok_json(format!(
            "{{\"version\":\"{}\",\"agent\":\"{}\",\"standdown\":{},\"uptime_sec\":{}}}",
            env!("CARGO_PKG_VERSION"),
            AGENT_EXE,
            signals.standdown.load(Ordering::SeqCst),
            uptime_sec()
        )),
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
        Request::StopDaemon => {
            STOP.store(true, Ordering::SeqCst);
            signals.stop_event.set();
            signals.wake();
            Response::ok_json("{}".to_string())
        }
    }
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
/// - `purge == false`（设置页主动关闭服务）：记录 `ServiceOptOut=1`，后续自动更新尊重用户意愿；
/// - `purge == true`（卸载器 `teardown --purge`）：彻底删除 `HKLM\SOFTWARE\RabbitControl` 子树零残余。
pub fn teardown(purge: bool) -> Result<(), String> {
    uninstall()?;
    if purge {
        registry::purge_registry_tree()?;
    } else if let Err(err) = registry::set_service_opt_out(true) {
        tracing::warn!("[rc-daemon] 写入 ServiceOptOut=1 失败：{err}");
    }
    Ok(())
}

/// CLI status：优先查 SCM；SCM 不可用时尝试管道 Ping（区分服务未装 vs 停止）。
pub fn status() -> Result<(), String> {
    unsafe {
        let scm = OpenSCManagerW(None, None, SERVICE_QUERY_STATUS);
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
