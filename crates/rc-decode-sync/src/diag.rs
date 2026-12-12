//! 同步后端通用的诊断日志限频判定。

/// 日志频率：前 10 个包逐包 info；之后每 100 个包一条 debug。
#[derive(Debug, PartialEq, Eq)]
pub enum LogDue {
    /// `tracing::info!`
    Info,
    /// `tracing::debug!`
    Debug,
    /// 不打印。
    No,
}

/// 第 `packets` 个包（从 1 起）是否需要汇总日志。
pub fn log_due(packets: u64) -> LogDue {
    if packets == 0 {
        LogDue::No
    } else if packets <= 10 {
        LogDue::Info
    } else if packets.is_multiple_of(100) {
        LogDue::Debug
    } else {
        LogDue::No
    }
}

#[cfg(test)]
#[path = "diag_tests.rs"]
mod tests;
