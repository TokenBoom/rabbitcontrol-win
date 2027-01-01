//! 响应主界面 / 守护服务 / 诊断工具经命名管道发来的请求（协议见 `rc_appcore::agent_ipc`）。
//!
//! 并发与安全不变量：
//! - **8 实例并发消息管道池 + 有界 8 线程池**：彻底消除单连接串行阻塞，支持 `ERROR_MORE_DATA` 续读至 `512 KiB`；
//! - **跨权限正确鉴权**：`read_frame` 之后调 `impersonate_pipe_client_identity`：
//!   - `is_system || is_admin` 直接放行（不调 `OpenProcess`，避免 Medium IL 进程遭遇 `ERROR_ACCESS_DENIED (5)`）；
//!   - 普通同用户要求 `Integrity >= Medium` + `verify_client_process_same_dir(["rabbitcontrol-win.exe", "rc-host-agent.exe"])`；
//! - **严格无锁转发与并发配额**：`RequestConnect`（并发上限 `<= 2`，超时封顶 `10s`）、`SendConnectCancel`、
//!   `RequestWol`、`ForceDisconnectRemote` 均短锁克隆 `Arc<SignalClientHandle>` 后**释放 `engine.lock()`** 执行；
//!   `Ping` 与 `CancelConnect` 全程零 `engine.lock()`；
//! - **`Request::GuiOnline` 退化为无操作兼容回执**：绝不触发让位或断开被控会话（托盘开/关 GUI 0 重连）。

#![allow(unsafe_code)]

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use rc_appcore::agent_ipc::{self, AgentSnapshot, ConnectGrantReply, Request, Response};
use rc_appcore::auth_text;
use rc_appcore::named_pipe::{
    ConcurrentMessagePipeServer, MessagePipeConnection, OwnedEvent, MAX_MESSAGE_FRAME_BYTES,
};
use rc_client_core::app_prefs::ConnectionMode;
use rc_win32core::session_probe::{
    current_user_sid_bytes, current_user_sid_string, impersonate_pipe_client_identity,
    ImpersonatedPipeClient,
};
use rc_win32core::token::verify_client_process_same_dir;
use serde_json::json;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Pipes::GetNamedPipeClientProcessId;
use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

use crate::diag_log;
use crate::engine::{Engine, EngineEvent, TrayView};

/// 管道并发工作线程数（与 8 实例管道池对齐）。
const PIPE_WORKER_COUNT: usize = 8;
/// `RequestConnect` 最大并发数（至少预留 6 个管道槽给 `Snapshot` / `Ping` / `AcquireP2pUdpPort`）。
const MAX_CONCURRENT_CONNECTS: usize = 2;
/// `ProbeTcpExternalAddr` / `ExchangeTcpPunchCoord` 共享最大并发数（防止占满 8 管道池）。
const MAX_CONCURRENT_TCP_P2P: usize = 2;
/// `RequestConnect` 单次最大超时（毫秒）。
const MAX_CONNECT_TIMEOUT_MS: u64 = 10_000;
/// 服务端单帧读写超时（毫秒）。
const SERVER_IO_TIMEOUT_MS: u32 = 5_000;
/// `CancelTable` 有界容量（防未匹配 `CancelConnect` 导致内存增长）。
const MAX_CANCEL_TABLE_ENTRIES: usize = 64;
/// 同用户调用方允许的同目录白名单可执行文件名（完整后台管理权）。
const ALLOWED_USER_CLIENTS: &[&str] = &["rabbitcontrol-win.exe", "rc-host-agent.exe"];
/// 最小权限 CLI 客户端白名单（仅允许状态探测、出站建连代理、局域网查询与 UDP 租约）。
const ALLOWED_CTL_CLIENTS: &[&str] = &["rcctl.exe"];

/// 引擎状态出口：界面线程据此刷新托盘与审批窗。
pub trait EventSink: Send + Sync {
    /// 发布最新状态（不触发界面重绘）。
    fn publish(&self, view: TrayView, snapshot: AgentSnapshot);
    /// 推送需要界面处理的事件（会唤醒界面线程）。
    fn push(&self, events: Vec<EngineEvent>);
}

