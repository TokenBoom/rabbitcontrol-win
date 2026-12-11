use super::*;

#[test]
fn helper_session_rotated_names_parse_and_clean_up() {
    assert_eq!(
        parse_rotated("helper-s1-20261129-100506.log").map(|(k, _, s)| (k, s)),
        Some(("helper-s1", 0))
    );
    assert_eq!(
        parse_rotated("helper-s12-20261129-100506-3.log").map(|(k, _, s)| (k, s)),
        Some(("helper-s12", 3))
    );
    assert_eq!(parse_rotated("helper-s-20261129-100506.log"), None);
    assert_eq!(parse_rotated("helper-sx-20261129-100506.log"), None);

    let dir = std::env::temp_dir().join(format!("rc-app-log-helper-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let today = days_from_civil(2026, 11, 29);
    std::fs::write(dir.join("helper-s1.log"), b"live").unwrap();
    for idx in 0..12u32 {
        std::fs::write(
            dir.join(format!("helper-s1-20261128-{idx:02}0000.log")),
            b"r",
        )
        .unwrap();
    }
    assert_eq!(cleanup_in(&dir, today, 7).unwrap(), 2);
    assert!(dir.join("helper-s1.log").exists());
    assert!(!dir.join("helper-s1-20261128-000000.log").exists());
    assert!(dir.join("helper-s1-20261128-020000.log").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn active_open_in_explicit_dir_creates_isolated_log_file() {
    let dir = std::env::temp_dir().join(format!("rc-app-log-explicit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut active = Active::open("helper-s1", &dir).expect("open explicit dir log");
    active.write_line(b"hello helper\n").expect("write line");
    drop(active);
    let content = std::fs::read_to_string(dir.join("helper-s1.log")).expect("read log");
    assert!(content.contains("hello helper"));
    let _ = std::fs::remove_dir_all(&dir);
}
