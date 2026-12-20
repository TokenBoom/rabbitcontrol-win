//! Session S 登录前受限代理入口（`rc-host-agent --prelogin --session <S>`）。
//!
//! 安全性与生命周期不变量：
//! - **最前置安全门禁**（早于 `app_log::init` 与任何配置读取）：强校验 `LocalSystem`、
//!   `current_session_id() == S != 0`、`RC_CONFIG_DIR` 规范等于 `C:\ProgramData\RabbitControl\service-config`
//!   且逐级无重解析点；
//! - **零窗口/零托盘/零更新钩子**：绝不建窗、绝不注册 `register_win_update_hooks()`、绝不碰 `%USERPROFILE%`；
//! - **单实例互斥量 + 受限控制管道**：`Global\RabbitControlPreloginAgent-s{S}` 与
//!   `\\.\pipe\rabbitcontrol-prelogin-s{S}` 均施加 `SYSTEM + BA` 独占 DACL，管道鉴权在 `read_frame` 之后
//!   经 `impersonate_pipe_client_identity` 校验 `is_system`；
//! - **零锁竞争停机**：所有 `ensure_access_token` 激活预检在 `Engine` 锁外执行；`GracefulStop` 先写完
//!   成功回执再触发管道 `stop_event`，保证 `rc-daemon` 收到明确 ACK。

#![allow(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rc_appcore::app_log::{self, LogConfig, LogLevel};
use rc_appcore::daemon_ipc::{
    prelogin_mutex_name, prelogin_pipe_name, PreloginControlRequest, PreloginControlResponse,
};
use rc_appcore::named_pipe::{
    current_session_id, ConcurrentMessagePipeServer, OwnedEvent, PipeSecurity,
    MAX_MESSAGE_FRAME_BYTES,
};
use rc_win32core::session_probe::{impersonate_pipe_client_identity, verify_no_reparse_points};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::Threading::CreateMutexW;

use crate::diag_log;
use crate::engine::{run_activation_preflight, Engine};
use crate::win::wide;

/// `SYSTEM + Builtin Administrators` 独占安全描述符。
const SYSTEM_ADMIN_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)";
/// 无头引擎稳态兜底驱动节拍（500ms / 2 Hz；异步事件由 `PreloginCmd::Wake` 0ms 立即唤醒）。
const TICK: Duration = Duration::from_millis(500);
/// `SignalRuntime::poll()` 遇后台锁占用跳过时的单拍短补读间隔（20ms）。
const BUSY_RETRY_TICK: Duration = Duration::from_millis(20);
/// 控制管道单帧读写超时（毫秒）。
const CTRL_IO_TIMEOUT_MS: u32 = 3_000;
/// 控制管道最大并发实例数。
const CTRL_PIPE_INSTANCES: u32 = 4;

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

enum PreloginCmd {
    ReloadConfig,
    CertRenewed,
    GracefulStop {
        session_switching: bool,
        done_tx: mpsc::SyncSender<()>,
    },
    Wake,
}

