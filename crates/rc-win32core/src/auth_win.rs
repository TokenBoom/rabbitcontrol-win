//! Windows 系统登录凭据只读校验（仅供锁屏下远程终端二次身份验证，绝不解锁物理屏幕）。
//!
//! 安全性：`unsafe` 仅限 Win32 `GetUserNameW` / `LogonUserW` 调用点，密码明文在宽字符缓冲使用完毕后立即清零。

#![allow(unsafe_code)]

use std::ffi::c_void;

use windows::core::{HRESULT, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_LOGON_FAILURE, ERROR_LOGON_TYPE_NOT_GRANTED, ERROR_NO_LOGON_SERVERS, HANDLE,
};
use windows::Win32::Security::{
    GetTokenInformation, LogonUserW, LookupAccountSidW, TokenUser, LOGON32_LOGON_INTERACTIVE,
    LOGON32_LOGON_NETWORK, LOGON32_LOGON_UNLOCK, LOGON32_PROVIDER_DEFAULT, SID_NAME_USE,
    TOKEN_QUERY, TOKEN_USER,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::System::WindowsProgramming::GetUserNameW;
use zeroize::Zeroize;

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

/// 查询当前进程访问令牌对应的 `(domain, user)`（兼容 AD 域账号与 Entra ID `AzureAD\user`）。
fn current_token_domain_and_user() -> Option<(String, String)> {
    let mut token = HANDLE::default();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_err()
        || token.is_invalid()
    {
        return None;
    }
    let mut needed = 0u32;
    let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
    let min_bytes = std::mem::size_of::<TOKEN_USER>();
    if (needed as usize) < min_bytes || needed > 64 * 1024 {
        unsafe {
            let _ = CloseHandle(token);
        }
        return None;
    }
    let word_len = (needed as usize).div_ceil(std::mem::size_of::<u64>());
    let mut buf = vec![0u64; word_len];
    let buf_bytes = (word_len * std::mem::size_of::<u64>()) as u32;
    let mut returned = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            buf_bytes,
            &mut returned,
        )
    };
    unsafe {
        let _ = CloseHandle(token);
    }
    if ok.is_err() || (returned as usize) < min_bytes {
        return None;
    }
    // SAFETY: `buf` 按 `u64`（8 字节）对齐，且已校验 `returned >= size_of::<TOKEN_USER>()`。
    let sid = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let mut name_buf = [0u16; 257];
    let mut name_len = name_buf.len() as u32;
    let mut dom_buf = [0u16; 257];
    let mut dom_len = dom_buf.len() as u32;
    let mut use_kind = SID_NAME_USE::default();
    let looked = unsafe {
        LookupAccountSidW(
            PCWSTR::null(),
            sid,
            PWSTR(name_buf.as_mut_ptr()),
            &mut name_len,
            PWSTR(dom_buf.as_mut_ptr()),
            &mut dom_len,
            &mut use_kind,
        )
    };
    if looked.is_err() {
        return None;
    }
    let safe_name_len = (name_len as usize).min(name_buf.len());
    let safe_dom_len = (dom_len as usize).min(dom_buf.len());
    let user = crate::wide_to_string(&name_buf[..safe_name_len])
        .trim()
        .to_string();
    let domain = crate::wide_to_string(&dom_buf[..safe_dom_len])
        .trim()
        .to_string();
    if user.is_empty() {
        return None;
    }
    Some((
        if domain.is_empty() {
            ".".to_string()
        } else {
            domain
        },
        user,
    ))
}

