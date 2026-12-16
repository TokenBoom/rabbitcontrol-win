//! 与守护服务（`rc-daemon`）通信的客户端：探测、暂停 / 恢复、凭据单点托管与两阶段交还。
//!
//! 协议是行分隔 JSON（`{"op":"..."}`），服务端实现在 `rc-daemon`。管道名与收发
//! 逻辑只在这里定义一份，主界面、后台进程、注入代理都用它。

#[path = "daemon_ipc_types.rs"]
mod types;

pub use types::{
    device_key_sha256_prefix, prelogin_mutex_name, prelogin_pipe_name, prelogin_revoked_event_name,
    BindingState, BindingStatus, ChangePasswordResult, DaemonAuthError, DaemonCertBundle,
    DaemonManagedMarker, DaemonStatusInfo, DaemonVddOpResult, DaemonVddSlot, DaemonVddStatus,
    EnrollBundle, EnrollMode, PreloginControlRequest, PreloginControlResponse, PublicDeviceCert,
    SanitizedAuthSession, ServicePrefs,
};

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use rc_client_core::auth_client::StoredAuthSession;
use serde_json::Value;

use crate::named_pipe::{round_trip, PipeError, MAX_MESSAGE_FRAME_BYTES};

/// 守护服务管道名。
pub const PIPE_NAME: &str = r"\\.\pipe\rabbitcontrol-daemon";
/// 单帧上限（字节），支持 `ERROR_MORE_DATA` 续读至 `512 KiB`。
pub const MAX_FRAME_BYTES: usize = MAX_MESSAGE_FRAME_BYTES;
/// 控制类单次调用超时（毫秒）。
const TIMEOUT_MS: u32 = 3_000;
/// 握手/能力上报路径使用的快速存活探测超时（毫秒，防阻塞主机循环）。
const FAST_PROBE_TIMEOUT_MS: u32 = 300;
/// `send-sas` 专用超时（毫秒，短超时防输入线程长时间阻塞）。
const SEND_SAS_TIMEOUT_MS: u32 = 1_500;
/// 交接类（`prepare-user-takeover`）专用超时（毫秒）。
const HANDOFF_TIMEOUT_MS: u32 = 5_000;
/// `install-update` 专用超时（毫秒，覆盖隔离拷贝、流式 SHA-256 与 PE 版本校验耗时）。
const INSTALL_UPDATE_TIMEOUT_MS: u32 = 15_000;
/// 联网/认证类 IPC 专用超时（毫秒，覆盖单点 RT 刷新、续签证书、改密与远端登出往返）。
pub const AUTH_NETWORK_TIMEOUT_MS: u32 = 25_000;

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

fn parse_data_reply<T: serde::de::DeserializeOwned>(reply: &str) -> Result<T, DaemonAuthError> {
    let parsed: Value = serde_json::from_str(reply)
        .map_err(|err| DaemonAuthError::Other(format!("守护服务响应无法解析：{err}")))?;
    let Some(map) = parsed.as_object() else {
        return Err(DaemonAuthError::Other(
            "守护服务返回了非对象响应".to_string(),
        ));
    };
    if map.get("ok") == Some(&Value::Bool(true)) {
        let raw = map
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| DaemonAuthError::Other("守护服务缺少 data 载荷".to_string()))?;
        return serde_json::from_str::<T>(raw)
            .map_err(|err| DaemonAuthError::Other(format!("守护服务载荷解析失败：{err}")));
    }
    let code = map.get("code").and_then(Value::as_str);
    let msg = map
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("守护服务请求失败");
    Err(DaemonAuthError::from_wire(code, msg))
}

fn call_typed<T: serde::de::DeserializeOwned>(
    frame: &str,
    timeout_ms: u32,
) -> Result<T, DaemonAuthError> {
    match call(frame, timeout_ms) {
        Ok(reply) => parse_data_reply(&reply),
        Err(PipeError::NotFound) => Err(DaemonAuthError::NotRunning),
        Err(PipeError::TimedOut(what)) => {
            Err(DaemonAuthError::Network(format!("守护服务{what}超时")))
        }
        Err(err) => Err(DaemonAuthError::Network(err.to_string())),
    }
}

