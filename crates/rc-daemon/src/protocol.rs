//! Session 0 守护服务命名管道 IPC 协议：行分隔 JSON 帧（自定义脱敏 `Debug`）。
//!
//! 覆盖基础运维控制（`ping` / `status` / `send-sas` / `stop-daemon` / `standdown` / `resume` /
//! `install-update`）与 12 项凭据单点托管/两阶段交还业务操作。
//! `Request` 与 `Response` 均实现自定义脱敏 `Debug`，严禁在日志中打印密码、令牌或私钥载荷。

use std::fmt;

use rc_appcore::daemon_ipc::{EnrollBundle, ServicePrefs};
use serde::{Deserialize, Serialize};

use crate::security::CallerIdentity;

/// 单帧上限（字节，支持 `ERROR_MORE_DATA` 续读至 `512 KiB`）。
pub const MAX_FRAME_BYTES: usize = rc_appcore::daemon_ipc::MAX_FRAME_BYTES;

/// 守护管道名称（LocalSystem 创建，DACL 见 `security`）。
pub const PIPE_NAME: &str = rc_appcore::daemon_ipc::PIPE_NAME;

/// 客户端请求（自定义脱敏 `Debug` 仅输出操作名）。
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum Request {
    /// 存活与版本探测。
    Ping,
    /// 请求向活动控制台会话触发一次安全注意序列（`SendSAS(FALSE)`）。
    SendSas,
    /// 服务状态（版本/运行时长/监管模式/登录前就绪态）。
    Status,
    /// 请求服务停止（服务控制管理器之外的软停通道）。
    StopDaemon,
    /// 暂停拉起后台进程与桌面辅助器（用户从托盘主动退出后；主界面打开时 `resume`）。
    Standdown,
    /// 恢复拉起后台进程与桌面辅助器。
    Resume,
    /// 请求守护服务隔离复核并静默安装远程更新包（仅放行同目录受控进程或管理员）。
    InstallUpdate {
        /// 待安装的 `.exe` 路径。
        package_path: String,
        /// 64 位 SHA-256 预期校验摘要。
        expected_sha256: String,
        /// 声明的目标版本号（须与 PE 版本一致且严格高于当前运行版本）。
        target_version: String,
    },
    /// 1. 查询调用方视角的守护绑定状态（无敏感字段）。
    BindingStatus,
    /// 2. 将本机已登录账号、设备证书与白名单偏好原子纳管至守护服务。
    EnrollServiceAuth {
        /// 完整纳管载荷。
        bundle: Box<EnrollBundle>,
    },
    /// 3. 单点请求有效短期 `access_token`（永不返回 `refresh_token`）。
    EnsureAccessToken {
        /// 上一次遭服务端拒绝 401 的旧 `access_token`（非空时触发单点刷新）。
        #[serde(default)]
        failed_access_token: Option<String>,
    },
    /// 4. 拉取公开设备证书、CA 与设备标识（绝不含私钥）。
    GetPublicDeviceCert,
    /// 5. 同步 6 字段白名单偏好与 `host_enabled`。
    SyncServicePrefs {
        /// 6 字段白名单偏好。
        prefs: ServicePrefs,
        /// 是否允许被控。
        host_enabled: bool,
    },
    /// 6. 纳管态单点修改密码并立即续签全新设备证书。
    ChangePassword {
        /// 当前密码。
        current_password: String,
        /// 新密码。
        new_password: String,
    },
    /// 7. 纳管态权威刷新设备码并重签设备证书。
    RefreshDeviceId,
    /// 8. 纳管态权威手动续签设备证书。
    RenewDeviceCert,
    /// 9. 撤销守护托管凭据（支持 `expected_auth_epoch` 防止改密前旧踢线误杀新会话）。
    RevokeServiceAuth {
        /// 是否尽最大努力通知服务端远端登出。
        #[serde(default)]
        notify_remote: bool,
        /// 终态踢线触发时必填：仅与当前 `auth_epoch` 匹配才撤销。
        #[serde(default)]
        expected_auth_epoch: Option<u64>,
    },
    /// 10. 两阶段停服交还 Phase 1：开启 120s 冻结窗并返回活跃会话供用户态写盘暂存。
    BeginHandoffToUser,
    /// 11. 两阶段停服交还回滚：解除冻结窗并恢复守护维护。
    AbortHandoffResume,
    /// 12. 催促登录前代理退出并立即拉起用户态代理。
    PrepareUserTakeover,
    /// 13. 查询守护服务托管的虚拟显示器驱动状态与活跃槽位数。
    VddStatus,
    /// 14. 申请守护服务为当前受控进程插入一个虚拟显示器槽位。
    VddPlugSlot,
    /// 15. 拔除当前受控进程拥有的指定虚拟显示器槽位。
    VddUnplugSlot {
        /// 驱动内部虚拟显示器槽位号。
        slot: u32,
    },
    /// 16. 拔除当前受控进程名下全部虚拟显示器槽位。
    VddUnplugAllOwned,
    /// 17. 在被控端用户显式确认后，隔离复核并安装官方 Parsec VDD 驱动（仅限同目录主界面 `rabbitcontrol-win.exe`）。
    VddInstallDriver {
        /// 主界面下载并预检后的安装包绝对路径。
        installer_path: String,
    },
    /// 18. 在被控端用户显式确认后，清空全部虚拟屏并彻底卸载 Parsec VDD 驱动（仅限同目录主界面 `rabbitcontrol-win.exe`）。
    VddUninstallDriver,
}

