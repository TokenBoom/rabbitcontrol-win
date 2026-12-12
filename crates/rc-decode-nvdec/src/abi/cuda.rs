//! CUDA driver API（`nvcuda.dll`）最小类型集，对照 `dynlink_cuda.h`。

use std::ffi::c_void;

/// `CUresult`（C 枚举，`int`）。
pub type CUresult = i32;
/// `CUdevice`（`int`）。
pub type CUdevice = i32;
/// `CUdeviceptr`（`unsigned long long`，64 位目标）。
pub type CUdeviceptr = u64;
/// `CUcontext`（不透明指针）。
pub type CUcontext = *mut c_void;
/// `CUstream`（不透明指针）。
pub type CUstream = *mut c_void;
/// `CUarray`（不透明指针）。
pub type CUarray = *mut c_void;
/// `CUgraphicsResource`（不透明指针）。
pub type CUgraphicsResource = *mut c_void;

/// `CUDA_SUCCESS`。
pub const CUDA_SUCCESS: CUresult = 0;
/// `CUDA_ERROR_INVALID_VALUE`。
pub const CUDA_ERROR_INVALID_VALUE: CUresult = 1;
/// `CUDA_ERROR_OUT_OF_MEMORY`。
pub const CUDA_ERROR_OUT_OF_MEMORY: CUresult = 2;
/// `CUDA_ERROR_NOT_INITIALIZED`。
pub const CUDA_ERROR_NOT_INITIALIZED: CUresult = 3;
/// `CUDA_ERROR_NO_DEVICE`。
pub const CUDA_ERROR_NO_DEVICE: CUresult = 100;
/// `CUDA_ERROR_INVALID_DEVICE`。
pub const CUDA_ERROR_INVALID_DEVICE: CUresult = 101;
/// `CUDA_ERROR_INVALID_CONTEXT`。
pub const CUDA_ERROR_INVALID_CONTEXT: CUresult = 201;
/// `CUDA_ERROR_NOT_SUPPORTED`。
pub const CUDA_ERROR_NOT_SUPPORTED: CUresult = 801;
/// `CUDA_ERROR_UNKNOWN`。
pub const CUDA_ERROR_UNKNOWN: CUresult = 999;

/// `CUmemorytype`（C 枚举，`u32` 宽）：主机内存。
pub const CU_MEMORYTYPE_HOST: u32 = 1;
/// `CUmemorytype`：设备线性内存。
pub const CU_MEMORYTYPE_DEVICE: u32 = 2;
/// `CUmemorytype`：CUarray。
pub const CU_MEMORYTYPE_ARRAY: u32 = 3;

/// `CUgraphicsRegisterFlags`：无。
pub const CU_GRAPHICS_REGISTER_FLAGS_NONE: u32 = 0;
/// `CUgraphicsRegisterFlags`：只读。
pub const CU_GRAPHICS_REGISTER_FLAGS_READ_ONLY: u32 = 1;
/// `CUgraphicsRegisterFlags`：写丢弃（解码结果拷入环纹理用）。
pub const CU_GRAPHICS_REGISTER_FLAGS_WRITE_DISCARD: u32 = 2;
/// `CUgraphicsRegisterFlags`：surface load/store。
pub const CU_GRAPHICS_REGISTER_FLAGS_SURFACE_LDST: u32 = 4;

/// `CU_STREAM_DEFAULT`。
pub const CU_STREAM_DEFAULT: u32 = 0;
/// `CU_STREAM_NON_BLOCKING`。
pub const CU_STREAM_NON_BLOCKING: u32 = 1;

/// `CUDA_MEMCPY2D`（`CUDA_MEMCPY2D_st`）。
///
/// x64 布局：8 个 `size_t`/指针字段 8 字节对齐，两个 `CUmemorytype`（4 字节）各后随 4 字节填充：
/// srcXInBytes 0, srcY 8, srcMemoryType 16(+4 pad), srcHost 24, srcDevice 32, srcArray 40,
/// srcPitch 48, dstXInBytes 56, dstY 64, dstMemoryType 72(+4 pad), dstHost 80, dstDevice 88,
/// dstArray 96, dstPitch 104, WidthInBytes 112, Height 120 → 共 128。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CUDA_MEMCPY2D {
    pub srcXInBytes: usize,
    pub srcY: usize,
    pub srcMemoryType: u32,
    pub srcHost: *const c_void,
    pub srcDevice: CUdeviceptr,
    pub srcArray: CUarray,
    pub srcPitch: usize,
    pub dstXInBytes: usize,
    pub dstY: usize,
    pub dstMemoryType: u32,
    pub dstHost: *mut c_void,
    pub dstDevice: CUdeviceptr,
    pub dstArray: CUarray,
    pub dstPitch: usize,
    pub WidthInBytes: usize,
    pub Height: usize,
}

impl Default for CUDA_MEMCPY2D {
    fn default() -> Self {
        // SAFETY: 全字段为整数/裸指针，全零位模式合法（C 侧同样 memset 0 初始化）。
        unsafe { std::mem::zeroed() }
    }
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<CUDA_MEMCPY2D>() == 128);
    assert!(std::mem::offset_of!(CUDA_MEMCPY2D, srcMemoryType) == 16);
    assert!(std::mem::offset_of!(CUDA_MEMCPY2D, srcArray) == 40);
    assert!(std::mem::offset_of!(CUDA_MEMCPY2D, dstMemoryType) == 72);
    assert!(std::mem::offset_of!(CUDA_MEMCPY2D, dstPitch) == 104);
    assert!(std::mem::offset_of!(CUDA_MEMCPY2D, Height) == 120);
};

