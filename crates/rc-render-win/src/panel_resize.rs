//! 受管 XAML 面板的尺寸调整、逆矩阵应用、持有者移交、呈现确认与故障恢复驱动（S4）。
//!
//! # 设计约束
//!
//! 1. **热路径零退化**：稳定帧不重复调 `SetMatrixTransform`、不重复建 RTV、不重复向 UI 发唤醒消息。
//! 2. **矩阵隔离**：逆矩阵 API 仅作用于 `RenderTargetKind::Panel`，绝不对独立全屏 `Hwnd` 交换链调用。
//! 3. **失败不伪造状态**：`ResizeBuffers` 失败前绝不改写实际尺寸；失败后重查真实尺寸并尽量恢复 RTV；
//!    `DXGI_ERROR_DEVICE_REMOVED` / `DXGI_ERROR_DEVICE_RESET` 标为致命并立刻停止重试。
//! 4. **唯一持有者与释放顺序**：同链重建渲染器时，旧实例在 `SharedDevice::lock_render()` 下释清 RTV、
//!    等待句柄、OM 绑定与交换链引用后才归还持有权；独立 HWND 释放完最后一个交换链引用后才通知 UI 销毁。

#![allow(unsafe_code)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use rc_types::{Error, Result};
use windows::core::Interface;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Graphics::Dxgi::{
    IDXGISwapChain1, IDXGISwapChain2, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_MATRIX_3X2_F,
};

use crate::panel::{
    lookup_panel_surface, record_registration_missing, CommittedPanelSnapshot, InverseScaleMatrix,
    PanelSurfaceState, RecoveryStage, RenderTargetKind, SurfaceFailure,
};
use crate::{
    create_backbuffer_rtv, create_hwnd_swapchain, inspect_external_swapchain, mfw,
    swapchain_size_of, RendererWin, SurfaceTarget,
};

static NEXT_RENDERER_ID: AtomicU64 = AtomicU64::new(1);

/// 内部绘制提交结果：显式区分已呈现、等待句柄超时未画、以及失败（保持外部 `Renderer` 签名不变，§5.2.4）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompositeOutcome {
    /// 后台缓冲已实际提交 `Present` 并返回成功。
    Presented,
    /// 等待帧延迟句柄超时，本拍未绘制也未提交。
    WaitTimeout,
    /// 目标缺失或 `Present` 返回错误 HRESULT。
    Failed(i32),
}

/// 受管面板单轮同步结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PanelSyncStatus {
    /// 缓冲、RTV、逆矩阵与 UI 重绑均已对齐，可继续呈现或等待首帧。
    Ready,
    /// 已用保留帧清黑边重画并实际 `Present` 确认提交。
    RedrawnAndCommitted,
    /// 等待 UI 线程完成 `SetSwapChain` 重绑对齐（`buffer_epoch != bound_epoch` 或在途中）。
    WaitingForRebind,
    /// 静态重画遇到等待句柄超时，未提交确认，留待下一次唤醒重试。
    WaitTimeout,
}

/// 判定 HRESULT 是否属于不可原地恢复的 DXGI 设备丢失/重置错误。
pub(crate) fn is_fatal_dxgi_hresult(hr: i32) -> bool {
    hr == DXGI_ERROR_DEVICE_REMOVED.0 || hr == DXGI_ERROR_DEVICE_RESET.0
}

/// 为 XAML 组合交换链应用逆缩放矩阵（仅允许对 `Panel` 目标调用，禁止用于 `Hwnd`）。
pub(crate) fn apply_swapchain_matrix(
    chain: &IDXGISwapChain1,
    matrix: InverseScaleMatrix,
) -> std::result::Result<(), i32> {
    let sc2: IDXGISwapChain2 = chain.cast().map_err(|e| e.code().0)?;
    let dxgi_matrix = DXGI_MATRIX_3X2_F {
        _11: matrix.m11,
        _12: 0.0,
        _21: 0.0,
        _22: matrix.m22,
        _31: 0.0,
        _32: 0.0,
    };
    unsafe { sc2.SetMatrixTransform(&dxgi_matrix) }.map_err(|e| e.code().0)
}

