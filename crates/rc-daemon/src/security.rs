//! 守护管道与桌面辅助器管道的访问控制：单句柄四重调用方鉴权（彻底消除 PID 复用 TOCTOU）。
//!
//! 两层设防：
//! 1. **管道内核 DACL**：仅放行 `SYSTEM`（`SY`）、`BUILTIN\Administrators`（`BA`）与本机交互登录用户（`IU`）；
//! 2. **单句柄四重核验**（[`authenticate_pipe_client`]）：
//!    - 一次性 `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_DUP_HANDLE, FALSE, pid)` 得到唯一 `client_proc`；
//!    - 后续会话号、完整性等级（`>= Medium`）、用户 SID / `SYSTEM` / `Administrators`、`PROCESS_NAME_NATIVE`
//!      同目录最小白名单（仅限 `rabbitcontrol-win.exe` / `rc-host-agent.exe`，**严禁包含 `rc-cli.exe`**）及
//!      跨进程 `DuplicateHandle` 全部复用同一个 `client_proc` 句柄。

#![allow(unsafe_code)] // 安全描述符 / 进程与令牌查询 FFI 边界

use windows::Win32::Foundation::{CloseHandle, HANDLE};
#[cfg(test)]
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::Security::{
    GetTokenInformation, TokenElevation, TokenSessionId, TOKEN_INFORMATION_CLASS, TOKEN_QUERY,
};
use windows::Win32::System::Pipes::GetNamedPipeClientProcessId;
use windows::Win32::System::RemoteDesktop::WTSQueryUserToken;
use windows::Win32::System::Threading::{
    OpenProcess, OpenProcessToken, PROCESS_DUP_HANDLE, PROCESS_QUERY_LIMITED_INFORMATION,
};

#[cfg(test)]
use rc_appcore::named_pipe::PipeSecurity as CorePipeSecurity;
use rc_win32core::token::{
    active_console_session_id, caller_integrity_at_least_medium, token_is_builtin_admin,
    token_is_local_system, token_sid_bytes, verify_client_process_same_dir,
};

/// 管道 DACL：SYSTEM 与管理员完全控制；本机交互登录的用户读写。
pub const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)";

/// 仅允许 `SYSTEM` 与 `BUILTIN\Administrators` 访问的严格 SDDL（用于停止事件与单实例互斥量）。
pub const SYSTEM_ADMIN_ONLY_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)";

/// 允许访问桌面辅助器与 `send-sas`/12 项凭据业务 IPC 的最小同目录可执行文件白名单（严禁包含 `rc-cli.exe`）。
pub const ALLOWED_CLIENT_EXES: [&str; 2] = ["rabbitcontrol-win.exe", "rc-host-agent.exe"];

/// 仅允许本机主界面（`rabbitcontrol-win.exe`）触发的显式用户确认高危操作白名单（严格排除面对网络的 `rc-host-agent.exe`）。
pub const ALLOWED_GUI_ONLY_EXES: [&str; 1] = ["rabbitcontrol-win.exe"];

/// 允许以 `LocalSystem` 身份连入 `desktop-helper` 的唯一登录前代理白名单。
pub const ALLOWED_PRELOGIN_HELPER_EXES: [&str; 1] = ["rc-host-agent.exe"];

/// 允许访问运维控制类 IPC（`ping`/`status`/`resume`/`stop-daemon`）的同目录守护进程自身。
pub const ALLOWED_DAEMON_SELF_EXES: [&str; 1] = ["rc-daemon.exe"];

/// 允许访问只读凭据读取接口（`binding-status`/`ensure-access-token`/`get-public-device-cert`）的最小 CLI 白名单。
///
/// 严禁进入 `ALLOWED_CLIENT_EXES`：不可访问 `desktop-helper`、`send-sas`、`install-update`、`vdd-*` 或改密/吊销接口。
pub const ALLOWED_CTL_EXES: [&str; 1] = ["rcctl.exe"];

/// RAII 进程句柄守卫（供单句柄鉴权 + `DuplicateHandle` 全链路复用，杜绝 PID 复用 TOCTOU）。
pub struct OwnedProcessHandle(HANDLE);

// SAFETY: Win32 进程内核句柄支持跨线程传递给 `DuplicateHandle` / `CloseHandle`，由 Arc 统一管理生命周期。
unsafe impl Send for OwnedProcessHandle {}
unsafe impl Sync for OwnedProcessHandle {}