impl Request {
    /// 返回稳定操作名（供脱敏日志使用，严禁打印参数内容）。
    pub fn op_name(&self) -> &'static str {
        match self {
            Request::Ping => "ping",
            Request::SendSas => "send-sas",
            Request::Status => "status",
            Request::StopDaemon => "stop-daemon",
            Request::Standdown => "standdown",
            Request::Resume => "resume",
            Request::InstallUpdate { .. } => "install-update",
            Request::BindingStatus => "binding-status",
            Request::EnrollServiceAuth { .. } => "enroll-service-auth",
            Request::EnsureAccessToken { .. } => "ensure-access-token",
            Request::GetPublicDeviceCert => "get-public-device-cert",
            Request::SyncServicePrefs { .. } => "sync-service-prefs",
            Request::ChangePassword { .. } => "change-password",
            Request::RefreshDeviceId => "refresh-device-id",
            Request::RenewDeviceCert => "renew-device-cert",
            Request::RevokeServiceAuth { .. } => "revoke-service-auth",
            Request::BeginHandoffToUser => "begin-handoff-to-user",
            Request::AbortHandoffResume => "abort-handoff-resume",
            Request::PrepareUserTakeover => "prepare-user-takeover",
            Request::VddStatus => "vdd-status",
            Request::VddPlugSlot => "vdd-plug-slot",
            Request::VddUnplugSlot { .. } => "vdd-unplug-slot",
            Request::VddUnplugAllOwned => "vdd-unplug-all-owned",
            Request::VddInstallDriver { .. } => "vdd-install-driver",
            Request::VddUninstallDriver => "vdd-uninstall-driver",
        }
    }
}

impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Request({})", self.op_name())
    }
}

/// 一条请求对调用方身份的要求。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Privilege {
    /// 本机交互登录的用户（且完整性 `>= Medium`）或服务/管理员（兼容 `rc-daemon.exe setup/status` 自检）。
    Interactive,
    /// 仅放行活跃控制台同目录白名单进程（`rabbitcontrol-win.exe` / `rc-host-agent.exe`）或 `SYSTEM` / 提权 `Administrators`。
    SendSas,
    /// 必须是已提权的管理员（或服务自身）。
    Elevated,
    /// 同目录受控进程 + 交互用户或 `SYSTEM`（`binding-status`）。
    SameDirInteractiveOrSystem,
    /// 同目录受控进程 + 活跃控制台登录用户（`enroll-service-auth`）。
    SameDirActiveConsole,
    /// 同目录受控进程 + `SYSTEM` 或当前绑定 `owner_sid`（`ensure-access-token` / `get-public-device-cert`）。
    SameDirSystemOrOwner,
    /// 同目录受控进程 + 当前绑定 `owner_sid`（偏好/改密/刷新码/续签）。
    SameDirOwnerOnly,
    /// 同目录受控进程 + `owner_sid` 或提权管理员（`revoke-service-auth`；未绑定态幂等放行同目录交互用户）。
    SameDirOwnerOrAdmin,
    /// 同目录受控进程（含最小权限 `rcctl.exe`）+ 交互用户或 `SYSTEM`（仅用于 `binding-status`）。
    SameDirInteractiveOrCtl,
    /// 同目录受控进程 + 活跃控制台用户且为当前绑定 `owner_sid`（`begin-handoff-to-user` / `abort-handoff-resume`）。
    SameDirActiveConsoleOwner,
    /// 同目录受控进程 + `owner_sid`（含 RDP 同用户；未绑定态放行交互用户以支持平滑交接）。
    SameDirOwnerOrUnboundInteractive,
    /// 仅限同目录主界面（`rabbitcontrol-win.exe`，严格排除 `rc-host-agent.exe`）+ 活跃控制台用户或提权管理员。
    SameDirGuiInteractive,
}

