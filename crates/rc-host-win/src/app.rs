//! 把引擎、托盘、审批窗、8 并发管道服务接到一个 Win32 消息循环里。
//!
//! # 线程模型与并发不变量
//!
//! - **界面线程**（调用 [`run`] 的线程）：仅跑消息循环、托盘与审批窗，除 `WM_ENDSESSION` 极速停机外从不持有引擎锁；
//! - **引擎线程**：50ms 驱动一次引擎并处理命令；所有激活前联网/守护预检均在释放 `Engine` 锁后执行；
//! - **8 并发管道线程池**：应答 `rc-ui` / `rc-daemon` 请求，所有联网转发均无锁执行；
//! - **退出语义严格隔离**：
//!   - 托盘「退出」 / `Request::Quit` → 置 `USER_QUIT` 并调 `after_user_quit`（写 `ManualStop`）；
//!   - `Request::Shutdown { session_switching }` → 发送指定 `ByeReason`，**不置 `USER_QUIT`、不调 `standdown`**；
//!   - `WM_ENDSESSION` → 按 `ENDSESSION_LOGOFF` 区分 `SessionSwitching`/`Normal`，极速非阻塞收口，**不置 `USER_QUIT`、不调 `standdown`**。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rc_appcore::agent_ipc::AgentSnapshot;
use rc_appcore::named_pipe::{current_session_id, OwnedEvent};
use rc_win32core::{ApartmentModel, ComApartment};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, DispatchMessageW, GetMessageW, KillTimer, PostMessageW, PostQuitMessage,
    SetTimer, TranslateMessage, MSG, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE, WM_DESTROY,
    WM_ENDSESSION, WM_QUERYENDSESSION, WM_TIMER,
};

use crate::approval_window::{self, Prompt};
use crate::diag_log;
use crate::engine::{run_activation_preflight, Engine, EngineEvent, TrayView};
use crate::gui_probe;
use crate::ipc_server::{self, EventSink, Hooks as IpcHooks};
use crate::power_window::{self, PowerPrompt};
use crate::tray::{self, MenuState, TrayCommand, TrayEvent, TrayIcon};
use crate::win;

/// 后台进程主窗口类名（单实例判定与主界面探测托盘存活共用）。
pub use rc_appcore::agent_ipc::AGENT_WINDOW_CLASS;
/// `WM_ENDSESSION` `lParam` 中标识「用户注销（而非关机/重启）」的位掩码。
const ENDSESSION_LOGOFF_FLAG: usize = 0x8000_0000;
/// 引擎有新事件：界面线程排空队列。
const WM_ENGINE_EVENTS: u32 = WM_APP + 0x10;
/// 引擎线程已停妥：界面线程收尾退出。
const WM_ENGINE_STOPPED: u32 = WM_APP + 0x11;
/// 审批窗倒计时的定时器 ID。
const TIMER_APPROVAL: usize = 1;
/// 一次性定时器：调试用，到点弹出托盘菜单。
const TIMER_DEMO_TRAY_MENU: usize = 2;
/// 托盘图标没挂上时的重试定时器 ID。
const TIMER_TRAY_RETRY: usize = 3;
/// 托盘图标重试周期。
const TRAY_RETRY_MS: u32 = 2_000;
static DEMO_TRAY_MENU_AT: Mutex<Option<(i32, i32)>> = Mutex::new(None);
/// 引擎稳态兜底驱动周期（500ms / 2 Hz；异步事件到达时由 `Command::Wake` 0ms 立即唤醒）。
const TICK: Duration = Duration::from_millis(500);
/// `SignalRuntime::poll()` 遇后台锁占用跳过时的单拍短补读间隔（20ms，防 500ms 尾延迟）。
const BUSY_RETRY_TICK: Duration = Duration::from_millis(20);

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

fn acquire_user_agent_mutex() -> Result<Option<OwnedMutex>, String> {
    let name = format!(r"Local\RabbitControlUserAgent-s{}", current_session_id());
    let wide = win::wide(&name);
    let handle = unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) }
        .map_err(|e| format!("创建用户态代理单实例互斥量失败：{e}"))?;
    if handle.is_invalid() {
        return Err("CreateMutexW 返回无效句柄".to_string());
    }
    let guard = OwnedMutex(handle);
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return Ok(None);
    }
    Ok(Some(guard))
}

