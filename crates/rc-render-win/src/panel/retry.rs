//! R10 静屏快速恢复决策与单调时钟驱动的有界尺寸同步重试调度器（§4.2 / §5.2.5）。

use std::time::Duration;

/// 静屏尺寸同步兜底的单调退避序列（毫秒）：首次立即，随后 50、100、200、400 ms。
pub const STAGE_RETRY_BACKOFF_MS: [u64; 5] = [0, 50, 100, 200, 400];

/// 最后一次（第 5 次）重发发出后等待其生效的宽限时长（毫秒），超期仍未完成才判定耗尽。
pub const STAGE_RETRY_FINAL_GRACE_MS: u64 = 400;

/// R10 静屏同尺寸通知下「首次点击/滚轮同步复核并沿用原提交版本」的 10 项严格前提。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FastResumeInput {
    /// 面板当前可见且采样合法。
    pub panel_visible_and_valid: bool,
    /// 会话、窗口、表面、渲染器实例、目标代次与目标类型完全一致。
    pub identity_matches: bool,
    /// 当前有效视频尺寸非零且与已提交快照一致。
    pub video_matches: bool,
    /// 面板两轴合成比例与已提交快照一致。
    pub scale_matches: bool,
    /// 面板物理像素尺寸与已提交快照一致。
    pub size_matches: bool,
    /// 已存在真实 `Present` 成功的提交快照。
    pub has_presented: bool,
    /// 没有尚未完成的更新中变更。
    pub no_inflight_update: bool,
    /// 不存在待重绑或重绑中差额（`buffer_epoch == bound_epoch`）。
    pub no_pending_rebind: bool,
    /// 不存在未完成的恢复任务或故障。
    pub no_recovery_task: bool,
    /// 采样期间失效序号没有再次变化。
    pub no_newer_invalidation: bool,
}

/// 判定是否允许立即沿用已提交几何并接受本次输入（仅全部 10 项为真时返回 `true`）。
pub fn can_fast_resume_input(input: FastResumeInput) -> bool {
    input.panel_visible_and_valid
        && input.identity_matches
        && input.video_matches
        && input.scale_matches
        && input.size_matches
        && input.has_presented
        && input.no_inflight_update
        && input.no_pending_rebind
        && input.no_recovery_task
        && input.no_newer_invalidation
}

/// 单调时钟驱动的有界尺寸同步重试调度器（§5.2.5：首次立即，后续 50 / 100 / 200 / 400 ms，绝不无限重发）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StageRetryScheduler {
    active_key: Option<(u64, u8)>,
    attempt: usize,
    next_due: Option<Duration>,
    exhaust_at: Option<Duration>,
    paused: bool,
    exhausted: bool,
}

impl Default for StageRetryScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl StageRetryScheduler {
    /// 创建空闲重试调度器。
    pub fn new() -> Self {
        Self {
            active_key: None,
            attempt: 0,
            next_due: None,
            exhaust_at: None,
            paused: false,
            exhausted: false,
        }
    }

    /// 安排或推进重试预算：仅当 `(version, stage_ordinal)` 严格前进（`key > cur`）时才重置预算；
    /// 相同通知、过期版本或回退阶段绝不重置预算，杜绝重试风暴。
    pub fn arm_or_advance(&mut self, version: u64, stage_ordinal: u8, now: Duration) {
        let key = (version, stage_ordinal);
        if self.active_key.is_some_and(|cur| key <= cur) {
            return;
        }
        self.active_key = Some(key);
        self.attempt = 0;
        self.next_due = Some(now);
        self.exhaust_at = None;
        self.exhausted = false;
    }

    /// 显式恢复（窗口恢复显示、重绑完成唤醒或用户点击重试）时重新驱动当前或更新版本；
    /// 仍拒绝过期旧版本倒灌。
    pub fn wake_immediately(&mut self, version: u64, stage_ordinal: u8, now: Duration) {
        if self
            .active_key
            .is_some_and(|(cur_ver, _)| version < cur_ver)
        {
            return;
        }
        self.active_key = Some((version, stage_ordinal));
        self.attempt = 0;
        self.next_due = Some(now);
        self.exhaust_at = None;
        self.paused = false;
        self.exhausted = false;
    }

    /// 最小化/不可见时暂停重发（不清空已耗尽状态，恢复时再重新采样）。
    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    /// 目标已完成或会话结束时清空重试状态。
    pub fn clear(&mut self) {
        self.active_key = None;
        self.attempt = 0;
        self.next_due = None;
        self.exhaust_at = None;
        self.paused = false;
        self.exhausted = false;
    }

    /// 在单调时间 `now` 轮询是否应发送一次唤醒；第 5 次发出后留出宽限窗口，超期仍未完成才置 `exhausted`。
    pub fn poll_due(&mut self, now: Duration) -> bool {
        if self.paused || self.exhausted || self.active_key.is_none() {
            return false;
        }
        if let Some(due) = self.next_due {
            if now < due {
                return false;
            }
            self.attempt += 1;
            if let Some(&delay_ms) = STAGE_RETRY_BACKOFF_MS.get(self.attempt) {
                self.next_due = Some(now.saturating_add(Duration::from_millis(delay_ms)));
            } else {
                self.next_due = None;
                self.exhaust_at =
                    Some(now.saturating_add(Duration::from_millis(STAGE_RETRY_FINAL_GRACE_MS)));
            }
            return true;
        }
        if let Some(deadline) = self.exhaust_at {
            if now >= deadline {
                self.exhaust_at = None;
                self.exhausted = true;
            }
        }
        false
    }

    /// 本阶段重试预算是否已耗尽（为真时禁止继续重发，应向用户展示可恢复提示）。
    pub fn is_exhausted(&self) -> bool {
        self.exhausted
    }
}
