//! 状态码分类与错误类型测试。

use crate::abi_dec::*;
use crate::error::*;

#[test]
fn device_fatal_status_set() {
    for s in [MFX_ERR_DEVICE_LOST, MFX_ERR_DEVICE_FAILED, MFX_ERR_GPU_HANG] {
        assert!(is_device_fatal_status(s), "{s}");
        assert!(VplDecError::Vpl {
            call: "x",
            status: s
        }
        .is_device_fatal());
    }
    for s in [
        MFX_ERR_NONE,
        MFX_ERR_MORE_DATA,
        MFX_ERR_MORE_SURFACE,
        MFX_WRN_DEVICE_BUSY,
        MFX_ERR_UNSUPPORTED,
        MFX_ERR_REALLOC_SURFACE,
        MFX_ERR_INCOMPATIBLE_VIDEO_PARAM,
    ] {
        assert!(!is_device_fatal_status(s), "{s}");
    }
    assert!(!VplDecError::Unsupported("x".into()).is_device_fatal());
    assert!(!VplDecError::Load("x".into()).is_device_fatal());
}

#[test]
fn decode_status_classes() {
    use DecodeStatusClass::*;
    assert_eq!(classify_decode_status(MFX_ERR_NONE), Ok);
    assert_eq!(classify_decode_status(MFX_ERR_MORE_DATA), NeedMoreData);
    assert_eq!(
        classify_decode_status(MFX_ERR_MORE_SURFACE),
        NeedMoreSurface
    );
    assert_eq!(
        classify_decode_status(MFX_WRN_VIDEO_PARAM_CHANGED),
        ParamChanged
    );
    assert_eq!(
        classify_decode_status(MFX_ERR_REALLOC_SURFACE),
        ReallocSurface
    );
    assert_eq!(classify_decode_status(MFX_WRN_DEVICE_BUSY), DeviceBusy);
    assert_eq!(
        classify_decode_status(MFX_ERR_INCOMPATIBLE_VIDEO_PARAM),
        Incompatible
    );
    assert_eq!(classify_decode_status(MFX_ERR_DEVICE_LOST), DeviceFatal);
    assert_eq!(classify_decode_status(MFX_ERR_DEVICE_FAILED), DeviceFatal);
    assert_eq!(classify_decode_status(MFX_WRN_IN_EXECUTION), OtherWarning);
    assert_eq!(
        classify_decode_status(MFX_ERR_NOT_ENOUGH_BUFFER),
        OtherError
    );
    assert_eq!(classify_decode_status(MFX_ERR_UNKNOWN), OtherError);
}

#[test]
fn check_treats_warnings_as_ok_and_errors_as_err() {
    assert_eq!(check("c", MFX_ERR_NONE), Ok(0));
    assert_eq!(
        check("c", MFX_WRN_VIDEO_PARAM_CHANGED),
        Ok(MFX_WRN_VIDEO_PARAM_CHANGED)
    );
    assert_eq!(
        check("c", MFX_ERR_MORE_DATA),
        Err(VplDecError::Vpl {
            call: "c",
            status: MFX_ERR_MORE_DATA
        })
    );
}

#[test]
fn status_values_match_headers_and_names() {
    assert_eq!(MFX_ERR_MORE_DATA, -10);
    assert_eq!(MFX_ERR_MORE_SURFACE, -11);
    assert_eq!(MFX_ERR_DEVICE_LOST, -13);
    assert_eq!(MFX_ERR_INCOMPATIBLE_VIDEO_PARAM, -14);
    assert_eq!(MFX_ERR_DEVICE_FAILED, -17);
    assert_eq!(MFX_ERR_REALLOC_SURFACE, -22);
    assert_eq!(MFX_WRN_DEVICE_BUSY, 2);
    assert_eq!(MFX_WRN_VIDEO_PARAM_CHANGED, 3);
    assert_eq!(
        status_name(MFX_ERR_REALLOC_SURFACE),
        "MFX_ERR_REALLOC_SURFACE"
    );
    assert_eq!(status_name(-9999), "MFX_?");
}

#[test]
fn display_and_conversion() {
    let e = VplDecError::Vpl {
        call: "MFXVideoDECODE_Init",
        status: MFX_ERR_DEVICE_LOST,
    };
    let s = e.to_string();
    assert!(s.contains("MFXVideoDECODE_Init") && s.contains("MFX_ERR_DEVICE_LOST"));
    let _: rc_types::Error = e.into();
}