/// 界面线程 / 管道线程发给引擎线程的命令。
#[derive(Debug)]
enum Command {
    /// 开关「允许被控」。
    SetHostEnabled(bool),
    /// 应答审批请求。
    RespondApproval { generation: u64, accept: bool },
    /// 应答远程重启/关机本地倒计时确认窗。
    RespondPowerPrompt {
        request_id: String,
        confirm_now: bool,
    },
    /// 断开当前远端。
    Disconnect,
    /// 远程更新重启前向控制端发送 `ByeReason::SessionSwitching` 优雅收口。
    PrepareUpdateRestart,
    /// 异步重载认证与设备证书（`logout=true` 停服登出）。
    ReloadAuthAndCerts { logout: bool },
    /// 优雅停机（发送指定 `ByeReason`，不置 `USER_QUIT`、不调 `standdown`）。
    Shutdown { session_switching: bool },
    /// 用户主动整体退出（`privileged=true` 表示高权限调用方豁免安全锁检查）。
    Quit { privileged: bool },
    /// 合并去重后的异步事件唤醒（直接驱动本轮 `tick()`）。
    Wake,
}

/// 进程级动作（由 `main` 注入）。
pub struct Hooks {
    /// 打开或激活主界面；参数是后台进程自己的隐藏窗口（拉起主界面时要它配合前台）。
    pub open_gui: Box<dyn Fn(HWND) -> Result<(), String> + Send + Sync>,
    /// 用户主动退出后的收尾（例如请守护服务暂不拉起）。会话结束与 `Shutdown` 不调用。
    pub after_user_quit: Box<dyn Fn() + Send + Sync>,
    /// 启动后弹一个演示审批窗（仅调试构建配合 `--demo-approval`）。
    pub demo_prompt: bool,
    /// 调试：启动后在这个屏幕坐标弹出托盘菜单。
    pub demo_tray_menu: Option<(i32, i32)>,
}

/// 界面线程侧的事件队列：其他线程往里放，再唤醒界面线程。
struct UiQueue {
    hwnd: AtomicIsize,
    items: Mutex<VecDeque<EngineEvent>>,
    latest: Mutex<(TrayView, AgentSnapshot)>,
    client_locked: AtomicBool,
}

impl UiQueue {
    fn new(hwnd: HWND, view: TrayView, snapshot: AgentSnapshot, client_locked: bool) -> Self {
        Self {
            hwnd: AtomicIsize::new(hwnd.0 as isize),
            items: Mutex::new(VecDeque::new()),
            latest: Mutex::new((view, snapshot)),
            client_locked: AtomicBool::new(client_locked),
        }
    }

    fn set_client_locked(&self, locked: bool) {
        self.client_locked.store(locked, Ordering::Release);
    }

    fn client_locked(&self) -> bool {
        self.client_locked.load(Ordering::Acquire)
    }

    fn take(&self) -> Option<EngineEvent> {
        self.items
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
    }

    fn menu_state(&self) -> (TrayView, AgentSnapshot, bool) {
        let (view, snap) = self
            .latest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        (view, snap, self.client_locked())
    }
}

impl EventSink for UiQueue {
    fn publish(&self, view: TrayView, snapshot: AgentSnapshot) {
        *self.latest.lock().unwrap_or_else(|e| e.into_inner()) = (view, snapshot);
    }

    fn push(&self, events: Vec<EngineEvent>) {
        if events.is_empty() {
            return;
        }
        self.items
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(events);
        let hwnd = HWND(self.hwnd.load(Ordering::SeqCst) as *mut core::ffi::c_void);
        unsafe {
            let _ = PostMessageW(hwnd, WM_ENGINE_EVENTS, WPARAM(0), LPARAM(0));
        }
    }
}

struct UiOnly<T>(T);
unsafe impl<T> Send for UiOnly<T> {}

static TRAY: Mutex<UiOnly<Option<TrayIcon>>> = Mutex::new(UiOnly(None));
static TRAY_ADD_FAILED: AtomicBool = AtomicBool::new(false);

