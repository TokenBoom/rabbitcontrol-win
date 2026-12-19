#![deny(unsafe_code)]

use std::path::Path;

use rc_win32core::wintrust::{
    classify_wintrust_status, evaluate_installer_authenticode_policy, validate_local_disk_path,
    AuthenticodeStatus,
};

#[test]
fn classify_wintrust_status_distinguishes_true_unsigned_from_errors() {
    const TRUST_E_NOSIGNATURE: u32 = 0x800B_0100;
    const CRYPT_E_BAD_MSG: u32 = 0x8009_200D;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const TRUST_E_BAD_DIGEST: u32 = 0x8009_6010;

    // 1. ERROR_SUCCESS -> Valid
    assert_eq!(classify_wintrust_status(0, 0), AuthenticodeStatus::Valid);

    // 2. TRUST_E_NOSIGNATURE 且 GetLastError() 精确等于 TRUST_E_NOSIGNATURE -> Unsigned
    assert_eq!(
        classify_wintrust_status(TRUST_E_NOSIGNATURE as i32, TRUST_E_NOSIGNATURE),
        AuthenticodeStatus::Unsigned
    );

    // 3. TRUST_E_NOSIGNATURE 但 GetLastError() 为损坏签名 / 访问拒绝 / 0 -> 必须 fail-closed 归类 Invalid
    assert!(matches!(
        classify_wintrust_status(TRUST_E_NOSIGNATURE as i32, CRYPT_E_BAD_MSG),
        AuthenticodeStatus::Invalid {
            status_code: CRYPT_E_BAD_MSG,
            ..
        }
    ));
    assert!(matches!(
        classify_wintrust_status(TRUST_E_NOSIGNATURE as i32, ERROR_ACCESS_DENIED),
        AuthenticodeStatus::Invalid {
            status_code: ERROR_ACCESS_DENIED,
            ..
        }
    ));
    assert!(matches!(
        classify_wintrust_status(TRUST_E_NOSIGNATURE as i32, 0),
        AuthenticodeStatus::Invalid {
            status_code: TRUST_E_NOSIGNATURE,
            ..
        }
    ));

    // 4. 其他 WinVerifyTrust 失败码 -> Invalid
    assert!(matches!(
        classify_wintrust_status(TRUST_E_BAD_DIGEST as i32, TRUST_E_BAD_DIGEST),
        AuthenticodeStatus::Invalid {
            status_code: TRUST_E_BAD_DIGEST,
            ..
        }
    ));
}

#[test]
fn installer_authenticode_policy_matrix_is_fail_closed() {
    let valid = AuthenticodeStatus::Valid;
    let unsigned = AuthenticodeStatus::Unsigned;
    let invalid = AuthenticodeStatus::Invalid {
        status_code: 0x8009_6010,
        message: "bad digest".to_string(),
    };

    // 1. 安装包签名有效：任何参考状态下均放行。
    assert!(evaluate_installer_authenticode_policy(&valid, Ok(&valid)).is_ok());
    assert!(evaluate_installer_authenticode_policy(&valid, Ok(&unsigned)).is_ok());
    assert!(evaluate_installer_authenticode_policy(&valid, Err("unavailable")).is_ok());

    // 2. 安装包签名损坏/篡改/不可信：一律 fail-closed 拒绝。
    assert!(evaluate_installer_authenticode_policy(&invalid, Ok(&unsigned)).is_err());
    assert!(evaluate_installer_authenticode_policy(&invalid, Ok(&valid)).is_err());
    assert!(evaluate_installer_authenticode_policy(&invalid, Err("unavailable")).is_err());

    // 3. 安装包无签名：仅当当前运行进程自身同样未签名时才交由 SHA-256 + PE 版本防降级复核。
    assert!(evaluate_installer_authenticode_policy(&unsigned, Ok(&unsigned)).is_ok());
    assert!(evaluate_installer_authenticode_policy(&unsigned, Ok(&valid)).is_err());
    assert!(evaluate_installer_authenticode_policy(&unsigned, Ok(&invalid)).is_err());
    assert!(evaluate_installer_authenticode_policy(&unsigned, Err("io error")).is_err());
}

#[test]
fn validate_local_disk_path_blocks_unc_device_and_traversal() {
    assert!(validate_local_disk_path(Path::new(r"C:\ProgramData\RabbitControl\setup.exe")).is_ok());
    assert!(
        validate_local_disk_path(Path::new(r"\\?\C:\ProgramData\RabbitControl\setup.exe")).is_ok()
    );
    assert!(validate_local_disk_path(Path::new(r"\\attacker\share\setup.exe")).is_err());
    assert!(validate_local_disk_path(Path::new(r"\\?\UNC\attacker\share\setup.exe")).is_err());
    assert!(validate_local_disk_path(Path::new(r"\\.\PhysicalDrive0")).is_err());
    assert!(validate_local_disk_path(Path::new(r"C:\Temp\..\Windows\setup.exe")).is_err());
    assert!(validate_local_disk_path(Path::new(r"relative\setup.exe")).is_err());
}