impl Request {
    /// 这条请求要求的身份。
    pub fn privilege(&self) -> Privilege {
        match self {
            Request::Ping | Request::Status | Request::Standdown | Request::Resume => {
                Privilege::Interactive
            }
            Request::SendSas | Request::InstallUpdate { .. } => Privilege::SendSas,
            Request::StopDaemon => Privilege::Elevated,
            Request::BindingStatus => Privilege::SameDirInteractiveOrCtl,
            Request::VddStatus
            | Request::VddPlugSlot
            | Request::VddUnplugSlot { .. }
            | Request::VddUnplugAllOwned => Privilege::SameDirInteractiveOrSystem,
            Request::EnrollServiceAuth { .. } => Privilege::SameDirActiveConsole,
            Request::EnsureAccessToken { .. } | Request::GetPublicDeviceCert => {
                Privilege::SameDirSystemOrOwner
            }
            Request::SyncServicePrefs { .. }
            | Request::ChangePassword { .. }
            | Request::RefreshDeviceId
            | Request::RenewDeviceCert => Privilege::SameDirOwnerOnly,
            Request::RevokeServiceAuth { .. } => Privilege::SameDirOwnerOrAdmin,
            Request::BeginHandoffToUser | Request::AbortHandoffResume => {
                Privilege::SameDirActiveConsoleOwner
            }
            Request::PrepareUserTakeover => Privilege::SameDirOwnerOrUnboundInteractive,
            Request::VddInstallDriver { .. } | Request::VddUninstallDriver => {
                Privilege::SameDirGuiInteractive
            }
        }
    }
}

/// 判定调用方能否执行这条请求（带可选绑定 `owner_sid` 校验）。
///
/// - `console` 为 `(活动控制台会话号, 该会话登录用户的 SID)`，没有登录桌面时为 `None`；
/// - `owner_sid` 为当前守护服务绑定的 Windows 用户 SID 原始字节（未绑定时为 `None`）。
pub fn authorize_with_owner(
    request: &Request,
    caller: Option<&CallerIdentity>,
    console: Option<(u32, &[u8])>,
    owner_sid: Option<&[u8]>,
) -> Result<(), String> {
    let Some(caller) = caller else {
        return Err("无法识别调用方".to_string());
    };
    if !caller.at_least_medium {
        return Err("拒绝低完整性/沙盒进程".to_string());
    }
    let is_owner = owner_sid.is_some_and(|owner| !owner.is_empty() && caller.sid == owner);
    let is_active_console = console
        .is_some_and(|(session_id, sid)| caller.session_id == session_id && caller.sid == sid);

    match request.privilege() {
        Privilege::Interactive => {
            if caller.session_id != 0 || caller.elevated || caller.same_dir_daemon {
                Ok(())
            } else {
                Err("仅限本机交互登录的用户".to_string())
            }
        }
        Privilege::SendSas => {
            if caller.is_system || caller.is_admin {
                return Ok(());
            }
            if console.is_none() {
                return Err("当前没有登录的桌面会话".to_string());
            }
            if is_active_console && caller.same_dir_allowed {
                Ok(())
            } else {
                Err("仅限当前桌面会话的同目录受控进程或管理员触发 Ctrl+Alt+Del".to_string())
            }
        }
        Privilege::Elevated => {
            if caller.is_system || caller.is_admin || caller.elevated {
                Ok(())
            } else {
                Err("需要管理员权限".to_string())
            }
        }
        Privilege::SameDirInteractiveOrCtl => {
            if !caller.same_dir_allowed && !caller.same_dir_ctl {
                return Err("仅限同目录受控进程访问守护认证接口".to_string());
            }
            if caller.is_system || caller.session_id != 0 {
                Ok(())
            } else {
                Err("仅限交互用户或登录前代理查询绑定状态".to_string())
            }
        }
        Privilege::SameDirInteractiveOrSystem => {
            if !caller.same_dir_allowed {
                return Err("仅限同目录受控进程访问守护认证接口".to_string());
            }
            if caller.is_system || caller.session_id != 0 {
                Ok(())
            } else {
                Err("仅限交互用户或登录前代理查询绑定状态".to_string())
            }
        }
        Privilege::SameDirActiveConsole => {
            if !caller.same_dir_allowed {
                return Err("仅限同目录受控进程执行凭据纳管".to_string());
            }
            if is_active_console {
                Ok(())
            } else {
                Err("仅限当前活跃控制台登录用户纳管后台凭据".to_string())
            }
        }
        Privilege::SameDirSystemOrOwner => {
            if !caller.same_dir_allowed && !caller.same_dir_ctl {
                return Err("仅限同目录受控进程访问守护凭据接口".to_string());
            }
            if caller.is_system || is_owner {
                Ok(())
            } else {
                Err("仅限绑定用户本人或登录前代理访问该接口".to_string())
            }
        }
        Privilege::SameDirOwnerOnly => {
            if !caller.same_dir_allowed {
                return Err("仅限同目录受控进程修改守护托管状态".to_string());
            }
            if is_owner {
                Ok(())
            } else {
                Err("仅限当前绑定用户本人执行该操作".to_string())
            }
        }
        Privilege::SameDirOwnerOrAdmin => {
            if !caller.same_dir_allowed {
                return Err("仅限同目录受控进程撤销守护托管凭据".to_string());
            }
            if owner_sid.is_none() {
                if caller.session_id != 0 || caller.is_admin || caller.is_system {
                    return Ok(());
                }
                return Err("仅限交互用户或管理员执行撤权".to_string());
            }
            if is_owner || caller.is_admin {
                Ok(())
            } else {
                Err("仅限当前绑定用户本人或提权管理员撤销后台绑定".to_string())
            }
        }
        Privilege::SameDirActiveConsoleOwner => {
            if !caller.same_dir_allowed {
                return Err("仅限同目录受控进程执行停服交还".to_string());
            }
            if is_active_console && is_owner {
                Ok(())
            } else {
                Err("仅限活跃控制台上的当前绑定用户执行停服交还".to_string())
            }
        }
        Privilege::SameDirOwnerOrUnboundInteractive => {
            if !caller.same_dir_allowed {
                return Err("仅限同目录受控进程请求用户态交接".to_string());
            }
            if is_owner || (owner_sid.is_none() && caller.session_id != 0) {
                Ok(())
            } else {
                Err("仅限当前绑定用户请求用户态代理交接".to_string())
            }
        }
        Privilege::SameDirGuiInteractive => {
            if !caller.same_dir_gui {
                return Err(
                    "仅限本机主界面（rabbitcontrol-win.exe）在用户显式确认后安装或卸载虚拟显示器驱动"
                        .to_string(),
                );
            }
            if is_active_console || caller.is_admin {
                Ok(())
            } else {
                Err(
                    "仅限当前活跃控制台登录用户或提权管理员通过本机主界面执行虚拟显示器驱动操作"
                        .to_string(),
                )
            }
        }
    }
}

