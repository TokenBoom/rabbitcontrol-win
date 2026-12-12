//! Y/UV 分平面纹理对：给 CUDA 互操作（NVDEC）用。
//!
//! CUDA 只能映射 D3D11 NV12 纹理的 Y 平面，故 NVDEC 的输出改为两张纹理：
//! Y = `R8_UNORM`（W×H）、UV = `R8G8_UNORM`（W/2×H/2），均为 DEFAULT 用法 + `SHADER_RESOURCE`
//! （CUDA 注册不需要 RENDER_TARGET，也不能带 shared / keyed-mutex 标志）。
//!
//! 对外的“帧纹理”是 Y 纹理；UV 纹理经 `ID3D11Texture2D::SetPrivateDataInterface` 挂在 Y 纹理对象上
//! （键为 [`PLANAR_UV_GUID`]）。D3D11 对挂接的接口 `AddRef`，Y 纹理销毁时自动 `Release`，
//! 所以：无全局表、无锁、无需注销；只要 Y 纹理还活着就能取到 UV，环重建 / Drop 也不会让旧帧串号。
//! 渲染器仅在 SRV 缓存未命中时调用 [`planar_uv_of`]，逐帧热路径不涉及。

use std::ffi::c_void;
use std::mem::{self, ManuallyDrop};
use std::sync::Arc;

use windows::core::{IUnknown, Interface, GUID};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC,
};

use crate::SharedDevice;

/// 平面环的槽数（与 `TextureRing` 一致）：第 N 帧的纹理在第 N+4 帧到来时才会改写。
pub const PLANAR_RING_LEN: usize = 4;

/// Y 纹理上挂接 UV 同伴纹理所用的私有数据 GUID（本项目固定值，不得更改：
/// 更改会让新旧模块互相看不到对方挂接的 UV）。
pub const PLANAR_UV_GUID: GUID = GUID::from_u128(0x6f3a1c52_9d47_4b8e_a1c3_5e7d20b94f86);

/// 把 `uv` 作为同伴挂到 `y` 纹理对象上（D3D11 对 `uv` 持一份强引用，`y` 销毁时释放）。
/// 同 GUID 重复挂接会覆盖旧值。
pub fn attach_planar_uv(y: &ID3D11Texture2D, uv: &ID3D11Texture2D) -> Result<(), String> {
    let unknown: IUnknown = uv
        .cast()
        .map_err(|e| format!("UV 纹理转 IUnknown 失败：{e:?}"))?;
    // SAFETY: `y` 是有效纹理；GUID 指向有效常量；`unknown` 是有效 COM 接口，
    // D3D11 内部自行 AddRef，调用返回后我们的 `unknown` 仍按常规 Drop。
    unsafe { y.SetPrivateDataInterface(&PLANAR_UV_GUID, &unknown) }
        .map_err(|e| format!("SetPrivateDataInterface 挂接 UV 纹理失败：{e:?}"))
}

/// 取 Y 纹理挂接的 UV 同伴（强引用，调用方持有一份独立引用计数）；
/// 没有私有数据（普通纹理 / 异常情形）返回 `None`。
///
/// 仅在渲染器 SRV 缓存未命中时调用，不要放进逐帧热路径。
pub fn planar_uv_of(y: &ID3D11Texture2D) -> Option<ID3D11Texture2D> {
    let mut size = mem::size_of::<*mut c_void>() as u32;
    let mut raw: *mut c_void = std::ptr::null_mut();
    // SAFETY: `size` 与缓冲区 `raw`（一个指针大小）匹配；对接口类私有数据，D3D11 写入接口指针并
    // 为其 AddRef（所有权转给我们）；GUID 为有效常量。`size` 不符或未设置时返回错误、不写缓冲。
    let hr = unsafe {
        y.GetPrivateData(
            &PLANAR_UV_GUID,
            &mut size,
            Some(&mut raw as *mut *mut c_void as *mut c_void),
        )
    };
    // 先校验再接管：只有 D3D11 成功写入一个指针大小的接口指针时 `raw` 才是被 AddRef 过的
    // IUnknown；失败时 D3D11 不写缓冲（`raw` 仍为空）；若 `size` 不是指针大小（有人用同 GUID 设了
    // 裸字节），缓冲内容不是接口指针，绝不能当 COM 对象释放（宁可返回 None）。
    if hr.is_err() || raw.is_null() || size as usize != mem::size_of::<*mut c_void>() {
        return None;
    }
    // SAFETY: `raw` 是 D3D11 为我们 AddRef 过的 IUnknown 指针；`from_raw` 接管这份引用。
    let unknown = unsafe { IUnknown::from_raw(raw) };
    unknown.cast::<ID3D11Texture2D>().ok()
}

/// 按裸指针查询 UV 同伴（`FrameTexture::D3D11` 携带的是裸指针）。
///
/// # Safety
/// `y_raw` 必须是一个存活的 `ID3D11Texture2D` 接口指针，且在本调用期间保持存活
/// （帧持有者持有该纹理的强引用）。本函数以 `ManuallyDrop` 借用，不增减其引用计数。
pub unsafe fn planar_uv_of_raw(y_raw: *mut c_void) -> Option<ID3D11Texture2D> {
    if y_raw.is_null() {
        return None;
    }
    // SAFETY: 由调用方保证 `y_raw` 有效且存活；`ManuallyDrop` 保证不会 Release 一份我们并不拥有的引用。
    let borrowed = ManuallyDrop::new(unsafe { ID3D11Texture2D::from_raw(y_raw) });
    planar_uv_of(&borrowed)
}