/// 入口：校验登录前特权边界后启动纯无头受限代理循环。
pub fn run(expected_session_id: u32) -> Result<(), String> {
    // 1. 最前置安全门禁（早于日志初始化与任何磁盘访问）
    if !rc_win32core::token::is_running_as_local_system() {
        return Err("--prelogin 仅允许 LocalSystem 守护服务拉起".to_string());
    }
    let cur_session = current_session_id();
    if expected_session_id == 0 || cur_session != expected_session_id {
        return Err(format!(
            "--prelogin 会话校验失败：expected={expected_session_id} actual={cur_session}"
        ));
    }

    let (service_config_dir, logs_dir) = verify_prelogin_directories()?;

    // 2. 初始化受保护目录日志（失败不中止，但绝不回退到用户目录）
    let log_cfg = LogConfig {
        enabled: true,
        level: LogLevel::Info,
        retention_days: app_log::DEFAULT_RETENTION_DAYS,
    };
    if let Err(err) = app_log::init_in_dir(&logs_dir, "prelogin-agent", &log_cfg) {
        eprintln!("[prelogin-agent] 日志初始化失败：{err}");
    }

    // 3. 单实例互斥量（Global\RabbitControlPreloginAgent-s{S}，SYSTEM+BA 独占）
    let mutex_name = prelogin_mutex_name(expected_session_id);
    let _single_instance = match acquire_system_mutex(&mutex_name)? {
        Some(guard) => guard,
        None => {
            diag_log!("登录前代理已在会话 {expected_session_id} 运行，当前实例退出");
            return Ok(());
        }
    };

    // 4. 锁定进程级 PRELOGIN_MODE（单调原子置位）
    rc_win32core::set_prelogin_mode();
    let _com = crate::app::init_com()?;
    rc_platform_win::register_all();
    rc_platform_win::recover_host_audio_mute_on_startup();
    // 严格约束：登录前模式绝不注册远程更新钩子（register_win_update_hooks）

    diag_log!(
        "登录前受限代理 {} 启动（pid {}，会话 {}）",
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        expected_session_id
    );

    let stop_flag = Arc::new(AtomicBool::new(false));
    let engine = Arc::new(Mutex::new(Engine::new_prelogin(&service_config_dir)?));
    let host_start_cancel = engine
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .host_start_cancel_flag();
    let stop_session_switching = Arc::new(AtomicBool::new(false));
    let graceful_stop_in_progress = Arc::new(AtomicBool::new(false));
    let stop_event = Arc::new(
        OwnedEvent::new_manual_reset().map_err(|e| format!("创建登录前停机事件失败：{e}"))?,
    );
    let (cmd_tx, cmd_rx) = mpsc::channel::<PreloginCmd>();
    let wake_pending = Arc::new(AtomicBool::new(false));
    {
        let wp = Arc::clone(&wake_pending);
        let wake_tx = cmd_tx.clone();
        engine
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_event_waker(Some(Arc::new(move || {
                if !wp.swap(true, Ordering::SeqCst) {
                    let _ = wake_tx.send(PreloginCmd::Wake);
                }
            })));
    }

    let pipe_name = prelogin_pipe_name(expected_session_id);
    let pipe_thread = std::thread::Builder::new()
        .name(format!("rc-prelogin-ctl-s{expected_session_id}"))
        .spawn({
            let engine = Arc::clone(&engine);
            let stop_flag = Arc::clone(&stop_flag);
            let host_start_cancel = Arc::clone(&host_start_cancel);
            let stop_switching = Arc::clone(&stop_session_switching);
            let graceful_flag = Arc::clone(&graceful_stop_in_progress);
            let stop_event = Arc::clone(&stop_event);
            move || {
                serve_control_pipe(
                    &pipe_name,
                    engine,
                    cmd_tx,
                    stop_flag,
                    host_start_cancel,
                    stop_switching,
                    graceful_flag,
                    stop_event,
                )
            }
        })
        .map_err(|e| format!("启动登录前控制管道线程失败：{e}"))?;

    run_headless_engine_loop(
        &engine,
        &cmd_rx,
        &wake_pending,
        &stop_flag,
        &stop_session_switching,
        &graceful_stop_in_progress,
    );

    host_start_cancel.store(true, Ordering::Release);
    stop_flag.store(true, Ordering::SeqCst);
    // 若由 GracefulStop 触发停机，留给管道线程写完 ACK 后再置位 stop_event，避免提前取消写帧
    if !graceful_stop_in_progress.load(Ordering::Acquire) {
        stop_event.set();
    }
    let _ = pipe_thread.join();
    diag_log!("登录前受限代理已退出（会话 {expected_session_id}）");
    Ok(())
}

fn verify_prelogin_directories() -> Result<(PathBuf, PathBuf), String> {
    let program_data = std::env::var_os("ProgramData")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    let root = program_data.join("RabbitControl");
    let expected_cfg = root.join("service-config");
    let logs_dir = root.join("logs");

    let env_cfg = std::env::var_os("RC_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "--prelogin 缺少 RC_CONFIG_DIR 环境变量".to_string())?;
    verify_no_reparse_points(&env_cfg)?;
    verify_no_reparse_points(&expected_cfg)?;
    verify_no_reparse_points(&logs_dir)?;

    if !paths_equal_ascii_ci(&env_cfg, &expected_cfg) {
        return Err(format!(
            "--prelogin RC_CONFIG_DIR 非预期目录：actual={} expected={}",
            env_cfg.display(),
            expected_cfg.display()
        ));
    }
    Ok((expected_cfg, logs_dir))
}

fn paths_equal_ascii_ci(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        p.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    };
    norm(a) == norm(b)
}

