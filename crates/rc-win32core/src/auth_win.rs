//! Windows 系统登录凭据只读校验（仅供锁屏下远程终端二次身份验证与解锁前预校验，绝不解锁物理屏幕）。
//!
//! 安全性：`unsafe` 仅限 Win32 `GetUserNameW` / `LogonUserW` 调用点，密码明文在宽字符缓冲使用完毕后立即清零。
//!
//! 预校验结论是**分类**而非简单布尔（[`SystemPasswordPreflight`]）：被控端启用「无密码登录 /
//! Windows Hello 默认凭据」时 `LogonUserW` 连正确凭据都会拒绝（Hello PIN 根本不经 LSA 校验），
//! 此类拒绝不代表密码错误，调用方应转由锁屏原生校验（直接注入），详见各变体文档。

#![allow(unsafe_code)]

use std::ffi::c_void;

use windows::core::{w, HRESULT, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCOUNT_RESTRICTION, ERROR_LOGON_FAILURE, ERROR_LOGON_TYPE_NOT_GRANTED,
    ERROR_NO_LOGON_SERVERS, HANDLE,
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

/// 锁屏密码注入前的系统凭据预校验结论（只校验、绝不注入键击、绝不解锁物理桌面）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemPasswordPreflight {
    /// LSA 接受该凭据：密码确认正确，可安全注入。
    Verified,
    /// LSA 明确拒绝（错误密码 / 账号限制类），且被控端未启用无密码 / Windows Hello 默认凭据。
    InvalidPassword,
    /// 被控端启用无密码登录或登录默认凭据是 Windows Hello（PIN / 人脸 / 指纹）：
    /// `LogonUserW` 无法校验这类凭据（Hello PIN 根本不经 LSA，无密码模式下微软账号密码也会被拒），
    /// 该拒绝**不代表密码错误**，应继续注入、由锁屏原生校验（同 UU 远程：远端键鼠直接输入 PIN）。
    HelloCannotVerify,
    /// 校验通道本身不可用（无域控 / 登录类型未授予 / 其它系统级失败），不代表密码错误；
    /// 离线 AD 的缓存凭据仍可在锁屏原生校验通过，应继续注入。
    Unavailable(String),
}

/// Windows Hello PIN（NGC）凭据提供程序 GUID（`LogonUI\LastLoggedOnProvider` 最常见的 Hello 取值）。
const HELLO_PROVIDER_PIN_GUID: &str = "{D6886603-9D2F-4EB2-B667-1971041FA96B}";
/// Windows Hello 人脸识别凭据提供程序 GUID。
const HELLO_PROVIDER_FACE_GUID: &str = "{8AF662BF-65A0-4D0A-AEB60-7D69DA2B2159}";
/// Windows Hello 指纹凭据提供程序 GUID。
const HELLO_PROVIDER_FINGERPRINT_GUID: &str = "{BEC09223-B018-416D-A0AC-523971B639F5}";

/// 无密码 / Hello 默认凭据下在线校验的精确引导文案（`verify_system_password` 以 `Err` 返回）。
const HELLO_VERIFY_UNAVAILABLE_MSG: &str = "被控端启用 Windows Hello（PIN/人脸/指纹）或无密码登录，系统无法在线校验密码；如需解锁请直接输入 Windows Hello PIN 提交，或点击「进入完整桌面」在原生锁屏输入";

/// 归一化凭据提供程序 GUID（去花括号、去空白、小写），容错注册表里带/不带 `{}` 的写法。
fn normalize_provider_guid(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('{')
        .trim_end_matches('}')
        .to_ascii_lowercase()
}

/// 纯逻辑：判断给定凭据提供程序 GUID 是否为 Windows Hello 提供程序（PIN / 人脸 / 指纹）。
fn is_hello_provider_guid(raw: &str) -> bool {
    let normalized = normalize_provider_guid(raw);
    [
        HELLO_PROVIDER_PIN_GUID,
        HELLO_PROVIDER_FACE_GUID,
        HELLO_PROVIDER_FINGERPRINT_GUID,
    ]
    .iter()
    .any(|known| normalize_provider_guid(known) == normalized)
}

