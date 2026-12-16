use super::*;

#[test]
fn private_font_registry_rejects_missing_tiny_and_invalid_files() {
    let mut reg = PrivateFontRegistry::new();
    assert!(reg.is_empty());

    let missing = std::env::temp_dir().join("rc-definitely-missing-font-12345.ttf");
    assert!(reg.load_font_file(&missing).is_err());
    assert_eq!(reg.len(), 0);

    // 小于 SFNT 最小长度（12 字节）直接拒绝
    let tiny = std::env::temp_dir().join(format!("rc-tiny-font-{}.ttf", std::process::id()));
    std::fs::write(&tiny, b"12345").unwrap();
    assert!(reg.load_font_file(&tiny).is_err());
    let _ = std::fs::remove_file(&tiny);

    // 长度合法但非合法字体 → AddFontResourceExW 返回 0，不入表
    let bogus = std::env::temp_dir().join(format!("rc-bogus-font-{}.ttf", std::process::id()));
    std::fs::write(&bogus, b"not a real font payload").unwrap();
    let loaded = reg.load_font_file(&bogus).unwrap();
    assert!(!loaded);
    assert_eq!(reg.len(), 0);
    assert!(!reg.unload_font_file(&bogus));
    let _ = std::fs::remove_file(&bogus);
}

#[test]
fn normalize_windows_path_key_is_case_and_slash_insensitive() {
    let k1 = normalize_windows_path_key(Path::new("C:/Users/Test/Font.TTF"));
    let k2 = normalize_windows_path_key(Path::new("c:\\users\\test\\font.ttf"));
    assert_eq!(k1, k2);
}
