//! 解码侧 AMF ABI 尺寸、偏移、Vtable 槽位、GUID、枚举值与宽字符串常量测试。

use std::ffi::c_void;
use std::mem::{align_of, offset_of, size_of};

use rc_encode::Codec;

use crate::abi_dec::*;

fn decode_wide_nul(w: &[u16]) -> String {
    assert!(!w.is_empty(), "宽字符串不得为空");
    assert_eq!(*w.last().unwrap(), 0, "宽字符串必须以 NUL 结尾");
    let body = &w[..w.len() - 1];
    assert!(!body.contains(&0), "宽字符串中间不得含 NUL");
    String::from_utf16(body).expect("合法 UTF-16")
}

#[test]
fn struct_sizes_and_offsets_match_clang_x64() {
    assert_eq!(size_of::<AMFGuid>(), 16);
    assert_eq!(align_of::<AMFGuid>(), 4);
    assert_eq!(size_of::<AMFSize>(), 8);
    assert_eq!(size_of::<AMFRate>(), 8);
    assert_eq!(size_of::<AMFRect>(), 16);
    assert_eq!(align_of::<AMFRect>(), 4);
    assert_eq!(offset_of!(AMFRect, left), 0);
    assert_eq!(offset_of!(AMFRect, top), 4);
    assert_eq!(offset_of!(AMFRect, right), 8);
    assert_eq!(offset_of!(AMFRect, bottom), 12);
    assert_eq!(size_of::<AMFVariantStruct>(), 24);
    assert_eq!(align_of::<AMFVariantStruct>(), 8);
    assert_eq!(size_of::<amf_bool>(), 1);

    let sz_var = AMFVariantStruct::from_size(2560, 1440);
    let sz = variant_as_size(&sz_var).expect("AMF_VARIANT_SIZE 应能解码");
    assert_eq!((sz.width, sz.height), (2560, 1440));
    assert!(variant_as_size(&AMFVariantStruct::from_i64(42)).is_none());
}

