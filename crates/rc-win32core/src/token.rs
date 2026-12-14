//! Win32 令牌权限、完整性等级、单句柄可执行路径钉扎与前台/坐标提权窗口探测（FFI 边界模块）。
//!
//! 安全性与并发不变量：
//! - [`verify_client_process_same_dir`] 强制接收已打开的**同一个 `client_proc` 进程句柄**，
//!   避免调用方多次 `OpenProcess(pid)` 引入 PID 复用 TOCTOU；内部使用 `PROCESS_NAME_NATIVE`
//!   + `\\?\GLOBALROOT` + `FILE_FLAG_BACKUP_SEMANTICS` 校验父目录 `(VolumeSerial, FileIndex)` 一致；
//! - [`ElevatedWindowChecker`] 以固定有界 LRU 缓存（64 项）按 `(pid, creation_time)` 缓存令牌完整性
//!   查询结果，防止 PID 复用误判并免去重复 `OpenProcessToken` / `GetTokenInformation` 开销；
//! - 全部内核句柄均由私有 `OwnedHandle` RAII 释放，零泄漏。

#![allow(unsafe_code)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::OnceLock;

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, BOOL, ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS,
    FILETIME, HANDLE, HWND, LUID, POINT,
};
use windows::Win32::Security::{
    AdjustTokenPrivileges, CheckTokenMembership, CreateWellKnownSid, EqualSid, GetLengthSid,
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, LookupPrivilegeValueW,
    TokenElevation, TokenGroups, TokenIntegrityLevel, TokenRestrictedSids, TokenUser,
    WinBuiltinAdministratorsSid, WinLocalSystemSid, LUID_AND_ATTRIBUTES, PSID,
    SE_ASSIGNPRIMARYTOKEN_NAME, SE_INCREASE_QUOTA_NAME, SE_PRIVILEGE_ENABLED, SE_TCB_NAME,
    SID_AND_ATTRIBUTES, TOKEN_ADJUST_PRIVILEGES, TOKEN_ELEVATION, TOKEN_GROUPS,
    TOKEN_MANDATORY_LABEL, TOKEN_PRIVILEGES, TOKEN_QUERY, TOKEN_USER, WELL_KNOWN_SID_TYPE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetProcessTimes, OpenProcess, OpenProcessToken,
    QueryFullProcessImageNameW, PROCESS_NAME_NATIVE, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetForegroundWindow, GetWindowThreadProcessId, WindowFromPoint, GA_ROOT,
};

/// `SECURITY_MANDATORY_MEDIUM_RID`（`0x2000`）：普通非沙盒交互进程基线完整性等级。
pub const MANDATORY_MEDIUM_RID: u32 = 0x2000;

/// 无有效活动控制台会话的 Win32 哨兵值。
const NO_ACTIVE_CONSOLE_SESSION: u32 = 0xFFFF_FFFF;

/// `ElevatedWindowChecker` 的有界缓存容量（避免长运行进程无界增长）。
const ELEVATED_CACHE_CAPACITY: usize = 64;

/// `SE_GROUP_ENABLED`（组 SID 在访问检查中已启用）。
const SE_GROUP_ENABLED_MASK: u32 = 0x0000_0004;

/// `SE_GROUP_USE_FOR_DENY_ONLY`（仅用于拒绝检查的禁用组 SID，如未提权 UAC 拆分令牌中的 Administrators）。
const SE_GROUP_USE_FOR_DENY_ONLY_MASK: u32 = 0x0000_0010;

/// `GetTokenInformation(TokenGroups)` 允许的最大缓冲区上限（4 MiB，防异常返回值 OOM）。
const MAX_TOKEN_GROUPS_BYTES: usize = 4 * 1024 * 1024;

/// 私有内核句柄 RAII 守卫。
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

/// 当前活跃控制台会话 ID（无控制台会话时返回 `None`）。
pub fn active_console_session_id() -> Option<u32> {
    let sid = unsafe { WTSGetActiveConsoleSessionId() };
    (sid != NO_ACTIVE_CONSOLE_SESSION).then_some(sid)
}

