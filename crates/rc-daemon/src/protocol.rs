//! Session 0 守护服务命名管道 IPC 协议：行分隔 JSON 帧。
//!
//! 请求 `{"op":"ping"}` / `status` / `send-sas` / `stop-daemon` / `standdown` / `resume`，
//! 响应统一 `{"ok":bool,"data":{...}?,"triggered":bool?,"error":string?}`。
//! Session 0 严禁再承接 `SendInput` 注入（由 Session N `desktop-helper` 承担）；
//! 本协议仅保留生命周期控制与唯一须在 Session 0 执行的 `SendSAS(FALSE)`。

use serde::{Deserialize, Serialize};

use crate::security::CallerIdentity;

/// 单帧上限（字节），与客户端共用同一处定义。
pub const MAX_FRAME_BYTES: usize = rc_appcore::daemon_ipc::MAX_FRAME_BYTES;

/// 守护管道名称（LocalSystem 创建，DACL 见 `security`）。
pub const PIPE_NAME: &str = rc_appcore::daemon_ipc::PIPE_NAME;

/// 客户端请求。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum Request {
    /// 存活与版本探测。
    Ping,
    /// 请求向活动控制台会话触发一次安全注意序列（`SendSAS(FALSE)`）。
    SendSas,
    /// 服务状态（版本/运行时长/监管 agent 与 desktop-helper 状态）。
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
}

/// 一条请求对调用方身份的要求。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Privilege {
    /// 本机交互登录的用户（且完整性 `>= Medium`）或服务/管理员。
    Interactive,
    /// 仅放行活跃控制台同目录白名单进程（`rabbitcontrol-win.exe` / `rc-host-agent.exe`）或 `SYSTEM` / 提权 `Administrators`。
    SendSas,
    /// 必须是已提权的管理员（或服务自身）。
    Elevated,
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
        }
    }
}

/// 判定调用方能否执行这条请求。
///
/// `console` 为 `(活动控制台会话号, 该会话登录用户的 SID)`，没有登录桌面时为 `None`。
pub fn authorize(
    request: &Request,
    caller: Option<&CallerIdentity>,
    console: Option<(u32, &[u8])>,
) -> Result<(), String> {
    let Some(caller) = caller else {
        return Err("无法识别调用方".to_string());
    };
    if !caller.at_least_medium {
        return Err("拒绝低完整性/沙盒进程".to_string());
    }
    match request.privilege() {
        Privilege::Interactive => {
            if caller.session_id != 0 || caller.elevated {
                Ok(())
            } else {
                Err("仅限本机交互登录的用户".to_string())
            }
        }
        Privilege::SendSas => {
            if caller.is_system || caller.is_admin {
                return Ok(());
            }
            let Some((session_id, sid)) = console else {
                return Err("当前没有登录的桌面会话".to_string());
            };
            if caller.session_id == session_id && caller.sid == sid && caller.same_dir_allowed {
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
    }
}

/// 服务端响应。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Response {
    /// 是否成功。
    pub ok: bool,
    /// 成功时的载荷（JSON 对象字符串，避免逐字段建模）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    /// `send-sas` 专用：是否实际下发了 `SendSAS`（`false` 表示命中 2 秒防风暴限流）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triggered: Option<bool>,
    /// 失败原因。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Response {
    /// 成功响应。
    pub fn ok_json(data: String) -> Self {
        Self {
            ok: true,
            data: Some(data),
            triggered: None,
            error: None,
        }
    }

    /// `send-sas` 成功响应。
    pub fn ok_sas(triggered: bool) -> Self {
        Self {
            ok: true,
            data: None,
            triggered: Some(triggered),
            error: None,
        }
    }

    /// 失败响应。
    pub fn err(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            data: None,
            triggered: None,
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