#[test]
fn vtable_slot_offsets_match_official_headers() {
    // AMFContextVtbl（core/Context.h:265-349）
    assert_eq!(VTBL_CONTEXT_TERMINATE * 8, 104);
    assert_eq!(VTBL_CONTEXT_INIT_DX11 * 8, 144);
    assert_eq!(VTBL_CONTEXT_GET_DX11_DEVICE * 8, 152);
    assert_eq!(VTBL_CONTEXT_LOCK_DX11 * 8, 160);
    assert_eq!(VTBL_CONTEXT_UNLOCK_DX11 * 8, 168);
    assert_eq!(VTBL_CONTEXT_ALLOC_BUFFER * 8, 344);
    assert_eq!(VTBL_CONTEXT_ALLOC_SURFACE * 8, 352);
    assert_eq!(VTBL_CONTEXT_CREATE_BUFFER_FROM_HOST_NATIVE * 8, 368);
    assert_eq!(VTBL_CONTEXT_CREATE_SURFACE_FROM_DX11_NATIVE * 8, 392);

    // AMFComponentVtbl（components/Component.h:144-192，28 槽 = 224B）
    assert_eq!(
        size_of::<AMFComponentVtblLayout>(),
        28 * size_of::<*const c_void>()
    );
    assert_eq!(VTBL_COMP_INIT * 8, 136);
    assert_eq!(VTBL_COMP_REINIT * 8, 144);
    assert_eq!(VTBL_COMP_TERMINATE * 8, 152);
    assert_eq!(VTBL_COMP_DRAIN * 8, 160);
    assert_eq!(VTBL_COMP_FLUSH * 8, 168);
    assert_eq!(VTBL_COMP_SUBMIT_INPUT * 8, 176);
    assert_eq!(VTBL_COMP_QUERY_OUTPUT * 8, 184);
    assert_eq!(VTBL_COMP_GET_CONTEXT * 8, 192);
    assert_eq!(VTBL_COMP_SET_OUTPUT_DATA_ALLOCATOR_CB * 8, 200);
    assert_eq!(VTBL_COMP_GET_CAPS * 8, 208);
    assert_eq!(VTBL_COMP_OPTIMIZE * 8, 216);

    // AMFBufferVtbl（core/Buffer.h:160-206，28 槽 = 224B）
    assert_eq!(
        size_of::<AMFBufferVtblLayout>(),
        28 * size_of::<*const c_void>()
    );
    assert_eq!(VTBL_BUFFER_SET_SIZE * 8, 184);
    assert_eq!(VTBL_BUFFER_GET_SIZE * 8, 192);
    assert_eq!(VTBL_BUFFER_GET_NATIVE * 8, 200);

    // AMFSurfaceVtbl（core/Surface.h:251-307，33 槽 = 264B）
    assert_eq!(
        size_of::<AMFSurfaceVtblLayout>(),
        33 * size_of::<*const c_void>()
    );
    assert_eq!(VTBL_DATA_GET_MEMORY_TYPE * 8, 104);
    assert_eq!(VTBL_DATA_GET_DATA_TYPE * 8, 136);
    assert_eq!(VTBL_DATA_SET_PTS * 8, 152);
    assert_eq!(VTBL_DATA_GET_PTS * 8, 160);
    assert_eq!(VTBL_SURFACE_GET_FORMAT * 8, 184);
    assert_eq!(VTBL_SURFACE_GET_PLANES_COUNT * 8, 192);
    assert_eq!(VTBL_SURFACE_GET_PLANE_AT * 8, 200);
    assert_eq!(VTBL_SURFACE_GET_PLANE * 8, 208);
    assert_eq!(VTBL_SURFACE_GET_FRAME_TYPE * 8, 216);
    assert_eq!(VTBL_SURFACE_SET_FRAME_TYPE * 8, 224);
    assert_eq!(VTBL_SURFACE_SET_CROP * 8, 232);
    assert_eq!(VTBL_SURFACE_COPY_SURFACE_REGION * 8, 240);

    // AMFPlaneVtbl（core/Plane.h:81-100，13 槽 = 104B）
    assert_eq!(
        size_of::<AMFPlaneVtblLayout>(),
        13 * size_of::<*const c_void>()
    );
    assert_eq!(VTBL_PLANE_GET_TYPE * 8, 24);
    assert_eq!(VTBL_PLANE_GET_NATIVE * 8, 32);
    assert_eq!(VTBL_PLANE_GET_PIXEL_SIZE_IN_BYTES * 8, 40);
    assert_eq!(VTBL_PLANE_GET_OFFSET_X * 8, 48);
    assert_eq!(VTBL_PLANE_GET_OFFSET_Y * 8, 56);
    assert_eq!(VTBL_PLANE_GET_WIDTH * 8, 64);
    assert_eq!(VTBL_PLANE_GET_HEIGHT * 8, 72);
    assert_eq!(VTBL_PLANE_GET_HPITCH * 8, 80);
    assert_eq!(VTBL_PLANE_GET_VPITCH * 8, 88);
    assert_eq!(VTBL_PLANE_IS_TILED * 8, 96);

    // AMFCapsVtbl（components/ComponentCaps.h:135-159，16 槽 = 128B）
    assert_eq!(
        size_of::<AMFCapsVtblLayout>(),
        16 * size_of::<*const c_void>()
    );
    assert_eq!(VTBL_CAPS_GET_ACCELERATION_TYPE * 8, 104);
    assert_eq!(VTBL_CAPS_GET_INPUT_CAPS * 8, 112);
    assert_eq!(VTBL_CAPS_GET_OUTPUT_CAPS * 8, 120);

    // AMFIOCapsVtbl（components/ComponentCaps.h:84-108，11 槽 = 88B）
    assert_eq!(
        size_of::<AMFIOCapsVtblLayout>(),
        11 * size_of::<*const c_void>()
    );
    assert_eq!(VTBL_IOCAPS_GET_WIDTH_RANGE * 8, 24);
    assert_eq!(VTBL_IOCAPS_GET_HEIGHT_RANGE * 8, 32);
    assert_eq!(VTBL_IOCAPS_GET_VERT_ALIGN * 8, 40);
    assert_eq!(VTBL_IOCAPS_GET_NUM_OF_FORMATS * 8, 48);
    assert_eq!(VTBL_IOCAPS_GET_FORMAT_AT * 8, 56);
    assert_eq!(VTBL_IOCAPS_GET_NUM_OF_MEMORY_TYPES * 8, 64);
    assert_eq!(VTBL_IOCAPS_GET_MEMORY_TYPE_AT * 8, 72);
    assert_eq!(VTBL_IOCAPS_IS_INTERLACED_SUPPORTED * 8, 80);
}