/// 面向 G10 故障注入测试的最小交换链操作抽象（生产路径零堆分配栈上适配，测试路径可精确注入各阶段错误）。
pub(crate) trait SwapchainOps {
    /// 释放后台缓冲绑定与 RTV 后调用 `ResizeBuffers`，成功返回查询到的真实物理尺寸。
    fn resize_buffers(&mut self, width: u32, height: u32) -> std::result::Result<(u32, u32), i32>;
    /// 查询交换链当前实际物理像素尺寸。
    fn query_actual_size(&self) -> (u32, u32);
    /// 将渲染器缓存尺寸同步为交换链真实尺寸（用于 `ResizeBuffers` 失败后的现实校准）。
    fn sync_cached_size(&mut self, actual: (u32, u32));
    /// 当前是否持有有效后台缓冲 RTV。
    fn has_rtv(&self) -> bool;
    /// 为当前后台缓冲创建 RTV。
    fn create_rtv(&mut self) -> std::result::Result<(), i32>;
    /// `Present` 非致命失败后重建 RTV（不销毁 `last_frame`）。
    fn recover_rtv_after_present_failure(&mut self) -> std::result::Result<(), i32>;
    /// 调用 `IDXGISwapChain2::SetMatrixTransform` 应用逆缩放矩阵。
    fn set_matrix(&mut self, matrix: InverseScaleMatrix) -> std::result::Result<(), i32>;
    /// 是否有可复用的最新有效视频帧。
    fn has_last_frame(&self) -> bool;
    /// 当前有效视频流尺寸。
    fn video_size(&self) -> (u32, u32);
    /// 恢复本渲染器 GPU 状态后用最新保留帧重画并显式清理黑边（`clear = true`）。
    fn redraw_last_frame_clear(&mut self) -> CompositeOutcome;
}

