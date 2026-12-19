use super::*;

#[test]
fn pacer_clamps_fps_and_first_frame_has_zero_wait() {
    let p = AntiBurstPacer::new(10);
    assert_eq!(p.fps(), 30);
    let high = AntiBurstPacer::new(999);
    assert_eq!(high.fps(), 480);

    let t0 = Instant::now();
    assert_eq!(p.peek_wait(t0), Duration::ZERO);
    assert_eq!(high.peek_wait(t0), Duration::ZERO);
}

#[test]
fn pacer_caps_burst_wait_to_half_period_and_only_advances_on_commit() {
    let mut p = AntiBurstPacer::new(60);
    let period = Duration::from_nanos(1_000_000_000 / 60);
    let t0 = Instant::now();
    // 未 commit（模拟跳过/过期帧）：不会推进锚点
    assert_eq!(p.peek_wait(t0), Duration::ZERO);
    assert_eq!(p.peek_wait(t0 + Duration::from_millis(1)), Duration::ZERO);

    // 真实呈现后 commit
    p.commit(t0);

    // 紧贴前帧 1ms 到达：最多等待 period / 2，绝不无限堆积
    let w1 = p.peek_wait(t0 + Duration::from_millis(1));
    assert_eq!(w1, period / 2);
    // 若该帧最终未呈现（未 commit），随后满周期到达不会把上次未提交帧误算为已呈现
    let t_after_skip = t0 + period;
    assert_eq!(p.peek_wait(t_after_skip), Duration::ZERO);

    // 超过 2 * period 静止后唤醒：0ms 立即放行
    let t_idle = t0 + period * 3;
    assert_eq!(p.peek_wait(t_idle), Duration::ZERO);
    p.commit(t_idle);

    // 晚到帧（t_idle + period + 2ms）以真实提交时刻重锚
    let t_late = t_idle + period + Duration::from_millis(2);
    assert_eq!(p.peek_wait(t_late), Duration::ZERO);
    p.commit(t_late);
    let w_catchup = p.peek_wait(t_late + Duration::from_millis(1));
    assert_eq!(w_catchup, period / 2);

    p.reset();
    assert_eq!(
        p.peek_wait(t_late + Duration::from_millis(2)),
        Duration::ZERO
    );
}
