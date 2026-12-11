use super::*;

fn b(w: u32, h: u32) -> Bounds {
    Bounds {
        origin_x: 0.0,
        origin_y: 0.0,
        width: w,
        height: h,
    }
}

#[test]
fn tracker_uses_probe_when_available_and_falls_back_to_1920x1080() {
    let t0 = Instant::now();
    assert_eq!(
        BoundsTracker::new(Some(b(2560, 1440)), t0).current(),
        b(2560, 1440)
    );
    assert_eq!(BoundsTracker::new(None, t0).current(), Bounds::FALLBACK);
    // 零尺寸探测结果视为失败
    assert_eq!(
        BoundsTracker::new(Some(b(0, 1080)), t0).current(),
        Bounds::FALLBACK
    );
}

#[test]
fn tracker_refresh_is_rate_limited_to_one_probe_per_second() {
    let t0 = Instant::now();
    let mut t = BoundsTracker::new(Some(b(1920, 1080)), t0);
    let mut calls = 0;
    // 不足 1s：探测闭包不得被调用
    for ms in [0u64, 10, 500, 999] {
        let r = t.maybe_refresh(t0 + Duration::from_millis(ms), || {
            calls += 1;
            Some(b(2560, 1440))
        });
        assert!(r.is_none());
    }
    assert_eq!(calls, 0);
    // 到期：探测一次并报告变化
    let r = t.maybe_refresh(t0 + Duration::from_millis(1_000), || {
        calls += 1;
        Some(b(2560, 1440))
    });
    assert_eq!(r, Some(b(2560, 1440)));
    assert_eq!(calls, 1);
    // 紧接着再次到来的事件仍被节流
    let r = t.maybe_refresh(t0 + Duration::from_millis(1_100), || {
        calls += 1;
        Some(b(1280, 720))
    });
    assert!(r.is_none());
    assert_eq!(calls, 1);
}

#[test]
fn tracker_refresh_reports_change_only_when_bounds_differ() {
    let t0 = Instant::now();
    let mut t = BoundsTracker::new(Some(b(2560, 1440)), t0);
    // 相同：不报告
    assert!(t
        .maybe_refresh(t0 + Duration::from_secs(1), || Some(b(2560, 1440)))
        .is_none());
    // 探测失败 / 非法：不报告、不破坏当前值
    assert!(t
        .maybe_refresh(t0 + Duration::from_secs(2), || None)
        .is_none());
    assert!(t
        .maybe_refresh(t0 + Duration::from_secs(3), || Some(b(0, 0)))
        .is_none());
    assert_eq!(t.current(), b(2560, 1440));
    // 不同：更新
    assert_eq!(
        t.maybe_refresh(t0 + Duration::from_secs(4), || Some(b(1920, 1080))),
        Some(b(1920, 1080))
    );
    assert_eq!(t.current(), b(1920, 1080));
}

#[test]
fn explicit_bounds_disable_further_probing_even_if_display_changes() {
    let t0 = Instant::now();
    let mut t = BoundsTracker::new(Some(b(2560, 1440)), t0);
    let explicit = Bounds {
        origin_x: -1920.0,
        origin_y: 0.0,
        width: 1920,
        height: 1080,
    };
    t.set_explicit(explicit);
    let mut calls = 0;
    let r = t.maybe_refresh(t0 + Duration::from_secs(60), || {
        calls += 1;
        Some(b(3840, 2160))
    });
    assert!(r.is_none());
    assert_eq!(calls, 0, "显式边界后不得再探测");
    assert_eq!(t.current(), explicit);
}

#[test]
fn map_to_virtual_regression_2560x1440_reaches_bottom_right() {
    let vrect = (0, 0, 2560, 1440);
    // 修复后：真实边界下 (65535, 65535) 必须到达虚拟桌面最右下
    assert_eq!(
        map_to_virtual(b(2560, 1440), 65535, 65535, vrect),
        (65535, 65535)
    );
    // 历史缺陷：默认 1920×1080 只能到约 75%
    let (nx, ny) = map_to_virtual(Bounds::FALLBACK, 65535, 65535, vrect);
    assert_eq!((nx, ny), (49151, 49151));
    // 左上角两种情况都应为 0
    assert_eq!(map_to_virtual(b(2560, 1440), 0, 0, vrect), (0, 0));
    // 中心点
    let (cx, cy) = map_to_virtual(b(2560, 1440), 32768, 32768, vrect);
    assert!((cx - 32768).abs() <= 1 && (cy - 32768).abs() <= 1);
}

#[test]
fn map_to_virtual_handles_negative_virtual_origin_and_secondary_monitor() {
    // 虚拟桌面 (-1920..2560)×(0..1440)，主屏在 (0,0) 2560×1440
    let vrect = (-1920, 0, 4480, 1440);
    // 主屏左上角在虚拟桌面中的归一化位置 = 1920/4480
    let (nx, _) = map_to_virtual(b(2560, 1440), 0, 0, vrect);
    assert_eq!(nx, ((1920.0f64 * 65535.0) / 4480.0).round() as i32);
    // 主屏右下角映射到虚拟桌面最右
    let (rx, ry) = map_to_virtual(b(2560, 1440), 65535, 65535, vrect);
    assert_eq!((rx, ry), (65535, 65535));
    // 副屏（左侧 -1920,0 1920×1080）左上角映射到 0
    let left = Bounds {
        origin_x: -1920.0,
        origin_y: 0.0,
        width: 1920,
        height: 1080,
    };
    assert_eq!(map_to_virtual(left, 0, 0, vrect), (0, 0));
}

#[test]
fn map_to_physical_uses_real_bounds() {
    assert_eq!(map_to_physical(b(2560, 1440), 65535, 65535), (2560, 1440));
    assert_eq!(
        map_to_physical(Bounds::FALLBACK, 65535, 65535),
        (1920, 1080)
    );
    assert_eq!(map_to_physical(b(2560, 1440), 0, 0), (0, 0));
}

#[test]
fn query_primary_bounds_returns_sane_values_when_a_display_exists() {
    // CI runner 可能没有真实显示器：仅在有结果时校验合法性，不得 panic
    if let Some(bounds) = query_primary_bounds() {
        assert!(bounds.is_valid());
        assert!(bounds.width <= 16_384 && bounds.height <= 16_384);
    }
}
