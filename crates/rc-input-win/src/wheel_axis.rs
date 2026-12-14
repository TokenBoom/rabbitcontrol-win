//! Windows 被控端像素滚轮（`MouseWheelPixel`）动态主轴判定与伴随分量过滤。
//!
//! 背景：macOS 触控板 / 妙控鼠标快速纵向滑动时会夹带横向分量，Windows 端若把单条像素
//! 事件拆成 `WM_MOUSEWHEEL` + `WM_MOUSEHWHEEL` 连续注入，会触发 XAML Islands / Direct
//! Manipulation 单向滚动控件（如控制中心画质面板、Windows 设置）的回弹归位。
//!
//! 设计约束：
//! - 纯确定性整数运算，零 `unsafe`、零堆分配、零等待、零线程、常数时间与空间；
//! - X / Y 轴与正负方向完全对称；先将 `i16` 扩展为 `i32` 再取绝对值，`i16::MIN` 零溢出；
//! - 输出仅保留原始有符号分量或置零，不做归一化、补偿、延时重放或取整到 `WHEEL_DELTA`；
//! - 时间由调用方显式传入单调 `Instant`，便于全量确定性单测覆盖。

use std::time::{Duration, Instant};

/// 两次有效像素滚轮事件间隔达到该阈值时视为新手势，重置为空闲态。
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_millis(120);
/// 立即跨轴切换或进入粘滞斜向态所需的主轴最小像素幅值。
const IMMEDIATE_SWITCH_MIN_MAJOR: i32 = 4;
/// 单轴态通过中等优势或微量纯跨轴样本切换至另一轴所需的连续命中次数。
const SWITCH_HITS: u8 = 2;
/// 单轴态进入斜向态所需的连续强斜向命中次数。
const DIAGONAL_ENTRY_HITS: u8 = 3;
/// 斜向态回落单轴态所需的累计退出分值（2 条强单轴 `3+3` 或 3 条中单轴 `2+2+2`）。
const DIAGONAL_EXIT_SCORE: u8 = 6;
/// 斜向态中纯单轴或 `M >= 2m` 样本的退出权重。
const DIAGONAL_STRONG_WEIGHT: u8 = 3;
/// 斜向态中 `2M >= 3m`（`1.5x..2.0x`）样本的退出权重（消除 `[1.5x, 2.0x)` 粘滞死区）。
const DIAGONAL_SOFT_WEIGHT: u8 = 2;

/// 像素滚轮方向判定状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum WheelAxisState {
    /// 空闲态：尚未锁定方向（初始态、超时后或手势边界重置后）。
    #[default]
    Idle,
    /// 纵向主轴：放行 `dy`，抑制伴随 `dx`。
    Vertical,
    /// 横向主轴：放行 `dx`，抑制伴随 `dy`。
    Horizontal,
    /// 斜向双轴：同时放行 `(dx, dy)`。
    Diagonal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AxisCandidate {
    Vertical,
    Horizontal,
    Diagonal,
}

/// 像素滚轮动态主轴过滤器（每个 `InputQueue` 独占一份，随队列锁保护，零内部锁）。
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct WheelAxisFilter {
    state: WheelAxisState,
    candidate: Option<AxisCandidate>,
    candidate_hits: u8,
    last_event_at: Option<Instant>,
}

impl WheelAxisFilter {
    /// 重置为空闲态并清空候选计数与时间基准（新桥、停机、边界/窗口变更、点击、新按键按下、传统滚轮时调用）。
    pub(crate) fn reset(&mut self) {
        self.state = WheelAxisState::Idle;
        self.candidate = None;
        self.candidate_hits = 0;
        self.last_event_at = None;
    }

    /// 返回当前方向状态（仅单测与内部诊断使用）。
    #[cfg(test)]
    pub(crate) fn state(&self) -> WheelAxisState {
        self.state
    }

