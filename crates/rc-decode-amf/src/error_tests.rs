//! 错误类型、设备致命错误与 `AMF_RESULT` 分类测试。

use crate::abi_dec::*;
use crate::error::*;

#[test]
fn device_fatal_codes_match_contract() {
    for code in [
        AMF_NO_DEVICE,
        AMF_DIRECTX_FAILED,
        AMF_OUT_OF_MEMORY,
        AMF_ACCESS_DENIED,
    ] {
        assert!(is_device_fatal_code(code), "code={code}");
        assert!(AmfDecError::Amf { call: "op", code }.is_device_fatal());
    }
    for code in [
        AMF_OK,
        AMF_FAIL,
        AMF_INVALID_ARG,
        AMF_NOT_SUPPORTED,
        AMF_REPEAT,
        AMF_INPUT_FULL,
        AMF_NEED_MORE_INPUT,
        AMF_RESOLUTION_CHANGED,
        AMF_RESOLUTION_UPDATED,
        AMF_DECODER_NO_FREE_SURFACES,
        AMF_DECODER_NOT_PRESENT,
    ] {
        assert!(!is_device_fatal_code(code), "code={code}");
        assert!(!AmfDecError::Amf { call: "op", code }.is_device_fatal());
    }
    assert!(!AmfDecError::Load("missing".into()).is_device_fatal());
    assert!(!AmfDecError::Unsupported("not amd".into()).is_device_fatal());
}

#[test]
fn decode_result_classification_covers_all_paths() {
    use DecodeResultClass::*;
    assert_eq!(classify_decode_result(AMF_OK), Ok);
    assert_eq!(classify_decode_result(AMF_REPEAT), Repeat);
    assert_eq!(classify_decode_result(AMF_INPUT_FULL), InputFull);
    assert_eq!(
        classify_decode_result(AMF_DECODER_NO_FREE_SURFACES),
        NoFreeSurfaces
    );
    assert_eq!(classify_decode_result(AMF_NEED_MORE_INPUT), NeedMoreInput);
    assert_eq!(
        classify_decode_result(AMF_RESOLUTION_CHANGED),
        ResolutionChanged
    );
    assert_eq!(
        classify_decode_result(AMF_RESOLUTION_UPDATED),
        ResolutionUpdated
    );
    assert_eq!(classify_decode_result(AMF_EOF), Eof);
    assert_eq!(classify_decode_result(AMF_NO_DEVICE), DeviceFatal);
    assert_eq!(classify_decode_result(AMF_DIRECTX_FAILED), DeviceFatal);
    assert_eq!(classify_decode_result(AMF_OUT_OF_MEMORY), DeviceFatal);
    assert_eq!(classify_decode_result(AMF_ACCESS_DENIED), DeviceFatal);
    assert_eq!(classify_decode_result(AMF_FAIL), OtherError);
    assert_eq!(classify_decode_result(AMF_INVALID_ARG), OtherError);
}

#[test]
fn status_names_and_check_helper() {
    assert_eq!(status_name(AMF_OK), "AMF_OK");
    assert_eq!(
        status_name(AMF_RESOLUTION_CHANGED),
        "AMF_RESOLUTION_CHANGED"
    );
    assert_eq!(
        status_name(AMF_RESOLUTION_UPDATED),
        "AMF_RESOLUTION_UPDATED"
    );
    assert_eq!(
        status_name(AMF_DECODER_NO_FREE_SURFACES),
        "AMF_DECODER_NO_FREE_SURFACES"
    );
    assert_eq!(status_name(AMF_NEED_MORE_INPUT), "AMF_NEED_MORE_INPUT");
    assert_eq!(status_name(AMF_DIRECTX_FAILED), "AMF_DIRECTX_FAILED");
    assert_eq!(status_name(9999), "AMF_?");

    assert_eq!(check("AMFInit", AMF_OK), std::result::Result::Ok(()));
    assert_eq!(
        check("AMFComponent::GetCaps", AMF_NOT_SUPPORTED),
        Err(AmfDecError::Amf {
            call: "AMFComponent::GetCaps",
            code: AMF_NOT_SUPPORTED,
        })
    );
}

#[test]
fn display_and_conversion_to_rc_types_error() {
    let e = AmfDecError::Amf {
        call: "AMFContext::InitDX11",
        code: AMF_DIRECTX_FAILED,
    };
    let text = e.to_string();
    assert!(text.contains("AMFContext::InitDX11"));
    assert!(text.contains("AMF_DIRECTX_FAILED"));
    let core_err: rc_types::Error = e.into();
    assert!(matches!(core_err, rc_types::Error::Decoder(_)));
}
