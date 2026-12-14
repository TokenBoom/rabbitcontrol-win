use std::time::{Duration, Instant};

use super::*;

fn step_ms(base: Instant, idx: usize, step: u64) -> Instant {
    base + Duration::from_millis(idx as u64 * step)
}

fn run_seq(seq: &[(i16, i16)], step: u64) -> Vec<Option<(i16, i16)>> {
    let mut f = WheelAxisFilter::default();
    let t0 = Instant::now();
    seq.iter()
        .enumerate()
        .map(|(i, &(dx, dy))| f.filter(dx, dy, step_ms(t0, i, step)))
        .collect()
}

/// 校验序列在 X/Y 互换与四象限正负翻转下输出完全对称。
fn assert_symmetric(seq: &[(i16, i16)], expected: &[Option<(i16, i16)>]) {
    let flip = |v: i16, neg: bool| -> i16 {
        if neg {
            v.wrapping_neg()
        } else {
            v
        }
    };
    for swap in [false, true] {
        for neg_x in [false, true] {
            for neg_y in [false, true] {
                let in_seq: Vec<(i16, i16)> = seq
                    .iter()
                    .map(|&(dx, dy)| {
                        let (a, b) = if swap { (dy, dx) } else { (dx, dy) };
                        (flip(a, neg_x), flip(b, neg_y))
                    })
                    .collect();
                let exp_seq: Vec<Option<(i16, i16)>> = expected
                    .iter()
                    .map(|opt| {
                        opt.map(|(dx, dy)| {
                            let (a, b) = if swap { (dy, dx) } else { (dx, dy) };
                            (flip(a, neg_x), flip(b, neg_y))
                        })
                    })
                    .collect();
                // 跳过含 i16::MIN 取反的变体（i16::MIN.wrapping_neg() == i16::MIN 会破坏符号映射）
                let has_min = seq.iter().any(|&(dx, dy)| dx == i16::MIN || dy == i16::MIN);
                if has_min && (neg_x || neg_y) {
                    continue;
                }
                assert_eq!(
                    run_seq(&in_seq, 8),
                    exp_seq,
                    "对称性失败: swap={swap}, neg_x={neg_x}, neg_y={neg_y}"
                );
            }
        }
    }
}

#[test]
fn t1_pure_axes_extremes_zero_and_reversal() {
    let mut f = WheelAxisFilter::default();
    let t0 = Instant::now();

    // 空闲态单像素纯横向首条立即响应
    assert_eq!(f.filter(1, 0, t0), Some((1, 0)));
    assert_eq!(f.state(), WheelAxisState::Horizontal);
    // 同轴反向立即响应
    assert_eq!(
        f.filter(-1, 0, t0 + Duration::from_millis(8)),
        Some((-1, 0))
    );
    // 零向量不输出且不破坏当前状态
    assert_eq!(f.filter(0, 0, t0 + Duration::from_millis(16)), None);
    assert_eq!(f.state(), WheelAxisState::Horizontal);

    // 极值 i16::MIN / i16::MAX 零溢出
    f.reset();
    assert_eq!(f.filter(i16::MIN, 0, t0), Some((i16::MIN, 0)));
    assert_eq!(
        f.filter(i16::MAX, 0, t0 + Duration::from_millis(8)),
        Some((i16::MAX, 0))
    );
    assert_eq!(
        f.filter(0, i16::MIN, t0 + Duration::from_millis(16)),
        Some((0, i16::MIN))
    );
    assert_eq!(f.state(), WheelAxisState::Vertical);
    assert_eq!(
        f.filter(i16::MIN, i16::MIN, t0 + Duration::from_millis(24)),
        Some((0, i16::MIN))
    );
    assert_eq!(
        f.filter(0, i16::MAX, t0 + Duration::from_millis(32)),
        Some((0, i16::MAX))
    );

    // 对称性校验：纯轴序列（含反向与 0）
    assert_symmetric(
        &[(0, 1), (0, -1), (0, 0), (0, -20), (0, 15)],
        &[
            Some((0, 1)),
            Some((0, -1)),
            None,
            Some((0, -20)),
            Some((0, 15)),
        ],
    );
}

