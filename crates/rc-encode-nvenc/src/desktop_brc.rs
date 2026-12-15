//! NVENC 稀疏桌面恢复帧码控与动态运动零侵入保护。
//!
//! NVENC 低延迟 CBR 按配置标称帧率（如 165 fps）固定每帧回充 `bitrate / fps`；
//! 1440p@165Hz / 30 Mbps 下单帧 VBV 仅约 28 KB，静止/低更新率桌面偶发恢复 IDR 时
//! 整帧被压至 ~22 KB，导致文字 PSNR 跌至 ~22 dB。
//!
//! 本模块采用「**动态严守单帧 VBV + 稀疏恢复按需重置 RC**」双态策略：
//! 1. 正常高刷动态运动（帧间隔 `< 50 ms`）始终使用严格单帧 VBV（`compute_vbv_bits`），
//!    零突发、零 Pacer 背压、绝不侵入低延迟热路径；
//! 2. 仅当满足 **H.264/HEVC** + **高码率未降档**（`>= 8 Mbps` 且 `>= 75%` 初始码率）+
//!    **真实时间稀疏空闲**（单帧 `>= 250 ms` 或持续 `<= 15 fps` 累积满 `>= 250 ms`）+
//!    **编码队列已自然空闲（`in_flight == 0`）** + **剩余编码预算 `>= 20 ms`** 时，
//!    在不修改 `frameRateNum`/VUI/Profile 的前提下，以分 codec 封顶 VBV（H.264 160 KB /
//!    HEVC 224 KB）执行一次 `nvEncReconfigureEncoder(resetEncoder=true, forceIDR=true)`；
//! 3. 一旦检测到动态运动帧或热改码率，立即无重置切回单帧 VBV；另配慢 Reset 双阈值熔断。

use std::time::{Duration, Instant};

use rc_encode::Codec;
use rc_types::Resolution;

use crate::abi::compute_vbv_bits;

/// 允许触发稀疏恢复补偿的最低有效码率（8 Mbps，与 oneVPL 完全对齐）。
pub(crate) const MIN_SPARSE_RECOVERY_BITRATE_BPS: u32 = 8_000_000;
/// 稀疏恢复 VBV 预留时间上限（160 ms，与 oneVPL `RESERVE_MS` 对齐）。
const RESERVE_MS: u64 = 160;
/// 分 codec 稀疏 VBV 封顶（1 KB = 8000 bits，与 oneVPL 160 KB / 224 KB 封顶对称）。
const MAX_RESERVE_BITS_H264: u64 = 160 * 8_000;
const MAX_RESERVE_BITS_HEVC: u64 = 224 * 8_000;
/// 单帧稀疏恢复 Reset 时允许的临时等效码率上限（120 Mbps，再按同 Level/Main Tier 码率上限裁剪）。
const MAX_SPARSE_RESET_BITRATE_BPS: u64 = 120_000_000;

/// ITU-T H.265 Table A.8/A.9 Main Tier 各 Level 上限 `(MaxLumaPs, MaxLumaSr, MainTierMaxBr_bps)`。
const HEVC_MAIN_TIER_LEVELS: &[(u64, u64, u64)] = &[
    (552_960, 16_588_800, 6_000_000),         // L3.0
    (983_040, 33_177_600, 10_000_000),        // L3.1
    (2_228_224, 66_846_720, 12_000_000),      // L4.0
    (2_228_224, 133_693_440, 20_000_000),     // L4.1
    (8_912_896, 267_386_880, 25_000_000),     // L5.0
    (8_912_896, 534_773_760, 40_000_000),     // L5.1
    (8_912_896, 1_069_547_520, 60_000_000),   // L5.2
    (35_651_584, 1_069_547_520, 60_000_000),  // L6.0
    (35_651_584, 2_139_095_040, 120_000_000), // L6.1
];

