//! Session N `LocalSystem` 极简无状态桌面辅助器（`desktop-helper`）。
//!
//! 安全与并发不变量：
//! - 绝不调用 `rc_platform_win::register_all()`，零网络、零认证、零文件业务、零 UI、零子进程；
//! - 单实例锁 `Global\RabbitControlDesktopHelper-s{S}`（`SYSTEM+BA`）与具名停止事件
//!   `Global\RabbitControlDesktopHelperStop-s{S}`（`SYSTEM+BA`）；
//! - 监听 `\\.\pipe\rabbitcontrol-desktop-s{S}`（`ConcurrentPipeServer`，首实例 `FILE_FLAG_FIRST_PIPE_INSTANCE`）；
//! - 每条连接先做单句柄四重鉴权（[`crate::security::authenticate_desktop_client`]），拒绝非白名单进程；
//! - 采集会话顶替仅通过每连接独立 `Arc<OwnedEvent>`（`conn_cancel`）通知旧连接在自身线程安全撤单，
//!   **严禁跨线程对裸管道句柄调 `CancelIoEx`**；
//! - 全部输入请求复用唯一常驻无窗线程 `rc-helper-input`（`mpsc::sync_channel(64)`），支持多连接安全并发。

#![allow(unsafe_code)] // Mutex / Named Stop Event FFI 边界

pub mod capture;
pub mod input;
pub mod prelogin_gate;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::Threading::{CreateEventW, CreateMutexW, INFINITE};

use rc_appcore::app_log::{LogConfig, LogLevel, DEFAULT_RETENTION_DAYS};
use rc_appcore::desktop_ipc::{
    decode_request, desktop_pipe_name, encode_response, DesktopRequest, DesktopResponse,
};
use rc_appcore::named_pipe::{
    encode_wide, AtomicWriteError, ConcurrentPipeServer, LengthPrefixedPipe, OwnedEvent, PipeError,
    PipeSecurity, MAX_LENGTH_PREFIXED_FRAME_BYTES,
};
use zeroize::Zeroize;

use crate::registry::ensure_programdata_logs_dir;
use crate::security::{
    authenticate_desktop_client, AuthenticatedClient, PIPE_SDDL, SYSTEM_ADMIN_ONLY_SDDL,
};
use crate::supervisor::{helper_mutex_name, helper_stop_event_name};

use self::capture::{CaptureReply, HelperCaptureDispatcher};
use self::input::{HelperInputDispatcher, ScreenBounds};
use self::prelogin_gate::PreloginGate;

/// 首帧握手超时（毫秒）：已连入但长时间不发首条指令的空闲连接直接断开。
const FIRST_FRAME_TIMEOUT_MS: u32 = 5_000;
/// 写回响应帧的超时（毫秒）。
const WRITE_REPLY_TIMEOUT_MS: u32 = 2_000;

/// 单实例互斥量 RAII 守卫。
struct OwnedMutex(HANDLE);

