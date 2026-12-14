//! Windows 控制台会话探测、多会话检查、非提权 SCM 服务探测、重解析点校验与跨权限管道鉴权（FFI 边界模块）。
//!
//! 安全性与并发不变量：
//! - [`query_console_session_state`] 严格区分 `ERROR_NO_TOKEN (1008)` + `WTSActive`（真实无人登录）
//!   与其他瞬态 RPC/系统错误（`TransientUnknown`），绝不把查询失败误判为无人登录；
//! - [`impersonate_pipe_client_identity`] 通过 RAII `RevertGuard` 保证无论成功/早退必调 `RevertToSelf()`，
//!   使 Medium IL 普通用户进程无需 `OpenProcess` 即可安全识别 `LocalSystem` 与提权管理员对端；
//! - [`verify_pipe_server_same_dir`] 供 `LocalSystem` 客户端在向用户态管道写帧前校验对端真实镜像路径，
//!   配合 `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION` 杜绝 Named Pipe Impersonation LPE；
//! - 全部 Win32 内核句柄 / 堆内存（`LocalFree` / `WTSFreeMemory` / `CloseServiceHandle`）均由 RAII 释放。

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::path::{Component, Path};

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_INSUFFICIENT_BUFFER, ERROR_NO_TOKEN,
    ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SUCCESS, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LUID,
};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{
    AdjustTokenPrivileges, GetTokenInformation, LookupPrivilegeValueW, RevertToSelf,
    TokenPrivileges, TokenSessionId, LUID_AND_ATTRIBUTES, PSID, SE_CHANGE_NOTIFY_NAME,
    SE_PRIVILEGE_REMOVED, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::Storage::FileSystem::{
    GetFileAttributesW, FILE_ATTRIBUTE_REPARSE_POINT, INVALID_FILE_ATTRIBUTES,
};
use windows::Win32::System::Pipes::{GetNamedPipeServerProcessId, ImpersonateNamedPipeClient};
use windows::Win32::System::RemoteDesktop::{
    WTSActive, WTSConnected, WTSDisconnected, WTSEnumerateSessionsW, WTSFreeMemory,
    WTSQuerySessionInformationW, WTSQueryUserToken, WTS_CONNECTSTATE_CLASS,
    WTS_CURRENT_SERVER_HANDLE, WTS_SESSION_INFOW,
};
use windows::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, SC_HANDLE, SC_MANAGER_CONNECT,
    SERVICE_QUERY_STATUS,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, OpenProcess, OpenProcessToken, OpenThreadToken,
    PROCESS_QUERY_LIMITED_INFORMATION,
};

use crate::token::{
    caller_integrity_at_least_medium, token_is_builtin_admin, token_is_local_system,
    token_sid_bytes, verify_client_process_same_dir,
};

/// `WTSConnectState`（`WTS_INFO_CLASS::WTSConnectState = 8`）。
use windows::Win32::System::RemoteDesktop::WTSConnectState;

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

struct OwnedScHandle(SC_HANDLE);

impl Drop for OwnedScHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseServiceHandle(self.0);
            }
        }
    }
}

struct RevertGuard(bool);

impl Drop for RevertGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                let _ = RevertToSelf();
            }
        }
    }
}

fn encode_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 活动控制台会话的精确登录态探测结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConsoleSessionProbe {
    /// 已有交互用户登录。
    LoggedIn {
        /// 控制台会话号。
        session_id: u32,
        /// 登录用户的原始 SID 字节序列。
        user_sid: Vec<u8>,
    },
    /// 已确认为活动控制台登录界面且无交互登录用户（`WTSActive` + `ERROR_NO_TOKEN`）。
    PreLogin {
        /// 控制台会话号。
        session_id: u32,
    },
    /// 会话尚未就绪、非活动或系统查询瞬态失败（不可误判为无人登录）。
    TransientUnknown,
}