/// 受管面板的核心同步状态机（可在无真实 GPU 时由外置替身全覆盖 G10 所有失败注入点）。
pub(crate) fn sync_panel_target(
    state: &PanelSurfaceState,
    renderer_id: u64,
    stream_gen: u64,
    allow_redraw: bool,
    ops: &mut dyn SwapchainOps,
) -> std::result::Result<PanelSyncStatus, SurfaceFailure> {
    if let Some(fail) = state.failure().filter(|f| f.fatal) {
        return Err(fail);
    }
    let desired = state.desired();
    let mut actual_size = ops.query_actual_size();
    let (target_size, target_matrix) = match desired {
        Some(d) => (d.geometry.physical_size, Some(d.geometry.matrix)),
        None => (actual_size, None),
    };

    // 1. 仅在实际物理像素尺寸变更时调用 ResizeBuffers；UI 重绑在途时绝不并发调整
    if target_size.0 > 0 && target_size.1 > 0 && actual_size != target_size {
        if state.is_rebind_in_flight() {
            return Ok(PanelSyncStatus::WaitingForRebind);
        }
        match ops.resize_buffers(target_size.0, target_size.1) {
            Ok(real_size) => {
                actual_size = real_size;
                ops.sync_cached_size(real_size);
                state.record_buffer_resized_deferred(real_size);
            }
            Err(hr) => {
                let fatal = is_fatal_dxgi_hresult(hr);
                let real_size = ops.query_actual_size();
                ops.sync_cached_size(real_size);
                let fail = SurfaceFailure {
                    stage: if fatal {
                        RecoveryStage::DeviceLost
                    } else {
                        RecoveryStage::ResizeBuffers
                    },
                    hresult: hr,
                    fatal,
                };
                state.record_failure(fail);
                if !fatal {
                    let _ = ops.create_rtv();
                }
                return Err(fail);
            }
        }
    }

    // 2. 补建缺失的 RTV（如上次 ResizeBuffers 成功但建 RTV 失败，本轮仅重试该阶段）
    if !ops.has_rtv() {
        if let Err(hr) = ops.create_rtv() {
            let fatal = is_fatal_dxgi_hresult(hr);
            let fail = SurfaceFailure {
                stage: if fatal {
                    RecoveryStage::DeviceLost
                } else {
                    RecoveryStage::CreateRtv
                },
                hresult: hr,
                fatal,
            };
            state.record_failure(fail);
            return Err(fail);
        }
    }

    // 3. 应用逆缩放矩阵（仅当矩阵缺失或与期望不同；同物理尺寸仅比例变化跳过 ResizeBuffers）
    if let Some(want_m) = target_matrix {
        let already_applied = state.applied_matrix().is_some_and(|m| m.bits_eq(want_m));
        if !already_applied {
            if let Err(hr) = ops.set_matrix(want_m) {
                state.set_applied_matrix(None);
                let fatal = is_fatal_dxgi_hresult(hr);
                let fail = SurfaceFailure {
                    stage: if fatal {
                        RecoveryStage::DeviceLost
                    } else {
                        RecoveryStage::SetMatrix
                    },
                    hresult: hr,
                    fatal,
                };
                state.record_failure(fail);
                return Err(fail);
            }
            state.set_applied_matrix(Some(want_m));
        }
    }

    // 4. 若仍存在未闭环的 UI SetSwapChain 重绑差额（含仅比例变化前遗留差额），先等 UI 对齐
    if state.needs_rebind() {
        return Ok(PanelSyncStatus::WaitingForRebind);
    }

    // 5. 静态重画与提交确认（仅当存在可复用帧、版本未提交且允许重画时执行，避免稳态冗余重画）
    let Some(d) = desired else {
        state.clear_recoverable_failure();
        return Ok(PanelSyncStatus::Ready);
    };
    let (buf_epoch, _) = state.rebind_epochs();
    let video = ops.video_size();
    let already_committed = is_snapshot_committed(
        state.committed(),
        d,
        renderer_id,
        stream_gen,
        actual_size,
        video,
        buf_epoch,
    );
    if already_committed {
        state.clear_recoverable_failure();
        return Ok(PanelSyncStatus::Ready);
    }
    if !allow_redraw || !ops.has_last_frame() || video.0 == 0 || video.1 == 0 {
        state.clear_recoverable_failure();
        return Ok(PanelSyncStatus::Ready);
    }

    match ops.redraw_last_frame_clear() {
        CompositeOutcome::Presented => {
            state.record_committed_deferred(CommittedPanelSnapshot {
                surface_gen: state.surface_gen(),
                window_gen: d.window_gen,
                target_gen: d.target_gen,
                version: d.version,
                renderer_id,
                target_kind: RenderTargetKind::Panel,
                stream_gen,
                physical_size: actual_size,
                scale_x: d.geometry.scale_x,
                scale_y: d.geometry.scale_y,
                video_size: video,
                buffer_epoch: buf_epoch,
            });
            Ok(PanelSyncStatus::RedrawnAndCommitted)
        }
        CompositeOutcome::WaitTimeout => Ok(PanelSyncStatus::WaitTimeout),
        CompositeOutcome::Failed(hr) => {
            let fatal = is_fatal_dxgi_hresult(hr);
            let fail = SurfaceFailure {
                stage: if fatal {
                    RecoveryStage::DeviceLost
                } else {
                    RecoveryStage::Present
                },
                hresult: hr,
                fatal,
            };
            state.record_failure(fail);
            if !fatal {
                let _ = ops.recover_rtv_after_present_failure();
            }
            Err(fail)
        }
    }
}

fn is_snapshot_committed(
    committed: Option<CommittedPanelSnapshot>,
    d: crate::panel::DesiredPanelConfig,
    renderer_id: u64,
    stream_gen: u64,
    actual_size: (u32, u32),
    video: (u32, u32),
    buf_epoch: u64,
) -> bool {
    committed.is_some_and(|c| {
        c.window_gen == d.window_gen
            && c.target_gen == d.target_gen
            && c.version == d.version
            && c.renderer_id == renderer_id
            && c.target_kind == RenderTargetKind::Panel
            && c.stream_gen == stream_gen
            && c.physical_size == actual_size
            && c.scale_x.to_bits() == d.geometry.scale_x.to_bits()
            && c.scale_y.to_bits() == d.geometry.scale_y.to_bits()
            && c.video_size == video
            && c.buffer_epoch == buf_epoch
    })
}

