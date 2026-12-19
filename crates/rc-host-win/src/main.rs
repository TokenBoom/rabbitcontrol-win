//! `rc-host-agent`：RabbitControl Windows 后台被控进程入口（用户态常驻代理 + 登录前无头受限代理）。
//!
//! ```text
//! rc-host-agent                            用户态常驻代理（由守护服务登录时拉起，或便携模式由主界面拉起）
//! rc-host-agent --prelogin --session <S>   登录前受限无头代理（仅允许 LocalSystem 守护服务拉起）
//! rc-host-agent --version                  版本号
//! ```

use rc_host_win::app::{self, Hooks};
use rc_host_win::{diag_log, engine::Engine, gui_probe, prelogin};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--version" || arg == "-V") {
        println!("rc-host-agent {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    // 登录前受限代理最前置分支：早于用户态 app_log::init 与任何 %USERPROFILE% 配置读取
    if args.iter().any(|arg| arg == "--prelogin") {
        let session_id = flag_value(&args, "--session")
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(0);
        if let Err(err) = prelogin::run(session_id) {
            eprintln!("[prelogin-agent] 启动失败：{err}");
            std::process::exit(1);
        }
        return;
    }

    let prefs = rc_appcore::local_prefs::LocalPrefs::load_from(
        &rc_appcore::local_prefs::LocalPrefs::path(),
    );
    if let Err(err) = rc_appcore::app_log::init("agent", &prefs.log_config()) {
        eprintln!("{err}");
    }
    diag_log!(
        "rc-host-agent {} 启动（pid {}，会话 {}）",
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        rc_appcore::named_pipe::current_session_id()
    );
    if let Err(err) = run(&args) {
        diag_log!("异常退出：{err}");
        std::process::exit(1);
    }
    diag_log!("已退出");
}

fn run(args: &[String]) -> Result<(), String> {
    let _com = app::init_com()?;
    let local_prefs = rc_appcore::local_prefs::LocalPrefs::load_from(
        &rc_appcore::local_prefs::LocalPrefs::path(),
    );
    let _ = rc_platform_win::apply_gpu_preferences(
        local_prefs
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
        local_prefs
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
    let _ = rc_platform_win::recover_window_mode_on_startup();
    rc_platform_win::recover_host_audio_mute_on_startup();
    rc_appcore::updater::register_win_update_hooks();
    let engine = Engine::new()?;
    let demo_prompt = cfg!(debug_assertions) && args.iter().any(|arg| arg == "--demo-approval");
    let demo_tray_menu = flag_value(args, "--demo-tray-menu").and_then(|value| {
        let (x, y) = value.split_once(',')?;
        Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
    });
    app::run(
        engine,
        Hooks {
            open_gui: Box::new(gui_probe::open_main_gui),
            after_user_quit: Box::new(|| {
                if let Err(err) = rc_appcore::daemon_ipc::standdown() {
                    diag_log!("通知守护服务暂停拉起失败：{err}");
                }
            }),
            demo_prompt,
            demo_tray_menu: cfg!(debug_assertions).then(|| demo_tray_menu).flatten(),
        },
    )
}

fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let index = args.iter().position(|arg| arg == flag)?;
    args.get(index + 1).map(String::as_str)
}
