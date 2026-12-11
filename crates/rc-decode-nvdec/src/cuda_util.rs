//! NVDEC 解码器的 FFI 辅助：RAII 守卫（上下文 push/pop、映射/解映射）、环纹理注册表、
//! CUarray 形状查询与 2D 拷贝。全部要求调用方已把本解码器的 CUDA 上下文设为当前。

#![allow(unsafe_code)]

use std::ptr;
use std::sync::{Mutex, MutexGuard};

use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{ID3D11Resource, ID3D11Texture2D};

use crate::abi::*;
use crate::error::{check, is_device_fatal, NvdecError};
use crate::interop::{classify_chroma, classify_first, ArrayDesc, ArrayShape, CopyOp, FirstArray};
use crate::loader::NvdecLib;
use crate::output_queue::KeyedHandles;

/// 回调里发生的错误（首个错误胜出）。
#[derive(Debug)]
pub(crate) enum CbError {
    /// 这一包码流有问题（参考链断裂 / 缺序列头）：回 `NeedKeyframe`。
    Stream(String),
    /// 不可恢复：设备/上下文/不支持的格式：回 `Err`，由工厂重建或降级。
    Fatal(NvdecError),
}

/// 已注册的环纹理。
pub(crate) struct Reg {
    pub(crate) res: CUgraphicsResource,
    /// 首次拷贝时查询得到的目的数组形状。
    pub(crate) shape: Option<ArrayShape>,
}

/// 注册表：环纹理指针 → `CUgraphicsResource`。
pub(crate) struct Regs {
    pub(crate) lib: &'static NvdecLib,
    pub(crate) handles: KeyedHandles<Reg>,
}

// SAFETY: `CUgraphicsResource` 仅是不透明句柄；它只在持有对应 CUDA 上下文（push）的线程上被使用，
// 且整个注册表被 `Mutex` 串行化。重建钩子（要求 `Send`）与解码线程不会并发访问。
unsafe impl Send for Regs {}

impl Regs {
    /// 丢弃全部句柄但**不**调用 CUDA（上下文不可用时用；资源随上下文销毁回收）。
    pub(crate) fn forget_all(&mut self) {
        drop(self.handles.drain());
    }

    /// 注销全部已注册资源。调用前必须已把本解码器的上下文设为当前。
    pub(crate) fn unregister_all(&mut self) {
        for reg in self.handles.drain() {
            // SAFETY: `reg.res` 由 `cuGraphicsD3D11RegisterResource` 成功返回且从未注销过
            // （`drain` 保证每个句柄只出现一次）；调用方已 push 上下文。
            let code = unsafe { (self.lib.cuda.cu_graphics_unregister_resource)(reg.res) };
            if code != CUDA_SUCCESS {
                tracing::warn!(
                    "NVDEC：cuGraphicsUnregisterResource 返回 {}",
                    crate::error::cuda_result_name(code)
                );
            }
        }
    }
}

/// 取注册表锁。
///
/// 为何保留 `Mutex`：`TextureRing::set_before_rebuild` 要求钩子 `Send + 'static`，注册表必须同时被
/// 钩子（环重建时）与解码路径持有，只能走 `Arc` 共享；改成 `UnsafeCell` 需要对 `Arc<..>` 做
/// `unsafe impl Sync`，收益只是省掉一次**无竞争**的 futex-free 互斥（约数十 ns/帧），不值得引入新的 unsafe。
/// 不变量：锁只在持有 CUDA 上下文的解码线程上取；**不嵌套**（钩子在 `next_target` 内触发，
/// 而 `copy_into_texture` 在 `next_target` 返回之后才取锁）；**不跨 FFI 持有之外的阻塞调用**
/// （持锁期间只有 CUDA 同步调用，没有等待其它线程的操作），故不会死锁、不会竞争。
pub(crate) fn lock(regs: &Mutex<Regs>) -> MutexGuard<'_, Regs> {
    regs.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn fatal_or_stream(e: NvdecError, code: i32) -> CbError {
    if is_device_fatal(code) {
        CbError::Fatal(e)
    } else {
        CbError::Stream(e.to_string())
    }
}

pub(crate) fn register_texture(
    lib: &NvdecLib,
    texture: &ID3D11Texture2D,
) -> std::result::Result<Reg, NvdecError> {
    let resource: ID3D11Resource = texture
        .cast()
        .map_err(|e| NvdecError::Other(format!("纹理转 ID3D11Resource 失败：{e}")))?;
    let mut res: CUgraphicsResource = ptr::null_mut();
    // SAFETY: `resource` 存活，其裸指针在调用期间有效；纹理由共享设备创建且 misc flags 为 0
    // （无 shared/keyed-mutex）；上下文已 push。注册句柄由 `Regs` 持有直到注销。
    check("cuGraphicsD3D11RegisterResource", unsafe {
        (lib.cuda.cu_graphics_d3d11_register_resource)(
            &mut res,
            resource.as_raw(),
            CU_GRAPHICS_REGISTER_FLAGS_NONE,
        )
    })?;
    Ok(Reg { res, shape: None })
}

