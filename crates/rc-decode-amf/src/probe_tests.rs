//! 能力探测纯逻辑（[`eval_amf_caps`] / [`is_amd_vendor`] / [`is_hw_accel`]）单元测试。

use crate::abi_dec::*;
use crate::probe::*;

fn valid_hw_raw() -> RawAmfOutputCaps {
    RawAmfOutputCaps {
        accel_type: AMF_ACCEL_HARDWARE,
        width_range: (64, 4096),
        height_range: (64, 2160),
        vert_align: 16,
        formats: vec![AMF_SURFACE_NV12, AMF_SURFACE_P010],
        memory_types: vec![AMF_MEMORY_DX11, AMF_MEMORY_HOST],
        num_hw_instances: Some(2),
    }
}

#[test]
fn eval_accepts_hardware_and_gpu_accel_with_nv12_dx11() {
    let raw = valid_hw_raw();
    let caps = eval_amf_caps(&raw);
    assert_eq!(
        caps,
        AmfDecodeCaps {
            supported: true,
            accel_type: AMF_ACCEL_HARDWARE,
            min_width: 64,
            max_width: 4096,
            min_height: 64,
            max_height: 2160,
            vert_align: 16,
            num_hw_instances: 2,
        }
    );

    let mut gpu = valid_hw_raw();
    gpu.accel_type = AMF_ACCEL_GPU;
    gpu.num_hw_instances = None;
    let gpu_caps = eval_amf_caps(&gpu);
    assert!(gpu_caps.supported);
    assert_eq!(gpu_caps.accel_type, AMF_ACCEL_GPU);
    assert_eq!(gpu_caps.num_hw_instances, 0);
}

#[test]
fn eval_rejects_software_not_supported_and_unknown_accel() {
    for bad_accel in [AMF_ACCEL_SOFTWARE, AMF_ACCEL_NOT_SUPPORTED, 42, -99] {
        assert!(!is_hw_accel(bad_accel));
        let mut raw = valid_hw_raw();
        raw.accel_type = bad_accel;
        assert_eq!(eval_amf_caps(&raw), AmfDecodeCaps::default());
    }
}

#[test]
fn eval_rejects_missing_nv12_or_dx11() {
    let mut no_nv12 = valid_hw_raw();
    no_nv12.formats = vec![AMF_SURFACE_P010, AMF_SURFACE_BGRA];
    assert_eq!(eval_amf_caps(&no_nv12), AmfDecodeCaps::default());

    let mut no_dx11 = valid_hw_raw();
    no_dx11.memory_types = vec![AMF_MEMORY_HOST, AMF_MEMORY_DX12, AMF_MEMORY_VULKAN];
    assert_eq!(eval_amf_caps(&no_dx11), AmfDecodeCaps::default());
}

#[test]
fn eval_validates_dimension_ranges_and_clamps_negatives() {
    for (w, h) in [
        ((0, 0), (64, 2160)),
        ((64, 4096), (0, 0)),
        ((64, -1), (64, 2160)),
        ((4096, 1920), (64, 2160)),
        ((64, 4096), (2160, 1080)),
    ] {
        let mut raw = valid_hw_raw();
        raw.width_range = w;
        raw.height_range = h;
        assert_eq!(
            eval_amf_caps(&raw),
            AmfDecodeCaps::default(),
            "w={w:?} h={h:?} 应被拒绝"
        );
    }

    let mut neg_mins = valid_hw_raw();
    neg_mins.width_range = (-16, 7680);
    neg_mins.height_range = (-8, 4320);
    neg_mins.vert_align = -4;
    neg_mins.num_hw_instances = Some(-1);
    let caps = eval_amf_caps(&neg_mins);
    assert!(caps.supported);
    assert_eq!((caps.min_width, caps.max_width), (0, 7680));
    assert_eq!((caps.min_height, caps.max_height), (0, 4320));
    assert_eq!(caps.vert_align, 0);
    assert_eq!(caps.num_hw_instances, 0);
}

#[test]
fn default_caps_marks_not_supported_and_vendor_check() {
    let def = AmfDecodeCaps::default();
    assert!(!def.supported);
    assert_eq!(def.accel_type, AMF_ACCEL_NOT_SUPPORTED);
    assert_eq!((def.max_width, def.max_height), (0, 0));

    assert!(is_amd_vendor(0x1002));
    assert!(!is_amd_vendor(0x10DE)); // NVIDIA
    assert!(!is_amd_vendor(0x8086)); // Intel
    assert!(!is_amd_vendor(0));

    for code in [
        AMF_DECODER_NOT_PRESENT,
        AMF_CODEC_NOT_SUPPORTED,
        AMF_NOT_SUPPORTED,
        AMF_NOT_IMPLEMENTED,
    ] {
        assert!(
            is_codec_unsupported_code(code),
            "code {code} 应归类为不支持"
        );
    }
    assert!(!is_codec_unsupported_code(AMF_NO_DEVICE));
    assert!(!is_codec_unsupported_code(AMF_DIRECTX_FAILED));
    assert!(!is_codec_unsupported_code(AMF_FAIL));
}