/// 进程级动作（由 `app` 注入）。
pub struct Hooks {
    /// 打开或激活主界面。
    pub open_gui: Box<dyn Fn() + Send + Sync>,
    /// 整体退出（`privileged=true` 表示 `SYSTEM`/管理员调用，豁免安全锁定门禁）。
    pub quit: Box<dyn Fn(bool) + Send + Sync>,
    /// 优雅停机（发送指定 `ByeReason`，**不置 `USER_QUIT`、不调 `standdown()`**）。
    pub shutdown: Box<dyn Fn(bool) + Send + Sync>,
    /// 通知引擎线程异步重载认证/证书（`logout=true` 立即停服登出）。
    pub reload_auth_and_certs: Box<dyn Fn(bool) + Send + Sync>,
}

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

/// RAII 建连/TCP-P2P 并发配额守卫。
struct BoundedSlotGuard {
    counter: Arc<AtomicUsize>,
}

impl BoundedSlotGuard {
    fn try_acquire(counter: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        let mut cur = counter.load(Ordering::Acquire);
        loop {
            if cur >= max {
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

impl Drop for BoundedSlotGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

/// 单个在途 `ExchangeTcpPunchCoord` 的 RAII 取消句柄（独立叶锁，绝不与 `engine` 锁嵌套）。
struct TcpPunchCancelGuard<'a> {
    ctx: &'a WorkerCtx,
    session_id: String,
    flag: Arc<AtomicBool>,
    registered: bool,
}

impl TcpPunchCancelGuard<'_> {
    fn flag(&self) -> &AtomicBool {
        &self.flag
    }
}

impl Drop for TcpPunchCancelGuard<'_> {
    fn drop(&mut self) {
        if !self.registered {
            return;
        }
        let mut map = self
            .ctx
            .tcp_punch_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(list) = map.get_mut(&self.session_id) {
            list.retain(|f| !Arc::ptr_eq(f, &self.flag));
            if list.is_empty() {
                map.remove(&self.session_id);
            }
        }
    }
}

/// 轻量建连取消表（完全独立于 `Engine` 锁，支持乱序预取消与自动清理）。
#[derive(Default)]
struct CancelTable {
    entries: Mutex<HashMap<u64, Arc<AtomicBool>>>,
}

impl CancelTable {
    fn evict_one(map: &mut HashMap<u64, Arc<AtomicBool>>) {
        // 优先淘汰已取消的过期条目，绝不淘汰正在执行中的活跃建连（flag == false）
        if let Some(stale_key) = map
            .iter()
            .find_map(|(&k, v)| v.load(Ordering::Acquire).then_some(k))
        {
            map.remove(&stale_key);
        } else if let Some(&any_key) = map.keys().next() {
            map.remove(&any_key);
        }
    }

    fn register(&self, request_id: u64) -> (Arc<AtomicBool>, bool) {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get(&request_id) {
            if existing.load(Ordering::Acquire) {
                // `CancelConnect` 抢先到达：直接消费并返回已取消
                let flag = map.remove(&request_id).expect("刚命中键");
                return (flag, true);
            }
            return (Arc::clone(existing), false);
        }
        if map.len() >= MAX_CANCEL_TABLE_ENTRIES {
            Self::evict_one(&mut map);
        }
        let flag = Arc::new(AtomicBool::new(false));
        map.insert(request_id, Arc::clone(&flag));
        (flag, false)
    }

    fn cancel(&self, request_id: u64) {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(flag) = map.get(&request_id) {
            flag.store(true, Ordering::Release);
            return;
        }
        if map.len() >= MAX_CANCEL_TABLE_ENTRIES {
            Self::evict_one(&mut map);
        }
        map.insert(request_id, Arc::new(AtomicBool::new(true)));
    }

    fn remove(&self, request_id: u64) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&request_id);
    }
}

struct CancelEntryGuard<'a> {
    table: &'a CancelTable,
    request_id: u64,
}

impl Drop for CancelEntryGuard<'_> {
    fn drop(&mut self) {
        self.table.remove(self.request_id);
    }
}

