//! 把引擎、托盘、审批窗、管道服务接到一个 Win32 消息循环里。
//!
//! # 线程模型
//!
//! - 界面线程（调用 [`run`] 的线程）：只跑消息循环，持有托盘图标与审批窗，
//!   从不等待引擎；
//! - 引擎线程：每 50ms 驱动一次引擎，并处理界面线程发来的命令；
//! - 管道线程：应答主界面 / 诊断工具的请求。
//!
//! 任何线程都不在持有引擎锁时去碰窗口；窗口里发生的事一律变成 [`Command`]
//! 交给引擎线程执行。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rc_appcore::agent_ipc::AgentSnapshot;
use rc_win32core::{ApartmentModel, ComApartment};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, DispatchMessageW, GetMessageW, KillTimer, PostMessageW, PostQuitMessage,
    SetTimer, TranslateMessage, MSG, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE, WM_DESTROY,
    WM_ENDSESSION, WM_QUERYENDSESSION, WM_TIMER,
};

use crate::approval_window::{self, Prompt};
use crate::diag_log;
use crate::engine::{Engine, EngineEvent, TrayView};
use crate::gui_probe;
use crate::ipc_server::{self, EventSink, Hooks as IpcHooks};
use crate::tray::{self, MenuState, TrayCommand, TrayEvent, TrayIcon};
use crate::win;

/// 后台进程主窗口类名（单实例判定也用它）。
pub use rc_appcore::agent_ipc::AGENT_WINDOW_CLASS;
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
/// 托盘图标重试周期：任务栏就绪 / 上一次的图标句柄释放完通常在几秒内。
const TRAY_RETRY_MS: u32 = 2_000;
static DEMO_TRAY_MENU_AT: Mutex<Option<(i32, i32)>> = Mutex::new(None);
/// 引擎驱动周期（与 UI 节拍对齐 50ms）。
const TICK: Duration = Duration::from_millis(50);

/// 界面线程发给引擎线程的命令。
#[derive(Debug)]
enum Command {
    /// 开关「允许被控」。
    SetHostEnabled(bool),
    /// 应答审批请求。
    RespondApproval { generation: u64, accept: bool },
    /// 断开当前远端。
    Disconnect,
    /// 远程更新重启前向控制端发送 `ByeReason::SessionSwitching` 优雅收口。
    PrepareUpdateRestart,
    /// 整体退出。
    Quit,
}

/// 进程级动作（由 `main` 注入）。
pub struct Hooks {
    /// 打开或激活主界面；参数是后台进程自己的隐藏窗口（拉起主界面时要它配合前台）。
    pub open_gui: Box<dyn Fn(HWND) -> Result<(), String> + Send + Sync>,
    /// 用户主动退出后的收尾（例如请守护服务暂不拉起）。会话结束导致的退出不调用。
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
}

impl UiQueue {
    fn new(hwnd: HWND, view: TrayView, snapshot: AgentSnapshot) -> Self {
        Self {
            hwnd: AtomicIsize::new(hwnd.0 as isize),
            items: Mutex::new(VecDeque::new()),
            latest: Mutex::new((view, snapshot)),
        }
    }

    fn take(&self) -> Option<EngineEvent> {
        self.items
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
    }

    fn menu_state(&self) -> (TrayView, AgentSnapshot) {
        self.latest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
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

/// 托盘图标只在界面线程上使用；`TrayIcon` 内含裸句柄不是 `Send`。
struct UiOnly<T>(T);

// SAFETY: `UiOnly` 只存放在界面线程独占的静态里，其他线程从不读写。
unsafe impl<T> Send for UiOnly<T> {}

static TRAY: Mutex<UiOnly<Option<TrayIcon>>> = Mutex::new(UiOnly(None));
/// 托盘图标创建失败过没有：失败原因只记第一次。
static TRAY_ADD_FAILED: AtomicBool = AtomicBool::new(false);

/// 托盘图标没挂上时的重试：挂上就停掉定时器，已经挂着什么都不做。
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
            // 失败原因只在从「没失败过」变成「失败」时记一次，不刷屏
            if !TRAY_ADD_FAILED.swap(true, Ordering::Relaxed) {
                diag_log!("创建托盘图标失败（之后每 {TRAY_RETRY_MS}ms 重试）：{err}");
            }
            // 定时器起不来就没有重试了：记一行，别静默
            if unsafe { SetTimer(hwnd, TIMER_TRAY_RETRY, TRAY_RETRY_MS, None) } == 0 {
                diag_log!("托盘重试定时器起不来，托盘图标这次挂不上");
            }
        }
    }
}