/// 单个受管面板渲染器实例持有的跨线程表面协调状态。
pub(crate) struct ManagedPanelRuntime {
    pub(crate) state: Arc<PanelSurfaceState>,
    pub(crate) holder_id: u64,
    pub(crate) renderer_id: u64,
    pub(crate) holder_initialized: bool,
    pub(crate) holder_released: bool,
    pub(crate) target_kind: RenderTargetKind,
    pub(crate) stream_gen: u64,
    pub(crate) active_hwnd_gen: Option<u64>,
    /// 强引用保留原 XAML 面板交换链：从独立 HWND 全屏返回时绝不依赖裸指针借用（§5.1）。
    pub(crate) panel_swapchain: Option<IDXGISwapChain1>,
    last_logged_failure: Option<(RecoveryStage, i32)>,
}

impl ManagedPanelRuntime {
    /// 仅在错误阶段或 HRESULT 变化时输出限频日志（§5.3 禁止逐帧刷日志）。
    pub(crate) fn log_failure_if_changed(&mut self, fail: SurfaceFailure) {
        let key = (fail.stage, fail.hresult);
        if self.last_logged_failure == Some(key) {
            return;
        }
        self.last_logged_failure = Some(key);
        tracing::warn!(
            "[render-panel] surface={} renderer={} stage={:?} hr=0x{:08X} fatal={}",
            self.state.surface_gen(),
            self.renderer_id,
            fail.stage,
            fail.hresult as u32,
            fail.fatal
        );
    }

    pub(crate) fn clear_logged_failure(&mut self) {
        self.last_logged_failure = None;
    }
}

/// 连接 `RendererWin` 与纯逻辑 [`sync_panel_target`] 的零分配栈上适配器。
struct RealPanelOps<'a> {
    renderer: &'a mut RendererWin,
}

impl SwapchainOps for RealPanelOps<'_> {
    fn resize_buffers(&mut self, width: u32, height: u32) -> std::result::Result<(u32, u32), i32> {
        unsafe { self.renderer.context.OMSetRenderTargets(None, None) };
        self.renderer.rtv = None;
        let Some(chain) = self.renderer.swapchain.as_ref() else {
            return Err(windows::Win32::Foundation::E_FAIL.0);
        };
        unsafe {
            chain.ResizeBuffers(
                0,
                width,
                height,
                windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
                self.renderer.swapchain_flags,
            )
        }
        .map_err(|e| e.code().0)?;
        Ok(swapchain_size_of(chain))
    }

    fn query_actual_size(&self) -> (u32, u32) {
        self.renderer
            .swapchain
            .as_ref()
            .map(swapchain_size_of)
            .unwrap_or((0, 0))
    }

    fn sync_cached_size(&mut self, actual: (u32, u32)) {
        self.renderer.swap_size = actual;
    }

    fn has_rtv(&self) -> bool {
        self.renderer.rtv.is_some()
    }

    fn create_rtv(&mut self) -> std::result::Result<(), i32> {
        let Some(chain) = self.renderer.swapchain.as_ref() else {
            return Err(windows::Win32::Foundation::E_FAIL.0);
        };
        let back: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D =
            unsafe { chain.GetBuffer(0) }.map_err(|e| e.code().0)?;
        let desc = windows::Win32::Graphics::Direct3D11::D3D11_RENDER_TARGET_VIEW_DESC {
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            ViewDimension: windows::Win32::Graphics::Direct3D11::D3D11_RTV_DIMENSION_TEXTURE2D,
            Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_RENDER_TARGET_VIEW_DESC_0 {
                Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_RTV { MipSlice: 0 },
            },
        };
        let mut rtv = None;
        unsafe {
            self.renderer
                .device
                .CreateRenderTargetView(&back, Some(&desc), Some(&mut rtv))
        }
        .map_err(|e| e.code().0)?;
        self.renderer.rtv = Some(rtv.ok_or(windows::Win32::Foundation::E_FAIL.0)?);
        Ok(())
    }

    fn recover_rtv_after_present_failure(&mut self) -> std::result::Result<(), i32> {
        unsafe { self.renderer.context.OMSetRenderTargets(None, None) };
        self.renderer.rtv = None;
        self.create_rtv()
    }

    fn set_matrix(&mut self, matrix: InverseScaleMatrix) -> std::result::Result<(), i32> {
        let Some(chain) = self.renderer.swapchain.as_ref() else {
            return Err(windows::Win32::Foundation::E_FAIL.0);
        };
        apply_swapchain_matrix(chain, matrix)
    }

    fn has_last_frame(&self) -> bool {
        self.renderer.last_frame.is_some()
    }

    fn video_size(&self) -> (u32, u32) {
        self.renderer.video_size
    }

    fn redraw_last_frame_clear(&mut self) -> CompositeOutcome {
        self.renderer.setup_states();
        self.renderer.redraw_with_clear(true)
    }
}