    /// 过滤一条协议坐标系下的 `MouseWheelPixel { dx, dy }` 事件。
    ///
    /// - 返回 `None`：零向量或活跃单轴态下被抑制的孤立微量跨轴单轴抖动（不应入队或发 IPC）；
    /// - 返回 `Some((ox, oy))`：保证 `ox != 0 || oy != 0`，且非零分量保持原始有符号值。
    pub(crate) fn filter(&mut self, dx: i16, dy: i16, now: Instant) -> Option<(i16, i16)> {
        // 零向量不输出、不续期、不破坏现有状态。
        if dx == 0 && dy == 0 {
            return None;
        }

        // 超时（>= 120 ms）或时钟倒退（`checked_duration_since == None`）均按新手势处理。
        if let Some(last) = self.last_event_at {
            match now.checked_duration_since(last) {
                Some(dt) if dt < IDLE_TIMEOUT => {}
                _ => self.reset(),
            }
        }
        self.last_event_at = Some(now);

        match self.state {
            WheelAxisState::Idle => self.filter_idle(dx, dy),
            WheelAxisState::Vertical => self
                .filter_single_axis(
                    dy,
                    dx,
                    WheelAxisState::Horizontal,
                    AxisCandidate::Horizontal,
                )
                .map(|(oy, ox)| (ox, oy)),
            WheelAxisState::Horizontal => {
                self.filter_single_axis(dx, dy, WheelAxisState::Vertical, AxisCandidate::Vertical)
            }
            WheelAxisState::Diagonal => self.filter_diagonal(dx, dy),
        }
    }

    fn filter_idle(&mut self, dx: i16, dy: i16) -> Option<(i16, i16)> {
        if dx == 0 {
            self.enter(WheelAxisState::Vertical);
            return Some((0, dy));
        }
        if dy == 0 {
            self.enter(WheelAxisState::Horizontal);
            return Some((dx, 0));
        }

        let ax = i32::from(dx).abs();
        let ay = i32::from(dy).abs();
        let major = ax.max(ay);
        let minor = ax.min(ay);

        if 2 * major >= 3 * minor {
            if ay > ax {
                self.enter(WheelAxisState::Vertical);
                Some((0, dy))
            } else {
                self.enter(WheelAxisState::Horizontal);
                Some((dx, 0))
            }
        } else if major >= IMMEDIATE_SWITCH_MIN_MAJOR {
            self.enter(WheelAxisState::Diagonal);
            Some((dx, dy))
        } else {
            // 微小近似等值起手（如 (-1,-1) / (-2,-2) / (-3,-3)）：原样放行但不锁入粘滞斜向态，
            // 避免纵滚起手首帧误入斜向导致后续多帧泄漏横向消息。
            self.clear_candidate();
            Some((dx, dy))
        }
    }

    /// 对称处理单轴态：参数顺序为 `(当前轴增量, 另一轴增量)`，返回值顺序同样为 `(当前轴输出, 另一轴输出)`。
    fn filter_single_axis(
        &mut self,
        curr: i16,
        other: i16,
        other_state: WheelAxisState,
        other_cand: AxisCandidate,
    ) -> Option<(i16, i16)> {
        let curr_abs = i32::from(curr).abs();
        let other_abs = i32::from(other).abs();

        // 1) 纯当前轴：原样放行并清空候选，同轴反向零延迟。
        if other_abs == 0 {
            self.clear_candidate();
            return Some((curr, 0));
        }

        // 2) 纯跨轴：幅值 >= 4 立即切轴；幅值 1..=3 需连续 2 次命中才切轴，
        // 拦截 `WheelAccumulator` 亚像素步进或触控板尾部孤立 (±1, 0) 抖动。
        if curr_abs == 0 {
            if other_abs >= IMMEDIATE_SWITCH_MIN_MAJOR {
                self.enter(other_state);
                return Some((0, other));
            }
            if self.bump_candidate(other_cand, 1) >= SWITCH_HITS {
                self.enter(other_state);
                return Some((0, other));
            }
            return None;
        }

        // 3) 双轴样本，另一轴以 >= 3x 且幅值 >= 4 绝对占优：本条立即切轴。
        if other_abs >= 3 * curr_abs && other_abs >= IMMEDIATE_SWITCH_MIN_MAJOR {
            self.enter(other_state);
            return Some((0, other));
        }

        // 4) 双轴样本，另一轴以 >= 1.5x 明显占优：连续 2 次（含前一条被抑制的微量纯跨轴候选）切轴。
        if 2 * other_abs >= 3 * curr_abs {
            if self.bump_candidate(other_cand, 1) >= SWITCH_HITS {
                self.enter(other_state);
                return Some((0, other));
            }
            return Some((curr, 0));
        }

        // 5) 双轴样本接近斜向（minor/major >= 3/4 且 major >= 4）：连续 3 次切入斜向态。
        let major = curr_abs.max(other_abs);
        let minor = curr_abs.min(other_abs);
        if 4 * minor >= 3 * major && major >= IMMEDIATE_SWITCH_MIN_MAJOR {
            if self.bump_candidate(AxisCandidate::Diagonal, 1) >= DIAGONAL_ENTRY_HITS {
                self.enter(WheelAxisState::Diagonal);
                return Some((curr, other));
            }
            return Some((curr, 0));
        }

        // 6) 其余情况维持当前单轴并重置候选。
        self.clear_candidate();
        Some((curr, 0))
    }

