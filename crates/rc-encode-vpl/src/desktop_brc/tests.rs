use super::*;

fn config(codec: Codec, bitrate_bps: u32, fps: u32) -> EncoderConfig {
    EncoderConfig {
        codec,
        bitrate_bps,
        fps,
        ..EncoderConfig::default()
    }
}

#[test]
fn desktop_reserve_keeps_rate_and_applies_codec_specific_caps() {
    assert_eq!(
        initial_brc(&config(Codec::Hevc, 14_000_000, 120)),
        (2, 7000, 112, 84)
    );
    assert_eq!(
        initial_brc(&config(Codec::H264, 14_000_000, 120)),
        (2, 7000, 80, 60)
    );
    assert_eq!(
        initial_brc(&config(Codec::Hevc, 4_000_000, 120)),
        (2, 2000, 40, 30)
    );
    assert_eq!(
        initial_brc(&config(Codec::H264, 4_000_000, 120)),
        (2, 2000, 40, 30)
    );

    for (codec, cap_kb) in [
        (Codec::Hevc, MAX_RESERVE_KB_HEVC),
        (Codec::H264, MAX_RESERVE_KB_H264),
    ] {
        for rate in [
            1,
            128_000,
            4_000_000,
            14_000_000,
            36_000_000,
            120_000_000,
            u32::MAX,
        ] {
            for fps in [1, 30, 60, 120, 165, 240, u32::MAX] {
                let base = compute_brc_params(rate, fps);
                let (mult, target, buf, init) = initial_brc(&config(codec, rate, fps));
                assert_eq!((mult, target), (base.0, base.1));
                assert!(buf >= base.2 && init > 0 && init < buf);
                if buf > base.2 {
                    assert!(u64::from(buf) * u64::from(mult) <= cap_kb);
                }
                assert_eq!(initial_brc(&config(Codec::Av1, rate, fps)), base);
            }
        }
    }
}

#[test]
fn only_requested_sparse_idrs_get_bounded_credit_and_peek_is_non_destructive() {
    let t0 = Instant::now();
    let mut s = SparseIdr::new(14_000_000, 224);

    let p0 = s.peek(0, t0, 120, true);
    assert_eq!(p0.missed, 0);
    s.commit(0, t0, p0);

    let p1 = s.peek(249_999, t0, 120, true);
    assert_eq!(p1.missed, 0);
    s.commit(249_999, t0, p1);

    // 多次 peek（模拟驱动 Busy 重试）不得提前消耗补偿或覆盖时间戳
    let p2_try1 = s.peek(499_999, t0, 120, true);
    let p2_try2 = s.peek(499_999, t0, 120, true);
    assert_eq!(p2_try1.missed, 8);
    assert_eq!(p2_try2.missed, 8);
    s.commit(499_999, t0, p2_try2);

    // 同一时间戳不再给第二次补偿
    assert_eq!(s.peek(499_999, t0, 120, true).missed, 0);

    // 低帧率与持续运动均受限
    let p3 = s.peek(999_999, t0, 10, true);
    assert_eq!(p3.missed, 4);
    s.commit(999_999, t0, p3);

    let mut cur = 999_999u32;
    for _ in 0..120 {
        cur = cur.wrapping_add(8_333);
        let p = s.peek(cur, t0, 120, true);
        assert_eq!(p.missed, 0);
        s.commit(cur, t0, p);
    }
}

#[test]
fn carry_survives_busy_retry_and_is_consumed_at_most_once() {
    let t0 = Instant::now();
    let mut s = SparseIdr::new(14_000_000, 224);
    let p0 = s.peek(0, t0, 120, true);
    s.commit(0, t0, p0);

    // 首帧 P 捕获了 500ms 空闲，写入 carry=8
    let p1 = s.peek(500_000, t0, 120, false);
    assert_eq!(p1.missed, 0);
    s.commit(500_000, t0, p1);

    // 随后 20ms 来的 IDR 首次提交遇 Busy 未 commit，5ms 后重试仍保留 carry=8
    assert_eq!(s.peek(520_000, t0, 120, true).missed, 8);
    let p2 = s.peek(525_000, t0, 120, true);
    assert_eq!(p2.missed, 8);
    s.commit(525_000, t0, p2);

    // 紧接着的第二次 IDR 不得复用同一 carry
    assert_eq!(s.peek(535_000, t0, 120, true).missed, 0);
}

#[test]
fn weak_network_rate_gate_blocks_recovery_and_preserves_idle_timestamp() {
    let t0 = Instant::now();
    let mut s = SparseIdr::new(14_000_000, 224);
    assert!(s.allows_recovery());
    let p0 = s.peek(0, t0, 120, true);
    s.commit(0, t0, p0);

    // 降到 2 Mbps / 4 Mbps / 10 Mbps（< 14M 的 75% = 10.5M）：即使间隔 2 秒也不放行
    for low_bps in [2_000_000, 4_000_000, 10_000_000] {
        s.update_bitrate(low_bps, 224);
        assert!(!s.allows_recovery());
        assert!(!s.can_hevc_reset(2_000_000, t0));
        assert_eq!(s.peek(2_000_000, t0, 120, true).missed, 0);
    }

    // 恢复至 12 Mbps（>= 8M 且 >= 10.5M）：由于 update_bitrate 保留了 previous_us，
    // 静屏后的首次恢复帧立即可获得补偿；但旧 carry 已被清空。
    s.update_bitrate(12_000_000, 224);
    assert!(s.allows_recovery());
    assert!(s.can_hevc_reset(2_000_000, t0));
    assert_eq!(s.peek(2_000_000, t0, 120, true).missed, 8);

    // 初始码率低于 8 Mbps 时始终关闭补偿
    let low_init = SparseIdr::new(6_000_000, 120);
    assert!(!low_init.allows_recovery());
}

