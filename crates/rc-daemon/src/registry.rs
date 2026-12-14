//! 守护服务注册表持久化状态、`C:\ProgramData\RabbitControl\logs` DACL 与 `SoftwareSASGeneration` 策略管理。
//!
//! 关键不变量：
//! - `HKLM\SOFTWARE\RabbitControl\Volatile\ManualStop` 使用 `REG_OPTION_VOLATILE`，
//!   系统重启时由 Windows 内核自动清零，绝不把一次「整体退出」永久锁死到下次开机；
//! - `HKLM\SOFTWARE\RabbitControl\ServiceOptOut` 为非易失偏好标记（用户主动停卸服务时置 1，
//!   `setup` 时清 0，`teardown --purge` 彻底删除整棵子树零残留）；
//! - `SoftwareSASGeneration` 按位掩码写 **`existing | 1`**（保留 bit 1 EaseOfAccess，只置 bit 0 Services）。

#![allow(unsafe_code)] // Win32 Registry & ACL FFI 边界

use std::path::{Path, PathBuf};

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{BOOL, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::Security::Authorization::{SetNamedSecurityInfoW, SE_FILE_OBJECT};
use windows::Win32::Security::{
    GetSecurityDescriptorDacl, ACL, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE,
    REG_OPTION_VOLATILE, REG_VALUE_TYPE,
};

use rc_appcore::named_pipe::{encode_wide, PipeSecurity};

/// 非易失产品注册表根键（位于 `HKLM` 下）。
const PRODUCT_SUBKEY: &str = r"SOFTWARE\RabbitControl";
/// 易失运行态子键（重启内核自动销毁）。
const VOLATILE_SUBKEY: &str = r"SOFTWARE\RabbitControl\Volatile";
/// 策略键：允许服务调用 `SendSAS(FALSE)`。
const SYSTEM_POLICY_SUBKEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System";

/// `ManualStop` 值名（位于易失子键下）。
const VAL_MANUAL_STOP: &str = "ManualStop";
/// `ServiceOptOut` 值名（位于非易失根键下）。
const VAL_SERVICE_OPT_OUT: &str = "ServiceOptOut";
/// 单调递增守护认证代次（非易失，跨撤销与重启不归零；`teardown --purge` 随子树一并清理）。
const VAL_AUTH_EPOCH: &str = "AuthEpoch";
/// Windows `SoftwareSASGeneration` 值名。
const VAL_SOFTWARE_SAS: &str = "SoftwareSASGeneration";

/// 仅允许 `SYSTEM` 与 `BUILTIN\Administrators` 完全控制（阻止非管理员读取或篡改服务日志）。
const PROGRAMDATA_LOGS_SDDL: &str = "D:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// RAII 注册表句柄。
struct OwnedHkey(HKEY);

impl Drop for OwnedHkey {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

/// 解析 `ProgramData` 下的产品根目录（`C:\ProgramData\RabbitControl`）。
pub fn programdata_root_dir() -> PathBuf {
    let base = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("RabbitControl")
}

/// 解析 `ProgramData` 下的服务与桌面辅助器共享日志目录（`C:\ProgramData\RabbitControl\logs`）。
pub fn programdata_logs_dir() -> PathBuf {
    programdata_root_dir().join("logs")
}

/// 守护服务独占凭据保险库目录（`C:\ProgramData\RabbitControl\daemon-vault`，仅 `rc-daemon` 读写 `auth.json` 与 `binding.json`）。
pub fn programdata_vault_dir() -> PathBuf {
    programdata_root_dir().join("daemon-vault")
}

/// 登录前受限代理的 `RC_CONFIG_DIR` 目录（`C:\ProgramData\RabbitControl\service-config`，绝不存放 `auth.json`）。
pub fn programdata_service_config_dir() -> PathBuf {
    programdata_root_dir().join("service-config")
}

/// 登录前代理隔离缓存目录（`C:\ProgramData\RabbitControl\service-cache`，供 `LOCALAPPDATA`/`TEMP`/`TMP` 使用）。
pub fn programdata_service_cache_dir() -> PathBuf {
    programdata_root_dir().join("service-cache")
}

/// 创建受保护目录并施加 `SYSTEM + Administrators` 保护性 DACL，创建前后均逐级校验无重解析点（防 Junction/Symlink LPE）。
pub fn ensure_protected_dir(path: &Path) -> Result<PathBuf, String> {
    let root = programdata_root_dir();
    rc_win32core::session_probe::verify_no_reparse_points(&root)?;
    rc_win32core::session_probe::verify_no_reparse_points(path)?;
    std::fs::create_dir_all(&root).map_err(|e| format!("创建产品根目录失败：{e}"))?;
    apply_protected_system_admin_dacl(&root)?;
    std::fs::create_dir_all(path)
        .map_err(|e| format!("创建受保护目录 {} 失败：{e}", path.display()))?;
    apply_protected_system_admin_dacl(path)?;
    rc_win32core::session_probe::verify_no_reparse_points(path)?;
    Ok(path.to_path_buf())
}

/// 安全递归删除受保护目录（删除前逐级校验无重解析点，目录不存在时视为幂等成功）。
pub fn remove_protected_dir_if_exists(path: &Path) -> Result<(), String> {
    rc_win32core::session_probe::verify_no_reparse_points(path)?;
    if !path.exists() {
        return Ok(());
    }
    std::fs::remove_dir_all(path)
        .map_err(|e| format!("删除受保护目录 {} 失败：{e}", path.display()))
}

/// 创建 `C:\ProgramData\RabbitControl\logs` 并施加 `SYSTEM + Administrators` 保护性 DACL。
///
/// 遇重解析点或路径校验失败时严格 fail-closed 返回 `Err`，调用方绝不得向未校验目录初始化文件日志。
pub fn ensure_programdata_logs_dir() -> Result<PathBuf, String> {
    let dir = programdata_logs_dir();
    ensure_protected_dir(&dir)
}

/// 对目录应用 `D:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)` 保护性 DACL。
pub(crate) fn apply_protected_system_admin_dacl(path: &Path) -> Result<(), String> {
    let security = PipeSecurity::from_sddl(PROGRAMDATA_LOGS_SDDL)
        .map_err(|e| format!("解析日志目录 SDDL 失败：{e}"))?;
    let sa = security.attributes();
    let sd = PSECURITY_DESCRIPTOR(sa.lpSecurityDescriptor);
    let mut dacl_present = BOOL(0);
    let mut dacl_ptr: *mut ACL = std::ptr::null_mut();
    let mut dacl_defaulted = BOOL(0);
    unsafe { GetSecurityDescriptorDacl(sd, &mut dacl_present, &mut dacl_ptr, &mut dacl_defaulted) }
        .map_err(|e| format!("提取日志目录 DACL 失败：{e}"))?;
    if !dacl_present.as_bool() || dacl_ptr.is_null() {
        return Err("SDDL 未包含有效 DACL".to_string());
    }
    let mut path_wide = encode_wide(&path.to_string_lossy());
    let status = unsafe {
        SetNamedSecurityInfoW(
            PWSTR(path_wide.as_mut_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(dacl_ptr.cast_const()),
            None,
        )
    };
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(format!("SetNamedSecurityInfoW 失败：错误码 {}", status.0))
    }
}

/// 计算写回 `SoftwareSASGeneration` 的位掩码（保留既有位并置 bit 0 = Services）。
pub(crate) fn compute_sas_generation_mask(existing: Option<u32>) -> u32 {
    existing.unwrap_or(0) | 1
}

/// 读取 `HKLM\<subkey>\<value_name>` 的 `REG_DWORD` 值；键/值不存在或类型不符时返回 `None`。
fn read_hklm_dword(subkey: &str, value_name: &str) -> Option<u32> {
    let subkey_w = encode_wide(subkey);
    let mut hkey = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey_w.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        )
    };
    if status != ERROR_SUCCESS || hkey.is_invalid() {
        return None;
    }
    let _guard = OwnedHkey(hkey);
    let val_w = encode_wide(value_name);
    let mut reg_type = REG_VALUE_TYPE(0);
    let mut bytes = [0u8; 4];
    let mut size = bytes.len() as u32;
    let q = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(val_w.as_ptr()),
            None,
            Some(&mut reg_type),
            Some(bytes.as_mut_ptr()),
            Some(&mut size),
        )
    };
    if q != ERROR_SUCCESS || reg_type != REG_DWORD || size != 4 {
        return None;
    }
    Some(u32::from_le_bytes(bytes))
}

