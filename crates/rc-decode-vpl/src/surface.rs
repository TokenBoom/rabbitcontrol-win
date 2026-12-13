//! oneVPL 2.x 内部表面 RAII 守卫与 D3D11 纹理零拷贝提取（仅 Windows）。
//!
//! # 表面引用计数语义（官方 oneVPL 规范依据）
//! - `intel/libvpl` `api/vpl/mfxvideo.h`（`MFXVideoDECODE_DecodeFrameAsync`）：
//!   `Starting from API 2.0 it is possible to pass NULL instead of surface_work. In such case runtime will allocate output frames internally.`
//! - `intel/libvpl` `api/vpl/mfxmemory.h`（`MFXMemory_GetSurfaceForDecode`）：
//!   `@note Newly developed applications should prefer direct usage of DecodeFrameAsync with internal allocation.`
//! - `intel/libvpl` `examples/api2x/hello-decode/src/hello-decode.cpp`、
//!   `examples/api2x/hello-sharing-dx11/src/hello-sharing-dx11-export.cpp` 及
//!   `doc/spec/source/programming_guide/VPL_prg_decoding.rst`（`prg_decoding1` vs `prg_decoding6`）：
//!   1. 当 `DecodeFrameAsync(session, bs, NULL, &surface_out, &syncp)` 传入 `surface_work = NULL` 时，
//!      运行时从内部表面池自动分配并返回一份已持引用的 `surface_out`；应用只需在同步并拷贝完
//!      `surface_out` 后调用一次 `surface_out->FrameInterface->Release(surface_out)` 归还到内部池。
//!   2. （对比：若先调用 `MFXMemory_GetSurfaceForDecode` 取 `surface_work` 再传入 `DecodeFrameAsync`，
//!      `DecodeFrameAsync` 会对 `surface_work` 额外 `AddRef`，应用必须在 `DecodeFrameAsync` 返回后
//!      释放 `surface_work`，并在 `SyncOperation` 后再释放 `surface_out`——两次成对释放。）
//!
//! 本解码器采用推荐的 `surface_work = NULL` 内部分配路径，并用 [`OwnedSurface`] 在每次
//! `DecodeFrameAsync` 返回后立刻接管非空 `surface_out`，保证任意成功/超时/错误分支都不会泄漏或重复释放。
//!
//! # `GetNativeHandle` 返回类型依据（`MFX_RESOURCE_DX11_TEXTURE`）
//! - `intel/libvpl` `api/vpl/mfxcommon.h`（`mfxResourceType` 枚举定义）：
//!   `MFX_RESOURCE_DX11_TEXTURE = 5, /*!< Pointer to ID3D11Texture2D. */`
//!   ——明确是直接指向 `ID3D11Texture2D` 的指针，**不是**旧版外部 `mfxFrameAllocator::GetHDL`
//!   所使用的 `mfxHDLPair*`（`mfxSurfaceD3D11Tex2D` 同样只有单个 `texture2D` 指针而无子资源下标，
//!   oneVPL 2.x 内部分配器为每张表面分配独立 `ID3D11Texture2D`，subresource 为 0）。
//! - `intel/libvpl` `api/vpl/mfxstructures.h`（`mfxFrameSurfaceInterface::GetNativeHandle`）：
//!   `The handle is returned *as-is*, meaning that the reference counter of base resources is not incremented.`
//!   `User must not destroy the native resource or assume that the resource will be alive after mfxFrameSurfaceInterface::Release.`
//!   因此必须使用 `ID3D11Texture2D::from_raw_borrowed` 仅借用 COM 指针（不接管所有权、Drop 时绝不调用
//!   COM `Release()`），且拷贝必须在 [`OwnedSurface`] 存活期内完成。

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::ptr::NonNull;

use rc_d3d11::TextureRing;
use rc_types::Error;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{ID3D11Texture2D, D3D11_TEXTURE2D_DESC};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;

use crate::abi_dec::*;
use crate::error::{check, is_device_fatal_status, status_name, VplDecError};
use crate::state_machine::visible_size;

/// oneVPL 2.x 内部分配输出表面的 RAII 守卫：Drop 时调用 `FrameInterface->Release(surface)`。
pub(crate) struct OwnedSurface {
    raw: NonNull<mfxFrameSurface1>,
}

impl OwnedSurface {
    /// 接管 oneVPL 返回的非空表面指针；空指针返回 `None`。
    ///
    /// # Safety
    /// 若 `ptr` 非空，必须是由 oneVPL 2.x 内部分配（`DecodeFrameAsync` 或 `MFXMemory_GetSurfaceForDecode`）
    /// 返回且当前调用方独占一份引用的有效 `mfxFrameSurface1*`。
    pub(crate) unsafe fn from_raw(ptr: *mut mfxFrameSurface1) -> Option<Self> {
        NonNull::new(ptr).map(|raw| Self { raw })
    }

    /// 读取表面的 `mfxFrameInfo`。
    pub(crate) fn frame_info(&self) -> mfxFrameInfo {
        // SAFETY: `self.raw` 在本守卫存活期内指向有效的 `mfxFrameSurface1`。
        unsafe { (*self.raw.as_ptr()).Info }
    }