impl OwnedProcessHandle {
    /// 底层只读进程句柄（严禁外部手动关闭）。
    pub fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedProcessHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// 私有令牌句柄 RAII。
struct OwnedToken(HANDLE);

impl Drop for OwnedToken {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// 一个进程的身份摘要（供 Session 0 `rc-daemon` 管道逐请求鉴权使用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallerIdentity {
    /// 调用方进程 PID（供虚拟屏单点托管 `owner_pid` 绑定与崩溃回收）。
    pub pid: u32,
    /// 进程所在的 Windows 会话号（0 = 服务会话）。
    pub session_id: u32,
    /// 用户 SID（原始字节）。
    pub sid: Vec<u8>,
    /// 进程令牌是否已提权（兼容既有字段语义：`SYSTEM` 或 `TokenElevation != 0`）。
    pub elevated: bool,
    /// 是否为 `NT AUTHORITY\SYSTEM`。
    pub is_system: bool,
    /// 是否为非受限、已提权的 `BUILTIN\Administrators`。
    pub is_admin: bool,
    /// 完整性等级是否 `>= Medium`（拒绝 Low / AppContainer 沙盒）。
    pub at_least_medium: bool,
    /// 可执行文件是否命中同目录最小白名单（`rabbitcontrol-win.exe` / `rc-host-agent.exe`）。
    pub same_dir_allowed: bool,
    /// 可执行文件是否为同目录主界面（严格仅限 `rabbitcontrol-win.exe`，排除 `rc-host-agent.exe`）。
    pub same_dir_gui: bool,
    /// 可执行文件是否为同目录 `rc-daemon.exe`（仅用于 `setup`/`status`/`ping` 等运维控制自检）。
    pub same_dir_daemon: bool,
    /// 可执行文件是否为同目录 `rcctl.exe`（最小权限：仅放行 `binding-status`/`ensure-access-token`/`get-public-device-cert`）。
    pub same_dir_ctl: bool,
}

/// 已通过单句柄四重校验的桌面辅助器客户端（携带同一 `proc_handle` 供 `DuplicateHandle` 使用）。
pub struct AuthenticatedClient {
    /// 对端进程 PID（仅用于日志诊断，绝不再用它二次 `OpenProcess`）。
    pub pid: u32,
    /// 已通过全部校验的同一进程句柄（含 `PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_DUP_HANDLE`）。
    pub proc_handle: OwnedProcessHandle,
    /// 是否为 `LocalSystem` 登录前受限代理客户端（必须施加三重零泄露门禁）。
    pub is_prelogin_client: bool,
}

/// 管道的安全属性（复用 `rc_appcore::named_pipe::PipeSecurity`）。
#[cfg(test)]
pub struct PipeSecurity {
    inner: CorePipeSecurity,
    attrs: SECURITY_ATTRIBUTES,
}

#[cfg(test)]
impl PipeSecurity {
    /// 只允许本机交互登录的用户、SYSTEM 与管理员连接。
    pub fn interactive_only() -> windows::core::Result<Self> {
        let inner = CorePipeSecurity::from_sddl(PIPE_SDDL)?;
        let attrs = inner.attributes();
        Ok(Self { inner, attrs })
    }

    /// 传给 `CreateNamedPipeW` 的安全属性。
    pub fn attributes(&self) -> *const SECURITY_ATTRIBUTES {
        let _ = &self.inner;
        &self.attrs
    }
}

/// 对 `desktop-helper` 新连入的命名管道客户端执行单句柄四重校验：
///
/// 1. 一次性 `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_DUP_HANDLE)`；
/// 2. 校验会话门禁：`client_session == expected_session == active_console_session_id()`；
/// 3. 校验完整性门禁：`Integrity >= Medium`；
/// 4. 校验用户门禁（当前活跃控制台用户 SID / `SYSTEM` / 提权 `Administrators`）与
///    同目录可执行文件最小白名单（`rabbitcontrol-win.exe` / `rc-host-agent.exe`）。
pub fn authenticate_desktop_client(
    pipe: HANDLE,
    expected_session_id: u32,
) -> Result<AuthenticatedClient, String> {
    let mut pid = 0u32;
    unsafe { GetNamedPipeClientProcessId(pipe, &mut pid) }
        .map_err(|e| format!("获取管道客户端 PID 失败：{e}"))?;
    if pid == 0 {
        return Err("拒绝 PID=0 客户端".to_string());
    }
    let proc_raw = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_DUP_HANDLE,
            false,
            pid,
        )
    }
    .map_err(|e| format!("打开客户端进程(pid={pid})句柄失败：{e}"))?;
    if proc_raw.is_invalid() {
        return Err(format!("客户端进程(pid={pid})句柄无效"));
    }
    let proc_handle = OwnedProcessHandle(proc_raw);

    let mut token_raw = HANDLE::default();
    unsafe { OpenProcessToken(proc_handle.raw(), TOKEN_QUERY, &mut token_raw) }
        .map_err(|e| format!("打开客户端(pid={pid})令牌失败：{e}"))?;
    let token = OwnedToken(token_raw);

    if !caller_integrity_at_least_medium(token.0) {
        return Err(format!("拒绝低完整性/沙盒进程(pid={pid})"));
    }

    let client_session = token_u32(token.0, TokenSessionId)
        .ok_or_else(|| format!("读取客户端(pid={pid})会话号失败"))?;
    let active_console = active_console_session_id()
        .ok_or_else(|| "当前无活跃控制台会话，拒绝桌面辅助器连接".to_string())?;
    if client_session != expected_session_id || active_console != expected_session_id {
        return Err(format!(
            "会话不匹配：client={client_session}, expected={expected_session_id}, console={active_console}"
        ));
    }

    let is_system = token_is_local_system(token.0);
    let is_admin = token_is_builtin_admin(token.0);
    if is_system {
        // 全部 LocalSystem 客户端均视为登录前代理，严格仅放行同目录 rc-host-agent.exe
        if !verify_client_process_same_dir(proc_handle.raw(), &ALLOWED_PRELOGIN_HELPER_EXES) {
            return Err(format!(
                "拒绝非 rc-host-agent.exe 的 SYSTEM 客户端(pid={pid})连接桌面辅助器"
            ));
        }
        return Ok(AuthenticatedClient {
            pid,
            proc_handle,
            is_prelogin_client: true,
        });
    }

    if !is_admin {
        let client_sid = token_sid_bytes(token.0)
            .ok_or_else(|| format!("读取客户端(pid={pid})用户 SID 失败"))?;
        let console_sid = session_user_sid(expected_session_id)
            .ok_or_else(|| format!("无法查询活跃控制台会话 {expected_session_id} 的用户 SID"))?;
        if client_sid != console_sid {
            return Err(format!("拒绝非活跃控制台登录用户(pid={pid})"));
        }
    }

    // 同一句柄校验同目录最小白名单（严格不含 rc-cli.exe）
    if !verify_client_process_same_dir(proc_handle.raw(), &ALLOWED_CLIENT_EXES) {
        return Err(format!(
            "客户端(pid={pid})未通过同目录白名单校验（仅放行 rabbitcontrol-win.exe / rc-host-agent.exe）"
        ));
    }

    Ok(AuthenticatedClient {
        pid,
        proc_handle,
        is_prelogin_client: false,
    })
}

