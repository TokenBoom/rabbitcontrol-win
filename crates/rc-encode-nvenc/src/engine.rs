//! NVENC 2-deep 异步编码核心状态机（100% 纯安全 Rust，可脱离 GPU 全量单测）。
//!
//! 关键不变量：
//! 1. **零锁竞争 / 零死锁**：状态机完全由编码线程独占（`&mut self`），无内部互斥锁；
//! 2. **零 1ms 轮询**：异步模式下通过 `wait_slot(slot, timeout)` 直接等待 Win32 内核事件；
//! 3. **严格 FIFO `token` 保序**：`in_flight` 队列按提交序推进，`recv_encoded` 仅操作队首；
//! 4. **防 ABA 注册缓存**：`RegCache`（上限 8 槽）持有每张注册纹理的强所有权，淘汰时严格跳过
//!    当前 `in_flight` 占用的 `tex_key`，且按 `unregister → drop(owner)` 顺序释放；
//! 5. **零重建热改码率**：`set_bitrate` / `set_bitrate_manual` 在 `in_flight > 0` 时暂存并合并，
//!    借 `wants_idle_drain_for_pending_update()` 排空在途帧后原子下发 `reconfigure`，绝不风暴；
//! 6. **无泄漏 Drop 顺序**：`flush_in_flight`（全部 unmap + 归还在途纹理守卫）→ `clear_reg_cache`
//!    （全部 unregister + 释放强引用）→ 销毁 `ops`（销毁 bitstream / 事件 / 会话）。

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use rc_capture::CapturedFrame;
use rc_encode::{BitstreamFormat, Codec, EncodedFrame, Encoder, EncoderCaps, EncoderConfig};
use rc_types::{Error, FrameKind, Resolution, Result, Timestamp};

use crate::abi::compute_vbv_bits;
use crate::desktop_brc::{NvencSparseAction, NvencSparseIdr};

/// 2-deep 异步在途槽位上限（与 `rabbitcontrol-core` 铁律 1 一致）。
pub const MAX_IN_FLIGHT: usize = 2;
/// 纹理注册表缓存上限（与采集侧 8 槽 `NV12_RING` 匹配，兼顾零重复注册与显存有界）。
pub const MAX_REG_CACHE: usize = 8;
/// `flush` / `Drop` 排空每个在途槽位的最大等待时间（防驱动异常卡死销毁线程）。
const FLUSH_SLOT_TIMEOUT: Duration = Duration::from_millis(50);
/// 编码错误告警限频窗口（防止高刷/驱动异常时刷爆日志）。
const ERR_LOG_THROTTLE: Duration = Duration::from_secs(5);

/// NVENC 后端语义化错误分类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NvencErr {
    /// 无可用 NVENC 硬件或不支持该 codec / 分辨率。
    Unsupported(String),
    /// GeForce 消费卡并发编码会话数已满（触发 `SessionBudget` 收紧与窗口降级）。
    SessionLimit(String),
    /// 瞬时忙 / 需要更多输入（非致命，对应 `EncoderDroppedFrame`）。
    Busy(String),
    /// 驱动 TDR / D3D11 设备丢失。
    DeviceLost(String),
    /// 其他不可恢复编码错误。
    Fatal(String),
}

impl NvencErr {
    /// 转为 `rc_types::Error`，精确对接 `core v0.2.71+` 硬件编码错误归因。
    pub fn into_rc_error(self) -> Error {
        match self {
            Self::Busy(msg) => Error::EncoderDroppedFrame { msg },
            Self::Unsupported(msg)
            | Self::SessionLimit(msg)
            | Self::DeviceLost(msg)
            | Self::Fatal(msg) => Error::Encoder(msg),
        }
    }
}

/// NVENC 单种 codec 的硬件能力探测摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NvencProbeInfo {
    /// 被测 codec。
    pub codec: Codec,
    /// 驱动上报的最大宽度。
    pub max_width: u32,
    /// 驱动上报的最大高度。
    pub max_height: u32,
    /// 是否支持内核异步事件模式。
    pub async_supported: bool,
    /// 是否支持运行期热改码率。
    pub dynamic_bitrate: bool,
}

/// 底层 NVENC 硬件操作抽象（生产为 Windows `WinNvencOps`，单测为 Mock）。
pub trait NvencOps: Send {
    /// 注册缓存持有的纹理强引用类型（Windows 为 `ID3D11Texture2D`，防止地址 ABA 复用）。
    type TexOwner: Send;
    /// 在途槽位持有的纹理守卫类型（Windows 为 `InFlightTextureGuard + ID3D11Texture2D`）。
    type InFlightGuard: Send;

    /// 是否工作在真正的内核事件异步模式（同步降级卡仍对外通过本状态机提供统一契约）。
    fn is_async_mode(&self) -> bool;

    /// 是否支持运行期动态热改码率（不支持时跳过流水线排空，避免每次 BWE 都停顿）。
    fn supports_dynamic_bitrate(&self) -> bool {
        true
    }

    /// 本编码器声明的最大分辨率。
    fn max_resolution(&self) -> Resolution;

    /// 从 `CapturedFrame` 校验尺寸并提取 `(tex_key, tex_owner, in_flight_guard)`。
    fn prepare_input(
        &mut self,
        frame: &CapturedFrame,
        expected: Resolution,
    ) -> std::result::Result<(usize, Self::TexOwner, Self::InFlightGuard), NvencErr>;

    /// 将一张未缓存纹理注册到 NVENC，返回 `NV_ENC_REGISTERED_PTR`。
    fn register_resource(&mut self, tex_key: usize) -> std::result::Result<usize, NvencErr>;

    /// 注销已注册纹理句柄（须在释放 `TexOwner` 之前调用）。
    fn unregister_resource(&mut self, reg_ptr: usize);

    /// 映射已注册纹理供本次提交使用，返回 `NV_ENC_INPUT_PTR`。
    fn map_resource(&mut self, reg_ptr: usize) -> std::result::Result<usize, NvencErr>;

    /// 解除本次提交的纹理映射（须在硬件完成输出或提交失败回滚时调用）。
    fn unmap_resource(&mut self, mapped_ptr: usize);

    /// 提交一帧至指定槽位（`0..MAX_IN_FLIGHT`）。
    #[allow(clippy::too_many_arguments)]
    fn encode_picture(
        &mut self,
        slot: usize,
        mapped_ptr: usize,
        width: u32,
        height: u32,
        frame_idx: u32,
        timestamp_us: u64,
        force_idr: bool,
    ) -> std::result::Result<(), NvencErr>;

