//! oneVPL 稀疏桌面恢复帧码控与防风暴门控。
//!
//! oneVPL 按配置标称帧率计费；桌面每秒只更新一两次时，连续恢复 IDR 仍可能只拿到
//! `1 / fps` 秒的码量。本模块提供：
//! 1. **分 codec 最优 VBV 上限**（`HEVC 224 KB`、`H.264 160 KB`、`AV1` 不变）；
//! 2. **弱网/降档防爆冲门控**：仅当当前码率 `>= 8 Mbps` 且未跌破初始码率的 `75%` 时
//!    才允许触发稀疏 IDR 补偿，杜绝 2/4 Mbps 弱网把高码率 VBV 砸进低码率链路；
//! 3. **非破坏性 `peek` + 成功后 `commit`**：先检查硬件表面锁定与编码提交，驱动忙重试
//!    不丢空闲记账；HEVC 同步 Reset 另配冷却与慢驱动双阈值熔断。

use std::time::{Duration, Instant};

use crate::abi::compute_brc_params;
use rc_encode::{Codec, EncoderConfig};

/// VBV 是码控参数，不排队、不延后出帧。按目标码率预留至多 160ms，
/// 并按实测甜点分 codec 封顶（HEVC 224 KB、H.264 160 KB）。
const RESERVE_MS: u64 = 160;
const MAX_RESERVE_KB_HEVC: u64 = 224;
const MAX_RESERVE_KB_H264: u64 = 160;

/// 允许触发稀疏恢复补偿的最低有效码率（8 Mbps）：低于此档（如弱网 2/4 Mbps）一律禁用，
/// 防止高初始 VBV 在弱网链路上冲出数百毫秒线速积压或放大恢复循环。
pub(crate) const MIN_SPARSE_RECOVERY_BITRATE_BPS: u32 = 8_000_000;

/// 判定静屏空闲的最短帧间隔（250 ms）。
const MIN_IDLE_GAP_US: u32 = 250_000;
/// 首帧变化后紧接恢复 IDR 借用前次空闲的最大间隔（50 ms）。
const CARRY_WINDOW_US: u32 = 50_000;
/// 真实墙钟超过 30 分钟视为确定性长静屏，绕开 32 位微秒时钟 35.79 分钟半环回绕歧义。
const WALL_LONG_IDLE: Duration = Duration::from_secs(1_800);
/// HEVC 同步 Reset 最小冷却间隔（950 ms），防忙重试或突发多 IDR 连续重复 Reset。
const HEVC_RESET_COOLDOWN_US: u32 = 950_000;
/// 执行 HEVC 同步 Reset 所需的最低剩余编码预算（20 ms），不足时跳过本次 Reset 而不熔断。
pub(crate) const MIN_RESET_BUDGET_US: i32 = 20_000;

/// 单次同步 Reset 严重卡顿阈值（40 ms）：命中一次立即熔断。
const SEVERE_RESET_DURATION: Duration = Duration::from_millis(40);
/// 连续慢 Reset 阈值（15 ms）：连续命中 2 次熔断，防止偶发一次唤醒抖动误杀整场会话。
const SOFT_RESET_DURATION: Duration = Duration::from_millis(15);

/// 返回按 codec 封顶后的初始 VPL CBR 参数 `(brc_mult, target_kbps, buf_kb, init_kb)`。
pub(crate) fn initial_brc(config: &EncoderConfig) -> (u16, u16, u16, u16) {
    let base = compute_brc_params(config.bitrate_bps, config.fps);
    let (mult, target, buf, _) = base;
    let cap_kb = match config.codec {
        Codec::Hevc => MAX_RESERVE_KB_HEVC,
        Codec::H264 => MAX_RESERVE_KB_H264,
        Codec::Av1 => return base,
    };
    let reserve_kb = (u64::from(config.bitrate_bps) * RESERVE_MS)
        .div_ceil(8_000_000)
        .min(cap_kb);
    let reserve = (reserve_kb / u64::from(mult)) as u16;
    if reserve <= buf {
        return base;
    }
    // 保留四分之一给紧接着的变化。Reset 始终复用驱动实际接受的初始参数。
    (mult, target, reserve, reserve * 3 / 4)
}

/// 检查剩余编码预算是否足以容纳一次 HEVC 同步 Reset。
#[inline]
pub(crate) fn has_budget_for_reset(remaining_budget_us: i32) -> bool {
    remaining_budget_us >= MIN_RESET_BUDGET_US
}

/// 稀疏 IDR 一次预览计划（只读计算，提交成功后再经 [`SparseIdr::commit`] 落账）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SparseIdrPlan {
    /// 本次建议给予的缺帧周期补偿（`0..=8`，0 表示普通编码）。
    pub(crate) missed: u16,
    next_carry: u16,
}

/// 以采集时间戳 + 单调墙钟联合判断空闲的稀疏 IDR 记账器。
pub(crate) struct SparseIdr {
    init_bitrate_bps: u32,
    current_bitrate_bps: u32,
    refill_us: u64,
    previous_us: Option<u32>,
    last_wall: Option<Instant>,
    carry: u16,
    last_hevc_reset_ts: Option<u32>,
    last_hevc_reset_wall: Option<Instant>,
}

impl SparseIdr {
    /// 按初始码率与驱动接受的 VBV 容量构造记账器。
    pub(crate) fn new(init_bitrate_bps: u32, buffer_kb: u32) -> Self {
        Self {
            init_bitrate_bps,
            current_bitrate_bps: init_bitrate_bps,
            refill_us: Self::calc_refill_us(init_bitrate_bps, buffer_kb),
            previous_us: None,
            last_wall: None,
            carry: 0,
            last_hevc_reset_ts: None,
            last_hevc_reset_wall: None,
        }
    }