/// 管道对端进程的身份（Session 0 `rc-daemon` 控制面使用，单句柄一次查齐）。
pub fn pipe_client_identity(pipe: HANDLE) -> Option<CallerIdentity> {
    let mut pid = 0u32;
    unsafe { GetNamedPipeClientProcessId(pipe, &mut pid) }.ok()?;
    process_identity(pid)
}

/// 指定桌面会话登录用户的 SID（服务以 LocalSystem 运行时可用）。
pub fn session_user_sid(session_id: u32) -> Option<Vec<u8>> {
    let mut token_raw = HANDLE::default();
    unsafe { WTSQueryUserToken(session_id, &mut token_raw) }.ok()?;
    let token = OwnedToken(token_raw);
    token_sid_bytes(token.0)
}

fn process_identity(pid: u32) -> Option<CallerIdentity> {
    if pid == 0 {
        return None;
    }
    let proc_raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    if proc_raw.is_invalid() {
        return None;
    }
    let proc_handle = OwnedProcessHandle(proc_raw);
    let mut token_raw = HANDLE::default();
    unsafe { OpenProcessToken(proc_handle.raw(), TOKEN_QUERY, &mut token_raw) }.ok()?;
    let token = OwnedToken(token_raw);

    let session_id = token_u32(token.0, TokenSessionId)?;
    let sid = token_sid_bytes(token.0)?;
    let is_system = token_is_local_system(token.0);
    let is_admin = token_is_builtin_admin(token.0);
    let elevated = is_system || token_u32(token.0, TokenElevation).is_some_and(|v| v != 0);
    let at_least_medium = caller_integrity_at_least_medium(token.0);
    let same_dir_allowed = verify_client_process_same_dir(proc_handle.raw(), &ALLOWED_CLIENT_EXES);
    let same_dir_gui = verify_client_process_same_dir(proc_handle.raw(), &ALLOWED_GUI_ONLY_EXES);
    let same_dir_daemon =
        verify_client_process_same_dir(proc_handle.raw(), &ALLOWED_DAEMON_SELF_EXES);
    let same_dir_ctl = verify_client_process_same_dir(proc_handle.raw(), &ALLOWED_CTL_EXES);

    Some(CallerIdentity {
        pid,
        session_id,
        sid,
        elevated,
        is_system,
        is_admin,
        at_least_medium,
        same_dir_allowed,
        same_dir_gui,
        same_dir_daemon,
        same_dir_ctl,
    })
}

/// 读取一个 `u32` 大小的令牌信息（会话号 / 提权标志）。
fn token_u32(token: HANDLE, class: TOKEN_INFORMATION_CLASS) -> Option<u32> {
    let mut value = 0u32;
    let mut returned = 0u32;
    unsafe {
        GetTokenInformation(
            token,
            class,
            Some((&mut value as *mut u32).cast::<core::ffi::c_void>()),
            std::mem::size_of::<u32>() as u32,
            &mut returned,
        )
    }
    .ok()?;
    Some(value)
}

#[cfg(test)]
#[path = "security_tests.rs"]
mod tests;