#[test]
fn iids_match_official_headers() {
    assert!(
        IID_AMF_SURFACE
            == AMFGuid {
                data1: 0x3075_dbe3,
                data2: 0x8718,
                data3: 0x4cfa,
                data4: [0x86, 0xfb, 0x21, 0x14, 0xc0, 0xa5, 0xa4, 0x51],
            }
    );
    assert!(
        IID_AMF_PLANE
            == AMFGuid {
                data1: 0xbede_1aa6,
                data2: 0xd8fa,
                data3: 0x4625,
                data4: [0x94, 0x65, 0x6c, 0x82, 0xc4, 0x37, 0x71, 0x2e],
            }
    );
    assert!(
        IID_AMF_DATA
            == AMFGuid {
                data1: 0xa115_9bf6,
                data2: 0x9104,
                data3: 0x4107,
                data4: [0x8e, 0xaa, 0xc5, 0x3d, 0x5d, 0xba, 0xc5, 0x11],
            }
    );
    assert!(
        IID_AMF_COMPONENT
            == AMFGuid {
                data1: 0x8b51_e5e4,
                data2: 0x455d,
                data3: 0x4034,
                data4: [0xa7, 0x46, 0xde, 0x1b, 0xed, 0xc3, 0xc4, 0x06],
            }
    );
    assert!(
        IID_AMF_CONTEXT
            == AMFGuid {
                data1: 0xa76a_13f0,
                data2: 0xd80e,
                data3: 0x4fcc,
                data4: [0xb5, 0x08, 0x65, 0xd0, 0xb5, 0x2e, 0xd9, 0xee],
            }
    );
}

#[test]
fn enums_and_result_codes_match_official_headers() {
    assert_eq!(AMF_ACCEL_NOT_SUPPORTED, -1);
    assert_eq!(AMF_ACCEL_HARDWARE, 0);
    assert_eq!(AMF_ACCEL_GPU, 1);
    assert_eq!(AMF_ACCEL_SOFTWARE, 2);

    assert_eq!(AMF_VIDEO_DECODER_MODE_REGULAR, 0);
    assert_eq!(AMF_VIDEO_DECODER_MODE_COMPLIANT, 1);
    assert_eq!(AMF_VIDEO_DECODER_MODE_LOW_LATENCY, 2);

    assert_eq!(AMF_TS_PRESENTATION, 0);
    assert_eq!(AMF_TS_SORT, 1);
    assert_eq!(AMF_TS_DECODE, 2);

    assert_eq!(AMF_PLANE_UNKNOWN, 0);
    assert_eq!(AMF_PLANE_PACKED, 1);
    assert_eq!(AMF_PLANE_Y, 2);
    assert_eq!(AMF_PLANE_UV, 3);
    assert_eq!(AMF_PLANE_U, 4);
    assert_eq!(AMF_PLANE_V, 5);

    assert_eq!(AMF_OK, 0);
    assert_eq!(AMF_FAIL, 1);
    assert_eq!(AMF_ACCESS_DENIED, 3);
    assert_eq!(AMF_OUT_OF_MEMORY, 6);
    assert_eq!(AMF_NO_DEVICE, 17);
    assert_eq!(AMF_DIRECTX_FAILED, 18);
    assert_eq!(AMF_EOF, 23);
    assert_eq!(AMF_REPEAT, 24);
    assert_eq!(AMF_INPUT_FULL, 25);
    assert_eq!(AMF_RESOLUTION_CHANGED, 26);
    assert_eq!(AMF_RESOLUTION_UPDATED, 27);
    assert_eq!(AMF_DECODER_NOT_PRESENT, 33);
    assert_eq!(AMF_DECODER_SURFACE_ALLOCATION_FAILED, 34);
    assert_eq!(AMF_DECODER_NO_FREE_SURFACES, 35);
    assert_eq!(AMF_NEED_MORE_INPUT, 44);
}

