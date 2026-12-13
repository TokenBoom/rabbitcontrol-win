//! 解码帧共用的 D3D11 NV12 纹理环。

use std::sync::Arc;

use crate::SharedDevice;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Resource, ID3D11Texture2D, D3D11_BOX, D3D11_TEXTURE2D_DESC,
};

/// 交给上层后仍然有效的解码帧数量：第 N 帧的纹理在第 N+4 帧到来时才会改写。
pub const TEXTURE_RING_LEN: usize = 4;

/// 重建前钩子：入参是即将被丢弃的旧纹理。
pub type RebuildHook = Box<dyn FnMut(&[ID3D11Texture2D]) + Send>;

/// 4 槽 NV12 纹理环，尺寸变化时自动整套重建。
pub struct TextureRing {
    before_rebuild: Option<RebuildHook>,
    shared: Arc<SharedDevice>,
    ring: Vec<ID3D11Texture2D>,
    next: usize,
}

impl TextureRing {
    /// 基于共享 D3D11 设备创建纹理环。
    pub fn new(shared: Arc<SharedDevice>) -> Self {
        Self {
            before_rebuild: None,
            shared,
            ring: Vec::new(),
            next: 0,
        }
    }

    /// 设置“重建前钩子”：尺寸变化且旧环非空时，在旧纹理被丢弃前调用一次。
    pub fn set_before_rebuild(&mut self, hook: RebuildHook) {
        self.before_rebuild = Some(hook);
    }

    /// 取得共享设备引用。
    pub fn shared(&self) -> &Arc<SharedDevice> {
        &self.shared
    }

    /// 查询纹理宽和高。
    pub fn texture_size(texture: &ID3D11Texture2D) -> (u32, u32) {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        (desc.Width, desc.Height)
    }

    /// 分配或复用下一个目标纹理，尺寸变化时重建整套纹理环。
    pub fn next_target(&mut self, width: u32, height: u32) -> Result<ID3D11Texture2D, String> {
        let size_changed = self
            .ring
            .first()
            .is_none_or(|texture| Self::texture_size(texture) != (width, height));
        if size_changed {
            let had_old = !self.ring.is_empty();
            if had_old {
                if let Some(hook) = self.before_rebuild.as_mut() {
                    hook(&self.ring);
                }
                // 先释放旧环并递增世代号再创建新环（对齐 `PlanarTextureRing`）：
                // 1. 若新环创建失败，不残留已被钩子处理过的旧纹理；
                // 2. 在 A→B→A 跳帧场景下通知渲染器按世代清 `srv_cache`。
                self.ring.clear();
                self.next = 0;
                crate::bump_decoder_epoch();
            }
            self.ring = (0..TEXTURE_RING_LEN)
                .map(|_| self.shared.create_nv12_texture(width, height))
                .collect::<Result<Vec<_>, String>>()?;
            self.next = 0;
        }
        let target = self.ring[self.next].clone();
        self.next = (self.next + 1) % TEXTURE_RING_LEN;
        Ok(target)
    }

    /// 从源纹理指定子资源裁剪有效画面区域并零拷贝进下一张纹理环槽位。
    pub fn copy_subresource(
        &mut self,
        source: &ID3D11Texture2D,
        subresource: u32,
        width: u32,
        height: u32,
    ) -> Result<ID3D11Texture2D, String> {
        let target = self.next_target(width, height)?;
        let source_resource: ID3D11Resource = source
            .cast()
            .map_err(|e| format!("解码源纹理转资源失败：{e}"))?;
        let target_resource: ID3D11Resource = target
            .cast()
            .map_err(|e| format!("纹理环转资源失败：{e}"))?;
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
}

#[cfg(test)]
#[path = "texture_ring_tests.rs"]
mod tests;
