//! 采集 GPU → 编码 GPU 帧中转层（同卡零拷贝共享纹理 + 跨卡双 Staging 桥接）。
//!
//! # 路径保证
//! - **同卡（`SameGpu`）**：`output_luid == encode_luid` 时使用 `D3D11_RESOURCE_MISC_SHARED` 零拷贝中转，
//!   与原路径字节级一致，零额外显存拷贝、零锁、零延迟回退；
//! - **跨卡（`CrossGpu`）**：显示器所在 GPU 与用户选定编码 GPU 不同时，通过
//!   采集卡 `Staging(READ)` → 按真实 `RowPitch` 逐行拷贝 → 编码卡 `Staging(WRITE)` → `CopyResource(bgra_copy)`
//!   桥接；保持 `bgra_copy`、`VideoProcessorBlt`、`ShaderConverter`、光标合成与静止画面无损锐化（`StillSnapshot`）
//!   100% 在编码卡上无缝工作，且静屏与纯指针移动均零跨卡 PCIe 传输。

#![allow(unsafe_code)]

use std::sync::Arc;

use rc_d3d11::SharedDevice;
use rc_types::{Error, Result};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_CPU_ACCESS_WRITE,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_MAP_WRITE, D3D11_RESOURCE_MISC_SHARED,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIResource;

/// RAII 映射守卫：确保即使发生提前返回或异常，D3D11 纹理也必被 `Unmap`，绝不泄漏映射状态。
struct MapGuard<'a> {
    context: &'a ID3D11DeviceContext,
    resource: &'a ID3D11Resource,
}

impl Drop for MapGuard<'_> {
    fn drop(&mut self) {
        unsafe { self.context.Unmap(self.resource, 0) };
    }
}

/// 将源 2D 行缓冲按真实行跨距安全复制到目标 2D 行缓冲（支持跨距相等时整块快拷与不等时逐行拷贝）。
///
/// # Safety
/// - `src` 至少可读 `src_pitch * (height - 1) + row_bytes` 字节；
/// - `dst` 至少可写 `dst_pitch * (height - 1) + row_bytes` 字节；
/// - `src` 与 `dst` 内存区域不可重叠。
pub(crate) unsafe fn copy_rows_2d(
    src: *const u8,
    src_pitch: usize,
    dst: *mut u8,
    dst_pitch: usize,
    row_bytes: usize,
    height: usize,
) {
    if height == 0 || row_bytes == 0 {
        return;
    }
    if src_pitch == dst_pitch && src_pitch == row_bytes {
        std::ptr::copy_nonoverlapping(src, dst, row_bytes * height);
        return;
    }
    for row in 0..height {
        std::ptr::copy_nonoverlapping(
            src.add(row * src_pitch),
            dst.add(row * dst_pitch),
            row_bytes,
        );
    }
}

/// 同卡零拷贝中转纹理：采集专用设备写、编码共享设备读。
pub(crate) struct SameGpuRelay {
    pub(crate) writer: ID3D11Texture2D,
    pub(crate) reader: ID3D11Texture2D,
    size: (u32, u32),
}

impl SameGpuRelay {
    pub(crate) fn new(
        capture_device: &ID3D11Device,
        encode_device: &SharedDevice,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        let mut writer = None;
        unsafe {
            capture_device.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: D3D11_RESOURCE_MISC_SHARED.0 as u32,
                },
                None,
                Some(&mut writer),
            )
        }
        .map_err(|e| Error::InvalidConfig(format!("创建同卡中转纹理失败：{e}")))?;
        let writer = writer.ok_or_else(|| Error::InvalidConfig("中转纹理未返回".into()))?;
        let resource: IDXGIResource = writer
            .cast()
            .map_err(|e| Error::InvalidConfig(format!("中转纹理取共享接口失败：{e}")))?;
        let handle = unsafe { resource.GetSharedHandle() }
            .map_err(|e| Error::InvalidConfig(format!("取中转纹理共享句柄失败：{e}")))?;
        let reader = encode_device
            .open_shared_texture(handle)
            .map_err(Error::InvalidConfig)?;
        Ok(Self {
            writer,
            reader,
            size: (width, height),
        })
    }
}

/// 跨卡双 Staging 中转桥：采集卡 `Staging(READ)` → 编码卡 `Staging(WRITE)` → 编码卡 `bgra_copy`。
pub(crate) struct CrossGpuRelay {
    capture_staging: ID3D11Texture2D,
    encode_staging: ID3D11Texture2D,
    size: (u32, u32),
}