/// 一对 Y/UV 纹理。
#[derive(Clone)]
pub struct PlanarPair {
    /// `R8_UNORM`，W×H；对外的“帧纹理”。
    pub y: ID3D11Texture2D,
    /// `R8G8_UNORM`，W/2×H/2。
    pub uv: ID3D11Texture2D,
}

impl PlanarPair {
    /// Y 纹理裸指针（SRV 缓存键）。
    pub fn y_raw(&self) -> usize {
        self.y.as_raw() as usize
    }
}

fn create_plane(
    shared: &SharedDevice,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    what: &str,
) -> Result<ID3D11Texture2D, String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    // SAFETY: `desc` 是栈上有效的描述；`texture` 是有效输出槽；无初始数据。
    unsafe {
        shared
            .device()
            .CreateTexture2D(&desc, None, Some(&mut texture))
    }
    .map_err(|e| format!("创建 {what} 平面纹理失败（{width}x{height}）：{e:?}"))?;
    texture.ok_or_else(|| format!("CreateTexture2D 未返回 {what} 平面纹理"))
}

/// 在共享设备上创建 Y/UV 纹理对（`width`、`height` 为非零偶数），并立即把 UV 挂到 Y 上（[`attach_planar_uv`]）。
///
/// 标志：DEFAULT 用法 + `BIND_SHADER_RESOURCE`，无 RENDER_TARGET、无 shared/keyed-mutex 杂项标志。
pub fn create_planar_pair(
    shared: &SharedDevice,
    width: u32,
    height: u32,
) -> Result<PlanarPair, String> {
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(format!("分平面纹理尺寸必须为非零偶数：{width}x{height}"));
    }
    let y = create_plane(shared, width, height, DXGI_FORMAT_R8_UNORM, "Y")?;
    let uv = create_plane(shared, width / 2, height / 2, DXGI_FORMAT_R8G8_UNORM, "UV")?;
    attach_planar_uv(&y, &uv)?;
    Ok(PlanarPair { y, uv })
}

/// 重建前钩子：入参是即将被丢弃的旧纹理对。
pub type PlanarRebuildHook = Box<dyn FnMut(&[PlanarPair]) + Send>;

/// 4 槽 Y/UV 纹理对环，尺寸变化时整套重建。语义对齐 `TextureRing`：
/// 首次建环不触发钩子；重建时先调钩子、再丢旧环（UV 随 Y 纹理销毁自动释放）。
pub struct PlanarTextureRing {
    before_rebuild: Option<PlanarRebuildHook>,
    shared: Arc<SharedDevice>,
    ring: Vec<PlanarPair>,
    size: (u32, u32),
    next: usize,
}

impl PlanarTextureRing {
    /// 基于共享设备创建（惰性分配）。
    pub fn new(shared: Arc<SharedDevice>) -> Self {
        Self {
            before_rebuild: None,
            shared,
            ring: Vec::new(),
            size: (0, 0),
            next: 0,
        }
    }

    /// 设置重建前钩子（旧环非空且尺寸变化时调用一次）。
    pub fn set_before_rebuild(&mut self, hook: PlanarRebuildHook) {
        self.before_rebuild = Some(hook);
    }

    /// 共享设备引用。
    pub fn shared(&self) -> &Arc<SharedDevice> {
        &self.shared
    }

    fn drop_ring(&mut self) {
        // 旧纹理对随 Vec 释放；UV 的挂接引用由 Y 纹理销毁时自动 Release。
        drop(mem::take(&mut self.ring));
    }

    /// 取下一个目标纹理对，尺寸变化时重建整套（每对已挂接 UV 同伴）。
    pub fn next_target(&mut self, width: u32, height: u32) -> Result<PlanarPair, String> {
        if self.ring.is_empty() || self.size != (width, height) {
            let had_old = !self.ring.is_empty();
            if had_old {
                if let Some(hook) = self.before_rebuild.as_mut() {
                    hook(&self.ring);
                }
            }
            self.drop_ring();
            if had_old {
                // 旧环纹理对仍可能被渲染器的 SRV 缓存钉住：通知渲染器按世代清缓存。
                crate::bump_decoder_epoch();
            }
            let fresh = (0..PLANAR_RING_LEN)
                .map(|_| create_planar_pair(&self.shared, width, height))
                .collect::<Result<Vec<_>, String>>()?;
            self.ring = fresh;
            self.size = (width, height);
            self.next = 0;
        }
        let target = self.ring[self.next].clone();
        self.next = (self.next + 1) % PLANAR_RING_LEN;
        Ok(target)
    }
}

impl Drop for PlanarTextureRing {
    fn drop(&mut self) {
        self.drop_ring();
    }
}

#[cfg(test)]
#[path = "planar_tests.rs"]
mod tests;
