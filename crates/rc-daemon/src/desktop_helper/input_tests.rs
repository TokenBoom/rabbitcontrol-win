use super::*;

#[test]
fn screen_bounds_maps_primary_and_negative_origin_multi_monitor_coords() {
    // 单屏 2560x1440
    let single = ScreenBounds {
        origin_x: 0,
        origin_y: 0,
        width: 2560,
        height: 1440,
    };
    assert_eq!(single.to_virtual_coords(0, 0, 0, 0, 2560, 1440), (0, 0));
    assert_eq!(
        single.to_virtual_coords(65535, 65535, 0, 0, 2560, 1440),
        (65535, 65535)
    );

    // 副屏位于主屏左侧 (-1920, 0, 1920x1080)，总虚拟屏 (-1920, 0, 3840x1080)
    let left_monitor = ScreenBounds {
        origin_x: -1920,
        origin_y: 0,
        width: 1920,
        height: 1080,
    };
    assert_eq!(
        left_monitor.to_virtual_coords(0, 0, -1920, 0, 3840, 1080),
        (0, 0)
    );
    assert_eq!(
        left_monitor.to_virtual_coords(65535, 65535, -1920, 0, 3840, 1080),
        (32768, 65535)
    );
}
