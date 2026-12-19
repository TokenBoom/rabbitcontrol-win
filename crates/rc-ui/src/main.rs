#![windows_subsystem = "windows"]

mod app;
mod biz;
mod connect_probe;
#[allow(dead_code)] // M5a 接线后移除
mod media;
mod ui;

use std::error::Error;
use std::os::windows::process::CommandExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, BOOL, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, HANDLE, HWND,
    LPARAM,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, IsIconic, MessageBoxW, SetForegroundWindow, ShowWindow,
    MB_ICONERROR, SW_RESTORE, SW_SHOW,
};

use rc_appcore::agent_ipc::{self, AGENT_WINDOW_CLASS, GUI_WINDOW_CLASS as WINDOW_CLASS};

/// 当前运行是否允许与后台托盘进程联动（诊断模式会禁用）。
static AGENT_HANDSHAKE_ENABLED: AtomicBool = AtomicBool::new(true);
/// 启动阶段轮询后台代理管道就绪的最大尝试次数（15 × 150ms ≈ 2.25s）。
const AGENT_PING_MAX_ATTEMPTS: u32 = 15;
/// 启动阶段轮询间隔。
const AGENT_PING_INTERVAL: Duration = Duration::from_millis(150);

/// 会话级单实例互斥量守卫（随进程退出自动释放）。
struct SingleInstanceGuard(HANDLE);

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// 通过 `EnumWindows` 查找当前会话中指定类名的顶层窗口（兼容 Win11 Build 26300 隐藏窗）。
fn find_top_level_window_by_class(target_class: &str) -> Option<HWND> {
    struct SearchCtx {
        target: Vec<u16>,
        found: HWND,
    }
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut SearchCtx);
        let mut buf = [0u16; 128];
        let len = GetClassNameW(hwnd, &mut buf) as usize;
        if len == ctx.target.len() && buf[..len] == ctx.target[..] {
            ctx.found = hwnd;
            return BOOL(0);
        }
        BOOL(1)
    }
    let mut ctx = SearchCtx {
        target: target_class.encode_utf16().collect(),
        found: HWND(0),
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut SearchCtx as isize));
    }
    (ctx.found.0 != 0).then_some(ctx.found)
}

