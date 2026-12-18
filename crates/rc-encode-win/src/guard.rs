//! 跨端码流卫兵与统一错误归因包装器（`GuardedEncoder`）。
//!
//! 包装任意底层 Windows [`Encoder`]（NVENC / oneVPL / AMF / MF），在零额外锁与
//! 严格保留 FIFO `token` 顺序的前提下，于输出边界统一执行：
//! 1. **M1**：以真实码流头裁决 `EncodedFrame::kind` / `is_keyframe`，绝不盲信驱动枚举；
//! 2. **M2 / M3**：`ParamSetTracker` 自动补齐漏写参数集的 IDR、拦截夹带变更参数集的 P 帧或不完整变更 IDR；
//! 3. **M7**：严格 Annex-B / AV1 OBU 合法性校验，拒绝畸形访问单元流入 macOS `rc-decode-vt`；
//! 4. **防无限 IDR 风暴与参考链门控**：维护 `awaiting_idr`（拦截冷启动孤儿 P 帧与 2-deep 断链后残留 P 帧，
//!    不在等待态重复触发 `request_idr`），并在连续卫兵拦截达到熔断阈值时升级为致命 `Error::Encoder`
//!    让 `HostPipeline` 立即触发编码器回退；
//! 5. **错误归因**：统一将硬件失败映射为 `Error::Encoder`，保留 `EncoderDroppedFrame` 与 `Timeout` 恢复语义。

use std::ops::Range;
use std::time::Duration;

use rc_capture::CapturedFrame;
use rc_encode::{Codec, EncodedFrame, Encoder, EncoderCaps};
use rc_types::{Error, FrameKind, Result, Timestamp};

use crate::bitstream::{classify_frame_kind_with_scratch, ObuSpan, ParamSetEvent, ParamSetTracker};
use crate::budget::SessionPermit;

/// 连续卫兵丢帧触发致命熔断的阈值（防止驱动持续吐非法流陷入无限黑屏循环）。
const MAX_CONSECUTIVE_GUARD_DROPS: u32 = 8;
/// 连续 IDR 自身校验失败触发致命熔断的阈值。
const MAX_CONSECUTIVE_BAD_IDRS: u32 = 3;
/// 告警日志限频步长（首次触发必打，后续每 N 次记一次）。
const WARN_THROTTLE_STEP: u32 = 30;

/// 带跨端码流卫兵、参考链门控、熔断防风暴与可选硬件会话配额守卫的编码器包装层。
pub struct GuardedEncoder<E: Encoder> {
    inner: E,
    codec: Codec,
    tracker: ParamSetTracker,
    nals_scratch: Vec<(u8, Range<usize>)>,
    obus_scratch: Vec<ObuSpan>,
    /// 是否正在等待一张合法完整 IDR 恢复参考链（初始与 `flush()` 后均为 `true`）。
    awaiting_idr: bool,
    /// 连续被卫兵拦截的帧计数（合法帧通过时清零）。
    consecutive_guard_drops: u32,
    /// 连续 IDR 本身校验失败计数（合法 IDR 通过时清零）。
    consecutive_bad_idrs: u32,
    /// 限频告警累计计数。
    warn_count: u32,
    _permit: Option<SessionPermit>,
}

impl<E: Encoder> GuardedEncoder<E> {
    /// 包装底层编码器，绑定可选的并发硬件会话配额守卫。
    pub fn new(inner: E, permit: Option<SessionPermit>) -> Self {
        let codec = inner.capabilities().codec;
        Self {
            inner,
            codec,
            tracker: ParamSetTracker::new(codec),
            nals_scratch: Vec::with_capacity(8),
            obus_scratch: Vec::with_capacity(6),
            awaiting_idr: true,
            consecutive_guard_drops: 0,
            consecutive_bad_idrs: 0,
            warn_count: 0,
            _permit: permit,
        }
    }

