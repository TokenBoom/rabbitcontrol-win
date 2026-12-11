//! 无锁原子多路并发硬件编码会话配额管理器。
//!
//! 解决单应用无缝窗口模式多开时打爆 GeForce 消费卡并发硬件会话上限（旧驱动 3–5 路、
//! 新驱动 5–8 路）导致整个会话报错断开的问题：
//! - 主桌面流（[`SessionPriority::PrimaryDesktop`]）永久保底硬编，不受窗口流配额约束；
//! - 窗口流（[`SessionPriority::WindowMode`]）受 `effective_limit` 约束，超限时直接返回
//!   `None` 交由上层平滑降级软件编码；
//! - 当持有 `SessionPermit` 的硬件编码器构造因驱动「会话数耗尽」失败时，调用
//!   [`SessionPermit::reject_for_driver_limit`] **先归还自身占槽、再用剩余活跃数收紧上限**，
//!   杜绝差一 Bug 引起的持续限流失败风暴。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

/// 编码会话优先级。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionPriority {
    /// 全屏/主桌面流：永不被窗口流挤占，始终放行硬编申请。
    PrimaryDesktop,
    /// 单应用无缝窗口流：遵守并发硬件配额，超限时优雅回落软件编码。
    WindowMode,
}

/// 进程级无锁并发硬件编码会话配额表。
pub struct SessionBudget {
    active_hw: AtomicUsize,
    effective_limit: AtomicUsize,
    initial_limit: usize,
}

static GLOBAL_BUDGET: OnceLock<Arc<SessionBudget>> = OnceLock::new();

impl SessionBudget {
    /// 默认并发硬件会话软上限（覆盖新驱动 8 路，保守留余量给探测/瞬时重建）。
    pub const DEFAULT_HW_LIMIT: usize = 6;

    /// 获取进程级全局配额表。
    pub fn global() -> Arc<Self> {
        Arc::clone(GLOBAL_BUDGET.get_or_init(|| Arc::new(Self::new(Self::DEFAULT_HW_LIMIT))))
    }

    /// 构造指定初始硬编并发上限的配额表（上限至少为 1，确保主桌面始终可用）。
    pub fn new(initial_limit: usize) -> Self {
        let clamped = initial_limit.max(1);
        Self {
            active_hw: AtomicUsize::new(0),
            effective_limit: AtomicUsize::new(clamped),
            initial_limit: clamped,
        }
    }

    /// 无锁尝试申请一个硬件编码会话名额，返回 RAII [`SessionPermit`]。
    ///
    /// - `PrimaryDesktop`：始终成功，绝不阻塞、绝不被窗口流挤占；
    /// - `WindowMode`：仅当 `active_hw < effective_limit` 时通过原子 CAS 占槽，否则返回 `None`。
    pub fn try_acquire(self: &Arc<Self>, priority: SessionPriority) -> Option<SessionPermit> {
        match priority {
            SessionPriority::PrimaryDesktop => {
                self.active_hw.fetch_add(1, Ordering::AcqRel);
                Some(SessionPermit {
                    budget: Arc::clone(self),
                    released: false,
                })
            }
            SessionPriority::WindowMode => {
                let res = self
                    .active_hw
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                        let limit = self.effective_limit.load(Ordering::Acquire);
                        (cur < limit).then_some(cur + 1)
                    });
                res.ok().map(|_| SessionPermit {
                    budget: Arc::clone(self),
                    released: false,
                })
            }
        }
    }

    /// 当驱动返回「硬件会话数已满」且调用方**未持有**失败占槽时，以当前活跃数收紧上限。
    ///
    /// 若调用方已通过 [`Self::try_acquire`] 拿到 [`SessionPermit`]，应优先调用
    /// [`SessionPermit::reject_for_driver_limit`]，先归还该失败槽位再收紧上限。
    pub fn note_driver_session_limit(&self) {
        let cur_active = self.active_hw.load(Ordering::Acquire).max(1);
        let _ = self
            .effective_limit
            .try_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                Some(old.min(cur_active))
            });
    }

    /// 将有效上限恢复到初始值（例如设备 TDR 重建或外部占卡程序退出后的手动复位）。
    pub fn reset_effective_limit(&self) {
        self.effective_limit
            .store(self.initial_limit, Ordering::Release);
    }

    /// 当前活跃硬件编码会话数。
    pub fn active_count(&self) -> usize {
        self.active_hw.load(Ordering::Acquire)
    }

    /// 当前有效并发硬编上限。
    pub fn effective_limit(&self) -> usize {
        self.effective_limit.load(Ordering::Acquire)
    }
}

