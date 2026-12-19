//! Windows DPAPI 凭据后端（按当前用户隔离、禁止弹窗、`write_volatile` 清零，零 `unsafe`）。

use std::path::PathBuf;

use rc_ctl_core::error::{CtlError, CtlErrorCode};
use rc_ctl_core::hooks::CredentialSlot;

fn cred_base_dir() -> PathBuf {
    crate::default_windows_cli_dir().join("creds")
}

/// 构造隔离的 DPAPI 设备凭据键（拒绝空键、超长键与控制字符）。
pub fn composite_key(device_key: &str, slot: CredentialSlot) -> Result<String, CtlError> {
    let trimmed = device_key.trim();
    if trimmed.is_empty()
        || trimmed.len() > 96
        || trimmed.chars().any(|c| c == '\0' || c.is_control())
    {
        return Err(CtlError::new(
            CtlErrorCode::InvalidArgs,
            "Windows 凭据设备标识无效",
        ));
    }
    Ok(format!("rcctl:{trimmed}:{}", slot.key_suffix()))
}

/// 从 Windows 用户 DPAPI 凭据库读取指定设备与槽位的密文。
pub fn get_secret(device_key: &str, slot: CredentialSlot) -> Result<Option<String>, CtlError> {
    let key = composite_key(device_key, slot)?;
    rc_win32core::terminal_cred::load_terminal_password_in(&cred_base_dir(), &key)
        .map(|opt| opt.map(|z| z.to_string()))
        .map_err(|e| CtlError::new(CtlErrorCode::CredentialUnavailable, e))
}

/// 使用 Windows 用户 DPAPI 加密保存指定设备与槽位的密文。
pub fn set_secret(device_key: &str, slot: CredentialSlot, secret: &str) -> Result<(), CtlError> {
    let key = composite_key(device_key, slot)?;
    rc_win32core::terminal_cred::save_terminal_password_in(&cred_base_dir(), &key, secret)
        .map_err(|e| CtlError::new(CtlErrorCode::CredentialUnavailable, e))
}

/// 从 Windows 用户 DPAPI 凭据库删除指定设备与槽位的密文（不存在视为成功）。
pub fn delete_secret(device_key: &str, slot: CredentialSlot) -> Result<(), CtlError> {
    let key = composite_key(device_key, slot)?;
    rc_win32core::terminal_cred::delete_terminal_password_in(&cred_base_dir(), &key)
        .map_err(|e| CtlError::new(CtlErrorCode::CredentialUnavailable, e))
}
