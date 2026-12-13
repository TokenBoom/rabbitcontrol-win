//! `stage_timing` 纯逻辑单测（不依赖 Windows API，可跨平台用 `rustc --test` 独立运行）。

use super::*;

#[test]
fn empty_tracker_returns_zero_snapshot() {
    let tracker = StageTimingTracker::new();
    assert_eq!(
        tracker.snapshot(3),
        StageTimingSnapshot {
            frames: 0,
            stale_frames: 3,
            decode_to_submit_p50_us: 0,
            decode_to_submit_p99_us: 0,
            submit_to_present_p50_us: 0,
            submit_to_present_p99_us: 0,
        }
    );
}

#[test]
fn wrapping_u32_timestamps_compute_exact_deltas() {
    let mut tracker = StageTimingTracker::new();
    // 跨 u32::MAX 回绕：decode=MAX-500, submit=300 (差 801µs), present=700 (差 400µs)
    let decode_done = u32::MAX - 500;
    let submit = 300;
    let present_done = 700;
    assert!(!tracker.record(decode_done, submit, present_done));
    let snap = tracker.snapshot(0);
    assert_eq!(snap.frames, 1);
    assert_eq!(snap.decode_to_submit_p50_us, 801);
    assert_eq!(snap.decode_to_submit_p99_us, 801);
    assert_eq!(snap.submit_to_present_p50_us, 400);
    assert_eq!(snap.submit_to_present_p99_us, 400);
}

#[test]
fn sentinel_zero_decode_timestamp_is_ignored_without_blocking_present_stage() {
    let mut tracker = StageTimingTracker::new();
    tracker.record(0, 5_000, 5_350);
    let snap = tracker.snapshot(2);
    assert_eq!(snap.frames, 1);
    assert_eq!(snap.stale_frames, 2);
    assert_eq!(snap.decode_to_submit_p50_us, 0);
    assert_eq!(snap.decode_to_submit_p99_us, 0);
    assert_eq!(snap.submit_to_present_p50_us, 350);
    assert_eq!(snap.submit_to_present_p99_us, 350);
}

#[test]
fn deltas_over_ten_seconds_are_ignored() {
    let mut tracker = StageTimingTracker::new();
    // 正常样本
    tracker.record(1_000, 1_200, 1_500);
    // 超过 10s 的异常值（含负向回绕 / 大跳变）
    tracker.record(
        1_000,
        1_000 + MAX_VALID_DELTA_US + 1,
        1_000 + MAX_VALID_DELTA_US + 200,
    );
    tracker.record(50_000, 10_000, 5_000); // 两次均负向回绕，差值接近 u32::MAX > 10s
                                           // 恰好等于 10s 边界应纳入
    tracker.record(100, 100 + MAX_VALID_DELTA_US, 100 + MAX_VALID_DELTA_US);

    let snap = tracker.snapshot(0);
    assert_eq!(snap.frames, 4);
    // decode_to_submit 合法样本仅有 [200, 10_000_000] → p50=200, p99=10_000_000
    assert_eq!(snap.decode_to_submit_p50_us, 200);
    assert_eq!(snap.decode_to_submit_p99_us, MAX_VALID_DELTA_US);
    // submit_to_present 合法样本有 [300, 199, 0] → 排序 [0, 199, 300] → p50=199, p99=300
    assert_eq!(snap.submit_to_present_p50_us, 199);
    assert_eq!(snap.submit_to_present_p99_us, 300);
}

#[test]
fn percentiles_match_nearest_rank_for_hundred_samples() {
    let mut tracker = StageTimingTracker::new();
    // 逆序灌入 1..=100，验证排序与最近秩法
    for i in (1u32..=100).rev() {
        let decode_done = 10_000;
        let submit = decode_done + i * 10; // 10, 20, ..., 1000
        let present = submit + i; // 1, 2, ..., 100
        tracker.record(decode_done, submit, present);
    }
    let snap = tracker.snapshot(0);
    assert_eq!(snap.frames, 100);
    assert_eq!(snap.decode_to_submit_p50_us, 500);
    assert_eq!(snap.decode_to_submit_p99_us, 990);
    assert_eq!(snap.submit_to_present_p50_us, 50);
    assert_eq!(snap.submit_to_present_p99_us, 99);
}

#[test]
fn log_trigger_fires_strictly_every_300_frames() {
    let mut tracker = StageTimingTracker::new();
    let mut triggered = Vec::new();
    for frame in 1u64..=905 {
        if tracker.record(100, 200, 300) {
            triggered.push(frame);
        }
    }
    assert_eq!(triggered, vec![300, 600, 900]);
    assert_eq!(tracker.snapshot(0).frames, 905);
}

#[test]
fn full_window_overwrite_evicts_old_outliers() {
    let mut tracker = StageTimingTracker::new();
    // 先灌满 WINDOW 帧大耗时（5000µs / 4000µs）
    for _ in 0..WINDOW {
        tracker.record(1_000, 6_000, 10_000);
    }
    let before = tracker.snapshot(0);
    assert_eq!(before.decode_to_submit_p50_us, 5_000);
    assert_eq!(before.submit_to_present_p99_us, 4_000);

    // 再灌入完整一轮 WINDOW 帧小耗时（100µs / 50µs），旧尖峰必须被完全覆盖
    for _ in 0..WINDOW {
        tracker.record(1_000, 1_100, 1_150);
    }
    let after = tracker.snapshot(0);
    assert_eq!(after.frames, (WINDOW * 2) as u64);
    assert_eq!(after.decode_to_submit_p50_us, 100);
    assert_eq!(after.decode_to_submit_p99_us, 100);
    assert_eq!(after.submit_to_present_p50_us, 50);
    assert_eq!(after.submit_to_present_p99_us, 50);
}