#[test]
fn component_ids_and_property_wide_strings_are_nul_terminated_and_exact() {
    assert_eq!(decode_wide_nul(AMF_DLL_NAME_W), "amfrt64.dll");

    assert_eq!(
        decode_wide_nul(decoder_component_id_w(Codec::H264)),
        "AMFVideoDecoderUVD_H264_AVC"
    );
    assert_eq!(
        decode_wide_nul(decoder_component_id_w(Codec::Hevc)),
        "AMFVideoDecoderHW_H265_HEVC"
    );
    assert_eq!(
        decode_wide_nul(decoder_component_id_w(Codec::Av1)),
        "AMFVideoDecoderHW_AV1"
    );
    assert_eq!(
        decoder_component_id_str(Codec::H264),
        "AMFVideoDecoderUVD_H264_AVC"
    );
    assert_eq!(
        decoder_component_id_str(Codec::Hevc),
        "AMFVideoDecoderHW_H265_HEVC"
    );
    assert_eq!(
        decoder_component_id_str(Codec::Av1),
        "AMFVideoDecoderHW_AV1"
    );

    let props: &[(&[u16], &str)] = &[
        (AMF_VIDEO_DECODER_REORDER_MODE_W, "ReorderMode"),
        (AMF_VIDEO_DECODER_LOW_LATENCY_W, "LowLatencyDecode"),
        (AMF_TIMESTAMP_MODE_W, "TimestampMode"),
        (AMF_VIDEO_DECODER_SURFACE_COPY_W, "SurfaceCopy"),
        (AMF_VIDEO_DECODER_EXTRADATA_W, "ExtraData"),
        (AMF_VIDEO_DECODER_FRAME_RATE_W, "FrameRate"),
        (
            AMF_VIDEO_DECODER_ADAPTIVE_RESOLUTION_CHANGE_W,
            "AdaptiveResolutionChange",
        ),
        (AMF_VIDEO_DECODER_ALLOC_SIZE_W, "AllocSize"),
        (AMF_VIDEO_DECODER_CURRENT_SIZE_W, "CurrentSize"),
        (AMF_VIDEO_DECODER_SURFACE_POOL_SIZE_W, "SurfacePoolSize"),
        (AMF_VIDEO_DECODER_DPB_SIZE_W, "DPBSize"),
        (AMF_VIDEO_DECODER_CAP_NUM_OF_STREAMS_W, "NumOfStreams"),
        (
            AMF_VIDEO_DECODER_CAP_SUPPORT_SMART_ACCESS_VIDEO_W,
            "SupportSmartAccessVideo",
        ),
        (
            AMF_VIDEO_DECODER_CAP_NUM_OF_HW_INSTANCES_W,
            "NumOfHwDecoderInstances",
        ),
        (
            AMF_VIDEO_DECODER_COLOR_TRANSFER_CHARACTERISTIC_W,
            "ColorTransferChar",
        ),
        (AMF_VIDEO_DECODER_COLOR_PRIMARIES_W, "ColorPrimaries"),
        (AMF_VIDEO_DECODER_COLOR_MATRIX_COEFF_W, "ColorMatrixCoeff"),
        (AMF_VIDEO_DECODER_COLOR_RANGE_W, "ColorRange"),
        (
            AMF_VIDEO_DECODER_OUTPUT_TRANSFER_CHARACTERISTIC_W,
            "OutColorTransferChar",
        ),
        (
            AMF_VIDEO_DECODER_OUTPUT_COLOR_PRIMARIES_W,
            "OutputColorPrimaries",
        ),
        (
            AMF_VIDEO_DECODER_OUTPUT_COLOR_MATRIX_COEFF_W,
            "OutputColorMatrixCoeff",
        ),
        (AMF_VIDEO_DECODER_OUTPUT_FORMAT_W, "OutputDecodeFormat"),
        (AMF_SURFACE_TEXTURE_ARRAY_INDEX_W, "TextureArrayIndex"),
    ];
    for &(wide, expected) in props {
        assert_eq!(decode_wide_nul(wide), expected);
    }
}

