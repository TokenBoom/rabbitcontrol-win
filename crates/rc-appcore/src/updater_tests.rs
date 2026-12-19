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

#[test]
fn update_target_platform_parses_desktop_os_and_rejects_others() {
    assert_eq!(
        UpdateTargetPlatform::from_os("Windows"),
        Some(UpdateTargetPlatform::Windows)
    );
    assert_eq!(
        UpdateTargetPlatform::from_os("win32"),
        Some(UpdateTargetPlatform::Windows)
    );
    assert_eq!(
        UpdateTargetPlatform::from_os("macOS"),
        Some(UpdateTargetPlatform::Macos)
    );
    assert_eq!(
        UpdateTargetPlatform::from_os("darwin"),
        Some(UpdateTargetPlatform::Macos)
    );
    assert_eq!(UpdateTargetPlatform::from_os("ios"), None);
    assert_eq!(UpdateTargetPlatform::from_os("android"), None);
    assert_eq!(UpdateTargetPlatform::from_os("linux"), None);
}

#[test]
fn select_asset_for_platform_matches_exe_and_dmg_strictly() {
    let sha = "a".repeat(64);
    let win_rel = rc_client_core::updater::ReleaseInfo {
        tag: "v0.2.42".to_string(),
        version: "0.2.42".to_string(),
        title: "v0.2.42".to_string(),
        html_url: "https://github.com/TokenBoom/rabbitcontrol-win/releases/tag/v0.2.42".to_string(),
        notes: String::new(),
        published_at: String::new(),
        assets: vec![
            rc_client_core::updater::ReleaseAsset {
                name: "rabbitcontrol-win-v0.2.42-portable.zip".to_string(),
                download_url: "https://github.com/TokenBoom/rabbitcontrol-win/releases/download/v0.2.42/rabbitcontrol-win-v0.2.42-portable.zip".to_string(),
                size: 1000,
                sha256: Some(sha.clone()),
            },
            rc_client_core::updater::ReleaseAsset {
                name: "rabbitcontrol-win-v0.2.42-setup.exe".to_string(),
                download_url: "https://github.com/TokenBoom/rabbitcontrol-win/releases/download/v0.2.42/rabbitcontrol-win-v0.2.42-setup.exe".to_string(),
                size: 2000,
                sha256: Some(sha.clone()),
            },
        ],
    };
    let picked_win =
        select_asset_for_platform(&win_rel, UpdateTargetPlatform::Windows, "x86_64").unwrap();
    assert_eq!(picked_win.name, "rabbitcontrol-win-v0.2.42-setup.exe");
    // arm64 无对应 exe 时不得误退回 x86_64 或 zip
    assert!(select_asset_for_platform(&win_rel, UpdateTargetPlatform::Windows, "arm64").is_none());

    let mac_rel = rc_client_core::updater::ReleaseInfo {
        tag: "v0.2.85".to_string(),
        version: "0.2.85".to_string(),
        title: "v0.2.85".to_string(),
        html_url: "https://github.com/TokenBoom/rabbitcontrol-macos/releases/tag/v0.2.85"
            .to_string(),
        notes: String::new(),
        published_at: String::new(),
        assets: vec![rc_client_core::updater::ReleaseAsset {
            name: "RabbitControl-0.2.85-arm64.dmg".to_string(),
            download_url: "https://github.com/TokenBoom/rabbitcontrol-macos/releases/download/v0.2.85/RabbitControl-0.2.85-arm64.dmg".to_string(),
            size: 3000,
            sha256: Some(sha),
        }],
    };
    let picked_mac =
        select_asset_for_platform(&mac_rel, UpdateTargetPlatform::Macos, "aarch64").unwrap();
    assert_eq!(picked_mac.name, "RabbitControl-0.2.85-arm64.dmg");

    // 仅含便携 zip 的 Windows Release：本机 pick_installer 仍可选中 zip，但远程推送严格拒绝 zip
    let zip_only_win = rc_client_core::updater::ReleaseInfo {
        tag: "v0.2.42".to_string(),
        version: "0.2.42".to_string(),
        title: "v0.2.42".to_string(),
        html_url: "https://github.com/TokenBoom/rabbitcontrol-win/releases/tag/v0.2.42".to_string(),
        notes: String::new(),
        published_at: String::new(),
        assets: vec![rc_client_core::updater::ReleaseAsset {
            name: "rabbitcontrol-win-v0.2.42-portable.zip".to_string(),
            download_url: "https://github.com/TokenBoom/rabbitcontrol-win/releases/download/v0.2.42/rabbitcontrol-win-v0.2.42-portable.zip".to_string(),
            size: 1000,
            sha256: None,
        }],
    };
    assert_eq!(
        pick_installer(&zip_only_win.assets).map(|a| a.name.as_str()),
        Some("rabbitcontrol-win-v0.2.42-portable.zip")
    );
    assert!(
        select_asset_for_platform(&zip_only_win, UpdateTargetPlatform::Windows, "x86_64").is_none()
    );
}