fn acquire_system_mutex(name: &str) -> Result<Option<OwnedMutex>, String> {
    let sec = PipeSecurity::from_sddl(SYSTEM_ADMIN_SDDL)
        .map_err(|e| format!("构造登录前互斥量 DACL 失败：{e}"))?;
    let attrs = sec.attributes();
    let wide_name = wide(name);
    let handle = unsafe { CreateMutexW(Some(&attrs), false, PCWSTR(wide_name.as_ptr())) }
        .map_err(|e| format!("创建登录前单实例互斥量失败：{e}"))?;
    if handle.is_invalid() {
        return Err("CreateMutexW 返回无效句柄".to_string());
    }
    let guard = OwnedMutex(handle);
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return Ok(None);
    }
    Ok(Some(guard))
}

fn run_headless_engine_loop(
    engine: &Arc<Mutex<Engine>>,
    cmd_rx: &mpsc::Receiver<PreloginCmd>,
    wake_pending: &AtomicBool,
    stop_flag: &AtomicBool,
    stop_session_switching: &AtomicBool,
    graceful_stop_in_progress: &AtomicBool,
) {
    // 首次无锁预检并激活
    run_lockfree_activation(engine, stop_flag, graceful_stop_in_progress);
    let mut retry_soon = false;

    while !stop_flag.load(Ordering::Acquire) {
        let wait = if retry_soon { BUSY_RETRY_TICK } else { TICK };
        match cmd_rx.recv_timeout(wait) {
            Ok(PreloginCmd::ReloadConfig) => {
                let mut guard = engine.lock().unwrap_or_else(|e| e.into_inner());
                let _ = guard.reload_prefs();
            }
            Ok(PreloginCmd::CertRenewed) => {
                let mut guard = engine.lock().unwrap_or_else(|e| e.into_inner());
                if let Err(err) = guard.refresh_mtls_now() {
                    diag_log!("登录前热刷 mTLS 失败：{err}");
                }
            }
            Ok(PreloginCmd::GracefulStop {
                session_switching,
                done_tx,
            }) => {
                {
                    let mut guard = engine.lock().unwrap_or_else(|e| e.into_inner());
                    guard.shutdown_with_reason(session_switching);
                }
                let _ = done_tx.try_send(());
                return;
            }
            Ok(PreloginCmd::Wake) => {}
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }

        if stop_flag.load(Ordering::Acquire) || graceful_stop_in_progress.load(Ordering::Acquire) {
            continue;
        }
        // Dekker 消费者侧：必须在 `guard.tick()` 排空事件队列之前 `SeqCst` 清零待唤醒标志。
        wake_pending.swap(false, Ordering::SeqCst);
        let needs_activate = {
            let mut guard = engine.lock().unwrap_or_else(|e| e.into_inner());
            let out = guard.tick();
            retry_soon = out.retry_soon;
            out.needs_activate
        };
        if needs_activate
            && !stop_flag.load(Ordering::Acquire)
            && !graceful_stop_in_progress.load(Ordering::Acquire)
        {
            run_lockfree_activation(engine, stop_flag, graceful_stop_in_progress);
        }
    }

    // 兜底清理：保留 GracefulStop 记录的 session_switching 标志，防止超时退化为 ByeReason::Normal
    let switching = stop_session_switching.load(Ordering::Acquire);
    let mut guard = engine.lock().unwrap_or_else(|e| e.into_inner());
    guard.shutdown_with_reason(switching);
}

fn run_lockfree_activation(
    engine: &Arc<Mutex<Engine>>,
    stop_flag: &AtomicBool,
    graceful_stop_in_progress: &AtomicBool,
) {
    if stop_flag.load(Ordering::Acquire) || graceful_stop_in_progress.load(Ordering::Acquire) {
        return;
    }
    let inputs = {
        let guard = engine.lock().unwrap_or_else(|e| e.into_inner());
        guard.preflight_inputs()
    };
    let outcome = run_activation_preflight(inputs);
    if stop_flag.load(Ordering::Acquire) || graceful_stop_in_progress.load(Ordering::Acquire) {
        return;
    }
    let mut guard = engine.lock().unwrap_or_else(|e| e.into_inner());
    let _ = guard.apply_activation_outcome(outcome);
}

