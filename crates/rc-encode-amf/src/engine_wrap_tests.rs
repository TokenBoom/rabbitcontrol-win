use std::time::{Duration, Instant};

use rc_capture::{CapturedFrame, FrameTexture};
use rc_encode::EncoderConfig;
use rc_types::{CaptureSeq, CpuFrame, PixelFormat, Resolution, Timestamp};

use super::*;

struct RecordingAmfOps {
    submitted_pts: Vec<u64>,
    fail_busy_once: bool,
    pending_frames: Vec<(Vec<u8>, bool)>,
}

impl RecordingAmfOps {
    fn new() -> Self {
        Self {
            submitted_pts: Vec::new(),
            fail_busy_once: false,
            pending_frames: Vec::new(),
        }
    }
}

impl AmfOps for RecordingAmfOps {
    type InFlightGuard = ();

    fn max_resolution(&self) -> Resolution {
        Resolution::new(3840, 2160)
    }

    fn prepare_input(
        &mut self,
        frame: &CapturedFrame,
        _expected: Resolution,
    ) -> std::result::Result<(usize, Self::InFlightGuard), AmfErr> {
        Ok((frame.seq.0 as usize, ()))
    }

    fn submit_input(
        &mut self,
        _tex_key: usize,
        timestamp_us: u64,
        force_idr: bool,
    ) -> std::result::Result<(), AmfErr> {
        if self.fail_busy_once {
            self.fail_busy_once = false;
            return Err(AmfErr::Busy("simulated busy".into()));
        }
        self.submitted_pts.push(timestamp_us);
        self.pending_frames
            .push((vec![0, 0, 0, 1, 0x65], force_idr));
        Ok(())
    }

    fn query_output(&mut self, _timeout: Duration) -> std::result::Result<AmfQueryOutcome, AmfErr> {
        if self.pending_frames.is_empty() {
            Ok(AmfQueryOutcome::Pending)
        } else {
            let (data, is_key) = self.pending_frames.remove(0);
            Ok(AmfQueryOutcome::Frame(data, is_key))
        }
    }

    fn update_bitrate(
        &mut self,
        _bitrate_bps: u32,
        _manual: bool,
    ) -> std::result::Result<(), AmfErr> {
        Ok(())
    }

    fn flush_component(&mut self) {}
}

fn frame_with_ts(seq: u64, ts_us: u32) -> CapturedFrame {
    CapturedFrame {
        texture: FrameTexture::Cpu(CpuFrame {
            width: 1920,
            height: 1080,
            format: PixelFormat::Bgra8,
            stride: 4,
            data: vec![0; 4],
        }),
        timestamp: Timestamp(ts_us),
        dirty: None,
        seq: CaptureSeq(seq),
        is_repeat: false,
        resource_guard: None,
    }
}

#[test]
fn amf_driver_pts_expands_monotonically_across_u32_wrap_and_jitter() {
    let mut eng = AmfEngine::new(RecordingAmfOps::new(), EncoderConfig::default());

    let t0 = u32::MAX - 5_000;
    eng.submit_encode(
        1,
        &frame_with_ts(1, t0),
        true,
        Timestamp(t0.wrapping_add(40_000)),
    )
    .unwrap();
    let _ = eng.recv_encoded(Duration::from_millis(5)).unwrap().unwrap();

    // Busy 失败不推进 MonotonicDriverPts
    eng.ops.fail_busy_once = true;
    let t_wrap = 11_666u32;
    assert!(matches!(
        eng.submit_encode(
            2,
            &frame_with_ts(2, t_wrap),
            false,
            Timestamp(t_wrap.wrapping_add(40_000))
        ),
        Err(Error::EncoderDroppedFrame { .. })
    ));

    eng.submit_encode(
        3,
        &frame_with_ts(3, t_wrap),
        false,
        Timestamp(t_wrap.wrapping_add(40_000)),
    )
    .unwrap();
    let _ = eng.recv_encoded(Duration::from_millis(5)).unwrap().unwrap();

    // 轻微倒退 + 重复时间戳：保底单调递增，不回拨主基准
    eng.submit_encode(
        4,
        &frame_with_ts(4, t_wrap - 100),
        false,
        Timestamp((t_wrap - 100).wrapping_add(40_000)),
    )
    .unwrap();
    let _ = eng.recv_encoded(Duration::from_millis(5)).unwrap().unwrap();

    let t_next = t_wrap + 16_667;
    eng.submit_encode(
        5,
        &frame_with_ts(5, t_next),
        false,
        Timestamp(t_next.wrapping_add(40_000)),
    )
    .unwrap();
    let _ = eng.recv_encoded(Duration::from_millis(5)).unwrap().unwrap();

    // 45 分钟静屏（> i32::MAX）正向展开
    let t_idle = t_next.wrapping_add(2_700_000_000);
    eng.submit_encode(
        6,
        &frame_with_ts(6, t_idle),
        true,
        Timestamp(t_idle.wrapping_add(40_000)),
    )
    .unwrap();
    let _ = eng.recv_encoded(Duration::from_millis(5)).unwrap().unwrap();

    let pts = &eng.ops().submitted_pts;
    assert_eq!(pts.len(), 5);
    assert_eq!(pts[0], u64::from(t0));
    let expected_wrap = (1u64 << 32) + u64::from(t_wrap);
    assert_eq!(pts[1], expected_wrap);
    assert_eq!(pts[2], expected_wrap + 1);
    assert_eq!(pts[3], expected_wrap + 16_667);
    assert_eq!(pts[4], expected_wrap + 16_667 + 2_700_000_000);
    for w in pts.windows(2) {
        assert!(w[1] > w[0], "AMF 驱动 PTS 必须严格单调递增: {pts:?}");
    }
}

#[test]
fn amf_driver_pts_allows_71min_idle_when_wall_clock_confirms() {
    let mut tracker = MonotonicDriverPts::default();
    let t0 = Instant::now();
    let (p0, u0, r0) = tracker.peek(100_000, t0);
    tracker.commit(p0, u0, r0, t0);
    // 真实 71 分钟静屏后，原始 u32 落在 prev 前 50s 内，因墙钟 >= 10min，仍按正向展开
    let t_after_idle = t0 + Duration::from_secs(71 * 60);
    let raw_after = 100_000u32.wrapping_add(71 * 60 * 1_000_000);
    let (p1, _, _) = tracker.peek(raw_after, t_after_idle);
    assert_eq!(p1, 100_000u64 + 71 * 60 * 1_000_000);
}