#[test]
fn wall_clock_handles_idle_beyond_35_min_u32_half_wrap() {
    let t0 = Instant::now();
    let mut s = SparseIdr::new(14_000_000, 224);
    let p0 = s.peek(1_000, t0, 120, true);
    s.commit(1_000, t0, p0);
    s.record_hevc_reset(1_000, t0);

    // 模拟 40 分钟后（2_400_000_000 us > i32::MAX，u32 差值落入负半环）
    let t_40m = t0 + Duration::from_secs(2_400);
    let ts_40m = 1_000u32.wrapping_add(2_400_000_000);
    assert!(ts_40m.wrapping_sub(1_000) > i32::MAX as u32);
    assert_eq!(s.peek(ts_40m, t_40m, 120, true).missed, 8);
    assert!(s.can_hevc_reset(ts_40m, t_40m));

    // 短墙钟内的真实时钟回退抖动仍被拒绝
    assert_eq!(
        s.peek(999, t0 + Duration::from_millis(10), 120, true)
            .missed,
        0
    );
}

#[test]
fn hevc_reset_cooldown_prevents_back_to_back_reset_on_busy_retry() {
    let t0 = Instant::now();
    let mut s = SparseIdr::new(14_000_000, 224);
    assert!(s.can_hevc_reset(1_000_000, t0));
    s.record_hevc_reset(1_000_000, t0);

    // 驱动 Busy 在 5ms 后重试：不得触发第二次 Reset
    assert!(!s.can_hevc_reset(1_005_000, t0));
    assert!(!s.can_hevc_reset(1_949_999, t0));
    // 满 950ms 冷却后放行（兼容 1.0s 静屏恢复节拍）
    assert!(s.can_hevc_reset(1_950_000, t0));
}

#[test]
fn slow_reset_guard_and_budget_gate() {
    assert!(!has_budget_for_reset(19_999));
    assert!(has_budget_for_reset(20_000));

    let mut g = SlowResetGuard::default();
    // 偶发一次 20ms 不应熔断，随后恢复正常清零计数
    assert!(!g.observe(Duration::from_millis(20)));
    assert!(!g.observe(Duration::from_millis(2)));
    assert!(!g.observe(Duration::from_millis(20)));
    // 连续两次 > 15ms 熔断
    assert!(g.observe(Duration::from_millis(16)));

    // 单次 > 40ms 严重卡顿立即熔断
    let mut g2 = SlowResetGuard::default();
    assert!(g2.observe(Duration::from_millis(41)));
}

#[test]
fn sustained_6fps_sparse_updates_accumulate_idle_credit_while_motion_resets_it() {
    let t0 = Instant::now();
    let mut s = SparseIdr::new(30_000_000, 160);
    let p0 = s.peek(0, t0, 165, true);
    s.commit(0, t0, p0);

    // 单帧 166ms（< 250ms）不直接触发，但开始累积真实空闲时间；
    // 连续 2 帧后总空闲 >= 250ms，第 3 帧恢复 IDR 立即获得满额补偿且消费后归零。
    let p1 = s.peek(166_666, t0, 165, false);
    assert_eq!(p1.missed, 0);
    s.commit(166_666, t0, p1);

    let p2 = s.peek(333_332, t0, 165, true);
    assert_eq!(p2.missed, 8, "连续 6fps 稀疏更新累积满 250ms 必须给补偿");
    assert!(
        !p2.allow_hevc_reset,
        "多帧 6fps 累积信用仅用于 AVC BRC 补账，不得触发 HEVC 同步 Reset"
    );
    s.commit(333_332, t0, p2);

    // 紧接着 166ms 再请求 IDR：单帧不足 250ms 且旧累积已消费，暂不补偿。
    let p3 = s.peek(499_998, t0, 165, true);
    assert_eq!(p3.missed, 0);
    s.commit(499_998, t0, p3);

    // 插入一帧 16ms 动态运动帧（< 50ms）：立即清零此前累积的稀疏空闲，绝不侵入动态热路径。
    let pm = s.peek(516_000, t0, 165, false);
    assert_eq!(pm.missed, 0);
    s.commit(516_000, t0, pm);
    let p_after_motion = s.peek(682_666, t0, 165, true);
    assert_eq!(
        p_after_motion.missed, 0,
        "动态运动后单帧 166ms 不得继承旧累积信用"
    );

    // 降码率至弱网 4 Mbps：清除累积并禁用补偿。
    let ps = s.peek(849_332, t0, 165, false);
    s.commit(849_332, t0, ps);
    s.update_bitrate(4_000_000, 160);
    assert_eq!(s.peek(1_015_998, t0, 165, true).missed, 0);
}
