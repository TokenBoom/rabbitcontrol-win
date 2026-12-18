//! AMD AMF 2-deep 异步编码核心状态机（100% 纯安全 Rust，可脱离 GPU 全量单测）。
//!
//! 关键不变量（与 NVENC / oneVPL 引擎完全同构）：
//! 1. **零锁竞争 / 零死锁**：状态机由编码线程独占（`&mut self`），热路径无任何互斥锁；
//! 2. **零 1ms 忙等风暴**：通过 `query_output(timeout)` 使用 AMF 内核级 `QueryTimeout` 阻塞等待；
//! 3. **严格 FIFO `token` 保序**：`in_flight` 队列按提交序推进，`recv_encoded` 仅消费队首；
//! 4. **同纹理在途拦截**：同一 `tex_key` 仍在途时拒绝重复提交（返回 `EncoderDroppedFrame`），
//!    避免采集环覆盖尚未被 VCN 读完的纹理；
//! 5. **零重建热改码率**：`set_bitrate` / `set_bitrate_manual` 在 `in_flight > 0` 时暂存并合并，
//!    借 `wants_idle_drain_for_pending_update()` 排空在途帧后通过 `SetProperty` 原子更新，
//!    并在驱动不支持动态改码率时自动锁存关闭，彻底杜绝 BWE 排空风暴；
//! 6. **异常隔离与防挂死**：排空超时或致命错误时先 `flush_component` 释放驱动持有的输入表面、
//!    再清空 `in_flight` 归还全部 `InFlightTextureGuard`，绝不挂死或滞留纹理守卫。

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use rc_capture::CapturedFrame;
use rc_encode::{BitstreamFormat, Codec, EncodedFrame, Encoder, EncoderCaps, EncoderConfig};
use rc_types::{Error, FrameKind, Resolution, Result, Timestamp};

/// 2-deep 异步在途槽位上限（与 `rabbitcontrol-core` 铁律 1 一致）。
pub const MAX_IN_FLIGHT: usize = 2;
/// `flush` / `Drop` 排空每个在途帧的最大等待时间（防驱动异常卡死销毁线程）。
const FLUSH_SLOT_TIMEOUT: Duration = Duration::from_millis(50);
/// 编码错误告警限频窗口（防止高刷/驱动异常时刷爆日志）。
const ERR_LOG_THROTTLE: Duration = Duration::from_secs(5);
/// 手动低码率收紧 QP 边界的码率上限（6 Mbps，与 NVENC 策略一致）。
pub const MANUAL_QP_CLAMP_MAX_BPS: u32 = 6_000_000;

/// AMF 后端语义化错误分类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AmfErr {
    /// 无可用 AMD AMF 硬件或不支持该 codec / 分辨率 / 动态属性。
    Unsupported(String),
    /// 并发会话/显存资源受限。
    SessionLimit(String),
    /// 瞬时输入队列满 / 需先排空输出（非致命，对应 `EncoderDroppedFrame`）。
    Busy(String),
    /// 驱动 TDR / D3D11 设备丢失。
    DeviceLost(String),
    /// 其他不可恢复编码错误。
    Fatal(String),
}

impl AmfErr {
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

/// AMF `query_output` 的语义化返回状态（显式区分暂未就绪与 EOS 排空结束）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AmfQueryOutcome {
    /// 取出一帧编码输出 `(bitstream_bytes, is_keyframe)`。
    Frame(Vec<u8>, bool),
    /// 在 `timeout` 内暂无就绪输出（`AMF_REPEAT`）。
    Pending,
    /// 编码器已到达 EOS（`AMF_EOF`，仅 `Drain()` 排空期间合法）。
    Eof,
}

/// AMF 单种 codec 的硬件能力探测摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmfProbeInfo {
    /// 被测 codec。
    pub codec: Codec,
    /// 支持的最大宽度。
    pub max_width: u32,
    /// 支持的最大高度。
    pub max_height: u32,
    /// 是否支持运行期热改码率。
    pub dynamic_bitrate: bool,
}