#[test]
fn t2_fast_scroll_and_momentum_tail_with_subpixel_cross_bleed() {
    let mut seq = vec![(0, -80)];
    let mut expected = vec![Some((0, -80))];
    for _ in 0..3 {
        for &(dx, dy) in &[(-25, -59), (-23, -56), (-1, -40), (-4, -5)] {
            seq.push((dx, dy));
            expected.push(Some((0, dy)));
        }
    }
    // 惯性尾部：(-1, -1) 连续 10 次并穿插孤立 (-1, 0) 亚像素步进抖动
    for i in 0..10 {
        seq.push((-1, -1));
        expected.push(Some((0, -1)));
        if i % 2 == 0 {
            seq.push((-1, 0));
            expected.push(None);
        }
    }
    assert_symmetric(&seq, &expected);
}

#[test]
fn t3_diagonal_start_subpixel_jitter_and_exit() {
    // 1) 空闲态 M >= 4 斜向从首条即保留双轴，且四象限对称
    assert_symmetric(
        &[(8, -8), (7, -9), (6, -6)],
        &[Some((8, -8)), Some((7, -9)), Some((6, -6))],
    );

    // 2) 2D 画布慢速斜滚中夹杂单条 (0, -1) 亚像素步进：不断开斜向，零阶梯卡顿
    assert_symmetric(
        &[(4, -4), (3, -4), (0, -1), (3, -3), (2, -2)],
        &[
            Some((4, -4)),
            Some((3, -4)),
            Some((0, -1)),
            Some((3, -3)),
            Some((2, -2)),
        ],
    );

    // 3) 起手微小 (-1, -1) 不锁粘滞斜向：下一帧 (-15, -35) 立刻进入 Vertical 抑制横向
    let mut f = WheelAxisFilter::default();
    let t0 = Instant::now();
    assert_eq!(f.filter(-1, -1, t0), Some((-1, -1)));
    assert_eq!(f.state(), WheelAxisState::Idle);
    assert_eq!(
        f.filter(-15, -35, t0 + Duration::from_millis(8)),
        Some((0, -35))
    );
    assert_eq!(f.state(), WheelAxisState::Vertical);

    // 4) 单轴态进入明确斜向：第 3 条生效
    assert_symmetric(
        &[(0, -20), (8, -8), (8, -8), (8, -8), (7, -9)],
        &[
            Some((0, -20)),
            Some((0, -8)),
            Some((0, -8)),
            Some((8, -8)),
            Some((7, -9)),
        ],
    );

    // 5) 斜向态退出：连续 2 条 M >= 2m 或连续 3 条 2M >= 3m（消除 1.5x..2.0x 死区）
    assert_symmetric(
        &[(8, -8), (-2, -4), (-2, -4)],
        &[Some((8, -8)), Some((-2, -4)), Some((0, -4))],
    );
    assert_symmetric(
        &[(8, -8), (-20, -35), (-20, -35), (-20, -35)],
        &[
            Some((8, -8)),
            Some((-20, -35)),
            Some((-20, -35)),
            Some((0, -35)),
        ],
    );
    // 斜向态连续 2 条纯单轴：两条都零丢失输出，且第 2 条后回落单轴
    let mut f2 = WheelAxisFilter::default();
    assert_eq!(f2.filter(8, -8, t0), Some((8, -8)));
    assert_eq!(f2.state(), WheelAxisState::Diagonal);
    assert_eq!(
        f2.filter(0, -5, t0 + Duration::from_millis(8)),
        Some((0, -5))
    );
    assert_eq!(f2.state(), WheelAxisState::Diagonal);
    assert_eq!(
        f2.filter(0, -6, t0 + Duration::from_millis(16)),
        Some((0, -6))
    );
    assert_eq!(f2.state(), WheelAxisState::Vertical);
}