    /// 调用 `FrameInterface->GetNativeHandle` 取得 `(resource, resource_type)`。
    pub(crate) fn native_handle(&self) -> Result<(mfxHDL, mfxResourceType), VplDecError> {
        let surf = self.raw.as_ptr();
        // SAFETY: `surf` 指向有效的 `mfxFrameSurface1`。
        let iface = unsafe { frame_interface_of(&*surf) };
        if iface.is_null() {
            return Err(VplDecError::Vpl {
                call: "FrameInterface",
                status: MFX_ERR_NULL_PTR,
            });
        }
        // SAFETY: `iface` 非空且由 oneVPL 维护，有效期与表面一致。
        let Some(get_native) = (unsafe { (*iface).GetNativeHandle }) else {
            return Err(VplDecError::Unsupported(
                "mfxFrameSurfaceInterface::GetNativeHandle 为空".into(),
            ));
        };
        let mut resource: mfxHDL = std::ptr::null_mut();
        let mut res_type: mfxResourceType = 0;
        // SAFETY: `surf` 有效，`resource` / `res_type` 为有效输出槽。
        let st = unsafe { get_native(surf, &mut resource, &mut res_type) };
        check("FrameInterface::GetNativeHandle", st)?;
        if resource.is_null() {
            return Err(VplDecError::Vpl {
                call: "FrameInterface::GetNativeHandle",
                status: MFX_ERR_NULL_PTR,
            });
        }
        Ok((resource, res_type))
    }
}

impl Drop for OwnedSurface {
    fn drop(&mut self) {
        let surf = self.raw.as_ptr();
        // SAFETY: `surf` 由 oneVPL 分配且仅在此归还本守卫持有的那一份引用；不 panic。
        unsafe {
            let iface = frame_interface_of(&*surf);
            if !iface.is_null() {
                if let Some(release) = (*iface).Release {
                    let st = release(surf);
                    if st != MFX_ERR_NONE {
                        tracing::warn!(
                            "oneVPL：FrameInterface::Release 返回 {} ({st})",
                            status_name(st)
                        );
                    }
                }
            }
        }
    }
}

/// 表面提取与拷环错误分级。
pub(crate) enum CopySurfaceError {
    /// 致命错误（设备丢失 / 不支持的资源类型 / 纹理环分配失败）：必须向上层返回 `Err`。
    Fatal(Error),
    /// 可经关键帧恢复的帧/参数级错误：走 `fail_state` + `NeedKeyframe`。
    Stream(String),
}

/// 从已同步完成的 `surface` 取出 `ID3D11Texture2D` 并零拷贝进 `TextureRing`。
///
/// 返回 `(环纹理强引用, visible_w, visible_h)`；调用方随后即可立即释放 `surface`。
pub(crate) fn copy_surface_to_ring(
    surface: &OwnedSurface,
    ring: &mut TextureRing,
) -> Result<(ID3D11Texture2D, u32, u32), CopySurfaceError> {
    let (resource, res_type) = surface.native_handle().map_err(|e| match e {
        VplDecError::Vpl { status, .. } if is_device_fatal_status(status) => {
            CopySurfaceError::Fatal(e.into())
        }
        VplDecError::Unsupported(_) => CopySurfaceError::Fatal(e.into()),
        other => CopySurfaceError::Stream(other.to_string()),
    })?;

    if res_type != MFX_RESOURCE_DX11_TEXTURE {
        return Err(CopySurfaceError::Fatal(
            VplDecError::Unsupported(format!(
                "GetNativeHandle 返回非 D3D11 纹理类型：{res_type}（期望 MFX_RESOURCE_DX11_TEXTURE={MFX_RESOURCE_DX11_TEXTURE}）"
            ))
            .into(),
        ));
    }

    let raw: *mut c_void = resource;
    // SAFETY: 见模块文档“GetNativeHandle 返回类型依据”：`MFX_RESOURCE_DX11_TEXTURE` 直接返回
    // `ID3D11Texture2D*` 且不增 COM 引用计数；`from_raw_borrowed` 仅借用，不接管所有权、
    // 离开作用域不调用 COM `Release()`；`surface`（`OwnedSurface`）在本函数内保持存活，
    // 保证底层 D3D11 纹理在拷贝结束前不会被 oneVPL 释放。
    let Some(texture) = (unsafe { ID3D11Texture2D::from_raw_borrowed(&raw) }) else {
        return Err(CopySurfaceError::Stream(
            "GetNativeHandle 返回空 ID3D11Texture2D 指针".into(),
        ));
    };

    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `texture` 为有效借用的 `ID3D11Texture2D`。
    unsafe { texture.GetDesc(&mut desc) };
    if desc.ArraySize != 1 {
        tracing::warn!(
            array_size = desc.ArraySize,
            width = desc.Width,
            height = desc.Height,
            "oneVPL：GetNativeHandle 返回了纹理数组（ArraySize != 1），fail-fast 拒绝硬拷 slice 0"
        );
        return Err(CopySurfaceError::Fatal(
            VplDecError::Unsupported(format!(
                "oneVPL 返回了 ArraySize={} 的纹理数组，当前内部分配路径无法安全定位子资源索引",
                desc.ArraySize
            ))
            .into(),
        ));
    }
    if desc.Format != DXGI_FORMAT_NV12 {
        tracing::warn!(
            format = desc.Format.0,
            width = desc.Width,
            height = desc.Height,
            "oneVPL：GetNativeHandle 返回非 NV12 格式纹理，拒绝静默拷贝"
        );
        return Err(CopySurfaceError::Fatal(
            VplDecError::Unsupported(format!(
                "oneVPL 输出纹理格式为 {:?}，仅支持 DXGI_FORMAT_NV12",
                desc.Format
            ))
            .into(),
        ));
    }

    let info = surface.frame_info();
    let (vis_w, vis_h) = visible_size(
        info.CropW,
        info.CropH,
        info.Width,
        info.Height,
        desc.Width,
        desc.Height,
    )
    .map_err(CopySurfaceError::Stream)?;

    let target = ring
        .copy_subresource(texture, 0, vis_w, vis_h)
        .map_err(|e| {
            CopySurfaceError::Fatal(Error::Decoder(format!("oneVPL 纹理环拷贝失败：{e}")))
        })?;

    Ok((target, vis_w, vis_h))
}
