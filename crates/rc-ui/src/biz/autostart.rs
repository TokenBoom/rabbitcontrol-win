//! 开机自动启动（M5b GUI 侧）：守护服务安装/卸载（UAC 提权）、双模式热切换两阶段交还与状态探测。
//!
//! 流程：`ShellExecuteExW(runas)` 单次提权调 `rc-daemon setup|teardown`，
//! 严格校验进程退出码 `GetExitCodeProcess == 0` 与 SCM 状态（停服必须确认 `ERROR_SERVICE_DOES_NOT_EXIST`），
//! 全部纯阻塞函数，调用方须在工作线程执行。

#![allow(unsafe_code)] // ShellExecuteExW / GetExitCodeProcess FFI

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rc_appcore::agent_ipc::{self, Request};
use rc_appcore::daemon_ipc::{
    self, BindingState, BindingStatus, DaemonManagedMarker, DaemonStatusInfo, EnrollMode,
};
use rc_client_core::auth_client::AuthSessionManager;
use rc_client_core::config_paths::acquire_file_lock;
use rc_win32core::session_probe::{probe_windows_service_presence, ServicePresence};
use windows58::core::PCWSTR;
use windows58::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows58::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
use windows58::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows58::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::biz::{agent_proxy, daemon_auth};

/// 同目录守护可执行名。
const DAEMON_EXE: &str = "rc-daemon.exe";
/// 探测守护服务的超时：服务卡住时不能拖慢界面。
const PROBE_TIMEOUT_MS: u32 = 1_500;
/// 交还阶段锁超时。
const HANDOFF_LOCK_TIMEOUT: Duration = Duration::from_secs(20);

/// 守护服务状态探测/切换结果（供设置页展示真实服务与登录前就绪态）。
#[derive(Debug, Clone, Default)]
pub struct AutoStartResult {
    /// 守护服务是否正在运行且管道可达。
    pub running: bool,
    /// 当前调用方视角的守护绑定状态（服务运行时有效）。
    pub binding: Option<BindingStatus>,
    /// 守护服务扩展运行状态（服务运行时有效）。
    pub status: Option<DaemonStatusInfo>,
}

