use super::*;

#[test]
fn normalize_pe_semver_handles_3_part_4_part_and_prerelease() {
    assert_eq!(normalize_pe_semver("0.2.20").as_deref(), Some("0.2.20"));
    assert_eq!(normalize_pe_semver("0.2.20.0").as_deref(), Some("0.2.20"));
    assert_eq!(normalize_pe_semver("v0.2.20.0").as_deref(), Some("0.2.20"));
    assert_eq!(
        normalize_pe_semver("0.2.20-rc.1").as_deref(),
        Some("0.2.20-rc.1")
    );
    assert_eq!(
        normalize_pe_semver("v0.2.20.0-beta.2+sha").as_deref(),
        Some("0.2.20-beta.2")
    );
    assert_eq!(normalize_pe_semver("0.2.20.1"), None);
    assert_eq!(normalize_pe_semver("invalid"), None);
    assert_eq!(normalize_pe_semver(""), None);
}

#[test]
fn check_pe_version_upgrade_enforces_strict_monotonicity_and_target_match() {
    assert_eq!(
        check_pe_version_upgrade("0.2.20.0", "0.2.19", Some("0.2.20")),
        Ok("0.2.20".to_string())
    );
    assert!(
        check_pe_version_upgrade("0.2.19.0", "0.2.19", Some("0.2.19")).is_err(),
        "同版本必须拒绝"
    );
    assert!(
        check_pe_version_upgrade("0.2.18.0", "0.2.19", None).is_err(),
        "旧版本降级必须拒绝"
    );
    assert!(
        check_pe_version_upgrade("0.2.21.0", "0.2.19", Some("0.2.20")).is_err(),
        "PE 版本与目标版本不一致必须拒绝"
    );
    assert!(check_pe_version_upgrade("not-a-ver", "0.2.19", None).is_err());
}

#[test]
fn install_verified_remote_exe_rejects_non_exe_extensions() {
    let dir = std::env::temp_dir();
    let zip = dir.join("rabbitcontrol-win-v99.0.0.zip");
    let err = install_verified_remote_exe(&zip, &"a".repeat(64), false).unwrap_err();
    assert!(err.contains(".exe"), "{err}");
}