    /// 等待指定槽位编码完成；`Ok(true)` 表示就绪，`Ok(false)` 表示在 `timeout` 内未就绪。
    fn wait_slot(&mut self, slot: usize, timeout: Duration) -> std::result::Result<bool, NvencErr>;

    /// 锁定、拷贝并解锁指定槽位的码流缓冲，返回 `(bytes, raw_pic_type)`。
    fn lock_and_copy_bitstream(
        &mut self,
        slot: usize,
    ) -> std::result::Result<(Vec<u8>, u32), NvencErr>;

    /// 重置指定槽位关联的内核完成事件（防止异常路径遗留 signaled 引发假唤醒相位偏移）。
    fn reset_slot_event(&mut self, _slot: usize) {}

    /// 零重建热更新目标码率与 VBV（bits）；仅在 `in_flight == 0` 时调用。
    fn reconfigure(
        &mut self,
        bitrate_bps: u32,
        vbv_bits: u32,
        manual: bool,
    ) -> std::result::Result<(), NvencErr>;

    /// 稀疏桌面恢复/回落专用热重配（仅在 `in_flight == 0` 时调用；严禁改动 `frameRateNum` 与 VUI）。
    fn reconfigure_sparse(
        &mut self,
        bitrate_bps: u32,
        vbv_bits: u32,
        manual: bool,
        reset_encoder: bool,
        force_idr: bool,
    ) -> std::result::Result<(), NvencErr> {
        let _ = (reset_encoder, force_idr);
        self.reconfigure(bitrate_bps, vbv_bits, manual)
    }

    /// 排空编码器内部队列（`flush` 用）。
    fn flush_eos(&mut self);
}

struct RegEntry<T> {
    tex_key: usize,
    reg_ptr: usize,
    _owner: T,
    last_used: u64,
}

struct InFlightSlot<G> {
    slot_idx: usize,
    token: u64,
    tex_key: usize,
    mapped_ptr: usize,
    submit_instant: Instant,
    frame_ts: Timestamp,
    _guard: G,
}

#[derive(Debug, Clone, Copy)]
struct PendingReconfig {
    bitrate_bps: u32,
    manual: bool,
}

/// 手动低码率收紧 QP 边界的码率上限（6 Mbps，与 `win_backend` 阈值一致）。
const MANUAL_QP_CLAMP_MAX_BPS: u32 = 6_000_000;

/// 墙钟耗时低于 10 分钟却出现落在 `[u32::MAX - 60s, u32::MAX]` 的模差，视为轻微倒退而非 71 分钟静置。
const BACKWARD_JITTER_MAX_US: u32 = 60_000_000;
const LONG_IDLE_WALL_THRESHOLD: Duration = Duration::from_secs(600);

/// 将 32 位回绕会话时钟展开为单调 64 位驱动 PTS（微秒），规避 71.58 分钟跳回 0 引发 NVENC `inputTimeStamp` 倒退。
#[derive(Default)]
struct MonotonicDriverPts {
    last_raw: Option<u32>,
    unwrapped_us: u64,
    last_pts_us: u64,
    last_wall: Option<Instant>,
}

impl MonotonicDriverPts {
    fn peek(&self, raw_ts: u32, wall_now: Instant) -> (u64, u64, Option<u32>) {
        match self.last_raw {
            None => (u64::from(raw_ts), u64::from(raw_ts), Some(raw_ts)),
            Some(prev) => {
                let delta = raw_ts.wrapping_sub(prev);
                let wall_elapsed = self
                    .last_wall
                    .map_or(Duration::ZERO, |t| wall_now.saturating_duration_since(t));
                let is_backward_jitter = delta > u32::MAX - BACKWARD_JITTER_MAX_US
                    && wall_elapsed < LONG_IDLE_WALL_THRESHOLD;
                if delta == 0 || is_backward_jitter {
                    (
                        self.last_pts_us.saturating_add(1),
                        self.unwrapped_us,
                        Some(prev),
                    )
                } else {
                    let unwrapped = self.unwrapped_us.saturating_add(u64::from(delta));
                    let pts = unwrapped.max(self.last_pts_us.saturating_add(1));
                    (pts, unwrapped, Some(raw_ts))
                }
            }
        }
    }

    fn commit(&mut self, pts_us: u64, unwrapped_us: u64, next_raw: Option<u32>, wall_now: Instant) {
        self.last_pts_us = pts_us;
        self.unwrapped_us = unwrapped_us;
        self.last_raw = next_raw;
        self.last_wall = Some(wall_now);
    }
}

/// 平台无关的 NVENC 2-deep 异步编码器核心。
///
/// **字段声明顺序即 Drop 顺序（不可随意调换）**：
/// 1. `in_flight` / `reg_cache`：正常已同步帧在 `Drop::drop` 中排空释放；超时/毒化帧移入延迟队列；
/// 2. `ops`：`WinNvencOps::drop` 执行 `nvEncDestroyEncoder` 等会话销毁；
/// 3. `deferred_guards` / `deferred_owners`：在 `nvEncDestroyEncoder` 彻底结束后才释放
///    未同步槽位的 `InFlightTextureGuard + ID3D11Texture2D`，杜绝驱动异步读取 UAF。
pub struct NvencEngine<O: NvencOps> {
    in_flight: VecDeque<InFlightSlot<O::InFlightGuard>>,
    reg_cache: Vec<RegEntry<O::TexOwner>>,
    ops: O,
    deferred_guards: Vec<O::InFlightGuard>,
    deferred_owners: Vec<O::TexOwner>,
    cfg: EncoderConfig,
    use_tick: u64,
    slot_busy: [bool; MAX_IN_FLIGHT],
    frame_idx: u32,
    idr_pending: bool,
    pending_reconfig: Option<PendingReconfig>,
    /// 当前是否处于手动低码率收紧 QP 状态（用于同码率切回自动 BWE 时强制恢复默认 QP）。
    manual_qp_active: bool,
    /// 本会话动态码率支持锁存（硬件明确报不支持后置 false，不再重复触发排空）。
    dynamic_bitrate_enabled: bool,
    /// 会话已因不可恢复的排空超时/事件异常进入报废态（绝不继续复用失同步槽位）。
    session_poisoned: bool,
    /// 连续同步编码（`encode()`）或异常路径计数。
    sync_token: u64,
    /// 稀疏桌面恢复 IDR 码控与慢 Reset 熔断记账器（单线程独占，零锁）。
    sparse_idr: NvencSparseIdr,
    /// 动态运动帧到达时若 `in_flight > 0`，延后到队列自然排空后再切回单帧 VBV（绝不阻塞或吞帧）。
    pending_restore_single_vbv: bool,
    /// 单调 64 位驱动时间戳展开器。
    driver_pts: MonotonicDriverPts,
    /// 最近一次输出编码错误 `tracing::warn!` 的时刻（线程独占，零锁限频）。
    last_err_log_at: Option<Instant>,
    /// 当前限频窗口内被抑制的编码错误日志条数。
    suppressed_err_logs: u64,
}

