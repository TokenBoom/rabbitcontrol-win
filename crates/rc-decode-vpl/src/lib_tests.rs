//! 顶层可用性测试。

use rc_encode::Codec;

use crate::*;

#[cfg(not(target_os = "windows"))]
#[test]
fn unavailable_off_windows_without_panic() {
    assert!(!is_available());
    for c in [Codec::H264, Codec::Hevc, Codec::Av1] {
        assert!(matches!(
            probe_vpl(c, 0x1234),
            Err(VplDecError::Unsupported(_))
        ));
    }
}

#[cfg(target_os = "windows")]
#[test]
fn is_available_does_not_panic_on_windows() {
    let _ = is_available();
}

#[test]
fn vpl_decoder_config_is_copy_and_preserves_fields() {
    use rc_types::Resolution;
    let cfg = VplDecoderConfig {
        codec: Codec::Hevc,
        frame_size: Resolution::new(2560, 1440),
        max_resolution: Resolution::new(4096, 4096),
    };
    let copy = cfg;
    assert_eq!(copy.codec, Codec::Hevc);
    assert_eq!(copy.frame_size, Resolution::new(2560, 1440));
    assert_eq!(copy.max_resolution, Resolution::new(4096, 4096));
}

#[cfg(target_os = "windows")]
#[test]
fn zero_luid_is_unsupported() {
    // 先于任何运行时加载检查：LUID 为 0 即拒绝（无运行时则为 Load 错误亦可）。
    assert!(matches!(
        open_d3d11_session(0),
        Err(VplDecError::Unsupported(_)) | Err(VplDecError::Load(_))
    ));
    assert!(matches!(
        open_d3d11_session_for_codec(0, Codec::Hevc),
        Err(VplDecError::Unsupported(_)) | Err(VplDecError::Load(_))
    ));
}

/// 需要真实 Intel GPU + 驱动内置 oneVPL 运行时；手动运行并通过环境变量提供 LUID：
/// `RC_VPL_TEST_LUID=0x... cargo test -p rc-decode-vpl -- --ignored`。
#[cfg(target_os = "windows")]
#[test]
#[ignore = "需要真实 Intel GPU"]
fn probe_real_intel_gpu() {
    let luid = std::env::var("RC_VPL_TEST_LUID")
        .ok()
        .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok())
        .expect("设置 RC_VPL_TEST_LUID（十六进制）");
    for c in [Codec::H264, Codec::Hevc, Codec::Av1] {
        let caps = probe_vpl(c, luid).expect("probe");
        eprintln!("{c:?}: {caps:?}");
    }
}