    fn filter_diagonal(&mut self, dx: i16, dy: i16) -> Option<(i16, i16)> {
        let ax = i32::from(dx).abs();
        let ay = i32::from(dy).abs();

        let exit_vote = if dx == 0 {
            Some((
                AxisCandidate::Vertical,
                WheelAxisState::Vertical,
                DIAGONAL_STRONG_WEIGHT,
            ))
        } else if dy == 0 {
            Some((
                AxisCandidate::Horizontal,
                WheelAxisState::Horizontal,
                DIAGONAL_STRONG_WEIGHT,
            ))
        } else if ay >= 2 * ax {
            Some((
                AxisCandidate::Vertical,
                WheelAxisState::Vertical,
                DIAGONAL_STRONG_WEIGHT,
            ))
        } else if ax >= 2 * ay {
            Some((
                AxisCandidate::Horizontal,
                WheelAxisState::Horizontal,
                DIAGONAL_STRONG_WEIGHT,
            ))
        } else if 2 * ay >= 3 * ax {
            Some((
                AxisCandidate::Vertical,
                WheelAxisState::Vertical,
                DIAGONAL_SOFT_WEIGHT,
            ))
        } else if 2 * ax >= 3 * ay {
            Some((
                AxisCandidate::Horizontal,
                WheelAxisState::Horizontal,
                DIAGONAL_SOFT_WEIGHT,
            ))
        } else {
            None
        };

        let Some((cand, next_state, weight)) = exit_vote else {
            self.clear_candidate();
            return Some((dx, dy));
        };

        if self.bump_candidate(cand, weight) >= DIAGONAL_EXIT_SCORE {
            self.enter(next_state);
            return match next_state {
                WheelAxisState::Vertical => Some((0, dy)),
                WheelAxisState::Horizontal => Some((dx, 0)),
                WheelAxisState::Idle | WheelAxisState::Diagonal => Some((dx, dy)),
            };
        }

        // 未达退出门槛前原样放行（含纯单轴零丢失），消除 2D 画布斜滚阶梯顿挫。
        Some((dx, dy))
    }

    fn enter(&mut self, next: WheelAxisState) {
        self.state = next;
        self.clear_candidate();
    }

    fn clear_candidate(&mut self) {
        self.candidate = None;
        self.candidate_hits = 0;
    }

    fn bump_candidate(&mut self, cand: AxisCandidate, weight: u8) -> u8 {
        if self.candidate == Some(cand) {
            self.candidate_hits = self.candidate_hits.saturating_add(weight);
        } else {
            self.candidate = Some(cand);
            self.candidate_hits = weight;
        }
        self.candidate_hits
    }
}

#[cfg(test)]
#[path = "wheel_axis_tests.rs"]
mod tests;