impl CrossGpuRelay {
    fn new(
        capture_device: &ID3D11Device,
        encode_device: &SharedDevice,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        let mut capture_staging = None;
        unsafe {
            capture_device.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                },
                None,
                Some(&mut capture_staging),
            )
        }
        .map_err(|e| Error::InvalidConfig(format!("创建跨卡采集读回纹理失败：{e}")))?;
        let capture_staging =
            capture_staging.ok_or_else(|| Error::InvalidConfig("跨卡读回纹理未返回".into()))?;

        let mut encode_staging = None;
        unsafe {
            encode_device.device().CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    MiscFlags: 0,
                },
                None,
                Some(&mut encode_staging),
            )
        }
        .map_err(|e| Error::InvalidConfig(format!("创建跨卡编码上传纹理失败：{e}")))?;
        let encode_staging =
            encode_staging.ok_or_else(|| Error::InvalidConfig("跨卡上传纹理未返回".into()))?;

        Ok(Self {
            capture_staging,
            encode_staging,
            size: (width, height),
        })
    }

    fn transfer_to_bgra(
        &self,
        capture_ctx: &ID3D11DeviceContext,
        encode_device: &SharedDevice,
        dst_bgra: &ID3D11Texture2D,
    ) -> Result<()> {
        let cap_res: ID3D11Resource = self
            .capture_staging
            .cast()
            .map_err(|e| Error::InvalidConfig(format!("跨卡读回纹理转资源失败：{e}")))?;
        let enc_res: ID3D11Resource = self
            .encode_staging
            .cast()
            .map_err(|e| Error::InvalidConfig(format!("跨卡上传纹理转资源失败：{e}")))?;
        let dst_res: ID3D11Resource = dst_bgra
            .cast()
            .map_err(|e| Error::InvalidConfig(format!("编码卡 BGRA 纹理转资源失败：{e}")))?;
        let encode_ctx = encode_device.context();

        let mut src_mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { capture_ctx.Map(&cap_res, 0, D3D11_MAP_READ, 0, Some(&mut src_mapped)) }.map_err(
            |e| Error::Capture {
                recoverable: true,
                msg: format!("跨卡采集纹理 Map(READ) 失败：{e}"),
            },
        )?;
        let _src_guard = MapGuard {
            context: capture_ctx,
            resource: &cap_res,
        };

        let mut dst_mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { encode_ctx.Map(&enc_res, 0, D3D11_MAP_WRITE, 0, Some(&mut dst_mapped)) }.map_err(
            |e| Error::Capture {
                recoverable: true,
                msg: format!("跨卡编码纹理 Map(WRITE) 失败：{e}"),
            },
        )?;
        let _dst_guard = MapGuard {
            context: &encode_ctx,
            resource: &enc_res,
        };

        let row_bytes = (self.size.0 as usize).saturating_mul(4);
        let height = self.size.1 as usize;
        let src_pitch = src_mapped.RowPitch as usize;
        let dst_pitch = dst_mapped.RowPitch as usize;
        if src_mapped.pData.is_null()
            || dst_mapped.pData.is_null()
            || src_pitch < row_bytes
            || dst_pitch < row_bytes
        {
            return Err(Error::Capture {
                recoverable: true,
                msg: format!(
                    "跨卡桥接映射跨距非法（row_bytes={row_bytes}, src_pitch={src_pitch}, dst_pitch={dst_pitch}）"
                ),
            });
        }
        // SAFETY: 经 D3D11 Map 映射的两张不同 GPU 暂存纹理区域不重叠且已核对 pitch >= row_bytes。
        unsafe {
            copy_rows_2d(
                src_mapped.pData.cast::<u8>(),
                src_pitch,
                dst_mapped.pData.cast::<u8>(),
                dst_pitch,
                row_bytes,
                height,
            );
        }
        drop(_dst_guard);
        drop(_src_guard);
        unsafe { encode_ctx.CopyResource(&dst_res, &enc_res) };
        Ok(())
    }
}

/// 统一采集→编码帧中转器（同卡零拷贝 / 跨卡双 Staging 透明封装）。
pub(crate) enum FrameRelay {
    SameGpu(SameGpuRelay),
    CrossGpu(CrossGpuRelay),
}

impl FrameRelay {
    /// 按同卡/跨卡标志建立中转资源（同卡建共享纹理，跨卡建双 Staging）。
    pub(crate) fn new(
        capture_device: &ID3D11Device,
        encode_device: &Arc<SharedDevice>,
        same_gpu: bool,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        if same_gpu {
            Ok(Self::SameGpu(SameGpuRelay::new(
                capture_device,
                encode_device,
                width,
                height,
            )?))
        } else {
            Ok(Self::CrossGpu(CrossGpuRelay::new(
                capture_device,
                encode_device,
                width,
                height,
            )?))
        }
    }

    pub(crate) fn size(&self) -> (u32, u32) {
        match self {
            Self::SameGpu(r) => r.size,
            Self::CrossGpu(r) => r.size,
        }
    }

    /// 采集 GPU 侧写入目标纹理（`CopyResource` 的目的端）。
    pub(crate) fn capture_writer(&self) -> &ID3D11Texture2D {
        match self {
            Self::SameGpu(r) => &r.writer,
            Self::CrossGpu(r) => &r.capture_staging,
        }
    }

    /// 将已写入中转的桌面 BGRA 帧搬运至编码设备的 `dst_bgra` 纹理。
    pub(crate) fn transfer_to_encode_bgra(
        &self,
        capture_ctx: &ID3D11DeviceContext,
        encode_device: &SharedDevice,
        dst_bgra: &ID3D11Texture2D,
    ) -> Result<()> {
        match self {
            Self::SameGpu(r) => {
                let src: ID3D11Resource = r
                    .reader
                    .cast()
                    .map_err(|e| Error::InvalidConfig(format!("源纹理转资源失败：{e}")))?;
                let dst: ID3D11Resource = dst_bgra
                    .cast()
                    .map_err(|e| Error::InvalidConfig(format!("目标纹理转资源失败：{e}")))?;
                unsafe { encode_device.context().CopyResource(&dst, &src) };
                Ok(())
            }
            Self::CrossGpu(r) => r.transfer_to_bgra(capture_ctx, encode_device, dst_bgra),
        }
    }
}

#[cfg(test)]
#[path = "cross_gpu_tests.rs"]
mod tests;