/// 探测指定活动控制台会话的精确登录态（仅 `LocalSystem` 服务调用）。
pub fn query_console_session_state(session_id: u32) -> ConsoleSessionProbe {
    if session_id == 0 {
        return ConsoleSessionProbe::TransientUnknown;
    }
    let Some(connect_state) = query_session_connect_state(session_id) else {
        return ConsoleSessionProbe::TransientUnknown;
    };

    let mut token_raw = HANDLE::default();
    match unsafe { WTSQueryUserToken(session_id, &mut token_raw) } {
        Ok(()) => {
            let token = OwnedHandle(token_raw);
            match token_sid_bytes(token.0) {
                Some(user_sid) => ConsoleSessionProbe::LoggedIn {
                    session_id,
                    user_sid,
                },
                None => ConsoleSessionProbe::TransientUnknown,
            }
        }
        Err(err) => {
            let is_no_token = err.code() == ERROR_NO_TOKEN.to_hresult()
                || unsafe { GetLastError() } == ERROR_NO_TOKEN;
            if is_no_token && connect_state == WTSActive {
                ConsoleSessionProbe::PreLogin { session_id }
            } else {
                ConsoleSessionProbe::TransientUnknown
            }
        }
    }
}

fn query_session_connect_state(session_id: u32) -> Option<WTS_CONNECTSTATE_CLASS> {
    let mut buffer = PWSTR::null();
    let mut bytes = 0u32;
    unsafe {
        WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            session_id,
            WTSConnectState,
            &mut buffer,
            &mut bytes,
        )
    }
    .ok()?;
    if buffer.0.is_null() {
        return None;
    }
    let state = if (bytes as usize) >= std::mem::size_of::<WTS_CONNECTSTATE_CLASS>() {
        Some(unsafe { *buffer.0.cast::<WTS_CONNECTSTATE_CLASS>() })
    } else {
        None
    };
    unsafe {
        WTSFreeMemory(buffer.0.cast::<c_void>());
    }
    state
}

/// 判断指定用户 SID 是否已在除 `exclude_session` 外的其他会话登录（含 `WTSActive` / `WTSConnected` / `WTSDisconnected`）。
///
/// 用于防止绑定用户通过 RDP 登录或关窗断连未注销（会话内进程仍持信令）时，物理控制台误启登录前代理造成信令互踢。
pub fn is_sid_logged_in_other_session(owner_sid: &[u8], exclude_session: u32) -> bool {
    if owner_sid.is_empty() {
        return false;
    }
    let mut sessions_ptr: *mut WTS_SESSION_INFOW = std::ptr::null_mut();
    let mut count = 0u32;
    if unsafe {
        WTSEnumerateSessionsW(
            WTS_CURRENT_SERVER_HANDLE,
            0,
            1,
            &mut sessions_ptr,
            &mut count,
        )
    }
    .is_err()
    {
        return false;
    }
    if sessions_ptr.is_null() {
        return false;
    }
    let mut found = false;
    let slice = unsafe { std::slice::from_raw_parts(sessions_ptr, count as usize) };
    for info in slice {
        let sid = info.SessionId;
        if sid == 0 || sid == exclude_session {
            continue;
        }
        if info.State != WTSActive && info.State != WTSConnected && info.State != WTSDisconnected {
            continue;
        }
        let mut token_raw = HANDLE::default();
        if unsafe { WTSQueryUserToken(sid, &mut token_raw) }.is_ok() {
            let token = OwnedHandle(token_raw);
            if token_sid_bytes(token.0).is_some_and(|s| s == owner_sid) {
                found = true;
                break;
            }
        }
    }
    unsafe {
        WTSFreeMemory(sessions_ptr.cast::<c_void>());
    }
    found
}

/// Windows 系统服务存在性探测结果（非提权只读）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServicePresence {
    /// 服务已安装于 SCM（无论当前处于运行、停止或崩溃重启中）。
    Present,
    /// SCM 明确报告服务不存在（`ERROR_SERVICE_DOES_NOT_EXIST = 1060`）。
    NotInstalled,
    /// 打开 SCM 或查询失败（权限/瞬态错误），不可误判为已卸载。
    Unknown,
}

/// 以非提权只读方式探测指定 Windows 服务是否已安装。
pub fn probe_windows_service_presence(service_name: &str) -> ServicePresence {
    let Ok(scm_raw) =
        (unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) })
    else {
        return ServicePresence::Unknown;
    };
    let scm = OwnedScHandle(scm_raw);
    let wide = encode_wide(service_name);
    match unsafe { OpenServiceW(scm.0, PCWSTR(wide.as_ptr()), SERVICE_QUERY_STATUS) } {
        Ok(svc_raw) => {
            let _svc = OwnedScHandle(svc_raw);
            ServicePresence::Present
        }
        Err(err) => {
            if err.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() {
                ServicePresence::NotInstalled
            } else {
                ServicePresence::Unknown
            }
        }
    }
}