#[allow(clippy::too_many_arguments)]
fn serve_control_pipe(
    pipe_name: &str,
    engine: Arc<Mutex<Engine>>,
    cmd_tx: mpsc::Sender<PreloginCmd>,
    stop_flag: Arc<AtomicBool>,
    host_start_cancel: Arc<AtomicBool>,
    stop_session_switching: Arc<AtomicBool>,
    graceful_stop_in_progress: Arc<AtomicBool>,
    stop_event: Arc<OwnedEvent>,
) {
    let mut server = match ConcurrentMessagePipeServer::create(
        pipe_name,
        Some(SYSTEM_ADMIN_SDDL),
        CTRL_PIPE_INSTANCES,
        MAX_MESSAGE_FRAME_BYTES,
    ) {
        Ok(s) => s,
        Err(err) => {
            diag_log!("创建登录前控制管道失败（{pipe_name}）：{err}");
            // `Engine` 持有 `cmd_tx` 唤醒克隆，早退前必须显式置位 `stop_flag` 并唤醒主循环防孤儿挂死。
            stop_flag.store(true, Ordering::SeqCst);
            let _ = cmd_tx.send(PreloginCmd::Wake);
            return;
        }
    };
    diag_log!("登录前控制管道已就绪：{pipe_name}");
    let cancel = [stop_event.raw()];

    while !stop_flag.load(Ordering::Acquire) {
        let conn = match server.accept(&stop_event) {
            Ok(Some(c)) => c,
            Ok(None) => break,
            Err(err) => {
                diag_log!("登录前控制管道 accept 异常：{err}");
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        };

        let frame = match conn.read_frame(&cancel, CTRL_IO_TIMEOUT_MS) {
            Ok(f) => f,
            Err(_) => {
                conn.finish_session(&cancel);
                continue;
            }
        };

        // Win32 前置条件：必须在 read_frame 之后再调 ImpersonateNamedPipeClient
        let is_system =
            impersonate_pipe_client_identity(conn.raw_handle()).is_some_and(|id| id.is_system);
        let mut trigger_stop_after_reply = false;
        let reply = if !is_system {
            PreloginControlResponse {
                ok: false,
                error: Some("拒绝非 SYSTEM 调用登录前控制管道".to_string()),
                ..Default::default()
            }
        } else {
            match serde_json::from_str::<PreloginControlRequest>(frame.trim()) {
                Ok(PreloginControlRequest::Status) => {
                    let guard = engine.lock().unwrap_or_else(|e| e.into_inner());
                    let snap = guard.snapshot();
                    PreloginControlResponse {
                        ok: true,
                        signal_online: snap.signal_online,
                        host_listening: guard.host_listening(),
                        error: None,
                    }
                }
                Ok(PreloginControlRequest::ReloadConfig) => {
                    let _ = cmd_tx.send(PreloginCmd::ReloadConfig);
                    PreloginControlResponse {
                        ok: true,
                        ..Default::default()
                    }
                }
                Ok(PreloginControlRequest::CertRenewed) => {
                    let _ = cmd_tx.send(PreloginCmd::CertRenewed);
                    PreloginControlResponse {
                        ok: true,
                        ..Default::default()
                    }
                }
                Ok(PreloginControlRequest::GracefulStop { session_switching }) => {
                    // 立即中断可能在途的 9901 端口绑定重试（释放 Engine 锁），确保 done_rx 在 1.8s 窗口内完成交接
                    host_start_cancel.store(true, Ordering::Release);
                    stop_session_switching.store(session_switching, Ordering::SeqCst);
                    graceful_stop_in_progress.store(true, Ordering::SeqCst);
                    let (done_tx, done_rx) = mpsc::sync_channel(1);
                    let _ = cmd_tx.send(PreloginCmd::GracefulStop {
                        session_switching,
                        done_tx,
                    });
                    let _ = done_rx.recv_timeout(Duration::from_millis(1_800));
                    trigger_stop_after_reply = true;
                    PreloginControlResponse {
                        ok: true,
                        ..Default::default()
                    }
                }
                Err(err) => PreloginControlResponse {
                    ok: false,
                    error: Some(format!("无法识别的登录前控制请求：{err}")),
                    ..Default::default()
                },
            }
        };

        let wire = serde_json::to_string(&reply).unwrap_or_else(|_| r#"{"ok":false}"#.to_string());
        if trigger_stop_after_reply {
            // 停机回执不受 stop_event 取消，保证 rc-daemon 完整收到 ACK
            let _ = conn.write_frame(&wire, &[], 500);
            conn.finish_session(&[]);
            host_start_cancel.store(true, Ordering::Release);
            stop_flag.store(true, Ordering::SeqCst);
            stop_event.set();
            break;
        }
        let _ = conn.write_frame(&wire, &cancel, CTRL_IO_TIMEOUT_MS);
        conn.finish_session(&cancel);
    }
}