/// 查询并分类 D3D11 NV12 纹理映射出的 `CUarray` 形状；描述符以 info 日志输出（真机高风险点）。
pub(crate) fn query_array_shape(
    lib: &NvdecLib,
    res: CUgraphicsResource,
    arr0: CUarray,
    w: u32,
    h: u32,
) -> std::result::Result<ArrayShape, String> {
    let d0 = describe(lib, arr0).map_err(|e| e.to_string())?;
    tracing::info!("NVDEC：D3D11 NV12 纹理 {w}x{h} 映射的 CUarray[0] 描述符 = {d0:?}");
    match classify_first(&d0, w, h)? {
        FirstArray::Tall => {
            tracing::info!("NVDEC：目的数组形状 = 单个 H*3/2 高数组（SingleTall）");
            Ok(ArrayShape::SingleTall)
        }
        FirstArray::NeedChroma => {
            let mut a1: CUarray = ptr::null_mut();
            // SAFETY: 调用方已映射 `res`；`a1` 为有效输出槽。
            check("cuGraphicsSubResourceGetMappedArray(UV)", unsafe {
                (lib.cuda.cu_graphics_sub_resource_get_mapped_array)(&mut a1, res, 1, 0)
            })
            .map_err(|e| format!("数组 0 为纯 Y 平面，但取 UV 平面数组失败：{e}"))?;
            let d1 = describe(lib, a1).map_err(|e| e.to_string())?;
            tracing::info!("NVDEC：D3D11 NV12 纹理映射的 CUarray[1] 描述符 = {d1:?}");
            let shape = classify_chroma(&d1, w, h)?;
            tracing::info!("NVDEC：目的数组形状 = Y/UV 分平面（Planar）");
            Ok(shape)
        }
    }
}

pub(crate) fn describe(
    lib: &NvdecLib,
    array: CUarray,
) -> std::result::Result<ArrayDesc, NvdecError> {
    let mut d = CUDA_ARRAY_DESCRIPTOR::default();
    // SAFETY: `array` 是当前已映射资源上取得的有效数组；`d` 为有效输出槽。
    check("cuArrayGetDescriptor_v2", unsafe {
        (lib.cuda.cu_array_get_descriptor)(&mut d, array)
    })?;
    Ok(ArrayDesc {
        width: d.Width,
        height: d.Height,
        format: d.Format,
        channels: d.NumChannels,
    })
}

pub(crate) fn memcpy_to_array(
    lib: &NvdecLib,
    stream: CUstream,
    dptr: u64,
    pitch: usize,
    op: &CopyOp,
    array: CUarray,
) -> std::result::Result<(), NvdecError> {
    let copy = CUDA_MEMCPY2D {
        srcMemoryType: CU_MEMORYTYPE_DEVICE,
        srcDevice: dptr + op.src_offset,
        srcPitch: pitch,
        dstMemoryType: CU_MEMORYTYPE_ARRAY,
        dstArray: array,
        dstY: op.dst_y,
        WidthInBytes: op.width_bytes,
        Height: op.rows,
        ..Default::default()
    };
    // SAFETY: 源为 cuvid 已映射的设备内存（`plan_copies` 已校验可见区域落在表面内）；
    // 目的为当前已映射资源的有效 `CUarray`；`copy` 在调用期间存活（异步拷贝入参在调用返回时已被驱动读取）。
    check("cuMemcpy2DAsync_v2", unsafe {
        (lib.cuda.cu_memcpy_2d_async)(&copy, stream)
    })
}

/// `cuvidMapVideoFrame64` 的配对解映射守卫。
pub(crate) struct MappedFrame {
    pub(crate) lib: &'static NvdecLib,
    pub(crate) decoder: CUvideodecoder,
    pub(crate) dptr: u64,
}

impl Drop for MappedFrame {
    fn drop(&mut self) {
        // SAFETY: 与 `copy_frame` 里成功的 map 配对；`decoder` 此时仍存活（回调内同步使用）。
        let code = unsafe { (self.lib.cuvid.unmap_video_frame64)(self.decoder, self.dptr) };
        if code != CUDA_SUCCESS {
            tracing::warn!(
                "NVDEC：cuvidUnmapVideoFrame64 返回 {}",
                crate::error::cuda_result_name(code)
            );
        }
    }
}

/// `cuGraphicsMapResources` 的配对解映射守卫。
pub(crate) struct UnmapResource {
    pub(crate) lib: &'static NvdecLib,
    pub(crate) res: CUgraphicsResource,
    pub(crate) stream: CUstream,
}

impl Drop for UnmapResource {
    fn drop(&mut self) {
        // SAFETY: 与成功的 `cuGraphicsMapResources` 配对；`res`/`stream` 仍有效。
        let code =
            unsafe { (self.lib.cuda.cu_graphics_unmap_resources)(1, &mut self.res, self.stream) };
        if code != CUDA_SUCCESS {
            tracing::warn!(
                "NVDEC：cuGraphicsUnmapResources 返回 {}",
                crate::error::cuda_result_name(code)
            );
        }
    }
}

/// `cuCtxPushCurrent` / `cuCtxPopCurrent` RAII 守卫。
pub(crate) struct CtxGuard {
    pub(crate) lib: &'static NvdecLib,
}

impl CtxGuard {
    pub(crate) fn push(
        lib: &'static NvdecLib,
        ctx: CUcontext,
    ) -> std::result::Result<Self, NvdecError> {
        // SAFETY: `ctx` 是本解码器创建且尚未销毁的上下文。
        check("cuCtxPushCurrent_v2", unsafe {
            (lib.cuda.cu_ctx_push_current)(ctx)
        })?;
        Ok(Self { lib })
    }
}

impl Drop for CtxGuard {
    fn drop(&mut self) {
        let mut popped: CUcontext = ptr::null_mut();
        // SAFETY: 与 `push` 成功的一次 push 配对；`popped` 为有效输出槽。
        let code = unsafe { (self.lib.cuda.cu_ctx_pop_current)(&mut popped) };
        if code != CUDA_SUCCESS {
            tracing::warn!(
                "NVDEC：cuCtxPopCurrent_v2 返回 {}",
                crate::error::cuda_result_name(code)
            );
        }
    }
}
