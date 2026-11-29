//! 后台进程的诊断日志：事件经 `tracing` 写进 `logs\agent.log`（见 `rc_appcore::app_log`），
//! 没有控制台也看得到；开关、级别、保留时间跟着设置页「日志」走。
//!
//! 各处用的 [`diag_log!`] 宏不变：记的都是关键事件，统一是「信息」级，日志里带着发出它的
//! 模块名。太琐碎的（比如每条管道请求）直接用 `tracing::debug!`，默认级别下不写。
//! 日志只写本地事件与错误原因，不写令牌、密码或证书内容。

/// 记一条关键事件（信息级）。用法和 `format!` 一样。
#[macro_export]
macro_rules! diag_log {
    ($($arg:tt)*) => {
        tracing::info!($($arg)*)
    };
}