/// 判断给定访问令牌是否属于指定 Well-Known SID（如 `WinLocalSystemSid` / `WinBuiltinAdministratorsSid`）。
fn token_has_well_known_sid(token: Option<HANDLE>, sid_type: WELL_KNOWN_SID_TYPE) -> bool {
    // SID 结构含 u32 SubAuthority，使用 [u32; 17]（68 字节，4 字节对齐，满足 SECURITY_MAX_SID_SIZE）。
    let mut sid_buf = [0u32; 17];
    let mut sid_len = std::mem::size_of_val(&sid_buf) as u32;
    let psid = PSID(sid_buf.as_mut_ptr().cast::<c_void>());
    if unsafe { CreateWellKnownSid(sid_type, None, psid, &mut sid_len) }.is_err() {
        return false;
    }
    let mut is_member = BOOL(0);
    unsafe { CheckTokenMembership(token.as_ref(), psid, &mut is_member) }.is_ok()
        && is_member.as_bool()
}

/// 判断当前进程是否以 `NT AUTHORITY\SYSTEM`（LocalSystem）运行（进程生命周期内缓存一次）。
pub fn is_running_as_local_system() -> bool {
    static IS_SYSTEM: OnceLock<bool> = OnceLock::new();
    *IS_SYSTEM.get_or_init(|| token_has_well_known_sid(None, WinLocalSystemSid))
}

/// 判断当前进程是否已具备提权管理员（或 `LocalSystem`）权限。
pub fn is_current_process_elevated() -> bool {
    if is_running_as_local_system() {
        return true;
    }
    let mut token_raw = HANDLE::default();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token_raw) }.is_err() {
        return false;
    }
    let token = OwnedHandle(token_raw);
    token_is_builtin_admin(token.0)
}

/// 判断指定进程访问令牌是否属于 `NT AUTHORITY\SYSTEM`。
pub fn token_is_local_system(token: HANDLE) -> bool {
    if token.is_invalid() {
        return false;
    }
    // CheckTokenMembership 接受模拟令牌；对主令牌改比对 TokenUser SID 避免 ERROR_NO_IMPERSONATION_TOKEN
    let Some(user_sid) = token_sid_bytes(token) else {
        return false;
    };
    well_known_sid_bytes(WinLocalSystemSid).is_some_and(|sys| sys == user_sid)
}

/// 生成 Well-Known SID 的原始字节序列（用于主令牌 SID 精确比对）。
fn well_known_sid_bytes(sid_type: WELL_KNOWN_SID_TYPE) -> Option<Vec<u8>> {
    let mut sid_buf = [0u32; 17];
    let mut sid_len = std::mem::size_of_val(&sid_buf) as u32;
    let psid = PSID(sid_buf.as_mut_ptr().cast::<c_void>());
    unsafe { CreateWellKnownSid(sid_type, None, psid, &mut sid_len) }.ok()?;
    let len = sid_len as usize;
    if len == 0 || len > std::mem::size_of_val(&sid_buf) {
        return None;
    }
    Some(unsafe { std::slice::from_raw_parts(sid_buf.as_ptr().cast::<u8>(), len) }.to_vec())
}