/// 单个硬件编码会话的 RAII 名额守卫：Drop 时无条件归还配额。
pub struct SessionPermit {
    budget: Arc<SessionBudget>,
    released: bool,
}

impl SessionPermit {
    /// 硬件编码器因「驱动会话数已满」构造失败时消费本守卫：
    /// 先归还本次失败占槽，再以剩余真实活跃会话数收紧 `effective_limit`（最小保底 1），
    /// 彻底消除差一 Bug 引发的持续限流重试风暴。
    pub fn reject_for_driver_limit(mut self) {
        self.released = true;
        let prev = self.budget.active_hw.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(prev > 0, "SessionPermit 计数下溢");
        let remaining_active = prev.saturating_sub(1).max(1);
        let _ =
            self.budget
                .effective_limit
                .try_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                    Some(old.min(remaining_active))
                });
    }
}

impl Drop for SessionPermit {
    fn drop(&mut self) {
        if !self.released {
            let prev = self.budget.active_hw.fetch_sub(1, Ordering::AcqRel);
            debug_assert!(prev > 0, "SessionPermit 计数下溢");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_always_acquires_while_window_respects_limit() {
        let budget = Arc::new(SessionBudget::new(2));
        let p0 = budget
            .try_acquire(SessionPriority::PrimaryDesktop)
            .expect("primary");
        let w1 = budget
            .try_acquire(SessionPriority::WindowMode)
            .expect("window 1");
        assert!(
            budget.try_acquire(SessionPriority::WindowMode).is_none(),
            "window 2 exceeds limit 2"
        );
        let p1 = budget
            .try_acquire(SessionPriority::PrimaryDesktop)
            .expect("primary 2");
        assert_eq!(budget.active_count(), 3);

        drop(p1);
        drop(w1);
        assert_eq!(budget.active_count(), 1);
        let w2 = budget
            .try_acquire(SessionPriority::WindowMode)
            .expect("window slot recovered");
        drop(w2);
        drop(p0);
        assert_eq!(budget.active_count(), 0);
    }

    #[test]
    fn reject_for_driver_limit_avoids_off_by_one_storm() {
        let budget = Arc::new(SessionBudget::new(6));
        let p0 = budget
            .try_acquire(SessionPriority::PrimaryDesktop)
            .expect("p0");
        let w1 = budget.try_acquire(SessionPriority::WindowMode).expect("w1");
        let w2 = budget.try_acquire(SessionPriority::WindowMode).expect("w2");
        // 第 4 路窗口占槽后撞驱动 3 路硬上限
        let w3_failed = budget.try_acquire(SessionPriority::WindowMode).expect("w3");
        assert_eq!(budget.active_count(), 4);

        w3_failed.reject_for_driver_limit();
        // 归还失败槽后真实活跃数为 3，effective_limit 精准收紧到 3（而非 4）
        assert_eq!(budget.active_count(), 3);
        assert_eq!(budget.effective_limit(), 3);
        // 后续窗口申请立即返回 None，彻底止住限流失败风暴
        assert!(budget.try_acquire(SessionPriority::WindowMode).is_none());

        budget.reset_effective_limit();
        assert_eq!(budget.effective_limit(), 6);
        drop(w2);
        drop(w1);
        drop(p0);
        assert_eq!(budget.active_count(), 0);
    }
}