impl Drop for OwnedMutex {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// 进程内共享调度上下文。
struct HelperShared {
    session_id: u32,
    stop_event: Arc<OwnedEvent>,
    prelogin_gate: Arc<PreloginGate>,
    capture: Arc<HelperCaptureDispatcher>,
    input: Arc<HelperInputDispatcher>,
    active_capture_cancel: Mutex<Option<(u64, Arc<OwnedEvent>)>>,
    next_capture_token: AtomicU64,
}

/// Session N `desktop-helper` 进程主入口。
pub fn run_desktop_helper(session_id: u32) -> Result<(), String> {
    if session_id == 0 {
        return Err("desktop-helper 不能运行在 Session 0".to_string());
    }
    match ensure_programdata_logs_dir() {
        Ok(logs_dir) => {
            let log_cfg = LogConfig {
                enabled: true,
                level: LogLevel::Info,
                retention_days: DEFAULT_RETENTION_DAYS,
            };
            let kind = format!("helper-s{session_id}");
            if let Err(err) = rc_appcore::app_log::init_in_dir(&logs_dir, &kind, &log_cfg) {
                eprintln!("[desktop-helper] 日志初始化失败：{err}");
            }
        }
        Err(err) => {
            eprintln!("[desktop-helper] 受保护日志目录校验失败（fail-closed 跳过文件日志）：{err}");
        }
    }
    tracing::info!(
        "[desktop-helper] 启动（session={session_id}，pid={}）",
        std::process::id()
    );

    // 1. 单实例互斥量（SYSTEM+BA DACL）
    let strict_sec = PipeSecurity::from_sddl(SYSTEM_ADMIN_ONLY_SDDL)
        .map_err(|e| format!("构造单实例互斥量 SDDL 失败：{e}"))?;
    let strict_sa = strict_sec.attributes();
    let mutex_name = encode_wide(&helper_mutex_name(session_id));
    let mutex_raw = unsafe { CreateMutexW(Some(&strict_sa), true, PCWSTR(mutex_name.as_ptr())) }
        .map_err(|e| format!("创建单实例互斥量失败：{e}"))?;
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = CloseHandle(mutex_raw);
        }
        tracing::info!("[desktop-helper] Session {session_id} 已有实例运行，主动退出");
        return Ok(());
    }
    let _mutex_guard = OwnedMutex(mutex_raw);

    // 2. 打开或创建由监管进程控制的 SYSTEM+BA 具名停止事件
    let stop_name = encode_wide(&helper_stop_event_name(session_id));
    let stop_raw =
        unsafe { CreateEventW(Some(&strict_sa), true, false, PCWSTR(stop_name.as_ptr())) }
            .map_err(|e| format!("打开停止事件失败：{e}"))?;
    let stop_event = Arc::new(
        OwnedEvent::from_raw(stop_raw).ok_or_else(|| "CreateEventW 返回无效句柄".to_string())?,
    );

    // 2.5 打开/创建登录前零泄露三重门禁（监听 Global\RabbitControlPreloginRevoked-s{S}）
    let prelogin_gate = Arc::new(PreloginGate::open_or_create(session_id)?);

    // 3. 拉起唯一常驻无窗采集线程与输入线程
    let capture = Arc::new(HelperCaptureDispatcher::start(Arc::clone(&prelogin_gate))?);
    let input = Arc::new(HelperInputDispatcher::start(Arc::clone(&prelogin_gate))?);

    let pipe_name = desktop_pipe_name(session_id);
    let mut server = ConcurrentPipeServer::create(
        &pipe_name,
        Some(PIPE_SDDL),
        16,
        MAX_LENGTH_PREFIXED_FRAME_BYTES,
    )
    .map_err(|e| format!("创建桌面辅助器管道 {pipe_name} 失败：{e}"))?;

    let shared = Arc::new(HelperShared {
        session_id,
        stop_event: Arc::clone(&stop_event),
        prelogin_gate,
        capture,
        input,
        active_capture_cancel: Mutex::new(None),
        next_capture_token: AtomicU64::new(1),
    });

    tracing::info!("[desktop-helper] 正在监听 {pipe_name}");
    let mut conn_threads: Vec<JoinHandle<()>> = Vec::new();
    while !stop_event.is_signaled() {
        // 顺手清理已经退出的连接线程，防止长运行进程句柄累积
        conn_threads.retain(|h| !h.is_finished());

        match server.accept(&stop_event) {
            Ok(Some(pipe)) => {
                let shared_conn = Arc::clone(&shared);
                match std::thread::Builder::new()
                    .name(format!("rc-helper-conn-s{session_id}"))
                    .spawn(move || handle_connection(pipe, shared_conn))
                {
                    Ok(handle) => conn_threads.push(handle),
                    Err(err) => {
                        tracing::warn!("[desktop-helper] 启动连接处理线程失败：{err}");
                    }
                }
            }
            Ok(None) => break,
            Err(err) => {
                tracing::warn!("[desktop-helper] accept 异常：{err}");
                if stop_event.is_signaled() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }

    // 优雅停机：先触发所有在途采集连接取消，再汇合全部连接线程，最后销毁采集/输入工作线程
    stop_event.set();
    if let Some((_, cancel)) = shared
        .active_capture_cancel
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        cancel.set();
    }
    for handle in conn_threads {
        let _ = handle.join();
    }
    tracing::info!("[desktop-helper] Session {session_id} 已优雅退出");
    Ok(())
}