impl RendererWin {
    /// 受管桌面面板显式构造入口（`rc-platform-win` 专用）：
    /// 查表失败记录状态并报错（绝不静默降级）；先完成非后台缓冲准备，再按 R05 领取唯一持有者。
    pub fn from_registered_panel(raw: usize) -> Result<Self> {
        let Some(state) = lookup_panel_surface(raw) else {
            record_registration_missing(raw);
            return Err(Error::InvalidConfig(
                "受管面板表面未在注册表中找到或已失效，拒绝回退".into(),
            ));
        };
        let shared = rc_d3d11::SharedDevice::get().map_err(Error::InvalidConfig)?;
        let raw_ptr = raw as *mut core::ffi::c_void;
        let panel_chain = unsafe { IDXGISwapChain1::from_raw_borrowed(&raw_ptr) }
            .ok_or_else(|| Error::InvalidConfig("受管面板交换链指针无效".into()))?
            .clone();

        // 先完成不涉及后台缓冲的可失败准备（着色器、采样器、状态对象，R05）
        let mut renderer = Self::new_skeleton(shared, Arc::clone(state.control()))?;

        // 再申请唯一后台缓冲持有者：若旧实例尚未释放 RTV，立即返回而不阻塞 core 析构旧实例
        let (holder_id, acquired) = state.claim_holder();
        let renderer_id = NEXT_RENDERER_ID.fetch_add(1, Ordering::Relaxed);
        let runtime = ManagedPanelRuntime {
            state: Arc::clone(&state),
            holder_id,
            renderer_id,
            holder_initialized: false,
            holder_released: false,
            target_kind: RenderTargetKind::Panel,
            stream_gen: 1,
            active_hwnd_gen: None,
            panel_swapchain: Some(panel_chain),
            last_logged_failure: None,
        };
        renderer.managed = Some(runtime);

        if acquired {
            let init_res = {
                let shared = Arc::clone(&renderer.shared);
                let _guard = shared.lock_render();
                let res = renderer.activate_panel_holder_locked();
                if res.is_err() {
                    renderer.deactivate_and_release_managed_locked();
                }
                res
            };
            state.flush_ui_wake();
            init_res?;
        }
        Ok(renderer)
    }

    /// 首次获得后台缓冲持有权（含延迟接替上位）时，重读真实链尺寸与标志并建立 RTV 与状态。
    fn activate_panel_holder_locked(&mut self) -> Result<()> {
        let Some(panel_chain) = self
            .managed
            .as_ref()
            .and_then(|m| m.panel_swapchain.clone())
        else {
            return Err(Error::InvalidConfig("面板交换链强引用缺失".into()));
        };
        let outcome = inspect_external_swapchain(panel_chain);
        let actual = swapchain_size_of(&outcome.swapchain);
        let rtv = create_backbuffer_rtv(&self.device, &outcome.swapchain)?;
        self.swap_size = actual;
        self.rtv = Some(rtv);
        self.swapchain = Some(outcome.swapchain);
        self.swapchain_flags = outcome.flags;
        self.tearing_enabled = outcome.tearing;
        self.waitable = outcome.waitable;
        self.setup_states();
        if let Some(m) = self.managed.as_mut() {
            m.holder_initialized = true;
            m.target_kind = RenderTargetKind::Panel;
        }
        Ok(())
    }