/// ITU-T H.264 Table A-1 High Profile（`cpbBrVclFactor = 1250`，即 Main 1.25×，与 `win_backend` 的
/// `NV_ENC_H264_PROFILE_HIGH_GUID` 严格对齐）各 Level 上限 `(MaxFS_mbs, MaxMBPS, HighMaxBr_bps)`。
const H264_HIGH_LEVELS: &[(u64, u64, u64)] = &[
    (1_620, 40_500, 12_500_000),       // L3.0
    (3_600, 108_000, 17_500_000),      // L3.1
    (8_192, 245_760, 25_000_000),      // L4.0
    (8_192, 245_760, 62_500_000),      // L4.1
    (8_704, 522_240, 62_500_000),      // L4.2
    (22_080, 589_824, 168_750_000),    // L5.0
    (36_864, 983_040, 300_000_000),    // L5.1
    (36_864, 2_073_600, 300_000_000),  // L5.2
    (139_264, 4_177_920, 300_000_000), // L6.0
];

/// 返回在不抬升 `level_idc` 且不将 HEVC `general_tier_flag` 从 Main 翻为 High 的前提下，
/// 允许的最高临时码率（bps），确保稀疏恢复 Reset 绝不改写 SPS/VPS/PPS。
pub(crate) fn same_level_max_bitrate_bps(
    codec: Codec,
    resolution: Resolution,
    fps: u32,
    bitrate_bps: u32,
) -> u64 {
    let br = u64::from(bitrate_bps);
    let w = u64::from(resolution.width.max(1));
    let h = u64::from(resolution.height.max(1));
    let fps = u64::from(fps.max(1));
    match codec {
        Codec::Hevc => {
            let luma_ps = w.saturating_mul(h);
            let luma_sr = luma_ps.saturating_mul(fps);
            HEVC_MAIN_TIER_LEVELS
                .iter()
                .find(|&&(max_ps, max_sr, max_br)| {
                    luma_ps <= max_ps && luma_sr <= max_sr && br <= max_br
                })
                .map_or(br, |&(_, _, max_br)| max_br)
        }
        Codec::H264 => {
            let mb_w = w.div_ceil(16);
            let mb_h = h.div_ceil(16);
            let fs = mb_w.saturating_mul(mb_h);
            let mbps = fs.saturating_mul(fps);
            H264_HIGH_LEVELS
                .iter()
                .find(|&&(max_fs, max_mbps, max_br)| {
                    fs <= max_fs && mbps <= max_mbps && br <= max_br
                })
                .map_or(br, |&(_, _, max_br)| max_br)
        }
        Codec::Av1 => br,
    }
}

/// 单帧判定静屏空闲的最短间隔（250 ms）。
const MIN_IDLE_GAP_US: u32 = 250_000;
/// 多帧持续稀疏更新计入空闲累积的最小单帧间隔（66 ms，等效 <= 15 fps）。
const SPARSE_FRAME_GAP_US: u32 = 66_000;
/// 动态运动帧阈值（< 50 ms，即 > 20 fps）：立即清零累积并切回严格单帧 VBV。
const MOTION_RESET_GAP_US: u32 = 50_000;
/// 稀疏空闲累积上限（1 s）。
const MAX_ACCUM_IDLE_US: u64 = 1_000_000;
/// 首帧变化后紧接恢复 IDR 借用前次空闲的最大间隔（50 ms）。
const CARRY_WINDOW_US: u32 = 50_000;
/// 真实墙钟超过 30 分钟视为长静屏，绕开 32 位微秒时钟 35.79 分钟半环回绕歧义。
const WALL_LONG_IDLE: Duration = Duration::from_secs(1_800);
/// 稀疏 RC Reset 最小冷却间隔（450 ms），防忙重试或连续恢复风暴。
const MIN_RESET_COOLDOWN_US: u32 = 450_000;
/// 执行同步 `nvEncReconfigureEncoder(resetEncoder=true)` 所需的最低剩余预算（20 ms）。
pub(crate) const MIN_RESET_BUDGET_US: i32 = 20_000;

/// 单次 Reset 严重卡顿阈值（40 ms）：命中一次立即熔断。
const SEVERE_RESET_DURATION: Duration = Duration::from_millis(40);
/// 连续慢 Reset 阈值（15 ms）：连续命中 2 次熔断。
const SOFT_RESET_DURATION: Duration = Duration::from_millis(15);