/// 守护服务是否在线（管道 Ping，带超时）。
pub fn daemon_reachable() -> bool {
    daemon_query(r#"{"op":"ping"}"#).is_some()
}

/// 守护服务查询（返回响应 JSON 文本）。
pub fn daemon_query(frame: &str) -> Option<String> {
    daemon_ipc::call(frame, PROBE_TIMEOUT_MS).ok()
}

/// 探测守护服务当前运行态、绑定态与登录前就绪态。
pub fn probe_service_state() -> AutoStartResult {
    let status = daemon_ipc::status_info().ok();
    let binding = daemon_ipc::binding_status().ok();
    let running = status.is_some() || binding.is_some() || daemon_reachable();
    AutoStartResult {
        running,
        binding,
        status,
    }
}

struct HandoffPauseGuard(Arc<AtomicBool>);

impl HandoffPauseGuard {
    fn enter(flag: Arc<AtomicBool>) -> Self {
        flag.store(true, Ordering::SeqCst);
        Self(flag)
    }
}

impl Drop for HandoffPauseGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// 开关被控自启服务：`on=true` 安装启动并纳管，`on=false` 执行两阶段无竞态停服交还。
pub fn set_enabled_with_handoff(
    on: bool,
    manager: &AuthSessionManager,
    server_path: &Path,
    proxy_mode: bool,
    handoff_paused: Arc<AtomicBool>,
) -> Result<AutoStartResult, String> {
    if on {
        enable_service_and_enroll(manager, server_path, proxy_mode, handoff_paused)
    } else {
        disable_service_with_handoff(manager, proxy_mode, handoff_paused)
    }
}

/// 便携 → 服务：安装并启动 `rc-daemon`，将当前已登录账号原子纳管（`MigrateIfUnbound`），
/// 期间持 `HandoffPauseGuard` 暂停同步线程与观察者，不主动 kill 受管 `rc-host-agent`。
fn enable_service_and_enroll(
    manager: &AuthSessionManager,
    server_path: &Path,
    proxy_mode: bool,
    handoff_paused: Arc<AtomicBool>,
) -> Result<AutoStartResult, String> {
    let _pause_guard = HandoffPauseGuard::enter(handoff_paused);
    run_elevated_daemon("setup")?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if daemon_reachable() {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    if !daemon_reachable() {
        return Err("服务已授权但未能在 10 秒内就绪".to_string());
    }

    let _ = daemon_ipc::resume();
    if manager.current_session().is_some() && daemon_auth::is_standard_user_config_dir() {
        if let Err(err) = daemon_auth::enroll_session_to_daemon(
            manager,
            server_path,
            EnrollMode::MigrateIfUnbound,
        ) {
            tracing::warn!("[autostart] 开启服务后自动纳管当前登录态失败：{err}");
        }
    }
    let _ = daemon_ipc::prepare_user_takeover();
    if proxy_mode {
        // 等待受管用户态代理就绪并同步认证与证书，不 kill 已运行受管代理
        wait_for_agent_ping(15, Duration::from_millis(150));
        agent_proxy::proxy_reload_auth_and_certs(false);
    }
    Ok(probe_service_state())
}

/// 服务 → 便携：严格遵循两阶段无竞态停服交还协议（§4.2.3 `begin-handoff-to-user` / `abort-handoff-resume`）。
fn disable_service_with_handoff(
    manager: &AuthSessionManager,
    proxy_mode: bool,
    handoff_paused: Arc<AtomicBool>,
) -> Result<AutoStartResult, String> {
    let _pause_guard = HandoffPauseGuard::enter(handoff_paused);
    let standard_dir = daemon_auth::is_standard_user_config_dir();
    let is_bound_self = if !standard_dir {
        false
    } else {
        match daemon_ipc::binding_status() {
            Ok(st) => st.state == BindingState::BoundSelf,
            Err(err) => {
                // 若本机存在纳管标记且无本地 auth.json，守护保险库持有唯一 RT：查询失败必须 fail-closed 严禁盲删
                if daemon_auth::has_current_user_managed_marker_local()
                    && !manager.auth_path().exists()
                {
                    return Err(format!(
                        "无法从后台服务确认当前登录态，为防止凭据丢失已取消关闭服务：{err}"
                    ));
                }
                false
            }
        }
    };

    let mut staged_handoff = false;
    if is_bound_self {
        // Phase 1：开启 120s 冻结窗并取回权威 StoredAuthSession，仅写暂存 auth.json.handoff
        let session = daemon_ipc::begin_handoff_to_user()
            .map_err(|err| format!("向后台服务请求交还登录态失败：{err}"))?;
        let auth_path = manager.auth_path();
        let Some(_lock) = acquire_file_lock(&auth_path, HANDOFF_LOCK_TIMEOUT) else {
            let _ = daemon_ipc::abort_handoff_resume();
            return Err("等待认证文件锁超时，已取消关闭后台服务".to_string());
        };
        if let Err(err) = daemon_auth::write_handoff_staging_file(&session) {
            let _ = daemon_ipc::abort_handoff_resume();
            return Err(err);
        }
        staged_handoff = true;
    }

    // 提权执行 rc-daemon.exe teardown（无条件清理 daemon-vault 与 service-config）
    let elevated_res = run_elevated_daemon("teardown");
    let scm_confirmed = if elevated_res.is_ok() {
        // 优先等待非提权 SCM 确认 ERROR_SERVICE_DOES_NOT_EXIST (1060)
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut not_installed = false;
        while Instant::now() < deadline {
            if probe_windows_service_presence(daemon_auth::DAEMON_SERVICE_NAME)
                == ServicePresence::NotInstalled
            {
                not_installed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        not_installed
    } else {
        false
    };

    if let Err(err) = elevated_res {
        if staged_handoff {
            // 严禁盲删 auth.json.handoff：仅在守护服务明确确认仍在运行并已解除冻结窗时才清理暂存文件
            match daemon_ipc::abort_handoff_resume() {
                Ok(()) => {
                    let staging = DaemonManagedMarker::handoff_staging_path();
                    let _ = std::fs::remove_file(&staging);
                }
                Err(resume_err) => {
                    tracing::warn!(
                        "[autostart] teardown 失败且未能确认守护恢复（保留 auth.json.handoff 防丢凭据）：{resume_err}"
                    );
                }
            }
        }
        return Err(err);
    }

    if !scm_confirmed {
        // teardown 进程退出码为 0，但 services.msc 等外部句柄可能令 SCM 短暂停在 MARKED_FOR_DELETE：
        // 若守护管道已不可达，说明 daemon-vault 已清理，必须转正 auth.json.handoff 而绝不能删除！
        match daemon_ipc::abort_handoff_resume() {
            Ok(()) => {
                // 守护居然还在运行：回滚删除暂存文件并报错
                if staged_handoff {
                    let staging = DaemonManagedMarker::handoff_staging_path();
                    let _ = std::fs::remove_file(&staging);
                }
                return Err("后台服务未能彻底卸载，请重试".to_string());
            }
            Err(rc_appcore::daemon_ipc::DaemonAuthError::NotRunning) => {
                tracing::warn!(
                    "[autostart] teardown 已成功退出且守护管道已停止（SCM 可能处于 MARKED_FOR_DELETE），继续转正本地登录态防丢凭据"
                );
            }
            Err(resume_err) => {
                tracing::warn!(
                    "[autostart] SCM 状态未明且守护响应异常（保留 auth.json.handoff 等待重启自愈）：{resume_err}"
                );
                return Err(
                    "后台服务卸载状态暂未确认，已保留交还凭据，请稍后重试或重启客户端".to_string(),
                );
            }
        }
    }

    // Phase 2：服务确认已卸载 → 原子转正 auth.json.handoff → 删 daemon-managed.json → 重载内存 RT
    if staged_handoff {
        let auth_path = manager.auth_path();
        let staging = DaemonManagedMarker::handoff_staging_path();
        let Some(_lock) = acquire_file_lock(&auth_path, HANDOFF_LOCK_TIMEOUT) else {
            return Err("停服成功但等待认证文件锁超时，请重启客户端自动恢复登录态".to_string());
        };
        daemon_auth::promote_handoff_file(&staging, &auth_path)?;
        daemon_auth::remove_managed_marker();
        drop(_lock);
        if let Err(err) = manager.reload_from_disk() {
            tracing::warn!("[autostart] 停服交还后重载本地 auth.json 失败：{err}");
        }
    } else if standard_dir {
        daemon_auth::remove_managed_marker();
    }

    if proxy_mode {
        // 显式拉起便携态 rc-host-agent.exe（不带 --gui-pid）以维持代理模式零断线体验
        if agent_ipc::call_typed(&Request::Ping, 300).is_err() {
            let _ = crate::spawn_agent();
            wait_for_agent_ping(15, Duration::from_millis(150));
        }
        agent_proxy::proxy_reload_auth_and_certs(false);
    }

    Ok(AutoStartResult {
        running: false,
        binding: None,
        status: None,
    })
}

fn wait_for_agent_ping(max_attempts: u32, interval: Duration) -> bool {
    for _ in 0..max_attempts {
        if agent_ipc::call_typed(&Request::Ping, 300).is_ok() {
            return true;
        }
        std::thread::sleep(interval);
    }
    false
}

/// UAC 提权运行 `rc-daemon.exe <verb>`，严格等待退出并校验 `GetExitCodeProcess == 0`。
fn run_elevated_daemon(verb: &str) -> Result<(), String> {
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(DAEMON_EXE)))
        .filter(|p| p.exists())
        .ok_or_else(|| format!("未找到 {DAEMON_EXE}（请重新安装客户端）"))?;
    let file = wide(&exe.to_string_lossy());
    let params = wide(verb);
    let runas = wide("runas");
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(runas.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe {
        ShellExecuteExW(&mut info).map_err(|e| format!("UAC 提权失败：{e}"))?;
        if info.hProcess == HANDLE::default() {
            return Err("UAC 提权进程未启动或已被取消".to_string());
        }
        let wait = WaitForSingleObject(info.hProcess, INFINITE);
        let mut exit_code: u32 = u32::MAX;
        let got_code = GetExitCodeProcess(info.hProcess, &mut exit_code).is_ok();
        let _ = CloseHandle(info.hProcess);
        if wait != WAIT_OBJECT_0 {
            return Err("提权进程等待异常".to_string());
        }
        if !got_code || exit_code != 0 {
            return Err(format!(
                "执行后台服务操作（{verb}）失败（退出码 {exit_code}）"
            ));
        }
    }
    Ok(())
}

/// UTF-16（NUL 终止）。
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_reachable_is_safe_offline() {
        // 服务未运行时 Ping 必须安全返回 false（不 panic / 不长阻塞）
        let reachable = daemon_reachable();
        assert!(!reachable);
    }
}