    /// 规范化错误形态：保留过载丢帧与超时语义，其余底层失败统一归因 `Error::Encoder`。
    #[inline]
    fn normalize_err(err: Error) -> Error {
        match err {
            Error::Encoder(_) | Error::EncoderDroppedFrame { .. } | Error::Timeout(_) => err,
            Error::InvalidConfig(msg) => Error::Encoder(msg),
            other => Error::Encoder(other.to_string()),
        }
    }

    fn warn_throttled(&mut self, msg: &str) {
        let n = self.warn_count;
        self.warn_count = self.warn_count.saturating_add(1);
        if n == 0 || n.is_multiple_of(WARN_THROTTLE_STEP) {
            tracing::warn!("[rc-encode-win] ({:?}, #{}) {msg}", self.codec, n + 1);
        }
    }

    /// 记录一次卫兵拦截并执行熔断判定；仅在状态跃迁或坏 IDR 时请求一次新 IDR，绝不制造 IDR 风暴。
    fn reject_frame(&mut self, is_bad_idr: bool, reason: &str) -> Error {
        let was_awaiting = self.awaiting_idr;
        self.awaiting_idr = true;
        self.consecutive_guard_drops = self.consecutive_guard_drops.saturating_add(1);
        if is_bad_idr {
            self.consecutive_bad_idrs = self.consecutive_bad_idrs.saturating_add(1);
        }
        if !was_awaiting || is_bad_idr {
            self.inner.request_idr();
        }
        self.warn_throttled(reason);

        if self.consecutive_bad_idrs >= MAX_CONSECUTIVE_BAD_IDRS
            || self.consecutive_guard_drops >= MAX_CONSECUTIVE_GUARD_DROPS
        {
            return Error::Encoder(format!(
                "编码输出连续异常触发熔断（codec={:?}, drops={}, bad_idrs={}）：{reason}",
                self.codec, self.consecutive_guard_drops, self.consecutive_bad_idrs
            ));
        }
        Error::EncoderDroppedFrame {
            msg: reason.to_string(),
        }
    }

    /// 对单帧编码输出执行 M1 / M2 / M3 / M7 卫兵审查、参考链门控与修复。
    fn guard_output(&mut self, mut frame: EncodedFrame) -> Result<EncodedFrame> {
        let real_kind = match classify_frame_kind_with_scratch(
            self.codec,
            &frame.data,
            &mut self.nals_scratch,
            &mut self.obus_scratch,
        ) {
            Ok(kind) => kind,
            Err(err) => {
                let msg = format!("拦截畸形访问单元：{err}");
                return Err(self.reject_frame(frame.kind == FrameKind::Idr, &msg));
            }
        };

        if frame.kind != real_kind || frame.is_keyframe != (real_kind == FrameKind::Idr) {
            tracing::debug!(
                "[rc-encode-win] 修正 {:?} 帧语义：{:?} → {:?}",
                self.codec,
                frame.kind,
                real_kind
            );
            frame.kind = real_kind;
            frame.is_keyframe = real_kind == FrameKind::Idr;
        }

        // 参考链门控：处于等待 IDR 状态（冷启动 / flush 后 / 前序 P 帧被拦截）时，
        // 必须丢弃所有后续在途 P 帧防止对端花屏，且不重复请求 IDR。
        if self.awaiting_idr && real_kind == FrameKind::P {
            return Err(self.reject_frame(false, "参考链等待 IDR 期间丢弃残留 P 帧"));
        }

        match self.tracker.inspect_and_heal(
            real_kind,
            &mut frame.data,
            &self.nals_scratch,
            &self.obus_scratch,
        ) {
            ParamSetEvent::Ok => {
                self.consecutive_guard_drops = 0;
                if real_kind == FrameKind::Idr {
                    self.awaiting_idr = false;
                    self.consecutive_bad_idrs = 0;
                }
                Ok(frame)
            }
            ParamSetEvent::PrependedCachedToIdr => {
                tracing::debug!(
                    "[rc-encode-win] 已为 {:?} IDR 按规范顺序补齐缓存参数集",
                    self.codec
                );
                self.awaiting_idr = false;
                self.consecutive_guard_drops = 0;
                self.consecutive_bad_idrs = 0;
                Ok(frame)
            }
            ParamSetEvent::PFrameChangedParams => {
                Err(self.reject_frame(false, "拦截夹带变更参数集的 P 帧（防 macOS 断链）"))
            }
            ParamSetEvent::IncompleteChangedParams => {
                Err(self.reject_frame(true, "拦截携带不完整变更参数集的 IDR（绝不混拼旧参数）"))
            }
            ParamSetEvent::InitialIdrMissingParams => {
                Err(self.reject_frame(true, "首个 IDR 缺少完整参数集"))
            }
        }
    }
}