/// 查询守护服务运行状态（含监管模式与登录前就绪态）。
pub fn status_info() -> Result<DaemonStatusInfo, DaemonAuthError> {
    call_typed(r#"{"op":"status"}"#, TIMEOUT_MS)
}

/// 查询当前调用方视角的守护绑定状态（无敏感字段）。
pub fn binding_status() -> Result<BindingStatus, DaemonAuthError> {
    call_typed(r#"{"op":"binding-status"}"#, TIMEOUT_MS)
}

/// 将本机已登录账号、设备证书与白名单偏好原子纳管至守护服务。
pub fn enroll_service_auth(bundle: &EnrollBundle) -> Result<SanitizedAuthSession, DaemonAuthError> {
    let frame = serde_json::json!({
        "op": "enroll-service-auth",
        "bundle": bundle,
    })
    .to_string();
    call_typed(&frame, AUTH_NETWORK_TIMEOUT_MS)
}

/// 向守护服务单点请求有效短期 `access_token`（`failed_access_token` 非空时触发 401 强刷）。
pub fn ensure_access_token(
    failed_access_token: Option<&str>,
) -> Result<SanitizedAuthSession, DaemonAuthError> {
    let frame = serde_json::json!({
        "op": "ensure-access-token",
        "failed_access_token": failed_access_token,
    })
    .to_string();
    call_typed(&frame, AUTH_NETWORK_TIMEOUT_MS)
}

/// 从守护服务拉取当前公开设备证书、CA 与设备标识（绝不含私钥）。
pub fn get_public_device_cert() -> Result<PublicDeviceCert, DaemonAuthError> {
    call_typed(r#"{"op":"get-public-device-cert"}"#, TIMEOUT_MS)
}

/// 将 6 字段白名单偏好与 `host_enabled` 同步至守护服务（同步更新登录前代理与全局代理）。
pub fn sync_service_prefs(prefs: &ServicePrefs, host_enabled: bool) -> Result<(), DaemonAuthError> {
    let frame = serde_json::json!({
        "op": "sync-service-prefs",
        "prefs": prefs,
        "host_enabled": host_enabled,
    })
    .to_string();
    let _: Value = call_typed(&frame, TIMEOUT_MS)?;
    Ok(())
}

/// 纳管态由守护服务单点执行修改密码并立即续签新设备证书。
pub fn change_password(
    current_password: &str,
    new_password: &str,
) -> Result<ChangePasswordResult, DaemonAuthError> {
    let frame = serde_json::json!({
        "op": "change-password",
        "current_password": current_password,
        "new_password": new_password,
    })
    .to_string();
    call_typed(&frame, AUTH_NETWORK_TIMEOUT_MS)
}

/// 纳管态由守护服务权威刷新设备码（保持同一 TLS 私钥并签发新证）。
pub fn refresh_device_id() -> Result<PublicDeviceCert, DaemonAuthError> {
    call_typed(r#"{"op":"refresh-device-id"}"#, AUTH_NETWORK_TIMEOUT_MS)
}

/// 纳管态由守护服务权威手动续签设备证书。
pub fn renew_device_cert() -> Result<PublicDeviceCert, DaemonAuthError> {
    call_typed(r#"{"op":"renew-device-cert"}"#, AUTH_NETWORK_TIMEOUT_MS)
}

/// 撤销守护服务托管的账号与凭据（`expected_auth_epoch` 用于防止改密前旧踢线误杀新会话）。
pub fn revoke_service_auth(
    notify_remote: bool,
    expected_auth_epoch: Option<u64>,
) -> Result<(), DaemonAuthError> {
    let frame = serde_json::json!({
        "op": "revoke-service-auth",
        "notify_remote": notify_remote,
        "expected_auth_epoch": expected_auth_epoch,
    })
    .to_string();
    let _: Value = call_typed(&frame, AUTH_NETWORK_TIMEOUT_MS)?;
    Ok(())
}

/// 两阶段停服交还 Phase 1：开启 120s 冻结窗暂停全部远端刷新，返回当前活跃会话供用户态写盘暂存。
pub fn begin_handoff_to_user() -> Result<StoredAuthSession, DaemonAuthError> {
    call_typed(r#"{"op":"begin-handoff-to-user"}"#, AUTH_NETWORK_TIMEOUT_MS)
}

/// 两阶段停服交还回滚：UAC 取消或停服失败时解除冻结窗并恢复守护维护线程。
pub fn abort_handoff_resume() -> Result<(), DaemonAuthError> {
    let _: Value = call_typed(r#"{"op":"abort-handoff-resume"}"#, TIMEOUT_MS)?;
    Ok(())
}

/// 请求守护服务确认登录前代理已彻底退出并催促用户态代理就绪。
pub fn prepare_user_takeover() -> Result<(), DaemonAuthError> {
    let _: Value = call_typed(r#"{"op":"prepare-user-takeover"}"#, HANDOFF_TIMEOUT_MS)?;
    Ok(())
}

/// 守护服务虚拟显示器状态探测超时（毫秒；高于守护侧冷启动 SetupAPI + 1000ms 版本 IOCTL 探测）。
const VDD_STATUS_TIMEOUT_MS: u32 = 2_500;
/// 守护服务虚拟显示器插拔操作超时（毫秒；高于驱动 3s ADD + 0.8s UPDATE + 排队耗时，杜绝超时遗留幽灵槽位）。
const VDD_OP_TIMEOUT_MS: u32 = 8_000;
/// 守护服务虚拟显示器驱动安装/卸载超时（毫秒；严格大于服务端 55s 总 deadline）。
const VDD_DRIVER_SETUP_TIMEOUT_MS: u32 = 70_000;

static LEGACY_VDD_DAEMON_WARNED: AtomicBool = AtomicBool::new(false);

/// 查询守护服务 `vdd-status` 的结构化单次探测结果（无全局侧信道，消除跨 op 污染与 TOCTOU）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VddProbeOutcome {
    /// 守护服务正常返回虚拟显示器状态快照。
    Status(DaemonVddStatus),
    /// 守护服务未运行（可便携回退本地直连）。
    NotRunning,
    /// 已运行的旧版守护服务尚不支持 `vdd-status` 协议（不含 `DaemonVddManager`，可安全回退本地直连并提示升级服务）。
    LegacyUnsupported,
    /// 新版守护服务运行中，但通信超时或异目录鉴权拒绝（严禁绕过单点仲裁回退本地）。
    Error(String),
}

/// 严格按具体 `op` 判定错误是否属于旧版 `rc-daemon` 不认识该 `vdd-*` 请求变体。
///
/// 绝不匹配 `DaemonAuthError::Denied`（异目录鉴权拒绝）或 `DaemonAuthError::Network`（管道超时/繁忙），
/// 严守 P1-4 单点仲裁不变量，防止绕过新版守护服务产生 Parsec VDD 双心跳冲突。
pub(crate) fn is_unsupported_vdd_op_error(err: &DaemonAuthError, op: &str) -> bool {
    let DaemonAuthError::Other(msg) = err else {
        return false;
    };
    let needle = format!("unknown variant `{}`", op.to_ascii_lowercase());
    msg.to_ascii_lowercase().contains(&needle)
}

fn warn_legacy_vdd_daemon_once(op: &str) {
    if !LEGACY_VDD_DAEMON_WARNED.swap(true, Ordering::AcqRel) {
        tracing::warn!(
            "[daemon-ipc] 已安装的后台守护服务版本较旧，不支持 {op}，将安全回退本地驱动路径；请升级或重启后台服务以启用 SYSTEM 单点托管"
        );
    }
}

pub(crate) fn map_vdd_status_outcome(
    res: Result<DaemonVddStatus, DaemonAuthError>,
) -> VddProbeOutcome {
    match res {
        Ok(status) => VddProbeOutcome::Status(status),
        Err(DaemonAuthError::NotRunning) => VddProbeOutcome::NotRunning,
        Err(err) if is_unsupported_vdd_op_error(&err, "vdd-status") => {
            warn_legacy_vdd_daemon_once("vdd-status");
            VddProbeOutcome::LegacyUnsupported
        }
        Err(err) => {
            tracing::debug!("[daemon-ipc] vdd-status 失败：{err}");
            VddProbeOutcome::Error(err.to_string())
        }
    }
}

pub(crate) fn map_vdd_slot_op_result<T>(
    op: &str,
    res: Result<T, DaemonAuthError>,
) -> Option<Result<T, String>> {
    match res {
        Ok(val) => Some(Ok(val)),
        Err(DaemonAuthError::NotRunning) => None,
        Err(err) if is_unsupported_vdd_op_error(&err, op) => {
            warn_legacy_vdd_daemon_once(op);
            None
        }
        Err(err) => {
            tracing::debug!("[daemon-ipc] {op} 失败：{err}");
            Some(Err(err.to_string()))
        }
    }
}

pub(crate) fn map_vdd_driver_setup_result<T>(
    op: &str,
    res: Result<T, DaemonAuthError>,
) -> Option<Result<T, String>> {
    match res {
        Ok(val) => Some(Ok(val)),
        Err(DaemonAuthError::NotRunning) => None,
        Err(err) if is_unsupported_vdd_op_error(&err, op) => Some(Err(
            "已安装的后台守护服务版本较旧，暂不支持通过服务自动安装/卸载虚拟显示器驱动；请升级或重启后台服务后再试"
                .to_string(),
        )),
        Err(err) => {
            tracing::debug!("[daemon-ipc] {op} 失败：{err}");
            Some(Err(err.to_string()))
        }
    }
}

/// 查询守护服务侧托管的虚拟显示器驱动状态（结构化返回值，精确区分未运行、旧版不支持与瞬态/鉴权错误）。
pub fn vdd_status_outcome() -> VddProbeOutcome {
    map_vdd_status_outcome(call_typed::<DaemonVddStatus>(
        r#"{"op":"vdd-status"}"#,
        VDD_STATUS_TIMEOUT_MS,
    ))
}

/// 查询守护服务侧托管的虚拟显示器驱动状态；仅当守护服务未运行或旧版不支持 `vdd-status` 时返回 `None`。
pub fn vdd_status() -> Option<Result<DaemonVddStatus, String>> {
    match vdd_status_outcome() {
        VddProbeOutcome::Status(status) => Some(Ok(status)),
        VddProbeOutcome::NotRunning | VddProbeOutcome::LegacyUnsupported => None,
        VddProbeOutcome::Error(err) => Some(Err(err)),
    }
}

/// 请求守护服务单点分配并插入一个虚拟显示器槽位；守护服务未运行或旧版不支持 `vdd-plug-slot` 时返回 `None`。
pub fn vdd_plug_slot() -> Option<Result<DaemonVddSlot, String>> {
    map_vdd_slot_op_result(
        "vdd-plug-slot",
        call_typed::<DaemonVddSlot>(r#"{"op":"vdd-plug-slot"}"#, VDD_OP_TIMEOUT_MS),
    )
}

/// 请求守护服务拔除归属本进程的指定虚拟显示器槽位；守护服务未运行或旧版不支持时返回 `None`。
pub fn vdd_unplug_slot(slot: u32) -> Option<Result<(), String>> {
    let frame = serde_json::json!({
        "op": "vdd-unplug-slot",
        "slot": slot,
    })
    .to_string();
    map_vdd_slot_op_result(
        "vdd-unplug-slot",
        call_typed::<Value>(&frame, VDD_OP_TIMEOUT_MS).map(|_| ()),
    )
}

/// 请求守护服务批量拔除归属本进程的全部虚拟显示器槽位；守护服务未运行或旧版不支持时返回 `None`。
pub fn vdd_unplug_all_owned() -> Option<Result<(), String>> {
    map_vdd_slot_op_result(
        "vdd-unplug-all-owned",
        call_typed::<Value>(r#"{"op":"vdd-unplug-all-owned"}"#, VDD_OP_TIMEOUT_MS).map(|_| ()),
    )
}

/// 请求守护服务隔离拷贝、复核 SHA-256 与 Authenticode 签名并安装官方 Parsec VDD 驱动；
/// 仅当守护服务未运行时返回 `None` 走便携 UAC 路径；若运行中守护服务版本较旧不支持该指令则返回明确错误，
/// 杜绝绕过在跑守护句柄或旧版 `rc-daemon.exe` 未知子命令假成功。
pub fn vdd_install_driver(installer_path: &Path) -> Option<Result<DaemonVddOpResult, String>> {
    let frame = serde_json::json!({
        "op": "vdd-install-driver",
        "installer_path": installer_path.to_string_lossy(),
    })
    .to_string();
    map_vdd_driver_setup_result(
        "vdd-install-driver",
        call_typed::<DaemonVddOpResult>(&frame, VDD_DRIVER_SETUP_TIMEOUT_MS),
    )
}

/// 请求守护服务清空全部虚拟屏槽位并彻底卸载 Parsec VDD 驱动；
/// 仅当守护服务未运行时返回 `None` 走便携 UAC 路径；旧版在跑守护服务不支持时显式报错拒绝回退。
pub fn vdd_uninstall_driver() -> Option<Result<DaemonVddOpResult, String>> {
    map_vdd_driver_setup_result(
        "vdd-uninstall-driver",
        call_typed::<DaemonVddOpResult>(
            r#"{"op":"vdd-uninstall-driver"}"#,
            VDD_DRIVER_SETUP_TIMEOUT_MS,
        ),
    )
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
