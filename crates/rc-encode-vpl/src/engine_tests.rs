use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rc_types::{CaptureSeq, CpuFrame, PixelFormat};

use super::*;

struct GuardToken {
    live: Arc<AtomicUsize>,
    drop_log: Arc<Mutex<Vec<&'static str>>>,
}
impl Drop for GuardToken {
    fn drop(&mut self) {
        self.live.fetch_sub(1, Ordering::AcqRel);
        self.drop_log.lock().unwrap().push("guard");
    }
}

struct MockVplOps {
    live_guards: Arc<AtomicUsize>,
    drop_log: Arc<Mutex<Vec<&'static str>>>,
    slot_ready: [bool; MAX_IN_FLIGHT],
    slot_data: [Option<(Vec<u8>, u16)>; MAX_IN_FLIGHT],
    resets: Vec<(u32, bool)>,
    fail_reset_unsupported: bool,
    fail_reset_fatal: bool,
    fail_drain_eos: bool,
    fail_sync_err: Option<VplErr>,
    sync_timeout: bool,
    discard_calls: usize,
    max_tasks: usize,
    last_remaining_budget_us: Option<i32>,
    submitted_pts: Vec<u64>,
    fail_encode_busy_once: bool,
}

impl Drop for MockVplOps {
    fn drop(&mut self) {
        self.drop_log.lock().unwrap().push("ops");
    }
}

impl MockVplOps {
    fn new(live_guards: Arc<AtomicUsize>, drop_log: Arc<Mutex<Vec<&'static str>>>) -> Self {
        Self {
            live_guards,
            drop_log,
            slot_ready: [true; MAX_IN_FLIGHT],
            slot_data: [None, None],
            resets: Vec::new(),
            fail_reset_unsupported: false,
            fail_reset_fatal: false,
            fail_drain_eos: false,
            fail_sync_err: None,
            sync_timeout: false,
            discard_calls: 0,
            max_tasks: MAX_IN_FLIGHT,
            last_remaining_budget_us: None,
            submitted_pts: Vec::new(),
            fail_encode_busy_once: false,
        }
    }
}

impl VplOps for MockVplOps {
    type InFlightGuard = GuardToken;

    fn max_concurrent_tasks(&self) -> usize {
        self.max_tasks
    }

    fn max_resolution(&self) -> Resolution {
        Resolution::new(3840, 2160)
    }

    fn prepare_input(
        &mut self,
        frame: &CapturedFrame,
        _expected: Resolution,
    ) -> std::result::Result<(usize, Self::InFlightGuard), VplErr> {
        self.live_guards.fetch_add(1, Ordering::AcqRel);
        Ok((
            frame.seq.0 as usize,
            GuardToken {
                live: Arc::clone(&self.live_guards),
                drop_log: Arc::clone(&self.drop_log),
            },
        ))
    }

    fn encode_frame_async(
        &mut self,
        slot: usize,
        _tex_key: usize,
        timestamp_us: u64,
        force_idr: bool,
        remaining_budget_us: i32,
    ) -> std::result::Result<(), VplErr> {
        if self.fail_encode_busy_once {
            self.fail_encode_busy_once = false;
            return Err(VplErr::Busy("simulated busy".into()));
        }
        self.submitted_pts.push(timestamp_us);
        self.last_remaining_budget_us = Some(remaining_budget_us);
        let ftype = if force_idr {
            MFX_FRAMETYPE_IDR
        } else {
            crate::abi::MFX_FRAMETYPE_P
        };
        let payload = if force_idr {
            vec![0, 0, 0, 1, 0x67, 0x64, 0, 0x28, 0, 0, 0, 1, 0x65, 0x88]
        } else {
            vec![0, 0, 0, 1, 0x41, 0x9A]
        };
        self.slot_data[slot] = Some((payload, ftype));
        Ok(())
    }

    fn sync_slot(&mut self, slot: usize, _timeout: Duration) -> std::result::Result<bool, VplErr> {
        if let Some(err) = self.fail_sync_err.clone() {
            return Err(err);
        }
        if self.sync_timeout {
            return Ok(false);
        }
        Ok(self.slot_ready[slot])
    }

    fn take_bitstream(&mut self, slot: usize) -> std::result::Result<(Vec<u8>, u16), VplErr> {
        self.slot_data[slot]
            .take()
            .ok_or_else(|| VplErr::Fatal("empty slot".into()))
    }

    fn discard_slot(&mut self, slot: usize) {
        self.slot_data[slot] = None;
        self.discard_calls += 1;
    }

    fn reset_bitrate(&mut self, bitrate_bps: u32, manual: bool) -> std::result::Result<(), VplErr> {
        if self.fail_reset_fatal {
            return Err(VplErr::Fatal("partial acceleration".into()));
        }
        if self.fail_reset_unsupported {
            return Err(VplErr::Unsupported("reset unsupported".into()));
        }
        self.resets.push((bitrate_bps, manual));
        Ok(())
    }

