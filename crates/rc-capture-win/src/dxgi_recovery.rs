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
/// 连续不稳定（0 帧或极短命）失败超过该次数后，直接交由 `HostPipeline` 可取消 500 ms 退避循环接管。
const MAX_INLINE_ZERO_FRAME_RETRIES: u32 = 2;
/// 连续相同错误的日志折叠窗口。
const LOG_FOLD_WINDOW: Duration = Duration::from_secs(5);
/// 重建后若在该窗口内仅交付极少帧（`< STABLE_FRAMES_TO_RESET`）就再次 `ACCESS_LOST`，
/// 判定为高频不稳定抖动（防「每出 1 帧就 ACCESS_LOST」绕过退避引发 60 Hz 重建与 IDR 风暴）。
pub(crate) const UNSTABLE_REBUILD_WINDOW: Duration = Duration::from_secs(1);
/// 稳定出帧阈值：交付帧数达到该值（或距上次重建已满 [`UNSTABLE_REBUILD_WINDOW`]）后清零连续失败计数。
pub(crate) const STABLE_FRAMES_TO_RESET: u64 = 3;
/// 正常桌面 `ACCESS_LOST` 静默自愈的最小冷却间隔（硬上限 ≤ 0.5 次/秒，彻底杜绝高频抖动引发重建风暴）。
pub(crate) const SILENT_HEAL_COOLDOWN: Duration = Duration::from_secs(2);
/// `Helper → Direct` 切回所需的连续正常桌面稳定时长。
pub(crate) const HELPER_RETURN_STABLE_DURATION: Duration = Duration::from_millis(300);

/// `rebuild` 遭遇连续不稳定失败时的处置策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecoveryAction {
    /// 无需等待，立即重建（首次桌面切换 / 上一源已稳定运行）。
    Immediate,
    /// 短睡 `duration`（`<= 300 ms`）后再尝试重建。
    SleepThenRetry(Duration),
    /// 连续不稳定失败超阈值：直接返回可恢复 `Err`，交给 `HostPipeline` 的 500 ms 可取消退避循环。
    HandoverToPipeline,
}

/// 采集恢复退避与重复日志折叠器。
#[derive(Debug, Default)]
pub(crate) struct RecoveryBackoff {
    consecutive_zero_frame_failures: u32,
    pending_zero_frame_failure: bool,
    last_rebuild_at: Option<Instant>,
    last_log_key: Option<String>,
    last_log_at: Option<Instant>,
    folded_repeats: u32,
    last_recovery_frame_log_at: Option<Instant>,
    folded_recovery_frame_logs: u32,
}

impl RecoveryBackoff {
    /// 创建默认退避器。
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 记录一次采集源（静默自愈或管线）重建已启动，用于后续判定是否属于 1 秒内极短命抖动。
    pub(crate) fn record_rebuild_started(&mut self, now: Instant) {
        self.last_rebuild_at = Some(now);
    }

    /// 成功向管线交付一帧：仅当已稳定交付 `>= 3` 帧或距上次重建已满 1 秒时才清零连续失败计数。
    ///
    /// 绝不清空日志折叠时间戳，避免「每出 1 帧就失效」的病态抖动绕过 5 秒日志折叠窗口。
    pub(crate) fn record_frame_delivered(&mut self, now: Instant, frames_since_rebuild: u64) {
        let stable_elapsed = self
            .last_rebuild_at
            .is_none_or(|at| now.saturating_duration_since(at) >= UNSTABLE_REBUILD_WINDOW);
        if frames_since_rebuild >= STABLE_FRAMES_TO_RESET || stable_elapsed {
            self.consecutive_zero_frame_failures = 0;
            self.pending_zero_frame_failure = false;
        }
    }

