//! DXGI 采集防风暴退避、日志折叠与 `Helper → Direct` 稳定防抖状态机（纯逻辑，零 FFI）。
//!
//! - [`RecoveryBackoff`]：针对桌面切换过渡期 `DuplicateOutput` 短暂成功后立即 `ACCESS_LOST`（0 帧）
//!   的 250 次/秒日志与重建风暴，施加 `25 → 50 → 100 → 200 → 300 ms` 有界退避（单次总睡眠 `<= 300 ms`，
//!   远小于 `HostPipeline::shutdown` 1,500 ms 上限）；连续 0 帧失败超过 2 次后直接把可恢复 `Err`
//!   交还给 `HostPipeline` 的可取消 500 ms 退避循环，同时按 5 秒窗口折叠重复日志；
//! - [`HelperReturnDebounce`]：`Helper → Direct` 切回要求 `desktop_is_default && !is_secure_desktop_or_locked`
//!   连续稳定 `>= 300 ms`，防止 UAC 弹窗或锁屏过渡期抖动来回震荡重建。

use std::time::{Duration, Instant};

/// `rebuild` 内部有界退避阶梯（毫秒；最大 300 ms，绝不拖慢管线停机）。
const BACKOFF_STEPS_MS: [u64; 5] = [25, 50, 100, 200, 300];
/// 连续 0 帧失败超过该次数后，直接交由 `HostPipeline` 可取消 500 ms 退避循环接管。
const MAX_INLINE_ZERO_FRAME_RETRIES: u32 = 2;
/// 连续相同错误的日志折叠窗口。
const LOG_FOLD_WINDOW: Duration = Duration::from_secs(5);
/// `Helper → Direct` 切回所需的连续正常桌面稳定时长。
pub(crate) const HELPER_RETURN_STABLE_DURATION: Duration = Duration::from_millis(300);

/// `rebuild` 遭遇连续 0 帧失败时的处置策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecoveryAction {
    /// 无需等待，立即重建（首次桌面切换 / 刚有正常出帧）。
    Immediate,
    /// 短睡 `duration`（`<= 300 ms`）后再尝试重建。
    SleepThenRetry(Duration),
    /// 连续 0 帧失败超阈值：直接返回可恢复 `Err`，交给 `HostPipeline` 的 500 ms 可取消退避循环。
    HandoverToPipeline,
}

/// 采集恢复退避与重复日志折叠器。
#[derive(Debug, Default)]
pub(crate) struct RecoveryBackoff {
    consecutive_zero_frame_failures: u32,
    pending_zero_frame_failure: bool,
    last_log_key: Option<String>,
    last_log_at: Option<Instant>,
    folded_repeats: u32,
}

impl RecoveryBackoff {
    /// 创建默认退避器。
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 成功向管线交付至少一帧：清零连续 0 帧失败计数。
    pub(crate) fn record_frame_delivered(&mut self) {
        self.consecutive_zero_frame_failures = 0;
        self.pending_zero_frame_failure = false;
        self.folded_repeats = 0;
        self.last_log_key = None;
        self.last_log_at = None;
    }

    /// 标记本次失效发生在「自上次重建后尚未交付任何一帧（0 帧）」阶段。
    pub(crate) fn mark_zero_frame_loss(&mut self) {
        self.pending_zero_frame_failure = true;
    }

    /// 进入 `rebuild()` 时判定本次重建的退避动作。
    pub(crate) fn on_rebuild_enter(&mut self) -> RecoveryAction {
        if !self.pending_zero_frame_failure {
            return RecoveryAction::Immediate;
        }
        self.pending_zero_frame_failure = false;
        self.consecutive_zero_frame_failures =
            self.consecutive_zero_frame_failures.saturating_add(1);
        if self.consecutive_zero_frame_failures > MAX_INLINE_ZERO_FRAME_RETRIES {
            return RecoveryAction::HandoverToPipeline;
        }
        let idx =
            ((self.consecutive_zero_frame_failures - 1) as usize).min(BACKOFF_STEPS_MS.len() - 1);
        RecoveryAction::SleepThenRetry(Duration::from_millis(BACKOFF_STEPS_MS[idx]))
    }

    /// `rebuild()` 内部构造源直接失败时累加连续失败计数并返回累计次数（供日志与退避追踪）。
    pub(crate) fn on_rebuild_error(&mut self) -> u32 {
        self.consecutive_zero_frame_failures =
            self.consecutive_zero_frame_failures.saturating_add(1);
        self.consecutive_zero_frame_failures
    }

    /// 折叠连续相同日志：返回 `Some(folded_count)` 表示此刻应当打一条日志（附此前被折叠次数）；
    /// 返回 `None` 表示在 5 秒折叠窗内静默跳过。
    pub(crate) fn should_log(&mut self, key: &str, now: Instant) -> Option<u32> {
        let same_key = self.last_log_key.as_deref() == Some(key);
        if same_key {
            if self
                .last_log_at
                .is_some_and(|at| now.saturating_duration_since(at) < LOG_FOLD_WINDOW)
            {
                self.folded_repeats = self.folded_repeats.saturating_add(1);
                return None;
            }
            let folded = std::mem::take(&mut self.folded_repeats);
            self.last_log_at = Some(now);
            Some(folded)
        } else {
            self.last_log_key = Some(key.to_string());
            self.last_log_at = Some(now);
            self.folded_repeats = 0;
            Some(0)
        }
    }
}

/// `Helper → Direct` 切回防抖器：要求 `desktop_is_default && !locked_or_secure` 连续稳定 `>= 300 ms`。
#[derive(Debug, Default)]
pub(crate) struct HelperReturnDebounce {
    stable_since: Option<Instant>,
}

impl HelperReturnDebounce {
    /// 创建防抖器。
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 清空稳定计时器（如切源或重建后调用）。
    pub(crate) fn reset(&mut self) {
        self.stable_since = None;
    }

    /// 观测一拍桌面状态：返回 `true` 表示已稳定在普通 `"Default"` 桌面 `>= 300 ms`，可安全切回 `Direct`。
    pub(crate) fn observe(
        &mut self,
        desktop_is_default: bool,
        locked_or_secure: bool,
        now: Instant,
    ) -> bool {
        if desktop_is_default && !locked_or_secure {
            let since = *self.stable_since.get_or_insert(now);
            now.saturating_duration_since(since) >= HELPER_RETURN_STABLE_DURATION
        } else {
            self.stable_since = None;
            false
        }
    }
}

#[cfg(test)]
#[path = "dxgi_recovery_tests.rs"]
mod tests;