/// 纯逻辑：按注册表快照判定被控端登录默认凭据是否为 Windows Hello / 无密码登录。
///
/// - `DevicePasswordLessBuildVersion = 2`：「仅允许此设备上的 Microsoft 账号使用 Windows Hello 登录」
///   已开启（微软账号密码在登录界面被禁用）；
/// - `LastLoggedOnProvider` 为 Hello 提供程序：下次解锁默认聚焦在 PIN / 人脸 / 指纹输入。
pub(crate) fn is_hello_first_logon_from_snapshot(
    device_passwordless_build_version: Option<u32>,
    last_logged_on_provider: Option<&str>,
) -> bool {
    if device_passwordless_build_version == Some(2) {
        return true;
    }
    last_logged_on_provider.is_some_and(is_hello_provider_guid)
}

/// 尽力查询被控端是否启用无密码登录 / Windows Hello 默认凭据（注册表读取失败一律返回 `false`）。
pub fn is_hello_first_logon_configured() -> bool {
    let passwordless = crate::sas::read_hklm_dword(
        w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\PasswordLess\Device"),
        w!("DevicePasswordLessBuildVersion"),
    );
    let last_provider = crate::sas::read_hklm_string(
        w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Authentication\LogonUI"),
        w!("LastLoggedOnProvider"),
    );
    is_hello_first_logon_from_snapshot(passwordless, last_provider.as_deref())
}

/// 校验给定密码是否匹配指定（或当前）系统用户的登录密码；绝不解锁物理桌面。
///
/// 注意：被控端启用无密码 / Windows Hello 默认凭据时返回 `Err`（精确引导文案）而非 `Ok(false)`，
/// 避免把「LogonUser 校验不了 Hello 凭据」误报成「密码错误」；需要区分场景的调用方请改用
/// [`preflight_system_password`]。
pub fn verify_system_password(username: Option<&str>, password: &str) -> Result<bool, String> {
    match preflight_system_password(username, password) {
        SystemPasswordPreflight::Verified => Ok(true),
        SystemPasswordPreflight::InvalidPassword => Ok(false),
        SystemPasswordPreflight::HelloCannotVerify => Err(HELLO_VERIFY_UNAVAILABLE_MSG.to_string()),
        SystemPasswordPreflight::Unavailable(err) => Err(format!("系统凭据校验失败：{err}")),
    }
}