/// 进程级单实例守卫：会话级互斥量 `Local\RabbitControlGui-s{S}` + `EnumWindows` 唤起已有窗口。
fn acquire_single_instance() -> Option<SingleInstanceGuard> {
    let sid = rc_appcore::named_pipe::current_session_id();
    let mutex_name = HSTRING::from(format!("Local\\RabbitControlGui-s{sid}"));
    let handle = unsafe {
        CreateMutexW(
            std::ptr::null(),
            false,
            PCWSTR(mutex_name.as_wide().as_ptr()),
        )
    }
    .ok();
    let last_err = unsafe { GetLastError() };
    let already_exists =
        last_err == ERROR_ALREADY_EXISTS || (handle.is_none() && last_err == ERROR_ACCESS_DENIED);

    if already_exists {
        if let Some(existing) = find_top_level_window_by_class(WINDOW_CLASS) {
            unsafe {
                let _ = ShowWindow(existing, SW_SHOW);
                if IsIconic(existing).as_bool() {
                    let _ = ShowWindow(existing, SW_RESTORE);
                }
                let _ = SetForegroundWindow(existing);
            }
        }
        if let Some(h) = handle {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
        return None;
    }

    if let Some(existing) = find_top_level_window_by_class(WINDOW_CLASS) {
        unsafe {
            let _ = ShowWindow(existing, SW_SHOW);
            if IsIconic(existing).as_bool() {
                let _ = ShowWindow(existing, SW_RESTORE);
            }
            let _ = SetForegroundWindow(existing);
        }
        if let Some(h) = handle {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
        return None;
    }

    Some(SingleInstanceGuard(handle.unwrap_or_default()))
}

/// 启动阶段判定是否进入用户态代理模式（先完成代理探测/拉活，再初始化 `AuthRuntime`，防双 Ed25519 密钥竞争）：
/// 1. 诊断豁免（`--no-agent-handshake` 或自定义 `RC_CONFIG_DIR`）→ 强制独立模式；
/// 2. 服务纳管模式（`daemon_ipc::reachable_fast()`）→ `resume` + `prepare_user_takeover` + 轮询 `Ping`（0 `GuiOnline`）；
/// 3. 便携模式（同目录存在 `rc-host-agent.exe`）→ `Ping` 或无参拉起 `spawn_agent()` + 轮询 `Ping`；
/// 4. 同目录无代理或探测失败 → 平滑回退独立模式（`proxy_mode = false`）。
fn resolve_startup_proxy_mode(no_handshake: bool) -> bool {
    if no_handshake || !biz::daemon_auth::is_standard_user_config_dir() {
        tracing::info!("[startup] 诊断/自定义配置目录模式：使用单进程独立模式");
        return false;
    }

    if rc_appcore::daemon_ipc::reachable_fast() {
        let _ = rc_appcore::daemon_ipc::resume();
        if let Err(err) = rc_appcore::daemon_ipc::prepare_user_takeover() {
            tracing::debug!("[startup] prepare_user_takeover 返回（继续探测用户代理）：{err}");
        }
        if poll_agent_ping() {
            tracing::info!("[startup] 服务纳管代理模式已就绪（0 GuiOnline / 0 重连）");
            return true;
        }
        tracing::warn!("[startup] 守护服务可达但用户态代理未在窗口内响应，回退单进程独立模式");
        return false;
    }

    // 便携模式：优先复用已运行的托盘代理，否则无参拉起常驻代理
    if agent_ipc::call_typed(&agent_ipc::Request::Ping, 300).is_ok() {
        tracing::info!("[startup] 便携代理模式：已连接运行中的后台托盘代理（0 重连）");
        return true;
    }
    if spawn_agent() && poll_agent_ping() {
        tracing::info!("[startup] 便携代理模式：已拉起常驻后台托盘代理");
        return true;
    }
    tracing::info!("[startup] 后台代理不可用，回退单进程独立模式");
    false
}

fn poll_agent_ping() -> bool {
    for attempt in 0..AGENT_PING_MAX_ATTEMPTS {
        if agent_ipc::call_typed(&agent_ipc::Request::Ping, 300).is_ok() {
            return true;
        }
        if attempt + 1 < AGENT_PING_MAX_ATTEMPTS {
            std::thread::sleep(AGENT_PING_INTERVAL);
        }
    }
    false
}

/// 拉起后台被控进程（独立于本进程的生存期，不传 `--gui-pid`、绝不让位，显式设定工作目录）。
pub(crate) fn spawn_agent() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(dir) = exe.parent() else {
        return false;
    };
    let agent = dir.join(agent_ipc::AGENT_EXE);
    // 旧版打包里没有后台进程：主界面照常独立运行
    if !agent.exists() {
        return false;
    }
    // 后台进程是控制台程序，要用 CREATE_NO_WINDOW 起成「看不见的控制台」（守护服务也是这么
    // 起它的）。不能换成 DETACHED_PROCESS：那样它没有控制台，core 每次心跳起的 ipconfig 会
    // 各弹一个黑色命令行窗口。原因写在 rc-host-win 的 main.rs 里。
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    let mut command = std::process::Command::new(&agent);
    command
        .current_dir(dir)
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    if let Err(err) = command.spawn() {
        tracing::warn!("[agent] 拉起后台被控进程失败：{err}");
        return false;
    }
    true
}

/// 独立模式下关闭主窗口准备隐藏到托盘前，确保当前会话存在可用的后台托盘进程。
pub(crate) fn ensure_tray_agent_running() -> bool {
    if !AGENT_HANDSHAKE_ENABLED.load(Ordering::SeqCst) {
        return false;
    }
    if agent_ipc::call_typed(&agent_ipc::Request::Ping, 300).is_ok() {
        return true;
    }
    if find_top_level_window_by_class(AGENT_WINDOW_CLASS).is_some() {
        return true;
    }
    if spawn_agent() {
        return true;
    }
    tracing::warn!("[agent] 托盘进程未运行且拉起失败，关闭主窗口将直接退出");
    false
}

/// 运行日志（设置页「日志」）：设置来自主界面自己的偏好文件。初始化失败只影响日志本身
/// （写不了文件），不能因为它起不来。
fn init_app_log() {
    let prefs = biz::local_prefs::LocalPrefs::load_from(&biz::local_prefs::LocalPrefs::path());
    if let Err(err) = rc_appcore::app_log::init("gui", &prefs.log_config()) {
        eprintln!("{err}");
    }
    tracing::info!(
        "RabbitControl 主界面 {} 启动（pid {}，{}构建）",
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        if cfg!(debug_assertions) {
            "调试"
        } else {
            "发布"
        }
    );
}

fn run() -> Result<(), Box<dyn Error>> {
    init_app_log();
    let Some(_single_instance) = acquire_single_instance() else {
        return Ok(());
    };
    biz::update_check::cleanup_stale_installers();
    let no_handshake = std::env::args()
        .skip(1)
        .any(|arg| arg == "--no-agent-handshake");
    AGENT_HANDSHAKE_ENABLED.store(!no_handshake, Ordering::SeqCst);
    // 启动前先自愈上次崩溃残留的 auth.json.handoff / 陈旧 daemon-managed.json（诊断模式跳过）
    if !no_handshake {
        biz::daemon_auth::reconcile_startup_handoff();
    }
    let startup_daemon_managed = !no_handshake && biz::daemon_auth::has_daemon_saved_session();
    let proxy_mode = resolve_startup_proxy_mode(no_handshake);
    ui::shell::set_proxy_mode(proxy_mode);

    let startup_local_prefs =
        biz::local_prefs::LocalPrefs::load_from(&biz::local_prefs::LocalPrefs::path());
    let _ = rc_platform_win::apply_gpu_preferences(
        startup_local_prefs
            .encode_gpu
            .as_ref()
            .map(|s| rc_platform_win::AdapterSelector {
                vendor_id: s.vendor_id,
                device_id: s.device_id,
                sub_sys_id: s.sub_sys_id,
                revision: s.revision,
                description: s.description.clone(),
                ordinal: s.ordinal,
            }),
        startup_local_prefs
            .decode_gpu
            .as_ref()
            .map(|s| rc_platform_win::AdapterSelector {
                vendor_id: s.vendor_id,
                device_id: s.device_id,
                sub_sys_id: s.sub_sys_id,
                revision: s.revision,
                description: s.description.clone(),
                ordinal: s.ordinal,
            }),
    );
    rc_platform_win::register_all();
    // 代理模式下由常驻 `rc-host-agent.exe` 托管被控会话与崩溃救窗日志；
    // 仅独立无代理模式才由主界面在启动时执行残留救援，严防打开 GUI 时误删正在运行的被控会话日志。
    if !proxy_mode {
        let _ = rc_platform_win::recover_window_mode_on_startup();
        rc_platform_win::recover_host_audio_mute_on_startup();
    }
    rc_appcore::updater::register_win_update_hooks();
    // 后台预热硬件能力缓存：编解码能力探测要枚举 MFT，放到启动时不挡界面
    rc_client_core::codec_selector::trigger_default_hardware_caps_probe();
    // P2P 打洞要用信令注册时的本地 UDP 端口；探测套接字在后台进程手里时经管道向它租用
    rc_appcore::p2p_port_lease::register_hook();
    let shell = ui::shell::Shell::new()?;
    let mut app = app::App::new(&shell, proxy_mode, startup_daemon_managed)?;
    // 调试：不连远端，直接开会话窗口演示终端面板（演示输出 + 键入本地回显）
    #[cfg(debug_assertions)]
    if std::env::args().skip(1).any(|arg| arg == "--demo-terminal") {
        if let Err(err) = app.start_terminal_demo() {
            tracing::warn!("[demo-terminal] {err}");
        }
    }
    // 消息循环以错误结束（比如某一轮事件处理失败）时必须留下一行日志：以前直接丢掉，
    // 表现是界面一闪就退、日志里什么都没有
    if let Err(err) = shell.show_and_run(|is_timer| app.dispatch(is_timer)) {
        tracing::error!("[ui] 消息循环异常退出：{err}");
    }
    // 消息循环结束、任何界面对象析构之前：会话窗口是独立的顶层窗口，主窗口关了它不会自己消失。
    // 不先收掉它，界面框架关闭时它的输入站点还在，进程会在系统的输入组件里快速失败退出
    // （事件日志里是 InputHost.dll、0xc0000409）。
    if let Err(err) = app.shutdown() {
        tracing::warn!("[ui] 退出收尾出错：{err}");
    }
    // 仅用户主动整体退出（FullExit）时停后台代理并写易失 ManualStop=1；
    // CloseUiOnly / OsSessionEnding / UpdateExit 绝不动后台与守护服务！
    if ui::shell::exit_kind() == ui::shell::ExitKind::FullExit {
        let _ = agent_ipc::call(&agent_ipc::Request::Quit, 1500);
        let _ = rc_appcore::daemon_ipc::standdown();
    }
    Ok(())
}

fn main() {
    let _high_res_timer = rc_win32core::HighResTimerGuard::new(1);
    // 无界面连接诊断：在初始化 XAML 之前处理（它不创建窗口）。它是给人看标准错误的，
    // 所以只有它还认环境变量 RC_TRACE（core 的内部事件也打到标准错误）；主界面的日志
    // 走设置页「日志」（见 init_app_log）。
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--connect-probe") {
        rc_appcore::trace_log::init_to_stderr("RC_TRACE");
        std::process::exit(connect_probe::run(&args));
    }
    // 版本号打印到标准输出（XAML 初始化前退出）
    if std::env::args()
        .skip(1)
        .any(|arg| arg == "--version" || arg == "-V")
    {
        println!("rabbitcontrol-win {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let result = unsafe {
        windows::Win32::System::WinRT::RoInitialize(
            windows::Win32::System::WinRT::RO_INIT_SINGLETHREADED,
        )
    }
    .map_err(Box::<dyn Error>::from)
    .and_then(|()| {
        let result = run();
        unsafe { windows::Win32::System::WinRT::RoUninitialize() };
        result
    });
    if let Err(error) = result {
        let message = format!("Could not start RabbitControl.\n\n{error}");
        eprintln!("{message}");
        unsafe { MessageBoxW(None, message.as_str(), "RabbitControl", MB_ICONERROR) };
        std::process::exit(1);
    }
}
