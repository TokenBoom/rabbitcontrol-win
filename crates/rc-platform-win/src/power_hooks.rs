//! Windows 平台远程重启 / 关机钩子实现（拆分独立子模块，保持 `lib.rs` 精简且零 `unsafe`）。

use rc_client_core::platform::{PowerActionCapability, PowerActionKind};

/// 探测本机是否支持响应远程重启 / 关机指令。
///
/// Windows 交互用户与 `LocalSystem`（登录前）进程均具备通过 `SE_SHUTDOWN_NAME` +
/// `InitiateSystemShutdownExW` 执行系统电源操作的原生能力。
pub(crate) fn power_action_capability() -> PowerActionCapability {
    PowerActionCapability::Supported
}

/// 执行系统重启或关机（委托至 `rc-win32core::initiate_system_power_action`）。
pub(crate) fn execute_power_action(
    action: PowerActionKind,
    force: bool,
) -> std::result::Result<(), String> {
    let reboot = matches!(action, PowerActionKind::Reboot);
    rc_win32core::initiate_system_power_action(reboot, force)
}
