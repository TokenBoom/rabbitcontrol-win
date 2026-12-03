//! Windows 系统登录凭据只读校验（仅供锁屏下远程终端二次身份验证，绝不解锁物理屏幕）。
//!
//! 安全性：`unsafe` 仅限 Win32 `GetUserNameW` / `LogonUserW` 调用点，密码明文在宽字符缓冲使用完毕后立即清零。

#![allow(unsafe_code)]

use windows::core::{HRESULT, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_LOGON_FAILURE, ERROR_LOGON_TYPE_NOT_GRANTED, HANDLE,
};
use windows::Win32::Security::{
    LogonUserW, LOGON32_LOGON_INTERACTIVE, LOGON32_LOGON_NETWORK, LOGON32_PROVIDER_DEFAULT,
};
use windows::Win32::System::WindowsProgramming::GetUserNameW;

/// 获取当前桌面会话的系统登录用户名。
pub fn current_system_username() -> Option<String> {
    let mut buf = [0u16; 257];
    let mut len = buf.len() as u32;
    let queried = unsafe { GetUserNameW(PWSTR(buf.as_mut_ptr()), &mut len) };
    if queried.is_ok() && len > 0 {
        let name = crate::wide_to_string(&buf);
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    std::env::var("USERNAME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 校验给定密码是否匹配指定（或当前）系统用户的登录密码；绝不解锁物理桌面。
pub fn verify_system_password(username: Option<&str>, password: &str) -> Result<bool, String> {
    if password.is_empty() {
        return Ok(false);
    }
    let resolved_user = username
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty())
        .or_else(current_system_username)
        .ok_or_else(|| "无法获取当前 Windows 登录用户名".to_string())?;

    let (domain_part, user_part) = match resolved_user.split_once('\\') {
        Some((d, u)) if !d.is_empty() && !u.is_empty() => (d, u),
        _ => (".", resolved_user.as_str()),
    };

    let mut user_w = to_wide_nul(user_part);
    let mut domain_w = to_wide_nul(domain_part);
    let mut pass_w = to_wide_nul(password);

    let result = try_logon_with_fallback(&user_w, &domain_w, &pass_w);
    pass_w.fill(0);
    user_w.fill(0);
    domain_w.fill(0);
    result
}

fn try_logon_with_fallback(
    user_w: &[u16],
    domain_w: &[u16],
    pass_w: &[u16],
) -> Result<bool, String> {
    let mut token = HANDLE::default();
    let res = unsafe {
        LogonUserW(
            PCWSTR(user_w.as_ptr()),
            PCWSTR(domain_w.as_ptr()),
            PCWSTR(pass_w.as_ptr()),
            LOGON32_LOGON_NETWORK,
            LOGON32_PROVIDER_DEFAULT,
            &mut token,
        )
    };
    match res {
        Ok(()) => {
            if !token.is_invalid() {
                unsafe {
                    let _ = CloseHandle(token);
                }
            }
            Ok(true)
        }
        Err(err) => {
            if err.code() == HRESULT::from_win32(ERROR_LOGON_FAILURE.0) {
                return Ok(false);
            }
            if err.code() == HRESULT::from_win32(ERROR_LOGON_TYPE_NOT_GRANTED.0) {
                // 部分本地或微软账号限制网络登录类型，回退交互式令牌校验后立即关闭句柄
                let mut interactive_token = HANDLE::default();
                let res2 = unsafe {
                    LogonUserW(
                        PCWSTR(user_w.as_ptr()),
                        PCWSTR(domain_w.as_ptr()),
                        PCWSTR(pass_w.as_ptr()),
                        LOGON32_LOGON_INTERACTIVE,
                        LOGON32_PROVIDER_DEFAULT,
                        &mut interactive_token,
                    )
                };
                return match res2 {
                    Ok(()) => {
                        if !interactive_token.is_invalid() {
                            unsafe {
                                let _ = CloseHandle(interactive_token);
                            }
                        }
                        Ok(true)
                    }
                    Err(err2) if err2.code() == HRESULT::from_win32(ERROR_LOGON_FAILURE.0) => {
                        Ok(false)
                    }
                    Err(err2) => Err(format!("系统凭据校验失败：{err2}")),
                };
            }
            Err(format!("系统凭据校验失败：{err}"))
        }
    }
}

fn to_wide_nul(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_password_is_rejected_without_calling_logon() {
        assert_eq!(verify_system_password(Some("test"), ""), Ok(false));
    }

    #[test]
    fn current_username_lookup_does_not_panic() {
        let _ = current_system_username();
    }
}