    /// 已被更新实例接替或正在析构时：停用全部资源、解绑上下文、释放交换链并按持有者编号归还权责（R05 / §5.4）。
    pub(crate) fn deactivate_and_release_managed_locked(&mut self) {
        unsafe { self.context.OMSetRenderTargets(None, None) };
        self.rtv = None;
        if let Some(handle) = self.waitable.take() {
            let _ = unsafe { CloseHandle(handle) };
        }
        self.srv_cache.clear();
        self.prev_srvs = None;
        self.last_frame = None;
        self.still = None;
        // 必须先释放当前交换链 COM 引用，再发 HWND 释放回执与归还持有者
        self.swapchain = None;
        if let Some(m) = self.managed.as_mut() {
            m.panel_swapchain = None;
            if let Some(hwnd_gen) = m.active_hwnd_gen.take() {
                m.state.mark_hwnd_released_deferred(hwnd_gen);
            }
            if !m.holder_released {
                m.holder_released = true;
                m.state.release_holder(m.holder_id);
            }
        }
    }

    /// 在 `SharedDevice::lock_render()` 保护下检查当前受管实例的持有者状态：
    /// - 返回 `Ok(true)`：本实例为当前唯一活跃持有者且已完成初始化，可访问交换链；
    /// - 返回 `Ok(false)`：本实例已被接替（已清理）或仍在等待旧持有者释清，严禁碰交换链。
    pub(crate) fn ensure_managed_holder_active_locked(&mut self) -> Result<bool> {
        let Some((state, holder_id, initialized)) = self
            .managed
            .as_ref()
            .map(|m| (Arc::clone(&m.state), m.holder_id, m.holder_initialized))
        else {
            return Ok(true);
        };
        if state.is_superseded(holder_id) {
            self.deactivate_and_release_managed_locked();
            return Ok(false);
        }
        if !state.is_active_holder(holder_id) {
            return Ok(false);
        }
        if !initialized {
            self.activate_panel_holder_locked()?;
        }
        Ok(true)
    }