/// 底层 AMF 硬件操作抽象（生产为 Windows `WinAmfOps`，单测为 Mock）。
pub trait AmfOps: Send {
    /// 在途槽位持有的纹理守卫类型（Windows 为 `Option<InFlightTextureGuard> + ID3D11Texture2D`）。
    type InFlightGuard: Send;

    /// 是否支持运行期动态热改码率。
    fn supports_dynamic_bitrate(&self) -> bool {
        true
    }

    /// 本编码器声明的最大分辨率。
    fn max_resolution(&self) -> Resolution;

    /// 校验输入帧并提取 `(tex_key, in_flight_guard)`。
    fn prepare_input(
        &mut self,
        frame: &CapturedFrame,
        expected: Resolution,
    ) -> std::result::Result<(usize, Self::InFlightGuard), AmfErr>;

    /// 提交零拷贝 D3D11 纹理至 AMF 编码器。
    fn submit_input(
        &mut self,
        tex_key: usize,
        timestamp_us: u64,
        force_idr: bool,
    ) -> std::result::Result<(), AmfErr>;

    /// 内核阻塞等待并取出一帧编码输出。
    fn query_output(&mut self, timeout: Duration) -> std::result::Result<AmfQueryOutcome, AmfErr>;

    /// 零重建热更新目标码率与 VBV（仅在 `in_flight == 0` 时调用）。
    fn update_bitrate(&mut self, bitrate_bps: u32, manual: bool)
        -> std::result::Result<(), AmfErr>;

    /// 发起排空（`AMFComponent::Drain`），令编码器吐出全部在途缓冲帧。
    fn drain_component(&mut self) {}

    /// 清空并复位 AMF 内部队列（`AMFComponent::Flush`，解除输入表面引用并清除 EOF 状态）。
    fn flush_component(&mut self);
}

struct InFlightItem<G> {
    token: u64,
    tex_key: usize,
    submit_instant: Instant,
    frame_ts: Timestamp,
    force_idr: bool,
    _guard: G,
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

/// 将 32 位回绕会话时钟展开为单调 64 位驱动 PTS（微秒），规避 71.58 分钟跳回 0 引发 AMF HRD/码控异常。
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

/// AMD AMF 2-deep 异步编码核心状态机。
pub struct AmfEngine<O: AmfOps> {
    ops: O,
    cfg: EncoderConfig,
    in_flight: VecDeque<InFlightItem<O::InFlightGuard>>,
    sync_token_seq: u64,
    idr_pending: bool,
    pending_reconfig: Option<PendingReconfig>,
    manual_qp_active: bool,
    dynamic_bitrate_enabled: bool,
    session_poisoned: bool,
    driver_pts: MonotonicDriverPts,
    last_err_log_at: Option<Instant>,
    suppressed_err_logs: u64,
}

impl<O: AmfOps> AmfEngine<O> {
    /// 构造 2-deep 异步 AMF 编码引擎。
    pub fn new(ops: O, cfg: EncoderConfig) -> Self {
        let dynamic_bitrate_enabled = ops.supports_dynamic_bitrate();
        Self {
            ops,
            cfg,
            in_flight: VecDeque::with_capacity(MAX_IN_FLIGHT),
            sync_token_seq: 1,
            idr_pending: true,
            pending_reconfig: None,
            manual_qp_active: false,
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
                "[rc-encode-amf] encode error"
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
            return Err(Error::Encoder("amf 会话已失效，需要重建".into()));
        }
        if self.in_flight.is_empty() && self.pending_reconfig.is_some() {
            self.apply_pending_reconfig()?;
        }
        if self.in_flight.len() >= MAX_IN_FLIGHT {
            return Err(Error::EncoderDroppedFrame {
                msg: "amf 2-deep in-flight queue full".into(),
            });
        }
        if remaining_budget_us(deadline_ts, frame.timestamp) < 0 {
            return Err(Error::Timeout(Duration::ZERO));
        }

        let (tex_key, guard) = self
            .ops
            .prepare_input(frame, self.cfg.resolution)
            .map_err(AmfErr::into_rc_error)?;

        if self.in_flight.iter().any(|s| s.tex_key == tex_key) {
            drop(guard);
            return Err(Error::EncoderDroppedFrame {
                msg: "amf texture already in flight".into(),
            });
        }

        let submit_instant = Instant::now();
        let idr = force_idr || self.idr_pending;
        let (driver_pts_us, unwrapped_us, next_raw) =
            self.driver_pts.peek(frame.timestamp.0, submit_instant);
        if let Err(err) = self.ops.submit_input(tex_key, driver_pts_us, idr) {
            drop(guard);
            if !matches!(err, AmfErr::Busy(_)) {
                self.poison_and_clear();
            }
            return Err(err.into_rc_error());
        }

        self.driver_pts
            .commit(driver_pts_us, unwrapped_us, next_raw, submit_instant);
        if idr {
            self.idr_pending = false;
        }
        self.in_flight.push_back(InFlightItem {
            token,
            tex_key,
            submit_instant,
            frame_ts: frame.timestamp,
            force_idr: idr,
            _guard: guard,
        });
        Ok(())
    }

