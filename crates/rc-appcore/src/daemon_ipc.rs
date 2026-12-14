//! 与守护服务（`rc-daemon`）通信的客户端：探测、请求暂停 / 恢复拉起后台进程。
//!
//! 协议是行分隔 JSON（`{"op":"..."}`），服务端实现在 `rc-daemon`。管道名与收发
//! 逻辑只在这里定义一份，主界面、后台进程、注入代理都用它。

use std::path::Path;

use serde_json::Value;

use crate::named_pipe::{round_trip, PipeError};

/// 守护服务管道名。
pub const PIPE_NAME: &str = r"\\.\pipe\rabbitcontrol-daemon";
/// 单帧上限（字节），与服务端一致。
pub const MAX_FRAME_BYTES: usize = 16 * 1024;
/// 单次调用超时（毫秒）。
const TIMEOUT_MS: u32 = 3_000;
/// 握手/能力上报路径使用的快速存活探测超时（毫秒，防阻塞主机循环）。
const FAST_PROBE_TIMEOUT_MS: u32 = 300;
/// `send-sas` 专用超时（毫秒，短超时防输入线程长时间阻塞）。
const SEND_SAS_TIMEOUT_MS: u32 = 1_500;
/// `install-update` 专用超时（毫秒，覆盖隔离拷贝、流式 SHA-256 与 PE 版本校验耗时）。
const INSTALL_UPDATE_TIMEOUT_MS: u32 = 15_000;

/// 原样发一帧、收一帧（服务端会去掉结尾换行）。
pub fn call(frame: &str, timeout_ms: u32) -> Result<String, PipeError> {
    round_trip(PIPE_NAME, frame, MAX_FRAME_BYTES, timeout_ms)
}

/// 守护服务是否在运行（未安装、未启动或没有响应都算「不在」）。
pub fn reachable() -> bool {
    call(r#"{"op":"ping"}"#, TIMEOUT_MS).is_ok()
}

/// 快速探测守护服务是否可达（300ms 短超时，供主机握手上报 `service_installed`/`update_capable` 使用）。
pub fn reachable_fast() -> bool {
    call(r#"{"op":"ping"}"#, FAST_PROBE_TIMEOUT_MS).is_ok()
}

/// 请守护服务不要再拉起后台进程（用户主动退出后）。服务不在时无需通知。
pub fn standdown() -> Result<(), String> {
    simple_op("standdown")
}

/// 撤销 [`standdown`]：打开主界面时调用，后台进程恢复开机 / 登录自启。
pub fn resume() -> Result<(), String> {
    simple_op("resume")
}

/// 请求 Session 0 守护服务向当前活跃控制台会话触发一次安全注意序列（`SendSAS(FALSE)`）。
///
/// 返回 `Ok(true)` 表示已下发 `SendSAS`；返回 `Ok(false)` 表示命中服务端 2 秒防风暴限流；
/// 服务未运行或鉴权拒绝时返回 `Err`。
pub fn send_sas() -> Result<bool, String> {
    match call(r#"{"op":"send-sas"}"#, SEND_SAS_TIMEOUT_MS) {
        Ok(reply) => parse_send_sas_reply(&reply),
        Err(PipeError::NotFound) => Err("守护服务未运行，无法发送 Ctrl+Alt+Del".to_string()),
        Err(err) => Err(err.to_string()),
    }
}

/// 解析守护服务对 `{"op":"send-sas"}` 的 JSON 响应帧。
///
/// 返回 `Ok(true)` 表示已触发 `SendSAS`，`Ok(false)` 表示命中服务端防风暴限流，`Err` 表示拒绝或格式异常。
pub fn parse_send_sas_reply(reply: &str) -> Result<bool, String> {
    let parsed: Value =
        serde_json::from_str(reply).map_err(|err| format!("守护服务响应无法解析：{err}"))?;
    let Some(map) = parsed.as_object() else {
        return Err(format!("守护服务返回了意外的内容：{parsed}"));
    };
    if map.get("ok") == Some(&Value::Bool(true)) {
        let triggered = map
            .get("triggered")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        return Ok(triggered);
    }
    if let Some(reason) = map.get("error").and_then(Value::as_str) {
        return Err(reason.to_string());
    }
    Err(format!("守护服务拒绝触发 Ctrl+Alt+Del：{parsed}"))
}

/// 请求 Session 0 守护服务隔离拷贝、复核 SHA-256 与 PE 版本后静默启动远程更新安装程序。
pub fn install_update(
    package_path: &Path,
    expected_sha256: &str,
    target_version: &str,
) -> Result<(), String> {
    let frame = serde_json::json!({
        "op": "install-update",
        "package_path": package_path.to_string_lossy(),
        "expected_sha256": expected_sha256,
        "target_version": target_version,
    })
    .to_string();
    match call(&frame, INSTALL_UPDATE_TIMEOUT_MS) {
        Ok(reply) => parse_install_update_reply(&reply),
        Err(PipeError::NotFound) => Err("守护服务未运行，无法执行免 UAC 静默更新".to_string()),
        Err(err) => Err(format!("向守护服务派发远程更新失败：{err}")),
    }
}

/// 解析守护服务对 `{"op":"install-update", ...}` 的 JSON 响应帧。
pub fn parse_install_update_reply(reply: &str) -> Result<(), String> {
    let parsed: Value =
        serde_json::from_str(reply).map_err(|err| format!("守护服务响应无法解析：{err}"))?;
    let Some(map) = parsed.as_object() else {
        return Err(format!("守护服务返回了意外的内容：{parsed}"));
    };
    if map.get("ok") == Some(&Value::Bool(true)) {
        return Ok(());
    }
    if let Some(reason) = map.get("error").and_then(Value::as_str) {
        return Err(reason.to_string());
    }
    Err(format!("守护服务拒绝执行远程更新：{parsed}"))
}

fn simple_op(op: &str) -> Result<(), String> {
    let frame = serde_json::json!({ "op": op }).to_string();
    match call(&frame, TIMEOUT_MS) {
        Ok(reply) => {
            let parsed: Result<Value, _> = serde_json::from_str(&reply);
            match parsed {
                Ok(Value::Object(ref map)) if map.get("ok") == Some(&Value::Bool(true)) => Ok(()),
                Ok(other) => Err(format!("守护服务返回了意外的内容：{other}")),
                Err(err) => Err(format!("守护服务响应无法解析：{err}")),
            }
        }
        // 服务没在运行：本来就没有东西会拉起后台进程，视为成功
        Err(PipeError::NotFound) => Ok(()),
        Err(err) => Err(err.to_string()),
    }
}

#[cfg(test)]
#[path = "daemon_ipc_tests.rs"]
mod extra_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_end_up_as_line_delimited_json() {
        let frame = serde_json::json!({ "op": "standdown" }).to_string();
        assert_eq!(frame, r#"{"op":"standdown"}"#);
    }

    #[test]
    fn an_absent_daemon_is_not_an_error_for_standdown() {
        // 本机不一定装了守护服务：两种结果都要「有定义」——要么成功，要么给出可读原因
        if let Err(err) = standdown() {
            assert!(!err.is_empty());
        }
    }
}