/// 计算稀疏恢复目标 VBV（bits）；仅对 H.264 / HEVC 返回分 codec 封顶值（不小于单帧基线），AV1 返回 `None`。
#[inline]
pub(crate) fn sparse_recovery_vbv_bits(codec: Codec, bitrate_bps: u32, fps: u32) -> Option<u32> {
    let cap_bits = match codec {
        Codec::H264 => MAX_RESERVE_BITS_H264,
        Codec::Hevc => MAX_RESERVE_BITS_HEVC,
        Codec::Av1 => return None,
    };
    let base = compute_vbv_bits(bitrate_bps, fps);
    let reserve_bits = (u64::from(bitrate_bps) * RESERVE_MS / 1_000).min(cap_bits) as u32;
    Some(reserve_bits.max(base))
}

/// 检查剩余编码预算是否足以容纳一次稀疏 RC Reset。
#[inline]
pub(crate) fn has_budget_for_reset(remaining_budget_us: i32) -> bool {
    remaining_budget_us >= MIN_RESET_BUDGET_US
}

/// 本帧提交前应执行的稀疏码控动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NvencSparseAction {
    /// 不调整编码器参数，走常规零开销热路径。
    None,
    /// 本帧为稀疏恢复 IDR：在不修改 `frameRateNum`/VUI 的前提下，以 `vbv_bits` 硬上限与
    /// 匹配的临时 `reset_bitrate_bps` 执行单帧 RC Reset 并强制 IDR（下一非 Reset 帧立即无重置还原）。
    SparseIdrReset {
        vbv_bits: u32,
        reset_bitrate_bps: u32,
    },
    /// 当前处于稀疏 Reset 状态且本帧非 Reset：无重置立即还原真实 `bitrate_bps` + 单帧 VBV。
    RestoreSingleFrameVbv,
}

/// 只读预览计划（提交成功后经 [`NvencSparseIdr::commit`] 落账）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NvencSparsePlan {
    pub(crate) action: NvencSparseAction,
    next_carry: bool,
    next_accum_idle_us: u64,
}

/// NVENC 稀疏恢复 IDR 记账与安全门控器（单线程编码器独占，零锁）。
pub(crate) struct NvencSparseIdr {
    codec: Codec,
    resolution: Resolution,
    init_bitrate_bps: u32,
    current_bitrate_bps: u32,
    fps: u32,
    refill_us: u64,
    previous_us: Option<u32>,
    last_wall: Option<Instant>,
    carry_idle: bool,
    accum_idle_us: u64,
    last_reset_ts: Option<u32>,
    last_reset_wall: Option<Instant>,
    sparse_vbv_active: bool,
    disabled: bool,
    consecutive_slow: u8,
}

impl NvencSparseIdr {
    pub(crate) fn new(codec: Codec, resolution: Resolution, bitrate_bps: u32, fps: u32) -> Self {
        let disabled = !matches!(codec, Codec::H264 | Codec::Hevc);
        let refill_us = Self::calc_refill_us(codec, bitrate_bps, fps);
        Self {
            codec,
            resolution,
            init_bitrate_bps: bitrate_bps,
            current_bitrate_bps: bitrate_bps,
            fps: fps.max(1),
            refill_us,
            previous_us: None,
            last_wall: None,
            carry_idle: false,
            accum_idle_us: 0,
            last_reset_ts: None,
            last_reset_wall: None,
            sparse_vbv_active: false,
            disabled,
            consecutive_slow: 0,
        }
    }

    fn calc_refill_us(codec: Codec, bitrate_bps: u32, fps: u32) -> u64 {
        let vbv_bits = sparse_recovery_vbv_bits(codec, bitrate_bps, fps)
            .unwrap_or_else(|| compute_vbv_bits(bitrate_bps, fps));
        u64::from(vbv_bits)
            .saturating_mul(1_000_000)
            .div_ceil(u64::from(bitrate_bps.max(1)))
    }

