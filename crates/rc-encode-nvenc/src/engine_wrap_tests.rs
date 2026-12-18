use std::time::{Duration, Instant};

use rc_capture::{CapturedFrame, FrameTexture};
use rc_encode::EncoderConfig;
use rc_types::{CaptureSeq, CpuFrame, PixelFormat, Resolution, Timestamp};

use super::*;

struct RecordingNvencOps {
    submitted_pts: Vec<u64>,
    fail_encode_once: bool,
    slot_idr: [bool; MAX_IN_FLIGHT],
}

impl RecordingNvencOps {
    fn new() -> Self {
        Self {
            submitted_pts: Vec::new(),
            fail_encode_once: false,
            slot_idr: [false; MAX_IN_FLIGHT],
        }
    }
}

impl NvencOps for RecordingNvencOps {
    type TexOwner = ();
    type InFlightGuard = ();

    fn is_async_mode(&self) -> bool {
        true
    }

    fn max_resolution(&self) -> Resolution {
        Resolution::new(3840, 2160)
    }

    fn prepare_input(
        &mut self,
        frame: &CapturedFrame,
        _expected: Resolution,
    ) -> std::result::Result<(usize, Self::TexOwner, Self::InFlightGuard), NvencErr> {
        Ok((frame.seq.0 as usize, (), ()))
    }

    fn register_resource(&mut self, tex_key: usize) -> std::result::Result<usize, NvencErr> {
        Ok(tex_key + 0x10_000)
    }

    fn unregister_resource(&mut self, _reg_ptr: usize) {}

    fn map_resource(&mut self, reg_ptr: usize) -> std::result::Result<usize, NvencErr> {
        Ok(reg_ptr + 0x20_000)
    }

    fn unmap_resource(&mut self, _mapped_ptr: usize) {}

    fn encode_picture(
        &mut self,
        slot: usize,
        _mapped_ptr: usize,
        _width: u32,
        _height: u32,
        _frame_idx: u32,
        timestamp_us: u64,
        force_idr: bool,
    ) -> std::result::Result<(), NvencErr> {
        if self.fail_encode_once {
            self.fail_encode_once = false;
            return Err(NvencErr::Busy("simulated busy".into()));
        }
        self.submitted_pts.push(timestamp_us);
        self.slot_idr[slot] = force_idr;
        Ok(())
    }

    fn wait_slot(
        &mut self,
        _slot: usize,
        _timeout: Duration,
    ) -> std::result::Result<bool, NvencErr> {
        Ok(true)
    }

    fn lock_and_copy_bitstream(
        &mut self,
        slot: usize,
    ) -> std::result::Result<(Vec<u8>, u32), NvencErr> {
        let pic_type = if self.slot_idr[slot] { 3 } else { 0 };
        Ok((vec![0, 0, 0, 1, 0x65], pic_type))
    }

    fn reconfigure(
        &mut self,
        _bitrate_bps: u32,
        _vbv_bits: u32,
        _manual: bool,
    ) -> std::result::Result<(), NvencErr> {
        Ok(())
    }

    fn flush_eos(&mut self) {}
}

fn d3d_frame_with_ts(seq: u64, ts_us: u32) -> CapturedFrame {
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
fn nvenc_driver_pts_expands_monotonically_across_u32_wrap_and_jitter() {
    let mut eng = NvencEngine::new(RecordingNvencOps::new(), EncoderConfig::default());

    let t0 = u32::MAX - 5_000;
    eng.submit_encode(
        1,
        &d3d_frame_with_ts(1, t0),
        true,
        Timestamp(t0.wrapping_add(40_000)),
    )
    .unwrap();
    let _ = eng.recv_encoded(Duration::from_millis(5)).unwrap().unwrap();

    // 失败的提交不得推进 MonotonicDriverPts
    eng.ops.fail_encode_once = true;
    let t_wrap = 11_666u32;
    assert!(matches!(
        eng.submit_encode(
            2,
            &d3d_frame_with_ts(2, t_wrap),
            false,
            Timestamp(t_wrap.wrapping_add(40_000))
        ),
        Err(Error::EncoderDroppedFrame { .. })
    ));

    eng.submit_encode(
        3,
        &d3d_frame_with_ts(3, t_wrap),
        false,
        Timestamp(t_wrap.wrapping_add(40_000)),
    )
    .unwrap();
    let _ = eng.recv_encoded(Duration::from_millis(5)).unwrap().unwrap();

    // 轻微倒退（100µs）：保底严格单调 +1µs，不回拨基准
    eng.submit_encode(
        4,
        &d3d_frame_with_ts(4, t_wrap - 100),
        false,
        Timestamp((t_wrap - 100).wrapping_add(40_000)),
    )
    .unwrap();
    let _ = eng.recv_encoded(Duration::from_millis(5)).unwrap().unwrap();

    let t_next = t_wrap + 16_667;
    eng.submit_encode(
        5,
        &d3d_frame_with_ts(5, t_next),
        false,
        Timestamp(t_next.wrapping_add(40_000)),
    )
    .unwrap();
    let _ = eng.recv_encoded(Duration::from_millis(5)).unwrap().unwrap();

    // 45 分钟静屏（> i32::MAX）仍正向展开
    let t_idle = t_next.wrapping_add(2_700_000_000);
    eng.submit_encode(
        6,
        &d3d_frame_with_ts(6, t_idle),
        true,
        Timestamp(t_idle.wrapping_add(40_000)),
    )
    .unwrap();
    let _ = eng.recv_encoded(Duration::from_millis(5)).unwrap().unwrap();

    let pts = &eng.ops.submitted_pts;
    assert_eq!(pts.len(), 5);
    assert_eq!(pts[0], u64::from(t0));
    let expected_wrap = (1u64 << 32) + u64::from(t_wrap);
    assert_eq!(pts[1], expected_wrap);
    assert_eq!(pts[2], expected_wrap + 1);
    assert_eq!(pts[3], expected_wrap + 16_667);
    assert_eq!(pts[4], expected_wrap + 16_667 + 2_700_000_000);
    for w in pts.windows(2) {
        assert!(w[1] > w[0], "NVENC 驱动 PTS 必须严格单调递增: {pts:?}");
    }
}

#[test]
fn nvenc_driver_pts_allows_71min_idle_when_wall_clock_confirms() {
    let mut tracker = MonotonicDriverPts::default();
    let t0 = Instant::now();
    let (p0, u0, r0) = tracker.peek(100_000, t0);
    tracker.commit(p0, u0, r0, t0);
    let t_after_idle = t0 + Duration::from_secs(71 * 60);
    let raw_after = 100_000u32.wrapping_add(71 * 60 * 1_000_000);
    let (p1, _, _) = tracker.peek(raw_after, t_after_idle);
    assert_eq!(p1, 100_000u64 + 71 * 60 * 1_000_000);
}
