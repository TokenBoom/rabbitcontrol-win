//! AMD AMF `AMFSurface`（DX11 NV12）验证、子资源定位与拷入 `TextureRing`（仅 Windows）。
//!
//! # 官方引用计数与纹理数组语义（严格核对 AMF 头文件与官方示例）
//! 1. `QueryOutput(&mut data)` 与 `QueryInterface(IID_AMF_SURFACE)` 均交付新增引用计数，
//!    由 [`AmfPtr`] RAII 守卫接管，函数返回前立刻 `Release()` 归还解码池；
//! 2. `AMFSurface::GetPlaneAt(0)` **不增加引用计数**（见 `AMF_API_Reference.md:2577` 与
//!    `core/Surface.h:193`），返回借用指针，严禁对其调用 `Release()`，仅可在 `surface` 存活期内使用；
//! 3. `AMFPlane::GetNative()` 在 `AMF_MEMORY_DX11` 下直接返回底层 `ID3D11Texture2D*` 且**不调用 COM `AddRef`**
//!    （见 `AMF_API_Reference.md:2758-2761`、`SwapChainDXGIDecode.cpp:196-209`），必须经
//!    `ID3D11Texture2D::from_raw_borrowed` 借用，绝不接管 COM 所有权；
//! 4. 解码器默认使用 `Texture2DArray` DPB 池（`AMF_VIDEO_DECODER_SURFACE_COPY = false`），当前帧所在
//!    slice 经 `AMFSurface::GetProperty(L"TextureArrayIndex", &var)` 读取（见 `SwapChainDXGIDecode.cpp:388-390`）；
//!    仅单张纹理（`ArraySize == 1`）允许缺省为 slice 0，`ArraySize > 1` 缺失该属性或越界一律 fail-fast
//!    上报 `Fatal(Unsupported)` 让工厂降级 MF；
//! 5. 拷贝时通过 `AMFContext::LockDX11()` / `UnlockDX11()`（对齐官方 `AMFContext::AMFDX11Locker`）保护共享
//!    `ID3D11DeviceContext`，并以 `D3D11_BOX`（来自 `AMFPlane::GetOffsetX/Y/Width/Height`，对齐
//!    `VideoPresenterDX11.cpp:210-240`）执行 `CopySubresourceRegion`，兼容任意非零偏移与子资源 slice。

#![allow(unsafe_code)]

use std::ffi::c_void;

use rc_d3d11::TextureRing;
use rc_types::Error;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Resource, ID3D11Texture2D, D3D11_BOX, D3D11_TEXTURE2D_DESC,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;

use crate::abi_dec::*;
use crate::error::{is_device_fatal_code, status_name, AmfDecError};
use crate::loader::{self, AmfContextGuard, AmfPtr};
use crate::state_machine::{resolve_subresource, visible_crop_box};

/// 表面提取与拷环错误分级。
pub(crate) enum CopySurfaceError {
    /// 致命错误（设备丢失 / 不支持的格式或内存类型 / 纹理环分配失败）：必须向上层返回 `Err`。
    Fatal(Error),
    /// 可经关键帧恢复的帧/参数级错误：走 `Flush` + `NeedKeyframe`。
    Stream(String),
}