    #[inline]
    pub(crate) fn allows_recovery(&self) -> bool {
        !self.disabled
            && self.current_bitrate_bps >= MIN_SPARSE_RECOVERY_BITRATE_BPS
            && u64::from(self.current_bitrate_bps) * 4 >= u64::from(self.init_bitrate_bps) * 3
    }

    #[inline]
    pub(crate) fn is_sparse_vbv_active(&self) -> bool {
        self.sparse_vbv_active
    }

    /// 永久禁用本次会话稀疏恢复（驱动不支持或慢 Reset 熔断）。
    pub(crate) fn disable(&mut self) {
        self.disabled = true;
        self.carry_idle = false;
        self.accum_idle_us = 0;
    }

    /// 热改码率成功后更新阈值并收回大 VBV 标记（保留 `previous_us` 防静屏期 BWE 微调清丢空闲记录）。
    pub(crate) fn update_bitrate(&mut self, bitrate_bps: u32) {
        self.current_bitrate_bps = bitrate_bps;
        self.refill_us = Self::calc_refill_us(self.codec, bitrate_bps, self.fps);
        self.carry_idle = false;
        self.accum_idle_us = 0;
        self.sparse_vbv_active = false;
    }

    /// 记录一次成功切换至稀疏 VBV + RC Reset（防忙重试重复 Reset），并执行慢驱动熔断观测。
    pub(crate) fn record_sparse_reset(
        &mut self,
        now_us: u32,
        wall_now: Instant,
        elapsed: Duration,
    ) -> bool {
        self.last_reset_ts = Some(now_us);
        self.last_reset_wall = Some(wall_now);
        self.sparse_vbv_active = true;
        if elapsed > SEVERE_RESET_DURATION {
            self.consecutive_slow = 2;
            self.disable();
            return true;
        }
        if elapsed > SOFT_RESET_DURATION {
            self.consecutive_slow = self.consecutive_slow.saturating_add(1);
            if self.consecutive_slow >= 2 {
                self.disable();
                return true;
            }
            return false;
        }
        self.consecutive_slow = 0;
        false
    }

    /// 成功切回严格单帧 VBV 后清除活跃标记。
    pub(crate) fn record_single_frame_restored(&mut self) {
        self.sparse_vbv_active = false;
    }

    fn can_reset(&self, now_us: u32, wall_now: Instant) -> bool {
        if !self.allows_recovery() {
            return false;
        }
        let Some(prev_ts) = self.last_reset_ts else {
            return true;
        };
        if self
            .last_reset_wall
            .is_some_and(|w| wall_now.saturating_duration_since(w) >= WALL_LONG_IDLE)
        {
            return true;
        }
        let cooldown = u64::from(MIN_RESET_COOLDOWN_US).max(self.refill_us);
        let delta = now_us.wrapping_sub(prev_ts);
        delta <= i32::MAX as u32 && u64::from(delta) >= cooldown
    }

    #[inline]
    fn restore_or_none(&self) -> NvencSparseAction {
        if self.sparse_vbv_active {
            NvencSparseAction::RestoreSingleFrameVbv
        } else {
            NvencSparseAction::None
        }
    }

    fn sparse_reset_action(&self) -> Option<NvencSparseAction> {
        let vbv_bits = sparse_recovery_vbv_bits(self.codec, self.current_bitrate_bps, self.fps)?;
        // 锚定会话初始 Level 上限与当前码率 Level 上限的交集：
        // 若上行 BWE 已把 `current_bitrate_bps` 推过初始 Level 上限，执行 `resetEncoder=true`
        // 会让 `NV_ENC_LEVEL_AUTOSELECT` 重算并抬升 SPS `level_idc`，此时直接跳过稀疏 Reset。
        let init_level_cap = same_level_max_bitrate_bps(
            self.codec,
            self.resolution,
            self.fps,
            self.init_bitrate_bps,
        );
        let cur = u64::from(self.current_bitrate_bps);
        if cur > init_level_cap {
            return None;
        }
        let cur_level_cap = same_level_max_bitrate_bps(
            self.codec,
            self.resolution,
            self.fps,
            self.current_bitrate_bps,
        );
        let level_cap = init_level_cap
            .min(cur_level_cap)
            .min(MAX_SPARSE_RESET_BITRATE_BPS);
        // NVENC ULL CBR 按 `averageBitRate / fps` 的固定倍率（~2.4x–3x）估算单帧 IDR 目标，
        // 高刷（如 165fps）下仅放大 VBV 仍只用 ~1/3 预算；单帧 Reset 期间临时提高码率以匹配
        // 封顶 VBV（160/224 KB 仍是硬上限），并严格裁剪在同 Level / Main Tier 码率上限内，
        // 防止 NVENC 改动 `level_idc` 或翻高 HEVC `general_tier_flag` 导致 SPS/VPS/PPS 变化。
        let desired = (u64::from(vbv_bits).saturating_mul(u64::from(self.fps)) / 3).max(cur);
        let reset_bitrate_bps = desired.min(level_cap).max(cur) as u32;
        Some(NvencSparseAction::SparseIdrReset {
            vbv_bits,
            reset_bitrate_bps,
        })
    }