    fn drain_eos(&mut self) -> std::result::Result<Vec<(Vec<u8>, u16)>, VplErr> {
        if self.fail_drain_eos {
            return Err(VplErr::Fatal("drain_eos timeout".into()));
        }
        Ok(Vec::new())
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
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut eng = VplEngine::new(
        MockVplOps::new(Arc::clone(&guards), Arc::clone(&log)),
        EncoderConfig::default(),
    );
    assert!(eng.supports_pipelined_encode());

    eng.submit_encode(10, &fake_frame(0x1000, 100), true, Timestamp(50_000))
        .unwrap();
    assert_eq!(eng.ops().last_remaining_budget_us, Some(49_900));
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
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut eng = VplEngine::new(
        MockVplOps::new(Arc::clone(&guards), log),
        EncoderConfig::default(),
    );

    eng.submit_encode(1, &fake_frame(0xAAA, 100), true, Timestamp(50_000))
        .unwrap();
    let err = eng
        .submit_encode(2, &fake_frame(0xAAA, 200), false, Timestamp(50_000))
        .unwrap_err();
    assert!(matches!(err, Error::EncoderDroppedFrame { .. }));
    assert_eq!(guards.load(Ordering::Acquire), 1);
}

#[test]
fn reset_unsupported_latches_off_without_reconfigure_storm() {
    let guards = Arc::new(AtomicUsize::new(0));
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut ops = MockVplOps::new(Arc::clone(&guards), log);
    ops.fail_reset_unsupported = true;
    let mut eng = VplEngine::new(ops, EncoderConfig::default());

    eng.set_bitrate(4_000_000).unwrap();
    eng.submit_encode(1, &fake_frame(0x100, 100), true, Timestamp(50_000))
        .unwrap();
    eng.set_bitrate(5_000_000).unwrap();
    assert!(!eng.wants_idle_drain_for_pending_update());
}

#[test]
fn reset_fatal_poisons_session_instead_of_silently_continuing() {
    let guards = Arc::new(AtomicUsize::new(0));
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut ops = MockVplOps::new(Arc::clone(&guards), log);
    ops.fail_reset_fatal = true;
    let mut eng = VplEngine::new(ops, EncoderConfig::default());

    assert!(matches!(eng.set_bitrate(4_000_000), Err(Error::Encoder(_))));
    assert!(matches!(
        eng.submit_encode(1, &fake_frame(0x100, 100), true, Timestamp(50_000)),
        Err(Error::Encoder(_))
    ));
}

#[test]
fn poisoned_session_defers_unsynced_guards_until_after_ops_drop() {
    let guards = Arc::new(AtomicUsize::new(0));
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut ops = MockVplOps::new(Arc::clone(&guards), Arc::clone(&log));
    ops.sync_timeout = true;
    {
        let mut eng = VplEngine::new(ops, EncoderConfig::default());
        eng.submit_encode(1, &fake_frame(0x100, 100), true, Timestamp(50_000))
            .unwrap();
        assert!(matches!(eng.flush(), Err(Error::Encoder(_))));
        assert_eq!(guards.load(Ordering::Acquire), 1);
    }
    assert_eq!(guards.load(Ordering::Acquire), 0);
    let events = log.lock().unwrap().clone();
    assert_eq!(events, vec!["ops", "guard"]);
}

#[test]
fn drain_eos_error_poisons_session() {
    let guards = Arc::new(AtomicUsize::new(0));
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut ops = MockVplOps::new(Arc::clone(&guards), log);
    ops.fail_drain_eos = true;
    let mut eng = VplEngine::new(ops, EncoderConfig::default());

    assert!(matches!(eng.flush(), Err(Error::Encoder(_))));
    assert!(matches!(
        eng.submit_encode(2, &fake_frame(0x200, 200), false, Timestamp(50_000)),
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
fn single_task_async_depth_gates_second_submit_via_idle_drain() {
    let guards = Arc::new(AtomicUsize::new(0));
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut ops = MockVplOps::new(Arc::clone(&guards), log);
    ops.max_tasks = 1;
    let mut eng = VplEngine::new(ops, EncoderConfig::default());

    assert!(!eng.wants_idle_drain_for_pending_update());
    eng.submit_encode(1, &fake_frame(0x100, 100), true, Timestamp(50_000))
        .unwrap();
    assert!(eng.wants_idle_drain_for_pending_update());
    assert!(matches!(
        eng.submit_encode(2, &fake_frame(0x200, 200), false, Timestamp(50_000)),
        Err(Error::EncoderDroppedFrame { .. })
    ));
    let (tok, res) = eng.recv_encoded(Duration::from_millis(5)).unwrap().unwrap();
    assert_eq!(tok, 1);
    assert!(res.is_ok());
    assert!(!eng.wants_idle_drain_for_pending_update());
    eng.submit_encode(2, &fake_frame(0x200, 200), false, Timestamp(50_000))
        .unwrap();
}

#[test]
fn driver_pts_expands_monotonically_across_u32_wrap_and_jitter() {
    let guards = Arc::new(AtomicUsize::new(0));
    let log = Arc::new(Mutex::new(Vec::new()));
    let ops = MockVplOps::new(Arc::clone(&guards), log);
    let mut eng = VplEngine::new(ops, EncoderConfig::default());

    let t0 = u32::MAX - 5_000;
    eng.submit_encode(
        1,
        &fake_frame(1, t0),
        true,
        Timestamp(t0.wrapping_add(40_000)),
    )
    .unwrap();
    let _ = eng.recv_encoded(Duration::from_millis(5)).unwrap().unwrap();

    // 模拟一次 Busy 失败：不能污染 MonotonicDriverPts 状态
    eng.ops.fail_encode_busy_once = true;
    let t_busy = 11_666u32;
    assert!(matches!(
        eng.submit_encode(
            2,
            &fake_frame(2, t_busy),
            false,
            Timestamp(t_busy.wrapping_add(40_000))
        ),
        Err(Error::EncoderDroppedFrame { .. })
    ));

    // 跨 u32::MAX 回绕后正式提交：PTS 单调展开且低 32 位精确等于 raw
    eng.submit_encode(
        3,
        &fake_frame(3, t_busy),
        false,
        Timestamp(t_busy.wrapping_add(40_000)),
    )
    .unwrap();
    let _ = eng.recv_encoded(Duration::from_millis(5)).unwrap().unwrap();

    // 轻微倒退（100µs）：保底严格单调 +1µs，不回拨基准
    let t_back = t_busy - 100;
    eng.submit_encode(
        4,
        &fake_frame(4, t_back),
        false,
        Timestamp(t_back.wrapping_add(40_000)),
    )
    .unwrap();
    let _ = eng.recv_encoded(Duration::from_millis(5)).unwrap().unwrap();

    // 正常下一帧恢复精准展开（不漂移）
    let t_next = t_busy + 16_667;
    eng.submit_encode(
        5,
        &fake_frame(5, t_next),
        false,
        Timestamp(t_next.wrapping_add(40_000)),
    )
    .unwrap();
    let _ = eng.recv_encoded(Duration::from_millis(5)).unwrap().unwrap();

    // 45 分钟超长静屏（> i32::MAX）仍正向展开
    let t_idle = t_next.wrapping_add(2_700_000_000);
    eng.submit_encode(
        6,
        &fake_frame(6, t_idle),
        true,
        Timestamp(t_idle.wrapping_add(40_000)),
    )
    .unwrap();
    let _ = eng.recv_encoded(Duration::from_millis(5)).unwrap().unwrap();

    let pts = &eng.ops().submitted_pts;
    assert_eq!(pts.len(), 5);
    assert_eq!(pts[0], u64::from(t0));
    let expected_wrap = (1u64 << 32) + u64::from(t_busy);
    assert_eq!(pts[1], expected_wrap);
    assert_eq!(pts[1] as u32, t_busy);
    assert_eq!(pts[2], expected_wrap + 1);
    assert_eq!(pts[3], expected_wrap + 16_667);
    assert_eq!(pts[4], expected_wrap + 16_667 + 2_700_000_000);
    for w in pts.windows(2) {
        assert!(w[1] > w[0], "VPL 驱动 PTS 必须严格单调递增: {pts:?}");
    }
}

#[test]
fn max_in_flight_declares_2_and_throttles_burst_error_logs() {
    let guards = Arc::new(AtomicUsize::new(0));
    let drop_log = Arc::new(Mutex::new(Vec::new()));
    let mut ops = MockVplOps::new(Arc::clone(&guards), drop_log);
    ops.max_tasks = 1;
    let mut eng = VplEngine::new(ops, EncoderConfig::default());
    // 即使硬件 max_concurrent_tasks == 1，max_in_flight 仍保持 Some(2) 保留 req_rx 1 帧预备槽
    assert_eq!(eng.max_in_flight(), Some(MAX_IN_FLIGHT));
    eng.submit_encode(1, &fake_frame(0x100, 100), true, Timestamp(50_000))
        .unwrap();
    for tok in 2..=5 {
        assert!(matches!(
            eng.submit_encode(
                tok,
                &fake_frame(0x200 + tok as usize, 200),
                false,
                Timestamp(50_000)
            ),
            Err(Error::EncoderDroppedFrame { .. })
        ));
    }
    assert!(eng.last_err_log_at.is_some());
    assert_eq!(eng.suppressed_err_logs, 3);
}