/// 将 `QueryOutput` 返回的 `AMFData` 转为 `AMFSurface`，校验格式/内存类型/子资源边界并零拷贝进
/// `TextureRing`，完成后立即释放 `AMFSurface` 与 `AMFData` 归还 AMF 表面池。
pub(crate) fn copy_output_to_ring(
    data: AmfPtr,
    ctx: &AmfContextGuard,
    ring: &mut TextureRing,
) -> Result<(ID3D11Texture2D, u32, u32), CopySurfaceError> {
    let surface = query_surface(&data)?;

    // 1. 校验表面格式（NV12）与内存类型（DX11）
    // SAFETY: `surface.as_raw()` 为刚经 `QueryInterface(IID_AMF_SURFACE)` 验证的有效 `AMFSurface*`。
    let (fmt, mem_type, planes_count) = unsafe {
        let get_fmt: FnSurfaceGetFormat = vtbl_fn(surface.as_raw(), VTBL_SURFACE_GET_FORMAT);
        let get_mem: FnDataGetMemoryType = vtbl_fn(surface.as_raw(), VTBL_DATA_GET_MEMORY_TYPE);
        let get_cnt: FnSurfaceGetPlanesCount =
            vtbl_fn(surface.as_raw(), VTBL_SURFACE_GET_PLANES_COUNT);
        (
            get_fmt(surface.as_raw()),
            get_mem(surface.as_raw()),
            get_cnt(surface.as_raw()),
        )
    };
    if fmt != AMF_SURFACE_NV12 {
        return Err(CopySurfaceError::Fatal(
            AmfDecError::Unsupported(format!(
                "AMFSurface 输出格式为 {fmt}，仅支持 AMF_SURFACE_NV12 ({AMF_SURFACE_NV12})"
            ))
            .into(),
        ));
    }
    if mem_type != AMF_MEMORY_DX11 {
        return Err(CopySurfaceError::Fatal(
            AmfDecError::Unsupported(format!(
                "AMFSurface 内存类型为 {mem_type}，仅支持 AMF_MEMORY_DX11 ({AMF_MEMORY_DX11})"
            ))
            .into(),
        ));
    }
    if planes_count == 0 {
        return Err(CopySurfaceError::Stream(
            "AMFSurface GetPlanesCount() == 0".into(),
        ));
    }

    // 2. 读取 `TextureArrayIndex` 属性（仅 `ArraySize == 1` 缺失时默认 slice 0；
    //    `ArraySize > 1` 缺失、负值或越界均在下方 `resolve_subresource` fail-fast 报错）
    let raw_array_index = read_texture_array_index(&surface);

    // 3. 获取 plane 0（借用指针，绝不调用 Release）并读取几何信息与原生 `ID3D11Texture2D*`
    // SAFETY: `surface` 在本函数内保持存活，`planes_count >= 1`，`GetPlaneAt(0)` 返回借用 `AMFPlane*`。
    let plane = unsafe {
        let get_plane: FnSurfaceGetPlaneAt = vtbl_fn(surface.as_raw(), VTBL_SURFACE_GET_PLANE_AT);
        get_plane(surface.as_raw(), 0)
    };
    if plane.is_null() {
        return Err(CopySurfaceError::Stream(
            "AMFSurface::GetPlaneAt(0) 返回空指针".into(),
        ));
    }

    // SAFETY: `plane` 非空且归存活的 `surface` 所有，各槽位经 `abi_dec` 静态布局断言核对。
    let (raw_tex, offset_x, offset_y, plane_w, plane_h) = unsafe {
        let get_native: FnPlaneGetNative = vtbl_fn(plane, VTBL_PLANE_GET_NATIVE);
        let get_ox: FnPlaneGetI32 = vtbl_fn(plane, VTBL_PLANE_GET_OFFSET_X);
        let get_oy: FnPlaneGetI32 = vtbl_fn(plane, VTBL_PLANE_GET_OFFSET_Y);
        let get_w: FnPlaneGetI32 = vtbl_fn(plane, VTBL_PLANE_GET_WIDTH);
        let get_h: FnPlaneGetI32 = vtbl_fn(plane, VTBL_PLANE_GET_HEIGHT);
        (
            get_native(plane),
            get_ox(plane),
            get_oy(plane),
            get_w(plane),
            get_h(plane),
        )
    };
    if raw_tex.is_null() {
        return Err(CopySurfaceError::Stream(
            "AMFPlane::GetNative() 返回空 ID3D11Texture2D 指针".into(),
        ));
    }

    // SAFETY: `AMF_MEMORY_DX11` 下 `AMFPlane::GetNative()` 返回未增 COM 引用计数的 `ID3D11Texture2D*`；
    // `from_raw_borrowed` 仅借用且离开作用域不调用 COM `Release()`；`surface` 在拷贝完成前保持存活。
    let Some(texture) = (unsafe { ID3D11Texture2D::from_raw_borrowed(&raw_tex) }) else {
        return Err(CopySurfaceError::Stream(
            "AMFPlane::GetNative() 借用 ID3D11Texture2D 失败".into(),
        ));
    };

    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `texture` 为有效借用的 `ID3D11Texture2D`。
    unsafe { texture.GetDesc(&mut desc) };
    if desc.Format != DXGI_FORMAT_NV12 {
        return Err(CopySurfaceError::Fatal(
            AmfDecError::Unsupported(format!(
                "AMF DX11 输出纹理格式为 {:?}，仅支持 DXGI_FORMAT_NV12",
                desc.Format
            ))
            .into(),
        ));
    }

    // 纹理数组缺 `TextureArrayIndex` 或子资源越界一律 fail-fast（Fatal/Unsupported），
    // 让上层明确降级 MF，避免在错误 slice 上反复 `NeedKeyframe` 死循环。
    let subresource = resolve_subresource(raw_array_index, desc.ArraySize, desc.MipLevels)
        .map_err(|msg| CopySurfaceError::Fatal(AmfDecError::Unsupported(msg).into()))?;
    let crop = visible_crop_box(
        offset_x,
        offset_y,
        plane_w,
        plane_h,
        desc.Width,
        desc.Height,
    )
    .map_err(CopySurfaceError::Stream)?;

    // 4. 在不持有 AMF DX11 锁的前提下准备目标环纹理，再短临界区 `LockDX11` 执行 GPU 内拷贝
    let target = ring
        .next_target(crop.width, crop.height)
        .map_err(|e| CopySurfaceError::Fatal(Error::Decoder(format!("AMF 纹理环分配失败：{e}"))))?;

    let src_res: ID3D11Resource = texture.cast().map_err(|e| {
        CopySurfaceError::Fatal(Error::Decoder(format!("AMF 源纹理转资源失败：{e}")))
    })?;
    let dst_res: ID3D11Resource = target.cast().map_err(|e| {
        CopySurfaceError::Fatal(Error::Decoder(format!("AMF 环纹理转资源失败：{e}")))
    })?;

    let dx_lock = ctx.lock_dx11().map_err(|e| {
        if e.is_device_fatal() {
            CopySurfaceError::Fatal(e.into())
        } else {
            CopySurfaceError::Stream(e.to_string())
        }
    })?;

    // SAFETY: `src_res`（归存活 `surface`）与 `dst_res`（归 `ring`）均属同一共享 `ID3D11Device`；
    // `subresource` 与 `crop` 均已校验严格在 `desc` 边界内且四边偶数对齐（满足 NV12 约束）；
    // `dx_lock` 与 `SharedDevice` 多线程保护共同序列化即时上下文访问。
    unsafe {
        ring.shared().context().CopySubresourceRegion(
            Some(&dst_res),
            0,
            0,
            0,
            0,
            Some(&src_res),
            subresource,
            Some(&D3D11_BOX {
                left: crop.left,
                top: crop.top,
                front: 0,
                right: crop.left + crop.width,
                bottom: crop.top + crop.height,
                back: 1,
            }),
        );
    }

    // 显式立即解锁并释放全部 COM 资源借用/转换引用，再释放 AMF 表面与数据对象，
    // 确保归还 `AMFSurface` 至解码池时不再持有任何额外 COM 引用。
    drop(dx_lock);
    drop(src_res);
    drop(dst_res);
    drop(surface);
    drop(data);

    Ok((target, crop.width, crop.height))
}