    /// 受管与非受管统一热切换入口：
    /// 调整前失败时保留原有效目标（§5.3）；从 HWND 退出时先释清旧 HWND 交换链再通知 UI（§5.4）。
    pub(crate) fn retarget_checked_locked(&mut self, target: SurfaceTarget) -> Result<()> {
        if self.managed.is_some() && !self.ensure_managed_holder_active_locked()? {
            if let SurfaceTarget::Hwnd { target_gen, .. } = target {
                if let Some(m) = self.managed.as_ref() {
                    m.state.mark_hwnd_released_deferred(target_gen);
                }
            }
            return Ok(());
        }
        match target {
            SurfaceTarget::Hwnd {
                hwnd,
                width,
                height,
                target_gen,
            } => {
                // 先创建候选 HWND 交换链与 RTV，失败时不破坏原有可用面板目标（§5.3）
                let hwnd_58 = windows::Win32::Foundation::HWND(hwnd as *mut core::ffi::c_void);
                let candidate =
                    match create_hwnd_swapchain(&self.device, hwnd_58, width.max(1), height.max(1))
                    {
                        Ok(out) => out,
                        Err(err) => {
                            if let Some(m) = self.managed.as_ref() {
                                m.state.mark_hwnd_released_deferred(target_gen);
                            }
                            return Err(err);
                        }
                    };
                let cand_rtv = match create_backbuffer_rtv(&self.device, &candidate.swapchain) {
                    Ok(rtv) => rtv,
                    Err(err) => {
                        if let Some(h) = candidate.waitable {
                            let _ = unsafe { CloseHandle(h) };
                        }
                        drop(candidate.swapchain);
                        if let Some(m) = self.managed.as_ref() {
                            m.state.mark_hwnd_released_deferred(target_gen);
                        }
                        return Err(err);
                    }
                };
                // 候选就绪后再卸载旧目标并通知旧 HWND（若之前也在全屏）释放
                unsafe { self.context.OMSetRenderTargets(None, None) };
                self.rtv = None;
                if let Some(handle) = self.waitable.take() {
                    let _ = unsafe { CloseHandle(handle) };
                }
                let prev_hwnd_gen = self.managed.as_mut().and_then(|m| m.active_hwnd_gen.take());
                self.swapchain = Some(candidate.swapchain);
                if let (Some(old_gen), Some(m)) = (prev_hwnd_gen, self.managed.as_ref()) {
                    m.state.mark_hwnd_released_deferred(old_gen);
                }
                self.swap_size = self
                    .swapchain
                    .as_ref()
                    .map(swapchain_size_of)
                    .unwrap_or((width.max(1), height.max(1)));
                self.rtv = Some(cand_rtv);
                self.swapchain_flags = candidate.flags;
                self.tearing_enabled = candidate.tearing;
                self.waitable = candidate.waitable;
                if let Some(m) = self.managed.as_mut() {
                    m.target_kind = RenderTargetKind::Hwnd;
                    m.active_hwnd_gen = Some(target_gen);
                }
                tracing::info!(
                    "[render] 呈现目标已切至独立 HWND：size={}x{} target_gen={} tearing={} waitable={}",
                    self.swap_size.0,
                    self.swap_size.1,
                    target_gen,
                    self.tearing_enabled,
                    self.waitable.is_some()
                );
                Ok(())
            }
            SurfaceTarget::Panel(ptr) => {
                // 受管路径直接复用强引用 `panel_swapchain`；非受管路径沿用原外部借用
                let panel_chain = if let Some(chain) = self
                    .managed
                    .as_ref()
                    .and_then(|m| m.panel_swapchain.clone())
                {
                    chain
                } else {
                    let raw = ptr as *mut core::ffi::c_void;
                    unsafe { IDXGISwapChain1::from_raw_borrowed(&raw) }
                        .ok_or_else(|| Error::InvalidConfig("目标面板交换链指针无效".into()))?
                        .clone()
                };
                let outcome = inspect_external_swapchain(panel_chain);
                // 切回 Panel：先解绑并销毁旧 HWND 交换链，再发 HWND 释放回执，再建立面板 RTV
                unsafe { self.context.OMSetRenderTargets(None, None) };
                self.rtv = None;
                if let Some(handle) = self.waitable.take() {
                    let _ = unsafe { CloseHandle(handle) };
                }
                let prev_hwnd_gen = self.managed.as_mut().and_then(|m| m.active_hwnd_gen.take());
                self.swapchain = None;
                if let (Some(old_gen), Some(m)) = (prev_hwnd_gen, self.managed.as_ref()) {
                    m.state.mark_hwnd_released_deferred(old_gen);
                }
                self.swap_size = swapchain_size_of(&outcome.swapchain);
                self.swapchain_flags = outcome.flags;
                self.tearing_enabled = outcome.tearing;
                self.waitable = outcome.waitable;
                let rtv = create_backbuffer_rtv(&self.device, &outcome.swapchain);
                self.swapchain = Some(outcome.swapchain);
                if let Some(m) = self.managed.as_mut() {
                    m.target_kind = RenderTargetKind::Panel;
                }
                self.rtv = Some(rtv?);
                tracing::info!(
                    "[render] 呈现目标已切回面板：size={}x{} tearing={} waitable={}",
                    self.swap_size.0,
                    self.swap_size.1,
                    self.tearing_enabled,
                    self.waitable.is_some()
                );
                Ok(())
            }
        }
    }

