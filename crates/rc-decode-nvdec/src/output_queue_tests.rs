use super::*;

fn gate_ready() -> SyncGate {
    let mut g = SyncGate::new();
    assert_eq!(g.admit(true, false), Admit::Feed);
    g
}

#[test]
fn zero_outputs_wait_for_keyframe_then_nothing() {
    let mut g = SyncGate::new();
    let mut q: OutputQueue<u32> = OutputQueue::new();
    assert!(g.waiting_keyframe());
    // 等关键帧期间 P 帧被拒收
    assert_eq!(g.admit(false, false), Admit::SkipNeedKeyframe);
    // IDR 放行；若 IDR 本包 0 产出（只有参数集）：已清等待位 → Nothing（与 MF 一致）
    assert_eq!(g.admit(true, false), Admit::Feed);
    assert_eq!(g.finish(&mut q), (Verdict::Nothing, 0));
    assert!(!g.waiting_keyframe());
}

#[test]
fn empty_packet_never_feeds() {
    let mut g = SyncGate::new();
    assert_eq!(g.admit(true, true), Admit::SkipNeedKeyframe);
    assert_eq!(g.admit(false, true), Admit::SkipNeedKeyframe);
    let mut g = gate_ready();
    assert_eq!(g.admit(false, true), Admit::SkipNothing);
}

#[test]
fn one_output_is_returned() {
    let mut g = gate_ready();
    let mut q = OutputQueue::new();
    q.push(7u32);
    assert_eq!(g.finish(&mut q), (Verdict::Frame(7), 0));
    assert!(q.is_empty());
    assert_eq!(g.dropped_total(), 0);
}

#[test]
fn many_outputs_return_latest_and_count_drops() {
    let mut g = gate_ready();
    let mut q = OutputQueue::new();
    q.push(1u32);
    q.push(2);
    q.push(3);
    assert_eq!(g.finish(&mut q), (Verdict::Frame(3), 2));
    assert!(q.is_empty(), "旧画面不得留到下一次");
    assert_eq!(g.dropped_total(), 2);
    // 下一包 0 产出：不得吐出旧画面
    assert_eq!(g.finish(&mut q), (Verdict::Nothing, 0));
}

#[test]
fn queue_is_bounded_and_evicts_oldest() {
    let mut q = OutputQueue::with_capacity(2);
    assert_eq!(q.push(1), 0);
    assert_eq!(q.push(2), 0);
    assert_eq!(q.push(3), 1);
    assert_eq!(q.len(), 2);
    assert_eq!(q.take_latest(), (Some(3), 1));
    let mut g = gate_ready();
    let mut q = OutputQueue::new();
    for i in 0..10u32 {
        q.push(i);
    }
    assert_eq!(q.len(), OUTPUT_QUEUE_CAP);
    let (v, _) = g.finish(&mut q);
    assert_eq!(v, Verdict::Frame(9));
}

#[test]
fn flush_discards_inflight_and_waits_for_keyframe() {
    let mut g = gate_ready();
    let mut q = OutputQueue::new();
    q.push(1u32);
    q.push(2);
    g.flush(&mut q);
    assert!(q.is_empty(), "flush 后无孤儿");
    assert!(g.waiting_keyframe());
    assert_eq!(g.dropped_total(), 2);
    assert_eq!(g.admit(false, false), Admit::SkipNeedKeyframe);
    assert_eq!(g.finish(&mut q), (Verdict::NeedKeyframe, 0));
    // flush 后下一个包要带 DISCONTINUITY，且只带一次
    assert!(g.take_discontinuity());
    assert!(!g.take_discontinuity());
}

#[test]
fn fail_behaves_like_flush_and_reports_need_keyframe() {
    let mut g = gate_ready();
    let mut q = OutputQueue::new();
    q.push(5u32);
    assert_eq!(g.fail(&mut q), 1);
    assert!(g.waiting_keyframe());
    assert_eq!(g.finish(&mut q), (Verdict::NeedKeyframe, 0));
}

#[test]
fn output_clears_waiting_even_without_idr_admit() {
    // 即使等待位还在（例如错误后 IDR 本包再失败又恢复），解出画面就清除。
    let mut g = SyncGate::new();
    let mut q = OutputQueue::new();
    q.push(1u32);
    assert_eq!(g.finish(&mut q), (Verdict::Frame(1), 0));
    assert!(!g.waiting_keyframe());
}

#[test]
fn orphans_at_entry_are_counted() {
    let mut g = gate_ready();
    g.note_orphans(3);
    assert_eq!(g.dropped_total(), 3);
}

#[test]
fn keyed_handles_register_lazily_once_and_drain_all() {
    let mut h: KeyedHandles<u32> = KeyedHandles::new();
    let mut made = 0;
    for _ in 0..3 {
        let v = h
            .get_or_insert_with::<()>(0xA, || {
                made += 1;
                Ok(11)
            })
            .unwrap();
        assert_eq!(*v, 11);
    }
    assert_eq!(made, 1, "同一指针只注册一次");
    h.get_or_insert_with::<()>(0xB, || Ok(22)).unwrap();
    assert_eq!(h.len(), 2);
    // 失败不入表
    assert!(h.get_or_insert_with(0xC, || Err("x")).is_err());
    assert_eq!(h.len(), 2);
    let mut drained = h.drain();
    drained.sort();
    assert_eq!(drained, vec![11, 22]);
    assert!(h.is_empty());
    // 重建后同地址重新注册（不会命中旧句柄）
    let v = h.get_or_insert_with::<()>(0xA, || Ok(33)).unwrap();
    assert_eq!(*v, 33);
}

#[test]
fn device_fatal_codes_are_split_from_stream_errors() {
    for fatal in [2, 3, 100, 101, 201, 700, 719, 999] {
        assert!(crate::is_device_fatal(fatal), "{fatal}");
    }
    for stream in [1, 200, 300, 400, 801] {
        assert!(!crate::is_device_fatal(stream), "{stream}");
    }
}
