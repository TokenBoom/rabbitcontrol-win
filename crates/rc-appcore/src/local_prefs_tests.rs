use super::*;

#[test]
fn missing_or_broken_file_means_defaults() {
    let dir = std::env::temp_dir().join(format!("rc-ui-prefs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    assert_eq!(
        LocalPrefs::load_from(&dir.join("none.json")),
        LocalPrefs::default()
    );
    assert!(
        LocalPrefs::default().auto_check_update,
        "默认要自动检查更新"
    );
    let defaults = LocalPrefs::default();
    assert!(
        defaults.log_enabled && defaults.log_level == LogLevel::Info,
        "日志默认开着、级别是信息"
    );
    assert_eq!(defaults.log_retention_days, 7, "默认保留 7 天");
    assert!(defaults.encode_gpu.is_none());
    assert!(defaults.decode_gpu.is_none());
    std::fs::write(dir.join("bad.json"), b"{ broken").unwrap();
    assert_eq!(
        LocalPrefs::load_from(&dir.join("bad.json")),
        LocalPrefs::default()
    );
    // 认识的字段照常读出来，多出来的未知字段不碍事；旧版本留下的文件没有日志/显卡相关的键，也按默认
    std::fs::write(
        dir.join("extra.json"),
        br#"{"autoCheckUpdate":false,"future":1,"logLevel":"debug","logRetentionDays":30,"audioMuted":true}"#,
    )
    .unwrap();
    let prefs = LocalPrefs::load_from(&dir.join("extra.json"));
    assert!(!prefs.auto_check_update);
    assert!(prefs.log_enabled);
    assert_eq!(prefs.log_level, LogLevel::Debug);
    assert_eq!(prefs.log_retention_days, 30);
    assert!(prefs.audio_muted, "静音偏好要读得出来");
    assert!(!defaults.audio_muted, "默认不静音");
    assert!(prefs.encode_gpu.is_none());
    assert!(prefs.decode_gpu.is_none());
    // 日志级别写了不认识的值：按默认，别的字段不受影响
    std::fs::write(
        dir.join("odd.json"),
        br#"{"autoCheckUpdate":false,"logLevel":"verbose"}"#,
    )
    .unwrap();
    let prefs = LocalPrefs::load_from(&dir.join("odd.json"));
    assert!(!prefs.auto_check_update);
    assert_eq!(prefs.log_level, LogLevel::Info);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn prefs_round_trip_through_disk_with_gpu_selectors() {
    let dir = std::env::temp_dir().join(format!("rc-ui-prefs-save-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("ui-prefs.json");
    let prefs = LocalPrefs {
        auto_check_update: false,
        log_enabled: false,
        log_level: LogLevel::Warn,
        log_retention_days: 0,
        audio_muted: true,
        more_tools_order: Vec::new(),
        encode_gpu: Some(GpuSelector {
            vendor_id: 0x10DE,
            device_id: 0x28E0,
            sub_sys_id: 0x1234_5678,
            revision: 0xA1,
            description: "NVIDIA GeForce RTX 4060 Laptop GPU".to_string(),
            ordinal: 0,
        }),
        decode_gpu: Some(GpuSelector {
            vendor_id: 0x8086,
            device_id: 0xA7A0,
            sub_sys_id: 0,
            revision: 4,
            description: "Intel(R) Iris(R) Xe Graphics".to_string(),
            ordinal: 1,
        }),
    };
    prefs.save_to(&path).unwrap();
    assert_eq!(LocalPrefs::load_from(&path), prefs);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dropdown_indexes_follow_the_saved_values() {
    assert_eq!(level_index(LogLevel::Error), 0);
    assert_eq!(level_index(LogLevel::Debug), 3);
    assert_eq!(retention_index(7), 1);
    assert_eq!(retention_index(0), 5, "永久保留排在最后");
    assert_eq!(
        retention_index(1234),
        retention_index(DEFAULT_RETENTION_DAYS)
    );
    assert_eq!(retention_label(0), "永久保留");
    assert_eq!(retention_label(14), "14 天");
    assert_eq!(LogLevel::Debug.label(), "调试");
}
