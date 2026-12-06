//! 解码帧共用的 D3D11 NV12 纹理环。

use std::sync::Arc;

use rc_d3d11::SharedDevice;
use rc_types::{Error, Result};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Resource, ID3D11Texture2D, D3D11_BOX, D3D11_TEXTURE2D_DESC,
};

/// 交给上层后仍然有效的解码帧数量：第 N 帧的纹理在第 N+4 帧到来时才会改写。
const TEXTURE_RING_LEN: usize = 4;

/// 4 槽 NV12 纹理环，尺寸变化时自动整套重建。
pub(crate) struct TextureRing {
    shared: Arc<SharedDevice>,
    ring: Vec<ID3D11Texture2D>,
    next: usize,
    staging_nv12: Vec<u8>,
}

impl TextureRing {
    /// 基于共享 D3D11 设备创建纹理环。
    pub(crate) fn new(shared: Arc<SharedDevice>) -> Self {
        Self {
            shared,
            ring: Vec::new(),
            next: 0,
            staging_nv12: Vec::new(),
        }
    }

    /// 取得共享设备引用。
    pub(crate) fn shared(&self) -> &Arc<SharedDevice> {
        &self.shared
    }

    /// 查询纹理宽和高。
    pub(crate) fn texture_size(texture: &ID3D11Texture2D) -> (u32, u32) {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        (desc.Width, desc.Height)
    }

    /// 分配或复用下一个目标纹理，尺寸变化时重建整套纹理环。
    pub(crate) fn next_target(&mut self, width: u32, height: u32) -> Result<ID3D11Texture2D> {
        let size_changed = self.ring.first().map_or(true, |texture| {
            Self::texture_size(texture) != (width, height)
        });
        if size_changed {
            self.ring = (0..TEXTURE_RING_LEN)
                .map(|_| self.shared.create_nv12_texture(width, height))
                .collect::<std::result::Result<_, _>>()
                .map_err(Error::InvalidConfig)?;
            self.next = 0;
        }
        let target = self.ring[self.next].clone();
        self.next = (self.next + 1) % TEXTURE_RING_LEN;
        Ok(target)
    }

    /// 从源纹理指定子资源裁剪有效画面区域并零拷贝进下一张纹理环槽位。
    pub(crate) fn copy_subresource(
        &mut self,
        source: &ID3D11Texture2D,
        subresource: u32,
        width: u32,
        height: u32,
    ) -> Result<ID3D11Texture2D> {
        let target = self.next_target(width, height)?;
        let source_resource: ID3D11Resource = source
            .cast()
            .map_err(|e| Error::InvalidConfig(format!("解码源纹理转资源失败：{e}")))?;
        let target_resource: ID3D11Resource = target
            .cast()
            .map_err(|e| Error::InvalidConfig(format!("纹理环转资源失败：{e}")))?;
        unsafe {
            self.shared.context().CopySubresourceRegion(
                Some(&target_resource),
                0,
                0,
                0,
                0,
                Some(&source_resource),
                subresource,
                Some(&D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: width,
                    bottom: height,
                    back: 1,
                }),
            );
        }
        Ok(target)
    }

    /// 将系统内存中的紧凑或带步长 NV12 平面直接上传到下一张纹理。
    ///
    /// 调用方须保证指针指向有效内存，长度至少覆盖高度的 1.5 倍行距。
    pub(crate) unsafe fn upload_nv12_packed(
        &mut self,
        data: *const u8,
        stride: u32,
        width: u32,
        height: u32,
    ) -> Result<ID3D11Texture2D> {
        let target = self.next_target(width, height)?;
        let target_resource: ID3D11Resource = target
            .clone()
            .cast()
            .map_err(|e| Error::InvalidConfig(format!("纹理环转资源失败：{e}")))?;
        self.shared
            .context()
            .UpdateSubresource(&target_resource, 0, None, data.cast(), stride, 0);
        Ok(target)
    }

    /// 将分离的 NV12 双平面（带各自步长）规整并上传到下一张纹理。
    ///
    /// 调用方须保证两个平面指针按各自步长覆盖完整亮度与色度行。
    pub(crate) unsafe fn upload_nv12_planes(
        &mut self,
        y_ptr: *const u8,
        y_stride: usize,
        uv_ptr: *const u8,
        uv_stride: usize,
        width: u32,
        height: u32,
    ) -> Result<ID3D11Texture2D> {
        let w = width as usize;
        let h = height as usize;
        let uv_h = h / 2;
        let total = w * h + w * uv_h;
        self.staging_nv12.resize(total, 0);
        let (dst_y, dst_uv) = self.staging_nv12.split_at_mut(w * h);
        for row in 0..h {
            std::ptr::copy_nonoverlapping(
                y_ptr.add(row * y_stride),
                dst_y[row * w..].as_mut_ptr(),
                w,
            );
        }
        for row in 0..uv_h {
            std::ptr::copy_nonoverlapping(
                uv_ptr.add(row * uv_stride),
                dst_uv[row * w..].as_mut_ptr(),
                w,
            );
        }
        let ptr = self.staging_nv12.as_ptr();
        self.upload_nv12_packed(ptr, width, width, height)
    }

    /// 将分离的 YUV420P 三平面转为 NV12 并上传到下一张纹理。
    ///
    /// 调用方须保证三个平面指针按各自步长覆盖完整帧尺寸。
    pub(crate) unsafe fn upload_yuv420p_planes(
        &mut self,
        ptrs: [*const u8; 3],
        strides: [usize; 3],
        width: u32,
        height: u32,
    ) -> Result<ID3D11Texture2D> {
        let [y_ptr, u_ptr, v_ptr] = ptrs;
        let [y_stride, u_stride, v_stride] = strides;
        let w = width as usize;
        let h = height as usize;
        let uv_h = h / 2;
        let uv_w = w / 2;
        let total = w * h + w * uv_h;
        self.staging_nv12.resize(total, 0);
        let (dst_y, dst_uv) = self.staging_nv12.split_at_mut(w * h);
        for row in 0..h {
            std::ptr::copy_nonoverlapping(
                y_ptr.add(row * y_stride),
                dst_y[row * w..].as_mut_ptr(),
                w,
            );
        }
        for row in 0..uv_h {
            let u_row = std::slice::from_raw_parts(u_ptr.add(row * u_stride), uv_w);
            let v_row = std::slice::from_raw_parts(v_ptr.add(row * v_stride), uv_w);
            let dst_row = &mut dst_uv[row * w..(row + 1) * w];
            for col in 0..uv_w {
                dst_row[col * 2] = u_row[col];
                dst_row[col * 2 + 1] = v_row[col];
            }
        }
        let ptr = self.staging_nv12.as_ptr();
        self.upload_nv12_packed(ptr, width, width, height)
    }
}
