//! Intel oneVPL 2-deep 异步编码核心状态机（100% 纯安全 Rust，可脱离 GPU 全量单测）。
//!
//! 关键不变量（与 NVENC / AMF 引擎完全同构）：
//! 1. **零锁竞争 / 零死锁**：状态机由编码线程独占（`&mut self`），热路径无任何互斥锁；
//! 2. **零 1ms 轮询**：通过 `sync_slot(slot, timeout)` 直接内核阻塞等待 `MFXVideoCORE_SyncOperation`；
//! 3. **严格 FIFO `token` 保序**：`in_flight` 队列按提交序推进，`recv_encoded` 仅消费队首；
//! 4. **同纹理在途拦截**：同一 `tex_key` 仍在途时拒绝重复提交（返回 `EncoderDroppedFrame`），
//!    避免采集环覆盖或槽位表面冲突；
//! 5. **零重建热改码率**：`set_bitrate` / `set_bitrate_manual` 在 `in_flight > 0` 时暂存并合并，
//!    借 `wants_idle_drain_for_pending_update()` 排空在途帧后原子下发 `MFXVideoENCODE_Reset`；
//!    驱动不支持动态 Reset 时自动锁存 `dynamic_bitrate_enabled = false`，杜绝反复排空风暴；
//! 6. **安全销毁顺序**：未完成同步（超时/毒化）的纹理守卫转入 `deferred_guards`（声明在 `ops` 之后），
//!    确保 `WinVplOps::drop`（`MFXVideoENCODE_Close → MFXClose`）必先于未同步纹理释放，杜绝驱动 UAF。

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use rc_capture::CapturedFrame;
use rc_encode::{BitstreamFormat, Codec, EncodedFrame, Encoder, EncoderCaps, EncoderConfig};
use rc_types::{Error, FrameKind, Resolution, Result, Timestamp};

use crate::abi::MFX_FRAMETYPE_IDR;

/// 2-deep 异步在途槽位上限（与 `rabbitcontrol-core` 铁律 1 一致）。
pub const MAX_IN_FLIGHT: usize = 2;
/// `flush` / `Drop` 排空每个在途槽位的最大等待时间（防驱动异常卡死销毁线程）。
const FLUSH_SLOT_TIMEOUT: Duration = Duration::from_millis(50);
/// 编码错误告警限频窗口（防止高刷/驱动异常时刷爆日志）。
const ERR_LOG_THROTTLE: Duration = Duration::from_secs(5);

/// oneVPL 后端语义化错误分类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VplErr {
    /// 无可用 Intel oneVPL / QuickSync 硬件，或不支持该 codec / 分辨率 / 动态 Reset。
    Unsupported(String),
    /// 并发会话/显存资源受限。
    SessionLimit(String),
    /// 瞬时忙 / 需要先排空在途帧（非致命，对应 `EncoderDroppedFrame`）。
    Busy(String),
    /// 驱动 TDR / GPU Hang / D3D11 设备丢失。
    DeviceLost(String),
    /// 其他不可恢复编码错误。
    Fatal(String),
}

impl VplErr {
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

/// oneVPL 单种 codec 的硬件能力探测摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VplProbeInfo {
    /// 被测 codec。
    pub codec: Codec,
    /// 支持的最大宽度。
    pub max_width: u32,
    /// 支持的最大高度。
    pub max_height: u32,
    /// 是否启用了 `LowPower=ON`（VDENC 固定功能低延迟硬件管线）。
    pub low_power: bool,
    /// 是否支持运行期 `MFXVideoENCODE_Reset` 热改码率。
    pub dynamic_bitrate: bool,
}

/// 底层 oneVPL 硬件操作抽象（生产为 Windows `WinVplOps`，单测为 Mock）。
pub trait VplOps: Send {
    /// 在途槽位持有的纹理守卫类型（Windows 为 `Option<InFlightTextureGuard> + ID3D11Texture2D`）。
    type InFlightGuard: Send;

    /// 是否支持运行期动态热改码率。
    fn supports_dynamic_bitrate(&self) -> bool {
        true
    }

    /// 底层硬件会话允许的最大并发在途帧数（`1..=MAX_IN_FLIGHT`）。
    ///
    /// Intel `vpl-gpu-rt` 在 `AsyncDepth > 1 && EncodedOrder == 0` 时会强制开启 1 帧内部缓冲
    /// （`hevcehw_base_task.cpp:36`），增加 16.7ms 端到端延迟并使首帧返回 `MFX_ERR_MORE_DATA`；
    /// 因此 Windows 真实会话固定 `AsyncDepth = 1`，此处同步收敛为 `1`，避免上层管线超发触发 `DEVICE_BUSY` 掉帧。
    fn max_concurrent_tasks(&self) -> usize {
        MAX_IN_FLIGHT
    }