/// 查询给定访问令牌是否处于 UAC 提权态、非受限令牌且同时拥有启用的 `BUILTIN\Administrators` 组成员。
///
/// 仅需 `TOKEN_QUERY` 权限（不调用 `DuplicateToken`），兼容仅含 `TOKEN_QUERY` 的主令牌句柄。
pub fn token_is_builtin_admin(token: HANDLE) -> bool {
    if token.is_invalid() {
        return false;
    }
    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0u32;
    let elevated = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast::<c_void>()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    }
    .is_ok()
        && elevation.TokenIsElevated != 0;
    if !elevated {
        return false;
    }

    // 拒绝受限令牌（Restricted Token）：通过 TokenRestrictedSids 查询（空列表固定小于 128 字节；失败一律 fail-closed）。
    let mut restricted_buf = [0u64; 16];
    let mut restricted_len = 0u32;
    let restricted_ok = unsafe {
        GetTokenInformation(
            token,
            TokenRestrictedSids,
            Some(restricted_buf.as_mut_ptr().cast::<c_void>()),
            std::mem::size_of_val(&restricted_buf) as u32,
            &mut restricted_len,
        )
    }
    .is_ok();
    if !restricted_ok || (restricted_len as usize) < std::mem::size_of::<u32>() {
        return false;
    }
    let restricted_count = unsafe { restricted_buf.as_ptr().cast::<u32>().read() };
    if restricted_count != 0 {
        return false;
    }

    let mut admin_sid_buf = [0u32; 17];
    let mut admin_sid_len = std::mem::size_of_val(&admin_sid_buf) as u32;
    let admin_psid = PSID(admin_sid_buf.as_mut_ptr().cast::<c_void>());
    if unsafe {
        CreateWellKnownSid(
            WinBuiltinAdministratorsSid,
            None,
            admin_psid,
            &mut admin_sid_len,
        )
    }
    .is_err()
    {
        return false;
    }

    // 两段查询 TokenGroups（仅需 TOKEN_QUERY）
    let mut needed = 0u32;
    let probe = unsafe { GetTokenInformation(token, TokenGroups, None, 0, &mut needed) };
    match probe {
        Err(err) if err.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => {}
        _ => return false,
    }
    let needed_usize = needed as usize;
    if needed_usize < std::mem::size_of::<u32>() || needed_usize > MAX_TOKEN_GROUPS_BYTES {
        return false;
    }
    let mut groups_buf = vec![0u64; needed_usize.div_ceil(std::mem::size_of::<u64>())];
    let buf_bytes = (groups_buf.len() * std::mem::size_of::<u64>()) as u32;
    let mut actual_len = 0u32;
    if unsafe {
        GetTokenInformation(
            token,
            TokenGroups,
            Some(groups_buf.as_mut_ptr().cast::<c_void>()),
            buf_bytes,
            &mut actual_len,
        )
    }
    .is_err()
    {
        return false;
    }
    let actual_usize = actual_len as usize;
    let groups_offset = std::mem::offset_of!(TOKEN_GROUPS, Groups);
    if actual_usize < std::mem::size_of::<u32>() {
        return false;
    }
    // 直接从 groups_buf 原始基址读取 GroupCount 并偏移到 Groups，避免经 &TOKEN_GROUPS 的 [T; 1] 窄化指针溯源（FAM UB）。
    let base = groups_buf.as_ptr().cast::<u8>();
    let count = unsafe { base.cast::<u32>().read() } as usize;
    if count == 0 {
        return false;
    }
    let Some(required_bytes) = count
        .checked_mul(std::mem::size_of::<SID_AND_ATTRIBUTES>())
        .and_then(|n| n.checked_add(groups_offset))
    else {
        return false;
    };
    if required_bytes > actual_usize
        || required_bytes > groups_buf.len() * std::mem::size_of::<u64>()
    {
        return false;
    }
    // SAFETY: groups_buf 为 8 字节对齐的 Vec<u64>，groups_offset 满足 SID_AND_ATTRIBUTES 对齐，
    // 且已验证 groups_offset + count * size_of::<SID_AND_ATTRIBUTES>() <= actual_usize <= groups_buf 总字节数。
    let entries_ptr = unsafe { base.add(groups_offset).cast::<SID_AND_ATTRIBUTES>() };
    let entries = unsafe { std::slice::from_raw_parts(entries_ptr, count) };
    entries.iter().any(|group| {
        !group.Sid.0.is_null()
            && (group.Attributes & SE_GROUP_ENABLED_MASK) != 0
            && (group.Attributes & SE_GROUP_USE_FOR_DENY_ONLY_MASK) == 0
            && unsafe { EqualSid(group.Sid, admin_psid) }.is_ok()
    })
}

/// 读取访问令牌的完整性等级 RID（如 Low `0x1000` / Medium `0x2000` / High `0x3000` / System `0x4000`）。
pub fn caller_integrity_rid(token: HANDLE) -> Option<u32> {
    if token.is_invalid() {
        return None;
    }
    // TOKEN_MANDATORY_LABEL 含指针，按 u64 对齐分配
    let mut buf = [0u64; 16];
    let mut returned = 0u32;
    unsafe {
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            (buf.len() * std::mem::size_of::<u64>()) as u32,
            &mut returned,
        )
    }
    .ok()?;
    let label = unsafe { &*(buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()) };
    let sid = label.Label.Sid;
    if sid.0.is_null() {
        return None;
    }
    let count_ptr = unsafe { GetSidSubAuthorityCount(sid) };
    if count_ptr.is_null() {
        return None;
    }
    let count = unsafe { *count_ptr };
    if count == 0 {
        return None;
    }
    let rid_ptr = unsafe { GetSidSubAuthority(sid, u32::from(count - 1)) };
    if rid_ptr.is_null() {
        return None;
    }
    Some(unsafe { *rid_ptr })
}

