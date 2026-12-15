//! `RendererWin` 受管面板运行时、唯一持有者移交、热切换与真实 DXGI/D3D11 适配层。

#![allow(unsafe_code)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use rc_types::{Error, Result};
use windows::core::Interface;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Graphics::Dxgi::IDXGISwapChain1;

use crate::panel::{
    lookup_panel_surface, record_registration_missing, CommittedPanelSnapshot, DesiredPanelConfig,
    InverseScaleMatrix, PanelSurfaceState, RecoveryStage, RenderTargetKind, SurfaceFailure,
};
use crate::panel_resize::{
    apply_swapchain_matrix, is_fatal_dxgi_hresult, is_snapshot_committed, sync_panel_target,
    CompositeOutcome, HolderStatus, PanelSyncStatus, SwapchainOps,
};
use crate::{
    create_backbuffer_rtv, create_hwnd_swapchain, inspect_external_swapchain, mfw,
    swapchain_size_of, RendererWin, SurfaceTarget,
};

static NEXT_RENDERER_ID: AtomicU64 = AtomicU64::new(1);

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
        let shared = match state.shared_device() {
            Some(dev) => dev,
            None => rc_d3d11::SharedDevice::for_decode().map_err(Error::InvalidConfig)?,
        };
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

    pub(crate) fn ensure_managed_holder_active_locked(&mut self) -> Result<HolderStatus> {
        let Some((state, holder_id, initialized)) = self
            .managed
            .as_ref()
            .map(|m| (Arc::clone(&m.state), m.holder_id, m.holder_initialized))
        else {
            return Ok(HolderStatus::Active);
        };
        if state.is_superseded(holder_id) {
            self.deactivate_and_release_managed_locked();
            return Ok(HolderStatus::Superseded);
        }
        if !state.is_active_holder(holder_id) {
            return Ok(HolderStatus::PendingSuccessor);
        }
        if !initialized {
            self.activate_panel_holder_locked()?;
        }
        Ok(HolderStatus::Active)
    }

    pub(crate) fn retarget_checked_locked(&mut self, target: SurfaceTarget) -> Result<()> {
        if self.managed.is_some()
            && self.ensure_managed_holder_active_locked()? != HolderStatus::Active
        {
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
            return Ok(PanelSyncStatus::Ready {
                desired: None,
                buf_epoch: 0,
            });
        };
        if target_kind != RenderTargetKind::Panel {
            return Ok(PanelSyncStatus::Ready {
                desired: None,
                buf_epoch: 0,
            });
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

    /// 仅提交 `Present` 前已生效的 `synced_desired` 与 `synced_buf_epoch`，绝不重读并发新 `desired()`（B1）。
    pub(crate) fn record_present_committed_locked(
        &mut self,
        synced_desired: Option<DesiredPanelConfig>,
        synced_buf_epoch: u64,
    ) {
        let Some(m) = self.managed.as_ref() else {
            return;
        };
        let Some(d) = synced_desired else {
            return;
        };
        if m.target_kind != RenderTargetKind::Panel
            || self.video_size.0 == 0
            || self.video_size.1 == 0
            || self.swap_size != d.geometry.physical_size
            || !m
                .state
                .applied_matrix()
                .is_some_and(|am| am.bits_eq(d.geometry.matrix))
            || m.state.rebind_epochs() != (synced_buf_epoch, synced_buf_epoch)
        {
            return;
        }
        if is_snapshot_committed(
            m.state.committed(),
            d,
            m.renderer_id,
            m.stream_gen,
            self.swap_size,
            self.video_size,
            synced_buf_epoch,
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
            buffer_epoch: synced_buf_epoch,
        });
    }
}
