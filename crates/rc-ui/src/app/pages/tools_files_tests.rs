use super::*;

#[test]
fn parent_remote_path_handles_posix_windows_unc_and_verbatim() {
    assert_eq!(parent_remote_path(""), None);
    assert_eq!(parent_remote_path("~"), None);
    assert_eq!(parent_remote_path("/"), None);
    assert_eq!(parent_remote_path("/Users"), Some("/".to_string()));
    assert_eq!(
        parent_remote_path("/Users/yii/Desktop/"),
        Some("/Users/yii".to_string())
    );
    assert_eq!(parent_remote_path(r"C:\"), None);
    assert_eq!(parent_remote_path("C:"), None);
    assert_eq!(parent_remote_path(r"C:\Users"), Some(r"C:\".to_string()));
    assert_eq!(
        parent_remote_path(r"C:\Users\alice\Docs\"),
        Some(r"C:\Users\alice".to_string())
    );
    assert_eq!(parent_remote_path(r"\\server\share"), None);
    assert_eq!(
        parent_remote_path(r"\\server\share\sub\nested"),
        Some(r"\\server\share\sub".to_string())
    );
    // Windows `std::fs::canonicalize` verbatim prefixes
    assert_eq!(parent_remote_path(r"\\?\C:\"), None);
    assert_eq!(parent_remote_path(r"\\?\C:"), None);
    assert_eq!(
        parent_remote_path(r"\\?\C:\Users"),
        Some(r"\\?\C:\".to_string())
    );
    assert_eq!(
        parent_remote_path(r"\\?\C:\Users\alice\"),
        Some(r"\\?\C:\Users".to_string())
    );
    assert_eq!(parent_remote_path(r"\\?\UNC\server\share"), None);
    assert_eq!(
        parent_remote_path(r"\\?\UNC\server\share\sub\nested"),
        Some(r"\\?\UNC\server\share\sub".to_string())
    );
}

#[test]
fn validate_remote_entry_name_rejects_traversal_and_utf8_byte_overflow() {
    assert_eq!(validate_remote_entry_name("  docs  ").unwrap(), "docs");
    assert!(validate_remote_entry_name("").is_err());
    assert!(validate_remote_entry_name("   ").is_err());
    assert!(validate_remote_entry_name(".").is_err());
    assert!(validate_remote_entry_name("..").is_err());
    assert!(validate_remote_entry_name("a/b").is_err());
    assert!(validate_remote_entry_name(r"a\b").is_err());
    assert!(validate_remote_entry_name("bad\0name").is_err());
    let long_ascii = "a".repeat(256);
    assert!(validate_remote_entry_name(&long_ascii).is_err());
    // 100 CJK chars = 300 UTF-8 bytes > POSIX NAME_MAX (255 bytes)
    let long_cjk = "测".repeat(100);
    assert!(validate_remote_entry_name(&long_cjk).is_err());
}

#[test]
fn sort_remote_entries_puts_dirs_first_case_insensitively() {
    let mk = |name: &str, is_dir: bool| FileEntry {
        name: name.to_string(),
        path: format!("/{name}"),
        is_dir,
        size: if is_dir { 0 } else { 10 },
        modified_sec: 0,
        kind: if is_dir { "dir" } else { "file" }.to_string(),
    };
    let mut entries = vec![
        mk("zeta.txt", false),
        mk("Beta", true),
        mk("alpha.txt", false),
        mk("apple", true),
    ];
    sort_remote_entries(&mut entries);
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["apple", "Beta", "alpha.txt", "zeta.txt"]);
}

#[test]
fn effective_upload_dir_falls_back_to_tilde_only_when_empty() {
    assert_eq!(effective_upload_remote_dir(""), "~");
    assert_eq!(effective_upload_remote_dir("   "), "~");
    assert_eq!(
        effective_upload_remote_dir("/Users/yii/Desktop"),
        "/Users/yii/Desktop"
    );
}