/// 校验访问令牌完整性等级 `>= SECURITY_MANDATORY_MEDIUM_RID`（拒绝 Low Integrity / AppContainer 沙盒）。
pub fn caller_integrity_at_least_medium(token: HANDLE) -> bool {
    caller_integrity_rid(token).is_some_and(|rid| rid >= MANDATORY_MEDIUM_RID)
}

/// 读取访问令牌的用户 SID 原始字节。
pub fn token_sid_bytes(token: HANDLE) -> Option<Vec<u8>> {
    if token.is_invalid() {
        return None;
    }
    let mut buf = [0u64; 16];
    let mut returned = 0u32;
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            (buf.len() * std::mem::size_of::<u64>()) as u32,
            &mut returned,
        )
    }
    .ok()?;
    let user = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
    let sid = user.User.Sid;
    if sid.0.is_null() {
        return None;
    }
    let len = unsafe { GetLengthSid(sid) } as usize;
    if len == 0 {
        return None;
    }
    Some(unsafe { std::slice::from_raw_parts(sid.0.cast::<u8>(), len) }.to_vec())
}

/// 当前进程的完整性等级 RID（进程生命周期内缓存一次）。
pub fn current_process_integrity_rid() -> u32 {
    static OWN_RID: OnceLock<u32> = OnceLock::new();
    *OWN_RID.get_or_init(|| {
        let mut token = HANDLE::default();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_err() {
            return MANDATORY_MEDIUM_RID;
        }
        let _guard = OwnedHandle(token);
        caller_integrity_rid(token).unwrap_or(MANDATORY_MEDIUM_RID)
    })
}

/// 为当前服务进程显式启用拉起跨会话令牌所需特权（`SeTcb` / `SeAssignPrimaryToken` / `SeIncreaseQuota`）。
///
/// 尽最大努力逐项启用；普通用户进程调用时静默返回已启用项数（不会 panic）。
pub fn enable_service_privileges() -> usize {
    let mut token = HANDLE::default();
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
    }
    .is_err()
    {
        return 0;
    }
    let _guard = OwnedHandle(token);
    let mut enabled = 0usize;
    for priv_name in [
        SE_TCB_NAME,
        SE_ASSIGNPRIMARYTOKEN_NAME,
        SE_INCREASE_QUOTA_NAME,
    ] {
        let mut luid = LUID::default();
        if unsafe { LookupPrivilegeValueW(None, priv_name, &mut luid) }.is_err() {
            continue;
        }
        let tp = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        // AdjustTokenPrivileges 返回 Ok 仍可能附带 ERROR_NOT_ALL_ASSIGNED，须核对 GetLastError == ERROR_SUCCESS。
        if unsafe { AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None) }.is_ok()
            && unsafe { GetLastError() } == ERROR_SUCCESS
        {
            enabled += 1;
        }
    }
    enabled
}

/// 查询进程的规范 NT 设备路径（`PROCESS_NAME_NATIVE`，形如 `\Device\HarddiskVolume3\...\foo.exe`）。
///
/// 允许传入 `GetCurrentProcess()` 伪句柄（`-1`），但拒绝空句柄（`0`）。
pub fn query_process_native_image_path(process: HANDLE) -> Option<String> {
    if process.0.is_null() {
        return None;
    }
    let mut buf = vec![0u16; 512];
    loop {
        let mut len = buf.len() as u32;
        match unsafe {
            QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_NATIVE,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
        } {
            Ok(()) => {
                let s = String::from_utf16_lossy(&buf[..len as usize]);
                return (!s.is_empty()).then_some(s);
            }
            Err(err)
                if err.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() && buf.len() < 4096 =>
            {
                buf.resize(buf.len() * 2, 0);
            }
            Err(_) => return None,
        }
    }
}

