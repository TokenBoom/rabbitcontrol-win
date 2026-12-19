//! 认证错误文案与本机标识（主界面与后台被控进程共用，GUI-free）。
//!
//! 错误文案统一来自 core 的错误目录（`AuthClientError::to_ui_error`，取
//! `ErrorPlatform::Windows` 的平台文案）。应用层不再维护自己的映射表，这里只做两件事：
//! 给「登录请求」补上语境（登录时 401 = 账号或密码错误），以及把服务端给出的具体原因
//! 接在目录文案后面。

use rc_client_core::auth_client::AuthClientError;
use rc_client_core::session_bridge::SessionUpdate;
use rc_client_core::ui_error::{self, codes, ErrorPlatform, IntoUiError, UiError};

/// 将会话或信令报错归类为 Windows 平台的结构化错误对象。
pub fn classify_session_or_signal_error(raw: &str) -> UiError {
    let session_err = ui_error::classify_session_reason(raw, ErrorPlatform::Windows);
    if session_err.code != codes::COMMON_UNKNOWN {
        session_err
    } else {
        ui_error::classify_signal_error(raw, ErrorPlatform::Windows)
    }
}

/// 构造输入校验失败的结构化错误对象。
pub fn validation_ui_error(raw: &str) -> UiError {
    ui_error::resolve_ui_error(
        codes::VALIDATION_INVALID_INPUT,
        ErrorPlatform::Windows,
        &[],
        None,
        Some(raw.to_string()),
    )
}

/// 构造 mTLS 证书或 CA 缺失的结构化错误对象。
pub fn pki_cert_missing_ui_error(raw: &str) -> UiError {
    ui_error::resolve_ui_error(
        codes::PKI_CERT_MISSING,
        ErrorPlatform::Windows,
        &[],
        None,
        Some(raw.to_string()),
    )
}

/// 构造启动门禁认证失败的结构化错误对象。
pub fn auth_gate_ui_error(raw: &str) -> UiError {
    let code = if raw.contains("修改密码") {
        codes::AUTH_PASSWORD_CHANGE_REQUIRED
    } else if raw.contains("服务器") {
        codes::VALIDATION_INVALID_CONFIG
    } else {
        codes::AUTH_UNAUTHORIZED
    };
    ui_error::resolve_ui_error(
        code,
        ErrorPlatform::Windows,
        &[],
        None,
        Some(raw.to_string()),
    )
}

/// 构造文件传输工具失败的结构化错误对象，对被控端禁用工具权限做专项归类。
pub fn file_tool_ui_error(raw: &str, allow_file_transfer: bool) -> UiError {
    let forbidden_msg = ui_error::tool_forbidden_ui_error(
        rc_session::TOOL_CHANNEL_FILE,
        ErrorPlatform::Windows,
        None,
    )
    .message;
    let is_forbidden = !allow_file_transfer
        || raw == forbidden_msg
        || raw.contains(codes::TOOL_FORBIDDEN)
        || raw.contains("TOOL_FORBIDDEN")
        || raw.contains("已禁用工具");
    if is_forbidden {
        ui_error::tool_forbidden_ui_error(
            rc_session::TOOL_CHANNEL_FILE,
            ErrorPlatform::Windows,
            Some(raw.to_string()),
        )
    } else {
        ui_error::resolve_ui_error(
            codes::TOOL_FILE_TRANSFER_FAILED,
            ErrorPlatform::Windows,
            &[],
            None,
            Some(raw.to_string()),
        )
    }
}

/// 构造携带结构化错误对象的会话终止事件。
pub fn session_ended_with_error(reason: impl Into<String>, recoverable: bool) -> SessionUpdate {
    let reason = reason.into();
    let ui_error = classify_session_or_signal_error(&reason);
    SessionUpdate::Ended {
        reason,
        recoverable,
        ui_error: Some(ui_error),
    }
}

