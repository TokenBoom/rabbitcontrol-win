//! 函数表：由“符号解析器”闭包填充，解析逻辑与平台无关（Windows 用 `GetProcAddress`，测试用假解析器）。

use std::ffi::{c_void, CStr};

use super::cuda::*;
use super::cuviddec::*;
use super::nvcuvid::*;

macro_rules! fn_table {
    (
        $(#[$meta:meta])*
        $name:ident {
            required { $( $rf:ident : $rt:ty = $rs:literal ),* $(,)? }
            optional { $( $of:ident : $ot:ty = $os:literal ),* $(,)? }
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Copy)]
        pub struct $name {
            $( pub $rf: $rt, )*
            $( pub $of: Option<$ot>, )*
        }

        impl $name {
            /// 逐个符号解析；缺失必需符号返回带符号名的错误。
            pub fn resolve(
                mut resolver: impl FnMut(&'static CStr) -> Option<*const c_void>,
            ) -> Result<Self, String> {
                Ok(Self {
                    $( $rf: {
                        let sym: &'static CStr = $rs;
                        let ptr = resolver(sym)
                            .filter(|p| !p.is_null())
                            .ok_or_else(|| format!("缺少导出符号 {}", sym.to_string_lossy()))?;
                        // SAFETY: `ptr` 是导出符号地址（非空），其真实签名由对应头文件
                        // （nv-codec-headers）固定，与 `$rt` 一致；指针与函数指针等宽。
                        unsafe { std::mem::transmute::<*const c_void, $rt>(ptr) }
                    }, )*
                    $( $of: {
                        let sym: &'static CStr = $os;
                        resolver(sym).filter(|p| !p.is_null()).map(|ptr| {
                            // SAFETY: 同上；可选符号缺失时为 None。
                            unsafe { std::mem::transmute::<*const c_void, $ot>(ptr) }
                        })
                    }, )*
                })
            }
        }
    };
}

fn_table! {
    /// `nvcuda.dll` 函数表。
    CudaFns {
        required {
            cu_init: FnCuInit = c"cuInit",
            cu_device_get: FnCuDeviceGet = c"cuDeviceGet",
            cu_ctx_create: FnCuCtxCreate = c"cuCtxCreate_v2",
            cu_ctx_destroy: FnCuCtxDestroy = c"cuCtxDestroy_v2",
            cu_ctx_push_current: FnCuCtxPushCurrent = c"cuCtxPushCurrent_v2",
            cu_ctx_pop_current: FnCuCtxPopCurrent = c"cuCtxPopCurrent_v2",
            cu_d3d11_get_device: FnCuD3D11GetDevice = c"cuD3D11GetDevice",
            cu_graphics_d3d11_register_resource: FnCuGraphicsD3D11RegisterResource = c"cuGraphicsD3D11RegisterResource",
            cu_graphics_unregister_resource: FnCuGraphicsUnregisterResource = c"cuGraphicsUnregisterResource",
            cu_graphics_map_resources: FnCuGraphicsMapResources = c"cuGraphicsMapResources",
            cu_graphics_unmap_resources: FnCuGraphicsUnmapResources = c"cuGraphicsUnmapResources",
            cu_graphics_sub_resource_get_mapped_array: FnCuGraphicsSubResourceGetMappedArray = c"cuGraphicsSubResourceGetMappedArray",
            cu_array_get_descriptor: FnCuArrayGetDescriptor = c"cuArrayGetDescriptor_v2",
            cu_memcpy_2d_async: FnCuMemcpy2DAsync = c"cuMemcpy2DAsync_v2",
            cu_stream_create: FnCuStreamCreate = c"cuStreamCreate",
            cu_stream_synchronize: FnCuStreamSynchronize = c"cuStreamSynchronize",
            cu_ctx_synchronize: FnCuCtxSynchronize = c"cuCtxSynchronize",
            cu_stream_destroy: FnCuStreamDestroy = c"cuStreamDestroy_v2",
        }
        optional {
            cu_device_get_luid: FnCuDeviceGetLuid = c"cuDeviceGetLuid",
        }
    }
}

fn_table! {
    /// `nvcuvid.dll` 函数表。
    CuvidFns {
        required {
            create_video_parser: FnCuvidCreateVideoParser = c"cuvidCreateVideoParser",
            parse_video_data: FnCuvidParseVideoData = c"cuvidParseVideoData",
            destroy_video_parser: FnCuvidDestroyVideoParser = c"cuvidDestroyVideoParser",
            create_decoder: FnCuvidCreateDecoder = c"cuvidCreateDecoder",
            decode_picture: FnCuvidDecodePicture = c"cuvidDecodePicture",
            map_video_frame64: FnCuvidMapVideoFrame64 = c"cuvidMapVideoFrame64",
            unmap_video_frame64: FnCuvidUnmapVideoFrame64 = c"cuvidUnmapVideoFrame64",
            destroy_decoder: FnCuvidDestroyDecoder = c"cuvidDestroyDecoder",
            get_decoder_caps: FnCuvidGetDecoderCaps = c"cuvidGetDecoderCaps",
            ctx_lock_create: FnCuvidCtxLockCreate = c"cuvidCtxLockCreate",
            ctx_lock_destroy: FnCuvidCtxLockDestroy = c"cuvidCtxLockDestroy",
        }
        optional {}
    }
}
