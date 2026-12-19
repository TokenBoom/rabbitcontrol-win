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
use std::path::{Component, Path, PathBuf, Prefix};
use std::time::Duration;

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, BOOL, ERROR_SUCCESS, GENERIC_READ, HANDLE, HLOCAL, HWND,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW, SDDL_REVISION_1,
    SE_FILE_OBJECT,
};
use windows::Win32::Security::WinTrust::{
    WinVerifyTrust, WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0,
    WINTRUST_DATA_PROVIDER_FLAGS, WINTRUST_FILE_INFO, WTD_CACHE_ONLY_URL_RETRIEVAL,
    WTD_CHOICE_FILE, WTD_REVOCATION_CHECK_NONE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE,
    WTD_STATEACTION_VERIFY, WTD_UI_NONE,
};
use windows::Win32::Security::{
    GetSecurityDescriptorDacl, ACL, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR,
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

/// Windows PE Authenticode 验签细粒度结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthenticodeStatus {
    /// 具备受本机信任根锚定的有效 Authenticode 数字签名。
    Valid,
    /// 文件未携带任何 Authenticode 签名（`TRUST_E_NOSIGNATURE`）。
    Unsigned,
    /// 文件存在损坏、篡改、不可信或已吊销签名，或其他 WinVerifyTrust 错误。
    Invalid {
        /// WinVerifyTrust 返回的 HRESULT 错误码。
        status_code: u32,
        /// 人类可读错误描述。
        message: String,
    },
}

/// `TRUST_E_NOSIGNATURE` (`0x800B0100`)：PE 文件未嵌入任何 Authenticode 签名。
const TRUST_E_NOSIGNATURE_CODE: u32 = 0x800B_0100;

/// 仅允许 `SYSTEM` 与 `BUILTIN\Administrators` 完全控制的保护性 SDDL。
const PROTECTED_SYSTEM_ADMIN_SDDL: &str = "D:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// 将 `WinVerifyTrust` 返回值与其紧随的 `GetLastError()` 组合分类为 [`AuthenticodeStatus`]。
///
/// 关键安全不变量（Microsoft WinVerifyTrust 规范）：
/// `WinVerifyTrust` 返回 `TRUST_E_NOSIGNATURE` 时，既可能是真正无签名，也可能是文件无法打开
/// （`ERROR_FILE_NOT_FOUND` / `ERROR_ACCESS_DENIED` / `CRYPT_E_FILE_ERROR`）或签名表损坏
/// （`CRYPT_E_BAD_MSG` / `CRYPT_E_ASN1_*`）。**仅当 `GetLastError()` 同样精确等于 `TRUST_E_NOSIGNATURE`**
/// 时才归类为 `Unsigned`，其余一律 fail-closed 归类为 `Invalid`。
pub fn classify_wintrust_status(status: i32, last_err: u32) -> AuthenticodeStatus {
    let code = status as u32;
    if status == ERROR_SUCCESS.0 as i32 {
        AuthenticodeStatus::Valid
    } else if code == TRUST_E_NOSIGNATURE_CODE && last_err == TRUST_E_NOSIGNATURE_CODE {
        AuthenticodeStatus::Unsigned
    } else {
        let effective_code = if code == TRUST_E_NOSIGNATURE_CODE && last_err != 0 {
            last_err
        } else {
            code
        };
        AuthenticodeStatus::Invalid {
            status_code: effective_code,
            message: format!(
                "文件 Authenticode 数字签名校验失败（WinVerifyTrust=0x{code:08X}, LastError=0x{last_err:08X}）"
            ),
        }
    }
}

/// 校验路径为本机固定盘符绝对路径（拒绝 UNC `\\host\share`、`\\?\UNC\...`、设备命名空间 `\\.\...` 与 `..` 穿越）。
pub fn validate_local_disk_path(path: &Path) -> Result<(), String> {
    let raw = path.to_string_lossy();
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return Err("路径为空或包含非法控制字符".to_string());
    }
    let mut has_local_disk_prefix = false;
    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::Disk(_) | Prefix::VerbatimDisk(_) => {
                    has_local_disk_prefix = true;
                }
                _ => {
                    return Err(format!(
                        "拒绝非本机磁盘路径（不支持 UNC 或设备命名空间）：{}",
                        path.display()
                    ));
                }
            },
            Component::ParentDir => {
                return Err(format!("路径包含非法父目录穿越段：{}", path.display()));
            }
            _ => {}
        }
    }
    if !has_local_disk_prefix {
        return Err(format!(
            "路径必须为本机盘符绝对路径（如 C:\\...）：{}",
            path.display()
        ));
    }
    Ok(())
}