    /// 只读计算本帧稀疏码控动作（不修改状态，提交失败/驱动忙可安全重试）。
    pub(crate) fn peek(
        &self,
        now_us: u32,
        wall_now: Instant,
        idr: bool,
        remaining_budget_us: i32,
    ) -> NvencSparsePlan {
        let Some(prev) = self.previous_us else {
            return NvencSparsePlan {
                action: self.restore_or_none(),
                next_carry: false,
                next_accum_idle_us: 0,
            };
        };
        let wall_long_idle = self
            .last_wall
            .is_some_and(|w| wall_now.saturating_duration_since(w) >= WALL_LONG_IDLE);
        let delta = now_us.wrapping_sub(prev);

        // 首帧变化后紧接恢复 IDR（含精确 50 ms 边界）允许借用前次空闲一次；
        // 其余动态运动帧（< 50 ms）立即清除累积，并在必要时切回单帧 VBV。
        if !wall_long_idle
            && delta <= i32::MAX as u32
            && (delta < MOTION_RESET_GAP_US || (idr && self.carry_idle && delta <= CARRY_WINDOW_US))
        {
            if idr
                && self.carry_idle
                && delta <= CARRY_WINDOW_US
                && has_budget_for_reset(remaining_budget_us)
                && self.can_reset(now_us, wall_now)
            {
                if let Some(action) = self.sparse_reset_action() {
                    return NvencSparsePlan {
                        action,
                        next_carry: false,
                        next_accum_idle_us: 0,
                    };
                }
            }
            return NvencSparsePlan {
                action: self.restore_or_none(),
                next_carry: false,
                next_accum_idle_us: 0,
            };
        }

        if !self.allows_recovery() {
            return NvencSparsePlan {
                action: self.restore_or_none(),
                next_carry: false,
                next_accum_idle_us: 0,
            };
        }

        if wall_long_idle {
            if idr && has_budget_for_reset(remaining_budget_us) && self.can_reset(now_us, wall_now)
            {
                if let Some(action) = self.sparse_reset_action() {
                    return NvencSparsePlan {
                        action,
                        next_carry: false,
                        next_accum_idle_us: 0,
                    };
                }
            }
            return NvencSparsePlan {
                action: self.restore_or_none(),
                next_carry: !idr,
                next_accum_idle_us: 0,
            };
        }

        if delta > i32::MAX as u32 {
            // 时钟回退抖动：保守清零。
            return NvencSparsePlan {
                action: self.restore_or_none(),
                next_carry: false,
                next_accum_idle_us: 0,
            };
        }

        let min_trigger_us = u64::from(MIN_IDLE_GAP_US).max(self.refill_us);
        if u64::from(delta) >= min_trigger_us {
            if idr && has_budget_for_reset(remaining_budget_us) && self.can_reset(now_us, wall_now)
            {
                if let Some(action) = self.sparse_reset_action() {
                    return NvencSparsePlan {
                        action,
                        next_carry: false,
                        next_accum_idle_us: 0,
                    };
                }
            }
            return NvencSparsePlan {
                action: self.restore_or_none(),
                next_carry: !idr,
                next_accum_idle_us: 0,
            };
        }

        // 多帧持续稀疏更新（66ms..250ms，且单帧间隔 >= 2× 标称帧周期）：纯按时间间隔累积真实空闲。
        let fps_u64 = u64::from(self.fps);
        if delta >= SPARSE_FRAME_GAP_US && u64::from(delta).saturating_mul(fps_u64) >= 2_000_000 {
            let frame_period_us = 1_000_000 / fps_u64;
            let idle_gain = u64::from(delta).saturating_sub(frame_period_us);
            let eff_idle = self
                .accum_idle_us
                .saturating_add(idle_gain)
                .min(MAX_ACCUM_IDLE_US);
            if idr
                && eff_idle >= min_trigger_us
                && has_budget_for_reset(remaining_budget_us)
                && self.can_reset(now_us, wall_now)
            {
                if let Some(action) = self.sparse_reset_action() {
                    return NvencSparsePlan {
                        action,
                        next_carry: false,
                        next_accum_idle_us: 0,
                    };
                }
            }
            return NvencSparsePlan {
                action: self.restore_or_none(),
                next_carry: false,
                next_accum_idle_us: eff_idle,
            };
        }

        NvencSparsePlan {
            action: self.restore_or_none(),
            next_carry: false,
            next_accum_idle_us: 0,
        }
    }

