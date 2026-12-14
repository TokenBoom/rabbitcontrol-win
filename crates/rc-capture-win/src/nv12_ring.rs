//! NV12 采集纹理环与全生命周期占位守卫。
//!
//! # 内存序与交接不变量（零锁、防覆写）
//!
//! 帧自采集写入 NV12 槽位起，先后经过 `CapMailbox` → `enc_req` 队列 → 硬件/软件编码器：
//! 1. **采集至提交前**：`CapturedFrame::resource_guard` 持有 [`Nv12Guard`]（内含 [`SlotLease`]），
//!    将对应槽位的 `in_use[slot]` 维持为 `true`；若转化/拷贝提前 `?` 返回，`SlotLease::drop`
//!    自动归零，绝不泄漏占位。
//! 2. **提交至异步编码完成**：编码线程在 `submit_encode` 内先向 `SharedDevice::in_flight_textures()`
//!    登记纹理指针（`compare_exchange(..., AcqRel)`），随后丢弃 `CapturedFrame` 触发
//!    `SlotLease::drop`（`in_use[slot].store(false, Release)`）。
//! 3. **采集选槽顺序（严禁颠倒）**：[`SlotRing::acquire_free`] 必须**先**以 `Acquire` 读
//!    `in_use[idx]`，仅在观测到 `false`（与 `Drop` 的 `Release` 建立 synchronizes-with）后，
//!    **再**查询 `in_flight.contains(ptr)`（`Acquire`）。由 happens-before 传递性保证绝不会
//!    在交接瞬间把刚转入异步编码的纹理误判为空闲。
//! 4. **重建隔离（防 ABA）**：每次 `ensure_pools` 重建纹理环时构造全新 [`Nv12Ring`]（携带独立
//!    `Arc<[AtomicBool; NV12_RING]>`），旧环尚未释放的 [`Nv12Guard`] 不会清零新环槽位。

#![allow(unsafe_code)] // 仅用于 `Nv12Guard` 的 `Send` / `Sync` 实现（COM 引用计数线程安全）

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

/// NV12 帧纹理环槽位数：1 采集写入 + 1 邮箱留存 + 最多 4 调度在途 + 2 硬件异步余量。
pub(crate) const NV12_RING: usize = 8;

/// 纹理环全忙日志限频步长（首次必记，后续每 N 次记一条 debug，杜绝日志风暴）。
const EXHAUSTED_LOG_STEP: u64 = 60;

/// 单个纹理槽位的 RAII 占位租约（Drop 自动归零 `in_use[slot]`）。
#[derive(Debug)]
pub(crate) struct SlotLease<const N: usize> {
    in_use: Arc<[AtomicBool; N]>,
    slot: usize,
}

impl<const N: usize> Drop for SlotLease<N> {
    fn drop(&mut self) {
        self.in_use[self.slot].store(false, Ordering::Release);
    }
}

/// 纯安全可单测的环形槽位占位调度器。
pub(crate) struct SlotRing<const N: usize> {
    in_use: Arc<[AtomicBool; N]>,
    next: usize,
    exhausted_drops: u64,
}

impl<const N: usize> SlotRing<N> {
    pub(crate) fn new() -> Self {
        Self {
            in_use: Arc::new(std::array::from_fn(|_| AtomicBool::new(false))),
            next: 0,
            exhausted_drops: 0,
        }
    }

    /// 无锁挑选下一个既未被采集/排队占位（`in_use`）、也未被编码器异步读取（`is_in_flight`）
    /// 的空闲槽位，并立即返回 RAII [`SlotLease`]。
    ///
    /// **顺序约束**：必须先以 `Acquire` 读 `in_use[idx]`，确认 `false` 后再调用 `is_in_flight(idx)`。
    pub(crate) fn acquire_free<F>(&mut self, mut is_in_flight: F) -> Option<(usize, SlotLease<N>)>
    where
        F: FnMut(usize) -> bool,
    {
        if N == 0 {
            return None;
        }
        let start = self.next % N;
        for offset in 0..N {
            let idx = (start + offset) % N;
            if self.in_use[idx].load(Ordering::Acquire) {
                continue;
            }
            if is_in_flight(idx) {
                continue;
            }
            self.in_use[idx].store(true, Ordering::Release);
            self.next = (idx + 1) % N;
            self.exhausted_drops = 0;
            return Some((
                idx,
                SlotLease {
                    in_use: Arc::clone(&self.in_use),
                    slot: idx,
                },
            ));
        }
        self.exhausted_drops = self.exhausted_drops.saturating_add(1);
        if self.exhausted_drops == 1 || self.exhausted_drops.is_multiple_of(EXHAUSTED_LOG_STEP) {
            tracing::debug!(
                ring_len = N,
                drops = self.exhausted_drops,
                "[capture] NV12 纹理环全部在途/排队中，跳过本帧以避免覆写活跃 GPU 纹理"
            );
        }
        None
    }

    #[cfg(test)]
    pub(crate) fn exhausted_drops(&self) -> u64 {
        self.exhausted_drops
    }
}

/// 帧纹理保活与环槽位占位守卫（`Arc` 存入 `CapturedFrame::resource_guard`）。
pub(crate) struct Nv12Guard {
    texture: ID3D11Texture2D,
    _lease: SlotLease<NV12_RING>,
}

impl Nv12Guard {
    /// 返回底层 `ID3D11Texture2D*` 裸指针（供 `FrameTexture::D3D11` 使用）。
    #[inline]
    pub(crate) fn raw_ptr(&self) -> *mut c_void {
        Interface::as_raw(&self.texture)
    }
}

// SAFETY: `ID3D11Texture2D` COM 引用计数线程安全，`SlotLease` 仅含 `Arc<[AtomicBool; N]>`。
unsafe impl Send for Nv12Guard {}
unsafe impl Sync for Nv12Guard {}

/// 绑定 `NV12_RING` 张共享纹理与独立占位表的采集纹理环（重建时整体替换，根绝 ABA）。
pub(crate) struct Nv12Ring {
    textures: [ID3D11Texture2D; NV12_RING],
    tracker: SlotRing<NV12_RING>,
}

impl Nv12Ring {
    /// 用刚好 `NV12_RING` 张 NV12 纹理构造全新纹理环与全新占位表。
    pub(crate) fn new(textures: [ID3D11Texture2D; NV12_RING]) -> Self {
        Self {
            textures,
            tracker: SlotRing::new(),
        }
    }

    /// 供 `create_converter` / `ShaderConverter` 绑定 RTV/VPOV 时读取底层纹理切片。
    pub(crate) fn textures(&self) -> &[ID3D11Texture2D] {
        &self.textures
    }

    /// 无锁获取空闲槽位及对应的 RAII [`Nv12Guard`]；若全部槽位均被占用返回 `None`。
    pub(crate) fn acquire_free(
        &mut self,
        in_flight: &rc_d3d11::InFlightTextureSet,
    ) -> Option<(usize, Nv12Guard)> {
        let textures = &self.textures;
        let (idx, lease) = self
            .tracker
            .acquire_free(|i| in_flight.contains(Interface::as_raw(&textures[i]) as usize))?;
        Some((
            idx,
            Nv12Guard {
                texture: self.textures[idx].clone(),
                _lease: lease,
            },
        ))
    }
}

#[cfg(test)]
#[path = "nv12_ring_tests.rs"]
mod tests;