/// 组装包含标题、详细说明与恢复建议的可读错误文本。
pub fn ui_error_full_text(ui: &UiError) -> String {
    let mut parts = Vec::new();
    let title = ui.title.trim();
    let msg = ui.message.trim();
    let sug = ui.suggestion.trim();
    if !title.is_empty() {
        parts.push(title.to_string());
    }
    if !msg.is_empty() && msg != title {
        parts.push(msg.to_string());
    }
    let head = parts.join("：");
    if sug.is_empty() {
        head
    } else if head.is_empty() {
        sug.to_string()
    } else {
        format!("{head}（{sug}）")
    }
}

/// core 结构化错误 → 界面文案：标题 +（恢复建议）。
pub fn ui_error_text(ui: &UiError) -> String {
    let mut text = ui.title.clone();
    if !ui.suggestion.is_empty() {
        text.push_str(&format!("（{}）", ui.suggestion));
    }
    text
}

/// 认证 / 账号相关错误 → 界面文案（core 错误目录，Windows 平台文案）。
///
/// 服务端在 `message` 里给出的具体原因（账号停用、参数不合法…）不该丢，接在目录文案
/// 后面。401 不接（那是「凭据不对」，服务端没有更多可说的）；「需要先改密码」也不接
/// （恢复建议里已经写清楚了）。
pub fn format_auth_error(err: AuthClientError) -> String {
    let server_message = match &err {
        AuthClientError::Api { message, .. } => Some(message.as_str()),
        _ => None,
    };
    render(err.to_ui_error(ErrorPlatform::Windows), server_message)
}

/// 用户当场输入凭据的请求（登录、修改密码时的当前密码）失败的文案：与 [`format_auth_error`]
/// 一样，只多一条语境——这类请求返回 401 就是「账号或密码错误」。core 按通用规则把 401 归到「未登录或认证失效」，那是已登录
/// 会话失效时的说法，放在登录页上会让人摸不着头脑。
pub fn format_credentials_error(err: AuthClientError) -> String {
    let server_message = match &err {
        AuthClientError::Api { status: 401, .. } => None,
        AuthClientError::Api { message, .. } => Some(message.as_str()),
        _ => None,
    };
    let ui = match &err {
        AuthClientError::Api { status: 401, .. } => ui_error::resolve_ui_error(
            codes::AUTH_INVALID_CREDENTIALS,
            ErrorPlatform::Windows,
            &[],
            Some(401),
            None,
        ),
        _ => err.to_ui_error(ErrorPlatform::Windows),
    };
    render(ui, server_message)
}

/// 「需要 Windows 管理员权限（UAC）」：提权被取消 / 失败时的目录文案。
pub fn uac_required_text() -> String {
    ui_error_text(&ui_error::resolve_ui_error(
        codes::PLATFORM_WINDOWS_UAC_REQUIRED,
        ErrorPlatform::Windows,
        &[],
        None,
        None,
    ))
}

/// 被控服务报的错 → 结构化错误。
///
/// core 已给出明确归类的直接沿用；若为 `None` 或仅落入通用兜底（`SESSION_HOST_NOT_READY` / `COMMON_UNKNOWN`），
/// 优先识别 Windows 专属 DXGI 桌面复制中断，其余委托 `rc_client_core::ui_error::classify_host_error`。
pub fn host_error(message: &str, ui_error: Option<UiError>, platform: ErrorPlatform) -> UiError {
    let is_dxgi = message.to_ascii_lowercase().contains("dxgi");
    if let Some(ui) = ui_error {
        let is_generic_fallback =
            ui.code == codes::SESSION_HOST_NOT_READY || ui.code == codes::COMMON_UNKNOWN;
        if !(is_dxgi && is_generic_fallback) {
            return ui;
        }
    }
    if is_dxgi {
        return ui_error::resolve_ui_error(
            codes::PLATFORM_WINDOWS_DXGI_LOST,
            platform,
            &[],
            None,
            Some(message.to_string()),
        );
    }
    ui_error::classify_host_error(message, platform)
}