/// 剥离非卷根路径的尾部反斜杠/斜杠，防止 `GetFileAttributesW` 沿尾部 `\` 穿透目录 Junction/Symlink。
fn normalize_path_for_reparse_probe(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let trimmed = raw.trim_end_matches(['\\', '/']);
    if trimmed.is_empty() || trimmed.ends_with(':') {
        raw.into_owned()
    } else {
        trimmed.to_string()
    }
}

/// 检测指定路径本身是否带 `FILE_ATTRIBUTE_REPARSE_POINT`（Junction / Symlink）。
///
/// 路径不存在时返回 `Ok(false)`；其他属性读取错误返回 `Err`。
pub fn path_is_reparse_point(path: &Path) -> Result<bool, String> {
    let normalized = normalize_path_for_reparse_probe(path);
    let wide = encode_wide(&normalized);
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        let err = unsafe { GetLastError() };
        // ERROR_FILE_NOT_FOUND(2) / ERROR_PATH_NOT_FOUND(3)
        if err.0 == 2 || err.0 == 3 {
            return Ok(false);
        }
        return Err(format!(
            "读取路径属性失败（{}）：win32={}",
            path.display(),
            err.0
        ));
    }
    Ok((attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0)
}

/// 逐级校验 `path` 及其全部已存在的祖先目录（直至卷根）均不含重解析点（防 Junction/Symlink LPE）。
///
/// 强制拒绝相对路径与含 `..` 跳转的路径，并在探测前剥离尾部 `\`/`/` 防止穿透叶目录 Junction。
pub fn verify_no_reparse_points(path: &Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err(format!("受保护路径必须为绝对路径：{}", path.display()));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("受保护路径禁止包含 .. 跳转：{}", path.display()));
    }
    let normalized = std::path::PathBuf::from(normalize_path_for_reparse_probe(path));
    let mut current = Some(normalized.as_path());
    while let Some(p) = current {
        if p.parent().is_none() {
            break;
        }
        if path_is_reparse_point(p)? {
            return Err(format!(
                "检测到受保护路径含重解析点/符号链接：{}",
                p.display()
            ));
        }
        current = p.parent();
    }
    Ok(())
}