/// `CUarray_format`：无符号 8 位整数（`CU_AD_FORMAT_UNSIGNED_INT8`）。
pub const CU_AD_FORMAT_UNSIGNED_INT8: u32 = 0x01;

/// `CUDA_ARRAY_DESCRIPTOR`（`CUDA_ARRAY_DESCRIPTOR_v2`，`cuArrayGetDescriptor_v2` 输出）。
///
/// 对照 CUDA toolkit `cuda.h`：`size_t Width; size_t Height; CUarray_format Format;
/// unsigned int NumChannels;`。x64 偏移：Width 0, Height 8, Format 16, NumChannels 20 → 共 24。
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CUDA_ARRAY_DESCRIPTOR {
    /// 数组宽度（元素数，非字节）。
    pub Width: usize,
    /// 数组高度（行数）；一维数组为 0。
    pub Height: usize,
    /// 元素格式（`CU_AD_FORMAT_*`）。
    pub Format: u32,
    /// 每元素通道数（1/2/4）。
    pub NumChannels: u32,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<CUDA_ARRAY_DESCRIPTOR>() == 24);
    assert!(std::mem::offset_of!(CUDA_ARRAY_DESCRIPTOR, Format) == 16);
    assert!(std::mem::offset_of!(CUDA_ARRAY_DESCRIPTOR, NumChannels) == 20);
};

// ---- 函数指针类型（`CUDAAPI` = `__stdcall` → `extern "system"`）----

/// `cuInit`。
pub type FnCuInit = unsafe extern "system" fn(flags: u32) -> CUresult;
/// `cuDeviceGet`。
pub type FnCuDeviceGet = unsafe extern "system" fn(device: *mut CUdevice, ordinal: i32) -> CUresult;
/// `cuDeviceGetLuid`（可选符号；CUDA 10+ 驱动才有；`luid` 指向 8 字节 LUID，`node_mask` 为 `u32`）。
pub type FnCuDeviceGetLuid =
    unsafe extern "system" fn(luid: *mut u8, device_node_mask: *mut u32, dev: CUdevice) -> CUresult;
/// `cuCtxCreate_v2`。
pub type FnCuCtxCreate =
    unsafe extern "system" fn(pctx: *mut CUcontext, flags: u32, dev: CUdevice) -> CUresult;
/// `cuCtxDestroy_v2`。
pub type FnCuCtxDestroy = unsafe extern "system" fn(ctx: CUcontext) -> CUresult;
/// `cuCtxPushCurrent_v2`。
pub type FnCuCtxPushCurrent = unsafe extern "system" fn(ctx: CUcontext) -> CUresult;
/// `cuCtxPopCurrent_v2`。
pub type FnCuCtxPopCurrent = unsafe extern "system" fn(pctx: *mut CUcontext) -> CUresult;
/// `cuD3D11GetDevice`（`dxgi_adapter` 为 `IDXGIAdapter*`）。
pub type FnCuD3D11GetDevice =
    unsafe extern "system" fn(device: *mut CUdevice, dxgi_adapter: *mut c_void) -> CUresult;
/// `cuGraphicsD3D11RegisterResource`（`d3d11_resource` 为 `ID3D11Resource*`）。
pub type FnCuGraphicsD3D11RegisterResource = unsafe extern "system" fn(
    out: *mut CUgraphicsResource,
    d3d11_resource: *mut c_void,
    flags: u32,
) -> CUresult;
/// `cuGraphicsUnregisterResource`。
pub type FnCuGraphicsUnregisterResource =
    unsafe extern "system" fn(resource: CUgraphicsResource) -> CUresult;
/// `cuGraphicsMapResources`。
pub type FnCuGraphicsMapResources = unsafe extern "system" fn(
    count: u32,
    resources: *mut CUgraphicsResource,
    stream: CUstream,
) -> CUresult;
/// `cuGraphicsUnmapResources`。
pub type FnCuGraphicsUnmapResources = unsafe extern "system" fn(
    count: u32,
    resources: *mut CUgraphicsResource,
    stream: CUstream,
) -> CUresult;
/// `cuGraphicsSubResourceGetMappedArray`。
pub type FnCuGraphicsSubResourceGetMappedArray = unsafe extern "system" fn(
    array: *mut CUarray,
    resource: CUgraphicsResource,
    array_index: u32,
    mip_level: u32,
) -> CUresult;
/// `cuMemcpy2DAsync_v2`。
pub type FnCuMemcpy2DAsync =
    unsafe extern "system" fn(copy: *const CUDA_MEMCPY2D, stream: CUstream) -> CUresult;
/// `cuStreamCreate`。
pub type FnCuStreamCreate =
    unsafe extern "system" fn(stream: *mut CUstream, flags: u32) -> CUresult;
/// `cuStreamSynchronize`。
pub type FnCuStreamSynchronize = unsafe extern "system" fn(stream: CUstream) -> CUresult;
/// `cuCtxSynchronize`（等待当前上下文内所有流上的工作完成）。
pub type FnCuCtxSynchronize = unsafe extern "system" fn() -> CUresult;
/// `cuStreamDestroy_v2`。
pub type FnCuStreamDestroy = unsafe extern "system" fn(stream: CUstream) -> CUresult;
/// `cuArrayGetDescriptor_v2`（查询 `CUarray` 的宽/高/格式/通道数）。
pub type FnCuArrayGetDescriptor =
    unsafe extern "system" fn(desc: *mut CUDA_ARRAY_DESCRIPTOR, array: CUarray) -> CUresult;