    /// 标记本次失效：
    /// - 0 帧失效（`awaiting_first_frame == true`），或
    /// - 距上次重建 `< 1 s` 且仅交付 `< 3` 帧即再次失效（1 帧病态抖动）。
    ///
    /// 上述两类均记为不稳定失效以触发退避；若上一源已稳定存活 `>= 1 s`（如静止桌面 5 秒后偶发失效），
    /// 则先清零历史连续失败计数，确保按首次正常切换 0 ms 快速恢复。
    pub(crate) fn mark_loss(
        &mut self,
        now: Instant,
        awaiting_first_frame: bool,
        frames_since_rebuild: u64,
    ) {
        if awaiting_first_frame {
            self.pending_zero_frame_failure = true;
            return;
        }
        let within_unstable_window = self
            .last_rebuild_at
            .is_some_and(|at| now.saturating_duration_since(at) < UNSTABLE_REBUILD_WINDOW);
        if within_unstable_window && frames_since_rebuild < STABLE_FRAMES_TO_RESET {
            self.pending_zero_frame_failure = true;
        } else {
            self.consecutive_zero_frame_failures = 0;
            self.pending_zero_frame_failure = false;
        }
    }

    /// 是否存在尚未消费的不稳定失效标记（用于通知调用方放弃陈旧采集源、整源重建）。
    pub(crate) fn has_zero_frame_failure(&self) -> bool {
        self.pending_zero_frame_failure
    }

    /// 进入 `rebuild()` 时判定本次重建的退避动作并刷新最近重建时间。
    pub(crate) fn on_rebuild_enter(&mut self, now: Instant) -> RecoveryAction {
        self.last_rebuild_at = Some(now);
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

    /// 恢复首帧日志独立 5 秒折叠器（首次恢复立即输出；病态抖动时 5 秒内静默折叠）。
    pub(crate) fn should_log_recovery_first_frame(&mut self, now: Instant) -> Option<u32> {
        if self
            .last_recovery_frame_log_at
            .is_some_and(|at| now.saturating_duration_since(at) < LOG_FOLD_WINDOW)
        {
            self.folded_recovery_frame_logs = self.folded_recovery_frame_logs.saturating_add(1);
            return None;
        }
        let folded = std::mem::take(&mut self.folded_recovery_frame_logs);
        self.last_recovery_frame_log_at = Some(now);
        Some(folded)
    }
}

/// 正常桌面瞬态 `ACCESS_LOST` 静默自愈门控与独立日志折叠器（纯逻辑，零 FFI）。
///
/// 双重防风暴护栏：
/// 1. 仅允许在已正常出过帧（`!awaiting_first_frame`）且未熄屏、未锁屏/非安全桌面、非登录前态时触发；
/// 2. 两次静默自愈之间强制间隔 [`SILENT_HEAL_COOLDOWN`]（2 秒），即使驱动出现「每出 1 帧就 `ACCESS_LOST`」
///    的病态抖动，也绝不会产生高频原地/整源重建风暴，直接交由 `HostPipeline` + [`RecoveryBackoff`] 接管。
#[derive(Debug, Default)]
pub(crate) struct SilentHealGate {
    last_attempt_at: Option<Instant>,
    last_log_at: Option<Instant>,
    folded_logs: u32,
}

/// 静默自愈的前置环境快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SilentHealPreconditions {
    pub(crate) awaiting_first_frame: bool,
    pub(crate) display_asleep: bool,
    pub(crate) prelogin_mode: bool,
    pub(crate) locked_or_secure: bool,
    pub(crate) desktop_not_default: bool,
}

impl SilentHealGate {
    /// 创建静默自愈门控器。
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 判定当前是否允许执行一次静默自愈；允许时立刻记录本次尝试时刻（冷却即刻生效）。
    pub(crate) fn try_acquire(&mut self, cond: SilentHealPreconditions, now: Instant) -> bool {
        if cond.awaiting_first_frame
            || cond.display_asleep
            || cond.prelogin_mode
            || cond.locked_or_secure
            || cond.desktop_not_default
        {
            return false;
        }
        if self
            .last_attempt_at
            .is_some_and(|at| now.saturating_duration_since(at) < SILENT_HEAL_COOLDOWN)
        {
            return false;
        }
        self.last_attempt_at = Some(now);
        true
    }

    /// 独立的 5 秒静默自愈日志折叠器（不受 `record_frame_delivered` 重置影响，防止日志刷屏）。
    pub(crate) fn should_log(&mut self, now: Instant) -> Option<u32> {
        if self
            .last_log_at
            .is_some_and(|at| now.saturating_duration_since(at) < LOG_FOLD_WINDOW)
        {
            self.folded_logs = self.folded_logs.saturating_add(1);
            return None;
        }
        let folded = std::mem::take(&mut self.folded_logs);
        self.last_log_at = Some(now);
        Some(folded)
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
