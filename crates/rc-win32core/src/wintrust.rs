//! Authenticode 数字签名离线复核、防 TOCTOU 句柄级安全拷贝与可中断子进程执行（FFI 边界模块）。
//!
//! 安全性与并发不变量：
//! - [`verify_authenticode_signature`] 显式采用 `WTD_REVOCATION_CHECK_NONE | WTD_CACHE_ONLY_URL_RETRIEVAL`
//!   （不走在线 CRL/OCSP 网络请求，避免 Session 0 / 无网 / 企业代理环境下阻塞 15–45s；字节完整性由调用方
//!   强绑定 SHA-256 保障），且**不设置** `WTD_LIFETIME_SIGNING_FLAG`，确保带 DigiCert 时间戳的官方签名长期有效；
//!   `WTD_STATEACTION_CLOSE` 由 RAII Drop 守卫配对释放，绝不泄漏内核/加密状态；
//! - [`safe_copy_regular_file_capped`] 通过 `CreateFileW(FILE_FLAG_OPEN_REPARSE_POINT)` 锁定单一内核句柄后，
//!   在句柄本身校验 `FILE_TYPE_DISK`、非重解析点、非目录与体积上限再流式复制，彻底封死 `LocalSystem` 拷贝用户态路径的 TOCTOU；
//! - [`run_exe_wait_interruptible`] 全程使用 `CreateProcessW(lpApplicationName)`（零 `cmd.exe`、零控制台窗口）、
//!   绑定 [`ChildJobGuard`] 并用 `WaitForMultipleObjects([child, stop_event])` 同步等待，确保 SCM 停服可在 `< 1s` 内终止子进程树。

#![allow(unsafe_code)]

use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Write};
use std::os::windows::io::FromRawHandle;
use std::path::Path;
use std::time::Duration;

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_SUCCESS, GENERIC_READ, HANDLE, HWND, INVALID_HANDLE_VALUE,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Security::WinTrust::{
    WinVerifyTrust, WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0,
    WINTRUST_DATA_PROVIDER_FLAGS, WINTRUST_FILE_INFO, WTD_CACHE_ONLY_URL_RETRIEVAL,
    WTD_CHOICE_FILE, WTD_REVOCATION_CHECK_NONE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE,
    WTD_STATEACTION_VERIFY, WTD_UI_NONE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetFileInformationByHandle, GetFileType, BY_HANDLE_FILE_INFORMATION,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_SEQUENTIAL_SCAN, FILE_SHARE_READ, FILE_TYPE_DISK,
    OPEN_EXISTING,
};
use windows::Win32::System::Threading::{
    CreateProcessW, GetExitCodeProcess, TerminateProcess, WaitForMultipleObjects,
    WaitForSingleObject, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, PROCESS_INFORMATION,
    STARTUPINFOW,
};

use crate::job::ChildJobGuard;
use crate::session_probe::verify_no_reparse_points;

fn encode_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                let _ = CloseHandle(self.0);
            }
            self.0 = HANDLE::default();
        }
    }
}

/// 校验 PE 文件的有效 Windows Authenticode 数字签名（纯本地证书链 + 时间戳校验，零网络阻塞）。
///
/// 安全约束：
/// - 使用 `WTD_REVOCATION_CHECK_NONE | WTD_CACHE_ONLY_URL_RETRIEVAL` 杜绝 Session 0 CRL 网络挂起；
/// - 绝不开启 `WTD_LIFETIME_SIGNING_FLAG`，保证带权威时间戳的官方安装包长期通过校验；
/// - 通过 RAII 守卫在任何退出路径均配对调用 `WTD_STATEACTION_CLOSE`。
pub fn verify_authenticode_signature(path: &Path) -> Result<(), String> {
    let raw = path.to_string_lossy();
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return Err("待验签文件路径包含非法控制字符".to_string());
    }
    let wide = encode_wide(&raw);
    let mut file_info = WINTRUST_FILE_INFO {
        cbStruct: std::mem::size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(wide.as_ptr()),
        hFile: HANDLE::default(),
        pgKnownSubject: std::ptr::null_mut(),
    };
    let mut action_guid = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    let mut data = WINTRUST_DATA {
        cbStruct: std::mem::size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 {
            pFile: &mut file_info,
        },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WINTRUST_DATA_PROVIDER_FLAGS(
            WTD_REVOCATION_CHECK_NONE.0 | WTD_CACHE_ONLY_URL_RETRIEVAL.0,
        ),
        ..Default::default()
    };

    struct WinTrustCloseGuard<'a> {
        guid: &'a mut windows::core::GUID,
        data: &'a mut WINTRUST_DATA,
    }
    impl Drop for WinTrustCloseGuard<'_> {
        fn drop(&mut self) {
            self.data.dwStateAction = WTD_STATEACTION_CLOSE;
            // SAFETY: 配对释放 `WTD_STATEACTION_VERIFY` 产生的加密/状态句柄，`data` 与 `file_info` 仍存活。
            unsafe {
                let _ = WinVerifyTrust(
                    HWND(INVALID_HANDLE_VALUE.0),
                    self.guid,
                    std::ptr::from_mut(self.data).cast(),
                );
            }
        }
    }

    // SAFETY: `file_info` 与 `wide` 生命周期严格覆盖整个 `VERIFY` 与 `WinTrustCloseGuard::drop` 中的 `CLOSE`。
    let status = unsafe {
        WinVerifyTrust(
            HWND(INVALID_HANDLE_VALUE.0),
            &mut action_guid,
            std::ptr::from_mut(&mut data).cast(),
        )
    };
    let _close_guard = WinTrustCloseGuard {
        guid: &mut action_guid,
        data: &mut data,
    };

    if status == ERROR_SUCCESS.0 as i32 {
        Ok(())
    } else {
        Err(format!(
            "文件 Authenticode 数字签名校验失败（WinVerifyTrust=0x{:08X}）",
            status as u32
        ))
    }
}