/// 写入 `HKLM\<subkey>\<value_name>` 的 `REG_DWORD` 值（可选 `REG_OPTION_VOLATILE`）。
fn write_hklm_dword(
    subkey: &str,
    value_name: &str,
    value: u32,
    volatile: bool,
) -> Result<(), String> {
    let subkey_w = encode_wide(subkey);
    let mut hkey = HKEY::default();
    let options = if volatile {
        REG_OPTION_VOLATILE
    } else {
        REG_OPTION_NON_VOLATILE
    };
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey_w.as_ptr()),
            0,
            PCWSTR::null(),
            options,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
    };
    if status != ERROR_SUCCESS || hkey.is_invalid() {
        return Err(format!(
            "创建注册表键 HKLM\\{subkey} 失败：错误码 {}",
            status.0
        ));
    }
    let _guard = OwnedHkey(hkey);
    let val_w = encode_wide(value_name);
    let data = value.to_le_bytes();
    let set = unsafe { RegSetValueExW(hkey, PCWSTR(val_w.as_ptr()), 0, REG_DWORD, Some(&data)) };
    if set != ERROR_SUCCESS {
        return Err(format!(
            "写入 HKLM\\{subkey}\\{value_name} 失败：错误码 {}",
            set.0
        ));
    }
    Ok(())
}

