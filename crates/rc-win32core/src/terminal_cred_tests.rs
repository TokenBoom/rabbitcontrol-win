use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

fn unique_test_dir(tag: &str) -> PathBuf {
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!("rc-term-cred-{tag}-{}-{ns}", std::process::id()))
}

#[test]
fn device_key_normalization_and_path_isolation() {
    assert!(normalize_device_key("").is_none());
    assert!(normalize_device_key("   ").is_none());
    assert!(normalize_device_key(&"a".repeat(129)).is_none());
    assert_eq!(
        normalize_device_key("  123456789  ").as_deref(),
        Some("123456789")
    );

    let base = PathBuf::from("C:\\rc-test");
    let p1 = credential_file_path(&base, "../evil\\path").unwrap();
    let p2 = credential_file_path(&base, "123456789").unwrap();
    assert_ne!(p1, p2);
    assert_eq!(p1.parent().unwrap(), base.join("terminal-creds"));
    assert!(p1
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("cred_"));
}

#[test]
fn dpapi_roundtrip_save_load_delete_and_overwrite() {
    let dir = unique_test_dir("roundtrip");
    let key = "123456789";

    assert!(!has_terminal_password_in(&dir, key));
    assert_eq!(load_terminal_password_in(&dir, key).unwrap(), None);

    save_terminal_password_in(&dir, key, "P@ssw0rd!中文").unwrap();
    assert!(has_terminal_password_in(&dir, key));

    // 确认落盘文件绝不含明文
    let path = credential_file_path(&dir, key).unwrap();
    let raw = fs::read(&path).unwrap();
    assert!(!raw.windows(8).any(|w| w == b"P@ssw0rd"));

    let loaded = load_terminal_password_in(&dir, key)
        .unwrap()
        .expect("应读回已保存密码");
    assert_eq!(loaded.as_str(), "P@ssw0rd!中文");

    // 覆盖保存新密码
    save_terminal_password_in(&dir, key, "second-secret").unwrap();
    let loaded2 = load_terminal_password_in(&dir, key).unwrap().unwrap();
    assert_eq!(loaded2.as_str(), "second-secret");

    // 删除后幂等返回 None
    delete_terminal_password_in(&dir, key).unwrap();
    delete_terminal_password_in(&dir, key).unwrap();
    assert!(!has_terminal_password_in(&dir, key));
    assert_eq!(load_terminal_password_in(&dir, key).unwrap(), None);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rejects_empty_oversized_corrupted_and_invalid_utf8_credentials() {
    let dir = unique_test_dir("reject");
    let key = "987654321";

    assert!(save_terminal_password_in(&dir, key, "").is_err());
    assert!(
        save_terminal_password_in(&dir, key, &"x".repeat(MAX_TERMINAL_PASSWORD_BYTES + 1)).is_err()
    );

    let path = credential_file_path(&dir, key).unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();

    // 非法密文
    fs::write(&path, b"not-a-valid-dpapi-blob").unwrap();
    assert!(load_terminal_password_in(&dir, key).is_err());

    // 空文件
    fs::write(&path, b"").unwrap();
    assert!(!has_terminal_password_in(&dir, key));
    assert!(load_terminal_password_in(&dir, key).is_err());

    // 超出 MAX_CIPHERTEXT_BYTES 的文件必须被拒绝
    fs::write(&path, vec![0xAAu8; (MAX_CIPHERTEXT_BYTES + 1) as usize]).unwrap();
    assert!(!has_terminal_password_in(&dir, key));
    assert!(load_terminal_password_in(&dir, key).is_err());

    // 合法 DPAPI 密文但解密内容非 UTF-8 → 拒绝且清零
    let bad_utf8_blob = dpapi_protect(&[0xFF, 0xFE, 0x80]).unwrap();
    fs::write(&path, &bad_utf8_blob).unwrap();
    assert!(load_terminal_password_in(&dir, key).is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn fallback_keys_and_delete_all_clean_all_credentials() {
    let dir = unique_test_dir("fallback-delete-all");
    let canonical = "123456789";
    let legacy = "123 456 789";

    // 不存在的目录调用 delete_all 幂等成功
    delete_all_terminal_passwords_in(&dir).unwrap();

    // 仅存在历史键时可通过回退命中
    save_terminal_password_in(&dir, legacy, "legacy-secret").unwrap();
    assert!(has_terminal_password_with_fallback_in(
        &dir,
        canonical,
        Some(legacy)
    ));
    let loaded = load_terminal_password_with_fallback_in(&dir, canonical, Some(legacy))
        .unwrap()
        .expect("应回退读取历史键密码");
    assert_eq!(loaded.as_str(), "legacy-secret");

    // 写入规范键后优先返回规范键
    save_terminal_password_in(&dir, canonical, "canonical-secret").unwrap();
    let loaded2 = load_terminal_password_with_fallback_in(&dir, canonical, Some(legacy))
        .unwrap()
        .expect("应优先读取规范键密码");
    assert_eq!(loaded2.as_str(), "canonical-secret");

    // delete_with_fallback 同时清掉规范键与历史键
    delete_terminal_password_with_fallback_in(&dir, canonical, Some(legacy)).unwrap();
    assert!(!has_terminal_password_in(&dir, canonical));
    assert!(!has_terminal_password_in(&dir, legacy));
    assert!(!has_terminal_password_with_fallback_in(
        &dir,
        canonical,
        Some(legacy)
    ));

    // 多台设备 + 非凭据文件：delete_all 仅删除 cred_*.dpapi* 文件
    save_terminal_password_in(&dir, "111222333", "pw-a").unwrap();
    save_terminal_password_in(&dir, "444555666", "pw-b").unwrap();
    let unrelated = dir.join("terminal-creds").join("keep-me.txt");
    fs::write(&unrelated, b"keep").unwrap();

    delete_all_terminal_passwords_in(&dir).unwrap();
    assert!(!has_terminal_password_in(&dir, "111222333"));
    assert!(!has_terminal_password_in(&dir, "444555666"));
    assert!(unrelated.exists(), "无关文件不应被 delete_all 误删");

    let _ = fs::remove_dir_all(&dir);
}