/// 句柄级防 TOCTOU 安全拷贝常规文件（用于 `LocalSystem` 从用户目录隔离复制安装包到受保护目录）。
///
/// 执行顺序：
/// 1. 逐级校验 `src` 全部祖先不含重解析点；
/// 2. 以 `FILE_FLAG_OPEN_REPARSE_POINT` + 仅 `FILE_SHARE_READ` 打开源句柄；
/// 3. 直接在已打开句柄上校验 `FILE_TYPE_DISK`、非 `REPARSE_POINT`、非目录、字节大小 `1..=max_bytes`；
/// 4. 流式拷贝到 `dst`（覆盖写入），严格截断上限 `max_bytes`；任何失败均清理 `dst`。
pub fn safe_copy_regular_file_capped(
    src: &Path,
    dst: &Path,
    max_bytes: u64,
) -> Result<u64, String> {
    if max_bytes == 0 {
        return Err("拷贝体积上限必须大于 0".to_string());
    }
    verify_no_reparse_points(src)?;
    let src_str = src.to_string_lossy();
    if src_str.is_empty() || src_str.chars().any(char::is_control) {
        return Err("源文件路径包含非法控制字符".to_string());
    }
    let src_wide = encode_wide(&src_str);
    // SAFETY: `src_wide` 为 NUL 结尾 UTF-16 路径；以 `FILE_FLAG_OPEN_REPARSE_POINT` 打开防止最后一级被替换成符号链接。
    let raw_handle = unsafe {
        CreateFileW(
            PCWSTR(src_wide.as_ptr()),
            GENERIC_READ.0,
            FILE_SHARE_READ,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_SEQUENTIAL_SCAN,
            None,
        )
    }
    .map_err(|e| format!("打开源文件失败（{}）：{e}", src.display()))?;
    if raw_handle.is_invalid() || raw_handle == INVALID_HANDLE_VALUE {
        return Err(format!("打开源文件返回无效句柄：{}", src.display()));
    }

    // 交给 File 独占管理关闭，确保后续任何早退都不会泄漏内核句柄。
    // SAFETY: `raw_handle` 是上方 `CreateFileW` 新创建的独占有效文件句柄。
    let src_file = unsafe { File::from_raw_handle(raw_handle.0) };

    let file_type = unsafe { GetFileType(raw_handle) };
    if file_type != FILE_TYPE_DISK {
        return Err(format!("源文件不是常规磁盘文件（type={}）", file_type.0));
    }

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(raw_handle, &mut info) }
        .map_err(|e| format!("读取源文件句柄属性失败：{e}"))?;
    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return Err("源文件为符号链接或重解析点，已拒绝拷贝".to_string());
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
        return Err("源路径为目录而非文件，已拒绝拷贝".to_string());
    }
    let declared_size = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
    if declared_size == 0 || declared_size > max_bytes {
        return Err(format!(
            "源文件体积异常（{declared_size} 字节，允许 1..={max_bytes}）"
        ));
    }

    if let Some(parent) = dst.parent() {
        verify_no_reparse_points(parent)?;
    }
    let _ = fs::remove_file(dst);
    let dst_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)
        .map_err(|e| format!("创建隔离目标文件失败（{}）：{e}", dst.display()))?;

    let copy_res = (|| -> Result<u64, String> {
        let mut reader = BufReader::with_capacity(64 * 1024, src_file);
        let mut writer = BufWriter::with_capacity(64 * 1024, dst_file);
        let mut buf = [0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| format!("读取源文件失败：{e}"))?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n as u64);
            if total > max_bytes {
                return Err(format!("源文件流式拷贝超过安全上限（{max_bytes} 字节）"));
            }
            writer
                .write_all(&buf[..n])
                .map_err(|e| format!("写入隔离文件失败：{e}"))?;
        }
        writer
            .flush()
            .map_err(|e| format!("刷盘隔离文件失败：{e}"))?;
        if total == 0 {
            return Err("源文件为空，已拒绝拷贝".to_string());
        }
        Ok(total)
    })();

    if copy_res.is_err() {
        let _ = fs::remove_file(dst);
    }
    copy_res
}