/// 锁屏密码注入前的系统凭据预校验：返回分类结论（见 [`SystemPasswordPreflight`]）。
pub fn preflight_system_password(
    username: Option<&str>,
    password: &str,
) -> SystemPasswordPreflight {
    if password.is_empty() {
        return SystemPasswordPreflight::InvalidPassword;
    }
    let Some(resolved_user) = username
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty())
        .or_else(current_system_username)
    else {
        return SystemPasswordPreflight::Unavailable("无法获取当前 Windows 登录用户名".to_string());
    };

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
) -> SystemPasswordPreflight {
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
                return SystemPasswordPreflight::Verified;
            }
            // LSA 明确拒绝该凭据（错误密码 / 账号限制类）：若被控端是无密码 / Hello 默认凭据，
            // 正确的 PIN（与无密码模式下的微软账号密码）也会走到这里，不得误判为「密码错误」。
            Err(err)
                if err.code() == HRESULT::from_win32(ERROR_LOGON_FAILURE.0)
                    || err.code() == HRESULT::from_win32(ERROR_ACCOUNT_RESTRICTION.0) =>
            {
                return if is_hello_first_logon_configured() {
                    SystemPasswordPreflight::HelloCannotVerify
                } else {
                    SystemPasswordPreflight::InvalidPassword
                };
            }
            Err(err)
                if err.code() == HRESULT::from_win32(ERROR_LOGON_TYPE_NOT_GRANTED.0)
                    || err.code() == HRESULT::from_win32(ERROR_NO_LOGON_SERVERS.0) =>
            {
                last_err = Some(err);
                continue;
            }
            Err(err) => return SystemPasswordPreflight::Unavailable(format!("{err}")),
        }
    }
    SystemPasswordPreflight::Unavailable(match last_err {
        Some(err) => format!("{err}"),
        None => "LogonUserW 未返回可用结论".to_string(),
    })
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
        assert_eq!(
            preflight_system_password(Some("test"), ""),
            SystemPasswordPreflight::InvalidPassword
        );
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

    #[test]
    fn hello_provider_guids_are_recognized_regardless_of_braces_and_case() {
        assert!(is_hello_provider_guid(HELLO_PROVIDER_PIN_GUID));
        assert!(is_hello_provider_guid(
            "{d6886603-9d2f-4eb2-b667-1971041fa96b}"
        ));
        assert!(is_hello_provider_guid(
            "D6886603-9D2F-4EB2-B667-1971041FA96B"
        ));
        assert!(is_hello_provider_guid(HELLO_PROVIDER_FACE_GUID));
        assert!(is_hello_provider_guid(HELLO_PROVIDER_FINGERPRINT_GUID));
        // 密码提供程序与未知 GUID 都不算 Hello。
        assert!(!is_hello_provider_guid(
            "{60631354-9E56-46cd-B554-8BC2199D69B8}"
        ));
        assert!(!is_hello_provider_guid(""));
    }

    #[test]
    fn hello_first_logon_rule_combines_passwordless_flag_and_provider() {
        // 「仅允许 Microsoft 账号使用 Windows Hello 登录」开启（值 = 2）→ 无条件命中。
        assert!(is_hello_first_logon_from_snapshot(Some(2), None));
        assert!(is_hello_first_logon_from_snapshot(
            Some(2),
            Some("{60631354-9E56-46cd-B554-8BC2199D69B8}")
        ));
        // 关闭但上次登录走的 Hello（PIN）：锁屏默认聚焦在 PIN 框。
        assert!(is_hello_first_logon_from_snapshot(
            Some(0),
            Some(HELLO_PROVIDER_PIN_GUID)
        ));
        assert!(is_hello_first_logon_from_snapshot(
            None,
            Some("{bec09223-b018-416d-a0ac-523971b639f5}")
        ));
        // 上次走密码 / 无记录 → 不命中（仍按普通密码机器预校验）。
        assert!(!is_hello_first_logon_from_snapshot(
            Some(0),
            Some("{60631354-9E56-46cd-B554-8BC2199D69B8}")
        ));
        assert!(!is_hello_first_logon_from_snapshot(Some(0), None));
        assert!(!is_hello_first_logon_from_snapshot(None, None));
        // 其它取值（1 等）不视作开启。
        assert!(!is_hello_first_logon_from_snapshot(Some(1), None));
    }

    /// 实机探测（`--ignored`）：打印本机无密码 / Hello 检测与最近登录提供程序，只读注册表。
    #[test]
    #[ignore = "实机探测：需要真实注册表环境"]
    fn hello_first_logon_live_probe() {
        let passwordless = crate::sas::read_hklm_dword(
            w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\PasswordLess\Device"),
            w!("DevicePasswordLessBuildVersion"),
        );
        let last_provider = crate::sas::read_hklm_string(
            w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Authentication\LogonUI"),
            w!("LastLoggedOnProvider"),
        );
        println!("DevicePasswordLessBuildVersion = {passwordless:?}");
        println!("LastLoggedOnProvider = {last_provider:?}");
        println!(
            "hello_first_logon_configured = {}",
            is_hello_first_logon_configured()
        );
        assert_eq!(
            preflight_system_password(Some("test"), ""),
            SystemPasswordPreflight::InvalidPassword
        );
    }
}