/// 拆分 NT 规范路径为 `(parent_dir, file_name)`（按最后一个 `\` 切分）。
pub(crate) fn split_native_path(native_path: &str) -> Option<(&str, &str)> {
    let idx = native_path.rfind('\\')?;
    let parent = &native_path[..idx];
    let file = &native_path[idx + 1..];
    if parent.is_empty() || file.is_empty() {
        return None;
    }
    Some((parent, file))
}

/// 将 `\Device\...` 目录路径拼装为带末尾 `\` 的 `\\?\GLOBALROOT\Device\...\`（兼容卷根路径）。
pub(crate) fn native_dir_to_globalroot_wide(native_dir: &str) -> Option<Vec<u16>> {
    if !native_dir.starts_with('\\') {
        return None;
    }
    let full = if native_dir.ends_with('\\') {
        format!(r"\\?\GLOBALROOT{native_dir}")
    } else {
        format!(r"\\?\GLOBALROOT{native_dir}\")
    };
    Some(full.encode_utf16().chain(std::iter::once(0)).collect())
}

/// 打开目录句柄并读取其卷序列号与文件索引三元组（用于防符号链接/Junction/8.3 短名实体比对）。
fn query_dir_identity_native(native_dir: &str) -> Option<(u32, u32, u32)> {
    let wide = native_dir_to_globalroot_wide(native_dir)?;
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    }
    .ok()?;
    let _guard = OwnedHandle(handle);
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(handle, &mut info) }.ok()?;
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) == 0 {
        return None;
    }
    Some((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

/// 单句柄同源白名单可执行文件校验（消除 PID 复用 TOCTOU）：
///
/// 1. 显式拒绝空句柄及 `-1`（`INVALID_HANDLE_VALUE` / `GetCurrentProcess()` 伪句柄），要求调用方
///    传入经 `OpenProcess` 打开的真实客户端进程句柄；
/// 2. 对当前进程与 `client_proc` 均使用 `PROCESS_NAME_NATIVE` 获取规范 NT 设备路径；
/// 3. 校验 `client_proc` 可执行文件名大小写不敏感命中 `allowed_names`；
/// 4. 通过 `\\?\GLOBALROOT\...\` + `FILE_FLAG_BACKUP_SEMANTICS` 校验双方父目录均为真实目录且
///    `(dwVolumeSerialNumber, nFileIndexHigh, nFileIndexLow)` 一致（兼容非 ASCII 目录名与卷根路径）。
pub fn verify_client_process_same_dir(client_proc: HANDLE, allowed_names: &[&str]) -> bool {
    if client_proc.is_invalid() {
        return false;
    }
    let Some(self_path) = query_process_native_image_path(unsafe { GetCurrentProcess() }) else {
        return false;
    };
    let Some(client_path) = query_process_native_image_path(client_proc) else {
        return false;
    };
    let Some((self_parent, _)) = split_native_path(&self_path) else {
        return false;
    };
    let Some((client_parent, client_file)) = split_native_path(&client_path) else {
        return false;
    };
    if !allowed_names
        .iter()
        .any(|allowed| client_file.eq_ignore_ascii_case(allowed))
    {
        return false;
    }
    let Some(self_id) = query_dir_identity_native(self_parent) else {
        return false;
    };
    if self_parent == client_parent {
        return true;
    }
    let Some(client_id) = query_dir_identity_native(client_parent) else {
        return false;
    };
    self_id == client_id
}

/// 将 Win32 `FILETIME` 打包为单调 `u64`（供 PID 复用校验）。
fn filetime_to_u64(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

#[derive(Debug, Clone, Copy)]
struct PidElevationEntry {
    pid: u32,
    creation_time: u64,
    is_elevated: bool,
}

/// 有界 LRU 缓存（64 项）的提权窗口探测器，用于热路径精准穿透 UIPI（含非前台提权窗口首击）。
pub struct ElevatedWindowChecker {
    own_pid: u32,
    own_rid: u32,
    cache: VecDeque<PidElevationEntry>,
}

impl Default for ElevatedWindowChecker {
    fn default() -> Self {
        Self::new()
    }
}

impl ElevatedWindowChecker {
    /// 创建提权窗口探测器（记录当前进程 PID 与基线完整性等级）。
    pub fn new() -> Self {
        Self {
            own_pid: unsafe { GetCurrentProcessId() },
            own_rid: current_process_integrity_rid(),
            cache: VecDeque::with_capacity(ELEVATED_CACHE_CAPACITY),
        }
    }

    fn window_pid(hwnd: HWND) -> u32 {
        if hwnd.0.is_null() {
            return 0;
        }
        let mut pid = 0u32;
        unsafe {
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        pid
    }

    /// 判断给定 `HWND` 所属进程是否高于当前进程完整性等级（或为拒绝打开的 PPL/SYSTEM 进程）。
    pub fn is_window_elevated(&mut self, hwnd: HWND) -> bool {
        let pid = Self::window_pid(hwnd);
        self.is_pid_elevated(pid)
    }

    /// 判断当前前台焦点窗口是否属于提权进程。
    pub fn foreground_is_elevated(&mut self) -> bool {
        let fg = unsafe { GetForegroundWindow() };
        self.is_window_elevated(fg)
    }

    /// 同时检测物理屏幕坐标 `(phys_x, phys_y)` 下方顶层根窗口与当前前台焦点窗口是否提权。
    ///
    /// 用于鼠标按下与滚轮事件：解决“任务管理器/Admin PowerShell 可见但非前台时，首次点击被 UIPI 静默吞掉”的黑洞。
    pub fn point_or_foreground_is_elevated(&mut self, phys_x: i32, phys_y: i32) -> bool {
        let under_cursor = unsafe {
            WindowFromPoint(POINT {
                x: phys_x,
                y: phys_y,
            })
        };
        let under_pid = if !under_cursor.0.is_null() {
            let root = unsafe { GetAncestor(under_cursor, GA_ROOT) };
            let target = if root.0.is_null() { under_cursor } else { root };
            Self::window_pid(target)
        } else {
            0
        };
        if under_pid != 0 && self.is_pid_elevated(under_pid) {
            return true;
        }
        let fg_pid = Self::window_pid(unsafe { GetForegroundWindow() });
        if fg_pid != 0 && fg_pid != under_pid {
            return self.is_pid_elevated(fg_pid);
        }
        false
    }

    fn is_pid_elevated(&mut self, pid: u32) -> bool {
        if pid == 0 || pid == self.own_pid {
            return false;
        }
        let opened = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) };
        let proc_handle = match opened {
            Ok(handle) if !handle.is_invalid() => OwnedHandle(handle),
            // PPL / SYSTEM 等高保护进程拒绝打开 → 必然高于普通进程完整性，必须走辅助器穿透
            Err(err) if err.code() == ERROR_ACCESS_DENIED.to_hresult() => return true,
            _ => return false,
        };
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let creation_u64 = if unsafe {
            GetProcessTimes(
                proc_handle.0,
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        }
        .is_ok()
        {
            filetime_to_u64(creation)
        } else {
            0
        };
        if creation_u64 != 0 {
            if let Some(pos) = self
                .cache
                .iter()
                .position(|e| e.pid == pid && e.creation_time == creation_u64)
            {
                if let Some(entry) = self.cache.remove(pos) {
                    let result = entry.is_elevated;
                    self.cache.push_back(entry);
                    return result;
                }
            }
        }
        let mut token = HANDLE::default();
        let elevated = match unsafe { OpenProcessToken(proc_handle.0, TOKEN_QUERY, &mut token) } {
            Ok(()) if !token.is_invalid() => {
                let _tok_guard = OwnedHandle(token);
                caller_integrity_rid(token).is_some_and(|rid| rid > self.own_rid)
            }
            Err(err) if err.code() == ERROR_ACCESS_DENIED.to_hresult() => true,
            _ => false,
        };
        if creation_u64 != 0 {
            if let Some(pos) = self.cache.iter().position(|e| e.pid == pid) {
                self.cache.remove(pos);
            }
            if self.cache.len() >= ELEVATED_CACHE_CAPACITY {
                self.cache.pop_front();
            }
            self.cache.push_back(PidElevationEntry {
                pid,
                creation_time: creation_u64,
                is_elevated: elevated,
            });
        }
        elevated
    }
}

#[cfg(test)]
#[path = "token_tests.rs"]
mod tests;