/// 设置易失 `ManualStop` 标记（必须先确保非易失父键存在，再创建 `REG_OPTION_VOLATILE` 子键）。
pub fn set_manual_stop(stopped: bool) -> Result<(), String> {
    let parent_w = encode_wide(PRODUCT_SUBKEY);
    let mut parent = HKEY::default();
    let st = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(parent_w.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut parent,
            None,
        )
    };
    if st != ERROR_SUCCESS || parent.is_invalid() {
        return Err(format!(
            "创建非易失父键 HKLM\\{PRODUCT_SUBKEY} 失败：错误码 {}",
            st.0
        ));
    }
    let _parent_guard = OwnedHkey(parent);
    write_hklm_dword(VOLATILE_SUBKEY, VAL_MANUAL_STOP, u32::from(stopped), true)
}

/// 读取易失 `ManualStop` 标记（重启后键自动消失，返回 `false`）。
pub fn is_manual_stop() -> bool {
    read_hklm_dword(VOLATILE_SUBKEY, VAL_MANUAL_STOP).is_some_and(|v| v != 0)
}

/// 设置非易失 `ServiceOptOut` 标记（用户主动在设置页关闭服务时置 1，自动更新尊重此标记）。
pub fn set_service_opt_out(opt_out: bool) -> Result<(), String> {
    write_hklm_dword(
        PRODUCT_SUBKEY,
        VAL_SERVICE_OPT_OUT,
        u32::from(opt_out),
        false,
    )
}

/// 读取持久化的单调递增守护认证代次（键缺失时返回 0）。
pub fn read_auth_epoch() -> u64 {
    read_hklm_dword(PRODUCT_SUBKEY, VAL_AUTH_EPOCH)
        .map(u64::from)
        .unwrap_or(0)
}

/// 持久化单调递增守护认证代次（用于跨 `revoke` 与服务重启维持单调性）。
pub fn save_auth_epoch(epoch: u64) -> Result<(), String> {
    let clamped = epoch.min(u64::from(u32::MAX)) as u32;
    write_hklm_dword(PRODUCT_SUBKEY, VAL_AUTH_EPOCH, clamped, false)
}

/// 彻底卸载时递归删除 `HKLM\SOFTWARE\RabbitControl` 整棵子树（键不存在视为幂等成功）。
pub fn purge_registry_tree() -> Result<(), String> {
    let subkey_w = encode_wide(PRODUCT_SUBKEY);
    let status = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, PCWSTR(subkey_w.as_ptr())) };
    if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        Err(format!(
            "清理 HKLM\\{PRODUCT_SUBKEY} 失败：错误码 {}",
            status.0
        ))
    }
}

/// 启用服务调用 `SendSAS(FALSE)` 所需的组策略位（按位掩码写 `existing | 1`，保留既有位）。
pub fn enable_software_sas_generation() -> Result<u32, String> {
    let existing = read_hklm_dword(SYSTEM_POLICY_SUBKEY, VAL_SOFTWARE_SAS);
    let next = compute_sas_generation_mask(existing);
    if existing != Some(next) {
        write_hklm_dword(SYSTEM_POLICY_SUBKEY, VAL_SOFTWARE_SAS, next, false)?;
    }
    Ok(next)
}

#[cfg(test)]
#[path = "registry_tests.rs"]
mod tests;