#[test]
fn t4_intentional_axis_switching() {
    // 1) 空闲起手纯横向 (1, 0) 首条立即响应
    assert_symmetric(&[(1, 0)], &[Some((1, 0))]);

    // 2) 纵滚后接纯横向 |dx| >= 4 首条切换
    assert_symmetric(&[(0, -40), (4, 0)], &[Some((0, -40)), Some((4, 0))]);

    // 3) 纵滚后接 3x 以上且 M >= 4 双轴 (24, -2) 首条切换
    assert_symmetric(
        &[(0, -40), (24, -2), (10, -1)],
        &[Some((0, -40)), Some((24, 0)), Some((10, 0))],
    );

    // 4) 纵滚后接连续微量纯横向 (1, 0), (1, 0)：首条抑制，第 2 条切换
    assert_symmetric(
        &[(0, -40), (1, 0), (1, 0), (2, 0)],
        &[Some((0, -40)), None, Some((1, 0)), Some((2, 0))],
    );

    // 5) 纵滚后接连续中等混合转向 (9, -5), (9, -5)：第 2 条切换，不补发旧分量
    assert_symmetric(
        &[(0, -40), (9, -5), (9, -5), (8, -4)],
        &[Some((0, -40)), Some((0, -5)), Some((9, 0)), Some((8, 0))],
    );

    // 6) 微量纯跨轴 (1, 0) 后立刻跟中等混合转向 (9, -5)：共同计入横向候选，第 2 条切换
    assert_symmetric(
        &[(0, -40), (1, 0), (9, -5)],
        &[Some((0, -40)), None, Some((9, 0))],
    );
}

#[test]
fn t5_threshold_boundaries_and_candidate_interruption() {
    let t0 = Instant::now();

    // 比例 3:2 精确边界（Idle）：(2, -3) 满足 2*3 == 3*2 -> Vertical；(3, -4) 2*4 < 3*3 且 M=4 -> Diagonal
    let mut f = WheelAxisFilter::default();
    assert_eq!(f.filter(2, -3, t0), Some((0, -3)));
    assert_eq!(f.state(), WheelAxisState::Vertical);
    f.reset();
    assert_eq!(f.filter(3, -4, t0), Some((3, -4)));
    assert_eq!(f.state(), WheelAxisState::Diagonal);

    // 比例 3:1 与 M=4 精确边界（Vertical）：(3, -1) M=3 < 4 不首条切；(4, -1) M=4 >= 4 且 4 >= 3*1 首条切
    f.reset();
    assert_eq!(f.filter(0, -20, t0), Some((0, -20)));
    assert_eq!(
        f.filter(3, -1, t0 + Duration::from_millis(8)),
        Some((0, -1))
    );
    assert_eq!(f.state(), WheelAxisState::Vertical);
    assert_eq!(
        f.filter(4, -1, t0 + Duration::from_millis(16)),
        Some((4, 0))
    );
    assert_eq!(f.state(), WheelAxisState::Horizontal);

    // 比例 4:3 精确边界（Vertical 进 Diagonal）：(3, -4) 4*3 == 3*4 且 M=4 计入候选；(2, -3) 4*2 < 3*3 不计入
    f.reset();
    assert_eq!(f.filter(0, -20, t0), Some((0, -20)));
    assert_eq!(
        f.filter(3, -4, t0 + Duration::from_millis(8)),
        Some((0, -4))
    );
    assert_eq!(
        f.filter(3, -4, t0 + Duration::from_millis(16)),
        Some((0, -4))
    );
    // 被一条 (2, -3) 打断后候选清零，后续单条 (3, -4) 不能触发斜向
    assert_eq!(
        f.filter(2, -3, t0 + Duration::from_millis(24)),
        Some((0, -3))
    );
    assert_eq!(
        f.filter(3, -4, t0 + Duration::from_millis(32)),
        Some((0, -4))
    );
    assert_eq!(f.state(), WheelAxisState::Vertical);

    // 候选方向切换时重新计数：先 1 条横向候选再 1 条斜向候选，均不触发切换
    f.reset();
    assert_eq!(f.filter(0, -20, t0), Some((0, -20)));
    assert_eq!(
        f.filter(9, -5, t0 + Duration::from_millis(8)),
        Some((0, -5))
    );
    assert_eq!(
        f.filter(6, -6, t0 + Duration::from_millis(16)),
        Some((0, -6))
    );
    assert_eq!(
        f.filter(9, -5, t0 + Duration::from_millis(24)),
        Some((0, -5))
    );
    assert_eq!(f.state(), WheelAxisState::Vertical);

    // 稳定双轴交替略偏不来回抖动
    f.reset();
    assert_eq!(f.filter(6, -6, t0), Some((6, -6)));
    for i in 1..=10 {
        let (dx, dy) = if i % 2 == 0 { (4, -8) } else { (8, -4) };
        assert_eq!(
            f.filter(dx, dy, t0 + Duration::from_millis(i * 8)),
            Some((dx, dy))
        );
        assert_eq!(f.state(), WheelAxisState::Diagonal);
    }
}