/// 为已存在的本机目录施加 `SYSTEM + Administrators` 保护性 DACL（消除非管理员写入/篡改）。
fn apply_protected_system_admin_dacl(path: &Path) -> Result<(), String> {
    let sddl_wide = encode_wide(PROTECTED_SYSTEM_ADMIN_SDDL);
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl_wide` 为 NUL 结尾 UTF-16，成功后由下方 `SdGuard` 调用 `LocalFree` 释放。
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_wide.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
    }
    .map_err(|e| format!("解析保护性目录 SDDL 失败：{e}"))?;

    struct SdGuard(PSECURITY_DESCRIPTOR);
    impl Drop for SdGuard {
        fn drop(&mut self) {
            if !self.0 .0.is_null() {
                unsafe {
                    let _ = LocalFree(HLOCAL(self.0 .0));
                }
                self.0 = PSECURITY_DESCRIPTOR::default();
            }
        }
    }
    let _sd_guard = SdGuard(sd);

    let mut dacl_present = BOOL(0);
    let mut dacl_ptr: *mut ACL = std::ptr::null_mut();
    let mut dacl_defaulted = BOOL(0);
    unsafe { GetSecurityDescriptorDacl(sd, &mut dacl_present, &mut dacl_ptr, &mut dacl_defaulted) }
        .map_err(|e| format!("提取保护性目录 DACL 失败：{e}"))?;
    if !dacl_present.as_bool() || dacl_ptr.is_null() {
        return Err("保护性目录 SDDL 未包含有效 DACL".to_string());
    }

    let mut path_wide = encode_wide(&path.to_string_lossy());
    // SAFETY: `path_wide` 为 NUL 结尾可写 UTF-16 缓冲，`dacl_ptr` 指向 `_sd_guard` 存活期内的有效 ACL。
    let err = unsafe {
        SetNamedSecurityInfoW(
            PWSTR(path_wide.as_mut_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(dacl_ptr),
            None,
        )
    };
    if err != ERROR_SUCCESS {
        return Err(format!(
            "为受保护目录 {} 施加 SYSTEM+BA DACL 失败（code={}）",
            path.display(),
            err.0
        ));
    }
    Ok(())
}

/// 创建受 `SYSTEM + Administrators` 保护的本机暂存目录，并在创建与施加 DACL 前后逐级校验无重解析点（防 Junction LPE）。
pub fn ensure_protected_system_admin_dir(root: &Path, dir: &Path) -> Result<PathBuf, String> {
    validate_local_disk_path(root)?;
    validate_local_disk_path(dir)?;
    verify_no_reparse_points(root)?;
    verify_no_reparse_points(dir)?;
    fs::create_dir_all(root).map_err(|e| format!("创建产品根目录失败 {}: {e}", root.display()))?;
    apply_protected_system_admin_dacl(root)?;
    fs::create_dir_all(dir).map_err(|e| format!("创建受保护目录失败 {}: {e}", dir.display()))?;
    apply_protected_system_admin_dacl(dir)?;
    verify_no_reparse_points(dir)?;
    Ok(dir.to_path_buf())
}

/// 纯逻辑评估更新安装包 Authenticode 策略（与当前运行二进制签名等级联动，fail-closed）：
/// - 安装包有效签名（`Valid`）：放行；
/// - 安装包签名损坏/被篡改/不可信（`Invalid`）：无论当前进程是否签名，一律拒绝；
/// - 安装包无签名（`Unsigned`）：仅当当前运行进程自身同样未签名时，放行给上层 SHA-256 + PE 版本防降级复核；
///   若当前运行进程已具备有效 Authenticode 签名或无法确认自身签名状态，一律拒绝（防止降级为未签名木马）。
pub fn evaluate_installer_authenticode_policy(
    installer: &AuthenticodeStatus,
    reference: Result<&AuthenticodeStatus, &str>,
) -> Result<(), String> {
    match installer {
        AuthenticodeStatus::Valid => Ok(()),
        AuthenticodeStatus::Invalid { message, .. } => Err(message.clone()),
        AuthenticodeStatus::Unsigned => match reference {
            Ok(AuthenticodeStatus::Unsigned) => Ok(()),
            Ok(AuthenticodeStatus::Valid) => Err(
                "当前运行程序受官方 Authenticode 数字签名保护，拒绝执行未签名更新安装包"
                    .to_string(),
            ),
            Ok(AuthenticodeStatus::Invalid { status_code, .. }) => Err(format!(
                "当前运行程序签名状态异常（0x{status_code:08X}），拒绝执行未签名更新安装包"
            )),
            Err(err) => Err(format!(
                "无法确认当前运行程序签名状态（{err}），拒绝执行未签名更新安装包"
            )),
        },
    }
}

/// 检查 PE 文件的 Windows Authenticode 数字签名细粒度状态（纯本地证书链 + 时间戳校验，零网络阻塞）。
pub fn inspect_authenticode_signature(path: &Path) -> Result<AuthenticodeStatus, String> {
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
    // 必须在 `WinVerifyTrust` 返回后、任何其他 Win32 调用或 `_close_guard` 析构之前立刻捕获 `GetLastError()`。
    let (status, last_err) = unsafe {
        let s = WinVerifyTrust(
            HWND(INVALID_HANDLE_VALUE.0),
            &mut action_guid,
            std::ptr::from_mut(&mut data).cast(),
        );
        let le = GetLastError().0;
        (s, le)
    };
    let _close_guard = WinTrustCloseGuard {
        guid: &mut action_guid,
        data: &mut data,
    };

    Ok(classify_wintrust_status(status, last_err))
}

/// 校验 PE 文件的有效 Windows Authenticode 数字签名（严格要求有效受信任签名，纯本地零网络阻塞）。
///
/// 安全约束：
/// - 使用 `WTD_REVOCATION_CHECK_NONE | WTD_CACHE_ONLY_URL_RETRIEVAL` 杜绝 Session 0 CRL 网络挂起；
/// - 绝不开启 `WTD_LIFETIME_SIGNING_FLAG`，保证带权威时间戳的官方安装包长期通过校验；
/// - 通过 RAII 守卫在任何退出路径均配对调用 `WTD_STATEACTION_CLOSE`。
pub fn verify_authenticode_signature(path: &Path) -> Result<(), String> {
    match inspect_authenticode_signature(path)? {
        AuthenticodeStatus::Valid => Ok(()),
        AuthenticodeStatus::Unsigned => Err(format!(
            "文件缺少有效的 Authenticode 数字签名（WinVerifyTrust=0x{TRUST_E_NOSIGNATURE_CODE:08X}）"
        )),
        AuthenticodeStatus::Invalid { message, .. } => Err(message),
    }
}

/// 对更新安装包执行与当前运行程序签名等级联动的 Authenticode 策略校验。
pub fn verify_installer_authenticode_policy(
    installer_path: &Path,
    reference_exe: Option<&Path>,
) -> Result<(), String> {
    let installer_status = inspect_authenticode_signature(installer_path)?;
    if matches!(installer_status, AuthenticodeStatus::Valid) {
        return Ok(());
    }
    if let AuthenticodeStatus::Invalid { message, .. } = installer_status {
        return Err(message);
    }
    let resolved_ref = match reference_exe {
        Some(p) => Ok(p.to_path_buf()),
        None => std::env::current_exe().map_err(|e| format!("无法定位当前可执行文件: {e}")),
    };
    let ref_status = resolved_ref.and_then(|p| inspect_authenticode_signature(&p));
    evaluate_installer_authenticode_policy(
        &installer_status,
        ref_status.as_ref().map_err(String::as_str),
    )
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
    validate_local_disk_path(src)?;
    validate_local_disk_path(dst)?;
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

    verify_no_reparse_points(dst)?;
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
