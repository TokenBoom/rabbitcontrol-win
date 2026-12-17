use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::{
    build_unicode_env_block_from, is_safe_absolute_path, resolve_initial_cwd_from, ShellSpec,
};

fn parse_env_block(block: &[u16]) -> Vec<String> {
    assert!(block.len() >= 2, "environment block must be >= 2 u16s");
    assert_eq!(
        &block[block.len() - 2..],
        &[0u16, 0u16],
        "environment block must end with double NUL"
    );
    let mut out = Vec::new();
    let mut start = 0usize;
    for (idx, &ch) in block.iter().enumerate() {
        if ch == 0 {
            if idx == start {
                break;
            }
            out.push(String::from_utf16_lossy(&block[start..idx]));
            start = idx + 1;
        }
    }
    out
}

#[test]
fn env_block_deduplicates_case_insensitively_sorts_and_sanitizes() {
    let vars = vec![
        (OsString::from("zeta"), OsString::from("1")),
        (OsString::from("term"), OsString::from("dumb")),
        (OsString::from("ColorTerm"), OsString::from("none")),
        (OsString::from("=C:"), OsString::from(r"C:\Temp")),
        (OsString::from(""), OsString::from("empty-key")),
        (OsString::from("BAD\0KEY"), OsString::from("x")),
        (OsString::from("BADVAL"), OsString::from("a\0b")),
        (OsString::from("ALPHA"), OsString::from("ok")),
    ];
    let block = build_unicode_env_block_from(vars);
    let items = parse_env_block(&block);
    assert_eq!(
        items,
        vec![
            "ALPHA=ok",
            "COLORTERM=truecolor",
            "TERM=xterm-256color",
            "zeta=1",
        ]
    );
}

#[test]
fn cwd_prefers_userprofile_over_posix_home_and_system32() {
    let resolved = resolve_initial_cwd_from(
        Some(OsString::from(r"C:\Users\Alice")),
        Some(OsString::from("C:")),
        Some(OsString::from(r"\Users\Alice")),
        Some(OsString::from("/c/Users/Alice")),
        Some(PathBuf::from(r"C:\Windows\System32")),
        Some(OsString::from("C:")),
        |p| p == Path::new(r"C:\Users\Alice") || p == Path::new(r"C:\Windows\System32"),
    );
    assert_eq!(resolved, PathBuf::from(r"C:\Users\Alice"));

    // USERPROFILE 缺失时优先 HOMEDRIVE+HOMEPATH，而非 System32。
    let fallback = resolve_initial_cwd_from(
        None,
        Some(OsString::from("D:")),
        Some(OsString::from(r"\Users\Bob")),
        Some(OsString::from("/d/Users/Bob")),
        Some(PathBuf::from(r"C:\Windows\System32")),
        Some(OsString::from("C:")),
        |p| p == Path::new(r"D:\Users\Bob") || p == Path::new(r"C:\Windows\System32"),
    );
    assert_eq!(fallback, PathBuf::from(r"D:\Users\Bob"));

    // 全部目录均不可用时回退至 SystemDrive 根目录。
    let root = resolve_initial_cwd_from(
        None,
        None,
        None,
        None,
        None,
        Some(OsString::from("E:")),
        |_| false,
    );
    assert_eq!(root, PathBuf::from(r"E:\"));
}

#[test]
fn command_line_quotes_paths_with_spaces_and_rejects_parent_traversal() {
    let spec = ShellSpec {
        exe_path: PathBuf::from(r"C:\Program Files\PowerShell\7\pwsh.exe"),
        title: "pwsh.exe".to_string(),
        args: "-NoLogo",
    };
    let wide = spec.build_command_line_wide();
    assert_eq!(wide.last(), Some(&0u16));
    let decoded = String::from_utf16_lossy(&wide[..wide.len() - 1]);
    assert_eq!(
        decoded,
        r#""C:\Program Files\PowerShell\7\pwsh.exe" -NoLogo"#
    );

    assert!(is_safe_absolute_path(&PathBuf::from(
        r"C:\Windows\System32\cmd.exe"
    )));
    assert!(!is_safe_absolute_path(&PathBuf::from(
        r"C:\Windows\..\Temp\cmd.exe"
    )));
    assert!(!is_safe_absolute_path(&PathBuf::from("powershell.exe")));
}