/// 解析 `LogonUserW` 的 `(domain, user)` 入参：
/// - `DOMAIN\user` 显式拆分域与用户名；
/// - UPN（`user@domain.com`）依 MSDN 规范必须传 `domain = None`（`PCWSTR::null()`）；
/// - 裸用户名优先匹配当前令牌所属域（兼容 AD / Entra ID `AzureAD\user`），否则回退本机 `"."`。
fn resolve_logon_domain_and_user(
    resolved_user: &str,
    token_identity: Option<&(String, String)>,
) -> (Option<String>, String) {
    if let Some((d, u)) = resolved_user.split_once('\\') {
        if !d.is_empty() && !u.is_empty() {
            return (Some(d.to_string()), u.to_string());
        }
    }
    if resolved_user.contains('@') {
        return (None, resolved_user.to_string());
    }
    let dom = token_identity
        .filter(|(_, tok_user)| tok_user.eq_ignore_ascii_case(resolved_user))
        .map(|(tok_dom, _)| tok_dom.clone())
        .unwrap_or_else(|| ".".to_string());
    (Some(dom), resolved_user.to_string())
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

    let token_identity = current_token_domain_and_user();
    let (domain_part, user_part) =
        resolve_logon_domain_and_user(&resolved_user, token_identity.as_ref());

    let mut user_w = to_wide_nul(&user_part);
    let domain_w = domain_part.as_deref().map(to_wide_nul);
    let mut pass_w = to_wide_nul(password);

    let result = try_logon_with_fallback(&user_w, domain_w.as_deref(), &pass_w);
    pass_w.zeroize();
    user_w.zeroize();
    if let Some(mut dom) = domain_w {
        dom.zeroize();
    }
    result
}

fn try_logon_with_fallback(
    user_w: &[u16],
    domain_w: Option<&[u16]>,
    pass_w: &[u16],
) -> Result<bool, String> {
    // 优先使用 LOGON32_LOGON_UNLOCK（专用于锁屏凭据校验，兼容离线缓存 AD 与 Entra ID/CloudAP，绝不解锁桌面），
    // 遇到策略未授予或无域控时再依次回退 INTERACTIVE 与 NETWORK。
    let logon_types = [
        LOGON32_LOGON_UNLOCK,
        LOGON32_LOGON_INTERACTIVE,
        LOGON32_LOGON_NETWORK,
    ];
    let domain_ptr = domain_w
        .map(|w| PCWSTR(w.as_ptr()))
        .unwrap_or_else(PCWSTR::null);
    let mut last_err: Option<windows::core::Error> = None;
    for logon_type in logon_types {
        let mut token = HANDLE::default();
        let res = unsafe {
            LogonUserW(
                PCWSTR(user_w.as_ptr()),
                domain_ptr,
                PCWSTR(pass_w.as_ptr()),
                logon_type,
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
                return Ok(true);
            }
            Err(err) if err.code() == HRESULT::from_win32(ERROR_LOGON_FAILURE.0) => {
                return Ok(false);
            }
            Err(err)
                if err.code() == HRESULT::from_win32(ERROR_LOGON_TYPE_NOT_GRANTED.0)
                    || err.code() == HRESULT::from_win32(ERROR_NO_LOGON_SERVERS.0) =>
            {
                last_err = Some(err);
                continue;
            }
            Err(err) => return Err(format!("系统凭据校验失败：{err}")),
        }
    }
    match last_err {
        Some(err) => Err(format!("系统凭据校验失败：{err}")),
        None => Ok(false),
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

    #[test]
    fn logon_domain_resolution_supports_upn_domain_and_token_identity() {
        let tok = ("AzureAD".to_string(), "Alice".to_string());
        assert_eq!(
            resolve_logon_domain_and_user("CORP\\bob", Some(&tok)),
            (Some("CORP".to_string()), "bob".to_string())
        );
        assert_eq!(
            resolve_logon_domain_and_user("alice@contoso.com", Some(&tok)),
            (None, "alice@contoso.com".to_string())
        );
        assert_eq!(
            resolve_logon_domain_and_user("alice", Some(&tok)),
            (Some("AzureAD".to_string()), "alice".to_string())
        );
        assert_eq!(
            resolve_logon_domain_and_user("other", Some(&tok)),
            (Some(".".to_string()), "other".to_string())
        );
    }
}