/// 将给定令牌中除 `SeChangeNotifyPrivilege` 外的所有特权逐项移除（`SE_PRIVILEGE_REMOVED`）。
///
/// 严禁使用 `DisableAllPrivileges = true`（那是禁用而非移除）；逐项 `SE_PRIVILEGE_REMOVED`
/// 使子进程即使受控也无法再通过 `AdjustTokenPrivileges` 重新启用高危特权。
pub fn strip_token_privileges_except_change_notify(token: HANDLE) -> Result<(), String> {
    if token.is_invalid() {
        return Err("令牌句柄无效".to_string());
    }
    let mut keep_luid = LUID::default();
    unsafe { LookupPrivilegeValueW(PCWSTR::null(), SE_CHANGE_NOTIFY_NAME, &mut keep_luid) }
        .map_err(|e| format!("查询 SeChangeNotifyPrivilege LUID 失败：{e}"))?;

    let mut needed = 0u32;
    let probe = unsafe { GetTokenInformation(token, TokenPrivileges, None, 0, &mut needed) };
    match probe {
        Err(err) if err.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => {}
        Err(err) => return Err(format!("探测 TokenPrivileges 缓冲大小失败：{err}")),
        Ok(()) => return Err("探测 TokenPrivileges 未返回预期缓冲区大小".to_string()),
    }
    let entries_offset = std::mem::offset_of!(TOKEN_PRIVILEGES, Privileges);
    let entry_size = std::mem::size_of::<LUID_AND_ATTRIBUTES>();
    if (needed as usize) < entries_offset {
        return Err(format!("TokenPrivileges 返回字节数异常：{needed}"));
    }

    // 4 字节对齐缓冲，消除 Vec<u8> -> TOKEN_PRIVILEGES 对齐 UB 与 FAM 越界 provenance UB
    let mut buf = vec![0u32; (needed as usize).div_ceil(std::mem::size_of::<u32>())];
    let buf_bytes = (buf.len() * std::mem::size_of::<u32>()) as u32;
    unsafe {
        GetTokenInformation(
            token,
            TokenPrivileges,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            buf_bytes,
            &mut needed,
        )
    }
    .map_err(|e| format!("读取 TokenPrivileges 失败：{e}"))?;

    let count = buf[0] as usize;
    let required_bytes = entries_offset
        .checked_add(
            count
                .checked_mul(entry_size)
                .ok_or_else(|| "TokenPrivileges 数量溢出".to_string())?,
        )
        .ok_or_else(|| "TokenPrivileges 长度溢出".to_string())?;
    if (needed as usize) < required_bytes || required_bytes > buf.len() * std::mem::size_of::<u32>()
    {
        return Err(format!(
            "TokenPrivileges 缓冲边界校验失败：needed={needed} required={required_bytes}"
        ));
    }

    let entries_base = unsafe {
        buf.as_ptr()
            .cast::<u8>()
            .add(entries_offset)
            .cast::<LUID_AND_ATTRIBUTES>()
    };
    let mut to_remove = Vec::with_capacity(count);
    for idx in 0..count {
        let entry = unsafe { std::ptr::read_unaligned(entries_base.add(idx)) };
        if entry.Luid.LowPart != keep_luid.LowPart || entry.Luid.HighPart != keep_luid.HighPart {
            to_remove.push(LUID_AND_ATTRIBUTES {
                Luid: entry.Luid,
                Attributes: SE_PRIVILEGE_REMOVED,
            });
        }
    }
    if to_remove.is_empty() {
        return Ok(());
    }

    let payload_bytes = entries_offset
        .checked_add(
            to_remove
                .len()
                .checked_mul(entry_size)
                .ok_or_else(|| "待剥离特权数量溢出".to_string())?,
        )
        .ok_or_else(|| "待剥离特权载荷长度溢出".to_string())?;
    let mut out = vec![0u32; payload_bytes.div_ceil(std::mem::size_of::<u32>())];
    out[0] = to_remove.len() as u32;
    let out_entries = unsafe {
        out.as_mut_ptr()
            .cast::<u8>()
            .add(entries_offset)
            .cast::<LUID_AND_ATTRIBUTES>()
    };
    unsafe {
        std::ptr::copy_nonoverlapping(to_remove.as_ptr(), out_entries, to_remove.len());
        AdjustTokenPrivileges(
            token,
            false,
            Some(out.as_ptr().cast::<TOKEN_PRIVILEGES>()),
            0,
            None,
            None,
        )
    }
    .map_err(|e| format!("剥离令牌特权失败：{e}"))?;
    let last_err = unsafe { GetLastError() };
    if last_err != ERROR_SUCCESS {
        return Err(format!(
            "AdjustTokenPrivileges 未完整剥离全部特权：win32={}",
            last_err.0
        ));
    }
    Ok(())
}

/// 将原始二进制 SID 转为标准字符串形式（如 `"S-1-5-21-..."`）。
pub fn sid_bytes_to_string(sid: &[u8]) -> Option<String> {
    if sid.len() < 8 {
        return None;
    }
    // Windows SID 结构：Revision(1) + SubAuthorityCount(<=15) + IdentifierAuthority(6) + 4*SubAuthorityCount
    let revision = sid[0];
    let sub_auth_count = usize::from(sid[1]);
    if revision != 1 || sub_auth_count > 15 || sid.len() < 8 + 4 * sub_auth_count {
        return None;
    }
    // 拷贝到 4 字节对齐缓冲满足 PSID 对齐要求
    let words = sid.len().div_ceil(4);
    let mut aligned = vec![0u32; words];
    unsafe {
        std::ptr::copy_nonoverlapping(sid.as_ptr(), aligned.as_mut_ptr().cast::<u8>(), sid.len());
    }
    let psid = PSID(aligned.as_mut_ptr().cast::<c_void>());
    let mut str_ptr = PWSTR::null();
    unsafe { ConvertSidToStringSidW(psid, &mut str_ptr) }.ok()?;
    if str_ptr.0.is_null() {
        return None;
    }
    let result = unsafe { str_ptr.to_string() }.ok();
    unsafe {
        let _ = LocalFree(HLOCAL(str_ptr.0.cast::<c_void>()));
    }
    result
}

