//! `SessionSwitching`（远端桌面/登录会话交接）专用 8 次 25 秒全路径自动重连状态机（GUI-free，零 `unsafe`）。
//!
//! 覆盖三类交接期瞬态失败路径，避免主控端过早关窗放弃：
//! 1. `Event::SessionLaunched(Err(transient))`（如被控端登录交接中短暂离线/超时）；
//! 2. `prepare_controlled_launch(Ok(false))`（如本端信令短暂重连未就绪）；
//! 3. 新建会话在 `Negotiated` 之前收到非终态 `SessionUpdate::Ended`。

/// 主界面定时器周期（与 `ui::shell::TIMER_PERIOD_MS` 一致：50ms/tick）。
pub const UI_TICK_MS: u64 = 50;

/// 常规断线 8 阶自动重连退避表（单位秒，总计 49 秒，与 macOS `AUTO_RECONNECT_BACKOFFS_SECS` 对齐）。
pub const AUTO_RECONNECT_BACKOFFS_SECS: [u64; 8] = [1, 2, 3, 5, 8, 10, 10, 10];

/// 根据已完成重连尝试次数计算下一次常规自动重连步进：
/// 返回 `(第 N 次 (1-based), 总次数 8, 等待秒数, 对应 UI tick 数)`；耗尽 8 次返回 `None`。
pub fn next_auto_reconnect_step(attempts_done: u32) -> Option<(u32, u32, u64, u64)> {
    let idx = attempts_done as usize;
    let delay_secs = *AUTO_RECONNECT_BACKOFFS_SECS.get(idx)?;
    let total = AUTO_RECONNECT_BACKOFFS_SECS.len() as u32;
    let delay_ticks = ((delay_secs * 1_000) / UI_TICK_MS).max(1);
    Some((attempts_done + 1, total, delay_secs, delay_ticks))
}

/// 远端桌面/会话切换（`SessionSwitching`）8 次 25 秒退避表（单位毫秒，总计 `25_000 ms`）。
pub const SESSION_SWITCHING_DELAYS_MS: [u64; 8] =
    [1_500, 2_000, 2_500, 3_000, 3_000, 4_000, 4_000, 5_000];

/// 单次 `SessionSwitching` 交接期的自动重连上下文（不消耗常规断线 `reconnect_attempts`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSwitchReconnect {
    /// 目标设备 9 位码。
    pub target_id: String,
    /// 对端上报的切换原因（如「远端正在切换桌面」）。
    pub reason: String,
    /// 保留原会话的仅观看模式。
    pub watch_only: bool,
    /// 保留原会话的纯工具模式。
    pub tools_only: bool,
    /// 下一次待调度的退避下标（`0..SESSION_SWITCHING_DELAYS_MS.len()`）。
    pub next_attempt_index: usize,
    /// 是否已实际发起一次重试尝试且尚未收到 `Negotiated` 或失败回执。
    pub in_flight_attempt: bool,
}

impl SessionSwitchReconnect {
    /// 收到 `SessionUpdate::SessionSwitching` 时建立新的 8 次 25 秒重连上下文。
    pub fn begin(target_id: String, reason: String, watch_only: bool, tools_only: bool) -> Self {
        Self {
            target_id,
            reason,
            watch_only,
            tools_only,
            next_attempt_index: 0,
            in_flight_attempt: false,
        }
    }

    /// 消费并计算下一次重试的 `(第 N 次, 总次数 8, 延迟 tick 数)`；全部 8 次耗尽返回 `None`。
    pub fn schedule_next(&mut self) -> Option<(usize, usize, u64)> {
        let idx = self.next_attempt_index;
        let delay_ms = *SESSION_SWITCHING_DELAYS_MS.get(idx)?;
        self.next_attempt_index = idx + 1;
        self.in_flight_attempt = false;
        let ticks = (delay_ms / UI_TICK_MS).max(1);
        Some((
            self.next_attempt_index,
            SESSION_SWITCHING_DELAYS_MS.len(),
            ticks,
        ))
    }

    /// 标记当前已发起一轮重连尝试（防止旧会话紧随 `SessionSwitching` 的 `Ended` 消耗配额）。
    pub fn mark_attempt_dispatched(&mut self) {
        self.in_flight_attempt = true;
    }

    /// 判断 `SessionLaunched(Err(message))` 是否属于桌面交接期可继续重试的瞬态错误。
    ///
    /// - 明确终态（主动取消、密码/认证错误、机主/审批拒绝、账号/权限失效、目标被占用、本机自连）返回 `false`；
    /// - 桌面交接期常见瞬态错误（设备离线、超时、TCP `拒绝连接`/ECONNREFUSED、中继 `pair_rejected` 等）返回 `true`。
    pub fn is_transient_launch_error(message: &str) -> bool {
        let lower = message.to_ascii_lowercase();
        let terminal = message.contains("已取消")
            || lower.contains("cancel")
            || message.contains("密码错误")
            || message.contains("密码不正确")
            || message.contains("访问密码")
            || lower.contains("invalid password")
            || lower.contains("wrong password")
            || message.contains("机主拒绝")
            || message.contains("审批拒绝")
            || message.contains("对方拒绝")
            || message.contains("对方已拒绝")
            || message.contains("拒绝了连接")
            || message.contains("认证失败")
            || message.contains("鉴权")
            || lower.contains("approval rejected")
            || lower.contains("auth rejected")
            || lower.contains("authentication rejected")
            || lower.contains("auth failed")
            || lower.contains("denied")
            || message.contains("未登录")
            || message.contains("登录已失效")
            || message.contains("重新登录")
            || lower.contains("unauthorized")
            || lower.contains("token_revoked")
            || message.contains("正在被")
            || lower.contains("in_session")
            || lower.contains("target_busy")
            || lower.contains("preempted")
            || message.contains("不能远程控制当前本机")
            || message.contains("未开启「允许被远程控制」");
        !terminal
    }

    /// 判断握手前 `SessionUpdate::Ended` 是否为不可重试的终态断开。
    pub fn is_non_retryable_session_end(
        preempted: bool,
        busy_controlled: bool,
        reason: &str,
    ) -> bool {
        if preempted || busy_controlled {
            return true;
        }
        !Self::is_transient_launch_error(reason)
    }
}

#[cfg(test)]
#[path = "reconnect_tests.rs"]
mod tests;
