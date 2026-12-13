//! 顶层可用性与非 Windows 占位行为测试。

use crate::*;

#[cfg(not(target_os = "windows"))]
#[test]
fn unavailable_off_windows_without_panic() {
    use rc_encode::Codec;

    assert!(!is_available());
    for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
        assert!(matches!(
            probe_amf_decode(codec),
            Err(AmfDecError::Unsupported(_))
        ));
    }
}

#[cfg(target_os = "windows")]
#[test]
fn is_available_does_not_panic_on_windows() {
    let _ = is_available();
}