/// 可被 `stop_event` 在毫秒级打断的等待；返回 `true` 表示 `stop_event` 已触发，`false` 表示正常等满 `duration`。
pub fn wait_interruptible(duration: Duration, stop_event: Option<HANDLE>) -> bool {
    let ms = duration.as_millis().min(u128::from(u32::MAX - 1)) as u32;
    if let Some(ev) = stop_event.filter(|h| !h.is_invalid() && *h != INVALID_HANDLE_VALUE) {
        // SAFETY: `ev` 是调用方传入的有效 Win32 事件句柄。
        let res = unsafe { WaitForSingleObject(ev, ms) };
        res == WAIT_OBJECT_0
    } else {
        std::thread::sleep(duration);
        false
    }
}

/// 通过 `CreateProcessW`（零 `cmd.exe`、无控制台窗口）拉起可执行文件并绑定 Job Object，
/// 在 `timeout` 与可选 `stop_event` 双约束下同步等待退出，返回进程退出码。
pub fn run_exe_wait_interruptible(
    exe_path: &Path,
    args: &str,
    timeout: Duration,
    stop_event: Option<HANDLE>,
) -> Result<u32, String> {
    if timeout.is_zero() {
        return Err("子进程执行超时预算已耗尽".to_string());
    }
    let exe_str = exe_path.to_string_lossy();
    if exe_str.is_empty()
        || exe_str.chars().any(char::is_control)
        || args.chars().any(char::is_control)
    {
        return Err("子进程路径或参数包含非法控制字符".to_string());
    }
    let valid_stop = stop_event.filter(|h| !h.is_invalid() && *h != INVALID_HANDLE_VALUE);
    if let Some(stop_h) = valid_stop {
        // 拉起子进程前先核对停服事件，避免 SCM 已发停服信号时仍新起安装/卸载进程
        if unsafe { WaitForSingleObject(stop_h, 0) } == WAIT_OBJECT_0 {
            return Err("操作因后台服务停止已中断".to_string());
        }
    }

    let app_wide = encode_wide(&exe_str);
    let mut cmd_wide = if args.trim().is_empty() {
        encode_wide(&format!("\"{exe_str}\""))
    } else {
        encode_wide(&format!("\"{exe_str}\" {args}"))
    };
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();

    // SAFETY: `app_wide` 与 `cmd_wide` 均为 NUL 结尾 UTF-16，`lpApplicationName` 显式钉死目标可执行文件。
    unsafe {
        CreateProcessW(
            PCWSTR(app_wide.as_ptr()),
            PWSTR(cmd_wide.as_mut_ptr()),
            None,
            None,
            false,
            CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW,
            None,
            None,
            &startup,
            &mut pi,
        )
    }
    .map_err(|e| format!("启动进程 {} 失败：{e}", exe_path.display()))?;

    let _thread_guard = OwnedHandle(pi.hThread);
    let proc_guard = OwnedHandle(pi.hProcess);
    let job_guard = ChildJobGuard::attach_raw(proc_guard.0);

    let timeout_ms = timeout.as_millis().min(u128::from(u32::MAX - 1)) as u32;

    let wait_res = if let Some(stop_h) = valid_stop {
        let handles = [proc_guard.0, stop_h];
        // SAFETY: `handles` 包含两个有效内核句柄，长度固定为 2。
        unsafe { WaitForMultipleObjects(&handles, false, timeout_ms) }
    } else {
        // SAFETY: `proc_guard.0` 为有效进程句柄。
        unsafe { WaitForSingleObject(proc_guard.0, timeout_ms) }
    };

    if wait_res == WAIT_OBJECT_0 {
        let mut exit_code = 0u32;
        unsafe { GetExitCodeProcess(proc_guard.0, &mut exit_code) }
            .map_err(|e| format!("读取进程退出码失败：{e}"))?;
        return Ok(exit_code);
    }

    // 超时或停服事件触发：立即终止整棵子进程树并短暂等待内核回收。
    if let Some(ref job) = job_guard {
        job.terminate(1);
    }
    unsafe {
        let _ = TerminateProcess(proc_guard.0, 1);
        let _ = WaitForSingleObject(proc_guard.0, 500);
    }

    if valid_stop.is_some() && wait_res.0 == WAIT_OBJECT_0.0 + 1 {
        Err("操作因后台服务停止已中断".to_string())
    } else if wait_res == WAIT_TIMEOUT {
        Err(format!(
            "执行 {} 超时（超过 {} 秒，已自动终止）",
            exe_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("子进程"),
            timeout.as_secs()
        ))
    } else {
        let last = unsafe { GetLastError() };
        Err(format!(
            "等待子进程退出失败（wait=0x{:08X}, win32={}）",
            wait_res.0, last.0
        ))
    }
}