    /// 本编码器声明的最大分辨率。
    fn max_resolution(&self) -> Resolution;

    /// 校验输入帧并提取 `(tex_key, in_flight_guard)`。
    fn prepare_input(
        &mut self,
        frame: &CapturedFrame,
        expected: Resolution,
    ) -> std::result::Result<(usize, Self::InFlightGuard), VplErr>;

    /// 提交一帧至指定槽位（`0..MAX_IN_FLIGHT`）；`remaining_budget_us` 为剩余调度预算（微秒）。
    fn encode_frame_async(
        &mut self,
        slot: usize,
        tex_key: usize,
        timestamp_us: u64,
        force_idr: bool,
        remaining_budget_us: i32,
    ) -> std::result::Result<(), VplErr>;

    /// 同步等待指定槽位完成；`Ok(true)` 就绪，`Ok(false)` 超时仍在执行。
    fn sync_slot(&mut self, slot: usize, timeout: Duration) -> std::result::Result<bool, VplErr>;

    /// 拷贝并清空指定槽位的已就绪码流缓冲，返回 `(bytes, mfx_frame_type)`。
    fn take_bitstream(&mut self, slot: usize) -> std::result::Result<(Vec<u8>, u16), VplErr>;

    /// 丢弃指定槽位残留的 `syncp` / 缓冲状态（用于异常/排空收尾）。
    fn discard_slot(&mut self, _slot: usize) {}

    /// 零重建热更新目标码率（仅在 `in_flight == 0` 时调用）。
    fn reset_bitrate(&mut self, bitrate_bps: u32, manual: bool) -> std::result::Result<(), VplErr>;

    /// 排空编码器内部残留帧（`flush` 用）；若驱动同步超时或硬件出错须返回 `Err` 触发毒化。
    fn drain_eos(&mut self) -> std::result::Result<Vec<(Vec<u8>, u16)>, VplErr> {
        Ok(Vec::new())
    }
}

struct InFlightSlot<G> {
    slot_idx: usize,
    token: u64,
    tex_key: usize,
    submit_instant: Instant,
    frame_ts: Timestamp,
    force_idr: bool,
    guard: G,
}

#[derive(Clone, Copy)]
struct PendingReconfig {
    bitrate_bps: u32,
    manual: bool,
}

/// 32 位微秒时间戳回绕安全剩余预算（规避 71.6 分钟回绕误判超时）。
#[inline]
pub fn remaining_budget_us(deadline_ts: Timestamp, frame_ts: Timestamp) -> i32 {
    deadline_ts.0.wrapping_sub(frame_ts.0) as i32
}

/// 墙钟耗时低于 10 分钟却出现落在 `[u32::MAX - 60s, u32::MAX]` 的模差，视为轻微倒退而非 71 分钟静置。
const BACKWARD_JITTER_MAX_US: u32 = 60_000_000;
const LONG_IDLE_WALL_THRESHOLD: Duration = Duration::from_secs(600);

/// 将 32 位回绕会话时钟展开为单调 64 位驱动 PTS（微秒），规避 71.58 分钟跳回 0 引发 oneVPL 90kHz PTS 倒退。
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

/// Intel oneVPL 2-deep 异步编码核心状态机。
///
/// **字段声明顺序即 Drop 顺序（不可随意调换）**：
/// 1. `in_flight`：正常已同步帧在 `Drop::drop` 中排空释放；未同步帧移入 `deferred_guards`；
/// 2. `ops`：`WinVplOps::drop` 执行 `MFXVideoENCODE_Close → MFXClose → MFXUnload`；
/// 3. `deferred_guards`：最后释放未同步/超时槽位的 `InFlightTextureGuard + ID3D11Texture2D`，
///    确保编码会话彻底关闭前，采集侧与 D3D11 不会覆盖或释放硬件仍可能引用的纹理。
pub struct VplEngine<O: VplOps> {
    in_flight: VecDeque<InFlightSlot<O::InFlightGuard>>,
    ops: O,
    deferred_guards: Vec<O::InFlightGuard>,
    cfg: EncoderConfig,
    slot_busy: [bool; MAX_IN_FLIGHT],
    sync_token_seq: u64,
    idr_pending: bool,
    pending_reconfig: Option<PendingReconfig>,
    dynamic_bitrate_enabled: bool,
    session_poisoned: bool,
    driver_pts: MonotonicDriverPts,
    last_err_log_at: Option<Instant>,
    suppressed_err_logs: u64,
}

