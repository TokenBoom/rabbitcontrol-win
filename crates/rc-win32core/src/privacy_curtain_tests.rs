use super::*;

#[test]
fn preset_ids_align_with_macos_and_fallback_safely() {
    let black = preset_spec("black", "preset-1");
    assert_eq!(black.start_rgb, (0, 0, 0));
    assert_eq!(black.end_rgb, (0, 0, 0));
    assert!(black.title.is_empty());

    for (id, expect_prefix) in [
        ("preset-1", "守护深蓝"),
        ("preset-2", "深邃星空"),
        ("preset-3", "静谧森绿"),
        ("preset-4", "极光紫夜"),
        ("preset-5", "极简石墨"),
        ("preset-6", "纯黑防窥"),
    ] {
        let spec = preset_spec("privacy", id);
        assert_eq!(spec.id, id);
        assert!(
            spec.title.starts_with(expect_prefix),
            "{id} -> {}",
            spec.title
        );
    }

    // 旧版废弃名或非法值统一回退 preset-1，避免静默失效。
    let fallback = preset_spec("privacy", "default_dark");
    assert_eq!(fallback.id, "preset-1");
    assert_eq!(normalize_privacy_preset("custom"), "custom");
    assert_eq!(normalize_privacy_preset("guard"), "preset-1");
}

#[test]
fn os_version_gate_requires_win10_2004_or_newer() {
    assert!(!os_supports_exclude_from_capture(None));
    assert!(!os_supports_exclude_from_capture(Some((10, 18363))));
    assert!(!os_supports_exclude_from_capture(Some((10, 19040))));
    assert!(os_supports_exclude_from_capture(Some((10, 19041))));
    assert!(os_supports_exclude_from_capture(Some((10, 26300))));
    assert!(os_supports_exclude_from_capture(Some((11, 22000))));
}

#[test]
fn contain_rect_preserves_aspect_ratio_and_centers() {
    // 16:9 图片放入 16:9 屏幕：完全铺满
    assert_eq!(
        compute_contain_rect(1920, 1080, 1280, 720),
        Some((0, 0, 1920, 1080))
    );
    // 正方形图片放入 1920x1080：高占满 1080，水平居中留边 420
    assert_eq!(
        compute_contain_rect(1920, 1080, 500, 500),
        Some((420, 0, 1080, 1080))
    );
    // 超宽图放入竖屏 1080x1920：宽占满 1080，垂直居中
    assert_eq!(
        compute_contain_rect(1080, 1920, 1600, 800),
        Some((0, 690, 1080, 540))
    );
    assert_eq!(compute_contain_rect(0, 1080, 100, 100), None);
    assert_eq!(compute_contain_rect(1920, 1080, 0, 100), None);
}

#[test]
fn gradient_tile_endpoints_match_spec() {
    let tile = build_gradient_tile_bgra(8, (0x12, 0x24, 0x47), (0x1D, 0x3C, 0x78));
    assert_eq!(tile.len(), 8 * 8 * 4);
    // 左上角 (0, 0) = BGRA(0x47, 0x24, 0x12, 0xFF)
    assert_eq!(&tile[0..4], &[0x47, 0x24, 0x12, 0xFF]);
    // 右下角 (7, 7) = BGRA(0x78, 0x3C, 0x1D, 0xFF)
    let last = (8 * 8 - 1) * 4;
    assert_eq!(&tile[last..last + 4], &[0x78, 0x3C, 0x1D, 0xFF]);
}
