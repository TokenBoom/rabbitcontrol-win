//! 把 cuvid 输出表面拷进已（惰性）注册的 D3D11 Y/UV 分平面环纹理。

#![allow(unsafe_code)]

use std::ptr;
use std::sync::Mutex;

use rc_d3d11::PlanarPair;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

use crate::abi::*;
use crate::cuda_util::{
    lock, memcpy_to_array, register_texture, verify_plane_array, CbError, Reg, Regs, UnmapResource,
};
use crate::error::{check, NvdecError};
use crate::interop::{plan_copies, CopyOp, Plane, SourceLayout};
use crate::loader::NvdecLib;

/// 把 `dptr` 指向的 cuvid NV12 表面拷进环里的一对 Y/UV 纹理（Y 一次 + UV 一次），
/// 并在交出前 `cuStreamSynchronize`。
pub(crate) fn copy_into_pair(
    lib: &'static NvdecLib,
    stream: CUstream,
    regs_arc: &Mutex<Regs>,
    target: &PlanarPair,
    dptr: u64,
    src: &SourceLayout,
) -> std::result::Result<(), CbError> {
    let ops = plan_copies(src).map_err(|m| CbError::Fatal(NvdecError::Other(m)))?;
    let mut regs = lock(regs_arc);
    let result = (|| {
        for op in &ops {
            let texture = match op.plane {
                Plane::Y => &target.y,
                Plane::Uv => &target.uv,
            };
            copy_plane(lib, stream, &mut regs, texture, dptr, src, op)?;
        }
        // 交出纹理前必须等拷贝完成：渲染线程随后会直接采样这对纹理。
        // SAFETY: `stream` 有效；调用方已 push 本解码器的上下文。
        check("cuStreamSynchronize", unsafe {
            (lib.cuda.cu_stream_synchronize)(stream)
        })
        .map_err(CbError::Fatal)
    })();
    if result.is_err() {
        // 前一平面的异步 memcpy 可能仍在读源表面：尽力同步，之后调用方才会解映射 cuvid 帧。
        // SAFETY: `stream` 有效；仅尽力而为，返回码忽略。
        let _ = unsafe { (lib.cuda.cu_stream_synchronize)(stream) };
    }
    result
}

/// 拷贝一个平面：按纹理指针惰性注册 → 映射 → 首次校验描述符 → `cuMemcpy2DAsync` → 解映射（守卫）。
fn copy_plane(
    lib: &'static NvdecLib,
    stream: CUstream,
    regs: &mut Regs,
    texture: &ID3D11Texture2D,
    dptr: u64,
    src: &SourceLayout,
    op: &CopyOp,
) -> std::result::Result<(), CbError> {
    // 环纹理在首次建环或重建后才出现新指针：按指针惰性注册（重建前钩子已注销旧的全部句柄）。
    let key = texture.as_raw() as usize;
    let reg: &mut Reg = regs
        .handles
        .get_or_insert_with(key, || register_texture(lib, texture))
        .map_err(CbError::Fatal)?;
    let mut res = reg.res;

    // SAFETY: `res` 是有效的已注册资源；上下文已 push；`stream` 有效。
    check("cuGraphicsMapResources", unsafe {
        (lib.cuda.cu_graphics_map_resources)(1, &mut res, stream)
    })
    .map_err(CbError::Fatal)?;
    let _unmap = UnmapResource { lib, res, stream };

    let mut arr: CUarray = ptr::null_mut();
    // SAFETY: 资源已映射；`arr` 为有效输出槽。
    check("cuGraphicsSubResourceGetMappedArray", unsafe {
        (lib.cuda.cu_graphics_sub_resource_get_mapped_array)(&mut arr, res, 0, 0)
    })
    .map_err(CbError::Fatal)?;
    if !reg.verified {
        verify_plane_array(lib, arr, op.plane, src.width, src.height).map_err(CbError::Fatal)?;
        reg.verified = true;
    }
    memcpy_to_array(lib, stream, dptr, src.pitch, op, arr).map_err(CbError::Fatal)?;
    Ok(())
}
