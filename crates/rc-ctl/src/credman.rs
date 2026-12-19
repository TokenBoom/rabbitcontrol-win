//! Windows DPAPI 凭据后端（按当前用户隔离、禁止弹窗、`write_volatile` 清零，零 `unsafe`）。

use std::path::{Path, PathBuf};

use rc_ctl_core::error::{CtlError, CtlErrorCode};
use rc_ctl_core::hooks::CredentialSlot;

/// 根据指定配置目录返回 DPAPI 凭据子目录（`<config_dir>/creds`）。
#[must_use]
pub fn cred_dir_for_config(config_dir: &Path) -> PathBuf {
    config_dir.join("creds")
}

pub(crate) fn default_cred_base_dir() -> PathBuf {
    let base = std::env::var_os("RCCTL_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(crate::default_windows_cli_dir);
    cred_dir_for_config(&base)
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

/// 从指定凭据目录读取 Windows 用户 DPAPI 凭据密文。
pub fn get_secret_in(
    creds_dir: &Path,
    device_key: &str,
    slot: CredentialSlot,
) -> Result<Option<String>, CtlError> {
    let key = composite_key(device_key, slot)?;
    rc_win32core::terminal_cred::load_terminal_password_in(creds_dir, &key)
        .map(|opt| opt.map(|z| z.to_string()))
        .map_err(|e| CtlError::new(CtlErrorCode::CredentialUnavailable, e))
}

/// 使用 Windows 用户 DPAPI 加密保存凭据密文到指定凭据目录。
pub fn set_secret_in(
    creds_dir: &Path,
    device_key: &str,
    slot: CredentialSlot,
    secret: &str,
) -> Result<(), CtlError> {
    let key = composite_key(device_key, slot)?;
    rc_win32core::terminal_cred::save_terminal_password_in(creds_dir, &key, secret)
        .map_err(|e| CtlError::new(CtlErrorCode::CredentialUnavailable, e))
}

/// 从指定凭据目录删除 Windows 用户 DPAPI 凭据密文（不存在视为成功）。
pub fn delete_secret_in(
    creds_dir: &Path,
    device_key: &str,
    slot: CredentialSlot,
) -> Result<(), CtlError> {
    let key = composite_key(device_key, slot)?;
    rc_win32core::terminal_cred::delete_terminal_password_in(creds_dir, &key)
        .map_err(|e| CtlError::new(CtlErrorCode::CredentialUnavailable, e))
}

/// 从默认（或 `RCCTL_CONFIG_DIR` 覆盖）DPAPI 凭据目录读取指定设备与槽位的密文。
pub fn get_secret(device_key: &str, slot: CredentialSlot) -> Result<Option<String>, CtlError> {
    get_secret_in(&default_cred_base_dir(), device_key, slot)
}

/// 使用 Windows 用户 DPAPI 加密保存指定设备与槽位的密文到默认（或 `RCCTL_CONFIG_DIR` 覆盖）凭据目录。
pub fn set_secret(device_key: &str, slot: CredentialSlot, secret: &str) -> Result<(), CtlError> {
    set_secret_in(&default_cred_base_dir(), device_key, slot, secret)
}

/// 从默认（或 `RCCTL_CONFIG_DIR` 覆盖）DPAPI 凭据目录删除指定设备与槽位的密文（不存在视为成功）。
pub fn delete_secret(device_key: &str, slot: CredentialSlot) -> Result<(), CtlError> {
    delete_secret_in(&default_cred_base_dir(), device_key, slot)
}