impl<O: NvencOps> NvencEngine<O> {
    /// 基于已初始化好的底层 `ops` 与配置构造 2-deep 状态机。
    pub fn new(ops: O, cfg: EncoderConfig) -> Self {
        let dynamic_bitrate_enabled = ops.supports_dynamic_bitrate();
        let sparse_idr = NvencSparseIdr::new(cfg.codec, cfg.resolution, cfg.bitrate_bps, cfg.fps);
        Self {
            in_flight: VecDeque::with_capacity(MAX_IN_FLIGHT),
            reg_cache: Vec::with_capacity(MAX_REG_CACHE),
            ops,
            deferred_guards: Vec::new(),
            deferred_owners: Vec::new(),
            cfg,
            use_tick: 0,
            slot_busy: [false; MAX_IN_FLIGHT],
            frame_idx: 0,
            idr_pending: true,
            pending_reconfig: None,
            manual_qp_active: false,
            dynamic_bitrate_enabled,
            session_poisoned: false,
            sync_token: 0,
            sparse_idr,
            pending_restore_single_vbv: false,
            driver_pts: MonotonicDriverPts::default(),
            last_err_log_at: None,
            suppressed_err_logs: 0,
        }
    }

    /// 零锁 5 秒限频输出编码错误告警，避免 `enc_err` 静默吞掉或高刷刷爆日志。
    fn log_encode_err_throttled(&mut self, stage: &'static str, err: &Error) {
        let now = Instant::now();
        let should_log = self
            .last_err_log_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= ERR_LOG_THROTTLE);
        if should_log {
            let suppressed = std::mem::take(&mut self.suppressed_err_logs);
            self.last_err_log_at = Some(now);
            tracing::warn!(
                stage,
                codec = ?self.cfg.codec,
                in_flight = self.in_flight.len(),
                suppressed,
                error = %err,
                "[rc-encode-nvenc] encode error"
            );
        } else {
            self.suppressed_err_logs = self.suppressed_err_logs.saturating_add(1);
        }
    }

    fn submit_encode_inner(
        &mut self,
        token: u64,
        frame: &CapturedFrame,
        force_idr: bool,
        deadline_ts: Timestamp,
    ) -> Result<()> {
        if self.session_poisoned {
            return Err(Error::Encoder("nvenc 会话已失效，需要重建".into()));
        }
        if self.in_flight.is_empty() && self.pending_reconfig.is_some() {
            self.apply_pending_reconfig()?;
        }
        self.maybe_restore_single_frame_vbv()?;
        let Some(slot_idx) = self.alloc_free_slot() else {
            return Err(Error::EncoderDroppedFrame {
                msg: "nvenc 2-deep in-flight queue full".into(),
            });
        };
        let rem_budget_us = remaining_budget_us(deadline_ts, frame.timestamp);
        if rem_budget_us < 0 {
            return Err(Error::Timeout(Duration::ZERO));
        }

        let (tex_key, owner, guard) = self
            .ops
            .prepare_input(frame, self.cfg.resolution)
            .map_err(NvencErr::into_rc_error)?;

        // NVENC 禁止对仍处于 mapped 在途态的同一 NV_ENC_REGISTERED_PTR 二次 map（会返回 MAP_FAILED），
        // 在此先拦截为可恢复过载丢帧，绝不误杀健康会话。
        if self.in_flight.iter().any(|s| s.tex_key == tex_key) {
            drop(owner);
            drop(guard);
            return Err(Error::EncoderDroppedFrame {
                msg: "nvenc texture already mapped in flight".into(),
            });
        }

        let submit_instant = Instant::now();
        let idr = force_idr || self.idr_pending;
        let sparse_plan =
            self.sparse_idr
                .peek(frame.timestamp.0, submit_instant, idr, rem_budget_us);
        if self.dynamic_bitrate_enabled {
            match sparse_plan.action {
                NvencSparseAction::None => {}
                NvencSparseAction::RestoreSingleFrameVbv => {
                    self.pending_restore_single_vbv = true;
                    if let Err(err) = self.maybe_restore_single_frame_vbv() {
                        drop(owner);
                        drop(guard);
                        return Err(err);
                    }
                }
                NvencSparseAction::SparseIdrReset {
                    vbv_bits,
                    reset_bitrate_bps,
                } => {
                    // 严禁在 in_flight > 0 时同步排空吞帧：仅当队列自然空闲时执行稀疏 RC Reset。
                    if self.in_flight.is_empty() {
                        let t0 = Instant::now();
                        match self.ops.reconfigure_sparse(
                            reset_bitrate_bps,
                            vbv_bits,
                            self.manual_qp_active,
                            true,
                            true,
                        ) {
                            Ok(()) => {
                                // 立即挂起还原任务：本帧稀疏 IDR 完成后（含提交失败兜底）由 `recv_encoded` /
                                // 下次 `submit_encode` 立刻无重置还原真实 `bitrate_bps` + 单帧 VBV，
                                // 配合 `wants_idle_drain_for_pending_update()` 防止 2-deep 异步连续高刷饿死还原。
                                self.pending_restore_single_vbv = true;
                                if self.sparse_idr.record_sparse_reset(
                                    frame.timestamp.0,
                                    submit_instant,
                                    t0.elapsed(),
                                ) {
                                    tracing::warn!(
                                        elapsed_ms = t0.elapsed().as_millis() as u64,
                                        "[rc-encode-nvenc] 稀疏 IDR RC Reset 耗时超预算，已熔断降级为普通 IDR"
                                    );
                                }
                            }
                            Err(NvencErr::Unsupported(msg)) => {
                                self.sparse_idr.disable();
                                tracing::debug!(
                                    "[rc-encode-nvenc] 驱动拒绝稀疏 IDR RC Reset，已回退普通 IDR：{msg}"
                                );
                            }
                            Err(NvencErr::Busy(_)) => {}
                            Err(err) => {
                                drop(owner);
                                drop(guard);
                                self.poison_and_defer_in_flight();
                                return Err(err.into_rc_error());
                            }
                        }
                    } else if self.sparse_idr.is_sparse_vbv_active() {
                        // 在途队列非空跳过本次 Reset 时，挂起还原任务，待在途排空后立即恢复真实码率与单帧 VBV。
                        self.pending_restore_single_vbv = true;
                    }
                }
            }
        }

        let reg_ptr = match self.get_or_register(tex_key, owner) {
            Ok(p) => p,
            Err(err) => {
                drop(guard);
                return Err(err.into_rc_error());
            }
        };

        let mapped_ptr = match self.ops.map_resource(reg_ptr) {
            Ok(p) => p,
            Err(err) => {
                drop(guard);
                return Err(err.into_rc_error());
            }
        };

        let frame_idx = self.frame_idx;
        let (driver_pts_us, unwrapped_us, next_raw) =
            self.driver_pts.peek(frame.timestamp.0, submit_instant);
        let res = self.ops.encode_picture(
            slot_idx,
            mapped_ptr,
            self.cfg.resolution.width,
            self.cfg.resolution.height,
            frame_idx,
            driver_pts_us,
            idr,
        );
        if let Err(err) = res {
            // 失败立刻回滚 unmap + 归还 InFlightTextureGuard，零泄漏！
            self.ops.unmap_resource(mapped_ptr);
            drop(guard);
            return Err(err.into_rc_error());
        }

        self.driver_pts
            .commit(driver_pts_us, unwrapped_us, next_raw, submit_instant);
        self.sparse_idr
            .commit(frame.timestamp.0, submit_instant, sparse_plan);
        self.frame_idx = self.frame_idx.wrapping_add(1);
        if idr {
            self.idr_pending = false;
        }
        self.slot_busy[slot_idx] = true;
        self.in_flight.push_back(InFlightSlot {
            slot_idx,
            token,
            tex_key,
            mapped_ptr,
            submit_instant,
            frame_ts: frame.timestamp,
            _guard: guard,
        });
        Ok(())
    }

    fn recv_encoded_inner(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<(u64, Result<EncodedFrame>)>> {
        if self.session_poisoned {
            return Err(Error::Encoder("nvenc 会话已失效，需要重建".into()));
        }
        let Some(front_slot_idx) = self.in_flight.front().map(|s| s.slot_idx) else {
            return Ok(None);
        };
        let ready = match self.ops.wait_slot(front_slot_idx, timeout) {
            Ok(r) => r,
            Err(err) => {
                // 等待内核事件出错：绝不把失同步槽位放回空闲池，标记会话报废并延迟释放守卫至会话关闭后。
                self.poison_and_defer_in_flight();
                return Err(err.into_rc_error());
            }
        };
        if !ready {
            return Ok(None);
        }

        let slot = self.in_flight.pop_front().expect("front checked non-empty");
        let copy_res = self.ops.lock_and_copy_bitstream(slot.slot_idx);
        // 硬件事件已触发并完成拷贝：解除映射、释放槽位与在途纹理守卫。
        self.ops.unmap_resource(slot.mapped_ptr);
        self.slot_busy[slot.slot_idx] = false;
        drop(slot._guard);

        let elapsed_us =
            u32::try_from(slot.submit_instant.elapsed().as_micros()).unwrap_or(u32::MAX);
        let done_ts = Timestamp(slot.frame_ts.0.wrapping_add(elapsed_us));

        // 排空到 in_flight == 0 时立即原子应用挂起的热改码率或单帧 VBV 恢复；若遇 DeviceLost/Fatal 直接上抛会话级错误。
        if self.in_flight.is_empty() && self.pending_reconfig.is_some() {
            self.apply_pending_reconfig()?;
        }
        self.maybe_restore_single_frame_vbv()?;

        let out = match copy_res {
            Ok((data, raw_pic_type)) => {
                let is_idr = raw_pic_type == 3; // NV_ENC_PIC_TYPE_IDR（最终由 GuardedEncoder 按真实码流二次裁决）
                Ok(EncodedFrame {
                    data,
                    kind: if is_idr { FrameKind::Idr } else { FrameKind::P },
                    is_keyframe: is_idr,
                    encode_done_ts: done_ts,
                })
            }
            Err(err) => {
                self.idr_pending = true;
                Err(err.into_rc_error())
            }
        };
        Ok(Some((slot.token, out)))
    }

    /// 获取或注册输入纹理句柄（LRU 缓存，绝不淘汰正在 `in_flight` 的纹理）。
    fn get_or_register(
        &mut self,
        tex_key: usize,
        owner: O::TexOwner,
    ) -> std::result::Result<usize, NvencErr> {
        self.use_tick = self.use_tick.wrapping_add(1);
        let tick = self.use_tick;
        if let Some(entry) = self.reg_cache.iter_mut().find(|e| e.tex_key == tex_key) {
            entry.last_used = tick;
            drop(owner);
            return Ok(entry.reg_ptr);
        }

        if self.reg_cache.len() >= MAX_REG_CACHE {
            // 优先淘汰最久未用且不在任何 in_flight 槽位中的空闲纹理。
            let evict_idx = self
                .reg_cache
                .iter()
                .enumerate()
                .filter(|(_, e)| !self.in_flight.iter().any(|f| f.tex_key == e.tex_key))
                .min_by_key(|(_, e)| e.last_used)
                .map(|(idx, _)| idx);
            if let Some(idx) = evict_idx {
                let evicted = self.reg_cache.swap_remove(idx);
                // 顺序铁律：先 unregister 再释放纹理强引用，防止驱动访问已释放显存。
                self.ops.unregister_resource(evicted.reg_ptr);
                drop(evicted._owner);
            }
        }

        let reg_ptr = self.ops.register_resource(tex_key)?;
        self.reg_cache.push(RegEntry {
            tex_key,
            reg_ptr,
            _owner: owner,
            last_used: tick,
        });
        Ok(reg_ptr)
    }

    fn alloc_free_slot(&self) -> Option<usize> {
        self.slot_busy.iter().position(|&busy| !busy)
    }

    fn apply_pending_reconfig(&mut self) -> Result<()> {
        if self.session_poisoned || !self.in_flight.is_empty() {
            return Ok(());
        }
        let Some(pending) = self.pending_reconfig.take() else {
            return Ok(());
        };
        if !self.dynamic_bitrate_enabled {
            return Ok(());
        }
        let vbv_bits = compute_vbv_bits(pending.bitrate_bps, self.cfg.fps);
        match self
            .ops
            .reconfigure(pending.bitrate_bps, vbv_bits, pending.manual)
        {
            Ok(()) => {
                self.cfg.bitrate_bps = pending.bitrate_bps;
                self.manual_qp_active =
                    pending.manual && pending.bitrate_bps <= MANUAL_QP_CLAMP_MAX_BPS;
                self.sparse_idr.update_bitrate(pending.bitrate_bps);
                self.pending_restore_single_vbv = false;
                tracing::debug!(
                    "[rc-encode-nvenc] 零重建热更新码率={} bps, vbv={} bits (manual={})",
                    pending.bitrate_bps,
                    vbv_bits,
                    pending.manual
                );
                Ok(())
            }
            Err(NvencErr::Unsupported(msg)) => {
                if self.sparse_idr.is_sparse_vbv_active() {
                    // 硬件当前停留在抬升后的稀疏恢复码率/大 VBV 上，若无法切回目标码率必须毒化会话强制重建，
                    // 严禁静默留在大码率上继续编码。
                    self.poison_and_defer_in_flight();
                    return Err(NvencErr::Unsupported(msg).into_rc_error());
                }
                // 锁存不支持动态码率，避免后续 BWE 反复暂停流水线排空。
                self.dynamic_bitrate_enabled = false;
                tracing::warn!(
                    "[rc-encode-nvenc] 驱动不支持动态热改码率，已禁用后续排空（保持 {} bps）：{msg}",
                    self.cfg.bitrate_bps
                );
                Ok(())
            }
            Err(NvencErr::Busy(msg)) => {
                tracing::warn!(
                    "[rc-encode-nvenc] 热改码率被驱动暂拒（保持 {} bps）：{msg}",
                    self.cfg.bitrate_bps
                );
                Ok(())
            }
            Err(err) => {
                self.poison_and_defer_in_flight();
                Err(err.into_rc_error())
            }
        }
    }

    fn maybe_restore_single_frame_vbv(&mut self) -> Result<()> {
        if !self.pending_restore_single_vbv
            || !self.sparse_idr.is_sparse_vbv_active()
            || !self.in_flight.is_empty()
            || !self.dynamic_bitrate_enabled
            || self.session_poisoned
        {
            return Ok(());
        }
        let base_vbv = compute_vbv_bits(self.cfg.bitrate_bps, self.cfg.fps);
        // 还原真实码率与单帧 VBV 走标准 `reconfigure`：若驱动拒绝（含 Unsupported/InvalidParam），
        // 严禁静默清除标记把硬件留在高码率/大 VBV 上，必须毒化会话触发安全重建。
        match self
            .ops
            .reconfigure(self.cfg.bitrate_bps, base_vbv, self.manual_qp_active)
        {
            Ok(()) => {
                self.sparse_idr.record_single_frame_restored();
                self.pending_restore_single_vbv = false;
                Ok(())
            }
            Err(NvencErr::Busy(_)) => Ok(()),
            Err(err) => {
                self.poison_and_defer_in_flight();
                Err(err.into_rc_error())
            }
        }
    }

    /// 毒化会话并将尚未确认同步完成的在途守卫移交至 `deferred_guards`（在 `ops` 销毁后再释放）。
    fn poison_and_defer_in_flight(&mut self) {
        self.session_poisoned = true;
        self.pending_reconfig = None;
        self.pending_restore_single_vbv = false;
        while let Some(slot) = self.in_flight.pop_front() {
            self.ops.unmap_resource(slot.mapped_ptr);
            self.deferred_guards.push(slot._guard);
        }
    }

    /// 排空全部在途槽位（严格遵守每槽 50ms 上限，绝不调用阻塞 lock 击穿上限）。
    ///
    /// 返回 `Ok(())` 表示全部在途槽位均已由硬件正常完成并清理；
    /// 若任意槽位超时或等待出错，置 `session_poisoned = true`，将未同步守卫推入 `deferred_guards`
    /// 等待 `nvEncDestroyEncoder` 完成后再释放，绝不复用坏槽位或提前解锁在途纹理。
    fn drain_in_flight_bounded(&mut self, for_drop: bool) -> Result<()> {
        let _ = for_drop;
        let mut drain_err: Option<Error> = None;
        while let Some(slot) = self.in_flight.pop_front() {
            if self.session_poisoned {
                self.ops.unmap_resource(slot.mapped_ptr);
                self.deferred_guards.push(slot._guard);
                continue;
            }
            match self.ops.wait_slot(slot.slot_idx, FLUSH_SLOT_TIMEOUT) {
                Ok(true) => {
                    let _ = self.ops.lock_and_copy_bitstream(slot.slot_idx);
                    self.ops.reset_slot_event(slot.slot_idx);
                    self.ops.unmap_resource(slot.mapped_ptr);
                    self.slot_busy[slot.slot_idx] = false;
                    drop(slot._guard);
                }
                Ok(false) => {
                    // 硬件在 50ms 内未完成：严禁调用阻塞 lock 击穿上限，也不提前释放纹理守卫！
                    self.session_poisoned = true;
                    self.pending_reconfig = None;
                    self.pending_restore_single_vbv = false;
                    self.ops.unmap_resource(slot.mapped_ptr);
                    self.deferred_guards.push(slot._guard);
                    drain_err.get_or_insert_with(|| {
                        Error::Encoder("nvenc 排空在途槽位超时，会话需重建".into())
                    });
                }
                Err(err) => {
                    self.session_poisoned = true;
                    self.pending_reconfig = None;
                    self.pending_restore_single_vbv = false;
                    self.ops.unmap_resource(slot.mapped_ptr);
                    self.deferred_guards.push(slot._guard);
                    drain_err.get_or_insert_with(|| err.into_rc_error());
                }
            }
        }
        if let Some(err) = drain_err {
            Err(err)
        } else {
            Ok(())
        }
    }

    fn clear_reg_cache(&mut self) {
        for entry in self.reg_cache.drain(..) {
            self.ops.unregister_resource(entry.reg_ptr);
            if self.session_poisoned {
                self.deferred_owners.push(entry._owner);
            } else {
                drop(entry._owner);
            }
        }
    }
}