#[test]
fn t6_segmentation_timeouts_same_timestamp_rollback_and_isolation() {
    let t0 = Instant::now();
    let mut a = WheelAxisFilter::default();
    let mut b = WheelAxisFilter::default();

    // 119 ms 仍在同一手势内（孤立 (1,0) 被抑制）；120 ms 精确重置（(1,0) 立刻放行）
    assert_eq!(a.filter(0, -40, t0), Some((0, -40)));
    assert_eq!(a.filter(1, 0, t0 + Duration::from_millis(119)), None);
    assert_eq!(a.state(), WheelAxisState::Vertical);

    // 零向量不续期：在 t0+119ms 后，先给 (0,0) 在 t0+180ms（不续期），再给 (1,0) 在 t0+239ms（距 119ms 已满 120ms -> 重置）
    assert_eq!(a.filter(0, 0, t0 + Duration::from_millis(180)), None);
    assert_eq!(
        a.filter(1, 0, t0 + Duration::from_millis(239)),
        Some((1, 0))
    );
    assert_eq!(a.state(), WheelAxisState::Horizontal);

    // 121 ms 超时重置
    assert_eq!(
        a.filter(0, -1, t0 + Duration::from_millis(360)),
        Some((0, -1))
    );
    assert_eq!(a.state(), WheelAxisState::Vertical);

    // 同一时间戳多条事件按序计数（模拟同批到达）
    let mut batch = WheelAxisFilter::default();
    assert_eq!(batch.filter(0, -40, t0), Some((0, -40)));
    assert_eq!(batch.filter(9, -5, t0), Some((0, -5)));
    assert_eq!(batch.filter(9, -5, t0), Some((9, 0)));
    assert_eq!(batch.state(), WheelAxisState::Horizontal);

    // 时间倒退按新手势处理
    let t_later = t0 + Duration::from_millis(50);
    assert_eq!(a.filter(0, -40, t_later), Some((0, -40)));
    assert_eq!(a.filter(1, 0, t0), Some((1, 0)));
    assert_eq!(a.state(), WheelAxisState::Horizontal);

    // 两条独立过滤器交错调用零串态
    assert_eq!(b.filter(40, 0, t0), Some((40, 0)));
    assert_eq!(a.filter(0, -40, t_later), Some((0, -40)));
    assert_eq!(
        b.filter(10, -2, t0 + Duration::from_millis(8)),
        Some((10, 0))
    );
    assert_eq!(
        a.filter(-2, -10, t_later + Duration::from_millis(8)),
        Some((0, -10))
    );
    assert_eq!(a.state(), WheelAxisState::Vertical);
    assert_eq!(b.state(), WheelAxisState::Horizontal);
}