fn try_add_tray(hwnd: HWND, view: &TrayView) {
    if TRAY.lock().unwrap_or_else(|e| e.into_inner()).0.is_some() {
        return;
    }
    match TrayIcon::add(hwnd, view.tooltip()) {
        Ok(icon) => {
            *TRAY.lock().unwrap_or_else(|e| e.into_inner()) = UiOnly(Some(icon));
            TRAY_ADD_FAILED.store(false, Ordering::Relaxed);
            unsafe {
                let _ = KillTimer(hwnd, TIMER_TRAY_RETRY);
            }
            diag_log!("托盘图标已挂上");
        }
        Err(err) => {
            if !TRAY_ADD_FAILED.swap(true, Ordering::Relaxed) {
                diag_log!("创建托盘图标失败（之后每 {TRAY_RETRY_MS}ms 重试）：{err}");
            }
            if unsafe { SetTimer(hwnd, TIMER_TRAY_RETRY, TRAY_RETRY_MS, None) } == 0 {
                diag_log!("托盘重试定时器起不来，托盘图标这次挂不上");
            }
        }
    }
}

struct UiState {
    queue: Arc<UiQueue>,
    commands: Sender<Command>,
    open_gui: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
    fast_os_stop: Arc<dyn Fn(bool) + Send + Sync>,
}

static UI: OnceLock<UiState> = OnceLock::new();
/// 退出是否由用户主动发起（决定要不要调用 `after_user_quit` / `standdown`）。
static USER_QUIT: AtomicBool = AtomicBool::new(false);
/// 本次停机是否为非用户主动退出（`Request::Shutdown`），阻止 `WM_ENGINE_STOPPED` 置位 `USER_QUIT`。
static SUPPRESS_USER_QUIT: AtomicBool = AtomicBool::new(false);
/// 本次退出是否由 Windows `WM_ENDSESSION` 触发（走极速非阻塞收尾，绝不调 `standdown`）。
static OS_SESSION_ENDING: AtomicBool = AtomicBool::new(false);

/// 后台进程主消息循环需要的 COM 套间（Shell / 剪贴板要求 STA）。
pub fn init_com() -> Result<ComApartment, String> {
    ComApartment::init(ApartmentModel::SingleThreaded)
}