impl<E: Encoder> Encoder for GuardedEncoder<E> {
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
        deadline_ts: Timestamp,
    ) -> Result<EncodedFrame> {
        let out = self
            .inner
            .encode(frame, force_idr, deadline_ts)
            .map_err(Self::normalize_err)?;
        self.guard_output(out)
    }

    fn capabilities(&self) -> EncoderCaps {
        self.inner.capabilities()
    }

    fn set_bitrate(&mut self, bps: u32) -> Result<()> {
        self.inner.set_bitrate(bps).map_err(Self::normalize_err)
    }

    fn set_bitrate_manual(&mut self, bps: u32) -> Result<()> {
        self.inner
            .set_bitrate_manual(bps)
            .map_err(Self::normalize_err)
    }

    fn request_idr(&mut self) {
        self.inner.request_idr();
    }

    fn flush(&mut self) -> Result<Vec<EncodedFrame>> {
        let raw_frames = self.inner.flush().map_err(Self::normalize_err)?;
        let mut checked = Vec::with_capacity(raw_frames.len());
        for frame in raw_frames {
            match self.guard_output(frame) {
                Ok(ok) => checked.push(ok),
                Err(Error::EncoderDroppedFrame { .. }) => {}
                Err(err) => {
                    self.tracker.reset();
                    self.awaiting_idr = true;
                    return Err(err);
                }
            }
        }
        self.tracker.reset();
        self.awaiting_idr = true;
        self.consecutive_guard_drops = 0;
        self.consecutive_bad_idrs = 0;
        Ok(checked)
    }

    fn supports_pipelined_encode(&self) -> bool {
        self.inner.supports_pipelined_encode()
    }

    fn max_in_flight(&self) -> Option<usize> {
        self.inner.max_in_flight()
    }

    fn submit_encode(
        &mut self,
        token: u64,
        frame: &CapturedFrame,
        force_idr: bool,
        deadline_ts: Timestamp,
    ) -> Result<()> {
        self.inner
            .submit_encode(token, frame, force_idr, deadline_ts)
            .map_err(Self::normalize_err)
    }

    fn recv_encoded(&mut self, timeout: Duration) -> Result<Option<(u64, Result<EncodedFrame>)>> {
        let Some((token, res)) = self
            .inner
            .recv_encoded(timeout)
            .map_err(Self::normalize_err)?
        else {
            return Ok(None);
        };
        let guarded = match res {
            Ok(frame) => self.guard_output(frame),
            Err(err) => Err(Self::normalize_err(err)),
        };
        Ok(Some((token, guarded)))
    }

    fn in_flight_count(&self) -> usize {
        self.inner.in_flight_count()
    }

    fn wants_idle_drain_for_pending_update(&self) -> bool {
        self.inner.wants_idle_drain_for_pending_update()
    }

    fn is_pre_encoded_passthrough(&self) -> bool {
        self.inner.is_pre_encoded_passthrough()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use rc_capture::FrameTexture;
    use rc_encode::BitstreamFormat;
    use rc_types::{CaptureSeq, CpuFrame, PixelFormat, Resolution};

    use super::*;

    struct MockPipelinedEncoder {
        codec: Codec,
        queue: VecDeque<(u64, EncodedFrame)>,
        flush_frames: Vec<EncodedFrame>,
        idr_requests: usize,
        max_in_flight_override: Option<usize>,
    }

    impl MockPipelinedEncoder {
        fn new(codec: Codec) -> Self {
            Self {
                codec,
                queue: VecDeque::new(),
                flush_frames: Vec::new(),
                idr_requests: 0,
                max_in_flight_override: None,
            }
        }
    }

    impl Encoder for MockPipelinedEncoder {
        fn encode(
            &mut self,
            _frame: &CapturedFrame,
            _force_idr: bool,
            _deadline_ts: Timestamp,
        ) -> Result<EncodedFrame> {
            self.queue
                .pop_front()
                .map(|(_, f)| f)
                .ok_or_else(|| Error::Encoder("empty".into()))
        }

        fn capabilities(&self) -> EncoderCaps {
            EncoderCaps {
                codec: self.codec,
                hardware: true,
                max_resolution: Resolution::new(3840, 2160),
                bitstream_format: BitstreamFormat::AnnexB,
                profiles: &[100],
            }
        }

        fn set_bitrate(&mut self, _bps: u32) -> Result<()> {
            Ok(())
        }

        fn request_idr(&mut self) {
            self.idr_requests += 1;
        }

        fn flush(&mut self) -> Result<Vec<EncodedFrame>> {
            self.queue.clear();
            Ok(std::mem::take(&mut self.flush_frames))
        }

        fn supports_pipelined_encode(&self) -> bool {
            true
        }

        fn max_in_flight(&self) -> Option<usize> {
            self.max_in_flight_override
        }

        fn submit_encode(
            &mut self,
            _token: u64,
            _frame: &CapturedFrame,
            _force_idr: bool,
            _deadline_ts: Timestamp,
        ) -> Result<()> {
            Ok(())
        }

        fn recv_encoded(
            &mut self,
            _timeout: Duration,
        ) -> Result<Option<(u64, Result<EncodedFrame>)>> {
            Ok(self.queue.pop_front().map(|(tok, f)| (tok, Ok(f))))
        }

        fn in_flight_count(&self) -> usize {
            self.queue.len()
        }
    }

    fn h264_idr() -> EncodedFrame {
        EncodedFrame {
            data: vec![
                0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80, 0, 0, 0, 1,
                0x65, 0x88,
            ],
            kind: FrameKind::P, // 故意错标测试 M1 修正
            is_keyframe: false,
            encode_done_ts: Timestamp(110),
        }
    }

    fn h264_p() -> EncodedFrame {
        EncodedFrame {
            data: vec![0, 0, 0, 1, 0x41, 0x9A],
            kind: FrameKind::P,
            is_keyframe: false,
            encode_done_ts: Timestamp(120),
        }
    }

    fn dummy_frame() -> CapturedFrame {
        CapturedFrame {
            texture: FrameTexture::Cpu(CpuFrame {
                data: vec![0; 4],
                width: 2,
                height: 2,
                stride: 8,
                format: PixelFormat::Bgra8,
            }),
            timestamp: Timestamp(100),
            dirty: None,
            seq: CaptureSeq(1),
            is_repeat: false,
            resource_guard: None,
        }
    }

    #[test]
    fn guard_blocks_orphan_p_and_in_flight_p_after_drop_without_idr_storm() {
        let mut mock = MockPipelinedEncoder::new(Codec::H264);
        // 1) 冷启动先到孤儿 P 帧 → 拦截且不触发多次 IDR 请求
        mock.queue.push_back((1, h264_p()));
        // 2) 合法 IDR（故意错标为 P）→ 修正为 Idr 并打开参考链
        mock.queue.push_back((2, h264_idr()));
        // 3) 夹带变更 PPS 的 P 帧 → 拦截、进入 awaiting_idr 并请求 1 次 IDR
        mock.queue.push_back((
            3,
            EncodedFrame {
                data: vec![0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x81, 0, 0, 0, 1, 0x41, 0x9A],
                kind: FrameKind::P,
                is_keyframe: false,
                encode_done_ts: Timestamp(130),
            },
        ));
        // 4) 2-deep 队列中紧随其后的正常 P 帧 → 必须因 awaiting_idr 被拦截（不花屏穿透、不重复请求 IDR）
        mock.queue.push_back((4, h264_p()));
        // 5) 新 IDR 到来 → 恢复正常
        mock.queue.push_back((5, h264_idr()));

        let mut guarded = GuardedEncoder::new(mock, None);
        let _ = dummy_frame();

        let (t1, r1) = guarded.recv_encoded(Duration::ZERO).unwrap().unwrap();
        assert_eq!(t1, 1);
        assert!(matches!(r1, Err(Error::EncoderDroppedFrame { .. })));
        assert_eq!(
            guarded.inner.idr_requests, 0,
            "初始 awaiting_idr 不重复请求"
        );

        let (t2, r2) = guarded.recv_encoded(Duration::ZERO).unwrap().unwrap();
        assert_eq!(t2, 2);
        let f2 = r2.expect("healed idr");
        assert_eq!(f2.kind, FrameKind::Idr);

        let (t3, r3) = guarded.recv_encoded(Duration::ZERO).unwrap().unwrap();
        assert_eq!(t3, 3);
        assert!(matches!(r3, Err(Error::EncoderDroppedFrame { .. })));
        assert_eq!(guarded.inner.idr_requests, 1);

        let (t4, r4) = guarded.recv_encoded(Duration::ZERO).unwrap().unwrap();
        assert_eq!(t4, 4);
        assert!(matches!(r4, Err(Error::EncoderDroppedFrame { .. })));
        assert_eq!(guarded.inner.idr_requests, 1, "等待态不重复请求 IDR 防风暴");

        let (t5, r5) = guarded.recv_encoded(Duration::ZERO).unwrap().unwrap();
        assert_eq!(t5, 5);
        assert!(r5.is_ok());
    }

    #[test]
    fn guard_trips_fatal_circuit_breaker_on_repeated_bad_idrs() {
        let mut mock = MockPipelinedEncoder::new(Codec::H264);
        // 连续 3 帧缺参数集的坏 IDR
        for tok in 1..=3 {
            mock.queue.push_back((
                tok,
                EncodedFrame {
                    data: vec![0, 0, 0, 1, 0x65, 0x88],
                    kind: FrameKind::Idr,
                    is_keyframe: true,
                    encode_done_ts: Timestamp(100 + tok as u32),
                },
            ));
        }
        let mut guarded = GuardedEncoder::new(mock, None);
        for tok in 1..=2 {
            let (t, r) = guarded.recv_encoded(Duration::ZERO).unwrap().unwrap();
            assert_eq!(t, tok);
            assert!(matches!(r, Err(Error::EncoderDroppedFrame { .. })));
        }
        let (t3, r3) = guarded.recv_encoded(Duration::ZERO).unwrap().unwrap();
        assert_eq!(t3, 3);
        assert!(
            matches!(r3, Err(Error::Encoder(_))),
            "连续 3 个坏 IDR 必须熔断为 Error::Encoder 触发管线回退"
        );
    }

    #[test]
    fn flush_guards_tail_frames_before_resetting() {
        let mut mock = MockPipelinedEncoder::new(Codec::H264);
        mock.flush_frames.push(h264_idr());
        mock.flush_frames.push(EncodedFrame {
            data: vec![0, 0, 0, 1], // 畸形尾帧应被过滤
            kind: FrameKind::P,
            is_keyframe: false,
            encode_done_ts: Timestamp(200),
        });
        let mut guarded = GuardedEncoder::new(mock, None);
        let flushed = guarded.flush().expect("flush ok");
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].kind, FrameKind::Idr);
        assert!(guarded.awaiting_idr);
        assert!(!guarded.tracker.has_cached());
    }

    #[test]
    fn guard_forwards_max_in_flight_from_inner_encoder() {
        let mut mock = MockPipelinedEncoder::new(Codec::H264);
        mock.max_in_flight_override = Some(2);
        let guarded = GuardedEncoder::new(mock, None);
        assert_eq!(guarded.max_in_flight(), Some(2));

        let mock_none = MockPipelinedEncoder::new(Codec::Hevc);
        let guarded_none = GuardedEncoder::new(mock_none, None);
        assert_eq!(guarded_none.max_in_flight(), None);
    }
}