    pub(crate) fn commit(&mut self, now_us: u32, wall_now: Instant, plan: NvencSparsePlan) {
        self.previous_us = Some(now_us);
        self.last_wall = Some(wall_now);
        self.carry_idle = plan.next_carry;
        self.accum_idle_us = plan.next_accum_idle_us;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_vbv_caps_h264_and_hevc_and_skips_av1() {
        assert_eq!(
            sparse_recovery_vbv_bits(Codec::H264, 30_000_000, 165),
            Some(1_280_000)
        );
        assert_eq!(
            sparse_recovery_vbv_bits(Codec::Hevc, 30_000_000, 165),
            Some(1_792_000)
        );
        assert_eq!(sparse_recovery_vbv_bits(Codec::Av1, 30_000_000, 165), None);
        // 弱网按 160 ms 线性缩放不超 160/224 KB。
        assert_eq!(
            sparse_recovery_vbv_bits(Codec::Hevc, 4_000_000, 120),
            Some(640_000)
        );
    }

    #[test]
    fn same_level_cap_prevents_hevc_high_tier_and_level_bump() {
        assert_eq!(
            same_level_max_bitrate_bps(Codec::Hevc, Resolution::new(2560, 1440), 165, 30_000_000),
            60_000_000
        );
        assert_eq!(
            same_level_max_bitrate_bps(Codec::Hevc, Resolution::new(2560, 1440), 120, 14_000_000),
            40_000_000
        );
        assert_eq!(
            same_level_max_bitrate_bps(Codec::Hevc, Resolution::new(1920, 1080), 60, 14_000_000),
            20_000_000
        );
        assert_eq!(
            same_level_max_bitrate_bps(Codec::H264, Resolution::new(2560, 1440), 165, 30_000_000),
            300_000_000
        );
        assert_eq!(
            same_level_max_bitrate_bps(Codec::H264, Resolution::new(1920, 1080), 60, 14_000_000),
            62_500_000
        );
        // High Profile 精确映射：720p60 @ 22M 留在 L4.0 (25M)，640x480@30 @ 8M 留在 L3.0 (12.5M)
        assert_eq!(
            same_level_max_bitrate_bps(Codec::H264, Resolution::new(1280, 720), 60, 22_000_000),
            25_000_000
        );
        assert_eq!(
            same_level_max_bitrate_bps(Codec::H264, Resolution::new(640, 480), 30, 8_000_000),
            12_500_000
        );

        // 上行 BWE 跨过初始 Level 上限时跳过稀疏 Reset，绝不抬升 SPS level_idc
        let t0 = Instant::now();
        let mut s = NvencSparseIdr::new(Codec::Hevc, Resolution::new(1920, 1080), 10_000_000, 30);
        let p0 = s.peek(0, t0, true, 100_000);
        s.commit(0, t0, p0);
        s.update_bitrate(15_000_000); // 1080p30 init L4.0 上限 12M，BWE 上行跨过 12M
        assert_eq!(
            s.peek(500_000, t0, true, 100_000).action,
            NvencSparseAction::None
        );

        // carry_idle 精确 50_000 us 边界仍可触发一次借用空闲
        let mut s2 = NvencSparseIdr::new(Codec::H264, Resolution::new(2560, 1440), 30_000_000, 165);
        let q0 = s2.peek(0, t0, true, 100_000);
        s2.commit(0, t0, q0);
        let q1 = s2.peek(300_000, t0, false, 100_000);
        s2.commit(300_000, t0, q1);
        assert!(matches!(
            s2.peek(350_000, t0, true, 100_000).action,
            NvencSparseAction::SparseIdrReset { .. }
        ));
    }

    #[test]
    fn motion_immediately_restores_single_frame_vbv_and_weak_net_blocks_reset() {
        let t0 = Instant::now();
        let mut s = NvencSparseIdr::new(Codec::Hevc, Resolution::new(2560, 1440), 30_000_000, 165);
        let p0 = s.peek(0, t0, true, 100_000);
        assert_eq!(p0.action, NvencSparseAction::None);
        s.commit(0, t0, p0);

        // 2 帧 166 ms 稀疏更新后触发 SparseIdrReset（HEVC 1440p165 受 Level 5.2 Main Tier 60 Mbps 约束）
        let p1 = s.peek(166_666, t0, false, 100_000);
        assert_eq!(p1.action, NvencSparseAction::None);
        s.commit(166_666, t0, p1);

        let p2 = s.peek(333_332, t0, true, 100_000);
        assert_eq!(
            p2.action,
            NvencSparseAction::SparseIdrReset {
                vbv_bits: 1_792_000,
                reset_bitrate_bps: 60_000_000,
            }
        );
        assert!(!s.record_sparse_reset(333_332, t0, Duration::from_millis(2)));
        s.commit(333_332, t0, p2);
        assert!(s.is_sparse_vbv_active());

        // 冷却期内（< 450 ms）再次稀疏 IDR 不重复 Reset，且立即触发还原单帧 VBV 与真实码率
        let p_cool = s.peek(600_000, t0, true, 100_000);
        assert_eq!(p_cool.action, NvencSparseAction::RestoreSingleFrameVbv);

        // 动态运动帧（16 ms < 50 ms）立即切回单帧 VBV
        let pm = s.peek(349_332, t0, false, 100_000);
        assert_eq!(pm.action, NvencSparseAction::RestoreSingleFrameVbv);
        s.record_single_frame_restored();
        s.commit(349_332, t0, pm);
        assert!(!s.is_sparse_vbv_active());

        // 降到弱网 4 Mbps（< 8M 且 < 75% init）：即使静屏 2 秒也禁止 Reset
        s.update_bitrate(4_000_000);
        assert!(!s.allows_recovery());
        assert_eq!(
            s.peek(2_500_000, t0, true, 100_000).action,
            NvencSparseAction::None
        );
    }

    #[test]
    fn slow_reset_guard_disables_after_severe_or_two_soft_resets() {
        let t0 = Instant::now();
        let mut s = NvencSparseIdr::new(Codec::H264, Resolution::new(2560, 1440), 30_000_000, 165);
        assert!(!s.record_sparse_reset(1_000, t0, Duration::from_millis(16)));
        assert!(s.allows_recovery());
        assert!(!s.record_sparse_reset(500_000, t0, Duration::from_millis(2)));
        assert!(!s.record_sparse_reset(1_000_000, t0, Duration::from_millis(16)));
        assert!(s.record_sparse_reset(1_500_000, t0, Duration::from_millis(16)));
        assert!(!s.allows_recovery());

        let mut s2 = NvencSparseIdr::new(Codec::Hevc, Resolution::new(2560, 1440), 30_000_000, 165);
        assert!(s2.record_sparse_reset(1_000, t0, Duration::from_millis(41)));
        assert!(!s2.allows_recovery());
    }
}
