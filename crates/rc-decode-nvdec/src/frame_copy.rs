//! 把 cuvid 输出表面拷进已（惰性）注册的 D3D11 NV12 环纹理。

#![allow(unsafe_code)]

use std::ptr;
use std::sync::Mutex;

use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

use crate::abi::*;
use crate::cuda_util::{
    lock, memcpy_to_array, query_array_shape, register_texture, CbError, Regs, UnmapResource,
};
use crate::error::{check, NvdecError};
use crate::interop::{plan_copies, ArrayShape, DstArray, SourceLayout};
use crate::loader::NvdecLib;

/// 把 `dptr` 指向的 cuvid NV12 表面拷进已（惰性）注册的环纹理，并在交出前 `cuStreamSynchronize`。
pub(crate) fn copy_into_texture(
    lib: &'static NvdecLib,
    stream: CUstream,
    regs_arc: &Mutex<Regs>,
    target: &ID3D11Texture2D,
    dptr: u64,
    src: &SourceLayout,
) -> std::result::Result<(), CbError> {
    let mut regs = lock(regs_arc);
    // 环纹理在首次建环或重建后才出现新指针：按指针惰性注册（重建前钩子已注销旧的全部句柄）。
    let key = target.as_raw() as usize;
    let reg = regs
        .handles
        .get_or_insert_with(key, || register_texture(lib, target))
        .map_err(CbError::Fatal)?;
    let mut res = reg.res;

    // SAFETY: `res` 是有效的已注册资源；上下文已 push；`stream` 有效。
    check("cuGraphicsMapResources", unsafe {
        (lib.cuda.cu_graphics_map_resources)(1, &mut res, stream)
    })
    .map_err(CbError::Fatal)?;
    let _unmap = UnmapResource { lib, res, stream };
    // 映射之后的任何失败都可能留下仍在读源表面的异步 memcpy：先 best-effort 同步，
    // 再让守卫解映射（`_unmap` 在本函数返回时才 drop，晚于下面的同步）。
    let result = (|| -> std::result::Result<(), CbError> {
        let mut arr0: CUarray = ptr::null_mut();
        // SAFETY: 资源已映射；`arr0` 为有效输出槽。
        check("cuGraphicsSubResourceGetMappedArray", unsafe {
            (lib.cuda.cu_graphics_sub_resource_get_mapped_array)(&mut arr0, res, 0, 0)
        })
        .map_err(CbError::Fatal)?;

        let shape = match reg.shape {
            Some(s) => s,
            None => {
                let s = query_array_shape(lib, res, arr0, src.width, src.height)
                    .map_err(|m| CbError::Fatal(NvdecError::Unsupported(m)))?;
                reg.shape = Some(s);
                s
            }
        };
        let arr1 = if shape == ArrayShape::Planar {
            let mut a: CUarray = ptr::null_mut();
            // SAFETY: 资源已映射；`a` 为有效输出槽。
            check("cuGraphicsSubResourceGetMappedArray(UV)", unsafe {
                (lib.cuda.cu_graphics_sub_resource_get_mapped_array)(&mut a, res, 1, 0)
            })
            .map_err(CbError::Fatal)?;
            a
        } else {
            ptr::null_mut()
        };

        let ops = plan_copies(shape, src).map_err(|m| CbError::Fatal(NvdecError::Other(m)))?;
        for op in &ops {
            let array = match op.dst {
                DstArray::Index0 => arr0,
                DstArray::Index1 => arr1,
            };
            memcpy_to_array(lib, stream, dptr, src.pitch, op, array).map_err(CbError::Fatal)?;
        }
        // 交出纹理前必须等拷贝完成：渲染线程随后会直接采样这张纹理。
        // SAFETY: `stream` 有效。
        check("cuStreamSynchronize", unsafe {
            (lib.cuda.cu_stream_synchronize)(stream)
        })
        .map_err(CbError::Fatal)?;
        Ok(())
    })();
    if result.is_err() {
        // SAFETY: `stream` 有效；仅尽力而为，返回码忽略。
        let _ = unsafe { (lib.cuda.cu_stream_synchronize)(stream) };
    }
    result
}