fn handle_connection(conn: LengthPrefixedPipe, shared: Arc<HelperShared>) {
    // 读取任何字节之前先执行单句柄四重校验
    let client = match authenticate_desktop_client(conn.raw_handle(), shared.session_id) {
        Ok(client) => client,
        Err(reason) => {
            tracing::warn!("[desktop-helper] 拒绝未授权连接：{reason}");
            return;
        }
    };
    let client = Arc::new(client);
    // 登录前客户端在首帧前即完成吊销事件 + WTSQueryUserToken 实查：
    // 防止登录后陈旧登录前连接抢占 active_capture_cancel 并打断已登录用户的采集会话。
    if client.is_prelogin_client
        && (shared.prelogin_gate.is_revoked_signaled()
            || shared.prelogin_gate.has_logged_in_user_fresh())
    {
        tracing::info!(
            "[desktop-helper] 登录前客户端(pid={})在建连阶段命中吊销或已登录态，立即拒绝连接",
            client.pid
        );
        return;
    }

    // 读取首帧以判定本连接是 Capture 会话还是 Input 会话
    let first_cancels = if client.is_prelogin_client {
        vec![
            shared.stop_event.raw(),
            shared.prelogin_gate.revoked_event_raw(),
        ]
    } else {
        vec![shared.stop_event.raw()]
    };
    let mut first_raw = match conn.read_frame(FIRST_FRAME_TIMEOUT_MS, &first_cancels) {
        Ok(raw) => raw,
        Err(PipeError::Cancelled | PipeError::BrokenPipe) => return,
        Err(err) => {
            tracing::debug!("[desktop-helper] 首帧读取失败（pid={}）：{err}", client.pid);
            return;
        }
    };
    let first_decoded = decode_request(&first_raw);
    first_raw.zeroize();
    let first_req = match first_decoded {
        Ok(req) => req,
        Err(err) => {
            let _ = send_simple_response(
                &conn,
                &DesktopResponse::Error { message: err },
                &first_cancels,
            );
            return;
        }
    };

    match first_req {
        DesktopRequest::CaptureStart { .. }
        | DesktopRequest::AcquireFrame { .. }
        | DesktopRequest::CaptureStop => {
            run_capture_connection(conn, client, first_req, shared);
        }
        other => {
            run_input_connection(conn, client, other, shared);
        }
    }
}

fn run_capture_connection(
    conn: LengthPrefixedPipe,
    client: Arc<AuthenticatedClient>,
    first_req: DesktopRequest,
    shared: Arc<HelperShared>,
) {
    // 读完首帧后、抢占 active_capture_cancel 前再次核查登录前零泄露门禁（消除 5s 读帧窗口 TOCTOU）
    if client.is_prelogin_client
        && (shared.prelogin_gate.is_revoked_signaled()
            || shared.prelogin_gate.has_logged_in_user_fresh())
    {
        tracing::info!(
            "[desktop-helper] 登录前采集客户端(pid={})首帧后命中吊销/已登录态，拒绝抢占活跃采集会话",
            client.pid
        );
        return;
    }
    let Ok(conn_cancel) = OwnedEvent::new_manual_reset() else {
        return;
    };
    let conn_cancel = Arc::new(conn_cancel);
    let session_token = shared.next_capture_token.fetch_add(1, Ordering::Relaxed);

    // 顶替旧采集连接：只对其独立 Arc<OwnedEvent> 调 set()，严禁跨线程裸句柄 CancelIoEx！
    {
        let mut active = shared
            .active_capture_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((_, prev_cancel)) = active.replace((session_token, Arc::clone(&conn_cancel))) {
            prev_cancel.set();
        }
    }

    let cancel_handles: Vec<HANDLE> = if client.is_prelogin_client {
        vec![
            shared.stop_event.raw(),
            conn_cancel.raw(),
            shared.prelogin_gate.revoked_event_raw(),
        ]
    } else {
        vec![shared.stop_event.raw(), conn_cancel.raw()]
    };
    let mut next_req = Some(first_req);
    while !shared.stop_event.is_signaled() && !conn_cancel.is_signaled() {
        if client.is_prelogin_client && shared.prelogin_gate.is_revoked_signaled() {
            tracing::info!(
                "[desktop-helper] 登录前采集连接(pid={})收到吊销信号，立即断开",
                client.pid
            );
            break;
        }
        let req = match next_req.take() {
            Some(r) => r,
            None => match conn.read_frame(INFINITE, &cancel_handles) {
                Ok(mut raw) => {
                    let decoded = decode_request(&raw);
                    raw.zeroize();
                    match decoded {
                        Ok(r) => r,
                        Err(err) => {
                            let _ = send_simple_response(
                                &conn,
                                &DesktopResponse::Error { message: err },
                                &cancel_handles,
                            );
                            break;
                        }
                    }
                }
                Err(PipeError::Cancelled | PipeError::BrokenPipe) => break,
                Err(err) => {
                    tracing::debug!(
                        "[desktop-helper] 采集连接读取失败（pid={}）：{err}",
                        client.pid
                    );
                    break;
                }
            },
        };

        let should_stop = matches!(req, DesktopRequest::CaptureStop);
        let reply = shared
            .capture
            .execute(session_token, Arc::clone(&client), req);
        match reply {
            CaptureReply::Plain(resp) => {
                if send_simple_response(&conn, &resp, &cancel_handles).is_err() {
                    break;
                }
            }
            CaptureReply::Revoked(resp) => {
                let _ = send_simple_response(&conn, &resp, &[shared.stop_event.raw()]);
                tracing::info!(
                    "[desktop-helper] 登录前采集连接(pid={})触发零泄露门禁，立即关闭管道",
                    client.pid
                );
                break;
            }
            CaptureReply::WithRemoteHandles {
                response,
                mut guards,
            } => {
                let encoded = match encode_response(&response) {
                    Ok(b) => b,
                    Err(_) => {
                        // 编码失败，0 字节写入管道 -> drop(guards) 自动 DUPLICATE_CLOSE_SOURCE 回收远端句柄
                        drop(guards);
                        break;
                    }
                };
                match conn.write_frame_atomic_report(
                    &encoded,
                    WRITE_REPLY_TIMEOUT_MS,
                    &cancel_handles,
                ) {
                    Ok(()) => {
                        for g in &mut guards {
                            g.mark_delivered();
                        }
                    }
                    Err(AtomicWriteError::ZeroBytesDelivered(err)) => {
                        tracing::debug!(
                            "[desktop-helper] SurfaceReady 未送达（0 字节），回收远端句柄（pid={}）：{err}",
                            client.pid
                        );
                        drop(guards);
                        break;
                    }
                    Err(AtomicWriteError::PartiallyDelivered(err)) => {
                        tracing::warn!(
                            "[desktop-helper] SurfaceReady 部分写入异常（pid={}）：{err}",
                            client.pid
                        );
                        // 保守标记 delivered，绝不远程误关客户端可能已读取甚至复用的句柄
                        for g in &mut guards {
                            g.mark_delivered();
                        }
                        break;
                    }
                }
            }
        }
        if should_stop {
            break;
        }
    }

    // 仅当本连接仍为当前活跃采集会话时释放 GPU 资源（避免旧连接顶替退出误杀新连接纹理）
    shared.capture.release_session(session_token);
    let mut active = shared
        .active_capture_cancel
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if active
        .as_ref()
        .is_some_and(|(tok, _)| *tok == session_token)
    {
        *active = None;
    }
}