/// 停机可中断的有界连接分发队列。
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

    fn push(&self, conn: MessagePipeConnection, stop_event: &OwnedEvent) -> bool {
        let mut guard = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        while guard.len() >= self.capacity
            && !self.closed.load(Ordering::Acquire)
            && !stop_event.is_signaled()
        {
            let (next, _) = self
                .not_full
                .wait_timeout(guard, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
        if self.closed.load(Ordering::Acquire) || stop_event.is_signaled() {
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

struct WorkerCtx {
    engine: Arc<Mutex<Engine>>,
    hooks: Arc<Hooks>,
    sink: Arc<dyn EventSink>,
    stop_event: Arc<OwnedEvent>,
    stop_flag: AtomicBool,
    own_sid: Option<Vec<u8>>,
    enforce_same_dir: bool,
    connect_slots: Arc<AtomicUsize>,
    tcp_p2p_slots: Arc<AtomicUsize>,
    cancels: Arc<CancelTable>,
    tcp_punch_cancels: Mutex<HashMap<String, Vec<Arc<AtomicBool>>>>,
}

impl WorkerCtx {
    fn register_tcp_punch_cancel(&self, session_id: &str) -> TcpPunchCancelGuard<'_> {
        let sid = session_id.trim().to_string();
        let flag = Arc::new(AtomicBool::new(false));
        let mut map = self
            .tcp_punch_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.stop_flag.load(Ordering::Acquire) || self.stop_event.is_signaled() {
            flag.store(true, Ordering::Release);
            return TcpPunchCancelGuard {
                ctx: self,
                session_id: sid,
                flag,
                registered: false,
            };
        }
        map.entry(sid.clone()).or_default().push(Arc::clone(&flag));
        TcpPunchCancelGuard {
            ctx: self,
            session_id: sid,
            flag,
            registered: true,
        }
    }

    fn cancel_tcp_punch_session(&self, session_id: &str) {
        let sid = session_id.trim();
        if sid.is_empty() {
            return;
        }
        let map = self
            .tcp_punch_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(list) = map.get(sid) {
            for f in list {
                f.store(true, Ordering::Release);
            }
        }
    }

    fn cancel_all_tcp_punches(&self) {
        let map = self
            .tcp_punch_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for list in map.values() {
            for f in list {
                f.store(true, Ordering::Release);
            }
        }
    }
}

/// 在当前线程运行 8 并发用户态代理管道服务，直到 `stop_event` 置位。
pub fn serve(
    engine: Arc<Mutex<Engine>>,
    hooks: Arc<Hooks>,
    sink: Arc<dyn EventSink>,
    stop_event: Arc<OwnedEvent>,
) {
    let Some(user_sid) = current_user_sid_string() else {
        diag_log!("无法解析当前用户 SID，拒绝启动开放权限管道服务");
        return;
    };
    let sddl = format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;{user_sid})");
    serve_named_inner(
        &agent_ipc::pipe_name(),
        Some(&sddl),
        true,
        engine,
        hooks,
        sink,
        stop_event,
    );
}

/// [`serve`] 的测试入口：指定管道名并放宽同目录可执行文件名检查（仍保留 SID 与完整性鉴权）。
pub fn serve_named(
    pipe: &str,
    engine: Arc<Mutex<Engine>>,
    hooks: Arc<Hooks>,
    sink: Arc<dyn EventSink>,
    stop_event: Arc<OwnedEvent>,
) {
    serve_named_inner(pipe, None, false, engine, hooks, sink, stop_event);
}

fn serve_named_inner(
    pipe: &str,
    sddl: Option<&str>,
    enforce_same_dir: bool,
    engine: Arc<Mutex<Engine>>,
    hooks: Arc<Hooks>,
    sink: Arc<dyn EventSink>,
    stop_event: Arc<OwnedEvent>,
) {
    let mut server = match ConcurrentMessagePipeServer::create(
        pipe,
        sddl,
        PIPE_WORKER_COUNT as u32,
        MAX_MESSAGE_FRAME_BYTES,
    ) {
        Ok(server) => server,
        Err(err) => {
            diag_log!("并发管道服务无法创建 {pipe}：{err}");
            return;
        }
    };
    diag_log!("并发管道服务已就绪：{pipe}（{PIPE_WORKER_COUNT} 并发槽）");

    let queue = Arc::new(BoundedConnQueue::new(PIPE_WORKER_COUNT + 1));
    let ctx = Arc::new(WorkerCtx {
        engine,
        hooks,
        sink,
        stop_event: Arc::clone(&stop_event),
        stop_flag: AtomicBool::new(false),
        own_sid: current_user_sid_bytes(),
        enforce_same_dir,
        connect_slots: Arc::new(AtomicUsize::new(0)),
        tcp_p2p_slots: Arc::new(AtomicUsize::new(0)),
        cancels: Arc::new(CancelTable::default()),
        tcp_punch_cancels: Mutex::new(HashMap::new()),
    });

    let mut workers = Vec::with_capacity(PIPE_WORKER_COUNT);
    for idx in 0..PIPE_WORKER_COUNT {
        let q = Arc::clone(&queue);
        let c = Arc::clone(&ctx);
        if let Ok(handle) = std::thread::Builder::new()
            .name(format!("rc-agent-ipc-w{idx}"))
            .spawn(move || {
                while let Some(conn) = q.pop() {
                    handle_connection(conn, &c);
                }
            })
        {
            workers.push(handle);
        }
    }
    if workers.is_empty() {
        diag_log!("并发管道工作线程池启动全部失败，中止管道服务");
        return;
    }

    while !stop_event.is_signaled() {
        match server.accept(&stop_event) {
            Ok(Some(conn)) => {
                if !queue.push(conn, &stop_event) {
                    break;
                }
            }
            Ok(None) => break,
            Err(err) => {
                diag_log!("管道 accept 异常：{err}");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    ctx.stop_flag.store(true, Ordering::Release);
    ctx.cancel_all_tcp_punches();
    queue.close();
    for worker in workers {
        let _ = worker.join();
    }
}

fn handle_connection(conn: MessagePipeConnection, ctx: &WorkerCtx) {
    let cancel = [ctx.stop_event.raw()];
    let frame = match conn.read_frame(&cancel, SERVER_IO_TIMEOUT_MS) {
        Ok(frame) => frame,
        Err(_) => {
            conn.finish_session(&cancel);
            return;
        }
    };

    // Win32 前置条件：必须在完成至少一次 ReadFile 之后调用 ImpersonateNamedPipeClient
    let auth = authorize_client(
        conn.raw_handle(),
        ctx.own_sid.as_deref(),
        ctx.enforce_same_dir,
    );
    let mut is_stop_op = false;
    let response = match auth {
        Err(reason) => {
            diag_log!("拒绝未授权管道访问：{reason}");
            Response::err(reason)
        }
        Ok((caller, is_ctl_client)) => {
            match serde_json::from_str::<Request>(frame.trim_end_matches(['\n', '\r'])) {
                Ok(request) => {
                    if is_ctl_client && !is_ctl_allowed(&request) {
                        Response::err("拒绝 rcctl.exe 访问该后台管理接口")
                    } else {
                        is_stop_op = matches!(request, Request::Shutdown { .. } | Request::Quit);
                        if matches!(
                            request,
                            Request::Snapshot | Request::DrainSignalEvents { .. } | Request::Ping
                        ) {
                            tracing::trace!("管道请求：{request:?}");
                        } else {
                            tracing::debug!("管道请求：{request:?}");
                        }
                        handle_request(ctx, &caller, request)
                    }
                }
                Err(err) => Response::err(format!("无法识别的请求：{err}")),
            }
        }
    };

    let wire = serde_json::to_string(&response).unwrap_or_else(|_| "{}".to_string());
    if is_stop_op {
        // 停机回执与连接收尾均不受 stop_event 提前取消，避免 DisconnectNamedPipe 冲掉内核缓冲里的 ACK
        if let Err(err) = conn.write_frame(&wire, &[], 500) {
            diag_log!("写入停机管道响应失败：{err}");
        }
        conn.finish_session(&[]);
    } else {
        if let Err(err) = conn.write_frame(&wire, &cancel, SERVER_IO_TIMEOUT_MS) {
            diag_log!("写入管道响应失败：{err}");
        }
        conn.finish_session(&cancel);
    }
}

fn authorize_client(
    pipe: HANDLE,
    own_sid: Option<&[u8]>,
    enforce_same_dir: bool,
) -> Result<(ImpersonatedPipeClient, bool), String> {
    let caller = impersonate_pipe_client_identity(pipe)
        .ok_or_else(|| "无法验证管道调用方身份".to_string())?;
    if caller.is_system || caller.is_admin {
        return Ok((caller, false));
    }
    if !caller.at_least_medium {
        return Err("拒绝低完整性进程访问后台代理".to_string());
    }
    let Some(expected_sid) = own_sid else {
        return Err("无法核对当前用户 SID".to_string());
    };
    if caller.sid.as_slice() != expected_sid {
        return Err("拒绝跨用户进程访问后台代理".to_string());
    }
    if enforce_same_dir {
        let mut client_pid = 0u32;
        if unsafe { GetNamedPipeClientProcessId(pipe, &mut client_pid) }.is_err() || client_pid == 0
        {
            return Err("无法读取管道调用方进程 ID".to_string());
        }
        let proc_raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, client_pid) }
            .map_err(|_| "无法打开调用方进程校验路径".to_string())?;
        if proc_raw.is_invalid() {
            return Err("调用方进程句柄无效".to_string());
        }
        let proc_guard = OwnedHandle(proc_raw);
        if verify_client_process_same_dir(proc_guard.0, ALLOWED_USER_CLIENTS) {
            return Ok((caller, false));
        }
        if verify_client_process_same_dir(proc_guard.0, ALLOWED_CTL_CLIENTS) {
            return Ok((caller, true));
        }
        return Err("拒绝非同目录白名单进程访问后台代理".to_string());
    }
    Ok((caller, false))
}

fn handle_request(ctx: &WorkerCtx, caller: &ImpersonatedPipeClient, request: Request) -> Response {
    // 1. 全程零 Engine 锁的快速路径
    match request {
        Request::Ping => {
            return Response::ok(json!({
                "version": env!("CARGO_PKG_VERSION"),
                "app_version": env!("CARGO_PKG_VERSION"),
                "pid": std::process::id(),
            }));
        }
        Request::CancelConnect { request_id } => {
            ctx.cancels.cancel(request_id);
            return Response::ok(serde_json::Value::Null);
        }
        Request::OpenGui => {
            (ctx.hooks.open_gui)();
            return Response::ok(serde_json::Value::Null);
        }
        Request::ReloadAuthAndCerts { logout } => {
            (ctx.hooks.reload_auth_and_certs)(logout);
            return Response::ok(serde_json::Value::Null);
        }
        Request::RefreshDeviceCert => {
            let triggered = ctx
                .engine
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .trigger_daemon_cert_sync();
            return Response::ok(json!({ "triggered": triggered }));
        }
        Request::Shutdown { session_switching } => {
            ctx.stop_flag.store(true, Ordering::Release);
            ctx.cancel_all_tcp_punches();
            (ctx.hooks.shutdown)(session_switching);
            return Response::ok(serde_json::Value::Null);
        }
        Request::RescueAndCloseVirtualDisplays => {
            let rescued = rc_platform_win::rescue_all_windows_to_main().unwrap_or(0);
            rc_vdd_win::force_release_local_driver();
            return Response::ok(json!({ "rescued": rescued }));
        }
        Request::ReloadMediaCaps => {
            let is_idle = {
                let guard = ctx.engine.lock().unwrap_or_else(|e| e.into_inner());
                let snap = guard.snapshot();
                !snap.session_active && snap.active_controllers.is_empty()
            };
            if !is_idle {
                return Response::ok(json!({ "reloaded": false, "idle": false }));
            }
            // 先用 150ms 短锁重载 Windows 规范缓存（并自愈可能被诊断覆盖的 hardware-caps-cache.json），
            // 再经 `sync_core_caps_after_win_cache_hit()` 同步 Core 缓存并在竞态覆写时自愈重试一次，
            // 最后无锁清除 `FORCE_REPROBE_PENDING`（避免二次重复持 `io.lock`）。
            let win_ok = rc_platform_win::media_caps::reload_from_disk_if_present();
            let core_ok = if win_ok {
                rc_platform_win::media_caps::sync_core_caps_after_win_cache_hit()
            } else {
                let ok = rc_client_core::codec_selector::reload_default_hardware_caps_from_disk();
                rc_platform_win::media_caps::clear_forced_reprobe_pending();
                ok
            };
            return Response::ok(json!({ "reloaded": core_ok || win_ok, "idle": true }));
        }
        Request::ReloadLogConfig => {
            if rc_win32core::is_prelogin_mode() {
                return Response::ok(serde_json::Value::Null);
            }
            // 串行化读盘与热更新，防止 8 管道工作线程并发乱序导致旧值覆盖最新 ui-prefs.json（叶锁，绝不与 ctx.engine 嵌套）。
            static LOG_CONFIG_RELOAD_LOCK: Mutex<()> = Mutex::new(());
            let _guard = LOG_CONFIG_RELOAD_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let prefs = rc_appcore::local_prefs::LocalPrefs::load_from(
                &rc_appcore::local_prefs::LocalPrefs::path(),
            );
            rc_appcore::app_log::reconfigure(&prefs.log_config());
            return Response::ok(serde_json::Value::Null);
        }
        Request::RequestConnect {
            request_id,
            target_id,
            timeout_ms,
            takeover,
            connection_mode,
        } => {
            return handle_request_connect(
                ctx,
                request_id,
                &target_id,
                timeout_ms,
                takeover,
                &connection_mode,
            );
        }
        Request::SendConnectCancel {
            session_id,
            target_id,
        } => {
            ctx.cancel_tcp_punch_session(&session_id);
            let signal = ctx
                .engine
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .signal_client();
            if let Some(signal) = signal {
                let target = (!target_id.trim().is_empty()).then_some(target_id);
                signal.send_connect_cancel(&session_id, target);
            }
            return Response::ok(serde_json::Value::Null);
        }
        Request::GetSignalProxyActive => {
            let signal = ctx
                .engine
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .signal_client();
            let active = signal.as_ref().is_some_and(|s| s.is_proxy_active());
            return Response::ok(json!({ "active": active }));
        }
        Request::ProbeTcpExternalAddr {
            outbound_iface,
            timeout_ms,
        } => {
            let Some(_slot) =
                BoundedSlotGuard::try_acquire(&ctx.tcp_p2p_slots, MAX_CONCURRENT_TCP_P2P)
            else {
                return Response::err("当前 TCP P2P 探测请求已达并发上限，请稍候重试");
            };
            let signal = ctx
                .engine
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .signal_client();
            let Some(signal) = signal else {
                return Response::err("信令未运行，请先登录");
            };
            let iface = outbound_iface.map(rc_client_core::net_iface::LocalInterface::from);
            let timeout = Duration::from_millis(timeout_ms.clamp(200, 4_000));
            return match signal.probe_tcp_external_addr(iface.as_ref(), timeout, &ctx.stop_flag) {
                Ok(outcome) => Response::ok(json!({ "outcome": outcome })),
                Err(probe_error) => Response::ok(json!({ "probe_error": probe_error })),
            };
        }
        Request::ExchangeTcpPunchCoord {
            target_id,
            session_id,
            public_tcp_addrs,
            lan_tcp_addrs,
            nonce,
            timeout_ms,
        } => {
            let Some(_slot) =
                BoundedSlotGuard::try_acquire(&ctx.tcp_p2p_slots, MAX_CONCURRENT_TCP_P2P)
            else {
                return Response::err("当前 TCP P2P 协调请求已达并发上限，请稍候重试");
            };
            let signal = ctx
                .engine
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .signal_client();
            let Some(signal) = signal else {
                return Response::err("信令未运行，请先登录");
            };
            let timeout = Duration::from_millis(timeout_ms.clamp(200, 5_000));
            let cancel_guard = ctx.register_tcp_punch_cancel(&session_id);
            return match signal.exchange_tcp_punch_coord(
                &target_id,
                &session_id,
                public_tcp_addrs,
                lan_tcp_addrs,
                nonce.as_deref(),
                timeout,
                cancel_guard.flag(),
            ) {
                Ok(coord) => Response::ok(json!({ "coord": coord })),
                Err(err) => Response::err(err),
            };
        }
        Request::RequestWol {
            target_id,
            timeout_ms,
        } => {
            let signal = ctx
                .engine
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .signal_client();
            let Some(signal) = signal else {
                return Response::err("信令未运行，请先登录");
            };
            let timeout = Duration::from_millis(timeout_ms.clamp(1_000, 15_000));
            return match signal.request_wol(&target_id, timeout) {
                Ok(ack) if ack.ok => Response::ok(json!({ "method": ack.method })),
                Ok(ack) => {
                    let msg = ack
                        .ui_error
                        .as_ref()
                        .map(auth_text::ui_error_text)
                        .or_else(|| (!ack.message.trim().is_empty()).then_some(ack.message))
                        .unwrap_or_else(|| "服务端拒绝了唤醒请求".to_string());
                    Response::err(msg)
                }
                Err(err) => Response::err(auth_text::ui_error_text(&err)),
            };
        }
        Request::RequestPowerAction {
            target_id,
            action,
            delay_secs,
            force,
            timeout_ms,
        } => {
            let signal = ctx
                .engine
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .signal_client();
            let Some(signal) = signal else {
                return Response::err("信令未运行，请先登录");
            };
            let Some(kind) = rc_client_core::platform::PowerActionKind::parse(&action) else {
                return Response::err("不支持的远程电源动作类型");
            };
            let timeout = Duration::from_millis(timeout_ms.clamp(1_000, 20_000));
            return match signal.request_power_action(&target_id, kind, delay_secs, force, timeout) {
                Ok(ack) => Response::ok(json!({ "ack": ack })),
                Err(ui_error) => Response::ok(json!({ "ui_error": ui_error })),
            };
        }
        Request::CancelPowerAction {
            request_id,
            target_id,
        } => {
            let signal = ctx
                .engine
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .signal_client();
            let Some(signal) = signal else {
                return Response::err("信令未运行，请先登录");
            };
            return match signal.cancel_power_action(&target_id, &request_id) {
                Ok(()) => Response::ok(serde_json::Value::Null),
                Err(err) => Response::err(err),
            };
        }
        Request::ForceDisconnectRemote {
            target_id,
            controller_device_id,
            session_id,
        } => {
            let signal = ctx
                .engine
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .signal_client();
            let Some(signal) = signal else {
                return Response::err("信令未运行，请先登录");
            };
            return match signal.force_disconnect_device(
                &target_id,
                controller_device_id.as_deref(),
                session_id.as_deref(),
            ) {
                Ok(()) => Response::ok(serde_json::Value::Null),
                Err(err) => Response::err(err),
            };
        }
        Request::ReloadPrefs => {
            let should_reload_gpu = {
                let mut engine = ctx.engine.lock().unwrap_or_else(|e| e.into_inner());
                let events = engine.reload_prefs();
                let is_prelogin = engine.is_prelogin();
                ctx.sink.publish(engine.tray_view(), engine.snapshot());
                ctx.sink.push(events);
                !is_prelogin
            };
            // 在释放 `ctx.engine` 锁之后再执行显卡偏好与磁盘能力缓存重载，杜绝长时间持引擎锁做 DXGI/文件 I/O。
            if should_reload_gpu {
                crate::engine::reload_gpu_prefs_and_caps();
            }
            return Response::ok(serde_json::Value::Null);
        }
        _ => {}
    }

    // 2. 短持 Engine 锁的本地内存操作（均 < 5ms）
    let mut engine = ctx.engine.lock().unwrap_or_else(|e| e.into_inner());
    let publish = |engine: &Engine, events: Vec<EngineEvent>| {
        ctx.sink.publish(engine.tray_view(), engine.snapshot());
        ctx.sink.push(events);
    };
    match request {
        Request::Snapshot => {
            let snapshot = engine.snapshot();
            Response::ok(serde_json::to_value(snapshot).unwrap_or(serde_json::Value::Null))
        }
        Request::DrainSignalEvents { since_seq } => {
            let drain = engine.drain_signal_events(since_seq);
            Response::ok(serde_json::to_value(drain).unwrap_or(serde_json::Value::Null))
        }
        Request::LookupLanAddrs { device_id } => {
            let addrs: Vec<String> = engine
                .lookup_lan_addrs(&device_id)
                .into_iter()
                .map(|a| a.to_string())
                .collect();
            Response::ok(json!({ "addrs": addrs }))
        }
        Request::GuiOnline { .. } => {
            // 代理模式下彻底取消自动让位，保留兼容响应以防旧版本前端探测报错
            Response::ok(json!({ "host_enabled": engine.host_enabled() }))
        }
        Request::SetHostEnabled { enabled } => match engine.set_host_enabled(enabled) {
            Ok(events) => {
                publish(&engine, events);
                Response::ok(json!({ "host_enabled": engine.host_enabled() }))
            }
            Err(err) => Response::err(err),
        },
        Request::RespondApproval { generation, accept } => {
            let events = engine.respond_approval(generation, accept);
            publish(&engine, events);
            Response::ok(serde_json::Value::Null)
        }
        Request::DisconnectClient => {
            engine.disconnect_client();
            Response::ok(serde_json::Value::Null)
        }
        Request::DisconnectControllers { session_id } => {
            let matched = engine.disconnect_controllers(session_id.as_deref());
            publish(&engine, vec![EngineEvent::StateChanged]);
            Response::ok(json!({ "matched": matched }))
        }
        Request::ReloadPrefs => {
            unreachable!("ReloadPrefs 已在上方无引擎锁分段处理")
        }
        Request::RotateTempCode => match engine.rotate_temp_code() {
            Ok(code) => {
                publish(&engine, vec![EngineEvent::StateChanged]);
                Response::ok(json!({ "temp_code": code }))
            }
            Err(err) => Response::err(err),
        },
        Request::PrepareUpdateRestart => {
            engine.prepare_for_update_restart();
            publish(&engine, vec![EngineEvent::StateChanged]);
            Response::ok(serde_json::Value::Null)
        }
        Request::Quit => {
            let privileged = caller.is_system || caller.is_admin;
            if !privileged && engine.effective_client_locked_fresh() {
                return Response::err("客户端处于安全锁定状态，请先解锁后再退出");
            }
            drop(engine);
            ctx.stop_flag.store(true, Ordering::Release);
            ctx.cancel_all_tcp_punches();
            (ctx.hooks.quit)(privileged);
            Response::ok(serde_json::Value::Null)
        }
        Request::AcquireP2pUdpPort { port, lease_ttl_ms } => {
            match engine.acquire_p2p_port_lease(port, lease_ttl_ms) {
                Ok(lease_id) => Response::ok(json!({ "lease_id": lease_id })),
                Err(err) => Response::err(err),
            }
        }
        Request::RenewP2pUdpPort {
            lease_id,
            lease_ttl_ms,
        } => match engine.renew_p2p_port_lease(lease_id, lease_ttl_ms) {
            Ok(()) => Response::ok(serde_json::Value::Null),
            Err(err) => Response::err(err),
        },
        Request::ReleaseP2pUdpPort { lease_id } => {
            engine.release_p2p_port_lease(lease_id);
            Response::ok(serde_json::Value::Null)
        }
        Request::Ping
        | Request::CancelConnect { .. }
        | Request::OpenGui
        | Request::ReloadAuthAndCerts { .. }
        | Request::RefreshDeviceCert
        | Request::Shutdown { .. }
        | Request::RescueAndCloseVirtualDisplays
        | Request::ReloadMediaCaps
        | Request::ReloadLogConfig
        | Request::RequestConnect { .. }
        | Request::SendConnectCancel { .. }
        | Request::GetSignalProxyActive
        | Request::ProbeTcpExternalAddr { .. }
        | Request::ExchangeTcpPunchCoord { .. }
        | Request::RequestWol { .. }
        | Request::RequestPowerAction { .. }
        | Request::CancelPowerAction { .. }
        | Request::ForceDisconnectRemote { .. } => unreachable!("handled before locking engine"),
    }
}

fn handle_request_connect(
    ctx: &WorkerCtx,
    request_id: u64,
    target_id: &str,
    timeout_ms: u64,
    takeover: bool,
    connection_mode: &str,
) -> Response {
    let Some(_slot) = BoundedSlotGuard::try_acquire(&ctx.connect_slots, MAX_CONCURRENT_CONNECTS)
    else {
        return Response::err("当前建连请求已达并发上限，请稍候重试");
    };
    let (cancel, pre_cancelled) = ctx.cancels.register(request_id);
    if pre_cancelled {
        return Response::err("已取消连接");
    }
    let _entry_guard = CancelEntryGuard {
        table: &ctx.cancels,
        request_id,
    };

    let signal = ctx
        .engine
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .signal_client();
    let Some(signal) = signal else {
        return Response::err("信令未运行，请先登录");
    };

    let timeout = Duration::from_millis(timeout_ms.clamp(1_000, MAX_CONNECT_TIMEOUT_MS));
    let result = if connection_mode.eq_ignore_ascii_case(ConnectionMode::TcpRelay.as_str()) {
        signal.request_relay_with_takeover(target_id, timeout, takeover)
    } else {
        let mode_arg = (!connection_mode.trim().is_empty()).then_some(connection_mode);
        signal.request_connect_with_options(target_id, timeout, takeover, mode_arg)
    };

    if cancel.load(Ordering::Acquire) {
        if let Ok(grant) = &result {
            signal.send_connect_cancel(&grant.session_id, Some(target_id.to_string()));
        }
        return Response::err("已取消连接");
    }

    match result {
        Ok(grant) => {
            let reply = ConnectGrantReply::from_grant(grant);
            Response::ok(json!({ "reply": reply }))
        }
        Err(err) => Response::err(err),
    }
}

fn is_ctl_allowed(request: &Request) -> bool {
    matches!(
        request,
        Request::Ping
            | Request::Snapshot
            | Request::RequestConnect { .. }
            | Request::CancelConnect { .. }
            | Request::SendConnectCancel { .. }
            | Request::GetSignalProxyActive
            | Request::ProbeTcpExternalAddr { .. }
            | Request::ExchangeTcpPunchCoord { .. }
            | Request::LookupLanAddrs { .. }
            | Request::AcquireP2pUdpPort { .. }
            | Request::RenewP2pUdpPort { .. }
            | Request::ReleaseP2pUdpPort { .. }
    )
}

#[cfg(test)]
#[path = "ipc_server_tests.rs"]
mod tests;