    fn recv_encoded_inner(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<(u64, Result<EncodedFrame>)>> {
        if self.session_poisoned {
            return Err(Error::Encoder("amf 会话已失效，需要重建".into()));
        }
        if self.in_flight.is_empty() {
            return Ok(None);
        }

        let (data, is_key) = match self.ops.query_output(timeout) {
            Ok(AmfQueryOutcome::Frame(d, k)) => (d, k),
            Ok(AmfQueryOutcome::Pending) => return Ok(None),
            Ok(AmfQueryOutcome::Eof) => {
                self.poison_and_clear();
                return Err(Error::Encoder(
                    "AMF returned unexpected AMF_EOF while in_flight > 0".into(),
                ));
            }
            Err(AmfErr::Busy(msg)) => {
                return Err(Error::EncoderDroppedFrame { msg });
            }
            Err(err) => {
                self.poison_and_clear();
                return Err(err.into_rc_error());
            }
        };

        let item = self.in_flight.pop_front().expect("front checked non-empty");
        drop(item._guard);

        let elapsed_us =
            u32::try_from(item.submit_instant.elapsed().as_micros()).unwrap_or(u32::MAX);
        let done_ts = Timestamp(item.frame_ts.0.wrapping_add(elapsed_us));

        if self.in_flight.is_empty() && self.pending_reconfig.is_some() {
            self.apply_pending_reconfig()?;
        }

        let out = if data.is_empty() {
            self.idr_pending = true;
            Err(Error::EncoderDroppedFrame {
                msg: "amf produced empty bitstream".into(),
            })
        } else {
            let is_idr = is_key || item.force_idr;
            Ok(EncodedFrame {
                data,
                kind: if is_idr { FrameKind::Idr } else { FrameKind::P },
                is_keyframe: is_idr,
                encode_done_ts: done_ts,
            })
        };
        Ok(Some((item.token, out)))
    }

    /// 借用底层 ops（测试或诊断用）。
    pub fn ops(&self) -> &O {
        &self.ops
    }

    /// 会话报废收尾：先让驱动 Flush 释放全部输入表面引用，再清空 `in_flight` 归还纹理守卫。
    fn poison_and_clear(&mut self) {
        self.session_poisoned = true;
        self.pending_reconfig = None;
        self.ops.flush_component();
        self.in_flight.clear();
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
        match self.ops.update_bitrate(upd.bitrate_bps, upd.manual) {
            Ok(()) => {
                self.cfg.bitrate_bps = upd.bitrate_bps;
                self.manual_qp_active = upd.manual && upd.bitrate_bps <= MANUAL_QP_CLAMP_MAX_BPS;
                Ok(())
            }
            Err(AmfErr::Unsupported(msg)) => {
                tracing::debug!(
                    bitrate_bps = upd.bitrate_bps,
                    msg,
                    "AMF runtime bitrate update unsupported; disabling dynamic bitrate"
                );
                self.dynamic_bitrate_enabled = false;
                Ok(())
            }
            Err(AmfErr::Busy(msg)) => {
                tracing::debug!(
                    bitrate_bps = upd.bitrate_bps,
                    msg,
                    "AMF runtime bitrate update temporarily busy; keeping current config"
                );
                Ok(())
            }
            Err(err) => {
                self.poison_and_clear();
                Err(err.into_rc_error())
            }
        }
    }

    fn drain_in_flight_bounded(
        &mut self,
        collect_output: bool,
        allow_eof: bool,
    ) -> Result<Vec<EncodedFrame>> {
        let mut out = Vec::new();
        let mut poisoned_err: Option<Error> = None;

        while let Some(item) = self.in_flight.pop_front() {
            match self.ops.query_output(FLUSH_SLOT_TIMEOUT) {
                Ok(AmfQueryOutcome::Frame(data, is_key)) => {
                    if collect_output && !data.is_empty() {
                        let elapsed_us = u32::try_from(item.submit_instant.elapsed().as_micros())
                            .unwrap_or(u32::MAX);
                        let is_idr = is_key || item.force_idr;
                        out.push(EncodedFrame {
                            data,
                            kind: if is_idr { FrameKind::Idr } else { FrameKind::P },
                            is_keyframe: is_idr,
                            encode_done_ts: Timestamp(item.frame_ts.0.wrapping_add(elapsed_us)),
                        });
                    }
                    drop(item._guard);
                }
                Ok(AmfQueryOutcome::Eof) if allow_eof => {
                    // Drain() 已正常到达 EOS：先让组件 Flush 释放残留引用再丢弃守卫。
                    self.ops.flush_component();
                    drop(item._guard);
                    self.in_flight.clear();
                    break;
                }
                Ok(AmfQueryOutcome::Eof) => {
                    tracing::warn!(
                        token = item.token,
                        "AMF unexpected AMF_EOF outside Drain(); poisoning session"
                    );
                    self.ops.flush_component();
                    drop(item._guard);
                    self.in_flight.clear();
                    self.session_poisoned = true;
                    poisoned_err = Some(Error::Encoder(
                        "AMF unexpected EOF during drain; session poisoned".into(),
                    ));
                    break;
                }
                Ok(AmfQueryOutcome::Pending) => {
                    tracing::warn!(
                        token = item.token,
                        "AMF drain timeout after {:?}; flushing and poisoning session",
                        FLUSH_SLOT_TIMEOUT
                    );
                    // 先 Flush 让驱动释放排队表面，再丢弃当前与剩余纹理守卫（防 GPU 读/写竞争）。
                    self.ops.flush_component();
                    drop(item._guard);
                    self.in_flight.clear();
                    self.session_poisoned = true;
                    poisoned_err = Some(Error::Encoder(
                        "AMF drain timed out; session poisoned".into(),
                    ));
                    break;
                }
                Err(err) => {
                    tracing::warn!(
                        token = item.token,
                        err = ?err,
                        "AMF drain query failed; flushing and poisoning session"
                    );
                    self.ops.flush_component();
                    drop(item._guard);
                    self.in_flight.clear();
                    self.session_poisoned = true;
                    poisoned_err = Some(err.into_rc_error());
                    break;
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

impl<O: AmfOps> Drop for AmfEngine<O> {
    fn drop(&mut self) {
        if !self.in_flight.is_empty() {
            self.ops.drain_component();
            let _ = self.drain_in_flight_bounded(false, true);
        }
        self.ops.flush_component();
    }
}

impl<O: AmfOps> Encoder for AmfEngine<O> {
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
                self.drain_in_flight_bounded(false, false)?;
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
        if bps == self.cfg.bitrate_bps && !self.manual_qp_active && self.pending_reconfig.is_none()
        {
            return Ok(());
        }
        // 自动 BWE 显式清除 manual 标记，确保退出手动低码率后立即恢复宽 QP 边界。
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
            return Err(Error::Encoder("amf 会话已失效，需要重建".into()));
        }
        if !self.in_flight.is_empty() {
            self.ops.drain_component();
        }
        let out = self.drain_in_flight_bounded(true, true)?;
        // Flush 复位 Drain 后的 EOF 状态，允许后续帧继续编码。
        self.ops.flush_component();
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
        !self.session_poisoned && self.dynamic_bitrate_enabled && self.pending_reconfig.is_some()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use rc_types::{CaptureSeq, CpuFrame, PixelFormat};

    use super::*;

    struct GuardToken(Arc<AtomicUsize>);
    impl Drop for GuardToken {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::AcqRel);
        }
    }

    struct MockAmfOps {
        live_guards: Arc<AtomicUsize>,
        queue: VecDeque<(Vec<u8>, bool)>,
        updates: Vec<(u32, bool)>,
        query_timeout: bool,
        return_eof: bool,
        fail_update_unsupported: bool,
        drains: usize,
        flushes: usize,
    }

    impl MockAmfOps {
        fn new(live_guards: Arc<AtomicUsize>) -> Self {
            Self {
                live_guards,
                queue: VecDeque::new(),
                updates: Vec::new(),
                query_timeout: false,
                return_eof: false,
                fail_update_unsupported: false,
                drains: 0,
                flushes: 0,
            }
        }
    }

    impl AmfOps for MockAmfOps {
        type InFlightGuard = GuardToken;

        fn max_resolution(&self) -> Resolution {
            Resolution::new(4096, 2160)
        }

        fn prepare_input(
            &mut self,
            frame: &CapturedFrame,
            _expected: Resolution,
        ) -> std::result::Result<(usize, Self::InFlightGuard), AmfErr> {
            self.live_guards.fetch_add(1, Ordering::AcqRel);
            Ok((
                frame.seq.0 as usize,
                GuardToken(Arc::clone(&self.live_guards)),
            ))
        }

        fn submit_input(
            &mut self,
            _tex_key: usize,
            _timestamp_us: u64,
            force_idr: bool,
        ) -> std::result::Result<(), AmfErr> {
            let payload = if force_idr {
                vec![0, 0, 0, 1, 0x67, 0x64, 0, 0x28, 0, 0, 0, 1, 0x65, 0x88]
            } else {
                vec![0, 0, 0, 1, 0x41, 0x9A]
            };
            self.queue.push_back((payload, force_idr));
            Ok(())
        }

        fn query_output(
            &mut self,
            _timeout: Duration,
        ) -> std::result::Result<AmfQueryOutcome, AmfErr> {
            if self.return_eof {
                return Ok(AmfQueryOutcome::Eof);
            }
            if self.query_timeout {
                return Ok(AmfQueryOutcome::Pending);
            }
            Ok(match self.queue.pop_front() {
                Some((d, k)) => AmfQueryOutcome::Frame(d, k),
                None => AmfQueryOutcome::Pending,
            })
        }

        fn update_bitrate(
            &mut self,
            bitrate_bps: u32,
            manual: bool,
        ) -> std::result::Result<(), AmfErr> {
            if self.fail_update_unsupported {
                return Err(AmfErr::Unsupported("dynamic bitrate unsupported".into()));
            }
            self.updates.push((bitrate_bps, manual));
            Ok(())
        }

        fn drain_component(&mut self) {
            self.drains += 1;
        }

        fn flush_component(&mut self) {
            self.flushes += 1;
            self.queue.clear();
        }
    }

    fn fake_frame(ptr: usize, ts: u32) -> CapturedFrame {
        CapturedFrame {
            texture: rc_capture::FrameTexture::Cpu(CpuFrame {
                data: Vec::new(),
                width: 1920,
                height: 1080,
                stride: 1920 * 4,
                format: PixelFormat::Bgra8,
            }),
            timestamp: Timestamp(ts),
            dirty: None,
            seq: CaptureSeq(ptr as u64),
            is_repeat: false,
            resource_guard: None,
        }
    }

    #[test]
    fn two_deep_fifo_and_backpressure_and_guard_release() {
        let guards = Arc::new(AtomicUsize::new(0));
        let mut eng = AmfEngine::new(
            MockAmfOps::new(Arc::clone(&guards)),
            EncoderConfig::default(),
        );
        assert!(eng.supports_pipelined_encode());

        eng.submit_encode(10, &fake_frame(0x1000, 100), true, Timestamp(50_000))
            .unwrap();
        eng.submit_encode(11, &fake_frame(0x2000, 200), false, Timestamp(50_000))
            .unwrap();
        assert_eq!(eng.in_flight_count(), 2);
        assert_eq!(guards.load(Ordering::Acquire), 2);

        let err = eng
            .submit_encode(12, &fake_frame(0x3000, 300), false, Timestamp(50_000))
            .unwrap_err();
        assert!(matches!(err, Error::EncoderDroppedFrame { .. }));
        assert_eq!(guards.load(Ordering::Acquire), 2);

        let (tok1, r1) = eng
            .recv_encoded(Duration::from_millis(5))
            .unwrap()
            .expect("frame 10");
        assert_eq!(tok1, 10);
        assert_eq!(r1.unwrap().kind, FrameKind::Idr);
        assert_eq!(guards.load(Ordering::Acquire), 1);

        let (tok2, r2) = eng
            .recv_encoded(Duration::from_millis(5))
            .unwrap()
            .expect("frame 11");
        assert_eq!(tok2, 11);
        assert_eq!(r2.unwrap().kind, FrameKind::P);
        assert_eq!(guards.load(Ordering::Acquire), 0);
    }

    #[test]
    fn duplicate_in_flight_texture_is_rejected_safely() {
        let guards = Arc::new(AtomicUsize::new(0));
        let mut eng = AmfEngine::new(
            MockAmfOps::new(Arc::clone(&guards)),
            EncoderConfig::default(),
        );

        eng.submit_encode(1, &fake_frame(0xBBB, 100), true, Timestamp(50_000))
            .unwrap();
        let err = eng
            .submit_encode(2, &fake_frame(0xBBB, 200), false, Timestamp(50_000))
            .unwrap_err();
        assert!(matches!(err, Error::EncoderDroppedFrame { .. }));
        assert_eq!(guards.load(Ordering::Acquire), 1);
    }

    #[test]
    fn manual_to_auto_restores_qp_even_at_same_bitrate_and_unsupported_latches_off() {
        let guards = Arc::new(AtomicUsize::new(0));
        let mut eng = AmfEngine::new(
            MockAmfOps::new(Arc::clone(&guards)),
            EncoderConfig::default(),
        );

        // 切换到手动低码率 3 Mbps → 收紧 QP
        eng.set_bitrate_manual(3_000_000).unwrap();
        // 以相同码率切回自动 BWE → 必须再次触发 update_bitrate(manual=false) 恢复宽 QP 边界
        eng.set_bitrate(3_000_000).unwrap();
        assert_eq!(
            eng.ops().updates,
            vec![(3_000_000, true), (3_000_000, false)]
        );

        // 驱动返回 Unsupported 时自动锁存关闭，不再触发无意义的 idle drain
        let mut ops2 = MockAmfOps::new(Arc::clone(&guards));
        ops2.fail_update_unsupported = true;
        let mut eng2 = AmfEngine::new(ops2, EncoderConfig::default());
        eng2.set_bitrate(4_000_000).unwrap();
        eng2.submit_encode(1, &fake_frame(0x100, 100), true, Timestamp(50_000))
            .unwrap();
        eng2.set_bitrate(5_000_000).unwrap();
        assert!(!eng2.wants_idle_drain_for_pending_update());
    }

    #[test]
    fn flush_calls_drain_and_unexpected_eof_poisons_and_releases_all_guards() {
        let guards = Arc::new(AtomicUsize::new(0));
        let mut eng = AmfEngine::new(
            MockAmfOps::new(Arc::clone(&guards)),
            EncoderConfig::default(),
        );
        eng.submit_encode(1, &fake_frame(0x100, 100), true, Timestamp(50_000))
            .unwrap();
        let flushed = eng.flush().unwrap();
        assert_eq!(flushed.len(), 1);
        assert_eq!(eng.ops().drains, 1);
        assert_eq!(eng.ops().flushes, 1);
        assert_eq!(guards.load(Ordering::Acquire), 0);

        // recv_encoded 遇到意外 EOF：立即毒化并释放全部 2 个在途守卫
        let mut ops2 = MockAmfOps::new(Arc::clone(&guards));
        ops2.return_eof = true;
        let mut eng2 = AmfEngine::new(ops2, EncoderConfig::default());
        eng2.submit_encode(1, &fake_frame(0x100, 100), true, Timestamp(50_000))
            .unwrap();
        eng2.submit_encode(2, &fake_frame(0x200, 200), false, Timestamp(50_000))
            .unwrap();
        assert_eq!(guards.load(Ordering::Acquire), 2);
        assert!(matches!(
            eng2.recv_encoded(Duration::from_millis(5)),
            Err(Error::Encoder(_))
        ));
        assert_eq!(guards.load(Ordering::Acquire), 0);
        assert_eq!(eng2.in_flight_count(), 0);
    }

    #[test]
    fn flush_timeout_flushes_and_poisons_and_releases_guards() {
        let guards = Arc::new(AtomicUsize::new(0));
        let mut ops = MockAmfOps::new(Arc::clone(&guards));
        ops.query_timeout = true;
        let mut eng = AmfEngine::new(ops, EncoderConfig::default());

        eng.submit_encode(1, &fake_frame(0x100, 100), true, Timestamp(50_000))
            .unwrap();
        eng.submit_encode(2, &fake_frame(0x200, 200), false, Timestamp(50_000))
            .unwrap();
        assert_eq!(guards.load(Ordering::Acquire), 2);

        assert!(matches!(eng.flush(), Err(Error::Encoder(_))));
        assert_eq!(guards.load(Ordering::Acquire), 0);
        assert!(eng.ops().flushes >= 1);
        assert!(matches!(
            eng.submit_encode(3, &fake_frame(0x300, 300), false, Timestamp(50_000)),
            Err(Error::Encoder(_))
        ));
    }

    #[test]
    fn remaining_budget_handles_u32_wraparound() {
        let now = Timestamp(u32::MAX - 500);
        let deadline = Timestamp(now.0.wrapping_add(1_500));
        assert_eq!(remaining_budget_us(deadline, now), 1_500);
        let past = Timestamp(deadline.0.wrapping_add(10));
        assert!(remaining_budget_us(deadline, past) < 0);
    }

    #[test]
    fn max_in_flight_declares_2_and_throttles_burst_error_logs() {
        let guards = Arc::new(AtomicUsize::new(0));
        let ops = MockAmfOps::new(Arc::clone(&guards));
        let mut eng = AmfEngine::new(ops, EncoderConfig::default());
        assert_eq!(eng.max_in_flight(), Some(MAX_IN_FLIGHT));
        eng.submit_encode(1, &fake_frame(0x100, 100), true, Timestamp(50_000))
            .unwrap();
        eng.submit_encode(2, &fake_frame(0x200, 200), false, Timestamp(50_000))
            .unwrap();
        for tok in 3..=6 {
            assert!(matches!(
                eng.submit_encode(
                    tok,
                    &fake_frame(0x300 + tok as usize, 300),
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
