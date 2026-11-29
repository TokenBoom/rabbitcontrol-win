// #![windows_subsystem = "windows"] // 调试：启用控制台

mod app;
mod biz;
mod connect_probe;
#[allow(dead_code)] // M5a 接线后移除
mod media;
mod ui;

use std::error::Error;
use std::os::windows::process::CommandExt;

use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, MessageBoxW, SetForegroundWindow, ShowWindow, MB_ICONERROR, SW_RESTORE,
};

use windows::core::{HSTRING, PCWSTR};

use rc_appcore::agent_ipc::{self, GUI_WINDOW_CLASS as WINDOW_CLASS};

/// 与后台被控进程握手的超时（它可能正在收尾一个远端会话）。
const AGENT_HANDSHAKE_MS: u32 = 5_000;

/// 进程级单实例守卫：已存在实例时唤起其窗口并返回 false。
fn acquire_single_instance() -> bool {
    let class = HSTRING::from(WINDOW_CLASS);
    let existing = unsafe { FindWindowW(PCWSTR(class.as_wide().as_ptr()), None) };
    if existing.0 != 0 {
        // 已有实例：激活窗口并退出。
        unsafe {
            let _ = ShowWindow(existing, SW_RESTORE);
            let _ = SetForegroundWindow(existing);
        }
        return false;
    }
    true
}

/// 与后台被控进程（`rc-host-agent`）交接。
///
/// 同一设备只能有一条信令连接：主界面打开期间由主界面托管信令与被控，后台进程
/// 让位；主界面退出后它再接管（见 `rc-appcore::signal_runtime` 的说明）。所以
/// 启动时先让它让位；它没在运行就拉起一个（带上本进程 PID，它据此等待）。
/// 同时请守护服务恢复「登录时拉起后台进程」——用户上次可能是从托盘主动退出的。
fn handshake_with_agent() {
    let pid = std::process::id();
    let yielded = agent_ipc::call(&agent_ipc::Request::GuiOnline { pid }, AGENT_HANDSHAKE_MS)
        .is_ok_and(|response| response.ok);
    if !yielded {
        spawn_agent(pid);
    }
    let _ = rc_appcore::daemon_ipc::resume();
}

/// 拉起后台被控进程（独立于本进程的生存期）。
fn spawn_agent(gui_pid: u32) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(dir) = exe.parent() else {
        return;
    };
    let agent = dir.join(agent_ipc::AGENT_EXE);
    // 旧版打包里没有后台进程：主界面照常独立运行
    if !agent.exists() {
        return;
    }
    // 后台进程是控制台程序，要用 CREATE_NO_WINDOW 起成「看不见的控制台」（守护服务也是这么
    // 起它的）。不能换成 DETACHED_PROCESS：那样它没有控制台，core 每次心跳起的 ipconfig 会
    // 各弹一个黑色命令行窗口。原因写在 rc-host-win 的 main.rs 里。
    const CREATE_NO_WINDOW: u32 = 0x0000_0800;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    let mut command = std::process::Command::new(&agent);
    command
        .arg("--gui-pid")
        .arg(gui_pid.to_string())
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    if let Err(err) = command.spawn() {
        eprintln!("[agent] 拉起后台被控进程失败：{err}");
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    if !acquire_single_instance() {
        return Ok(());
    }
    // 必须先于登录恢复与信令连接：否则主界面会与后台进程互踢信令。
    // 诊断时可以跳过（本进程用 RC_CONFIG_DIR 扮演第二台设备，不该让本机后台进程让位）。
    let no_handshake = std::env::args()
        .skip(1)
        .any(|arg| arg == "--no-agent-handshake");
    if !no_handshake {
        handshake_with_agent();
    }
    rc_platform_win::register_all();
    // 后台预热硬件能力缓存：编解码能力探测要枚举 MFT，放到启动时不挡界面
    rc_client_core::codec_selector::trigger_default_hardware_caps_probe();
    // P2P 打洞要用信令注册时的本地 UDP 端口；探测套接字在后台进程手里时经管道向它租用
    rc_appcore::p2p_port_lease::register_hook();
    let shell = ui::shell::Shell::new()?;
    let mut app = app::App::new(&shell)?;
    // 调试：不连远端，直接开会话窗口演示终端面板（演示输出 + 键入本地回显）
    #[cfg(debug_assertions)]
    if std::env::args().skip(1).any(|arg| arg == "--demo-terminal") {
        if let Err(err) = app.start_terminal_demo() {
            eprintln!("[demo-terminal] {err}");
        }
    }
    // 消息循环以错误结束（比如某一轮事件处理失败）时必须留下一行日志：以前直接丢掉，
    // 表现是界面一闪就退、控制台里什么都没有
    if let Err(err) = shell.show_and_run(|| app.dispatch()) {
        eprintln!("[ui] 消息循环异常退出：{err}");
    }
    // 消息循环结束、任何界面对象析构之前：会话窗口是独立的顶层窗口，主窗口关了它不会自己消失。
    // 不先收掉它，界面框架关闭时它的输入站点还在，进程会在系统的输入组件里快速失败退出
    // （事件日志里是 InputHost.dll、0xc0000409）。
    if let Err(err) = app.shutdown() {
        eprintln!("[ui] 退出收尾出错：{err}");
    }
    Ok(())
}

fn main() {
    // 内部事件日志：设了环境变量 RC_TRACE 才生效（诊断用）
    rc_appcore::trace_log::init_to_stderr("RC_TRACE");
    // 无界面连接诊断：在初始化 XAML 之前处理（它不创建窗口）。
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--connect-probe") {
        std::process::exit(connect_probe::run(&args));
    }
    // M6：--version 供打包脚本读取版本（XAML 初始化前退出）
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
