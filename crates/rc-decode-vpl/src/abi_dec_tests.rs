//! 解码 ABI 纯逻辑测试（结构尺寸/偏移断言主体在 `abi_dec` 内以 `const _` 编译期保证，这里补运行期与交叉核对）。

use std::mem::{offset_of, size_of};

use crate::abi_dec::*;

#[test]
fn dec_param_view_matches_encode_view_layout() {
    // 解码视图与编码侧 `mfxVideoParam` / `mfxInfoMFX` 同尺寸、同关键偏移（联合体共享存储）。
    assert_eq!(
        size_of::<mfxVideoParamDec>(),
        size_of::<rc_encode_vpl::abi::mfxVideoParam>()
    );
    assert_eq!(
        size_of::<mfxInfoMFXDec>(),
        size_of::<rc_encode_vpl::abi::mfxInfoMFX>()
    );
    assert_eq!(
        offset_of!(mfxVideoParamDec, IOPattern),
        offset_of!(rc_encode_vpl::abi::mfxVideoParam, IOPattern)
    );
    assert_eq!(
        offset_of!(mfxVideoParamDec, mfx),
        offset_of!(rc_encode_vpl::abi::mfxVideoParam, mfx)
    );
    assert_eq!(
        offset_of!(mfxInfoMFXDec, NumThread) + 2,
        offset_of!(rc_encode_vpl::abi::mfxInfoMFX, TargetUsage)
    );
    // 解码分支首字段 `DecodedOrder` 与编码分支首字段 `TargetUsage` 同偏移（联合体起点）。
    assert_eq!(
        offset_of!(mfxInfoMFXDec, DecodedOrder),
        offset_of!(rc_encode_vpl::abi::mfxInfoMFX, TargetUsage)
    );
}

#[test]
fn surface_interface_table_order_matches_header() {
    let order = [
        offset_of!(mfxFrameSurfaceInterface, AddRef),
        offset_of!(mfxFrameSurfaceInterface, Release),
        offset_of!(mfxFrameSurfaceInterface, GetRefCounter),
        offset_of!(mfxFrameSurfaceInterface, Map),
        offset_of!(mfxFrameSurfaceInterface, Unmap),
        offset_of!(mfxFrameSurfaceInterface, GetNativeHandle),
        offset_of!(mfxFrameSurfaceInterface, GetDeviceHandle),
        offset_of!(mfxFrameSurfaceInterface, Synchronize),
        offset_of!(mfxFrameSurfaceInterface, OnComplete),
        offset_of!(mfxFrameSurfaceInterface, QueryInterface),
    ];
    for (i, off) in order.iter().enumerate() {
        assert_eq!(*off, 16 + 8 * i, "函数表第 {i} 项偏移");
    }
    assert_eq!(size_of::<mfxFrameSurfaceInterface>(), 112);
}

#[test]
fn frame_interface_cast_is_pointer_identity() {
    let mut s = mfxFrameSurface1::default();
    assert!(frame_interface_of(&s).is_null());
    let mut iface = std::mem::MaybeUninit::<mfxFrameSurfaceInterface>::uninit();
    s.FrameInterface = iface.as_mut_ptr().cast();
    assert_eq!(frame_interface_of(&s), iface.as_mut_ptr());
}

#[test]
fn hdl_pair_is_texture_plus_subresource() {
    assert_eq!(size_of::<mfxHDLPair>(), 16);
    assert_eq!(offset_of!(mfxHDLPair, first), 0);
    assert_eq!(offset_of!(mfxHDLPair, second), 8);
}

#[test]
fn fourcc_and_enum_constants_match_headers() {
    assert_eq!(MFX_CODEC_AVC, u32::from_le_bytes(*b"AVC "));
    assert_eq!(MFX_CODEC_HEVC, u32::from_le_bytes(*b"HEVC"));
    assert_eq!(MFX_CODEC_AV1, u32::from_le_bytes(*b"AV1 "));
    assert_eq!(MFX_FOURCC_NV12, u32::from_le_bytes(*b"NV12"));
    assert_eq!(MFX_IOPATTERN_OUT_VIDEO_MEMORY, 0x10);
    assert_eq!(MFX_RESOURCE_DX11_TEXTURE, 5);
    assert_eq!(MFX_ACCEL_MODE_VIA_D3D11, 0x0300);
    assert_eq!(MFX_IMPL_TYPE_HARDWARE, 2);
    assert_eq!(MFX_IMPLCAPS_DEVICE_ID_EXTENDED, 4);
    assert_eq!(MFX_IMPLCAPS_IMPLDESCSTRUCTURE, 1);
}

#[test]
fn probe_params_are_nv12_420_video_memory() {
    let p = mfxVideoParamDec::probe_params(MFX_CODEC_HEVC, 1920, 1088);
    assert_eq!(p.mfx.CodecId, MFX_CODEC_HEVC);
    assert_eq!(p.IOPattern, MFX_IOPATTERN_OUT_VIDEO_MEMORY);
    assert_eq!(p.mfx.FrameInfo.FourCC, MFX_FOURCC_NV12);
    assert_eq!(p.mfx.FrameInfo.ChromaFormat, MFX_CHROMAFORMAT_YUV420);
    assert_eq!(p.AsyncDepth, 1);
}

#[test]
fn struct_version_major_unpacks_high_byte() {
    assert_eq!(struct_version_major(mfx_struct_version(0, 9)), 0);
    assert_eq!(struct_version_major(mfx_struct_version(1, 0)), 1);
    assert_eq!(struct_version_major(mfx_struct_version(2, 5)), 2);
}