/// 运行用户态后台代理进程，直到用户从托盘退出、收到 `Shutdown` 或 Windows 会话结束。
pub fn run(engine: Engine, hooks: Hooks) -> Result<(), String> {
    // 1. 会话级内核互斥量单实例守卫（防竞态双启与窗口尚未创建时的重复拉起）
    let Some(_single_instance) = acquire_user_agent_mutex()? else {
        diag_log!("同会话后台被控进程已在运行，当前实例退出");
        return Ok(());
    };
    if gui_probe::find_window(AGENT_WINDOW_CLASS).is_some() {
        return Err("后台被控进程已在运行".to_string());
    }

    let hwnd = win::create_hidden_window(
        AGENT_WINDOW_CLASS,
        "RabbitControl",
        WINDOW_STYLE(0),
        WINDOW_EX_STYLE(0),
        Some(agent_wndproc),
    )
    .map_err(|err| format!("创建后台主窗口失败：{err}"))?;
    approval_window::set_agent_window(hwnd);
    power_window::set_agent_window(hwnd);

    let engine = Arc::new(Mutex::new(engine));
    let (view, snapshot, locked) = {
        let engine = engine.lock().unwrap_or_else(|e| e.into_inner());
        (
            engine.tray_view(),
            engine.snapshot(),
            engine.effective_client_locked(),
        )
    };
    let queue = Arc::new(UiQueue::new(hwnd, view, snapshot, locked));
    let (sender, receiver) = mpsc::channel::<Command>();
    let restart_tx = Mutex::new(sender.clone());
    rc_appcore::updater::register_pre_restart_hook(Arc::new(move || {
        if let Ok(tx) = restart_tx.lock() {
            let _ = tx.send(Command::PrepareUpdateRestart);
        }
    }));

    let hwnd_raw = hwnd.0 as isize;
    let open_gui: Arc<dyn Fn() -> Result<(), String> + Send + Sync> = Arc::new(move || {
        let result = (hooks.open_gui)(HWND(hwnd_raw as *mut core::ffi::c_void));
        if let Err(ref err) = result {
            diag_log!("打开主界面：{err}");
        }
        result
    });

    let stop_event =
        Arc::new(OwnedEvent::new_manual_reset().map_err(|e| format!("创建停机事件失败：{e}"))?);
    let host_start_cancel = engine
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .host_start_cancel_flag();
    let fast_os_stop: Arc<dyn Fn(bool) + Send + Sync> = {
        let engine = Arc::clone(&engine);
        let stop_event = Arc::clone(&stop_event);
        let host_start_cancel = Arc::clone(&host_start_cancel);
        Arc::new(move |is_logoff| {
            host_start_cancel.store(true, Ordering::Release);
            stop_event.set();
            let mut guard = engine.lock().unwrap_or_else(|e| e.into_inner());
            guard.fast_stop_for_os_session_end(is_logoff);
        })
    };

    UI.set(UiState {
        queue: Arc::clone(&queue),
        commands: sender.clone(),
        open_gui: Arc::clone(&open_gui),
        fast_os_stop,
    })
    .map_err(|_| "界面状态重复初始化".to_string())?;

    let wake_pending = Arc::new(AtomicBool::new(false));
    {
        let wp = Arc::clone(&wake_pending);
        let wake_tx = sender.clone();
        engine
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_event_waker(Some(Arc::new(move || {
                if !wp.swap(true, Ordering::SeqCst) {
                    let _ = wake_tx.send(Command::Wake);
                }
            })));
    }

    let ipc_thread = spawn_ipc(
        Arc::clone(&engine),
        open_gui,
        sender.clone(),
        Arc::clone(&queue),
        Arc::clone(&stop_event),
        Arc::clone(&host_start_cancel),
    );
    let engine_thread = spawn_engine(
        Arc::clone(&engine),
        receiver,
        hwnd.0 as isize,
        Arc::clone(&queue),
        Arc::clone(&stop_event),
        wake_pending,
    );

    try_add_tray(hwnd, &view);
    unsafe {
        SetTimer(hwnd, TIMER_APPROVAL, 1000, None);
    }
    if hooks.demo_prompt {
        show_demo_prompt();
    }
    if let Some(at) = hooks.demo_tray_menu {
        *DEMO_TRAY_MENU_AT.lock().unwrap_or_else(|e| e.into_inner()) = Some(at);
        unsafe { SetTimer(hwnd, TIMER_DEMO_TRAY_MENU, 1200, None) };
    }

    let mut message = MSG::default();
    loop {
        if unsafe { GetMessageW(&mut message, None, 0, 0) }.0 <= 0 {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }

    unsafe {
        let _ = KillTimer(hwnd, TIMER_APPROVAL);
        let _ = KillTimer(hwnd, TIMER_TRAY_RETRY);
    }
    approval_window::hide();
    power_window::hide();
    *TRAY.lock().unwrap_or_else(|e| e.into_inner()) = UiOnly(None);
    if !OS_SESSION_ENDING.load(Ordering::SeqCst) {
        // 先置位被控启动取消标志，再通知引擎线程有序停机（发 ByeReason 并 stop_services，同步中断在途信令请求），
        // 再置位 stop_event 回收管道线程池，彻底避免 WM_CLOSE 时被 10s-15s 联网转发或端口重试阻塞 join。
        host_start_cancel.store(true, Ordering::Release);
        let _ = sender.send(Command::Shutdown {
            session_switching: false,
        });
        if let Some(handle) = engine_thread {
            let _ = handle.join();
        }
        engine.lock().unwrap_or_else(|e| e.into_inner()).shutdown();
        stop_event.set();
        if let Some(handle) = ipc_thread {
            let _ = handle.join();
        }
        if USER_QUIT.load(Ordering::SeqCst) && !SUPPRESS_USER_QUIT.load(Ordering::SeqCst) {
            (hooks.after_user_quit)();
        }
    } else {
        stop_event.set();
    }
    Ok(())
}

fn spawn_ipc(
    engine: Arc<Mutex<Engine>>,
    open_gui: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
    commands: Sender<Command>,
    queue: Arc<UiQueue>,
    stop_event: Arc<OwnedEvent>,
    host_start_cancel: Arc<AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    let quit_tx = commands.clone();
    let shutdown_tx = commands.clone();
    let reload_tx = commands;
    let hooks = Arc::new(IpcHooks {
        open_gui: Box::new(move || {
            let _ = open_gui();
        }),
        quit: Box::new(move |privileged| {
            let _ = quit_tx.send(Command::Quit { privileged });
        }),
        shutdown: Box::new(move |session_switching| {
            host_start_cancel.store(true, Ordering::Release);
            SUPPRESS_USER_QUIT.store(true, Ordering::SeqCst);
            let _ = shutdown_tx.send(Command::Shutdown { session_switching });
        }),
        reload_auth_and_certs: Box::new(move |logout| {
            let _ = reload_tx.send(Command::ReloadAuthAndCerts { logout });
        }),
    });
    match std::thread::Builder::new()
        .name("rc-agent-ipc".to_string())
        .spawn(move || ipc_server::serve(engine, hooks, queue, stop_event))
    {
        Ok(handle) => Some(handle),
        Err(err) => {
            diag_log!("管道线程启动失败：{err}");
            None
        }
    }
}

fn spawn_engine(
    engine: Arc<Mutex<Engine>>,
    receiver: mpsc::Receiver<Command>,
    hwnd_raw: isize,
    queue: Arc<UiQueue>,
    stop_event: Arc<OwnedEvent>,
    wake_pending: Arc<AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    match std::thread::Builder::new()
        .name("rc-agent-engine".to_string())
        .spawn(move || {
            let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
            // 首次启动即在引擎锁外执行激活预检，彻底消除启动期阻塞 Ping/Snapshot
            run_lockfree_activation(&engine, &queue, &stop_event);
            let mut retry_soon = false;

            loop {
                if stop_event.is_signaled() || OS_SESSION_ENDING.load(Ordering::SeqCst) {
                    return;
                }
                let wait = if retry_soon { BUSY_RETRY_TICK } else { TICK };
                match receiver.recv_timeout(wait) {
                    Ok(Command::Quit { privileged }) => {
                        let locked = !privileged && {
                            let guard = engine.lock().unwrap_or_else(|e| e.into_inner());
                            guard.effective_client_locked_fresh()
                        };
                        if locked {
                            diag_log!("忽略退出请求：客户端处于安全锁定状态");
                            continue;
                        }
                        let mut guard = engine.lock().unwrap_or_else(|e| e.into_inner());
                        guard.shutdown_with_reason(false);
                        publish_queue(&guard, &queue, Vec::new());
                        unsafe {
                            let _ = PostMessageW(hwnd, WM_ENGINE_STOPPED, WPARAM(0), LPARAM(0));
                        }
                        diag_log!("引擎已停止（用户主动退出）");
                        return;
                    }
                    Ok(Command::Shutdown { session_switching }) => {
                        SUPPRESS_USER_QUIT.store(true, Ordering::SeqCst);
                        let mut guard = engine.lock().unwrap_or_else(|e| e.into_inner());
                        guard.shutdown_with_reason(session_switching);
                        publish_queue(&guard, &queue, Vec::new());
                        unsafe {
                            let _ = PostMessageW(hwnd, WM_ENGINE_STOPPED, WPARAM(0), LPARAM(0));
                        }
                        diag_log!("引擎已停止（优雅停机 session_switching={session_switching}）");
                        return;
                    }
                    Ok(Command::ReloadAuthAndCerts { logout }) => {
                        let should_reactivate = {
                            let mut guard = engine.lock().unwrap_or_else(|e| e.into_inner());
                            let (reactivate, events) = guard.begin_reload_auth_and_certs(logout);
                            publish_queue(&guard, &queue, events);
                            reactivate
                        };
                        if should_reactivate {
                            run_lockfree_activation(&engine, &queue, &stop_event);
                        }
                    }
                    Ok(Command::Wake) => {}
                    Ok(command) => {
                        let mut guard = engine.lock().unwrap_or_else(|e| e.into_inner());
                        let events = apply(&mut guard, command);
                        publish_queue(&guard, &queue, events);
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }

                if stop_event.is_signaled() || OS_SESSION_ENDING.load(Ordering::SeqCst) {
                    return;
                }
                // Dekker 消费者侧：必须在 `guard.tick()` 排空所有事件队列前 `SeqCst` 清零待唤醒标志。
                wake_pending.swap(false, Ordering::SeqCst);
                let needs_activate = {
                    let mut guard = engine.lock().unwrap_or_else(|e| e.into_inner());
                    let out = guard.tick();
                    retry_soon = out.retry_soon;
                    publish_queue(&guard, &queue, out.events);
                    out.needs_activate
                };
                if needs_activate {
                    run_lockfree_activation(&engine, &queue, &stop_event);
                }
            }
        }) {
        Ok(handle) => Some(handle),
        Err(err) => {
            diag_log!("引擎线程启动失败：{err}");
            None
        }
    }
}

fn publish_queue(engine: &Engine, queue: &UiQueue, events: Vec<EngineEvent>) {
    queue.set_client_locked(engine.effective_client_locked());
    queue.publish(engine.tray_view(), engine.snapshot());
    queue.push(events);
}

fn run_lockfree_activation(engine: &Arc<Mutex<Engine>>, queue: &UiQueue, stop_event: &OwnedEvent) {
    if stop_event.is_signaled() || OS_SESSION_ENDING.load(Ordering::SeqCst) {
        return;
    }
    let inputs = {
        let guard = engine.lock().unwrap_or_else(|e| e.into_inner());
        guard.preflight_inputs()
    };
    let outcome = run_activation_preflight(inputs);
    if stop_event.is_signaled() || OS_SESSION_ENDING.load(Ordering::SeqCst) {
        return;
    }
    let mut guard = engine.lock().unwrap_or_else(|e| e.into_inner());
    let events = guard.apply_activation_outcome(outcome);
    publish_queue(&guard, queue, events);
}

fn apply(engine: &mut Engine, command: Command) -> Vec<EngineEvent> {
    match command {
        Command::SetHostEnabled(on) => {
            if engine.effective_client_locked_fresh() {
                diag_log!("忽略切换被控开关：客户端处于安全锁定状态");
                return Vec::new();
            }
            engine.set_host_enabled(on).unwrap_or_else(|err| {
                diag_log!("切换被控开关失败：{err}");
                Vec::new()
            })
        }
        Command::RespondApproval { generation, accept } => {
            if accept && engine.effective_client_locked_fresh() {
                let is_unverified = engine
                    .snapshot()
                    .pending_approval
                    .is_some_and(|p| p.generation == generation && !p.password_verified);
                if is_unverified {
                    diag_log!("安全锁定期间拦截无密码连接一键放行（代次 {generation}）");
                    return Vec::new();
                }
            }
            engine.respond_approval(generation, accept)
        }
        Command::RespondPowerPrompt {
            request_id,
            confirm_now,
        } => engine.respond_power_prompt(&request_id, confirm_now),
        Command::Disconnect => {
            let _ = engine.disconnect_controllers(None);
            vec![EngineEvent::StateChanged]
        }
        Command::PrepareUpdateRestart => {
            engine.prepare_for_update_restart();
            vec![EngineEvent::StateChanged]
        }
        Command::ReloadAuthAndCerts { .. }
        | Command::Shutdown { .. }
        | Command::Quit { .. }
        | Command::Wake => Vec::new(),
    }
}

fn show_demo_prompt() {
    let prompt = Prompt {
        peer: "演示设备 203.0.113.7:51820".to_string(),
        password_verified: false,
        requested_res: Some("1920x1080".to_string()),
        requested_fps: Some(60),
        client_locked: false,
        deadline: std::time::Instant::now() + Duration::from_secs(30),
        generation: u64::MAX,
    };
    if let Err(err) = approval_window::show(prompt) {
        diag_log!("演示审批窗弹出失败：{err}");
    }
}

unsafe extern "system" fn agent_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let Some(state) = UI.get() else {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    };
    match msg {
        WM_ENGINE_EVENTS => {
            drain(state);
            LRESULT(0)
        }
        WM_ENGINE_STOPPED => {
            if !SUPPRESS_USER_QUIT.load(Ordering::SeqCst)
                && !OS_SESSION_ENDING.load(Ordering::SeqCst)
            {
                USER_QUIT.store(true, Ordering::SeqCst);
            }
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        tray::TRAY_CALLBACK_MSG => {
            on_tray_event(state, hwnd, wparam, lparam);
            LRESULT(0)
        }
        approval_window::RESULT_MSG => {
            let (generation, accept) = approval_window::unpack_result(wparam.0, lparam.0);
            let (_, snap, locked_now) = state.queue.menu_state();
            if accept
                && locked_now
                && snap
                    .pending_approval
                    .as_ref()
                    .is_some_and(|p| p.generation == generation && !p.password_verified)
            {
                diag_log!("审批结果被安全锁定拦截：禁止一键放行无密码连接（代次 {generation}）");
                return LRESULT(0);
            }
            diag_log!(
                "审批结果：{}（代次 {generation}）",
                if accept { "允许" } else { "拒绝" }
            );
            let _ = state
                .commands
                .send(Command::RespondApproval { generation, accept });
            LRESULT(0)
        }
        power_window::RESULT_MSG => {
            while let Some((request_id, confirm_now)) = power_window::take_result() {
                diag_log!(
                    "远程电源确认窗结果：{}（request_id={request_id}）",
                    if confirm_now {
                        "立即执行"
                    } else {
                        "取消"
                    }
                );
                let _ = state.commands.send(Command::RespondPowerPrompt {
                    request_id,
                    confirm_now,
                });
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_DEMO_TRAY_MENU {
                let _ = KillTimer(hwnd, TIMER_DEMO_TRAY_MENU);
                if let Some(at) = DEMO_TRAY_MENU_AT
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    on_tray_menu(state, hwnd, Some(at));
                }
                return LRESULT(0);
            }
            if wparam.0 == TIMER_TRAY_RETRY {
                let (view, _, _) = state.queue.menu_state();
                try_add_tray(hwnd, &view);
                return LRESULT(0);
            }
            if wparam.0 == TIMER_APPROVAL && approval_window::tick_countdown() {
                approval_window::hide();
            }
            LRESULT(0)
        }
        _ if msg == tray::taskbar_created_msg() => {
            let (view, _, _) = state.queue.menu_state();
            let still_there = {
                let mut tray = TRAY.lock().unwrap_or_else(|e| e.into_inner());
                match tray.0.as_mut() {
                    Some(icon) => {
                        if icon.re_add() {
                            true
                        } else {
                            *tray = UiOnly(None);
                            false
                        }
                    }
                    None => false,
                }
            };
            if !still_there {
                try_add_tray(hwnd, &view);
            }
            LRESULT(0)
        }
        WM_QUERYENDSESSION => LRESULT(1),
        WM_ENDSESSION if wparam.0 != 0 => {
            let is_logoff = ((lparam.0 as usize) & ENDSESSION_LOGOFF_FLAG) != 0;
            OS_SESSION_ENDING.store(true, Ordering::SeqCst);
            SUPPRESS_USER_QUIT.store(true, Ordering::SeqCst);
            diag_log!("收到 WM_ENDSESSION（logoff={is_logoff}），极速收口并保持守护服务活跃");
            (state.fast_os_stop)(is_logoff);
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        WM_CLOSE | WM_DESTROY => {
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn drain(state: &UiState) {
    while let Some(event) = state.queue.take() {
        let (view, _, client_locked) = state.queue.menu_state();
        if let Some(tray) = TRAY.lock().unwrap_or_else(|e| e.into_inner()).0.as_mut() {
            tray.set_tooltip(view.tooltip());
        }
        match event {
            EngineEvent::StateChanged => {}
            EngineEvent::ApprovalRequested {
                generation,
                remote_addr,
                password_verified,
                requested_res,
                requested_fps,
                deadline,
            } => {
                let prompt = Prompt {
                    peer: remote_addr,
                    password_verified,
                    requested_res,
                    requested_fps,
                    client_locked,
                    deadline,
                    generation,
                };
                if let Err(err) = approval_window::show(prompt) {
                    diag_log!("审批窗弹出失败：{err}");
                }
            }
            EngineEvent::ApprovalResolved => approval_window::hide(),
            EngineEvent::SessionStarted { peer } => {
                balloon("RabbitControl", &format!("远端已连接：{peer}"))
            }
            EngineEvent::SessionEnded => balloon("RabbitControl", "远端已断开"),
            EngineEvent::PowerConfirmRequested {
                request_id,
                requester_label,
                action,
                countdown_secs,
            } => {
                let prompt = PowerPrompt {
                    request_id,
                    requester_label,
                    action,
                    remaining_secs: countdown_secs,
                };
                if let Err(err) = power_window::show(prompt) {
                    diag_log!("电源倒计时确认窗弹出失败：{err}");
                }
            }
            EngineEvent::PowerConfirmCountdown {
                request_id,
                remaining_secs,
            } => {
                power_window::update_countdown(&request_id, remaining_secs);
            }
            EngineEvent::PowerConfirmDismissed { request_id } => {
                power_window::hide_matching(Some(&request_id));
            }
        }
    }
}

fn balloon(title: &str, text: &str) {
    if let Some(tray) = TRAY.lock().unwrap_or_else(|e| e.into_inner()).0.as_mut() {
        tray.show_balloon(title, text);
    }
}

fn on_tray_event(state: &UiState, hwnd: HWND, wparam: WPARAM, lparam: LPARAM) {
    match tray::decode(wparam, lparam) {
        TrayEvent::Menu => {
            diag_log!(
                "托盘：弹菜单（wparam={:#x} lparam={:#x}）",
                wparam.0,
                lparam.0
            );
            on_tray_menu(state, hwnd, None);
        }
        TrayEvent::Open => {
            diag_log!(
                "托盘：打开主界面（wparam={:#x} lparam={:#x}）",
                wparam.0,
                lparam.0
            );
            let _ = (state.open_gui)();
        }
        TrayEvent::Ignore => {}
    }
}

fn on_tray_menu(state: &UiState, hwnd: HWND, at: Option<(i32, i32)>) {
    let (view, snapshot, client_locked) = state.queue.menu_state();
    let command = tray::show_menu(
        hwnd,
        at,
        &MenuState {
            host_enabled: snapshot.host_enabled,
            session_active: snapshot.session_active,
            device_code: snapshot.device_id.clone(),
            temp_code: if client_locked {
                None
            } else {
                snapshot.temp_code.clone()
            },
            status: tray::status_text(view, snapshot.connected_peer.as_deref()),
            active_controllers: snapshot
                .active_controllers
                .iter()
                .map(tray::format_controller_menu_label)
                .collect(),
            client_locked,
            virtual_display_count: rc_vdd_win::list_managed_displays().len(),
        },
    );
    let Some(command) = command else {
        return;
    };
    // TrackPopupMenu 阻塞期间可能触发自动锁定：菜单关闭后再次核对最新锁定态，防 TOCTOU 绕过
    let locked_now = state.queue.client_locked();
    match command {
        TrayCommand::OpenGui => {
            let _ = (state.open_gui)();
        }
        TrayCommand::CopyDeviceCode => {
            copy_and_notify("设备码", snapshot.device_id.as_deref().unwrap_or_default());
        }
        TrayCommand::CopyTempCode if !locked_now => {
            copy_and_notify(
                "临时验证码",
                snapshot.temp_code.as_deref().unwrap_or_default(),
            );
        }
        TrayCommand::CopyShareText if !locked_now => copy_and_notify(
            "设备 ID 与验证码",
            &rc_appcore::share_code::share_text(
                snapshot.device_id.as_deref().unwrap_or_default(),
                snapshot.temp_code.as_deref().unwrap_or_default(),
            ),
        ),
        TrayCommand::ToggleHost if !locked_now => {
            let _ = state
                .commands
                .send(Command::SetHostEnabled(!snapshot.host_enabled));
        }
        TrayCommand::Disconnect => {
            let _ = state.commands.send(Command::Disconnect);
        }
        TrayCommand::RescueVirtualDisplays => {
            // 离主线程执行救窗与拔屏，避免阻塞托盘消息循环
            let _ = std::thread::Builder::new()
                .name("rc-host-vdd-rescue".to_string())
                .spawn(|| {
                    match rc_platform_win::rescue_all_windows_to_main() {
                        Ok(n) => {
                            diag_log!("托盘应急救窗完成：已将 {n} 个窗口移回主物理显示器");
                        }
                        Err(err) => {
                            diag_log!("托盘应急救窗失败：{err}");
                        }
                    }
                    rc_vdd_win::destroy_all_virtual_displays();
                    diag_log!("托盘应急清理完成：已关闭全部本进程托管的虚拟显示器");
                });
        }
        TrayCommand::Quit if !locked_now => {
            if let Some(gui) = crate::gui_probe::find_gui_window() {
                unsafe {
                    let _ = PostMessageW(
                        gui,
                        rc_appcore::agent_ipc::GUI_QUIT_MSG,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
            let _ = state.commands.send(Command::Quit { privileged: false });
        }
        _ => {}
    }
}

fn copy_and_notify(what: &str, text: &str) {
    let copied = rc_clipboard_win::WinClipboard::new().and_then(|mut clipboard| {
        use rc_session::ClipboardBackend;
        clipboard.write_text(text)
    });
    match copied {
        Ok(()) => balloon("RabbitControl", &format!("已复制{what}")),
        Err(err) => balloon("RabbitControl", &format!("复制{what}失败：{err}")),
    }
}