    /// 受管面板同步入口（供 `present` 与 `resize` 共用）。
    pub(crate) fn sync_managed_panel_locked(
        &mut self,
        allow_redraw: bool,
    ) -> Result<PanelSyncStatus> {
        let Some((state, renderer_id, stream_gen, target_kind)) = self.managed.as_ref().map(|m| {
            (
                Arc::clone(&m.state),
                m.renderer_id,
                m.stream_gen,
                m.target_kind,
            )
        }) else {
            return Ok(PanelSyncStatus::Ready);
        };
        if target_kind != RenderTargetKind::Panel {
            return Ok(PanelSyncStatus::Ready);
        }
        let mut ops = RealPanelOps { renderer: self };
        match sync_panel_target(&state, renderer_id, stream_gen, allow_redraw, &mut ops) {
            Ok(status) => {
                if let Some(m) = self.managed.as_mut() {
                    m.clear_logged_failure();
                }
                Ok(status)
            }
            Err(fail) => {
                if let Some(m) = self.managed.as_mut() {
                    m.log_failure_if_changed(fail);
                }
                Err(Error::InvalidConfig(format!(
                    "面板渲染同步失败 ({:?} hr=0x{:08X})",
                    fail.stage, fail.hresult as u32
                )))
            }
        }
    }

    /// 独立 HWND 或非受管交换链的传统尺寸调整路径（绝不调用矩阵 API）。
    pub(crate) fn resize_non_panel_locked(&mut self, size: (u32, u32)) -> Result<()> {
        unsafe { self.context.OMSetRenderTargets(None, None) };
        self.rtv = None;
        let Some(chain) = self.swapchain.as_ref() else {
            return Err(Error::InvalidConfig("交换链未就绪".into()));
        };
        let resize_res = unsafe {
            chain.ResizeBuffers(
                0,
                size.0,
                size.1,
                windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
                self.swapchain_flags,
            )
        };
        let actual = swapchain_size_of(chain);
        self.swap_size = actual;
        if let Err(err) = resize_res {
            let hr = err.code().0;
            if !is_fatal_dxgi_hresult(hr) {
                if let Ok(rtv) = create_backbuffer_rtv(&self.device, chain) {
                    self.rtv = Some(rtv);
                }
            }
            return Err(mfw(err));
        }
        self.rtv = Some(create_backbuffer_rtv(&self.device, chain)?);
        if self.last_frame.is_some() {
            self.setup_states();
            if let CompositeOutcome::Failed(hr) = self.redraw_with_clear(true) {
                tracing::debug!("[render] 调整非面板尺寸后重画失败：hr=0x{:08X}", hr as u32);
            }
        }
        Ok(())
    }

    /// 帧实际 `Present` 成功后（仅当内容/几何/流代次变化时）向共享状态写入确认快照，避免稳态每帧唤醒 UI。
    pub(crate) fn record_present_committed_locked(&mut self) {
        let Some(m) = self.managed.as_ref() else {
            return;
        };
        if m.target_kind != RenderTargetKind::Panel
            || self.video_size.0 == 0
            || self.video_size.1 == 0
        {
            return;
        }
        let Some(d) = m.state.desired() else {
            return;
        };
        let (buf_epoch, bound_epoch) = m.state.rebind_epochs();
        if buf_epoch != bound_epoch {
            return;
        }
        if is_snapshot_committed(
            m.state.committed(),
            d,
            m.renderer_id,
            m.stream_gen,
            self.swap_size,
            self.video_size,
            buf_epoch,
        ) {
            return;
        }
        let _ = m.state.record_committed_deferred(CommittedPanelSnapshot {
            surface_gen: m.state.surface_gen(),
            window_gen: d.window_gen,
            target_gen: d.target_gen,
            version: d.version,
            renderer_id: m.renderer_id,
            target_kind: RenderTargetKind::Panel,
            stream_gen: m.stream_gen,
            physical_size: self.swap_size,
            scale_x: d.geometry.scale_x,
            scale_y: d.geometry.scale_y,
            video_size: self.video_size,
            buffer_epoch: buf_epoch,
        });
    }
}

#[cfg(test)]
#[path = "panel_resize_tests.rs"]
mod tests;
