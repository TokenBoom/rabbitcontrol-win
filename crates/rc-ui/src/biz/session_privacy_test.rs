use super::*;

#[test]
fn privacy_helpers_align_with_macos_rules() {
    assert_eq!(normalize_privacy_mode("privacy"), "privacy");
    assert_eq!(normalize_privacy_mode("black"), "black");
    assert_eq!(normalize_privacy_mode("unknown"), "off");

    assert_eq!(normalize_privacy_preset("default_dark"), "preset-1");
    assert_eq!(normalize_privacy_preset("preset-4"), "preset-4");
    assert_eq!(normalize_privacy_preset("custom"), "custom");

    // 三态安全盾
    let protected = privacy_shield_indicator("privacy", false);
    assert!(protected.dot_visible);
    assert_eq!(protected.dot_color_hex, "#3FB950");
    assert!(!protected.show_warning_pill);

    let warn = privacy_shield_indicator("off", false);
    assert!(warn.dot_visible);
    assert_eq!(warn.dot_color_hex, "#F0B429");
    assert!(warn.show_warning_pill);

    let lock_only = privacy_shield_indicator("off", true);
    assert!(!lock_only.dot_visible);
    assert!(!lock_only.show_warning_pill);

    // 自动应用门控：仅未应用 + 已协商 + 非只读 + 非纯工具 + 偏好非 off 放行
    assert!(should_auto_apply_saved_privacy(
        false, true, false, false, "privacy"
    ));
    assert!(!should_auto_apply_saved_privacy(
        true, true, false, false, "privacy"
    ));
    assert!(!should_auto_apply_saved_privacy(
        false, true, true, false, "privacy"
    ));
    assert!(!should_auto_apply_saved_privacy(
        false, true, false, true, "privacy"
    ));
    assert!(!should_auto_apply_saved_privacy(
        false, true, false, false, "off"
    ));

    // 自动应用被控端静音运行门控
    assert!(should_auto_apply_saved_host_mute(
        false, true, false, false, true
    ));
    assert!(!should_auto_apply_saved_host_mute(
        true, true, false, false, true
    ));
    assert!(!should_auto_apply_saved_host_mute(
        false, false, false, false, true
    ));
    assert!(!should_auto_apply_saved_host_mute(
        false, true, true, false, true
    ));
    assert!(!should_auto_apply_saved_host_mute(
        false, true, false, true, true
    ));
    assert!(!should_auto_apply_saved_host_mute(
        false, true, false, false, false
    ));

    // 解锁后防窥配置构造
    assert!(build_privacy_after_unlock_config(false, "privacy", "preset-2", None).is_none());
    let black_cfg = build_privacy_after_unlock_config(true, "black", "custom", Some(&[1, 2, 3]))
        .expect("黑屏配置");
    assert_eq!(black_cfg.mode, "black");
    assert!(black_cfg.custom_image_base64.is_none());

    let custom_missing = build_privacy_after_unlock_config(true, "privacy", "custom", None)
        .expect("无图自定义应回退 preset-1");
    assert_eq!(custom_missing.mode, "privacy");
    assert_eq!(custom_missing.preset, "preset-1");
    assert!(custom_missing.custom_image_base64.is_none());

    let custom_ok =
        build_privacy_after_unlock_config(true, "off", "custom", Some(&[0xFF, 0xD8, 0xFF]))
            .expect("勾选启用且原偏好 off 时默认启用 privacy");
    assert_eq!(custom_ok.mode, "privacy");
    assert_eq!(custom_ok.preset, "custom");
    assert!(custom_ok.custom_image_base64.is_some());
}