impl<O: NvencOps> Drop for NvencEngine<O> {
    fn drop(&mut self) {
        // 严格销毁序：① 排空在途并 unmap + 释放 InFlightTextureGuard → ② 注销并释放注册表纹理 → ③ 销毁 ops
        let _ = self.drain_in_flight_bounded(true);
        self.clear_reg_cache();
    }
}

/// 以有符号 32 位回绕差值计算 `deadline - frame_ts`，正确跨越 71.6 分钟 `u32::MAX` 边界。
#[inline]
fn remaining_budget_us(deadline_ts: Timestamp, frame_ts: Timestamp) -> i32 {
    deadline_ts.0.wrapping_sub(frame_ts.0) as i32
}

impl<O: NvencOps> Encoder for NvencEngine<O> {
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
        deadline_ts: Timestamp,
    ) -> Result<EncodedFrame> {
        if self.session_poisoned {
            return Err(Error::Encoder("nvenc 会话已失效，需要重建".into()));
        }
        if !self.in_flight.is_empty() {
            self.drain_in_flight_bounded(false)?;
        }
        if self.pending_reconfig.is_some() {
            self.apply_pending_reconfig()?;
        }
        let rem = remaining_budget_us(deadline_ts, frame.timestamp);
        if rem < 0 {
            return Err(Error::Timeout(Duration::ZERO));
        }
        self.sync_token = self.sync_token.wrapping_add(1);
        let tok = self.sync_token;
        self.submit_encode(tok, frame, force_idr, deadline_ts)?;
        let budget_us = (rem as u32).clamp(5_000, 200_000);
        let wait = Duration::from_micros(u64::from(budget_us));
        match self.recv_encoded(wait)? {
            Some((_, res)) => res,
            None => {
                // 超时后尝试有界排空；若硬件挂起则直接标记会话报废返回致命错促发重建。
                self.drain_in_flight_bounded(false)?;
                self.idr_pending = true;
                Err(Error::Timeout(wait))
            }
        }
    }

    fn capabilities(&self) -> EncoderCaps {
        EncoderCaps {
            codec: self.cfg.codec,
            hardware: true,
            max_resolution: self.ops.max_resolution(),
            bitstream_format: match self.cfg.codec {
                Codec::H264 | Codec::Hevc => BitstreamFormat::AnnexB,
                Codec::Av1 => BitstreamFormat::Obu,
            },
            profiles: match self.cfg.codec {
                Codec::H264 => &[100],
                Codec::Hevc => &[1],
                Codec::Av1 => &[0],
            },
        }
    }

    fn set_bitrate(&mut self, bps: u32) -> Result<()> {
        if bps == 0 {
            return Err(Error::InvalidConfig("bitrate must be > 0".into()));
        }
        if !self.dynamic_bitrate_enabled || self.session_poisoned {
            return Ok(());
        }
        if bps == self.cfg.bitrate_bps
            && !self.manual_qp_active
            && self.pending_reconfig.is_none()
            && !self.sparse_idr.is_sparse_vbv_active()
        {
            return Ok(());
        }
        // 自动 BWE 显式清除 manual 标记，确保退出手动低码率后立即恢复默认宽 QP 边界。
        self.pending_reconfig = Some(PendingReconfig {
            bitrate_bps: bps,
            manual: false,
        });
        if self.in_flight.is_empty() {
            self.apply_pending_reconfig()?;
        }
        Ok(())
    }

    fn set_bitrate_manual(&mut self, bps: u32) -> Result<()> {
        if bps == 0 {
            return Err(Error::InvalidConfig("bitrate must be > 0".into()));
        }
        if !self.dynamic_bitrate_enabled || self.session_poisoned {
            return Ok(());
        }
        self.pending_reconfig = Some(PendingReconfig {
            bitrate_bps: bps,
            manual: true,
        });
        if self.in_flight.is_empty() {
            self.apply_pending_reconfig()?;
        }
        Ok(())
    }

    fn request_idr(&mut self) {
        self.idr_pending = true;
    }

    fn flush(&mut self) -> Result<Vec<EncodedFrame>> {
        if self.session_poisoned {
            return Err(Error::Encoder("nvenc 会话已失效，需要重建".into()));
        }
        self.drain_in_flight_bounded(false)?;
        self.ops.flush_eos();
        self.idr_pending = true;
        if self.pending_reconfig.is_some() {
            self.apply_pending_reconfig()?;
        }
        self.maybe_restore_single_frame_vbv()?;
        Ok(Vec::new())
    }

    fn supports_pipelined_encode(&self) -> bool {
        self.ops.is_async_mode()
    }

    fn max_in_flight(&self) -> Option<usize> {
        Some(MAX_IN_FLIGHT)
    }

    fn submit_encode(
        &mut self,
        token: u64,
        frame: &CapturedFrame,
        force_idr: bool,
        deadline_ts: Timestamp,
    ) -> Result<()> {
        let res = self.submit_encode_inner(token, frame, force_idr, deadline_ts);
        if let Err(ref err) = res {
            self.log_encode_err_throttled("submit_encode", err);
        }
        res
    }

    fn recv_encoded(&mut self, timeout: Duration) -> Result<Option<(u64, Result<EncodedFrame>)>> {
        let res = self.recv_encoded_inner(timeout);
        match &res {
            Err(err) => self.log_encode_err_throttled("recv_encoded", err),
            Ok(Some((_, Err(err)))) => self.log_encode_err_throttled("recv_encoded_frame", err),
            _ => {}
        }
        res
    }

    fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    fn wants_idle_drain_for_pending_update(&self) -> bool {
        !self.session_poisoned
            && self.dynamic_bitrate_enabled
            && (self.pending_reconfig.is_some()
                || (self.pending_restore_single_vbv && self.sparse_idr.is_sparse_vbv_active()))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use rc_types::CaptureSeq;

    use super::*;

    struct MockTexDrop {
        live: Arc<AtomicUsize>,
    }
    impl Drop for MockTexDrop {
        fn drop(&mut self) {
            self.live.fetch_sub(1, Ordering::AcqRel);
        }
    }

    struct MockOps {
        async_mode: bool,
        next_reg: usize,
        registered: Vec<usize>,
        mapped: Vec<usize>,
        slot_data: [Option<(Vec<u8>, u32)>; MAX_IN_FLIGHT],
        slot_ready: [bool; MAX_IN_FLIGHT],
        reconfig_log: Vec<(u32, u32, bool)>,
        fail_encode_once: bool,
        live_owners: Arc<AtomicUsize>,
        live_guards: Arc<AtomicUsize>,
    }

    impl MockOps {
        fn new() -> Self {
            Self {
                async_mode: true,
                next_reg: 100,
                registered: Vec::new(),
                mapped: Vec::new(),
                slot_data: [None, None],
                slot_ready: [true, true],
                reconfig_log: Vec::new(),
                fail_encode_once: false,
                live_owners: Arc::new(AtomicUsize::new(0)),
                live_guards: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    impl NvencOps for MockOps {
        type TexOwner = MockTexDrop;
        type InFlightGuard = MockTexDrop;

        fn is_async_mode(&self) -> bool {
            self.async_mode
        }
        fn max_resolution(&self) -> Resolution {
            Resolution::new(4096, 2304)
        }
        fn prepare_input(
            &mut self,
            frame: &CapturedFrame,
            _expected: Resolution,
        ) -> std::result::Result<(usize, Self::TexOwner, Self::InFlightGuard), NvencErr> {
            let ptr = frame.seq.0 as usize;
            if ptr == 0 {
                return Err(NvencErr::Fatal("null mock texture".into()));
            }
            self.live_owners.fetch_add(1, Ordering::AcqRel);
            self.live_guards.fetch_add(1, Ordering::AcqRel);
            Ok((
                ptr,
                MockTexDrop {
                    live: Arc::clone(&self.live_owners),
                },
                MockTexDrop {
                    live: Arc::clone(&self.live_guards),
                },
            ))
        }
        fn register_resource(&mut self, _tex_key: usize) -> std::result::Result<usize, NvencErr> {
            self.next_reg += 1;
            let r = self.next_reg;
            self.registered.push(r);
            Ok(r)
        }
        fn unregister_resource(&mut self, reg_ptr: usize) {
            self.registered.retain(|&x| x != reg_ptr);
        }
        fn map_resource(&mut self, reg_ptr: usize) -> std::result::Result<usize, NvencErr> {
            let m = reg_ptr + 10_000;
            self.mapped.push(m);
            Ok(m)
        }
        fn unmap_resource(&mut self, mapped_ptr: usize) {
            self.mapped.retain(|&x| x != mapped_ptr);
        }
        fn encode_picture(
            &mut self,
            slot: usize,
            _mapped_ptr: usize,
            _width: u32,
            _height: u32,
            _frame_idx: u32,
            _timestamp_us: u64,
            force_idr: bool,
        ) -> std::result::Result<(), NvencErr> {
            if self.fail_encode_once {
                self.fail_encode_once = false;
                return Err(NvencErr::Busy("transient busy".into()));
            }
            let payload = if force_idr {
                vec![
                    0, 0, 0, 1, 0x67, 0x64, 0, 0x28, 0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80, 0, 0, 0,
                    1, 0x65, 0x88,
                ]
            } else {
                vec![0, 0, 0, 1, 0x41, 0x9A]
            };
            self.slot_data[slot] = Some((payload, if force_idr { 3 } else { 0 }));
            Ok(())
        }
        fn wait_slot(
            &mut self,
            slot: usize,
            _timeout: Duration,
        ) -> std::result::Result<bool, NvencErr> {
            Ok(self.slot_ready[slot])
        }
        fn lock_and_copy_bitstream(
            &mut self,
            slot: usize,
        ) -> std::result::Result<(Vec<u8>, u32), NvencErr> {
            self.slot_data[slot]
                .take()
                .ok_or_else(|| NvencErr::Fatal("empty slot".into()))
        }
        fn reconfigure(
            &mut self,
            bitrate_bps: u32,
            vbv_bits: u32,
            manual: bool,
        ) -> std::result::Result<(), NvencErr> {
            self.reconfig_log.push((bitrate_bps, vbv_bits, manual));
            Ok(())
        }
        fn flush_eos(&mut self) {}
    }

    fn fake_d3d_frame(ptr: usize, ts: u32) -> CapturedFrame {
        CapturedFrame {
            texture: rc_capture::FrameTexture::Cpu(rc_types::CpuFrame {
                data: Vec::new(),
                width: 1920,
                height: 1080,
                stride: 1920 * 4,
                format: rc_types::PixelFormat::Bgra8,
            }),
            timestamp: Timestamp(ts),
            dirty: None,
            seq: CaptureSeq(ptr as u64),
            is_repeat: false,
            resource_guard: None,
        }
    }

    #[test]
    fn two_deep_fifo_idle_drain_reconfig_and_zero_leaks_on_drop() {
        let ops = MockOps::new();
        let owners = Arc::clone(&ops.live_owners);
        let guards = Arc::clone(&ops.live_guards);
        let mut eng = NvencEngine::new(ops, EncoderConfig::default());
        assert!(eng.supports_pipelined_encode());

        // 提交 2 帧在途，第 3 帧立即背压拒收（绝不阻塞）
        eng.submit_encode(10, &fake_d3d_frame(0x1000, 100), true, Timestamp(50_000))
            .expect("submit 10");
        eng.submit_encode(11, &fake_d3d_frame(0x2000, 200), false, Timestamp(50_000))
            .expect("submit 11");
        assert_eq!(eng.in_flight_count(), 2);
        assert_eq!(guards.load(Ordering::Acquire), 2);
        assert!(matches!(
            eng.submit_encode(12, &fake_d3d_frame(0x3000, 300), false, Timestamp(50_000)),
            Err(Error::EncoderDroppedFrame { .. })
        ));

        // 在途期连续调整码率：合并为单次挂起更新，不立即中断硬件，声明 wants_idle_drain
        eng.set_bitrate(20_000_000).expect("set 20M");
        eng.set_bitrate_manual(4_000_000).expect("manual 4M");
        assert!(eng.wants_idle_drain_for_pending_update());
        assert!(eng.ops.reconfig_log.is_empty());

        // 按严格 FIFO 回收 10 → 11；回收 11 后 in_flight==0 自动落盘单次 4M manual 重配
        let (t10, r10) = eng.recv_encoded(Duration::from_millis(5)).unwrap().unwrap();
        assert_eq!(t10, 10);
        assert_eq!(r10.unwrap().kind, FrameKind::Idr);
        assert!(eng.wants_idle_drain_for_pending_update());

        let (t11, r11) = eng.recv_encoded(Duration::from_millis(5)).unwrap().unwrap();
        assert_eq!(t11, 11);
        assert_eq!(r11.unwrap().kind, FrameKind::P);
        assert!(!eng.wants_idle_drain_for_pending_update());
        assert_eq!(eng.ops.reconfig_log.len(), 1);
        assert_eq!(eng.ops.reconfig_log[0].0, 4_000_000);
        assert!(eng.ops.reconfig_log[0].2);
        assert_eq!(guards.load(Ordering::Acquire), 0);
        assert!(eng.ops.mapped.is_empty());

        // 验证注册表缓存复用与 LRU 淘汰绝不淘汰在途纹理
        for i in 1..=12usize {
            let f = fake_d3d_frame(i * 0x1000, (i as u32) * 1000);
            eng.submit_encode(100 + i as u64, &f, false, Timestamp(200_000))
                .expect("submit ring");
            let _ = eng.recv_encoded(Duration::from_millis(5)).unwrap().unwrap();
        }
        assert!(eng.reg_cache.len() <= MAX_REG_CACHE);
        assert_eq!(eng.ops.registered.len(), eng.reg_cache.len());

        // 验证提交失败瞬时回滚（零 mapped/guard 泄漏）
        eng.ops.fail_encode_once = true;
        assert!(matches!(
            eng.submit_encode(999, &fake_d3d_frame(0x1000, 999), false, Timestamp(200_000)),
            Err(Error::EncoderDroppedFrame { .. })
        ));
        assert!(eng.ops.mapped.is_empty());
        assert_eq!(guards.load(Ordering::Acquire), 0);

        // Drop 时全部资源严格归零
        drop(eng);
        assert_eq!(owners.load(Ordering::Acquire), 0);
        assert_eq!(guards.load(Ordering::Acquire), 0);
    }

    #[test]
    fn duplicate_in_flight_tex_key_returns_dropped_without_killing_session() {
        let mut eng = NvencEngine::new(MockOps::new(), EncoderConfig::default());
        eng.submit_encode(1, &fake_d3d_frame(0x5000, 100), true, Timestamp(50_000))
            .expect("first submit");
        // 同一 tex_key 仍在途，二次提交必须拦截为 EncoderDroppedFrame（而非 MAP_FAILED 误杀会话）
        let err = eng
            .submit_encode(2, &fake_d3d_frame(0x5000, 200), false, Timestamp(50_000))
            .unwrap_err();
        assert!(matches!(err, Error::EncoderDroppedFrame { .. }));
        // 会话仍健康，原帧正常回收
        let (tok, res) = eng.recv_encoded(Duration::from_millis(5)).unwrap().unwrap();
        assert_eq!(tok, 1);
        assert!(res.is_ok());
    }

    #[test]
    fn u32_timestamp_wraparound_does_not_false_timeout() {
        let mut eng = NvencEngine::new(MockOps::new(), EncoderConfig::default());
        let ts = u32::MAX - 5_000;
        let deadline = ts.wrapping_add(20_000); // 已回绕到 14_999
        eng.submit_encode(1, &fake_d3d_frame(0x1000, ts), true, Timestamp(deadline))
            .expect("wraparound deadline must not false-timeout");
        let _ = eng.recv_encoded(Duration::from_millis(5)).unwrap().unwrap();
    }

    #[test]
    fn flush_timeout_poisons_session_and_defers_guards_until_after_ops_drop() {
        let mut ops = MockOps::new();
        let owners = Arc::clone(&ops.live_owners);
        let guards = Arc::clone(&ops.live_guards);
        ops.slot_ready = [false, false];
        {
            let mut eng = NvencEngine::new(ops, EncoderConfig::default());
            eng.submit_encode(1, &fake_d3d_frame(0x1000, 100), true, Timestamp(50_000))
                .expect("submit");
            // 硬件未就绪时 flush 绝不阻塞 lock，标记会话报废并将未同步守卫延迟至 ops 销毁后释放
            assert!(matches!(eng.flush(), Err(Error::Encoder(_))));
            assert_eq!(guards.load(Ordering::Acquire), 1);
            assert!(!eng.wants_idle_drain_for_pending_update());
            // 毒化态下 set_bitrate 为安全无操作，不触发重配或排空
            eng.set_bitrate(4_000_000).expect("poisoned noop");
            assert!(!eng.wants_idle_drain_for_pending_update());
            assert!(matches!(
                eng.submit_encode(2, &fake_d3d_frame(0x2000, 200), false, Timestamp(50_000)),
                Err(Error::Encoder(_))
            ));
        }
        // Drop 后所有延迟守卫与注册纹理均归零
        assert_eq!(guards.load(Ordering::Acquire), 0);
        assert_eq!(owners.load(Ordering::Acquire), 0);
    }

    #[test]
    fn manual_to_auto_at_same_bitrate_restores_auto_qp_bounds() {
        let mut eng = NvencEngine::new(MockOps::new(), EncoderConfig::default());
        eng.set_bitrate_manual(3_000_000).expect("manual 3M");
        eng.set_bitrate(3_000_000).expect("auto 3M");
        assert_eq!(eng.ops.reconfig_log.len(), 2);
        assert!(eng.ops.reconfig_log[0].2);
        assert!(!eng.ops.reconfig_log[1].2);
    }

    #[test]
    fn sparse_idr_reset_triggers_idle_drain_and_restores_single_frame_vbv_on_recv() {
        let cfg = EncoderConfig {
            codec: Codec::Hevc,
            resolution: Resolution::new(2560, 1440),
            fps: 165,
            bitrate_bps: 30_000_000,
            ..Default::default()
        };
        let mut eng = NvencEngine::new(MockOps::new(), cfg);

        // 帧 0：初始 IDR，不触发稀疏 Reset
        eng.submit_encode(
            1,
            &fake_d3d_frame(0x1000, 1_000_000),
            true,
            Timestamp(1_100_000),
        )
        .expect("init idr");
        assert!(!eng.wants_idle_drain_for_pending_update());
        let _ = eng.recv_encoded(Duration::from_millis(5)).unwrap().unwrap();
        assert!(eng.ops.reconfig_log.is_empty());

        // 帧 1：静屏 500 ms 后稀疏恢复 IDR，触发同 Level 60M + 224KB VBV Reset 并要求排空后立即还原
        eng.submit_encode(
            2,
            &fake_d3d_frame(0x2000, 1_500_000),
            true,
            Timestamp(1_600_000),
        )
        .expect("sparse idr");
        assert!(eng.wants_idle_drain_for_pending_update());
        assert_eq!(eng.ops.reconfig_log.len(), 1);
        assert_eq!(eng.ops.reconfig_log[0], (60_000_000, 1_792_000, false));

        // 稀疏 IDR 完成后立即无重置还原回 30M + 单帧 VBV，解除排空需求
        let _ = eng.recv_encoded(Duration::from_millis(5)).unwrap().unwrap();
        assert!(!eng.wants_idle_drain_for_pending_update());
        assert_eq!(eng.ops.reconfig_log.len(), 2);
        assert_eq!(
            eng.ops.reconfig_log[1],
            (30_000_000, compute_vbv_bits(30_000_000, 165), false)
        );
    }

    #[test]
    fn max_in_flight_declares_2_and_throttles_burst_error_logs() {
        let mut eng = NvencEngine::new(MockOps::new(), EncoderConfig::default());
        assert_eq!(eng.max_in_flight(), Some(MAX_IN_FLIGHT));
        eng.submit_encode(1, &fake_d3d_frame(0x1000, 100), true, Timestamp(50_000))
            .unwrap();
        eng.submit_encode(2, &fake_d3d_frame(0x2000, 200), false, Timestamp(50_000))
            .unwrap();
        // 连续超发触发队列满错误：首条立即打点，后续在 5s 窗口内限频累加 suppressed_err_logs
        for tok in 3..=6 {
            assert!(matches!(
                eng.submit_encode(
                    tok,
                    &fake_d3d_frame(0x3000 + tok as usize, 300),
                    false,
                    Timestamp(50_000)
                ),
                Err(Error::EncoderDroppedFrame { .. })
            ));
        }
        assert!(eng.last_err_log_at.is_some());
        assert_eq!(eng.suppressed_err_logs, 3);
    }
}

#[cfg(test)]
#[path = "engine_wrap_tests.rs"]
mod engine_wrap_tests;