impl<O: VplOps> VplEngine<O> {
    /// 构造 2-deep 异步 VPL 编码引擎。
    pub fn new(ops: O, cfg: EncoderConfig) -> Self {
        let dynamic_bitrate_enabled = ops.supports_dynamic_bitrate();
        Self {
            in_flight: VecDeque::with_capacity(MAX_IN_FLIGHT),
            ops,
            deferred_guards: Vec::new(),
            cfg,
            slot_busy: [false; MAX_IN_FLIGHT],
            sync_token_seq: 1,
            idr_pending: true,
            pending_reconfig: None,
            dynamic_bitrate_enabled,
            session_poisoned: false,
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
                "[rc-encode-vpl] encode error"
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
            return Err(Error::Encoder("vpl 会话已失效，需要重建".into()));
        }
        if self.in_flight.is_empty() && self.pending_reconfig.is_some() {
            self.apply_pending_reconfig()?;
        }
        let max_tasks = self.ops.max_concurrent_tasks().clamp(1, MAX_IN_FLIGHT);
        if self.in_flight.len() >= max_tasks {
            return Err(Error::EncoderDroppedFrame {
                msg: format!("vpl {max_tasks}-deep in-flight queue full"),
            });
        }
        let Some(slot_idx) = self.alloc_free_slot() else {
            return Err(Error::EncoderDroppedFrame {
                msg: "vpl 2-deep in-flight queue full".into(),
            });
        };
        let rem_budget_us = remaining_budget_us(deadline_ts, frame.timestamp);
        if rem_budget_us < 0 {
            return Err(Error::Timeout(Duration::ZERO));
        }

        let (tex_key, guard) = self
            .ops
            .prepare_input(frame, self.cfg.resolution)
            .map_err(VplErr::into_rc_error)?;

        if self.in_flight.iter().any(|s| s.tex_key == tex_key) {
            drop(guard);
            return Err(Error::EncoderDroppedFrame {
                msg: "vpl texture already in flight".into(),
            });
        }

        let submit_instant = Instant::now();
        let idr = force_idr || self.idr_pending;
        let (driver_pts_us, unwrapped_us, next_raw) =
            self.driver_pts.peek(frame.timestamp.0, submit_instant);
        if let Err(err) =
            self.ops
                .encode_frame_async(slot_idx, tex_key, driver_pts_us, idr, rem_budget_us)
        {
            self.ops.discard_slot(slot_idx);
            if matches!(err, VplErr::DeviceLost(_) | VplErr::Fatal(_)) {
                // 表面可能已被驱动锁定：推入 deferred_guards，待会话关闭后再释放！
                self.deferred_guards.push(guard);
                self.poison_and_defer_in_flight();
            } else {
                drop(guard);
            }
            return Err(err.into_rc_error());
        }

        self.driver_pts
            .commit(driver_pts_us, unwrapped_us, next_raw, submit_instant);
        if idr {
            self.idr_pending = false;
        }
        self.slot_busy[slot_idx] = true;
        self.in_flight.push_back(InFlightSlot {
            slot_idx,
            token,
            tex_key,
            submit_instant,
            frame_ts: frame.timestamp,
            force_idr: idr,
            guard,
        });
        Ok(())
    }