fn run_input_connection(
    conn: LengthPrefixedPipe,
    client: Arc<AuthenticatedClient>,
    first_req: DesktopRequest,
    shared: Arc<HelperShared>,
) {
    let cancel_handles: Vec<HANDLE> = if client.is_prelogin_client {
        vec![
            shared.stop_event.raw(),
            shared.prelogin_gate.revoked_event_raw(),
        ]
    } else {
        vec![shared.stop_event.raw()]
    };
    let mut conn_bounds = ScreenBounds::default();
    let mut next_req = Some(first_req);
    while !shared.stop_event.is_signaled() {
        if client.is_prelogin_client && shared.prelogin_gate.is_revoked_signaled() {
            tracing::info!(
                "[desktop-helper] 登录前输入连接(pid={})收到吊销信号，立即断开",
                client.pid
            );
            break;
        }
        let req = match next_req.take() {
            Some(r) => r,
            None => match conn.read_frame(INFINITE, &cancel_handles) {
                Ok(mut raw) => {
                    let decoded = decode_request(&raw);
                    raw.zeroize();
                    match decoded {
                        Ok(r) => r,
                        Err(err) => {
                            let _ = send_simple_response(
                                &conn,
                                &DesktopResponse::Error { message: err },
                                &cancel_handles,
                            );
                            break;
                        }
                    }
                }
                Err(PipeError::Cancelled | PipeError::BrokenPipe) => break,
                Err(err) => {
                    tracing::debug!(
                        "[desktop-helper] 输入连接读取失败（pid={}）：{err}",
                        client.pid
                    );
                    break;
                }
            },
        };

        let (resp, should_close) =
            shared
                .input
                .execute(&mut conn_bounds, req, client.is_prelogin_client);
        if should_close {
            let _ = send_simple_response(&conn, &resp, &[shared.stop_event.raw()]);
            tracing::info!(
                "[desktop-helper] 登录前输入连接(pid={})触发零泄露门禁，拒绝注入并立即关闭管道",
                client.pid
            );
            break;
        }
        if send_simple_response(&conn, &resp, &cancel_handles).is_err() {
            break;
        }
    }
}

fn send_simple_response(
    conn: &LengthPrefixedPipe,
    resp: &DesktopResponse,
    cancel_handles: &[HANDLE],
) -> Result<(), PipeError> {
    let encoded = encode_response(resp).map_err(PipeError::Io)?;
    conn.write_frame(&encoded, WRITE_REPLY_TIMEOUT_MS, cancel_handles)
}