/// 界面线程共享状态（窗口过程通过它取队列与命令通道）。
struct UiState {
    queue: Arc<UiQueue>,
    commands: Sender<Command>,
    open_gui: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
}

static UI: OnceLock<UiState> = OnceLock::new();
/// 退出是否由用户主动发起（决定要不要通知守护服务）。
static USER_QUIT: AtomicBool = AtomicBool::new(false);

/// 后台进程主消息循环需要的 COM 套间（Shell / 剪贴板要求 STA）。
pub fn init_com() -> Result<ComApartment, String> {
    ComApartment::init(ApartmentModel::SingleThreaded)
}

/// 运行后台进程，直到用户从托盘退出或会话结束。阻塞当前线程。
pub fn run(engine: Engine, hooks: Hooks) -> Result<(), String> {
    // 单实例：同会话已有后台进程就不再起一个（它的管道也已经占着）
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

    let engine = Arc::new(Mutex::new(engine));
    let (view, snapshot) = {
        let engine = engine.lock().unwrap_or_else(|e| e.into_inner());
        (engine.tray_view(), engine.snapshot())
    };
    let queue = Arc::new(UiQueue::new(hwnd, view, snapshot));
    let (sender, receiver) = mpsc::channel::<Command>();
    let restart_tx = Mutex::new(sender.clone());
    rc_appcore::updater::register_pre_restart_hook(Arc::new(move || {
        if let Ok(tx) = restart_tx.lock() {
            let _ = tx.send(Command::PrepareUpdateRestart);
        }
    }));
    // HWND 不是 Send：以裸值带进闭包，调用时再还原
    let hwnd_raw = hwnd.0 as isize;
    let open_gui: Arc<dyn Fn() -> Result<(), String> + Send + Sync> = Arc::new(move || {
        let result = (hooks.open_gui)(HWND(hwnd_raw as *mut core::ffi::c_void));
        if let Err(ref err) = result {
            diag_log!("打开主界面：{err}");
        }
        result
    });
    UI.set(UiState {
        queue: Arc::clone(&queue),
        commands: sender.clone(),
        open_gui: Arc::clone(&open_gui),
    })
    .map_err(|_| "界面状态重复初始化".to_string())?;

    let stop = Arc::new(AtomicBool::new(false));
    spawn_ipc(
        Arc::clone(&engine),
        open_gui,
        sender,
        Arc::clone(&queue),
        Arc::clone(&stop),
    );
    spawn_engine(
        Arc::clone(&engine),
        receiver,
        hwnd.0 as isize,
        Arc::clone(&queue),
    );

    // 托盘只是提示手段：挂不上（任务栏还没就绪、上一次的图标句柄还没释放完）时不能让整个
    // 后台进程退出——被控服务、管道与审批窗都得照常工作。起一个定时器重试，挂上之后停掉。
    try_add_tray(hwnd, &view);
    unsafe {
        SetTimer(hwnd, TIMER_APPROVAL, 1000, None);
    }
    if hooks.demo_prompt {
        show_demo_prompt();
    }
    if let Some(at) = hooks.demo_tray_menu {
        // 调试：启动 1.2 秒后直接在给定屏幕坐标弹出托盘菜单（不经过任务栏），自动化测试用。
        // 用一次性定时器把这件事排回窗口线程：托盘菜单必须在创建它的线程上弹。
        *DEMO_TRAY_MENU_AT.lock().unwrap_or_else(|e| e.into_inner()) = Some(at);
        unsafe { SetTimer(hwnd, TIMER_DEMO_TRAY_MENU, 1200, None) };
    }

    let mut message = MSG::default();
    loop {
        // -1 = 出错，0 = WM_QUIT，其余 > 0
        if unsafe { GetMessageW(&mut message, None, 0, 0) }.0 <= 0 {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }

    // 收尾：摘托盘、收审批窗、停引擎
    unsafe {
        let _ = KillTimer(hwnd, TIMER_APPROVAL);
        let _ = KillTimer(hwnd, TIMER_TRAY_RETRY);
    }
    approval_window::hide();
    *TRAY.lock().unwrap_or_else(|e| e.into_inner()) = UiOnly(None);
    stop.store(true, Ordering::SeqCst);
    engine.lock().unwrap_or_else(|e| e.into_inner()).shutdown();
    if USER_QUIT.load(Ordering::SeqCst) {
        (hooks.after_user_quit)();
    }
    Ok(())
}

fn spawn_ipc(
    engine: Arc<Mutex<Engine>>,
    open_gui: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
    commands: Sender<Command>,
    queue: Arc<UiQueue>,
    stop: Arc<AtomicBool>,
) {
    let hooks = Arc::new(IpcHooks {
        open_gui: Box::new(move || {
            let _ = open_gui();
        }),
        quit: Box::new(move || {
            let _ = commands.send(Command::Quit);
        }),
    });
    let spawned = std::thread::Builder::new()
        .name("rc-agent-ipc".to_string())
        .spawn(move || ipc_server::serve(engine, hooks, queue, stop));
    if let Err(err) = spawned {
        diag_log!("管道线程启动失败：{err}");
    }
}

fn spawn_engine(
    engine: Arc<Mutex<Engine>>,
    receiver: mpsc::Receiver<Command>,
    hwnd_raw: isize,
    queue: Arc<UiQueue>,
) {
    // HWND 不是 Send：以裸值传进线程，线程里再还原
    let spawned = std::thread::Builder::new()
        .name("rc-agent-engine".to_string())
        .spawn(move || {
            let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
            // 没有让位就先接管（登录恢复 / 连信令可能要几秒，放在引擎线程做）
            {
                let mut engine = engine.lock().unwrap_or_else(|e| e.into_inner());
                if engine.snapshot().suspended {
                    queue.publish(engine.tray_view(), engine.snapshot());
                } else {
                    let events = engine.activate();
                    queue.publish(engine.tray_view(), engine.snapshot());
                    queue.push(events);
                }
            }
            loop {
                let quit = match receiver.recv_timeout(TICK) {
                    Ok(Command::Quit) => true,
                    Ok(command) => {
                        let mut engine = engine.lock().unwrap_or_else(|e| e.into_inner());
                        let events = apply(&mut engine, command);
                        queue.publish(engine.tray_view(), engine.snapshot());
                        queue.push(events);
                        false
                    }
                    Err(RecvTimeoutError::Timeout) => false,
                    Err(RecvTimeoutError::Disconnected) => true,
                };
                if quit {
                    let mut engine = engine.lock().unwrap_or_else(|e| e.into_inner());
                    engine.shutdown();
                    queue.publish(engine.tray_view(), engine.snapshot());
                    unsafe {
                        let _ = PostMessageW(hwnd, WM_ENGINE_STOPPED, WPARAM(0), LPARAM(0));
                    }
                    diag_log!("引擎已停止");
                    return;
                }
                let mut engine = engine.lock().unwrap_or_else(|e| e.into_inner());
                let events = engine.tick();
                queue.publish(engine.tray_view(), engine.snapshot());
                queue.push(events);
            }
        });
    if let Err(err) = spawned {
        diag_log!("引擎线程启动失败：{err}");
    }
}

fn apply(engine: &mut Engine, command: Command) -> Vec<EngineEvent> {
    match command {
        Command::SetHostEnabled(on) => engine.set_host_enabled(on).unwrap_or_else(|err| {
            diag_log!("切换被控开关失败：{err}");
            Vec::new()
        }),
        Command::RespondApproval { generation, accept } => {
            engine.respond_approval(generation, accept)
        }
        Command::Disconnect => {
            let _ = engine.disconnect_controllers(None);
            vec![EngineEvent::StateChanged]
        }
        Command::PrepareUpdateRestart => {
            engine.prepare_for_update_restart();
            vec![EngineEvent::StateChanged]
        }
        Command::Quit => Vec::new(),
    }
}

/// 调试用：不经过引擎，直接弹一个 30 秒后自动消失的审批窗。
fn show_demo_prompt() {
    let prompt = Prompt {
        peer: "演示设备 203.0.113.7:51820".to_string(),
        password_verified: false,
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
            // 只有用户主动退出才会走到这里（会话结束走 WM_CLOSE，不置这个标志）
            USER_QUIT.store(true, Ordering::SeqCst);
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
            // 代次随消息传递：审批窗点击后立刻收起，事后去查「当前待审批」已查不到
            let (generation, accept) = approval_window::unpack_result(wparam.0, lparam.0);
            diag_log!(
                "审批结果：{}（代次 {generation}）",
                if accept { "允许" } else { "拒绝" }
            );
            let _ = state
                .commands
                .send(Command::RespondApproval { generation, accept });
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
                let (view, _) = state.queue.menu_state();
                try_add_tray(hwnd, &view);
                return LRESULT(0);
            }
            if wparam.0 == TIMER_APPROVAL && approval_window::tick_countdown() {
                approval_window::hide();
            }
            LRESULT(0)
        }
        _ if msg == tray::taskbar_created_msg() => {
            // 资源管理器重启：图标得重新挂。重挂失败时清掉记录，否则「已有图标」会让重试永远不再补
            let (view, _) = state.queue.menu_state();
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
        let (view, _) = state.queue.menu_state();
        if let Some(tray) = TRAY.lock().unwrap_or_else(|e| e.into_inner()).0.as_mut() {
            tray.set_tooltip(view.tooltip());
        }
        match event {
            EngineEvent::StateChanged => {}
            EngineEvent::ApprovalRequested {
                generation,
                remote_addr,
                password_verified,
                deadline,
            } => {
                let prompt = Prompt {
                    peer: remote_addr,
                    password_verified,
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
        }
    }
}

fn balloon(title: &str, text: &str) {
    if let Some(tray) = TRAY.lock().unwrap_or_else(|e| e.into_inner()).0.as_mut() {
        tray.show_balloon(title, text);
    }
}

/// 托盘图标上的一次点击：右键弹菜单，左键（单击 / 双击 / 键盘选中）和点气泡打开主界面
/// （怎么分见 [`tray::decode`]）。原始参数一并记进日志，下次再对不上时手里有据可查。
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

/// 弹托盘菜单并执行选中的命令。`at` 给定菜单左上角（调试开关 `--demo-tray-menu` 用），
/// `None` 取当前鼠标位置。
fn on_tray_menu(state: &UiState, hwnd: HWND, at: Option<(i32, i32)>) {
    let (view, snapshot) = state.queue.menu_state();
    let command = tray::show_menu(
        hwnd,
        at,
        &MenuState {
            host_enabled: snapshot.host_enabled,
            session_active: snapshot.session_active,
            device_code: snapshot.device_id.clone(),
            temp_code: snapshot.temp_code.clone(),
            status: tray::status_text(view, snapshot.connected_peer.as_deref()),
            active_controllers: snapshot
                .active_controllers
                .iter()
                .map(tray::format_controller_menu_label)
                .collect(),
        },
    );
    let Some(command) = command else {
        return;
    };
    match command {
        TrayCommand::OpenGui => {
            let _ = (state.open_gui)();
        }
        TrayCommand::CopyDeviceCode => {
            copy_and_notify("设备码", snapshot.device_id.as_deref().unwrap_or_default());
        }
        TrayCommand::CopyTempCode => {
            copy_and_notify(
                "临时验证码",
                snapshot.temp_code.as_deref().unwrap_or_default(),
            );
        }
        TrayCommand::CopyShareText => copy_and_notify(
            "设备 ID 与验证码",
            &rc_appcore::share_code::share_text(
                snapshot.device_id.as_deref().unwrap_or_default(),
                snapshot.temp_code.as_deref().unwrap_or_default(),
            ),
        ),
        TrayCommand::ToggleHost => {
            let _ = state
                .commands
                .send(Command::SetHostEnabled(!snapshot.host_enabled));
        }
        TrayCommand::Disconnect => {
            let _ = state.commands.send(Command::Disconnect);
        }
        TrayCommand::Quit => {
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
            let _ = state.commands.send(Command::Quit);
        }
    }
}

/// 把文本放进剪贴板，并用托盘气泡告知结果（菜单已经关了，这是唯一的反馈渠道）。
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