fn render(ui: UiError, server_message: Option<&str>) -> String {
    let mut text = ui_error_text(&ui);
    let detail = server_message.map(str::trim).unwrap_or_default();
    let keep = !detail.is_empty()
        && ui.status != Some(401)
        && ui.code != codes::AUTH_PASSWORD_CHANGE_REQUIRED;
    if keep {
        text.push_str(&format!(" 服务端说明：{detail}"));
    }
    text
}

/// 获取本机主机名，避免在 Windows 上回退为 macOS 默认标签。
pub fn local_hostname() -> String {
    for key in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(value) = std::env::var(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "Windows".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_failures_come_from_the_core_catalog() {
        let api = |status: u16, code: &str, message: &str| AuthClientError::Api {
            status,
            code: code.to_string(),
            message: message.to_string(),
        };
        // 登录时 401 = 账号或密码错误（core 的通用说法是「未登录或认证失效」，不适合登录页）
        assert_eq!(
            format_credentials_error(api(401, "unauthorized", "")),
            "账号或密码错误（请核对邮箱地址与密码（注意大小写）后重试；若忘记密码请联系管理员重置。）"
        );
        assert_eq!(
            format_credentials_error(api(403, "password_change_required", "must change")),
            "请先修改初始密码（请立即设置新密码（8–128 字节），修改完成后将自动解锁全部功能。）"
        );
        // 403 其它原因：core 能从服务端的错误码认出具体条目（这里是「设备被禁用」），
        // 服务端说明接在后面
        assert_eq!(
            format_credentials_error(api(403, "device_disabled", "设备已被管理员停用")),
            "设备已被禁用（请联系服务器管理员在设备管理页面重新启用该设备。） 服务端说明：设备已被管理员停用"
        );
        // 认不出的错误码按状态码归类
        assert_eq!(
            format_credentials_error(api(403, "", "区域限制")),
            "无权执行此操作（请确认当前账号角色，或联系服务器管理员授予相应权限。） 服务端说明：区域限制"
        );
        // 限流：目录里现在有这一条（network.rate_limited），不用再自己写文案
        assert_eq!(
            format_credentials_error(api(429, "rate_limited", "")),
            "操作过于频繁（请等待 1 分钟后再重新尝试认证或发起连接。）"
        );
    }

    #[test]
    fn other_requests_keep_the_generic_unauthorized_wording() {
        let expired = AuthClientError::Api {
            status: 401,
            code: "unauthorized".to_string(),
            message: String::new(),
        };
        // 已登录会话里遇到的 401：core 的通用说法是对的
        assert_eq!(
            format_auth_error(expired),
            "未登录或认证失效（请重新登录账号后再执行当前操作。）"
        );
    }

    #[test]
    fn login_state_and_local_errors_use_the_catalog_too() {
        assert_eq!(
            format_auth_error(AuthClientError::ReloginRequired(String::new())),
            "需要重新登录（请点击重新登录以恢复远控与设备同步服务。）"
        );
        assert_eq!(
            format_auth_error(AuthClientError::ReloginRequired("token_reuse".into())),
            "检测到异常令牌重放（请立即重新登录账号，如非本人操作建议尽快修改登录密码。）"
        );
        // 服务端内部错误：目录文案 + 服务端说明
        let internal = AuthClientError::Api {
            status: 500,
            code: "internal".to_string(),
            message: "服务器内部错误".to_string(),
        };
        assert_eq!(
            format_auth_error(internal),
            "服务器内部错误（请稍后重试，如问题持续发生请联系服务器管理员并提供服务端日志。） 服务端说明：服务器内部错误"
        );
        // 没有服务端说明就只有目录文案
        let bad_gateway = AuthClientError::Api {
            status: 502,
            code: "bad_gateway".to_string(),
            message: String::new(),
        };
        assert_eq!(
            format_auth_error(bad_gateway),
            "服务器内部错误（请稍后重试，如问题持续发生请联系服务器管理员并提供服务端日志。）"
        );
        // 本地网络错误：也走目录（带恢复建议），不再用错误自身的英文描述
        assert_eq!(
            format_auth_error(AuthClientError::Network("connection timed out".into())),
            "网络连接超时（请检查当前网络延迟或服务器负载情况，稍后重试。）"
        );
    }

    #[test]
    fn uac_copy_comes_from_the_windows_specific_entry() {
        let text = uac_required_text();
        assert!(
            text.starts_with("需要 Windows 管理员权限（UAC）"),
            "目录里的 Windows 平台标题：{text}"
        );
        assert!(
            text.contains("以管理员身份重新启动"),
            "Windows 平台覆写的恢复建议：{text}"
        );
    }

    #[test]
    fn host_errors_map_dxgi_and_delegate_to_core_classifier() {
        let platform = ErrorPlatform::Windows;
        let dxgi = host_error("DXGI AcquireNextFrame 失败：访问丢失", None, platform);
        assert_eq!(dxgi.code, "platform.windows.dxgi_lost");
        // 即使 core `HostUpdate::error` 预先包装了通用的 SESSION_HOST_NOT_READY，仍应细化为 Windows 专属 DXGI 目录项
        let core_generic_dxgi =
            ui_error::classify_host_error("DXGI AcquireNextFrame 失败：访问丢失", platform);
        assert_eq!(core_generic_dxgi.code, codes::SESSION_HOST_NOT_READY);
        let refined_dxgi = host_error(
            "DXGI AcquireNextFrame 失败：访问丢失",
            Some(core_generic_dxgi),
            platform,
        );
        assert_eq!(refined_dxgi.code, codes::PLATFORM_WINDOWS_DXGI_LOST);
        // Windows 平台的恢复建议：没自动恢复就点重连
        assert!(dxgi.suggestion.contains("重连"), "{}", dxgi.suggestion);
        // 其余被控错误统一走 core `classify_host_error` 目录归类
        let enc = host_error("编码器初始化失败：MFCreateTransform", None, platform);
        assert_eq!(enc.code, codes::CODEC_ENCODER_INIT_FAILED);
        let timeout = host_error("连接超时（timeout）", None, platform);
        assert_eq!(timeout.code, codes::NETWORK_TIMEOUT);
        // 认不出的被控报错由 core 归入 SESSION_HOST_NOT_READY，原始原因留在 detail 里
        let other = host_error("奇怪的失败", None, platform);
        assert_eq!(other.code, codes::SESSION_HOST_NOT_READY);
        assert_eq!(other.detail.as_deref(), Some("奇怪的失败"));
        // core 已经归好类的原样返回
        let given = ui_error::resolve_ui_error(codes::NETWORK_TIMEOUT, platform, &[], None, None);
        assert_eq!(host_error("x", Some(given.clone()), platform), given);
    }

    #[test]
    fn resolves_non_empty_local_hostname() {
        assert!(!local_hostname().trim().is_empty());
    }

    #[test]
    fn pki_cert_missing_and_validation_ui_errors_use_spec_codes() {
        let missing = pki_cert_missing_ui_error("本机设备证书缺失");
        assert_eq!(missing.code, codes::PKI_CERT_MISSING);
        assert!(!ui_error_text(&missing).is_empty());

        let invalid = validation_ui_error("仅支持通过 9 位设备码建立 mTLS 加密连接");
        assert_eq!(invalid.code, codes::VALIDATION_INVALID_INPUT);
        assert!(!ui_error_text(&invalid).is_empty());
    }

    #[test]
    fn legacy_prefs_false_encrypt_deserializes_as_true() {
        let json = r#"{"defaultEncryptConnection": false}"#;
        let prefs: rc_client_core::app_prefs::AppPrefs =
            serde_json::from_str(json).expect("旧版偏好 JSON 必须能反序列化");
        assert!(prefs.default_encrypt_connection);
    }
}
