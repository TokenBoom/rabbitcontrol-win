//! MF 本地的纹理环扩展：系统内存 NV12 上传。

use rc_d3d11::TextureRing;
use rc_types::{Error, Result};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{ID3D11Resource, ID3D11Texture2D};

/// 将系统内存中的紧凑或带步长 NV12 平面直接上传到下一张纹理。
///
/// 调用方须保证指针指向有效内存，长度至少覆盖高度的 1.5 倍行距。
pub(crate) unsafe fn upload_nv12_packed(
    ring: &mut TextureRing,
    data: *const u8,
    stride: u32,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D> {
    let target = ring
        .next_target(width, height)
        .map_err(Error::InvalidConfig)?;
    let target_resource: ID3D11Resource = target
        .clone()
        .cast()
        .map_err(|e| Error::InvalidConfig(format!("纹理环转资源失败：{e}")))?;
    ring.shared()
        .context()
        .UpdateSubresource(&target_resource, 0, None, data.cast(), stride, 0);
    Ok(target)
}