/// 查询当前进程主令牌的用户 SID 字节序列。
pub fn current_user_sid_bytes() -> Option<Vec<u8>> {
    let mut token_raw = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token_raw) }.ok()?;
    let token = OwnedHandle(token_raw);
    token_sid_bytes(token.0)
}

/// 查询当前进程主令牌的用户 SID 字符串（供构造用户态管道专属 SDDL）。
pub fn current_user_sid_string() -> Option<String> {
    let bytes = current_user_sid_bytes()?;
    sid_bytes_to_string(&bytes)
}

/// 经 `ImpersonateNamedPipeClient` + `OpenThreadToken(TOKEN_QUERY, true)` 提取的管道对端身份。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImpersonatedPipeClient {
    /// 对端用户 SID 原始字节。
    pub sid: Vec<u8>,
    /// 对端进程所在 Windows 会话号。
    pub session_id: u32,
    /// 对端是否为 `NT AUTHORITY\SYSTEM`。
    pub is_system: bool,
    /// 对端是否为非受限、已提权的 `BUILTIN\Administrators`。
    pub is_admin: bool,
    /// 对端完整性等级是否 `>= Medium`。
    pub at_least_medium: bool,
}

/// 跨权限安全提取命名管道客户端身份（适用于普通用户态服务端安全识别 `SYSTEM` / 提权管理员 / 同用户对端）。
///
/// **Win32 前置条件**：调用方必须**先至少完成一次 `ReadFile` 读入客户端数据后再调用本函数**，
/// 否则 `ImpersonateNamedPipeClient` 会返回 `ERROR_CANNOT_IMPERSONATE (1368)`。
/// 内部使用 RAII `RevertGuard` 保证无论成功与否立即调用 `RevertToSelf()`，不会残留线程模拟态。
pub fn impersonate_pipe_client_identity(pipe: HANDLE) -> Option<ImpersonatedPipeClient> {
    if pipe.is_invalid() || pipe == INVALID_HANDLE_VALUE {
        return None;
    }
    unsafe { ImpersonateNamedPipeClient(pipe) }.ok()?;
    let _revert = RevertGuard(true);

    let mut token_raw = HANDLE::default();
    unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token_raw) }.ok()?;
    let token = OwnedHandle(token_raw);

    let sid = token_sid_bytes(token.0)?;
    let is_system = token_is_local_system(token.0);
    let is_admin = token_is_builtin_admin(token.0);
    let at_least_medium = caller_integrity_at_least_medium(token.0);
    let mut session_id = 0u32;
    let mut returned = 0u32;
    let session_ok = unsafe {
        GetTokenInformation(
            token.0,
            TokenSessionId,
            Some((&mut session_id as *mut u32).cast::<c_void>()),
            std::mem::size_of::<u32>() as u32,
            &mut returned,
        )
    }
    .is_ok();
    if !session_ok {
        return None;
    }

    Some(ImpersonatedPipeClient {
        sid,
        session_id,
        is_system,
        is_admin,
        at_least_medium,
    })
}

/// 客户端侧校验已连接的命名管道服务端进程是否为同目录白名单可执行文件（单句柄防 TOCTOU）。
///
/// 供 `LocalSystem` 进程（`rc-daemon`）配合 `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION`
/// 连接用户态管道前校验对端身份，防止恶意进程抢注管道实施冒充或 tarpit。
pub fn verify_pipe_server_same_dir(pipe: HANDLE, allowed_names: &[&str]) -> bool {
    if pipe.is_invalid() || pipe == INVALID_HANDLE_VALUE {
        return false;
    }
    let mut server_pid = 0u32;
    if unsafe { GetNamedPipeServerProcessId(pipe, &mut server_pid) }.is_err() || server_pid == 0 {
        return false;
    }
    let Ok(proc_raw) =
        (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, server_pid) })
    else {
        return false;
    };
    if proc_raw.is_invalid() {
        return false;
    }
    let proc_handle = OwnedHandle(proc_raw);
    verify_client_process_same_dir(proc_handle.0, allowed_names)
}