    fn recv_encoded_inner(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<(u64, Result<EncodedFrame>)>> {
        if self.session_poisoned {
            return Err(Error::Encoder("vpl 会话已失效，需要重建".into()));
        }
        let Some(front_slot_idx) = self.in_flight.front().map(|s| s.slot_idx) else {
            return Ok(None);
        };
        let ready = match self.ops.sync_slot(front_slot_idx, timeout) {
            Ok(r) => r,
            Err(err) => {
                self.poison_and_defer_in_flight();
                return Err(err.into_rc_error());
            }
        };
        if !ready {
            return Ok(None);
        }

        let slot = self.in_flight.pop_front().expect("front checked non-empty");
        let take_res = self.ops.take_bitstream(slot.slot_idx);
        self.slot_busy[slot.slot_idx] = false;
        drop(slot.guard);

        let elapsed_us =
            u32::try_from(slot.submit_instant.elapsed().as_micros()).unwrap_or(u32::MAX);
        let done_ts = Timestamp(slot.frame_ts.0.wrapping_add(elapsed_us));

        if self.in_flight.is_empty() && self.pending_reconfig.is_some() {
            self.apply_pending_reconfig()?;
        }

        let out = match take_res {
            Ok((data, ftype)) if !data.is_empty() => {
                let is_idr = Self::classify_idr(ftype, slot.force_idr);
                Ok(EncodedFrame {
                    data,
                    kind: if is_idr { FrameKind::Idr } else { FrameKind::P },
                    is_keyframe: is_idr,
                    encode_done_ts: done_ts,
                })
            }
            Ok(_) => {
                self.idr_pending = true;
                Err(Error::EncoderDroppedFrame {
                    msg: "vpl produced empty bitstream".into(),
                })
            }
            Err(err) => {
                self.idr_pending = true;
                if matches!(err, VplErr::DeviceLost(_) | VplErr::Fatal(_)) {
                    self.poison_and_defer_in_flight();
                }
                Err(err.into_rc_error())
            }
        };
        Ok(Some((slot.token, out)))
    }

    /// 借用底层 ops（测试或诊断用）。
    pub fn ops(&self) -> &O {
        &self.ops
    }

    fn alloc_free_slot(&self) -> Option<usize> {
        self.slot_busy.iter().position(|&busy| !busy)
    }

    /// 毒化会话并将所有尚未确认同步完成的在途守卫延迟到 `ops` 销毁之后再释放。
    fn poison_and_defer_in_flight(&mut self) {
        self.session_poisoned = true;
        self.pending_reconfig = None;
        while let Some(slot) = self.in_flight.pop_front() {
            self.ops.discard_slot(slot.slot_idx);
            self.deferred_guards.push(slot.guard);
        }
    }

    fn apply_pending_reconfig(&mut self) -> Result<()> {
        if self.session_poisoned || !self.in_flight.is_empty() {
            return Ok(());
        }
        let Some(upd) = self.pending_reconfig.take() else {
            return Ok(());
        };
        if !self.dynamic_bitrate_enabled {
            return Ok(());
        }
        match self.ops.reset_bitrate(upd.bitrate_bps, upd.manual) {
            Ok(()) => {
                self.cfg.bitrate_bps = upd.bitrate_bps;
                Ok(())
            }
            Err(VplErr::Unsupported(msg)) => {
                // 驱动不支持动态 Reset：锁存关闭，保持原 cfg.bitrate_bps，避免后续反复停顿排空风暴。
                tracing::debug!(
                    bitrate_bps = upd.bitrate_bps,
                    msg,
                    "VPL MFXVideoENCODE_Reset unsupported; disabling dynamic bitrate"
                );
                self.dynamic_bitrate_enabled = false;
                Ok(())
            }
            Err(VplErr::Busy(msg)) => {
                tracing::debug!(
                    bitrate_bps = upd.bitrate_bps,
                    msg,
                    "VPL MFXVideoENCODE_Reset temporarily busy; keeping current bitrate"
                );
                Ok(())
            }
            Err(err) => {
                self.poison_and_defer_in_flight();
                Err(err.into_rc_error())
            }
        }
    }

    fn classify_idr(frame_type: u16, force_idr: bool) -> bool {
        (frame_type & MFX_FRAMETYPE_IDR) != 0 || force_idr
    }

    /// 有界排空全部在途帧（`flush` / `Drop` / 同步超时恢复）。
    ///
    /// - 已正常 `SyncOperation` 完成的槽位立刻归还守卫与槽位；
    /// - 超时或 sync 出错的槽位**不**立即释放守卫，而是推入 `deferred_guards`，
    ///   等待 `WinVplOps::drop` 关闭 MFX 会话后再统一释放，杜绝驱动异步读取 UAF。
    fn drain_in_flight_bounded(&mut self, collect_output: bool) -> Result<Vec<EncodedFrame>> {
        let mut out = Vec::new();
        let mut poisoned_err: Option<Error> = None;

        while let Some(slot) = self.in_flight.pop_front() {
            if self.session_poisoned {
                self.ops.discard_slot(slot.slot_idx);
                self.deferred_guards.push(slot.guard);
                continue;
            }
            match self.ops.sync_slot(slot.slot_idx, FLUSH_SLOT_TIMEOUT) {
                Ok(true) => {
                    if collect_output {
                        if let Ok((data, ftype)) = self.ops.take_bitstream(slot.slot_idx) {
                            if !data.is_empty() {
                                let elapsed_us =
                                    u32::try_from(slot.submit_instant.elapsed().as_micros())
                                        .unwrap_or(u32::MAX);
                                let is_idr = Self::classify_idr(ftype, slot.force_idr);
                                out.push(EncodedFrame {
                                    data,
                                    kind: if is_idr { FrameKind::Idr } else { FrameKind::P },
                                    is_keyframe: is_idr,
                                    encode_done_ts: Timestamp(
                                        slot.frame_ts.0.wrapping_add(elapsed_us),
                                    ),
                                });
                            }
                        }
                    } else {
                        self.ops.discard_slot(slot.slot_idx);
                    }
                    self.slot_busy[slot.slot_idx] = false;
                    drop(slot.guard);
                }
                Ok(false) => {
                    tracing::warn!(
                        slot = slot.slot_idx,
                        token = slot.token,
                        "VPL drain timeout after {:?}; poisoning session and deferring guard release",
                        FLUSH_SLOT_TIMEOUT
                    );
                    self.session_poisoned = true;
                    self.ops.discard_slot(slot.slot_idx);
                    self.deferred_guards.push(slot.guard);
                    poisoned_err.get_or_insert_with(|| {
                        Error::Encoder("VPL drain timed out; session poisoned".into())
                    });
                }
                Err(err) => {
                    tracing::warn!(
                        slot = slot.slot_idx,
                        token = slot.token,
                        err = ?err,
                        "VPL drain sync error; poisoning session and deferring guard release"
                    );
                    self.session_poisoned = true;
                    self.ops.discard_slot(slot.slot_idx);
                    self.deferred_guards.push(slot.guard);
                    poisoned_err.get_or_insert_with(|| err.into_rc_error());
                }
            }
        }

        if let Some(err) = poisoned_err {
            Err(err)
        } else {
            Ok(out)
        }
    }
}

impl<O: VplOps> Drop for VplEngine<O> {
    fn drop(&mut self) {
        let _ = self.drain_in_flight_bounded(false);
    }
}

impl<O: VplOps> Encoder for VplEngine<O> {
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
        deadline_ts: Timestamp,
    ) -> Result<EncodedFrame> {
        let rem = remaining_budget_us(deadline_ts, frame.timestamp);
        if rem < 0 {
            return Err(Error::Timeout(Duration::ZERO));
        }
        let tok = self.sync_token_seq;
        self.sync_token_seq = self.sync_token_seq.wrapping_add(1).max(1);
        self.submit_encode(tok, frame, force_idr, deadline_ts)?;
        let budget_us = (rem as u32).clamp(5_000, 200_000);
        let wait = Duration::from_micros(u64::from(budget_us));
        match self.recv_encoded(wait)? {
            Some((_, res)) => res,
            None => {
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
        if bps == self.cfg.bitrate_bps && self.pending_reconfig.is_none() {
            return Ok(());
        }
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
            return Err(Error::Encoder("vpl 会话已失效，需要重建".into()));
        }
        let mut out = self.drain_in_flight_bounded(true)?;
        let eos_frames = match self.ops.drain_eos() {
            Ok(v) => v,
            Err(err) => {
                self.poison_and_defer_in_flight();
                return Err(err.into_rc_error());
            }
        };
        for (data, ftype) in eos_frames {
            if !data.is_empty() {
                let is_idr = Self::classify_idr(ftype, false);
                out.push(EncodedFrame {
                    data,
                    kind: if is_idr { FrameKind::Idr } else { FrameKind::P },
                    is_keyframe: is_idr,
                    encode_done_ts: Timestamp(0),
                });
            }
        }
        self.idr_pending = true;
        if self.pending_reconfig.is_some() {
            self.apply_pending_reconfig()?;
        }
        Ok(out)
    }

    fn supports_pipelined_encode(&self) -> bool {
        true
    }

    fn max_in_flight(&self) -> Option<usize> {
        // 保持返回 Some(MAX_IN_FLIGHT)（2），令上层 Scheduler 在 req_rx 保留 1 帧预备槽
        // 避免 DropReason::Budget；底层硬件单并发由 wants_idle_drain_for_pending_update() 精确门控。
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
        if self.session_poisoned {
            return false;
        }
        let max_tasks = self.ops.max_concurrent_tasks().clamp(1, MAX_IN_FLIGHT);
        (self.dynamic_bitrate_enabled && self.pending_reconfig.is_some())
            || self.in_flight.len() >= max_tasks
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