/// 兼容旧签名的鉴权入口（无绑定 `owner_sid` 场景）。
#[allow(dead_code)]
pub fn authorize(
    request: &Request,
    caller: Option<&CallerIdentity>,
    console: Option<(u32, &[u8])>,
) -> Result<(), String> {
    authorize_with_owner(request, caller, console, None)
}

/// 服务端响应（自定义脱敏 `Debug`，严禁打印 `data` 明文）。
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Response {
    /// 是否成功。
    pub ok: bool,
    /// 成功时的载荷（JSON 字符串）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    /// `send-sas` 专用：是否实际下发了 `SendSAS`（`false` 表示命中 2 秒防风暴限流）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triggered: Option<bool>,
    /// 失败时的结构化错误码（供客户端精确区分 `handoff_in_progress`/`stopping`/`relogin_required`/`network`/`denied`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// 失败原因。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Response")
            .field("ok", &self.ok)
            .field("has_data", &self.data.is_some())
            .field("triggered", &self.triggered)
            .field("code", &self.code)
            .field("error", &self.error)
            .finish()
    }
}

impl Response {
    /// 成功响应。
    pub fn ok_json(data: String) -> Self {
        Self {
            ok: true,
            data: Some(data),
            triggered: None,
            code: None,
            error: None,
        }
    }

    /// 序列化任意类型作为成功载荷返回。
    pub fn ok_value<T: Serialize>(value: &T) -> Self {
        match serde_json::to_string(value) {
            Ok(json) => Self::ok_json(json),
            Err(err) => Self::err(format!("响应载荷序列化失败：{err}")),
        }
    }

    /// `send-sas` 成功响应。
    pub fn ok_sas(triggered: bool) -> Self {
        Self {
            ok: true,
            data: None,
            triggered: Some(triggered),
            code: None,
            error: None,
        }
    }

    /// 失败响应。
    pub fn err(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            data: None,
            triggered: None,
            code: None,
            error: Some(message.into()),
        }
    }

    /// 带结构化错误码的失败响应。
    pub fn err_coded(code: Option<&str>, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            data: None,
            triggered: None,
            code: code.map(str::to_string),
            error: Some(message.into()),
        }
    }
}

/// 解析一帧请求（`#[serde(tag)]` + kebab-case：`{"op":"status"}`）。
pub fn parse_request(frame: &str) -> Result<Request, String> {
    serde_json::from_str(frame).map_err(|e| format!("请求解析失败：{e}"))
}

/// 序列化响应为单行帧（不含换行符）。
pub fn render_response(response: &Response) -> String {
    serde_json::to_string(response)
        .unwrap_or_else(|_| r#"{"ok":false,"error":"响应序列化失败"}"#.to_string())
}

#[cfg(test)]
#[path = "protocol_tests.rs"]
mod tests;
