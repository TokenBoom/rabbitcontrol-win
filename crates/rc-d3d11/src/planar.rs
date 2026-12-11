//! Y/UV 分平面纹理对：给 CUDA 互操作（NVDEC）用。
//!
//! CUDA 只能映射 D3D11 NV12 纹理的 Y 平面，故 NVDEC 的输出改为两张纹理：
//! Y = `R8_UNORM`（W×H）、UV = `R8G8_UNORM`（W/2×H/2），均为 DEFAULT 用法 + `SHADER_RESOURCE`
//! （CUDA 注册不需要 RENDER_TARGET，也不能带 shared / keyed-mutex 标志）。
//!
//! 对外的“帧纹理”是 Y 纹理；渲染器通过全局同伴登记表由 Y 纹理指针取得 UV 纹理。
//!
//! # 登记表的锁纪律
//! 登记表是 `Mutex<HashMap>`，**只在登记 / 注销 / 渲染器 SRV 缓存未命中时取锁**；渲染器侧按 Y 指针缓存
//! SRV，命中时**不会**调用 [`planar_uv_of`]，所以逐帧热路径上没有任何锁。

use std::collections::HashMap;
use std::mem;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC,
};

use crate::SharedDevice;

/// 平面环的槽数（与 `TextureRing` 一致）：第 N 帧的纹理在第 N+4 帧到来时才会改写。
pub const PLANAR_RING_LEN: usize = 4;

/// 泛型登记表（纯逻辑，便于脱离 D3D11 单测）。
struct Registry<T> {
    map: Mutex<HashMap<usize, T>>,
}

impl<T: Clone> Registry<T> {
    fn new() -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<usize, T>> {
        self.map.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 登记；同键重复登记覆盖旧值并返回它。
    fn register(&self, key: usize, value: T) -> Option<T> {
        self.lock().insert(key, value)
    }

    fn unregister(&self, key: usize) -> Option<T> {
        self.lock().remove(&key)
    }

    fn get(&self, key: usize) -> Option<T> {
        self.lock().get(&key).cloned()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().len()
    }
}

fn global() -> &'static Registry<ID3D11Texture2D> {
    static REG: OnceLock<Registry<ID3D11Texture2D>> = OnceLock::new();
    REG.get_or_init(Registry::new)
}

/// 登记 `Y 纹理裸指针 → UV 纹理`（登记表持有 UV 的强引用）。重复登记同一 Y 指针会覆盖。
pub fn register_planar_uv(y_raw: usize, uv: ID3D11Texture2D) {
    // 被覆盖的旧值在锁外释放，避免在持锁期间触发 COM Release。
    let old = global().register(y_raw, uv);
    drop(old);
}

/// 注销 Y 指针对应的同伴登记。必须发生在 Y 纹理释放**之前**（否则指针可能被复用而串号）。
pub fn unregister_planar_uv(y_raw: usize) {
    let old = global().unregister(y_raw);
    drop(old);
}

/// 查询 Y 纹理的 UV 同伴（克隆，持强引用）；未登记返回 `None`（即普通 NV12 纹理）。
///
/// 取全局锁：渲染器只能在 SRV 缓存未命中时调用，**不得放进逐帧热路径**。
pub fn planar_uv_of(y_raw: usize) -> Option<ID3D11Texture2D> {
    global().get(y_raw)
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
    /// Y 纹理裸指针（登记表键）。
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

/// 在共享设备上创建 Y/UV 纹理对（`width`、`height` 为非零偶数）。**不**登记同伴表（见 [`PlanarTextureRing`]）。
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
    Ok(PlanarPair { y, uv })
}

/// 重建前钩子：入参是即将被丢弃的旧纹理对。
pub type PlanarRebuildHook = Box<dyn FnMut(&[PlanarPair]) + Send>;

/// 4 槽 Y/UV 纹理对环，尺寸变化时整套重建。语义对齐 `TextureRing`：
/// 首次建环不触发钩子；重建时先调钩子、再注销登记、最后丢旧环。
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
        for pair in mem::take(&mut self.ring) {
            unregister_planar_uv(pair.y_raw());
            // `pair` 在本迭代末释放：注销先于 Y 纹理释放。
        }
    }

    /// 取下一个目标纹理对，尺寸变化时重建整套（含 UV 同伴登记）。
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
            for pair in &fresh {
                register_planar_uv(pair.y_raw(), pair.uv.clone());
            }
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
        // 先注销登记，字段（含纹理）随后才释放。
        self.drop_ring();
    }
}

#[cfg(test)]
#[path = "planar_tests.rs"]
mod tests;