    fn calc_refill_us(bitrate_bps: u32, buffer_kb: u32) -> u64 {
        u64::from(buffer_kb)
            .saturating_mul(8_000_000_000)
            .div_ceil(u64::from(bitrate_bps.max(1)))
    }

    /// 当前码率是否允许启用稀疏 IDR 补偿：
    /// 须同时满足 `>= 8 Mbps` 且不低于初始码率的 `75%`（使用 `u64` 防乘法溢出）。
    #[inline]
    pub(crate) fn allows_recovery(&self) -> bool {
        self.current_bitrate_bps >= MIN_SPARSE_RECOVERY_BITRATE_BPS
            && u64::from(self.current_bitrate_bps) * 4 >= u64::from(self.init_bitrate_bps) * 3
    }

    /// 热改码率成功后更新阈值并清除陈旧 `carry`，但**保留**历史帧时刻与初始码率基线，
    /// 避免静屏期 BWE 微调误清静屏记录，也不放行降档后的高 VBV 爆冲。
    pub(crate) fn update_bitrate(&mut self, bitrate_bps: u32, buffer_kb: u32) {
        self.current_bitrate_bps = bitrate_bps;
        self.refill_us = Self::calc_refill_us(bitrate_bps, buffer_kb);
        self.carry = 0;
    }

    /// 只读计算本次输入的补偿计划（不修改内部状态，驱动忙或表面锁定时可安全重试）。
    pub(crate) fn peek(
        &self,
        now_us: u32,
        wall_now: Instant,
        fps: u32,
        idr: bool,
    ) -> SparseIdrPlan {
        let Some(prev) = self.previous_us else {
            return SparseIdrPlan {
                missed: 0,
                next_carry: 0,
            };
        };
        if !self.allows_recovery() {
            return SparseIdrPlan {
                missed: 0,
                next_carry: 0,
            };
        }
        let wall_long_idle = self
            .last_wall
            .is_some_and(|w| wall_now.saturating_duration_since(w) >= WALL_LONG_IDLE);
        if wall_long_idle {
            return if idr {
                SparseIdrPlan {
                    missed: 8,
                    next_carry: 0,
                }
            } else {
                SparseIdrPlan {
                    missed: 0,
                    next_carry: 8,
                }
            };
        }

        let delta = now_us.wrapping_sub(prev);
        if !(MIN_IDLE_GAP_US..=i32::MAX as u32).contains(&delta) {
            let missed = if idr && delta <= CARRY_WINDOW_US {
                self.carry
            } else {
                0
            };
            return SparseIdrPlan {
                missed,
                next_carry: 0,
            };
        }
        if u64::from(delta) < self.refill_us {
            return SparseIdrPlan {
                missed: 0,
                next_carry: 0,
            };
        }
        let periods = u64::from(delta) * u64::from(fps) / 1_000_000;
        let missed = periods.saturating_sub(1).min(8) as u16;
        if idr {
            SparseIdrPlan {
                missed,
                next_carry: 0,
            }
        } else {
            SparseIdrPlan {
                missed: 0,
                next_carry: missed,
            }
        }
    }

    /// 编码提交成功后落账当前帧时刻与 `carry`。
    pub(crate) fn commit(&mut self, now_us: u32, wall_now: Instant, plan: SparseIdrPlan) {
        self.previous_us = Some(now_us);
        self.last_wall = Some(wall_now);
        self.carry = plan.next_carry;
    }

    /// 检查本次是否满足 HEVC 同步 Reset 冷却与弱网门控条件。
    pub(crate) fn can_hevc_reset(&self, now_us: u32, wall_now: Instant) -> bool {
        if !self.allows_recovery() {
            return false;
        }
        let Some(prev_ts) = self.last_hevc_reset_ts else {
            return true;
        };
        if self
            .last_hevc_reset_wall
            .is_some_and(|w| wall_now.saturating_duration_since(w) >= WALL_LONG_IDLE)
        {
            return true;
        }
        let delta = now_us.wrapping_sub(prev_ts);
        (HEVC_RESET_COOLDOWN_US..=i32::MAX as u32).contains(&delta)
    }

    /// `MFXVideoENCODE_Reset` 成功返回后立即记录冷却时刻（即便紧随的 `EncodeFrameAsync`
    /// 返回 `Busy` 也不在重试时重复执行二次 Reset）。
    pub(crate) fn record_hevc_reset(&mut self, now_us: u32, wall_now: Instant) {
        self.last_hevc_reset_ts = Some(now_us);
        self.last_hevc_reset_wall = Some(wall_now);
    }
}

/// HEVC 同步 Reset 耗时熔断器：单次 `> 40ms` 或连续 2 次 `> 15ms` 触发永久降级。
#[derive(Default)]
pub(crate) struct SlowResetGuard {
    consecutive_slow: u8,
}

impl SlowResetGuard {
    /// 记录一次成功 Reset 的耗时；返回 `true` 表示应永久降级为 `Recovery::Ordinary`。
    pub(crate) fn observe(&mut self, elapsed: Duration) -> bool {
        if elapsed > SEVERE_RESET_DURATION {
            self.consecutive_slow = 2;
            return true;
        }
        if elapsed > SOFT_RESET_DURATION {
            self.consecutive_slow = self.consecutive_slow.saturating_add(1);
            return self.consecutive_slow >= 2;
        }
        self.consecutive_slow = 0;
        false
    }
}

#[cfg(test)]
mod tests;