#[test]
#[allow(unsafe_code)]
fn synthetic_component_vtable_dispatches_to_expected_slots() {
    use std::sync::atomic::{AtomicI32, Ordering};

    static LAST_CALL: AtomicI32 = AtomicI32::new(0);

    unsafe extern "system" fn mock_release(_: *mut AMFObject) -> i32 {
        LAST_CALL.store(1, Ordering::SeqCst);
        0
    }
    unsafe extern "system" fn mock_reinit(_: *mut AMFObject, w: i32, h: i32) -> AMF_RESULT {
        LAST_CALL.store(w + h, Ordering::SeqCst);
        AMF_OK
    }
    unsafe extern "system" fn mock_terminate(_: *mut AMFObject) -> AMF_RESULT {
        LAST_CALL.store(19, Ordering::SeqCst);
        AMF_OK
    }
    unsafe extern "system" fn mock_drain(_: *mut AMFObject) -> AMF_RESULT {
        LAST_CALL.store(20, Ordering::SeqCst);
        AMF_OK
    }
    unsafe extern "system" fn mock_flush(_: *mut AMFObject) -> AMF_RESULT {
        LAST_CALL.store(21, Ordering::SeqCst);
        AMF_OK
    }
    unsafe extern "system" fn mock_get_caps(
        _: *mut AMFObject,
        out: *mut *mut AMFObject,
    ) -> AMF_RESULT {
        LAST_CALL.store(26, Ordering::SeqCst);
        // SAFETY: 测试调用方传入有效局部变量指针。
        unsafe { *out = std::ptr::null_mut() };
        AMF_OK
    }

    let mut slots: [*const c_void; 28] = [std::ptr::null(); 28];
    slots[VTBL_IFACE_RELEASE] = mock_release as *const c_void;
    slots[VTBL_COMP_REINIT] = mock_reinit as *const c_void;
    slots[VTBL_COMP_TERMINATE] = mock_terminate as *const c_void;
    slots[VTBL_COMP_DRAIN] = mock_drain as *const c_void;
    slots[VTBL_COMP_FLUSH] = mock_flush as *const c_void;
    slots[VTBL_COMP_GET_CAPS] = mock_get_caps as *const c_void;

    let mut obj = AMFObject {
        vtbl: slots.as_ptr(),
    };
    let ptr: *mut AMFObject = &mut obj;

    // SAFETY: `obj` 指向本测试构造的 28 槽模拟 `AMFComponentVtbl`，所有被调槽位签名完全匹配。
    unsafe {
        assert_eq!(amf_comp_reinit(ptr, 1920, 1080), AMF_OK);
        assert_eq!(LAST_CALL.load(Ordering::SeqCst), 3000);
        assert_eq!(amf_comp_terminate(ptr), AMF_OK);
        assert_eq!(LAST_CALL.load(Ordering::SeqCst), 19);
        assert_eq!(amf_comp_drain(ptr), AMF_OK);
        assert_eq!(LAST_CALL.load(Ordering::SeqCst), 20);
        assert_eq!(amf_comp_flush(ptr), AMF_OK);
        assert_eq!(LAST_CALL.load(Ordering::SeqCst), 21);
        let mut caps_out: *mut AMFObject = std::ptr::dangling_mut();
        assert_eq!(amf_comp_get_caps(ptr, &mut caps_out), AMF_OK);
        assert!(caps_out.is_null());
        assert_eq!(LAST_CALL.load(Ordering::SeqCst), 26);
        amf_release(ptr);
        assert_eq!(LAST_CALL.load(Ordering::SeqCst), 1);
        amf_release(std::ptr::null_mut());
    }
}