fn query_surface(data: &AmfPtr) -> Result<AmfPtr, CopySurfaceError> {
    let mut raw_surface: *mut c_void = std::ptr::null_mut();
    // SAFETY: `data.as_raw()` 为有效 `AMFData*`（继承 `AMFInterface`，槽 2 为 `QueryInterface`）。
    let st = unsafe {
        let qi: FnQueryInterface = vtbl_fn(data.as_raw(), VTBL_IFACE_QUERY_INTERFACE);
        qi(data.as_raw(), &IID_AMF_SURFACE, &mut raw_surface)
    };
    if st != AMF_OK {
        if is_device_fatal_code(st) {
            return Err(CopySurfaceError::Fatal(
                AmfDecError::Amf {
                    call: "AMFData::QueryInterface(AMFSurface)",
                    code: st,
                }
                .into(),
            ));
        }
        return Err(CopySurfaceError::Stream(format!(
            "AMFData::QueryInterface(AMFSurface) 失败：{} ({st})",
            status_name(st)
        )));
    }
    // SAFETY: `QueryInterface` 返回 `AMF_OK` 时已将引用计数 +1（`AMF_API_Reference.md:260`）。
    unsafe { AmfPtr::from_raw(raw_surface.cast::<AMFObject>()) }.ok_or_else(|| {
        CopySurfaceError::Stream("AMFData::QueryInterface(AMFSurface) 返回空指针".into())
    })
}

fn read_texture_array_index(surface: &AmfPtr) -> Option<i64> {
    // SAFETY: `surface.as_raw()` 为有效 `AMFSurface*`（继承 `AMFPropertyStorage`），内部读完即清理 Variant。
    unsafe { loader::get_i64_property(surface.as_raw(), AMF_SURFACE_TEXTURE_ARRAY_INDEX_W) }
}
